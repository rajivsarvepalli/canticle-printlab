//! What the slicer wrote into the file besides motion.
//!
//! A sliced program carries two things a diagnosis needs and a motion parser
//! throws away. The first is the **feature of every line** (`;TYPE:Outer wall`),
//! which is what turns "a fast move at layer 40" into "the infill under the top
//! skin". The second is the **settings the file was sliced with**, written out
//! in full at the end (`; nozzle_temperature = 280`), which is the only honest
//! source for the "now" half of "change this from X to Y". A model asked for the
//! current value of a setting it was never shown will supply one anyway.

use serde::Serialize;
use std::collections::BTreeMap;

/// What a line of plastic is for, as the slicer labelled it.
///
/// Names differ between OrcaSlicer, Bambu Studio, PrusaSlicer and Cura; the
/// kinds do not, so they are folded into one vocabulary here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// No label seen yet, or a label this crate does not know.
    Unknown,
    /// The wall you see.
    OuterWall,
    /// Walls behind the outer one.
    InnerWall,
    /// A wall printed over thin air at an overhang.
    OverhangWall,
    /// The sparse pattern inside the part.
    SparseInfill,
    /// Solid layers inside the part, including the ones under a top surface.
    SolidInfill,
    /// The top skin.
    TopSurface,
    /// The bottom skin.
    BottomSurface,
    /// A bridge the slicer planned as one, with bridge flow and fan.
    Bridge,
    /// A solid layer laid across sparse infill.
    InternalBridge,
    /// Filler squeezed between walls that do not quite meet.
    GapFill,
    /// Skirt.
    Skirt,
    /// Brim.
    Brim,
    /// Support body.
    Support,
    /// The support layers that touch the part.
    SupportInterface,
    /// Prime or wipe tower.
    PrimeTower,
    /// Ironing passes.
    Ironing,
    /// Start, end and user G-code.
    Custom,
}

impl Feature {
    /// Read a `;TYPE:` label from any of the common slicers.
    #[must_use]
    pub fn parse(label: &str) -> Self {
        let key: String = label
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match key.as_str() {
            "outerwall" | "externalperimeter" | "wallouter" => Self::OuterWall,
            "innerwall" | "perimeter" | "wallinner" => Self::InnerWall,
            "overhangwall" | "overhangperimeter" => Self::OverhangWall,
            "sparseinfill" | "internalinfill" | "fill" => Self::SparseInfill,
            "internalsolidinfill" | "solidinfill" => Self::SolidInfill,
            "topsurface" | "topsolidinfill" | "skin" => Self::TopSurface,
            "bottomsurface" => Self::BottomSurface,
            "bridge" | "bridgeinfill" => Self::Bridge,
            "internalbridge" => Self::InternalBridge,
            "gapinfill" | "gapfill" => Self::GapFill,
            "skirt" => Self::Skirt,
            "brim" | "skirtbrim" => Self::Brim,
            "support" | "supportmaterial" | "supporttransition" => Self::Support,
            "supportinterface" | "supportmaterialinterface" => Self::SupportInterface,
            "primetower" | "wipetower" => Self::PrimeTower,
            "ironing" => Self::Ironing,
            "custom" => Self::Custom,
            _ => Self::Unknown,
        }
    }

    /// The name OrcaSlicer shows for it.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unlabelled",
            Self::OuterWall => "Outer wall",
            Self::InnerWall => "Inner wall",
            Self::OverhangWall => "Overhang wall",
            Self::SparseInfill => "Sparse infill",
            Self::SolidInfill => "Internal solid infill",
            Self::TopSurface => "Top surface",
            Self::BottomSurface => "Bottom surface",
            Self::Bridge => "Bridge",
            Self::InternalBridge => "Internal bridge",
            Self::GapFill => "Gap fill",
            Self::Skirt => "Skirt",
            Self::Brim => "Brim",
            Self::Support => "Support",
            Self::SupportInterface => "Support interface",
            Self::PrimeTower => "Prime tower",
            Self::Ironing => "Ironing",
            Self::Custom => "Custom G-code",
        }
    }

    /// The wall a person looks at: where a blob or a string shows.
    #[must_use]
    pub fn is_visible_wall(self) -> bool {
        matches!(self, Self::OuterWall | Self::OverhangWall)
    }

    /// A solid line that is meant to rest on the layer below it.
    #[must_use]
    pub fn rests_on_the_layer_below(self) -> bool {
        matches!(self, Self::SolidInfill | Self::TopSurface)
    }

    /// A line the slicer planned to span a gap.
    #[must_use]
    pub fn is_bridge(self) -> bool {
        matches!(self, Self::Bridge | Self::InternalBridge)
    }

    /// Plastic that is part of the model, as opposed to scaffolding around it.
    #[must_use]
    pub fn is_part(self) -> bool {
        !matches!(
            self,
            Self::Skirt
                | Self::Brim
                | Self::Support
                | Self::SupportInterface
                | Self::PrimeTower
                | Self::Custom
        )
    }
}

/// Longest setting value kept. Start G-code and thumbnails are longer; no
/// setting a diagnosis reads is.
const MAX_VALUE: usize = 240;
/// Most settings kept from one file. OrcaSlicer writes about 750.
const MAX_SETTINGS: usize = 4000;

/// What the slicer says about its own output, in the comments around the
/// program.
///
/// It is the one independent account of the file there is, which is what
/// [`crate::check`] holds this crate's own counts against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Declared {
    /// Layers: `; total layer number: 80`, `; total layers count = 80`, or
    /// Cura's `;LAYER_COUNT:80`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layers: Option<usize>,
    /// Filament, mm, summed over extruders: `; filament used [mm] = 5867.83`,
    /// or Cura's `;Filament used: 5.86783m`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filament_mm: Option<f64>,
}

impl Declared {
    /// Take what one comment says, if it says either of these.
    fn take(&mut self, comment: &str) {
        // Almost no comment is one of these; do not lower-case all of them.
        if comment.len() > 96
            || !matches!(
                comment.as_bytes().first(),
                Some(b't' | b'T' | b'f' | b'F' | b'l' | b'L')
            )
        {
            return;
        }
        let text = comment.to_ascii_lowercase();
        if let Some(rest) = text
            .strip_prefix("total layer number:")
            .or_else(|| text.strip_prefix("total layers count ="))
            .or_else(|| text.strip_prefix("layer_count:"))
        {
            if let Ok(n) = rest.trim().parse::<usize>() {
                self.layers = Some(n);
            }
        } else if let Some(rest) = text.strip_prefix("filament used [mm] =") {
            let total: f64 = rest
                .split(',')
                .filter_map(|v| v.trim().parse::<f64>().ok())
                .sum();
            if total > 0.0 {
                self.filament_mm = Some(total);
            }
        } else if let Some(rest) = text.strip_prefix("filament used:") {
            let metres: f64 = rest
                .split(',')
                .filter_map(|v| v.trim().strip_suffix('m')?.trim().parse::<f64>().ok())
                .sum();
            if metres > 0.0 {
                self.filament_mm = Some(metres * 1000.0);
            }
        }
    }
}

/// The slicer's own account of the file: who made it and with which settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SlicerInfo {
    /// The `; generated by …` line, when there is one.
    pub generator: Option<String>,
    /// `key = value` pairs from the settings block, verbatim.
    pub settings: BTreeMap<String, String>,
    /// How many layers and how much filament the slicer says it made.
    pub declared: Declared,
}

impl SlicerInfo {
    /// Read the settings a slicer appended to a program.
    ///
    /// OrcaSlicer, Bambu Studio, PrusaSlicer and SuperSlicer all write one
    /// `; key = value` comment per setting. Only keys that are a single
    /// identifier are taken, which is what separates a setting from a sentence
    /// (`; estimated printing time (normal mode) = 27m 10s`).
    #[must_use]
    pub fn read(program: &str) -> Self {
        let mut out = Self::default();
        for line in program.lines() {
            let Some(rest) = line.strip_prefix(';') else {
                continue;
            };
            let rest = rest.trim_start();
            out.declared.take(rest);
            if out.generator.is_none() {
                if let Some(g) = rest.strip_prefix("generated by ") {
                    out.generator = Some(g.trim().chars().take(MAX_VALUE).collect());
                    continue;
                }
            }
            let Some((key, value)) = rest.split_once(" = ").or_else(|| {
                // An empty value is written as `; key = ` and trimmed by editors.
                rest.strip_suffix(" =").map(|k| (k, ""))
            }) else {
                continue;
            };
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                continue;
            }
            if out.settings.len() >= MAX_SETTINGS && !out.settings.contains_key(key) {
                continue;
            }
            let value = value.trim();
            if value.len() > MAX_VALUE {
                continue;
            }
            out.settings.insert(key.to_string(), value.to_string());
        }
        out
    }

    /// True when the file carried no settings at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.settings.is_empty()
    }

    /// A setting as written, with surrounding quotes removed.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.settings
            .get(key)
            .map(|v| v.trim().trim_matches('"'))
            .filter(|v| !v.is_empty())
    }

    /// A numeric setting. Multi-extruder files write `280,280`; the first
    /// extruder is taken. A percentage is not a number here: see [`Self::percent`].
    #[must_use]
    pub fn number(&self, key: &str) -> Option<f64> {
        let raw = self.get(key)?;
        let first = raw.split([',', ';']).next()?.trim();
        if first.ends_with('%') {
            return None;
        }
        first.parse().ok()
    }

    /// A setting written as a percentage, as a fraction: `110%` → `1.1`.
    #[must_use]
    pub fn percent(&self, key: &str) -> Option<f64> {
        let raw = self.get(key)?;
        let first = raw.split([',', ';']).next()?.trim();
        first
            .strip_suffix('%')
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|v| v / 100.0)
    }

    /// An on/off setting.
    #[must_use]
    pub fn flag(&self, key: &str) -> Option<bool> {
        match self.get(key)?.split(',').next()?.trim() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        }
    }

    /// A width that may be written in millimetres or as a share of the nozzle.
    #[must_use]
    pub fn width_mm(&self, key: &str) -> Option<f64> {
        if let Some(mm) = self.number(key) {
            return (mm > 0.0).then_some(mm);
        }
        let nozzle = self.number("nozzle_diameter")?;
        self.percent(key).map(|p| p * nozzle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAIL: &str = "\
; generated by OrcaSlicer 2.5.0 on 2026-12-21 at 13:57:54
G1 X10 E1 F600
; EXECUTABLE_BLOCK_END

; filament used [mm] = 5867.83
; estimated printing time (normal mode) = 27m 10s
; CONFIG_BLOCK_START
; nozzle_temperature = 280
; nozzle_temperature_range_high = 280
; filament_max_volumetric_speed = 65
; filament_settings_id = \"ERYONE ASA-CF Black\"
; sparse_infill_density = 15%
; sparse_infill_pattern = lightning
; line_width = 110%
; nozzle_diameter = 0.6
; enable_pressure_advance = 1
; bed_custom_model = 
; machine_start_gcode = PRINT_START EXTRUDER=[nozzle_temperature_initial_layer]
; CONFIG_BLOCK_END
";

    #[test]
    fn the_slicers_own_totals_are_read_in_each_dialect() {
        let orca =
            SlicerInfo::read("; total layer number: 80\nG1 X1\n; filament used [mm] = 5867.83\n");
        assert_eq!(orca.declared.layers, Some(80));
        assert_eq!(orca.declared.filament_mm, Some(5867.83));
        // The footer repeats the layer count in other words.
        assert_eq!(
            SlicerInfo::read("; total layers count = 80\n")
                .declared
                .layers,
            Some(80)
        );
        // Two extruders: the print used both.
        let two = SlicerInfo::read("; filament used [mm] = 1200.5, 300.25\n");
        assert_eq!(two.declared.filament_mm, Some(1500.75));
        let cura = SlicerInfo::read(";LAYER_COUNT:120\n;Filament used: 1.95m, 0.05m\n");
        assert_eq!(cura.declared.layers, Some(120));
        assert!((cura.declared.filament_mm.unwrap() - 2000.0).abs() < 1e-9);
        // The other units of the same total are not the length.
        let other =
            SlicerInfo::read("; filament used [g] = 16.51\n; filament used [cm3] = 14.11\n");
        assert_eq!(other.declared, Declared::default());
        assert_eq!(SlicerInfo::read(TAIL).declared.filament_mm, Some(5867.83));
        assert!(
            SlicerInfo::read(TAIL)
                .settings
                .keys()
                .all(|k| !k.contains("filament used")),
            "a total is not a setting"
        );
    }

    #[test]
    fn settings_are_read_and_sentences_are_not() {
        let s = SlicerInfo::read(TAIL);
        assert_eq!(
            s.generator.as_deref(),
            Some("OrcaSlicer 2.5.0 on 2026-12-21 at 13:57:54")
        );
        assert_eq!(s.number("nozzle_temperature"), Some(280.0));
        assert_eq!(s.number("filament_max_volumetric_speed"), Some(65.0));
        assert_eq!(s.get("sparse_infill_pattern"), Some("lightning"));
        assert_eq!(s.get("filament_settings_id"), Some("ERYONE ASA-CF Black"));
        assert_eq!(s.flag("enable_pressure_advance"), Some(true));
        assert!(
            !s.settings.keys().any(|k| k.contains(' ')),
            "a sentence was taken for a setting: {:?}",
            s.settings.keys().collect::<Vec<_>>()
        );
        assert_eq!(s.get("bed_custom_model"), None, "empty is absent");
    }

    #[test]
    fn percentages_and_widths_keep_their_meaning() {
        let s = SlicerInfo::read(TAIL);
        assert_eq!(s.number("sparse_infill_density"), None);
        assert_eq!(s.percent("sparse_infill_density"), Some(0.15));
        let w = s.width_mm("line_width").unwrap();
        assert!((w - 0.66).abs() < 1e-9, "110% of a 0.6 mm nozzle: {w}");
    }

    #[test]
    fn a_file_with_no_settings_says_so() {
        let s = SlicerInfo::read("G28\nG1 X10 F600\n; just a note\n");
        assert!(s.is_empty());
        assert_eq!(s.generator, None);
        assert_eq!(s.number("nozzle_temperature"), None);
    }

    #[test]
    fn multi_extruder_values_take_the_first_extruder() {
        let s = SlicerInfo::read("; nozzle_temperature = 220,245\n; wipe = 1,0\n");
        assert_eq!(s.number("nozzle_temperature"), Some(220.0));
        assert_eq!(s.flag("wipe"), Some(true));
    }

    #[test]
    fn feature_labels_from_four_slicers_land_on_one_vocabulary() {
        for (label, want) in [
            ("Outer wall", Feature::OuterWall),
            ("External perimeter", Feature::OuterWall),
            ("WALL-OUTER", Feature::OuterWall),
            ("Inner wall", Feature::InnerWall),
            ("Perimeter", Feature::InnerWall),
            ("Internal solid infill", Feature::SolidInfill),
            ("Solid infill", Feature::SolidInfill),
            ("Internal Bridge", Feature::InternalBridge),
            ("Bridge infill", Feature::Bridge),
            ("Gap infill", Feature::GapFill),
            ("Gap fill", Feature::GapFill),
            ("Top surface", Feature::TopSurface),
            ("Top solid infill", Feature::TopSurface),
            ("Sparse infill", Feature::SparseInfill),
            ("FILL", Feature::SparseInfill),
            ("Skirt/Brim", Feature::Brim),
            ("Wipe tower", Feature::PrimeTower),
            ("Something new", Feature::Unknown),
        ] {
            assert_eq!(Feature::parse(label), want, "{label}");
        }
        assert!(Feature::OuterWall.is_visible_wall());
        assert!(Feature::SolidInfill.rests_on_the_layer_below());
        assert!(!Feature::InternalBridge.rests_on_the_layer_below());
        assert!(Feature::InternalBridge.is_bridge());
        assert!(!Feature::Support.is_part());
    }
}
