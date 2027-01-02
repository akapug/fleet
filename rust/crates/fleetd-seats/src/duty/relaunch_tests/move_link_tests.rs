
use super::*;
use std::path::Path;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct MoveEnv { env: Env, repo: PathBuf, old: String, new: String }

impl MoveEnv {
    // writes: fleet's own
    fn stopped(tag: &str, claude: bool) -> MoveEnv {
        let mut env = Env::new(tag, "", false, false, json!({"seats.integrator_seat": "operator"}));
        let (repo, old, new) = (env.root.join("main"), env.root.join("rooms/me"), env.root.join("moved/me"));
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "i"]);
        git(&repo, &["worktree", "add", "-q", "-b", "seat/me", old.to_str().unwrap()]);
        let (old, new) = (old.to_string_lossy().into_owned(), new.to_string_lossy().into_owned());
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut rec: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        rec["worktree"] = json!(old);
        if claude {
            let cfg = env.root.join("claude-cfg");
            fs::create_dir_all(&cfg).unwrap();
            let canon_repo = fs::canonicalize(&repo).unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {canon_repo.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            let m = rec.as_object_mut().unwrap();
            for k in ["cli", "agent_cmd"] { m.remove(k); }
            m.insert("harness".into(), json!("claude-native"));
            m.insert("family".into(), json!("claude"));
            m.insert("config_home".into(), json!(cfg.to_string_lossy()));
        }
        fs::write(&path, serde_json::to_vec(&rec).unwrap()).unwrap();
        let _ = fs::remove_dir_all(&env.host.old_proc);
        *env.census.lock().unwrap() = Census::default();
        let shared = Arc::clone(&env.census);
        env.duty.census_fn = Some(Arc::new(move |_| shared.lock().unwrap().clone()));
        MoveEnv { env, repo, old, new }
    }
    fn record(&self) -> Value {
        serde_json::from_slice(&fs::read(self.env.root.join("_global/fleetd-front/seats/me.json")).unwrap()).unwrap()
    }
    fn worktrees(&self) -> Vec<String> {
        git(&self.repo, &["worktree", "list", "--porcelain"]).lines().filter_map(|l| l.strip_prefix("worktree ").map(str::to_owned)).collect()
    }
}

// danger: refusal: moving a non-Claude seat without OLD -> NEW wedges every turn on a missing session folder.
#[test]
fn vendor_cli_move_links_old_to_new_and_keeps_one_worktree_entry() {
    let r = MoveEnv::stopped("vlink", false);
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains(&format!("{} -> {}", r.old, r.new)), "{text}");
    assert_eq!(fs::read_link(&r.old).unwrap(), PathBuf::from(&r.new));
    let listed = r.worktrees();
    let canon_new = fs::canonicalize(&r.new).unwrap().to_string_lossy().into_owned();
    assert_eq!(listed.iter().filter(|p| *p == &r.new || *p == &canon_new).count(), 1, "{listed:?}");
    assert!(!listed.iter().any(|p| p == &r.old), "no second worktree entry: {listed:?}");
    // Already-present link to NEW is fine; link to elsewhere stays untouched and said.
    assert!(crate::duty::seatset::link_old_room(&r.old, &r.new).contains("already stands"));
    let other_link = r.env.root.join("rooms/other-link");
    let elsewhere = r.env.root.join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, &other_link).unwrap();
    let said = crate::duty::seatset::link_old_room(other_link.to_str().unwrap(), &r.new);
    assert!(said.contains("untouched") && fs::read_link(&other_link).unwrap() == elsewhere, "{said}");
    let rec = r.record();
    assert!(rec["moved_at"]["at"].is_f64() && rec["moved_at"]["to"] == json!(r.new), "{rec}");
    // The link the move left does not stop the move back.
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.old, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(fs::symlink_metadata(&r.old).unwrap().is_dir(), "{text}");
    assert_eq!(fs::read_link(&r.new).unwrap(), PathBuf::from(&r.old));
}

// danger: lost-data: a Claude seat leaving a link at OLD or overwriting an occupied OLD breaks home invariants.
#[test]
fn claude_leaves_no_link_and_occupied_old_stays_untouched() {
    let c = MoveEnv::stopped("clink", true);
    let (rc, text) = c.env.seat(&["set", "me", "--cwd", &c.new, "--move"]);
    assert!(rc == 0 && fs::symlink_metadata(&c.old).is_err() && !text.contains("->"), "{text}");

    let mut r = MoveEnv::stopped("occ", false);
    let other = r.env.root.join("other");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);
    git(&other, &["commit", "-q", "--allow-empty", "-m", "o"]);
    git(&other, &["remote", "add", "origin", r.repo.to_str().unwrap()]);
    git(&other, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    r.new = r.env.root.join("other-wt/seats/me").to_string_lossy().into_owned();
    fs::write(Path::new(&r.old).join("keep.txt"), "precious").unwrap();
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(fs::symlink_metadata(&r.old).unwrap().is_dir() && !fs::symlink_metadata(&r.old).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(Path::new(&r.old).join("keep.txt")).unwrap(), "precious");
    assert!(text.contains("untouched") && text.contains(&r.old), "{text}");
}

// danger: refusal: a vendor seat whose folder vanished reads Unknown instead of naming the gone folder, or drops typed_at.
#[test]
fn pane_folder_gone_reads_on_status_and_typing_stamps_moved_at() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("status-gone", "", false, false, json!({"fleetd.request_spawn": false}));
    let gone = "/home/op/repo-wt/seats/agent-grok";
    let global = env.root.join("_global");
    let (exe, listed, screen) = (env.root.join("orca"), env.root.join("listed"), env.root.join("screen"));
    fs::write(&listed, json!({"ok": true, "result": {"terminals": [{"handle": "pane-1", "connected": true, "lastOutputAt": (crate::record::now_epoch() - 2160.0) * 1000.0}]}}).to_string()).unwrap();
    fs::write(&screen, json!({"ok": true, "result": {"terminal": {"tail": [format!("Turn failed in 0.0s: This session's folder no longer exists, so nothing ran. Start a session in a folder that exists: {gone}"), "", "\u{276f} "]}}}).to_string()).unwrap();
    fs::write(&exe, format!("#!/bin/sh\nif [ \"$2\" = list ]; then cat '{}'; else cat '{}'; fi\n", listed.display(), screen.display())).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let settings = global.join("settings.json");
    let mut words: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    words["seats.orca_exe"] = json!(exe);
    words["seats.orca_user_data"] = json!(env.root.join("no-orca"));
    fs::write(&settings, words.to_string()).unwrap();
    env.duty.register().update_map("me", |r| { r.insert("pane_host".into(), json!("orca")); true }).unwrap();
    let (rc, text) = env.seat(&["status", "me"]);
    assert!(rc == 0 && text.contains(&format!("its folder is gone: {gone}")) && !text.contains("Unknown"), "{text}");

    let r = MoveEnv::stopped("mtyped", false);
    assert_eq!(r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]).0, 0);
    assert!(r.record()["moved_at"].get("typed_at").is_none());
    assert!(matches!(crate::duty::seat_type_as(&r.env.duty, "me", "fleet-demonc", "wake"), crate::duty::TypeAs::Sent(_)));
    assert!(r.record()["moved_at"]["typed_at"].is_f64(), "{}", r.record());
}
