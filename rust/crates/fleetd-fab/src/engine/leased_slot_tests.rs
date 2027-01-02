//! Which warm slot a live job of the repo stands for, from its node's own probe to the charge placement makes the next job.
use super::active_job_index_tests::{make_job, make_node, test_config, MemStore, NoopExecutor};
use super::*;

/// Only a slot the node's own reader finds leased by that job answers for it: a slot missing from the idle ones for
/// any other reason once passed as leased, and the next job was charged 4 GiB for 54. The real reader over
/// hand-made trees, to the charge placement makes; slot 1 is always idle at 51 GiB.
// danger: reached-people: jobs charged less than they write fill a node's disk, and every job on it fails or waits.
#[test]
fn only_a_slot_its_node_names_a_live_holder_of_answers_for_a_job_not_read_yet() {
    let gib = 1u64 << 30;
    // `any`: one of them, and the node keeps a margin until its lease is read (slot_pick::likely_warm).
    let (warm, any, cold, mut wrong) = (Some((1, 4 * gib)), Some((compiler_use::ANY_SLOT, 4 * gib)), None, Vec::new());
    // What slot 0's tree is, whether the setting is on, and the charge.
    for (n, (tree, on, want)) in [
        ("leased", true, warm),
        ("leased", false, cold),
        ("leased, by a node that names no holder", true, any),
        ("leased by an attempt fabd has not here", true, any),
        ("leased by an attempt that has exited", true, any),
        ("removed by the cleaner", true, any),
        ("folder newer than its .bytes", true, any),
        (".bytes missing", true, any),
        (".bytes a symlink", true, any),
    ].into_iter().enumerate() {
        let dir = std::env::temp_dir().join(format!("fleetd-slot-holder-{n}-{}-{}", std::process::id(), now_ms()));
        let (root, home) = (dir.join("r"), dir.join("home"));
        let (slots, lease, logs) = (root.join("hot/target"), root.join("hot/target/.lease"), home.join("fab/logs"));
        for d in [&lease, &logs, &slots.join("p-repo.1")] { fs::create_dir_all(d).unwrap(); }
        fs::write(lease.join("p-repo.1.bytes"), format!("{}\n", 51 * gib)).unwrap();
        let (dir0, bytes0) = (slots.join("p-repo"), lease.join("p-repo.0.bytes"));
        if tree != "removed by the cleaner" { fs::create_dir(&dir0).unwrap(); }
        fs::write(lease.join("p-repo.0"), if tree.starts_with("leased") { if tree.contains("not here") { "att-gone\n" } else { "att-first\n" } } else { "" }).unwrap();
        for a in ["att-first", "att-gone"] {
            fs::write(logs.join(format!("{a}.lease")), "0 0\n").unwrap();
            fs::write(logs.join(format!("{a}.target")), format!("{}\n", dir0.display())).unwrap();
        }
        match tree {
            "leased by an attempt that has exited" => fs::write(logs.join("att-first.exit"), "0\n").unwrap(),
            "folder newer than its .bytes" => {
                fs::write(&bytes0, format!("{}\n", 51 * gib)).unwrap();
                fs::File::options().write(true).open(&bytes0).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000)).unwrap();
            }
            ".bytes a symlink" => {
                fs::write(lease.join("elsewhere"), format!("{}\n", 51 * gib)).unwrap();
                std::os::unix::fs::symlink(lease.join("elsewhere"), &bytes0).unwrap();
            }
            _ => {}
        }
        let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
            .env("R", &root).env("HOME", &home).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
        assert!(out.status.success(), "{tree}: {out:?}");
        let mut says = String::from_utf8(out.stdout).unwrap();
        if tree.contains("names no holder") { says = says.lines().filter(|l| !l.starts_with("slot_held ")).map(|l| format!("{l}\n")).collect(); }
        assert!(says.contains(&format!("slot_idle p-repo.1 {}\n", 51 * gib)) && !says.contains("slot_idle p-repo.0 "), "{tree}: {says}");
        let answer = crate::probe::remote_outcome(Some(&Ok(crate::node_runner::SshOutput { rc: 0, stdout: says.clone(), stderr: String::new(), via_watch: false })), 1, 1000, 0.0);

        let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
        snap.settings.insert(SLOT_PICK_WARM.into(), json!(on));
        let mut node = make_node("n", 16);
        crate::probe::apply_probe_outcome(&mut node, &answer);
        snap.nodes.insert("n".into(), node);
        let rust = |id: &str, state, host| { let mut j = make_job(id, "p", "builder", state, host, 1); j.extra.insert("compiler_use".into(), json!("rust")); j };
        snap.jobs.insert("first".into(), rust("first", JobState::Running, Some("n")));
        snap.attempts.insert("att-first".into(), serde_json::from_value(json!({ "attempt_id": "att-first", "job_id": "first", "attempt_num": 1, "host": "n", "cores": 1,
            "state": JobState::Running, "started_ms": 1000 })).unwrap());
        let next = rust("next", JobState::Accepted, None);
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let engine = JobEngine::new(test_config(&format!("slot-holder-{n}")), Arc::clone(&store), Arc::new(NoopExecutor));
        let key = JobEngine::slot_key(&next);
        for index in [0, 1] {
            engine.scratch_book.lock().unwrap().learn(key.clone(), Sample {
                job_id: format!("previous-{index}"), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(54 * gib), scratch_peak: false,
                compiler_use: Some(CompilerUse::Rust), scratch_target: Some(ScratchTarget::LeasedSlot), unmetered: false, failed: false,
                tmp: None, slot_use: Some(compiler_use::SlotUse { host: "n".into(), index, room_bytes: Some(3 * gib),
                    lease_bytes: Some(50 * gib), exit_bytes: Some(51 * gib), kept: true, at_ms: 1000 }), host: "n".into(), land: false, cargo: None,
            });
        }
        let guard = store.lock().unwrap();
        let charge = engine.scratch_by_host(guard.snapshot(), "next", &key, &CargoTarget::for_job(&next), JobEngine::reads_shared(&next), 0, 54 * gib).get("n").map(|w| (w.slot, w.need));
        if charge != want { wrong.push(format!("slot 0 {tree}, setting {on}: {charge:?}, not {want:?} (None: the cold figure)")); }
        let _ = fs::remove_dir_all(&dir);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// danger: refusal: a job charged a whole build beside a shared folder waits or is turned away, and one that builds its own is let on a full disk.
#[test]
fn a_shared_folder_is_credit_for_the_jobs_that_read_it_alone() {
    let gib = 1u64 << 30;
    let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
    let mut node = make_node("n", 16);
    let read = crate::probe::SlotNow { total_bytes: node.disk_total_bytes, used_bytes: node.disk_used_bytes, at_ms: now_ms(), idle: Some(BTreeMap::new()), base: Some(BTreeMap::from([("p-repo.0".to_owned(), 51 * gib)])), ..Default::default() };
    node.extra.insert(crate::probe::SLOT_NOW_KEY.into(), json!(read));
    snap.nodes.insert("n".into(), node);
    let mut project: crate::store::Project = serde_json::from_value(json!({ "name": "p", "description": "", "created_ms": 0 })).unwrap();
    project.extra.insert(crate::kind_identity::PROJECT_CONFIG_KEY.to_owned(), json!({ "ci": { "shared_base": { "nodes": ["n"], "origin": "https://example.com/p.git" } } }));
    snap.projects.insert("p".into(), project);
    let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
    let engine = JobEngine::new(test_config("slot-base"), Arc::clone(&store), Arc::new(NoopExecutor));
    let charge = |env: &[(&str, &str)]| {
        let mut next = make_job("next", "p", "builder", JobState::Accepted, None, 1);
        (next.workdir, next.env) = (None, env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect());
        next.extra.insert("compiler_use".into(), json!("rust"));
        let key = JobEngine::slot_key(&next);
        engine.scratch_book.lock().unwrap().learn(key.clone(), Sample {
            job_id: "previous".into(), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(54 * gib), scratch_peak: false,
            compiler_use: Some(CompilerUse::Rust), scratch_target: Some(ScratchTarget::LeasedSlot), unmetered: false, failed: false,
            tmp: None, slot_use: Some(compiler_use::SlotUse { host: "n".into(), index: 1, room_bytes: Some(3 * gib),
                lease_bytes: Some(50 * gib), exit_bytes: Some(51 * gib), kept: true, at_ms: 1000 }), host: "n".into(), land: false, cargo: None,
        });
        engine.scratch_by_host(store.lock().unwrap().snapshot(), "next", &key, &CargoTarget::for_job(&next), JobEngine::reads_shared(&next), 0, 54 * gib).get("n").map(|w| w.need)
    };
    assert_eq!((charge(&[]), charge(&[("RUSTFLAGS", "-g")])), (Some(4 * gib), None), "one reads it and adds its own; the other builds all of it");
}
