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

use serde::Serialize;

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
    /// Baseline ceiling in force where no temperature is known, mm³/s.
    pub ceiling_mm3_s: f64,
    /// Highest flow requested anywhere, mm³/s.
    pub max_observed_mm3_s: f64,
    /// Layer of the highest request.
    pub max_layer: usize,
    /// Byte offset of the request, so the controller can quote the source line.
    pub max_byte: usize,
    /// Moves whose flow exceeded the ceiling.
    pub violating_moves: usize,
    /// Total extruding moves considered.
    pub extruding_moves: usize,
    /// First and last layer containing a violation, if any.
    pub violating_layer_range: Option<(usize, usize)>,
    /// Fraction of moves that exceeded the ceiling.
    pub violation_rate: f64,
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
        if !self.has_violations() {
            return format!(
                "flow within ceiling: max {:.1} mm³/s against {:.1} mm³/s over {} extruding moves",
                self.max_observed_mm3_s, self.ceiling_mm3_s, self.extruding_moves
            );
        }
        format!(
            "{} moves ({}%) exceed the {:.1} mm³/s baseline ceiling, worst {:.1} mm³/s at layer {} (byte {}), spanning layers {:?} — this is a melt-limit fault, not a mechanical one",
            self.violating_moves,
            (self.violation_rate * 100.0).round(),
            self.ceiling_mm3_s,
            self.max_observed_mm3_s,
            self.max_layer,
            self.max_byte,
            self.violating_layer_range,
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
    let mut byte = 0usize;
    for line in program.split_inclusive('\n') {
        if let Some(cmd) = crate::parse_line(line) {
            if matches!(cmd.op.as_str(), "M104" | "M109") {
                if let Some(s) = cmd.get('S') {
                    out.push((byte, s));
                }
            }
        }
        byte += line.len();
    }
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

/// Fold a program into a [`FlowReport`].
///
/// Move time is taken from the XY path length and feedrate, which is what
/// Klipper limits on; a move with no XY component is timed on its `E` distance.
/// With a multi-point [`FlowCeiling::curve`], the ceiling in force is looked up
/// per move from the temperature schedule.
#[must_use]
pub fn analyze(program: &str, extruder: &Extruder, ceiling: &FlowCeiling) -> FlowReport {
    let area = extruder.cross_section_mm2();
    let schedule = temp_schedule(program);
    let mut max = 0.0f64;
    let mut max_layer = 0;
    let mut max_byte = 0;
    let mut violations = 0usize;
    let mut extruding = 0usize;
    let mut first_bad: Option<usize> = None;
    let mut last_bad: Option<usize> = None;

    crate::moves(program, |m| {
        if !m.extruding() {
            return;
        }
        let ceiling_now = match temp_at(&schedule, m.byte) {
            Some(t) => ceiling.at_temperature(t),
            None => ceiling.flat_mm3_s,
        };
        let distance = if m.xy_mm > 1e-9 {
            m.xy_mm
        } else {
            m.e_mm.abs()
        };
        if m.feedrate_mm_s <= 1e-9 || distance <= 1e-9 {
            return;
        }
        let seconds = distance / m.feedrate_mm_s;
        let flow = area * m.e_mm / seconds;
        extruding += 1;
        if flow > max {
            max = flow;
            max_layer = m.layer;
            max_byte = m.byte;
        }
        if flow > ceiling_now {
            violations += 1;
            first_bad = Some(first_bad.map_or(m.layer, |l| l.min(m.layer)));
            last_bad = Some(last_bad.map_or(m.layer, |l| l.max(m.layer)));
        }
    });

    FlowReport {
        ceiling_mm3_s: ceiling.flat_mm3_s,
        max_observed_mm3_s: max,
        max_layer,
        max_byte,
        violating_moves: violations,
        extruding_moves: extruding,
        violating_layer_range: match (first_bad, last_bad) {
            (Some(a), Some(b)) => Some((a, b)),
            _ => None,
        },
        violation_rate: if extruding == 0 {
            0.0
        } else {
            violations as f64 / extruding as f64
        },
    }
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
    fn summary_reads_as_a_diagnosis() {
        let prog = "G90\nG92 E0\nG1 X10 E2.5 F1200\n";
        let r = analyze(prog, &Extruder::default(), &FlowCeiling::flat(5.0));
        assert!(r.summary().contains("melt-limit fault"));
    }
}
