//! The HTTP surface, driven through the router with a fake backend.
//!
//! No printer, no model, no ports: each test sends one request through
//! `tower::ServiceExt::oneshot` and asserts on status codes, content types and
//! JSON — which is what a browser or a `curl` in a Klipper macro actually
//! depends on.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use http_body_util::BodyExt;
use pl_config::Registry;
use pl_config::{Config, Web};
use pl_diagnose::{aggregate, Ask, Cause, Diagnosis, RawChange, Report, Suggestion};
use pl_printers::{GcodeFile, Health};
use pl_web::{App, Backend, DiagnoseRequest, Live};
use serde_json::{json, Value};
use std::sync::Mutex;

/// Holds back a diagnosis asked for with the notes "wait" until it is opened.
struct Gate(tokio::sync::Semaphore);

impl Default for Gate {
    fn default() -> Self {
        Self(tokio::sync::Semaphore::new(0))
    }
}

/// A backend that answers from constants and records what it was asked.
#[derive(Default)]
struct Fake {
    calls: std::sync::Arc<Mutex<Vec<String>>>,
    last_ask: std::sync::Arc<Mutex<Option<Ask>>>,
    cfg: Option<Config>,
    gate: std::sync::Arc<Gate>,
}

impl Fake {
    fn with_cfg(mut self, cfg: Config) -> Self {
        self.cfg = Some(cfg);
        self
    }

    fn asked(&self, what: &str) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(what.to_string());
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn cfg(&self) -> &Config {
        self.cfg.as_ref().expect("fake built with a config")
    }

    fn ask(&self) -> Option<Ask> {
        self.last_ask
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Clone for Fake {
    fn clone(&self) -> Self {
        Self {
            calls: std::sync::Arc::clone(&self.calls),
            last_ask: std::sync::Arc::clone(&self.last_ask),
            cfg: self.cfg.clone(),
            gate: std::sync::Arc::clone(&self.gate),
        }
    }
}

fn diagnosis() -> Diagnosis {
    let s = Suggestion {
        summary: "Outer walls are starved.".into(),
        causes: vec![
            Cause {
                fault: "under_extrusion".into(),
                param: Some("flow".into()),
                confidence: 0.7,
                evidence: Some("flow digest".into()),
                metric: "line_width_mm".into(),
                prediction: Some(0.33),
                ..Default::default()
            },
            Cause {
                // A second cause that disagrees about the same metric. One cause can
                // never be separated from anything, so the test ranking would be
                // empty and this file would not be exercising that path.
                fault: "over_extrusion".into(),
                param: Some("flow".into()),
                confidence: 0.25,
                evidence: Some("glossy top skin".into()),
                metric: "line_width_mm".into(),
                prediction: Some(0.47),
                ..Default::default()
            },
        ],
        changes: vec![RawChange {
            setting: "filament_flow_ratio".into(),
            direction: Some("up".into()),
            value: Some(json!(1.02)),
            current: Some(json!(1.0)),
            why: Some("measured width under nominal".into()),
            confidence: Some(0.7),
            order: Some(1),
        }],
        cannot_tell_apart: vec!["under_extrusion vs over_extrusion".into()],
        measurements_needed: vec!["line width, mm".into()],
        ..Default::default()
    };
    aggregate(std::slice::from_ref(&s), 1)
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pl-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn job(job_id: &str, filename: &str, status: &str, duration: f64, message: Option<&str>) -> Value {
    json!({
        "job_id": job_id,
        "filename": filename,
        "status": status,
        "exists": true,
        "start_time": 1_766_000_000.0,
        "end_time": 1_766_000_000.0 + duration,
        "print_duration": duration,
        "total_duration": duration + 60.0,
        "filament_mm": 1234.0,
        "layer_height": 0.2,
        "first_layer_height": 0.24,
        "layer_count": 214.0,
        "object_height": 43.0,
        "message": message,
    })
}

fn file(filename: &str, size: u64, slicer: &str) -> GcodeFile {
    GcodeFile {
        filename: filename.into(),
        modified: 1_766_000_000.0,
        size,
        slicer: if slicer.is_empty() {
            None
        } else {
            Some(slicer.into())
        },
        slicer_version: None,
        estimated_time: 3600.0,
        filament_total: 1234.0,
        layer_height: 0.2,
        first_layer_height: 0.24,
        object_height: 43.0,
        nozzle_diameter: vec![0.4],
    }
}

impl Backend for Fake {
    async fn diagnose(
        &self,
        ask: &Ask,
        on: pl_diagnose::OnStage<'_>,
    ) -> Result<Report, pl_diagnose::Error> {
        self.asked("diagnose");
        on(pl_diagnose::Stage::Asking { sample: 1, of: 1 });
        if ask.notes.as_deref() == Some("wait") {
            // A model that is taking its time.
            let _ = self.gate.0.acquire().await;
        }
        if ask.notes.as_deref() == Some("fail") {
            return Err(pl_diagnose::Error::Model {
                ok: 0,
                n: 1,
                first: "connection refused".into(),
            });
        }
        *self
            .last_ask
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ask.clone());
        let d = diagnosis();
        Ok(Report {
            id: "diag-test".into(),
            created_at: "2026-12-21T00:00:00Z".into(),
            model_seconds: 4.2,
            model: "scripted".into(),
            printer: ask.printer.clone(),
            file: ask.filename.clone(),
            evidence: json!({"image_count": ask.images.len(), "file": {"layers": 12}}),
            recommended_tests: pl_diagnose::recommend_tests(&d.causes),
            diagnosis: d,
            warnings: vec!["one sample".into()],
        })
    }

    async fn health_one(&self, name: &str) -> Result<Health, pl_web::Error> {
        self.asked("health");
        Ok(Health {
            name: name.into(),
            label: name.into(),
            moonraker: true,
            klippy_state: "ready".into(),
            failed_components: vec![],
            state_message: None,
            problem: None,
        })
    }

    async fn health_all(&self) -> Vec<Health> {
        self.asked("health_all");
        vec![
            Health {
                name: "voron".into(),
                label: "Voron 2.4".into(),
                moonraker: true,
                klippy_state: "ready".into(),
                failed_components: vec![],
                state_message: None,
                problem: None,
            },
            Health {
                name: "mini".into(),
                label: "Mini".into(),
                moonraker: false,
                klippy_state: "unknown".into(),
                failed_components: vec![],
                state_message: None,
                problem: Some("printer mini is not reachable at http://10.0.0.6:7125".into()),
            },
        ]
    }

    async fn files(&self, _name: &str) -> Result<Vec<GcodeFile>, pl_web::Error> {
        self.asked("files");
        Ok(vec![
            file("benchy.gcode", 1 << 20, "OrcaSlicer"),
            file("tests/line_width_strip.gcode", 4096, "OrcaSlicer"),
            file("notes.txt", 10, ""),
        ])
    }

    async fn start(&self, name: &str, filename: &str) -> Result<Value, pl_web::Error> {
        self.asked("start");
        Ok(json!({"started": filename, "printer": name}))
    }

    async fn probe_llm(&self) -> Result<Value, String> {
        self.asked("probe_llm");
        Ok(json!([{"id": "qwen-vl"}]))
    }

    async fn history(
        &self,
        name: &str,
        limit: usize,
        offset: usize,
        needle: Option<String>,
    ) -> Result<Value, pl_web::Error> {
        self.asked("history");
        let all = || {
            vec![
                job(
                    "job_3",
                    "benchy.gcode",
                    "error",
                    600.0,
                    Some("Move out of range"),
                ),
                job("job_2", "tests/strip.gcode", "completed", 180.0, None),
                job("job_1", "old.gcode", "cancelled", 30.0, None),
            ]
        };
        // Mirrors the real handler's two response shapes, including `query` on a
        // filtered request: a fake that lies about the contract tests nothing.
        if let Some(q) = needle.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            let needle = q.to_lowercase();
            let hits: Vec<Value> = all()
                .into_iter()
                .filter(|j| {
                    j["filename"]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&needle)
                })
                .collect();
            return Ok(json!({
                "printer": name,
                "query": q,
                "total": hits.len(),
                "offset": 0,
                "jobs": hits,
                "searched": 200,
            }));
        }
        let jobs: Vec<Value> = all().into_iter().skip(offset).take(limit).collect();
        Ok(json!({"printer": name, "total": 3, "offset": offset, "jobs": jobs}))
    }

    async fn test_printer(&self, url: &str, _api_key: Option<String>) -> Value {
        self.asked("test_printer");
        json!({"name": "probe", "ok": !url.contains("bad"), "url": url, "gcode_files": 4})
    }

    async fn test_llm(
        &self,
        base_url: &str,
        _api_key: Option<String>,
        model: Option<String>,
    ) -> Value {
        self.asked("test_llm");
        let offered = model.as_deref().is_none_or(|m| m.contains("qwen"));
        json!({
            "base_url": base_url,
            "responses_url": format!("{base_url}/responses"),
            "ok": offered,
            "models": ["qwen2.5-vl:7b"],
            "problem": if offered { Value::Null } else { json!("not offered") },
        })
    }

    fn settings(&self) -> Value {
        self.asked("settings");
        let mut v = pl_web::settings_json(self.cfg());
        v["provenance"] = json!({"llm.model": "environment"});
        v["overlay"] = json!({});
        v["overlay_path"] = json!("data/settings.json");
        v["has_saved_settings"] = json!(false);
        v
    }

    fn save_settings(&self, patch: pl_config::Overlay) -> Result<Value, pl_web::Error> {
        self.asked("save_settings");
        let mut cfg = self.cfg().clone();
        patch.apply(&mut cfg);
        cfg.validate()
            .map_err(|e| pl_web::Error::BadRequest(e.to_string()))?;
        Ok(pl_web::settings_json(&cfg))
    }

    fn reset_settings(&self) -> Result<Value, pl_web::Error> {
        self.asked("reset_settings");
        Ok(self.settings())
    }

    fn config(&self) -> Config {
        self.cfg.as_ref().expect("fake built with a config").clone()
    }
}

fn config() -> Config {
    let mut cfg = Config::from_json(
        r#"{
            "printers":[
                {"name":"voron","label":"Voron 2.4","url":"http://10.0.0.5:7125","max_volumetric_speed_mm3_s":21},
                {"name":"mini","url":"http://10.0.0.6:7125","allow_print_start":true}
            ],
            "llm":{"base_url":"http://10.0.0.9:8000/v1","model":"qwen-vl","api_key":"sk-do-not-leak","samples":3}
        }"#,
        "test",
    )
    .unwrap();
    cfg.web = Web {
        record_path: Some("data/test-diagnoses.jsonl".into()),
        ..Default::default()
    };
    cfg.validate().unwrap();
    cfg
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

fn post(path: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn app() -> App<Fake> {
    App::new(Fake::default().with_cfg(config()))
}

async fn call<B: Backend>(app: App<B>, req: Request<Body>) -> (StatusCode, String, Value) {
    let resp = tower::ServiceExt::oneshot(pl_web::router(app), req)
        .await
        .expect("the router answers");
    let status = resp.status();
    let ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = match serde_json::from_str::<Value>(&text) {
        Ok(v) => v,
        // A body that is not JSON (a page, a proxy's plain-text 502) is still
        // worth asserting on, so it comes back as a string value.
        Err(_) => Value::String(text),
    };
    (status, ct, json)
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[tokio::test]
async fn the_page_is_served_from_the_binary() {
    let (status, ct, body) = call(app(), get("/")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.starts_with("text/html"), "{ct}");
    let text = body.as_str().unwrap();
    assert!(text.contains("printlab"));
    assert!(text.contains("/app.js"), "the page must load its script");
    assert!(text.contains("diagnose"));
    assert!(
        text.contains("<textarea"),
        "notes are evidence; the field must exist"
    );

    assert!(
        text.contains("width=device-width"),
        "without a viewport a phone draws the page at desk width"
    );

    for (path, kind, needle) in [
        ("/style.css", "text/css", "--accent"),
        ("/app.js", "text/javascript", "api/diagnose"),
        ("/app.js", "text/javascript", "api/jobs"),
        ("/icon.svg", "image/svg+xml", "<svg"),
        (
            "/manifest.webmanifest",
            "application/manifest+json",
            "\"name\"",
        ),
    ] {
        let (s, ct, body) = call(app(), get(path)).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert!(ct.starts_with(kind), "{path} served as {ct}");
        // A body that is JSON comes back parsed; the rest as its text.
        let text = body
            .as_str()
            .map_or_else(|| body.to_string(), str::to_string);
        assert!(text.contains(needle), "{path} missing {needle}");
    }
}

/// The page's three files, as the binary carries them.
fn page_files() -> (String, String, String) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/static");
    let read = |name: &str| std::fs::read_to_string(format!("{dir}/{name}")).expect(name);
    (read("index.html"), read("app.js"), read("style.css"))
}

#[test]
fn the_script_only_reaches_for_elements_the_page_has() {
    let (html, js, _) = page_files();
    let mut wanted = 0;
    for piece in js.split("$(\"").skip(1) {
        let Some(end) = piece.find("\")") else {
            continue;
        };
        let id = &piece[..end];
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
            continue;
        }
        wanted += 1;
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "app.js reaches for #{id} and index.html has no such element"
        );
    }
    assert!(
        wanted > 60,
        "only {wanted} lookups found: the scan is broken"
    );
}

#[test]
fn the_page_keeps_to_what_its_content_security_policy_allows() {
    // The policy allows the page's own script and stylesheet and nothing
    // inline. Anything below would be blocked by the browser, silently, and
    // the page would be half-drawn; or it would be the way a model's words
    // became markup.
    let (html, js, _) = page_files();
    for banned in [" style=\"", "<style", "onclick=", "onload=", "javascript:"] {
        assert!(!html.contains(banned), "index.html contains {banned:?}");
    }
    assert_eq!(
        html.matches("<script").count(),
        1,
        "one script, loaded from /app.js"
    );
    assert!(html.contains("<script src=\"/app.js\"></script>"));
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "setAttribute(\"style\"",
        "eval(",
        "new Function",
    ] {
        assert!(!js.contains(banned), "app.js uses {banned}");
    }
    // Nothing is fetched from anywhere else: the page has to work on a network
    // with no way out, which is where a printer usually lives.
    let (_, _, css) = page_files();
    for outside in ["@import", "url(http", "url(\"http", "url('http", "url(//"] {
        assert!(!css.contains(outside), "style.css loads with {outside}");
    }
    for outside in ["src=\"http", "href=\"http", "src=\"//", "href=\"//"] {
        assert!(!html.contains(outside), "index.html loads with {outside}");
    }
}

#[test]
fn the_page_and_the_service_agree_on_the_words_they_share() {
    // The page leaves out the warning about answers that disagreed, because it
    // says so beside the row of votes. It knows that warning by how it begins.
    let (_, js, _) = page_files();
    assert!(
        js.contains(&format!(
            "const DISAGREED = \"{}\";",
            pl_diagnose::DISAGREED
        )),
        "app.js and pl-diagnose no longer begin that warning the same way"
    );
    // The four stages a job reports are the four the run view draws.
    for stage in ["reading", "measuring", "asking", "checking"] {
        assert!(js.contains(&format!("id: \"{stage}\"")), "no stage {stage}");
    }
}

#[test]
fn the_report_printer_filter_is_a_searchable_autocomplete() {
    let (html, js, _) = page_files();
    assert!(html.contains("id=\"reports-printer\""));
    assert!(html.contains("list=\"reports-printer-list\""));
    assert!(html.contains("<datalist id=\"reports-printer-list\">"));
    assert!(!html.contains("<select id=\"reports-printer\""));
    assert!(js.contains("reports-printer-list"));
    assert!(js.contains("data-filter"));
}
#[test]
fn the_page_is_built_for_a_phone() {
    let (html, _, css) = page_files();
    // One finger has to be able to hit every control, and iOS zooms into any
    // field whose text is under 16 px and does not zoom back out.
    assert!(css.contains("min-height: 48px"), "controls are 48 px tall");
    assert!(css.contains("env(safe-area-inset-bottom)"), "the home bar");
    assert!(css.contains("prefers-color-scheme: dark"));
    assert!(css.contains("prefers-reduced-motion: reduce"));
    assert!(
        css.contains("[hidden] {\n  display: none !important;"),
        "a rule that sets display beats the hidden attribute, and a hidden view shows"
    );
    assert!(
        !css.contains(":has("),
        "phones a few years old lack the parent selector; a chosen row would not show"
    );
    assert!(
        html.contains("capture=\"environment\""),
        "the camera button"
    );
    assert!(html.contains("rel=\"manifest\""), "add to home screen");
    for view in ["compose", "run", "report", "reports", "method", "settings"] {
        assert!(
            html.contains(&format!("id=\"view-{view}\"")),
            "no view {view}"
        );
    }
}

/// The headers of one response.
async fn headers_of<B: Backend>(app: App<B>, path: &str) -> axum::http::HeaderMap {
    tower::ServiceExt::oneshot(pl_web::router(app), get(path))
        .await
        .expect("the router answers")
        .headers()
        .clone()
}

#[tokio::test]
async fn every_response_says_what_a_browser_may_do_with_it() {
    for path in ["/", "/app.js", "/api/config", "/healthz", "/no/such/route"] {
        let headers = headers_of(app(), path).await;
        let csp = headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("default-src 'self'"), "{path}: {csp}");
        assert!(csp.contains("script-src 'self'"), "{path}: {csp}");
        assert!(!csp.contains("unsafe-inline"), "{path}: {csp}");
        assert!(!csp.contains("unsafe-eval"), "{path}: {csp}");
        assert_eq!(headers["x-content-type-options"], "nosniff", "{path}");
        assert_eq!(headers["referrer-policy"], "no-referrer", "{path}");
    }
    // An answer is about now. The page may be kept, but asked about each time.
    assert_eq!(
        headers_of(app(), "/api/config").await["cache-control"],
        "no-store"
    );
    assert_eq!(
        headers_of(app(), "/healthz").await["cache-control"],
        "no-store"
    );
    assert_eq!(headers_of(app(), "/").await["cache-control"], "no-cache");
    assert_eq!(
        headers_of(app(), "/app.js").await["cache-control"],
        "no-cache"
    );
}

/// Ask about a job until it has ended. The work is on a task of its own, so
/// the test has to give it time.
async fn ended<B: Backend>(app: &App<B>, id: &str) -> Value {
    for _ in 0..600 {
        let (status, _, job) = call(app.clone(), get(&format!("/api/jobs/{id}"))).await;
        assert_eq!(status, StatusCode::OK, "{job}");
        if job["status"] != "running" {
            return job;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("job {id} never ended");
}

#[tokio::test]
async fn a_job_outlives_the_request_that_started_it() {
    let app = app();
    let (status, _, started) = call(
        app.clone(),
        post(
            "/api/jobs",
            json!({"printer": "voron", "filename": "benchy.gcode", "notes": "left wall only"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let id = started["id"].as_str().expect("a job id").to_string();
    assert!(id.starts_with("job-"), "{id}");
    assert_eq!(started["file"], "benchy.gcode");
    assert_eq!(started["samples"], 3);

    let job = ended(&app, &id).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(
        job["stage"]["stage"], "asking",
        "the last stage it reported"
    );
    assert_eq!(job["report"]["id"], "diag-test");
    assert_eq!(job["report"]["printer"], "voron");
    assert!(job["elapsed_s"].is_number());

    // The report is now findable without the job: in the list, and by its id.
    let (_, _, list) = call(app.clone(), get("/api/reports")).await;
    let rows = list["reports"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{list}");
    assert_eq!(rows[0]["id"], "diag-test");
    assert_eq!(rows[0]["headline"], "Outer walls are starved.");
    assert_eq!(rows[0]["first_change"]["label"], "Flow ratio");
    assert_eq!(rows[0]["changes"], 1);
    assert_eq!(list["recording"], "data/test-diagnoses.db");

    let (status, _, report) = call(app.clone(), get("/api/reports/diag-test")).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["file"], "benchy.gcode");
    assert!(report["text"]
        .as_str()
        .unwrap()
        .contains("Change in OrcaSlicer"));

    let (status, _, missing) = call(app.clone(), get("/api/reports/diag-nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    let (status, _, missing) = call(app, get("/api/jobs/job-0-0")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert!(
        missing["error"].as_str().unwrap().contains("restarted"),
        "the page shows this text: {missing}"
    );
}

#[tokio::test]
async fn only_so_many_diagnoses_run_at_once_whichever_route_started_them() {
    let fake = Fake::default().with_cfg(config());
    let gate = std::sync::Arc::clone(&fake.gate);
    let app = App::new(fake);
    let slow = json!({"printer": "voron", "filename": "benchy.gcode", "notes": "wait"});
    let quick = json!({"printer": "voron", "filename": "benchy.gcode"});

    let mut ids = Vec::new();
    for _ in 0..pl_web::MAX_DIAGNOSES {
        let (status, _, job) = call(app.clone(), post("/api/jobs", slow.clone())).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        ids.push(job["id"].as_str().expect("a job id").to_string());
    }
    // One more is refused, by the job route and by the one-request route alike,
    // in words the page can show.
    for path in ["/api/jobs", "/api/diagnose"] {
        let (status, _, body) = call(app.clone(), post(path, quick.clone())).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{path}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("diagnoses are running already"),
            "{body}"
        );
    }
    // A request that could not run anyway is told why, not that it is busy.
    let not_a_photo = json!({
        "printer": "voron",
        "filename": "benchy.gcode",
        "images": [{"name": "invoice.pdf", "data": b64(b"%PDF-1.4")}]
    });
    let (status, _, body) = call(app.clone(), post("/api/jobs", not_a_photo)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // When they end there is room again, on both routes.
    gate.0.add_permits(100);
    for id in &ids {
        assert_eq!(ended(&app, id).await["status"], "done");
    }
    let (status, _, body) = call(app.clone(), post("/api/diagnose", quick.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A run that fails gives its place back too.
    for _ in 0..=pl_web::MAX_DIAGNOSES {
        let failing = json!({"printer": "voron", "filename": "benchy.gcode", "notes": "fail"});
        let (status, _, job) = call(app.clone(), post("/api/jobs", failing)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        let job = ended(&app, job["id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "failed");
    }
    let (status, _, body) = call(app, post("/api/jobs", quick)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn a_job_that_fails_keeps_the_status_and_the_reason() {
    let app = app();
    let (status, _, started) = call(
        app.clone(),
        post(
            "/api/jobs",
            json!({"printer": "voron", "filename": "benchy.gcode", "notes": "fail"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let job = ended(&app, started["id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert_eq!(
        job["http_status"], 502,
        "what the one-request route answers"
    );
    assert!(
        job["error"]
            .as_str()
            .unwrap()
            .contains("connection refused"),
        "{job}"
    );
    assert!(job.get("report").is_none());

    let (_, _, list) = call(app, get("/api/reports")).await;
    assert!(
        list["reports"].as_array().unwrap().is_empty(),
        "a failure is not a report"
    );
}

#[tokio::test]
async fn a_job_is_refused_for_the_reasons_a_diagnosis_is_and_before_it_starts() {
    let fake = Fake::default().with_cfg(config());
    let (status, _, err) = call(
        App::new(fake.clone()),
        post(
            "/api/jobs",
            json!({
                "printer": "voron",
                "filename": "benchy.gcode",
                "images": [{"name": "invoice.pdf", "data": b64(b"%PDF-1.4")}]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert!(err["error"].as_str().unwrap().contains("invoice.pdf"));

    let mut bare = config();
    bare.llm.base_url = String::new();
    bare.llm.model = String::new();
    let (status, _, err) = call(
        App::new(fake.clone().with_cfg(bare)),
        post(
            "/api/jobs",
            json!({"printer": "voron", "filename": "benchy.gcode"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{err}");
    assert!(err["error"].as_str().unwrap().contains("settings"));
    assert!(
        !fake.calls().contains(&"diagnose".to_string()),
        "nothing was spent on either: {:?}",
        fake.calls()
    );
}

#[tokio::test]
async fn a_report_from_the_one_request_route_is_listed_too() {
    let app = app();
    let (status, _, _) = call(
        app.clone(),
        post(
            "/api/diagnose",
            json!({"printer": "voron", "filename": "benchy.gcode"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, list) = call(app, get("/api/reports?limit=5")).await;
    assert_eq!(list["reports"][0]["id"], "diag-test", "{list}");
}

#[tokio::test]
async fn the_method_is_served_to_the_page_that_explains_it() {
    let (status, _, body) = call(app(), get("/api/method")).await;
    assert_eq!(status, StatusCode::OK);
    let rules = body["principles"].as_array().unwrap();
    assert_eq!(rules.len(), 12);
    for rule in rules {
        for field in ["id", "title", "rule", "example"] {
            assert!(
                rule[field].as_str().is_some_and(|t| !t.is_empty()),
                "{field} missing in {rule}"
            );
        }
        assert!(
            rule.get("brief").is_none(),
            "the model's short form is not for the page: {rule}"
        );
    }
    assert_eq!(rules[0]["id"], "numbers_first");
    assert_eq!(body["document"], "docs/DEBUGGING.md");
}

#[tokio::test]
async fn a_directory_of_page_files_replaces_the_ones_in_the_binary() {
    let dir = scratch_dir("static");
    std::fs::write(dir.join("index.html"), "<p>being worked on</p>").unwrap();
    let app = app().with_static_dir(&dir);

    let (status, ct, body) = call(app.clone(), get("/")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.starts_with("text/html"), "{ct}");
    assert_eq!(body, "<p>being worked on</p>");

    // A file the directory does not have comes from the binary, and nothing
    // but the page's own files is ever read from it.
    let (status, _, css) = call(app.clone(), get("/style.css")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(css.as_str().unwrap().contains("--accent"));
    std::fs::write(dir.join("secret.txt"), "not served").unwrap();
    let (status, _, _) = call(app, get("/secret.txt")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_demo_is_the_whole_flow_with_nothing_plugged_in() {
    use pl_web::demo::{Demo, SAMPLE_NAME};
    let app = App::new(Demo::new(std::time::Duration::ZERO));

    let (_, _, cfg) = call(app.clone(), get("/api/config")).await;
    assert_eq!(cfg["demo"], true);
    assert_eq!(cfg["ready"], true);
    assert_eq!(cfg["recording"], Value::Null, "the demo writes nothing");
    let (_, _, health) = call(app.clone(), get("/healthz")).await;
    assert_eq!(health["demo"], true);

    let (_, _, printers) = call(app.clone(), get("/api/printers")).await;
    assert_eq!(printers[0]["ok"], true);
    assert_eq!(
        printers[1]["ok"], false,
        "one printer is off, to show that state"
    );
    let (status, _, off) = call(app.clone(), get("/api/printers/mini/history")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{off}");

    let (_, _, history) = call(app.clone(), get("/api/printers/voron/history")).await;
    let newest = &history["jobs"][0];
    assert_eq!(newest["filename"], SAMPLE_NAME);
    assert_eq!(history["has_more"], true);

    let (status, _, started) = call(
        app.clone(),
        post(
            "/api/jobs",
            json!({"printer": "voron", "filename": SAMPLE_NAME, "source": newest}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let job = ended(&app, started["id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "done", "{job}");
    let report = &job["report"];

    // What the page draws, from the same code a real run goes through.
    let d = &report["diagnosis"];
    assert_eq!(d["agreement"]["usable"], 3);
    assert_eq!(d["agreement"]["votes"], 2, "the demo's answers disagree");
    let changes = d["changes"].as_array().unwrap();
    assert!(changes.len() >= 4, "{changes:?}");
    assert_eq!(changes[0]["key"], "filament_max_volumetric_speed");
    assert_eq!(changes[0]["current"], "65", "read from the file");
    assert_eq!(changes[0]["current_from"], "file");
    let retraction = changes
        .iter()
        .find(|c| c["key"] == "retraction_length")
        .expect("the change the file argues against is kept, and marked");
    assert!(retraction["caution"]
        .as_str()
        .unwrap()
        .contains("retracted"));
    assert!(retraction["runtime_script"].is_null());
    assert!(d["ruled_out"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["lever"] == "retraction_length" && r["measured"] == true));
    assert!(d["checks"].as_array().unwrap().len() >= 2);
    assert!(d["rejected"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["setting"] == "anti_ooze_mode"));

    let ev = &report["evidence"];
    assert!(ev["findings"].as_array().unwrap().len() >= 6);
    assert_eq!(ev["file"]["layers"], 40);
    assert_eq!(ev["file"]["flow"]["at_feature"], "gap_fill");
    // The analyzer's counts match the totals the file itself states, and the
    // report says that it checked.
    let check = &ev["file"]["check"];
    assert_eq!(check["agrees"], true, "{check}");
    assert_eq!(check["layers"]["slicer"], 40.0, "{check}");
    assert!(
        check["filament_mm"]["slicer"].as_f64().unwrap() > 2000.0,
        "{check}"
    );
    assert!(
        check["said"]
            .as_str()
            .unwrap()
            .starts_with("counted the same"),
        "{check}"
    );
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| !w.as_str().unwrap().starts_with(pl_diagnose::MISREAD)),
        "nothing was misread: {}",
        report["warnings"]
    );
    assert_eq!(ev["source"]["status"], "cancelled");
    assert!(
        ev["source"]["print_duration_s"].as_f64().unwrap() > 0.0,
        "the chosen print's duration reaches the evidence"
    );
    assert_eq!(ev["sliced_with"]["filament_type"], "ASA");
    assert!(!report["recommended_tests"].as_array().unwrap().is_empty());

    let (_, _, list) = call(app, get("/api/reports")).await;
    assert_eq!(list["reports"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn health_and_config_describe_the_service_without_leaking_the_key() {
    let (status, _, body) = call(app(), get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["printers"], 2);
    assert_eq!(body["model"], "qwen-vl");

    let (_, _, cfg) = call(app(), get("/api/config")).await;
    let text = cfg.to_string();
    assert!(!text.contains("sk-do-not-leak"), "the key leaked: {text}");
    assert_eq!(cfg["llm"]["samples"], 3);
    assert_eq!(cfg["llm"]["api_key_set"], true, "the UI shows 'configured'");
    assert_eq!(cfg["printers"][0]["label"], "Voron 2.4");
    assert_eq!(cfg["printers"][0]["ceiling_measured"], true);
    assert_eq!(cfg["printers"][1]["allow_print_start"], true);
    assert_eq!(cfg["limits"]["max_images"], 6);
    assert_eq!(cfg["recording"], "data/test-diagnoses.db");

    let (_, _, catalog) = call(app(), get("/api/catalog")).await;
    let keys: Vec<&str> = catalog
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"filament_flow_ratio"));
    assert!(keys.len() > 30, "a thin catalog is a toy: {}", keys.len());
}

#[tokio::test]
async fn printers_and_files_are_readable_and_searchable() {
    let (_, _, body) = call(app(), get("/api/printers")).await;
    let list = body.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["ok"], true);
    assert_eq!(list[1]["ok"], false, "an unreachable printer says so");
    assert!(list[1]["problem"]
        .as_str()
        .unwrap()
        .contains("not reachable"));

    let (status, _, body) = call(app(), get("/api/printers/voron/files")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 3);
    assert_eq!(body["files"][0]["filename"], "benchy.gcode");
    assert_eq!(body["files"][0]["size_mib"], 1.0);

    let (_, _, filtered) = call(app(), get("/api/printers/voron/files?q=strip")).await;
    assert_eq!(filtered["count"], 1, "substring filter");
    assert_eq!(
        filtered["files"][0]["filename"],
        "tests/line_width_strip.gcode"
    );

    let (status, _, body) = call(app(), get("/api/printers/ghost/files")).await;
    assert_eq!(status, StatusCode::OK, "the fake answers for any name");
    assert_eq!(body["printer"], "ghost");
}

#[tokio::test]
async fn a_diagnosis_round_trips_through_the_http_shape() {
    let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 7, 7];
    let fake = Fake::default().with_cfg(config());
    let req = post(
        "/api/diagnose",
        json!({
            "printer": "voron",
            "filename": "benchy.gcode",
            "notes": "left wall only",
            "images": [{"name": "wall.jpg", "media_type": "image/jpeg", "data": b64(&png)}]
        }),
    );
    let (status, _, report) = call(App::new(fake.clone()), req).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["printer"], "voron");
    assert_eq!(report["evidence"]["image_count"], 1);
    assert_eq!(
        report["diagnosis"]["changes"][0]["key"],
        "filament_flow_ratio"
    );
    assert!(
        report["diagnosis"]["changes"][0]["path"]
            .as_str()
            .unwrap()
            .contains("Filament"),
        "the change must say where to click"
    );
    assert!(
        report["diagnosis"]["summary"]
            .as_str()
            .unwrap()
            .contains("Unmeasured"),
        "one sample must be labelled: {}",
        report["diagnosis"]["summary"]
    );
    assert_eq!(report["recommended_tests"][0]["id"], "line_width_strip@1");
    assert!(
        report["text"]
            .as_str()
            .unwrap()
            .contains("Change in OrcaSlicer"),
        "the copy button needs something to copy"
    );

    let asked = fake.ask().expect("diagnose was called");
    assert_eq!(asked.printer.as_deref(), Some("voron"));
    assert_eq!(asked.notes.as_deref(), Some("left wall only"));
    assert_eq!(asked.images[0].media_type, "image/png", "re-sniffed");
}

#[tokio::test]
async fn uploads_are_validated_before_anything_is_spent() {
    let (status, _, err) = call(
        app(),
        post(
            "/api/diagnose",
            json!({"printer": "voron", "filename": "x.gcode",
                   "images": [{"name": "spec.pdf", "data": b64(b"%PDF-1.4 not a photo")}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err["error"].as_str().unwrap().contains("spec.pdf"));
    assert!(
        !err["error"].as_str().unwrap().contains("%PDF"),
        "the payload must not be echoed back: {err}"
    );

    // Malformed JSON is a 400 from axum, not a 500 from us.
    let req = Request::post("/api/diagnose")
        .header("content-type", "application/json")
        .body(Body::from("{oops"))
        .unwrap();
    let (status, _, _) = call(app(), req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Too many photos is refused before a single model call.
    let img = b64(&[0xff, 0xd8, 0xff]);
    let many: Vec<Value> = (0..7)
        .map(|i| json!({"name": format!("p{i}.jpg"), "data": img}))
        .collect();
    let (status, _, err) = call(
        app(),
        post(
            "/api/diagnose",
            json!({"printer": "voron", "filename": "x.gcode", "images": many}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err["error"].as_str().unwrap().contains("more than the 6"));
}

#[tokio::test]
async fn a_multipart_upload_is_the_same_request() {
    let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1];
    let boundary = "----printlabtest";
    let mut body = Vec::new();
    for (name, value) in [
        ("printer", "voron"),
        ("filename", "benchy.gcode"),
        ("notes", "from curl"),
    ] {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"images\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&png);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let req = Request::post("/api/diagnose/upload")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let (status, _, report) = call(app(), req).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["file"], "benchy.gcode");
    assert_eq!(report["evidence"]["image_count"], 1);
}

#[tokio::test]
async fn an_unexpected_multipart_field_is_rejected_not_ignored() {
    let boundary = "----plbad";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"sudo\"\r\n\r\nyes\r\n--{boundary}--\r\n"
    );
    let req = Request::post("/api/diagnose/upload")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let (status, _, err) = call(app(), req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err["error"].as_str().unwrap().contains("sudo"), "{err}");
}

#[tokio::test]
async fn starting_a_print_stays_behind_an_opt_in() {
    let (status, _, err) = call(
        app(),
        post(
            "/api/printers/voron/start",
            json!({"filename": "benchy.gcode"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        err["error"].as_str().unwrap().contains("allow_print_start"),
        "tell them the switch: {err}"
    );

    let (status, _, body) = call(
        app(),
        post(
            "/api/printers/mini/start",
            json!({"filename": "benchy.gcode"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["printer"], "mini");

    let (status, _, _) = call(
        app(),
        post("/api/printers/mini/start", json!({"filename": "   "})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an empty filename");
}

#[tokio::test]
async fn the_doctor_reports_wiring_without_calling_the_model() {
    let fake = Fake::default().with_cfg(config());
    let (status, _, body) = call(App::new(fake.clone()), get("/api/doctor")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["llm"]["url"], "http://10.0.0.9:8000/v1/responses");
    assert_eq!(body["llm"]["key_configured"], true);
    assert!(!body.to_string().contains("sk-do-not-leak"), "{body}");
    assert_eq!(body["printers"].as_array().unwrap().len(), 2);
    assert!(
        body["prompt"]["instructions_bytes"]
            .as_u64()
            .unwrap()
            .gt(&3000),
        "the catalog has to be in there: {}",
        body["prompt"]
    );
    assert!(body["prompt"]["catalog_settings"].as_u64().unwrap() > 30);
    assert_eq!(body["prompt"]["samples"], 3);
    assert_eq!(body["record"], "data/test-diagnoses.db");
    assert!(fake.calls().contains(&"probe_llm".to_string()));
}

#[tokio::test]
async fn an_unknown_route_is_json_not_html() {
    let (status, ct, body) = call(app(), get("/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(ct.starts_with("application/json"), "{ct}");
    assert!(body["error"].as_str().unwrap().contains("no such route"));
}

#[tokio::test]
async fn the_live_backend_builds_from_a_config_and_answers_without_a_network() {
    let app = App::new(Live::from_config(config()));
    let (status, _, body) = call(app, get("/api/config")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["llm"]["responses_url"],
        "http://10.0.0.9:8000/v1/responses"
    );

    let (status, _, body) = call(App::new(Live::from_config(config())), get("/api/catalog")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["key"] == "pressure_advance"));
}

#[tokio::test]
async fn an_unreachable_printer_lists_nothing_rather_than_500ing() {
    // Port 1 refuses at once, so this cannot hang the suite.
    let mut cfg = config();
    cfg.printers[0].url = "http://127.0.0.1:1".into();
    let (status, _, body) = call(
        App::new(Live::from_config(cfg)),
        get("/api/printers/voron/files"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 0, "an empty listing is honest");

    let (status, _, body) = call(
        App::new(Live::from_config(config())),
        get("/api/printers/nosuchprinter/files"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{status} {body}");
    assert!(
        body["error"].as_str().unwrap().contains("nosuchprinter"),
        "name the thing that is missing"
    );
}

#[test]
fn the_request_shape_defaults_are_sane() {
    let req: DiagnoseRequest = serde_json::from_str("{}").unwrap();
    assert!(req.printer.is_none());
    assert!(req.images.is_empty());
    assert!(req.notes.is_none());
}

// ---------------------------------------------------------------------------
// The console: settings, history, connection tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_are_readable_and_never_show_the_key() {
    let (status, _, body) = call(app(), get("/api/settings")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.to_string().contains("sk-do-not-leak"), "{body}");
    assert_eq!(body["llm"]["api_key_set"], true);
    assert_eq!(
        body["llm"]["responses_url"],
        "http://10.0.0.9:8000/v1/responses"
    );
    assert_eq!(body["printers"][0]["name"], "voron");
    assert_eq!(body["web"]["max_images"], 6);
    assert_eq!(
        body["provenance"]["llm.model"], "environment",
        "the console must say where a value comes from: {body}"
    );
    assert_eq!(body["has_saved_settings"], false);
    assert_eq!(body["overlay_path"], "data/settings.json");
}

#[tokio::test]
async fn saving_settings_from_the_console_takes_effect_at_once() {
    let dir = scratch_dir("live");
    let overlay = dir.join("settings.json");
    let env = |k: &str| -> Option<String> {
        match k {
            "PRINTLAB_PRINTERS" => Some("a=http://10.0.0.1:7125".into()),
            "PRINTLAB_LLM_BASE_URL" => Some("http://10.0.0.9:8000/v1".into()),
            "PRINTLAB_MODEL" => Some("qwen-vl".into()),
            _ => None,
        }
    };
    // One running service, saved to once, read from twice: the point is that no
    // restart is involved.
    let app = App::new(Live::new(Registry::in_memory_at(config(), overlay.clone())));

    let patch = json!({
        "printers": [
            {"name":"rider","label":"Rider 100","url":"http://10.0.0.77:7125","nozzle_mm":0.6,
             "max_volumetric_speed_mm3_s":17.5},
            {"name":"mini","url":"http://10.0.0.6:7125"}
        ],
        "llm": {"base_url":"http://10.0.0.99:11434/v1","model":"llava:34b","api_key":"sk-from-ui","samples":5}
    });
    let (status, _, saved) = call(app.clone(), post("/api/settings", patch.clone())).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["llm"]["model"], "llava:34b");
    assert_eq!(saved["printers"][0]["name"], "rider");
    assert_eq!(saved["printers"][0]["nozzle_mm"], 0.6);
    assert_eq!(saved["printers"][0]["ceiling_measured"], true);
    assert_eq!(
        saved["printers"][1]["ceiling_measured"], false,
        "the fallback is flagged"
    );
    assert_eq!(saved["has_saved_settings"], true);
    assert!(!saved.to_string().contains("sk-from-ui"), "not echoed back");

    // The boot route agrees, which is what makes the page change behaviour.
    let (_, _, boot) = call(app.clone(), get("/api/config")).await;
    assert_eq!(boot["llm"]["model"], "llava:34b");
    assert_eq!(boot["printers"][0]["label"], "Rider 100");

    // And the file it wrote would drive the next process exactly the same way.
    let reloaded = Registry::load(None, &overlay, env).unwrap();
    assert_eq!(reloaded.config.llm.model, "llava:34b");
    assert_eq!(reloaded.config.printers[0].name, "rider");
    assert_eq!(reloaded.config.llm.api_key.as_deref(), Some("sk-from-ui"));
    assert_eq!(reloaded.source("llm.model"), pl_config::Source::Ui);
    assert_eq!(
        reloaded.source("web.record_path"),
        pl_config::Source::Default
    );
    // The file holds a key, so it must not be world-readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&overlay).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "settings file mode is {mode:#o}");
    }

    // A partial save leaves the rest alone.
    let (_, _, after) = call(
        app.clone(),
        post("/api/settings", json!({"llm": {"samples": 2}})),
    )
    .await;
    assert_eq!(after["llm"]["samples"], 2);
    assert_eq!(
        after["llm"]["model"], "llava:34b",
        "the earlier save is still there"
    );

    // Reset deletes the overlay and falls back to the environment.
    let fresh = App::new(Live::new(Registry::load(None, &overlay, env).unwrap()));
    let (status, _, reset) = call(fresh, post_empty("/api/settings/reset")).await;
    assert_eq!(status, StatusCode::OK, "{reset}");
    assert!(!overlay.exists(), "reset removes the file");
    assert_eq!(reset["has_saved_settings"], false);
    assert_eq!(reset["llm"]["model"], "qwen-vl", "back under the overlay");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_console_save_that_would_break_the_service_is_refused() {
    // A bare config: nothing here should reach the disk, which is the point.
    let make = || App::new(Live::from_config(config()));

    let (status, _, err) = call(
        make(),
        post(
            "/api/settings",
            json!({"llm": {"base_url": "http://ok/v1", "samples": 42}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert!(
        err["error"].as_str().unwrap().contains("samples"),
        "name the field: {err}"
    );

    // Deleting every printer is allowed: an empty fleet is a fresh container
    // waiting for its operator, not a broken config. What has to change is
    // readiness, and that has to be visible to the page.
    let dir = scratch_dir("empty-fleet");
    let app = App::new(Live::new(Registry::in_memory_at(
        config(),
        dir.join("settings.json"),
    )));
    let (status, _, saved) =
        call(app.clone(), post("/api/settings", json!({"printers": []}))).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert!(saved["printers"].as_array().unwrap().is_empty());
    let (_, _, health) = call(app, get("/healthz")).await;
    assert_eq!(health["ready"], false, "{health}");
    assert!(
        health["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().unwrap_or_default().contains("printers")),
        "say which half is missing: {health}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // A printer URL with a path double-prefixes every endpoint.
    let (status, _, _) = call(
        make(),
        post(
            "/api/settings",
            json!({"printers": [{"name":"x","url":"http://h/printer"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_test_connection_never_writes_anything() {
    let fake = Fake::default().with_cfg(config());
    let (status, _, body) = call(
        App::new(fake.clone()),
        post(
            "/api/settings/test/printer",
            json!({"url": "http://192.168.1.60:7125", "api_key": "mk"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["gcode_files"], 4, "the test also counts files");

    // The URL check is the real backend's, and it runs before any request, so
    // this costs nothing and proves a typo is caught at the console.
    let (_, _, bad) = call(
        App::new(Live::from_config(config())),
        post("/api/settings/test/printer", json!({"url": "nonsense"})),
    )
    .await;
    assert_eq!(
        bad["ok"], false,
        "a typo is caught here, not in a diagnosis"
    );
    assert!(
        bad["problem"].as_str().unwrap().contains("base URL"),
        "say what is wrong: {bad}"
    );

    let (_, _, llm) = call(
        App::new(fake.clone()),
        post(
            "/api/settings/test/llm",
            json!({"base_url": "http://10.0.0.9:8000/v1", "model": "qwen2.5-vl:7b"}),
        ),
    )
    .await;
    assert_eq!(llm["ok"], true);
    assert_eq!(llm["responses_url"], "http://10.0.0.9:8000/v1/responses");
    let (_, _, wrong) = call(
        App::new(fake.clone()),
        post(
            "/api/settings/test/llm",
            json!({"base_url": "http://10.0.0.9:8000/v1", "model": "gpt-4v"}),
        ),
    )
    .await;
    assert_eq!(wrong["ok"], false);

    let calls = fake.calls();
    assert!(
        !calls.contains(&"save_settings".to_string()),
        "probing must not persist: {calls:?}"
    );
    assert!(
        !calls.contains(&"diagnose".to_string()),
        "and must not spend a model call"
    );
}

#[tokio::test]
async fn print_history_pages_and_searches() {
    let fake = Fake::default().with_cfg(config());
    let (status, _, body) = call(app(), get("/api/printers/voron/history")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(
        body["jobs"].as_array().unwrap().len(),
        3,
        "fewer than the default 5 exist"
    );
    assert_eq!(body["jobs"][0]["status"], "error");
    assert_eq!(
        body["jobs"][0]["message"], "Move out of range",
        "the failure text is evidence"
    );

    let (_, _, page) = call(app(), get("/api/printers/voron/history?limit=1&offset=1")).await;
    assert_eq!(page["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(page["offset"], 1, "the client's cursor comes back");
    assert_eq!(page["jobs"][0]["filename"], "tests/strip.gcode");

    let (_, _, found) = call(app(), get("/api/printers/voron/history?q=strip")).await;
    assert_eq!(found["query"], "strip");
    assert_eq!(found["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(found["total"], 1);

    let (status, _, err) = call(app(), get("/api/printers/ghost/history")).await;
    assert_eq!(status, StatusCode::OK, "the fake answers any name");
    assert_eq!(err["printer"], "ghost");
    assert!(fake.calls().is_empty(), "each call used its own fake");
}

#[tokio::test]
async fn a_diagnosis_carries_the_chosen_print_into_the_evidence() {
    let fake = Fake::default().with_cfg(config());
    let req = post(
        "/api/diagnose",
        json!({
            "printer": "voron",
            "filename": "benchy.gcode",
            "source": {
                "filename": "benchy.gcode",
                "job_id": "job_3",
                "status": "error",
                "print_duration_s": 600.0,
                "layer_count": 214.0,
                "message": "Move out of range"
            },
            "images": []
        }),
    );
    let (status, _, report) = call(App::new(fake.clone()), req).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let asked = fake.ask().expect("diagnose called");
    let src = asked.source.expect("the source reached the pipeline");
    assert_eq!(src.job_id.as_deref(), Some("job_3"));
    assert_eq!(src.message.as_deref(), Some("Move out of range"));
    assert_eq!(
        src.describe(),
        "status error, printed for 10 min, 214 expected layers"
    );
}

fn post_empty(path: &str) -> axum::http::Request<Body> {
    axum::http::Request::post(path)
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn an_unconfigured_service_boots_and_says_what_is_missing() {
    // The fresh-container path. Nothing in the environment, no mounted file: the
    // console is the only way left to configure it, so this state must serve the
    // page rather than crash-loop. What it must not do is *answer* — a report
    // invented without a model would be worse than a refusal.
    let mut bare = config();
    bare.printers.clear();
    bare.llm.base_url = String::new();
    bare.llm.model = String::new();
    bare.validate()
        .expect("an empty fleet and no endpoint still boot");
    let app = App::new(Fake::default().with_cfg(bare));

    let (status, _, health) = call(app.clone(), get("/healthz")).await;
    assert_eq!(status, StatusCode::OK, "liveness is not readiness");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["ready"], false);
    assert_eq!(
        health["missing"].as_array().unwrap().len(),
        2,
        "both halves are named"
    );

    // The page reads this to decide whether to nag.
    let (_, _, boot) = call(app.clone(), get("/api/config")).await;
    assert_eq!(boot["ready"], false);
    let missing = boot["missing"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(missing.contains("printers"), "{missing}");
    assert!(missing.contains("model"), "{missing}");
    assert!(missing.contains("settings"), "{missing}");

    // A diagnosis from this state refuses, and names the fix.
    let (status, _, body) = call(
        app.clone(),
        post(
            "/api/diagnose",
            json!({"printer": "voron", "filename": "benchy.gcode"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    let error = body["error"].as_str().unwrap_or_default().to_lowercase();
    assert!(error.contains("model"), "{error}");
    assert!(error.contains("settings"), "{error}");

    // Half-configured points at the half that is missing, not at both.
    let mut no_fleet = config();
    no_fleet.printers.clear();
    let (status, _, body) = call(
        App::new(Fake::default().with_cfg(no_fleet)),
        post(
            "/api/diagnose",
            json!({"printer": "voron", "filename": "benchy.gcode"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    let error = body["error"].as_str().unwrap_or_default().to_lowercase();
    assert!(error.contains("printers"), "{error}");
    assert!(!error.contains("model endpoint"), "{error}");

    // A program handed over directly needs no fleet — so with a model set it is
    // allowed through, which is the `--gcode -` use case over HTTP.
    let mut no_fleet = config();
    no_fleet.printers.clear();
    let (status, _, body) = call(
        App::new(Fake::default().with_cfg(no_fleet)),
        post("/api/diagnose", json!({"gcode": "G1 X10 F6000"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_container_boots_empty_and_the_console_finishes_the_setup() {
    // The story the crash-loop broke: start with nothing, then configure from
    // the browser, then serve. Same process, no restart.
    let dir = scratch_dir("bootstrap");
    let overlay = dir.join("settings.json");
    let mut bare = config();
    bare.printers.clear();
    bare.llm.base_url = String::new();
    bare.llm.model = String::new();
    let app = App::new(Live::new(Registry::in_memory_at(bare, overlay.clone())));

    let (_, _, before) = call(app.clone(), get("/healthz")).await;
    assert_eq!(before["ready"], false);

    let (status, _, saved) = call(
        app.clone(),
        post(
            "/api/settings",
            json!({
                "printers": [{"name": "voron", "url": "http://10.0.0.5:7125"}],
                "llm": {"base_url": "http://10.0.0.9:8000/v1", "model": "qwen-vl"}
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");

    let (_, _, after) = call(app.clone(), get("/healthz")).await;
    assert_eq!(after["ready"], true, "the same process is now usable");
    assert_eq!(after["printers"], 1);
    assert_eq!(after["model"], "qwen-vl");

    // And it stays configured: the overlay is what a restart would read.
    let reloaded = Registry::load(None, &overlay, |_| None).unwrap();
    assert_eq!(reloaded.config.printers.len(), 1);
    assert!(reloaded.config.ready());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A folder that goes away with the test.
struct Folder(std::path::PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn record_line(n: usize, printer: Option<&str>, file: &str) -> Value {
    let mut report = json!({
        "id": format!("diag-2026122{n}T120000Z-000"),
        "at": format!("2026-12-2{n}T12:00:00Z"),
        "printer": printer,
        "file": file,
        "model": "m",
        "evidence": {"notes": "strings", "findings": []},
        "diagnosis": serde_json::to_value(diagnosis()).unwrap(),
    });
    report["diagnosis"]["agreement"]["primary"] = json!("stringing");
    report
}

/// The real backend over an old JSON Lines record of four reports.
fn kept(name: &str) -> (Folder, App<Live>) {
    let dir = scratch_dir(name);
    let record = dir.join("diagnoses.jsonl");
    let lines: String = [
        record_line(1, Some("voron"), "cats.gcode"),
        record_line(2, Some("mini"), "benchy.gcode"),
        record_line(3, Some("voron"), "benchy.gcode"),
        record_line(4, None, "loose.gcode"),
    ]
    .iter()
    .map(|r| format!("{r}\n"))
    .collect();
    std::fs::write(&record, lines).unwrap();
    let mut cfg = config();
    cfg.web.record_path = Some(record.display().to_string());
    (Folder(dir), App::new(Live::from_config(cfg)))
}

fn del(path: &str) -> Request<Body> {
    Request::delete(path).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn an_old_record_is_searched_filtered_and_paged() {
    let (_dir, app) = kept("reports-list");
    let (status, _, all) = call(app.clone(), get("/api/reports")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((&all["total"], &all["all"]), (&json!(4), &json!(4)));
    assert_eq!(all["reports"][0]["file"], "loose.gcode", "newest first");
    assert_eq!(
        all["printers"],
        json!([{"name": "", "count": 1}, {"name": "mini", "count": 1}, {"name": "voron", "count": 2}])
    );
    let total = |path: &'static str| {
        let app = app.clone();
        async move { call(app, get(path)).await.2["total"].clone() }
    };
    assert_eq!(total("/api/reports?q=benchy").await, 2);
    assert_eq!(total("/api/reports?q=benchy&printer=voron").await, 1);
    assert_eq!(
        total("/api/reports?printer=").await,
        1,
        "made with no printer"
    );
    assert_eq!(total("/api/reports?q=2026-12-22&tz=-300").await, 1);
    assert_eq!(
        total("/api/reports?q=%27%20OR%201%3D1%20--").await,
        0,
        "a word, not SQL"
    );
    let (_, _, page) = call(app.clone(), get("/api/reports?limit=2&offset=2")).await;
    assert_eq!(page["reports"].as_array().unwrap().len(), 2);
    assert_eq!(page["has_more"], false);
    let (_, _, one) = call(app, get("/api/reports/diag-20261221T120000Z-000")).await;
    assert_eq!(one["file"], "cats.gcode");
    assert!(one["text"].as_str().unwrap().contains("Summary"));
}

#[tokio::test]
async fn a_deleted_report_is_gone_from_the_api_and_the_folder() {
    let (dir, app) = kept("reports-delete");
    let one = "/api/reports/diag-20261221T120000Z-000";
    let (status, _, body) = call(app.clone(), del(one)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"][0], "diag-20261221T120000Z-000");
    assert_eq!(call(app.clone(), get(one)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call(app.clone(), del(one)).await.0, StatusCode::NOT_FOUND);
    for f in std::fs::read_dir(&dir.0).unwrap() {
        let bytes = std::fs::read(f.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("cats.gcode"));
    }
    let two =
        json!({"ids": ["diag-20261222T120000Z-000", "diag-20261223T120000Z-000", "diag-none"]});
    let (_, _, body) = call(app.clone(), post("/api/reports/delete", two)).await;
    assert_eq!(body["deleted"].as_array().unwrap().len(), 2);
    let (_, _, left) = call(app.clone(), get("/api/reports")).await;
    assert_eq!(left["all"], 1);
    let (status, _, _) = call(app.clone(), post("/api/reports/delete", json!({"ids": []}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_service_that_keeps_nothing_can_still_search_and_delete_what_it_holds() {
    let app = app();
    let ask = json!({"printer": "voron", "filename": "benchy.gcode"});
    let (status, _, _) = call(app.clone(), post("/api/diagnose", ask)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, hit) = call(app.clone(), get("/api/reports?q=BENCHY&printer=voron")).await;
    assert_eq!(hit["total"], 1);
    let (_, _, miss) = call(app.clone(), get("/api/reports?q=cats")).await;
    assert_eq!((&miss["total"], &miss["all"]), (&json!(0), &json!(1)));
    assert_eq!(
        call(app.clone(), del("/api/reports/diag-test")).await.0,
        StatusCode::OK
    );
    let (_, _, none) = call(app, get("/api/reports")).await;
    assert_eq!(none["all"], 0);
}

#[tokio::test]
async fn a_folder_that_cannot_be_written_is_said_and_not_shown_as_no_reports() {
    let dir = Folder(scratch_dir("reports-broken"));
    std::fs::write(dir.0.join("file"), "x").unwrap();
    let mut cfg = config();
    cfg.web.record_path = Some(dir.0.join("file/diagnoses.jsonl").display().to_string());
    let live = Live::from_config(cfg);
    assert!(live.open_reports().is_err());
    let (status, _, body) = call(App::new(live), get("/api/reports")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body["error"].as_str().unwrap().contains("file"), "{body}");
}

#[tokio::test]
async fn another_websites_page_cannot_change_anything() {
    let with = |headers: &[(&str, &str)]| {
        let mut req = Request::post("/api/settings/reset").header("host", "ivara.local:8130");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.body(Body::empty()).unwrap()
    };
    for (headers, allowed) in [
        (&[][..], true),
        (&[("origin", "http://ivara.local:8130")], true),
        (&[("origin", "http://evil.example")], false),
        (&[("origin", "null")], false),
        (&[("origin", "http://ivara.local:9000")], false),
        (
            &[
                ("sec-fetch-site", "cross-site"),
                ("origin", "http://ivara.local:8130"),
            ],
            false,
        ),
        (
            &[
                ("sec-fetch-site", "same-origin"),
                ("origin", "https://prints.example"),
            ],
            true,
        ),
        (
            &[
                ("origin", "https://prints.example"),
                ("x-forwarded-host", "prints.example"),
            ],
            true,
        ),
    ] {
        let (status, _, _) = call(app(), with(headers)).await;
        assert_eq!(status == StatusCode::OK, allowed, "{headers:?} -> {status}");
        assert!(allowed || status == StatusCode::FORBIDDEN);
    }
    // Reading is not a change: a link to the page has to work from anywhere.
    let read = Request::get("/api/reports")
        .header("origin", "http://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(app(), read).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_curve_is_removed_and_a_filament_kept_from_the_console() {
    let dir = Folder(scratch_dir("curve"));
    let mut cfg = config();
    cfg.web.record_path = None;
    cfg.printers[0].flow_ceiling_curve = vec![[220.0, 12.0], [260.0, 21.0]];
    let reg = Registry::in_memory_at(cfg, dir.0.join("settings.json"));
    let app = App::new(Live::new(reg));
    let printers = json!([{"name": "voron", "url": "http://10.0.0.5:7125"}]);
    let points = |v: &Value| v["printers"][0]["ceiling_curve_points"].clone();
    let (_, _, v) = call(
        app.clone(),
        post("/api/settings", json!({"printers": printers})),
    )
    .await;
    assert_eq!(points(&v), 2, "not mentioned, kept");
    let patch = json!({
        "printers": printers, "clear_curves": ["voron"],
        "filaments": [{"name": "ERYONE ASA-CF", "nozzle_temp_c": 260, "max_speed_mm_s": 100}],
    });
    let (_, _, v) = call(app.clone(), post("/api/settings", patch)).await;
    assert_eq!(points(&v), 0);
    assert_eq!(v["filaments"][0]["nozzle_temp_c"], 260.0);
    let bad = json!({"filaments": [{"name": ""}]});
    assert_eq!(
        call(app, post("/api/settings", bad)).await.0,
        StatusCode::BAD_REQUEST
    );
}
