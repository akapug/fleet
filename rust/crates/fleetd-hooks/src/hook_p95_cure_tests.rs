use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};

use crate::facts::git::cached_registry;
use crate::facts::lane_stop::project_for_cwd;
use crate::facts::{FactCaps, LiveFactContext, Scalars};
use crate::Event;

fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "fleetd-hooks-p95-cure-{tag}-{}-{}-{seq}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn write_settled(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, contents).expect("write file");
    let past = SystemTime::now()
        .checked_sub(Duration::from_secs(3600))
        .expect("past timestamp");
    let file = File::options().write(true).open(path).expect("open for mtime");
    file.set_modified(past).expect("backdate mtime");
}

fn make_ctx(global: &Path, cwd: Option<&str>, event: Event) -> LiveFactContext {
    let mut payload = Map::new();
    if let Some(c) = cwd {
        payload.insert("cwd".into(), Value::String(c.to_string()));
    }
    payload.insert("last_assistant_message".into(), Value::String("done checking".into()));
    let scalars = Scalars::from_payload_with_seat(event, &payload, None);
    LiveFactContext::new(
        global.to_path_buf(),
        global.to_path_buf(),
        scalars,
        payload,
        BTreeMap::new(),
        Arc::new(BTreeMap::new()),
        Arc::new(FactCaps::default()),
        None,
    )
}

#[test]
fn project_for_cwd_caches_settled_registry_and_invalidates_on_change() {
    let dir = scratch("registry-cache");
    let target_root = dir.join("repos/target-proj");
    let target_sub = target_root.join("src/nested");
    fs::create_dir_all(&target_sub).unwrap();

    let mut projects = Map::new();
    for i in 0..240 {
        let p = dir.join(format!("repos/proj-{i:03}"));
        fs::create_dir_all(&p).unwrap();
        projects.insert(format!("proj-{i:03}"), json!({ "path": p.to_string_lossy() }));
    }
    projects.insert("target-proj".into(), json!({ "path": target_root.to_string_lossy() }));
    let reg_path = dir.join("registry.json");
    write_settled(&reg_path, &json!({ "projects": projects }).to_string());

    let ctx = make_ctx(&dir, None, Event::PreToolUse);
    let sub_str = target_sub.to_string_lossy().into_owned();
    let r1 = cached_registry(&ctx);
    let r2 = cached_registry(&ctx);
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "settled registry.json must hit the stat-keyed cache without re-parsing or re-calling realpath"
    );
    assert_eq!(project_for_cwd(&ctx, &sub_str).as_deref(), Some("target-proj"));

    // Update registry.json and verify immediate invalidation.
    projects.remove("target-proj");
    projects.insert("renamed-proj".into(), json!({ "path": target_root.to_string_lossy() }));
    fs::write(&reg_path, json!({ "projects": projects }).to_string()).unwrap();
    let r3 = cached_registry(&ctx);
    assert!(!Arc::ptr_eq(&r1, &r3), "modified registry.json must invalidate cached registry");
    assert_eq!(project_for_cwd(&ctx, &sub_str).as_deref(), Some("renamed-proj"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn agy_transcript_checkpoint_detects_appended_checkpoint_on_truncated_transcript() {
    let root = scratch("agy-cp-append");
    let tpath = root.join("transcript.jsonl");
    {
        let mut f = File::create(&tpath).unwrap();
        let pad = "a".repeat(16_000);
        for i in 0..310 {
            writeln!(f, "{}", json!({"step_index": i, "type": "MODEL_OUTPUT", "content": pad})).unwrap();
        }
        writeln!(f, "{}", json!({"step_index": 310, "type": "CHECKPOINT", "content": "compacted"})).unwrap();
        writeln!(f, "{}", json!({"step_index": 311, "type": "MODEL_OUTPUT", "content": "continuing"})).unwrap();
        f.flush().unwrap();
    }

    let mut payload = Map::new();
    payload.insert("transcriptPath".into(), json!(tpath.to_string_lossy()));
    let first = crate::adapters::agy_transcript_checkpoint(&payload);
    assert!(
        matches!(
            first,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(310),
                latest_step: Some(311),
                truncated: true,
                ..
            })
        ),
        "cold truncated transcript must report CHECKPOINT 310, got {first:?}"
    );

    // Appending a newer CHECKPOINT step must invalidate the incremental cache immediately.
    {
        let mut af = File::options().append(true).open(&tpath).unwrap();
        writeln!(af, "{}", json!({"step_index": 320, "type": "CHECKPOINT", "content": "compacted again"})).unwrap();
        af.flush().unwrap();
    }
    let second = crate::adapters::agy_transcript_checkpoint(&payload);
    assert!(
        matches!(
            second,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(320),
                latest_step: Some(320),
                truncated: true,
                ..
            })
        ),
        "appended CHECKPOINT 320 must be detected immediately by incremental cache, got {second:?}"
    );

    let _ = fs::remove_dir_all(&root);
}
