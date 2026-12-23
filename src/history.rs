//! Conversations, their transcripts, and their answers. Every line is committed as it arrives,
//! so a crash hours into a meeting loses nothing.
use crate::config;
use rusqlite::{Connection, OptionalExtension, Result, params};
use std::collections::HashSet;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct History(Connection);

pub type Line = (String, String); // who, text

const COMMON: &str = " about also because been could does from have here into just know like make more need only other \
over really said should some tell than that their them then there these they think this want were what when where \
which while will with would your ";

fn words(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4 && !COMMON.contains(&format!(" {w} ")))
        .map(String::from)
        .collect()
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

impl History {
    pub fn open() -> std::result::Result<Self, String> {
        let dir = config::data_dir();
        config::private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Self::open_at(&dir.join("history.db"))
    }

    pub fn open_at(path: &Path) -> std::result::Result<Self, String> {
        let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        // SQLite gives its side files the mode of the database, so create it private.
        std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path).map_err(|e| err(&e))?;
        Connection::open(path).and_then(Self::init).map_err(|e| err(&e))
    }

    /// Keeps nothing on disk.
    pub fn in_memory() -> Self {
        Connection::open_in_memory().and_then(Self::init).expect("in-memory SQLite")
    }

    fn init(db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS conversation (id INTEGER PRIMARY KEY, ts REAL, title TEXT NOT NULL DEFAULT '',
                 notes TEXT NOT NULL DEFAULT '', noted INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS line (id INTEGER PRIMARY KEY,
                 conversation INTEGER REFERENCES conversation ON DELETE CASCADE, ts REAL, who TEXT, text TEXT);
             CREATE TABLE IF NOT EXISTS qa (id INTEGER PRIMARY KEY,
                 conversation INTEGER REFERENCES conversation ON DELETE CASCADE, ts REAL, question TEXT, answer TEXT);
             CREATE INDEX IF NOT EXISTS line_conversation ON line (conversation);
             CREATE INDEX IF NOT EXISTS qa_conversation ON qa (conversation);
             DELETE FROM conversation WHERE title = '';",
        )?;
        Ok(Self(db))
    }

    pub fn start(&self) -> Result<i64> {
        self.0.execute("INSERT INTO conversation (ts) VALUES (?)", [now()])?;
        Ok(self.0.last_insert_rowid())
    }

    fn set_title(&self, id: i64, text: &str) -> Result<()> {
        let title: String = text.chars().take(80).collect();
        self.0.execute("UPDATE conversation SET title = ? WHERE id = ? AND title = ''", params![title, id])?;
        Ok(())
    }

    pub fn add_line(&self, id: i64, who: &str, text: &str) -> Result<()> {
        self.0.execute("INSERT INTO line (conversation, ts, who, text) VALUES (?,?,?,?)", params![id, now(), who, text])?;
        self.set_title(id, text)
    }

    pub fn add_answer(&self, id: i64, question: &str, answer: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO qa (conversation, ts, question, answer) VALUES (?,?,?,?)",
            params![id, now(), question, answer],
        )?;
        self.set_title(id, question)
    }

    /// The notes, and the id of the last line they cover.
    pub fn notes(&self, id: i64) -> Result<(String, i64)> {
        let row = self.0.query_row("SELECT notes, noted FROM conversation WHERE id = ?", [id], |r| Ok((r.get(0)?, r.get(1)?)));
        Ok(row.optional()?.unwrap_or_default())
    }

    pub fn set_notes(&self, id: i64, notes: &str, noted: i64) -> Result<()> {
        self.0.execute("UPDATE conversation SET notes = ?, noted = ? WHERE id = ?", params![notes, noted, id])?;
        Ok(())
    }

    pub fn lines_after(&self, id: i64, after: i64, limit: usize) -> Result<Vec<(i64, String, String)>> {
        self.0
            .prepare("SELECT id, who, text FROM line WHERE conversation = ? AND id > ? ORDER BY id LIMIT ?")?
            .query_map(params![id, after, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }

    /// Newest first in the query, returned oldest first.
    pub fn lines(&self, id: i64, limit: i64, skip: usize) -> Result<Vec<Line>> {
        let mut rows: Vec<Line> = self
            .0
            .prepare("SELECT who, text FROM line WHERE conversation = ? ORDER BY id DESC LIMIT ? OFFSET ?")?
            .query_map(params![id, limit, skip as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// Earlier lines sharing words with the question. The `skip` newest are already in the prompt.
    pub fn related(&self, id: i64, question: &str, skip: usize) -> Result<Vec<Line>> {
        let wanted = words(question);
        if wanted.is_empty() {
            return Ok(vec![]);
        }
        let rows = self.lines(id, -1, skip)?;
        let mut scored: Vec<(usize, usize)> = rows
            .iter()
            .enumerate()
            .map(|(i, (_, text))| (words(text).intersection(&wanted).count(), i))
            .filter(|(score, _)| *score > 0)
            .collect();
        scored.sort_unstable_by(|a, b| b.cmp(a));
        scored.truncate(12);
        scored.sort_unstable_by_key(|(_, i)| *i);
        Ok(scored.into_iter().map(|(_, i)| rows[i].clone()).collect())
    }

    pub fn answers(&self, id: i64, limit: usize) -> Result<Vec<(String, String)>> {
        let mut rows: Vec<_> = self
            .0
            .prepare("SELECT question, answer FROM qa WHERE conversation = ? ORDER BY id DESC LIMIT ?")?
            .query_map(params![id, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// (id, local time, title), newest first.
    pub fn conversations(&self) -> Result<Vec<(i64, String, String)>> {
        self.0
            .prepare(
                "SELECT id, strftime('%d.%m. %H:%M', ts, 'unixepoch', 'localtime'), title FROM conversation
                 WHERE title != '' ORDER BY id DESC LIMIT 200",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.0.execute("DELETE FROM conversation WHERE id = ?", [id])?;
        Ok(())
    }

    /// (local time, question, answer), oldest first.
    pub fn search(&self, term: &str) -> Result<Vec<(String, String, String)>> {
        self.0
            .prepare(
                "SELECT strftime('%Y-%m-%d %H:%M', ts, 'unixepoch', 'localtime'), question, answer FROM qa
                 WHERE instr(lower(question || ' ' || answer), lower(?)) ORDER BY id",
            )?
            .query_map([term], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn conversations_are_separate_private_and_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("luely-history-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("h.db");
        let h = History::open_at(&path).unwrap();
        let (a, b) = (h.start().unwrap(), h.start().unwrap());
        h.add_line(a, "Them", "Our budget is forty thousand dollars").unwrap();
        for i in 0..50 {
            h.add_line(a, "Them", &format!("filler number {i}")).unwrap();
        }
        h.add_line(b, "Them", "budget talk elsewhere").unwrap();
        h.add_answer(b, "100% sure?", "Yes").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        drop(h);
        let h = History::open_at(&path).unwrap();
        let found = h.related(a, "What was the budget?", 20).unwrap();
        assert_eq!(found, [("Them".to_string(), "Our budget is forty thousand dollars".to_string())]);
        assert_eq!(h.conversations().unwrap().iter().map(|c| c.0).collect::<Vec<_>>(), [b, a]);
        assert_eq!(h.search("%").unwrap().len(), 1);
        h.delete(b).unwrap();
        assert!(h.search("").unwrap().is_empty() && h.lines(b, -1, 0).unwrap().is_empty());
        assert_eq!(h.lines(a, -1, 0).unwrap().len(), 51);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
