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
use pl_config::{Config, Web};
use pl_diagnose::{aggregate, Ask, Cause, Diagnosis, RawChange, Report, Suggestion};
use pl_printers::{GcodeFile, Health};
use pl_web::{App, Backend, DiagnoseRequest, Live};
use serde_json::{json, Value};
use std::sync::Mutex;

/// A backend that answers from constants and records what it was asked.
#[derive(Default)]
struct Fake {
    calls: std::sync::Arc<Mutex<Vec<String>>>,
    last_ask: std::sync::Arc<Mutex<Option<Ask>>>,
    cfg: Option<Config>,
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
    };
    aggregate(std::slice::from_ref(&s), 1)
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
    async fn diagnose(&self, ask: &Ask) -> Result<Report, pl_diagnose::Error> {
        self.asked("diagnose");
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
                problem: None,
            },
            Health {
                name: "mini".into(),
                label: "Mini".into(),
                moonraker: false,
                klippy_state: "unknown".into(),
                failed_components: vec![],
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

    fn config(&self) -> &Config {
        self.cfg.as_ref().expect("fake built with a config")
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

    for (path, needle) in [("/style.css", "--accent"), ("/app.js", "api/diagnose")] {
        let (s, ct, body) = call(app(), get(path)).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert!(!ct.contains("text/html"), "{path} served as {ct}");
        assert!(
            body.as_str().unwrap().contains(needle),
            "{path} missing {needle}"
        );
    }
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
    assert_eq!(cfg["recording"], "data/test-diagnoses.jsonl");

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
    assert_eq!(body["record"], "data/test-diagnoses.jsonl");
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
    let app = App::new(Live::new(config()));
    let (status, _, body) = call(app, get("/api/config")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["llm"]["responses_url"],
        "http://10.0.0.9:8000/v1/responses"
    );

    let (status, _, body) = call(App::new(Live::new(config())), get("/api/catalog")).await;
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
    let (status, _, body) = call(App::new(Live::new(cfg)), get("/api/printers/voron/files")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 0, "an empty listing is honest");

    let (status, _, body) = call(
        App::new(Live::new(config())),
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
