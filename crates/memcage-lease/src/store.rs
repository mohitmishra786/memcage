//! Lease persistence.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use memcage_core::{LeaseHandle, MemcageError, MemoryBudget, Result};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::process::ProcessId;
use crate::process_group::is_valid_lease_id;
use crate::state::LeaseState;

/// A persisted lease and everything needed to clean up after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRecord {
    /// Process group the record describes.
    pub handle: LeaseHandle,
    /// Last persisted lifecycle state.
    pub state: LeaseState,
    /// Limits that the supervisor enforces.
    pub budget: MemoryBudget,
    /// Boot during which the group was started.
    pub boot_id: String,
    /// Identity of the process that supervises the lease.
    pub owner: ProcessId,
    /// Processes of the lease that were seen last, including the leader.
    pub members: Vec<ProcessId>,
    /// Command line, for display only.
    pub command: String,
    /// Creation time in seconds since the Unix epoch.
    pub created_at: u64,
}

/// Durable storage for lease records.
pub trait LeaseStore {
    /// Inserts `record`, replacing any record with the same lease ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be written.
    fn upsert(&mut self, record: &LeaseRecord) -> Result<()>;

    /// Returns every persisted record, oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error when the records cannot be read.
    fn list(&self) -> Result<Vec<LeaseRecord>>;

    /// Deletes the record with the given lease ID, if it exists.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be deleted.
    fn remove(&mut self, lease_id: &str) -> Result<()>;

    /// Returns the budget of a lease, or `None` when there is no such lease.
    ///
    /// # Errors
    ///
    /// Returns an error when the budget cannot be read.
    fn budget(&self, lease_id: &str) -> Result<Option<MemoryBudget>>;

    /// Replaces the budget of a lease.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::LeaseNotFound`] when there is no such lease, or
    /// another error when the budget cannot be written.
    fn set_budget(&mut self, lease_id: &str, budget: &MemoryBudget) -> Result<()>;

    /// Replaces the lifecycle state and the members of a lease, and leaves its
    /// budget alone. Does nothing when there is no such lease.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be written.
    fn record_progress(
        &mut self,
        lease_id: &str,
        state: LeaseState,
        members: &[ProcessId],
    ) -> Result<()>;
}

/// Private directory that holds the database and per-lease scratch space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir {
    root: PathBuf,
}

impl StateDir {
    /// Creates the directory if needed and restricts it to its owner.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` is a symlink or not a directory, belongs to
    /// another user, or cannot be created.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        private_dir(&root)?;
        Ok(Self { root })
    }

    /// `$MEMCAGE_STATE_DIR`, or `~/.local/state/memcage`.
    ///
    /// # Errors
    ///
    /// Returns an error when neither variable holds an absolute path.
    pub fn default_path() -> Result<PathBuf> {
        let from_env = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        from_env("MEMCAGE_STATE_DIR")
            .or_else(|| Some(from_env("HOME")?.join(".local/state/memcage")))
            .ok_or_else(|| {
                MemcageError::InvalidOption(
                    "HOME or MEMCAGE_STATE_DIR must be an absolute path".to_owned(),
                )
            })
    }

    /// Location of the directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Opens the lease database in this directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be opened.
    pub fn store(&self) -> Result<SqliteStore> {
        SqliteStore::open(&self.root.join("leases.db"))
    }

    /// Creates the scratch directory of a lease. It is deleted when the returned
    /// value is dropped, or by [`StateDir::sweep_scratch`] after a crash.
    ///
    /// # Errors
    ///
    /// Returns an error when the ID is malformed or the directory cannot be
    /// created.
    pub fn create_scratch(&self, lease_id: &str) -> Result<Scratch> {
        let path = self.scratch_path(lease_id)?;
        private_dir(&self.root.join("scratch"))?;
        loop {
            private_dir(&path)?;
            let lock = match File::open(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                lock => lock?,
            };
            lock.lock_shared()?;
            // A sweep may have deleted the new directory before it was locked.
            let own = lock.metadata()?;
            if fs::symlink_metadata(&path)
                .is_ok_and(|current| (current.dev(), current.ino()) == (own.dev(), own.ino()))
            {
                return Ok(Scratch { path, _lock: lock });
            }
        }
    }

    /// Deletes scratch directories whose supervisor is gone and that belong to
    /// none of the leases in `keep`. Returns their lease IDs. With `dry_run`,
    /// only reports what it would delete.
    ///
    /// # Errors
    ///
    /// Returns an error when a directory cannot be read or deleted.
    pub fn sweep_scratch(&self, keep: &[String], dry_run: bool) -> Result<Vec<String>> {
        let entries = match fs::read_dir(self.root.join("scratch")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut swept = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if !is_valid_lease_id(&id) || keep.contains(&id) {
                continue;
            }
            // The supervisor holds a shared lock, which ends with its process.
            let Ok(directory) = File::open(entry.path()) else {
                continue;
            };
            if directory.try_lock().is_err() {
                continue;
            }
            if !dry_run {
                remove_tree(&entry.path())?;
            }
            swept.push(id);
        }
        swept.sort_unstable();
        Ok(swept)
    }

    fn scratch_path(&self, lease_id: &str) -> Result<PathBuf> {
        if is_valid_lease_id(lease_id) {
            Ok(self.root.join("scratch").join(lease_id))
        } else {
            Err(MemcageError::LeaseNotFound(lease_id.to_owned()))
        }
    }
}

/// Private directory that exists as long as its lease.
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
    _lock: File,
}

impl Scratch {
    /// Location of the directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Creates a private subdirectory.
    ///
    /// # Errors
    ///
    /// Returns an error when it cannot be created.
    pub fn subdirectory(&self, name: &str) -> Result<PathBuf> {
        let path = self.path.join(name);
        private_dir(&path)?;
        Ok(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // What cannot be deleted now is deleted by the next sweep.
        let _ = remove_tree(&self.path);
    }
}

/// Deletes a directory tree that may contain read-only directories.
fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(path)?;
            Ok(fs::remove_dir_all(path)?)
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn make_writable(directory: &Path) -> Result<()> {
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        // The type of the entry itself, so symlinks are not followed.
        if entry.file_type()?.is_dir() {
            make_writable(&entry.path())?;
        }
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    // SAFETY: `geteuid` has no preconditions.
    let user = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != user {
        return Err(MemcageError::Storage(format!(
            "{} must be a directory owned by the current user",
            path.display()
        )));
    }
    if metadata.mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Lease records and settings in an SQLite database.
#[derive(Debug)]
pub struct SqliteStore {
    connection: Connection,
}

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
    CREATE TABLE leases (
        lease_id      TEXT PRIMARY KEY,
        pgid          INTEGER NOT NULL,
        pid           INTEGER NOT NULL,
        state         TEXT NOT NULL,
        soft_limit_mb INTEGER NOT NULL,
        hard_limit_mb INTEGER NOT NULL,
        idle_ttl_secs INTEGER NOT NULL,
        boot_id       TEXT NOT NULL,
        owner_pid     INTEGER NOT NULL,
        owner_started INTEGER NOT NULL,
        command       TEXT NOT NULL,
        created_at    INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE members (
        lease_id TEXT NOT NULL REFERENCES leases ON DELETE CASCADE,
        pid      INTEGER NOT NULL,
        started  INTEGER NOT NULL,
        PRIMARY KEY (lease_id, pid)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE settings (
        name  TEXT PRIMARY KEY,
        value TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;
";

const COLUMNS: &str = "lease_id, pgid, pid, state, soft_limit_mb, hard_limit_mb, \
    idle_ttl_secs, boot_id, owner_pid, owner_started, command, created_at";

fn storage(error: rusqlite::Error) -> MemcageError {
    MemcageError::Storage(error.to_string())
}

impl SqliteStore {
    /// Opens the database at `path`, creating it readable by its owner only.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be opened or was written by a
    /// newer version.
    pub fn open(path: &Path) -> Result<Self> {
        // SQLite gives its sidecar files the permissions of the main file.
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        let connection = Connection::open(path).map_err(storage)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(storage)?;
        connection
            .pragma_update_and_check(None, "journal_mode", "wal", |_| Ok(()))
            .map_err(storage)?;
        Self::prepare(connection)
    }

    /// Creates a database that lives only in memory.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot be initialised.
    pub fn open_in_memory() -> Result<Self> {
        Self::prepare(Connection::open_in_memory().map_err(storage)?)
    }

    fn prepare(mut connection: Connection) -> Result<Self> {
        connection
            .pragma_update(None, "synchronous", "normal")
            .map_err(storage)?;
        connection
            .pragma_update(None, "foreign_keys", true)
            .map_err(storage)?;
        // Two processes may create the database at the same time.
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let version: i64 = transaction
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(storage)?;
        match version {
            0 => {
                transaction.execute_batch(SCHEMA).map_err(storage)?;
                transaction
                    .pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(storage)?;
            }
            SCHEMA_VERSION => {}
            newer => {
                return Err(MemcageError::Storage(format!(
                    "format {newer} was written by a newer version of memcage"
                )));
            }
        }
        transaction.commit().map_err(storage)?;
        Ok(Self { connection })
    }

    /// Returns one record, or `None` when there is no lease with this ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be read.
    pub fn get(&self, lease_id: &str) -> Result<Option<LeaseRecord>> {
        let record = self
            .connection
            .query_row(
                &format!("SELECT {COLUMNS} FROM leases WHERE lease_id = ?1"),
                [lease_id],
                read_lease,
            )
            .optional()
            .map_err(storage)?;
        record.map(|record| self.with_members(record)).transpose()
    }

    /// Returns a saved setting.
    ///
    /// # Errors
    ///
    /// Returns an error when the setting cannot be read.
    pub fn setting(&self, name: &str) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT value FROM settings WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)
    }

    /// Saves settings, all of them or none.
    ///
    /// # Errors
    ///
    /// Returns an error when the settings cannot be written.
    pub fn save_settings(&mut self, settings: &[(&str, String)]) -> Result<()> {
        let transaction = self.connection.transaction().map_err(storage)?;
        for (name, value) in settings {
            transaction
                .execute(
                    "INSERT OR REPLACE INTO settings (name, value) VALUES (?1, ?2)",
                    params![name, value],
                )
                .map_err(storage)?;
        }
        transaction.commit().map_err(storage)
    }

    fn with_members(&self, mut record: LeaseRecord) -> Result<LeaseRecord> {
        let mut statement = self
            .connection
            .prepare("SELECT pid, started FROM members WHERE lease_id = ?1 ORDER BY pid")
            .map_err(storage)?;
        record.members = statement
            .query_map([&record.handle.lease_id], |row| {
                Ok(ProcessId {
                    pid: row.get(0)?,
                    started: row.get::<_, i64>(1)?.cast_unsigned(),
                })
            })
            .and_then(Iterator::collect)
            .map_err(storage)?;
        Ok(record)
    }
}

fn read_lease(row: &Row<'_>) -> rusqlite::Result<LeaseRecord> {
    let unsigned = |index: usize| row.get::<_, i64>(index).map(i64::cast_unsigned);
    let state: String = row.get(3)?;
    Ok(LeaseRecord {
        handle: LeaseHandle {
            lease_id: row.get(0)?,
            pgid: row.get(1)?,
            pid: row.get(2)?,
        },
        state: LeaseState::from_name(&state).ok_or(rusqlite::Error::InvalidQuery)?,
        budget: MemoryBudget {
            soft_limit_mb: unsigned(4)?,
            hard_limit_mb: unsigned(5)?,
            idle_ttl_secs: unsigned(6)?,
        },
        boot_id: row.get(7)?,
        owner: ProcessId {
            pid: row.get(8)?,
            started: unsigned(9)?,
        },
        members: Vec::new(),
        command: row.get(10)?,
        created_at: unsigned(11)?,
    })
}

fn write_members(
    connection: &Connection,
    lease_id: &str,
    members: &[ProcessId],
) -> rusqlite::Result<()> {
    connection.execute("DELETE FROM members WHERE lease_id = ?1", [lease_id])?;
    let mut insert =
        connection.prepare("INSERT INTO members (lease_id, pid, started) VALUES (?1, ?2, ?3)")?;
    for member in members {
        insert.execute(params![lease_id, member.pid, member.started.cast_signed()])?;
    }
    Ok(())
}

impl LeaseStore for SqliteStore {
    fn upsert(&mut self, record: &LeaseRecord) -> Result<()> {
        let id = &record.handle.lease_id;
        let transaction = self.connection.transaction().map_err(storage)?;
        transaction
            .execute(
                &format!(
                    "INSERT OR REPLACE INTO leases ({COLUMNS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
                ),
                params![
                    id,
                    record.handle.pgid,
                    record.handle.pid,
                    record.state.as_str(),
                    record.budget.soft_limit_mb.cast_signed(),
                    record.budget.hard_limit_mb.cast_signed(),
                    record.budget.idle_ttl_secs.cast_signed(),
                    record.boot_id,
                    record.owner.pid,
                    record.owner.started.cast_signed(),
                    record.command,
                    record.created_at.cast_signed(),
                ],
            )
            .map_err(storage)?;
        write_members(&transaction, id, &record.members).map_err(storage)?;
        transaction.commit().map_err(storage)
    }

    fn list(&self) -> Result<Vec<LeaseRecord>> {
        let records: Vec<_> = self
            .connection
            .prepare(&format!(
                "SELECT {COLUMNS} FROM leases ORDER BY created_at, lease_id"
            ))
            .and_then(|mut statement| statement.query_map([], read_lease)?.collect())
            .map_err(storage)?;
        records
            .into_iter()
            .map(|record| self.with_members(record))
            .collect()
    }

    fn remove(&mut self, lease_id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM leases WHERE lease_id = ?1", [lease_id])
            .map(drop)
            .map_err(storage)
    }

    fn budget(&self, lease_id: &str) -> Result<Option<MemoryBudget>> {
        self.connection
            .prepare(
                "SELECT soft_limit_mb, hard_limit_mb, idle_ttl_secs FROM leases \
                 WHERE lease_id = ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row([lease_id], |row| {
                        Ok(MemoryBudget {
                            soft_limit_mb: row.get::<_, i64>(0)?.cast_unsigned(),
                            hard_limit_mb: row.get::<_, i64>(1)?.cast_unsigned(),
                            idle_ttl_secs: row.get::<_, i64>(2)?.cast_unsigned(),
                        })
                    })
                    .optional()
            })
            .map_err(storage)
    }

    fn set_budget(&mut self, lease_id: &str, budget: &MemoryBudget) -> Result<()> {
        let changed = self
            .connection
            .execute(
                "UPDATE leases SET soft_limit_mb = ?2, hard_limit_mb = ?3, idle_ttl_secs = ?4 \
                 WHERE lease_id = ?1",
                params![
                    lease_id,
                    budget.soft_limit_mb.cast_signed(),
                    budget.hard_limit_mb.cast_signed(),
                    budget.idle_ttl_secs.cast_signed(),
                ],
            )
            .map_err(storage)?;
        if changed == 0 {
            return Err(MemcageError::LeaseNotFound(lease_id.to_owned()));
        }
        Ok(())
    }

    fn record_progress(
        &mut self,
        lease_id: &str,
        state: LeaseState,
        members: &[ProcessId],
    ) -> Result<()> {
        let transaction = self.connection.transaction().map_err(storage)?;
        let changed = transaction
            .execute(
                "UPDATE leases SET state = ?2 WHERE lease_id = ?1",
                params![lease_id, state.as_str()],
            )
            .map_err(storage)?;
        if changed == 0 {
            return Ok(());
        }
        write_members(&transaction, lease_id, members).map_err(storage)?;
        transaction.commit().map_err(storage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(lease_id: &str, created_at: u64) -> LeaseRecord {
        LeaseRecord {
            handle: LeaseHandle {
                lease_id: lease_id.to_owned(),
                pgid: 41,
                pid: 41,
            },
            state: LeaseState::Active,
            budget: MemoryBudget::with_hard_limit(1000, 60),
            boot_id: "boot".to_owned(),
            owner: ProcessId { pid: 7, started: 8 },
            members: vec![
                ProcessId {
                    pid: 41,
                    started: 9,
                },
                ProcessId {
                    pid: 42,
                    started: u64::MAX,
                },
            ],
            command: "make -j8".to_owned(),
            created_at,
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn records_round_trip_in_creation_order() {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let (late, early) = (record("late", 2), record("early", 1));
        store.upsert(&late).unwrap();
        store.upsert(&early).unwrap();
        assert_eq!(store.list().unwrap(), [early.clone(), late.clone()]);
        assert_eq!(store.get("late").unwrap(), Some(late));
        assert_eq!(store.get("none").unwrap(), None);

        store.remove("late").unwrap();
        store.remove("late").unwrap();
        assert_eq!(store.list().unwrap(), [early]);
    }

    #[test]
    fn progress_and_budget_are_independent() {
        let mut store = SqliteStore::open_in_memory().unwrap();
        store.upsert(&record("a", 1)).unwrap();
        let budget = MemoryBudget::with_hard_limit(50, 5);
        store.set_budget("a", &budget).unwrap();
        store
            .record_progress("a", LeaseState::Idle, &[ProcessId { pid: 3, started: 4 }])
            .unwrap();

        let stored = store.get("a").unwrap().unwrap();
        assert_eq!(stored.budget, budget);
        assert_eq!(store.budget("a").unwrap(), Some(budget));
        assert_eq!(stored.state, LeaseState::Idle);
        assert_eq!(stored.members, [ProcessId { pid: 3, started: 4 }]);
    }

    #[test]
    fn missing_leases_are_reported() {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let budget = MemoryBudget::with_hard_limit(50, 5);
        assert!(matches!(
            store.set_budget("a", &budget),
            Err(MemcageError::LeaseNotFound(_))
        ));
        assert_eq!(store.budget("a").unwrap(), None);
        store.record_progress("a", LeaseState::Idle, &[]).unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn state_is_private_and_survives_reopening() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("state");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        let state = StateDir::open(&root).unwrap();
        let mut store = state.store().unwrap();
        store.upsert(&record("a", 1)).unwrap();
        store
            .save_settings(&[("one", "1".to_owned()), ("two", "2".to_owned())])
            .unwrap();
        assert_eq!(mode(&root), 0o700);
        for name in ["leases.db", "leases.db-wal", "leases.db-shm"] {
            assert_eq!(mode(&root.join(name)), 0o600, "{name}");
        }
        // A second connection sees the data while the first is still open.
        let other = state.store().unwrap();
        assert_eq!(other.list().unwrap(), [record("a", 1)]);
        assert_eq!(other.setting("two").unwrap().as_deref(), Some("2"));
        assert_eq!(other.setting("three").unwrap(), None);
    }

    #[test]
    fn a_symlinked_state_directory_is_refused() {
        let parent = tempfile::tempdir().unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(parent.path(), &link).unwrap();
        assert!(matches!(
            StateDir::open(link),
            Err(MemcageError::Storage(_))
        ));
    }

    #[test]
    fn newer_databases_are_refused() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("leases.db");
        let connection = Connection::open(&path).unwrap();
        connection.pragma_update(None, "user_version", 99).unwrap();
        drop(connection);
        assert!(matches!(
            SqliteStore::open(&path),
            Err(MemcageError::Storage(_))
        ));
    }

    #[test]
    fn scratch_directories_end_with_their_lease() {
        let parent = tempfile::tempdir().unwrap();
        let state = StateDir::open(parent.path().join("state")).unwrap();
        assert!(state.sweep_scratch(&[], false).unwrap().is_empty());
        assert!(state.create_scratch("../escape").is_err());

        let ids = ["0123456789ab", "0123456789ac", "0123456789ad"].map(str::to_owned);
        let used = state.create_scratch(&ids[0]).unwrap();
        // The other two were left behind by supervisors that crashed.
        for id in &ids[1..] {
            let path = parent.path().join("state/scratch").join(id).join("sealed");
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("file"), "x").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
        }
        // One of them still has processes that a lease record describes.
        let keep = &ids[1..2];
        for dry_run in [true, false] {
            assert_eq!(state.sweep_scratch(keep, dry_run).unwrap(), ids[2..]);
        }
        assert_eq!(state.sweep_scratch(keep, false).unwrap(), [""; 0]);
        assert!(used.path().exists());

        let sealed = used.subdirectory("sealed").unwrap();
        fs::write(sealed.join("file"), "x").unwrap();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o500)).unwrap();
        let path = used.path().to_owned();
        drop(used);
        assert!(!path.exists());
    }
}
