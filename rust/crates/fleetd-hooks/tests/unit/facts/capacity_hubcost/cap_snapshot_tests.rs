use super::*;
use crate::facts::{FactCaps, Scalars};
use crate::Event;

fn ctx(global: &Path, settings: BTreeMap<String, Value>) -> LiveFactContext {
    let payload = Map::new();
    LiveFactContext::new(global.to_path_buf(), global.to_path_buf(), Scalars::from_payload_with_seat(Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())), payload, BTreeMap::new(), settings, FactCaps::default(), None)
}

fn publish(global: &Path, settings: &BTreeMap<String, Value>, now: f64) {
    let (snap, fp) = cap_settings_and_fp(settings);
    let doc = json!({"version": CAP_SNAPSHOT_VERSION, "published_at": now, "ttl_s": 60.0, "settings": snap,
        "settings_fingerprint": fp, "seats": {"s1": {"computed_at": now, "limit": {"n": 3}}}});
    let dir = global.join(".state/rulehost");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("subagent-cap-snapshot.json"), doc.to_string()).unwrap();
}

#[test]
fn a_corrupt_snapshot_is_corrupt_and_a_reverted_override_is_stale() {
    let global = std::env::temp_dir().join(format!("cap-snapshot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&global);
    std::fs::create_dir_all(global.join(".state/rulehost")).unwrap();
    assert_eq!(cap_snapshot_seat(&ctx(&global, BTreeMap::new()), &json!("s1")).unwrap_err(), "subagent_cap.snapshot_missing");
    std::fs::write(global.join(".state/rulehost/subagent-cap-snapshot.json"), "{not json").unwrap();
    assert_eq!(cap_snapshot_seat(&ctx(&global, BTreeMap::new()), &json!("s1")).unwrap_err(), "subagent_cap.snapshot_corrupt");

    let overridden: BTreeMap<String, Value> = [("subagent_cap.default".to_owned(), json!(97))].into();
    let c = ctx(&global, overridden.clone());
    publish(&global, &overridden, c.now_epoch);
    assert!(cap_snapshot_seat(&c, &json!("s1")).is_ok(), "the live override the snapshot was computed under reads");
    let reverted = ctx(&global, BTreeMap::new());
    assert_eq!(cap_snapshot_seat(&reverted, &json!("s1")).unwrap_err(), "subagent_cap.snapshot_stale_settings");
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn hubcost_tree_reads_only_git_index_header_and_book_entries_caches_unchanged_book() {
    let dir = std::env::temp_dir().join(format!("hubcost-reread-cure-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let git_dir = dir.join("repo").join(".git");
    std::fs::create_dir_all(&git_dir).unwrap();
    let mut idx = Vec::with_capacity(512 * 1024);
    idx.extend_from_slice(b"DIRC");
    idx.extend_from_slice(&2u32.to_be_bytes());
    idx.extend_from_slice(&9767u32.to_be_bytes());
    idx.resize(512 * 1024, 0u8);
    std::fs::write(git_dir.join("index"), &idx).unwrap();

    let rchar = || -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
            .unwrap_or(0)
    };
    let b0 = rchar();
    let count = git_index_entry_count(&git_dir.join("index"));
    let b1 = rchar();
    assert_eq!(count, 9767);
    assert!(b1.saturating_sub(b0) < 4096, "git_index_entry_count must read only 12B header, got {}B", b1.saturating_sub(b0));

    let global = dir.join("global");
    let book = global.join(".state/hooks/hub-cost-book.json");
    std::fs::create_dir_all(book.parent().unwrap()).unwrap();
    let mut rows = Map::new();
    for i in 0..500 {
        rows.insert(format!("shape-{i}"), json!({"0": [1, 0, 0, 0, 0, 0, i, 0, 0, 0, 0, 0], "pad": "x".repeat(256)}));
    }
    let doc = json!({
        "v": crate::hubcost::BOOK_VERSION,
        "published_at": 2_000_000_000.0,
        "rows": rows,
        "programs": {},
    });
    std::fs::write(&book, doc.to_string()).unwrap();

    let c = ctx(&global, BTreeMap::new());
    let args = json!({"keys": [["shape-7", 0, null]], "families": []});
    let first = read_hubcost_book_entries(&c, &args).unwrap();
    assert_eq!(first["status"], json!("ok"));
    assert_eq!(first["rows"]["shape-7"]["0"][6], json!(7));

    let b2 = rchar();
    let second = read_hubcost_book_entries(&c, &args).unwrap();
    let b3 = rchar();
    assert_eq!(second["rows"]["shape-7"]["0"][6], json!(7));
    assert!(b3.saturating_sub(b2) < 4096, "second hubcost.book_entries call must hit stat cache, got {}B", b3.saturating_sub(b2));
    let _ = std::fs::remove_dir_all(&dir);
}

fn rchar() -> u64 {
    std::fs::read_to_string("/proc/thread-self/io")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
        .unwrap_or(0)
}

#[test]
fn book_entries_serves_the_just_published_book_without_rereading_it() {
    let dir = std::env::temp_dir().join(format!("hubcost-published-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let global = dir.join("global");
    let settings = BTreeMap::new();
    let c = ctx(&global, settings.clone());
    let path = crate::hubcost::book_path(&global, &settings);
    let book = crate::hubcost::book::SharedBook::new(crate::hubcost::book::Book::empty(&global));
    book.publish_batched(&path, 300.0, c.now_epoch, true).expect("publish");

    let args = json!({"keys": [["foreign-shape", 0, null]], "families": []});
    let b0 = rchar();
    let first = read_hubcost_book_entries(&c, &args).unwrap();
    let b1 = rchar();
    let second = read_hubcost_book_entries(&c, &args).unwrap();
    let b2 = rchar();
    assert_eq!(first["status"], json!("ok"), "{first}");
    assert_eq!(second["status"], json!("ok"), "{second}");
    assert!(b1.saturating_sub(b0) < 4096, "first book_entries read must be served from the publish, got {}B", b1.saturating_sub(b0));
    assert!(b2.saturating_sub(b1) < 4096, "second book_entries read must be served from the publish, got {}B", b2.saturating_sub(b1));

    // A writer this process did not note moves the stat: the file is read and ITS content answers.
    let foreign = json!({"v": crate::hubcost::BOOK_VERSION, "published_at": c.now_epoch, "ttl_s": 300.0,
        "rows": {"foreign-shape": {"0": [1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0]}}, "programs": {}});
    std::fs::write(&path, serde_json::to_vec(&foreign).unwrap()).unwrap();
    let b3 = rchar();
    let third = read_hubcost_book_entries(&c, &args).unwrap();
    let b4 = rchar();
    assert_eq!(third["rows"]["foreign-shape"]["0"][0], json!(1), "an unnoted rewrite must be read from the file");
    assert!(b4.saturating_sub(b3) > 0, "the moved stamp must cost the file read");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same hand-off for the small snapshot the look clock rewrites: `subagent-cap-snapshot.json`
/// (`cap_snapshot_seat`, once per `subagent_cap.*`/`familylanes.share` read).
#[test]
fn the_cap_snapshot_answers_from_the_publish_until_the_file_moves() {
    let global = std::env::temp_dir().join(format!("snap-published-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&global);
    let settings: BTreeMap<String, Value> = [("subagent_cap.default".to_owned(), json!(4))].into();
    let c = ctx(&global, settings.clone());
    let now = c.now_epoch;

    let mut updates = BTreeMap::new();
    let mut patch = Map::new();
    patch.insert("limit".into(), json!({"limit": 4, "source": "subagent_cap.default"}));
    updates.insert("s1".to_string(), patch);
    merge_cap_snapshot(&global, &settings, &updates, now);
    publish_rulehost_snapshots(&global, &settings, now);

    let b0 = rchar();
    let entry = cap_snapshot_seat(&c, &json!("s1")).expect("the noted snapshot answers");
    let b1 = rchar();
    assert_eq!(entry.get("computed_at").and_then(Value::as_f64), Some(now));
    assert!(b1.saturating_sub(b0) < 4096, "cap_snapshot_seat must not re-read the file, got {}B", b1.saturating_sub(b0));

    // An unnoted rewrite wins: the file now lists s2 and not s1, so s1 defers unlisted and s2 answers.
    let (snap, fp) = cap_settings_and_fp(&settings);
    let foreign = json!({"version": CAP_SNAPSHOT_VERSION, "published_at": now, "ttl_s": 60.0,
        "settings": snap, "settings_fingerprint": fp,
        "seats": {"s2": {"computed_at": now, "limit": {"n": 3}}}});
    std::fs::write(global.join(".state/rulehost/subagent-cap-snapshot.json"), serde_json::to_vec(&foreign).unwrap()).unwrap();
    assert_eq!(cap_snapshot_seat(&c, &json!("s1")).unwrap_err(), "subagent_cap.snapshot_unlisted");
    assert!(cap_snapshot_seat(&c, &json!("s2")).is_ok(), "the moved stamp must read the file's own content");
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn merge_cap_snapshot_waits_on_the_publish_write_lock() {
    let global = std::env::temp_dir().join(format!("cap-snapshot-writelock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&global);
    let settings = BTreeMap::new();
    let held = crate::published::write_guard();
    let (tx, rx) = mpsc::channel();
    let worker_global = global.clone();
    let worker_settings = settings.clone();
    let worker = thread::spawn(move || {
        let mut updates = BTreeMap::new();
        updates.insert("s1".to_string(), Map::new());
        merge_cap_snapshot(&worker_global, &worker_settings, &updates, 1_800_000_000.0);
        let _ = tx.send(());
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "merge_cap_snapshot wrote while the publish lock was held"
    );
    drop(held);
    crate::testwait::until("merge_cap_snapshot to finish once the lock is free", || rx.try_recv().ok());
    worker.join().unwrap();
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn merge_cap_snapshot_reuses_published_doc_and_skips_unchanged_rewrite() {
    use std::os::unix::fs::MetadataExt as _;

    let global = std::env::temp_dir().join(format!("zzz-cap-snapshot-rmw-skip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&global);
    let settings = BTreeMap::new();
    let now = 1_800_000_000.0;
    let cap_path = global.join(".state/rulehost/subagent-cap-snapshot.json");

    // Seed 24 seats (~6+ KiB snapshot) so repeated disk reads would be measurable.
    let mut seed = BTreeMap::new();
    for i in 0..24 {
        let mut patch = Map::new();
        patch.insert("limit".into(), json!({"n": 2, "note": "x".repeat(200)}));
        seed.insert(format!("seat-{i:02}"), patch);
    }
    merge_cap_snapshot(&global, &settings, &seed, now);
    let meta_before = std::fs::symlink_metadata(&cap_path).unwrap();

    // 50 unchanged merges within half-TTL must read from published::doc and skip disk rewrite.
    let mut same = BTreeMap::new();
    let mut patch = Map::new();
    patch.insert("limit".into(), json!({"n": 2, "note": "x".repeat(200)}));
    same.insert("seat-00".to_string(), patch);
    let b0 = rchar();
    for i in 1..=50 {
        merge_cap_snapshot(&global, &settings, &same, now + (i as f64) * 0.2);
    }
    let b1 = rchar();
    let meta_after = std::fs::symlink_metadata(&cap_path).unwrap();
    assert_eq!(
        (meta_before.dev(), meta_before.ino(), meta_before.mtime(), meta_before.mtime_nsec()),
        (meta_after.dev(), meta_after.ino(), meta_after.mtime(), meta_after.mtime_nsec()),
        "unchanged fresh cap fact merges must not rewrite subagent-cap-snapshot.json"
    );
    assert!(
        b1.saturating_sub(b0) < 8192,
        "50 unchanged cap merges must read from published::doc (< 8 KiB vs >300 KiB), got {} B",
        b1.saturating_sub(b0)
    );

    // Changed value must immediately write to disk and update published::doc.
    let mut changed = BTreeMap::new();
    let mut patch2 = Map::new();
    patch2.insert("limit".into(), json!({"n": 4, "note": "updated"}));
    changed.insert("seat-00".to_string(), patch2);
    merge_cap_snapshot(&global, &settings, &changed, now + 15.0);
    let live_doc = read_snapshot_file(&cap_path).expect("snapshot on disk");
    assert_eq!(live_doc["seats"]["seat-00"]["limit"]["n"], json!(4));
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn clock_appends_only_the_change_and_replays_it_before_the_next_checkpoint() {
    use crate::hubcost::book::{append_native_row, BookConf, SharedBook};
    let global = std::env::temp_dir().join(format!("hubcost-clock-delta-{}", std::process::id()));
    let _ = fs::remove_dir_all(&global);
    let root = global.join(".state/hooks");
    let settings = BTreeMap::from([("hub_cost.book_ttl_s".to_owned(), json!(300))]);
    let conf = BookConf::from_settings(&settings);
    let path = crate::hubcost::book_path(&global, &settings);
    let now = 1_800_000_000.0;
    let append = |name: &str, t| {
        assert!(append_native_row(&root, &[json!([name, 0])], Some(95.0), Some(12.0), None, t).unwrap());
    };
    for i in 0..512 { append(&format!("shape-{i} run"), now); }
    let shared = SharedBook::load(&root, &conf);
    let tick = |t| publish_on_clock(&global, &settings, &shared, t, false);
    tick(now);
    let initial = fs::read(&path).unwrap();
    assert!(initial.len() > 32_768);
    let writes = || fs::read_to_string("/proc/thread-self/io").unwrap().lines()
        .find_map(|l| l.strip_prefix("wchar:")).unwrap().trim().parse::<u64>().unwrap();
    let start = writes();
    append("delta run", now + 1.0);
    tick(now + 30.0);
    let written = writes() - start;
    let mut c = ctx(&global, settings.clone());
    c.now_epoch = now + 30.0;
    let ask = json!({"keys":[["delta run", 0, null]], "families":["delta"]});
    let live = read_hubcost_book_entries(&c, &ask).unwrap();
    assert!(live["rows"]["delta run"]["0"].is_array(), "{live}");
    let reloaded = SharedBook::load(&root, &conf);
    let replay = reloaded.book_arc();
    let (rows, programs) = replay.read().unwrap().read_published_entries(&[("delta run", 0, None)], &["delta"]);
    assert_eq!(live["rows"], Value::Object(rows));
    assert_eq!(live["programs"], Value::Object(programs));
    println!("one appended change wrote {written} B for a {} B book", initial.len());
    assert!((1..4096).contains(&written), "expected only the ledger append, got {written} B");
    assert!(fs::read(&path).unwrap() == initial, "the fresh checkpoint must not move");
    tick(now + 150.0);
    assert!(fs::read(&path).unwrap() == initial, "half-TTL checkpoint appends to delta sidecar without rewriting base");
    let sig_150 = fleetd_infra::filecache::stat_key(&path).unwrap().unwrap();
    let disk = cached_foreign_book(&path, sig_150).unwrap().unwrap();
    assert_eq!(disk["rows"]["delta run"], live["rows"]["delta run"]);
    fs::write(&path, "{}").unwrap();
    tick(now + 151.0);
    let restored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(restored["rows"]["delta run"], live["rows"]["delta run"]);
    assert!(!crate::hubcost::book::book_delta_path(&path).exists(), "full restore removes stale delta sidecar");
    fs::remove_dir_all(&global).unwrap();
}

#[test]
fn clock_half_ttl_checkpoints_append_delta_instead_of_rewriting_full_book() {
    use crate::hubcost::book::{append_native_row, BookConf, SharedBook};
    use std::os::unix::fs::MetadataExt;
    let global = std::env::temp_dir().join(format!("hubcost-delta-sidecar-{}", std::process::id()));
    let _ = fs::remove_dir_all(&global);
    let root = global.join(".state/hooks");
    let settings = BTreeMap::from([("hub_cost.book_ttl_s".to_owned(), json!(300))]);
    let conf = BookConf::from_settings(&settings);
    let path = crate::hubcost::book_path(&global, &settings);
    let now = 1_800_000_000.0;
    let append = |name: &str, t| {
        assert!(append_native_row(&root, &[json!([name, 0])], Some(95.0), Some(12.0), None, t).unwrap());
    };
    for i in 0..512 {
        append(&format!("shape-{i} run"), now);
    }
    let shared = SharedBook::load(&root, &conf);
    let tick = |t| publish_on_clock(&global, &settings, &shared, t, false);
    tick(now);
    let initial = fs::read(&path).unwrap();
    let base_ino = fs::symlink_metadata(&path).unwrap().ino();
    assert!(initial.len() > 32_768, "base book must exceed 32 KiB: {}", initial.len());

    let writes = || {
        fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("wchar:"))
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
    };

    // First half-TTL checkpoint (now + 150s): must append a small delta, not rewrite full hub-cost-book.json.
    append("delta-1 run", now + 10.0);
    let w0 = writes();
    tick(now + 150.0);
    let written_150 = writes().saturating_sub(w0);
    assert_eq!(
        fs::symlink_metadata(&path).unwrap().ino(),
        base_ino,
        "half-TTL checkpoint must not rewrite base hub-cost-book.json"
    );
    assert!(
        written_150 < 4096,
        "half-TTL checkpoint must write only delta (<4 KiB), got {written_150} B for {} B book",
        initial.len()
    );

    // Second half-TTL checkpoint (now + 300s): still appends delta without rewriting base book.
    append("delta-2 run", now + 200.0);
    let w1 = writes();
    tick(now + 300.0);
    let written_300 = writes().saturating_sub(w1);
    assert_eq!(
        fs::symlink_metadata(&path).unwrap().ino(),
        base_ino,
        "second half-TTL checkpoint must not rewrite base hub-cost-book.json"
    );
    assert!(
        written_300 < 4096,
        "second half-TTL checkpoint must write only delta (<4 KiB), got {written_300} B for {} B book",
        initial.len()
    );

    // Cold/foreign disk-only reader (bypassing in-process published::BOOKS) past base TTL (now + 350s)
    // must replay the delta sidecar and see fresh published_at plus both appended delta shapes.
    let sig = fleetd_infra::filecache::stat_key(&path).unwrap().unwrap();
    let disk_doc = cached_foreign_book(&path, sig).expect("foreign read").expect("book present");
    let disk_pub_at = disk_doc["published_at"].as_f64().unwrap();
    assert!(
        (now + 350.0) - disk_pub_at <= 300.0,
        "disk-only reader must stay fresh via delta published_at={disk_pub_at} at t={}",
        now + 350.0
    );
    assert!(disk_doc["rows"]["delta-1 run"]["0"].is_array(), "missing delta-1 in replayed disk doc");
    assert!(disk_doc["rows"]["delta-2 run"]["0"].is_array(), "missing delta-2 in replayed disk doc");
    assert!(disk_doc["programs"]["delta-1"].is_array(), "missing delta-1 program in replayed disk doc");
    assert!(disk_doc["programs"]["delta-2"].is_array(), "missing delta-2 program in replayed disk doc");

    // Torn trailing delta line (mid-append crash) must be ignored safely without losing earlier deltas.
    let delta_path = crate::hubcost::book::book_delta_path(&path);
    assert!(delta_path.is_file(), "delta sidecar must exist after half-TTL checkpoints");
    let delta_size = fs::symlink_metadata(&delta_path).unwrap().len();
    println!(
        "hub-cost-book delta proof: base={} B, tick@150s={} B, tick@300s={} B, delta_file={} B ({:.2}% of 2 full rewrites)",
        initial.len(),
        written_150,
        written_300,
        delta_size,
        ((written_150 + written_300) as f64) * 100.0 / ((initial.len() * 2) as f64)
    );
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(&delta_path).unwrap();
        f.write_all(b"{\"v\":1,\"base_ino\":0,\"partial").unwrap();
    }
    let disk_after_torn = cached_foreign_book(&path, sig).expect("foreign read with torn tail").expect("book present");
    assert_eq!(disk_after_torn["rows"]["delta-2 run"], disk_doc["rows"]["delta-2 run"]);

    // Hourly compaction (now + 3600s) rewrites hub-cost-book.json with all deltas merged and removes sidecar.
    tick(now + 3600.0);
    assert_ne!(fs::symlink_metadata(&path).unwrap().ino(), base_ino, "hourly compaction must rewrite base book");
    assert!(!delta_path.exists(), "compaction must unlink delta sidecar");
    let compacted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(compacted["rows"]["delta-1 run"], disk_doc["rows"]["delta-1 run"]);
    assert_eq!(compacted["rows"]["delta-2 run"], disk_doc["rows"]["delta-2 run"]);

    // Tombstone propagation: trimming shapes via compact_batched emits null tombstones in the next delta
    // so disk-only readers see trimmed shapes removed without rewriting base hub-cost-book.json.
    let mut trim_conf = conf.clone();
    trim_conf.book_max_shapes = 100;
    let dropped = shared.compact_batched(&trim_conf, now + 3610.0).expect("trim compact");
    assert!(dropped.dropped_shapes > 0);
    tick(now + 3750.0);
    let sig2 = fleetd_infra::filecache::stat_key(&path).unwrap().unwrap();
    let after_trim = cached_foreign_book(&path, sig2).expect("foreign read after trim").expect("book present");
    assert!(after_trim["rows"].as_object().unwrap().len() <= 100, "trimmed shapes must be dropped via delta tombstones or compaction");
    assert!(after_trim["rows"].get("delta-2 run").is_some(), "most recently seen delta shape stays");

    let _ = fs::remove_dir_all(&global);
}

#[test]
fn hubcost_book_single_shared_copy_no_30s_deep_clone() {
    let dir = std::env::temp_dir().join(format!("hubcost-single-copy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let global = dir.join("global");
    let settings = BTreeMap::new();
    let path = crate::hubcost::book_path(&global, &settings);
    let conf = crate::hubcost::book::BookConf::default();
    let shared = Arc::new(crate::hubcost::book::SharedBook::new(
        crate::hubcost::book::Book::empty(&global),
    ));
    let now = 1_800_000_000.0;

    for i in 0..4_000usize {
        shared.fold(
            vec![crate::hubcost::book::Key {
                text: format!("shape-{i:04} run"),
                bucket: "0".to_string(),
                repo: Some("repo0001".to_string()),
            }],
            Some(75.0),
            Some(12.0),
            now + (i as f64) * 0.001,
            &conf,
            false,
            None,
        );
    }

    // 1. Initial publish streams directly with bounded peak (< 1 MiB) and negligible retention (< 256 KiB).
    let (init_res, init_peak, init_retained) =
        crate::teeth::retained(|| shared.publish_batched(&path, 300.0, now + 10.0, true));
    let init_stats = init_res.expect("initial publish");
    assert_eq!(init_stats.rows, 4_000);
    assert_eq!(init_stats.programs, 4_000);
    assert!(init_peak < (1 << 20), "initial publish peak must stay < 1 MiB, got {init_peak}");
    assert!(
        init_retained < (256 << 10),
        "initial publish retained must stay < 256 KiB, got {init_retained}"
    );

    // 2. Quiet 30s publish refreshes in-process published_at with 0 disk bytes and < 64 KiB peak.
    let (quiet_res, quiet_peak) =
        crate::teeth::peak(|| shared.publish_batched(&path, 300.0, now + 40.0, false));
    let quiet_stats = quiet_res.expect("quiet publish");
    assert_eq!(quiet_stats.bytes, 0, "quiet tick within half-TTL must write 0 bytes");
    assert_eq!(quiet_stats.rows, 4_000);
    assert_eq!(quiet_stats.programs, 4_000);
    assert!(quiet_peak < (64 << 10), "quiet publish peak must stay < 64 KiB, got {quiet_peak}");

    // 3. Dirty publish (1 shape updated) streams full book (> 500 KB) with peak < 1 MiB.
    shared.fold(
        vec![crate::hubcost::book::Key {
            text: "shape-0000 run".to_string(),
            bucket: "0".to_string(),
            repo: Some("repo0001".to_string()),
        }],
        Some(120.0),
        Some(20.0),
        now + 50.0,
        &conf,
        false,
        None,
    );
    let (dirty_res, dirty_peak) =
        crate::teeth::peak(|| shared.publish_batched(&path, 300.0, now + 55.0, false));
    let dirty_stats = dirty_res.expect("dirty publish");
    assert!(
        dirty_stats.bytes > 500_000,
        "dirty publish must write full book (> 500 KB), got {}",
        dirty_stats.bytes
    );
    assert!(dirty_peak < (1 << 20), "dirty publish peak must stay < 1 MiB, got {dirty_peak}");

    // 4. In-process reader parity, foreign fs::write fallback, and BOOK_CACHE eviction on republish.
    let mut c = ctx(&global, settings.clone());
    c.now_epoch = now + 60.0;
    let ask = json!({
        "keys": [["shape-0000 run", 0, null], ["shape-3999 run", 0, null]],
        "families": ["shape-0000", "shape-3999"],
    });
    let in_proc = read_hubcost_book_entries(&c, &ask).expect("in-proc read");
    assert_eq!(in_proc["status"], json!("ok"));
    let disk: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(in_proc["rows"]["shape-0000 run"], json!({"0": disk["rows"]["shape-0000 run"]["0"]}));
    assert_eq!(in_proc["rows"]["shape-3999 run"], json!({"0": disk["rows"]["shape-3999 run"]["0"]}));
    assert_eq!(in_proc["programs"]["shape-0000"], disk["programs"]["shape-0000"]);
    assert_eq!(in_proc["programs"]["shape-3999"], disk["programs"]["shape-3999"]);
    assert_eq!(
        in_proc["rows"]["shape-0000 run"]["0"].as_array().unwrap().len(),
        crate::hubcost::book::WIDTH
    );

    let foreign = json!({
        "v": crate::hubcost::BOOK_VERSION,
        "published_at": now + 60.0,
        "ttl_s": 300.0,
        "rows": {"shape-0000 run": {"0": [9.0, 9.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 99.0, 0.0, 0.0, 0.0]}},
        "programs": {"shape-0000": [9.0, 9.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 99.0, 0.0, 0.0, 0.0]},
    });
    fs::write(&path, serde_json::to_vec(&foreign).unwrap()).unwrap();
    let from_foreign = read_hubcost_book_entries(&c, &ask).expect("foreign read");
    assert_eq!(from_foreign["status"], json!("ok"));
    assert_eq!(from_foreign["rows"]["shape-0000 run"]["0"][0], json!(9.0));
    assert!(
        BOOK_CACHE
            .get()
            .is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.path == path)),
        "foreign fallback must populate BOOK_CACHE for path"
    );

    shared.publish_batched(&path, 300.0, now + 65.0, false).expect("republish after foreign write");
    c.now_epoch = now + 70.0;
    let after_repub = read_hubcost_book_entries(&c, &ask).expect("read after republish");
    assert_eq!(after_repub["status"], json!("ok"));
    assert_eq!(after_repub["rows"]["shape-0000 run"]["0"], disk["rows"]["shape-0000 run"]["0"]);
    assert!(
        !BOOK_CACHE
            .get()
            .is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.path == path)),
        "in-process fast path must evict stale BOOK_CACHE entry for path"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Gate-2 memory: `hub-cost-native.jsonl` grew without bound because compaction folded every row into the snapshot
/// yet never dropped the folded prefix. Compaction must rewrite the ledger to its unfolded suffix (rows past the
/// snapshot's `native_offset`), so the file stays small while the book loses and double-counts nothing: a reloaded
/// book reads the same cells, and a row appended after the trim counts once.
#[test]
fn compact_trims_the_native_ledger_to_its_unfolded_suffix() {
    use crate::hubcost::book::{append_native_row, BookConf, SharedBook};
    let global = std::env::temp_dir().join(format!("hubcost-native-trim-{}", std::process::id()));
    let _ = fs::remove_dir_all(&global);
    let root = global.join(".state/hooks");
    let settings = BTreeMap::new();
    let conf = BookConf::from_settings(&settings);
    let now = 1_800_000_000.0;
    for i in 0..300usize {
        assert!(append_native_row(&root, &[json!([format!("trimshape-{i:03} run"), 0])], Some(95.0), Some(12.0), None, now + i as f64 * 0.001).unwrap());
    }
    let ledger = root.join(".state").join(crate::hubcost::book::NATIVE_LEDGER);
    let before_bytes = fs::metadata(&ledger).unwrap().len();
    assert!(before_bytes > 8 * 1024, "the ledger must start meaningfully sized: {before_bytes}");

    let shared = SharedBook::load(&root, &conf);
    let (rows_before, _) = shared.book_arc().read().unwrap().read_published_entries(&[("trimshape-000 run", 0, None)], &[]);
    assert!(rows_before.contains_key("trimshape-000 run"), "rows folded at load: {rows_before:?}");
    shared.compact_batched(&conf, now + 1.0).expect("compact");
    let after_bytes = fs::metadata(&ledger).unwrap().len();
    assert!(
        after_bytes <= 4096,
        "compaction must drop the folded prefix of hub-cost-native.jsonl (was {before_bytes} B, now {after_bytes} B)"
    );

    // A row appended after the trim lands whole and counts exactly once on the next load.
    assert!(append_native_row(&root, &[json!(["posttrim run", 0])], Some(95.0), Some(12.0), None, now + 2.0).unwrap());
    let reloaded = SharedBook::load(&root, &conf);
    let replay = reloaded.book_arc();
    let (rows_after, _) = replay.read().unwrap().read_published_entries(&[("trimshape-000 run", 0, None), ("posttrim run", 0, None)], &[]);
    assert_eq!(rows_after["trimshape-000 run"], rows_before["trimshape-000 run"], "a folded row must not double-count after the trim");
    assert!(rows_after.contains_key("posttrim run"), "a post-trim append must be read: {rows_after:?}");

    let _ = fs::remove_dir_all(&global);
}
