//! The history database and the recordings that belong to it.
//!
//! Everything here blocks; call it through `spawn_blocking`.

use std::collections::HashSet;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use transcriber_core::config::History as Limits;
use transcriber_core::event::Outcome;

use crate::audio::codec;

/// Cancelled recordings are for second thoughts, not for keeps.
const CANCELLED_SECS: i64 = 24 * 3600;
/// The same with history switched off, and for just one recording.
const HIDDEN_SECS:    i64 = 3600;
/// Most rows one query returns.
const MAX_ROWS:       u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Failed,
    Cancelled,
    Interrupted,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok          => "ok",
            Self::Failed      => "failed",
            Self::Cancelled   => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

/// A row as clients see it; the format is in `docs/architecture.md`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub id:            i64,
    pub timestamp:     i64,
    pub text:          String,
    pub text_original: Option<String>,
    pub status:        String,
    pub error:         Option<String>,
    pub audio_path:    Option<String>,
    pub duration_ms:   Option<i64>,
    pub app:           Option<String>,
    pub provider:      Option<String>,
    pub delivery:      Option<String>,
}

/// A row to add.
#[derive(Debug, Clone)]
pub struct New {
    pub timestamp:     i64,
    pub text:          String,
    pub text_original: Option<String>,
    pub status:        Status,
    pub error:         Option<String>,
    pub audio:         Option<PathBuf>,
    pub duration_ms:   Option<i64>,
    pub app:           Option<String>,
    pub provider:      Option<String>,
    /// Kept only for `RecoverLast`, because history is switched off.
    pub hidden:        bool,
}

pub struct Store {
    conn: Mutex<Connection>,
    dir:  PathBuf,
}

const COLUMNS: &str =
    "id, timestamp, text, text_original, status, error, wav_path, duration_ms, app, provider, delivery";

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A recording as it is stored. Making one takes a moment (0.4 s for five
/// minutes of audio), so do it while waiting for something else.
pub struct Encoded {
    bytes: Vec<u8>,
    ext:   &'static str,
}

impl Encoded {
    pub fn new(samples: &[i16], rate: u32) -> Self {
        let flac = codec::encode_flac(samples, rate)
            .and_then(|bytes| {
                // The original is deleted after this, so make sure.
                let (back, _) = codec::decode(&bytes)?;
                anyhow::ensure!(back.starts_with(samples), "the encoded audio differs");
                Ok(bytes)
            })
            .map_err(|e| tracing::warn!("storing a recording as WAV instead of FLAC: {e}"));
        match flac {
            Ok(bytes) => Self { bytes, ext: "flac" },
            Err(())   => Self { bytes: codec::encode_wav(samples, rate), ext: "wav" },
        }
    }
}

impl Store {
    /// Open the database in `dir`, upgrading it if needed.
    pub fn open(dir: &Path) -> Result<Self> {
        make_dirs(dir)?;
        let path = dir.join("history.db");
        // SQLite would create it readable by everyone; its journal files
        // copy the mode of the database.
        std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&path)?;
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600))?;
        Self::with(Connection::open(&path)?, dir).with_context(|| format!("could not open {}", path.display()))
    }

    /// For when the database is beyond use: dictation goes on, and what is
    /// said is remembered until the daemon stops.
    pub fn in_memory(dir: &Path) -> Result<Self> {
        let _ = make_dirs(dir);
        Self::with(Connection::open_in_memory()?, dir)
    }

    fn with(mut conn: Connection, dir: &Path) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // The text is announced after its row is saved, so don't wait for the
        // disk each time. A crash of the daemon still loses nothing; a power
        // cut may lose the last few rows, but doesn't damage the database.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        migrate(&mut conn)?;
        Ok(Self { conn: Mutex::new(conn), dir: dir.to_path_buf() })
    }

    pub fn recordings(&self) -> PathBuf {
        self.dir.join("recordings")
    }

    pub fn spool(&self) -> PathBuf {
        self.dir.join("spool")
    }

    // ── Audio ────────────────────────────────────────────────────────────────

    /// Store a recording under `name`, as FLAC if that reproduces it exactly.
    pub fn save_audio(&self, name: &str, samples: &[i16], rate: u32) -> Result<PathBuf> {
        self.write_audio(name, &Encoded::new(samples, rate))
    }

    pub fn write_audio(&self, name: &str, Encoded { bytes, ext }: &Encoded) -> Result<PathBuf> {
        let path = self.recordings().join(format!("{name}.{ext}"));
        let part = path.with_extension("part");
        let written = (|| {
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&part)?.write_all(bytes)?;
            std::fs::rename(&part, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        written.with_context(|| format!("could not write {}", path.display()))?;
        Ok(path)
    }

    /// Where a stored path really is, if it is one of our recordings. A bad
    /// row must not make the daemon read, upload or delete some other file.
    fn locate(&self, stored: &str) -> Option<PathBuf> {
        let dir = self.recordings().canonicalize().ok()?;
        let inside = |p: &Path| p.canonicalize().ok().filter(|p| p.starts_with(&dir) && p.is_file());
        let stored = Path::new(stored);
        // The data directory may have moved since the row was written.
        inside(stored).or_else(|| inside(&dir.join(stored.file_name()?)))
    }

    /// A row's recording, decoded.
    pub fn load_audio(&self, id: i64) -> Result<(Vec<i16>, u32)> {
        let entry = self.get(id)?.with_context(|| format!("There is no history entry {id}."))?;
        let path  = entry.audio_path.context("This entry has no saved recording.")?;
        let bytes = std::fs::read(&path).context("The recording could not be read")?;
        codec::decode(&bytes).context("The recording could not be read")
    }

    fn delete_audio(&self, paths: &[String]) {
        for path in paths.iter().filter_map(|p| self.locate(p)) {
            if let Err(e) = std::fs::remove_file(&path) {
                tracing::warn!("could not delete {}: {e}", path.display());
            }
        }
    }

    // ── Reading ──────────────────────────────────────────────────────────────

    fn entry(&self, r: &Row) -> rusqlite::Result<Entry> {
        let path: Option<String> = r.get(6)?;
        Ok(Entry {
            id:            r.get(0)?,
            timestamp:     r.get(1)?,
            text:          r.get(2)?,
            text_original: r.get(3)?,
            status:        r.get(4)?,
            error:         r.get(5)?,
            audio_path:    path.and_then(|p| self.locate(&p)).map(|p| p.to_string_lossy().into_owned()),
            duration_ms:   r.get(7)?,
            app:           r.get(8)?,
            provider:      r.get(9)?,
            delivery:      r.get(10)?,
        })
    }

    /// Newest first. `query` is matched literally, anywhere in the text or in
    /// the transcript behind it. `before` 0 starts at the newest.
    pub fn query(&self, query: &str, limit: u32, before: i64) -> Result<Vec<Entry>> {
        let mut pattern = String::from("%");
        for c in query.trim().chars() {
            if matches!(c, '%' | '_' | '\\') {
                pattern.push('\\');
            }
            pattern.push(c);
        }
        pattern.push('%');
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM history
             WHERE hidden = 0 AND (?1 <= 0 OR id < ?1)
               AND (?2 = '%%' OR text LIKE ?2 ESCAPE '\\' OR text_original LIKE ?2 ESCAPE '\\')
             ORDER BY id DESC LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![before, pattern, limit.min(MAX_ROWS)], |r| self.entry(r))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Entry>> {
        let conn = self.conn.lock().unwrap();
        let sql = format!("SELECT {COLUMNS} FROM history WHERE id = ?1");
        Ok(conn.query_row(&sql, [id], |r| self.entry(r)).optional()?)
    }

    /// The newest recording that never became text.
    pub fn latest_recoverable(&self) -> Result<Option<Entry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM history
             WHERE status IN ('cancelled', 'failed', 'interrupted') AND wav_path IS NOT NULL
             ORDER BY timestamp DESC, id DESC LIMIT 20"
        ))?;
        let rows = stmt.query_map([], |r| self.entry(r))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().find(|e| e.audio_path.is_some()))
    }

    pub fn has_audio(&self, path: &Path) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT EXISTS (SELECT 1 FROM history WHERE wav_path = ?1)", [path.to_string_lossy()], |r| r.get(0))?)
    }

    pub fn latest_text(&self) -> Result<Option<(i64, String)>> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT id, text FROM history WHERE status = 'ok' AND text <> '' AND hidden = 0 ORDER BY id DESC LIMIT 1";
        Ok(conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }

    // ── Writing ──────────────────────────────────────────────────────────────

    pub fn insert(&self, n: &New) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO history (timestamp, text, text_original, status, error, wav_path, duration_ms, app, provider, hidden)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                n.timestamp, n.text, n.text_original, n.status.as_str(), n.error,
                n.audio.as_ref().map(|p| p.to_string_lossy()), n.duration_ms, n.app, n.provider, n.hidden
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Give a row its text, after a retry or a recovery. `None` for
    /// `provider` keeps the one it has.
    pub fn set_text(&self, id: i64, text: &str, original: Option<&str>, provider: Option<&str>) -> Result<()> {
        self.update(id, params![id, text, original, provider],
            "text = ?2, text_original = ?3, provider = COALESCE(?4, provider), status = 'ok', error = NULL, hidden = 0")
    }

    /// Replace the text with the user's own, keeping what was transcribed.
    /// Returns the text it replaced.
    pub fn correct(&self, id: i64, text: &str) -> Result<String> {
        let before = self.get(id)?.with_context(|| format!("There is no history entry {id}."))?.text;
        self.update(id, params![id, text],
            "text_original = CASE WHEN text = ?2 OR text = '' THEN text_original ELSE COALESCE(text_original, text) END,
             text = ?2, status = 'ok', error = NULL")?;
        Ok(before)
    }

    /// Record how a session ended. A row that has a good text keeps it.
    pub fn set_failed(&self, id: i64, error: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE history SET status = 'failed', error = ?2 WHERE id = ?1 AND status <> 'ok'", params![id, error],
        )?;
        Ok(())
    }

    pub fn set_cancelled(&self, id: i64) -> Result<()> {
        self.update(id, params![id], "status = 'cancelled'")
    }

    pub fn set_delivery(&self, id: i64, outcome: Outcome, detail: &str) -> Result<()> {
        self.update(id, params![id, outcome.as_str(), detail], "delivery = ?2, delivery_detail = ?3")
    }

    fn update(&self, id: i64, args: impl rusqlite::Params, set: &str) -> Result<()> {
        let changed = self.conn.lock().unwrap().execute(&format!("UPDATE history SET {set} WHERE id = ?1"), args)?;
        anyhow::ensure!(changed == 1, "There is no history entry {id}.");
        Ok(())
    }

    // ── Deleting ─────────────────────────────────────────────────────────────

    pub fn delete(&self, id: i64) -> Result<()> {
        self.delete_where("id = ?1", [id]).map(drop)
    }

    pub fn clear(&self) -> Result<()> {
        self.delete_where("1", []).map(drop)
    }

    /// Apply the limits. Returns whether visible rows went.
    pub fn purge(&self, limits: &Limits, now: i64) -> Result<bool> {
        let mut gone = 0;
        gone += self.delete_where("hidden = 0 AND status = 'cancelled' AND timestamp < ?1", [now - CANCELLED_SECS])?;
        if limits.max_age_days > 0 {
            gone += self.delete_where("hidden = 0 AND timestamp < ?1", [now - i64::from(limits.max_age_days) * 86_400])?;
        }
        if limits.max_entries > 0 {
            gone += self.delete_where(
                "hidden = 0 AND id NOT IN (SELECT id FROM history WHERE hidden = 0 ORDER BY id DESC LIMIT ?1)",
                [limits.max_entries],
            )?;
        }
        if limits.max_mb > 0 {
            if let Some(oldest) = self.oldest_that_fits(u64::from(limits.max_mb) * 1_000_000)? {
                gone += self.delete_where("hidden = 0 AND id < ?1", [oldest])?;
            }
        }
        self.delete_where(
            "hidden = 1 AND (timestamp < ?1 OR id < (SELECT MAX(id) FROM history WHERE hidden = 1))",
            [now - HIDDEN_SECS],
        )?;
        if gone > 0 {
            tracing::info!("removed {gone} old history entries");
        }
        Ok(gone > 0)
    }

    /// The oldest row to keep so that all recordings stay under `max` bytes.
    /// The newest is always kept.
    fn oldest_that_fits(&self, max: u64) -> Result<Option<i64>> {
        let rows: Vec<(i64, String)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT id, wav_path FROM history WHERE hidden = 0 AND wav_path IS NOT NULL ORDER BY id DESC")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let (mut total, mut oldest) = (0, None);
        for (id, path) in rows {
            total += self.locate(&path).and_then(|p| p.metadata().ok()).map_or(0, |m| m.len());
            if total > max && oldest.is_some() {
                return Ok(oldest);
            }
            oldest = Some(id);
        }
        Ok(None)
    }

    /// Delete rows and their recordings. One transaction, so that no row is
    /// deleted without its recording having been listed.
    fn delete_where(&self, filter: &str, args: impl rusqlite::Params + Clone) -> Result<usize> {
        let (paths, gone) = {
            let mut conn = self.conn.lock().unwrap();
            let tx = conn.transaction()?;
            let paths = {
                let mut stmt = tx.prepare(&format!("SELECT wav_path FROM history WHERE wav_path IS NOT NULL AND ({filter})"))?;
                let rows = stmt.query_map(args.clone(), |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let gone = tx.execute(&format!("DELETE FROM history WHERE {filter}"), args)?;
            tx.commit()?;
            (paths, gone)
        };
        self.delete_audio(&paths);
        Ok(gone)
    }
}

/// Create the data directories, or close them to other users.
fn make_dirs(dir: &Path) -> Result<()> {
    for dir in [dir.to_path_buf(), dir.join("recordings"), dir.join("spool")] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)
            .and_then(|()| std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)))
            .with_context(|| format!("could not prepare {}", dir.display()))?;
    }
    Ok(())
}

const VERSION: i64 = 2;

/// Version 1 never set `user_version`, and grew its columns one release at a
/// time. All upgrades only add columns, so older releases can still read the
/// file, and one from the future is fine too.
fn migrate(conn: &mut Connection) -> Result<()> {
    if conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? >= VERSION {
        return Ok(());
    }
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS history (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            text      TEXT    NOT NULL DEFAULT '',
            timestamp INTEGER NOT NULL
         );",
    )?;
    let have: HashSet<String> = {
        let mut stmt = tx.prepare("SELECT name FROM pragma_table_info('history')")?;
        let names = stmt.query_map([], |r| r.get(0))?;
        names.collect::<rusqlite::Result<_>>()?
    };
    for (name, kind) in [
        ("status",          "TEXT NOT NULL DEFAULT 'ok'"),
        ("error",           "TEXT"),
        ("wav_path",        "TEXT"),
        ("text_original",   "TEXT"),
        ("duration_ms",     "INTEGER"),
        ("app",             "TEXT"),
        ("provider",        "TEXT"),
        ("delivery",        "TEXT"),
        ("delivery_detail", "TEXT"),
        ("hidden",          "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !have.contains(name) {
            tx.execute_batch(&format!("ALTER TABLE history ADD COLUMN {name} {kind}"))?;
        }
    }
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(text: &str) -> New {
        New {
            timestamp: now(), text: text.into(), text_original: None, status: Status::Ok, error: None, audio: None,
            duration_ms: Some(1000), app: None, provider: Some("Groq".into()), hidden: false,
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("data")).unwrap();
        (dir, store)
    }

    fn texts(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.text.as_str()).collect()
    }

    fn no_limits() -> Limits {
        Limits { enabled: true, max_entries: 0, max_age_days: 0, max_mb: 0 }
    }

    #[test]
    fn a_version_1_database_is_upgraded_in_place() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("recordings")).unwrap();
        let wav = dir.path().join("recordings/123.wav");
        std::fs::write(&wav, codec::encode_wav(&[1, 2, 3], 16_000)).unwrap();
        {
            let conn = Connection::open(dir.path().join("history.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL DEFAULT '',
                    timestamp INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'ok', error TEXT, wav_path TEXT);
                 ALTER TABLE history ADD COLUMN text_original TEXT;",
            ).unwrap();
            conn.execute("INSERT INTO history (text, timestamp, wav_path, text_original) VALUES ('Hi.', 5, ?1, 'hi')", [wav.to_str()]).unwrap();
            conn.execute("INSERT INTO history (timestamp, status, error) VALUES (6, 'failed', 'HTTP 500')", []).unwrap();
        }
        for _ in 0..2 {
            let store = Store::open(dir.path()).unwrap();
            let all = store.query("", 10, 0).unwrap();
            assert_eq!(all.len(), 2);
            assert_eq!((all[0].status.as_str(), all[0].error.as_deref()), ("failed", Some("HTTP 500")));
            assert_eq!((all[1].text.as_str(), all[1].text_original.as_deref(), all[1].timestamp), ("Hi.", Some("hi"), 5));
            assert_eq!(store.load_audio(all[1].id).unwrap(), (vec![1, 2, 3], 16_000));
        }
    }

    #[test]
    fn the_very_first_schema_is_upgraded_too() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("history.db")).unwrap();
        conn.execute_batch("CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL, timestamp INTEGER NOT NULL);
                            INSERT INTO history (text, timestamp) VALUES ('old', 1);").unwrap();
        drop(conn);
        assert_eq!(texts(&Store::open(dir.path()).unwrap().query("", 10, 0).unwrap()), ["old"]);
    }

    #[test]
    fn only_the_owner_can_read_anything() {
        let (dir, store) = store();
        let path = store.save_audio("1", &[1; 100], 16_000).unwrap();
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        let data = dir.path().join("data");
        assert_eq!((mode(&path), mode(&data.join("history.db"))), (0o600, 0o600));
        assert_eq!((mode(&data), mode(&store.recordings()), mode(&store.spool())), (0o700, 0o700, 0o700));
    }

    #[test]
    fn searching_is_literal_and_pages() {
        let (_dir, store) = store();
        for t in ["100% sure", "100 sure", "snake_case", "snakeXcase", r"C:\temp"] {
            store.insert(&new(t)).unwrap();
        }
        store.insert(&New { text_original: Some("raw words".into()), ..new("Polished.") }).unwrap();
        let find = |q: &str| store.query(q, 10, 0).unwrap();
        assert_eq!(texts(&find("0%")), ["100% sure"]);
        assert_eq!(texts(&find("e_c")), ["snake_case"]);
        assert_eq!(texts(&find(r":\t")), [r"C:\temp"]);
        assert_eq!(texts(&find("SURE")), ["100 sure", "100% sure"]);
        assert_eq!(texts(&find("raw")), ["Polished."]);
        assert_eq!(texts(&find("' OR 1 --")), [""; 0]);
        let first = store.query("", 4, 0).unwrap();
        let rest = store.query("", 4, first[3].id).unwrap();
        assert_eq!((first.len(), texts(&rest)), (4, vec!["100 sure", "100% sure"]));
    }

    #[test]
    fn corrections_keep_the_transcript() {
        let (_dir, store) = store();
        let id = store.insert(&new("open accu dose")).unwrap();
        assert_eq!(store.correct(id, "Open AccuDose").unwrap(), "open accu dose");
        store.correct(id, "Open AccuDose now").unwrap();
        let e = store.get(id).unwrap().unwrap();
        assert_eq!((e.text.as_str(), e.text_original.as_deref()), ("Open AccuDose now", Some("open accu dose")));
        assert!(store.correct(999, "x").is_err());
    }

    #[test]
    fn a_failed_retry_does_not_spoil_a_good_row() {
        let (_dir, store) = store();
        let good = store.insert(&new("fine")).unwrap();
        let bad  = store.insert(&New { status: Status::Interrupted, ..new("") }).unwrap();
        store.set_failed(good, "offline").unwrap();
        store.set_failed(bad, "offline").unwrap();
        assert_eq!(store.get(good).unwrap().unwrap().status, "ok");
        assert_eq!(store.get(bad).unwrap().unwrap().error.as_deref(), Some("offline"));
    }

    #[test]
    fn limits_remove_old_rows_with_their_audio() {
        let (_dir, store) = store();
        let audio: Vec<PathBuf> = (0..4).map(|i| store.save_audio(&i.to_string(), &vec![i as i16; 5000], 16_000).unwrap()).collect();
        for (i, path) in audio.iter().enumerate() {
            store.insert(&New { audio: Some(path.clone()), timestamp: now() - 86_400 * (3 - i as i64), ..new(&i.to_string()) }).unwrap();
        }
        assert!(!store.purge(&no_limits(), now()).unwrap());
        assert!(store.purge(&Limits { max_entries: 3, ..no_limits() }, now()).unwrap());
        assert_eq!(texts(&store.query("", 10, 0).unwrap()), ["3", "2", "1"]);
        assert!(!audio[0].exists() && audio[1].exists());
        store.purge(&Limits { max_age_days: 1, ..no_limits() }, now() + 60).unwrap();
        assert_eq!(texts(&store.query("", 10, 0).unwrap()), ["3"]);
        assert!(!audio[2].exists());
    }

    #[test]
    fn the_size_limit_always_leaves_the_newest() {
        let (_dir, store) = store();
        for i in 0..3 {
            let path = store.recordings().join(format!("{i}.wav"));
            std::fs::write(&path, vec![0; 700_000]).unwrap();
            store.insert(&New { audio: Some(path), ..new(&i.to_string()) }).unwrap();
        }
        store.purge(&Limits { max_mb: 2, ..no_limits() }, now()).unwrap();
        assert_eq!(texts(&store.query("", 10, 0).unwrap()), ["2", "1"]);
        std::fs::write(store.recordings().join("2.wav"), vec![0; 3_000_000]).unwrap();
        store.purge(&Limits { max_mb: 2, ..no_limits() }, now()).unwrap();
        assert_eq!(texts(&store.query("", 10, 0).unwrap()), ["2"]);
    }

    #[test]
    fn cancelled_rows_go_after_a_day_and_hidden_ones_after_an_hour() {
        let (_dir, store) = store();
        let t = now();
        store.insert(&New { status: Status::Cancelled, timestamp: t - 25 * 3600, ..new("old") }).unwrap();
        store.insert(&New { status: Status::Cancelled, timestamp: t - 23 * 3600, ..new("recent") }).unwrap();
        let save = |name: &str, age: i64| {
            let audio = Some(store.save_audio(name, &[7; 100], 16_000).unwrap());
            store.insert(&New { status: Status::Cancelled, timestamp: t - age, audio, hidden: true, ..new("") }).unwrap()
        };
        save("a", 20);
        let latest = save("b", 10);
        store.purge(&no_limits(), t).unwrap();
        assert_eq!(texts(&store.query("", 10, 0).unwrap()), ["recent"], "hidden rows are not listed");
        assert!(!store.recordings().join("a.flac").exists());
        assert_eq!(store.latest_recoverable().unwrap().unwrap().id, latest);
        store.purge(&no_limits(), t + HIDDEN_SECS).unwrap();
        assert!(!store.recordings().join("b.flac").exists());
        assert_eq!(store.latest_recoverable().unwrap(), None);
    }

    #[test]
    fn files_outside_the_recordings_are_out_of_reach() {
        let (dir, store) = store();
        let outside = dir.path().join("precious.wav");
        std::fs::write(&outside, codec::encode_wav(&[1; 50], 16_000)).unwrap();
        std::os::unix::fs::symlink(&outside, store.recordings().join("link.wav")).unwrap();
        for path in [outside.clone(), store.recordings().join("link.wav"), store.recordings().join("../../precious.wav")] {
            let id = store.insert(&New { audio: Some(path), ..new("x") }).unwrap();
            assert!(store.load_audio(id).is_err());
            store.delete(id).unwrap();
        }
        assert!(outside.exists());
    }
}
