//! What this module does NOT do, and says so: the per-statement VM budget (a progress handler paying
//! VM steps) is not reproduced; the write-table allowlist DOES live with the driver
//! ([`super::sqlite`]'s authorizer, driven by [`super::driver::Tx::narrow_writes`]). The bounds that do
//! not need an engine (payload/result/receipt bytes, items, depth) are enforced in [`super::model`].

use std::path::Path;

use fleetd_infra::fs::{LockGuard, statvfs};

use super::code;
use super::driver::{Driver, Row, Sql};
use super::model::{self, Limits, PROTOCOL_VERSION, SCHEMA_VERSION, STATE_MODEL_FLOOR};
use super::StoreError;

pub const SCHEMA_SQL: &str = include_str!("../schema.sql");

pub fn schema_statements() -> Result<Vec<String>, StoreError> {
    super::splitter::split(SCHEMA_SQL)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    /// The store's domain id, minted once.
    pub domain_id: String,
    /// This opening's writer epoch; every write records it.
    pub writer_epoch: i64,
    /// This opening's writer instance id.
    pub writer_instance: String,
    /// Whether the database was created by this opening.
    pub created: bool,
    /// Whether this opening migrated a v2 store to v3.
    pub migrated_roles: bool,
    /// The page count the database opened with.
    pub pages: i64,
    /// The most pages the byte budget allows.
    pub max_pages: i64,
    /// The page size.
    pub page_size: i64,
    /// Free pages at open.
    pub free_pages: i64,
}

/// One open identity store: the driver, the lock guard that fences it, and what opening learned.
pub struct Opened<D: Driver> {
    /// The engine.
    pub driver: D,
    /// What this opening cost and found.
    pub opening: Opening,
    /// The private root.
    pub root: std::path::PathBuf,
    /// Held while the store is open; dropping or closing it releases the writer lock.
    _lock: Option<LockGuard>,
}

impl<D: Driver> Opened<D> {
    /// Close the engine and release the writer lock. Idempotent.
    pub fn close(&mut self) {
        self.driver.close();
        self._lock = None;
    }
    pub fn identities(&mut self) -> Result<Vec<Row>, StoreError> {
        self.driver.query_all(
            "SELECT k.public_key_hex,k.label,k.project_id,k.repo_id,k.principal_id,k.session_id,k.seat_id,\
             s.incarnation_id,p.team_id,EXISTS (SELECT 1 FROM operations o WHERE o.project_id=k.project_id \
             AND o.principal_id=k.principal_id AND o.key_namespace='fleetd.native-bind/1' \
             AND o.idempotency_key='first' AND o.verb='identity.bind') \
             FROM identity_keys k JOIN sessions s USING (project_id,session_id) \
             JOIN projects p ON p.project_id=k.project_id WHERE k.revoked=0 AND s.state='ACTIVE' \
             AND (s.incarnation_id IS NULL OR EXISTS (SELECT 1 FROM seat_incarnations i \
             WHERE i.project_id=s.project_id AND i.incarnation_id=s.incarnation_id \
             AND i.principal_id=s.principal_id AND i.state='ACTIVE'))",
            &[],
        )
    }

    pub fn grants(&mut self) -> Result<Vec<Row>, StoreError> {
        self.driver.query_all(
            "SELECT principal_id,project_id,repo_id,capability FROM grants WHERE revoked=0",
            &[],
        )
    }
}

impl<D: Driver> Drop for Opened<D> {
    fn drop(&mut self) {
        self.close();
    }
}

/// The preflight result: the private root, its held lock, and whether the database was created.
struct Preflight {
    root: std::path::PathBuf,
    lock: LockGuard,
    created: bool,
}

/// Read-only sentinel handle held across a handover's `wait_gate` after [`prewarm`] ran `validate_schema`
/// against `state.sqlite3` (faulting its pages into the OS page cache while the replaced front still serves).
/// Keeping this idle `mode=ro` handle open prevents the replaced front's close from running a WAL checkpoint;
/// [`open_with_prewarm`] drops it right after acquiring `writer.lock` and then runs the full `validate_schema`
/// unchanged from RAM.
pub struct Prewarm {
    _sentinel: super::sqlite::Sqlite,
}

/// Test-only slow-read simulation (debug builds only): milliseconds charged per uncached 64 KiB chunk of
/// `state.sqlite3` right before `validate_schema` reads the file. A file counts as warm in this process only
/// after `validate_schema` actually read `>= len` bytes of the exact unmodified `(dev, ino, len, mtime)` stamp
/// (works deterministically on both `ext4`/`nvme` and Fab `tmpfs` scratch dirs where `fadvise_dontneed` is a no-op).
#[cfg(debug_assertions)]
pub const TEST_UNCACHED_READ_MS_ENV: &str = "FLEETD_TEST_IDENTITY_UNCACHED_READ_MS";
/// Test-only toggle (debug builds only) to skip `prewarm` before `wait_gate` for paired before/after handover tests.
#[cfg(debug_assertions)]
pub const TEST_SKIP_PREWARM_ENV: &str = "FLEETD_TEST_SKIP_IDENTITY_PREWARM";

#[cfg(debug_assertions)]
type DbStamp = (u64, u64, u64, i64, i64);

#[cfg(debug_assertions)]
fn warmed_dbs() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, DbStamp>> {
    static WARMED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, DbStamp>>> =
        std::sync::OnceLock::new();
    WARMED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(debug_assertions)]
fn db_stamp(path: &Path) -> Option<DbStamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

#[cfg(debug_assertions)]
fn validate_with_cold_read_sim<D: Driver>(
    root: &Path,
    driver: &mut D,
    statements: &[&str],
    version: i64,
) -> Result<(), StoreError> {
    let db_path = root.join("state.sqlite3");
    let stamp = db_stamp(&db_path);
    #[allow(clippy::disallowed_methods, reason = "debug/test-only hook matching handover::HOLD_AFTER_GO_ENV")]
    let ms_per_chunk = std::env::var(TEST_UNCACHED_READ_MS_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0);
    if let (Some(ms_per_chunk), Some(st)) = (ms_per_chunk, stamp) {
        let warm = warmed_dbs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&db_path)
            .copied()
            == Some(st);
        if !warm && st.2 > 0 {
            let chunks = st.2.div_ceil(65_536);
            let sleep_ms = chunks.saturating_mul(ms_per_chunk).min(10_000);
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        }
    }
    let r0 = fleetd_infra::proc::thread_read_bytes();
    validate_schema(driver, statements, version)?;
    if let Some(st) = stamp {
        let read_bytes = r0
            .and_then(|before| fleetd_infra::proc::thread_read_bytes().map(|after| after.saturating_sub(before)))
            .unwrap_or(st.2);
        if read_bytes >= st.2 && db_stamp(&db_path) == Some(st) {
            warmed_dbs().lock().unwrap_or_else(|e| e.into_inner()).insert(db_path, st);
        }
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
fn validate_with_cold_read_sim<D: Driver>(
    _root: &Path,
    driver: &mut D,
    statements: &[&str],
    version: i64,
) -> Result<(), StoreError> {
    validate_schema(driver, statements, version)
}

/// Pre-warm an existing v3 WAL identity store at `root` before handover's `wait_gate`: open read-only (`mode=ro`,
/// never taking `writer.lock`), run the full `validate_schema` once to fault every page into the OS page cache,
/// and return the idle read-only handle so the replaced front's close skips close-time WAL checkpointing.
/// Returns `Ok(None)` when no store exists yet or it is not a v3 WAL store; any error lets the caller proceed
/// normally with cold open after `wait_gate`.
pub fn prewarm(root: &Path, limits: &Limits) -> Result<Option<Prewarm>, StoreError> {
    limits.checked()?;
    if !root.is_absolute() || root.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(StoreError::new(
            code::UNSAFE_PATH,
            "the store root must be absolute and hold no '..'",
        ));
    }
    check_root_mode(root)?;
    let db_path = root.join("state.sqlite3");
    match std::fs::symlink_metadata(&db_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StoreError::bare(code::STORAGE_IO)),
        Ok(_) => {}
    }
    let statements = schema_statements()?;
    let check: Vec<&str> = statements.iter().map(String::as_str).collect();
    let mut ro = super::sqlite::Sqlite::open_ro_driver(root, limits)?;
    let user_version = pragma_int(&mut ro, "user_version")?;
    let journal = pragma_text(&mut ro, "journal_mode")?;
    if user_version != SCHEMA_VERSION || journal.as_deref() != Some("wal") {
        return Ok(None);
    }
    validate_with_cold_read_sim(root, &mut ro, &check, SCHEMA_VERSION)?;
    Ok(Some(Prewarm { _sentinel: ro }))
}

pub fn open<D: Driver>(root: &Path, driver: D, limits: &Limits) -> Result<Opened<D>, StoreError> {
    let mut none = None;
    open_with_prewarm(root, driver, limits, &mut none)
}

/// Open the store under `root` on `driver`, dropping any handover `prewarm` sentinel only after `writer.lock`
/// is acquired (so `WRITER_LOCKED` retries keep the sentinel open) and then running the full `validate_schema`
/// unchanged against the warmed pages.
pub fn open_with_prewarm<D: Driver>(
    root: &Path,
    mut driver: D,
    limits: &Limits,
    prewarm: &mut Option<Prewarm>,
) -> Result<Opened<D>, StoreError> {
    limits.checked()?;
    let pre = preflight(root)?;
    // From here a failure drops `pre`, which releases the lock. Release any read-only pre-warm sentinel now that
    // we hold `writer.lock`, so `driver` is the sole connection before `validate_schema` and writes run.
    drop(prewarm.take());
    driver.open(&pre.root)?;

    let opened = driver
        .query_one("PRAGMA page_count", &[])?
        .and_then(|row| row.first().and_then(Sql::as_int))
        .unwrap_or(0);
    let _open_budget = limits.max_sql_steps + limits.open_sql_steps_per_page * opened.max(0) as u64;

    let statements = schema_statements()?;
    let role_statements: Vec<&str> = statements
        .iter()
        .filter(|s| s.contains("CREATE TABLE identity_roles ") || s.contains("CREATE TRIGGER identity_roles_no_"))
        .map(String::as_str)
        .collect();

    let user_version = pragma_int(&mut driver, "user_version")?;
    let migrate_roles = !pre.created && user_version == 2;
    if !pre.created {
        let check: Vec<&str> = if migrate_roles {
            statements
                .iter()
                .filter(|s| !role_statements.contains(&s.as_str()))
                .map(String::as_str)
                .collect()
        } else {
            statements.iter().map(String::as_str).collect()
        };
        validate_with_cold_read_sim(&pre.root, &mut driver, &check, if migrate_roles { 2 } else { SCHEMA_VERSION })?;
    }
    driver.execute("PRAGMA trusted_schema=OFF", &[])?;
    driver.execute("PRAGMA foreign_keys=ON", &[])?;
    if pragma_text(&mut driver, "journal_mode=WAL")?.as_deref() != Some("wal") {
        return Err(StoreError::bare(code::DURABILITY_UNAVAILABLE));
    }
    driver.execute("PRAGMA synchronous=FULL", &[])?;
    durability(&mut driver)?;
    let page_size = pragma_int(&mut driver, "page_size")?;
    let pages = if page_size > 0 {
        limits.max_storage_bytes / page_size as u64
    } else {
        0
    };
    if pages == 0 {
        return Err(StoreError::bare(code::BACKPRESSURE));
    }
    let max_pages = driver
        .query_one(&format!("PRAGMA max_page_count={pages}"), &[])?
        .and_then(|row| row.first().and_then(Sql::as_int))
        .unwrap_or(0);
    if max_pages <= 0 || max_pages as u64 > pages {
        return Err(StoreError::bare(code::BACKPRESSURE));
    }

    let domain_id = model::fresh_id()?;
    let writer_instance = model::fresh_id()?;
    let created = pre.created;
    let mut migrated_roles = false;

    driver.execute_in_tx(&mut |tx| {
        if pre.created {
            for statement in &statements {
                tx.execute(statement, &[])?;
            }
            tx.execute(&format!("PRAGMA user_version={SCHEMA_VERSION}"), &[])?;
            tx.execute(
                "INSERT INTO authority VALUES (1,?,1,?,?,?,?,0)",
                &[
                    Sql::Text(domain_id.clone()),
                    Sql::Text(writer_instance.clone()),
                    Sql::Int(SCHEMA_VERSION),
                    Sql::Int(PROTOCOL_VERSION),
                    Sql::Int(STATE_MODEL_FLOOR),
                ],
            )?;
        } else {
            if migrate_roles {
                for statement in &role_statements {
                    tx.execute(statement, &[])?;
                }
                tx.execute(&format!("PRAGMA user_version={SCHEMA_VERSION}"), &[])?;
                tx.execute(
                    "UPDATE authority SET schema_version=? WHERE singleton=1",
                    &[Sql::Int(SCHEMA_VERSION)],
                )?;
            }
            tx.execute(
                "UPDATE authority SET writer_epoch=writer_epoch+1, writer_instance=? WHERE singleton=1",
                &[Sql::Text(writer_instance.clone())],
            )?;
        }
        Ok(())
    })?;
    if migrate_roles {
        let all: Vec<&str> = statements.iter().map(String::as_str).collect();
        validate_schema(&mut driver, &all, SCHEMA_VERSION)?;
        migrated_roles = true;
    }

    let authority = driver
        .query_one(
            "SELECT domain_id,writer_epoch,writer_instance FROM authority WHERE singleton=1",
            &[],
        )?
        .ok_or_else(|| StoreError::bare(code::SCHEMA_UNSAFE))?;
    let epoch = authority.get(1).and_then(Sql::as_int).unwrap_or(0);
    if epoch <= 0 {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    }
    let domain_id = authority
        .first()
        .and_then(Sql::as_text)
        .unwrap_or_default()
        .to_owned();
    let writer_instance = authority
        .get(2)
        .and_then(Sql::as_text)
        .unwrap_or_default()
        .to_owned();
    let dir = fleetd_infra::fs::open_no_follow(
        &pre.root,
        std::fs::OpenOptions::new().read(true),
        false,
    )
    .map_err(|_| StoreError::bare(code::STORAGE_IO))?;
    dir.sync_all().map_err(|_| StoreError::bare(code::STORAGE_IO))?;
    check_artifacts(&pre.root)?;

    let free_pages = pragma_int(&mut driver, "freelist_count")?;
    let opening = Opening {
        domain_id,
        writer_epoch: epoch,
        writer_instance,
        created,
        migrated_roles,
        pages: opened,
        max_pages,
        page_size,
        free_pages,
    };
    let _ = user_version;
    Ok(Opened {
        driver,
        opening,
        root: pre.root,
        _lock: Some(pre.lock),
    })
}

fn pragma_int<D: Driver>(driver: &mut D, pragma: &str) -> Result<i64, StoreError> {
    Ok(driver
        .query_one(&format!("PRAGMA {pragma}"), &[])?
        .and_then(|row| row.first().and_then(Sql::as_int))
        .unwrap_or(0))
}

fn pragma_text<D: Driver>(driver: &mut D, pragma: &str) -> Result<Option<String>, StoreError> {
    Ok(driver
        .query_one(&format!("PRAGMA {pragma}"), &[])?
        .and_then(|row| row.first().and_then(Sql::as_text).map(str::to_owned)))
}

fn durability<D: Driver>(driver: &mut D) -> Result<(), StoreError> {
    let fk = pragma_int(driver, "foreign_keys")?;
    let sync = pragma_int(driver, "synchronous")?;
    let journal = pragma_text(driver, "journal_mode")?;
    if fk != 1 || sync != 2 || journal.as_deref() != Some("wal") {
        return Err(StoreError::bare(code::DURABILITY_UNAVAILABLE));
    }
    Ok(())
}

fn validate_schema<D: Driver>(driver: &mut D, statements: &[&str], version: i64) -> Result<(), StoreError> {
    if pragma_int(driver, "user_version")? != version {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    }
    let expected = driver.reference_manifest(statements)?;
    let manifest = driver.query_all(
        "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' \
         ORDER BY type,name LIMIT ?",
        &[Sql::Int(expected.len() as i64 + 1)],
    )?;
    if manifest != expected {
        return Err(StoreError::new(
            code::SCHEMA_UNSAFE,
            "the on-disk schema is not the reference schema for this version",
        ));
    }
    let quick = driver
        .query_one("PRAGMA quick_check(1)", &[])?
        .and_then(|row| row.first().and_then(Sql::as_text).map(str::to_owned));
    if quick.as_deref() != Some("ok") {
        return Err(StoreError::new(code::SCHEMA_UNSAFE, "quick_check did not answer ok"));
    }
    if driver.query_one("PRAGMA foreign_key_check", &[])?.is_some() {
        return Err(StoreError::new(
            code::SCHEMA_UNSAFE,
            "foreign_key_check found a dangling reference",
        ));
    }
    let row = driver.query_one(
        "SELECT schema_version,protocol_version,state_model_floor FROM authority WHERE singleton=1",
        &[],
    )?;
    let got: Option<Vec<i64>> = row.map(|r| r.iter().filter_map(Sql::as_int).collect());
    if got.as_deref() != Some(&[version, PROTOCOL_VERSION, STATE_MODEL_FLOOR][..]) {
        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
    }
    Ok(())
}

/// Two-set check: the fixed sidecar list, and (below) the same shape for artifacts a driver adds.
pub(super) fn check_artifacts(root: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(root)
        .map_err(|_| StoreError::new(code::FENCED, "the store root is gone"))?;
    let uid = fleetd_infra::peer::effective_uid();
    if !meta.is_dir()
        || meta.uid() != uid
        || meta.mode() & fleetd_infra::os_user::state_root_forbidden_mode_bits(root) != 0
    {
        return Err(StoreError::new(
            code::UNSAFE_PATH,
            "the store root is not a private directory owned by this user",
        ));
    }
    for name in [
        "state.sqlite3",
        "writer.lock",
        "state.sqlite3-wal",
        "state.sqlite3-shm",
        "state.sqlite3-journal",
    ] {
        let path = root.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(m) => {
                if !m.is_file()
                    || m.uid() != uid
                    || m.nlink() != 1
                    || m.mode() & 0o077 != 0
                {
                    return Err(StoreError::new(
                        code::UNSAFE_PATH,
                        "a store file is not a private single-link regular file",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if name == "state.sqlite3" || name == "writer.lock" {
                    return Err(StoreError::bare(code::FENCED));
                }
            }
            Err(_) => return Err(StoreError::bare(code::STORAGE_IO)),
        }
    }
    Ok(())
}

fn preflight(root: &Path) -> Result<Preflight, StoreError> {
    if !root.is_absolute() || root.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(StoreError::new(
            code::UNSAFE_PATH,
            "the store root must be absolute and hold no '..'",
        ));
    }
    check_root_mode(root)?;
    fleetd_infra::fs::create_private_dirs(root).map_err(|_| StoreError::bare(code::STORAGE_IO))?;
    check_root_mode(root)?;

    let lock_path = root.join("writer.lock");
    let existed = std::fs::symlink_metadata(&lock_path)
        .map(|_| true)
        .unwrap_or(false);
    if existed {
        private_file(&lock_path)?;
    }
    let lock = match LockGuard::try_exclusive(&lock_path) {
        Ok(guard) => guard,
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
            return Err(StoreError::new(
                code::WRITER_LOCKED,
                "another opening holds this store's writer lock",
            ))
        }
        Err(_) => return Err(StoreError::bare(code::STORAGE_IO)),
    };
    private_file(&lock_path)?;

    let db_path = root.join("state.sqlite3");
    let created = std::fs::symlink_metadata(&db_path).is_err();
    if created {
        if existed {
            return Err(StoreError::new(
                code::SCHEMA_UNSAFE,
                "the database is missing from a root an earlier opening used",
            ));
        }
        for sidecar in ["state.sqlite3-wal", "state.sqlite3-shm", "state.sqlite3-journal"] {
            if std::fs::symlink_metadata(root.join(sidecar)).is_ok() {
                return Err(StoreError::new(
                    code::SCHEMA_UNSAFE,
                    "a store sidecar exists with no database",
                ));
            }
        }
        create_private(&db_path)?;
    } else {
        private_file(&db_path)?;
        for sidecar in ["state.sqlite3-wal", "state.sqlite3-shm", "state.sqlite3-journal"] {
            let path = root.join(sidecar);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => private_file(&path)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(StoreError::bare(code::STORAGE_IO)),
            }
        }
    }
    Ok(Preflight {
        root: root.to_path_buf(),
        lock,
        created,
    })
}

/// `_open_root`'s checks without the fd walk: absolute, self-owned 0700, no symlink at the last component.
fn check_root_mode(root: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Err(StoreError::new(code::UNSAFE_PATH, "the store root is a symlink"));
    }
    let uid = fleetd_infra::peer::effective_uid();
    if !meta.is_dir()
        || meta.uid() != uid
        || meta.mode() & fleetd_infra::os_user::state_root_forbidden_mode_bits(root) != 0
    {
        return Err(StoreError::new(
            code::UNSAFE_PATH,
            "the store root is not a private directory owned by this user",
        ));
    }
    Ok(())
}

fn private_file(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|_| StoreError::bare(code::STORAGE_IO))?;
    let uid = fleetd_infra::peer::effective_uid();
    if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(StoreError::new(
            code::UNSAFE_PATH,
            "a store file is not a private single-link regular file",
        ));
    }
    Ok(())
}

fn create_private(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    fleetd_infra::fs::open_no_follow(path, &mut options, true)
        .map(|_| ())
        .map_err(|_| StoreError::bare(code::STORAGE_IO))
}

pub fn space_left(root: &Path, limits: &Limits) -> Result<(), StoreError> {
    let mut used: u64 = 0;
    for name in ["state.sqlite3", "state.sqlite3-wal", "state.sqlite3-shm"] {
        match std::fs::symlink_metadata(root.join(name)) {
            Ok(meta) => used = used.saturating_add(meta.len()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if name == "state.sqlite3" {
                    return Err(StoreError::bare(code::FENCED));
                }
            }
            Err(_) => return Err(StoreError::bare(code::STORAGE_IO)),
        }
    }
    let available = statvfs(root).map_err(|_| StoreError::bare(code::STORAGE_IO))?.avail;
    if used.saturating_add(limits.admission_reserve_bytes)
        >= limits.max_storage_bytes
        || available < limits.admission_reserve_bytes
    {
        return Err(StoreError::bare(code::BACKPRESSURE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_splits_into_thirty_one_statements() {
        let statements = schema_statements().unwrap();
        assert_eq!(statements.len(), 31);
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.starts_with("CREATE TABLE"))
                .count(),
            18
        );
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.starts_with("CREATE TRIGGER"))
                .count(),
            10
        );
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.starts_with("CREATE INDEX") || s.starts_with("CREATE UNIQUE INDEX"))
                .count(),
            3
        );
    }


    #[test]
    fn the_schema_builds_no_unexpected_object_names() {
        let statements = schema_statements().unwrap();
        let names: Vec<&str> = statements
            .iter()
            .filter_map(|s| {
                let words: Vec<&str> = s.split_whitespace().collect();
                // `CREATE TABLE x`, `CREATE INDEX x`, `CREATE UNIQUE INDEX x`, `CREATE TRIGGER x`.
                match words.as_slice() {
                    ["CREATE", "UNIQUE", "INDEX", name, ..] => Some(*name),
                    ["CREATE", _, name, ..] => Some(*name),
                    _ => None,
                }
            })
            .collect();
        for expected in [
            "authority", "grants_lookup", "identity_labels", "audit_project_page", "cursors",
        ] {
            assert!(names.contains(&expected), "schema is missing {expected}");
        }
    }

    #[test]
    fn an_unsafe_root_is_refused_before_any_engine_call() {
        let err = match open(
            Path::new("relative/root"),
            super::super::sqlite::Sqlite::new(Limits::default()),
            &Limits::default(),
        ) {
            Ok(_) => panic!("a relative root must be refused"),
            Err(err) => err,
        };
        assert_eq!(err.code, code::UNSAFE_PATH);
    }

    fn temp_store_root(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("fleetd-open-prewarm-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&root).unwrap();
        root
    }

    fn seed_multi_mb_store(root: &Path, limits: &Limits, op_count: i64) -> Opened<super::super::sqlite::Sqlite> {
        let mut opened = open(root, super::super::sqlite::Sqlite::new(*limits), limits).unwrap();
        // Random, each its own: a disk that compresses (btrfs, zfs) stored one repeated byte in a fifth of the file's size, and
        // the drive reads the tests count were that much smaller.
        let blob = || fleetd_infra::crypto::random_bytes::<8192>().unwrap().to_vec();
        opened
            .driver
            .execute_in_tx(&mut |tx| {
                tx.execute("INSERT INTO teams VALUES ('team-1')", &[])?;
                tx.execute("INSERT INTO projects VALUES ('proj-1', 'team-1')", &[])?;
                tx.execute("INSERT INTO principals VALUES ('prin-1')", &[])?;
                for seq in 1..=op_count {
                    let op_id = format!("op-{seq:06}");
                    let key = format!("k-{seq:06}");
                    let evt = format!("evt-{seq:06}");
                    let hash = format!("h-{seq:06}");
                    let prev = format!("h-{:06}", seq - 1);
                    tx.execute(
                        "INSERT INTO operations VALUES ('proj-1', ?, 'prin-1', NULL, 'ns', ?, 'chat.post', 'v1', 'ph', 1, ?)",
                        &[Sql::Text(op_id.clone()), Sql::Text(key), Sql::Int(seq)],
                    )?;
                    tx.execute(
                        "INSERT INTO receipts VALUES ('proj-1', ?, ?)",
                        &[Sql::Text(op_id.clone()), Sql::Blob(blob())],
                    )?;
                    tx.execute(
                        "INSERT INTO audit_outbox VALUES (?, ?, 'proj-1', ?, ?, ?, ?)",
                        &[Sql::Int(seq), Sql::Text(evt), Sql::Text(op_id), Sql::Blob(blob()), Sql::Text(prev), Sql::Text(hash)],
                    )?;
                }
                tx.execute("UPDATE authority SET commit_seq=? WHERE singleton=1", &[Sql::Int(op_count)])?;
                Ok(())
            })
            .unwrap();
        let _ = opened.driver.query_one("PRAGMA wal_checkpoint(TRUNCATE)", &[]).unwrap();
        let db_len = std::fs::metadata(root.join("state.sqlite3")).unwrap().len();
        assert!(db_len >= 8 * 1024 * 1024, "seeded state.sqlite3 must be >= 8 MiB, got {db_len} B");
        opened
    }

    fn append_uncheckpointed_wal(opened: &mut Opened<super::super::sqlite::Sqlite>, start_seq: i64, count: i64) {
        let blob = vec![b'w'; 8192];
        opened
            .driver
            .execute_in_tx(&mut |tx| {
                for seq in start_seq..(start_seq + count) {
                    let op_id = format!("wal-op-{seq:06}");
                    let key = format!("wal-k-{seq:06}");
                    let evt = format!("wal-evt-{seq:06}");
                    let hash = format!("wal-h-{seq:06}");
                    let prev = format!("wal-h-{:06}", seq - 1);
                    tx.execute(
                        "INSERT INTO operations VALUES ('proj-1', ?, 'prin-1', NULL, 'ns', ?, 'chat.post', 'v1', 'ph', 1, ?)",
                        &[Sql::Text(op_id.clone()), Sql::Text(key), Sql::Int(seq)],
                    )?;
                    tx.execute(
                        "INSERT INTO receipts VALUES ('proj-1', ?, ?)",
                        &[Sql::Text(op_id.clone()), Sql::Blob(blob.clone())],
                    )?;
                    tx.execute(
                        "INSERT INTO audit_outbox VALUES (?, ?, 'proj-1', ?, ?, ?, ?)",
                        &[Sql::Int(seq), Sql::Text(evt), Sql::Text(op_id), Sql::Blob(blob.clone()), Sql::Text(prev), Sql::Text(hash)],
                    )?;
                }
                tx.execute("UPDATE authority SET commit_seq=? WHERE singleton=1", &[Sql::Int(start_seq + count - 1)])?;
                Ok(())
            })
            .unwrap();
    }

    /// This thread's own reads from the drive: /proc/self/io sums the process, and the suite's other tests read beside this one.
    fn thread_drive_read_bytes() -> Option<u64> {
        let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("read_bytes:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    fn mount_fstype_for(path: &Path) -> Option<String> {
        let canonical = std::fs::canonicalize(path).ok()?;
        let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let mut best: Option<(usize, String)> = None;
        for line in text.lines() {
            let Some((left, right)) = line.split_once(" - ") else { continue };
            let Some(mount_point) = left.split_whitespace().nth(4) else { continue };
            let Some(fstype) = right.split_whitespace().next() else { continue };
            let mp = Path::new(mount_point);
            if canonical.starts_with(mp) && best.as_ref().is_none_or(|(len, _)| mount_point.len() > *len) {
                best = Some((mount_point.len(), fstype.to_string()));
            }
        }
        best.map(|(_, fs)| fs)
    }

    fn real_disk_dir() -> Option<(std::path::PathBuf, String)> {
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(dir) = std::env::var_os("FLEETD_TEST_REAL_DISK_DIR").filter(|v| !v.is_empty()) {
            candidates.push(std::path::PathBuf::from(dir));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            candidates.push(std::path::PathBuf::from(home));
        }
        candidates.push(std::path::PathBuf::from("/var/tmp"));
        candidates.push(std::env::temp_dir());
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd);
        }
        for cand in candidates {
            let Some(fstype) = mount_fstype_for(&cand) else { continue };
            if matches!(fstype.as_str(), "tmpfs" | "ramfs") {
                continue;
            }
            let probe = cand.join(format!(".fleetd-disk-probe-{}", std::process::id()));
            if std::fs::create_dir(&probe).is_ok() {
                let _ = std::fs::remove_dir(&probe);
                return Some((cand, fstype));
            }
        }
        None
    }

    #[test]
    fn prewarm_reads_full_db_keeps_stamp_across_old_close_and_survives_writer_locked_retry() {
        let root = temp_store_root("warm");
        let limits = Limits::default();
        let mut old = seed_multi_mb_store(&root, &limits, 600);
        // Leave a full, uncheckpointed WAL on disk when the old writer closes so this test actually proves
        // the idle read-only sentinel stops SQLite's close-time WAL checkpoint (fails without the sentinel).
        append_uncheckpointed_wal(&mut old, 601, 20);
        let db = root.join("state.sqlite3");
        let wal = root.join("state.sqlite3-wal");
        let db_len = std::fs::metadata(&db).unwrap().len();
        let wal_len_before = std::fs::metadata(&wal).unwrap().len();
        assert!(wal_len_before >= 100 * 1024, "expected full uncheckpointed WAL, got {wal_len_before} B");
        let stamp_before = db_stamp(&db).expect("db stamp");

        // Pre-warm via read-only validate_schema while old writer still holds `writer.lock`.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let mut warm = prewarm(&root, &limits).expect("prewarm must succeed");
        let read_bytes = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(warm.is_some());
        assert!(read_bytes >= db_len, "prewarm must read the full {db_len} B store into RAM, read {read_bytes} B");
        assert_eq!(warmed_dbs().lock().unwrap().get(&db).copied(), Some(stamp_before));

        // WRITER_LOCKED retry must keep the pre-warm sentinel open.
        let err = match open_with_prewarm(&root, super::super::sqlite::Sqlite::new(limits), &limits, &mut warm) {
            Ok(_) => panic!("must refuse WRITER_LOCKED while old writer holds lock"),
            Err(e) => e,
        };
        assert_eq!(err.code, code::WRITER_LOCKED);
        assert!(warm.is_some(), "WRITER_LOCKED must keep Prewarm sentinel open");

        // Old writer closes with a full WAL while sentinel is open -> no close checkpoint (DB stamp + WAL unchanged).
        old.close();
        drop(old);
        assert_eq!(db_stamp(&db), Some(stamp_before), "closing old writer with sentinel open must not rewrite state.sqlite3");
        assert_eq!(
            std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0),
            wal_len_before,
            "closing old writer with sentinel open must leave WAL uncheckpointed"
        );
        let reopened = open_with_prewarm(&root, super::super::sqlite::Sqlite::new(limits), &limits, &mut warm)
            .expect("post-lock full validate_schema open must succeed");
        assert!(warm.is_none());
        assert_eq!(reopened.opening.writer_epoch, 2);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);

        // Paired negative control: the exact same close with a full WAL and NO read-only sentinel checkpoints
        // the WAL into state.sqlite3, mutating its size/stamp and truncating or removing the WAL.
        let ctrl_root = temp_store_root("warm-nosentinel");
        let mut ctrl_old = seed_multi_mb_store(&ctrl_root, &limits, 600);
        append_uncheckpointed_wal(&mut ctrl_old, 601, 20);
        let ctrl_db = ctrl_root.join("state.sqlite3");
        let ctrl_wal = ctrl_root.join("state.sqlite3-wal");
        let ctrl_wal_before = std::fs::metadata(&ctrl_wal).unwrap().len();
        assert!(ctrl_wal_before >= 100 * 1024);
        let ctrl_stamp_before = db_stamp(&ctrl_db).expect("ctrl db stamp");
        ctrl_old.close();
        drop(ctrl_old);
        let ctrl_wal_after = std::fs::metadata(&ctrl_wal).map(|m| m.len()).unwrap_or(0);
        assert!(
            db_stamp(&ctrl_db) != Some(ctrl_stamp_before) || ctrl_wal_after < ctrl_wal_before,
            "without the read-only sentinel, closing a writer with a full WAL must checkpoint (wal {ctrl_wal_before} -> {ctrl_wal_after})"
        );
        let _ = std::fs::remove_dir_all(&ctrl_root);
    }

    #[test]
    fn prewarm_eliminates_real_disk_read_bytes_on_post_gate_open() {
        let Some((base, fstype)) = real_disk_dir() else {
            if std::env::var_os("FLEETD_TEST_REQUIRE_REAL_DISK").is_some() {
                panic!("FLEETD_TEST_REQUIRE_REAL_DISK set, but no writable non-tmpfs directory was found");
            }
            // skip-vacuity-allow: tmpfs-only sandboxes have no block device for POSIX_FADV_DONTNEED; real-disk runs enforce via FLEETD_TEST_REQUIRE_REAL_DISK=1
            fleetd_infra::not_run_here!("needs a writable directory on a real disk");
            return;
        };
        let Some(_) = thread_drive_read_bytes() else {
            panic!("/proc/thread-self/io read_bytes is unavailable");
        };
        use std::os::unix::fs::DirBuilderExt;
        let root = base.join(format!("fleetd-real-disk-prewarm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&root).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let _cleanup = Cleanup(root.clone());

        let limits = Limits::default();
        let mut seeded = seed_multi_mb_store(&root, &limits, 600);
        seeded.close();
        drop(seeded);
        let db = root.join("state.sqlite3");
        let db_len = std::fs::metadata(&db).unwrap().len();
        let evict = |p: &Path| {
            let f = std::fs::OpenOptions::new().read(true).write(true).open(p).unwrap();
            f.sync_all().unwrap();
            fleetd_infra::fs::fadvise_dontneed(&f);
        };

        // Control WITHOUT pre-warm: evict clean pages from page cache, then run post-gate open -> reads full store from disk.
        evict(&db);
        let rb0 = thread_drive_read_bytes().unwrap();
        let mut cold_opened = open(&root, super::super::sqlite::Sqlite::new(limits), &limits).unwrap();
        let rb_without = thread_drive_read_bytes().unwrap().saturating_sub(rb0);
        cold_opened.close();
        drop(cold_opened);

        // With pre-warm: old writer holds lock; evict clean pages, prewarm reads from disk before handover,
        // old writer closes, then post-gate full validate_schema reads ~0 bytes from the drive.
        // Three times at most: a box short of memory takes warm pages back, a prewarm that warms nothing reads every time.
        let mut rb_with = u64::MAX;
        for _ in 0..3 {
            let mut old = open(&root, super::super::sqlite::Sqlite::new(limits), &limits).unwrap();
            evict(&db);
            let mut warm = prewarm(&root, &limits).expect("prewarm must succeed");
            assert!(warm.is_some());
            old.close();
            drop(old);
            let rb1 = thread_drive_read_bytes().unwrap();
            let mut hot_opened = open_with_prewarm(&root, super::super::sqlite::Sqlite::new(limits), &limits, &mut warm).unwrap();
            rb_with = rb_with.min(thread_drive_read_bytes().unwrap().saturating_sub(rb1));
            hot_opened.close();
            drop(hot_opened);
            if rb_with <= 512 * 1024 { break; }
        }

        eprintln!(
            "[METRIC prewarm_real_disk_read_bytes] fstype={fstype} dir={} db_bytes={db_len} without_prewarm_read_bytes={rb_without} with_prewarm_read_bytes={rb_with}",
            root.display()
        );
        assert!(
            rb_without >= db_len / 2,
            "without prewarm on real {fstype} disk, post-gate open must read from drive: got {rb_without} B vs {db_len} B db"
        );
        assert!(
            rb_with <= 512 * 1024,
            "with prewarm on real {fstype} disk, post-gate open must read near 0 B from drive: got {rb_with} B vs {db_len} B db"
        );
    }

    #[test]
    fn open_with_prewarm_still_runs_full_validate_schema_and_refuses_tamper() {
        use std::io::{Seek, SeekFrom, Write};
        let root = temp_store_root("tamper");
        let limits = Limits::default();
        let mut old = seed_multi_mb_store(&root, &limits, 600);

        let mut warm = prewarm(&root, &limits).expect("prewarm must succeed");
        assert!(warm.is_some());
        old.close();
        drop(old);

        // Corrupt a B-tree page after pre-warm; post-gate full validate_schema must still refuse SCHEMA_UNSAFE.
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(root.join("state.sqlite3")).unwrap();
        f.seek(SeekFrom::Start(4096 * 10)).unwrap();
        f.write_all(&[0xFFu8; 4096]).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let err = match open_with_prewarm(&root, super::super::sqlite::Sqlite::new(limits), &limits, &mut warm) {
            Ok(_) => panic!("tampered DB must still be refused by full validate_schema"),
            Err(e) => e,
        };
        assert_eq!(err.code, code::SCHEMA_UNSAFE);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: when `seats.isolated_seats` is active, `<global>/fleetd-front` must be allowed at 0710 (group-traverse only) so enrolled isolated OS users can traverse to `run/fleetd.sock`, while non-isolated roots, `identity/` subdirs, wider modes (0750/0730/0711), and non-0600 store files must remain refused with UNSAFE_PATH.
    #[test]
    fn isolation_0710_root_allowed_only_for_enrolled_state_root_never_non_isolated_or_subdirs() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let base = std::env::temp_dir().join(format!("fleetd-open-iso-0710-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("_global");
        let state_root = global.join("fleetd-front");
        let identity_sub = state_root.join("identity");
        for d in [&global, &state_root, &identity_sub] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        let limits = Limits::default();

        // 1. Without seats.isolated_seats enrolled: 0710 on fleetd-front MUST be refused with UNSAFE_PATH.
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o710)).unwrap();
        let err = match open(&state_root, super::super::sqlite::Sqlite::new(limits), &limits) {
            Ok(_) => panic!("0710 state_root without isolated_seats must be refused"),
            Err(e) => e,
        };
        assert_eq!(err.code, code::UNSAFE_PATH);

        // 2. Enroll isolated seat (delta form written by `fleet settings set --add`): 0710 on `<global>/fleetd-front`
        // opens cleanly, check_artifacts succeeds, and read-only prewarm / open_ro succeeds.
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({
                fleetd_infra::os_user::ISOLATED_SEATS_KEY: {"add": ["app-qwen"], "drop": []},
                fleetd_infra::os_user::OS_USER_MAP_KEY: {"add": ["app-qwen=app_qwen"], "drop": []},
            })
            .to_string(),
        )
        .unwrap();
        let mut opened = open(&state_root, super::super::sqlite::Sqlite::new(limits), &limits)
            .expect("0710 fleetd-front must open when seats.isolated_seats is active");
        check_artifacts(&state_root).expect("check_artifacts must accept 0710 isolated fleetd-front");
        let warm = prewarm(&state_root, &limits).expect("prewarm/open_ro must accept 0710 isolated fleetd-front");
        assert!(warm.is_some());
        drop(warm);
        opened.close();
        drop(opened);

        // 3. Even when isolated, wider modes (0750, 0730, 0711) on state_root MUST be refused with UNSAFE_PATH.
        for bad in [0o750, 0o730, 0o711] {
            std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(bad)).unwrap();
            let err = match open(&state_root, super::super::sqlite::Sqlite::new(limits), &limits) {
                Ok(_) => panic!("mode {bad:04o} on state_root must be refused"),
                Err(e) => e,
            };
            assert_eq!(err.code, code::UNSAFE_PATH, "mode {bad:04o} must be UNSAFE_PATH");
        }
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o710)).unwrap();

        // 4. Store files inside state_root MUST stay strictly 0600 (0640/0610 refused even when isolated).
        std::fs::set_permissions(state_root.join("state.sqlite3"), std::fs::Permissions::from_mode(0o610)).unwrap();
        assert_eq!(check_artifacts(&state_root).unwrap_err().code, code::UNSAFE_PATH);
        std::fs::set_permissions(state_root.join("state.sqlite3"), std::fs::Permissions::from_mode(0o600)).unwrap();

        // 5. Subdirectories like `identity/` MUST ALWAYS refuse 0710 even when global has isolated seats.
        std::fs::set_permissions(&identity_sub, std::fs::Permissions::from_mode(0o710)).unwrap();
        let sub_err = match open(&identity_sub, super::super::sqlite::Sqlite::new(limits), &limits) {
            Ok(_) => panic!("0710 on identity/ subdir must always be refused"),
            Err(e) => e,
        };
        assert_eq!(sub_err.code, code::UNSAFE_PATH);

        // 6. Explicit FLEETD_STATE_ROOT layout (settings.json directly inside root) also allows 0710 when enrolled.
        let explicit_root = base.join("explicit-root");
        std::fs::DirBuilder::new().recursive(true).mode(0o710).create(&explicit_root).unwrap();
        std::fs::write(
            explicit_root.join("settings.json"),
            serde_json::json!({fleetd_infra::os_user::ISOLATED_SEATS_KEY: ["app-qwen"]}).to_string(),
        )
        .unwrap();
        let mut explicit_opened = open(&explicit_root, super::super::sqlite::Sqlite::new(limits), &limits)
            .expect("explicit 0710 state_root holding settings.json with isolated_seats must open");
        explicit_opened.close();

        let _ = std::fs::remove_dir_all(&base);
    }
}
