//! Where finished reports are kept: one SQLite file.
//!
//! Reports used to be lines appended to a JSON Lines file. That is a fine log
//! and a poor cabinet: finding one, filtering by printer or taking one out all
//! meant reading or rewriting the whole of it, and at thousands of reports the
//! list only ever saw the end. Here each report is a row. What a list shows
//! and what a search reads sit in one small table, the full reports in another,
//! so a search over thousands never touches the tens of megabytes behind them.
//!
//! Three promises:
//!
//! - **Nothing already recorded is lost.** A JSON Lines record found beside the
//!   store is read in at start-up and kept, renamed, as a backup.
//! - **Deleted means gone.** The row is overwritten on disk, its photos are
//!   removed, and so is its line in that backup.
//! - **A delete cannot lose a report being saved.** Both are transactions on
//!   one connection behind one lock.
//!
//! `printlab reports export` writes the JSON Lines back out, for `grep`, for
//! diffs, and for anything else that reads the old format.

use crate::record;
use rusqlite::{params, params_from_iter, types::Value as Sql, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Bumped when a stored column has to be worked out again from the reports.
const SCHEMA_VERSION: i64 = 1;

/// Anything that can go wrong with the store.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused.
    #[error("the report store: {0}")]
    Db(#[from] rusqlite::Error),
    /// A file beside it could not be read, written or removed.
    #[error("{path}: {source}")]
    Io {
        /// Which file.
        path: String,
        /// The operating system's reason.
        source: std::io::Error,
    },
    /// The report has no id or no time, so it could not be found again.
    #[error("not a report: {0}")]
    NotAReport(&'static str),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.display().to_string(),
        source,
    }
}

/// What to list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// Words that must all appear. A date (`2026-12-22`, `2026-12`) selects by
    /// day or month instead.
    pub text: String,
    /// Only this printer's. `Some("")` is the reports made with no printer.
    pub printer: Option<String>,
    /// The reader's clock, minutes east of UTC, so that a date means their day.
    pub utc_offset_minutes: i64,
    /// How many rows to return.
    pub limit: usize,
    /// How many to pass over first.
    pub offset: usize,
}

/// One page of the list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    /// The rows, newest first, as [`record::row`] makes them.
    pub rows: Vec<Value>,
    /// How many reports match.
    pub total: usize,
    /// How many there are, whatever was asked.
    pub all: usize,
    /// Each printer among the reports matching the words, with its count. The
    /// printer filter does not narrow it: it is what the filter is chosen from.
    pub printers: Vec<(String, usize)>,
}

/// What reading an old record in did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Imported {
    /// Reports added.
    pub added: usize,
    /// Reports that were already here.
    pub known: usize,
    /// Lines that are not a report. They stay in the backup.
    pub unreadable: usize,
}

/// The report store.
#[derive(Debug)]
pub struct Store {
    db: Mutex<Connection>,
    path: PathBuf,
    /// The JSON Lines record this store took over from.
    old: PathBuf,
}

/// Where the reports of a record path are kept. The setting has always named a
/// `.jsonl` file, and still may: the store sits beside it under the same name.
#[must_use]
pub fn store_path(record_path: &Path) -> PathBuf {
    record_path.with_extension("db")
}

/// The words of a query, lower-cased, with the dates among them taken out as
/// spans of milliseconds since 1970.
fn terms(q: &Query) -> (Vec<String>, Vec<(i64, i64)>) {
    let mut words = Vec::new();
    let mut spans = Vec::new();
    for word in q.text.split_whitespace() {
        match date_span(word, q.utc_offset_minutes) {
            Some(span) => spans.push(span),
            None => words.push(word.to_lowercase()),
        }
    }
    (words, spans)
}

/// `2026-12-22` or `2026-12` as `[from, to)`, on a clock this far from UTC.
fn date_span(word: &str, offset_minutes: i64) -> Option<(i64, i64)> {
    let parts: Vec<&str> = word.split('-').collect();
    let sized = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let (year, month, day) = match parts.as_slice() {
        [y, m] if sized(y, 4) && sized(m, 2) => (y, m, None),
        [y, m, d] if sized(y, 4) && sized(m, 2) && sized(d, 2) => (y, m, Some(d)),
        _ => return None,
    };
    let month = time::Month::try_from(month.parse::<u8>().ok()?).ok()?;
    let year: i32 = year.parse().ok()?;
    let first = match day {
        Some(d) => time::Date::from_calendar_date(year, month, d.parse().ok()?).ok()?,
        None => time::Date::from_calendar_date(year, month, 1).ok()?,
    };
    let days = if day.is_some() {
        1
    } else {
        i64::from(month.length(year))
    };
    let start = first.midnight().assume_utc().unix_timestamp() - offset_minutes * 60;
    Some((start * 1000, (start + days * 86_400) * 1000))
}

fn millis(at: &str) -> Option<i64> {
    let t = time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok()?;
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok()
}

/// Whether an id is safe to use as a folder name.
fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Pick a page out of reports held in memory, by the same rules as the store.
/// For a service that records nothing. `reports` is newest first.
#[must_use]
pub fn page_of(reports: &[&Value], q: &Query) -> Page {
    let (words, spans) = terms(q);
    let mut page = Page::default();
    for rec in reports {
        let Some(row) = record::row(rec) else {
            continue;
        };
        page.all += 1;
        let text = record::search_text(rec);
        let at = row["at"].as_str().and_then(millis).unwrap_or(0);
        if !words.iter().all(|w| text.contains(w.as_str()))
            || !spans.iter().all(|(from, to)| (*from..*to).contains(&at))
        {
            continue;
        }
        let printer = row["printer"].as_str().unwrap_or_default().to_string();
        match page.printers.iter_mut().find(|(name, _)| *name == printer) {
            Some((_, n)) => *n += 1,
            None => page.printers.push((printer.clone(), 1)),
        }
        if q.printer.as_ref().is_some_and(|p| *p != printer) {
            continue;
        }
        if page.total >= q.offset && page.rows.len() < q.limit {
            page.rows.push(row);
        }
        page.total += 1;
    }
    page.printers.sort();
    page
}

impl Store {
    /// Open the store that belongs to a record path, making it if it is not
    /// there, and take in the JSON Lines record beside it if there is one.
    pub fn open(record_path: &Path) -> Result<(Self, Imported), Error> {
        let path = store_path(record_path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(io(parent))?;
        }
        let db = Connection::open(&path)?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        // Before the first table: the file gives back the space of what is
        // deleted, and what is deleted is overwritten rather than unlinked.
        db.pragma_update(None, "auto_vacuum", "FULL")?;
        db.pragma_update(None, "secure_delete", "ON")?;
        // One file, so that a copy of it is a backup. There is one writer and
        // a write every few minutes; a second log file would buy nothing.
        db.pragma_update_and_check(None, "journal_mode", "TRUNCATE", |_| Ok(()))?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS reports (
                 seq     INTEGER PRIMARY KEY,
                 id      TEXT NOT NULL UNIQUE,
                 at_ms   INTEGER NOT NULL,
                 printer TEXT NOT NULL,
                 row     TEXT NOT NULL,
                 search  TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS reports_by_time ON reports (at_ms DESC, seq DESC);
             CREATE INDEX IF NOT EXISTS reports_by_printer
                 ON reports (printer, at_ms DESC, seq DESC);
             CREATE TABLE IF NOT EXISTS bodies (
                 seq  INTEGER PRIMARY KEY REFERENCES reports (seq) ON DELETE CASCADE,
                 body TEXT NOT NULL
             );
             COMMIT;",
        )?;
        let store = Self {
            db: Mutex::new(db),
            path,
            old: record_path.to_path_buf(),
        };
        store.refresh()?;
        let imported = store.take_in_old()?;
        Ok((store, imported))
    }

    /// Open a store that is there, to read from it while the service runs.
    /// Nothing is made, read in or brought up to date.
    pub fn open_existing(path: &Path) -> Result<Self, Error> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(Self {
            db: Mutex::new(db),
            path: path.to_path_buf(),
            old: path.to_path_buf(),
        })
    }

    /// The database file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The old record after it has been read in.
    fn backup(&self) -> PathBuf {
        let mut name = self.old.as_os_str().to_owned();
        name.push(".imported");
        PathBuf::from(name)
    }

    /// Work the list rows and the search text out again when this version of
    /// the program makes them differently from the one that wrote them.
    fn refresh(&self) -> Result<(), Error> {
        let mut db = self.db();
        let was: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if was == SCHEMA_VERSION {
            return Ok(());
        }
        let tx = db.transaction()?;
        {
            let mut read = tx.prepare("SELECT seq, body FROM bodies")?;
            let mut write =
                tx.prepare("UPDATE reports SET row = ?2, search = ?3 WHERE seq = ?1")?;
            let mut rows = read.query([])?;
            while let Some(r) = rows.next()? {
                let seq: i64 = r.get(0)?;
                let body: String = r.get(1)?;
                if let Some((rec, row)) = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|rec| record::row(&rec).map(|row| (rec, row)))
                {
                    write.execute(params![seq, row.to_string(), record::search_text(&rec)])?;
                }
            }
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    /// Put one report in. `replace` lets a later copy of the same report win.
    fn put(db: &Connection, rec: &Value, body: &str, replace: bool) -> Result<bool, Error> {
        let row = record::row(rec).ok_or(Error::NotAReport("no id or no diagnosis"))?;
        let id = row["id"].as_str().unwrap_or_default();
        let at = row["at"]
            .as_str()
            .and_then(millis)
            .ok_or(Error::NotAReport("no time"))?;
        if replace {
            db.prepare_cached("DELETE FROM reports WHERE id = ?1")?
                .execute([id])?;
        }
        let added = db
            .prepare_cached(
                "INSERT INTO reports (id, at_ms, printer, row, search) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (id) DO NOTHING",
            )?
            .execute(params![
                id,
                at,
                row["printer"].as_str().unwrap_or_default(),
                row.to_string(),
                record::search_text(rec),
            ])?;
        if added == 0 {
            return Ok(false);
        }
        db.prepare_cached("INSERT INTO bodies (seq, body) VALUES (?1, ?2)")?
            .execute(params![db.last_insert_rowid(), body])?;
        Ok(true)
    }

    /// Save a finished report: its record, and its photos when they are given.
    pub fn add(&self, rec: &Value, photos: &[(String, Vec<u8>)]) -> Result<(), Error> {
        let id = rec.get("id").and_then(Value::as_str).unwrap_or_default();
        if !plain_id(id) {
            return Err(Error::NotAReport("its id is not a plain name"));
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        if !Self::put(&tx, rec, &rec.to_string(), false)? {
            return Err(Error::NotAReport("another report has the same id"));
        }
        if !photos.is_empty() {
            let dir = self.photo_dir(id);
            let saved = std::fs::create_dir_all(&dir).and_then(|()| {
                photos
                    .iter()
                    .try_for_each(|(name, bytes)| std::fs::write(dir.join(name), bytes))
            });
            if let Err(e) = saved {
                // Neither half of a report without the other.
                let _ = std::fs::remove_dir_all(&dir);
                return Err(io(&dir)(e));
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The folder a report's photos are saved in.
    fn photo_dir(&self, id: &str) -> PathBuf {
        self.path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(id)
    }

    /// One page of the list.
    pub fn list(&self, q: &Query) -> Result<Page, Error> {
        let (words, spans) = terms(q);
        let mut clauses: Vec<&str> = Vec::new();
        let mut args: Vec<Sql> = Vec::new();
        // Dates first: they are cheap to test and may spare the text scan.
        for (from, to) in spans {
            clauses.push("at_ms >= ? AND at_ms < ?");
            args.push(from.into());
            args.push(to.into());
        }
        for w in words {
            // `instr`, not LIKE: `%` and `_` are characters in a file name.
            clauses.push("instr(search, ?) > 0");
            args.push(w.into());
        }
        let and = |clauses: &[&str]| {
            if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            }
        };
        let db = self.db();
        let all: i64 = db.query_row("SELECT count(*) FROM reports", [], |r| r.get(0))?;
        let mut printers: Vec<(String, usize)> = Vec::new();
        {
            let sql = format!(
                "SELECT printer, count(*) FROM reports{} GROUP BY printer ORDER BY printer",
                and(&clauses)
            );
            let mut stmt = db.prepare_cached(&sql)?;
            let mut rows = stmt.query(params_from_iter(args.iter()))?;
            while let Some(r) = rows.next()? {
                printers.push((r.get(0)?, usize::try_from(r.get::<_, i64>(1)?).unwrap_or(0)));
            }
        }
        // Every match belongs to one printer, so the counts are the total.
        let total = printers
            .iter()
            .filter(|(name, _)| q.printer.as_ref().is_none_or(|p| p == name))
            .map(|(_, n)| n)
            .sum();
        if let Some(p) = &q.printer {
            clauses.push("printer = ?");
            args.push(p.clone().into());
        }
        args.push(i64::try_from(q.limit).unwrap_or(i64::MAX).into());
        args.push(i64::try_from(q.offset).unwrap_or(i64::MAX).into());
        let sql = format!(
            "SELECT row FROM reports{} ORDER BY at_ms DESC, seq DESC LIMIT ? OFFSET ?",
            and(&clauses)
        );
        let mut stmt = db.prepare_cached(&sql)?;
        let mut found = stmt.query(params_from_iter(args.iter()))?;
        let mut rows = Vec::new();
        while let Some(r) = found.next()? {
            if let Ok(row) = serde_json::from_str(&r.get::<_, String>(0)?) {
                rows.push(row);
            }
        }
        Ok(Page {
            rows,
            total,
            all: usize::try_from(all).unwrap_or(0),
            printers,
        })
    }

    /// One report's record by id.
    pub fn get(&self, id: &str) -> Result<Option<Value>, Error> {
        let body: Option<String> = self
            .db()
            .prepare_cached(
                "SELECT body FROM bodies JOIN reports USING (seq) WHERE reports.id = ?1",
            )?
            .query_row([id], |r| r.get(0))
            .optional()?;
        Ok(body.and_then(|b| serde_json::from_str(&b).ok()))
    }

    /// Delete these reports for good. Returns the ids that were there.
    ///
    /// The copies outside the database go first. If one of them cannot be
    /// removed the report stays, and stays listed, so that it can be tried
    /// again: "deleted" is never said of something still on the disk.
    pub fn delete(&self, ids: &[String]) -> Result<Vec<String>, Error> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut gone = Vec::new();
        for id in ids {
            let n = tx
                .prepare_cached("DELETE FROM reports WHERE id = ?1")?
                .execute([id])?;
            if n > 0 {
                gone.push(id.clone());
            }
        }
        if gone.is_empty() {
            return Ok(gone);
        }
        self.strike_from_backup(&gone)?;
        for id in gone.iter().filter(|id| plain_id(id)) {
            let dir = self.photo_dir(id);
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(&dir)(e)),
                _ => {}
            }
        }
        tx.commit()?;
        Ok(gone)
    }

    /// Take these reports' lines out of the imported record.
    fn strike_from_backup(&self, ids: &[String]) -> Result<(), Error> {
        let path = self.backup();
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io(&path)(e)),
        };
        let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let tmp = path.with_extension("tmp");
        let mut struck = false;
        let mut kept = false;
        let copy = || -> std::io::Result<()> {
            let mut out = BufWriter::new(std::fs::File::create(&tmp)?);
            for line in BufReader::new(file).split(b'\n') {
                let line = line?;
                if line.is_empty() {
                    continue;
                }
                // Named somewhere in the line first: reading every line of a
                // large record as JSON to strike one is the slow way.
                let text = String::from_utf8_lossy(&line);
                let named = ids.iter().any(|id| text.contains(id));
                if named && line_id(&line).is_some_and(|id| ids.contains(id.as_str())) {
                    struck = true;
                    continue;
                }
                kept = true;
                out.write_all(&line)?;
                out.write_all(b"\n")?;
            }
            out.into_inner().map_err(|e| e.into_error())?.sync_all()
        };
        copy().map_err(io(&tmp))?;
        if struck && kept {
            std::fs::rename(&tmp, &path).map_err(io(&path))
        } else {
            std::fs::remove_file(&tmp).map_err(io(&tmp))?;
            if struck {
                std::fs::remove_file(&path).map_err(io(&path))?;
            }
            Ok(())
        }
    }

    /// Read the JSON Lines record in, then set it aside as a backup.
    ///
    /// All of it or none: a crash half way leaves the record as it was, and
    /// the next start reads it again. Reports that are already here are passed
    /// over, so reading one twice changes nothing.
    fn take_in_old(&self) -> Result<Imported, Error> {
        let mut done = Imported::default();
        if self.old == self.path || !self.old.is_file() {
            return Ok(done);
        }
        let file = std::fs::File::open(&self.old).map_err(io(&self.old))?;
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let mut mine: HashSet<String> = HashSet::new();
            for line in BufReader::new(file).split(b'\n') {
                let line = line.map_err(io(&self.old))?;
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let text = String::from_utf8_lossy(&line);
                let Ok(rec) = serde_json::from_str::<Value>(&text) else {
                    done.unreadable += 1;
                    continue;
                };
                let id = rec["id"].as_str().unwrap_or_default().to_string();
                // The same id twice in one record is a rewrite: the later wins.
                let again = mine.contains(&id);
                match Self::put(&tx, &rec, text.trim(), again) {
                    Ok(true) => {
                        if !again {
                            done.added += 1;
                        }
                        mine.insert(id);
                    }
                    Ok(false) => done.known += 1,
                    Err(Error::NotAReport(_)) => done.unreadable += 1,
                    Err(e) => return Err(e),
                }
            }
            tx.commit()?;
        }
        let backup = self.backup();
        if backup.exists() {
            // An older version ran again after the first import and wrote a new
            // record: its lines join the ones already set aside.
            let add = || -> std::io::Result<()> {
                let mut from = std::fs::File::open(&self.old)?;
                let mut to = std::fs::OpenOptions::new().append(true).open(&backup)?;
                std::io::copy(&mut from, &mut to)?;
                to.sync_all()
            };
            add().map_err(io(&backup))?;
            std::fs::remove_file(&self.old).map_err(io(&self.old))?;
        } else {
            std::fs::rename(&self.old, &backup).map_err(io(&backup))?;
        }
        Ok(done)
    }

    /// Write every report as JSON Lines, oldest first. Returns how many.
    pub fn export(&self, out: &mut dyn Write) -> Result<usize, Error> {
        let db = self.db();
        let mut stmt =
            db.prepare("SELECT body FROM bodies JOIN reports USING (seq) ORDER BY at_ms, seq")?;
        let mut rows = stmt.query([])?;
        let mut n = 0;
        while let Some(r) = rows.next()? {
            writeln!(out, "{}", r.get::<_, String>(0)?).map_err(io(Path::new("export")))?;
            n += 1;
        }
        Ok(n)
    }
}

/// The id in a line of the old record, without needing the line to be whole.
fn line_id(line: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(line)
        .ok()?
        .get("id")?
        .as_str()
        .map(str::to_string)
}

/// The page as the API sends it.
impl Page {
    /// As JSON, with the paging a client needs to ask for the next one.
    #[must_use]
    pub fn to_json(&self, q: &Query) -> Value {
        let shown = q.offset + self.rows.len();
        json!({
            "reports": self.rows,
            "total": self.total,
            "all": self.all,
            "offset": q.offset,
            "limit": q.limit,
            "has_more": !self.rows.is_empty() && shown < self.total,
            "printers": self.printers.iter()
                .map(|(name, n)| json!({"name": name, "count": n}))
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pl-store-{name}-{}-{}",
                std::process::id(),
                time::OffsetDateTime::now_utc().unix_timestamp_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn record(&self) -> PathBuf {
            self.0.join("diagnoses.jsonl")
        }
        fn open(&self) -> Store {
            Store::open(&self.record()).unwrap().0
        }
        /// Every byte under the folder, to look for what should be gone.
        fn bytes(&self) -> Vec<u8> {
            fn walk(dir: &Path, out: &mut Vec<u8>) {
                for e in std::fs::read_dir(dir).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else {
                        out.extend(std::fs::read(&p).unwrap());
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.0, &mut out);
            out
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn rec(n: usize, printer: Option<&str>, file: &str, notes: &str) -> Value {
        json!({
            "id": format!("diag-2026122{}T1200{:02}Z-000", n % 10, n % 60),
            "at": format!("2026-12-2{}T12:00:{:02}Z", n % 10, n % 60),
            "printer": printer,
            "file": file,
            "model": "m",
            "evidence": {"notes": notes, "findings": []},
            "diagnosis": {
                "summary": "Strings between the parts. More.",
                "causes": [{"fault": "stringing", "evidence": "272 trips"}],
                "changes": [{"label": "Nozzle temperature", "value": 260.0}],
                "agreement": {"primary": "stringing", "votes": 3, "usable": 3},
            },
        })
    }

    fn ask(text: &str, printer: Option<&str>) -> Query {
        Query {
            text: text.into(),
            printer: printer.map(str::to_string),
            limit: 100,
            ..Query::default()
        }
    }

    fn has(hay: &[u8], needle: &str) -> bool {
        hay.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    #[test]
    fn search_filter_and_paging_see_every_report() {
        let s = Scratch::new("list");
        let store = s.open();
        store
            .add(&rec(1, Some("voron"), "Cats_ASA.gcode", "damp"), &[])
            .unwrap();
        store
            .add(&rec(2, Some("mini"), "benchy.gcode", "100% dry"), &[])
            .unwrap();
        store
            .add(&rec(3, Some("voron"), "benchy.gcode", ""), &[])
            .unwrap();
        store.add(&rec(4, None, "loose.gcode", ""), &[]).unwrap();
        let total = |t: &str, p: Option<&str>| store.list(&ask(t, p)).unwrap().total;
        assert_eq!(total("", None), 4);
        assert_eq!(total("cats", None), 1, "part of a name, whatever its case");
        assert_eq!(total("s_a", None), 1, "an underscore is a character");
        assert_eq!(total("_enchy", None), 0, "and not a wildcard");
        assert_eq!(total("100%", None), 1);
        assert_eq!(total("benchy voron", None), 1, "every word has to be there");
        assert_eq!(total("stringing", None), 4);
        assert_eq!(total("2026-12-22", None), 1);
        assert_eq!(total("2026-12", None), 4);
        assert_eq!(
            total("2026-13", None),
            0,
            "not a month: a word like any other"
        );
        assert_eq!(total("", Some("voron")), 2);
        assert_eq!(total("", Some("")), 1, "the one with no printer");

        let page = store.list(&ask("benchy", Some("mini"))).unwrap();
        assert_eq!((page.total, page.all), (1, 4));
        assert_eq!(
            page.printers,
            [("mini".to_string(), 1), ("voron".to_string(), 1)],
            "the filter does not narrow what it is chosen from"
        );

        let q = Query {
            limit: 2,
            offset: 1,
            ..Query::default()
        };
        let page = store.list(&q).unwrap();
        let files: Vec<_> = page
            .rows
            .iter()
            .map(|r| r["file"].as_str().unwrap())
            .collect();
        assert_eq!(files, ["benchy.gcode", "benchy.gcode"], "newest first");
        assert_eq!(page.to_json(&q)["has_more"], true);
        let last = Query {
            limit: 2,
            offset: 2,
            ..Query::default()
        };
        assert_eq!(store.list(&last).unwrap().to_json(&last)["has_more"], false);
    }

    #[test]
    fn a_date_is_the_readers_day() {
        // 03:00 UTC on the 23rd is still the evening of the 22nd in New York.
        let mut r = rec(1, None, "a.gcode", "");
        r["at"] = json!("2026-12-23T03:00:00.123456789Z");
        let q = |text: &str, offset| Query {
            text: text.into(),
            utc_offset_minutes: offset,
            limit: 9,
            ..Query::default()
        };
        for page in [
            |q: &Query, r: &Value| page_of(&[r], q).total,
            |q: &Query, r: &Value| {
                let s = Scratch::new("tz");
                let store = s.open();
                store.add(r, &[]).unwrap();
                store.list(q).unwrap().total
            },
        ] {
            assert_eq!(page(&q("2026-12-22", -300), &r), 1);
            assert_eq!(page(&q("2026-12-23", -300), &r), 0);
            assert_eq!(page(&q("2026-12-23", 0), &r), 1);
        }
    }

    #[test]
    fn memory_and_disk_answer_the_same() {
        let s = Scratch::new("same");
        let store = s.open();
        let recs = [
            rec(4, Some("mini"), "benchy.gcode", "x"),
            rec(3, Some("voron"), "cats.gcode", "y"),
            rec(2, None, "benchy.gcode", ""),
        ];
        for r in &recs {
            store.add(r, &[]).unwrap();
        }
        let held: Vec<&Value> = recs.iter().collect();
        for (t, p) in [
            ("", None),
            ("benchy", None),
            ("", Some("voron")),
            ("benchy", Some("")),
            ("2026-12-23", None),
        ] {
            assert_eq!(
                page_of(&held, &ask(t, p)),
                store.list(&ask(t, p)).unwrap(),
                "{t:?} {p:?}"
            );
        }
    }

    #[test]
    fn a_deleted_report_is_not_on_the_disk_any_more() {
        let s = Scratch::new("delete");
        let old = rec(1, Some("voron"), "a.gcode", "XYZZY-old-secret");
        let kept = rec(2, Some("voron"), "b.gcode", "KEEP-me");
        std::fs::write(s.record(), format!("{old}\n{kept}\nnot a line\n")).unwrap();
        let store = s.open();
        let new = rec(3, Some("voron"), "c.gcode", "XYZZY-new-secret");
        let photo = vec![("0-a.jpg".to_string(), b"XYZZY-photo".to_vec())];
        store.add(&new, &photo).unwrap();
        assert!(has(&s.bytes(), "XYZZY-old-secret") && has(&s.bytes(), "XYZZY-photo"));

        let ids: Vec<String> = [&old, &new]
            .iter()
            .map(|r| r["id"].as_str().unwrap().into())
            .collect();
        assert_eq!(store.delete(&ids).unwrap(), ids);
        let bytes = s.bytes();
        assert!(
            !has(&bytes, "XYZZY"),
            "in the store, the backup or a photo folder"
        );
        assert!(has(&bytes, "KEEP-me") && has(&bytes, "not a line"));
        assert!(
            store.delete(&ids).unwrap().is_empty(),
            "nothing left to delete"
        );
        assert_eq!(store.list(&ask("", None)).unwrap().total, 1);
        drop(store);
        assert_eq!(
            s.open().list(&ask("", None)).unwrap().total,
            1,
            "nor after a restart"
        );
    }

    #[test]
    fn an_id_from_an_old_record_cannot_point_outside_the_folder() {
        let s = Scratch::new("escape");
        let mut bad = rec(1, None, "a.gcode", "");
        bad["id"] = json!("../precious");
        let inner = s.0.join("data");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(s.0.join("precious")).unwrap();
        std::fs::write(inner.join("d.jsonl"), format!("{bad}\n")).unwrap();
        let (store, _) = Store::open(&inner.join("d.jsonl")).unwrap();
        assert_eq!(store.delete(&["../precious".into()]).unwrap().len(), 1);
        assert!(s.0.join("precious").is_dir());
        assert!(store.add(&bad, &[]).is_err());
    }

    #[test]
    fn an_old_record_is_read_in_once_and_kept() {
        let s = Scratch::new("import");
        let a = rec(1, Some("voron"), "a.gcode", "first");
        let mut a2 = a.clone();
        a2["evidence"]["notes"] = json!("second");
        let b = rec(2, None, "b.gcode", "");
        std::fs::write(s.record(), format!("{a}\n\n{b}\n{a2}\n{{\"id\":\"cut off")).unwrap();
        let (store, got) = Store::open(&s.record()).unwrap();
        assert_eq!(
            got,
            Imported {
                added: 2,
                known: 0,
                unreadable: 1
            }
        );
        assert_eq!(
            store.get(a["id"].as_str().unwrap()).unwrap().unwrap()["evidence"]["notes"],
            "second"
        );
        assert!(!s.record().exists());
        assert!(store.backup().exists());
        drop(store);

        // The older version ran again for a while and wrote its own record.
        let c = rec(3, None, "c.gcode", "");
        std::fs::write(s.record(), format!("{a}\n{c}\n")).unwrap();
        let (store, got) = Store::open(&s.record()).unwrap();
        assert_eq!(
            got,
            Imported {
                added: 1,
                known: 1,
                unreadable: 0
            }
        );
        assert_eq!(store.list(&ask("", None)).unwrap().total, 3);
        let mut out = Vec::new();
        assert_eq!(store.export(&mut out).unwrap(), 3);
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 3);
    }

    #[test]
    fn deleting_while_others_save_loses_nothing() {
        let s = Scratch::new("race");
        let store = s.open();
        for n in 0..20 {
            let mut r = rec(1, None, "old.gcode", "");
            r["id"] = json!(format!("old-{n}"));
            store.add(&r, &[]).unwrap();
        }
        std::thread::scope(|sc| {
            for t in 0..3 {
                let store = &store;
                sc.spawn(move || {
                    for n in 0..20 {
                        let mut r = rec(2, None, "new.gcode", "");
                        r["id"] = json!(format!("new-{t}-{n}"));
                        store.add(&r, &[]).unwrap();
                    }
                });
            }
            sc.spawn(|| {
                for n in 0..20 {
                    assert_eq!(store.delete(&[format!("old-{n}")]).unwrap().len(), 1);
                }
            });
        });
        assert_eq!(store.list(&ask("new", None)).unwrap().total, 60);
        assert_eq!(store.list(&ask("old", None)).unwrap().total, 0);
    }
}
