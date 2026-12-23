//! The causal graph, and the ranking that makes the loop smart.
//!
//! A language model is good at "under-extrusion can be caused by flow, temperature,
//! a partial clog, or a slipping idler" and useless at "which one, how much".
//! This crate holds the former explicitly — as data, reviewable and extendable —
//! and computes the latter from predictions.
//!
//! The core idea, and the one place to spend your design attention:
//!
//! > Rank candidate **tests** by how much the competing hypotheses *disagree*
//! > about their outcome — not by how likely each hypothesis is.
//!
//! Ranking by probability alone makes you print the artifact for the most likely
//! cause, get a result that is consistent with three other causes, and learn
//! almost nothing. Ranking by expected disagreement makes one three-minute
//! line-width strip rule out half the field.

use serde::{Deserialize, Serialize};

/// A fault family, as it appears in [`crate::graph`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Fault(pub String);

impl Fault {
    /// Wrap an id.
    #[must_use]
    pub fn new(id: &str) -> Self {
        Self(id.to_string())
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A measurable quantity, named in the same string form detectors use, so a
/// hypothesis's prediction can be compared against a real measurement.
pub type Metric = String;

/// One candidate explanation, with the numbers it predicts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hypothesis {
    /// What this hypothesis claims is wrong.
    pub fault: Fault,
    /// The parameter a fix would touch, e.g. `pressure_advance`.
    pub param: String,
    /// Probability, as usual not calibrated and treated as an ordinal prior.
    pub p: f64,
    /// `metric -> predicted value if this hypothesis is true`. A hypothesis with
    /// an empty map is a guess, not a hypothesis, and [`rank_tests`] ignores it.
    pub predictions: Vec<(Metric, f64)>,
}

impl Hypothesis {
    /// Predicted value for a metric, if this hypothesis says anything about it.
    #[must_use]
    pub fn predicts(&self, metric: &str) -> Option<f64> {
        self.predictions
            .iter()
            .find(|(m, _)| m == metric)
            .map(|(_, v)| *v)
    }
}

/// A test that produces a measurement of one metric.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Test {
    /// Ledger id, e.g. `line_width_strip@1`.
    pub id: String,
    /// The single metric it measures. One metric per test: grading a pressure-advance
    /// experiment on stringing is how loops thrash.
    pub metric: Metric,
    /// Wall-clock cost, minutes. Cheap tests should win ties.
    pub minutes: f64,
    /// Whether the setting can be swept inside one print (see
    /// [`pl_moonraker::Tunable::sweepable_in_one_print`]).
    pub runtime_only: bool,
}

/// A test plus its score.
#[derive(Debug, Clone, Serialize)]
pub struct Ranked {
    /// The test.
    pub test: Test,
    /// Expected measurement disagreement across the hypothesis set, in metric
    /// units. Zero means this test cannot distinguish anything.
    pub separation: f64,
    /// Fraction of hypotheses that predict this metric at all. Below 1.0, the
    /// score is discounted: a test some hypotheses are silent about is weak
    /// evidence, not no evidence.
    pub coverage: f64,
    /// `separation * coverage / minutes`, the actual ranking key.
    pub score: f64,
}

/// Weighted mean pairwise disagreement about `metric`, in metric units.
///
/// `Σ_{i<j} p_i·p_j·|v_i − v_j| / Σ_{i<j} p_i·p_j` over the hypotheses that make a
/// prediction. This is a Gini-style spread rather than a mutual information: a
/// deliberate choice, because the probabilities arriving here come from a model
/// and are ordinal at best, and a mutual-information ranking would launder that
/// vagueness into false precision. What matters is "the hypotheses disagree by
/// 0.06 mm on this metric and by 0.001 mm on that one".
#[must_use]
pub fn separation(metric: &str, hypotheses: &[Hypothesis]) -> (f64, f64) {
    let vs: Vec<(f64, f64)> = hypotheses
        .iter()
        .filter_map(|h| h.predicts(metric).map(|v| (h.p, v)))
        .collect();
    let coverage = if hypotheses.is_empty() {
        0.0
    } else {
        vs.len() as f64 / hypotheses.len() as f64
    };
    let mut num = 0.0;
    let mut den = 0.0;
    for i in 0..vs.len() {
        for j in (i + 1)..vs.len() {
            let w = vs[i].0 * vs[j].0;
            num += w * (vs[i].1 - vs[j].1).abs();
            den += w;
        }
    }
    (if den > 0.0 { num / den } else { 0.0 }, coverage)
}

/// Rank candidate tests by `separation * coverage / minutes`.
#[must_use]
pub fn rank_tests(tests: &[Test], hypotheses: &[Hypothesis]) -> Vec<Ranked> {
    let mut out: Vec<Ranked> = tests
        .iter()
        .map(|t| {
            let (sep, cov) = separation(&t.metric, hypotheses);
            let score = if t.minutes > 0.0 {
                sep * cov / t.minutes
            } else {
                0.0
            };
            Ranked {
                test: t.clone(),
                separation: sep,
                coverage: cov,
                score,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.test.minutes.total_cmp(&b.test.minutes))
    });
    out
}

/// A `hypothesis -> test` decision as the reasoner must emit it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    /// The test to run next, by id.
    pub test: String,
    /// Which two hypotheses this is intended to separate. Recording the *reason*
    /// is what makes a bad ranking auditable afterwards.
    pub separates: Vec<Fault>,
    /// Why, in one sentence, for the human reading the ledger.
    pub rationale: String,
}

/// What a fault is, for the names that have been used for something else.
#[must_use]
pub fn meaning(fault: &str) -> Option<&'static str> {
    Some(match fault {
        "under_extrusion" => "lines thinner than asked for: gaps between lines, a short weight",
        "stringing" => "hair-thin threads left by ooze on trips",
        "unsupported_lines" => {
            "lines laid over nothing, on any layer: strands as thick as a printed line, sagging or dragged loose, a rough top"
        }
        "poor_first_layer" => "the first layer on the bed, and no other layer",
        "blobs_and_zits" => "lumps on a wall, where a line starts, stops or brakes",
        _ => return None,
    })
}

/// The candidate causes of a fault family, with the parameters they touch.
///
/// Deliberately small and reviewable. Every entry should be a mechanism someone
/// has actually had to fix; a graph this size is more useful than a complete one
/// nobody trusts.
#[must_use]
pub fn graph() -> Vec<(Fault, Vec<&'static str>)> {
    vec![
        (
            Fault::new("under_extrusion"),
            vec![
                "flow",
                "nozzle_temp",
                "melt_flow_ceiling",
                "clog",
                "idler_tension",
            ],
        ),
        (
            Fault::new("over_extrusion"),
            vec!["flow", "pressure_advance", "nozzle_temp"],
        ),
        (
            Fault::new("corner_overshoot"),
            vec!["pressure_advance", "accel", "square_corner_velocity"],
        ),
        (
            Fault::new("corner_under_extrusion"),
            vec!["pressure_advance", "jerk", "coast"],
        ),
        (
            Fault::new("stringing"),
            vec![
                "retraction_length",
                "retraction_speed",
                "travel_speed",
                "nozzle_temp",
                "filament_moisture",
                "wipe",
            ],
        ),
        // A line needs something under it. Not a first-layer fault, whatever
        // layer it is on: the bed is the one thing a first layer always has.
        (
            Fault::new("unsupported_lines"),
            vec![
                "sparse_infill_pattern",
                "sparse_infill_density",
                "internal_solid_infill_speed",
                "internal_bridge_speed",
                "top_shell_layers",
            ],
        ),
        (
            Fault::new("ringing"),
            vec!["input_shaper", "accel", "square_corner_velocity"],
        ),
        (
            Fault::new("layer_shift"),
            vec![
                "square_corner_velocity",
                "accel",
                "belt_tension",
                "driver_current",
                "stealth_threshold",
            ],
        ),
        (
            Fault::new("elephant_foot"),
            vec!["z_offset", "bed_temp", "nozzle_temp"],
        ),
        (
            Fault::new("poor_first_layer"),
            vec!["z_offset", "bed_mesh", "bed_temp", "brim"],
        ),
        (
            Fault::new("warping"),
            vec!["bed_temp", "part_cooling", "enclosure", "brim"],
        ),
        (
            Fault::new("z_banding"),
            vec!["z_alignment", "leadscrew", "z_tilt", "accel_to_decel"],
        ),
        (
            Fault::new("blobs_and_zits"),
            vec![
                "retraction_length",
                "coast",
                "wipe",
                "nozzle_temp",
                "filament_moisture",
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(fault: &str, p: f64, preds: &[(&str, f64)]) -> Hypothesis {
        Hypothesis {
            fault: Fault::new(fault),
            param: "flow".into(),
            p,
            predictions: preds.iter().map(|(m, v)| (m.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn a_test_nobody_disagrees_about_scores_zero() {
        let hs = vec![
            h("under_extrusion", 0.6, &[("string_area_mm2", 1.0)]),
            h("wet_filament", 0.4, &[("string_area_mm2", 1.0)]),
        ];
        let (sep, cov) = separation("string_area_mm2", &hs);
        assert_eq!(sep, 0.0);
        assert!((cov - 1.0).abs() < 1e-9);
    }

    #[test]
    fn disagreement_is_weighted_by_probability() {
        let hs = vec![
            h("a", 0.9, &[("line_width_mm", 0.40)]),
            h("b", 0.1, &[("line_width_mm", 0.60)]),
        ];
        let (sep, _) = separation("line_width_mm", &hs);
        assert!(
            (sep - 0.2).abs() < 1e-9,
            "two points, weight cancels: {sep}"
        );
    }

    #[test]
    fn silence_about_a_metric_discounts_but_does_not_zero_the_score() {
        let hs = vec![
            h("a", 0.5, &[("corner_radius_mm", 0.4)]),
            h("b", 0.5, &[("corner_radius_mm", 0.9)]),
            h("c", 0.3, &[]),
        ];
        let (sep, cov) = separation("corner_radius_mm", &hs);
        assert!(sep > 0.4);
        assert!((cov - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn the_cheap_decisive_test_beats_the_expensive_vague_one() {
        // The classic trap: the most likely cause suggests a full reprint, while a
        // three-minute line-width strip separates under- from over-extrusion.
        let hs = vec![
            h(
                "under_extrusion",
                0.5,
                &[("line_width_mm", 0.33), ("bulge_mm", 0.2)],
            ),
            h(
                "over_extrusion",
                0.35,
                &[("line_width_mm", 0.47), ("bulge_mm", 0.9)],
            ),
            h("bad_pa", 0.15, &[("bulge_mm", 0.21)]),
        ];
        let tests = vec![
            Test {
                id: "line_width_strip@1".into(),
                metric: "line_width_mm".into(),
                minutes: 3.0,
                runtime_only: false,
            },
            Test {
                id: "full_part_reprint@1".into(),
                metric: "bulge_mm".into(),
                minutes: 95.0,
                runtime_only: false,
            },
        ];
        let ranked = rank_tests(&tests, &hs);
        assert_eq!(ranked[0].test.id, "line_width_strip@1");
        assert!(ranked[0].score > ranked[1].score);
    }

    #[test]
    fn a_test_only_one_hypothesis_predicts_is_ranked_low_not_high() {
        let hs = vec![
            h("a", 0.7, &[("mass_g", 1.0)]),
            h("b", 0.7, &[]),
            h("c", 0.7, &[]),
        ];
        let tests = vec![Test {
            id: "weigh@1".into(),
            metric: "mass_g".into(),
            minutes: 1.0,
            runtime_only: false,
        }];
        let r = &rank_tests(&tests, &hs)[0];
        assert!(r.coverage < 0.34);
        assert!(r.separation == 0.0);
        assert_eq!(r.score, 0.0);
    }

    #[test]
    fn ties_go_to_the_cheaper_test() {
        let hs = vec![h("a", 1.0, &[("m", 0.0)]), h("b", 1.0, &[("m", 1.0)])];
        let tests = vec![
            Test {
                id: "slow".into(),
                metric: "m".into(),
                minutes: 30.0,
                runtime_only: false,
            },
            Test {
                id: "fast".into(),
                metric: "m".into(),
                minutes: 2.0,
                runtime_only: true,
            },
        ];
        assert_eq!(rank_tests(&tests, &hs)[0].test.id, "fast");
    }

    #[test]
    fn the_graph_covers_the_common_faults_and_names_a_parameter_for_each() {
        let g = graph();
        assert!(g.len() >= 10);
        assert!(g.iter().all(|(_, params)| !params.is_empty()));
        assert!(g.iter().any(|(f, _)| f == &Fault::new("corner_overshoot")));
        for name in ["unsupported_lines", "poor_first_layer", "stringing"] {
            assert!(g.iter().any(|(f, _)| f == &Fault::new(name)), "{name}");
            assert!(meaning(name).is_some(), "{name}");
        }
    }
}
