//! The few kilobytes a model should read instead of the G-code file.
//!
//! Everything here is a fold over [`crate::moves`]. Add a statistic by adding a
//! field and a line in the fold — never by re-parsing.

use serde::Serialize;

use crate::flow::{self, Extruder, FlowCeiling, FlowReport};

/// Per-layer aggregates, the resolution at which defects are localized.
#[derive(Debug, Clone, Serialize)]
pub struct LayerStats {
    /// Zero-based layer index.
    pub layer: usize,
    /// Z height at the start of the layer, mm.
    pub z_mm: f64,
    /// Byte offset of this layer's first move, for quoting the source.
    pub gcode_byte_start: usize,
    /// Total path length, mm.
    pub path_mm: f64,
    /// Length deposited on external perimeters is not separable without slicing
    /// metadata; this is the extruding length, which is the honest proxy.
    pub extruding_mm: f64,
    /// Peak volumetric flow requested in this layer, mm³/s.
    pub max_flow_mm3_s: f64,
    /// Retractions issued during this layer.
    pub retractions: usize,
    /// Travel moves longer than [`LayerStats::LONG_TRAVEL_MM`] — the ones that
    /// leave a string if retraction and wiping are wrong.
    pub long_travels: usize,
}

impl LayerStats {
    /// Travels above this length are the ones that visibly string.
    pub const LONG_TRAVEL_MM: f64 = 15.0;
}

/// The full feature record. Serialized as `features.json` next to the images.
#[derive(Debug, Clone, Serialize)]
pub struct Features {
    /// Number of lines in the source, as a sanity check on the parse.
    pub lines: usize,
    /// Distinct layers seen.
    pub layers: usize,
    /// Z extent, mm.
    pub height_mm: f64,
    /// Total filament consumed, mm.
    pub filament_mm: f64,
    /// Estimated print duration from the motion alone, minutes. Klipper's own
    /// estimate is better (it knows accelerations); this is the floor.
    pub min_minutes: f64,
    /// Per-layer statistics.
    pub layer_stats: Vec<LayerStats>,
    /// Retraction events.
    pub retractions: usize,
    /// Median travel-move length, mm.
    pub median_travel_mm: f64,
    /// The melt-limit check. Present whenever a ceiling was supplied.
    pub flow: Option<FlowReport>,
    /// Runtime commands that override the slicer, in source order.
    pub firmware_overrides: Vec<String>,
}

impl Features {
    /// Serialize to pretty JSON — this is the artifact the LLM is given.
    ///
    /// If this ever exceeds ~30 KB, drop `layer_stats` to a summary plus the
    /// layers near a defect rather than truncating the whole thing.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|e| format!("{{\"error\":{e:?}}}"))
    }
}

/// Analyze a program. `ceiling` is optional so the same call works before the
/// printer's melt curve has been measured.
#[must_use]
pub fn analyze(program: &str, extruder: &Extruder, ceiling: Option<&FlowCeiling>) -> Features {
    let mut layers: Vec<LayerStats> = Vec::new();
    let mut filament = 0.0f64;
    let mut seconds = 0.0f64;
    let mut travels: Vec<f64> = Vec::new();
    let mut retractions = 0usize;
    let mut height = 0.0f64;

    crate::moves(program, |m| {
        height = height.max(m.z_mm);
        if m.e_mm > 0.0 {
            filament += m.e_mm;
        }
        let distance = if m.xy_mm > 1e-9 {
            m.xy_mm
        } else {
            m.e_mm.abs()
        };
        if m.feedrate_mm_s > 1e-9 {
            seconds += distance / m.feedrate_mm_s;
        }
        if m.retraction() {
            retractions += 1;
        }

        let flow = if m.extruding() && m.xy_mm > 1e-9 && m.feedrate_mm_s > 1e-9 {
            extruder.cross_section_mm2() * m.e_mm / (m.xy_mm / m.feedrate_mm_s)
        } else {
            0.0
        };

        if layers.last().is_none_or(|l| l.layer != m.layer) {
            layers.push(LayerStats {
                layer: m.layer,
                z_mm: m.z_mm,
                gcode_byte_start: m.byte,
                path_mm: 0.0,
                extruding_mm: 0.0,
                max_flow_mm3_s: 0.0,
                retractions: 0,
                long_travels: 0,
            });
        }
        let l = layers.last_mut().expect("just pushed");
        l.path_mm += m.xy_mm;
        if m.extruding() {
            l.extruding_mm += m.xy_mm;
            l.max_flow_mm3_s = l.max_flow_mm3_s.max(flow);
        }
        if m.retraction() {
            l.retractions += 1;
        }
        if m.travel() {
            travels.push(m.xy_mm);
            if m.xy_mm > LayerStats::LONG_TRAVEL_MM {
                l.long_travels += 1;
            }
        }
    });

    travels.sort_by(f64::total_cmp);
    let median_travel_mm = match travels.len() {
        0 => 0.0,
        n if n % 2 == 1 => travels[n / 2],
        n => (travels[n / 2 - 1] + travels[n / 2]) / 2.0,
    };

    let firmware_overrides = crate::firmware_commands(program)
        .into_iter()
        .map(|c| c.raw)
        .take(64)
        .collect();

    Features {
        lines: program.lines().count(),
        layers: layers.len(),
        height_mm: height,
        filament_mm: filament,
        min_minutes: seconds / 60.0,
        layer_stats: layers,
        retractions,
        median_travel_mm,
        flow: ceiling.map(|c| flow::analyze(program, extruder, c)),
        firmware_overrides,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "G90\nG92 E0\nM104 S210\nG1 Z0.2 F1200\nG1 X10 E1 F1200\nG1 X40\nG1 Z0.4 F1200\nG1 X10 E3 F1200\nG1 E-0.5\n";

    #[test]
    fn counts_layers_and_filament() {
        let f = analyze(SAMPLE, &Extruder::default(), None);
        assert_eq!(f.layers, 2);
        // Absolute E: the moves ask for E=1.0 then E=3.0, so 3 mm of filament total.
        assert!((f.filament_mm - 3.0).abs() < 1e-9, "{}", f.filament_mm);
        assert_eq!(f.height_mm, 0.4);
        assert_eq!(f.retractions, 1);
        assert_eq!(f.layer_stats[0].long_travels, 1);
    }

    #[test]
    fn flow_is_reported_per_layer_when_a_ceiling_is_given() {
        let f = analyze(SAMPLE, &Extruder::default(), Some(&FlowCeiling::flat(3.0)));
        let flow = f.flow.expect("ceiling supplied");
        assert!(flow.has_violations());
        assert!(f.layer_stats.iter().any(|l| l.max_flow_mm3_s > 0.0));
    }

    #[test]
    fn json_is_small_enough_to_send_to_a_model() {
        let f = analyze(SAMPLE, &Extruder::default(), Some(&FlowCeiling::flat(3.0)));
        let json = f.to_json();
        assert!(json.len() < 4096, "{} bytes", json.len());
        assert!(json.contains("\"max_flow_mm3_s\""));
    }

    #[test]
    fn median_travel_ignores_extruding_moves() {
        let prog = "G90\nG92 E0\nG1 X10 E1 F600\nG1 X30\nG1 X50\n";
        let f = analyze(prog, &Extruder::default(), None);
        assert!((f.median_travel_mm - 20.0).abs() < 1e-9);
    }

    #[test]
    fn empty_program_does_not_panic() {
        let f = analyze("", &Extruder::default(), Some(&FlowCeiling::flat(3.0)));
        assert_eq!(f.layers, 0);
        assert_eq!(f.median_travel_mm, 0.0);
        assert!(!f.flow.unwrap().has_violations());
    }
}
