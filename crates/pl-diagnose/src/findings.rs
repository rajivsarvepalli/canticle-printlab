//! What the file shows, as sentences with the numbers in them.
//!
//! A table of quantities is evidence only to someone who knows which of them
//! matter. This module does that part of the method in code, so it happens the
//! same way every time: each number is held against the limit that applies to
//! it, and the ones that cross it are written out — what was measured, and what
//! that means for the print.
//!
//! Nothing here is a guess and nothing here looks at a photograph. A finding is
//! a fact about the file. The model reads them before it reads anything else,
//! and the page shows them to the person under "measured", apart from anything
//! the model inferred.

use pl_gcode::features::{Features, UnsupportedLayer};
use pl_gcode::{Feature, SlicerInfo};
use serde::{Deserialize, Serialize};

/// A fact about the file that bears on why the print failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Stable id, e.g. `limit_limits_nothing`.
    pub id: String,
    /// `high`, `medium` or `info`: how much it should weigh.
    pub weight: String,
    /// What was measured, with the numbers.
    pub text: String,
    /// What that means for the print.
    pub means: String,
    /// Catalog settings it points at.
    #[serde(default)]
    pub settings: Vec<String>,
    /// Catalog settings it argues against.
    #[serde(default)]
    pub rules_out: Vec<String>,
    /// Something to do that is not a setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<String>,
    /// The rule of the method it applies, a [`crate::method::Principle`] id.
    pub principle: String,
}

/// A limit this much above everything the file asks for is not limiting it.
const IDLE_LIMIT_RATIO: f64 = 1.25;
/// A peak this close under a limit, or this little over it, is the limit at
/// work. Further over, something else set that flow.
const HOLDING_BAND: (f64, f64) = (0.97, 1.05);
/// A bridge this long is worth saying aloud.
const LONG_BRIDGE_MM: f64 = 15.0;

fn finding(id: &str, weight: &str, principle: &str, text: String, means: &str) -> Finding {
    Finding {
        id: id.to_string(),
        weight: weight.to_string(),
        text,
        means: means.to_string(),
        settings: Vec::new(),
        rules_out: Vec::new(),
        advice: None,
        principle: principle.to_string(),
    }
}

/// A count with thousands separators: `8,409`.
#[must_use]
pub fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A length the way a person says it: `297 mm`, `51.3 m`.
#[must_use]
pub fn length(mm: f64) -> String {
    if mm >= 1000.0 {
        format!("{:.1} m", mm / 1000.0)
    } else if mm >= 10.0 {
        format!("{mm:.0} mm")
    } else {
        format!("{mm:.1} mm")
    }
}

/// A number without a pointless `.0`.
fn plain(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// The speed setting that governs a feature.
#[must_use]
pub fn speed_setting(feature: Feature) -> Option<&'static str> {
    match feature {
        Feature::OuterWall => Some("outer_wall_speed"),
        Feature::InnerWall => Some("inner_wall_speed"),
        Feature::SparseInfill => Some("sparse_infill_speed"),
        Feature::SolidInfill => Some("internal_solid_infill_speed"),
        Feature::TopSurface => Some("top_surface_speed"),
        Feature::GapFill => Some("gap_infill_speed"),
        Feature::Bridge => Some("bridge_speed"),
        Feature::InternalBridge => Some("internal_bridge_speed"),
        _ => None,
    }
}

/// The most flow the file asks for anywhere, mm³/s.
fn peak_flow(feats: &Features) -> f64 {
    feats.flow.as_ref().map_or_else(
        || {
            feats
                .layer_stats
                .iter()
                .map(|l| l.max_flow_mm3_s)
                .fold(0.0, f64::max)
        },
        |f| f.max_observed_mm3_s,
    )
}

/// The most flow the slicer's own lines ask for, mm³/s: the start G-code's
/// purge is not something a slicer limit governs. Every move, when the file
/// does not say what it was drawing.
fn printed_peak(feats: &Features) -> f64 {
    let sliced = feats
        .by_feature
        .iter()
        .filter(|f| !matches!(f.feature, Feature::Unknown | Feature::Custom))
        .map(|f| f.flow_max_mm3_s)
        .fold(0.0, f64::max);
    if feats.annotated && sliced > 0.0 {
        sliced
    } else {
        peak_flow(feats)
    }
}

/// Said after a count that stopped before the end of a large print.
const PARTIAL: &str =
    " The print is too large to check every layer, so this covers only the part that was checked.";

fn partial(feats: &Features) -> bool {
    feats.unsupported.as_ref().is_some_and(|u| !u.complete)
}

/// Everything the file shows that bears on the print, heaviest first.
///
/// `ceiling` is the hotend's melt ceiling and whether it was measured.
#[must_use]
pub fn findings(
    feats: &Features,
    slicer: &SlicerInfo,
    ceiling: Option<(f64, bool)>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let peak = printed_peak(feats);

    // The instrument first. Where this program's own count of the file does
    // not match the slicer's, everything below was measured with a reading
    // that is known to be off, and that has to be the first thing said.
    let check = pl_gcode::Check::of(feats, &slicer.declared);
    if !check.agrees() {
        let mut f = finding(
            "instrument_disagrees",
            "high",
            "keep_the_instrument",
            format!(
                "This program's reading of the file does not match the slicer's own totals: {}.",
                check.problems().join("; ")
            ),
            "The two read the same file, so one of them is wrong. Until that is settled, every number below is unverified for this file.",
        );
        f.advice = Some(
            "Run `printlab features` on the file and report the mismatch: it is a fault in the reading, not in the print.".into(),
        );
        out.push(f);
    }

    // Flow against what the hotend can melt.
    let mut over_ceiling = false;
    if let Some(flow) = feats.flow.as_ref().filter(|f| f.has_violations()) {
        over_ceiling = true;
        let pct = flow.violation_rate * 100.0;
        let share = if pct < 1.0 {
            "under 1%".to_string()
        } else {
            format!("{pct:.0}%")
        };
        let place = format!(
            "{} at layer {}",
            flow.over_feature
                .map(|f| format!(" in {}", f.label().to_lowercase()))
                .unwrap_or_default(),
            flow.over_layer + 1
        );
        // With a measured curve the ceiling moves with the temperature, and
        // the number to name is the one in force where the move was printed.
        let mut text = if (flow.over_ceiling_mm3_s - flow.ceiling_mm3_s).abs() < 0.05 {
            format!(
                "{} moves ({share}) ask for more than the {} mm³/s this hotend melts; the most is {:.1} mm³/s{place}.",
                count(flow.violating_moves),
                plain(flow.ceiling_mm3_s),
                flow.over_mm3_s,
            )
        } else {
            format!(
                "{} moves ({share}) ask for more than this hotend melts at the temperature they are printed at; the furthest over asks {:.1} mm³/s where it melts {:.1}{place}.",
                count(flow.violating_moves),
                flow.over_mm3_s,
                flow.over_ceiling_mm3_s,
            )
        };
        if ceiling.is_some_and(|(_, measured)| !measured) {
            text.push_str(" That ceiling is assumed, not measured for this hotend.");
        }
        let mut f = finding(
            "flow_over_ceiling",
            if flow.violation_rate >= 0.02 { "high" } else { "medium" },
            "against_a_limit",
            text,
            "The hotend cannot melt what those moves ask for, so they come out thin whatever else is right.",
        );
        f.settings.push("filament_max_volumetric_speed".into());
        if let Some(key) = flow.max_feature.and_then(speed_setting) {
            f.settings.push(key.into());
        }
        out.push(f);
    }

    // A limit against the thing it is meant to limit.
    if let Some(limit) = slicer.number("filament_max_volumetric_speed") {
        if peak > 0.0 && limit >= IDLE_LIMIT_RATIO * peak {
            let mut f = finding(
                "limit_limits_nothing",
                if over_ceiling { "high" } else { "medium" },
                "against_a_limit",
                format!(
                    "Max volumetric speed is {} mm³/s and the file never asks for more than {:.1}: the limit limits nothing.",
                    plain(limit),
                    peak
                ),
                "Speed alone sets the flow, so nothing holds it under what the hotend can melt.",
            );
            f.settings.push("filament_max_volumetric_speed".into());
            out.push(f);
        } else if limit > 0.0 && peak >= HOLDING_BAND.0 * limit && peak <= HOLDING_BAND.1 * limit {
            out.push(finding(
                "limit_is_holding",
                "info",
                "against_a_limit",
                format!(
                    "The slicer is holding flow at its {} mm³/s limit: the fastest lines are already slowed to it.",
                    plain(limit)
                ),
                "Raising a speed setting changes nothing where the limit is what sets the speed.",
            ));
        }
    }

    // Temperature against the range in the filament profile.
    if let Some(temp) = slicer.number("nozzle_temperature") {
        let low = slicer.number("nozzle_temperature_range_low").unwrap_or(0.0);
        let high = slicer
            .number("nozzle_temperature_range_high")
            .unwrap_or(0.0);
        let range = format!(
            "{} to {} °C range in the filament profile",
            plain(low),
            plain(high)
        );
        if high > 0.0 && temp >= high {
            let place = if temp > high {
                "above"
            } else {
                "at the top of"
            };
            let mut f = finding(
                "nozzle_hot",
                "medium",
                "against_a_limit",
                format!("The nozzle is set to {} °C, {place} the {range}.", plain(temp)),
                "Hotter plastic runs by itself: more ooze on every trip, and softer small features.",
            );
            f.settings.push("nozzle_temperature".into());
            out.push(f);
        } else if low > 0.0 && temp < low {
            let mut f = finding(
                "nozzle_cold",
                "medium",
                "against_a_limit",
                format!("The nozzle is set to {} °C, below the {range}.", plain(temp)),
                "Colder than the profile allows: weak bonds between layers and more load on the extruder.",
            );
            f.settings.push("nozzle_temperature".into());
            out.push(f);
        }
    }

    // Trips between parts, and whether retraction was already applied to them.
    if let Some(b) = feats
        .travel
        .between_objects
        .as_ref()
        .filter(|b| b.count >= 10 && b.total_mm >= 3000.0 && b.shortest_mm >= 30.0)
    {
        let mut f = finding(
            "long_trips_between_parts",
            if b.total_mm >= 10_000.0 { "high" } else { "medium" },
            "count_and_locate",
            format!(
                "The nozzle makes {} trips of {} to {} between parts, {} in all.",
                count(b.count),
                plain(b.shortest_mm.round()),
                length(b.longest_mm),
                length(b.total_mm)
            ),
            "Every trip is time for the nozzle to ooze, and where it lands is where a string or a blob shows.",
        );
        f.settings.push("print_sequence".into());
        f.advice = Some("Arrange the parts side by side, so a trip is one part wide.".into());
        out.push(f);

        // The least any of them was pulled back: "retracted" at its weakest.
        // With firmware retraction the length is the firmware's, not the file's.
        let least = b.least_pull_mm.filter(|_| !feats.retraction.firmware);
        match (b.unretracted, least) {
            (0, Some(mm)) => {
                let mut f = finding(
                    "retraction_in_full",
                    "info",
                    "rule_out_with_evidence",
                    format!(
                        "Every one of the {} trips between parts was retracted, by {} mm at the least.",
                        count(b.count),
                        plain((mm * 100.0).round() / 100.0)
                    ),
                    "If they still left strings, more retraction is not the lever: the plastic is running by itself.",
                );
                f.rules_out.push("retraction_length".into());
                out.push(f);
            }
            (n, _) if n > 0 => {
                let mut f = finding(
                    "trips_between_parts_unretracted",
                    "medium",
                    "count_and_locate",
                    format!(
                        "{} of the {} trips between parts were made without pulling the filament back.",
                        count(n),
                        count(b.count)
                    ),
                    "A long trip with the filament at the nozzle strings every time.",
                );
                f.settings.push("retraction_minimum_travel".into());
                out.push(f);
            }
            _ => {}
        }
    }

    if let Some(u) = feats.unsupported.as_ref() {
        // Solid lines against the layer below them.
        let rows: Vec<&UnsupportedLayer> = u.solid.iter().filter(|r| r.hangs()).collect();
        if let Some(worst) = rows.first() {
            let pct = 100.0 * worst.over_air_mm / worst.length_mm.max(1e-9);
            let mut text = format!(
                "At z {} mm, {} of {} is laid at {} mm/s and {} of it ({pct:.0}%) has no plastic in the layer below; the longest stretch over nothing is {}.",
                plain(worst.z_mm),
                length(worst.length_mm),
                worst.label.to_lowercase(),
                plain(worst.speed_mm_s),
                length(worst.over_air_mm),
                length(worst.longest_span_mm),
            );
            // Counted before the list was cut to the worst five.
            let more = u.hanging_layers.max(rows.len()) - 1;
            if more > 0 {
                text.push_str(&format!(
                    " {} more {} like it.",
                    count(more),
                    if more == 1 { "layer is" } else { "layers are" }
                ));
            }
            if !u.complete {
                text.push_str(PARTIAL);
            }
            if let Some(pattern) = slicer.get("sparse_infill_pattern") {
                text.push_str(&format!(
                    " Sparse infill is {pattern}{}.",
                    slicer
                        .percent("sparse_infill_density")
                        .map(|d| format!(" at {}%", plain(d * 100.0)))
                        .unwrap_or_default()
                ));
            }
            let mut f = finding(
                "solid_over_nothing",
                if pct >= 50.0 { "high" } else { "medium" },
                "against_a_limit",
                text,
                "A line laid over nothing sags or is dragged loose, and the surface printed on top of it shows it.",
            );
            f.settings = vec![
                "sparse_infill_pattern".into(),
                "sparse_infill_density".into(),
                "internal_solid_infill_speed".into(),
            ];
            out.push(f);
        }

        // Bridges against how far a bridge can reach.
        if let Some(b) = u
            .bridges
            .iter()
            .filter(|b| b.longest_span_mm >= LONG_BRIDGE_MM)
            .max_by(|a, b| a.longest_span_mm.total_cmp(&b.longest_span_mm))
        {
            let mut f = finding(
                "long_bridge",
                "medium",
                "against_a_limit",
                format!(
                    "At z {} mm, bridging lines span up to {} at {} mm/s ({} of {}).",
                    plain(b.z_mm),
                    length(b.longest_span_mm),
                    plain(b.speed_mm_s),
                    length(b.length_mm),
                    b.label.to_lowercase()
                ),
                "A span that long holds only if it is laid slowly and cooled; inside a part it is neither unless the profile says so.",
            );
            f.settings
                .extend(speed_setting(b.feature).map(String::from));
            if b.feature == Feature::InternalBridge {
                f.settings.push("sparse_infill_pattern".into());
            }
            out.push(f);
        }
    }

    // Gap fill: how many times the nozzle starts and stops to fill a sliver.
    if let Some(g) = feats
        .gap_fill
        .as_ref()
        .filter(|g| g.pieces >= 100 && g.short_pieces * 10 >= g.pieces * 3)
    {
        let generator = slicer.get("wall_generator");
        let mut text = format!(
            "{} separate pieces of gap fill, {} of them under 2 mm, carry {:.1}% of the plastic; their flow peaks at {:.1} mm³/s.",
            count(g.pieces),
            count(g.short_pieces),
            g.share_of_plastic * 100.0,
            g.peak_flow_mm3_s
        );
        if generator == Some("classic") {
            text.push_str(" The wall generator is Classic.");
        }
        let mut f = finding(
            "gap_fill_in_pieces",
            "medium",
            "count_and_locate",
            text,
            "Each piece is a start and a stop. Hundreds of them are fixed-width walls that do not fit the part.",
        );
        if generator != Some("arachne") {
            f.settings.push("wall_generator".into());
        }
        f.settings.push("gap_infill_speed".into());
        out.push(f);
    }

    if let Some(w) = feats.visible_wall.as_ref() {
        // Trips over the walls a person looks at.
        if w.crossings >= 50 {
            let avoid = slicer.flag("reduce_crossing_wall");
            let mut text = format!(
                "Trips pass over an outer wall {} times, in {} of {} layers; {} of those with the filament not pulled back.",
                count(w.crossings),
                count(w.layers_crossed),
                count(feats.layers),
                count(w.crossings_unretracted)
            );
            if avoid == Some(false) {
                text.push_str(" Avoid crossing walls is off.");
            }
            if partial(feats) {
                text.push_str(PARTIAL);
            }
            let mut f = finding(
                "wall_crossings",
                if avoid == Some(false) {
                    "medium"
                } else {
                    "info"
                },
                "count_and_locate",
                text,
                "Each crossing can leave a string or a blob on a face you look at.",
            );
            if avoid != Some(true) {
                f.settings.push("reduce_crossing_wall".into());
            }
            out.push(f);
        }

        // Where the nozzle brakes on a visible wall.
        if w.hard_brakes >= 30 {
            let mut text = format!(
                "The outer wall drops to half speed or less {} times.",
                count(w.hard_brakes)
            );
            if let Some(pa) = slicer.number("pressure_advance") {
                if slicer.flag("enable_pressure_advance") == Some(false) {
                    text.push_str(" Pressure advance is switched off in the filament profile.");
                } else {
                    text.push_str(&format!(" Pressure advance is {pa}."));
                }
            }
            let mut f = finding(
                "wall_brakes",
                "info",
                "count_and_locate",
                text,
                "When the nozzle brakes, the pressure behind it has to go somewhere; if pressure advance is off for this filament, that is a blob at each one.",
            );
            f.settings = vec!["pressure_advance".into(), "outer_wall_speed".into()];
            out.push(f);
        }
    }

    // Trips made with the filament at the nozzle.
    if feats.travel.unretracted_count >= 100 && feats.travel.unretracted_mm >= 2000.0 {
        let mut text = format!(
            "{} trips of 2 mm or more, {} in all, are made without pulling the filament back",
            count(feats.travel.unretracted_count),
            length(feats.travel.unretracted_mm)
        );
        if slicer.flag("reduce_infill_retraction") == Some(true) {
            text.push_str(" (reduce infill retraction is on)");
        }
        text.push('.');
        let mut f = finding(
            "unretracted_trips",
            "info",
            "count_and_locate",
            text,
            "Inside infill that costs nothing; where such a trip passes over a wall or a hole it can leave a string.",
        );
        f.settings.push("retraction_minimum_travel".into());
        out.push(f);
    }

    // What could not be measured at all.
    if slicer.is_empty() {
        out.push(if feats.annotated {
            finding(
                "no_settings",
                "info",
                "measured_or_inferred",
                "The file carries no settings block, so what each setting is now is not known.".into(),
                "Changes are given as targets, without a 'now' to compare against.",
            )
        } else {
            finding(
                "motion_only",
                "info",
                "measured_or_inferred",
                "The file has no slicer comments and no settings block: only its motion could be measured.".into(),
                "Flow, layers and travel are known; which line is a wall and which is infill is not.",
            )
        });
    }

    let rank = |w: &str| match w {
        "high" => 0,
        "medium" => 1,
        _ => 2,
    };
    out.sort_by_key(|f| rank(&f.weight));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::plate;
    use pl_gcode::features::{analyze_with, Options};

    #[test]
    fn a_reading_that_does_not_match_the_slicer_is_the_first_finding() {
        let honest = "; total layer number: 1\nM83\nG90\n;LAYER_CHANGE\nG1 Z0.2 F600\nG1 X50 E2.5 F1800\n; filament used [mm] = 2.50\n";
        let (feats, slicer) = study(honest, None);
        assert!(
            findings(&feats, &slicer, None)
                .iter()
                .all(|f| f.id != "instrument_disagrees"),
            "the counts match, so nothing is said"
        );

        let lying = honest.replace("total layer number: 1", "total layer number: 40");
        let (feats, slicer) = study(&lying, None);
        let all = findings(&feats, &slicer, None);
        assert_eq!(all[0].id, "instrument_disagrees", "{all:#?}");
        assert_eq!(all[0].weight, "high");
        assert_eq!(all[0].principle, "keep_the_instrument");
        assert!(
            all[0]
                .text
                .contains("the layer count is 1 here and 40 in the slicer's own header"),
            "{}",
            all[0].text
        );
        assert!(all[0]
            .advice
            .as_deref()
            .unwrap()
            .contains("printlab features"));
    }
    use pl_gcode::FlowCeiling;

    fn study(program: &str, ceiling: Option<f64>) -> (Features, SlicerInfo) {
        let flat = ceiling.map(FlowCeiling::flat);
        let feats = analyze_with(
            program,
            Options {
                ceiling: flat.as_ref(),
                ..Options::default()
            },
        );
        (feats, SlicerInfo::read(program))
    }

    fn by_id<'a>(all: &'a [Finding], id: &str) -> &'a Finding {
        all.iter().find(|f| f.id == id).unwrap_or_else(|| {
            panic!(
                "no finding {id}: {:?}",
                all.iter().map(|f| &f.id).collect::<Vec<_>>()
            )
        })
    }

    #[test]
    fn numbers_are_said_the_way_a_person_says_them() {
        assert_eq!(count(7), "7");
        assert_eq!(count(8409), "8,409");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(length(297.1), "297 mm");
        assert_eq!(length(8.87), "8.9 mm");
        assert_eq!(length(51_308.0), "51.3 m");
    }

    #[test]
    fn a_limit_above_everything_the_file_asks_for_is_called_idle() {
        let (feats, slicer) = study(&plate(), None);
        let all = findings(&feats, &slicer, None);
        let f = by_id(&all, "limit_limits_nothing");
        assert!(f.text.contains("65 mm³/s"), "{}", f.text);
        assert!(f.text.contains("limits nothing"));
        assert_eq!(f.settings, vec!["filament_max_volumetric_speed"]);
        assert_eq!(f.principle, "against_a_limit");
    }

    #[test]
    fn the_nozzle_is_held_against_the_filaments_own_range() {
        let (feats, slicer) = study(&plate(), None);
        let all = findings(&feats, &slicer, None);
        let f = by_id(&all, "nozzle_hot");
        assert!(
            f.text.contains("280 °C, at the top of the 240 to 280"),
            "{}",
            f.text
        );
        let cooler = plate().replace("nozzle_temperature = 280", "nozzle_temperature = 260");
        let (feats, slicer) = study(&cooler, None);
        assert!(!findings(&feats, &slicer, None)
            .iter()
            .any(|f| f.id.starts_with("nozzle_")));
    }

    #[test]
    fn long_trips_are_counted_and_retraction_is_ruled_out_by_them() {
        let (feats, slicer) = study(&plate(), None);
        let all = findings(&feats, &slicer, None);
        let trips = by_id(&all, "long_trips_between_parts");
        // Out on each of twelve layers and back on eleven of them.
        assert!(trips.text.contains("23 trips of"), "{}", trips.text);
        assert!(trips.advice.as_deref().unwrap().contains("side by side"));
        let ruled = by_id(&all, "retraction_in_full");
        assert!(ruled.text.contains("1.2 mm"), "{}", ruled.text);
        assert_eq!(ruled.rules_out, vec!["retraction_length"]);
        assert_eq!(ruled.principle, "rule_out_with_evidence");
    }

    #[test]
    fn a_lid_over_a_hollow_is_a_finding_with_its_millimetres() {
        let (feats, slicer) = study(&plate(), None);
        let all = findings(&feats, &slicer, None);
        let f = by_id(&all, "solid_over_nothing");
        assert_eq!(f.weight, "high");
        assert!(f.text.contains("At z 2.4 mm"), "{}", f.text);
        assert!(f.text.contains("at 200 mm/s"), "{}", f.text);
        assert!(
            f.text.contains("Sparse infill is lightning at 15%"),
            "{}",
            f.text
        );
        assert!(f.settings.contains(&"sparse_infill_pattern".to_string()));
        assert_eq!(all[0].weight, "high", "the heaviest finding comes first");
    }

    #[test]
    fn flow_over_the_ceiling_names_the_feature_and_admits_an_assumed_ceiling() {
        let (feats, slicer) = study(&plate(), Some(8.0));
        let all = findings(&feats, &slicer, Some((8.0, false)));
        let f = by_id(&all, "flow_over_ceiling");
        assert!(f.text.contains("8 mm³/s this hotend melts"), "{}", f.text);
        assert!(f.text.contains("assumed"), "{}", f.text);
        assert!(f
            .settings
            .contains(&"filament_max_volumetric_speed".to_string()));
        assert_eq!(by_id(&all, "limit_limits_nothing").weight, "high");
    }

    #[test]
    fn a_file_with_no_comments_claims_only_what_motion_shows() {
        let (feats, slicer) = study("G90\nM83\nG1 Z0.2 F600\nG1 X50 E2 F3000\n", None);
        let all = findings(&feats, &slicer, None);
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].id, "motion_only");
        assert_eq!(all[0].weight, "info");
    }

    #[test]
    fn every_finding_applies_a_rule_of_the_method_and_names_real_settings() {
        let (feats, slicer) = study(&plate(), Some(8.0));
        for f in findings(&feats, &slicer, Some((8.0, true))) {
            assert!(
                crate::method::principle(&f.principle).is_some(),
                "{} cites {:?}, which is not a rule",
                f.id,
                f.principle
            );
            for key in f.settings.iter().chain(&f.rules_out) {
                assert!(
                    pl_orca::find(key).is_some_and(|s| s.key == key.as_str()),
                    "{} names {key:?}, which is not in the catalog",
                    f.id
                );
            }
            assert!(f.text.ends_with('.'), "{}: {}", f.id, f.text);
        }
    }
}
