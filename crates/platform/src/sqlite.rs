//! SQLite through the copy that comes with Windows.
//!
//! Two uses: reading databases of other programs without changing them, and the speech-to-text
//! history, which needs a writable connection, blobs and transactions.
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::ptr::{null, null_mut};

#[link(name = "winsqlite3", kind = "raw-dylib")]
extern "system" {
    fn sqlite3_open_v2(path: *const c_char, db: *mut *mut c_void, flags: c_int, vfs: *const c_char) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_exec(db: *mut c_void, sql: *const c_char, callback: *const c_void, arg: *mut c_void, err: *mut *mut c_char) -> c_int;
    fn sqlite3_free(p: *mut c_void);
    fn sqlite3_prepare_v2(db: *mut c_void, sql: *const c_char, len: c_int, st: *mut *mut c_void, tail: *mut *const c_char) -> c_int;
    fn sqlite3_bind_int64(st: *mut c_void, i: c_int, v: i64) -> c_int;
    fn sqlite3_bind_text(st: *mut c_void, i: c_int, v: *const c_char, n: c_int, free: isize) -> c_int;
    fn sqlite3_bind_blob(st: *mut c_void, i: c_int, v: *const c_void, n: c_int, free: isize) -> c_int;
    fn sqlite3_bind_null(st: *mut c_void, i: c_int) -> c_int;
    fn sqlite3_step(st: *mut c_void) -> c_int;
    fn sqlite3_column_count(st: *mut c_void) -> c_int;
    fn sqlite3_column_type(st: *mut c_void, i: c_int) -> c_int;
    fn sqlite3_column_int64(st: *mut c_void, i: c_int) -> i64;
    fn sqlite3_column_blob(st: *mut c_void, i: c_int) -> *const c_void;
    fn sqlite3_column_bytes(st: *mut c_void, i: c_int) -> c_int;
    fn sqlite3_finalize(st: *mut c_void) -> c_int;
    fn sqlite3_last_insert_rowid(db: *mut c_void) -> i64;
    fn sqlite3_changes(db: *mut c_void) -> c_int;
}
const READONLY: c_int = 1;
const READWRITE: c_int = 2;
const CREATE: c_int = 4;
const ROW: c_int = 100;
const DONE: c_int = 101;
const TRANSIENT: isize = -1;

/// Values passed to a statement.
pub enum Param<'a> {
    I64(i64),
    Text(&'a str),
    Blob(&'a [u8]),
    Null,
}
/// Values read from a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    I64(i64),
    Text(String),
    Blob(Vec<u8>),
    Null,
}
impl Value {
    pub fn int(&self) -> i64 {
        match self {
            Value::I64(v) => *v,
            _ => 0,
        }
    }
    pub fn text(&self) -> String {
        match self {
            Value::Text(s) => s.clone(),
            Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
            _ => String::new(),
        }
    }
    pub fn blob(&self) -> Vec<u8> {
        match self {
            Value::Blob(b) => b.clone(),
            Value::Text(s) => s.as_bytes().to_vec(),
            _ => Vec::new(),
        }
    }
}

/// A connection. Closed as soon as it is dropped.
pub struct Db(*mut c_void);

// Used only on the speech-to-text worker thread.
unsafe impl Send for Db {}

impl Db {
    pub fn open(path: &Path) -> Option<Db> {
        Self::open_with(path, READONLY).ok()
    }
    /// Open for reading and writing, creating the file and folders when needed.
    pub fn open_rw(path: &Path) -> Result<Db, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        Self::open_with(path, READWRITE | CREATE)
    }
    fn open_with(path: &Path, flags: c_int) -> Result<Db, String> {
        let path = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        let mut db = null_mut();
        let rc = unsafe { sqlite3_open_v2(path.as_ptr(), &mut db, flags, null()) };
        let mut hint = String::new();
        if rc != 0 && !db.is_null() {
            hint = unsafe { CStr::from_ptr(sqlite3_errmsg(db)) }.to_string_lossy().into_owned();
        }
        if rc != 0 || db.is_null() {
            if !db.is_null() {
                unsafe { sqlite3_close(db) };
            }
            return Err(if hint.is_empty() { format!("sqlite open failed ({rc})") } else { hint });
        }
        Ok(Db(db))
    }
    fn error(&self) -> String {
        unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) }.to_string_lossy().into_owned()
    }
    /// Run one or more statements that return nothing.
    pub fn exec(&self, sql: &str) -> Result<(), String> {
        let sql = CString::new(sql).map_err(|e| e.to_string())?;
        let mut err = null_mut();
        let rc = unsafe { sqlite3_exec(self.0, sql.as_ptr(), null(), null_mut(), &mut err) };
        if rc != 0 {
            let msg = if err.is_null() { self.error() } else { unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned() };
            if !err.is_null() {
                unsafe { sqlite3_free(err as _) };
            }
            return Err(msg);
        }
        Ok(())
    }
    /// Run one statement and return how many rows it changed.
    pub fn execute(&self, sql: &str, args: &[Param]) -> Result<usize, String> {
        let mut st = null_mut();
        let sql = CString::new(sql).map_err(|e| e.to_string())?;
        if unsafe { sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut st, null_mut()) } != 0 {
            return Err(self.error());
        }
        let out;
        unsafe {
            bind(st, args);
            let end = sqlite3_step(st);
            out = if end == ROW || end == DONE { Ok(sqlite3_changes(self.0).max(0) as usize) } else { Err(CStr::from_ptr(sqlite3_errmsg(self.0)).to_string_lossy().into_owned()) };
            sqlite3_finalize(st);
        }
        out
    }
    /// Run one query and materialise all rows. History pages are small; audio blobs only when asked for.
    pub fn query(&self, sql: &str, args: &[Param]) -> Result<Vec<Vec<Value>>, String> {
        let sql = CString::new(sql).map_err(|e| e.to_string())?;
        let mut st = null_mut();
        if unsafe { sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut st, null_mut()) } != 0 {
            return Err(self.error());
        }
        let mut out = vec![];
        unsafe {
            bind(st, args);
            let mut end;
            loop {
                end = sqlite3_step(st);
                if end != ROW {
                    break;
                }
                let n = sqlite3_column_count(st);
                let mut row = Vec::with_capacity(n as usize);
                for i in 0..n {
                    row.push(match sqlite3_column_type(st, i) {
                        1 => Value::I64(sqlite3_column_int64(st, i)),
                        2 => Value::Text(sqlite3_column_int64(st, i).to_string()),
                        4 => {
                            let (p, k) = (sqlite3_column_blob(st, i) as *const u8, sqlite3_column_bytes(st, i).max(0) as usize);
                            if p.is_null() || k == 0 {
                                Value::Blob(vec![])
                            } else {
                                Value::Blob(std::slice::from_raw_parts(p, k).to_vec())
                            }
                        }
                        5 => Value::Null,
                        _ => {
                            let (p, k) = (sqlite3_column_blob(st, i) as *const u8, sqlite3_column_bytes(st, i).max(0) as usize);
                            let s = if p.is_null() || k == 0 { String::new() } else { String::from_utf8_lossy(std::slice::from_raw_parts(p, k)).into_owned() };
                            Value::Text(s)
                        }
                    });
                }
                out.push(row);
            }
            let ok = end == DONE;
            let err = if ok { String::new() } else { CStr::from_ptr(sqlite3_errmsg(self.0)).to_string_lossy().into_owned() };
            sqlite3_finalize(st);
            if ok { Ok(out) } else { Err(err) }
        }
    }
    pub fn last_id(&self) -> i64 {
        unsafe { sqlite3_last_insert_rowid(self.0) }
    }
    /// Every value as text, nothing as an empty one. `arg` stands for `?1`. Kept for the
    /// read-only readers of other programs' databases.
    pub fn rows(&self, sql: &CStr, arg: i64) -> Option<Vec<Vec<String>>> {
        let mut st = null_mut();
        let mut out = vec![];
        unsafe {
            if sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut st, null_mut()) != 0 {
                return None;
            }
            // Refused when there is no `?1`, which is fine.
            sqlite3_bind_int64(st, 1, arg);
            let end = loop {
                match sqlite3_step(st) {
                    ROW => out.push((0..sqlite3_column_count(st)).map(|i| text(st, i)).collect()),
                    end => break end,
                }
            };
            sqlite3_finalize(st);
            (end == DONE).then_some(out)
        }
    }
}
impl Drop for Db {
    fn drop(&mut self) {
        unsafe {
            let _ = sqlite3_close(self.0);
        }
    }
}

unsafe fn bind(st: *mut c_void, args: &[Param]) {
    for (i, a) in args.iter().enumerate() {
        let n = (i + 1) as c_int;
        match a {
            Param::I64(v) => {
                sqlite3_bind_int64(st, n, *v);
            }
            Param::Text(s) => {
                sqlite3_bind_text(st, n, s.as_ptr() as _, s.len() as c_int, TRANSIENT);
            }
            Param::Blob(b) => {
                sqlite3_bind_blob(st, n, b.as_ptr() as _, b.len() as c_int, TRANSIENT);
            }
            Param::Null => {
                sqlite3_bind_null(st, n);
            }
        }
    }
}

unsafe fn text(st: *mut c_void, i: c_int) -> String {
    let (p, n) = (sqlite3_column_blob(st, i) as *const u8, sqlite3_column_bytes(st, i));
    if p.is_null() || n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(p, n as usize)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn values_come_as_text() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        assert_eq!(db.rows(c"SELECT 'zażółć', ?1 + 1, NULL UNION ALL SELECT x'41', 2.5, ''", 41).unwrap(), [["zażółć", "42", ""], ["A", "2.5", ""]]);
        assert!(db.rows(c"SELECT x FROM nothing", 0).is_none());
        assert!(Db::open(Path::new(r"C:\no\such.db")).is_none());
    }
    #[test]
    fn writes_and_blobs_round_trip() {
        // A writable in-memory copy for tests.
        let db = Db::open_with(Path::new(":memory:"), READWRITE | CREATE).unwrap();
        db.exec("CREATE TABLE t(a INTEGER, b TEXT, c BLOB)").unwrap();
        db.execute("INSERT INTO t VALUES(?1,?2,?3)", &[Param::I64(7), Param::Text("hi"), Param::Blob(&[1, 2, 3])]).unwrap();
        let rows = db.query("SELECT a,b,c FROM t WHERE a=?1", &[Param::I64(7)]).unwrap();
        assert_eq!(rows, vec![vec![Value::I64(7), Value::Text("hi".into()), Value::Blob(vec![1, 2, 3])]]);
        assert_eq!(db.execute("UPDATE t SET b=?1 WHERE a=?2", &[Param::Text("bye"), Param::I64(7)]).unwrap(), 1);
        assert_eq!(db.last_id(), 1);
    }
}
