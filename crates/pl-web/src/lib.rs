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
//! file list and start your printer if you let it. Keep it on your network, or
//! put a reverse proxy with auth in front of it — the docs show the compose
//! settings for both.

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use pl_config::Config;
use pl_diagnose::{Ask, Engine, Image, Report};
use pl_llm::ResponsesApi;
use pl_printers::{GcodeFile, Health};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

/// The page, the script, the stylesheet — embedded, so the release binary is the
/// entire deployment artifact.
const INDEX: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const STYLE: &str = include_str!("../static/style.css");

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
pub trait Backend: Send + Sync + 'static {
    /// Run one diagnosis.
    fn diagnose<'a>(
        &'a self,
        ask: &'a Ask,
    ) -> impl std::future::Future<Output = Result<Report, pl_diagnose::Error>> + Send;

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

    /// Start a job, if that printer allows it.
    fn start<'a>(
        &'a self,
        name: &'a str,
        filename: &'a str,
    ) -> impl std::future::Future<Output = Result<Value, Error>> + Send;

    /// The model endpoint, as reported by `GET /models`, for the doctor page.
    fn probe_llm(&self) -> impl std::future::Future<Output = Result<Value, String>> + Send;

    /// Where to write records, and the config for the UI.
    fn config(&self) -> &Config;
}

/// The production backend: real HTTP to Moonraker, real HTTP to the model.
pub struct Live {
    /// Loaded configuration.
    pub cfg: Config,
    /// Shared Moonraker transport.
    pub moonraker: pl_printers::Http,
    /// The engine that does the actual work.
    pub engine: Engine<pl_printers::Http, ResponsesApi>,
}

impl Live {
    /// Build the live backend from a validated config.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        let moonraker = pl_printers::Http::new(std::time::Duration::from_secs(30));
        let llm = ResponsesApi::new(cfg.llm.clone());
        let engine = Engine {
            cfg: cfg.clone(),
            moonraker: moonraker.clone(),
            llm,
        };
        Self {
            cfg,
            moonraker,
            engine,
        }
    }

    fn printer(&self, name: &str) -> Result<&pl_config::Printer, Error> {
        self.cfg.printer(name).ok_or_else(|| {
            Error::NotFound(format!(
                "no printer {name:?}; configured: {}",
                self.cfg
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
    async fn diagnose(&self, ask: &Ask) -> Result<Report, pl_diagnose::Error> {
        let report = self.engine.diagnose(ask).await?;
        // A failed record must not cost the user their answer.
        if let Err(e) = pl_diagnose::record_to_disk(&self.cfg, &report, &ask.images) {
            tracing::warn!(error = %e, "could not append to the diagnosis record");
        }
        Ok(report)
    }

    async fn health_one(&self, name: &str) -> Result<Health, Error> {
        let printer = self.printer(name)?;
        Ok(pl_printers::health(&self.moonraker, printer).await)
    }

    async fn health_all(&self) -> Vec<Health> {
        let mut out = Vec::new();
        for p in &self.cfg.printers {
            out.push(pl_printers::health(&self.moonraker, p).await);
        }
        out
    }

    async fn files(&self, name: &str) -> Result<Vec<GcodeFile>, Error> {
        let printer = self.printer(name)?;
        Ok(pl_printers::list_gcodes(&self.moonraker, printer).await)
    }

    async fn start(&self, name: &str, filename: &str) -> Result<Value, Error> {
        let printer = self.printer(name)?;
        Ok(pl_printers::start_print(&self.moonraker, printer, filename).await?)
    }

    async fn probe_llm(&self) -> Result<Value, String> {
        let url = self.cfg.llm.models_url();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        let mut req = client.get(&url);
        if let Some(key) = self.cfg.llm.api_key.as_deref() {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(|e| format!("{url}: {e}"))?;
        let status = resp.status();
        let body = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!(
                "{url} returned {status}: {}",
                &body[..body.len().min(200)]
            ));
        }
        let parsed: Value = serde_json::from_str(&body).map_err(|e| format!("{url}: {e}"))?;
        Ok(parsed.get("data").cloned().unwrap_or(parsed))
    }

    fn config(&self) -> &Config {
        &self.cfg
    }
}

/// Shared handler state. Cloning is cheap: one `Arc` bump per request.
pub struct App<B: Backend> {
    backend: std::sync::Arc<B>,
}

impl<B: Backend> Clone for App<B> {
    fn clone(&self) -> Self {
        Self {
            backend: std::sync::Arc::clone(&self.backend),
        }
    }
}

impl<B: Backend> App<B> {
    /// Wrap a backend for the router.
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self {
            backend: std::sync::Arc::new(backend),
        }
    }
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
        .route("/healthz", get(healthz))
        .route("/api/config", get(config_route))
        .route("/api/catalog", get(catalog_route))
        .route("/api/printers", get(printers))
        .route("/api/printers/{name}/files", get(files))
        .route("/api/printers/{name}/start", post(start))
        .route("/api/doctor", get(doctor))
        .route("/api/diagnose", post(diagnose))
        .route("/api/diagnose/upload", post(diagnose_upload))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(limit))
        .with_state(app)
}

/// Start the server and run until the process is stopped.
pub async fn serve<B: Backend>(app: App<B>) -> Result<(), std::io::Error> {
    let bind = app.backend.config().web.bind.clone();
    let router = router(app);
    let listener = tokio::net::TcpListener::bind(&bind).await?;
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

async fn index() -> Html<&'static str> {
    Html(INDEX)
}

async fn app_js() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
        .into_response()
}

async fn style() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], STYLE).into_response()
}

async fn not_found() -> Response {
    Error::NotFound("no such route".into()).into_response()
}

// ---------------------------------------------------------------------------
// Read-only API
// ---------------------------------------------------------------------------

async fn healthz<B: Backend>(State(app): State<App<B>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "printers": app.backend.config().printers.len(),
        "model": app.backend.config().llm.model,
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
        "recording": cfg.web.record_path,
    }))
}

/// The setting catalog, so the UI (and a curious human) can see exactly which
/// names the model was allowed to use.
async fn catalog_route() -> Json<Value> {
    Json(serde_json::to_value(pl_orca::catalog()).unwrap_or_else(|_| json!([])))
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
    let printer = app
        .backend
        .config()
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
        "instructions_bytes": pl_diagnose::instructions(cfg).len(),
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
        "record": cfg.web.record_path,
    }))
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
    let ask = body.into_ask(cfg)?;
    let report = app.backend.diagnose(&ask).await?;
    Ok(Json(report.to_json()))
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
    let report = app
        .backend
        .diagnose(&Ask {
            printer,
            filename,
            program,
            notes,
            images,
        })
        .await?;
    Ok(Json(report.to_json()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
