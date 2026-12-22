//! The method: how a print is debugged here, written down once.
//!
//! These are the rules a careful person follows when a print fails, in the order
//! they are applied. They are data rather than prose because three things have
//! to agree about them: the instructions the model is given, the page that
//! explains an answer to its reader, and `docs/DEBUGGING.md`. One list feeds all
//! three, and a test holds the document to it.
//!
//! Every rule exists because skipping it produced a confident wrong answer. The
//! worked case each one quotes is a real print: three hollow cubes and a plug in
//! carbon-fibre ASA that came off the bed covered in strings, blobs and loose
//! strands.

use serde::Serialize;

/// One rule of the method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Principle {
    /// Stable id, used by findings to say which rule they apply.
    pub id: &'static str,
    /// The rule, as an instruction.
    pub title: &'static str,
    /// What it means and why it is there.
    pub rule: &'static str,
    /// The rule as one instruction to the model, naming the field of the
    /// answer it governs. People get the rule and the worked case instead.
    #[serde(skip)]
    pub brief: &'static str,
    /// The rule at work on the worked case.
    pub example: &'static str,
}

/// The method, in the order it is applied.
#[must_use]
pub fn principles() -> &'static [Principle] {
    &[
        Principle {
            id: "numbers_first",
            title: "Read the numbers before the picture",
            rule: "Start from what can be read out of the file and the printer: temperatures, speeds, flow in mm³/s, counts of moves. A photograph shows that something went wrong; the numbers say what the machine was asked to do when it did.",
            brief: "Start from the numbers in the file and the printer; a photo only shows that something went wrong.",
            example: "The strings were obvious in the photo. What the file added: the nozzle was held at 280 °C and walls ran at 200 mm/s, which is 22 to 24 mm³/s of plastic. Read from the G-code, not estimated.",
        },
        Principle {
            id: "against_a_limit",
            title: "Hold each number against the limit that applies to it",
            rule: "A number alone says nothing. Flow means something against the hotend's melt ceiling, a temperature against the maker's range, a line against the layer below it, a limit against the thing it is meant to limit.",
            brief: "Judge each number against its limit: flow against the melt ceiling, temperature against the filament range, a line against the layer below it, a limit against what it should limit.",
            example: "280 °C is the top of the maker's 240 to 280 °C range. Max volumetric speed was 65 mm³/s on a file that never asks for more than 40: a limit that limits nothing.",
        },
        Principle {
            id: "split_the_symptom",
            title: "Split the symptom before explaining it",
            rule: "Marks that look alike at arm's length have different causes. Separate them by size and by place first, and explain each one on its own.",
            brief: "If the marks differ in size or place, treat them as separate defects with separate causes.",
            example: "Hair-thin strings between parts are ooze on travel. Strands 0.3 to 0.5 mm thick are the width of a printed line, which points at lines laid over nothing and dragged loose, not at ooze. Two marks, two causes.",
        },
        Principle {
            id: "count_and_locate",
            title: "Count what could have caused it, and where",
            rule: "For each mechanism that could leave the mark, count its events in the file and say where they fall. A face with the mark and none of the events clears the mechanism; a face with hundreds of them indicts it.",
            brief: "For each mechanism that could leave the mark, use the count of its events in the file; a mark where there are none clears that mechanism.",
            example: "272 trips of 139 to 297 mm between parts, 51 m in all. Outer-wall starts by face of a cube: 96, 54, 0, 0. Zits all over a face with zero starts do not come from the seam.",
        },
        Principle {
            id: "rule_out_with_evidence",
            title: "Rule a lever out with evidence, not preference",
            rule: "If a setting was already applied in full on the very moves that failed, it is not the lever, however often it is the usual answer. Say so, with the number, so nobody spends a print on it.",
            brief: "A setting already applied in full on the moves that failed is not the lever: put it in `ruled_out` with the number.",
            example: "Every one of the long trips was retracted by the full 1.2 mm and still left a string. More retraction is not the fix.",
        },
        Principle {
            id: "cheapest_check",
            title: "Say what the evidence cannot tell, then find the cheapest check",
            rule: "Some causes are not in the file at all: a damp spool, a worn nozzle, a loose belt. Name them, and name the check that separates them without costing a print. Take a 'before' so the 'after' means something.",
            brief: "Name what the evidence cannot tell (damp filament, worn nozzle, loose belt) and the quickest check that needs no print: put it in `checks`.",
            example: "Damp filament could not be ruled in or out from the file. Check: purge 50 mm in the air at print temperature. Popping, steam or a blistered strand means damp. Do it before drying and again after.",
        },
        Principle {
            id: "measured_or_inferred",
            title: "Keep what was measured apart from what was inferred",
            rule: "Every statement has a source: the file, the printer, a photograph, what the operator said, or general experience. Say which. An inference stated as a measurement is how a wrong answer gets trusted.",
            brief: "Say where the evidence for each cause comes from (`basis`); never state an inference as a measurement.",
            example: "Measured: 197 of 221 mm of a solid layer had nothing under it. Inferred, and labelled as such: the thick strands in the photo are those lines, judged from their thickness, length and position.",
        },
        Principle {
            id: "number_place_reason",
            title: "Give every change a number, a place and a reason",
            rule: "A change is a setting, what it is now, what to set it to, where to click, and the evidence for it. 'Lower the temperature' is not a change. Where a value has not been measured, say that instead of inventing one.",
            brief: "Every change is a setting, its current value, a new value and the evidence for it; if a value is unmeasured, say so.",
            example: "Nozzle temperature: 280 to 260 °C, the temperature the maker printed its own test parts at. Max volumetric speed: 65 to 12 mm³/s, which is 100 mm/s at this line size, the top of the maker's range.",
        },
        Principle {
            id: "one_change",
            title: "Change one thing, then measure",
            rule: "Order the list. Everything after the first item waits until the first has been printed and looked at. Two changes at once teach nothing about either.",
            brief: "Order the changes; later ones wait until the first has been printed and judged.",
            example: "The first step was drying the spool, with the same purge before and after, so that one change could be judged on its own.",
        },
        Principle {
            id: "copied_is_a_guess",
            title: "Treat a copied value as a guess",
            rule: "A default was chosen for somebody else's nozzle, and a value carried over from another spool was measured for that spool. Find out where a number came from before trusting it.",
            brief: "A default, or a value carried over from another filament, is a guess until it is measured for this one.",
            example: "Pressure advance was 0.015, the same as the silk PLA profile: carried over, never measured for this filament. Classic walls are another slicer's default, chosen for a 0.42 mm line; this nozzle lays 0.69 mm.",
        },
        Principle {
            id: "lever_is_connected",
            title: "Check that the lever is connected",
            rule: "A test that cannot change the outcome teaches the wrong lesson. Before pulling a lever, confirm it reaches the thing: read what the setting really does, and check that nothing downstream overwrites it.",
            brief: "Do not propose a test that cannot change the outcome: a setting that does not reach the feature, or a value the file overwrites.",
            example: "'Apply gap fill: Nowhere' was already set, and the slicer's own text says it does not reach the gap fill between walls. A typed acceleration limit is overwritten by a file that sets acceleration 8,408 times.",
        },
        Principle {
            id: "keep_the_instrument",
            title: "Keep the instrument and run it again",
            rule: "A fix is confirmed when the number that indicted the print moves, not when the next print looks better. Run the same checks on the re-slice before printing it.",
            brief: "Say which number should move if a change works, so the same check can be run on the re-slice.",
            example: "The parser was kept so the same counts can be run on the re-slice: trips between parts, lines over nothing, gap-fill pieces. Whether a change did what it was for is read from those.",
        },
    ]
}

/// Look a rule up by id.
#[must_use]
pub fn principle(id: &str) -> Option<&'static Principle> {
    principles().iter().find(|p| p.id == id)
}

/// The method as the model is given it: numbered, without the worked case.
#[must_use]
pub fn prompt_section() -> String {
    let mut s = String::from(
        "METHOD\nWork in this order. Each step exists because skipping it produced a confident wrong answer.\n",
    );
    for (i, p) in principles().iter().enumerate() {
        s.push_str(&format!("M{}. {}. {}\n", i + 1, p.title, p.brief));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_method_is_short_enough_to_follow() {
        let all = principles();
        assert!(
            (8..=14).contains(&all.len()),
            "a method nobody can hold in their head is not one: {}",
            all.len()
        );
        let mut ids: Vec<&str> = all.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), all.len(), "duplicate principle id");
        for p in all {
            assert!(!p.title.ends_with('.'), "{}: a title, not a sentence", p.id);
            assert!(p.rule.len() < 420, "{}: say it shorter", p.id);
            assert!(
                !p.brief.is_empty() && p.brief.len() < 230,
                "{}: one line for the model",
                p.id
            );
            assert!(!p.example.is_empty(), "{}: no worked case", p.id);
            assert_eq!(principle(p.id), Some(p));
        }
        assert_eq!(principle("vibes"), None);
    }

    #[test]
    fn the_document_and_the_code_state_the_same_method() {
        // docs/DEBUGGING.md is the long form. If a rule is added, renamed or
        // dropped here, the document has to follow — and the other way round.
        let doc = include_str!("../../../docs/DEBUGGING.md");
        for (i, p) in principles().iter().enumerate() {
            let heading = format!("## {}. {}", i + 1, p.title);
            assert!(
                doc.contains(&heading),
                "docs/DEBUGGING.md has no section {heading:?}"
            );
        }
    }

    #[test]
    fn the_prompt_carries_every_rule_and_no_worked_case() {
        let text = prompt_section();
        for p in principles() {
            assert!(text.contains(p.title), "{}", p.id);
        }
        assert!(text.contains("M12."));
        assert!(
            !text.contains("272"),
            "the worked case is for people; the model gets its own evidence"
        );
        assert!(
            text.contains("`ruled_out`") && text.contains("`checks`") && text.contains("`basis`")
        );
        assert!(text.len() < 2600, "{} bytes", text.len());
    }
}
