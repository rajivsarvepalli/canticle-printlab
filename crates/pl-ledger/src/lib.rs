//! Append-only experiment records, and the guard that keeps them comparable.
//!
//! Two jobs, both unglamorous and both load-bearing:
//!
//! 1. **Persist predictions before results.** A hypothesis without a
//!    pre-registered prediction and threshold is a story told after the fact. The
//!    type here cannot express an experiment whose prediction is missing.
//! 2. **Refuse two-variable experiments.** If a test print changed PA *and*
//!    re-sliced with a new speed, its result is uninterpretable, and the
//!    interpretation will still be believed. [`Ledger::append`] checks the context
//!    hashes against the baseline and errors out.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Why an experiment was rejected before it was allowed to print.
#[derive(Debug, Error)]
pub enum LedgerError {
    /// The candidate changed more than the declared parameter.
    #[error("confounded experiment: {0:?} also differ from baseline; one variable at a time")]
    Confounded(Vec<String>),
    /// The baseline experiment does not exist.
    #[error("unknown baseline {0}")]
    UnknownBaseline(String),
    /// IO or JSON failure.
    #[error("ledger io: {0}")]
    Io(String),
}

/// Everything about a print that must be *identical* between two comparable
/// experiments. Content hashes, not values: they catch the config edit nobody
/// remembers making.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Context {
    /// Hash of `printer.cfg` as sent.
    pub printer_cfg_sha256: String,
    /// Hash of the slicer profile.
    pub slicer_profile_sha256: String,
    /// Hash of the 3MF/STL.
    pub model_sha256: String,
    /// Filament identity, the biggest confounder after temperature.
    pub filament: Filament,
    /// Ambient at print time, if sensed.
    pub ambient: Option<Ambient>,
}

/// The spool, not the "PLA" label.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Filament {
    /// Material.
    pub material: String,
    /// Brand and product line.
    pub brand: String,
    /// Colour, since colour changes break naive CV thresholds.
    pub color: String,
    /// Spool id, so "that spool is damp" becomes a query instead of a hunch.
    pub spool_id: String,
    /// Hours since it came out of the dryer, or since first opening. Logged as
    /// a string so the distinction between "never dried" and "dried 3 h ago"
    /// survives — a real cause of faults that will not reproduce.
    pub dried: String,
}

/// Chamber conditions.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Ambient {
    /// Chamber temperature, °C.
    pub chamber_c: f64,
    /// Relative humidity, percent.
    pub humidity_pct: f64,
}

/// The pre-registered expectation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prediction {
    /// Metric the test will produce, matching the detector's id.
    pub metric: String,
    /// Value predicted if the hypothesis is right.
    pub value: f64,
    /// One sigma.
    pub uncertainty: f64,
    /// Improvement over the baseline required to accept the change, same units.
    pub threshold: f64,
    /// Which fault this rules in, and which it rules out. Written before printing.
    pub fault: String,
}

/// One change, applied to one parameter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    /// Parameter name as it appears in `printer.cfg` or the slicer.
    pub param: String,
    /// Previous value, serialized so units are visible.
    pub from: String,
    /// New value.
    pub to: String,
    /// Whether it was applied at runtime (`SET_*`) or required a re-slice.
    pub runtime: bool,
}

/// A completed or planned experiment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Experiment {
    /// `exp-YYYY-MM-DD-NNN`.
    pub id: String,
    /// Session this belongs to.
    pub session: String,
    /// The experiment this is compared against. `None` only for the first of a
    /// session, and a `None` baseline means "nothing here is a finding yet".
    pub baseline: Option<String>,
    /// The declared single variable.
    pub change: Change,
    /// Everything that must not have drifted.
    pub context: Context,
    /// What we expect to see, before printing.
    pub prediction: Prediction,
    /// Artifact id and the exact file printed.
    pub artifact: ArtifactRef,
    /// Measurements, filled in after.
    #[serde(default)]
    pub measurements: Vec<Measurement>,
    /// Filled in after: was the change accepted?
    pub decision: Option<Decision>,
    /// The baseline's value for the predicted metric, filled in by
    /// [`Ledger::resolve_baseline`]. Not serialized: it is always derived, and
    /// storing it would let a stale baseline outlive the experiment it came from.
    #[serde(skip, default)]
    pub baseline_value: Option<f64>,
}

/// What was printed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRef {
    /// Pattern id, e.g. `line_width_strip@1`.
    pub name: String,
    /// Hash of the generated G-code: proof the file was identical across a
    /// runtime-parameter sweep.
    pub gcode_sha256: String,
    /// Wall-clock minutes.
    pub minutes: f64,
}

/// A measurement attached to an experiment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Measurement {
    /// Metric id.
    pub metric: String,
    /// Value.
    pub value: f64,
    /// One sigma.
    pub uncertainty: f64,
    /// Detector id and version.
    pub detector: String,
    /// Z of the measurement, mm, if localized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub z_mm: Option<f64>,
}

impl Measurement {
    /// A finite value with a finite uncertainty. An uncalibrated camera reports
    /// `uncertainty = inf`, and such a number must never accept a change.
    #[must_use]
    pub fn usable(&self) -> bool {
        self.value.is_finite() && self.uncertainty.is_finite()
    }
}

/// The outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    /// Keep the change?
    pub accepted: bool,
    /// Improvement actually observed.
    pub delta: f64,
    /// Why, in one line. Negative results are kept, not deleted: they are what
    /// stop the loop re-testing the same dead end next month.
    pub reason: String,
}

impl Experiment {
    /// Compare two contexts field by field, reporting what differs, ignoring the
    /// declared change. Empty means the experiment is clean.
    #[must_use]
    pub fn confounders(baseline: &Context, candidate: &Context) -> Vec<String> {
        let mut out = Vec::new();
        let Context {
            printer_cfg_sha256,
            slicer_profile_sha256,
            model_sha256,
            filament,
            ambient,
        } = candidate;
        if printer_cfg_sha256 != &baseline.printer_cfg_sha256 {
            out.push("printer_cfg_sha256".into());
        }
        if slicer_profile_sha256 != &baseline.slicer_profile_sha256 {
            out.push("slicer_profile_sha256".into());
        }
        if model_sha256 != &baseline.model_sha256 {
            out.push("model_sha256".into());
        }
        if filament != &baseline.filament {
            out.push("filament".into());
        }
        if ambient != &baseline.ambient {
            out.push("ambient".into());
        }
        out
    }

    /// Did the observed result match the prediction well enough to accept?
    ///
    /// Requires [`Ledger::resolve_baseline`] (or a hand-set [`Self::baseline_value]`)
    /// and a measurement for the predicted metric; returns `None` otherwise,
    /// because "we cannot tell yet" is a different answer from "no".
    #[must_use]
    pub fn evaluate(&self, lower_is_better: bool) -> Option<Decision> {
        let got = self
            .measurements
            .iter()
            .find(|m| m.metric == self.prediction.metric)?;
        let baseline = self.baseline_value?;
        let delta = if lower_is_better {
            baseline - got.value
        } else {
            got.value - baseline
        };
        let noise = 2.0
            * (got.uncertainty * got.uncertainty
                + self.prediction.uncertainty * self.prediction.uncertainty)
                .sqrt();
        let accepted = got.usable() && delta > self.prediction.threshold.max(noise);
        Some(Decision {
            accepted,
            delta,
            reason: format!(
                "predicted {:.3}, got {:.3}, threshold {:.3}, noise floor {:.3}",
                self.prediction.value, got.value, self.prediction.threshold, noise
            ),
        })
    }
}

/// A JSONL ledger. One file per repo, appended forever.
#[derive(Debug, Default)]
pub struct Ledger {
    experiments: Vec<Experiment>,
}

impl Ledger {
    /// Load a JSONL ledger, skipping blank lines.
    pub fn load(path: &std::path::Path) -> Result<Self, LedgerError> {
        let text = std::fs::read_to_string(path).map_err(|e| LedgerError::Io(e.to_string()))?;
        let mut experiments = Vec::new();
        for (n, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(e) = serde_json::from_str::<Experiment>(line) else {
                return Err(LedgerError::Io(format!("line {}: parse failure", n + 1)));
            };
            experiments.push(e);
        }
        Ok(Self { experiments })
    }

    /// Everything recorded, oldest first.
    #[must_use]
    pub fn all(&self) -> &[Experiment] {
        &self.experiments
    }

    /// Find one by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Experiment> {
        self.experiments.iter().find(|e| e.id == id)
    }

    /// Fill in each experiment's baseline value for its predicted metric.
    pub fn resolve_baseline(&mut self) {
        for i in 0..self.experiments.len() {
            let (baseline, metric) = {
                let e = &self.experiments[i];
                (e.baseline.clone(), e.prediction.metric.clone())
            };
            let Some(bid) = baseline else { continue };
            let value = self
                .experiments
                .iter()
                .find(|e| Some(&e.id) == Some(&bid))
                .and_then(|e| e.measurements.iter().find(|m| m.metric == metric))
                .map(|m| m.value);
            if let Some(v) = value {
                self.experiments[i].baseline_value = Some(v);
            }
        }
    }

    /// Validate and append in memory. Errors rather than writing a confounded
    /// experiment; see [`Experiment::confounders`].
    pub fn append(&mut self, e: Experiment) -> Result<(), LedgerError> {
        if let Some(bid) = &e.baseline {
            let baseline = self
                .get(bid)
                .ok_or_else(|| LedgerError::UnknownBaseline(bid.clone()))?;
            let mut conf = Experiment::confounders(&baseline.context, &e.context);
            // The declared parameter is allowed to differ, so a slicer-profile
            // hash change is only a confounder when the change was not in the
            // profile.
            if e.change.param_is_in_slicer() {
                conf.retain(|c| c != "slicer_profile_sha256");
            }
            if !conf.is_empty() {
                return Err(LedgerError::Confounded(conf));
            }
        }
        self.experiments.push(e);
        Ok(())
    }

    /// Append one line. Existing content is never rewritten, so a crash cannot
    /// destroy history.
    pub fn flush_line(&self, e: &Experiment, path: &std::path::Path) -> Result<(), LedgerError> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|err| LedgerError::Io(err.to_string()))?;
        let line = serde_json::to_string(e).map_err(|err| LedgerError::Io(err.to_string()))?;
        writeln!(f, "{line}").map_err(|err| LedgerError::Io(err.to_string()))
    }

    /// Dose-response points for a parameter: `(value, measurement)`, oldest first.
    ///
    /// With three or more of these, `pl-loop` inverts the fit instead of nudging.
    #[must_use]
    pub fn dose_response(&self, param: &str, metric: &str) -> Vec<(f64, f64)> {
        self.experiments
            .iter()
            .filter(|e| e.change.param == param)
            .filter_map(|e| {
                let x = e.change.to.parse::<f64>().ok()?;
                let m = e.measurements.iter().find(|m| m.metric == metric)?;
                Some((x, m.value))
            })
            .collect()
    }
}

/// Convenience: is a parameter one the slicer owns?
pub trait ChangeExt {
    /// True when applying this change required a new G-code file.
    fn param_is_in_slicer(&self) -> bool;
}

impl ChangeExt for Change {
    fn param_is_in_slicer(&self) -> bool {
        !self.runtime
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(cfg: &str) -> Context {
        Context {
            printer_cfg_sha256: cfg.into(),
            slicer_profile_sha256: "s".into(),
            model_sha256: "m".into(),
            filament: Filament {
                material: "PETG".into(),
                brand: "b".into(),
                color: "grey".into(),
                spool_id: "1".into(),
                dried: "42h".into(),
            },
            ambient: None,
        }
    }

    fn exp(id: &str, cfg: &str, param: &str, to: &str, runtime: bool) -> Experiment {
        Experiment {
            id: id.into(),
            session: "s1".into(),
            baseline: None,
            change: Change {
                param: param.into(),
                from: "0.4".into(),
                to: to.into(),
                runtime,
            },
            context: ctx(cfg),
            prediction: Prediction {
                metric: "corner_radius_mm".into(),
                value: 0.4,
                uncertainty: 0.02,
                threshold: 0.05,
                fault: "corner_overshoot".into(),
            },
            artifact: ArtifactRef {
                name: "corner_grid@1".into(),
                gcode_sha256: "g".into(),
                minutes: 8.0,
            },
            measurements: Vec::new(),
            decision: None,
            baseline_value: None,
        }
    }

    #[test]
    fn identical_contexts_are_clean() {
        assert!(Experiment::confounders(&ctx("a"), &ctx("a")).is_empty());
    }

    #[test]
    fn a_quiet_config_edit_is_caught() {
        let c = Experiment::confounders(&ctx("a"), &ctx("b"));
        assert_eq!(c, vec!["printer_cfg_sha256"]);
    }

    #[test]
    fn a_different_spool_is_a_confounder() {
        let mut b = ctx("a");
        b.filament.spool_id = "2".into();
        assert_eq!(
            Experiment::confounders(&ctx("a"), &b),
            vec!["filament"],
            "the most common cause of a result that will not reproduce"
        );
    }

    #[test]
    fn the_ledger_refuses_a_two_variable_experiment() {
        let mut l = Ledger::default();
        l.append(exp("exp-1", "a", "pressure_advance", "0.4", true))
            .unwrap();
        let mut bad = exp("exp-2", "b", "pressure_advance", "0.5", true);
        bad.baseline = Some("exp-1".into());
        assert!(matches!(l.append(bad), Err(LedgerError::Confounded(_))));
        assert_eq!(
            l.all().len(),
            1,
            "rejected experiments must not be recorded"
        );
    }

    #[test]
    fn a_declared_reslice_may_change_the_profile_hash() {
        let mut l = Ledger::default();
        let mut base = exp("exp-1", "a", "flow", "0.94", false);
        base.context.slicer_profile_sha256 = "s1".into();
        l.append(base).unwrap();
        let mut next = exp("exp-2", "a", "flow", "0.88", false);
        next.context.slicer_profile_sha256 = "s2".into();
        next.baseline = Some("exp-1".into());
        assert!(l.append(next).is_ok());
    }

    #[test]
    fn unknown_baselines_are_an_error() {
        let mut l = Ledger::default();
        let mut e = exp("exp-9", "a", "flow", "1", true);
        e.baseline = Some("nope".into());
        assert!(matches!(l.append(e), Err(LedgerError::UnknownBaseline(_))));
    }

    #[test]
    fn accept_requires_clearing_threshold_and_noise() {
        let mut l = Ledger::default();
        l.append(exp("exp-1", "a", "corner_radius_mm", "0.4", true))
            .unwrap();
        let base = l.get("exp-1").unwrap();
        assert!(base.evaluate(true).is_none(), "no measurement yet");

        let mut e = exp("exp-2", "a", "pressure_advance", "0.5", true);
        e.baseline = Some("exp-1".into());
        e.measurements = vec![Measurement {
            metric: "corner_radius_mm".into(),
            value: 0.30,
            uncertainty: 0.01,
            detector: "corner@1".into(),
            z_mm: Some(1.0),
        }];
        e.baseline_value = Some(0.45);
        let d = e.evaluate(true).expect("resolvable");
        assert!(d.accepted, "{}", d.reason);
        assert!((d.delta - 0.15).abs() < 1e-9);
    }

    #[test]
    fn dose_response_collects_swept_points() {
        let mut l = Ledger::default();
        for (i, v) in ["0.2", "0.4", "0.6"].iter().enumerate() {
            let mut e = exp(&format!("e{i}"), "a", "pressure_advance", v, true);
            e.measurements = vec![Measurement {
                metric: "corner_radius_mm".into(),
                value: 0.1 + i as f64 * 0.2,
                uncertainty: 0.01,
                detector: "corner@1".into(),
                z_mm: None,
            }];
            l.append(e).unwrap();
        }
        let points = l.dose_response("pressure_advance", "corner_radius_mm");
        assert_eq!(points.len(), 3);
        assert!((points[2].0 - 0.6).abs() < 1e-9);
        assert!((points[2].1 - 0.5).abs() < 1e-9);
    }

    #[test]
    fn round_trips_through_jsonl() {
        let dir = std::env::temp_dir().join(format!("printlab-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ledger.jsonl");
        let mut l = Ledger::default();
        let e = exp("exp-1", "a", "flow", "0.94", true);
        l.append(e.clone()).unwrap();
        l.flush_line(&e, &path).unwrap();
        let loaded = Ledger::load(&path).unwrap();
        assert_eq!(loaded.all().len(), 1);
        assert_eq!(loaded.get("exp-1").unwrap().change.to, "0.94");
        std::fs::remove_dir_all(&dir).ok();
    }
}
