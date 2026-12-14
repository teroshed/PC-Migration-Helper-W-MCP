//! Best-effort housekeeping for large, idle SQLite WAL files.
use crate::{background, Shared};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    thread,
    time::Duration,
};

const INTERVAL: Duration = Duration::from_secs(60);
const OVERSIZED_WAL_BYTES: u64 = 128 * 1024 * 1024;
// Avoid pulling a multi-GiB recovery into a housekeeping call. Ordinary
// autocheckpoints and the explicit exit checkpoint still cover large backlogs.
const MAX_CHECKPOINT_BACKLOG_BYTES: i64 = 32 * 1024 * 1024;

pub(crate) fn start(state: &Shared) {
    let state = Arc::downgrade(state);
    let _ = thread::Builder::new()
        .name("migration-wal-maintenance".into())
        .spawn(move || loop {
            thread::sleep(INTERVAL);
            let Some(state) = state.upgrade() else { return };
            let inventory = &state.index.path;
            let audit = state.audit.database_path();
            let targets = [inventory.as_path(), audit]
                .into_iter()
                .filter(|path| oversized(path, OVERSIZED_WAL_BYTES))
                .collect::<Vec<_>>();
            if targets.is_empty()
                || state.index.running.load(Ordering::SeqCst)
                || state.audit.is_running()
            {
                continue;
            }
            for target in targets {
                // Participate in the ordinary bounded drain. Once an exit ticket is
                // open, observe() declines this optional activity.
                let Ok(_observation) = state.background.observe() else {
                    break;
                };
                let Ok(activity) = background::activity(&state) else {
                    break;
                };
                if activity["observations"] != 1
                    || activity["inventory"] == true
                    || activity["hash"] == true
                    || activity["copy"] == true
                    || activity["mirror"] == true
                {
                    break;
                }
                // A lock conflict or an inaccessible DB is retried next interval.
                let _ = truncate_idle(target);
            }
        });
}

fn wal_path(database: &Path) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push("-wal");
    path.into()
}

fn oversized(database: &Path, minimum: u64) -> bool {
    fs::metadata(wal_path(database)).is_ok_and(|metadata| metadata.len() > minimum)
}

fn truncate_idle(path: &Path) -> rusqlite::Result<bool> {
    // Open an existing database only. Do not call the normal connection setup,
    // which permits 15 seconds of lock waits before this best-effort operation.
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::ZERO)?;
    let page_size: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let (busy, frames, saved): (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if busy != 0
        || frames < 0
        || frames.saturating_sub(saved).saturating_mul(page_size) > MAX_CHECKPOINT_BACKLOG_BYTES
    {
        return Ok(false);
    }
    let (busy, frames, saved): (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    Ok(busy == 0 && frames == saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_wal_defers_for_a_reader_then_truncates() {
        let root = std::env::temp_dir().join(format!(
            "migration-wal-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("fixture.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE evidence(id INTEGER PRIMARY KEY, payload TEXT);
            INSERT INTO evidence VALUES(1,'before');",
            )
            .unwrap();
        let mut reader = Connection::open(&path).unwrap();
        let read = reader.transaction().unwrap();
        assert_eq!(
            read.query_row("SELECT payload FROM evidence WHERE id=1", [], |row| row
                .get::<_, String>(
                0
            ))
            .unwrap(),
            "before"
        );
        writer
            .execute(
                "UPDATE evidence SET payload=hex(zeroblob(16384)) WHERE id=1",
                [],
            )
            .unwrap();
        assert!(oversized(&path, 8192));
        assert!(!truncate_idle(&path).unwrap());
        assert!(oversized(&path, 8192));
        read.commit().unwrap();
        assert!(truncate_idle(&path).unwrap());
        assert!(!oversized(&path, 0));
        drop(reader);
        drop(writer);
        fs::remove_dir_all(root).unwrap();
    }
}
