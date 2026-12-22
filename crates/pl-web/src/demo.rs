//! A printer and a model that are not there.
//!
//! `printlab serve --demo` runs the real service against a built-in fleet and a
//! scripted model, so the page can be tried — on a laptop, on a phone, in CI —
//! with no printer, no GPU and no network. Everything between the two ends is
//! the real thing: the bundled program is parsed, measured and held against its
//! limits by the same code, the scripted answers are validated against the same
//! catalog, and three samples are aggregated the same way.
//!
//! What is canned is only what would otherwise need hardware: the list of
//! printers, their history, the file that is "downloaded", and what the model
//! says. Every print in the history analyses the same bundled file.

use crate::{Backend, Error, check_base_url, health_json, responses_url_of, settings_json};
use pl_config::{Config, Overlay, Printer};
use pl_diagnose::{Ask, Engine, OnStage, Report};
use pl_printers::{GcodeFile, Health, PrintJob};
use serde_json::{Value, json};
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// The file every demo print "is".
pub const SAMPLE_NAME: &str = "boxes_and_plug_ASA-CF.gcode";

const LAYERS: usize = 40;
const SIDE: f64 = 30.0;
const FILAMENT_AREA: f64 = 2.405_281_875;

/// Filament per millimetre of line that asks for `flow` mm³/s at `speed` mm/s.
fn e_per_mm(flow: f64, speed: f64) -> f64 {
    flow / (FILAMENT_AREA * speed)
}

fn line(g: &mut String, to: (f64, f64), from: (f64, f64), flow: f64, speed: f64) {
    let len = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
    g.push_str(&format!(
        "G1 X{:.3} Y{:.3} E{:.5}\n",
        to.0,
        to.1,
        len * e_per_mm(flow, speed)
    ));
}

fn travel(g: &mut String, to: (f64, f64)) {
    g.push_str(&format!("G1 X{:.3} Y{:.3} F24000\n", to.0, to.1));
}

/// A closed square of wall, starting and ending at its low corner.
fn square(g: &mut String, x: f64, y: f64, side: f64, brake: bool) {
    let corners = [(x + side, y), (x + side, y + side), (x, y + side), (x, y)];
    let mut at = (x, y);
    g.push_str("G1 F12000\n");
    for (i, c) in corners.iter().enumerate() {
        if brake && i == 0 {
            // A recessed detail on one face: the wall slows to a fifth and
            // speeds up again.
            let (a, b) = ((x + 10.0, y), (x + 16.0, y));
            line(g, a, at, 23.5, 200.0);
            g.push_str("G1 F2400\n");
            line(g, b, a, 4.7, 40.0);
            g.push_str("G1 F12000\n");
            at = b;
        }
        line(g, *c, at, 23.5, 200.0);
        at = *c;
    }
}

/// Parallel lines across the inside of a box, along X or along Y.
fn fill(g: &mut String, x: f64, y: f64, pitch: f64, along_x: bool, flow: f64, speed: f64) {
    let (lo, hi) = (1.2, SIDE - 1.2);
    g.push_str(&format!("G1 F{:.0}\n", speed * 60.0));
    let mut offset = lo;
    let mut flip = false;
    while offset <= hi + 1e-9 {
        let (a, b) = if along_x {
            ((x + lo, y + offset), (x + hi, y + offset))
        } else {
            ((x + offset, y + lo), (x + offset, y + hi))
        };
        let (from, to) = if flip { (b, a) } else { (a, b) };
        travel(g, from);
        g.push_str(&format!("G1 F{:.0}\n", speed * 60.0));
        line(g, to, from, flow, speed);
        offset += pitch;
        flip = !flip;
    }
}

fn hollow_box(g: &mut String, name: &str, x: f64, y: f64, layer: usize) {
    g.push_str(&format!("EXCLUDE_OBJECT_START NAME={name}\n"));
    g.push_str("SET_VELOCITY_LIMIT ACCEL=10000\n");
    travel(g, (x + 0.6, y + 0.6));
    g.push_str("G1 E1.2 F1800\n;TYPE:Inner wall\n;WIDTH:0.69\n");
    square(g, x + 0.6, y + 0.6, SIDE - 1.2, false);
    g.push_str("SET_VELOCITY_LIMIT ACCEL=5000\n;TYPE:Outer wall\n;WIDTH:0.69\n");
    travel(g, (x, y));
    square(g, x, y, SIDE, true);

    // Slivers the fixed-width walls leave, filled piece by piece.
    g.push_str("SET_VELOCITY_LIMIT ACCEL=10000\n;TYPE:Gap infill\n;WIDTH:0.4\n");
    for i in 0..3 {
        let from = (x + 5.0 + 8.0 * i as f64, y + 1.3);
        travel(g, from);
        g.push_str("G1 F12000\n");
        let flow = if i == 1 { 39.0 } else { 23.0 };
        line(g, (from.0 + 1.2, from.1), from, flow, 200.0);
    }

    match layer {
        0 => {
            g.push_str(";TYPE:Bottom surface\n;WIDTH:0.68\n");
            fill(g, x, y, 0.68, true, 13.5, 100.0);
        }
        1 | 2 => {
            g.push_str(";TYPE:Internal solid infill\n;WIDTH:0.68\n");
            fill(g, x, y, 0.68, layer == 1, 23.5, 200.0);
        }
        // Lightning infill: a few stubs near the wall, nothing in the middle.
        3..=29 => {
            g.push_str(";TYPE:Sparse infill\n;WIDTH:0.68\n");
            for (a, b) in [((1.2, 6.0), (5.0, 6.0)), ((28.8, 22.0), (25.0, 22.0))] {
                let (from, to) = ((x + a.0, y + a.1), (x + b.0, y + b.1));
                travel(g, from);
                g.push_str("G1 F12000\n");
                line(g, to, from, 23.5, 200.0);
            }
        }
        // The floor of a pocket, bridged across the hollow.
        30 => {
            g.push_str(";TYPE:Internal Bridge\n;WIDTH:0.68\n");
            fill(g, x, y, 1.36, true, 17.5, 70.0);
        }
        31 => {
            g.push_str(";TYPE:Internal solid infill\n;WIDTH:0.68\n");
            fill(g, x, y, 0.68, false, 23.5, 200.0);
        }
        // The roof of that pocket, laid at full speed over nothing at all.
        36 => {
            g.push_str(";TYPE:Internal solid infill\n;WIDTH:0.68\n");
            fill(g, x, y, 0.68, true, 23.5, 200.0);
        }
        37..=39 => {
            g.push_str(";TYPE:Top surface\n;WIDTH:0.52\n");
            fill(g, x, y, 0.52, layer.is_multiple_of(2), 18.0, 200.0);
        }
        _ => {}
    }
    g.push_str("G1 E-1.2 F1800\n");
    g.push_str(&format!("EXCLUDE_OBJECT_END NAME={name}\n"));
}

fn plug(g: &mut String, x: f64, y: f64) {
    g.push_str("EXCLUDE_OBJECT_START NAME=Plug\nSET_VELOCITY_LIMIT ACCEL=10000\n");
    travel(g, (x + 0.6, y + 0.6));
    g.push_str("G1 E1.2 F1800\n;TYPE:Inner wall\n;WIDTH:0.69\n");
    square(g, x + 0.6, y + 0.6, 14.8, false);
    g.push_str("SET_VELOCITY_LIMIT ACCEL=5000\n;TYPE:Outer wall\n;WIDTH:0.69\n");
    travel(g, (x, y));
    square(g, x, y, 16.0, false);
    g.push_str("G1 E-1.2 F1800\nEXCLUDE_OBJECT_END NAME=Plug\n");
}

/// The settings the bundled file was "sliced" with: hot, fast, and with a
/// volumetric limit far above anything the file asks for.
const SAMPLE_SETTINGS: &str = "\
; CONFIG_BLOCK_START
; bottom_shell_layers = 3
; bridge_speed = 25
; brim_type = no_brim
; brim_width = 5
; close_fan_the_first_x_layers = 1
; curr_bed_type = High Temp Plate
; default_acceleration = 10000
; default_jerk = 9
; enable_pressure_advance = 1
; fan_max_speed = 100
; fan_min_speed = 40
; filament_flow_ratio = 0.926
; filament_max_volumetric_speed = 65
; filament_settings_id = \"Generic ASA-CF\"
; filament_type = ASA
; gap_infill_speed = 200
; hot_plate_temp = 100
; initial_layer_print_height = 0.2
; initial_layer_speed = 100
; inner_wall_speed = 200
; internal_bridge_speed = 70
; internal_solid_infill_speed = 200
; layer_height = 0.2
; line_width = 110%
; nozzle_diameter = 0.6
; nozzle_temperature = 280
; nozzle_temperature_initial_layer = 280
; nozzle_temperature_range_high = 280
; nozzle_temperature_range_low = 240
; outer_wall_acceleration = 5000
; outer_wall_speed = 200
; pressure_advance = 0.015
; print_sequence = by layer
; print_settings_id = \"0.20mm Fast\"
; printer_settings_id = \"Voron Trident 300 0.6 nozzle\"
; reduce_crossing_wall = 0
; reduce_infill_retraction = 1
; retraction_length = 1.2
; retraction_minimum_travel = 1
; retraction_speed = 30
; seam_position = aligned
; slow_down_layer_time = 2
; sparse_infill_density = 15%
; sparse_infill_pattern = lightning
; sparse_infill_speed = 200
; top_shell_layers = 3
; top_surface_speed = 200
; travel_speed = 400
; use_firmware_retraction = 0
; wall_generator = classic
; wall_loops = 2
; wall_sequence = inner wall/outer wall
; wipe = 1
; z_hop = 0.4
; CONFIG_BLOCK_END
";

/// The bundled program: two hollow boxes in opposite corners of the bed and a
/// small plug, written the way OrcaSlicer writes a file.
///
/// It fails the way the worked case in `docs/DEBUGGING.md` did, for the same
/// reasons, so the demo's report has every section a real one can have.
#[must_use]
pub fn sample_gcode() -> String {
    let mut g = String::with_capacity(360_000);
    g.push_str("; generated by OrcaSlicer 2.5.0 (printlab demo plate)\n");
    g.push_str(&format!("; total layer number: {LAYERS}\n"));
    g.push_str("M83\nG90\nSET_PRESSURE_ADVANCE ADVANCE=0.015\n");
    for layer in 0..LAYERS {
        let z = 0.2 * (layer + 1) as f64;
        g.push_str(&format!(
            ";LAYER_CHANGE\n;Z:{z:.1}\n;HEIGHT:0.2\nG1 Z{z:.1} F600\n"
        ));
        g.push_str(if layer == 0 {
            "M106 S0\n"
        } else {
            "M106 S102\n"
        });
        hollow_box(&mut g, "Box_A", 20.0, 20.0, layer);
        hollow_box(&mut g, "Box_B", 240.0, 190.0, layer);
        plug(&mut g, 60.0, 200.0);
    }
    g.push_str("M106 S0\n; EXECUTABLE_BLOCK_END\n\n");
    // The slicer's own total, as a slicer writes it: the filament its lines
    // of plastic used. Added up from the lines as written, apart from the
    // analyzer, so that the analyzer's count has something to be held against.
    let used: f64 = g
        .lines()
        .filter(|l| l.starts_with("G1 X"))
        .filter_map(|l| l.rsplit_once(" E")?.1.parse::<f64>().ok())
        .sum();
    g.push_str(&format!("; filament used [mm] = {used:.2}\n"));
    g.push_str(SAMPLE_SETTINGS);
    g
}

/// The fleet's Moonraker: one printer that answers, with one file on it.
#[derive(Clone, Default)]
struct Printers;

fn off(printer: &Printer) -> pl_printers::Error {
    pl_printers::Error::Offline {
        printer: printer.name.clone(),
        url: printer.base_url().to_string(),
        reason: "it is switched off (this is the demo's unreachable printer)".into(),
    }
}

impl pl_printers::Moonraker for Printers {
    async fn post_json(
        &self,
        printer: &Printer,
        _path: &str,
        _body: &Value,
    ) -> Result<Value, pl_printers::Error> {
        if printer.name != "voron" {
            return Err(off(printer));
        }
        Ok(json!({"result": {"status": {
            "extruder": {"temperature": 31.4, "target": 0.0, "pressure_advance": 0.015},
            "heater_bed": {"temperature": 29.0, "target": 0.0},
            "toolhead": {"max_velocity": 500.0, "max_accel": 20000.0, "square_corner_velocity": 9.0},
            "print_stats": {"state": "cancelled", "filename": SAMPLE_NAME},
            "configfile": {"settings": {
                "extruder": {"nozzle_diameter": 0.6, "pressure_advance": 0.015,
                             "max_extrude_cross_section": 4.0},
                "printer": {"kinematics": "corexy", "max_velocity": 500, "max_accel": 20000},
                "input_shaper": {"shaper_type_x": "mzv", "shaper_freq_x": 62.4,
                                 "shaper_type_y": "mzv", "shaper_freq_y": 45.8}
            }}
        }}}))
    }

    async fn get_json(&self, printer: &Printer, _path: &str) -> Result<Value, pl_printers::Error> {
        if printer.name != "voron" {
            return Err(off(printer));
        }
        Ok(
            json!({"result": {"klippy_state": "ready", "klippy_connected": true,
                             "failed_components": []}}),
        )
    }

    async fn get_bytes(
        &self,
        printer: &Printer,
        _path: &str,
        _max: usize,
    ) -> Result<Vec<u8>, pl_printers::Error> {
        if printer.name != "voron" {
            return Err(off(printer));
        }
        Ok(sample_gcode().into_bytes())
    }
}

/// The model: three answers, two of which agree, each after a pause.
struct Model {
    calls: AtomicUsize,
    pause: Duration,
}

impl pl_llm::Llm for Model {
    async fn complete(&self, _body: &Value) -> Result<String, pl_llm::Error> {
        tokio::time::sleep(self.pause).await;
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(answers()[n % 3].to_string())
    }

    fn model(&self) -> &str {
        "demo-vl"
    }
}

/// What the scripted model says. Written to be plausible *and* imperfect: one
/// sample disagrees about the fault, one invents a setting, one recommends the
/// value a setting already has, and one asks for more retraction although the
/// file rules it out — so the page shows what it does with each.
fn answers() -> [Value; 3] {
    let purge = json!({
        "action": "Purge 50 mm in the air at 280 °C: M83, then G1 E50 F300",
        "if_so": "Popping, steam or a blistered strand means the spool is damp. Dry it before changing any setting.",
        "if_not": "A smooth, even strand clears moisture. Go on to the first change.",
        "minutes": 2
    });
    let hot = json!({
        "summary": "The print ran hot and fast for this filament, so the nozzle oozed on every trip between parts. Two layers of each box were also laid over empty space. Cap the flow first, then lower the temperature.",
        "causes": [
            {"fault": "stringing", "param": "nozzle_temperature", "confidence": 0.7,
             "evidence": "280 °C is the top of the profile's 240 to 280 °C range, and the nozzle makes 119 long trips between parts",
             "basis": "file", "metric": "string_area_mm2", "prediction": 40},
            {"fault": "wet_filament", "param": "filament_moisture_hours_dry", "confidence": 0.35,
             "evidence": "fine hairs and small blobs on every face in the photo; nothing says whether the spool was dried",
             "basis": "photo", "metric": "string_area_mm2", "prediction": 90},
            {"fault": "sagging_top", "param": "sparse_infill_pattern", "confidence": 0.5,
             "evidence": "at z 7.4 mm solid infill is laid at 200 mm/s with nothing under most of it",
             "basis": "file", "metric": "", "prediction": 0}
        ],
        "changes": [
            {"setting": "filament_max_volumetric_speed", "direction": "down", "value": 12, "current": 65,
             "why": "The limit is 65 mm³/s and the file never asks for more than 39, so nothing caps the flow. 12 holds the walls near 100 mm/s.",
             "confidence": 0.7, "order": 1},
            {"setting": "nozzle_temperature", "direction": "down", "value": 260, "current": 280,
             "why": "280 °C is the top of the filament's range. Cooler plastic runs less by itself on the long trips between parts.",
             "confidence": 0.7, "order": 2},
            {"setting": "sparse_infill_pattern", "direction": "set", "value": "gyroid", "current": "lightning",
             "why": "Lightning leaves the roof at z 7.4 mm with nothing under it. Gyroid fills the part.",
             "confidence": 0.55, "order": 3},
            {"setting": "reduce_crossing_wall", "direction": "set", "value": true, "current": false,
             "why": "Trips pass over an outer wall on every layer; each crossing can leave a blob on a visible face.",
             "confidence": 0.5, "order": 4},
            {"setting": "retraction_length", "direction": "up", "value": 1.8, "current": 1.2,
             "why": "Strings between the parts.", "confidence": 0.3, "order": 5},
            {"setting": "anti_ooze_mode", "direction": "set", "value": "on", "current": null,
             "why": "Stops the nozzle oozing on travel.", "confidence": 0.2, "order": 6}
        ],
        "ruled_out": [],
        "checks": [
            purge,
            {"action": "Weigh the spool, dry it at 80 °C for 4 hours, weigh it again",
             "if_so": "Any weight it lost was water in the filament.",
             "if_not": "No loss means the spool was dry, and heat is the cause.",
             "minutes": 245}
        ],
        "cannot_tell_apart": ["stringing from heat vs stringing from a damp spool"],
        "measurements_needed": ["string area between two towers 100 mm apart, mm², before and after drying"]
    });
    let mut hot_again = hot.clone();
    hot_again["summary"] = json!(
        "Too hot and too fast for carbon-fibre ASA: the nozzle strings on every long trip, and the lid of each box is printed over a hollow. Cap the flow first."
    );
    hot_again["changes"] = json!([
        {"setting": "filament_max_volumetric_speed", "direction": "down", "value": 14, "current": 65,
         "why": "65 mm³/s limits nothing; the file peaks at 39.", "confidence": 0.65, "order": 1},
        {"setting": "nozzle_temperature", "direction": "down", "value": 260, "current": 280,
         "why": "The top of the profile's range; lower it to cut ooze.", "confidence": 0.7, "order": 2},
        {"setting": "sparse_infill_pattern", "direction": "set", "value": "gyroid", "current": "lightning",
         "why": "Puts plastic under the roof at z 7.4 mm.", "confidence": 0.6, "order": 3},
        {"setting": "reduce_crossing_wall", "direction": "set", "value": "on", "current": "off",
         "why": "Keeps travel off the outer walls.", "confidence": 0.45, "order": 4},
        {"setting": "wipe", "direction": "set", "value": "on", "current": "on",
         "why": "Wipes the nozzle before a trip.", "confidence": 0.3, "order": 5}
    ]);
    hot_again["checks"] = json!([hot["checks"][0]]);
    let starved = json!({
        "summary": "Gap fill asks for 39 mm³/s and this hotend melts 24, so the thin sections come out starved. The volumetric limit is not doing its job.",
        "causes": [
            {"fault": "under_extrusion", "param": "filament_max_volumetric_speed", "confidence": 0.6,
             "evidence": "gap fill peaks at 39 mm³/s against a measured ceiling of 24",
             "basis": "file", "metric": "line_width_mm", "prediction": 0.55},
            {"fault": "stringing", "param": "nozzle_temperature", "confidence": 0.4,
             "evidence": "280 °C at the top of the profile's range", "basis": "file",
             "metric": "string_area_mm2", "prediction": 40}
        ],
        "changes": [
            {"setting": "filament_max_volumetric_speed", "direction": "down", "value": 12, "current": 65,
             "why": "Brings every feature under the 24 mm³/s this hotend melts, with room to spare.",
             "confidence": 0.75, "order": 1},
            {"setting": "wall_generator", "direction": "set", "value": "arachne", "current": "classic",
             "why": "240 gap-fill pieces, all under 2 mm: fixed-width walls do not fit these parts.",
             "confidence": 0.5, "order": 2}
        ],
        "ruled_out": [{"lever": "filament_flow_ratio", "because": "walls are within the ceiling at 23.5 mm³/s; only gap fill exceeds it"}],
        "checks": [
            {"action": "Measure the thickness of one box wall with calipers",
             "if_so": "Under 1.3 mm for two 0.69 mm lines means the walls are starved as well.",
             "if_not": "About 1.38 mm means the walls are sound and only the gap fill is thin.",
             "minutes": 1}
        ],
        "cannot_tell_apart": ["under_extrusion vs a partial clog"],
        "measurements_needed": ["wall thickness, mm"]
    });
    [hot, hot_again, starved]
}

/// The demo backend: the real pipeline between a canned fleet and a scripted
/// model.
pub struct Demo {
    cfg: RwLock<Config>,
    saved: RwLock<bool>,
    pause: Duration,
}

impl Default for Demo {
    fn default() -> Self {
        Self::new(Duration::from_millis(1400))
    }
}

fn fleet() -> Config {
    let mut cfg = Config::from_json(
        r#"{
            "printers": [
                {"name": "voron", "label": "Voron Trident 300", "url": "http://voron.demo:7125",
                 "nozzle_mm": 0.6, "layer_height_mm": 0.2, "max_volumetric_speed_mm3_s": 24},
                {"name": "mini", "label": "Mini (switched off)", "url": "http://mini.demo:7125",
                 "nozzle_mm": 0.4, "layer_height_mm": 0.2}
            ],
            "llm": {"base_url": "http://model.demo:8000/v1", "model": "demo-vl",
                    "samples": 3, "temperature": 0.6}
        }"#,
        "demo",
    )
    .unwrap_or_else(|_| Config::offline());
    // Nothing a visitor does in a demo is written to disk.
    cfg.web.record_path = None;
    cfg
}

impl Demo {
    /// A demo whose model takes `pause` over each answer, so the waiting state
    /// of the page can be seen. Tests pass zero.
    #[must_use]
    pub fn new(pause: Duration) -> Self {
        Self {
            cfg: RwLock::new(fleet()),
            saved: RwLock::new(false),
            pause,
        }
    }

    fn read(&self) -> Config {
        self.cfg
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn health_of(printer: &Printer) -> Health {
        let up = printer.name == "voron";
        Health {
            name: printer.name.clone(),
            label: printer.display().to_string(),
            moonraker: up,
            klippy_state: if up { "ready" } else { "unknown" }.into(),
            failed_components: vec![],
            state_message: None,
            problem: (!up).then(|| off(printer).to_string()),
        }
    }

    fn settings_view(&self) -> Value {
        let mut v = settings_json(&self.read());
        v["provenance"] = json!({});
        v["overlay"] = json!({});
        v["overlay_path"] = json!("nowhere: the demo keeps settings in memory");
        v["config_file"] = Value::Null;
        v["has_saved_settings"] = json!(
            *self
                .saved
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        );
        v
    }
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The demo printer's print history, newest first.
fn jobs() -> Vec<PrintJob> {
    let t = now();
    let job = |id: &str,
               name: &str,
               status: &str,
               ago_min: f64,
               ran_min: f64,
               layers: f64,
               msg: Option<&str>| {
        let end = t - ago_min * 60.0;
        PrintJob {
            job_id: id.into(),
            filename: name.into(),
            status: status.into(),
            exists: true,
            start_time: end - ran_min * 60.0 - 240.0,
            end_time: end,
            print_duration: ran_min * 60.0,
            total_duration: ran_min * 60.0 + 240.0,
            filament_mm: ran_min * 210.0,
            layer_height: 0.2,
            first_layer_height: 0.2,
            layer_count: layers,
            object_height: layers * 0.2,
            message: msg.map(str::to_string),
        }
    };
    vec![
        job("0001F4", SAMPLE_NAME, "cancelled", 35.0, 27.0, 40.0, None),
        job(
            "0001F3",
            "bracket_v3_PETG.gcode",
            "error",
            60.0 * 5.0,
            6.0,
            120.0,
            Some("Move exceeds maximum extrusion (1.42mm^2 vs 0.64mm^2)"),
        ),
        job(
            "0001F2",
            // A name as OrcaSlicer writes one, long and with nowhere to break:
            // the page has to fit it on a small phone.
            "Voron_Design_Cube_v7_PLA_0.2mm_48m.gcode",
            "completed",
            60.0 * 26.0,
            48.0,
            240.0,
            None,
        ),
        job(
            "0001F1",
            "enclosure/lid_ASA.gcode",
            "completed",
            60.0 * 49.0,
            192.0,
            110.0,
            None,
        ),
        job(
            "0001F0",
            "gear_PA-CF.gcode",
            "cancelled",
            60.0 * 74.0,
            14.0,
            90.0,
            None,
        ),
        job(
            "0001EF",
            "calibration/flow_cube.gcode",
            "completed",
            60.0 * 98.0,
            22.0,
            100.0,
            None,
        ),
        job(
            "0001EE",
            "enclosure/hinge_ASA.gcode",
            "completed",
            60.0 * 122.0,
            65.0,
            180.0,
            None,
        ),
        job(
            "0001ED",
            "spool_holder_PETG.gcode",
            "completed",
            60.0 * 170.0,
            310.0,
            420.0,
            None,
        ),
    ]
}

fn files_of() -> Vec<GcodeFile> {
    jobs()
        .into_iter()
        .map(|j| GcodeFile {
            filename: j.filename,
            modified: j.start_time - 600.0,
            size: (j.print_duration * 2600.0) as u64,
            slicer: Some("OrcaSlicer".into()),
            slicer_version: Some("2.5.0".into()),
            estimated_time: j.print_duration,
            filament_total: j.filament_mm,
            layer_height: 0.2,
            first_layer_height: 0.2,
            object_height: j.object_height,
            nozzle_diameter: vec![0.6],
        })
        .collect()
}

impl Backend for Demo {
    async fn diagnose(&self, ask: &Ask, on: OnStage<'_>) -> Result<Report, pl_diagnose::Error> {
        let engine = Engine {
            cfg: self.read(),
            moonraker: Printers,
            llm: Model {
                calls: AtomicUsize::new(0),
                pause: self.pause,
            },
        };
        engine.diagnose_with(ask, on).await
    }

    async fn health_one(&self, name: &str) -> Result<Health, Error> {
        self.read()
            .printer(name)
            .map(Self::health_of)
            .ok_or_else(|| Error::NotFound(format!("no printer {name:?}")))
    }

    async fn health_all(&self) -> Vec<Health> {
        self.read().printers.iter().map(Self::health_of).collect()
    }

    async fn files(&self, name: &str) -> Result<Vec<GcodeFile>, Error> {
        Ok(if name == "voron" {
            files_of()
        } else {
            Vec::new()
        })
    }

    async fn history(
        &self,
        name: &str,
        limit: usize,
        offset: usize,
        needle: Option<String>,
    ) -> Result<Value, Error> {
        let cfg = self.read();
        let printer = cfg
            .printer(name)
            .ok_or_else(|| Error::NotFound(format!("no printer {name:?}")))?;
        if name != "voron" {
            return Err(Error::Printer(off(printer)));
        }
        let all = jobs();
        let searched = all.len();
        if let Some(q) = needle
            .map(|q| q.trim().to_lowercase())
            .filter(|q| !q.is_empty())
        {
            let hits: Vec<PrintJob> = all
                .into_iter()
                .filter(|j| j.filename.to_lowercase().contains(&q))
                .collect();
            return Ok(json!({
                "printer": name, "query": q, "total": hits.len(), "offset": 0,
                "has_more": hits.len() > limit,
                "jobs": hits.into_iter().take(limit).collect::<Vec<_>>(),
                "searched": searched,
            }));
        }
        let total = all.len();
        let page: Vec<PrintJob> = all.into_iter().skip(offset).take(limit).collect();
        Ok(json!({
            "printer": name, "total": total, "offset": offset,
            "has_more": offset + page.len() < total,
            "jobs": page,
        }))
    }

    async fn start(&self, name: &str, filename: &str) -> Result<Value, Error> {
        Ok(json!({"demo": true, "printer": name, "would_start": filename}))
    }

    async fn probe_llm(&self) -> Result<Value, String> {
        Ok(json!([{"id": "demo-vl"}]))
    }

    async fn test_printer(&self, url: &str, _api_key: Option<String>) -> Value {
        if let Err(e) = check_base_url(url) {
            return json!({"url": url, "ok": false, "problem": e});
        }
        let cfg = self.read();
        let known = cfg
            .printers
            .iter()
            .find(|p| p.base_url().trim_end_matches('/') == url.trim().trim_end_matches('/'));
        let h = match known {
            Some(p) => Self::health_of(p),
            // Anything else typed into the demo is taken to be reachable: there
            // is no network here to say otherwise.
            None => Health {
                name: "probe".into(),
                label: "probe".into(),
                moonraker: true,
                klippy_state: "ready".into(),
                failed_components: vec![],
                state_message: None,
                problem: None,
            },
        };
        let mut v = health_json(&h);
        v["url"] = json!(url);
        if h.ok() {
            v["gcode_files"] = json!(files_of().len());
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
        let offered = model
            .as_deref()
            .is_none_or(|m| m.trim().is_empty() || m == "demo-vl");
        let mut v = json!({
            "base_url": base_url,
            "responses_url": responses_url_of(base_url),
            "key_used": api_key.is_some_and(|k| !k.trim().is_empty()),
            "ok": offered,
            "models": ["demo-vl"],
            "count": 1,
        });
        if let Some(m) = model.filter(|_| !offered) {
            v["model"] = json!(m);
            v["problem"] = json!(format!("{m:?} is not offered by this endpoint"));
        }
        v
    }

    fn settings(&self) -> Value {
        self.settings_view()
    }

    fn save_settings(&self, mut patch: Overlay) -> Result<Value, Error> {
        let mut next = self.read();
        patch.carry_over(&next);
        patch.apply(&mut next);
        next.validate()
            .map_err(|e| Error::BadRequest(e.to_string()))?;
        next.web.record_path = None;
        *self
            .cfg
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        *self
            .saved
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        Ok(self.settings_view())
    }

    fn reset_settings(&self) -> Result<Value, Error> {
        *self
            .cfg
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fleet();
        *self
            .saved
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        Ok(self.settings_view())
    }

    fn config(&self) -> Config {
        self.read()
    }

    fn demo(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_file_fails_the_way_the_worked_case_did() {
        let program = sample_gcode();
        assert!(program.len() < 400_000, "{} bytes", program.len());
        let cfg = fleet();
        let printer = cfg.printer("voron").expect("the demo printer");
        let study = pl_diagnose::study(&program, Some(printer), Some(cfg.ceiling_for(printer)));
        assert_eq!(study.features.layers, LAYERS);
        assert_eq!(study.features.objects.len(), 3);
        let ids: Vec<&str> = study
            .evidence
            .findings
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        for want in [
            "flow_over_ceiling",
            "limit_limits_nothing",
            "nozzle_hot",
            "long_trips_between_parts",
            "retraction_in_full",
            "solid_over_nothing",
            "long_bridge",
            "gap_fill_in_pieces",
            "wall_crossings",
            "wall_brakes",
        ] {
            assert!(ids.contains(&want), "the demo plate lost {want}: {ids:?}");
        }
        let lid = study
            .evidence
            .findings
            .iter()
            .find(|f| f.id == "solid_over_nothing")
            .unwrap();
        assert!(lid.text.contains("At z 7.4 mm"), "{}", lid.text);
        assert!(study.evidence.sliced_with.is_some());
    }

    #[tokio::test]
    async fn a_demo_diagnosis_is_the_real_pipeline_end_to_end() {
        let demo = Demo::new(Duration::ZERO);
        let seen = std::sync::Mutex::new(Vec::new());
        let report = demo
            .diagnose(
                &Ask {
                    printer: Some("voron".into()),
                    filename: Some(SAMPLE_NAME.into()),
                    ..Default::default()
                },
                &|s| seen.lock().unwrap().push(s),
            )
            .await
            .expect("the demo printer answers");
        assert_eq!(
            seen.lock().unwrap().len(),
            6,
            "read, measure, three answers, check"
        );
        let d = &report.diagnosis;
        assert_eq!(d.agreement.usable, 3);
        assert_eq!(d.agreement.votes, 2, "two of three name stringing");
        assert_eq!(d.changes[0].key, "filament_max_volumetric_speed");
        assert_eq!(d.changes[0].support, 3);
        assert_eq!(
            d.changes[0].value,
            Some(12.0),
            "the middle of 12, 14 and 12"
        );
        assert_eq!(d.changes[0].current.as_deref(), Some("65"));
        assert_eq!(d.changes[0].current_from.as_deref(), Some("file"));
        // The invented setting and the no-op are dropped, and said to be.
        let dropped: Vec<&str> = d.rejected.iter().map(|r| r.setting.as_str()).collect();
        assert!(dropped.contains(&"anti_ooze_mode"), "{dropped:?}");
        assert!(dropped.contains(&"wipe"), "{dropped:?}");
        // More retraction is still listed, with what the file says about it.
        let retract = d
            .changes
            .iter()
            .find(|c| c.key == "retraction_length")
            .unwrap();
        assert!(retract.caution.is_some());
        assert!(d.ruled_out.iter().any(|r| r.measured));
        assert!(
            d.checks[0].action.starts_with("Measure"),
            "one minute comes first"
        );
        assert_eq!(report.printer.as_deref(), Some("voron"));

        // The printer that is switched off fails the way a real one does.
        let err = demo
            .diagnose(
                &Ask {
                    printer: Some("mini".into()),
                    filename: Some("x.gcode".into()),
                    ..Default::default()
                },
                &|_| {},
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not reachable"), "{err}");
    }

    #[test]
    fn settings_saved_in_a_demo_stay_in_memory() {
        let demo = Demo::new(Duration::ZERO);
        assert!(demo.demo());
        assert_eq!(demo.config().web.record_path, None);
        let patch: Overlay = serde_json::from_value(json!({"llm": {"samples": 2}})).unwrap();
        let saved = demo.save_settings(patch).unwrap();
        assert_eq!(saved["llm"]["samples"], 2);
        assert_eq!(saved["has_saved_settings"], true);
        assert_eq!(demo.config().web.record_path, None, "still nothing on disk");
        let bad: Overlay = serde_json::from_value(json!({"llm": {"samples": 99}})).unwrap();
        assert!(demo.save_settings(bad).is_err());
        assert_eq!(demo.reset_settings().unwrap()["llm"]["samples"], 3);
    }
}
