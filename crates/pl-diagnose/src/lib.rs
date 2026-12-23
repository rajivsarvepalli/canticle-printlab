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

pub mod findings;
#[cfg(test)]
mod fixtures;
pub mod merge;
pub mod method;
pub mod record;
pub mod store;

use base64::Engine as _;
pub use findings::Finding;
use pl_config::{Config, Filament, Printer};
use pl_gcode::{
    features::{self, Features, LayerStats},
    Extruder, FlowCeiling, SlicerInfo,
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
    ///
    /// The aliases on this and the fields below are the names the history route
    /// returns. The page sends back the job it was given, and a field that does
    /// not match reads as zero: the model was told "status error" with no
    /// duration, for a print whose duration was on the screen.
    #[serde(default, alias = "start_time", deserialize_with = "positive")]
    pub started_at: Option<f64>,
    /// Unix seconds it ended; `None` while running.
    #[serde(default, alias = "end_time", deserialize_with = "positive")]
    pub ended_at: Option<f64>,
    /// Print-only duration, seconds.
    #[serde(default, alias = "print_duration")]
    pub print_duration_s: f64,
    /// Including pauses and heat-up, seconds.
    #[serde(default, alias = "total_duration")]
    pub total_duration_s: f64,
    /// Filament advanced, mm.
    #[serde(default, alias = "filament_used")]
    pub filament_mm: f64,
    /// Layers the slicer expected.
    #[serde(default)]
    pub layer_count: f64,
    /// Layer height the job ran at, mm.
    #[serde(default, alias = "layer_height")]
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

/// A timestamp of zero means "not yet", not 1970: Moonraker reports a running
/// job's end time that way.
fn positive<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.filter(|v| *v > 0.0))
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

/// One catalog setting as the file was sliced with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingNow {
    /// Catalog key.
    pub key: String,
    /// What it is, in words.
    pub label: String,
    /// The value in force, as a person reads it.
    pub value: String,
    /// Its unit, empty for choices.
    #[serde(default)]
    pub unit: String,
}

/// Who sliced the file, and with what.
///
/// Read from the settings block the slicer appends to its output. This is the
/// only honest source for the "now" half of a change: before it was read, the
/// model was asked what each setting currently was and had nothing to go on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SlicedWith {
    /// The slicer and its version.
    #[serde(default)]
    pub generator: Option<String>,
    /// Printer profile name.
    #[serde(default)]
    pub printer_profile: Option<String>,
    /// Filament profile name.
    #[serde(default)]
    pub filament_profile: Option<String>,
    /// Process profile name.
    #[serde(default)]
    pub process_profile: Option<String>,
    /// Material, e.g. `ASA`.
    #[serde(default)]
    pub filament_type: Option<String>,
    /// Nozzle the file was sliced for, mm.
    #[serde(default)]
    pub nozzle_mm: Option<f64>,
    /// The filament profile's own nozzle temperature range, °C.
    #[serde(default)]
    pub nozzle_range_c: Option<[f64; 2]>,
    /// Every catalog setting the file states, with the value in force.
    #[serde(default)]
    pub settings: Vec<SettingNow>,
}

impl SlicedWith {
    /// Read it out of a settings block. `None` when the file has none.
    #[must_use]
    pub fn read(slicer: &SlicerInfo) -> Option<Self> {
        if slicer.is_empty() {
            return None;
        }
        let get = |key: &str| slicer.get(key).map(str::to_string);
        let settings = pl_orca::catalog()
            .iter()
            .filter_map(|s| {
                s.current(&get).map(|now| SettingNow {
                    key: s.key.to_string(),
                    label: s.label.to_string(),
                    value: now.text,
                    unit: s.unit.to_string(),
                })
            })
            .collect();
        let range = match (
            slicer.number("nozzle_temperature_range_low"),
            slicer.number("nozzle_temperature_range_high"),
        ) {
            (Some(low), Some(high)) if high > 0.0 => Some([low, high]),
            _ => None,
        };
        Some(Self {
            generator: slicer.generator.clone(),
            printer_profile: get("printer_settings_id"),
            filament_profile: get("filament_settings_id"),
            process_profile: get("print_settings_id"),
            filament_type: get("filament_type"),
            nozzle_mm: slicer.number("nozzle_diameter"),
            nozzle_range_c: range,
            settings,
        })
    }

    /// The value in force for one catalog key.
    #[must_use]
    pub fn now(&self, key: &str) -> Option<&SettingNow> {
        self.settings.iter().find(|s| s.key == key)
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
    /// What the file shows, heaviest first: each number held against its limit.
    #[serde(default)]
    pub findings: Vec<Finding>,
    /// What the file was sliced with. `None` when it carries no settings block.
    #[serde(default)]
    pub sliced_with: Option<SlicedWith>,
    /// What the filament's maker says about it, when that was entered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker: Option<Filament>,
}

/// A program, measured: the evidence for the prompt, and what the answer is
/// later checked against.
#[derive(Debug, Clone)]
pub struct Study {
    /// What the model is told.
    pub evidence: Evidence,
    /// The file's settings block.
    pub slicer: SlicerInfo,
    /// The file's measured features.
    pub features: Features,
    /// Whether the melt ceiling the flow is held against was measured.
    pub ceiling_measured: bool,
}

impl Study {
    /// The facts an answer is validated against.
    #[must_use]
    pub fn facts(&self) -> Facts<'_> {
        let flag = |at: &str| self.evidence.file.pointer(at).is_some_and(|v| !v.is_null());
        Facts {
            slicer: Some(&self.slicer),
            features: Some(&self.features),
            ceiling_assumed: flag("/flow/ceiling_mm3_s") && !self.ceiling_measured,
            spool_dried: self.evidence.notes.as_deref().is_some_and(says_dried),
        }
    }
}

/// What validation knows about the file, beyond the model's answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts<'a> {
    /// The file's settings block.
    pub slicer: Option<&'a SlicerInfo>,
    /// The file's measured features.
    pub features: Option<&'a Features>,
    /// The flow was held against a melt ceiling nobody measured.
    pub ceiling_assumed: bool,
    /// The operator said the spool was dried in the last day.
    pub spool_dried: bool,
}

/// Whether the operator's notes carry the page's answer "in the last day" to
/// the question about the spool.
fn says_dried(notes: &str) -> bool {
    notes
        .to_lowercase()
        .contains("spool: dried in the last day")
}

/// Measure a program: parse it once, read its settings, and hold each number
/// against its limit.
#[must_use]
pub fn study(program: &str, printer: Option<&Printer>, ceiling: Option<(f64, bool)>) -> Study {
    study_with(program, printer, ceiling, |_| None)
}

/// [`study`], with a way to look up what a filament's maker says by the name of
/// the profile the file was sliced with.
#[must_use]
pub fn study_with<'f>(
    program: &str,
    printer: Option<&Printer>,
    ceiling: Option<(f64, bool)>,
    maker_of: impl FnOnce(&str) -> Option<&'f Filament>,
) -> Study {
    let slicer = SlicerInfo::read(program);
    let extruder = Extruder {
        filament_diameter_mm: printer.map_or_else(
            || slicer.number("filament_diameter").unwrap_or(1.75),
            |p| p.filament_diameter_mm,
        ),
    };
    let flow_ceiling = ceiling.map(|(flat, _)| {
        // The curve is read in order of temperature, however it was written.
        let mut curve: Vec<(f64, f64)> = printer
            .map(|p| p.flow_ceiling_curve.iter().map(|[t, v]| (*t, *v)).collect())
            .unwrap_or_default();
        curve.sort_by(|a, b| a.0.total_cmp(&b.0));
        FlowCeiling {
            flat_mm3_s: flat,
            curve,
        }
    });
    let default_width_mm = slicer
        .width_mm("line_width")
        .or_else(|| slicer.number("nozzle_diameter"))
        .or_else(|| printer.map(|p| p.nozzle_mm))
        .unwrap_or(0.45);
    let features = features::analyze_with(
        program,
        features::Options {
            extruder,
            ceiling: flow_ceiling.as_ref(),
            // A printer that heats in its start macro never says the
            // temperature in the file; the settings block does.
            start_temp_c: slicer.number("nozzle_temperature"),
            default_width_mm,
        },
    );
    let maker = slicer.get("filament_settings_id").and_then(maker_of);
    let mut evidence = evidence_with(&features, &slicer, program.len(), printer, ceiling);
    if maker.is_some() {
        evidence.findings = findings::findings_with(&features, &slicer, ceiling, maker);
        evidence.maker = maker.cloned();
    }
    Study {
        evidence,
        slicer,
        features,
        ceiling_measured: ceiling.is_some_and(|(_, measured)| measured),
    }
}

/// Build the file digest. The whole point is the size: this function's output is
/// kilobytes, and it is what replaces a multi-megabyte attachment.
#[must_use]
pub fn digest(program: &str, printer: Option<&Printer>, ceiling: Option<(f64, bool)>) -> Evidence {
    study(program, printer, ceiling).evidence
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
    evidence_with(feats, &SlicerInfo::default(), bytes, printer, ceiling)
}

/// One runtime command as a line: `SET_VELOCITY_LIMIT x8409: ACCEL 1000..20000`.
fn runtime_lines(feats: &Features) -> Vec<String> {
    let show = |v: f64| {
        let s = format!("{v:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    feats
        .runtime
        .iter()
        .take(12)
        .map(|c| {
            let params: Vec<String> = c
                .params
                .iter()
                .take(4)
                .map(|p| {
                    if (p.max - p.min).abs() < 1e-12 {
                        format!("{} {}", p.name, show(p.min))
                    } else {
                        format!("{} {}..{}", p.name, show(p.min), show(p.max))
                    }
                })
                .collect();
            if params.is_empty() {
                format!("{} x{}", c.op, c.count)
            } else {
                format!("{} x{}: {}", c.op, c.count, params.join(", "))
            }
        })
        .collect()
}

/// [`evidence_from`], with the file's settings block.
#[must_use]
pub fn evidence_with(
    feats: &Features,
    slicer: &SlicerInfo,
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

    let mut file = json!({
        "bytes": bytes,
        "lines": feats.lines,
        "layers": feats.layers,
        "height_mm": round(feats.height_mm),
        "filament_mm": round(feats.filament_mm),
        "est_minutes": round(feats.min_minutes),
        "retractions": feats.retractions,
        "median_travel_mm": round(feats.median_travel_mm),
        "worst_layers": worst_layers,
        "runtime_overrides": runtime_lines(feats),
        "runtime_override_count": feats.runtime.iter().map(|c| c.count).sum::<usize>(),
        "flow": feats.flow.as_ref().map(|f| json!({
            "ceiling_mm3_s": round(f.ceiling_mm3_s),
            "ceiling_varies": f.ceiling_varies,
            "max_observed_mm3_s": round(f.max_observed_mm3_s),
            // The ceiling to hold that peak against: the one in force where
            // it is asked, which a curve can put above the usual one.
            "max_ceiling_mm3_s": round(f.max_ceiling_mm3_s),
            "at_layer": f.max_layer,
            "at_feature": f.max_feature,
            "violating_moves": f.violating_moves,
            "extruding_moves": f.extruding_moves,
            "violation_rate": round(f.violation_rate),
            "violating_layer_range": f.violating_layer_range.map(|(a,b)| [a,b]),
            "worst_byte": f.max_byte,
            "verdict": f.summary_against(ceiling.is_none_or(|(_, measured)| measured)),
        })),
    });
    // This program's own counts beside the slicer's, when the file states them.
    let check = pl_gcode::Check::of(feats, &slicer.declared);
    if let Some(map) = file.as_object_mut() {
        if check.made() {
            let pair = |c: pl_gcode::check::Compared| json!({"counted": round(c.counted), "slicer": round(c.slicer), "agrees": c.agrees});
            map.insert(
                "check".into(),
                json!({
                    "layers": check.layers.map(pair),
                    "filament_mm": check.filament_mm.map(pair),
                    "agrees": check.agrees(),
                    "said": if check.agrees() {
                        check.agreement()
                    } else {
                        check.problems().join("; ")
                    },
                }),
            );
        }
        if feats.travel.count > 0 {
            map.insert("travel".into(), json!(feats.travel));
            map.insert("retraction".into(), json!(feats.retraction));
        }
        if feats.annotated {
            map.insert(
                "features".into(),
                json!(feats
                    .by_feature
                    .iter()
                    .take(8)
                    .map(|f| json!({
                        "feature": f.feature,
                        "label": f.label,
                        "speed_mm_s": f.speed_mm_s,
                        "flow_mm3_s": f.flow_mm3_s,
                        "flow_max_mm3_s": round(f.flow_max_mm3_s),
                        "share_of_plastic": f.share_of_plastic,
                        "pieces": f.pieces,
                    }))
                    .collect::<Vec<_>>()),
            );
            map.insert("objects".into(), json!(feats.objects.len()));
            if let Some(g) = &feats.gap_fill {
                map.insert("gap_fill".into(), json!(g));
            }
            if let Some(w) = &feats.visible_wall {
                map.insert("visible_wall".into(), json!(w));
            }
            if let Some(u) = &feats.unsupported {
                map.insert(
                    "unsupported".into(),
                    json!({
                        "layers_checked": u.layers_checked,
                        "solid_mm": u.solid_mm,
                        "solid_over_air_mm": u.solid_over_air_mm,
                        "longest_solid_span_mm": u.longest_solid_span_mm,
                        "solid": u.solid.iter().take(3).collect::<Vec<_>>(),
                        "longest_bridge_span_mm": u.longest_bridge_span_mm,
                        "bridges": u.bridges.iter().take(2).collect::<Vec<_>>(),
                        "complete": u.complete,
                    }),
                );
            }
        }
    }

    Evidence {
        printer: printer.map(|p| {
            let mut pe = PrinterEvidence::from(p);
            if let Some((c, measured)) = ceiling {
                // The ceiling this print is held to: with a measured curve,
                // the curve at the temperature most of it is printed at. The
                // same number as the flow block carries, so the evidence
                // never states two.
                pe.ceiling_mm3_s = feats.flow.as_ref().map_or(c, |f| f.ceiling_mm3_s);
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
        findings: findings::findings(feats, slicer, ceiling),
        sliced_with: SlicedWith::read(slicer),
        maker: None,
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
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
    /// Where that evidence comes from: `file`, `printer`, `photo`, `notes`, or
    /// `prior` for general experience with nothing in this evidence behind it.
    /// Empty when the model did not say. Asked for so that what was measured
    /// and what was inferred stay apart on the page.
    #[serde(default)]
    pub basis: String,
    /// The one metric this cause predicts, e.g. `line_width_mm`. Empty when the
    /// model will not commit to a number — and then the cause is untestable by
    /// [`pl_causal::rank_tests`], which is the point of asking.
    #[serde(default)]
    pub metric: String,
    /// The value predicted for [`Cause::metric`] if this cause is right.
    #[serde(default)]
    pub prediction: Option<f64>,
}

/// The sources a cause may claim.
pub const BASES: &[&str] = &["file", "printer", "photo", "notes", "prior"];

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

/// A lever the evidence argues against.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RuledOut {
    /// The setting or lever, a catalog key where there is one.
    #[serde(default, alias = "setting", alias = "name")]
    pub lever: String,
    /// The number that argues against it.
    #[serde(default, alias = "why", alias = "reason")]
    pub because: String,
    /// True when the file itself says so; false when it is the model's reading.
    #[serde(default)]
    pub measured: bool,
}

/// Something to do that costs no print and separates two causes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Check {
    /// What to do, exactly, with the command where there is one.
    #[serde(default, alias = "do", alias = "check")]
    pub action: String,
    /// What it means if the thing happens.
    #[serde(default, alias = "if_yes")]
    pub if_so: String,
    /// What it means if it does not.
    #[serde(default, alias = "if_no")]
    pub if_not: String,
    /// How long it takes, minutes.
    #[serde(default)]
    pub minutes: f64,
}

/// Read a list whose items may be the agreed object or a bare sentence.
///
/// Without a JSON schema to hold it, a model writes `["retraction is fine"]`
/// where an object was asked for. One malformed item must not cost the whole
/// sample, so each is read on its own and a bare string becomes the item's
/// main field.
fn lenient<'de, D, T>(d: D, from_text: fn(String) -> T) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let items = Option::<Vec<Value>>::deserialize(d)?.unwrap_or_default();
    Ok(items
        .into_iter()
        .filter_map(|v| match v {
            Value::String(s) => Some(from_text(s)),
            other => serde_json::from_value(other).ok(),
        })
        .collect())
}

fn ruled_out_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<RuledOut>, D::Error> {
    lenient(d, |text| RuledOut {
        because: text,
        ..RuledOut::default()
    })
}

fn check_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Check>, D::Error> {
    lenient(d, |text| Check {
        action: text,
        ..Check::default()
    })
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
    /// Levers the evidence argues against.
    #[serde(default, deserialize_with = "ruled_out_list")]
    pub ruled_out: Vec<RuledOut>,
    /// Checks that cost no print, cheapest first.
    #[serde(default, deserialize_with = "check_list")]
    pub checks: Vec<Check>,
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
        "required": ["summary", "causes", "changes", "ruled_out", "checks", "cannot_tell_apart", "measurements_needed"],
        "properties": {
            "summary": {"type": "string", "description": "Two or three sentences: what you think happened and what the single most likely fix is."},
            "causes": {
                "type": "array",
                "description": "Ranked candidate causes, most likely first.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["fault", "param", "confidence", "evidence", "basis", "metric", "prediction"],
                    "properties": {
                        "fault": {"type": "string", "description": "snake_case fault id, e.g. under_extrusion"},
                        "param": {"type": "string", "description": "the parameter it points at, e.g. pressure_advance"},
                        "confidence": {"type": "number"},
                        "evidence": {"type": "string", "description": "the number or photo region this rests on; 'the photo' alone is not evidence"},
                        "basis": {"type": "string", "enum": BASES, "description": "where that evidence comes from; 'prior' means general experience and nothing in this evidence"},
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
                        "current": {"description": "the value in 'What the file was sliced with', or null if it is not there"},
                        "why": {"type": "string"},
                        "confidence": {"type": "number"},
                        "order": {"type": "integer"}
                    }
                }
            },
            "ruled_out": {
                "type": "array",
                "description": "Levers the evidence argues against, each with the number that does it. Empty if none.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["lever", "because"],
                    "properties": {
                        "lever": {"type": "string", "description": "a catalog key where there is one, e.g. retraction_length"},
                        "because": {"type": "string", "description": "the measured fact that argues against it"}
                    }
                }
            },
            "checks": {
                "type": "array",
                "description": "Checks that cost no print and separate two causes, cheapest first. Empty if none.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action", "if_so", "if_not", "minutes"],
                    "properties": {
                        "action": {"type": "string", "description": "what to do, exactly, with the G-code line if there is one"},
                        "if_so": {"type": "string", "description": "what it means if the thing happens"},
                        "if_not": {"type": "string", "description": "what it means if it does not"},
                        "minutes": {"type": "number"}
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

/// How the warning begins when this program's count of a file does not match
/// the slicer's own. The check is [`pl_gcode::check`].
pub const MISREAD: &str = "printlab's reading of this file does not match the slicer's";

/// How the warning about answers that named different faults begins. The page
/// says the same thing beside its row of votes, and leaves out a warning that
/// starts like this so it is not said twice.
pub const DISAGREED: &str = "the answers disagreed about the fault";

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
                .then(|| sweep_scripts(&r.test.id))
                .filter(|v: &Vec<String>| !v.is_empty())
                .map(|v| v.join("\n"));
            let (what, unit) = metric_words(&r.test.metric);
            let apart = trim_number(r.separation);
            json!({
                "id": r.test.id,
                "name": test_name(&r.test.id),
                "metric": r.test.metric,
                "measures": if unit.is_empty() { what.clone() } else { format!("{what}, {unit}") },
                "minutes": r.test.minutes,
                "separates": separates,
                "separation": (r.separation * 1e4).round() / 1e4,
                "why": format!(
                    "the leading causes predict a {what} {apart}{gap}{unit} apart, which one {:.0}-minute print settles",
                    r.test.minutes,
                    gap = if unit.is_empty() { "" } else { " " },
                ),
                "generate": slug(&r.test.id).map(|artifact| {
                    format!("printlab sweep {artifact} --out {id}.gcode", id = r.test.id)
                }),
                "runtime_scripts": runtime,
            })
        })
        .collect()
}

/// The calibration prints that would replace a number nobody measured.
///
/// Built from the findings, not from the model: whether the ceiling is assumed
/// and whether the file brakes on its walls are facts, and no answer has to
/// think of them. OrcaSlicer makes both prints itself.
#[must_use]
pub fn open_tests(found: &[Finding], facts: Facts<'_>) -> Vec<Value> {
    let has = |id: &str| found.iter().find(|f| f.id == id);
    let mut out = Vec::new();
    if facts.ceiling_assumed && has("flow_over_ceiling").is_some() {
        out.push(json!({
            "id": "orca_max_flow_rate",
            "name": "Max flow rate calibration",
            "metric": "melt_ceiling_mm3_s",
            "measures": "the most this hotend melts, mm³/s",
            "why": "the melt ceiling in this report is assumed. This print measures it for this hotend, this filament and this temperature, and settles whether the flow in this file is too much",
            "how": "OrcaSlicer's Calibration menu has it as Max flow rate. Print it at the temperature you will use",
            "then": "enter the flow where the surface first goes bad as this printer's hotend limit, under Settings",
            "sets": "hotend_limit",
        }));
    }
    let pa = facts
        .slicer
        .is_some_and(|s| s.number("pressure_advance").is_some());
    if let Some(f) = has("wall_brakes").filter(|_| pa) {
        out.push(json!({
            "id": "orca_pressure_advance",
            "name": "Pressure advance calibration",
            "metric": "pressure_advance_s",
            "measures": "pressure advance for this filament, s",
            "why": format!("{} A value carried over from another filament leaves a blob at each brake", f.text),
            "how": "OrcaSlicer's Calibration menu has it as Pressure advance. Print it after the temperature is settled: the right value moves with it",
            "then": "enter it in the filament profile",
        }));
    }
    out
}

/// A measurement's name in words and its unit, for a sentence a person reads.
fn metric_words(metric: &str) -> (String, &'static str) {
    match metric {
        "line_width_mm" => ("line width".into(), "mm"),
        "corner_radius_mm" => ("corner radius".into(), "mm"),
        "mass_g" => ("mass".into(), "g"),
        "string_area_mm2" => ("string area".into(), "mm²"),
        other => (other.replace('_', " "), ""),
    }
}

/// `retraction_tower@1` as a title: "Retraction tower".
fn test_name(id: &str) -> String {
    let base = id.split('@').next().unwrap_or(id).replace('_', " ");
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => base,
    }
}

/// A number as a person writes it: three decimals at most, no trailing zeros.
fn trim_number(v: f64) -> String {
    let text = format!("{v:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" {
        "0".into()
    } else {
        text.to_string()
    }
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

/// The Klipper lines a runtime-swept artifact steps through, in order.
///
/// These are the values the artifact itself lays down, one region each. They
/// used to be built from the causes' predictions, which are values of the
/// *measurement* (a corner radius, an area of string) and not of the setting:
/// a predicted 40 mm² of string became `RETRACT_LENGTH=40`. An artifact with
/// no generator gets no lines rather than invented ones.
fn sweep_scripts(test_id: &str) -> Vec<String> {
    use pl_patterns::{Artifact, CornerGrid};
    match test_id {
        "corner_grid@1" => CornerGrid::default()
            .regions()
            .iter()
            .map(|r| pl_moonraker::Tunable::PressureAdvance.script(r.value))
            .collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// The validated answer
// ---------------------------------------------------------------------------

/// A change that survived validation, ready to render.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    /// The catalog's name for the setting.
    pub key: String,
    /// The key OrcaSlicer stores it under, where that is not the catalog's:
    /// the bed temperature is kept once per plate type.
    #[serde(default)]
    pub config_key: Option<String>,
    /// What the setting is, in words.
    pub label: String,
    /// `Process > Speed > Other layers speed > Outer wall`.
    pub path: String,
    /// How to get to the tab that path starts at.
    #[serde(default)]
    pub how_to_open: String,
    /// Which tab, as text: filament / process / machine / external.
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
    /// The value it has now.
    #[serde(default)]
    pub current: Option<String>,
    /// Where `current` came from: `file` when it was read from the file's own
    /// settings block, `model` when the model supplied it and nothing checked.
    #[serde(default)]
    pub current_from: Option<String>,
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
    /// runtime-settable *and* the line would last through this file. This is
    /// what makes a confirmation print minutes, not hours.
    #[serde(default)]
    pub runtime_script: Option<String>,
    /// What the runtime line changes besides this setting — or, when there is
    /// no line, why one would not work on this file.
    #[serde(default)]
    pub runtime_note: Option<String>,
    /// Who proposed it: `model`, `file` when no answer did and a finding calls
    /// for it by itself, or `maker` when the value is the filament maker's.
    #[serde(default = "by_model")]
    pub origin: String,
    /// Something to look out for when making this change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mind: Option<String>,
    /// A fact from the file that argues against this change. The change is
    /// still shown: the person decides, knowing what the file says.
    #[serde(default)]
    pub caution: Option<String>,
}

fn by_model() -> String {
    "model".into()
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
    /// Levers the evidence argues against: the file's first, then the model's.
    #[serde(default)]
    pub ruled_out: Vec<RuledOut>,
    /// Checks that cost no print, quickest first.
    #[serde(default)]
    pub checks: Vec<Check>,
    /// Sample agreement.
    pub agreement: Agreement,
    /// Said when a cause an answer put first was moved down, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_down: Option<String>,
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

/// Where a run is, for a caller that wants to show more than a spinner.
///
/// A diagnosis takes as long as the model does, which is minutes on a small
/// GPU. "Still working" is not information; "second of three answers" is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Stage {
    /// Fetching the program and the printer's state.
    Reading,
    /// Turning the program into numbers.
    Measuring,
    /// Waiting for one of the model's answers.
    Asking {
        /// Which answer, from 1.
        sample: usize,
        /// Of how many.
        of: usize,
    },
    /// Checking the answers against the catalog and the file.
    Checking,
}

/// A callback told each [`Stage`] as a run reaches it.
pub type OnStage<'a> = &'a (dyn Fn(Stage) + Send + Sync);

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
         OrcaSlicer. You are given measurements, not vibes: findings computed from \
         the exact G-code that printed the bad part, the settings it was sliced \
         with, the printer's live Klipper configuration, and photographs.\n\n\
         YOUR JOB\n\
         Decide which fault family explains the evidence, then name the specific \
         OrcaSlicer settings to change, in the order they should be tried. You are \
         not being paid for confidence; you are being paid for being right about \
         which one thing to change first.\n\n",
    );
    s.push_str(&method::prompt_section());
    s.push_str(
        "\nRULES\n\
         1. `changes[].setting` MUST be a key from the catalog below. If the fix you \
            want is not in the catalog, put it in `measurements_needed` or say so in \
            `summary` instead - never invent a key name.\n\
         2. The numbers outrank the photograph. \"What the file shows\" lists facts \
            computed from the file; a HIGH one is the primary cause unless another \
            fact contradicts it, whatever the surface looks like. If \
            `flow.max_observed_mm3_s` exceeds `flow.max_ceiling_mm3_s`, the ceiling \
            in force where that peak is asked, the hotend cannot melt \
            what the file asked for. That holds only for a MEASURED ceiling. If the \
            ceiling is marked ASSUMED, nobody knows what this hotend melts: being \
            over it is not evidence of under-extrusion, so do not name \
            under_extrusion first unless a photo or a note shows thin lines or gaps, \
            and say which.\n\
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
         6. Give a `value`, not only a direction. Use OrcaSlicer's units. `current` \
            is the value under \"What the file was sliced with\": copy it from \
            there, or give null - never guess it, and never recommend the value a \
            setting already has. Move the smallest amount that could plausibly fix \
            it: for flow-type ratios a first step is +/-0.01 to 0.03, for \
            temperatures 5-10 C, for speeds 10-20%. Where a finding gives a value to \
            use, use that value exactly. The number in `why` is the number in `value`.\n\
         7. `why` must cite the evidence: a number, a layer, a config value, or a \
            named region of a photo. \"This usually helps\" is not a reason.\n\
         8. Do not recommend cosmetic or unrelated settings. Do not recommend \
            changing more than 4 settings. Never recommend a value outside the \
            min/max shown in the catalog.\n\
         8b. For every cause, name the ONE metric it predicts and the number you \
            expect there if it is true (`metric` + `prediction`, in the units you \
            name). A cause with no number is not a cause, it is a mood - and the \
            test selector cannot use it. Prefer metrics the system can measure: \
            line_width_mm, corner_radius_mm, string_area_mm2, mass_g. Two causes \
            that predict different values of the SAME metric can be told apart by one \
            print; flow, counts and lengths read from the file are evidence, not \
            predictions.\n\
         9. Wet filament, a worn nozzle, a loose belt and a failing heater are not \
            slicer settings. When the pattern points at one of those, say it in \
            `summary`, put the check that would show it in `checks`, and what to \
            measure in `measurements_needed`; do not dress it up as a flow change.\n\
         10. `causes[].basis` says where the evidence for that cause comes from: \
            `file` (a number from the file or its settings), `printer` (the live \
            Klipper state), `photo`, `notes` (what the operator wrote), or `prior` \
            (general experience, nothing in this evidence). `prior` is allowed, and \
            it is better than a `photo` you cannot localize.\n\
         11. `ruled_out` lists levers the evidence argues AGAINST, each with the \
            number that does it. Where \"What the file shows\" rules a setting out, \
            do not recommend that setting unless you say what the finding missed. A \
            setting is not ruled out because another fault is worse, and never when a \
            finding points at it.\n\
         12. `checks` lists what the person can do WITHOUT printing to separate two \
            causes, quickest first: the exact action (with the G-code line if there \
            is one), what it means if it happens (`if_so`), what it means if it does \
            not (`if_not`), and the minutes it takes. A purge in the air, a cold \
            pull: these come before a test print. Nothing that needs a print belongs \
            here, and nothing that changes the plate or a setting: that is a change. \
            If the operator says the spool was dried, do not ask them to check \
            that again; a purge still shows whether it worked.\n\n\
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
        s.push_str(&format!("{fault}: {}", params.join(", ")));
        if let Some(m) = pl_causal::meaning(&fault.0) {
            s.push_str(&format!(" ({m})"));
        }
        s.push('\n');
    }
    s.push_str("\nSETTING CATALOG - key<TAB>unit<TAB>bounds<TAB>dialog<TAB>what it explains:\n");
    s.push_str(&pl_orca::prompt_table());
    s.push_str(
        "\nRUNTIME-TESTABLE (no re-slice, test this print): pressure_advance \
         [SET_PRESSURE_ADVANCE], accel / velocity / square_corner_velocity \
         [SET_VELOCITY_LIMIT], retraction_length / retraction_speed \
         [SET_RETRACTION, firmware retraction only], fan [M106], nozzle_temp \
         [M104], bed_temp [M140]. A file that sets one of these itself, again and \
         again, overwrites a typed value; the report says so for you.\n",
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
            let varies = ev
                .file
                .pointer("/flow/ceiling_varies")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            s.push_str(&format!(
                "Melt ceiling: {} mm^3/s [{}{}]\n\n",
                p.ceiling_mm3_s,
                if p.ceiling_measured {
                    "measured"
                } else {
                    "ASSUMED - not measured for this hotend"
                },
                if varies {
                    "; it moves with the nozzle temperature, and this is its value where most of the file is printed"
                } else {
                    ""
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

    s.push_str("## What the file was sliced with\n");
    match &ev.sliced_with {
        Some(w) => {
            let mut who: Vec<String> = Vec::new();
            who.extend(w.generator.clone());
            who.extend(w.filament_profile.as_ref().map(|f| match &w.filament_type {
                Some(t) => format!("filament profile \"{f}\" ({t})"),
                None => format!("filament profile \"{f}\""),
            }));
            who.extend(
                w.process_profile
                    .as_ref()
                    .map(|p| format!("process profile \"{p}\"")),
            );
            who.extend(
                w.printer_profile
                    .as_ref()
                    .map(|p| format!("printer profile \"{p}\"")),
            );
            who.extend(w.nozzle_mm.map(|n| format!("nozzle {n} mm")));
            who.extend(
                w.nozzle_range_c
                    .map(|[lo, hi]| format!("filament profile's nozzle range {lo} to {hi} C")),
            );
            if !who.is_empty() {
                s.push_str(&who.join("; "));
                s.push('\n');
            }
            s.push_str(
                "Read from the file's own settings block. These are the values in force: \
                 use them as `current`.\n",
            );
            for now in &w.settings {
                s.push_str(&format!(
                    "{} = {}\n",
                    now.key,
                    pl_orca::with_unit(&now.value, &now.unit)
                ));
            }
            s.push('\n');
        }
        None => s.push_str(
            "unavailable - the file carries no settings block, so the current value of every \
             setting is UNKNOWN: give `current` as null\n\n",
        ),
    }

    s.push_str("## What the file shows\n");
    if ev.findings.is_empty() {
        s.push_str("Nothing in the file crossed a limit. That is a finding too: look outside the file.\n\n");
    } else {
        s.push_str(
            "Computed from the file, not estimated. Each is a fact; weigh the HIGH ones first.\n",
        );
        for f in &ev.findings {
            s.push_str(&format!(
                "- [{}] {} {}",
                f.weight.to_uppercase(),
                f.text,
                f.means
            ));
            if !f.settings.is_empty() {
                s.push_str(&format!(" (settings: {})", f.settings.join(", ")));
            }
            if !f.rules_out.is_empty() {
                s.push_str(&format!(" (RULES OUT: {})", f.rules_out.join(", ")));
            }
            if let Some(advice) = &f.advice {
                s.push_str(&format!(" (not a setting: {advice})"));
            }
            if !f.suggests.is_empty() {
                let to: Vec<String> = f
                    .suggests
                    .iter()
                    .map(|x| format!("{} = {}", x.setting, show_value(&x.value)))
                    .collect();
                s.push_str(&format!(" (value to use: {})", to.join(", ")));
            }
            s.push('\n');
        }
        s.push('\n');
    }

    s.push_str("## The G-code that produced the defect\n");
    s.push_str("Derived from the file itself; the file was not sent.\n");
    // Compact on purpose: indentation is a third of a pretty-printed digest,
    // and a model with a small context window reads every byte of it.
    s.push_str(&serde_json::to_string(&ev.file).unwrap_or_else(|_| "{}".into()));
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
        "JSON only. Rank the causes and say what each rests on, order the OrcaSlicer \
         changes, say what the evidence rules out, give the checks that cost no print, \
         then state what you cannot tell apart and what measurement would settle it.",
    );
    s
}

// ---------------------------------------------------------------------------
// Validation against the catalog and the file
// ---------------------------------------------------------------------------

/// Check one sample's suggestion against the catalog. Returns the changes that
/// survived and the ones that did not.
#[must_use]
pub fn validate(s: &Suggestion) -> (Vec<Change>, Vec<Rejected>) {
    validate_with(s, Facts::default())
}

/// Why a value typed at the console would not last through this file, when it
/// would not.
///
/// A runtime line is offered because it saves a re-slice. On a file that sets
/// the same knob itself on every feature it saves nothing: the typed value is
/// gone within a second, the print comes out the same, and the person
/// concludes the setting does not matter. Saying "this one needs a re-slice"
/// is the useful answer.
fn overwritten(tunable: pl_moonraker::Tunable, feats: &Features) -> Option<String> {
    use pl_moonraker::Tunable as T;
    if matches!(tunable, T::RetractionLength | T::RetractionSpeed) {
        // `SET_RETRACTION` configures firmware retraction and nothing else.
        if feats.retraction.count > 0 && !feats.retraction.firmware {
            return Some(
                "this file retracts with its own moves, so SET_RETRACTION changes nothing: \
                 it needs a re-slice"
                    .into(),
            );
        }
        return None;
    }
    let (op, param) = tunable.command();
    // How often the file sets the knob itself. A zero is a heater or a fan
    // switched off, which sets nothing a print runs at.
    let set = |op: &str, param: &str| {
        feats
            .runtime_command(op)
            .and_then(|c| c.params.iter().find(|p| p.name == param))
            .map_or(0, |p| p.count - p.zeros)
    };
    let mut times = set(op, param);
    let mut named = format!("{op} {param}");
    // The same knob under another command: `M204` sets acceleration as well,
    // and the waiting forms of the temperature commands set the same target.
    let other = match tunable {
        T::Accel => Some(("M204", set("M204", "S").max(set("M204", "P")))),
        T::ExtruderTemp => Some(("M109", set("M109", "S"))),
        T::BedTemp => Some(("M190", set("M190", "S"))),
        _ => None,
    };
    if let Some((op2, n)) = other.filter(|(_, n)| *n > 0) {
        times += n;
        named = format!("{named} and {op2}");
    }
    // Once is how a slicer applies a setting at the start, and a temperature
    // up to three times: a preheat, the first layer, the rest. A value typed
    // later outlives those. More means the file sets it per feature or per layer.
    let allowed = match tunable {
        T::ExtruderTemp | T::BedTemp => 3,
        _ => 1,
    };
    (times > allowed).then(|| {
        format!(
            "the file sets this itself {} times ({named}), so a value typed at the \
             console is overwritten at once: it needs a re-slice",
            findings::count(times)
        )
    })
}

/// Give a change the runtime line that tests it, when one would work here.
fn attach_runtime(change: &mut Change, setting: &pl_orca::Setting, facts: Facts<'_>) {
    change.runtime_script = None;
    change.runtime_note = None;
    let (Some(value), Some(tunable)) = (change.value, setting.tunable) else {
        return;
    };
    if let Some(why) = facts.features.and_then(|f| overwritten(tunable, f)) {
        change.runtime_note = Some(why);
        return;
    }
    change.runtime_script = setting.runtime_script(value);
    change.runtime_note = setting.runtime_note().map(str::to_string);
}

/// A choice as the model wrote it: a name, or `true`/`1` for an on/off setting.
fn option_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

/// [`validate`], against what the file itself says.
///
/// With the file's settings known, `current` is read from them rather than
/// taken on the model's word, a change to the value a setting already has is
/// dropped, and the direction follows the two numbers. With its runtime
/// commands known, a console line is offered only where it would last.
#[must_use]
pub fn validate_with(s: &Suggestion, facts: Facts<'_>) -> (Vec<Change>, Vec<Rejected>) {
    let get = |key: &str| -> Option<String> {
        facts.slicer.and_then(|sl| sl.get(key)).map(str::to_string)
    };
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
            match c.value.as_ref().and_then(option_text) {
                Some(w) => match setting.option_named(&w) {
                    Some(o) => value_text = Some(o.to_string()),
                    None => {
                        rejected.push(Rejected {
                            setting: c.setting.clone(),
                            reason: format!("{w:#?} is not one of {}", setting.options.join(" | ")),
                        });
                        continue;
                    }
                },
                None => {
                    rejected.push(Rejected {
                        setting: c.setting.clone(),
                        reason: "no option chosen".into(),
                    });
                    continue;
                }
            }
        }

        let now = setting.current(&get);
        if let Some(now) = &now {
            // Compared as the model wrote it as well as after clamping: a file
            // already outside the envelope must not turn "leave it at 65" into
            // "change 65 to the envelope's edge".
            let asked = c.value.as_ref().and_then(number);
            let near = |a: f64, b: f64| (a - b).abs() < setting.step / 2.0;
            let same = match (value, now.number, value_text.as_deref()) {
                (Some(v), Some(n), _) => {
                    near(v, setting.quantize(n)) || asked.is_some_and(|a| near(a, n))
                }
                (None, _, Some(t)) => t.eq_ignore_ascii_case(&now.text),
                _ => false,
            };
            if same {
                rejected.push(Rejected {
                    setting: c.setting.clone(),
                    reason: format!(
                        "already {} in this file: nothing to change",
                        pl_orca::with_unit(&now.text, setting.unit)
                    ),
                });
                continue;
            }
            // Held to the envelope, a value can land on the other side of
            // what the file already has: asked 800 up from 700 and held to
            // 600, it would read as a change down. That is not what was asked,
            // and no change inside the envelope is.
            if let (Some(asked), Some(v), Some(n)) = (clamped_from, value, now.number) {
                let side = |x: f64| {
                    if (x - n).abs() < setting.step / 2.0 {
                        0.0
                    } else {
                        (x - n).signum()
                    }
                };
                if side(v) != side(asked) {
                    rejected.push(Rejected {
                        setting: c.setting.clone(),
                        reason: format!(
                            "the model asked for {asked}, outside the {} to {} this catalog allows, \
                             and the file already has {}: no change within it goes the way it asked",
                            setting.min,
                            setting.max,
                            pl_orca::with_unit(&now.text, setting.unit)
                        ),
                    });
                    continue;
                }
            }
        }
        // Two numbers say which way it moves; the model's word is the fallback.
        let direction = match (value, now.as_ref().and_then(|n| n.number)) {
            (Some(v), Some(n)) if v > n => "up".to_string(),
            (Some(v), Some(n)) if v < n => "down".to_string(),
            _ => direction,
        };
        let (current, current_from) = match now {
            Some(now) => (Some(now.text), Some("file".to_string())),
            None => {
                let claimed = c
                    .current
                    .as_ref()
                    .filter(|v| !v.is_null())
                    .map(show_value)
                    .filter(|v| !v.trim().is_empty());
                let from = claimed.as_ref().map(|_| "model".to_string());
                (claimed, from)
            }
        };

        let mut change = Change {
            key: setting.key.to_string(),
            config_key: setting
                .config_key(&get)
                .filter(|k| k.as_str() != setting.key),
            label: setting.label.to_string(),
            path: setting.path(),
            how_to_open: setting.scope.how_to_open().to_string(),
            scope: format!("{:?}", setting.scope).to_ascii_lowercase(),
            scope_note: setting.scope.blurb().to_string(),
            unit: setting.unit.to_string(),
            value,
            value_text,
            current,
            current_from,
            direction,
            why: c.why.unwrap_or_default(),
            confidence: c.confidence.unwrap_or(0.5).clamp(0.0, 1.0),
            support: 1,
            clamped_from,
            runtime_script: None,
            runtime_note: None,
            origin: by_model(),
            mind: None,
            caution: None,
        };
        attach_runtime(&mut change, &setting, facts);
        changes.push(change);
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
    aggregate_with(samples, requested, Facts::default(), &[])
}

/// One setting-and-direction as several samples proposed it.
struct Proposal {
    change: Change,
    /// What each answer asked for, whole: a value is shown with the reason
    /// that was given for it, never with one given for another value.
    answers: Vec<Change>,
    /// Values that were held to the envelope, beside what was asked.
    clamps: Vec<(f64, f64)>,
    place: usize,
}

fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// [`aggregate`], against the file: each change is validated with its facts,
/// and what the file rules out is stated before anything the model says.
#[must_use]
pub fn aggregate_with(
    samples: &[Suggestion],
    requested: usize,
    facts: Facts<'_>,
    found: &[Finding],
) -> Diagnosis {
    let usable = samples.len();
    let mut moved = 0;
    let samples: Vec<Suggestion> = samples
        .iter()
        .map(|s| {
            let (s, was_moved) = weigh(s, facts);
            moved += usize::from(was_moved);
            s
        })
        .collect();
    let samples = samples.as_slice();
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

    let mut proposals: Vec<Proposal> = Vec::new();
    let mut rejected: Vec<Rejected> = Vec::new();
    let mut seen_rejected: Vec<String> = Vec::new();
    // Every answer is validated before any is merged, so that how they are
    // grouped cannot depend on the order they came in.
    let mut answers: Vec<Vec<Change>> = Vec::new();
    for s in samples {
        let (changes, drops) = validate_with(s, facts);
        answers.push(changes);
        for r in drops {
            if !seen_rejected.contains(&r.setting) {
                seen_rejected.push(r.setting.clone());
                rejected.push(r);
            }
        }
    }
    // Which ways each setting is asked to move, over all the answers.
    let mut ways: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for c in answers.iter().flatten() {
        let (up, down) = ways.entry(c.key.clone()).or_default();
        *up |= c.direction == "up";
        *down |= c.direction == "down";
    }
    // "Set it to 250" beside "raise it to 250" is the same change. Beside both
    // a raise and a lower it sides with neither, and stays a change of its own.
    let way_of = |c: &Change| -> String {
        if c.direction != "set" {
            return c.direction.clone();
        }
        match ways.get(&c.key) {
            Some((true, false)) => "up".into(),
            Some((false, true)) => "down".into(),
            _ => "set".into(),
        }
    };
    for changes in answers {
        // One answer supports a change once, however often it names it.
        let mut backed: Vec<usize> = Vec::new();
        for (place, c) in changes.into_iter().enumerate() {
            let way = way_of(&c);
            let at = proposals
                .iter()
                .position(|p| p.change.key == c.key && p.change.direction == way);
            let i = match at {
                Some(i) => i,
                None => {
                    proposals.push(Proposal {
                        change: Change {
                            support: 0,
                            confidence: 0.0,
                            clamped_from: None,
                            direction: way,
                            ..c.clone()
                        },
                        answers: Vec::new(),
                        clamps: Vec::new(),
                        place: 0,
                    });
                    proposals.len() - 1
                }
            };
            if backed.contains(&i) {
                continue;
            }
            backed.push(i);
            let p = &mut proposals[i];
            p.change.support += 1;
            // Mean of the confidences seen, weighted equally per sample.
            p.change.confidence += (c.confidence - p.change.confidence) / p.change.support as f64;
            if let (Some(asked), Some(v)) = (c.clamped_from, c.value) {
                p.clamps.push((v, asked));
            }
            p.answers.push(c);
            p.place += place;
        }
    }
    for p in &mut proposals {
        // Samples that agree on the setting rarely agree on the last digit.
        // The middle value is the one no single sample can drag.
        // It is one an answer gave, not a mean of two: a mean is a number
        // nobody proposed, beside a reason that names another.
        if let Some(chosen) = chosen(&p.answers) {
            p.change.why = chosen.why.clone();
            p.change.value = chosen.value;
            p.change.value_text.clone_from(&chosen.value_text);
        }
        if let (Some(v), Some(setting)) = (p.change.value, pl_orca::find(&p.change.key)) {
            // "Held to a sane range" only when the value shown is one that was.
            p.change.clamped_from = p
                .clamps
                .iter()
                .find(|(held, _)| (held - v).abs() < setting.step / 2.0)
                .map(|(_, asked)| *asked);
            attach_runtime(&mut p.change, &setting, facts);
        }
        // What the file argues against is said on the change, not hidden: the
        // finding is conditional on the symptom, and the person can see both.
        p.change.caution = found
            .iter()
            .find(|f| f.rules_out.contains(&p.change.key))
            .map(|f| f.text.clone());
    }
    // Most supported first, then the order the samples gave, then confidence.
    proposals.sort_by(|a, b| {
        let mean = |p: &Proposal| p.place as f64 / p.change.support.max(1) as f64;
        b.change
            .support
            .cmp(&a.change.support)
            .then(mean(a).total_cmp(&mean(b)))
            .then(b.change.confidence.total_cmp(&a.change.confidence))
            .then_with(|| a.change.key.cmp(&b.change.key))
            .then_with(|| a.change.direction.cmp(&b.change.direction))
    });
    let mut changes: Vec<Change> = proposals.into_iter().map(|p| p.change).collect();
    add_suggested(&mut changes, facts, found);
    let far = found.iter().any(|f| f.id == "long_trips_between_parts");
    for c in &mut changes {
        if c.key == "travel_speed" && c.direction == "down" && far {
            c.mind = Some(
                "a slower trip gives the nozzle longer to ooze, and this file has long trips between its parts".into(),
            );
        }
        if c.key == "print_sequence" && c.value_text.as_deref() == Some("by object") {
            c.mind = Some(
                "each finished part stays on the bed while the next is printed, so the toolhead and the gantry need clearance around it. Putting the parts side by side shortens the same trips and needs none".into(),
            );
        }
    }

    let mut causes = rep.map(|r| r.causes.clone()).unwrap_or_default();
    // Re-rank the representative's causes by how often the fault name appeared
    // across samples, so a fault one sample liked does not outrank a fault all
    // three named.
    for c in &mut causes {
        if let Some(n) = votes.get(&normalize_fault(&c.fault)) {
            c.confidence = (*n as f64 / usable.max(1) as f64).max(c.confidence * 0.5);
        }
        let basis = c.basis.trim().to_ascii_lowercase();
        c.basis = if BASES.contains(&basis.as_str()) {
            basis
        } else {
            String::new()
        };
    }

    let mut cannot: Vec<String> = Vec::new();
    let mut need: Vec<String> = Vec::new();
    // The file's own verdicts first: they were measured.
    let mut ruled_out: Vec<RuledOut> = found
        .iter()
        .flat_map(|f| {
            f.rules_out.iter().map(|lever| RuledOut {
                lever: lever.clone(),
                because: f.text.clone(),
                measured: true,
            })
        })
        .collect();
    let mut checks: Vec<Check> = Vec::new();
    for s in samples {
        for c in &s.cannot_tell_apart {
            if !cannot.iter().any(|x| merge::same_pair(x, c)) && cannot.len() < 6 {
                cannot.push(c.clone());
            }
        }
        for m in &s.measurements_needed {
            if !need.iter().any(|x| merge::same_measurement(x, m)) && need.len() < 6 {
                need.push(m.clone());
            }
        }
        for r in &s.ruled_out {
            let because = r.because.trim();
            if because.is_empty() {
                continue;
            }
            // A catalog key where the model used one; its own words otherwise.
            let lever = pl_orca::find(&r.lever)
                .map_or_else(|| r.lever.trim().to_string(), |s| s.key.to_string());
            // The model may not wave away what the file gives a reason to look
            // at. "Not the main fault" is not evidence against a setting.
            if found.iter().any(|f| f.settings.contains(&lever)) {
                continue;
            }
            let known = ruled_out.iter().any(|x| {
                (!lever.is_empty() && squash(&x.lever) == squash(&lever))
                    || squash(&x.because) == squash(because)
            });
            if !known && ruled_out.len() < 6 {
                ruled_out.push(RuledOut {
                    lever,
                    because: because.to_string(),
                    measured: false,
                });
            }
        }
        for c in &s.checks {
            let action = c.action.trim();
            if action.is_empty() {
                continue;
            }
            // These are the checks that cost no print, and the operator has
            // already answered one of them.
            if merge::needs_a_print(action)
                || (facts.ceiling_assumed && merge::about_melt_ceiling(action))
                || (facts.spool_dried && merge::asks_if_dry(action))
            {
                continue;
            }
            let known = checks.iter().any(|x| merge::same_check(&x.action, action));
            if !known && checks.len() < 5 {
                checks.push(Check {
                    action: action.to_string(),
                    if_so: c.if_so.trim().to_string(),
                    if_not: c.if_not.trim().to_string(),
                    minutes: if c.minutes.is_finite() {
                        c.minutes.max(0.0)
                    } else {
                        0.0
                    },
                });
            }
        }
    }
    // Ooze and zits look the same from a damp spool as from a hot nozzle, and
    // the file cannot tell which. Two minutes and no print can, so the check is
    // there whether or not an answer thought of it.
    let oozes = matches!(primary.as_deref(), Some("stringing" | "blobs_and_zits"));
    let temp = facts.slicer.and_then(|s| s.number("nozzle_temperature"));
    if let Some(t) = temp.filter(|_| oozes) {
        let action = format!(
            "Purge in the air at {t:.0} °C and watch the strand: M83, then G1 E50 F300, twice."
        );
        if !checks.iter().any(|c| merge::same_check(&c.action, &action)) {
            checks.push(Check {
                action,
                if_so: "Popping, steam or a blistered strand: the filament is damp, whatever was done to the spool. Dry it before changing a setting for this.".into(),
                if_not: "A clean strand: it is dry enough, and the heat and the trips are what is left.".into(),
                minutes: 2.0,
            });
        }
    }
    // Quickest first; a check with no time given goes last.
    checks.sort_by(|a, b| {
        let t = |c: &Check| if c.minutes > 0.0 { c.minutes } else { f64::MAX };
        t(a).total_cmp(&t(b))
    });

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
            None => format!("{base}\n\n[{n} samples, none named a top fault.]"),
        },
    };

    Diagnosis {
        summary,
        causes,
        changes,
        rejected,
        cannot_tell_apart: cannot,
        measurements_needed: need,
        ruled_out,
        checks,
        moved_down: (moved > 0).then(|| {
            format!(
                "{moved} of {usable} answers put under-extrusion first. That rests on a melt ceiling nobody has measured, so it was moved below the causes the file does show"
            )
        }),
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

/// The answer whose value stands for the group: the option most of them chose,
/// or the middle number. Of two middle numbers, the surer answer's.
fn chosen(answers: &[Change]) -> Option<&Change> {
    let mut numbers: Vec<&Change> = answers.iter().filter(|c| c.value.is_some()).collect();
    if numbers.is_empty() {
        let same = |c: &Change| {
            answers
                .iter()
                .filter(|o| o.value_text == c.value_text)
                .count()
        };
        // The first of the most common, not the last.
        return answers.iter().rev().max_by_key(|c| same(c));
    }
    numbers.sort_by(|a, b| {
        a.value
            .partial_cmp(&b.value)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let n = numbers.len();
    let (low, high) = (numbers[(n - 1) / 2], numbers[n / 2]);
    Some(if high.confidence > low.confidence {
        high
    } else {
        low
    })
}

/// Put in what the findings call for by themselves.
///
/// The maker's figure stands in for a model's guess at the same setting. A
/// change no answer proposed is added at the end when the finding behind it is
/// not a minor one: three answers that all forget the wall generator do not
/// make 1,222 pieces of gap fill go away.
fn add_suggested(changes: &mut Vec<Change>, facts: Facts<'_>, found: &[Finding]) {
    for f in found.iter().filter(|f| f.weight != "info") {
        for s in &f.suggests {
            let at = changes.iter().position(|c| c.key == s.setting);
            if at.is_some() && !s.makers {
                continue;
            }
            let ask = Suggestion {
                changes: vec![RawChange {
                    setting: s.setting.clone(),
                    value: Some(s.value.clone()),
                    why: Some(s.why.clone()),
                    ..RawChange::default()
                }],
                ..Suggestion::default()
            };
            let Some(mut c) = validate_with(&ask, facts).0.pop() else {
                continue;
            };
            c.origin = if s.makers { "maker" } else { "file" }.into();
            c.support = 0;
            c.confidence = 0.0;
            c.caution = found
                .iter()
                .find(|f| f.rules_out.contains(&c.key))
                .map(|f| f.text.clone());
            match at {
                Some(i) => {
                    c.support = changes[i].support;
                    c.confidence = changes[i].confidence;
                    changes[i] = c;
                    let mut n = 0;
                    changes.retain(|c| {
                        n += usize::from(c.key == s.setting);
                        c.key != s.setting || n == 1
                    });
                }
                None => changes.push(c),
            }
        }
    }
}

/// How sure an answer may be of a fault that rests on an assumed ceiling.
const ON_AN_ASSUMED_LIMIT: f64 = 0.5;

/// One answer with its causes named by what they are and held to what they
/// rest on. The flag says that its first cause was moved down.
///
/// Rules 2 and 7 of the method, applied to the answer: a flow above a number
/// nobody measured is a question about that number. It can stand behind a
/// cause, and it cannot put that cause ahead of one the file does show. A
/// photo of gaps, or a note about them, is evidence of its own, and a cause
/// that rests on one keeps its place.
fn weigh(s: &Suggestion, facts: Facts<'_>) -> (Suggestion, bool) {
    let mut s = s.clone();
    for c in &mut s.causes {
        // Kept as the answer wrote it unless it is the wrong name for a thing
        // there is a right name for.
        if c.metric.contains("over_air") || c.metric.contains("unsupported") {
            c.fault = "unsupported_lines".into();
        }
    }
    // One answer names a fault once, with all it had to say for it.
    let mut causes: Vec<Cause> = Vec::new();
    for c in std::mem::take(&mut s.causes) {
        let name = normalize_fault(&c.fault);
        match causes
            .iter_mut()
            .find(|k| normalize_fault(&k.fault) == name)
        {
            Some(k) => {
                k.confidence = k.confidence.max(c.confidence);
                if let (Some(a), Some(b)) = (&mut k.evidence, &c.evidence) {
                    *a = format!("{} {}", a.trim_end(), b.trim());
                }
            }
            None => causes.push(c),
        }
    }
    s.causes = causes;
    if !facts.ceiling_assumed {
        return (s, false);
    }
    let assumed = |c: &Cause| {
        normalize_fault(&c.fault) == "under_extrusion"
            && !matches!(c.basis.trim(), "photo" | "notes" | "printer")
    };
    for c in s.causes.iter_mut().filter(|c| assumed(c)) {
        c.confidence = c.confidence.min(ON_AN_ASSUMED_LIMIT);
    }
    let first_was = s.causes.first().is_some_and(assumed);
    let better = s
        .causes
        .iter()
        .any(|c| !assumed(c) && c.basis.trim() != "prior" && c.confidence >= ON_AN_ASSUMED_LIMIT);
    if !better {
        return (s, false);
    }
    // Stable: the others keep the order the answer gave them.
    s.causes.sort_by_key(assumed);
    if !first_was {
        return (s, false);
    }
    s.summary = summary_of(&s.causes);
    (s, true)
}

/// A summary from the causes, in the answer's own words.
fn summary_of(causes: &[Cause]) -> String {
    causes
        .iter()
        .take(3)
        .enumerate()
        .map(|(i, c)| {
            let mut name = normalize_fault(&c.fault).replace('_', " ");
            if i == 0 {
                if let Some(first) = name.get_mut(0..1) {
                    first.make_ascii_uppercase();
                }
                name.push_str(" comes first.");
            } else {
                name = format!("Then {name}.");
            }
            match c
                .evidence
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                Some(e) => {
                    let mut said = e.trim_end_matches('.').chars();
                    let first = said.next().map(|c| c.to_uppercase().to_string());
                    format!("{name} {}{}.", first.unwrap_or_default(), said.as_str())
                }
                None => name,
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
        let (study, warnings) = self.examine(ask, &|_| {}).await?;
        Ok((study.evidence, warnings))
    }

    /// [`Engine::gather`], keeping what the answer is later checked against.
    pub async fn examine(&self, ask: &Ask, on: OnStage<'_>) -> Result<(Study, Vec<String>), Error> {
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

        on(Stage::Reading);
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

        on(Stage::Measuring);
        let ceiling = printer.map(|p| self.cfg.ceiling_for(p));
        let mut study = study_with(&program, printer, ceiling, |profile| {
            self.cfg.filament_for(profile)
        });
        let ev = &mut study.evidence;
        ev.image_count = ask.images.len();
        ev.source = ask.source.clone();
        ev.images_delivered = self.cfg.llm.send_images && !ask.images.is_empty();
        ev.notes = ask.notes.clone();

        let mut warnings = Vec::new();
        // Said before anything else: if the file was misread, nothing measured
        // from it holds.
        let check = pl_gcode::Check::of(&study.features, &study.slicer.declared);
        if !check.agrees() {
            warnings.push(format!(
                "{MISREAD}: {}. The measured findings are unverified for this file",
                check.problems().join("; ")
            ));
        }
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
        Ok((study, warnings))
    }

    /// Full run: gather, ask N times, aggregate, validate, report.
    pub async fn diagnose(&self, ask: &Ask) -> Result<Report, Error> {
        self.diagnose_with(ask, &|_| {}).await
    }

    /// [`Engine::diagnose`], reporting each [`Stage`] as it is reached.
    pub async fn diagnose_with(&self, ask: &Ask, on: OnStage<'_>) -> Result<Report, Error> {
        let started = std::time::Instant::now();
        let (study, mut warnings) = self.examine(ask, on).await?;
        let ev = &study.evidence;
        let body = pl_llm::request(
            &self.cfg.llm,
            &instructions(&self.cfg),
            &user_text(ev),
            &ask.images
                .iter()
                .map(|i| (i.media_type.clone(), i.base64.clone()))
                .collect::<Vec<_>>(),
            Some(&schema()),
        );
        let n = self.cfg.llm.samples.max(1);
        let mut samples = Vec::new();
        let mut first_err = None;
        let mut parse_fails = 0;
        // One at a time, on purpose: a single-slot model server queues parallel
        // requests anyway, and the ones at the back of the queue time out.
        for i in 0..n {
            on(Stage::Asking {
                sample: i + 1,
                of: n,
            });
            match self.llm.complete(&body).await {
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
        on(Stage::Checking);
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

        let diagnosis = aggregate_with(&samples, n, study.facts(), &ev.findings);
        // What the file itself leaves unmeasured first, then what would tell
        // the model's causes apart.
        let mut recommended_tests = open_tests(&ev.findings, study.facts());
        recommended_tests.extend(recommend_tests(&diagnosis.causes));
        warnings.extend(diagnosis.moved_down.clone());
        // "Disagreed" means the samples did not all name the same top fault —
        // including the exact 50/50 split, which a `fraction < 0.5` test would
        // have waved through as if it were agreement.
        let mut distinct: Vec<&String> = diagnosis.agreement.per_sample.iter().collect();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() > 1 {
            let named: Vec<String> = diagnosis
                .agreement
                .per_sample
                .iter()
                .map(|f| f.replace('_', " "))
                .collect();
            warnings.push(format!(
                "{DISAGREED}: {}. The changes are everything they suggested, the most \
                 supported first, and the test print is how to settle it",
                named.join(", ")
            ));
        }

        Ok(Report {
            id: new_id(),
            created_at: now_utc(),
            model_seconds: as_secs(started.elapsed()),
            model: self.llm.model().to_string(),
            printer: ask.printer.clone(),
            file: ask.filename.clone(),
            evidence: serde_json::to_value(ev).unwrap_or(Value::Null),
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

    /// Rebuild a report from the line [`Report::record`] wrote, so a run can be
    /// opened again later exactly as it was shown.
    #[must_use]
    pub fn from_record(rec: &Value) -> Option<Self> {
        let text = |key: &str| rec.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Self {
            id: text("id")?,
            created_at: text("at").or_else(|| text("created_at"))?,
            model_seconds: rec
                .get("model_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            model: text("model").unwrap_or_default(),
            printer: text("printer"),
            file: text("file"),
            evidence: rec.get("evidence").cloned().unwrap_or(Value::Null),
            diagnosis: serde_json::from_value(rec.get("diagnosis")?.clone()).ok()?,
            recommended_tests: rec
                .get("recommended_tests")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            warnings: rec
                .get("warnings")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// What the file showed, as the evidence recorded it.
    fn findings(&self) -> Vec<Finding> {
        self.evidence
            .get("findings")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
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

        let found = self.findings();
        if !found.is_empty() {
            out.push_str("## What the file shows (measured)\n");
            for f in &found {
                out.push_str(&format!("- {} {}\n", f.text, f.means));
                if let Some(advice) = &f.advice {
                    out.push_str(&format!("    do: {advice}\n"));
                }
            }
            out.push('\n');
        }

        if !self.diagnosis.causes.is_empty() {
            out.push_str("## Causes\n");
            for (i, c) in self.diagnosis.causes.iter().take(5).enumerate() {
                out.push_str(&format!(
                    "{}. {} (p={:.2}{}){}\n",
                    i + 1,
                    c.fault,
                    c.confidence,
                    if c.basis.is_empty() {
                        String::new()
                    } else {
                        format!(", from {}", basis_words(&c.basis))
                    },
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
                    "\n{}. {key}{unit}  [{path}]\n   {from}-> {to}   ({why})\n",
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
                if c.current.is_some() && c.current_from.as_deref() == Some("model") {
                    out.push_str(
                        "   NOTE: the 'now' value is the model's, not read from the file\n",
                    );
                }
                if let Some(raw) = c.clamped_from {
                    out.push_str(&format!(
                        "   NOTE: clamped from {raw} — outside the sane envelope for this setting\n"
                    ));
                }
                match c.origin.as_str() {
                    "maker" => out.push_str("   from: the filament maker's figure\n"),
                    "file" => {
                        out.push_str("   from: what the file shows; none of the answers named it\n")
                    }
                    _ => {}
                }
                if let Some(mind) = &c.mind {
                    out.push_str(&format!("   MIND: {mind}\n"));
                }
                if let Some(caution) = &c.caution {
                    out.push_str(&format!(
                        "   CAUTION: the file argues against this: {caution}\n"
                    ));
                }
                match (&c.runtime_script, &c.runtime_note) {
                    (Some(script), note) => {
                        out.push_str(&format!("   test now, no re-slice:  {script}\n"));
                        if let Some(note) = note {
                            out.push_str(&format!("      ({note})\n"));
                        }
                    }
                    (None, Some(note)) => out.push_str(&format!("   no runtime test: {note}\n")),
                    (None, None) => {}
                }
                out.push_str(&format!("   scope: {}", c.scope_note));
                if c.support > 0 {
                    out.push_str(&format!(
                        " · supported by {} sample(s) · confidence {:.2}",
                        c.support, c.confidence
                    ));
                }
                out.push('\n');
            }
            out.push('\n');
        }

        if !self.diagnosis.ruled_out.is_empty() {
            out.push_str("## Ruled out\n");
            for r in &self.diagnosis.ruled_out {
                out.push_str(&format!(
                    "- {}{} ({})\n",
                    if r.lever.is_empty() {
                        String::new()
                    } else {
                        format!("{}: ", r.lever)
                    },
                    r.because,
                    if r.measured {
                        "measured from the file"
                    } else {
                        "the model's reading"
                    }
                ));
            }
            out.push('\n');
        }

        if !self.diagnosis.checks.is_empty() {
            out.push_str("## Check before printing\n");
            for c in &self.diagnosis.checks {
                out.push_str(&format!("- {}", c.action));
                if c.minutes > 0.0 {
                    out.push_str(&format!(" ({:.0} min)", c.minutes.max(1.0)));
                }
                out.push('\n');
                if !c.if_so.is_empty() {
                    out.push_str(&format!("    if so: {}\n", c.if_so));
                }
                if !c.if_not.is_empty() {
                    out.push_str(&format!("    if not: {}\n", c.if_not));
                }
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
            out.push_str("## To confirm: print these before trusting a guess\n");
            for t in &self.recommended_tests {
                let minutes = t["minutes"].as_f64().unwrap_or(0.0);
                out.push_str(&format!(
                    "- {} ({}) measures {}{}: {}\n",
                    t["name"].as_str().unwrap_or("test print"),
                    t["id"].as_str().unwrap_or("?"),
                    t["measures"]
                        .as_str()
                        .or_else(|| t["metric"].as_str())
                        .unwrap_or("?"),
                    if minutes > 0.0 {
                        format!(" in {minutes:.0} min")
                    } else {
                        String::new()
                    },
                    t["why"].as_str().unwrap_or("")
                ));
                if let Some(sep) = t["separates"].as_array().filter(|a| !a.is_empty()) {
                    let names: Vec<&str> = sep.iter().filter_map(Value::as_str).collect();
                    out.push_str(&format!("    separates: {}\n", names.join(", ")));
                }
                for (key, says) in [("how", "how"), ("then", "then")] {
                    if let Some(x) = t[key].as_str() {
                        out.push_str(&format!("    {says}: {x}\n"));
                    }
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
                        "key": c.config_key.as_deref().unwrap_or(&c.key),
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

/// Where a cause's evidence came from, in words.
#[must_use]
pub fn basis_words(basis: &str) -> &'static str {
    match basis {
        "file" => "the file's numbers",
        "printer" => "the printer's own state",
        "photo" => "the photo",
        "notes" => "what the operator wrote",
        "prior" => "general experience, not this evidence",
        _ => "an unstated source",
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

/// The photos of a run as files to save beside its record: a plain name each,
/// and no two alike. A phone calls every photo `image.jpg`.
#[must_use]
pub fn photo_files(images: &[Image]) -> Vec<(String, Vec<u8>)> {
    images
        .iter()
        .enumerate()
        .map(|(i, img)| {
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
            (format!("{}-{safe}", i + 1), bytes)
        })
        .collect()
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
            filaments: vec![],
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
                ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
        let why = tests[0]["why"].as_str().unwrap();
        assert!(why.contains("a line width 0.14 mm apart"), "{why}");
        assert!(why.contains("one 3-minute print"), "{why}");
        assert_eq!(tests[0]["name"], "Line width strip");
        assert_eq!(tests[0]["measures"], "line width, mm");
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
    fn a_test_is_described_in_words_a_person_reads() {
        assert_eq!(trim_number(50.0), "50");
        assert_eq!(trim_number(0.14), "0.14");
        assert_eq!(trim_number(0.0004), "0");
        assert_eq!(trim_number(1.25), "1.25");
        assert_eq!(test_name("retraction_tower@1"), "Retraction tower");
        assert_eq!(test_name(""), "");
        assert_eq!(
            metric_words("string_area_mm2"),
            ("string area".into(), "mm²")
        );
        assert_eq!(metric_words("gloss_units"), ("gloss units".into(), ""));
        let tests = recommend_tests(&[
            cause("stringing", 0.6, "string_area_mm2", 40.0),
            cause("wet_filament", 0.4, "string_area_mm2", 90.0),
        ]);
        assert_eq!(tests[0]["name"], "Retraction tower");
        let why = tests[0]["why"].as_str().unwrap();
        assert!(why.contains("a string area 50 mm² apart"), "{why}");
        assert!(!why.contains("50.000"), "{why}");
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
                ..Default::default()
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

    fn change(setting: &str, value: Value) -> RawChange {
        RawChange {
            setting: setting.into(),
            direction: Some("set".into()),
            value: Some(value),
            why: Some("because".into()),
            confidence: Some(0.6),
            ..Default::default()
        }
    }

    fn asking(changes: Vec<RawChange>) -> Suggestion {
        Suggestion {
            summary: "The nozzle oozed on every move.".into(),
            causes: vec![cause("stringing", 0.6, "", 0.0)],
            changes,
            ..Default::default()
        }
    }

    fn named<'a>(changes: &'a [Change], key: &str) -> &'a Change {
        changes
            .iter()
            .find(|c| c.key == key)
            .unwrap_or_else(|| panic!("no change to {key}"))
    }

    #[test]
    fn the_value_in_force_comes_from_the_file_not_from_the_model() {
        let study = study(&crate::fixtures::plate(), None, None);
        let mut hot = change("nozzle_temperature", json!(260));
        hot.current = Some(json!(240)); // a confident guess
        hot.direction = Some("up".into()); // and the wrong way
        let s = asking(vec![
            hot.clone(),
            change("filament_max_volumetric_speed", json!(65)),
            change("sparse_infill_pattern", json!("Gyroid")),
            change("reduce_crossing_wall", json!(true)),
            change("layer_height", json!(0.16)),
        ]);
        let (changes, rejected) = validate_with(&s, study.facts());
        let temp = named(&changes, "nozzle_temperature");
        assert_eq!(temp.current.as_deref(), Some("280"));
        assert_eq!(temp.current_from.as_deref(), Some("file"));
        assert_eq!(
            temp.direction, "down",
            "280 to 260 is down, whatever the model said"
        );
        let infill = named(&changes, "sparse_infill_pattern");
        assert_eq!(infill.value_text.as_deref(), Some("gyroid"));
        assert_eq!(infill.current.as_deref(), Some("lightning"));
        let avoid = named(&changes, "reduce_crossing_wall");
        assert_eq!(avoid.value_text.as_deref(), Some("on"));
        assert_eq!(avoid.current.as_deref(), Some("off"));
        // The file does not state a layer height: no "now", rather than a guess.
        assert_eq!(named(&changes, "layer_height").current, None);
        assert_eq!(named(&changes, "layer_height").current_from, None);
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert_eq!(rejected[0].setting, "filament_max_volumetric_speed");
        assert!(
            rejected[0].reason.contains("already 65 mm³/s"),
            "{}",
            rejected[0].reason
        );

        // With no file to read, the model's claim is kept and marked as its own.
        let (bare, _) = validate(&asking(vec![hot]));
        assert_eq!(bare[0].current.as_deref(), Some("240"));
        assert_eq!(bare[0].current_from.as_deref(), Some("model"));
        assert_eq!(bare[0].direction, "up");
    }

    #[test]
    fn a_runtime_line_is_offered_only_where_it_would_last() {
        let study = study(&crate::fixtures::plate(), None, None);
        let s = asking(vec![
            change("pressure_advance", json!(0.03)),
            change("default_acceleration", json!(6000)),
            change("retraction_length", json!(0.8)),
            change("outer_wall_speed", json!(100)),
        ]);
        let (changes, _) = validate_with(&s, study.facts());
        // Set once, at the start: a typed value outlives it.
        assert_eq!(
            named(&changes, "pressure_advance")
                .runtime_script
                .as_deref(),
            Some("SET_PRESSURE_ADVANCE ADVANCE=0.0300")
        );
        // Set for every object on every layer: a typed value is gone at once.
        let accel = named(&changes, "default_acceleration");
        assert_eq!(accel.runtime_script, None);
        assert!(
            accel
                .runtime_note
                .as_deref()
                .unwrap()
                .contains("sets this itself 24 times"),
            "{:?}",
            accel.runtime_note
        );
        // Retraction is in the moves themselves; SET_RETRACTION reaches nothing.
        let retract = named(&changes, "retraction_length");
        assert_eq!(retract.runtime_script, None);
        assert!(retract
            .runtime_note
            .as_deref()
            .unwrap()
            .contains("SET_RETRACTION changes nothing"));
        // A cap on every move is offered, and called what it is.
        let wall = named(&changes, "outer_wall_speed");
        assert_eq!(
            wall.runtime_script.as_deref(),
            Some("SET_VELOCITY_LIMIT VELOCITY=100.0")
        );
        assert!(wall.runtime_note.as_deref().unwrap().contains("every move"));
        // With no file to check against, every line is offered as before.
        let (bare, _) = validate(&s);
        assert!(bare.iter().all(|c| c.runtime_script.is_some()));
    }

    #[test]
    fn several_samples_meet_at_the_middle_value() {
        let study = study(&crate::fixtures::plate(), None, None);
        let samples: Vec<Suggestion> = [255, 260, 272]
            .iter()
            .map(|t| asking(vec![change("nozzle_temperature", json!(t))]))
            .collect();
        let d = aggregate_with(&samples, 3, study.facts(), &study.evidence.findings);
        assert_eq!(d.changes[0].key, "nozzle_temperature");
        assert_eq!(
            d.changes[0].value,
            Some(260.0),
            "one eager sample does not move it"
        );
        assert_eq!(d.changes[0].support, 3);
        assert_eq!(d.changes[0].current.as_deref(), Some("280"));
        assert_eq!(d.changes[0].runtime_script.as_deref(), Some("M104 S260"));
    }

    #[test]
    fn what_the_file_rules_out_is_said_first_and_shown_on_the_change() {
        let study = study(&crate::fixtures::plate(), None, None);
        let found = &study.evidence.findings;
        assert!(
            found.iter().any(|f| f.id == "retraction_in_full"),
            "{found:?}"
        );
        let mut s = asking(vec![change("retraction_length", json!(1.6))]);
        s.ruled_out = vec![
            RuledOut {
                lever: "Retraction length".into(),
                because: "it was applied on every trip".into(),
                measured: false,
            },
            RuledOut {
                lever: "z_hop".into(),
                because: "the hop was 0.4 mm on those trips".into(),
                measured: false,
            },
            RuledOut {
                lever: "nothing".into(),
                because: "  ".into(),
                measured: false,
            },
        ];
        let d = aggregate_with(&[s], 1, study.facts(), found);
        assert_eq!(d.ruled_out.len(), 2, "{:?}", d.ruled_out);
        assert_eq!(d.ruled_out[0].lever, "retraction_length");
        assert!(d.ruled_out[0].measured, "the file's verdict comes first");
        assert!(d.ruled_out[0].because.contains("1.2 mm"));
        assert_eq!(d.ruled_out[1].lever, "z_hop");
        assert!(!d.ruled_out[1].measured);
        // The change is still shown; the person decides, knowing what the file says.
        assert!(d.changes[0]
            .caution
            .as_deref()
            .unwrap()
            .contains("retracted, by 1.2 mm at the least"));

        let report = Report {
            id: "diag-ruled".into(),
            created_at: now_utc(),
            model_seconds: 1.0,
            model: "m".into(),
            printer: None,
            file: None,
            evidence: serde_json::to_value(&study.evidence).unwrap(),
            recommended_tests: vec![],
            diagnosis: d,
            warnings: vec![],
        };
        let text = report.summary_text();
        assert!(
            text.contains("CAUTION: the file argues against this"),
            "{text}"
        );
        assert!(text.contains("## Ruled out"), "{text}");
        assert!(text.contains("(measured from the file)"), "{text}");
        assert!(text.contains("(the model's reading)"), "{text}");
        assert!(
            text.contains("no runtime test: this file retracts"),
            "{text}"
        );
    }

    #[test]
    fn a_value_is_shown_with_the_reason_given_for_it() {
        // Seen live: 265 and 270 became 268 beside "lowering it to 265".
        let answer = |t: i64, sure: f64, more: &str| {
            let mut c = change("nozzle_temperature", json!(t));
            c.why = Some(format!("lowering it to {t} stops the ooze{more}"));
            c.confidence = Some(sure);
            asking(vec![c])
        };
        for (answers, value) in [
            (
                vec![answer(265, 0.6, ""), answer(270, 0.6, ", at length")],
                265.0,
            ),
            (
                vec![answer(265, 0.6, ", at length"), answer(270, 0.8, "")],
                270.0,
            ),
            (
                vec![
                    answer(255, 0.9, ", at length"),
                    answer(260, 0.1, ""),
                    answer(272, 0.9, ""),
                ],
                260.0,
            ),
        ] {
            let c = &aggregate(&answers, answers.len()).changes[0];
            assert_eq!(c.value, Some(value));
            assert!(
                c.why.contains(&format!("to {value} ")),
                "{value}: {}",
                c.why
            );
        }
    }

    fn assumed() -> Facts<'static> {
        Facts {
            ceiling_assumed: true,
            ..Facts::default()
        }
    }

    fn cause_from(fault: &str, sure: f64, basis: &str, metric: &str) -> Cause {
        Cause {
            fault: fault.into(),
            confidence: sure,
            basis: basis.into(),
            metric: metric.into(),
            evidence: Some(format!("the {metric} number.")),
            ..Cause::default()
        }
    }

    fn blames(causes: Vec<Cause>) -> Suggestion {
        Suggestion {
            summary: "The primary fault is the melt ceiling.".into(),
            causes,
            ..Suggestion::default()
        }
    }

    #[test]
    fn a_fault_on_an_assumed_ceiling_stands_behind_what_the_file_shows() {
        // The three causes a real model gave for the worked case.
        let live = blames(vec![
            cause_from("under_extrusion", 1.0, "file", "flow_max_observed_mm3_s"),
            cause_from("stringing", 0.9, "file", "travel_between_objects_count"),
            cause_from("poor_first_layer", 0.8, "file", "solid_over_air_mm"),
        ]);
        let three = [live.clone(), live.clone(), live.clone()];
        let d = aggregate_with(&three, 3, assumed(), &[]);
        assert_eq!(d.agreement.primary.as_deref(), Some("stringing"));
        let order: Vec<&str> = d.causes.iter().map(|c| c.fault.as_str()).collect();
        assert_eq!(order, ["stringing", "unsupported_lines", "under_extrusion"]);
        assert!(d.causes[2].confidence <= 0.5);
        assert!(d
            .moved_down
            .as_deref()
            .unwrap()
            .starts_with("3 of 3 answers"));
        assert!(!d.summary.contains("primary fault"), "{}", d.summary);
        assert!(
            d.summary.starts_with("Stringing comes first. The travel"),
            "{}",
            d.summary
        );

        // Second is no better a place for it than first.
        let second = blames(vec![
            live.causes[1].clone(),
            live.causes[0].clone(),
            live.causes[2].clone(),
        ]);
        let d = aggregate_with(&[second], 1, assumed(), &[]);
        assert_eq!(d.causes[2].fault, "under_extrusion");
        assert!(d.moved_down.is_none(), "it was not first");

        // Measured, the same answers stand as they were given.
        let d = aggregate(&three, 3);
        assert_eq!(d.agreement.primary.as_deref(), Some("under_extrusion"));
        assert!(d.moved_down.is_none() && d.summary.contains("primary fault"));
        // So do they when a photo shows it, or when there is nothing better.
        for causes in [
            vec![
                cause_from("under_extrusion", 0.9, "photo", "line_width_mm"),
                live.causes[1].clone(),
            ],
            vec![live.causes[0].clone(), cause_from("clog", 0.9, "prior", "")],
            vec![live.causes[0].clone()],
        ] {
            let d = aggregate_with(&[blames(causes)], 1, assumed(), &[]);
            assert_eq!(d.agreement.primary.as_deref(), Some("under_extrusion"));
            assert!(d.moved_down.is_none());
        }
    }

    #[test]
    fn a_fault_named_twice_in_one_answer_is_one_cause() {
        let d = aggregate(
            &[blames(vec![
                cause_from("stringing", 0.7, "photo", "a"),
                cause_from("Stringing", 0.9, "file", "b"),
                cause_from("blobs_and_zits", 0.5, "file", "c"),
            ])],
            1,
        );
        assert_eq!(d.causes.len(), 2);
        assert_eq!(
            d.causes[0].evidence.as_deref(),
            Some("the a number. the b number.")
        );
    }

    #[test]
    fn what_the_file_calls_for_is_there_even_when_no_answer_named_it() {
        let maker = Filament {
            name: "asa-cf".into(),
            nozzle_temp_c: Some(260.0),
            max_speed_mm_s: Some(100.0),
        };
        let study = study_with(&crate::fixtures::plate(), None, None, |p| {
            assert_eq!(p.trim_matches('"'), "Generic ASA-CF");
            Some(&maker)
        });
        let mut pa = change("pressure_advance", json!(0.03));
        pa.setting = "nozzle_temperature".into();
        pa.value = Some(json!(270));
        let mut slow = change("travel_speed", json!(200));
        slow.direction = Some("down".into());
        let mut by_object = change("print_sequence", json!("by object"));
        by_object.order = Some(2);
        let mut s = asking(vec![pa, by_object, slow]);
        s.ruled_out = vec![
            RuledOut {
                lever: "wall_generator".into(),
                because: "x".into(),
                measured: false,
            },
            RuledOut {
                lever: "pressure_advance".into(),
                because: "not the main fault".into(),
                measured: false,
            },
            RuledOut {
                lever: "z_hop".into(),
                because: "62 lifted trips".into(),
                measured: false,
            },
        ];
        let d = aggregate_with(&[s], 1, study.facts(), &study.evidence.findings);
        let t = named(&d.changes, "nozzle_temperature");
        assert_eq!(
            (t.value, t.origin.as_str(), t.support),
            (Some(260.0), "maker", 1)
        );
        assert!(t.why.contains("260"), "{}", t.why);
        let v = named(&d.changes, "filament_max_volumetric_speed");
        assert_eq!(
            (v.value, v.origin.as_str(), v.support),
            (Some(9.5), "maker", 0)
        );
        let p = named(&d.changes, "part_placement");
        assert_eq!(
            (p.value_text.as_deref(), p.origin.as_str()),
            (Some("side by side"), "file")
        );
        assert_eq!(p.scope, "plate");
        let slow = named(&d.changes, "travel_speed");
        assert!(slow.mind.as_deref().unwrap().contains("longer to ooze"));
        assert!(named(&d.changes, "print_sequence")
            .mind
            .as_deref()
            .unwrap()
            .contains("clearance"));
        assert_eq!(
            named(&d.changes, "sparse_infill_pattern")
                .value_text
                .as_deref(),
            Some("gyroid")
        );
        assert_eq!(named(&d.changes, "sparse_infill_density").value, Some(20.0));
        let levers: Vec<&str> = d.ruled_out.iter().map(|r| r.lever.as_str()).collect();
        assert!(
            levers.contains(&"z_hop") && levers.contains(&"retraction_length"),
            "{levers:?}"
        );
        assert!(
            !levers.contains(&"wall_generator")
                || !study
                    .evidence
                    .findings
                    .iter()
                    .any(|f| f.id == "gap_fill_in_pieces")
        );
    }

    #[test]
    fn a_dried_spool_is_not_asked_about_again_and_a_print_is_not_a_check() {
        let c = |a: &str| Check {
            action: a.into(),
            minutes: 2.0,
            ..Check::default()
        };
        let s = Suggestion {
            checks: vec![
                c("Check the filament spool for moisture."),
                c("Purge 50 mm in the air and listen for popping."),
                c("Print a single-wall cube and measure it."),
                c("Check filament dryness by snapping a piece."),
            ],
            ..Suggestion::default()
        };
        let left = |dried: bool| {
            let facts = Facts {
                spool_dried: dried,
                ..Facts::default()
            };
            aggregate_with(std::slice::from_ref(&s), 1, facts, &[])
                .checks
                .len()
        };
        // The two about the spool are one question, asked two ways.
        assert_eq!((left(false), left(true)), (2, 1));
        assert!(says_dried("Strings.\nSpool: dried in the last day."));
        assert!(!says_dried("Spool: not dried recently."));
    }

    #[test]
    fn ooze_always_comes_with_the_purge_that_tells_damp_from_hot() {
        let st = study(&crate::fixtures::plate(), None, None);
        let ooze = blames(vec![cause_from("stringing", 0.9, "photo", "x")]);
        let mut asked = ooze.clone();
        asked.checks = vec![Check {
            action: "Purge 50 mm in the air.".into(),
            ..Check::default()
        }];
        for s in [&ooze, &asked] {
            let d = aggregate_with(std::slice::from_ref(s), 1, st.facts(), &[]);
            assert_eq!(d.checks.len(), 1, "{:?}", d.checks);
        }
        let d = aggregate_with(&[ooze], 1, st.facts(), &[]);
        assert!(d.checks[0].action.contains("at 280 °C"), "{:?}", d.checks);
        let warp = blames(vec![cause_from("warping", 0.9, "photo", "x")]);
        assert!(aggregate_with(&[warp], 1, st.facts(), &[])
            .checks
            .is_empty());
    }

    #[test]
    fn an_unmeasured_number_gets_the_calibration_that_measures_it() {
        let ceiling = Some((8.0, false));
        let st = study(&crate::fixtures::plate(), Some(&printer()), ceiling);
        assert!(st.facts().ceiling_assumed);
        let ids = |st: &Study| -> Vec<String> {
            open_tests(&st.evidence.findings, st.facts())
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert!(ids(&st).contains(&"orca_max_flow_rate".to_string()));
        let verdict = st.evidence.file["flow"]["verdict"].as_str().unwrap();
        assert!(
            verdict.contains("ASSUMED") && !verdict.contains("fault"),
            "{verdict}"
        );
        let st = study(
            &crate::fixtures::plate(),
            Some(&printer()),
            Some((8.0, true)),
        );
        assert!(!ids(&st).contains(&"orca_max_flow_rate".to_string()));
    }

    #[test]
    fn checks_are_read_leniently_merged_and_the_quickest_comes_first() {
        let a: Suggestion = serde_json::from_value(json!({
            "summary": "It may be damp.", "causes": [], "changes": [],
            "checks": [
                {"action": "Dry the spool at 80 C for 4 h and weigh it before and after",
                 "if_so": "it lost water", "if_not": "it was dry", "minutes": 240},
                {"action": "Purge 50 mm in the air at 280 C: M83, then G1 E50 F300",
                 "if_so": "popping or steam means damp", "if_not": "dry enough", "minutes": 2},
                "Look at the face opposite the text"
            ],
            "ruled_out": ["retraction is already full"]
        }))
        .unwrap();
        assert_eq!(a.checks.len(), 3, "a bare sentence is still a check");
        assert_eq!(a.checks[2].action, "Look at the face opposite the text");
        assert_eq!(a.ruled_out[0].because, "retraction is already full");
        let mut b = a.clone();
        b.checks[1].action = "Purge 50 mm in the air at 280 C and watch the strand".into();
        let d = aggregate(&[a, b], 2);
        assert_eq!(
            d.checks.len(),
            3,
            "the same purge, worded twice, is one check: {:?}",
            d.checks
        );
        assert!(
            d.checks[0].action.starts_with("Purge"),
            "two minutes comes before four hours"
        );
        assert_eq!(d.checks[0].minutes, 2.0);
        assert!(
            d.checks[2].action.starts_with("Look"),
            "no time given: last"
        );
        assert_eq!(d.ruled_out.len(), 1);
        assert_eq!(d.ruled_out[0].lever, "");
    }

    #[test]
    fn a_job_from_the_history_route_keeps_its_times_and_durations() {
        // The page sends back the job exactly as the history route returned it.
        let src: PrintSource = serde_json::from_value(json!({
            "job_id": "0001A2", "filename": "cats.gcode", "status": "cancelled", "exists": true,
            "start_time": 1_766_000_000.0, "end_time": 0.0,
            "print_duration": 1630.0, "total_duration": 1900.0,
            "filament_mm": 5867.8, "layer_height": 0.2, "first_layer_height": 0.2,
            "layer_count": 80.0, "object_height": 15.0, "message": null
        }))
        .unwrap();
        assert_eq!(src.print_duration_s, 1630.0);
        assert_eq!(src.total_duration_s, 1900.0);
        assert_eq!(src.started_at, Some(1_766_000_000.0));
        assert_eq!(src.ended_at, None, "zero means still running, not 1970");
        assert_eq!(src.layer_height_mm, 0.2);
        let said = src.describe();
        assert!(said.contains("printed for 27 min"), "{said}");
        assert!(said.contains("0.20 mm layers"), "{said}");
        // And the shape the service itself writes still reads.
        let own: PrintSource = serde_json::from_value(serde_json::to_value(&src).unwrap()).unwrap();
        assert_eq!(own, src);
    }

    #[test]
    fn a_report_reopened_from_its_record_says_the_same_thing() {
        let study = study(&crate::fixtures::plate(), None, None);
        let d = aggregate_with(
            &[asking(vec![change("nozzle_temperature", json!(260))])],
            1,
            study.facts(),
            &study.evidence.findings,
        );
        let report = Report {
            id: "diag-20261221T183012Z-004".into(),
            created_at: now_utc(),
            model_seconds: 12.5,
            model: "qwen-vl".into(),
            printer: Some("voron".into()),
            file: Some("plate.gcode".into()),
            evidence: serde_json::to_value(&study.evidence).unwrap(),
            recommended_tests: recommend_tests(&d.causes),
            diagnosis: d,
            warnings: vec!["one sample".into()],
        };
        let line = report.record(&[]).to_string();
        let again = Report::from_record(&serde_json::from_str(&line).unwrap())
            .expect("a record is a report");
        assert_eq!(again.diagnosis, report.diagnosis);
        assert_eq!(again.summary_text(), report.summary_text());
        let text = again.summary_text();
        assert!(text.contains("## What the file shows (measured)"), "{text}");
        assert!(text.contains("280 -> 260"), "{text}");

        // A record from before these fields existed still opens.
        let old = json!({
            "id": "diag-old", "at": "2026-12-01T00:00:00Z", "model": "m",
            "diagnosis": {
                "summary": "s", "causes": [], "changes": [], "rejected": [],
                "cannot_tell_apart": [], "measurements_needed": [],
                "agreement": {"requested": 1, "usable": 1, "primary": null,
                              "votes": 0, "fraction": 0.0, "per_sample": []}
            }
        });
        assert!(Report::from_record(&old).is_some());
        assert!(Report::from_record(&json!({"id": "x"})).is_none());
    }

    #[test]
    fn the_prompt_states_the_settings_in_force_and_what_the_file_shows() {
        let study = study(&crate::fixtures::plate(), None, None);
        let user = user_text(&study.evidence);
        assert!(user.contains("nozzle_temperature = 280 °C"), "{user}");
        assert!(user.contains("sparse_infill_pattern = lightning"));
        assert!(user.contains("use them as `current`"));
        assert!(user.contains("[HIGH] At z 2.4 mm"), "{user}");
        assert!(user.contains("(RULES OUT: retraction_length)"), "{user}");
        assert!(user.contains("not a setting: Arrange the parts"), "{user}");

        let text = instructions(&config(3));
        assert!(text.contains("METHOD") && text.contains("M12."));
        for field in ["`ruled_out`", "`checks`", "`causes[].basis`"] {
            assert!(text.contains(field), "{field} is not explained");
        }

        // A file with no settings block says so, rather than leave a guess open.
        let bare = digest("G1 X1 F600", Some(&printer()), Some((21.0, true)));
        assert!(bare.sliced_with.is_none());
        assert!(user_text(&bare).contains("the current value of every setting is UNKNOWN"));
    }

    #[test]
    fn the_whole_prompt_fits_a_small_models_context() {
        let study = study(
            &crate::fixtures::plate(),
            Some(&printer()),
            Some((21.0, true)),
        );
        let total = instructions(&config(3)).len() + user_text(&study.evidence).len();
        assert!(
            total < 36_000,
            "{total} bytes of prompt before a single photo: trim something"
        );
    }

    #[test]
    fn the_stage_names_are_what_a_page_can_switch_on() {
        assert_eq!(
            serde_json::to_value(Stage::Asking { sample: 2, of: 3 }).unwrap(),
            json!({"stage": "asking", "sample": 2, "of": 3})
        );
        assert_eq!(
            serde_json::to_value(Stage::Reading).unwrap(),
            json!({"stage": "reading"})
        );
    }

    /// A fleet with nobody in it: a program handed over directly needs none.
    #[derive(Clone)]
    struct NoPrinter;

    impl pl_printers::Moonraker for NoPrinter {
        async fn post_json(
            &self,
            p: &Printer,
            _path: &str,
            _body: &Value,
        ) -> Result<Value, pl_printers::Error> {
            Err(gone(p))
        }

        async fn get_json(&self, p: &Printer, _path: &str) -> Result<Value, pl_printers::Error> {
            Err(gone(p))
        }

        async fn get_bytes(
            &self,
            p: &Printer,
            _path: &str,
            _max: usize,
        ) -> Result<Vec<u8>, pl_printers::Error> {
            Err(gone(p))
        }
    }

    fn gone(p: &Printer) -> pl_printers::Error {
        pl_printers::Error::Offline {
            printer: p.name.clone(),
            url: p.url.clone(),
            reason: "no printer in this test".into(),
        }
    }

    #[tokio::test]
    async fn a_run_reports_its_stages_and_checks_the_answer_against_the_file() {
        let answer = json!({
            "summary": "It ran too hot and too fast. Lower the temperature first.",
            "causes": [{"fault": "stringing", "param": "nozzle_temperature", "confidence": 0.7,
                        "evidence": "280 C is the top of the profile's range", "basis": "file",
                        "metric": "", "prediction": 0}],
            "changes": [
                {"setting": "nozzle_temperature", "direction": "down", "value": 260,
                 "current": 280, "why": "top of the range", "confidence": 0.7, "order": 1},
                {"setting": "retraction_length", "direction": "up", "value": 1.6,
                 "current": 1.2, "why": "strings between the parts", "confidence": 0.3, "order": 2}
            ],
            "ruled_out": [],
            "checks": [{"action": "Purge 50 mm in the air at 280 C", "if_so": "damp",
                        "if_not": "dry", "minutes": 2}],
            "cannot_tell_apart": [], "measurements_needed": []
        })
        .to_string();
        let llm = pl_llm::Scripted::answering(vec![answer]);
        let mut cfg = config(2);
        cfg.printers.clear();
        let engine = Engine {
            cfg,
            moonraker: NoPrinter,
            llm: &llm,
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let report = engine
            .diagnose_with(
                &Ask {
                    program: Some(crate::fixtures::plate()),
                    ..Default::default()
                },
                &|stage| seen.lock().unwrap().push(stage),
            )
            .await
            .expect("a pasted program needs no printer");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                Stage::Reading,
                Stage::Measuring,
                Stage::Asking { sample: 1, of: 2 },
                Stage::Asking { sample: 2, of: 2 },
                Stage::Checking,
            ]
        );

        let d = &report.diagnosis;
        assert_eq!(d.changes[0].key, "nozzle_temperature");
        assert_eq!(d.changes[0].current_from.as_deref(), Some("file"));
        assert_eq!(d.changes[0].support, 2);
        assert!(
            d.changes[1].caution.is_some(),
            "the file argues against more retraction, and the change says so"
        );
        assert!(d.ruled_out[0].measured);
        assert_eq!(d.checks.len(), 1, "the same check from both samples");
        assert_eq!(d.causes[0].basis, "file");
        assert!(report.evidence["findings"].as_array().unwrap().len() >= 4);
        assert_eq!(report.evidence["sliced_with"]["filament_type"], "ASA");

        // The model was shown the findings and the settings, never the program.
        let sent = llm.requests();
        assert_eq!(sent.len(), 2);
        let user = sent[0]["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(user.contains("limits nothing"), "{user}");
        assert!(user.contains("nozzle_temperature = 280 °C"));
        assert!(!user.contains("EXCLUDE_OBJECT_START"));
    }

    fn asks(changes: Vec<RawChange>) -> Suggestion {
        Suggestion {
            changes,
            ..suggestion("stringing")
        }
    }

    fn raw(setting: &str, direction: &str, value: f64) -> RawChange {
        RawChange {
            setting: setting.into(),
            direction: Some(direction.into()),
            value: Some(json!(value)),
            current: None,
            why: Some("because".into()),
            confidence: Some(0.6),
            order: None,
        }
    }

    #[test]
    fn one_answer_backs_a_change_once_and_set_goes_with_a_direction() {
        // One answer naming the same setting twice is one vote, not two.
        let twice = asks(vec![
            raw("outer_wall_speed", "down", 100.0),
            raw("outer_wall_speed", "down", 80.0),
        ]);
        let d = aggregate(&[twice], 1);
        assert_eq!(d.changes.len(), 1, "{:?}", d.changes);
        assert_eq!(d.changes[0].support, 1);
        // "Raise it to 250" and "set it to 250" are the same change.
        let up = asks(vec![raw("nozzle_temperature", "up", 250.0)]);
        let set = asks(vec![raw("nozzle_temperature", "set", 250.0)]);
        let d = aggregate(&[up, set], 2);
        assert_eq!(d.changes.len(), 1, "{:?}", d.changes);
        assert_eq!(d.changes[0].support, 2);
        assert_eq!(d.changes[0].direction, "up");
        // Up and down are two answers that disagree, and stay two.
        let up = asks(vec![raw("nozzle_temperature", "up", 260.0)]);
        let down = asks(vec![raw("nozzle_temperature", "down", 230.0)]);
        assert_eq!(aggregate(&[up.clone(), down.clone()], 2).changes.len(), 2);
        // A "set" beside both sides with neither, whichever answer came first.
        let set = asks(vec![raw("nozzle_temperature", "set", 250.0)]);
        let shape = |answers: &[Suggestion]| -> Vec<(String, usize, Option<f64>)> {
            aggregate(answers, 3)
                .changes
                .iter()
                .map(|c| (c.direction.clone(), c.support, c.value))
                .collect()
        };
        let one_order = shape(&[up.clone(), down.clone(), set.clone()]);
        assert_eq!(
            one_order,
            vec![
                ("down".to_string(), 1, Some(230.0)),
                ("set".to_string(), 1, Some(250.0)),
                ("up".to_string(), 1, Some(260.0)),
            ]
        );
        assert_eq!(shape(&[down.clone(), up.clone(), set.clone()]), one_order);
        assert_eq!(shape(&[set.clone(), up.clone(), down]), one_order);
        // And a "set" that came first still joins the one direction there is.
        let joined = shape(&[set, up]);
        // The value is one that was asked for, not the 255 between them.
        assert_eq!(joined, vec![("up".to_string(), 2, Some(250.0))]);
    }

    #[test]
    fn held_to_the_range_only_when_the_value_shown_was() {
        // 400 is held to 320; the middle of 320, 260 and 255 is 260, which
        // nobody asked to be held anywhere.
        let samples: Vec<Suggestion> = [400.0, 260.0, 255.0]
            .iter()
            .map(|v| asks(vec![raw("nozzle_temperature", "down", *v)]))
            .collect();
        let d = aggregate(&samples, 3);
        assert_eq!(d.changes[0].value, Some(260.0));
        assert_eq!(d.changes[0].clamped_from, None);
        let held: Vec<Suggestion> = [400.0, 380.0, 255.0]
            .iter()
            .map(|v| asks(vec![raw("nozzle_temperature", "down", *v)]))
            .collect();
        let d = aggregate(&held, 3);
        assert_eq!(d.changes[0].value, Some(320.0));
        assert!(d.changes[0].clamped_from.is_some());
    }

    #[test]
    fn a_value_held_to_the_range_never_turns_the_change_around() {
        // The file is already above the range; the model asks for more still.
        let program = "M83\n;LAYER_CHANGE\n;Z:0.2\nG1 X10 E1 F600\n; CONFIG_BLOCK_START\n; travel_speed = 700\n; CONFIG_BLOCK_END\n";
        let st = study(program, None, None);
        let (changes, rejected) =
            validate_with(&asks(vec![raw("travel_speed", "up", 800.0)]), st.facts());
        assert!(changes.is_empty(), "shown as 700 -> 600, down: {changes:?}");
        assert!(rejected[0].reason.contains("outside the"), "{rejected:?}");
        // Inside the range, the same file takes a change down as it is.
        let (changes, _) =
            validate_with(&asks(vec![raw("travel_speed", "down", 500.0)]), st.facts());
        assert_eq!(changes[0].direction, "down");
    }

    #[test]
    fn m204_counts_as_setting_acceleration_and_the_heater_off_does_not_count() {
        // Acceleration set per feature with M204: a typed SET_VELOCITY_LIMIT
        // is gone at the next feature.
        let mut accel = String::from("M83\n;LAYER_CHANGE\n;Z:0.2\n");
        for i in 0..6 {
            accel.push_str(&format!(
                "M204 S{}\nG1 X{} E1 F600\n",
                3000 + i * 500,
                10 * (i + 1)
            ));
        }
        let st = study(&accel, None, None);
        let (changes, _) = validate_with(
            &asks(vec![raw("default_acceleration", "down", 2000.0)]),
            st.facts(),
        );
        assert_eq!(changes[0].runtime_script, None);
        assert!(
            changes[0]
                .runtime_note
                .as_deref()
                .unwrap_or_default()
                .contains("M204"),
            "{changes:?}"
        );
        // A preheat, the first layer, the rest, and the heater off at the end:
        // a typed temperature lasts through that.
        let temps = "M104 S150\nM104 S280\nM83\n;LAYER_CHANGE\n;Z:0.2\nG1 X10 E1 F600\nM104 S275\nG1 X20 E1 F600\nM104 S0\n";
        let st = study(temps, None, None);
        let (changes, _) = validate_with(
            &asks(vec![raw("nozzle_temperature", "down", 265.0)]),
            st.facts(),
        );
        assert_eq!(
            changes[0].runtime_script.as_deref(),
            Some("M104 S265"),
            "{changes:?}"
        );
    }

    #[test]
    fn a_summary_that_named_no_fault_keeps_the_answer_before_its_note() {
        let mut a = suggestion("stringing");
        a.causes.clear();
        a.summary = "Strings between the parts. Nothing named a fault.".into();
        let mut b = a.clone();
        b.summary = "Another reading.".into();
        let d = aggregate(&[a, b], 2);
        assert!(
            d.summary.starts_with("Strings between the parts."),
            "{}",
            d.summary
        );
        assert!(
            d.summary.ends_with("[2 samples, none named a top fault.]"),
            "{}",
            d.summary
        );
    }

    #[test]
    fn with_a_curve_the_evidence_holds_the_peak_against_the_ceiling_where_it_is_asked() {
        // Three slow lines at 200 °C, then one at 280 °C asking 20 mm³/s. The
        // curve gives 10 at 200 and 24 at 280, so nothing is over; held
        // against the usual 10, the peak would look like a fault.
        let prog = "M104 S200\nG90\nG92 E0\nG1 X10 E0.5 F600\nG1 X20 E1.0 F600\nG1 X30 E1.5 F600\nM104 S280\nG1 X40 E4.0 F2000\n";
        let p = Printer {
            max_volumetric_speed_mm3_s: None,
            // Written out of order on purpose: it is read by temperature.
            flow_ceiling_curve: vec![[280.0, 24.0], [200.0, 10.0]],
            ..printer()
        };
        let ceiling = config(1).ceiling_for(&p);
        assert_eq!(ceiling, (10.0, true), "a curve alone is a measurement");
        let ev = digest(prog, Some(&p), Some(ceiling));
        let flow = &ev.file["flow"];
        assert_eq!(flow["violating_moves"], 0, "{flow}");
        assert_eq!(flow["ceiling_mm3_s"], 10.0, "{flow}");
        assert_eq!(flow["ceiling_varies"], true, "{flow}");
        assert_eq!(flow["max_ceiling_mm3_s"], 24.0, "{flow}");
        let peak = flow["max_observed_mm3_s"].as_f64().unwrap();
        assert!(peak > 19.0 && peak < 21.0, "{flow}");
        assert!(
            !ev.findings.iter().any(|f| f.id == "flow_over_ceiling"),
            "{:?}",
            ev.findings
        );
        // One ceiling in the evidence, and the model is told that it moves.
        let printer = ev.printer.as_ref().unwrap();
        assert_eq!(printer.ceiling_mm3_s, 10.0);
        assert!(printer.ceiling_measured);
        let said = user_text(&ev);
        assert!(said.contains("moves with the nozzle temperature"), "{said}");
        assert!(instructions(&config(1)).contains("`flow.max_ceiling_mm3_s`"));
    }
}
