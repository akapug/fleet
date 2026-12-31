use super::*;
use std::os::unix::fs::symlink;

#[test]
fn measured_walk_counts_a_dangling_link_but_not_its_absent_target() {
    let dir = std::env::temp_dir().join(format!("walk-dangling-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    symlink(dir.join("missing"), dir.join("link")).unwrap();
    std::fs::write(dir.join("file"), b"abc").unwrap();
    let walk = |cap| read_walk(&serde_json::json!({"path":dir, "follow":true, "names":[], "cap":cap, "max_bytes":3}));
    let exact = walk(2);
    let over = walk(1);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(exact.unwrap(), serde_json::json!({"ok":true, "rels":[], "bytes":3}));
    assert_eq!(over.unwrap(), serde_json::json!({"ok":false, "overflow":true}));
}

#[test]
fn measured_walk_stops_before_decoding_the_first_over_budget_entry() {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::env::temp_dir().join(format!("walk-budget-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    // A single non-UTF8 name distinguishes overflow at read_dir from decoding the whole directory first.
    std::fs::write(dir.join(std::ffi::OsStr::from_bytes(b"\xff")), b"x").unwrap();
    let result = read_walk(&serde_json::json!({"path":dir, "follow":false, "names":[], "cap":0, "max_bytes":10}));
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(result.unwrap(), serde_json::json!({"ok":false, "overflow":true}));
}

#[test]
fn read_json_opt_refuses_symlink_and_dangling_symlink() {
    let dir = std::env::temp_dir().join(format!("failopen-w4-facts-json-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let decoy = dir.join("decoy.json");
    std::fs::write(&decoy, serde_json::to_vec(&serde_json::json!({"ok": true})).unwrap()).unwrap();
    let sym = dir.join("doc.json");
    symlink(&decoy, &sym).unwrap();
    assert!(
        read_json_opt(&sym).is_err(),
        "read_json_opt must refuse symlinked JSON file"
    );

    let dangling = dir.join("dangling.json");
    symlink(dir.join("missing.json"), &dangling).unwrap();
    assert!(
        read_json_opt(&dangling).is_err(),
        "read_json_opt must refuse dangling symlink instead of returning Ok(None)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_json_opt_serves_settled_unchanged_files_from_filecache() {
    fn rchar() -> u64 {
        let raw = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar line")
    }
    let dir = std::env::temp_dir().join(format!(
        "factcache-json-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    // ~192 KiB of JSON: big enough that ten uncached reads are unambiguous rchar.
    let doc = serde_json::json!({"seat": "seat-a", "pad": "x".repeat(192 * 1024)});
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

    assert_eq!(read_json_opt(&path).unwrap(), Some(doc.clone()));
    let b0 = rchar();
    for _ in 0..10 {
        assert_eq!(read_json_opt(&path).unwrap(), Some(doc.clone()));
    }
    let steady = rchar().saturating_sub(b0);
    eprintln!("10x steady read_json_opt (~192 KiB, same thread): rchar={steady} B");
    assert!(
        steady < 16_384,
        "10 steady read_json_opt calls read {steady} B (expected < 16 KiB vs ~1.9 MiB uncached)"
    );

    // A rewrite moves the stamp: the next call reads the new doc at once.
    let grown = serde_json::json!({"seat": "seat-a", "pad": "x".repeat(192 * 1024), "more": true});
    std::fs::write(&path, serde_json::to_vec(&grown).unwrap()).unwrap();
    assert_eq!(read_json_opt(&path).unwrap(), Some(grown));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_text_rejects_directory_and_symlink_to_dir_before_size_cap() {
    let dir = std::env::temp_dir().join(format!("failopen-w4-facts-text-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let link = dir.join("sub-link");
    symlink(&sub, &link).unwrap();

    let dir_res = read_text(&serde_json::json!(sub.to_str().unwrap()), 0).unwrap();
    assert_ne!(
        dir_res["error"],
        serde_json::json!("too_large"),
        "directory must be refused as non-regular before max_bytes check: {dir_res}"
    );
    let link_res = read_text(&serde_json::json!(link.to_str().unwrap()), 0).unwrap();
    assert_ne!(
        link_res["error"],
        serde_json::json!("too_large"),
        "symlink to directory must be refused as non-regular before max_bytes check: {link_res}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
