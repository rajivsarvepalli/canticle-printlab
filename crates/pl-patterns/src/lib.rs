//! Calibration artifacts that sweep a parameter **within one print**.
//!
//! This is what makes the loop affordable. The naive experiment is A/B: re-slice,
//! print, measure, repeat — each iteration costs a full print and each re-slice
//! adds a second uncontrolled variable. Instead, generate a file with N regions,
//! each laid down under a different setting, so one short print yields a whole
//! dose-response curve.
//!
//! Two ways to vary a setting across regions, in order of preference:
//!
//! * **Scale `E` in the generated G-code.** Emulates a flow multiplier per region
//!   with no runtime command at all, so the region's setting cannot leak into the
//!   next and no slicer is involved. Used by [`LineWidthStrip`].
//! * **Emit Klipper runtime commands** between regions: `SET_PRESSURE_ADVANCE`,
//!   `SET_RETRACTION`, `SET_VELOCITY_LIMIT`, `M106`. Requires a baseline to be
//!   restored afterwards; see [`Artifact::restore`].

use serde::Serialize;

/// Machine constants a pattern needs in order to emit sane extrusion.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Machine {
    /// Nominal nozzle orifice, mm.
    pub nozzle_mm: f64,
    /// Default layer height for patterns, mm.
    pub layer_height_mm: f64,
    /// Filament diameter, mm.
    pub filament_diameter_mm: f64,
    /// Where to park the head between regions, mm.
    pub park: [f64; 2],
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            nozzle_mm: 0.4,
            layer_height_mm: 0.2,
            filament_diameter_mm: 1.75,
            park: [5.0, 5.0],
        }
    }
}

impl Machine {
    /// Filament advance, mm, to lay down `length_mm` of a bead of the given
    /// width and height. `flow` multiplies the nominal cross-section, which is
    /// how a pattern emulates a flow change without touching the slicer.
    #[must_use]
    pub fn e_for(&self, length_mm: f64, width_mm: f64, height_mm: f64, flow: f64) -> f64 {
        let area_filament = std::f64::consts::PI * (self.filament_diameter_mm / 2.0).powi(2);
        if area_filament <= 0.0 {
            return 0.0;
        }
        length_mm * width_mm * height_mm * flow / area_filament
    }
}

/// What a pattern can tell the loop about itself, so a plan can be printed and
/// measured without the generator being present.
pub trait Artifact {
    /// Stable id, stored in the ledger, e.g. `line_width_strip@1`.
    fn id(&self) -> String;

    /// The metric this artifact measures — the one a hypothesis must predict.
    fn metric(&self) -> &'static str;

    /// One `ParameterPoint` per region.
    fn regions(&self) -> Vec<ParameterPoint>;

    /// Program body, in absolute XYZE, `G92 E0` already issued by [`gcode`].
    fn body(&self, m: &Machine, region: usize, value: f64) -> String;

    /// Runtime settings to emit before a region. Default: none.
    fn setup(&self, _value: f64) -> Vec<String> {
        Vec::new()
    }

    /// Commands restoring the baseline after the whole artifact. Emitted once,
    /// last, so a tuning change made mid-print cannot leak into the next print.
    fn restore(&self) -> Vec<String> {
        Vec::new()
    }
}

/// One swept setting and the region of bed that carries it.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ParameterPoint {
    /// The parameter value used for this region.
    pub value: f64,
    /// Bed origin of the region, mm.
    pub origin: [f64; 2],
}

/// Evenly spaced sweep values, the input to every pattern.
#[must_use]
pub fn linspace(from: f64, to: f64, n: usize) -> Vec<f64> {
    match n {
        0 => Vec::new(),
        1 => vec![from],
        n => (0..n)
            .map(|i| from + (to - from) * i as f64 / (n - 1) as f64)
            .collect(),
    }
}

/// A row of single beads, one per flow multiplier.
///
/// Measured: actual bead width in mm per region. That is a direct, absolute read
/// of extrusion multiplier, and its slope against flow is the calibration curve
/// for everything else. This is the cheapest useful measurement in the whole
/// system — about three minutes, no slicing, and it settles arguments about
/// under- versus over-extrusion that a photograph cannot.
#[derive(Debug, Clone)]
pub struct LineWidthStrip {
    /// Flow multipliers to lay down, one bead each.
    pub flows: Vec<f64>,
    /// Bead length, mm. Long enough to measure away from start/stop ooze.
    pub length_mm: f64,
    /// Spacing between beads, mm — must exceed the stringing reach.
    pub pitch_mm: f64,
    /// Nominal bead width the flow=1.0 bead should have, mm.
    pub nominal_width_mm: f64,
}

impl Default for LineWidthStrip {
    fn default() -> Self {
        Self {
            flows: linspace(0.90, 1.10, 5),
            length_mm: 40.0,
            pitch_mm: 8.0,
            nominal_width_mm: 0.4,
        }
    }
}

impl Artifact for LineWidthStrip {
    fn id(&self) -> String {
        "line_width_strip@1".into()
    }

    fn metric(&self) -> &'static str {
        "line_width_mm"
    }

    fn regions(&self) -> Vec<ParameterPoint> {
        self.flows
            .iter()
            .enumerate()
            .map(|(i, f)| ParameterPoint {
                value: *f,
                origin: [20.0, 40.0 + i as f64 * self.pitch_mm],
            })
            .collect()
    }

    fn body(&self, m: &Machine, region: usize, value: f64) -> String {
        let p = self.regions()[region];
        let e = m.e_for(
            self.length_mm,
            self.nominal_width_mm,
            m.layer_height_mm,
            value,
        );
        format!(
            "; region {region}: flow {value:.3} -> nominal width {:.3} mm\nG1 Z{:.3} F600\nG1 X{:.1} Y{:.1} F3000\nG1 Y{:.1} E{:.4} F1200\nG1 E-{:.3} F1800\n",
            self.nominal_width_mm * value,
            m.layer_height_mm,
            p.origin[0],
            p.origin[1],
            p.origin[1] + self.length_mm,
            e,
            m.e_for(1.0, self.nominal_width_mm, m.layer_height_mm, value),
        )
    }
}

/// A square whose corners are measured, swept over `pressure_advance`.
///
/// Measured: corner radius, and whether the corner bulges out (PA too high) or
/// pinches in (PA too low). Sweeping PA with `SET_PRESSURE_ADVANCE` is what the
/// official Klipper tower does for vertical bands; corners on a planar square
/// are easier to measure automatically than a bulge profile, which is the only
/// reason to prefer it.
#[derive(Debug, Clone)]
pub struct CornerGrid {
    /// PA values, one square each.
    pub advances: Vec<f64>,
    /// Square side, mm.
    pub side_mm: f64,
    /// Spacing between squares, mm.
    pub pitch_mm: f64,
    /// Perimeter speed, mm/s. Corners must be measured at a known speed.
    pub speed_mm_s: f64,
    /// Baseline PA to restore afterwards.
    pub baseline_advance: f64,
}

impl Default for CornerGrid {
    fn default() -> Self {
        Self {
            advances: linspace(0.0, 0.8, 5),
            side_mm: 20.0,
            pitch_mm: 30.0,
            speed_mm_s: 50.0,
            baseline_advance: 0.4,
        }
    }
}

impl Artifact for CornerGrid {
    fn id(&self) -> String {
        "corner_grid@1".into()
    }

    fn metric(&self) -> &'static str {
        "corner_radius_mm"
    }

    fn regions(&self) -> Vec<ParameterPoint> {
        self.advances
            .iter()
            .enumerate()
            .map(|(i, a)| ParameterPoint {
                value: *a,
                origin: [30.0 + i as f64 * self.pitch_mm, 30.0],
            })
            .collect()
    }

    fn setup(&self, value: f64) -> Vec<String> {
        vec![format!("SET_PRESSURE_ADVANCE ADVANCE={value:.3}")]
    }

    fn restore(&self) -> Vec<String> {
        vec![format!(
            "SET_PRESSURE_ADVANCE ADVANCE={:.3}",
            self.baseline_advance
        )]
    }

    fn body(&self, m: &Machine, region: usize, _value: f64) -> String {
        let p = self.regions()[region];
        let (x, y) = (p.origin[0], p.origin[1]);
        let (x1, y1) = (x + self.side_mm, y + self.side_mm);
        let side_e = m.e_for(self.side_mm, m.nozzle_mm, m.layer_height_mm, 1.0);
        let f = (self.speed_mm_s * 60.0) as i64;
        let z = m.layer_height_mm;
        format!(
            "; region {region}: square at ({x:.1}, {y:.1})\nG1 Z{z:.3} F600\nG1 X{x:.1} Y{y:.1} F3000\nG1 X{x1:.1} Y{y:.1} E{side_e:.4} F{f}\nG1 X{x1:.1} Y{y1:.1} E{side_e:.4} F{f}\nG1 X{x:.1} Y{y1:.1} E{side_e:.4} F{f}\nG1 X{x:.1} Y{y:.1} E{side_e:.4} F{f}\nG1 E-0.4 F1800\n",
        )
    }
}

/// Wrap a pattern's regions into a complete, printable program.
///
/// The prologue is deliberately minimal and Klipper-flavoured: a real run starts
/// from the printer's own `PRINT_START` macro so bed mesh, z-tilt and soak time
/// are identical to production prints. A pattern measured under a different
/// warm-up than the parts will tune the wrong thing.
#[must_use]
pub fn gcode<A: Artifact + ?Sized>(a: &A, m: &Machine, header_lines: &[&str]) -> String {
    let mut out = String::new();
    out.push_str(&format!("; generated by printlab {}", a.id()));
    out.push_str("\n; do not edit by hand; regenerate\n");
    for h in header_lines {
        out.push_str(h);
        out.push('\n');
    }
    out.push_str("G90\nM83\nG92 E0\n");
    for (i, r) in a.regions().iter().enumerate() {
        for s in a.setup(r.value) {
            out.push_str(&s);
            out.push('\n');
        }
        out.push_str(&a.body(m, i, r.value));
    }
    for s in a.restore() {
        out.push_str(&s);
        out.push('\n');
    }
    out.push_str(&format!(
        "G1 X{:.1} Y{:.1} F3000\nM104 S0\nM140 S0\n",
        m.park[0], m.park[1]
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linspace_includes_both_ends() {
        assert_eq!(linspace(0.0, 1.0, 3), vec![0.0, 0.5, 1.0]);
        assert_eq!(linspace(0.9, 1.1, 1), vec![0.9]);
        assert!(linspace(0.0, 1.0, 0).is_empty());
    }

    #[test]
    fn extrusion_depths_scale_with_the_requested_width_and_flow() {
        let m = Machine::default();
        let base = m.e_for(40.0, 0.4, 0.2, 1.0);
        assert!(
            (base - (40.0 * 0.4 * 0.2 / (std::f64::consts::PI * 0.875_f64.powi(2)))).abs() < 1e-12
        );
        assert!((m.e_for(40.0, 0.4, 0.2, 2.0) - 2.0 * base).abs() < 1e-12);
        assert!(m.e_for(40.0, 0.4, 0.2, 1.0) > 0.0);
    }

    #[test]
    fn line_width_strip_emits_one_bead_per_flow_and_scales_extrusion() {
        let m = Machine::default();
        let a = LineWidthStrip::default();
        let prog = gcode(&a, &m, &[]);
        assert_eq!(prog.matches("; region ").count(), a.regions().len());
        let e_low = extract_first_e(&prog, 0).expect("first bead");
        let e_high = extract_first_e(&prog, a.regions().len() - 1).expect("last bead");
        assert!(e_high > e_low * 1.15, "{e_low} vs {e_high}");
        assert!(prog.starts_with("; generated by printlab line_width_strip@1"));
        assert!(prog.ends_with("M140 S0\n"));
    }

    #[test]
    fn corner_grid_sets_pa_per_region_and_restores_the_baseline() {
        let m = Machine::default();
        let a = CornerGrid {
            advances: vec![0.0, 0.4, 0.8],
            baseline_advance: 0.32,
            ..Default::default()
        };
        let prog = gcode(&a, &m, &[]);
        assert!(prog.contains("SET_PRESSURE_ADVANCE ADVANCE=0.000"));
        assert!(prog.contains("SET_PRESSURE_ADVANCE ADVANCE=0.800"));
        assert!(prog.contains("SET_PRESSURE_ADVANCE ADVANCE=0.320"));
        // The restore must come last, after every region.
        assert!(prog.rfind("ADVANCE=0.320").unwrap() > prog.rfind("ADVANCE=0.800").unwrap());
    }

    #[test]
    fn generated_programs_parse_back_through_the_gcode_interpreter() {
        // If pl-gcode cannot read our own output, the loop cannot measure it.
        let m = Machine::default();
        let prog = gcode(&LineWidthStrip::default(), &m, &["G28", "M190 S80"]);
        let cmds: Vec<_> = prog.lines().filter_map(pl_gcode::parse_line).collect();
        assert!(cmds.iter().any(|c| c.op == "G28"));
        assert!(cmds.iter().any(|c| c.op == "G90" && c.args.is_empty()));
        let mut extruding = 0;
        pl_gcode::moves(&prog, |mv| {
            if mv.extruding() {
                extruding += 1;
            }
        });
        assert_eq!(extruding, LineWidthStrip::default().regions().len());
    }

    fn extract_first_e(prog: &str, region: usize) -> Option<f64> {
        let marker = format!("; region {region}:");
        let start = prog.find(&marker)?;
        prog[start..]
            .lines()
            .find(|l| l.starts_with("G1 Y") && l.contains("E"))?
            .split_whitespace()
            .find_map(|t| t.strip_prefix('E'))?
            .parse()
            .ok()
    }

    #[test]
    fn zero_area_filament_does_not_divide_by_zero() {
        let m = Machine {
            filament_diameter_mm: 0.0,
            ..Default::default()
        };
        assert_eq!(m.e_for(10.0, 0.4, 0.2, 1.0), 0.0);
    }
}
