use super::Store;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::{path::Path, sync::Mutex, time::Duration};

/// Lock-wait ceiling for hook handlers. [`Store::open`] waits up to 5s, which
/// by itself exhausts a hook's budget under contention.
pub const HOOK_BUSY_TIMEOUT: Duration = Duration::from_millis(500);

impl Store {
    /// Open an existing store for a hook handler: never creates the file,
    /// never runs DDL or migrations, and waits at most [`HOOK_BUSY_TIMEOUT`]
    /// on a lock. `Ok(None)` means there is no store yet; a store whose
    /// schema lags this binary surfaces as an error from the first query,
    /// which [`is_schema_missing`] recognises.
    pub fn open_for_hook(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let conn = match Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(conn) => conn,
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::CannotOpen => {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        conn.busy_timeout(HOOK_BUSY_TIMEOUT)?;
        Ok(Some(Self { conn: Mutex::new(conn) }))
    }
}

/// Whether `err` is a query failing on a table or column the store has not
/// been migrated to yet — a hook treats that as "nothing to do".
pub fn is_schema_missing(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("no such table") || msg.contains("no such column")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tempfile::tempdir;

    #[test]
    fn missing_file_is_not_created() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ninox.db");
        assert!(Store::open_for_hook(&path).unwrap().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn schema_is_never_created_or_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ninox.db");
        Connection::open(&path).unwrap().execute("CREATE TABLE unrelated (x INTEGER)", []).unwrap();
        let store = Store::open_for_hook(&path).unwrap().unwrap();
        let err = store.get_session("s1").unwrap_err();
        assert!(is_schema_missing(&err), "{err}");
        let tables: i64 = Connection::open(&path).unwrap()
            .query_row("SELECT count(*) FROM sqlite_master WHERE type='table'", [], |r| r.get(0)).unwrap();
        assert_eq!(tables, 1, "open_for_hook must not create tables");
    }

    #[test]
    fn migrated_store_reads_normally() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ninox.db");
        Store::open(&path).unwrap();
        let store = Store::open_for_hook(&path).unwrap().unwrap();
        assert!(store.get_session("ghost").unwrap().is_none());
    }

    #[test]
    fn write_lock_wait_is_bounded_by_hook_busy_timeout() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ninox.db");
        Store::open(&path).unwrap();
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let store = Store::open_for_hook(&path).unwrap().unwrap();
        let started = Instant::now();
        let err = store.conn.lock().unwrap()
            .execute("UPDATE sessions SET name = name", []).unwrap_err();
        let waited = started.elapsed();
        assert!(matches!(err, rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::DatabaseBusy), "{err}");
        assert!(waited >= Duration::from_millis(400) && waited < Duration::from_millis(2000), "{waited:?}");
    }
}
