//! Telling whether two sentences say the same thing.
//!
//! Three answers to one question come back as three wordings of it, and a
//! report that lists "ceiling or clog" three times has one open question and
//! looks as if it had three. Comparing letters finds none of these: the words
//! that differ are the filler. So sentences are reduced to the words that carry
//! the meaning, with the spellings of one idea folded together, and compared
//! by how much of the shorter one is in the longer.

use std::collections::BTreeSet;

/// Words that never decide whether two sentences differ.
const FILLER: &[&str] = &[
    "a", "actual", "actually", "an", "and", "any", "are", "as", "at", "both", "but", "by",
    "caliper", "check", "confirm", "could", "due", "each", "exact", "for", "from", "g", "gram",
    "has", "have", "if", "in", "inspect", "is", "it", "less", "likely", "look", "may", "measure",
    "measured", "might", "mm", "mm3", "mm³", "of", "on", "or", "part", "partial", "possible",
    "print", "printed", "result", "s", "simple", "slicer", "so", "specific", "test", "that", "the",
    "this", "to", "true", "use", "using", "verify", "versus", "vs", "was", "with",
];

/// One idea, however it is spelled. Tried in order on the lower-cased text.
const SAME: &[(&str, &str)] = &[
    ("under-extrusion", "underextrusion"),
    ("under_extrusion", "underextrusion"),
    ("under extrusion", "underextrusion"),
    ("starvation", "underextrusion"),
    ("over-extrusion", "overextrusion"),
    ("over_extrusion", "overextrusion"),
    ("over extrusion", "overextrusion"),
    ("melt-flow", "melt"),
    ("melt limit", "melt ceiling"),
    ("flow ceiling", "melt ceiling"),
    ("nozzle", ""),
    ("blockage", "clog"),
    ("damp", "moisture"),
    ("wet ", "moisture "),
    ("hygroscopic", "moisture"),
    ("predicted", "expected"),
    ("prediction", "expected"),
    ("theoretical", "expected"),
    ("weight", "mass"),
];

/// The words of a sentence that carry its meaning.
fn words(text: &str) -> BTreeSet<String> {
    let mut t = text.to_lowercase();
    for (from, to) in SAME {
        t = t.replace(from, to);
    }
    t.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(stem)
        .filter(|w| !w.is_empty() && !FILLER.contains(&w.as_str()))
        .collect()
}

/// `clogged` and `clogs` as `clog`. Crude, and the same crude on both sides.
fn stem(w: &str) -> String {
    let mut s = w;
    for end in ["ged", "ing", "ed", "es", "s"] {
        if let Some(cut) = s.strip_suffix(end) {
            if cut.chars().count() >= 3 {
                s = cut;
                break;
            }
        }
    }
    s.to_string()
}

/// How much of the shorter sentence is in the longer one, 0 to 1.
fn shared(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    let least = a.len().min(b.len());
    if least == 0 {
        return 0.0;
    }
    a.intersection(&b).count() as f64 / least as f64
}

/// The part of "A vs B: because …" that names the pair.
fn head(text: &str) -> &str {
    text.split([':', '(', ';']).next().unwrap_or(text)
}

fn any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}

/// Whether two "cannot tell A from B" lines name the same pair.
#[must_use]
pub fn same_pair(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    a.eq_ignore_ascii_case(b) || shared(head(a), head(b)) >= 0.75
}

/// Whether a text is about how much the hotend can melt.
#[must_use]
pub fn about_melt_ceiling(text: &str) -> bool {
    let t = text.to_lowercase();
    any(
        &t,
        &[
            "melt ceiling",
            "melt limit",
            "melt-flow",
            "melt flow",
            "melting capacity",
            "max flow",
            "maximum flow",
            "flow tower",
            "max volumetric",
            "maximum volumetric",
            "volumetric flow rate",
            "flow ceiling",
            "flow rate test",
        ],
    )
}

/// The quantity a "would settle it" line asks to have measured.
fn quantity(text: &str) -> Option<&'static str> {
    let t = text.to_lowercase();
    if about_melt_ceiling(&t) {
        return Some("ceiling");
    }
    [
        ("width", &["width"][..]),
        ("mass", &["mass", "weigh"]),
        ("temperature", &["temperature", "°c"]),
        ("radius", &["radius"]),
        ("moisture", &["moisture", "humidity"]),
    ]
    .into_iter()
    .find(|(_, w)| any(&t, w))
    .map(|(q, _)| q)
}

/// Whether two measurements asked for are one measurement.
#[must_use]
pub fn same_measurement(a: &str, b: &str) -> bool {
    match (quantity(a), quantity(b)) {
        (Some("ceiling"), Some("ceiling")) => true,
        (Some(x), Some(y)) => x == y && shared(a, b) >= 0.3,
        _ => a.trim().eq_ignore_ascii_case(b.trim()) || shared(a, b) >= 0.75,
    }
}

/// What a check is about, when it is one of the usual ones.
fn topic(action: &str) -> Option<&'static str> {
    let t = action.to_lowercase();
    if about_melt_ceiling(&t) {
        return Some("ceiling");
    }
    [
        // Before moisture: a purge says what the plastic does now, whatever was
        // done to the spool before.
        ("purge", &["purge", "g1 e"][..]),
        (
            "moisture",
            &[
                "moisture",
                "damp",
                "hygrometer",
                "dried",
                "drying",
                "dryness",
                "wet ",
            ],
        ),
        ("clog", &["cold pull", "clog", "blockage"]),
        ("gear", &["grind", "extruder gear", "idler"]),
        ("belt", &["belt"]),
    ]
    .into_iter()
    .find(|(_, w)| any(&t, w))
    .map(|(q, _)| q)
}

/// Whether a check asks if the spool is dry, by looking at it or weighing it.
#[must_use]
pub fn asks_if_dry(action: &str) -> bool {
    topic(action) == Some("moisture")
}

/// Whether a "check" is a test print after all.
#[must_use]
pub fn needs_a_print(action: &str) -> bool {
    let t = action.to_lowercase();
    any(
        &t,
        &[
            "print a ",
            "printing a ",
            "print one ",
            "reprint",
            "test print",
            "flow tower",
            "test cube",
            "temperature tower",
        ],
    )
}

/// Whether two checks are one check.
#[must_use]
pub fn same_check(a: &str, b: &str) -> bool {
    let overlap = shared(a, b);
    let one = topic(a).filter(|t| topic(b) == Some(t));
    // There is one way to do a cold pull. There are several to look into a
    // damp spool or a loose belt.
    matches!(one, Some("clog" | "ceiling" | "purge"))
        || (one.is_some() && overlap >= 0.25)
        || overlap >= 0.75
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(items: &[&str], same: fn(&str, &str) -> bool) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in items {
            if !out.iter().any(|o| same(o, i)) {
                out.push((*i).to_string());
            }
        }
        out
    }

    // The lists below are what three answers from a real model came to, on two
    // runs over the worked case's file.

    #[test]
    fn one_open_question_in_three_wordings_is_one() {
        let first = [
            "under_extrusion vs. clog: The under-extrusion is likely thermal (melt ceiling), but a partial clog would look identical.",
            "Under-extrusion due to melt ceiling vs. Under-extrusion due to partial clog (both result in thin lines, but the flow data strongly supports the ceiling violation).",
            "Under-extrusion due to melt ceiling vs. Under-extrusion due to clogged nozzle (though the pattern suggests ceiling).",
        ];
        assert_eq!(merged(&first, same_pair).len(), 1);
        let second = [
            "Under-extrusion due to melt limit vs. Under-extrusion due to clogged nozzle (though the consistent violation points to melt limit)",
            "Under-extrusion due to melt ceiling vs. Under-extrusion due to clog (less likely given the systematic speed violation)",
            "Stringing due to temperature vs. Stringing due to moisture (ASA is hygroscopic)",
            "Under-extrusion from melt ceiling vs. Under-extrusion from clogged nozzle (both result in thin lines).",
            "Sagging from lack of support vs. Sagging from under-extrusion (both result in poor top surface).",
        ];
        assert_eq!(
            merged(&second, same_pair).len(),
            3,
            "{:#?}",
            merged(&second, same_pair)
        );
        for (a, b) in [
            ("under_extrusion vs clog", "under_extrusion vs stringing"),
            ("stringing vs moisture", "blobs_and_zits vs moisture"),
        ] {
            assert!(!same_pair(a, b), "{a} is not {b}");
        }
    }

    #[test]
    fn one_measurement_in_two_wordings_is_one() {
        let first = [
            "measured max volumetric flow rate of hotend at 280C, mm³/s",
            "measured line width at the wall, mm",
            "measured mass of print vs expected mass, g",
            "Actual printed wall width in mm (calipers).",
            "Actual printed part mass in grams vs slicer prediction.",
        ];
        assert_eq!(
            merged(&first, same_measurement).len(),
            3,
            "{:#?}",
            merged(&first, same_measurement)
        );
        let second = [
            "Actual measured melt ceiling in mm³/s for this specific hotend and ASA filament.",
            "Measured line width of outer walls to confirm under-extrusion magnitude.",
            "Measured line width at the wall, mm (to confirm under-extrusion magnitude)",
            "Actual hotend melt ceiling, mm³/s (to set the correct volumetric limit)",
            "Measured mass of a test print vs theoretical mass, g",
        ];
        assert_eq!(merged(&second, same_measurement).len(), 3);
        assert!(!same_measurement("string area, mm²", "layer shift, mm"));
        assert!(!same_measurement(
            "nozzle temperature at the block, °C",
            "corner radius, mm"
        ));
    }

    #[test]
    fn one_check_in_two_wordings_is_one_and_a_print_is_not_a_check() {
        let dry = "Check the filament spool for moisture (though operator says dried).";
        let dry2 = "Inspect the filament spool for moisture using a hygrometer or weighing it before and after drying.";
        let gear = "Check the extruder gear for grinding marks.";
        let purge = "Purge 50 mm in the air at print temperature: M83, then G1 E50 F300. Listen for popping from a damp spool.";
        assert!(same_check(dry, dry2));
        assert!(!same_check(dry, gear) && !same_check(dry, purge));
        assert!(same_check(
            "Run a cold pull (or visual inspection of the nozzle tip after heating to 280C).",
            "Perform a cold pull (atomic pull) at 240°C to check for carbonized ASA residue."
        ));
        assert!(asks_if_dry(dry) && asks_if_dry(dry2) && !asks_if_dry(purge) && !asks_if_dry(gear));
        assert!(needs_a_print(
            "Print a single-wall cube at 50% speed to verify line width."
        ));
        assert!(needs_a_print(
            "Measure the melt ceiling of the hotend using a flow tower."
        ));
        for a in [
            dry2,
            gear,
            purge,
            "Inspect the printed part for gaps between the lines.",
        ] {
            assert!(!needs_a_print(a), "{a}");
        }
    }
}
