//! The HTTP edge: a JSON API and a small embedded page, in one binary.
//!
//! Every handler is thin. The interesting decisions — what evidence to collect,
//! what the model may name, how to combine samples — live in [`pl_diagnose`], so
//! the same behaviour is reachable from `printlab diagnose` on a laptop with no
//! server at all.
//!
//! [`Backend`] is the seam: the router is generic over it, so the route tests
//! assert on status codes and JSON shapes with a fake printer and a fake model.
//!
//! There is no authentication. This is a LAN tool: it will happily read your
//! file list, delete your reports and start your printer if you let it. Keep it
//! on your network, or put a reverse proxy with auth in front of it — the docs
//! show the compose settings for both. What it does refuse is a change asked
//! for by another website's page in a browser on that network
//! ([`same_site_only`]).

pub mod demo;
pub mod jobs;

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use jobs::{Jobs, Outcome};
use pl_config::Config;
use pl_config::{Overlay, Registry};
use pl_diagnose::store::{self, Page, Query as ReportQuery, Store};
use pl_diagnose::{Ask, Engine, Image, OnStage, PrintSource, Report, Stage};
use pl_llm::ResponsesApi;
use pl_printers::{GcodeFile, Health};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Diagnoses that may be in flight at once, whichever route started them. Each
/// holds its photos and its program until it ends, and a model on one GPU
/// answers one at a time anyway.
pub const MAX_DIAGNOSES: usize = 3;

/// One diagnosis in flight. Its place is given back when this is dropped: when
/// the run ends, when it panics, and when a client that was waiting goes away.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The page, the script, the stylesheet — embedded, so the release binary is the
/// entire deployment artifact.
const INDEX: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const STYLE: &str = include_str!("../static/style.css");
const ICON: &str = include_str!("../static/icon.svg");
const MANIFEST: &str = include_str!("../static/manifest.webmanifest");

/// What a browser may do with the page. It loads its own script and stylesheet
/// and talks to its own origin, and nothing else: a model's words and a
/// printer's filenames are text on this page, and this is the second lock on
/// that door. Photos are previewed from memory, hence `blob:` and `data:`.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; img-src 'self' data: blob:; \
     style-src 'self'; script-src 'self'; connect-src 'self'; base-uri 'none'; \
     form-action 'self'; frame-ancestors 'self'";

/// Handler failure, mapped to a JSON error body with an honest status code.
#[derive(Debug, Error)]
pub enum Error {
    /// The request named something that is not configured.
    #[error("{0}")]
    NotFound(String),
    /// The request was malformed or exceeded a limit.
    #[error("{0}")]
    BadRequest(String),
    /// The operator has not enabled this action for this printer.
    #[error("{0}")]
    Forbidden(String),
    /// Enough diagnoses are running already. Each one holds its photos and
    /// its program until it ends.
    #[error("{0}")]
    Busy(String),
    /// The deployment is not configured yet. The console is the fix, so the
    /// message names it: a container that boots empty and then refuses politely
    /// is a better first run than one that crash-loops until you edit a file.
    #[error("{0}")]
    Setup(String),
    /// A printer we tried to reach failed.
    #[error(transparent)]
    Printer(#[from] pl_printers::Error),
    /// The diagnosis pipeline failed.
    #[error(transparent)]
    Diagnose(#[from] pl_diagnose::Error),
    /// Writing the record file failed. The answer is still valid, so this only
    /// becomes a warning in the response.
    #[error("{0}")]
    Record(String),
}

impl Error {
    /// Status plus message, so `IntoResponse` stays a one-liner and the mapping
    /// is in one place.
    fn parts(&self) -> (StatusCode, String) {
        match self {
            Self::NotFound(m) => (StatusCode::NOT_FOUND, m.clone()),
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, m.clone()),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, m.clone()),
            Self::Busy(m) => (StatusCode::TOO_MANY_REQUESTS, m.clone()),
            Self::Setup(m) => (StatusCode::PRECONDITION_FAILED, m.clone()),
            Self::Record(m) => (StatusCode::INTERNAL_SERVER_ERROR, m.clone()),
            Self::Printer(e) => {
                // A printer that is down is not the client's fault, but it is
                // also not a defect in this service: 502 says "the upstream you
                // asked me to talk to failed".
                let text = e.to_string();
                let status = if text.contains("404") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_GATEWAY
                };
                (status, text)
            }
            Self::Diagnose(e) => match e {
                pl_diagnose::Error::UnknownPrinter { .. } | pl_diagnose::Error::NoProgram => {
                    (StatusCode::BAD_REQUEST, e.to_string())
                }
                pl_diagnose::Error::Model { .. }
                | pl_diagnose::Error::Malformed(_)
                | pl_diagnose::Error::Printer(_) => (StatusCode::BAD_GATEWAY, e.to_string()),
            },
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, message) = self.parts();
        if status.is_server_error() {
            tracing::warn!(error = %message, "request failed");
        }
        (status, Json(json!({"error": message}))).into_response()
    }
}

/// What a backend must be able to do. Everything the handlers need, and nothing
/// they don't.
///
/// `config` returns an owned clone rather than a borrow: the live backend keeps
/// its configuration behind a lock so the console can change it while requests
/// are in flight, and a handler must not hold that lock for the length of a
/// diagnosis.
pub trait Backend: Send + Sync + 'static {
    /// Run one diagnosis, telling `on` each stage as it is reached.
    fn diagnose<'a>(
        &'a self,
        ask: &'a Ask,
        on: OnStage<'a>,
    ) -> impl std::future::Future<Output = Result<Report, pl_diagnose::Error>> + Send;

    /// A page of the kept reports. `None` when nothing is kept: the service
    /// then answers from the few it has in memory.
    fn reports(&self, _q: &ReportQuery) -> Option<Result<Page, Error>> {
        None
    }

    /// Delete kept reports for good; the ids that were there. Only called with
    /// reports a person picked.
    fn delete_reports(&self, _ids: &[String]) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }

    /// One recorded run, as the diagnose route returned it.
    fn report(&self, _id: &str) -> Option<Value> {
        None
    }

    /// Health of one configured printer.
    fn health_one(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Health, Error>> + Send;

    /// Health of every printer, in config order.
    fn health_all(&self) -> impl std::future::Future<Output = Vec<Health>> + Send;

    /// The printer's G-code files.
    fn files(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Vec<GcodeFile>, Error>> + Send;

    /// Recent print jobs on a printer, newest first.
    fn history(
        &self,
        name: &str,
        limit: usize,
        offset: usize,
        needle: Option<String>,
    ) -> impl std::future::Future<Output = Result<Value, Error>> + Send;

    /// Start a job, if that printer allows it.
    fn start(
        &self,
        name: &str,
        filename: &str,
    ) -> impl std::future::Future<Output = Result<Value, Error>> + Send;

    /// The configured model endpoint's model list, for the doctor page.
    fn probe_llm(&self) -> impl std::future::Future<Output = Result<Value, String>> + Send;

    /// Probe a Moonraker URL that is not saved yet: "test before you save".
    fn test_printer(
        &self,
        url: &str,
        api_key: Option<String>,
    ) -> impl std::future::Future<Output = Value> + Send;

    /// Probe a model endpoint that is not saved yet, and whether it has `model`.
    fn test_llm(
        &self,
        base_url: &str,
        api_key: Option<String>,
        model: Option<String>,
    ) -> impl std::future::Future<Output = Value> + Send;

    /// The effective config as the console sees it: redacted, with provenance.
    fn settings(&self) -> Value;

    /// Persist console changes and apply them to the running service.
    fn save_settings(&self, patch: Overlay) -> Result<Value, Error>;

    /// Drop the overlay and fall back to the config file and environment.
    fn reset_settings(&self) -> Result<Value, Error>;

    /// A snapshot of the configuration in force.
    fn config(&self) -> Config;

    /// True for the built-in demo, so the page can say that the printer and the
    /// model in front of it are not real.
    fn demo(&self) -> bool {
        false
    }
}

/// One immutable view of the configuration plus the transports built from it.
///
/// Handlers take an `Arc<Snapshot>` and hold it for the request, so saving new
/// settings mid-diagnosis cannot change the printers or the model out from under
/// a run that already started.
pub struct Snapshot {
    /// The effective configuration.
    pub cfg: Config,
    /// Moonraker transport built from it.
    pub moonraker: pl_printers::Http,
    /// The model client built from it.
    pub llm: ResponsesApi,
}

impl Snapshot {
    /// The engine that runs a diagnosis against this snapshot.
    #[must_use]
    pub fn engine(&self) -> Engine<pl_printers::Http, ResponsesApi> {
        Engine {
            cfg: self.cfg.clone(),
            moonraker: self.moonraker.clone(),
            llm: self.llm.clone(),
        }
    }
}

/// The production backend: real HTTP to Moonraker and to the model, with the
/// console's settings layered on top.
pub struct Live {
    registry: std::sync::Arc<std::sync::RwLock<Registry>>,
    /// One client for everything: a snapshot rebuild must not rebuild the pool.
    http: reqwest::Client,
    /// The kept reports, opened when first needed and tried again after a
    /// failure: a folder that cannot be written may be put right while it runs.
    store: Mutex<Option<Arc<Store>>>,
}

impl Live {
    /// Build the live backend from a loaded registry.
    #[must_use]
    pub fn new(registry: Registry) -> Self {
        Self {
            registry: std::sync::Arc::new(std::sync::RwLock::new(registry)),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(300))
                .connect_timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
            store: Mutex::new(None),
        }
    }

    /// The kept reports. `Ok(None)` when recording is off.
    fn store(&self) -> Result<Option<Arc<Store>>, Error> {
        let Some(path) = self.registry().config.web.record_path.clone() else {
            return Ok(None);
        };
        let mut held = self
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = &*held {
            return Ok(Some(Arc::clone(store)));
        }
        let (store, got) = Store::open(std::path::Path::new(&path)).map_err(kept)?;
        if got != store::Imported::default() {
            tracing::info!(
                added = got.added,
                already_there = got.known,
                unreadable = got.unreadable,
                "read the old record {path} in; it is kept beside the store as {path}.imported"
            );
        }
        let store = Arc::new(store);
        *held = Some(Arc::clone(&store));
        Ok(Some(store))
    }

    /// Open the kept reports now rather than at the first request, reading an
    /// old record in if there is one. The problem, in words, if it cannot.
    pub fn open_reports(&self) -> Result<(), String> {
        self.store().map(|_| ()).map_err(|e| e.to_string())
    }

    /// Build from a bare config, with no overlay on disk. Tests and one-shot CLI
    /// paths use this; saving still works, into the default overlay path.
    #[must_use]
    pub fn from_config(cfg: Config) -> Self {
        Self::new(Registry::in_memory(cfg))
    }

    /// The configuration and transports currently in force.
    #[must_use]
    pub fn snapshot(&self) -> std::sync::Arc<Snapshot> {
        let guard = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cfg = guard.config.clone();
        std::sync::Arc::new(Snapshot {
            moonraker: pl_printers::Http::with_client(self.http.clone()),
            llm: ResponsesApi::with_client(cfg.llm.clone(), self.http.clone()),
            cfg,
        })
    }

    fn registry(&self) -> std::sync::RwLockReadGuard<'_, Registry> {
        self.registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn printer<'a>(&self, snap: &'a Snapshot, name: &str) -> Result<&'a pl_config::Printer, Error> {
        snap.cfg.printer(name).ok_or_else(|| {
            Error::NotFound(format!(
                "no printer {name:?}; configured: {}",
                snap.cfg
                    .printers
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
    }
}

impl Backend for Live {
    async fn diagnose(&self, ask: &Ask, on: OnStage<'_>) -> Result<Report, pl_diagnose::Error> {
        let snap = self.snapshot();
        let mut report = snap.engine().diagnose_with(ask, on).await?;
        let photos = if snap.cfg.web.save_images {
            pl_diagnose::photo_files(&ask.images)
        } else {
            Vec::new()
        };
        // A failed save must not cost the user their answer, and must not pass
        // for a save either.
        let saved = self.store().and_then(|store| match store {
            Some(store) => store
                .add(&report.record(&ask.images), &photos)
                .map_err(kept),
            None => Ok(()),
        });
        if let Err(e) = saved {
            tracing::warn!(error = %e, "could not save a report");
            report.warnings.push(format!(
                "this report could not be saved, so it is gone when the service restarts: {e}"
            ));
        }
        Ok(report)
    }

    fn reports(&self, q: &ReportQuery) -> Option<Result<Page, Error>> {
        match self.store() {
            Ok(None) => None,
            Ok(Some(store)) => Some(store.list(q).map_err(kept)),
            Err(e) => Some(Err(e)),
        }
    }

    fn report(&self, id: &str) -> Option<Value> {
        let rec = self.store().ok()??.get(id).ok()??;
        Report::from_record(&rec).map(|r| r.to_json())
    }

    fn delete_reports(&self, ids: &[String]) -> Result<Vec<String>, Error> {
        match self.store()? {
            Some(store) => store.delete(ids).map_err(kept),
            None => Ok(Vec::new()),
        }
    }

    async fn health_one(&self, name: &str) -> Result<Health, Error> {
        let snap = self.snapshot();
        let printer = self.printer(&snap, name)?;
        Ok(pl_printers::health(&snap.moonraker, printer).await)
    }

    async fn health_all(&self) -> Vec<Health> {
        let snap = self.snapshot();
        // All at once: one printer that is switched off costs its connect
        // timeout, and asked in turn every printer after it waits for that.
        futures_util::future::join_all(
            snap.cfg
                .printers
                .iter()
                .map(|p| pl_printers::health(&snap.moonraker, p)),
        )
        .await
    }

    async fn files(&self, name: &str) -> Result<Vec<GcodeFile>, Error> {
        let snap = self.snapshot();
        let printer = self.printer(&snap, name)?;
        Ok(pl_printers::list_gcodes(&snap.moonraker, printer).await)
    }

    async fn history(
        &self,
        name: &str,
        limit: usize,
        offset: usize,
        needle: Option<String>,
    ) -> Result<Value, Error> {
        let snap = self.snapshot();
        let printer = self.printer(&snap, name)?;
        let matches = needle.filter(|q| !q.trim().is_empty());
        if let Some(q) = matches {
            let found =
                pl_printers::search_history(&snap.moonraker, printer, &q, HISTORY_SEARCH_MAX)
                    .await?;
            let jobs = found.jobs;
            let shown = jobs.len().min(limit);
            return Ok(json!({
                "printer": name,
                "query": q,
                "total": jobs.len(),
                "offset": 0,
                // A search that found more than it showed is worth a "load more".
                "has_more": jobs.len() > shown,
                "jobs": jobs.into_iter().take(limit).collect::<Vec<_>>(),
                // How far back it looked: all of a short history, or the bound.
                "searched": found.searched,
            }));
        }
        let page = pl_printers::history(&snap.moonraker, printer, limit, offset).await?;
        Ok(json!({
            "printer": name,
            "total": page.total,
            "offset": page.offset,
            "has_more": page.has_more,
            "jobs": page.jobs,
        }))
    }

    async fn start(&self, name: &str, filename: &str) -> Result<Value, Error> {
        let snap = self.snapshot();
        let printer = self.printer(&snap, name)?;
        Ok(pl_printers::start_print(&snap.moonraker, printer, filename).await?)
    }

    async fn probe_llm(&self) -> Result<Value, String> {
        let snap = self.snapshot();
        let key = snap.cfg.llm.api_key.clone();
        let models = pl_llm::probe_with(&self.http, &snap.cfg.llm.base_url, key.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        Ok(Value::Array(
            models
                .into_iter()
                .map(|id| json!({"id": id}))
                .collect::<Vec<_>>(),
        ))
    }

    async fn test_printer(&self, url: &str, api_key: Option<String>) -> Value {
        if let Err(e) = check_base_url(url) {
            return json!({"url": url, "ok": false, "problem": e});
        }
        // A key that is saved is used when none was typed, and only for the
        // address it was saved for. The page is never sent a saved key, so a
        // test that left it out would fail on a printer that works.
        let key = api_key.filter(|k| !k.trim().is_empty()).or_else(|| {
            self.snapshot()
                .cfg
                .printers
                .iter()
                .find(|p| pl_config::same_address(p.base_url(), url))
                .and_then(|p| p.api_key.clone())
        });
        let printer = pl_printers::scratch_printer(url, key);
        let h =
            pl_printers::health(&pl_printers::Http::with_client(self.http.clone()), &printer).await;
        let mut v = health_json(&h);
        v["url"] = json!(printer.base_url());
        // A reachable Moonraker with no files is a valid answer and worth saying:
        // it means the URL is right and the gcodes directory is empty.
        if h.ok() {
            let files = pl_printers::list_gcodes(
                &pl_printers::Http::with_client(self.http.clone()),
                &printer,
            )
            .await;
            v["gcode_files"] = json!(files.len());
        }
        v
    }

    async fn test_llm(
        &self,
        base_url: &str,
        api_key: Option<String>,
        model: Option<String>,
    ) -> Value {
        if let Err(e) = check_base_url(base_url) {
            return json!({"base_url": base_url, "ok": false, "problem": e});
        }
        // As for a printer: the saved key, for the saved address, when none
        // was typed.
        let key = api_key.filter(|k| !k.trim().is_empty()).or_else(|| {
            let cfg = &self.snapshot().cfg;
            pl_config::same_address(cfg.llm.base_url(), base_url)
                .then(|| cfg.llm.api_key.clone())
                .flatten()
        });
        let mut out = json!({
            "base_url": base_url,
            "responses_url": responses_url_of(base_url),
            "key_used": key.is_some(),
        });
        match pl_llm::probe_with(&self.http, base_url, key.as_deref()).await {
            Ok(models) => {
                let offered = match &model {
                    Some(m) => pl_llm::offers(&models, m),
                    None => true,
                };
                out["ok"] = json!(offered);
                out["models"] = json!(models.iter().take(50).collect::<Vec<_>>());
                out["count"] = json!(models.len());
                if let Some(m) = &model {
                    out["model"] = json!(m);
                    if !offered {
                        out["problem"] = json!(format!("{m:?} is not offered by this endpoint"));
                    }
                }
            }
            Err(e) => {
                out["ok"] = json!(false);
                out["problem"] = json!(e.to_string());
            }
        }
        out
    }

    fn settings(&self) -> Value {
        let reg = self.registry();
        let mut v = settings_json(&reg.config);
        v["provenance"] = reg.provenance();
        v["overlay"] = reg.overlay_redacted();
        v["overlay_path"] = json!(reg.overlay_display());
        v["config_file"] = reg
            .file_path
            .as_ref()
            .map(|p| Value::String(p.display().to_string()))
            .unwrap_or(Value::Null);
        v["has_saved_settings"] = json!(reg.has_saved());
        v
    }

    fn save_settings(&self, patch: Overlay) -> Result<Value, Error> {
        let mut reg = self
            .registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.save(patch)
            .map_err(|e| Error::BadRequest(e.to_string()))?;
        let mut v = settings_json(&reg.config);
        v["provenance"] = reg.provenance();
        v["overlay"] = reg.overlay_redacted();
        v["overlay_path"] = json!(reg.overlay_display());
        v["has_saved_settings"] = json!(reg.has_saved());
        drop(reg);
        tracing::info!(overlay = %self.registry().overlay_display(), "settings saved");
        Ok(v)
    }

    fn reset_settings(&self) -> Result<Value, Error> {
        let mut reg = self
            .registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.reset().map_err(|e| Error::BadRequest(e.to_string()))?;
        let mut v = settings_json(&reg.config);
        v["provenance"] = reg.provenance();
        v["overlay"] = reg.overlay_redacted();
        v["overlay_path"] = json!(reg.overlay_display());
        v["has_saved_settings"] = json!(false);
        Ok(v)
    }

    fn config(&self) -> Config {
        self.registry().config.clone()
    }
}

/// A failure of the report store as the API says it.
#[allow(clippy::needless_pass_by_value)]
fn kept(e: store::Error) -> Error {
    Error::Record(e.to_string())
}

/// Most job-history records a text search will page through.
const HISTORY_SEARCH_MAX: usize = 200;

/// Same rule as [`pl_config::Config`]'s URL check, for values typed into the
/// console before they reach it.
fn check_base_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    for scheme in ["http://", "https://"] {
        if trimmed
            .strip_prefix(scheme)
            .is_some_and(|host| !host.trim_end_matches('/').is_empty() && !host.contains('/'))
        {
            return Ok(());
        }
    }
    // A trailing path is allowed only for the version prefix a Responses API
    // endpoint actually carries.
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host_ok = rest
        .split_once('/')
        .map_or_else(|| !rest.is_empty(), |(h, _)| !h.is_empty());
    if trimmed.starts_with("http") && host_ok && trimmed.matches('/').count() <= 3 {
        return Ok(());
    }
    Err(format!(
        "{trimmed:?} is not a base URL: expected http://host:port or http://host:port/v1"
    ))
}

/// The endpoint a given base would be asked, for display in the console.
fn responses_url_of(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.ends_with("/responses") {
        b.to_string()
    } else if b.ends_with("/v1") {
        format!("{b}/responses")
    } else {
        format!("{b}/v1/responses")
    }
}

/// The file the reports are kept in, or null when they are not.
fn kept_in(cfg: &Config) -> Option<String> {
    let path = cfg.web.record_path.as_deref()?;
    Some(
        store::store_path(std::path::Path::new(path))
            .display()
            .to_string(),
    )
}

/// The config as JSON for the console: printers, model, limits — no secrets.
pub fn settings_json(cfg: &Config) -> Value {
    json!({
        "printers": cfg.printers.iter().map(|p| json!({
            "name": p.name,
            "label": p.display(),
            "url": p.url,
            "gcodes_root": p.gcodes_root,
            "nozzle_mm": p.nozzle_mm,
            "layer_height_mm": p.layer_height_mm,
            "filament_diameter_mm": p.filament_diameter_mm,
            "ceiling_mm3_s": cfg.ceiling_for(p).0,
            "ceiling_measured": cfg.ceiling_for(p).1,
            // The flat limit as it was set, which is what the form edits. A
            // printer held to a curve alone has none.
            "ceiling_set": p.max_volumetric_speed_mm3_s,
            // The page has no field for a curve; it says that one is kept.
            "ceiling_curve_points": p.flow_ceiling_curve.len(),
            "allow_print_start": p.allow_print_start,
            "api_key_set": p.api_key.is_some(),
        })).collect::<Vec<_>>(),
        "filaments": cfg.filaments,
        "llm": {
            "base_url": cfg.llm.base_url,
            "model": cfg.llm.model,
            "responses_url": cfg.llm.responses_url(),
            "api_key_set": cfg.llm.api_key.is_some(),
            "samples": cfg.llm.samples,
            "temperature": cfg.llm.temperature,
            "max_output_tokens": cfg.llm.max_output_tokens,
            "timeout_secs": cfg.llm.timeout_secs,
            "send_images": cfg.llm.send_images,
            "json_schema": cfg.llm.json_schema,
            "notes": cfg.llm.notes,
        },
        "web": {
            "bind": cfg.web.bind,
            "max_images": cfg.web.max_images,
            "max_image_bytes": cfg.web.max_image_bytes,
            "max_gcode_bytes": cfg.web.max_gcode_bytes,
            "record_path": kept_in(cfg),
            "save_images": cfg.web.save_images,
        },
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// Shared handler state. Cloning is cheap: a few `Arc` bumps per request.
pub struct App<B: Backend> {
    backend: Arc<B>,
    jobs: Arc<Mutex<Jobs>>,
    in_flight: Arc<AtomicUsize>,
    static_dir: Option<Arc<std::path::PathBuf>>,
}

impl<B: Backend> Clone for App<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            jobs: Arc::clone(&self.jobs),
            in_flight: Arc::clone(&self.in_flight),
            static_dir: self.static_dir.clone(),
        }
    }
}

impl<B: Backend> App<B> {
    /// Wrap a backend for the router.
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self {
            backend: Arc::new(backend),
            jobs: Arc::new(Mutex::new(Jobs::default())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            static_dir: None,
        }
    }

    /// Serve the page from a directory instead of from the binary, read afresh
    /// on every request. For working on the page: edit, reload, look — no
    /// rebuild. Only the page's own files are ever read from it.
    #[must_use]
    pub fn with_static_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.static_dir = Some(Arc::new(dir.into()));
        self
    }

    fn jobs(&self) -> std::sync::MutexGuard<'_, Jobs> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A place for one more diagnosis, or the reason there is none.
    fn slot(&self) -> Result<Slot, Error> {
        // Take a ticket, then hand it back if the room was already full.
        // `fetch_update` is deprecated on current stable and CI runs
        // `-D warnings`, so the compare-and-set form is not available here.
        let prev = self.in_flight.fetch_add(1, Ordering::AcqRel);
        if prev < MAX_DIAGNOSES {
            return Ok(Slot(Arc::clone(&self.in_flight)));
        }
        self.in_flight.fetch_sub(1, Ordering::Release);
        Err(Error::Busy(format!(
            "{MAX_DIAGNOSES} diagnoses are running already; start this one when one of them is done"
        )))
    }

    /// One of the page's files: from the directory when one was given and has
    /// it, from the binary otherwise.
    fn asset(&self, name: &str, embedded: &'static str) -> std::borrow::Cow<'static, str> {
        if let Some(dir) = &self.static_dir {
            match std::fs::read_to_string(dir.join(name)) {
                Ok(text) => return text.into(),
                Err(e) => tracing::warn!(file = name, error = %e, "static override unreadable"),
            }
        }
        embedded.into()
    }
}

/// Refuse a change that another website's page asked for.
///
/// With no sign-in, the only thing between a page on the internet and this
/// service is the browser of someone on this network who has it open. Browsers
/// say where a request comes from; one that says "somewhere else" is refused.
/// A request with neither header is not from a browser's page: `curl`, a
/// Klipper macro.
async fn same_site_only(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if req.method().is_safe() || from_own_page(req.headers()) {
        return next.run(req).await;
    }
    Error::Forbidden(
        "this request came from another website's page; only this service's own page may change things"
            .into(),
    )
    .into_response()
}

fn from_own_page(headers: &axum::http::HeaderMap) -> bool {
    let head = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    match (head("sec-fetch-site"), head("origin")) {
        // Sent over https and to localhost, and right behind any proxy.
        (Some(site), _) => matches!(site, "same-origin" | "none"),
        (None, Some(origin)) => {
            let from = origin.split_once("://").map_or("", |(_, host)| host);
            [head("host"), head("x-forwarded-host")]
                .into_iter()
                .flatten()
                .any(|host| host.eq_ignore_ascii_case(from))
        }
        (None, None) => true,
    }
}

/// Headers every response carries.
async fn harden(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let live = req.uri().path().starts_with("/api/") || req.uri().path() == "/healthz";
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    // Answers are about now and are never reused. The page itself may be kept,
    // but checked each time: after an upgrade the old page must not linger.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if live { "no-store" } else { "no-cache" }),
    );
    resp
}

/// The whole router, including the embedded page.
pub fn router<B: Backend>(app: App<B>) -> Router {
    // base64 inflates bytes by 4/3; the extra slack covers the JSON envelope.
    let limit = app
        .backend
        .config()
        .web
        .max_images
        .saturating_mul(app.backend.config().web.max_image_bytes)
        .saturating_mul(2)
        .max(1024 * 1024);
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style))
        .route("/icon.svg", get(icon))
        .route("/manifest.webmanifest", get(manifest))
        .route("/healthz", get(healthz))
        .route("/api/config", get(config_route))
        .route("/api/catalog", get(catalog_route))
        .route("/api/method", get(method_route))
        .route("/api/printers", get(printers))
        .route("/api/printers/{name}/files", get(files))
        .route("/api/printers/{name}/history", get(history_route))
        // PUT is canonical; POST is accepted because proxies and `curl -d` make
        // POST the reflex, and a settings save is idempotent either way.
        .route(
            "/api/settings",
            get(settings_route).put(settings_put).post(settings_put),
        )
        .route("/api/settings/reset", post(settings_reset))
        .route("/api/settings/test/printer", post(test_printer_route))
        .route("/api/settings/test/llm", post(test_llm_route))
        .route("/api/printers/{name}/start", post(start))
        .route("/api/doctor", get(doctor))
        .route("/api/diagnose", post(diagnose))
        .route("/api/diagnose/upload", post(diagnose_upload))
        .route("/api/jobs", post(job_start))
        .route("/api/jobs/{id}", get(job_get))
        .route("/api/reports", get(reports_route))
        .route("/api/reports/delete", post(reports_delete))
        .route(
            "/api/reports/{id}",
            get(report_route).merge(delete(report_delete)),
        )
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(limit))
        .layer(axum::middleware::from_fn(same_site_only))
        .layer(axum::middleware::from_fn(harden))
        .with_state(app)
}

/// Start the server and run until the process is stopped.
pub async fn serve<B: Backend>(app: App<B>) -> Result<(), std::io::Error> {
    let bind = app.backend.config().web.bind.clone();
    serve_at(app, &bind).await
}

/// [`serve`], on an address other than the configured one.
pub async fn serve_at<B: Backend>(app: App<B>, bind: &str) -> Result<(), std::io::Error> {
    let router = router(app);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(bind = %bind, "printlab web listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutting down");
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

fn page(content_type: &'static str, body: std::borrow::Cow<'static, str>) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

async fn index<B: Backend>(State(app): State<App<B>>) -> Response {
    page("text/html; charset=utf-8", app.asset("index.html", INDEX))
}

async fn app_js<B: Backend>(State(app): State<App<B>>) -> Response {
    page(
        "text/javascript; charset=utf-8",
        app.asset("app.js", APP_JS),
    )
}

async fn style<B: Backend>(State(app): State<App<B>>) -> Response {
    page("text/css; charset=utf-8", app.asset("style.css", STYLE))
}

async fn icon<B: Backend>(State(app): State<App<B>>) -> Response {
    page("image/svg+xml", app.asset("icon.svg", ICON))
}

/// What lets a phone keep the page on its home screen as an app.
async fn manifest<B: Backend>(State(app): State<App<B>>) -> Response {
    page(
        "application/manifest+json",
        app.asset("manifest.webmanifest", MANIFEST),
    )
}

async fn not_found() -> Response {
    Error::NotFound("no such route".into()).into_response()
}

// ---------------------------------------------------------------------------
// Read-only API
// ---------------------------------------------------------------------------

async fn healthz<B: Backend>(State(app): State<App<B>>) -> Json<Value> {
    let cfg = app.backend.config();
    let missing = cfg.unconfigured();
    Json(json!({
        "status": "ok",
        "ready": missing.is_empty(),
        "missing": missing,
        "printers": cfg.printers.len(),
        "model": cfg.llm.model,
        "demo": app.backend.demo(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// Everything the page needs to draw itself, with secrets removed.
async fn config_route<B: Backend>(State(app): State<App<B>>) -> Json<Value> {
    let cfg = app.backend.config();
    let printers: Vec<Value> = cfg
        .printers
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "label": p.display(),
                "url": p.base_url(),
                "nozzle_mm": p.nozzle_mm,
                "layer_height_mm": p.layer_height_mm,
                "ceiling_mm3_s": cfg.ceiling_for(p).0,
                "ceiling_measured": cfg.ceiling_for(p).1,
                "allow_print_start": p.allow_print_start,
            })
        })
        .collect();
    Json(json!({
        "printers": printers,
        "filaments": cfg.filaments,
        "llm": {
            "model": cfg.llm.model,
            "base_url": cfg.llm.base_url(),
            "responses_url": cfg.llm.responses_url(),
            "samples": cfg.llm.samples,
            "temperature": cfg.llm.temperature,
            "send_images": cfg.llm.send_images,
            "json_schema": cfg.llm.json_schema,
            "api_key_set": cfg.llm.api_key.is_some(),
        },
        "limits": {
            "max_images": cfg.web.max_images,
            "max_image_bytes": cfg.web.max_image_bytes,
            "max_gcode_bytes": cfg.web.max_gcode_bytes,
        },
        "recording": kept_in(&cfg),
        "ready": cfg.ready(),
        "missing": cfg.unconfigured(),
        "demo": app.backend.demo(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// The setting catalog, so the UI (and a curious human) can see exactly which
/// names the model was allowed to use.
async fn catalog_route() -> Json<Value> {
    Json(serde_json::to_value(pl_orca::catalog()).unwrap_or_else(|_| json!([])))
}

/// The method a report follows, so the page can say why it is laid out the way
/// it is. The same list the model is instructed with.
async fn method_route() -> Json<Value> {
    Json(json!({
        "principles": pl_diagnose::method::principles(),
        "document": "docs/DEBUGGING.md",
    }))
}

/// Health as the UI sees it. `ok` is a derived question, so it is spelled out
/// here rather than being left for every client to re-implement from three
/// fields.
pub fn health_json(h: &Health) -> Value {
    json!({
        "name": h.name,
        "label": h.label,
        "moonraker": h.moonraker,
        "klippy_state": h.klippy_state,
        "failed_components": h.failed_components,
        "state_message": h.state_message,
        "problem": h.problem,
        "ok": h.ok(),
    })
}

async fn printers<B: Backend>(State(app): State<App<B>>) -> Json<Vec<Value>> {
    Json(
        app.backend
            .health_all()
            .await
            .iter()
            .map(health_json)
            .collect(),
    )
}

#[derive(Deserialize)]
struct FileQuery {
    /// Optional substring filter, case-insensitive.
    #[serde(default)]
    q: Option<String>,
}

async fn files<B: Backend>(
    State(app): State<App<B>>,
    Path(name): Path<String>,
    Query(q): Query<FileQuery>,
) -> Result<Json<Value>, Error> {
    let mut list = app.backend.files(&name).await?;
    if let Some(needle) = q.q.filter(|s| !s.trim().is_empty()) {
        let needle = needle.to_lowercase();
        list.retain(|f| f.filename.to_lowercase().contains(&needle));
    }
    let total = list.len();
    Ok(Json(json!({
        "printer": name,
        "count": total,
        "files": list.iter().map(|f| json!({
            "filename": f.filename,
            "size": f.size,
            "size_mib": (f.size_mib() * 10.0).round() / 10.0,
            "modified": f.modified,
            "slicer": f.slicer,
            "estimated_time": f.estimated_time,
            "layer_height": f.layer_height,
            "object_height": f.object_height,
            "nozzle_diameter": f.nozzle_diameter,
        })).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
struct StartRequest {
    filename: String,
}

async fn start<B: Backend>(
    State(app): State<App<B>>,
    Path(name): Path<String>,
    Json(body): Json<StartRequest>,
) -> Result<Json<Value>, Error> {
    let cfg = app.backend.config();
    let printer = cfg
        .printer(&name)
        .ok_or_else(|| Error::NotFound(format!("no printer {name:?}")))?;
    if !printer.allow_print_start {
        return Err(Error::Forbidden(format!(
            "printer {name:?} is read-only; set \"allow_print_start\": true to let the web service start jobs"
        )));
    }
    if body.filename.trim().is_empty() {
        return Err(Error::BadRequest("filename is required".into()));
    }
    Ok(Json(json!({
        "started": body.filename,
        "printer": name,
        "result": app.backend.start(&name, &body.filename).await?,
    })))
}

/// Connection report for humans: can we reach the printers, can we reach the
/// model, what would we send. Read-only and never sends a diagnosis.
async fn doctor<B: Backend>(State(app): State<App<B>>) -> Json<Value> {
    let cfg = app.backend.config();
    let printers = app.backend.health_all().await;
    let llm = app.backend.probe_llm().await;
    let evidence = json!({
        "instructions_bytes": pl_diagnose::instructions(&cfg).len(),
        "catalog_settings": pl_orca::catalog().len(),
        "samples": cfg.llm.samples,
        "images": cfg.llm.send_images,
        "schema": cfg.llm.json_schema,
    });
    Json(json!({
        "printers": printers.iter().map(health_json).collect::<Vec<_>>(),
        "llm": {
            "url": cfg.llm.responses_url(),
            "model": cfg.llm.model,
            "key_configured": cfg.llm.api_key.is_some(),
            "models": llm.as_ref().ok(),
            "error": llm.as_ref().err(),
        },
        "prompt": evidence,
        "record": kept_in(&cfg),
    }))
}

// ---------------------------------------------------------------------------
// Console: settings, history, connection tests
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct HistoryQuery {
    /// How many jobs to return. Default 5: the question is "which of my last few
    /// prints is this?", not "show me the archive".
    #[serde(default)]
    limit: Option<usize>,
    /// Cursor for "load more".
    #[serde(default)]
    offset: Option<usize>,
    /// Substring filter on the filename.
    #[serde(default)]
    q: Option<String>,
}

async fn history_route<B: Backend>(
    State(app): State<App<B>>,
    Path(name): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<Value>, Error> {
    let limit = q.limit.unwrap_or(5).clamp(1, 50);
    let offset = q.offset.unwrap_or(0);
    Ok(Json(app.backend.history(&name, limit, offset, q.q).await?))
}

async fn settings_route<B: Backend>(State(app): State<App<B>>) -> Json<Value> {
    Json(app.backend.settings())
}

/// What the console may send. Absent fields are left alone; `api_key: ""` clears.
pub type SettingsPatch = Overlay;

async fn settings_put<B: Backend>(
    State(app): State<App<B>>,
    Json(patch): Json<SettingsPatch>,
) -> Result<Json<Value>, Error> {
    Ok(Json(app.backend.save_settings(patch)?))
}

async fn settings_reset<B: Backend>(State(app): State<App<B>>) -> Result<Json<Value>, Error> {
    Ok(Json(app.backend.reset_settings()?))
}

#[derive(Deserialize)]
struct PrinterTest {
    url: String,
    #[serde(default)]
    api_key: Option<String>,
}

async fn test_printer_route<B: Backend>(
    State(app): State<App<B>>,
    Json(body): Json<PrinterTest>,
) -> Json<Value> {
    Json(app.backend.test_printer(&body.url, body.api_key).await)
}

#[derive(Deserialize)]
struct LlmTest {
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

async fn test_llm_route<B: Backend>(
    State(app): State<App<B>>,
    Json(body): Json<LlmTest>,
) -> Json<Value> {
    Json(
        app.backend
            .test_llm(&body.base_url, body.api_key, body.model)
            .await,
    )
}

// ---------------------------------------------------------------------------
// The one that costs money
// ---------------------------------------------------------------------------

/// A photo as the browser sends it: base64 in JSON. Simple, and identical to
/// what the CLI builds from a file on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageJson {
    /// Original name, for the report.
    pub name: String,
    /// MIME type as claimed by the browser; re-sniffed before use.
    #[serde(default)]
    pub media_type: Option<String>,
    /// Base64 payload, no `data:` prefix.
    pub data: String,
}

/// The diagnose request body.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnoseRequest {
    /// Config printer name.
    #[serde(default)]
    pub printer: Option<String>,
    /// File to pull from that printer.
    #[serde(default)]
    pub filename: Option<String>,
    /// Free text from the operator.
    #[serde(default)]
    pub notes: Option<String>,
    /// A program sent in the request instead of pulled from a printer, for
    /// scripting: `curl -d '{"gcode": "...", ...}'`. The `upload` route takes
    /// the same thing as a `gcode` form field.
    #[serde(default)]
    pub gcode: Option<String>,
    /// Photos.
    #[serde(default)]
    pub images: Vec<ImageJson>,
    /// The job the photos came from, when the picker was used. Sent back
    /// verbatim into the evidence, which is what makes a report auditable later.
    #[serde(default)]
    pub source: Option<PrintSource>,
}

impl DiagnoseRequest {
    /// Convert into an [`Ask`], re-sniffing every image's real type and refusing
    /// anything that is not a picture or is too big.
    ///
    /// The browser's declared MIME type is ignored on purpose: it is trivially
    /// wrong (Safari and HEIC, for one) and the model endpoint will reject a
    /// wrong `data:` type with an unhelpful 400.
    pub fn into_ask(self, cfg: &Config) -> Result<Ask, Error> {
        if self.images.len() > cfg.web.max_images {
            return Err(Error::BadRequest(format!(
                "{} images is more than the {} allowed",
                self.images.len(),
                cfg.web.max_images
            )));
        }
        let mut images = Vec::new();
        for img in self.images {
            // Accept both a bare payload and a full `data:image/jpeg;base64,` URL.
            let payload = match img.data.split_once(',') {
                Some((_, rest)) if img.data.starts_with("data:") => rest,
                _ => &img.data,
            };
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(payload.trim())
                .map_err(|e| Error::BadRequest(format!("{}: not base64 ({e})", img.name)))?;
            let media = sniff(&bytes).ok_or_else(|| {
                Error::BadRequest(format!(
                    "{} is not a JPEG, PNG, WebP or GIF I recognise",
                    img.name
                ))
            })?;
            if bytes.len() > cfg.web.max_image_bytes {
                return Err(Error::BadRequest(format!(
                    "{} is {:.1} MiB; the limit is {:.0} MiB",
                    img.name,
                    bytes.len() as f64 / 1048576.0,
                    cfg.web.max_image_bytes as f64 / 1048576.0
                )));
            }
            images.push(Image {
                name: img.name,
                media_type: media.to_string(),
                base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            });
        }
        Ok(Ask {
            printer: self.printer,
            filename: self.filename,
            program: self.gcode,
            notes: self.notes,
            images,
            source: self.source,
        })
    }
}

/// Magic-byte sniff for the four formats a phone camera or a screenshot produces.
#[must_use]
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    let head = &bytes[..bytes.len().min(16)];
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn diagnose<B: Backend>(
    State(app): State<App<B>>,
    Json(body): Json<DiagnoseRequest>,
) -> Result<Json<Value>, Error> {
    let cfg = app.backend.config();
    let ask = body.into_ask(&cfg)?;
    not_ready(&cfg, &ask)?;
    let _slot = app.slot()?;
    let report = app.backend.diagnose(&ask, &|_| {}).await?.to_json();
    app.jobs().remember(report.clone());
    Ok(Json(report))
}

/// Start a diagnosis and answer at once with a job to ask about.
///
/// The same request as [`diagnose`], and refused for the same reasons before
/// anything is spent. What differs is that the work goes on after the answer:
/// a page whose connection drops, or whose phone locks, asks for the job again
/// when it is back. See [`jobs`].
async fn job_start<B: Backend>(
    State(app): State<App<B>>,
    Json(body): Json<DiagnoseRequest>,
) -> Result<Response, Error> {
    let cfg = app.backend.config();
    let ask = body.into_ask(&cfg)?;
    not_ready(&cfg, &ask)?;
    let slot = app.slot()?;
    let id = app.jobs().start(
        ask.printer.clone(),
        ask.filename.clone(),
        cfg.llm.samples.max(1),
    );

    let (backend, store, job) = (Arc::clone(&app.backend), Arc::clone(&app.jobs), id.clone());
    let work = tokio::spawn(async move {
        let lock = || {
            store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let on = |stage: Stage| lock().stage(&job, stage);
        let outcome = match backend.diagnose(&ask, &on).await {
            Ok(report) => Outcome::Done(report.to_json()),
            Err(e) => {
                let (status, error) = Error::Diagnose(e).parts();
                Outcome::Failed {
                    status: status.as_u16(),
                    error,
                }
            }
        };
        // The place is free before the job says it has ended, so whoever sees
        // "done" can start the next one. A run that panics gives it back when
        // this task is dropped.
        drop(slot);
        lock().finish(&job, outcome);
    });
    // A run that dies must say so. Left as "running", the page waits for ever.
    let (store, job) = (Arc::clone(&app.jobs), id.clone());
    tokio::spawn(async move {
        if let Err(e) = work.await {
            tracing::warn!(error = %e, "a diagnosis stopped without an answer");
            store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finish(
                    &job,
                    Outcome::Failed {
                        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                        error: "the run stopped unexpectedly; the service log has the reason"
                            .into(),
                    },
                );
        }
    });

    let seen = app.jobs().get(&id).map_or_else(
        || json!({"id": id, "status": "running"}),
        jobs::Job::to_json,
    );
    Ok((StatusCode::ACCEPTED, Json(seen)).into_response())
}

/// Where a job has got to, and its report once it is done.
async fn job_get<B: Backend>(
    State(app): State<App<B>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    app.jobs()
        .get(&id)
        .map(|job| Json(job.to_json()))
        .ok_or_else(|| {
            Error::NotFound(format!(
                "no run {id:?}: it finished long ago, or the service has restarted since"
            ))
        })
}

/// Most reports one request lists or deletes.
const REPORTS_AT_ONCE: usize = 100;

#[derive(Deserialize)]
struct ReportsQuery {
    /// How many reports to list. Default 10, at most [`REPORTS_AT_ONCE`].
    #[serde(default)]
    limit: Option<usize>,
    /// How many to pass over: the ones already shown.
    #[serde(default)]
    offset: Option<usize>,
    /// Words that must all appear, or a date.
    #[serde(default)]
    q: Option<String>,
    /// Only this printer's. Given and empty: the ones made with no printer.
    #[serde(default)]
    printer: Option<String>,
    /// The reader's clock, minutes east of UTC, for a date in `q`.
    #[serde(default)]
    tz: Option<i64>,
}

/// The kept reports, newest first: searched, filtered, a page at a time.
async fn reports_route<B: Backend>(
    State(app): State<App<B>>,
    Query(q): Query<ReportsQuery>,
) -> Result<Json<Value>, Error> {
    let q = ReportQuery {
        text: q.q.unwrap_or_default().chars().take(200).collect(),
        printer: q.printer,
        utc_offset_minutes: q.tz.unwrap_or(0).clamp(-14 * 60, 14 * 60),
        limit: q.limit.unwrap_or(10).clamp(1, REPORTS_AT_ONCE),
        offset: q.offset.unwrap_or(0),
    };
    let (backend, asked) = (Arc::clone(&app.backend), q.clone());
    let page = match off_thread(move || backend.reports(&asked)).await? {
        Some(page) => page?,
        None => store::page_of(&app.jobs().reports(), &q),
    };
    let mut v = page.to_json(&q);
    v["recording"] = json!(kept_in(&app.backend.config()));
    Ok(Json(v))
}

/// Run something that reads or writes the disk where it holds nobody up.
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Record(format!("the report store stopped: {e}")))
}

/// Delete these from the disk and from memory; the ids that were there.
async fn delete_everywhere<B: Backend>(
    app: &App<B>,
    ids: Vec<String>,
) -> Result<Vec<String>, Error> {
    let (backend, asked) = (Arc::clone(&app.backend), ids.clone());
    let mut gone = off_thread(move || backend.delete_reports(&asked)).await??;
    let mut jobs = app.jobs();
    for id in ids {
        if jobs.forget(&id) && !gone.contains(&id) {
            gone.push(id);
        }
    }
    Ok(gone)
}

async fn report_delete<B: Backend>(
    State(app): State<App<B>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let gone = delete_everywhere(&app, vec![id.clone()]).await?;
    if gone.is_empty() {
        return Err(Error::NotFound(format!("no report {id:?} in the record")));
    }
    Ok(Json(json!({ "deleted": gone })))
}

#[derive(Deserialize)]
struct DeleteRequest {
    ids: Vec<String>,
}

/// Delete several. Named one by one: there is no "delete whatever matches",
/// because what matches can change between looking and pressing.
async fn reports_delete<B: Backend>(
    State(app): State<App<B>>,
    Json(body): Json<DeleteRequest>,
) -> Result<Json<Value>, Error> {
    if body.ids.is_empty() || body.ids.len() > REPORTS_AT_ONCE {
        return Err(Error::BadRequest(format!(
            "name 1 to {REPORTS_AT_ONCE} reports to delete"
        )));
    }
    Ok(Json(
        json!({ "deleted": delete_everywhere(&app, body.ids).await? }),
    ))
}

/// One run, as the diagnose route returned it.
async fn report_route<B: Backend>(
    State(app): State<App<B>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let held = app.jobs().report(&id).cloned();
    let found = match held {
        Some(report) => Some(report),
        None => {
            let (backend, id) = (Arc::clone(&app.backend), id.clone());
            off_thread(move || backend.report(&id)).await?
        }
    };
    found
        .map(Json)
        .ok_or_else(|| Error::NotFound(format!("no report {id:?} in the record")))
}

/// Refuse a diagnosis that cannot work yet, in the same words the startup log
/// used. Naming settings is the point: this state is fixable from the page the
/// caller is already looking at.
fn not_ready(cfg: &pl_config::Config, ask: &Ask) -> Result<(), Error> {
    if cfg.llm.base_url.trim().is_empty() || cfg.llm.model.trim().is_empty() {
        return Err(Error::Setup(
            "no model endpoint configured — open settings, set the base URL and the model, and save"
                .into(),
        ));
    }
    // A program handed over directly needs no fleet at all.
    if ask.program.as_deref().unwrap_or("").trim().is_empty() && cfg.printers.is_empty() {
        return Err(Error::Setup(
            "no printers configured — add one under settings, or send the G-code text itself"
                .into(),
        ));
    }
    Ok(())
}

/// The same thing over `multipart/form-data`, because `curl -F` is how people
/// script this from a shell and how a Klipper macro could file a report.
async fn diagnose_upload<B: Backend>(
    State(app): State<App<B>>,
    mut form: Multipart,
) -> Result<Json<Value>, Error> {
    let cfg = app.backend.config().clone();
    let mut printer = None;
    let mut filename = None;
    let mut notes = None;
    let mut program = None;
    let mut images: Vec<Image> = Vec::new();
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| Error::BadRequest(format!("unreadable form: {e}")))?
    {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "printer" => printer = field.text().await.ok(),
            "filename" => filename = field.text().await.ok(),
            "notes" => notes = field.text().await.ok(),
            "gcode" => program = field.text().await.ok(),
            "images" | "image" => {
                let file_name = field.file_name().unwrap_or("photo").to_string();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| Error::BadRequest(format!("read {file_name}: {e}")))?;
                if bytes.len() > cfg.web.max_image_bytes {
                    return Err(Error::BadRequest(format!(
                        "{file_name} is over the {} MiB image limit",
                        (cfg.web.max_image_bytes as f64 / 1048576.0).round()
                    )));
                }
                let media = sniff(&bytes).ok_or_else(|| {
                    Error::BadRequest(format!("{file_name} is not a recognizable image"))
                })?;
                images.push(Image::from_bytes(&file_name, media, &bytes));
            }
            other => {
                return Err(Error::BadRequest(format!(
                    "unexpected field {other:?}; expected printer, filename, notes, gcode or images"
                )));
            }
        }
    }
    if images.len() > cfg.web.max_images {
        return Err(Error::BadRequest(format!(
            "{} images is more than the {} allowed",
            images.len(),
            cfg.web.max_images
        )));
    }
    let ask = Ask {
        printer,
        filename,
        program,
        notes,
        images,
        source: None,
    };
    not_ready(&cfg, &ask)?;
    let _slot = app.slot()?;
    let report = app.backend.diagnose(&ask, &|_| {}).await?.to_json();
    app.jobs().remember(report.clone());
    Ok(Json(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pl_config::same_address;

    #[test]
    fn images_are_identified_by_bytes_not_by_claims() {
        assert_eq!(sniff(&[0xff, 0xd8, 0xff, 0xe0, 0, 0]), Some("image/jpeg"));
        assert_eq!(
            sniff(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0]),
            Some("image/png")
        );
        let mut webp = b"RIFFxxxxWEBPvp8 ".to_vec();
        webp[4] = b'\x10';
        assert_eq!(sniff(&webp), Some("image/webp"));
        assert_eq!(sniff(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff(b"%PDF-1.4"), None);
        assert_eq!(sniff(b""), None, "an empty upload is not an image");
        assert_eq!(sniff(b"gcode text"), None);
    }

    #[test]
    fn a_data_url_prefix_is_tolerated() {
        let cfg = Config::from_json(
            r#"{
                "printers":[{"name":"a","url":"http://h"}],
                "llm":{"base_url":"http://l/v1","model":"m"}
            }"#,
            "test",
        )
        .unwrap();
        let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        for data in [b64.clone(), format!("data:image/png;base64,{b64}")] {
            let ask = DiagnoseRequest {
                source: None,
                printer: Some("a".into()),
                filename: Some("x.gcode".into()),
                notes: None,
                gcode: None,
                images: vec![ImageJson {
                    name: "shot.png".into(),
                    media_type: Some("image/png".into()),
                    data,
                }],
            }
            .into_ask(&cfg)
            .expect("decodes");
            assert_eq!(ask.images.len(), 1);
            assert_eq!(ask.images[0].media_type, "image/png");
        }
    }

    #[test]
    fn a_non_image_or_an_oversized_one_is_a_400() {
        let cfg = Config::from_json(
            r#"{
                "printers":[{"name":"a","url":"http://h"}],
                "llm":{"base_url":"http://l/v1","model":"m"},
                "web":{"max_images":1,"max_image_bytes":65536}
            }"#,
            "test",
        )
        .unwrap();
        let not_image = DiagnoseRequest {
            printer: Some("a".into()),
            images: vec![ImageJson {
                name: "invoice.pdf".into(),
                media_type: Some("image/jpeg".into()),
                data: base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fake"),
            }],
            ..Default::default()
        };
        let err = not_image.into_ask(&cfg).unwrap_err();
        let (status, msg) = err.parts();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("invoice.pdf"), "{msg}");

        let too_many = DiagnoseRequest {
            source: None,
            images: vec![
                ImageJson {
                    name: "a.jpg".into(),
                    media_type: None,
                    data: base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff]),
                },
                ImageJson {
                    name: "b.jpg".into(),
                    media_type: None,
                    data: base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff]),
                },
            ],
            ..Default::default()
        };
        assert!(too_many
            .into_ask(&cfg)
            .unwrap_err()
            .to_string()
            .contains("more than the 1"));
    }

    #[test]
    fn a_saved_key_is_only_for_the_address_it_was_saved_for() {
        assert!(same_address(
            "http://10.0.0.5:7125",
            "http://10.0.0.5:7125/"
        ));
        assert!(same_address(
            " http://Voron.local:7125 ",
            "http://voron.local:7125"
        ));
        assert!(!same_address(
            "http://10.0.0.5:7125",
            "http://10.0.0.6:7125"
        ));
        assert!(!same_address(
            "http://10.0.0.5:7125",
            "http://10.0.0.5:7126"
        ));
        assert!(!same_address("", ""), "nothing saved matches nothing typed");
    }

    #[test]
    fn error_messages_route_to_useful_status_codes() {
        let down = Error::Printer(pl_printers::Error::Offline {
            printer: "voron".into(),
            url: "http://10.0.0.5:7125".into(),
            reason: "connection refused".into(),
        });
        assert_eq!(down.parts().0, StatusCode::BAD_GATEWAY);
        assert!(down.parts().1.contains("not reachable"), "{}", down);

        let missing = Error::Diagnose(pl_diagnose::Error::UnknownPrinter {
            name: "x".into(),
            configured: vec!["voron".into()],
        });
        assert_eq!(missing.parts().0, StatusCode::BAD_REQUEST);
        assert!(missing.parts().1.contains("voron"));

        let forbidden = Error::Forbidden("read-only printer".into());
        assert_eq!(forbidden.parts().0, StatusCode::FORBIDDEN);
    }
}
