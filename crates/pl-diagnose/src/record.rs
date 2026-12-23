//! What a recorded report is reduced to: the row a list shows, and the text a
//! search reads. [`crate::store`] keeps both beside the report.

use serde_json::{json, Value};

/// The first sentence of a summary, without the sampling note appended to it.
#[must_use]
pub fn headline(summary: &str) -> String {
    let prose = summary.split("\n\n[").next().unwrap_or(summary).trim();
    // A summary that is only the sampling note has no sentence to show.
    if prose.starts_with('[') {
        return String::new();
    }
    let end = prose
        .char_indices()
        .find(|(i, c)| {
            matches!(c, '.' | '!' | '?')
                && prose[i + c.len_utf8()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .map_or(prose.len(), |(i, c)| i + c.len_utf8());
    prose[..end].to_string()
}

/// One record reduced to what a list of runs shows.
#[must_use]
pub fn row(rec: &Value) -> Option<Value> {
    let id = rec.get("id")?.as_str()?;
    let d = rec.get("diagnosis")?;
    let first = d
        .get("changes")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    Some(json!({
        "id": id,
        "at": rec.get("at").or_else(|| rec.get("created_at")),
        "printer": rec.get("printer"),
        "file": rec.get("file"),
        "model": rec.get("model"),
        "model_seconds": rec.get("model_seconds"),
        "headline": headline(d.get("summary").and_then(Value::as_str).unwrap_or_default()),
        "primary": d.pointer("/agreement/primary"),
        // The other faults it named, for a row to say there was more than one.
        "also": d.get("causes").and_then(Value::as_array).map(|a| {
            let first = d.pointer("/agreement/primary").and_then(Value::as_str);
            let mut names: Vec<&str> = Vec::new();
            for f in a.iter().filter_map(|c| c.get("fault").and_then(Value::as_str)) {
                if Some(f) != first && !names.contains(&f) {
                    names.push(f);
                }
            }
            names
        }),
        "votes": d.pointer("/agreement/votes"),
        "usable": d.pointer("/agreement/usable"),
        "changes": d.get("changes").and_then(Value::as_array).map_or(0, Vec::len),
        "findings": rec
            .pointer("/evidence/findings")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        "first_change": first.map(|c| json!({
            "label": c.get("label"),
            "current": c.get("current"),
            "value": c.get("value"),
            "value_text": c.get("value_text"),
            "unit": c.get("unit"),
        })),
    }))
}

/// What a search looks through, in lower case: the file, the printer, the
/// filament, the model, the verdict and its causes, the changes, what the
/// operator wrote, and the id.
///
/// Not the findings or the prompt's numbers. Every report on a file with walls
/// mentions a wall, so a search over those would find everything.
#[must_use]
pub fn search_text(rec: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut add = |v: Option<&Value>| {
        if let Some(s) = v.and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            parts.push(s.to_string());
        }
    };
    for at in [
        "/id",
        "/file",
        "/printer",
        "/model",
        "/evidence/printer/label",
        "/evidence/notes",
        "/evidence/sliced_with/filament_profile",
        "/evidence/sliced_with/filament_type",
        "/evidence/source/filename",
        "/evidence/source/message",
    ] {
        add(rec.pointer(at));
    }
    let d = rec.get("diagnosis");
    // Without the note about sampling: it names every fault that was voted
    // for, and the word "samples" in every report.
    let summary = d
        .and_then(|d| d.get("summary"))
        .and_then(Value::as_str)
        .map(|s| Value::from(s.split("\n\n[").next().unwrap_or(s)));
    add(summary.as_ref());
    let list = |key: &str| {
        d.and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    // A fault is `under_extrusion` in the record and "Under extrusion" on the
    // page: found by either.
    let mut faults: Vec<Value> = list("causes")
        .iter()
        .filter_map(|c| c.get("fault").cloned())
        .collect();
    faults.extend(d.and_then(|d| d.pointer("/agreement/primary")).cloned());
    for f in &faults {
        add(Some(f));
        let spaced = f.as_str().map(|s| Value::from(s.replace('_', " ")));
        add(spaced.as_ref());
    }
    for c in list("changes") {
        for key in ["label", "key", "value_text", "current"] {
            add(c.get(key));
        }
        let value = c.get("value").and_then(Value::as_f64);
        add(value.map(|v| Value::from(v.to_string())).as_ref());
    }
    parts.join("\n").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, file: &str) -> Value {
        json!({
            "id": id, "at": "2026-12-21T18:30:12Z", "printer": "voron", "file": file,
            "model": "qwen-vl",
            "evidence": {"findings": [{"id": "nozzle_hot"}, {"id": "limit_limits_nothing"}]},
            "diagnosis": {
                "summary": "The nozzle oozed on every move. Lower the temperature first.\n\n[All 3 samples named stringing.]",
                "changes": [{"label": "Nozzle temperature", "current": "280", "value": 260.0, "unit": "°C"}],
                "causes": [{"fault": "stringing"}, {"fault": "blobs_and_zits"}],
                "agreement": {"primary": "stringing", "votes": 3, "usable": 3}
            }
        })
    }

    #[test]
    fn the_headline_is_the_first_sentence_and_not_the_sampling_note() {
        assert_eq!(
            headline("The nozzle oozed on every move. Lower it.\n\n[All 3 samples named x.]"),
            "The nozzle oozed on every move."
        );
        assert_eq!(headline("Flow is 34.5% over. Next."), "Flow is 34.5% over.");
        assert_eq!(headline("no full stop"), "no full stop");
        assert_eq!(headline("[3 samples, none named a top fault.]"), "");
        assert_eq!(headline("\n\n[3 samples, none named a top fault.]"), "");
        assert_eq!(headline(""), "");
    }

    #[test]
    fn a_row_says_what_a_list_needs() {
        let r = row(&rec("diag-6", "part.gcode")).unwrap();
        assert_eq!(r["id"], "diag-6");
        assert_eq!(r["headline"], "The nozzle oozed on every move.");
        assert_eq!(r["primary"], "stringing");
        assert_eq!(r["also"], json!(["blobs_and_zits"]));
        assert_eq!(r["findings"], 2);
        assert_eq!(r["first_change"]["label"], "Nozzle temperature");
        assert_eq!(r["first_change"]["value"], 260.0);
        assert!(row(&json!({"id": "x"})).is_none(), "no diagnosis, no row");
    }

    #[test]
    fn a_search_reads_what_a_person_would_type_and_not_the_boilerplate() {
        let mut r = rec("diag-6", "3_Cats_ASA.gcode");
        r["evidence"]["notes"] = json!("Zits on the TEXT face");
        r["evidence"]["sliced_with"] = json!({"filament_profile": "ERYONE ASA-CF"});
        let t = search_text(&r);
        for want in [
            "3_cats_asa",
            "zits on the text",
            "blobs_and_zits",
            "blobs and zits",
            "eryone",
            "nozzle temperature",
            "260",
            "oozed",
            "voron",
            "diag-6",
        ] {
            assert!(t.contains(want), "{want:?} is not in {t}");
        }
        assert!(
            !t.contains("samples"),
            "the sampling note is on every report"
        );
        assert!(!t.contains("limit_limits_nothing"));
    }
}
