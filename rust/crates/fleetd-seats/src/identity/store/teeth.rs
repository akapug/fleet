//! The store's teeth: what a refusal must look like, and what one transaction must write.
//!
//! These run on [`super::fake::Recording`], a driver that answers a script and logs every statement,
//! so they hold the SQL sequence and the refusals without an engine. The teeth that need a real
//! SQLite engine (a re-read after a write, a v2 store migrating in place, a refusal on a real
//! database) run in [`super::engine`] on the vendored rusqlite driver. No tooth is ignored.

#[cfg(test)]
mod inner {
use std::os::unix::fs::PermissionsExt;

use serde_json::{json, Map, Value};

use super::super::add;
use super::super::code;
use super::super::driver::{Driver, Sql};
use super::super::model::{self, Limits};
use super::super::open::{self, Opened};
use super::super::write::Context;
use super::super::fake;

/// A private temp root (0700) that removes itself.
struct TempRoot(std::path::PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ident2-{tag}-{}", model::new_id()));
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

fn add_request(name: &str) -> Map<String, Value> {
    // A synthetic on-curve key: the Ed25519 base point's encoding, never a credential.
    let key = "5866666666666666666666666666666666666666666666666666666666666666";
    let mut request = Map::new();
    request.insert("kind".to_owned(), json!("seat"));
    request.insert("name".to_owned(), json!(name));
    request.insert("public_key".to_owned(), json!(key));
    request.insert("capabilities".to_owned(), json!(["events.append"]));
    request
}

fn caller() -> Context {
    Context {
        principal_id: "p0".to_owned(),
        project_id: "proj".to_owned(),
        repo_id: None,
        session_id: "s0".to_owned(),
        // The caller must hold what it enrols with, and the grant authorization reads the same list.
        capabilities: vec!["identity.add".to_owned(), "events.append".to_owned()],
        seat_id: None,
        incarnation_id: None,
        team_id: None,
        name: None,
        public_key_hex: None,
    }
}

/// A store opened on a fresh private root over a scripted fake driver, as `open` would leave it.
fn opened(tag: &str, mut script: fake::Script) -> (TempRoot, Opened<fake::Recording>) {
    let root = TempRoot::new(tag);
    script
        .answers("PRAGMA user_version", vec![vec![Sql::Int(3)]])
        .answers("max_page_count", vec![vec![Sql::Int(16_384)]])
        .answers("PRAGMA page_count", vec![vec![Sql::Int(0)]])
        .answers("PRAGMA page_size", vec![vec![Sql::Int(4096)]])
        .answers("PRAGMA foreign_keys", vec![vec![Sql::Int(1)]])
        .answers("PRAGMA synchronous", vec![vec![Sql::Int(2)]])
        .answers("journal_mode", vec![vec![Sql::Text("wal".to_owned())]])
        .answers("journal_mode", vec![vec![Sql::Text("wal".to_owned())]])
        .answers(
            "SELECT domain_id,writer_epoch,writer_instance",
            vec![vec![
                Sql::Text("dom".to_owned()),
                Sql::Int(1),
                Sql::Text("inst".to_owned()),
            ]],
        )
        .answers("freelist_count", vec![vec![Sql::Int(0)]]);
    let store = open::open(root.path(), fake::Recording::new(script), &Limits::default())
        .expect("a fresh root opens");
    (root, store)
}

#[test]
fn an_unlinked_driver_refuses_runtime_unsupported_and_says_what_to_link() {
    // Fail closed, tooth 2 (the engine half): a caller that binds no engine must never read as an open
    // store. The real engine is linked in this build; `Unlinked` is what a build without it binds.
    let root = TempRoot::new("unlinked");
    let err = match open::open(root.path(), super::super::driver::Unlinked, &Limits::default()) {
        Ok(_) => panic!("an unlinked driver must not open"),
        Err(err) => err,
    };
    assert_eq!(err.code, code::RUNTIME_UNSUPPORTED);
    assert!(
        err.text().contains("rusqlite"),
        "the refusal names what to link: {}",
        err.text()
    );
}

#[test]
fn an_enrolment_missing_a_capability_it_asks_for_is_refused_before_any_write() {
    // The delegation rule (`seatauth.py:714-718`): a caller only gives what it holds, refused by gen3's word
    // (tests/fleetd/test_seatauth_a.py test_a_seat_gives_no_one_an_identity_or_a_capability: `capability_not_held`).
    let mut request = add_request("seat-c");
    request.insert("capabilities".to_owned(), json!(["seats.manage"]));
    let err = add::validate_add(&request, &caller(), None).expect_err("unheld capability");
    assert_eq!(err.code, code::CAPABILITY_NOT_HELD);
}

#[test]
fn an_omitted_capability_list_with_no_policy_is_a_configuration_refusal() {
    // `default_now` (`seatauth.py:200-208`): no policy means no enrolment, never a silent default.
    let mut request = add_request("seat-d");
    request.remove("capabilities");
    let err = add::validate_add(&request, &caller(), None).expect_err("no policy");
    assert_eq!(err.code, code::INVALID_CONFIGURATION);
    assert_eq!(
        add::validate_add(&request, &caller(), Some(&["events.append".to_owned()]))
            .expect("a policy answers")
            .capabilities,
        vec!["events.append".to_owned()]
    );
}

#[test]
fn an_explicit_null_capability_list_is_refused_not_read_as_omitted() {
    // 12-14: `fleet unit enrol` sent its unread grants as a Go nil slice, `"capabilities": null`, and the omitted-list
    // policy enrolled the unit with every seats.default_grants word. Left out still takes the policy (the test above).
    let mut request = add_request("unit-n");
    request.insert("kind".to_owned(), json!("human"));
    request.insert("capabilities".to_owned(), Value::Null);
    let err = add::validate_add(&request, &caller(), Some(&["events.append".to_owned()])).expect_err("explicit null");
    assert_eq!(err.code, code::INVALID_CAPABILITIES);
    request.remove("capabilities");
    assert_eq!(
        add::validate_add(&request, &caller(), Some(&["events.append".to_owned()])).expect("left out").capabilities,
        vec!["events.append".to_owned()]
    );
}

#[test]
fn a_role_outside_the_catalog_or_on_a_person_is_refused() {
    let mut request = add_request("seat-e");
    request.insert("role".to_owned(), json!("admiral"));
    // gen3's word for both (`seatauth.py:698-699`: `invalid_role`).
    assert_eq!(
        add::validate_add(&request, &caller(), None).unwrap_err().code,
        code::INVALID_ROLE
    );
    let mut person = add_request("person-e");
    person.insert("kind".to_owned(), json!("human"));
    person.insert("role".to_owned(), json!("seat"));
    assert_eq!(
        add::validate_add(&person, &caller(), None).unwrap_err().code,
        code::INVALID_ROLE
    );
}

#[test]
fn an_unwritable_root_refuses_before_any_row() {
    // Fail-closed tooth 2, the filesystem half: a root this process cannot write never opens, so no
    // partial row can exist. Run as the owner (0700 root), so the unwritable state is a file where the
    // directory belongs.
    let root = TempRoot::new("unwritable");
    let blocked = root.path().join("blocked");
    std::fs::write(&blocked, b"not a directory").unwrap();
    let err = match open::open(&blocked, fake::Recording::default(), &Limits::default()) {
        Ok(_) => panic!("a file where the root belongs must refuse"),
        Err(err) => err,
    };
    assert_ne!(err.code, code::RUNTIME_UNSUPPORTED);
    assert!(matches!(err.code, code::UNSAFE_PATH | code::STORAGE_IO));
}

#[test]
fn a_writer_lock_held_elsewhere_is_writer_locked() {
    // Two openings of one root: the second is WRITER_LOCKED, never a second writer.
    let (root, first) = opened("lock", fake::Script::new());
    let err = match open::open(root.path(), fake::Recording::default(), &Limits::default()) {
        Ok(_) => panic!("a second writer must refuse"),
        Err(err) => err,
    };
    assert_eq!(err.code, code::WRITER_LOCKED);
    drop(first);
}

#[test]
fn a_busy_engine_is_storage_busy_never_a_wait() {
    // gen3 opens with `timeout=0` (`storage.py:266-267`): a contended engine REFUSES with
    // STORAGE_BUSY, it never waits. The writer flock is the first fence; this is the engine's own,
    // held by a second connection that is not this store.
    let root = TempRoot::new("busy");
    let mut store = open::open(root.path(), super::super::sqlite::Sqlite::new(model::Limits::default()), &model::Limits::default())
        .expect("a fresh private root opens on the real engine");
    let holder = rusqlite::Connection::open(root.path().join("state.sqlite3")).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE;").unwrap();
    // A write the held lock must refuse immediately without waiting on a busy timeout.
    let started = std::time::Instant::now();
    let err = store
        .driver
        .execute("UPDATE authority SET writer_epoch = writer_epoch + 1", &[])
        .expect_err("a held write lock must refuse");
    assert_eq!(err.code, code::STORAGE_BUSY, "{err:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "a busy engine must fail immediately without waiting (waited {:?})",
        started.elapsed()
    );
    holder.execute_batch("ROLLBACK;").unwrap();
}
}
