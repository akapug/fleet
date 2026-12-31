use super::*;

#[test]
fn the_cap_snapshot_lists_the_live_register_and_no_frozen_record() {
    let global = std::env::temp_dir().join(format!("frozen-records-cap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&global);
    let (live, old) = (global.join("fleetd-front/seats"), global.join("seats"));
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(live.join("livealone.json"), r#"{"seat":"livealone"}"#).unwrap();
    std::fs::write(old.join("frozenalone.json"), r#"{"seat":"frozenalone","session":"other"}"#).unwrap();
    publish_rulehost_snapshots(&global, &BTreeMap::new(), 1_000.0);
    let doc = read_snapshot_file(&global.join(".state/rulehost/subagent-cap-snapshot.json")).expect("a snapshot");
    let names: Vec<&String> = doc["seats"].as_object().expect("seats").keys().collect();
    assert_eq!(names, ["livealone"]);
    let _ = std::fs::remove_dir_all(&global);
}

// danger: stuck: without it pa_dir_census crosses remote FUSE mounts and stalls PreToolUse hooks for tens of seconds
#[test]
fn pa_dir_census_respects_mount_boundaries_and_wall_budget() {
    let base = std::env::temp_dir().join(format!("pa-census-bound-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repos = base.join("repos");
    for i in 0..5 {
        fs::create_dir_all(repos.join(format!("r{i}/.git"))).unwrap();
    }
    fs::create_dir_all(repos.join("docs")).unwrap();
    let foreign = repos.join("remote_mount");
    fs::create_dir_all(foreign.join("nested_repo/.git")).unwrap();

    let root_str = repos.to_str().unwrap();
    // Same mount + normal budget: completes cleanly with repos > plain.
    let ok = pa_dir_census_with(root_str, PA_SEARCH_BUDGET, |_| Some(100));
    assert_eq!(ok["self"], false);
    assert_eq!(ok["complete"], true);
    assert_eq!(ok["repos"], 6); // r0..r4 + nested_repo
    assert_eq!(ok["plain"], 2); // docs + remote_mount

    // Foreign mount: never enters `remote_mount` (so nested_repo is unseen) and fails closed.
    let foreign_canon = realpath(foreign.to_str().unwrap()).unwrap();
    let crossed = pa_dir_census_with(root_str, PA_SEARCH_BUDGET, |p| {
        Some(if p.to_str() == Some(foreign_canon.as_str()) { 200 } else { 100 })
    });
    assert_eq!(crossed["complete"], false, "mount crossing must fail closed: {crossed}");

    // Zero wall budget: fails closed immediately.
    let timed_out = pa_dir_census_with(root_str, std::time::Duration::ZERO, |_| Some(100));
    assert_eq!(timed_out["complete"], false, "expired wall budget must fail closed: {timed_out}");

    // Helper `is_repo_folder` agrees on real same-mount dirs.
    assert!(is_repo_folder(root_str));
    assert!(!is_repo_folder(repos.join("docs").to_str().unwrap()));

    let _ = fs::remove_dir_all(&base);
}
