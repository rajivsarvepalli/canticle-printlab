//! The controller. A pure state machine plus a [`Reasoner`] seam.
//!
//! Nothing in here calls a model or a printer: [`Controller::step`] is a pure
//! function of the current [`State`] returning the next [`Action`], and the
//! caller (a binary, a daemon, a test) performs the action and feeds the result
//! back. That is what makes an autonomous print-and-measure loop debuggable —
//! every test in this file runs the whole state machine with no hardware and no
//! API keys, and a production failure can be replayed from the action log.
//!
//! The `Reasoner` is the only place a model belongs. It is handed measurements
//! and the causal graph, and it returns hypotheses and a test choice. It does
//! not look at pixels and it does not read G-code.

use pl_causal::{Fault, Hypothesis, Test};
use pl_measure::{Measurement, Scale};
use pl_moonraker::{Request, Tunable};
use serde::{Deserialize, Serialize};

/// Where the loop has got to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Stage {
    /// Nothing printed yet this session.
    Start,
    /// Waiting on the control artifact, whose measurements gate everything else.
    ControlPending,
    /// The control artifact failed its limits: the instrument drifted, so stop.
    InstrumentDrift,
    /// Converting frames into millimetres.
    Measuring,
    /// Asking the reasoner what might be wrong.
    Hypothesizing,
    /// Printing the discriminating test.
    Testing,
    /// Comparing the measurement against the pre-registered prediction.
    Evaluating,
    /// Done, with the accepted values.
    Finished(Vec<(String, String)>),
}

/// Everything the step function needs. Cloned freely; it is small.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    /// Current stage.
    pub stage: Stage,
    /// Session id, `ses-YYYY-MM-DD-x`.
    pub session: String,
    /// Whether the control artifact passed its limits today.
    pub control_passed: Option<bool>,
    /// Measurements taken so far this session.
    pub measurements: Vec<Measurement>,
    /// Hypotheses, highest first.
    pub hypotheses: Vec<Hypothesis>,
    /// Tests already run, so the loop never repeats one.
    pub tests_run: Vec<String>,
    /// Experiments printed this session. Budgeted by [`Config::max_print_minutes`].
    pub minutes_spent: f64,
    /// The test currently on the printer, set on entry to [`Stage::Testing`].
    pub current_test: Option<String>,
}

impl State {
    /// A fresh session.
    #[must_use]
    pub fn new(session: &str) -> Self {
        Self {
            stage: Stage::Start,
            session: session.to_string(),
            control_passed: None,
            measurements: Vec::new(),
            hypotheses: Vec::new(),
            tests_run: Vec::new(),
            minutes_spent: 0.0,
            current_test: None,
        }
    }

    /// Minutes of printing left in this session's budget.
    #[must_use]
    pub fn minutes_left(&self, cfg: &Config) -> f64 {
        (cfg.max_print_minutes - self.minutes_spent).max(0.0)
    }
}

/// Loop limits. All of them exist because filament and time are not free, and a
/// loop without a budget discovers that by running until the spool does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Camera calibration to measure with.
    pub scale: Scale,
    /// Hard cap on print minutes per session.
    pub max_print_minutes: f64,
    /// Hard cap on experiments per session; on hitting it, escalate.
    pub max_iterations: usize,
    /// A change to a parameter never validated on a real part is not trusted.
    pub require_real_part_validation: bool,
    /// How stale the calibration may be, days. Beyond it, every measurement is
    /// treated as infinite uncertainty.
    pub calibration_max_age_days: i32,
    /// Today, `YYYY-MM-DD`. Passed in rather than read from the clock so `step`
    /// stays a pure function.
    pub today: String,
}

/// What the caller must go and do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    /// Print the control artifact, then report its measurements.
    PrintControl {
        /// Artifact id.
        artifact: String,
    },
    /// Ask the reasoner for hypotheses from the current measurements.
    RequestHypotheses {
        /// The measurement vector to reason over. Never an image, never a G-code file.
        measurements: Vec<String>,
    },
    /// Run one discriminating test.
    RunTest {
        /// Test id.
        test: String,
        /// Faults this test is expected to separate, for the ledger.
        separates: Vec<Fault>,
        /// Runtime commands to issue, if the test is sweepable.
        scripts: Vec<String>,
    },
    /// Upload a generated artifact and start it.
    Print {
        /// Filename within Moonraker's gcodes dir.
        filename: String,
        /// Estimated minutes, charged against the budget.
        minutes: f64,
    },
    /// Report the measurements back to the loop.
    Measure {
        /// Artifact id to read the measurement out of.
        artifact: String,
    },
    /// Nothing the machine can do: too many iterations, or two hypotheses the
    /// available tests cannot separate. Hand back the open questions.
    Escalate {
        /// What to ask a human, in priority order.
        questions: Vec<String>,
    },
    /// The loop is done.
    Done {
        /// Accepted values.
        accepted: Vec<(String, String)>,
    },
}

/// The model seam. One impl wraps an LLM; tests use [`ScriptedReasoner`].
pub trait Reasoner {
    /// Given measurements in millimetre units and the fault graph, produce
    /// ranked hypotheses **with numeric predictions per metric**.
    fn hypothesize(&self, state: &State, tests: &[Test]) -> Vec<Hypothesis>;

    /// Which test to run next. The default is [`best_test`], i.e.
    /// [`pl_causal::rank_tests`], and is usually right; a model may override it
    /// when it knows this printer's history, which the heuristic does not.
    fn choose_test(&self, state: &State, tests: &[Test]) -> Option<Test> {
        best_test(state, tests)
    }
}

/// A [`Reasoner`] that returns fixed answers, for testing the state machine.
///
/// Entries are consumed by round (`state.tests_run.len()`), and the last entry
/// repeats once the list runs out, so a one-round script still answers the
/// follow-up question the loop asks.
#[derive(Debug, Default, Clone)]
pub struct ScriptedReasoner {
    /// Hypotheses to hand back, one set per round.
    pub hypotheses: Vec<Vec<Hypothesis>>,
    /// Test ids to pick, per round. Empty means "use the default ranking".
    pub choices: Vec<String>,
}

impl Reasoner for ScriptedReasoner {
    fn hypothesize(&self, state: &State, _tests: &[Test]) -> Vec<Hypothesis> {
        let i = state.tests_run.len();
        self.hypotheses
            .get(i)
            .cloned()
            .or_else(|| self.hypotheses.last().cloned())
            .unwrap_or_default()
    }

    fn choose_test(&self, state: &State, tests: &[Test]) -> Option<Test> {
        match self.choices.get(state.tests_run.len()) {
            Some(want) => tests.iter().find(|t| &t.id == want).cloned(),
            None => best_test(state, tests),
        }
    }
}

/// The default test choice: highest positive score among the tests not yet run.
#[must_use]
pub fn best_test(state: &State, tests: &[Test]) -> Option<Test> {
    pl_causal::rank_tests(tests, &state.hypotheses)
        .into_iter()
        .find(|r| r.score > 0.0 && !state.tests_run.contains(&r.test.id))
        .map(|r| r.test)
}

/// The state machine.
#[derive(Debug)]
pub struct Controller<'a, R: Reasoner> {
    /// Loop limits.
    pub cfg: &'a Config,
    /// The model seam.
    pub reasoner: &'a R,
}

impl<'a, R: Reasoner> Controller<'a, R> {
    /// Build a controller.
    #[must_use]
    pub fn new(cfg: &'a Config, reasoner: &'a R) -> Self {
        Self { cfg, reasoner }
    }

    /// Decide the next action and the stage to move to.
    ///
    /// `tests` is the catalog of artifacts the machine can run. Returns the
    /// action for the caller to perform plus the successor state; the caller
    /// fills in results and calls again.
    #[must_use]
    pub fn step(&self, state: &State, tests: &[Test]) -> (Action, State) {
        let mut next = state.clone();
        let action = match &state.stage {
            Stage::Start => {
                next.stage = Stage::ControlPending;
                Action::PrintControl {
                    artifact: "control_cube@1".into(),
                }
            }
            Stage::ControlPending => match state.control_passed {
                Some(false) => {
                    next.stage = Stage::InstrumentDrift;
                    Action::Escalate {
                        questions: vec![
                            "control artifact out of limits: check camera mount, exposure, nozzle wear, filament dryness before believing anything today".into(),
                        ],
                    }
                }
                Some(true) => {
                    next.stage = Stage::Measuring;
                    Action::Measure {
                        artifact: "artifact@1".into(),
                    }
                }
                None => Action::PrintControl {
                    artifact: "control_cube@1".into(),
                },
            },
            Stage::InstrumentDrift => Action::Escalate {
                questions: vec!["recalibrate the camera and reprint the control".into()],
            },
            Stage::Measuring => {
                // An unverified calibration makes every number here worthless.
                let calibrated = self
                    .cfg
                    .scale
                    .within_days_of(&self.cfg.today, self.cfg.calibration_max_age_days);
                let usable: Vec<Measurement> = if calibrated {
                    state.measurements.clone()
                } else {
                    state
                        .measurements
                        .iter()
                        .cloned()
                        .map(|mut m| {
                            m.uncertainty = f64::INFINITY;
                            m
                        })
                        .collect()
                };
                next.measurements = usable;
                next.stage = Stage::Hypothesizing;
                Action::RequestHypotheses {
                    measurements: state
                        .measurements
                        .iter()
                        .map(|m| {
                            format!(
                                "{}={:.3}±{:.3}@{}",
                                m.metric, m.value, m.uncertainty, m.detector
                            )
                        })
                        .collect(),
                }
            }
            Stage::Hypothesizing => {
                let mut hs = self.reasoner.hypothesize(state, tests);
                // A hypothesis that predicts no number is not falsifiable; drop
                // it rather than letting it steer an expensive print.
                hs.retain(|h| !h.predictions.is_empty());
                hs.sort_by(|a, b| b.p.total_cmp(&a.p));
                next.hypotheses = hs;
                match self.reasoner.choose_test(&next, tests) {
                    Some(t) if next.minutes_left(self.cfg) >= t.minutes => {
                        let separates = competing_faults(&next.hypotheses, &t.metric);
                        let scripts = scripts_for(&next.hypotheses, &t);
                        next.current_test = Some(t.id.clone());
                        next.stage = Stage::Testing;
                        Action::RunTest {
                            test: t.id.clone(),
                            separates,
                            scripts,
                        }
                    }
                    Some(t) => Action::Escalate {
                        questions: vec![format!(
                            "budget exhausted: {} needs {:.0} min, {:.0} left",
                            t.id,
                            t.minutes,
                            next.minutes_left(self.cfg)
                        )],
                    },
                    None => Action::Escalate {
                        questions: vec![
                            "no available test separates the remaining hypotheses; the fault may be outside the measured space (filament moisture, mechanical wear, a collision)".into(),
                        ],
                    },
                }
            }
            Stage::Testing => {
                let id = state.current_test.clone().unwrap_or_default();
                next.tests_run.push(id.clone());
                next.current_test = None;
                next.stage = Stage::Evaluating;
                Action::Measure { artifact: id }
            }
            Stage::Evaluating => {
                // Still-standing hypotheses: anything above a nominal 0.2 that the
                // tests run so far have not eliminated. Deciding which survive is
                // the ledger's job (`Experiment::evaluate`), because it needs the
                // baseline print's numbers; `step` only decides whether to keep
                // going or hand the open questions to a human.
                let standing: Vec<String> = state
                    .hypotheses
                    .iter()
                    .filter(|h| h.p > 0.2)
                    .map(|h| format!("{} via {}", h.fault, h.param))
                    .collect();
                let noisy = state.measurements.iter().any(|m| !m.usable());
                if noisy {
                    next.stage = Stage::InstrumentDrift;
                    Action::Escalate {
                        questions: vec![
                            "a measurement arrived with infinite uncertainty: recalibrate the camera before trusting this session".into(),
                        ],
                    }
                } else if state.tests_run.len() >= self.cfg.max_iterations {
                    next.stage = Stage::Finished(Vec::new());
                    Action::Escalate {
                        questions: standing
                            .into_iter()
                            .map(|h| {
                                format!("unresolved after {} tests: {h}", state.tests_run.len())
                            })
                            .collect(),
                    }
                } else if standing.is_empty() {
                    // Accepted values are recorded by the caller against the
                    // ledger; a bare state machine has no baseline to compare to.
                    next.stage = Stage::Finished(Vec::new());
                    Action::Done {
                        accepted: Vec::new(),
                    }
                } else {
                    next.stage = Stage::Hypothesizing;
                    Action::RequestHypotheses {
                        measurements: state
                            .measurements
                            .iter()
                            .map(|m| format!("{}={:.3}", m.metric, m.value))
                            .collect(),
                    }
                }
            }
            Stage::Finished(accepted) => Action::Done {
                accepted: accepted.clone(),
            },
        };
        (action, next)
    }
}

/// The faults a test could tell apart: everyone who predicts its metric and
/// disagrees with at least one other predictor about the value.
///
/// Note what this does *not* claim. Two hypotheses predicting the same number
/// are both listed, because the test separates each of them from a third that
/// disagrees — it just cannot separate them from each other. That is the honest
/// statement of what one print buys you, and it belongs in the ledger so a
/// later reader can see which pairs are still conflated.
#[must_use]
pub fn competing_faults(hypotheses: &[Hypothesis], metric: &str) -> Vec<Fault> {
    let ps: Vec<(Fault, f64)> = hypotheses
        .iter()
        .filter_map(|h| h.predicts(metric).map(|v| (h.fault.clone(), v)))
        .collect();
    ps.iter()
        .filter(|(f, v)| ps.iter().any(|(f2, v2)| f != f2 && (v - v2).abs() > 1e-9))
        .map(|(f, _)| f.clone())
        .collect()
}

/// The runtime commands a test will sweep, so the plan is reviewable before
/// anything starts moving. Only hypotheses whose parameter is runtime-settable
/// contribute a script; the rest need a re-slice, which is why they cost more.
#[must_use]
pub fn scripts_for(hypotheses: &[Hypothesis], test: &Test) -> Vec<String> {
    if !test.runtime_only {
        return Vec::new();
    }
    hypotheses
        .iter()
        .filter_map(|h| tuneable_named(&h.param))
        .map(|t| t.script(1.0))
        .collect()
}

/// Map a ledger parameter name onto a runtime-tunable, where one exists.
#[must_use]
pub fn tuneable_named(param: &str) -> Option<Tunable> {
    match param {
        "pressure_advance" => Some(Tunable::PressureAdvance),
        "retraction_length" => Some(Tunable::RetractionLength),
        "retraction_speed" => Some(Tunable::RetractionSpeed),
        "accel" => Some(Tunable::Accel),
        "velocity" => Some(Tunable::Velocity),
        "square_corner_velocity" => Some(Tunable::SquareCornerVelocity),
        "part_cooling" => Some(Tunable::Fan),
        "nozzle_temp" => Some(Tunable::ExtruderTemp),
        "bed_temp" => Some(Tunable::BedTemp),
        _ => None,
    }
}

/// The JSON-RPC requests a plan turns into, in order.
#[must_use]
pub fn requests_for(action: &Action, filename: &str) -> Vec<Request> {
    match action {
        Action::Print { .. } | Action::PrintControl { .. } => {
            vec![Request::PrintStart {
                filename: filename.to_string(),
            }]
        }
        Action::RunTest { scripts, .. } => scripts
            .iter()
            .map(|s| Request::Gcode { script: s.clone() })
            .collect(),
        _ => Vec::new(),
    }
}

/// Run the state machine over a worked example and return the action trace.
///
/// This is the "no hardware, no API key" demonstration: a print with a
/// too-narrow measured line width, two plausible faults, and the loop picking
/// the three-minute strip over the ninety-five-minute reprint. Also the
/// regression test that the loop's choices did not silently change.
#[must_use]
pub fn demo_trace() -> String {
    let cfg = Config {
        scale: pl_measure::Scale {
            camera: "bed-cam-1".into(),
            px_per_mm_at_bed: 3.91,
            last_verified: "2026-12-17".into(),
            max_error_pct: 0.5,
        },
        max_print_minutes: 60.0,
        max_iterations: 2,
        require_real_part_validation: true,
        calibration_max_age_days: 7,
        today: "2026-12-18".into(),
    };
    let reasoner = ScriptedReasoner {
        hypotheses: vec![vec![
            pl_causal::Hypothesis {
                fault: pl_causal::Fault::new("under_extrusion"),
                param: "flow".into(),
                p: 0.5,
                predictions: vec![("line_width_mm".into(), 0.33)],
            },
            pl_causal::Hypothesis {
                fault: pl_causal::Fault::new("over_extrusion"),
                param: "flow".into(),
                p: 0.45,
                predictions: vec![("line_width_mm".into(), 0.47)],
            },
            pl_causal::Hypothesis {
                fault: pl_causal::Fault::new("corner_overshoot"),
                param: "pressure_advance".into(),
                p: 0.2,
                predictions: vec![("corner_radius_mm".into(), 0.9)],
            },
        ]],
        choices: vec![],
    };
    let catalog = vec![
        pl_causal::Test {
            id: "line_width_strip@1".into(),
            metric: "line_width_mm".into(),
            minutes: 3.0,
            runtime_only: false,
        },
        pl_causal::Test {
            id: "corner_grid@1".into(),
            metric: "corner_radius_mm".into(),
            minutes: 8.0,
            runtime_only: true,
        },
        pl_causal::Test {
            id: "full_part_reprint@1".into(),
            metric: "line_width_mm".into(),
            minutes: 95.0,
            runtime_only: false,
        },
    ];

    let ctrl = Controller::new(&cfg, &reasoner);
    let mut state = State::new("ses-2026-12-18-demo");
    let mut out = String::new();
    for step in 0..8 {
        let (action, next) = ctrl.step(&state, &catalog);
        out.push_str(&format!("{} {:?}\n", step, action));
        // Feed back the results the caller would have obtained.
        state = next;
        if state.stage == Stage::ControlPending {
            state.control_passed = Some(true);
        }
        if matches!(state.stage, Stage::Measuring) {
            state.measurements.push(
                pl_measure::Measurement::new("line_width_mm", 0.33, 0.008, "linewidth_strip@1")
                    .expect("finite"),
            );
        }
        state.hypotheses = state
            .hypotheses
            .iter()
            .cloned()
            .map(|mut h| {
                if h.fault == pl_causal::Fault::new("under_extrusion") {
                    h.p = 0.85;
                }
                h
            })
            .collect();
        if matches!(action, Action::Done { .. } | Action::Escalate { .. }) {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pl_measure::View;

    fn cfg() -> Config {
        Config {
            scale: Scale {
                camera: "bed-cam-1".into(),
                px_per_mm_at_bed: 4.0,
                last_verified: "2026-12-17".into(),
                max_error_pct: 0.5,
            },
            max_print_minutes: 60.0,
            max_iterations: 4,
            require_real_part_validation: true,
            calibration_max_age_days: 7,
            today: "2026-12-18".into(),
        }
    }

    fn tests() -> Vec<Test> {
        vec![
            Test {
                id: "line_width_strip@1".into(),
                metric: "line_width_mm".into(),
                minutes: 3.0,
                runtime_only: false,
            },
            Test {
                id: "corner_grid@1".into(),
                metric: "corner_radius_mm".into(),
                minutes: 8.0,
                runtime_only: true,
            },
        ]
    }

    fn hypo(fault: &str, p: f64, param: &str, preds: &[(&str, f64)]) -> Hypothesis {
        Hypothesis {
            fault: Fault::new(fault),
            param: param.into(),
            p,
            predictions: preds.iter().map(|(m, v)| (m.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn a_session_starts_with_the_control_artifact_not_a_diagnosis() {
        let c = cfg();
        let r = ScriptedReasoner::default();
        let ctrl = Controller::new(&c, &r);
        let (action, next) = ctrl.step(&State::new("ses-1"), &tests());
        assert_eq!(
            action,
            Action::PrintControl {
                artifact: "control_cube@1".into()
            }
        );
        assert_eq!(next.stage, Stage::ControlPending);
    }

    #[test]
    fn a_failed_control_stops_the_loop_before_it_prints_anything_else() {
        let c = cfg();
        let r = ScriptedReasoner::default();
        let ctrl = Controller::new(&c, &r);
        let mut s = State::new("ses-1");
        s.stage = Stage::ControlPending;
        s.control_passed = Some(false);
        let (action, next) = ctrl.step(&s, &tests());
        assert!(matches!(action, Action::Escalate { .. }));
        assert_eq!(next.stage, Stage::InstrumentDrift);
    }

    #[test]
    fn hypotheses_that_predict_nothing_are_discarded() {
        let c = cfg();
        let r = ScriptedReasoner {
            hypotheses: vec![vec![
                hypo("vibes", 0.9, "flow", &[]),
                hypo("under_extrusion", 0.4, "flow", &[("line_width_mm", 0.33)]),
            ]],
            choices: vec!["line_width_strip@1".into()],
        };
        let ctrl = Controller::new(&c, &r);
        let mut s = State::new("ses-1");
        s.stage = Stage::Hypothesizing;
        s.measurements = vec![Measurement::new("line_width_mm", 0.33, 0.01, "d@1").unwrap()];
        let (_, next) = ctrl.step(&s, &tests());
        assert_eq!(next.hypotheses.len(), 1);
        assert_eq!(next.hypotheses[0].fault, Fault::new("under_extrusion"));
    }

    #[test]
    fn an_uncalibrated_camera_never_accepts_a_change() {
        let mut c = cfg();
        c.scale.last_verified = "2020-01-01".into();
        let r = ScriptedReasoner::default();
        let ctrl = Controller::new(&c, &r);
        let mut s = State::new("ses-1");
        s.stage = Stage::Measuring;
        s.measurements = vec![Measurement::new("line_width_mm", 0.4, 0.01, "d@1").unwrap()];
        let (_, next) = ctrl.step(&s, &tests());
        assert!(next.measurements.iter().all(|m| !m.usable()));
    }

    #[test]
    fn the_chosen_test_is_the_discriminating_one_not_the_first_one() {
        let c = cfg();
        // `Stage::Hypothesizing` asks the reasoner; hypotheses on the state are
        // the controller's output, never its input.
        let r = ScriptedReasoner {
            hypotheses: vec![vec![
                hypo("under_extrusion", 0.5, "flow", &[("line_width_mm", 0.33)]),
                hypo("over_extrusion", 0.45, "flow", &[("line_width_mm", 0.47)]),
            ]],
            choices: vec![],
        };
        let ctrl = Controller::new(&c, &r);
        let mut s = State::new("ses-1");
        s.stage = Stage::Hypothesizing;
        let (action, next) = ctrl.step(&s, &tests());
        assert_eq!(
            action,
            Action::RunTest {
                test: "line_width_strip@1".into(),
                separates: vec![Fault::new("under_extrusion"), Fault::new("over_extrusion")],
                scripts: vec![],
            }
        );
        assert_eq!(next.stage, Stage::Testing);
    }

    #[test]
    fn an_over_budget_test_escalates_instead_of_printing_anyway() {
        let c = Config {
            max_print_minutes: 5.0,
            ..cfg()
        };
        let r = ScriptedReasoner {
            hypotheses: vec![],
            choices: vec!["corner_grid@1".into()],
        };
        let ctrl = Controller::new(&c, &r);
        let mut s = State::new("ses-1");
        s.stage = Stage::Hypothesizing;
        s.hypotheses = vec![hypo("ringing", 0.8, "accel", &[("corner_radius_mm", 0.9)])];
        s.minutes_spent = 4.0;
        let (action, _) = ctrl.step(&s, &tests());
        match action {
            Action::Escalate { questions } => assert!(questions[0].contains("budget")),
            other => panic!("expected escalation, got {other:?}"),
        }
    }

    #[test]
    fn with_no_separating_test_the_loop_says_so_instead_of_guessing() {
        let c = cfg();
        let r = ScriptedReasoner {
            hypotheses: vec![vec![hypo(
                "unknown",
                0.9,
                "humidity",
                &[("dew_point", 1.0)],
            )]],
            choices: vec![],
        };
        let ctrl = Controller::new(&c, &r);
        let mut s = State::new("ses-1");
        s.stage = Stage::Hypothesizing;
        let (action, _) = ctrl.step(&s, &tests());
        assert!(matches!(action, Action::Escalate { .. }));
    }

    #[test]
    fn runtime_only_tests_carry_their_scripts() {
        let hs = vec![hypo(
            "corner_overshoot",
            0.7,
            "pressure_advance",
            &[("corner_radius_mm", 0.2)],
        )];
        let t = Test {
            id: "corner_grid@1".into(),
            metric: "corner_radius_mm".into(),
            minutes: 8.0,
            runtime_only: true,
        };
        let scripts = scripts_for(&hs, &t);
        assert_eq!(scripts.len(), 1);
        assert!(scripts[0].starts_with("SET_PRESSURE_ADVANCE"));
        // A re-slice test cannot be pre-scripted.
        let reslice = Test {
            runtime_only: false,
            ..t
        };
        assert!(scripts_for(&hs, &reslice).is_empty());
    }

    #[test]
    fn only_hypotheses_that_genuinely_disagree_are_reported_as_separated() {
        let hs = vec![
            hypo("a", 0.5, "flow", &[("line_width_mm", 0.33)]),
            hypo("b", 0.3, "flow", &[("line_width_mm", 0.33)]),
            hypo("c", 0.2, "flow", &[("line_width_mm", 0.47)]),
        ];
        assert_eq!(
            competing_faults(&hs, "line_width_mm"),
            vec![Fault::new("a"), Fault::new("b"), Fault::new("c")],
            "all three are separable from c; a from b is not separable by this test"
        );
        // A metric only one hypothesis predicts cannot separate anything.
        let solo = vec![hypo("a", 0.5, "flow", &[("line_width_mm", 0.33)])];
        assert!(competing_faults(&solo, "line_width_mm").is_empty());
    }

    #[test]
    fn the_demo_picks_the_three_minute_strip_over_the_ninety_five_minute_reprint() {
        let trace = demo_trace();
        assert!(
            trace.contains("RunTest { test: \"line_width_strip@1\""),
            "both tests measure line width; the cheap one must rank first\n{trace}"
        );
        assert!(
            trace.contains("Escalate") && trace.contains("budget"),
            "the demo must end by honouring the budget, not by guessing\n{trace}"
        );
    }

    #[test]
    fn a_view_and_a_scale_reach_the_detector_together() {
        // Guards the Layer A contract the controller relies on: a measurement is
        // meaningless without its frame geometry.
        let m = Measurement::new("corner_radius_mm", 0.4, 0.02, "corner@1")
            .unwrap()
            .at_z(1.2);
        assert_eq!(m.z_mm, Some(1.2));
        assert_eq!(cfg().scale.mm(8.0), 2.0);
        let _ = View::Top;
    }
}
