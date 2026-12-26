//! The shared SQLite history. Same tables and migration bookkeeping as the stt CLI, so both
//! programs can read and write it.
use crate::model::{fit_points, Fit, Point};
use serde::{Deserialize, Serialize};
use smooth_platform::sqlite::{Db, Param, Value};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: i64,
    /// Milliseconds since the Unix epoch.
    pub created: i64,
    pub audio_ms: i64,
    pub transcribe_ms: i64,
    pub text: String,
    pub status: String,
    pub path: String,
    pub error: String,
    pub model: String,
}

pub struct Store {
    db: Db,
    pub path: String,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, String> {
        let db = Db::open_rw(path)?;
        db.exec("PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        migrate(&db)?;
        Ok(Store { db, path: path.to_string_lossy().into_owned() })
    }

    pub fn create_recording(&self, audio_ms: i64, model: &str, path: &str, audio: &[u8]) -> i64 {
        let ok = self.db.execute(
            "INSERT INTO transcriptions (created_at, audio_ms, transcribe_ms, model, chars, text, status, path, error, audio) VALUES (?1,?2,0,?3,0,'','pending',?4,'',?5)",
            &[Param::I64(now_ms()), Param::I64(audio_ms), Param::Text(model), Param::Text(path), Param::Blob(audio)],
        );
        if ok.is_ok() { self.db.last_id() } else { 0 }
    }

    pub fn mark_success(&self, id: i64, ms: i64, text: &str) {
        let _ = self.db.execute(
            "UPDATE transcriptions SET status='success', transcribe_ms=?1, chars=?2, text=?3, error='', audio=NULL WHERE id=?4",
            &[Param::I64(ms), Param::I64(text.chars().count() as i64), Param::Text(text), Param::I64(id)],
        );
    }
    pub fn mark_failed(&self, id: i64, ms: i64, error: &str) {
        let _ = self.db.execute(
            "UPDATE transcriptions SET status='failed', transcribe_ms=?1, error=?2 WHERE id=?3",
            &[Param::I64(ms), Param::Text(error), Param::I64(id)],
        );
    }
    pub fn mark_empty(&self, id: i64, ms: i64) {
        let _ = self.db.execute("UPDATE transcriptions SET status='empty', transcribe_ms=?1 WHERE id=?2", &[Param::I64(ms), Param::I64(id)]);
    }
    pub fn update_text(&self, id: i64, text: &str) {
        let _ = self.db.execute("UPDATE transcriptions SET text=?1, chars=?2 WHERE id=?3", &[Param::Text(text), Param::I64(text.chars().count() as i64), Param::I64(id)]);
    }

    fn scan(rows: Vec<Vec<Value>>) -> Vec<Entry> {
        rows.into_iter()
            .map(|r| Entry {
                id: r.first().map_or(0, Value::int),
                created: r.get(1).map_or(0, Value::int),
                audio_ms: r.get(2).map_or(0, Value::int),
                transcribe_ms: r.get(3).map_or(0, Value::int),
                text: r.get(4).map_or_else(String::new, Value::text),
                status: r.get(5).map_or_else(String::new, Value::text),
                path: r.get(6).map_or_else(String::new, Value::text),
                error: r.get(7).map_or_else(String::new, Value::text),
                model: r.get(8).map_or_else(String::new, Value::text),
            })
            .collect()
    }

    pub fn recent(&self, limit: i64) -> Vec<Entry> {
        self.db
            .query(
                "SELECT id, created_at, audio_ms, transcribe_ms, text, status, path, error, model FROM transcriptions WHERE status='success' ORDER BY id DESC LIMIT ?1",
                &[Param::I64(limit)],
            )
            .map(Self::scan)
            .unwrap_or_default()
    }
    pub fn failed(&self, limit: i64) -> Vec<Entry> {
        self.db
            .query(
                "SELECT id, created_at, audio_ms, transcribe_ms, text, status, path, error, model FROM transcriptions WHERE status IN ('failed','pending','empty') ORDER BY id DESC LIMIT ?1",
                &[Param::I64(limit)],
            )
            .map(Self::scan)
            .unwrap_or_default()
    }
    pub fn get(&self, id: i64) -> Option<Entry> {
        self.db
            .query(
                "SELECT id, created_at, audio_ms, transcribe_ms, text, status, path, error, model FROM transcriptions WHERE id=?1",
                &[Param::I64(id)],
            )
            .ok()
            .and_then(|r| Self::scan(r).into_iter().next())
    }
    pub fn delete(&self, id: i64) -> bool {
        self.db.execute("DELETE FROM transcriptions WHERE id=?1", &[Param::I64(id)]).unwrap_or(0) > 0
    }
    pub fn delete_failed(&self) -> usize {
        self.db.execute("DELETE FROM transcriptions WHERE status IN ('failed','pending','empty')", &[]).unwrap_or(0)
    }
    pub fn audio(&self, id: i64) -> Vec<u8> {
        self.db
            .query("SELECT audio FROM transcriptions WHERE id=?1", &[Param::I64(id)])
            .ok()
            .and_then(|r| r.first().and_then(|x| x.first().map(Value::blob)))
            .unwrap_or_default()
    }
    pub fn points(&self, model: &str) -> Vec<Point> {
        self.db
            .query(
                "SELECT audio_ms, transcribe_ms FROM transcriptions WHERE status='success' AND audio_ms>0 AND transcribe_ms>0 AND model=?1 ORDER BY id",
                &[Param::Text(model)],
            )
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| Some(Point { x: r.first()?.int() as f64, y: r.get(1)?.int() as f64 }))
            .collect()
    }
    pub fn predict(&self, audio_ms: i64, model: &str) -> (i64, Fit) {
        let f = fit_points(&self.points(model));
        if !f.ok {
            return (0, f);
        }
        let est = (f.slope * audio_ms as f64 + f.intercept).max(0.0);
        (est as i64, f)
    }
}

/// Create the same schema and goose version rows the stt CLI creates. Existing databases are
/// left untouched apart from filling in any missing columns.
fn migrate(db: &Db) -> Result<(), String> {
    let have_goose = db
        .query("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='goose_db_version'", &[])?
        .first()
        .and_then(|r| r.first())
        .map_or(0, Value::int)
        > 0;
    db.exec(
        "CREATE TABLE IF NOT EXISTS goose_db_version (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            version_id INTEGER NOT NULL,\
            is_applied INTEGER NOT NULL,\
            tstamp TIMESTAMP DEFAULT (datetime('now'))\
        )",
    )?;
    let fresh = db.query("SELECT count(*) FROM goose_db_version", &[])?.first().and_then(|r| r.first()).map_or(0, Value::int) == 0;
    db.exec(
        "CREATE TABLE IF NOT EXISTS transcriptions (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            created_at INTEGER NOT NULL,\
            audio_ms INTEGER NOT NULL,\
            transcribe_ms INTEGER NOT NULL,\
            model TEXT NOT NULL,\
            chars INTEGER NOT NULL,\
            text TEXT NOT NULL,\
            status TEXT NOT NULL DEFAULT 'success',\
            path TEXT NOT NULL DEFAULT '',\
            error TEXT NOT NULL DEFAULT '',\
            audio BLOB\
        )",
    )?;
    // Databases made by an older stt may lack columns added by migration 2.
    for col in ["status TEXT NOT NULL DEFAULT 'success'", "path TEXT NOT NULL DEFAULT ''", "error TEXT NOT NULL DEFAULT ''", "audio BLOB"] {
        let _ = db.exec(&format!("ALTER TABLE transcriptions ADD COLUMN {col}"));
    }
    db.exec("CREATE INDEX IF NOT EXISTS idx_transcriptions_model ON transcriptions(model)")?;
    db.exec("CREATE INDEX IF NOT EXISTS idx_transcriptions_status ON transcriptions(status)")?;
    if fresh || !have_goose {
        db.exec("INSERT INTO goose_db_version (version_id, is_applied) VALUES (0,1),(1,1),(2,1)")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp() -> std::path::PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("smooth-stt-test-{n}.db"))
    }

    #[test]
    fn history_round_trips_and_teaches_the_model() {
        let p = temp();
        let s = Store::open(&p).unwrap();
        assert_eq!(s.recent(10), vec![]);
        let a = s.create_recording(1000, "m", "x.wav", &[1, 2, 3, 4]);
        let b = s.create_recording(2000, "m", "y.wav", &[5, 6, 7, 8]);
        assert_eq!((a, b), (1, 2));
        assert_eq!(s.failed(10).len(), 2);
        assert!(s.get(a).unwrap().path == "x.wav");
        assert_eq!(s.audio(a), vec![1, 2, 3, 4]);
        s.mark_success(a, 100, "hello");
        s.mark_success(b, 200, "world");
        assert_eq!(s.recent(10).len(), 2);
        assert_eq!(s.failed(10).len(), 0);
        assert!(s.audio(a).is_empty(), "success clears the stored audio");
        assert_eq!(s.points("m").len(), 2);
        let (est, fit) = s.predict(1500, "m");
        assert!(fit.ok && fit.n == 2 && est > 0);
        assert!(s.delete(a));
        assert_eq!(s.recent(10).len(), 1);
        drop(s);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(p.with_extension("db-wal"));
        let _ = std::fs::remove_file(p.with_extension("db-shm"));
    }
}
