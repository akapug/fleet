//! The five teeth, RUN on the real engine: a vendored rusqlite database on a private temp root.
//!
//! These are the brief's teeth that a scripted fake cannot decide, because they need a real commit
//! and a real re-read:
//!
//! 1. round trip — `identity.add` commits, then `identities()` reads the principal, key and grant back;
//! 2. fail closed — an unwritable database refuses before any row, and a body that fails leaves none;
//! 3. duplicate — the same public key twice is `KEY_TAKEN` and writes no second principal;
//! 4. migration — a v2 store upgrades in place to v3, an unknown `user_version` is `SCHEMA_UNSAFE`;
//! 5. negative control — a fresh empty root opens clean at the expected version.

#[cfg(test)]
mod inner {
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use serde_json::{json, Map, Value};

use super::super::add::{self, Added};
use super::super::code;
use super::super::driver::{Driver, Sql};
use super::super::model::{self, Limits};
use super::super::open::{self, Opened};
use super::super::sqlite::Sqlite;
use super::super::write::{self, Context};
use super::super::StoreError;

/// A private temp root (0700) that removes itself.
struct TempRoot(std::path::PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ident2-engine-{tag}-{}", model::new_id()));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        TempRoot(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The Ed25519 base point's encoding: an on-curve, non-small-order key that is a fixture, not a
/// credential. The store validates it as a real public key before enrolling, so a fixture that was not
/// on-curve would be refused here rather than enrolled.
fn fixture_key() -> String {
    "5866666666666666666666666666666666666666666666666666666666666666".to_owned()
}

fn add_request(name: &str, public_key: &str) -> Map<String, Value> {
    let mut request = Map::new();
    request.insert("kind".to_owned(), json!("seat"));
    request.insert("name".to_owned(), json!(name));
    request.insert("public_key".to_owned(), json!(public_key));
    request.insert("capabilities".to_owned(), json!(["events.append"]));
    request
}

fn caller() -> Context {
    Context {
        principal_id: "p-caller".to_owned(),
        project_id: "proj".to_owned(),
        repo_id: None,
        session_id: "s-caller".to_owned(),
        // A caller gives only what it holds; it must hold both the verb's capability and the grant it
        // is enrolling with.
        capabilities: vec!["identity.add".to_owned(), "events.append".to_owned()],
        seat_id: None,
        incarnation_id: None,
        team_id: None,
        name: None,
        public_key_hex: None,
    }
}

/// The caller's team, project, principal, ACTIVE session and `identity.add` grant, committed before an
/// `identity.add` runs. Fixture ids only; no credential is written.
fn seed_caller<D: Driver>(store: &mut Opened<D>) -> Result<(), StoreError> {
    store.driver.execute_in_tx(&mut |tx| {
        tx.execute("INSERT INTO teams VALUES (?)", &[Sql::Text("team".to_owned())])?;
        tx.execute(
            "INSERT INTO projects VALUES (?,?)",
            &[Sql::Text("proj".to_owned()), Sql::Text("team".to_owned())],
        )?;
        tx.execute(
            "INSERT INTO principals VALUES (?)",
            &[Sql::Text("p-caller".to_owned())],
        )?;
        tx.execute(
            "INSERT INTO sessions VALUES (?,?,?,?,'ACTIVE')",
            &[
                Sql::Text("proj".to_owned()),
                Sql::Text("s-caller".to_owned()),
                Sql::Text("p-caller".to_owned()),
                Sql::Null,
            ],
        )?;
        for (i, cap) in ["identity.add", "events.append"].iter().enumerate() {
            tx.execute(
                "INSERT INTO grants VALUES (?,?,?,?,?,0)",
                &[
                    Sql::Text(format!("g-caller-{i}")),
                    Sql::Text("p-caller".to_owned()),
                    Sql::Text("proj".to_owned()),
                    Sql::Null,
                    Sql::Text((*cap).to_owned()),
                ],
            )?;
        }
        Ok(())
    })
}

fn open_engine(root: &TempRoot) -> Opened<Sqlite> {
    open::open(root.path(), Sqlite::new(Limits::default()), &Limits::default())
        .expect("a fresh private root opens on the real engine")
}

#[test]
fn a_committed_add_reads_back_its_principal_key_and_grant() {
    // Tooth 1: a real commit, then the store's own read sees the row.
    let key = fixture_key();
    let root = TempRoot::new("roundtrip");
    let mut store = open_engine(&root);
    assert!(store.opening.created, "a fresh root is created by this opening");
    seed_caller(&mut store).expect("the caller's authority seeds");
    let added = add::add(
        &mut store,
        &caller(),
        &add_request("seat-rt", &key),
        None,
        &Limits::default(),
    )
    .expect("a fresh key enrols on the real engine");
    let Added::Committed(receipt) = added else {
        panic!("a fresh add commits, never the no-op answer");
    };
    assert_eq!(receipt.verb, "identity.add");
    let rows = store.identities().expect("the identity read runs");
    assert_eq!(rows.len(), 1, "one key is enrolled");
    let row = &rows[0];
    assert_eq!(row.first().and_then(Sql::as_text), Some(key.as_str()));
    assert_eq!(row.get(1).and_then(Sql::as_text), Some("seat-rt"));
    assert_eq!(row.get(4).and_then(Sql::as_text), receipt.result.get("principal_id").and_then(Value::as_str));
    // The grant really committed: a read outside the write transaction sees it.
    let grants = store
        .driver
        .query_all(
            "SELECT capability FROM grants WHERE principal_id=? ORDER BY capability",
            &[Sql::Text(
                receipt.result.get("principal_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
            )],
        )
        .expect("the grant read runs");
    assert_eq!(
        grants.iter().filter_map(|r| r.first().and_then(Sql::as_text)).collect::<Vec<_>>(),
        vec!["events.append"]
    );
}

#[test]
fn an_unwritable_database_refuses_before_any_row() {
    // Tooth 2, the database half: a state.sqlite3 the process cannot write read-write is refused, and
    // the store never opens.
    let root = TempRoot::new("readonly");
    let db = root.path().join("state.sqlite3");
    std::fs::write(&db, b"").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o400)).unwrap();
    let err = match open::open(root.path(), Sqlite::new(Limits::default()), &Limits::default()) {
        Ok(_) => panic!("a read-only database file must refuse"),
        Err(err) => err,
    };
    assert_ne!(err.code, code::RUNTIME_UNSUPPORTED);
    assert!(
        matches!(
            err.code,
            code::STORAGE_IO
                | code::DURABILITY_UNAVAILABLE
                | code::BACKPRESSURE
                | code::SCHEMA_UNSAFE
        ),
        "a database that cannot be opened read-write refuses, got {}",
        err.text()
    );
    // `open` never wrote a row into the file it refused: an empty file has no schema, so whatever the
    // engine's own read did, no table (and therefore no partial row) was created.
    assert!(
        std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0) == 0,
        "the refused opening left the database empty"
    );
}

#[test]
fn a_failing_mutation_leaves_no_partial_row_on_the_engine() {
    // Tooth 2, the transaction half: a principal written and then a body error is rolled back by the
    // real engine, so a re-read finds none.
    let root = TempRoot::new("rollback-real");
    let mut store = open_engine(&root);
    seed_caller(&mut store).expect("the caller's authority seeds");
    let mut payload = Map::new();
    payload.insert("name".to_owned(), json!("half"));
    let mut mutate = |tx: &mut dyn super::super::driver::Tx| -> Result<Value, StoreError> {
        tx.execute("INSERT INTO principals VALUES (?)", &[Sql::Text("p-half".to_owned())])?;
        Err(StoreError::new(code::MUTATION_DENIED, "the body refused after its write"))
    };
    let err = write::apply_operation(
        &mut store,
        &caller(),
        "fleetd.identity/1",
        "add:half",
        "identity.add",
        &payload,
        &Limits::default(),
        None,
        &mut mutate,
    )
    .expect_err("a refused body must not commit");
    assert_eq!(err.code, code::MUTATION_DENIED);
    let count = store
        .driver
        .query_one("SELECT count(*) FROM principals WHERE principal_id='p-half'", &[])
        .expect("the re-read runs")
        .and_then(|row| row.first().and_then(Sql::as_int));
    assert_eq!(count, Some(0), "the engine rolled the partial row back");
}

#[test]
fn a_duplicate_public_key_is_key_taken_and_writes_no_second_principal() {
    // Tooth 3 (`storage.py:739` on the real engine): the same key twice is KEY_TAKEN.
    let key = fixture_key();
    let root = TempRoot::new("duplicate-real");
    let mut store = open_engine(&root);
    seed_caller(&mut store).expect("the caller's authority seeds");
    add::add(&mut store, &caller(), &add_request("seat-dup-a", &key), None, &Limits::default())
        .expect("the first add commits");
    let before = principal_count(&mut store);
    let err = add::add(
        &mut store,
        &caller(),
        &add_request("seat-dup-b", &key),
        None,
        &Limits::default(),
    )
    .expect_err("the same key a second time must refuse");
    assert_eq!(err.code, code::KEY_TAKEN);
    assert_eq!(principal_count(&mut store), before, "a refused add wrote no principal");
}

fn principal_count<D: Driver>(store: &mut Opened<D>) -> i64 {
    store
        .driver
        .query_one("SELECT count(*) FROM principals", &[])
        .expect("the count runs")
        .and_then(|row| row.first().and_then(Sql::as_int))
        .unwrap_or(-1)
}

#[test]
fn a_v2_store_opens_without_recreating_and_reports_its_migration() {
    // Tooth 4, the migrate half: a v2 database at the exact v2 manifest upgrades in place, keeps its
    // authority, and reports `migrated_roles`; the identity_roles tables appear and user_version is 3.
    let root = TempRoot::new("migrate");
    seed_v2(root.path());
    let store = open_engine(&root);
    assert!(!store.opening.created, "an existing store is not re-created");
    assert!(store.opening.migrated_roles, "the opening reports the migration");
    let mut store = store;
    let version = store
        .driver
        .query_one("PRAGMA user_version", &[])
        .expect("the version reads")
        .and_then(|row| row.first().and_then(Sql::as_int));
    assert_eq!(version, Some(model::SCHEMA_VERSION), "the store is stamped v3");
    let role_table = store
        .driver
        .query_one(
            "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='identity_roles'",
            &[],
        )
        .expect("the schema reads")
        .and_then(|row| row.first().and_then(Sql::as_int));
    assert_eq!(role_table, Some(1), "identity_roles exists after the migration");
    // The domain the v2 store was stamped with survives: a migration never mints a new identity.
    assert_eq!(store.opening.domain_id, "dom-v2");
}

/// Build a v2 database at the exact v2 manifest: v3's statements minus `identity_roles` and its two
/// triggers, `user_version=2`, and an authority row at schema_version 2. Written through the real
/// engine's own driver, then closed, so `open` sees an on-disk v2 store.
fn seed_v2(root: &std::path::Path) {
    let db = root.join("state.sqlite3");
    std::fs::write(&db, b"").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(root.join("writer.lock"), b"").unwrap();
    std::fs::set_permissions(root.join("writer.lock"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut driver = Sqlite::new(Limits::default());
    driver.open(root).expect("the seed driver opens");
    let statements = open::schema_statements().expect("the schema splits");
    let v2: Vec<&str> = statements
        .iter()
        .filter(|s| {
            !(s.contains("CREATE TABLE identity_roles ")
                || s.contains("CREATE TRIGGER identity_roles_no_"))
        })
        .map(String::as_str)
        .collect();
    driver
        .execute_in_tx(&mut |tx| {
            for statement in &v2 {
                tx.execute(statement, &[])?;
            }
            tx.execute(
                "INSERT INTO authority VALUES (1,'dom-v2',1,'inst-v2',2,1,1,0)",
                &[],
            )?;
            Ok(())
        })
        .expect("the v2 schema writes");
    // Establishing v2's `user_version` is a header read the next `open` checks BEFORE any migration,
    // and it is not transactional in SQLite, so it is stamped after the create transaction commits.
    driver.execute("PRAGMA user_version=2", &[]).expect("the version stamps");
    driver.close();
    // WAL sidecars from the seed are private single-link files, as `check_artifacts` will require.
    for name in ["state.sqlite3-wal", "state.sqlite3-shm"] {
        let path = root.join(name);
        if path.exists() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

#[test]
fn an_unknown_user_version_is_refused_on_the_engine() {
    // Tooth 4, the refusal half: a store stamped with a version this release cannot read is
    // SCHEMA_UNSAFE, refused before any journal or schema write.
    let root = TempRoot::new("version-real");
    let db = root.path().join("state.sqlite3");
    std::fs::write(&db, b"").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut driver = Sqlite::new(Limits::default());
    driver.open(root.path()).expect("the seed driver opens");
    driver.execute("PRAGMA user_version=7", &[]).expect("the version stamps");
    driver.close();
    // `open` takes the exclusive writer lock before it reads a version, so a lock an earlier engine
    // left behind is released here: the tooth is the version refusal, not the lock.
    let _ = std::fs::remove_file(root.path().join("writer.lock"));
    let err = match open::open(root.path(), Sqlite::new(Limits::default()), &Limits::default()) {
        Ok(_) => panic!("user_version 7 must be refused"),
        Err(err) => err,
    };
    assert_eq!(err.code, code::SCHEMA_UNSAFE);
}

#[test]
fn a_fresh_empty_root_opens_clean_at_the_expected_user_version() {
    // Tooth 5: the negative control. The refusals above are the exception, not the rule.
    let root = TempRoot::new("negative");
    let mut store = open_engine(&root);
    assert!(store.opening.created);
    assert!(!store.opening.migrated_roles);
    assert!(store.opening.writer_epoch >= 1);
    assert_eq!(
        store
            .driver
            .query_one("PRAGMA user_version", &[])
            .expect("the version reads")
            .and_then(|row| row.first().and_then(Sql::as_int)),
        Some(model::SCHEMA_VERSION)
    );
    assert_eq!(
        store
            .driver
            .query_one("PRAGMA journal_mode", &[])
            .expect("the journal reads")
            .and_then(|row| row.first().and_then(Sql::as_text).map(str::to_owned))
            .as_deref(),
        Some("wal")
    );
    // 18 tables, 10 triggers, 3 indexes: the schema this store ships landed whole.
    let objects = store
        .driver
        .query_one(
            "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            &[],
        )
        .expect("the object count reads")
        .and_then(|row| row.first().and_then(Sql::as_int));
    assert_eq!(objects, Some(31));
    let _ = BTreeMap::<&str, ()>::new();
}
}
