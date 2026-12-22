//! Reading the record back.
//!
//! Every run is appended to one JSON Lines file ([`crate::record_to_disk`]).
//! That file is the corpus the project exists to build, and it is also the only
//! place a finished diagnosis lives once the page that asked for it is closed —
//! a phone that locked mid-run, a tab that was refreshed. These two readers are
//! what let a report be found again: the newest few as a list, and one by id.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// How much of the end of the record is read for the list of recent runs. A
/// record line is ten to thirty kilobytes; this is a few hundred of them.
const TAIL_BYTES: u64 = 8 * 1024 * 1024;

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
        "headline": headline(d.get("summary").and_then(Value::as_str).unwrap_or_default()),
        "primary": d.pointer("/agreement/primary"),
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

/// The newest `limit` runs, newest first, as [`row`]s.
///
/// Only the end of the file is read: the list is of recent runs, and the
/// record of a year of printing should not be parsed to draw five rows.
#[must_use]
pub fn recent(path: &Path, limit: usize) -> Vec<Value> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // The read began mid-line; what is left of that line is not a record.
        lines.remove(0);
    }
    lines
        .iter()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|rec| row(&rec))
        .take(limit)
        .collect()
}

/// One run by id. `None` when the record has no such run.
#[must_use]
pub fn find(path: &Path, id: &str) -> Option<Value> {
    if id.is_empty() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut found = None;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            continue;
        };
        // A substring test first: parsing every line of a large record to find
        // one of them is the slow way.
        if !line.contains(id) {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<Value>(&line) {
            if rec.get("id").and_then(Value::as_str) == Some(id) {
                // Ids are unique; a later line with the same one would be a
                // rewrite, and the later one is the one to show.
                found = Some(rec);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pl-record-{name}-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        ))
    }

    fn rec(id: &str, file: &str) -> Value {
        json!({
            "id": id, "at": "2026-12-21T18:30:12Z", "printer": "voron", "file": file,
            "model": "qwen-vl",
            "evidence": {"findings": [{"id": "nozzle_hot"}, {"id": "limit_limits_nothing"}]},
            "diagnosis": {
                "summary": "The nozzle oozed on every move. Lower the temperature first.\n\n[All 3 samples named stringing.]",
                "changes": [{"label": "Nozzle temperature", "current": "280", "value": 260.0, "unit": "°C"}],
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
    fn recent_runs_come_back_newest_first_and_a_torn_line_is_skipped() {
        let path = scratch("recent");
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0..7 {
            writeln!(
                f,
                "{}",
                rec(&format!("diag-{i}"), &format!("part{i}.gcode"))
            )
            .unwrap();
        }
        writeln!(f, "{{\"id\": \"diag-torn\", \"diagnosis\": {{").unwrap();
        drop(f);

        let rows = recent(&path, 3);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["id"], "diag-6", "newest first");
        assert_eq!(rows[2]["id"], "diag-4");
        assert_eq!(rows[0]["headline"], "The nozzle oozed on every move.");
        assert_eq!(rows[0]["primary"], "stringing");
        assert_eq!(rows[0]["findings"], 2);
        assert_eq!(rows[0]["first_change"]["label"], "Nozzle temperature");
        assert_eq!(rows[0]["first_change"]["value"], 260.0);
        assert!(recent(&path, 50).len() == 7, "the torn line is not a run");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_run_is_found_by_its_id_and_only_by_its_id() {
        let path = scratch("find");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", rec("diag-1", "a.gcode")).unwrap();
        // The id of another run appearing inside a record is not that run.
        writeln!(f, "{}", rec("diag-2", "copy-of-diag-1.gcode")).unwrap();
        drop(f);

        assert_eq!(find(&path, "diag-1").unwrap()["file"], "a.gcode");
        assert_eq!(
            find(&path, "diag-2").unwrap()["file"],
            "copy-of-diag-1.gcode"
        );
        assert!(find(&path, "diag-3").is_none());
        assert!(find(&path, "").is_none());
        assert!(find(Path::new("/nonexistent/record.jsonl"), "diag-1").is_none());
        assert!(recent(Path::new("/nonexistent/record.jsonl"), 5).is_empty());
        let _ = std::fs::remove_file(&path);
    }
}
