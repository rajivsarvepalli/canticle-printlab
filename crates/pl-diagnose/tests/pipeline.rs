//! The whole pipeline, with a fake printer and a fake model.
//!
//! This is the test that matters: it proves an image-plus-file question turns
//! into a validated change list end to end, with no hardware, no GPU, and no
//! network. Everything it asserts is something the web layer depends on.

use pl_config::{Config, Llm, Printer, Web};
use pl_diagnose::{Ask, Engine, Image};
use pl_llm::Scripted;
use serde_json::{json, Value};

/// A Moonraker that answers from a table, and records what it was asked.
#[derive(Clone, Default)]
struct FakeMoonraker {
    posts: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    gets: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl pl_printers::Moonraker for FakeMoonraker {
    async fn post_json(
        &self,
        _p: &Printer,
        path: &str,
        body: &Value,
    ) -> Result<Value, pl_printers::Error> {
        self.posts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_string(), body.clone()));
        Ok(json!({"result": {"status": {
            "extruder": {"temperature": 205.0, "target": 205.0},
            "toolhead": {"max_accel": 12000.0, "square_corner_velocity": 5.0},
            "configfile": {"settings": {
                "extruder": {"nozzle_diameter": 0.4, "pressure_advance": 0.04},
                "printer": {"max_accel": 12000, "kinematics": "corexy"}
            }}
        }}}))
    }

    async fn get_json(&self, _p: &Printer, path: &str) -> Result<Value, pl_printers::Error> {
        self.gets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(path.to_string());
        if path.starts_with("/server/files/gcodes") {
            return Ok(json!({"result": {"files": [
                {"filename": "benchy.gcode", "modified": 1.0, "size": 2048},
                {"filename": "notes.txt", "modified": 2.0, "size": 12},
                {"filename": "sub/strip.gcode", "modified": 3.0, "size": 512}
            ], "dirs": [{"dirname": "sub", "modified": 1.0}]}}));
        }
        Ok(json!({"result": {"klippy_state": "ready", "failed_components": []}}))
    }

    async fn get_bytes(
        &self,
        _p: &Printer,
        path: &str,
        _max: usize,
    ) -> Result<Vec<u8>, pl_printers::Error> {
        self.gets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(path.to_string());
        Ok(SAMPLE_GCODE.as_bytes().to_vec())
    }
}

const SAMPLE_GCODE: &str = "\
G21 ; millimetres
G90 ; absolute
M82 ; absolute E
T0
G1 Z0.2 F3000
G1 X10 Y10 F1200
G1 X50 Y10 E5 F1500
G1 X50 Y50 E10
SET_PRESSURE_ADVANCE ADVANCE=0.08
G1 X10 Y50 E15
G1 E-0.8 F1800
G1 X10 Y10 F3000
G1 Z0.4
G1 X50 Y10 E20 F6000
G1 X10 Y10 E25
";

fn suggestion(fault: &str, conf: f64, metric: &str, pred: f64) -> String {
    json!({
        "summary": format!("The outer walls are starved: {fault}."),
        "causes": [
            {"fault": fault, "param": "flow", "confidence": conf,
             "evidence": "flow digest, layer 1", "metric": metric, "prediction": pred},
            {"fault": "over_extrusion", "param": "flow", "confidence": 0.3,
             "evidence": "shiny top layer", "metric": metric, "prediction": pred + 0.14}
        ],
        "changes": [
            {"setting": "filament_flow_ratio", "direction": "up", "value": 1.02,
             "current": 1.0, "why": "measured width under nominal", "confidence": 0.65, "order": 1},
            {"setting": "wall_loops", "direction": "up", "value": 4,
             "current": 2, "why": "the real key, kept as written", "confidence": 0.4, "order": 2},
            {"setting": "nozzle_self_cleaning_cycle", "direction": "set", "value": 1,
             "current": null, "why": "not a real setting", "confidence": 0.2, "order": 3}
        ],
        "cannot_tell_apart": ["under_extrusion vs over_extrusion"],
        "measurements_needed": ["line width at the outer wall, mm"]
    })
    .to_string()
}

fn config(samples: usize) -> Config {
    Config {
        filaments: vec![],
        printers: vec![Printer {
            name: "voron".into(),
            label: Some("Voron 2.4".into()),
            url: "http://10.0.0.5:7125".into(),
            api_key: None,
            api_key_env: None,
            gcodes_root: String::new(),
            nozzle_mm: 0.4,
            layer_height_mm: 0.2,
            filament_diameter_mm: 1.75,
            max_volumetric_speed_mm3_s: Some(21.0),
            flow_ceiling_curve: vec![],
            allow_print_start: false,
        }],
        llm: Llm {
            base_url: "http://10.0.0.9:8000/v1".into(),
            model: "qwen-vl".into(),
            api_key: Some("sk-test".into()),
            api_key_env: None,
            temperature: 0.6,
            samples,
            max_output_tokens: 1200,
            timeout_secs: 30,
            json_schema: true,
            send_images: true,
            notes: None,
        },
        web: Web {
            record_path: None,
            ..Default::default()
        },
        flow_ceiling_mm3_s: 14.0,
    }
}

fn images(n: usize) -> Vec<Image> {
    (0..n)
        .map(|i| {
            Image::from_bytes(
                &format!("photo{i}.jpg"),
                "image/jpeg",
                b"\xff\xd8\xff\xe0jpeg",
            )
        })
        .collect()
}

#[tokio::test]
async fn a_file_and_two_photos_become_a_validated_change_list() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec![
        suggestion("under_extrusion", 0.7, "line_width_mm", 0.33),
        suggestion("under_extrusion", 0.6, "line_width_mm", 0.35),
    ]);
    let engine = Engine {
        cfg: config(2),
        moonraker: mr.clone(),
        llm: &llm,
    };
    let report = engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some("benchy.gcode".into()),
            program: None,
            notes: Some("started at layer 2 after the filament change".into()),
            images: images(2),
            source: None,
        })
        .await
        .expect("diagnosis");

    assert_eq!(report.printer.as_deref(), Some("voron"));
    assert_eq!(report.file.as_deref(), Some("benchy.gcode"));

    // The file was fetched from the printer, not trusted from the client.
    let gets = mr.gets.lock().unwrap();
    assert_eq!(gets.len(), 1, "exactly one download: {gets:?}");
    assert_eq!(gets[0], "/server/files/gcodes/benchy.gcode");
    drop(gets);

    // And the printer was asked for its real config.
    let posts = mr.posts.lock().unwrap();
    assert_eq!(posts[0].0, "/printer/objects/query");
    assert!(
        posts[0].1["objects"]["configfile"].is_null(),
        "configfile is how we learn the actual PA: {:?}",
        posts[0].1
    );
    drop(posts);

    let d = &report.diagnosis;
    assert_eq!(d.agreement.primary.as_deref(), Some("under_extrusion"));
    assert_eq!(d.agreement.fraction, 1.0);
    assert_eq!(
        d.changes.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),
        vec!["filament_flow_ratio", "wall_loops"],
        "only catalog settings survive, in the model's own order; `wall_loops` is OrcaSlicer's own key"
    );
    assert!(
        d.rejected
            .iter()
            .any(|r| r.setting == "nozzle_self_cleaning_cycle"),
        "the invented setting is reported, not hidden: {:?}",
        d.rejected
    );

    // The evidence carried numbers, not the file, and mentioned the photos.
    let ev = &report.evidence;
    assert_eq!(ev["image_count"], 2);
    assert!(ev["images_delivered"].as_bool().unwrap());
    assert_eq!(
        ev["file"]["bytes"].as_u64().unwrap(),
        SAMPLE_GCODE.len() as u64
    );
    assert!(
        serde_json::to_string(&ev).unwrap().len() < 6000,
        "evidence must stay a digest"
    );
    assert_eq!(ev["printer"]["ceiling_mm3_s"], 21.0);
    assert_eq!(ev["printer"]["ceiling_measured"], true);
    assert!(
        ev["state"]["config"]["extruder"]["pressure_advance"].is_number(),
        "the printer's real PA belongs in the evidence: {}",
        ev["state"]
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert!(report.summary_text().contains("Change in OrcaSlicer"));
    assert!(report.summary_text().contains("printlab sweep line-width"));
}

#[tokio::test]
async fn a_disagreement_between_samples_becomes_a_warning_not_a_coin_flip() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec![
        suggestion("under_extrusion", 0.7, "line_width_mm", 0.33),
        suggestion("over_extrusion", 0.6, "line_width_mm", 0.47),
    ]);
    let engine = Engine {
        cfg: config(2),
        moonraker: mr,
        llm: &llm,
    };
    let report = engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some("benchy.gcode".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        report.warnings.iter().any(|w| w.contains("disagreed")),
        "{:?}",
        report.warnings
    );
    assert_eq!(report.diagnosis.agreement.fraction, 0.5);
    assert_eq!(report.diagnosis.agreement.per_sample.len(), 2);
    // Disagreement is exactly what the test ranking is for.
    assert_eq!(
        report.recommended_tests[0]["id"], "line_width_strip@1",
        "{:?}",
        report.recommended_tests
    );
}

#[tokio::test]
async fn a_dead_printer_still_gets_a_diagnosis_with_the_gap_announced() {
    #[derive(Clone)]
    struct Dead;
    impl pl_printers::Moonraker for Dead {
        async fn post_json(
            &self,
            p: &Printer,
            _path: &str,
            _: &Value,
        ) -> Result<Value, pl_printers::Error> {
            Err(pl_printers::Error::Offline {
                printer: p.name.clone(),
                url: p.url.clone(),
                reason: "connection refused".into(),
            })
        }
        async fn get_json(&self, _: &Printer, _: &str) -> Result<Value, pl_printers::Error> {
            unreachable!()
        }
        async fn get_bytes(
            &self,
            _: &Printer,
            _: &str,
            _: usize,
        ) -> Result<Vec<u8>, pl_printers::Error> {
            Ok(SAMPLE_GCODE.as_bytes().to_vec())
        }
    }
    let llm = Scripted::answering(vec![suggestion("stringing", 0.8, "string_area_mm2", 4.0)]);
    let engine = Engine {
        cfg: config(1),
        moonraker: Dead,
        llm: &llm,
    };
    let report = engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some("benchy.gcode".into()),
            ..Default::default()
        })
        .await
        .expect("the file is enough to say something");
    assert!(report.evidence["state"].is_null());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("printer state unavailable")),
        "{:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("samples is 1")),
        "one sample must be labelled unmeasured: {:?}",
        report.warnings
    );
}

#[tokio::test]
async fn a_bad_printer_name_is_a_readable_error() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec!["{}".to_string()]);
    let engine = Engine {
        cfg: config(1),
        moonraker: mr,
        llm: &llm,
    };
    let err = engine
        .diagnose(&Ask {
            printer: Some("nope".into()),
            filename: Some("x.gcode".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no printer named"), "{err}");
    assert!(
        err.to_string().contains("voron"),
        "tell them what exists: {err}"
    );
}

#[tokio::test]
async fn every_model_sample_failing_is_an_error_not_an_empty_answer() {
    let mr = FakeMoonraker::default();
    let llm = Scripted {
        replies: vec![pl_llm::Reply::Fail("model not loaded".into())],
        ..Default::default()
    };
    let engine = Engine {
        cfg: config(2),
        moonraker: mr,
        llm: &llm,
    };
    let err = engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some("benchy.gcode".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, pl_diagnose::Error::Model { ok: 0, n: 2, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("model not loaded"), "{err}");
}

#[tokio::test]
async fn a_text_only_endpoint_is_told_there_are_no_pictures() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec![suggestion("stringing", 0.8, "string_area_mm2", 4.0)]);
    let mut cfg = config(1);
    cfg.llm.send_images = false;
    let engine = Engine {
        cfg,
        moonraker: mr,
        llm: &llm,
    };
    let report = engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some("benchy.gcode".into()),
            images: images(3),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(report.evidence["image_count"], 3);
    assert_eq!(report.evidence["images_delivered"], false);
    assert!(
        report.warnings.iter().any(|w| w.contains("working blind")),
        "{:?}",
        report.warnings
    );
    // And the request body really did not contain the images.
    let sent = llm.requests();
    let content = sent[0]["input"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1, "text only");
    assert!(
        !sent[0].to_string().contains("image/jpeg"),
        "no data URLs when images are off"
    );
}

#[tokio::test]
async fn the_photos_and_the_numbers_reach_the_model_in_the_right_shape() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec![suggestion(
        "under_extrusion",
        0.7,
        "line_width_mm",
        0.33,
    )]);
    let engine = Engine {
        cfg: config(1),
        moonraker: mr,
        llm: &llm,
    };
    engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some("benchy.gcode".into()),
            notes: Some("after the filament change".into()),
            images: images(1),
            ..Default::default()
        })
        .await
        .unwrap();
    let sent = llm.requests();
    assert_eq!(sent.len(), 1);
    let body = &sent[0];
    assert_eq!(body["model"], "qwen-vl");
    assert_eq!(
        body["store"], false,
        "photos of a workshop are not retained"
    );
    let content = body["input"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "text then the photo");
    assert!(content[1]["image_url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/jpeg;base64,"));
    let user = content[0]["text"].as_str().unwrap();
    assert!(
        !user.contains("SET_PRESSURE_ADVANCE ADVANCE=0.08\nG1 X10"),
        "the program text itself must never be pasted into the prompt"
    );
    assert!(
        user.contains("Melt ceiling: 21 mm^3/s [measured]"),
        "{user}"
    );
    assert!(
        user.contains("after the filament change"),
        "notes are evidence"
    );
    assert!(
        !user.contains("G1 X50 Y10 E20"),
        "the program must never reach the model: {user}"
    );
    let instructions = body["instructions"].as_str().unwrap();
    assert!(instructions.contains("filament_flow_ratio"));
    assert!(instructions.contains("cannot_tell_apart"));
}

#[tokio::test]
async fn a_pasted_program_needs_no_printer_at_all() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec![suggestion("layer_shift", 0.5, "layer_shift_mm", 1.2)]);
    let engine = Engine {
        cfg: config(1),
        moonraker: mr,
        llm: &llm,
    };
    let report = engine
        .diagnose(&Ask {
            program: Some(SAMPLE_GCODE.into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(report.printer.is_none());
    assert!(
        report.evidence["printer"].is_null(),
        "no printer, no printer claims"
    );
    assert_eq!(
        report.evidence["file"]["layers"], 2,
        "two Z increases, two layers"
    );
    assert_eq!(report.diagnosis.agreement.usable, 1);
}

#[tokio::test]
async fn the_selected_print_job_becomes_evidence_the_model_sees() {
    let mr = FakeMoonraker::default();
    let llm = Scripted::answering(vec![suggestion("layer_shift", 0.6, "layer_shift_mm", 2.0)]);
    let engine = Engine {
        cfg: config(1),
        moonraker: mr,
        llm: &llm,
    };
    let job = pl_printers::PrintJob {
        job_id: "job_42".into(),
        filename: "benchy.gcode".into(),
        status: "error".into(),
        exists: true,
        start_time: 1_766_000_000.0,
        end_time: 1_766_021_600.0,
        print_duration: 21_000.0,
        total_duration: 21_600.0,
        filament_mm: 8123.0,
        layer_height: 0.2,
        first_layer_height: 0.24,
        layer_count: 214.0,
        object_height: 43.0,
        message: Some("Move out of range".into()),
    };
    let report = engine
        .diagnose(&Ask {
            printer: Some("voron".into()),
            filename: Some(job.filename.clone()),
            source: Some(pl_diagnose::PrintSource::from_job(&job)),
            ..Default::default()
        })
        .await
        .unwrap();

    let src = &report.evidence["source"];
    assert_eq!(src["job_id"], "job_42");
    assert_eq!(src["status"], "error");
    assert_eq!(src["message"], "Move out of range");

    let sent = llm.requests();
    let user = sent[0]["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        user.contains("## The print these photos came from"),
        "the context needs its own heading: {user}"
    );
    assert!(
        user.contains("Move out of range"),
        "Klipper's own words: {user}"
    );
    assert!(user.contains("5.8 h"), "durations are evidence: {user}");
    assert!(user.contains("214 expected layers"), "{user}");
    assert!(
        report.record(&[]).to_string().contains("job_42"),
        "the ledger line must be traceable to one print"
    );
}

#[tokio::test]
async fn a_completed_job_adds_context_without_claiming_a_failure() {
    let mut job = pl_printers::PrintJob {
        job_id: "job_1".into(),
        filename: "ok.gcode".into(),
        status: "completed".into(),
        exists: true,
        start_time: 0.0,
        end_time: 0.0,
        print_duration: 60.0,
        total_duration: 60.0,
        filament_mm: 0.0,
        layer_height: 0.0,
        first_layer_height: 0.0,
        layer_count: 0.0,
        object_height: 0.0,
        message: None,
    };
    let src = pl_diagnose::PrintSource::from_job(&job);
    let text = src.describe();
    assert_eq!(
        text, "status completed, printed for 60 s",
        "a minute-long print must not be reported as 0.0 h: {text}"
    );
    assert!(src.ended_at.is_none() && src.started_at.is_none());
    job.status = "in_progress".into();
    let src = pl_diagnose::PrintSource::from_job(&job);
    let engine_cfg = config(1);
    let ev = pl_diagnose::evidence_from(
        &pl_gcode::features::analyze(SAMPLE_GCODE, &pl_gcode::Extruder::default(), None),
        SAMPLE_GCODE.len(),
        None,
        None,
    );
    assert!(ev.source.is_none(), "evidence starts without a source");
    let _ = (src, engine_cfg);
}
