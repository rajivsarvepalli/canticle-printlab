//! The one-shot diagnosis: photos + the actual G-code + the printer's real
//! config → an ordered list of OrcaSlicer settings to change.
//!
//! This is the pragmatic front door to the loop in [`pl_loop`]. The full closed
//! loop wants a calibrated camera and a fault-injection corpus; this wants a
//! phone photo and a file that already failed. It keeps the two rules that make
//! the difference between advice and noise:
//!
//! 1. **The model gets numbers, not the file.** The G-code is parsed by
//!    [`pl_gcode`] into a few kilobytes of physical quantities — requested
//!    volumetric flow per layer, retraction counts, travel distribution, runtime
//!    overrides — and that digest is what the prompt carries. A 30 MB file in a
//!    context window buys nothing and costs the model's attention.
//! 2. **The model may only name settings that exist.** Every recommendation is
//!    checked against [`pl_orca`]'s catalog; a name that is not there is dropped
//!    and reported, and a value outside the sane envelope is clamped with the
//!    original shown. Nothing invented reaches the user's screen.
//!
//! Then the part people skip: **the verdict is sampled N times** and the
//! disagreement between samples is reported as the answer's uncertainty. Three
//! samples that name three different faults is a *result* — it means the evidence
//! does not identify the fault and a measurement is needed — not a failure to
//! prompt better.
//!
//! [`pl_loop`]: pl_loop
//! [`pl_gcode`]: pl_gcode::features

use base64::Engine as _;
use pl_config::{Config, Printer};
use pl_gcode::{
    features::{self, LayerStats},
    Extruder, FlowCeiling,
};
use pl_llm::Llm;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use thiserror::Error;

/// Errors before a diagnosis can be produced.
#[derive(Debug, Error)]
pub enum Error {
    /// The request named a printer that is not in the config.
    #[error("no printer named {name:?}; configured: {}", configured.join(", "))]
    UnknownPrinter {
        /// The name asked for.
        name: String,
        /// What is actually configured.
        configured: Vec<String>,
    },
    /// Nothing to analyze: no file on a printer, no pasted program.
    #[error("nothing to diagnose: give a printer + file, or the G-code text itself")]
    NoProgram,
    /// The printer could not supply the file or its state.
    #[error(transparent)]
    Printer(#[from] pl_printers::Error),
    /// The model could not be reached, or every sample failed.
    #[error("model failed ({ok} of {n} samples usable): {first}")]
    Model {
        /// Samples that returned usable JSON.
        ok: usize,
        /// Samples requested.
        n: usize,
        /// The first error, which is the one worth reading.
        first: String,
    },
    /// The model answered with something that is not the agreed JSON.
    #[error("model reply was not the agreed JSON: {0}")]
    Malformed(String),
}

/// One photograph, already base64'd. Kept as text so the HTTP layer and the CLI
/// can both hand one over without a shared image type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    /// Original filename, for the report.
    pub name: String,
    /// e.g. `image/jpeg`.
    pub media_type: String,
    /// Base64 of the bytes, no data-URL prefix.
    pub base64: String,
}

impl Image {
    /// Wrap raw bytes.
    #[must_use]
    pub fn from_bytes(name: &str, media_type: &str, bytes: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            media_type: media_type.to_string(),
            base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    /// Decoded size, approximated from the base64 length (used to reject a
    /// request that is secretly a video).
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        self.base64.len() * 3 / 4
    }
}

/// The print the photos came from, as recorded by Moonraker's history.
///
/// Chosen from a list rather than typed, which is why it exists as a type at all:
/// "this file, this attempt" carries facts no photo holds — that it failed at 82%,
/// that it ran six hours, that Klipper killed it with a move-out-of-range. That
/// last one reorders the whole hypothesis space, and the prompt says so.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintSource {
    /// Path relative to the printer's `gcodes/`.
    pub filename: String,
    /// Moonraker's job id, so a ledger entry can be tied back to a print.
    #[serde(default)]
    pub job_id: Option<String>,
    /// `completed`, `cancelled`, `error`, `in_progress`, `pending`.
    pub status: String,
    /// Unix seconds the print started.
    #[serde(default)]
    pub started_at: Option<f64>,
    /// Unix seconds it ended; `None` while running.
    #[serde(default)]
    pub ended_at: Option<f64>,
    /// Print-only duration, seconds.
    #[serde(default)]
    pub print_duration_s: f64,
    /// Including pauses and heat-up, seconds.
    #[serde(default)]
    pub total_duration_s: f64,
    /// Filament advanced, mm.
    #[serde(default)]
    pub filament_mm: f64,
    /// Layers the slicer expected.
    #[serde(default)]
    pub layer_count: f64,
    /// Layer height the job ran at, mm.
    #[serde(default)]
    pub layer_height_mm: f64,
    /// Klipper's own failure text, when there was one.
    #[serde(default)]
    pub message: Option<String>,
}

impl PrintSource {
    /// Take the context from one history entry.
    #[must_use]
    pub fn from_job(job: &pl_printers::PrintJob) -> Self {
        Self {
            filename: job.filename.clone(),
            job_id: Some(job.job_id.clone()),
            status: job.status.clone(),
            started_at: (job.start_time > 0.0).then_some(job.start_time),
            ended_at: (job.end_time > 0.0).then_some(job.end_time),
            print_duration_s: job.print_duration,
            total_duration_s: job.total_duration,
            filament_mm: job.filament_mm,
            layer_count: job.layer_count,
            layer_height_mm: job.layer_height,
            message: job.message.clone(),
        }
    }

    /// The facts, as prompt text.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut bits = vec![format!("status {}", self.status)];
        if self.print_duration_s > 0.0 {
            bits.push(format!(
                "printed for {}",
                human_duration(self.print_duration_s)
            ));
        }
        if self.total_duration_s > self.print_duration_s {
            bits.push(format!(
                "wall clock {} (so {} of pauses or heating)",
                human_duration(self.total_duration_s),
                human_duration(self.total_duration_s - self.print_duration_s)
            ));
        }
        if self.filament_mm > 0.0 {
            bits.push(format!("{:.0} mm filament", self.filament_mm));
        }
        if self.layer_count > 0.0 {
            bits.push(format!("{:.0} expected layers", self.layer_count));
        }
        if self.layer_height_mm > 0.0 {
            bits.push(format!("{:.2} mm layers", self.layer_height_mm));
        }
        if let Some(end) = self.ended_at.or(self.started_at) {
            let hours_ago =
                (time::OffsetDateTime::now_utc().unix_timestamp() as f64 - end) / 3600.0;
            if hours_ago > 0.0 && hours_ago < 24.0 * 400.0 {
                bits.push(format!("ended {:.1} h ago", hours_ago.max(0.0)));
            }
        }
        bits.join(", ")
    }
}

/// A duration the way a person says it. `0.0 h` for a 90-second test print is
/// not information, and short artifacts are exactly what a calibration loop
/// prints most of.
#[must_use]
pub fn human_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0 s".into();
    }
    if secs < 90.0 {
        return format!("{secs:.0} s");
    }
    if secs < 3600.0 {
        return format!("{:.0} min", secs / 60.0);
    }
    let h = secs / 3600.0;
    if h < 10.0 {
        return format!("{h:.1} h");
    }
    format!("{h:.0} h")
}

/// What was asked for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ask {
    /// Config printer name. Optional when `program` is supplied directly.
    #[serde(default)]
    pub printer: Option<String>,
    /// G-code path relative to the printer's `gcodes/`.
    #[serde(default)]
    pub filename: Option<String>,
    /// A program the caller already has, for offline use (`printlab diagnose
    /// --gcode file.gcode`). Takes precedence over `filename`.
    #[serde(default)]
    pub program: Option<String>,
    /// The operator's own words. Genuinely useful: "started at layer 200 after a
    /// filament change" is evidence no photo contains.
    #[serde(default)]
    pub notes: Option<String>,
    /// Photos, in the order they should be read.
    #[serde(default)]
    pub images: Vec<Image>,
    /// Which print the photos came from, when the caller picked one.
    #[serde(default)]
    pub source: Option<PrintSource>,
}

/// The printer, reduced to what a diagnosis needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterEvidence {
    /// Config name.
    pub name: String,
    /// Display label.
    pub label: String,
    /// Nozzle diameter, mm.
    pub nozzle_mm: f64,
    /// Nominal layer height, mm.
    pub layer_height_mm: f64,
    /// Filament diameter, mm.
    pub filament_diameter_mm: f64,
    /// Melt ceiling used to grade the file, mm³/s.
    pub ceiling_mm3_s: f64,
    /// Whether that ceiling was measured for this hotend or is the fallback.
    /// Printed in the prompt on purpose: an assumed ceiling makes the flow
    /// verdict weaker, and the model should say so rather than assert it.
    pub ceiling_measured: bool,
}

impl From<&Printer> for PrinterEvidence {
    fn from(p: &Printer) -> Self {
        Self {
            name: p.name.clone(),
            label: p.display().to_string(),
            nozzle_mm: p.nozzle_mm,
            layer_height_mm: p.layer_height_mm,
            filament_diameter_mm: p.filament_diameter_mm,
            // Filled in by `Evidence::from_program`, which knows the config.
            ceiling_mm3_s: 0.0,
            ceiling_measured: false,
        }
    }
}

/// Everything the model is told, in the shape it is told it in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    /// The printer, or `None` for a bare-file diagnosis with no machine.
    pub printer: Option<PrinterEvidence>,
    /// The file's derived numbers. See the module docs for why this is not the file.
    pub file: Value,
    /// Live Klipper state and config, condensed by [`pl_printers::condense`].
    /// `Null` when the printer was unreachable, which the prompt states aloud.
    pub state: Value,
    /// How many photos came with the request.
    pub image_count: usize,
    /// Whether the model can actually see them.
    pub images_delivered: bool,
    /// The operator's words.
    pub notes: Option<String>,
    /// The job these photos came from, when one was selected.
    #[serde(default)]
    pub source: Option<PrintSource>,
}

/// Build the file digest. The whole point is the size: this function's output is
/// kilobytes, and it is what replaces a multi-megabyte attachment.
#[must_use]
pub fn digest(program: &str, printer: Option<&Printer>, ceiling: Option<(f64, bool)>) -> Evidence {
    let extruder = Extruder {
        filament_diameter_mm: printer.map_or(1.75, |p| p.filament_diameter_mm),
    };
    let flow_ceiling = ceiling.map(|(flat, _)| FlowCeiling {
        flat_mm3_s: flat,
        curve: printer
            .map(|p| p.flow_ceiling_curve.iter().map(|[t, v]| (*t, *v)).collect())
            .unwrap_or_default(),
    });
    let feats = features::analyze(program, &extruder, flow_ceiling.as_ref());
    evidence_from(&feats, program.len(), printer, ceiling)
}

/// Same digest, from analysis already done (the CLI prints features and diagnoses
/// in one pass this way).
#[must_use]
pub fn evidence_from(
    feats: &features::Features,
    bytes: usize,
    printer: Option<&Printer>,
    ceiling: Option<(f64, bool)>,
) -> Evidence {
    let worst: Vec<&LayerStats> = {
        let mut v: Vec<&LayerStats> = feats.layer_stats.iter().collect();
        v.sort_by(|a, b| {
            b.max_flow_mm3_s
                .total_cmp(&a.max_flow_mm3_s)
                .then(b.long_travels.cmp(&a.long_travels))
        });
        v
    };
    let worst_layers: Vec<Value> = worst
        .iter()
        .take(8)
        .map(|l| {
            json!({
                "layer": l.layer,
                "z_mm": round(l.z_mm),
                "max_flow_mm3_s": round(l.max_flow_mm3_s),
                "path_mm": round(l.path_mm),
                "extruding_mm": round(l.extruding_mm),
                "retractions": l.retractions,
                "long_travels": l.long_travels,
                "byte": l.gcode_byte_start,
            })
        })
        .collect();
    let overrides: Vec<&String> = feats.firmware_overrides.iter().take(24).collect();

    let file = json!({
        "bytes": bytes,
        "lines": feats.lines,
        "layers": feats.layers,
        "height_mm": round(feats.height_mm),
        "filament_mm": round(feats.filament_mm),
        "est_minutes": round(feats.min_minutes),
        "retractions": feats.retractions,
        "median_travel_mm": round(feats.median_travel_mm),
        "worst_layers": worst_layers,
        "runtime_overrides": overrides,
        "runtime_override_count": feats.firmware_overrides.len(),
        "flow": feats.flow.as_ref().map(|f| json!({
            "ceiling_mm3_s": round(f.ceiling_mm3_s),
            "max_observed_mm3_s": round(f.max_observed_mm3_s),
            "at_layer": f.max_layer,
            "violating_moves": f.violating_moves,
            "extruding_moves": f.extruding_moves,
            "violation_rate": round(f.violation_rate),
            "violating_layer_range": f.violating_layer_range.map(|(a,b)| [a,b]),
            "worst_byte": f.max_byte,
            "verdict": f.summary(),
        })),
    });

    Evidence {
        printer: printer.map(|p| {
            let mut pe = PrinterEvidence::from(p);
            if let Some((c, measured)) = ceiling {
                pe.ceiling_mm3_s = c;
                pe.ceiling_measured = measured;
            }
            pe
        }),
        file,
        state: Value::Null,
        image_count: 0,
        images_delivered: false,
        notes: None,
        source: None,
    }
}

fn round(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1e4).round() / 1e4
    } else {
        v
    }
}

// ---------------------------------------------------------------------------
// The answer, as it must arrive
// ---------------------------------------------------------------------------

/// A cause the model believes is in play.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Cause {
    /// Fault family, ideally one of [`pl_causal`]'s ids.
    pub fault: String,
    /// The parameter it points at, e.g. `pressure_advance`.
    #[serde(default)]
    pub param: Option<String>,
    /// 0..1. Ordinal at best, and treated as such.
    #[serde(default)]
    pub confidence: f64,
    /// Which number or which photo region supports it.
    #[serde(default)]
    pub evidence: Option<String>,
    /// The one metric this cause predicts, e.g. `line_width_mm`. Empty when the
    /// model will not commit to a number — and then the cause is untestable by
    /// [`pl_causal::rank_tests`], which is the point of asking.
    #[serde(default)]
    pub metric: String,
    /// The value predicted for [`Cause::metric`] if this cause is right.
    #[serde(default)]
    pub prediction: Option<f64>,
}

/// One recommended change, before validation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RawChange {
    /// The setting name the model chose. Must match the catalog.
    #[serde(default, alias = "name", alias = "key", alias = "parameter")]
    pub setting: String,
    /// `up` | `down` | `set` | `both`.
    #[serde(default)]
    pub direction: Option<String>,
    /// The suggested value: a number, or an option name for a choice setting.
    #[serde(default)]
    pub value: Option<Value>,
    /// What it is now, if the model read it from the evidence.
    #[serde(default)]
    pub current: Option<Value>,
    /// One sentence of mechanism, not of reassurance.
    #[serde(default)]
    pub why: Option<String>,
    /// 0..1.
    #[serde(default)]
    pub confidence: Option<f64>,
    /// 1 = change this first and nothing else.
    #[serde(default)]
    pub order: Option<usize>,
}

/// One sample's answer.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Suggestion {
    /// Two or three sentences for the human.
    #[serde(default)]
    pub summary: String,
    /// Ranked candidate causes.
    #[serde(default)]
    pub causes: Vec<Cause>,
    /// Recommended settings changes.
    #[serde(default)]
    pub changes: Vec<RawChange>,
    /// Faults the evidence cannot separate — the honest answer, and the reason
    /// a test print exists.
    #[serde(default)]
    pub cannot_tell_apart: Vec<String>,
    /// Measurements that would settle it.
    #[serde(default)]
    pub measurements_needed: Vec<String>,
}

/// The JSON schema the model is held to.
///
/// Written the way strict mode requires — every property listed, nothing
/// additional — but also useful when `json_schema` is off, because the same
/// shape is spelled out in the prompt text.
#[must_use]
pub fn schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "causes", "changes", "cannot_tell_apart", "measurements_needed"],
        "properties": {
            "summary": {"type": "string", "description": "Two or three sentences: what you think happened and what the single most likely fix is."},
            "causes": {
                "type": "array",
                "description": "Ranked candidate causes, most likely first.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["fault", "param", "confidence", "evidence", "metric", "prediction"],
                    "properties": {
                        "fault": {"type": "string", "description": "snake_case fault id, e.g. under_extrusion"},
                        "param": {"type": "string", "description": "the parameter it points at, e.g. pressure_advance"},
                        "confidence": {"type": "number"},
                        "evidence": {"type": "string", "description": "the number or photo region this rests on; 'the photo' alone is not evidence"},
                        "metric": {"type": "string", "description": "the metric this cause predicts, snake_case with units, e.g. line_width_mm; empty string if you will not commit"},
                        "prediction": {"type": "number", "description": "the value predicted for that metric if this cause is right; 0 if unknown"}
                    }
                }
            },
            "changes": {
                "type": "array",
                "description": "Settings to change in OrcaSlicer, order 1 first. Names must come from the given catalog.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["setting", "direction", "value", "current", "why", "confidence", "order"],
                    "properties": {
                        "setting": {"type": "string"},
                        "direction": {"type": "string", "enum": ["up", "down", "set", "both"]},
                        "value": {"description": "number for numeric settings, option name for a choice setting"},
                        "current": {"description": "the value in the evidence, or null if unknown"},
                        "why": {"type": "string"},
                        "confidence": {"type": "number"},
                        "order": {"type": "integer"}
                    }
                }
            },
            "cannot_tell_apart": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Pairs of faults this evidence cannot distinguish, e.g. 'under_extrusion vs over_extrusion'."
            },
            "measurements_needed": {
                "type": "array",
                "items": {"type": "string"},
                "description": "The measurement, in units, that would settle each unresolved pair."
            }
        }
    })
}

/// The artifacts the service can hand you to settle an argument, built from
/// [`pl_patterns`] so the ids and metrics cannot drift from the generators.
#[must_use]
pub fn test_catalog() -> Vec<pl_causal::Test> {
    use pl_patterns::{Artifact, CornerGrid, LineWidthStrip};
    let strip = LineWidthStrip::default();
    let corners = CornerGrid::default();
    vec![
        pl_causal::Test {
            id: strip.id(),
            metric: strip.metric().to_string(),
            minutes: 3.0,
            runtime_only: false,
        },
        pl_causal::Test {
            id: corners.id(),
            metric: corners.metric().to_string(),
            minutes: 8.0,
            runtime_only: true,
        },
        pl_causal::Test {
            id: "control_cube@1".into(),
            metric: "mass_g".into(),
            minutes: 22.0,
            runtime_only: false,
        },
        pl_causal::Test {
            id: "retraction_tower@1".into(),
            metric: "string_area_mm2".into(),
            minutes: 12.0,
            runtime_only: true,
        },
    ]
}

/// Turn the model's causes into [`pl_causal`] hypotheses, which is what makes
/// the discriminating-test ranking work at all.
#[must_use]
pub fn hypotheses(causes: &[Cause]) -> Vec<pl_causal::Hypothesis> {
    causes
        .iter()
        .filter(|c| !c.metric.is_empty() && c.prediction.is_some())
        .map(|c| pl_causal::Hypothesis {
            fault: pl_causal::Fault::new(&c.fault),
            param: c.param.clone().unwrap_or_default(),
            p: c.confidence.clamp(0.01, 0.99),
            predictions: vec![(c.metric.clone(), c.prediction.unwrap_or_default())],
        })
        .collect()
}

/// Which test to print to separate the causes, cheapest-decisive first.
///
/// The score is `separation * coverage / minutes`, so a three-minute strip that
/// the two leading causes disagree about by 0.14 mm beats a 95-minute reprint
/// that they disagree about by 0.05 mm. This is the idea the whole project is
/// built on, applied to a one-shot answer: the model's job is to say what it
/// thinks, this function's job is to say what would prove it wrong.
#[must_use]
pub fn recommend_tests(causes: &[Cause]) -> Vec<Value> {
    let hs = hypotheses(causes);
    pl_causal::rank_tests(&test_catalog(), &hs)
        .into_iter()
        .filter(|r| r.score > 0.0)
        .take(3)
        .map(|r| {
            let separates = pl_loop::competing_faults(&hs, &r.test.metric)
                .into_iter()
                .map(|f| f.to_string())
                .collect::<Vec<_>>();
            let runtime = r
                .test
                .runtime_only
                .then(|| sweep_scripts(&r.test.id, &r.test.metric, &hs))
                .filter(|v: &Vec<String>| !v.is_empty())
                .map(|v| v.join("
"));
            json!({
                "id": r.test.id,
                "metric": r.test.metric,
                "minutes": r.test.minutes,
                "separates": separates,
                "separation": (r.separation * 1e4).round() / 1e4,
                "why": format!(
                    "the causes disagree about {metric} by {sep:.3}, which one {:.0}-minute print settles",
                    r.test.id, metric = r.test.metric, sep = r.separation
                ),
                "generate": slug(&r.test.id).map(|artifact| {
                    format!("printlab sweep {artifact} --out {id}.gcode", id = r.test.id)
                }),
                "runtime_scripts": runtime,
            })
        })
        .collect()
}

/// The `printlab sweep` argument that regenerates an artifact, so the report
/// tells you how to make the thing it is asking for. Unknown artifacts have no
/// generator yet, and the report says so rather than inventing a command.
fn slug(id: &str) -> Option<&'static str> {
    match id.split('@').next().unwrap_or(id) {
        "line_width_strip" => Some("line-width"),
        "corner_grid" => Some("corners"),
        _ => None,
    }
}

/// The Klipper lines that sweep a runtime-testable artifact's parameter.
fn sweep_scripts(test_id: &str, metric: &str, hs: &[pl_causal::Hypothesis]) -> Vec<String> {
    let values: Vec<f64> = {
        let mut v: Vec<f64> = hs.iter().filter_map(|h| h.predicts(metric)).collect();
        v.sort_by(f64::total_cmp);
        v.dedup();
        v
    };
    let tunable = match test_id {
        "corner_grid@1" => Some(pl_moonraker::Tunable::PressureAdvance),
        "retraction_tower@1" => Some(pl_moonraker::Tunable::RetractionLength),
        _ => None,
    };
    let Some(t) = tunable else {
        return Vec::new();
    };
    values
        .into_iter()
        .map(|v| t.script(v))
        .chain(std::iter::once(t.script(0.0)))
        .collect()
}

// ---------------------------------------------------------------------------
// The validated answer
// ---------------------------------------------------------------------------

/// A change that survived validation, ready to render.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    /// OrcaSlicer config key.
    pub key: String,
    /// The label OrcaSlicer shows.
    pub label: String,
    /// `Prepare > Filament > Settings > Pressure advance`.
    pub path: String,
    /// Which dialog, as text: filament / process / machine / external.
    pub scope: String,
    /// What scope means for where to look, e.g. "per-filament".
    pub scope_note: String,
    /// Unit, empty for choices.
    pub unit: String,
    /// The suggested numeric value, when the setting is numeric.
    #[serde(default)]
    pub value: Option<f64>,
    /// The suggested option, when the setting is a choice.
    #[serde(default)]
    pub value_text: Option<String>,
    /// The value it has now, as reported by the model from the evidence.
    #[serde(default)]
    pub current: Option<String>,
    /// `up` / `down` / `set` / `both`.
    pub direction: String,
    /// Mechanism, in the model's words.
    pub why: String,
    /// 0..1 after aggregation.
    pub confidence: f64,
    /// How many of the successful samples recommended this same change.
    pub support: usize,
    /// Set when the model's value was outside the sane envelope and had to be
    /// pulled back. The original is kept so the reaching is visible.
    #[serde(default)]
    pub clamped_from: Option<f64>,
    /// A Klipper line that tests this without re-slicing, when the knob is
    /// runtime-settable. This is what makes a confirmation print minutes, not
    /// hours.
    #[serde(default)]
    pub runtime_script: Option<String>,
}

/// A recommendation the model made that could not be honoured, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Rejected {
    /// The name the model used.
    pub setting: String,
    /// Why it was dropped.
    pub reason: String,
}

/// How much the samples agreed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Agreement {
    /// Samples requested.
    pub requested: usize,
    /// Samples that parsed.
    pub usable: usize,
    /// The winning top-level fault.
    pub primary: Option<String>,
    /// Votes for it.
    pub votes: usize,
    /// `votes / usable`, in 0..=1. The answer's error bar.
    pub fraction: f64,
    /// Each sample's top fault, so the UI can show the spread.
    pub per_sample: Vec<String>,
}

/// The whole validated verdict.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Diagnosis {
    /// Prose for the human.
    pub summary: String,
    /// Ranked causes.
    pub causes: Vec<Cause>,
    /// Ordered changes.
    pub changes: Vec<Change>,
    /// Dropped recommendations.
    pub rejected: Vec<Rejected>,
    /// What the evidence cannot separate.
    pub cannot_tell_apart: Vec<String>,
    /// What to measure next.
    pub measurements_needed: Vec<String>,
    /// Sample agreement.
    pub agreement: Agreement,
}

/// A completed run: the answer plus everything it was based on.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// `diag-YYYYMMDDTHHMMSSZ-n`, for the ledger and for pointing at a run later.
    pub id: String,
    /// RFC 3339 UTC.
    pub created_at: String,
    /// Seconds the model took, summed across samples.
    pub model_seconds: f64,
    /// The model that answered.
    pub model: String,
    /// The printer, if a printer was involved.
    pub printer: Option<String>,
    /// The file, if one was pulled from a printer.
    pub file: Option<String>,
    /// Exactly the evidence the model saw (images as names, not bytes).
    pub evidence: Value,
    /// The verdict.
    pub diagnosis: Diagnosis,
    /// Which artifact to print to settle the argument, cheapest-decisive first.
    /// Empty when the causes made no numeric predictions, which is itself a
    /// finding: nothing the machine can print separates them.
    pub recommended_tests: Vec<Value>,
    /// Non-fatal findings: a sample failed, the ceiling was assumed, images were
    /// requested but the endpoint is text-only.
    pub warnings: Vec<String>,
}

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// A sortable, filesystem-safe id for one run.
#[must_use]
pub fn new_id() -> String {
    let now = time::OffsetDateTime::now_utc();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) % 1000;
    format!(
        "diag-{:04}{:02}{:02}T{:02}{:02}{:02}Z-{:03}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        seq
    )
}

/// RFC 3339 UTC, second resolution.
#[must_use]
pub fn now_utc() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

// ---------------------------------------------------------------------------
// The prompt
// ---------------------------------------------------------------------------

/// The system instructions.
///
/// Every sentence here exists because its absence produced a bad answer once.
/// The three that matter most: *do not name a setting outside the catalog*;
/// *the numbers outrank the photograph*; *say what you cannot tell apart*.
#[must_use]
pub fn instructions(cfg: &Config) -> String {
    let mut s = String::new();
    s.push_str(
        "You are a diagnosis engineer for FDM prints running Klipper, sliced in \
         OrcaSlicer. You are given measurements, not vibes: a numeric digest of \
         the exact G-code that printed the bad part, the printer's live Klipper \
         configuration, and photographs.\n\n\
         YOUR JOB\n\
         Decide which fault family explains the evidence, then name the specific \
         OrcaSlicer settings to change, in the order they should be tried. You are \
         not being paid for confidence; you are being paid for being right about \
         which one thing to change first.\n\n\
         RULES\n\
         1. `changes[].setting` MUST be a key from the catalog below. If the fix you \
            want is not in the catalog, put it in `measurements_needed` or say so in \
            `summary` instead - never invent a key name.\n\
         2. The numbers outrank the photograph. If `flow.max_observed_mm3_s` exceeds \
            the ceiling, the hotend cannot melt what the file asked for and that is \
            the primary cause whatever the surface looks like. If the ceiling is \
            marked ASSUMED, say so and treat the verdict as provisional.\n\
         3. One change per print. Order the list; say explicitly that items after \
            the first are only to be tried after the first is measured. Changing two \
            things at once teaches you nothing about either.\n\
         4. Symptoms are shared by many causes. If the evidence cannot separate two \
            faults, list the pair in `cannot_tell_apart` and the measurement that \
            would settle it in `measurements_needed` - with units, e.g. \"measured \
            line width at the wall, mm\". That is a correct answer, not a failure.\n\
         5. Prefer a change that Klipper can test at runtime (marked below) over one \
            needing a re-slice, when both explain the evidence: it costs minutes \
            instead of hours.\n\
         6. Give a `value`, not only a direction. Use OrcaSlicer's units. Move the \
            smallest amount that could plausibly fix it: for flow-type ratios a first \
            step is +/-0.01 to 0.03, for temperatures 5-10 C, for speeds 10-20%.\n\
         7. `why` must cite the evidence: a number, a layer, a config value, or a \
            named region of a photo. \"This usually helps\" is not a reason.\n\
         8. Do not recommend cosmetic or unrelated settings. Do not recommend \
            changing more than 4 settings. Never recommend a value outside the \
            min/max shown in the catalog.\n\
         8b. For every cause, name the ONE metric it predicts and the number you \
            expect there if it is true (`metric` + `prediction`, in the units you \
            name). A cause with no number is not a cause, it is a mood - and the \
            test selector cannot use it. Prefer metrics the system can measure: \
            line_width_mm, corner_radius_mm, string_area_mm2, mass_g, \
            bulge_mm, layer_shift_mm.\n\
         9. Wet filament, a worn nozzle, a loose belt and a failing heater are not \
            slicer settings. When the pattern points at one of those, say it in \
            `summary` and put it in `measurements_needed`; do not dress it up as a \
            flow change.\n\n\
         The answer is JSON only, matching the schema. No prose outside it.\n",
    );
    if let Some(extra) = cfg
        .llm
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        s.push_str("\nOPERATOR NOTES ABOUT THIS FLEET:\n");
        s.push_str(extra);
        s.push('\n');
    }
    s.push_str("\nFAULT FAMILIES THIS SYSTEM KNOWS (fault: parameters):\n");
    for (fault, params) in pl_causal::graph() {
        s.push_str(&format!("{fault}: {}\n", params.join(", ")));
    }
    s.push_str("\nSETTING CATALOG - key<TAB>unit<TAB>bounds<TAB>dialog<TAB>what it explains:\n");
    s.push_str(&pl_orca::prompt_table());
    s.push_str(
        "\nRUNTIME-TESTABLE (no re-slice, test this print): pressure_advance \
         [SET_PRESSURE_ADVANCE], accel / velocity / square_corner_velocity \
         [SET_VELOCITY_LIMIT], retraction_length / retraction_speed \
         [SET_RETRACTION], fan [SET_FAN_SPEED], nozzle_temp [M104], bed_temp \
         [M140].\n",
    );
    s
}

/// The user turn: the evidence, as labelled text.
#[must_use]
pub fn user_text(ev: &Evidence) -> String {
    let mut s = String::new();
    match &ev.printer {
        Some(p) => {
            s.push_str("## Printer\n");
            s.push_str(&format!(
                "{} ({}): nozzle {} mm, nominal layer {} mm, filament {} mm\n",
                p.label, p.name, p.nozzle_mm, p.layer_height_mm, p.filament_diameter_mm
            ));
            s.push_str(&format!(
                "Melt ceiling: {} mm^3/s [{}]\n\n",
                p.ceiling_mm3_s,
                if p.ceiling_measured {
                    "measured"
                } else {
                    "ASSUMED - not measured for this hotend"
                }
            ));
        }
        None => s.push_str("## Printer\nNone given: reason from the file and the photos only.\n\n"),
    }

    s.push_str("## Live Klipper state and configuration\n");
    if ev.state.is_null() {
        s.push_str("unavailable - the printer did not answer, so its actual pressure_advance, [printer] limits and temperatures are UNKNOWN\n\n");
    } else {
        s.push_str(&serde_json::to_string_pretty(&ev.state).unwrap_or_else(|_| "{}".into()));
        s.push('\n');
        s.push_str("(this is the printer's own `configfile`, not the slicer's assumption)\n\n");
    }

    s.push_str("## The G-code that produced the defect\n");
    s.push_str("Derived from the file itself; the file was not sent.\n");
    s.push_str(&serde_json::to_string_pretty(&ev.file).unwrap_or_else(|_| "{}".into()));
    s.push_str("\n\n");

    s.push_str("## Photographs\n");
    if ev.images_delivered && ev.image_count > 0 {
        s.push_str(&format!(
            "{} image(s) attached. Describe only what you can localize (which face, which layer band, which feature) and treat everything else as a hypothesis to test.\n",
            ev.image_count
        ));
    } else if ev.image_count > 0 {
        s.push_str(&format!(
            "{} image(s) were uploaded but this endpoint is configured text-only, so you CANNOT see them. Say so in `summary`, and rely on the numbers.\n",
            ev.image_count
        ));
    } else {
        s.push_str(
            "No images. Reason from the numbers alone and say what you would need to see.\n",
        );
    }
    s.push('\n');

    if let Some(src) = &ev.source {
        s.push_str("## The print these photos came from\n");
        s.push_str(&format!("{} — {}\n", src.filename, src.describe()));
        if let Some(msg) = src
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            s.push_str(&format!(
                "Klipper reported: {msg}\n(that is the machine's own account of how the print died, and it \
                 outranks an interpretation of a photo)\n"
            ));
        }
        if src.status == "in_progress" {
            s.push_str("the print is still running, so the defect is being produced now\n");
        }
        s.push('\n');
    }

    if let Some(notes) = ev.notes.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        s.push_str("## What the operator reports\n");
        s.push_str(notes);
        s.push_str("\n(treat as testimony about timing and conditions, not as a diagnosis)\n\n");
    }

    s.push_str("## Now answer\n");
    s.push_str(
        "JSON only. Rank the causes, then order the OrcaSlicer changes, then state \
         what you cannot tell apart and what measurement would settle it.",
    );
    s
}

// ---------------------------------------------------------------------------
// Validation against the catalog
// ---------------------------------------------------------------------------

/// Check one sample's suggestion against the catalog. Returns the changes that
/// survived and the ones that did not.
#[must_use]
pub fn validate(s: &Suggestion) -> (Vec<Change>, Vec<Rejected>) {
    let mut changes = Vec::new();
    let mut rejected = Vec::new();
    let mut ordered = s.changes.clone();
    ordered.sort_by_key(|c| c.order.unwrap_or(usize::MAX));
    for c in ordered {
        let Some(setting) = pl_orca::find(&c.setting) else {
            rejected.push(Rejected {
                setting: c.setting.clone(),
                reason: "not an OrcaSlicer setting in the catalog".into(),
            });
            continue;
        };
        let direction = c
            .direction
            .as_deref()
            .map(str::trim)
            .filter(|d| matches!(*d, "up" | "down" | "set" | "both"))
            .unwrap_or("set")
            .to_string();

        let mut clamped_from = None;
        let mut value = None;
        let mut value_text = None;
        if setting.numeric {
            let raw = c.value.as_ref().and_then(number);
            match raw {
                Some(v) => {
                    let (clamped, was) = setting.clamp(v);
                    if was {
                        clamped_from = Some(v);
                    }
                    value = Some(setting.quantize(clamped));
                }
                // A direction with no number is still advice worth showing, but
                // it is not actionable, so it says so.
                None if !direction.is_empty() && direction != "set" => {}
                None => {
                    rejected.push(Rejected {
                        setting: c.setting.clone(),
                        reason: "no value given for a numeric setting".into(),
                    });
                    continue;
                }
            }
        } else {
            let want = c.value.as_ref().and_then(Value::as_str).map(str::trim);
            match want {
                Some(w) => {
                    match setting
                        .options
                        .iter()
                        .find(|o| o.eq_ignore_ascii_case(w) || w.eq_ignore_ascii_case(o))
                    {
                        Some(o) => value_text = Some((*o).to_string()),
                        None => {
                            rejected.push(Rejected {
                                setting: c.setting.clone(),
                                reason: format!(
                                    "{w:#?} is not one of {}",
                                    setting.options.join(" | ")
                                ),
                            });
                            continue;
                        }
                    }
                }
                None => {
                    rejected.push(Rejected {
                        setting: c.setting.clone(),
                        reason: "no option chosen".into(),
                    });
                    continue;
                }
            }
        }

        changes.push(Change {
            key: setting.key.to_string(),
            label: setting.label.to_string(),
            path: setting.path(),
            scope: format!("{:?}", setting.scope).to_ascii_lowercase(),
            scope_note: setting.scope.blurb().to_string(),
            unit: setting.unit.to_string(),
            value,
            value_text,
            current: c.current.as_ref().map(show_value),
            direction,
            why: c.why.unwrap_or_default(),
            confidence: c.confidence.unwrap_or(0.5).clamp(0.0, 1.0),
            support: 1,
            clamped_from,
            runtime_script: value.and_then(|v| setting.runtime_script(v)),
        });
    }
    (changes, rejected)
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().replace(',', "").parse().ok(),
        _ => None,
    }
}

fn show_value(v: &Value) -> String {
    match v {
        Value::Null => "unknown".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

/// Fold N samples into one verdict.
///
/// The top fault is decided by vote, changes are merged by `(setting,
/// direction)` with averaged confidence and a support count, and the summary is
/// taken from a sample that agreed - so the prose cannot contradict the votes.
#[must_use]
pub fn aggregate(samples: &[Suggestion], requested: usize) -> Diagnosis {
    let usable = samples.len();
    let mut votes: BTreeMap<String, usize> = BTreeMap::new();
    for s in samples {
        if let Some(top) = s.causes.first() {
            *votes.entry(normalize_fault(&top.fault)).or_insert(0) += 1;
        }
    }
    let primary = votes
        .iter()
        .max_by_key(|(_, n)| **n)
        .map(|(f, _)| f.clone());
    let vote_count = primary
        .as_ref()
        .and_then(|p| votes.get(p))
        .copied()
        .unwrap_or(0);
    let fraction = if usable > 0 {
        vote_count as f64 / usable as f64
    } else {
        0.0
    };

    // Representative sample: the first one whose top cause is the winner.
    let rep = samples
        .iter()
        .find(|s| {
            s.causes
                .first()
                .is_some_and(|c| normalize_fault(&c.fault) == primary.clone().unwrap_or_default())
        })
        .or_else(|| samples.first());

    let mut merged: BTreeMap<(String, String), Change> = BTreeMap::new();
    let mut rejected: Vec<Rejected> = Vec::new();
    let mut seen_rejected: Vec<String> = Vec::new();
    for s in samples {
        let (changes, drops) = validate(s);
        for c in changes {
            match merged.get_mut(&(c.key.clone(), c.direction.clone())) {
                Some(prev) => {
                    prev.support += 1;
                    // Mean of the confidences seen, weighted equally per sample.
                    prev.confidence = (prev.confidence * (prev.support - 1) as f64 + c.confidence)
                        / prev.support as f64;
                    if prev.runtime_script.is_none() {
                        prev.runtime_script = c.runtime_script;
                    }
                    if prev.why.len() < c.why.len() {
                        prev.why = c.why;
                    }
                    if prev.value.is_none() {
                        prev.value = c.value;
                        prev.value_text = c.value_text;
                    }
                }
                None => {
                    merged.insert((c.key.clone(), c.direction.clone()), c);
                }
            }
        }
        for r in drops {
            if !seen_rejected.contains(&r.setting) {
                seen_rejected.push(r.setting.clone());
                rejected.push(r);
            }
        }
    }
    let mut changes: Vec<Change> = merged.into_values().collect();
    // Most supported first, then most confident, then the model's own order.
    changes.sort_by(|a, b| {
        b.support
            .cmp(&a.support)
            .then(b.confidence.total_cmp(&a.confidence))
            .then_with(|| a.key.cmp(&b.key))
    });

    let mut causes = rep.map(|r| r.causes.clone()).unwrap_or_default();
    // Re-rank the representative's causes by how often the fault name appeared
    // across samples, so a fault one sample liked does not outrank a fault all
    // three named.
    for c in &mut causes {
        if let Some(n) = votes.get(&normalize_fault(&c.fault)) {
            c.confidence = (*n as f64 / usable.max(1) as f64).max(c.confidence * 0.5);
        }
    }

    let mut cannot: Vec<String> = Vec::new();
    let mut need: Vec<String> = Vec::new();
    for s in samples {
        for c in &s.cannot_tell_apart {
            if !cannot.iter().any(|x| x.to_lowercase() == c.to_lowercase()) && cannot.len() < 6 {
                cannot.push(c.clone());
            }
        }
        for m in &s.measurements_needed {
            if !need.iter().any(|x| x.to_lowercase() == m.to_lowercase()) && need.len() < 6 {
                need.push(m.clone());
            }
        }
    }

    let base = rep
        .map(|r| r.summary.trim().to_string())
        .unwrap_or_default();
    let summary = match usable {
        0 => "No usable answer: every sample failed to produce JSON.".to_string(),
        1 => match &primary {
            Some(p) => format!(
                "{base}\n\n[Unmeasured: a single sample, so no agreement figure exists for {p}.]",
            ),
            None => format!("{base}\n\n[Unmeasured: a single sample, and it named no fault.]",),
        },
        n => match &primary {
            Some(p) if fraction >= 0.999 => format!("{base}\n\n[All {n} samples named {p}.]"),
            Some(p) => format!(
                "{base}\n\n[{vote_count} of {n} samples named {p} first; the rest named {}]",
                votes
                    .iter()
                    .filter(|(f, _)| Some(*f) != primary.as_ref())
                    .map(|(f, n)| format!("{f} ({n})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None => format!("[{n} samples, none named a top fault.]"),
        },
    };

    Diagnosis {
        summary,
        causes,
        changes,
        rejected,
        cannot_tell_apart: cannot,
        measurements_needed: need,
        agreement: Agreement {
            requested,
            usable,
            primary,
            votes: vote_count,
            fraction,
            per_sample: samples
                .iter()
                .map(|s| {
                    s.causes
                        .first()
                        .map(|c| normalize_fault(&c.fault))
                        .unwrap_or_else(|| "<no fault named>".into())
                })
                .collect(),
        },
    }
}

fn normalize_fault(f: &str) -> String {
    f.trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
        .trim_matches('.')
        .to_string()
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// Everything the pipeline needs, injected, so the whole thing runs in a test
/// with no printer and no GPU.
pub struct Engine<M, L: ?Sized> {
    /// Config: printers and model endpoint.
    pub cfg: Config,
    /// How to talk to the printers.
    pub moonraker: M,
    /// How to talk to the model.
    pub llm: L,
}

impl<M: pl_printers::Moonraker, L: Llm + ?Sized> Engine<M, L> {
    /// Assemble the evidence for one ask: parse the G-code, read the printer.
    ///
    /// A printer that will not answer is a warning, not a failure: the file may
    /// still be diagnosable from the digest and the photos.
    pub async fn gather(&self, ask: &Ask) -> Result<(Evidence, Vec<String>), Error> {
        let printer = match ask.printer.as_deref() {
            Some(name) => Some(
                self.cfg
                    .printer(name)
                    .ok_or_else(|| Error::UnknownPrinter {
                        name: name.to_string(),
                        configured: self.cfg.printers.iter().map(|p| p.name.clone()).collect(),
                    })?,
            ),
            None => None,
        };

        let program = match (&ask.program, &ask.filename, printer) {
            (Some(p), _, _) => Some(p.clone()),
            (None, Some(f), Some(p)) => Some(
                pl_printers::download_gcode(&self.moonraker, p, f, self.cfg.web.max_gcode_bytes)
                    .await?,
            ),
            _ => None,
        };
        let program = program.ok_or(Error::NoProgram)?;
        if program.trim().is_empty() {
            return Err(Error::NoProgram);
        }

        let ceiling = printer.map(|p| self.cfg.ceiling_for(p));
        let mut ev = digest(&program, printer, ceiling);
        ev.image_count = ask.images.len();
        ev.source = ask.source.clone();
        ev.images_delivered = self.cfg.llm.send_images && !ask.images.is_empty();
        ev.notes = ask.notes.clone();

        let mut warnings = Vec::new();
        let skipped = ask.images.len();
        if !self.cfg.llm.send_images && skipped > 0 {
            warnings.push(format!(
                "{skipped} photo(s) uploaded but llm.send_images is false, so the model is working blind"
            ));
        }
        if let Some(p) = printer {
            match pl_printers::live_state(&self.moonraker, p).await {
                Ok(state) => ev.state = state,
                Err(e) => warnings.push(format!(
                    "printer state unavailable, so the answer is based on the file alone: {e}"
                )),
            }
            if ceiling.is_some_and(|(_, measured)| !measured) {
                warnings.push(format!(
                    "the melt ceiling for {} is assumed, not measured: the flow verdict is provisional",
                    p.name
                ));
            }
        }
        Ok((ev, warnings))
    }

    /// Full run: gather, ask N times, aggregate, validate, report.
    pub async fn diagnose(&self, ask: &Ask) -> Result<Report, Error> {
        let started = std::time::Instant::now();
        let (ev, mut warnings) = self.gather(ask).await?;
        let body = pl_llm::request(
            &self.cfg.llm,
            &instructions(&self.cfg),
            &user_text(&ev),
            &ask.images
                .iter()
                .map(|i| (i.media_type.clone(), i.base64.clone()))
                .collect::<Vec<_>>(),
            Some(&schema()),
        );
        let n = self.cfg.llm.samples;
        let replies = pl_llm::sample(&self.llm, &body, n).await;
        let mut samples = Vec::new();
        let mut first_err = None;
        let mut parse_fails = 0;
        for r in replies {
            match r {
                Ok(text) => match pl_llm::parse_json(&text).and_then(|v| {
                    serde_json::from_value::<Suggestion>(v).map_err(|e| pl_llm::Error::NotJson {
                        detail: e.to_string(),
                    })
                }) {
                    Ok(s) => samples.push(s),
                    Err(e) => {
                        parse_fails += 1;
                        if first_err.is_none() {
                            first_err = Some(e.to_string());
                        }
                    }
                },
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
        }
        if samples.is_empty() {
            return Err(Error::Model {
                ok: 0,
                n,
                first: first_err.unwrap_or_else(|| "no reply".into()),
            });
        }
        if parse_fails > 0 {
            warnings.push(format!(
                "{parse_fails} of {n} samples did not return usable JSON and were dropped"
            ));
        }
        if n == 1 {
            warnings.push(
                "llm.samples is 1: agreement cannot be estimated, so treat the confidence figures as uncalibrated"
                    .into(),
            );
        }

        let diagnosis = aggregate(&samples, n);
        let recommended_tests = recommend_tests(&diagnosis.causes);
        // "Disagreed" means the samples did not all name the same top fault —
        // including the exact 50/50 split, which a `fraction < 0.5` test would
        // have waved through as if it were agreement.
        let mut distinct: Vec<&String> = diagnosis.agreement.per_sample.iter().collect();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() > 1 {
            warnings.push(format!(
                "the samples disagreed about the fault ({}): {}; the changes below are                  the intersection of those opinions, and the ranked test prints are how                  to settle it",
                diagnosis.agreement.usable,
                diagnosis.agreement.per_sample.join(", ")
            ));
        }

        Ok(Report {
            id: new_id(),
            created_at: now_utc(),
            model_seconds: as_secs(started.elapsed()),
            model: self.llm.model().to_string(),
            printer: ask.printer.clone(),
            file: ask.filename.clone(),
            evidence: serde_json::to_value(&ev).unwrap_or(Value::Null),
            diagnosis,
            recommended_tests,
            warnings,
        })
    }
}

fn as_secs(d: std::time::Duration) -> f64 {
    (d.as_millis() as f64 / 1000.0 * 100.0).round() / 100.0
}

impl Report {
    /// The report as JSON, for the API and for `--json`. Carries `text` as well:
    /// the copy button on the page sends the same words the CLI prints, so the
    /// two cannot drift into different advice.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or_else(|e| json!({"error": e.to_string()}));
        if let Some(map) = v.as_object_mut() {
            map.insert("text".to_string(), Value::String(self.summary_text()));
        }
        v
    }

    /// What to change, in the order to change it, as plain text a human can act
    /// on from a phone in front of a machine.
    #[must_use]
    pub fn summary_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# {} — {}\n\n",
            self.id,
            self.file
                .clone()
                .unwrap_or_else(|| "(pasted program)".into())
        ));
        if let Some(p) = &self.printer {
            out.push_str(&format!("printer: {p}\n"));
        }
        out.push_str(&format!("model: {}\n\n", self.model));
        out.push_str("## Summary\n");
        out.push_str(self.diagnosis.summary.trim());
        out.push_str("\n\n");

        if !self.diagnosis.causes.is_empty() {
            out.push_str("## Causes\n");
            for (i, c) in self.diagnosis.causes.iter().take(5).enumerate() {
                out.push_str(&format!(
                    "{}. {} (p={:.2}){}\n",
                    i + 1,
                    c.fault,
                    c.confidence,
                    c.evidence
                        .as_deref()
                        .map(|e| format!(" — {e}"))
                        .unwrap_or_default()
                ));
            }
            out.push('\n');
        }

        if !self.diagnosis.changes.is_empty() {
            out.push_str("## Change in OrcaSlicer — one at a time, in this order\n");
            for (i, c) in self.diagnosis.changes.iter().enumerate() {
                out.push_str(&format!(
                    "\n{}. {key}{unit}  [{path}]\n   {from} -> {to}   ({why})\n",
                    i + 1,
                    key = c.label,
                    unit = if c.unit.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", c.unit)
                    },
                    path = c.path,
                    from = c
                        .current
                        .as_deref()
                        .map(|v| format!("{v} "))
                        .unwrap_or_default(),
                    to = match (&c.value, &c.value_text) {
                        (Some(v), _) => format!("{v}"),
                        (None, Some(t)) => t.clone(),
                        (None, None) => c.direction.clone(),
                    },
                    why = if c.why.is_empty() {
                        "no reason given"
                    } else {
                        &c.why
                    },
                ));
                if let Some(raw) = c.clamped_from {
                    out.push_str(&format!(
                        "   NOTE: clamped from {raw} — outside the sane envelope for this setting\n"
                    ));
                }
                if let Some(script) = &c.runtime_script {
                    out.push_str(&format!("   test now, no re-slice:  {script}\n"));
                }
                out.push_str(&format!(
                    "   scope: {} · supported by {} sample(s) · confidence {:.2}\n",
                    c.scope_note, c.support, c.confidence
                ));
            }
            out.push('\n');
        }

        if !self.diagnosis.rejected.is_empty() {
            out.push_str("## Recommended but not usable\n");
            for r in &self.diagnosis.rejected {
                out.push_str(&format!("- {}: {}\n", r.setting, r.reason));
            }
            out.push('\n');
        }

        if !self.diagnosis.cannot_tell_apart.is_empty()
            || !self.diagnosis.measurements_needed.is_empty()
        {
            out.push_str("## Still ambiguous\n");
            for c in &self.diagnosis.cannot_tell_apart {
                out.push_str(&format!("- cannot tell apart: {c}\n"));
            }
            for m in &self.diagnosis.measurements_needed {
                out.push_str(&format!("- measure: {m}\n"));
            }
            out.push('\n');
        }

        if !self.recommended_tests.is_empty() {
            out.push_str("## To confirm: print the cheapest test that separates them\n");
            for t in &self.recommended_tests {
                out.push_str(&format!(
                    "- {} measures {} in {:.0} min — {}\n",
                    t["id"].as_str().unwrap_or("?"),
                    t["metric"].as_str().unwrap_or("?"),
                    t["minutes"].as_f64().unwrap_or(0.0),
                    t["why"].as_str().unwrap_or("")
                ));
                if let Some(sep) = t["separates"].as_array().filter(|a| !a.is_empty()) {
                    let names: Vec<&str> = sep.iter().filter_map(Value::as_str).collect();
                    out.push_str(&format!("    separates: {}\n", names.join(", ")));
                }
                if let Some(g) = t["generate"].as_str() {
                    out.push_str(&format!("    make it: {g}\n"));
                }
                if let Some(sc) = t["runtime_scripts"].as_str() {
                    let indented = sc.replace('\n', "\n      ");
                    out.push_str(&format!(
                        "    test in one print, no re-slice:\n      {indented}\n"
                    ));
                }
            }
            out.push('\n');
        } else if !self.diagnosis.causes.is_empty() {
            out.push_str(
                "## To confirm\nno test could be ranked: the causes named no numeric \
                 prediction, so nothing printable separates them. Measure first.\n\n",
            );
        }

        out.push_str(&format!(
            "## Sampling\n{} of {} samples usable; {} named `{}` first ({:.0}%).\n",
            self.diagnosis.agreement.usable,
            self.diagnosis.agreement.requested,
            self.diagnosis.agreement.votes,
            self.diagnosis
                .agreement
                .primary
                .as_deref()
                .unwrap_or("(none)"),
            self.diagnosis.agreement.fraction * 100.0,
        ));
        out.push_str(&format!(
            "per-sample top fault: {}\n",
            self.diagnosis.agreement.per_sample.join(", ")
        ));

        if !self.warnings.is_empty() {
            out.push_str("\n## Warnings\n");
            for w in &self.warnings {
                out.push_str(&format!("- {w}\n"));
            }
        }
        out
    }

    /// A machine-readable change list: `{"pressure_advance": 0.0425}` plus the
    /// OrcaSlicer dialog each belongs to, so a script can apply it to a profile.
    #[must_use]
    pub fn orca_patch(&self) -> Value {
        Value::Array(
            self.diagnosis
                .changes
                .iter()
                .map(|c| {
                    json!({
                        "key": c.key,
                        "value": c.value.map_or_else(
                            || c.value_text.clone().map(Value::from).unwrap_or(Value::Null),
                            Value::from,
                        ),
                        "unit": c.unit,
                        "scope": c.scope,
                        "path": c.path,
                        "direction": c.direction,
                        "confidence": c.confidence,
                        "runtime_script": c.runtime_script,
                    })
                })
                .collect(),
        )
    }

    /// The record written to `web.record_path`: the corpus this project exists
    /// to build. Photos are referenced by name and hash, not embedded, unless
    /// `web.save_images` is on.
    #[must_use]
    pub fn record(&self, images: &[Image]) -> Value {
        json!({
            "id": self.id,
            "at": self.created_at,
            "printer": self.printer,
            "file": self.file,
            "source": self.evidence.get("source").cloned().unwrap_or(Value::Null),
            "model": self.model,
            "model_seconds": self.model_seconds,
            "image_names": images.iter().map(|i| &i.name).collect::<Vec<_>>(),
            "image_hashes": images
                .iter()
                .map(|i| format!("{:x}", fnv(&i.base64)))
                .collect::<Vec<_>>(),
            "evidence": self.evidence,
            "diagnosis": self.diagnosis,
            "recommended_tests": self.recommended_tests,
            "warnings": self.warnings,
        })
    }
}

/// FNV-1a, 64-bit: enough to tell "the same photo twice" from "two photos", and
/// not a crypto primitive pretending to be one.
fn fnv(bytes: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Append one record to the JSONL corpus. Silent when recording is off.
pub fn record_to_disk(cfg: &Config, report: &Report, images: &[Image]) -> std::io::Result<()> {
    let Some(path) = cfg.web.record_path.as_deref() else {
        return Ok(());
    };
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if cfg.web.save_images {
        let dir = std::path::Path::new(path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(report.id.clone());
        std::fs::create_dir_all(&dir)?;
        for img in images {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&img.base64)
                .unwrap_or_default();
            let safe: String = img
                .name
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            std::fs::write(dir.join(safe), bytes)?;
        }
    }
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{}", report.record(images))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pl_config::{Llm as LlmCfg, Printer, Web};

    fn printer() -> Printer {
        Printer {
            name: "voron".into(),
            label: Some("Voron 2.4".into()),
            url: "http://10.0.0.5:7125".into(),
            api_key: None,
            api_key_env: None,
            gcodes_root: String::new(),
            nozzle_mm: 0.4,
            layer_height_mm: 0.4,
            filament_diameter_mm: 1.75,
            max_volumetric_speed_mm3_s: Some(21.0),
            flow_ceiling_curve: vec![],
            allow_print_start: false,
        }
    }

    fn config(samples: usize) -> Config {
        Config {
            printers: vec![printer()],
            llm: LlmCfg {
                base_url: "http://10.0.0.9:8000/v1".into(),
                model: "qwen-vl".into(),
                api_key: None,
                api_key_env: None,
                temperature: 0.6,
                samples,
                max_output_tokens: 1500,
                timeout_secs: 30,
                json_schema: true,
                send_images: true,
                notes: Some("PETG only, 0.6 mm nozzle".into()),
            },
            web: Web::default(),
            flow_ceiling_mm3_s: 14.0,
        }
    }

    const GOOD: &str = r#"{
        "summary": "Flow is 34% above the measured melt ceiling on the outer walls.",
        "causes": [
          {"fault": "under_extrusion", "param": "filament_max_volumetric_speed",
           "confidence": 0.7, "evidence": "max_observed_mm3_s 28.4 vs ceiling 21.0 at layer 214"},
          {"fault": "ringing", "param": "default_acceleration", "confidence": 0.2,
           "evidence": "ghosting on the left face"}
        ],
        "changes": [
          {"setting": "filament_max_volumetric_speed", "direction": "down", "value": 18,
           "current": 21, "why": "clips speed before the hotend starves", "confidence": 0.7, "order": 1},
          {"setting": "outer_wall_speed", "direction": "down", "value": 62.5,
           "current": 80, "why": "brings layer 214 flow under the ceiling", "confidence": 0.6, "order": 2},
          {"setting": "pressure_advance", "direction": "set", "value": 5.0,
           "current": 0.04, "why": "corners", "confidence": 0.3, "order": 3},
          {"setting": "seam_position", "direction": "set", "value": "aligned",
           "current": null, "why": "spreads the blobs along one line", "confidence": 0.2, "order": 4},
          {"setting": "intermediate_layer_retract", "direction": "down", "value": 1,
           "current": null, "why": "invented", "confidence": 0.5, "order": 5}
        ],
        "cannot_tell_apart": ["under_extrusion vs over_extrusion"],
        "measurements_needed": ["line width at the wall, mm"]
    }"#;

    fn suggestion(fault: &str) -> Suggestion {
        Suggestion {
            summary: format!("{fault} is the cause"),
            causes: vec![Cause {
                fault: fault.into(),
                param: Some("flow".into()),
                confidence: 0.6,
                evidence: Some("flow digest".into()),
                metric: String::new(),
                prediction: None,
            }],
            changes: vec![RawChange {
                setting: "filament_flow_ratio".into(),
                direction: Some("up".into()),
                value: Some(json!(1.03)),
                current: Some(json!(1.0)),
                why: Some("measured width 0.36 vs 0.42".into()),
                confidence: Some(0.6),
                order: Some(1),
            }],
            cannot_tell_apart: vec![],
            measurements_needed: vec!["line width, mm".into()],
        }
    }

    #[test]
    fn durations_are_said_the_way_a_person_says_them() {
        assert_eq!(human_duration(0.0), "0 s");
        assert_eq!(
            human_duration(-5.0),
            "0 s",
            "no negative durations in a prompt"
        );
        assert_eq!(human_duration(f64::NAN), "0 s");
        assert_eq!(human_duration(45.0), "45 s");
        assert_eq!(human_duration(120.0), "2 min");
        assert_eq!(human_duration(3_599.0), "60 min", "just under an hour");
        assert_eq!(human_duration(3_600.0), "1.0 h");
        assert_eq!(human_duration(21_600.0), "6.0 h");
        assert_eq!(
            human_duration(43_200.0),
            "12 h",
            "no pointless decimals past 10 h"
        );
    }

    #[test]
    fn the_digest_is_kilobytes_and_names_the_worst_layer() {
        let prog = include_str!("../../../examples/patterns/corner_grid.gcode");
        let ev = digest(prog, Some(&printer()), Some((21.0, true)));
        let text = serde_json::to_string(&ev.file).unwrap();
        assert!(text.len() < 4000, "digest blew the budget: {}", text.len());
        assert_eq!(ev.printer.as_ref().unwrap().ceiling_mm3_s, 21.0);
        assert!(ev.printer.as_ref().unwrap().ceiling_measured);
        assert!(
            ev.file["flow"]["max_observed_mm3_s"].is_number(),
            "the flow verdict must be in the digest"
        );
        assert!(
            ev.file["worst_layers"][0]["byte"].is_number(),
            "every quoted layer needs an address"
        );
        assert!(
            !ev.file["runtime_overrides"].as_array().unwrap().is_empty(),
            "corner_grid sweeps PA at runtime; the digest must say so"
        );
    }

    #[test]
    fn the_prompt_forbids_invention_and_shows_the_vocabulary() {
        let cfg = config(3);
        let text = instructions(&cfg);
        assert!(
            text.contains("filament_flow_ratio"),
            "catalog must be in the prompt"
        );
        assert!(
            text.contains("under_extrusion"),
            "fault graph must be in the prompt"
        );
        assert!(text.contains("SET_PRESSURE_ADVANCE"));
        assert!(
            text.contains("PETG only"),
            "operator notes about the fleet belong in the instructions"
        );
        assert!(text.contains("cannot_tell_apart"));

        let ev = digest("G1 X1 F600", Some(&printer()), Some((21.0, false)));
        let user = user_text(&ev);
        assert!(
            user.contains("ASSUMED"),
            "an assumed ceiling must be admitted"
        );
        assert!(user.contains("No images"));
        assert!(user.contains("unavailable"), "no printer state => say so");
    }

    #[test]
    fn unknown_settings_are_dropped_and_said_so() {
        let s: Suggestion = serde_json::from_str(GOOD).unwrap();
        let (changes, rejected) = validate(&s);
        assert_eq!(
            rejected
                .iter()
                .map(|r| r.setting.as_str())
                .collect::<Vec<_>>(),
            vec!["intermediate_layer_retract"],
            "the invented key is the only outright rejection"
        );
        // PA=5.0 is inside the catalog's 0..=2? No: the cap is 2.0, so it is clamped.
        let pa = changes
            .iter()
            .find(|c| c.key == "pressure_advance")
            .unwrap();
        assert_eq!(pa.value, Some(2.0));
        assert_eq!(pa.clamped_from, Some(5.0));
        assert_eq!(
            pa.runtime_script.as_deref(),
            Some("SET_PRESSURE_ADVANCE ADVANCE=2.0000"),
            "a runtime knob must come with the line that tests it"
        );
        let seam = changes.iter().find(|c| c.key == "seam_position").unwrap();
        assert_eq!(seam.value_text.as_deref(), Some("aligned"));
        assert_eq!(seam.runtime_script, None);
        let speed = changes
            .iter()
            .find(|c| c.key == "outer_wall_speed")
            .unwrap();
        assert_eq!(
            speed.value,
            Some(63.0),
            "quantized to the setting's 1 mm/s step: nobody dials 62.5"
        );
    }

    #[test]
    fn a_numeric_setting_with_no_value_is_useless_and_says_it() {
        let s = Suggestion {
            summary: String::new(),
            causes: vec![],
            changes: vec![RawChange {
                setting: "line_width".into(),
                direction: Some("set".into()),
                value: None,
                current: None,
                why: None,
                confidence: None,
                order: None,
            }],
            cannot_tell_apart: vec![],
            measurements_needed: vec![],
        };
        let (changes, rejected) = validate(&s);
        assert!(changes.is_empty());
        assert!(rejected[0].reason.contains("no value"));
    }

    #[test]
    fn a_direction_without_a_number_still_survives() {
        let s = Suggestion {
            summary: String::new(),
            causes: vec![],
            changes: vec![RawChange {
                setting: "nozzle_temperature".into(),
                direction: Some("down".into()),
                value: None,
                current: None,
                why: None,
                confidence: None,
                order: None,
            }],
            cannot_tell_apart: vec![],
            measurements_needed: vec![],
        };
        let (changes, rejected) = validate(&s);
        assert!(rejected.is_empty());
        assert_eq!(changes[0].direction, "down");
        assert_eq!(changes[0].value, None);
    }

    #[test]
    fn a_wrong_option_is_rejected_with_the_real_choices() {
        let s = Suggestion {
            summary: String::new(),
            causes: vec![],
            changes: vec![RawChange {
                setting: "seam_position".into(),
                direction: Some("set".into()),
                value: Some(json!("invisible")),
                current: None,
                why: None,
                confidence: None,
                order: None,
            }],
            cannot_tell_apart: vec![],
            measurements_needed: vec![],
        };
        let (changes, rejected) = validate(&s);
        assert!(changes.is_empty());
        assert!(rejected[0].reason.contains("nearest"), "{:?}", rejected[0]);
    }

    #[test]
    fn agreement_is_the_majority_and_the_summary_reflects_it() {
        let d = aggregate(
            &[
                suggestion("under_extrusion"),
                suggestion("under_extrusion"),
                suggestion("ringing"),
            ],
            3,
        );
        assert_eq!(d.agreement.usable, 3);
        assert_eq!(d.agreement.primary.as_deref(), Some("under_extrusion"));
        assert_eq!(d.agreement.votes, 2);
        assert!((d.agreement.fraction - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(d.agreement.per_sample.len(), 3);
        assert!(d.summary.contains("2 of 3 samples named under_extrusion"));
        assert!(
            d.summary.contains("ringing (1)"),
            "the loser is named: {}",
            d.summary
        );
    }

    #[test]
    fn a_single_sample_is_labelled_unmeasured_not_confident() {
        let d = aggregate(&[suggestion("stringing")], 1);
        assert!(d.summary.contains("Unmeasured"), "{}", d.summary);
        assert_eq!(d.agreement.fraction, 1.0, "one of one is not agreement");
    }

    #[test]
    fn changes_the_samples_agreed_on_outrank_a_lone_opinion() {
        let mut a = suggestion("under_extrusion");
        let mut b = suggestion("under_extrusion");
        b.changes.push(RawChange {
            setting: "pressure_advance".into(),
            direction: Some("up".into()),
            value: Some(json!(0.05)),
            current: None,
            why: Some("corner rounding".into()),
            confidence: Some(0.4),
            order: Some(2),
        });
        a.changes = b.changes.clone();
        let d = aggregate(&[a, b, suggestion("ringing")], 3);
        assert_eq!(
            d.changes[0].key,
            "filament_flow_ratio",
            "supported by both agreeing samples: {:?}",
            d.changes
                .iter()
                .map(|c| (&c.key, c.support))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            d.changes[0].support, 3,
            "all three samples recommended the flow change"
        );
        assert_eq!(
            d.changes[1].support, 2,
            "only the agreeing pair suggested PA"
        );
        assert_eq!(d.changes[1].key, "pressure_advance");
    }

    fn cause(fault: &str, p: f64, metric: &str, prediction: f64) -> Cause {
        Cause {
            fault: fault.into(),
            param: Some("flow".into()),
            confidence: p,
            evidence: Some("flow digest".into()),
            metric: metric.into(),
            prediction: Some(prediction),
        }
    }

    #[test]
    fn causes_that_commit_to_a_number_get_a_test_that_can_falsify_them() {
        let causes = vec![
            cause("under_extrusion", 0.5, "line_width_mm", 0.33),
            cause("over_extrusion", 0.45, "line_width_mm", 0.47),
        ];
        let tests = recommend_tests(&causes);
        assert!(
            !tests.is_empty(),
            "two causes disagreeing by 0.14 mm is separable"
        );
        assert_eq!(tests[0]["id"], "line_width_strip@1");
        assert_eq!(tests[0]["metric"], "line_width_mm");
        assert_eq!(
            tests[0]["separates"].as_array().unwrap().len(),
            2,
            "the strip separates exactly the pair that disagreed"
        );
        assert!(tests[0]["why"].as_str().unwrap().contains("0.14"));
        assert_eq!(
            tests[0]["generate"],
            "printlab sweep line-width --out line_width_strip@1.gcode"
        );
        // The strip needs a re-slice, so it carries no runtime script; the corner
        // grid sweeps PA live and does.
        assert!(tests[0]["runtime_scripts"].is_null(), "{tests:?}");
        let corners = recommend_tests(&[
            cause("corner_overshoot", 0.6, "corner_radius_mm", 0.2),
            cause("ringing", 0.4, "corner_radius_mm", 0.9),
        ]);
        assert_eq!(corners[0]["id"], "corner_grid@1");
        assert!(
            corners[0]["runtime_scripts"]
                .as_str()
                .unwrap()
                .contains("SET_PRESSURE_ADVANCE ADVANCE=0.2000"),
            "a runtime test must arrive with its own Klipper lines: {:?}",
            corners[0]
        );
    }

    #[test]
    fn a_cause_with_no_prediction_gets_no_test_and_says_why() {
        assert!(recommend_tests(&[cause("vibes", 0.9, "", 0.0)]).is_empty());
        assert!(hypotheses(&[cause("vibes", 0.9, "", 0.0)]).is_empty());
        let d = aggregate(
            &[Suggestion {
                summary: "looks bad".into(),
                causes: vec![cause("under_extrusion", 0.9, "", 0.0)],
                changes: vec![],
                cannot_tell_apart: vec![],
                measurements_needed: vec![],
            }],
            1,
        );
        let report = Report {
            id: "diag-nolab".into(),
            created_at: now_utc(),
            model_seconds: 0.5,
            model: "m".into(),
            printer: None,
            file: None,
            evidence: json!({}),
            recommended_tests: recommend_tests(&d.causes),
            diagnosis: d,
            warnings: vec![],
        };
        let text = report.summary_text();
        assert!(
            text.contains("Measure first"),
            "an unfalsifiable verdict must be reported as such:\n{text}"
        );
    }

    #[test]
    fn fault_names_are_normalised_before_voting() {
        let d = aggregate(
            &[
                suggestion("Under Extrusion"),
                suggestion("under-extrusion."),
                suggestion("UNDER_EXTRUSION"),
            ],
            3,
        );
        assert_eq!(d.agreement.primary.as_deref(), Some("under_extrusion"));
        assert_eq!(d.agreement.votes, 3);
        assert!(d.summary.contains("All 3 samples"));
    }

    #[test]
    fn the_schema_lists_every_field_it_will_accept() {
        let s = schema();
        let props = s["properties"].as_object().unwrap();
        assert_eq!(
            s["required"].as_array().unwrap().len(),
            props.len(),
            "strict mode requires every property to be required"
        );
        for (name, def) in props {
            if def["type"] == "array" {
                let item = &def["items"];
                if item["type"] == "object" {
                    let rp = item["required"].as_array().unwrap().len();
                    let ap = item["properties"].as_object().unwrap().len();
                    assert_eq!(rp, ap, "{name} items must require every property");
                }
            }
        }
        assert!(serde_json::from_value::<Suggestion>(json!({
            "summary": "", "causes": [], "changes": [],
            "cannot_tell_apart": [], "measurements_needed": []
        }))
        .is_ok());
    }

    #[test]
    fn the_patch_is_machine_readable_and_carries_units() {
        let s: Suggestion = serde_json::from_str(GOOD).unwrap();
        let d = aggregate(std::slice::from_ref(&s), 1);
        let report = Report {
            id: "diag-test".into(),
            created_at: now_utc(),
            model_seconds: 3.2,
            model: "qwen-vl".into(),
            printer: Some("voron".into()),
            file: Some("benchy.gcode".into()),
            evidence: json!({"file": {"layers": 214}}),
            recommended_tests: recommend_tests(&d.causes),
            diagnosis: d,
            warnings: vec!["assumed ceiling".into()],
        };
        let patch = report.orca_patch();
        let first = &patch[0];
        assert!(first["key"].is_string());
        assert!(first["path"].as_str().unwrap().contains("Filament"));
        assert_eq!(first["runtime_script"], Value::Null);
        let text = report.summary_text();
        assert!(text.contains("## Change in OrcaSlicer"), "{text}");
        assert!(
            text.contains("SET_PRESSURE_ADVANCE ADVANCE=2.0000"),
            "{text}"
        );
        assert!(
            text.contains("clamped from 5"),
            "the clamp must be visible: {text}"
        );
        assert!(
            text.contains("intermediate_layer_retract"),
            "the invented setting must be reported, not hidden: {text}"
        );
        assert!(text.contains("cannot tell apart"), "{text}");
        assert!(text.contains("measure: line width"), "{text}");
    }

    #[test]
    fn the_record_identifies_images_without_storing_them() {
        let imgs = vec![
            Image::from_bytes("top.jpg", "image/jpeg", b"\xff\xd8\xff\xe0fake"),
            Image::from_bytes("top.jpg", "image/jpeg", b"\xff\xd8\xff\xe0fake"),
            Image::from_bytes("corner.png", "image/png", b"\x89PNG other"),
        ];
        assert_eq!(imgs[0].approx_bytes(), imgs[1].approx_bytes());
        let s = Suggestion::default();
        let d = aggregate(&[s], 1);
        let report = Report {
            id: "diag-rec".into(),
            created_at: now_utc(),
            model_seconds: 1.0,
            model: "m".into(),
            printer: None,
            file: None,
            evidence: json!({}),
            diagnosis: d,
            recommended_tests: vec![],
            warnings: vec![],
        };
        let rec = report.record(&imgs);
        let hashes = rec["image_hashes"].as_array().unwrap();
        assert_eq!(hashes[0], hashes[1], "the same photo hashes the same");
        assert_ne!(hashes[0], hashes[2]);
        assert!(
            rec.to_string().len() < 4000,
            "a record is metadata, not a photo archive"
        );
    }

    #[test]
    fn ids_sort_and_are_unique_within_a_second() {
        let a = new_id();
        let b = new_id();
        assert_ne!(a, b);
        assert!(a.starts_with("diag-"), "{a}");
        assert!(a.as_str() < b.as_str() || b.as_str() < a.as_str());
        assert_eq!(now_utc().matches('-').count(), 2);
    }

    #[test]
    fn images_and_bytes_are_independent_of_the_transport() {
        let img = Image::from_bytes("a.jpg", "image/jpeg", b"hello");
        assert_eq!(img.base64, "aGVsbG8=");
        assert!(img.approx_bytes() <= 5 + 3);
    }
}
