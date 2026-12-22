//! The analyzer, held against the slicer.
//!
//! A parser that misreads a file does not know that it has. It reports 14,950
//! layers for an 80-layer print with the same confidence as it reports 80, and
//! everything built on the count inherits the mistake.
//!
//! The slicer wrote the file, and it says in the file's comments how many
//! layers it made and how much filament it used. That is an independent account
//! of the same program, so this crate's own counts are compared with it on
//! every file that carries one. Where they agree, the other numbers have a
//! reason to be believed. Where they do not, the report says so first, because
//! nothing after it can be trusted for that file.

use crate::features::Features;
use crate::slicer::Declared;
use serde::Serialize;

/// Layers may differ by this many: slicers do not agree on whether a raft's
/// first layer is one.
const LAYER_SLACK: f64 = 1.0;
/// Filament may differ by this fraction either way, plus [`FILAMENT_SLACK_MM`]:
/// rounding, and the retraction still pending when the file ends.
const FILAMENT_SLACK: f64 = 0.02;
/// See [`FILAMENT_SLACK`], mm.
const FILAMENT_SLACK_MM: f64 = 5.0;

/// One of this crate's counts beside the slicer's own.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Compared {
    /// What this crate counted.
    pub counted: f64,
    /// What the slicer wrote in the file.
    pub slicer: f64,
    /// Whether the two agree, within what a purge line or rounding explains.
    pub agrees: bool,
}

/// The comparisons a file allowed. Empty when the slicer said nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Check {
    /// Layers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layers: Option<Compared>,
    /// Filament, mm.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filament_mm: Option<Compared>,
    /// Filament laid before the first layer that the slicer's total leaves
    /// out, mm, when that is what made the two agree. Cura counts only what
    /// it sliced; a purge line in the start G-code is extra.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purge_mm: Option<f64>,
}

impl Check {
    /// Compare what was counted with what the slicer declared.
    #[must_use]
    pub fn of(features: &Features, declared: &Declared) -> Self {
        let layers = declared.layers.map(|n| {
            let (counted, slicer) = (features.layers as f64, n as f64);
            Compared {
                counted,
                slicer,
                agrees: (counted - slicer).abs() <= LAYER_SLACK,
            }
        });
        let mut purge_mm = None;
        let filament_mm = declared.filament_mm.map(|slicer| {
            let counted = features.filament_mm;
            let near = |mm: f64| (mm - slicer).abs() <= slicer * FILAMENT_SLACK + FILAMENT_SLACK_MM;
            // The only excess allowed for is what was laid before the first
            // layer began. A fixed allowance would let a short print pass with
            // a count half again too high.
            let before = features.filament_before_first_layer_mm;
            let agrees = near(counted) || (before > 0.0 && near(counted - before));
            if agrees && !near(counted) {
                purge_mm = Some(before);
            }
            Compared {
                counted,
                slicer,
                agrees,
            }
        });
        Self {
            layers,
            filament_mm,
            purge_mm,
        }
    }

    /// True when the file gave something to compare with.
    #[must_use]
    pub fn made(&self) -> bool {
        self.layers.is_some() || self.filament_mm.is_some()
    }

    /// True when every comparison that could be made agrees.
    #[must_use]
    pub fn agrees(&self) -> bool {
        [self.layers, self.filament_mm]
            .iter()
            .flatten()
            .all(|c| c.agrees)
    }

    /// Each disagreement, as a sentence with both numbers in it.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(c) = self.layers.filter(|c| !c.agrees) {
            out.push(format!(
                "the layer count is {:.0} here and {:.0} in the slicer's own header",
                c.counted, c.slicer
            ));
        }
        if let Some(c) = self.filament_mm.filter(|c| !c.agrees) {
            out.push(format!(
                "the filament used is {:.0} mm here and {:.0} mm in the slicer's own totals",
                c.counted, c.slicer
            ));
        }
        out
    }

    /// What agreed, as one sentence with this crate's own counts in it. Empty
    /// when nothing could be compared.
    #[must_use]
    pub fn agreement(&self) -> String {
        let mut parts = Vec::new();
        if let Some(c) = self.layers.filter(|c| c.agrees) {
            parts.push(format!("{:.0} layers", c.counted));
        }
        if let Some(c) = self.filament_mm.filter(|c| c.agrees) {
            parts.push(match self.purge_mm {
                Some(purge) => format!(
                    "{:.0} mm of filament ({:.0} mm of it purged before the first layer, which the slicer's total leaves out)",
                    c.counted, purge
                ),
                None => format!("{:.0} mm of filament", c.counted),
            });
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(
                "counted the same as the slicer wrote in the file: {}",
                parts.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::analyze;
    use crate::flow::Extruder;
    use crate::slicer::SlicerInfo;

    /// Two layers of one line each, with a hop, a retraction and the push back
    /// after it between them: the three things that were once miscounted.
    const PROGRAM: &str = "\
; total layer number: 2
M83
G90
;LAYER_CHANGE
;Z:0.2
G1 Z0.2 F600
G1 X0 Y0 F6000
G1 X100 Y0 E5 F1800
G1 E-1.2 F1800
G1 Z0.6 F600
G1 X0 Y10 F6000
G1 Z0.2 F600
G1 E1.2 F1800
G1 X100 Y10 E5 F1800
;LAYER_CHANGE
;Z:0.4
G1 Z0.4 F600
G1 X0 Y10 E5 F1800
; filament used [mm] = 15.00
";

    fn check(program: &str) -> Check {
        let features = analyze(program, &Extruder::default(), None);
        Check::of(&features, &SlicerInfo::read(program).declared)
    }

    #[test]
    fn the_analyzer_counts_what_the_slicer_counted() {
        let c = check(PROGRAM);
        assert!(c.made());
        assert!(c.agrees(), "{c:?}");
        assert_eq!(c.layers.unwrap().counted, 2.0, "a hop is not a layer");
        assert!(
            (c.filament_mm.unwrap().counted - 15.0).abs() < 1e-9,
            "the push back after a retraction is not filament used: {c:?}"
        );
        assert!(c.problems().is_empty());
        assert_eq!(
            c.agreement(),
            "counted the same as the slicer wrote in the file: 2 layers, 15 mm of filament"
        );
    }

    #[test]
    fn a_miscount_is_said_with_both_numbers() {
        // The same program with the slicer claiming something else, which is
        // what a parser fault looks like from the outside.
        let wrong = PROGRAM
            .replace("total layer number: 2", "total layer number: 9")
            .replace("= 15.00", "= 4000.00");
        let c = check(&wrong);
        assert!(c.made());
        assert!(!c.agrees());
        let problems = c.problems();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(
            problems[0],
            "the layer count is 2 here and 9 in the slicer's own header"
        );
        assert_eq!(
            problems[1],
            "the filament used is 15 mm here and 4000 mm in the slicer's own totals"
        );
        assert_eq!(c.agreement(), "");
    }

    fn says(features: &Features, mm: f64) -> Check {
        Check::of(
            features,
            &Declared {
                layers: None,
                filament_mm: Some(mm),
            },
        )
    }

    #[test]
    fn a_purge_before_the_first_layer_is_allowed_for_and_nothing_else_is() {
        // The same program with a 6 mm purge line before its first layer.
        let purged = PROGRAM.replacen(";LAYER_CHANGE", "G1 X60 Y0 E6 F1200\n;LAYER_CHANGE", 1);
        let features = analyze(&purged, &Extruder::default(), None);
        assert!((features.filament_mm - 21.0).abs() < 1e-9);
        assert!((features.filament_before_first_layer_mm - 6.0).abs() < 1e-9);
        // A slicer that counts the purge, and one that leaves it out.
        let with = says(&features, 21.0);
        assert!(with.agrees() && with.purge_mm.is_none(), "{with:?}");
        let without = says(&features, 15.0);
        assert!(without.agrees(), "{without:?}");
        assert_eq!(without.purge_mm, Some(6.0));
        assert!(
            without.agreement().contains("6 mm of it purged"),
            "{}",
            without.agreement()
        );
        // Less than the program it sliced is a miscount.
        assert!(!says(&features, 9.0).agrees());
        // No purge, no allowance: the excess in a print with none is a miscount.
        let plain = analyze(PROGRAM, &Extruder::default(), None);
        assert!(!says(&plain, 9.0).agrees());
        assert!(
            !says(&plain, 40.0).agrees(),
            "the file never holds less than the slicer counted"
        );
    }

    #[test]
    fn an_overcount_fails_on_a_short_print_as_on_a_long_one() {
        let base = analyze(PROGRAM, &Extruder::default(), None);
        // Half again too much on a short print. A fixed allowance of 200 mm
        // once let this through.
        let short = Features {
            filament_mm: 480.0,
            ..base.clone()
        };
        assert!(!says(&short, 300.0).agrees());
        // A third too much on a long one: the count this check was made for.
        let long = Features {
            filament_mm: 7688.0,
            ..base
        };
        assert!(!says(&long, 5867.83).agrees());
    }

    #[test]
    fn a_file_that_says_nothing_is_not_called_checked() {
        let c = check("G90\nG1 X10 E1 F600\n");
        assert!(!c.made());
        assert!(c.agrees(), "nothing to disagree with");
        assert_eq!(c.agreement(), "");
    }
}
