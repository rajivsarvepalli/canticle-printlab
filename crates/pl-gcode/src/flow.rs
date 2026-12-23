//! Volumetric-flow analysis: the deterministic check that vision models cannot do.
//!
//! Every extruding move asks the hotend to melt a certain volume per second:
//!
//! ```text
//! mm³/s = π·(d/2)² · ΔE / (XY distance / feedrate)
//! ```
//!
//! A hotend has a melt-power ceiling that depends on nozzle temperature, so a
//! slicer asking for 20 mm³/s through a cheap all-metal core at 210 °C produces
//! under-extrusion that varies with *geometry* — present only on long external
//! perimeters, absent on infill — and therefore looks like a mechanical fault in
//! a photograph. This module finds it from the file alone, in one pass, with the
//! byte offset of the worst line.
//!
//! Only plastic that leaves the nozzle counts. Pushing filament back after a
//! retraction refills the melt zone; it asks the heater for nothing, and timing
//! it as extrusion reports a 30 mm/s un-retract as an 80 mm³/s "violation".

use serde::Serialize;

use crate::{Command, Event, Feature, Kind, Step};

/// The physical constants needed to convert `E` into a volume.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Extruder {
    /// Filament diameter, mm (1.75 or 2.85).
    pub filament_diameter_mm: f64,
}

impl Extruder {
    /// Cross-sectional area of the filament, mm².
    #[must_use]
    pub fn cross_section_mm2(&self) -> f64 {
        let r = self.filament_diameter_mm / 2.0;
        std::f64::consts::PI * r * r
    }
}

impl Default for Extruder {
    fn default() -> Self {
        Self {
            filament_diameter_mm: 1.75,
        }
    }
}

/// A melt-flow ceiling, in mm³/s, possibly temperature-dependent.
///
/// Measure it rather than trusting a datasheet: extrude as fast as the printer
/// will allow at each temperature and weigh the output per second. Until then a
/// flat ceiling is a useful and conservative approximation.
#[derive(Debug, Clone, Serialize)]
pub struct FlowCeiling {
    /// Flat ceiling used when `curve` is empty, mm³/s.
    pub flat_mm3_s: f64,
    /// Sparse `(temperature_c, mm3_s)` curve, sorted ascending by temperature.
    /// Linearly interpolated; clamped outside the range.
    pub curve: Vec<(f64, f64)>,
}

impl FlowCeiling {
    /// A constant ceiling at every temperature.
    #[must_use]
    pub fn flat(mm3_s: f64) -> Self {
        Self {
            flat_mm3_s: mm3_s,
            curve: Vec::new(),
        }
    }

    /// Ceiling in force at a given hotend temperature.
    #[must_use]
    pub fn at_temperature(&self, temp_c: f64) -> f64 {
        if self.curve.is_empty() {
            return self.flat_mm3_s;
        }
        if temp_c <= self.curve[0].0 {
            return self.curve[0].1;
        }
        if temp_c >= self.curve[self.curve.len() - 1].0 {
            return self.curve[self.curve.len() - 1].1;
        }
        self.curve
            .windows(2)
            .find_map(|w| {
                let ((t0, v0), (t1, v1)) = (w[0], w[1]);
                (t0 <= temp_c && temp_c <= t1).then(|| {
                    let f = (temp_c - t0) / (t1 - t0);
                    v0 + f * (v1 - v0)
                })
            })
            .unwrap_or(self.flat_mm3_s)
    }
}

/// Summary of where a program asks for more flow than the hotend can deliver.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FlowReport {
    /// The ceiling most of the print is made under, mm³/s: the flat one, or
    /// with a measured curve the curve read at the temperature most moves are
    /// printed at. It is the one number to draw a limit line at.
    pub ceiling_mm3_s: f64,
    /// More than one ceiling was in force: there is a curve, and the file
    /// prints at more than one temperature.
    pub ceiling_varies: bool,
    /// Highest flow requested anywhere, mm³/s.
    pub max_observed_mm3_s: f64,
    /// The ceiling in force where that was asked, mm³/s.
    pub max_ceiling_mm3_s: f64,
    /// Layer of the highest request.
    pub max_layer: usize,
    /// Byte offset of the request, so the controller can quote the source line.
    pub max_byte: usize,
    /// What the slicer was drawing when it asked for the most, when it said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_feature: Option<Feature>,
    /// Moves whose flow exceeded the ceiling.
    pub violating_moves: usize,
    /// Total extruding moves considered.
    pub extruding_moves: usize,
    /// First and last layer containing a violation, if any.
    pub violating_layer_range: Option<(usize, usize)>,
    /// Fraction of moves that exceeded the ceiling.
    pub violation_rate: f64,
    /// The move furthest over the ceiling in force where it was printed: what
    /// it asked for, mm³/s. Zero when nothing was over. With a flat ceiling
    /// this is the highest request; with a curve it need not be.
    pub over_mm3_s: f64,
    /// The ceiling that move was held against, mm³/s.
    pub over_ceiling_mm3_s: f64,
    /// Its layer.
    pub over_layer: usize,
    /// What the slicer was drawing there, when it said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_feature: Option<Feature>,
}

impl FlowReport {
    /// True if anything at all exceeded the ceiling.
    #[must_use]
    pub fn has_violations(&self) -> bool {
        self.violating_moves > 0
    }

    /// The headline sentence a human (or a model) should read first.
    #[must_use]
    pub fn summary(&self) -> String {
        self.summary_against(true)
    }

    /// [`FlowReport::summary`], against a ceiling that was measured or one that
    /// was not. Moves over an assumed number show that the number matters, not
    /// that the hotend is at fault.
    #[must_use]
    pub fn summary_against(&self, measured: bool) -> String {
        if !self.has_violations() {
            return format!(
                "flow within ceiling: max {:.1} mm³/s against {:.1} mm³/s over {} extruding moves",
                self.max_observed_mm3_s, self.max_ceiling_mm3_s, self.extruding_moves
            );
        }
        // Layers are counted from one in anything a person reads: that is the
        // number the slicer's preview shows.
        let span = match self.violating_layer_range {
            Some((first, last)) if first == last => format!(", all in layer {}", first + 1),
            Some((first, last)) => format!(", in layers {} to {}", first + 1, last + 1),
            None => String::new(),
        };
        format!(
            "{} moves ({}%) exceed the {} in force, worst {:.1} mm³/s against {:.1} mm³/s at layer {}{}{span}: {}",
            self.violating_moves,
            (self.violation_rate * 100.0).round(),
            if measured { "melt ceiling" } else { "ASSUMED melt ceiling" },
            self.over_mm3_s,
            self.over_ceiling_mm3_s,
            self.over_layer + 1,
            self.over_feature
                .filter(|f| *f != Feature::Unknown)
                .map(|f| format!(" in {}", f.label().to_lowercase()))
                .unwrap_or_default(),
            if measured {
                "a melt-limit fault, not a mechanical one"
            } else {
                "whether this hotend can melt that is not known until its ceiling is measured"
            },
        )
    }
}

/// Hotend target temperatures as `(byte offset, °C)`, ascending.
///
/// The ceiling is a function of temperature, and prints change temperature
/// mid-file (priming, a hotter first layer, a cooldown for bridging), so the
/// schedule has to be read alongside the motion.
#[must_use]
pub fn temp_schedule(program: &str) -> Vec<(usize, f64)> {
    let mut out = Vec::new();
    crate::walk(program, |ev| {
        if let Event::Command { cmd, byte } = ev {
            if let Some(t) = hotend_target(cmd) {
                out.push((byte, t));
            }
        }
    });
    out
}

/// The temperature in force at a given byte offset, from a [`temp_schedule`] .
#[must_use]
pub fn temp_at(schedule: &[(usize, f64)], byte: usize) -> Option<f64> {
    schedule
        .iter()
        .rev()
        .find(|(b, _)| *b <= byte)
        .map(|(_, t)| *t)
}

/// The hotend target a command sets, if it sets one.
#[must_use]
pub fn hotend_target(cmd: &Command) -> Option<f64> {
    matches!(cmd.op.as_str(), "M104" | "M109")
        .then(|| cmd.get('S'))
        .flatten()
}

/// A push with the nozzle still counts as melt demand from this much filament
/// up, mm: about 12 mm³, more than a hotend holds ready.
pub const PURGE_MIN_MM: f64 = 5.0;

/// The volume per second a move asks the hotend for, mm³/s.
///
/// `None` for anything that does not push plastic out of the nozzle.
#[must_use]
pub fn requested(step: &Step, filament_area_mm2: f64) -> Option<f64> {
    let m = &step.mv;
    if m.feedrate_mm_s <= 1e-9 || m.e_mm <= 0.0 {
        return None;
    }
    let distance = match step.kind {
        Kind::Extrude => m.xy_mm,
        // A purge with the nozzle still is real melt demand, timed on `E`. A
        // short push is not: it empties a little of what is already molten,
        // and a start macro that ends retracted makes the file's first
        // un-retract look like one.
        Kind::Prime if m.e_mm >= PURGE_MIN_MM => m.e_mm,
        _ => return None,
    };
    if distance <= 1e-9 {
        return None;
    }
    Some(filament_area_mm2 * m.e_mm / (distance / m.feedrate_mm_s))
}

/// Running tally of requested flow against a ceiling.
#[derive(Debug)]
pub(crate) struct Tally<'a> {
    ceiling: &'a FlowCeiling,
    temp_c: Option<f64>,
    /// Each ceiling that was in force, with the moves printed under it. A
    /// file sets a handful of temperatures, so this stays a handful long.
    ceilings: Vec<(f64, usize)>,
    max: f64,
    max_ceiling: f64,
    max_layer: usize,
    max_byte: usize,
    max_feature: Option<Feature>,
    violations: usize,
    extruding: usize,
    first_bad: Option<usize>,
    last_bad: Option<usize>,
    over_by: f64,
    over: f64,
    over_ceiling: f64,
    over_layer: usize,
    over_feature: Option<Feature>,
}

impl<'a> Tally<'a> {
    /// Start counting. `start_temp_c` is the temperature to assume until the
    /// program sets one — many printers heat in a start macro, so the file
    /// itself never says.
    pub(crate) fn new(ceiling: &'a FlowCeiling, start_temp_c: Option<f64>) -> Self {
        Self {
            ceiling,
            temp_c: start_temp_c,
            ceilings: Vec::new(),
            max: 0.0,
            max_ceiling: ceiling.flat_mm3_s,
            max_layer: 0,
            max_byte: 0,
            max_feature: None,
            violations: 0,
            extruding: 0,
            first_bad: None,
            last_bad: None,
            over_by: 0.0,
            over: 0.0,
            over_ceiling: 0.0,
            over_layer: 0,
            over_feature: None,
        }
    }

    /// Follow the temperature the program sets.
    pub(crate) fn command(&mut self, cmd: &Command) {
        if let Some(t) = hotend_target(cmd) {
            // `M104 S0` at the end of a print is the heater going off, not a
            // temperature anything is printed at.
            if t > 0.0 {
                self.temp_c = Some(t);
            }
        }
    }

    /// Count one move's requested flow.
    pub(crate) fn observe(&mut self, step: &Step, flow: f64) {
        let ceiling_now = match self.temp_c {
            Some(t) => self.ceiling.at_temperature(t),
            None => self.ceiling.flat_mm3_s,
        };
        self.extruding += 1;
        match self
            .ceilings
            .iter_mut()
            .find(|(c, _)| (*c - ceiling_now).abs() < 1e-6)
        {
            Some((_, moves)) => *moves += 1,
            None => self.ceilings.push((ceiling_now, 1)),
        }
        if flow > self.max {
            self.max = flow;
            self.max_ceiling = ceiling_now;
            self.max_layer = step.mv.layer;
            self.max_byte = step.mv.byte;
            self.max_feature = Some(step.feature);
        }
        if flow > ceiling_now {
            self.violations += 1;
            let l = step.mv.layer;
            self.first_bad = Some(self.first_bad.map_or(l, |v| v.min(l)));
            self.last_bad = Some(self.last_bad.map_or(l, |v| v.max(l)));
            if flow - ceiling_now > self.over_by {
                self.over_by = flow - ceiling_now;
                self.over = flow;
                self.over_ceiling = ceiling_now;
                self.over_layer = l;
                self.over_feature = Some(step.feature);
            }
        }
    }

    /// The report.
    pub(crate) fn finish(self) -> FlowReport {
        // The ceiling most moves were printed under; the first seen on a tie.
        let mut usual = (self.ceiling.flat_mm3_s, 0);
        for &(ceiling, moves) in &self.ceilings {
            if moves > usual.1 {
                usual = (ceiling, moves);
            }
        }
        FlowReport {
            ceiling_mm3_s: usual.0,
            ceiling_varies: self.ceilings.len() > 1,
            max_observed_mm3_s: self.max,
            max_ceiling_mm3_s: self.max_ceiling,
            max_layer: self.max_layer,
            max_byte: self.max_byte,
            max_feature: self.max_feature.filter(|f| *f != Feature::Unknown),
            violating_moves: self.violations,
            extruding_moves: self.extruding,
            violating_layer_range: match (self.first_bad, self.last_bad) {
                (Some(a), Some(b)) => Some((a, b)),
                _ => None,
            },
            violation_rate: if self.extruding == 0 {
                0.0
            } else {
                self.violations as f64 / self.extruding as f64
            },
            over_mm3_s: self.over,
            over_ceiling_mm3_s: self.over_ceiling,
            over_layer: self.over_layer,
            over_feature: self.over_feature.filter(|f| *f != Feature::Unknown),
        }
    }
}

/// Fold a program into a [`FlowReport`].
///
/// Move time is taken from the XY path length and feedrate, which is what
/// Klipper limits on. With a multi-point [`FlowCeiling::curve`], the ceiling in
/// force is looked up per move from the temperatures the program sets.
#[must_use]
pub fn analyze(program: &str, extruder: &Extruder, ceiling: &FlowCeiling) -> FlowReport {
    analyze_at(program, extruder, ceiling, None)
}

/// [`analyze`], with the temperature to assume until the program sets one.
#[must_use]
pub fn analyze_at(
    program: &str,
    extruder: &Extruder,
    ceiling: &FlowCeiling,
    start_temp_c: Option<f64>,
) -> FlowReport {
    let area = extruder.cross_section_mm2();
    let mut tally = Tally::new(ceiling, start_temp_c);
    crate::walk(program, |ev| match ev {
        Event::Command { cmd, .. } => tally.command(cmd),
        Event::Step(step) => {
            if let Some(flow) = requested(&step, area) {
                tally.observe(&step, flow);
            }
        }
    });
    tally.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> f64 {
        Extruder::default().cross_section_mm2()
    }

    #[test]
    fn cross_section_of_1_75_filament_is_2_4_mm2() {
        assert!((area() - 2.4053).abs() < 1e-3);
    }

    #[test]
    fn a_known_move_is_measured_exactly() {
        // 10 mm of travel in 0.5 s at 2.5 mm of filament:
        //   volume = 2.4053 * 2.5 = 6.013 mm³ over 0.5 s = 12.03 mm³/s
        let prog = "G90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0));
        assert!(
            (r.max_observed_mm3_s - 12.026).abs() < 0.01,
            "{}",
            r.max_observed_mm3_s
        );
        assert_eq!(r.violating_moves, 1);
        assert_eq!(r.extruding_moves, 1);
        assert_eq!(r.violating_layer_range, Some((0, 0)));
    }

    #[test]
    fn slow_moves_pass() {
        // F600 = 10 mm/s, so 10 mm takes a second and 0.5 mm of filament is
        // only 1.2 mm³/s. Well inside a 15 mm³/s ceiling.
        let prog = "G90\nG92 E0\nG1 X10 E0.5 F600\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(15.0));
        assert!(!r.has_violations(), "{}", r.summary());
        assert!(r.max_observed_mm3_s < 1.3, "{}", r.max_observed_mm3_s);
    }

    #[test]
    fn retractions_and_travels_are_not_flow() {
        let prog = "G90\nG92 E0\nG1 X10 E2 F600\nG1 X20\nG1 X25 E-2\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0));
        assert_eq!(r.extruding_moves, 1);
    }

    #[test]
    fn pushing_filament_back_after_a_retraction_is_not_flow() {
        // 1.2 mm back in at 30 mm/s would read as 72 mm³/s if it were printing.
        let prog = "M83\nG1 X10 E0.4 F600\nG1 E-1.2 F1800\nG1 X40 F9000\nG1 E1.2 F1800\nG1 X50 E0.4 F600\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(20.0));
        assert_eq!(r.extruding_moves, 2);
        assert!(!r.has_violations(), "{}", r.summary());
        assert!(r.max_observed_mm3_s < 1.0, "{}", r.max_observed_mm3_s);
    }

    #[test]
    fn a_purge_with_the_nozzle_still_is_flow() {
        // 50 mm at 5 mm/s: 12 mm³/s of real melt demand.
        let prog = "M83\nG1 E50 F300\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(8.0));
        assert_eq!(r.extruding_moves, 1);
        assert!((r.max_observed_mm3_s - 12.026).abs() < 0.01);
        assert!(r.has_violations());
        // The first un-retract of a file whose start macro ended retracted
        // looks the same, and is not: 0.8 mm at 30 mm/s is no melt demand.
        let r = analyze(
            "M83\nG1 E0.8 F1800\n",
            &Extruder::default(),
            &FlowCeiling::flat(8.0),
        );
        assert_eq!(r.extruding_moves, 0);
    }

    #[test]
    fn violation_span_reports_the_layer_range() {
        let prog = "G90\nM83\nG1 Z0.2 F600\nG1 X10 E0.2 F1200\nG1 Z0.4\nG1 X20 E2 F1200\nG1 Z0.6\nG1 X30 E2 F1200\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0));
        assert_eq!(r.violating_layer_range, Some((1, 2)));
        assert_eq!(r.violating_moves, 2);
    }

    #[test]
    fn temperature_curve_interpolates_and_clamps() {
        let c = FlowCeiling {
            flat_mm3_s: 8.0,
            curve: vec![(190.0, 6.0), (230.0, 12.0)],
        };
        assert!((c.at_temperature(180.0) - 6.0).abs() < 1e-9);
        assert!((c.at_temperature(210.0) - 9.0).abs() < 1e-9);
        assert!((c.at_temperature(250.0) - 12.0).abs() < 1e-9);
        assert!((FlowCeiling::flat(8.0).at_temperature(500.0) - 8.0).abs() < 1e-9);
    }

    #[test]
    fn temperature_schedule_follows_the_program() {
        let prog = "M104 S200\nG1 X1 F600\nM109 S240\nG1 X2\n";
        let s = temp_schedule(prog);
        assert_eq!(s.len(), 2);
        assert!((s[0].1 - 200.0).abs() < 1e-9);
        assert!(temp_at(&s, 0) == Some(200.0));
        assert!(temp_at(&s, s[1].0 + 1) == Some(240.0));
        assert_eq!(temp_at(&[], 0), None);
    }

    #[test]
    fn a_hot_section_gets_a_higher_ceiling() {
        // Same move, but the ceiling rises from 5 to 20 at 240 C mid-file.
        let curve = FlowCeiling {
            flat_mm3_s: 5.0,
            curve: vec![(200.0, 5.0), (240.0, 20.0)],
        };
        let cold = "M104 S200\nG90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let hot = "M104 S240\nG90\nG92 E0\nG1 X10 E2.5 F1200\n";
        assert!(analyze(cold, &Extruder::default(), &curve).has_violations());
        assert!(!analyze(hot, &Extruder::default(), &curve).has_violations());
    }

    #[test]
    fn a_printer_that_heats_in_a_macro_is_graded_at_the_sliced_temperature() {
        // No M104 anywhere: `PRINT_START` did the heating. The settings block
        // says 240, and that is the point on the curve to grade against.
        let curve = FlowCeiling {
            flat_mm3_s: 5.0,
            curve: vec![(200.0, 5.0), (240.0, 20.0)],
        };
        let prog = "PRINT_START EXTRUDER=240\nG90\nG92 E0\nG1 X10 E2.5 F1200\n";
        assert!(analyze(prog, &Extruder::default(), &curve).has_violations());
        assert!(!analyze_at(prog, &Extruder::default(), &curve, Some(240.0)).has_violations());
    }

    #[test]
    fn the_heater_going_off_at_the_end_is_not_a_printing_temperature() {
        let curve = FlowCeiling {
            flat_mm3_s: 5.0,
            curve: vec![(200.0, 5.0), (240.0, 20.0)],
        };
        let mut t = Tally::new(&curve, Some(240.0));
        t.command(&crate::parse_line("M104 S0").unwrap());
        assert_eq!(t.temp_c, Some(240.0));
    }

    #[test]
    fn over_a_ceiling_nobody_measured_is_not_a_fault_found() {
        let prog = "G90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0));
        let text = r.summary_against(false);
        assert!(
            text.contains("ASSUMED") && text.contains("not known"),
            "{text}"
        );
        assert!(!text.contains("fault"), "{text}");
        assert_eq!(r.summary(), r.summary_against(true));
    }

    #[test]
    fn summary_reads_as_a_diagnosis() {
        let prog = "G90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0));
        assert!(r.summary().contains("melt-limit fault"));
        let labelled = ";TYPE:Gap infill\nG90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let r = analyze(labelled, &Extruder::default(), &FlowCeiling::flat(5.0));
        assert_eq!(r.max_feature, Some(Feature::GapFill));
        assert!(r.summary().contains("in gap fill"), "{}", r.summary());
    }

    #[test]
    fn the_summary_counts_layers_from_one_and_prints_no_rust() {
        let prog = "G90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let text = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0)).summary();
        assert!(text.contains("at layer 1"), "{text}");
        assert!(text.contains("all in layer 1"), "{text}");
        assert!(!text.contains("Some("), "{text}");
        assert!(!text.contains("layer 0"), "{text}");
    }

    #[test]
    fn the_ceiling_named_is_the_one_in_force_where_the_move_is() {
        // 12 mm³/s at 200 °C: over the 10 the curve gives there, under the
        // flat 14. Naming the 14 would contradict the count.
        let curve = FlowCeiling {
            flat_mm3_s: 14.0,
            curve: vec![(200.0, 10.0), (280.0, 24.0)],
        };
        let prog = "M104 S200\nG90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let r = analyze(prog, &Extruder::default(), &curve);
        assert_eq!(r.violating_moves, 1);
        assert!((r.over_ceiling_mm3_s - 10.0).abs() < 1e-9, "{r:?}");
        assert!((r.over_mm3_s - 12.026).abs() < 0.01, "{r:?}");
        assert!(
            r.summary().contains("against 10.0 mm³/s"),
            "{}",
            r.summary()
        );
    }

    #[test]
    fn within_the_ceiling_names_the_ceiling_where_the_most_is_asked() {
        // 20 mm³/s at 280 °C, where the curve gives 24: within it, and not to
        // be held against the flat 14.
        let curve = FlowCeiling {
            flat_mm3_s: 14.0,
            curve: vec![(200.0, 10.0), (280.0, 24.0)],
        };
        let prog = "M104 S280\nG90\nG92 E0\nG1 X10 E2.5 F2000\n";
        let r = analyze(prog, &Extruder::default(), &curve);
        assert!(!r.has_violations(), "{}", r.summary());
        assert!(
            r.summary().contains("against 24.0 mm³/s"),
            "{}",
            r.summary()
        );
        assert!((r.ceiling_mm3_s - 24.0).abs() < 1e-9, "{r:?}");
        assert!(!r.ceiling_varies);
        // One slow line at 200 °C, then two at 280 °C: the ceiling to draw is
        // the one most of it is printed under, and the report says it varies.
        let two = "M104 S200\nG90\nG92 E0\nG1 X10 E0.5 F600\nM104 S280\nG1 X20 E3 F2000\nG1 X30 E5.5 F2000\n";
        let r = analyze(two, &Extruder::default(), &curve);
        assert!(r.ceiling_varies);
        assert!((r.ceiling_mm3_s - 24.0).abs() < 1e-9, "{r:?}");
        // A flat ceiling is what it was.
        let flat = analyze(two, &Extruder::default(), &FlowCeiling::flat(30.0));
        assert!((flat.ceiling_mm3_s - 30.0).abs() < 1e-9 && !flat.ceiling_varies);
        assert!(
            flat.summary().contains("against 30.0 mm³/s"),
            "{}",
            flat.summary()
        );
    }
}
