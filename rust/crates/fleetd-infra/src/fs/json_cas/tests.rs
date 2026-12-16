use super::*;
use crate::crypto::{hex_encode, random_bytes};
use crate::fs::{replace_with_sync, LockGuard};
use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Barrier;
use std::thread;

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let name = hex_encode(&random_bytes::<16>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleet-infra-cas-{name}"));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn record(&self, cap: usize) -> JsonObjectFile {
        JsonObjectFile::new(&self.0.join("record.json"), OsStr::new("record.lock"), cap).unwrap()
    }

    fn seeded(&self, initial: &[u8], cap: usize) -> JsonObjectFile {
        let record = self.record(cap);
        fs::write(&record.record, initial).unwrap();
        fs::write(&record.lock, b"").unwrap();
        record
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn options() -> CasOptions {
    CasOptions {
        deadline: Instant::now() + Duration::from_secs(10),
        poll: Duration::from_millis(1),
        replace: ReplaceOptions { mode: 0o600 },
    }
}

#[test]
fn one_of_two_contenders_against_one_snapshot_publishes() {
    let dir = Sandbox::new();
    let record = dir.seeded(
        br#"{"status":0,"future":{"n":0.1234567890123456789010, "x":[1]}}"#,
        512,
    );
    let original = record.snapshot().unwrap().version();
    let lock_inode = fs::metadata(&record.lock).unwrap().ino();
    let ready = Barrier::new(2);
    let run = |value: &[u8]| {
        ready.wait();
        record.replace_member(original, "status", value, options())
    };
    let results = thread::scope(|scope| {
        let first = scope.spawn(|| run(b"1"));
        let second = scope.spawn(|| run(b"2"));
        [first.join().unwrap(), second.join().unwrap()]
    });
    let now = record.snapshot().unwrap();
    let winner = match results {
        [Ok(winner), Err(CasError::Conflict { observed })]
        | [Err(CasError::Conflict { observed }), Ok(winner)] => {
            assert_eq!(observed, winner);
            winner
        }
        other => panic!("one writer must conflict, got {other:?}"),
    };
    assert_eq!(winner, now.version());
    assert_ne!(original, winner);
    let output = std::str::from_utf8(now.bytes()).unwrap();
    assert!(output.contains(r#""future":{"n":0.1234567890123456789010, "x":[1]}"#));
    assert_eq!(fs::metadata(&record.lock).unwrap().ino(), lock_inode);
}

#[test]
fn byte_limit_and_strict_validation_fail_closed() {
    let dir = Sandbox::new();
    let initial = br#"{"keep":"abcdef"}"#;
    let record = dir.seeded(initial, 24);
    let version = record.snapshot().unwrap().version();
    for bad in [
        br#"{"a":{"x":1,"x":2}}"#.as_slice(),
        b"null []",
        b"\"12345\"",
    ] {
        assert!(matches!(
            record.replace_member(version, "new", bad, options()),
            Err(CasError::NotPublished(_))
        ));
        assert_eq!(fs::read(&record.record).unwrap(), initial);
    }
    for bad in [br#"{"x":1,"x":2}"#.as_slice(), b"[]", b"{} {}", &[b' '; 25]] {
        fs::write(&record.record, bad).unwrap();
        assert!(record.snapshot().is_err());
        assert!(matches!(
            record.replace_member(version, "new", b"1", options()),
            Err(CasError::NotPublished(_))
        ));
        assert_eq!(fs::read(&record.record).unwrap(), bad);
    }
}

#[test]
fn never_creates_missing_custody_or_accepts_file_aliases() {
    let dir = Sandbox::new();
    let record = dir.record(100);
    assert!(JsonObjectFile::new(&record.record, OsStr::new("record.json"), 100).is_err());
    assert!(JsonObjectFile::new(&record.record, OsStr::new("sub/lock"), 100).is_err());
    fs::write(&record.record, b"{}").unwrap();
    let version = record.snapshot().unwrap().version();
    assert!(matches!(
        record.replace_member(version, "new", b"1", options()),
        Err(CasError::NotPublished(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(!record.lock.exists());
    fs::hard_link(&record.record, &record.lock).unwrap();
    assert!(matches!(
        record.replace_member(version, "new", b"1", options()),
        Err(CasError::NotPublished(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    fs::remove_file(&record.lock).unwrap();
    symlink(&record.record, &record.lock).unwrap();
    assert!(matches!(
        record.replace_member(version, "new", b"1", options()),
        Err(CasError::NotPublished(_))
    ));
    fs::remove_file(&record.lock).unwrap();
    fs::write(&record.lock, b"").unwrap();
    fs::remove_file(&record.record).unwrap();
    assert!(matches!(
        record.replace_member(version, "new", b"1", options()),
        Err(CasError::NotPublished(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    let referent = dir.0.join("referent");
    fs::write(&referent, b"{}").unwrap();
    symlink(&referent, &record.record).unwrap();
    assert!(record.snapshot().is_err());
    assert!(matches!(
        record.replace_member(version, "new", b"1", options()),
        Err(CasError::NotPublished(_))
    ));
    assert_eq!(fs::read(&referent).unwrap(), b"{}");
    assert!(fs::symlink_metadata(&record.record).unwrap().is_symlink());
}

#[test]
fn timeout_and_pre_rename_failure_do_not_publish() {
    let dir = Sandbox::new();
    let record = dir.seeded(b"{}", 100);
    let version = record.snapshot().unwrap().version();
    let held = LockGuard::try_exclusive(&record.lock).unwrap();
    let mut config = options();
    config.deadline = Instant::now();
    assert!(matches!(
        record.replace_member(version, "new", b"1", config),
        Err(CasError::NotPublished(e)) if e.kind() == io::ErrorKind::TimedOut
    ));
    drop(held);
    config.replace.mode = 0o1000;
    assert!(matches!(
        record.replace_member(version, "new", b"1", config),
        Err(CasError::NotPublished(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert_eq!(fs::read(&record.record).unwrap(), b"{}");
}

#[test]
fn sync_failure_reports_the_new_visible_version() {
    let dir = Sandbox::new();
    let record = dir.seeded(b"{}", 100);
    let version = record.snapshot().unwrap().version();
    let result = record.replace_member_with(version, "new", b"1", options(), |path, data, opt| {
        replace_with_sync(path, data, opt, true, |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .map(|_| ())
    });
    let visible = record.snapshot().unwrap();
    assert_eq!(visible.bytes(), br#"{"new":1}"#);
    assert!(matches!(
        result,
        Err(CasError::PublishedButNotSynced { version, source })
            if version == visible.version() && source.kind() == io::ErrorKind::PermissionDenied
    ));
    assert!(matches!(
        record.replace_member(version, "new", b"2", options()),
        Err(CasError::Conflict { observed }) if observed == visible.version()
    ));
}

#[test]
fn a_serde_token_member_name_survives_a_rewrite() {
    // The record reads as a plain object in Gen3 (json.loads); the rewrite must
    // keep it and stay readable, not brick the record with its own output.
    let dir = Sandbox::new();
    let record = dir.seeded(br#"{"$serde_json::private::RawValue":"{\"a\":1}"}"#, 512);
    let version = record.snapshot().unwrap().version();
    let next = record
        .replace_member(version, "status", b"1", options())
        .unwrap();
    let now = record.snapshot().unwrap();
    assert_eq!(now.version(), next);
    assert_eq!(
        now.bytes(),
        br#"{"$serde_json::private::RawValue":"{\"a\":1}","status":1}"#
    );
}

#[test]
fn span_contract_keeps_unedited_value_bytes_and_replaces_the_decoded_name() {
    let dir = Sandbox::new();
    let record = dir.seeded(
        br#" { "status" : 0, "z-fraction" : 0.1234567890123456789010, "tail" : [true, null, {"q" : "a\"\\,}:[]"}], "big" : 18446744073709551617, "exponent" : 1.2300e+05, "zero" : -0, "escape" : "A" } "#,
        512,
    );
    let before = record.snapshot().unwrap();
    let version = record
        .replace_member(before.version(), "status", b" \t 2.00 \r\n", options())
        .unwrap();
    let after = record.snapshot().unwrap();
    assert_eq!(after.version(), version);
    assert_eq!(
        after.bytes(),
        br#"{"big":18446744073709551617,"escape":"A","exponent":1.2300e+05,"status":2.00,"tail":[true, null, {"q" : "a\"\\,}:[]"}],"z-fraction":0.1234567890123456789010,"zero":-0}"#,
    );
}

#[test]
fn span_contract_handles_an_empty_object_and_exact_output_budget() {
    let dir = Sandbox::new();
    let bytes = br#"{"x\ny":1.00}"#;
    let record = dir.seeded(b" \t { \r\n } \n", bytes.len());
    let before = record.snapshot().unwrap();
    let version = record
        .replace_member(before.version(), "x\ny", b"1.00", options())
        .unwrap();
    assert_eq!(record.snapshot().unwrap().bytes(), bytes);
    assert!(matches!(
        record.replace_member(version, "x\ny", b"1.000", options()),
        Err(CasError::NotPublished(error)) if error.kind() == io::ErrorKind::InvalidData
    ));
    assert_eq!(record.snapshot().unwrap().bytes(), bytes);
}

#[test]
fn span_contract_workspace_value_decode_keeps_literal_member_names() {
    // Run with workspace feature unification as well as the crate's own tests.
    let bytes = br#"{"sample":{"$serde_json::private::RawValue":"42"},"quantity":{"$serde_json::private::Number":"1.00"}}"#;
    let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(value["sample"]["$serde_json::private::RawValue"], "42");
    assert_eq!(value["quantity"]["$serde_json::private::Number"], "1.00");
    assert_eq!(decode_strict(bytes).unwrap(), value);
}

#[test]
fn the_byte_limit_is_the_callers_setting_not_a_literal_ceiling() {
    // DECISIONS.md line 8: a limit is a setting the caller fills, never a literal.
    let dir = Sandbox::new();
    let path = dir.0.join("record.json");
    for cap in [32 * 1024 * 1024, usize::MAX] {
        let record = JsonObjectFile::new(&path, OsStr::new("record.lock"), cap).unwrap();
        fs::write(&record.record, b"{}").unwrap();
        fs::write(&record.lock, b"").unwrap();
        let version = record.snapshot().unwrap().version();
        record
            .replace_member(version, "n", b"1", options())
            .unwrap();
    }
    assert!(JsonObjectFile::new(&path, OsStr::new("record.lock"), 0).is_err());
}
