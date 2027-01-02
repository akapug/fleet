use super::{install_release_follower, run_release_follower, FollowSubcmd, TICKS};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

fn parse_follow_default(args: &[String]) -> Result<FollowSubcmd, String> { super::parse_follow_words(args, fleetd_release::release_follower::CHANNEL_DEFAULT) }

static CHECK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn export_check_worker_never_uses_a_partial_or_late_verdict() {
    let _serial = CHECK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use std::ffi::{OsStr, OsString};
    use std::time::Duration;
    let run = |script: &str| {
        let args = [OsString::from("-c"), OsString::from(script)];
        super::run_check(OsStr::new("sh"), &args, Duration::from_millis(250))
    };
    let refused = |reply: serde_json::Value, why: &str| {
        assert_eq!(reply["rc"], 2, "{reply}");
        let v: serde_json::Value = serde_json::from_str(reply["lines"][0].as_str().unwrap()).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["unmeasured"].as_str().unwrap().contains(why), "{v}");
    };
    let ok = r#"printf '%s' '{"rc":0,"lines":["checked"],"notes":[]}'"#;
    let occupied = super::CHECK_SLOT.lock().unwrap();
    refused(run(ok), "busy");
    drop(occupied);
    refused(run(&format!("{ok}; exec sleep 3")), "timed out");
    refused(run(&format!("{ok}; kill -KILL $$")), "failed");
    refused(run("printf '{'"), "complete answer");
    assert_eq!(run(ok)["lines"][0], "checked");
}

#[test]
fn export_check_worker_reports_status_and_oversize_without_leaking_stderr() {
    let _serial = CHECK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use std::ffi::{OsStr, OsString};
    use std::time::Duration;
    let run = |script: &str| {
        let args = [OsString::from("-c"), OsString::from(script)];
        super::run_check(OsStr::new("sh"), &args, Duration::from_secs(5))
    };
    let marker = "SYNTHETIC-PRIVATE-STDERR-MARKER-NEVER-ECHO";
    let nonzero = run(&format!("printf '%s\\n' '{marker}' >&2; exit 2"));
    assert_eq!(nonzero["rc"], 2, "{nonzero}");
    let v: serde_json::Value = serde_json::from_str(nonzero["lines"][0].as_str().unwrap()).unwrap();
    let why = v["unmeasured"].as_str().unwrap();
    assert!(why.contains("exit 2"), "expected exit code in unmeasured: {why}");
    assert!(!nonzero.to_string().contains(marker), "raw stderr leaked into reply: {nonzero}");

    let killed = run(&format!("printf '%s\\n' '{marker}' >&2; kill -KILL $$"));
    let vk: serde_json::Value = serde_json::from_str(killed["lines"][0].as_str().unwrap()).unwrap();
    assert!(vk["unmeasured"].as_str().unwrap().contains("signal 9"), "{vk}");
    assert!(!killed.to_string().contains(marker), "raw stderr leaked into signal reply: {killed}");

    let over = crate::settings::MAX_WIRE_FRAME_BYTES as usize + 64;
    let oversize = run(&format!("head -c {over} /dev/zero | tr '\\0' 'x'"));
    let vo: serde_json::Value = serde_json::from_str(oversize["lines"][0].as_str().unwrap()).unwrap();
    assert!(vo["unmeasured"].as_str().unwrap().contains("exceeded frame limit"), "{vo}");
}

#[test]
fn export_check_worker_only_accepts_parsed_checks() {
    let check = |args: &[&str]| fleetd_release::duty::is_export_check(
        &args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert!(check(&["export", "HEAD", "--check"]));
    assert!(check(&["export", "HEAD", "--check", "--all-tracked", "--names-file", "fixture"]));
    assert!(check(&["export", "HEAD", "--check", "--to", "target"]));
    assert!(!check(&["export", "HEAD", "--to", "target"]));
    assert!(!check(&["export", "HEAD", "--dry-run", "--check"]));
    assert!(!check(&["export", "HEAD", "--check", "--unknown"]));
    assert!(!check(&["export", "follow", "run"]));
}

static CURRENT_TEST_N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "fleetd-tick-{tag}-{}-{}",
        std::process::id(),
        CURRENT_TEST_N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).expect("temp dir");
    d
}

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

struct RecordingHost {
    calls: Vec<Vec<String>>,
}

impl fleetd_release::release_follower::Host for RecordingHost {
    fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
        self.calls.push(argv.to_vec());
        if argv.iter().any(|a| a == "probe-cases") { return (0, fleetd_release::release_follower::probe_cases_json()); }
        if argv.iter().any(|a| a == "hook-certify") {
            let deny = argv.last().is_some_and(|e| e.contains("hook-probe-x"));
            return (
                0,
                if deny {
                    "{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\"}}".to_owned()
                } else {
                    String::new()
                },
            );
        }
        (0, String::new())
    }
    fn sleep(&mut self, _secs: u64) {}
    fleetd_release::front_process!(none);
}

/// The table names each pass at most once: `run_with_io` resolves a name with `.find()` (first match wins), so a duplicate row silently shadows its twin.
#[test]
fn the_tick_table_names_each_pass_at_most_once() {
    let mut rows_per_name: BTreeMap<&str, usize> = BTreeMap::new();
    for t in TICKS {
        *rows_per_name.entry(t.name).or_insert(0) += 1;
    }
    let dup: Vec<(&str, usize)> = rows_per_name.iter().filter(|(_, &n)| n > 1).map(|(k, &n)| (*k, n)).collect();
    assert!(
        dup.is_empty(),
        "TICKS names a pass more than once ({dup:?}); run_with_io's .find() takes the first row, so a stale None \
         beside a live Some answers not_implemented for a pass the tree holds"
    );
}

// danger: release: a pass by hand puts a release live, and the unit's journal, which the public release reads as the record
// of what was live, still names the one before.
#[test]
fn only_the_followers_own_unit_runs_the_pass_that_deploys() {
    let own = format!("{}.service", fleetd_release::release_follower::unit_base(fleetd_release::release_follower::CHANNEL_DEFAULT));
    for (unit, runs) in [(None, false), (Some(own.replace("follow", "lag")), false), (Some(own.clone()), true)] {
        let global = temp_dir("follow-unit").join("_global");
        fs::create_dir_all(&global).unwrap();
        let mut s = super::follower_settings(&global, 1_700_000_000);
        s.enabled = false;
        s.watch.own_unit = unit.clone();
        let page = |_: &str, _: &str, _: &str| Err::<(), String>("no page here".into());
        let mut host = fleetd_release::release_follower::RealHost { timeout_s: 1, lag_page: &page };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = super::follow_pass(&s, &mut host, 1_700_000_000, &mut out, &mut err);
        let said = String::from_utf8_lossy(&err);
        assert_eq!(s.scratch.exists(), runs, "{unit:?}: {said}");
        assert_eq!((rc == 2, said.contains(&format!("systemctl --user start {own}"))), (!runs, !runs), "{unit:?}: {said}");
    }
}

#[test]
fn the_followers_call_for_the_probe_cases_is_answered_as_it_is_made() {
    let argv = fleetd_release::release_follower::probe_cases_argv("fleetd");
    assert_eq!(argv[1..3], ["tick".to_owned(), "release".to_owned()]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(super::release(&argv[3..], &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
    assert_eq!(String::from_utf8_lossy(&out).trim(), fleetd_release::release_follower::probe_cases_json());
}

#[test]
fn release_follow_current_refuses_unknown_subcommands_and_flags() {
    for by_hand in [&["follow", "--channel", "current"][..], &["follow", "run", "--channel", "current"]] {
        assert!(parse_follow_default(&words(by_hand)).unwrap_err().contains("runs in its unit"), "{by_hand:?}");
    }
    assert_eq!(
        parse_follow_default(&words(&["follow", "run", "--channel", "current", "--timer"])),
        Ok(FollowSubcmd::Run)
    );
    assert_eq!(
        parse_follow_default(&words(&["follow", "--channel", "current", "run", "--timer"])),
        Ok(FollowSubcmd::Run)
    );
    assert_eq!(
        parse_follow_default(&words(&["follow", "install", "--channel", "current"])),
        Ok(FollowSubcmd::Install)
    );
    assert_eq!(
        parse_follow_default(&words(&["follow", "--channel", "current", "install"])),
        Ok(FollowSubcmd::Install)
    );

    assert_eq!(
        parse_follow_default(&words(&["follow", "seat-config", "--channel", "current", "--state-root", "/estate"])),
        Ok(FollowSubcmd::SeatConfig)
    );
    assert!(parse_follow_default(&words(&["follow", "seat-config", "--channel", "current", "--timer"])).is_err());
    assert_eq!(
        parse_follow_default(&words(&["follow", "flip-units", "--channel", "current", "--state-root", "/estate"])),
        Ok(FollowSubcmd::FlipUnits)
    );
    assert!(parse_follow_default(&words(&["follow", "flip-units", "--channel", "current", "--timer"])).is_err());
    assert!(parse_follow_default(&words(&["follow", "run", "--channel", "current", "--state-root", "/estate"])).is_err());

    let ch = fleetd_release::release_follower::CHANNEL_DEFAULT;
    let with = |word: &[&str]| {
        let mut v = words(word);
        v.extend(words(&["--channel", ch, "--json"]));
        v
    };
    assert_eq!(parse_follow_default(&with(&["follow", "status"])), Ok(FollowSubcmd::Status));
    for bad in [with(&["follow", "lag"]), with(&["follow", "units"]), with(&["follow"])] {
        let said = parse_follow_default(&bad).unwrap_err();
        assert!(said.contains("`fab release follow status --json`"), "{bad:?}: {said}");
    }

    // main's --break-glass (merged with this parser): its words parse as Run; parse_release_argv validates them there.
    assert_eq!(
        parse_follow_default(&words(&["follow", "--channel", "current", "--break-glass", "abc", "--actor", "a", "--reason", "r"])),
        Ok(FollowSubcmd::Run)
    );
    assert!(parse_follow_default(&words(&["follow", "install", "--channel", "current", "--break-glass", "abc"])).is_err());
    assert!(parse_follow_default(&words(&["follow", "--channel", "current", "--actor", "a"])).is_err());

    let t = temp_dir("current-subcmd");
    let global = t.join("_global");
    fs::create_dir_all(&global).expect("global dir");
    for bad in [
        words(&["follow", "--help", "--channel", "current"]),
        words(&["follow", "install", "--channel", "current", "--timer"]),
        words(&["follow", "run", "--dry-run", "--channel", "current"]),
        words(&["follow", "status", "--channel", "current", "--timer"]),
        words(&["follow", "status", "extra", "--channel", "current"]),
    ] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let rc = run_release_follower(&global, &bad, 1_700_000_000, &mut out, &mut err);
        assert_eq!(rc, 2, "must refuse {bad:?}, stderr={}", String::from_utf8_lossy(&err));
        assert!(out.is_empty(), "refused {bad:?} must write nothing to stdout");
        let stderr = String::from_utf8_lossy(&err);
        assert!(stderr.contains("usage:"), "refused {bad:?} must show usage, got {stderr}");
        assert!(
            !global.join(".state/release-follow-current").exists(),
            "refused {bad:?} must not create scratch dir"
        );
    }
    assert!(follow_status(&global).get("release_lag").is_some());
    let _ = fs::remove_dir_all(&t);
}

/// An estate for the row verbs over a real repository: main's newest commit is live. -> (its root, the fleet global, the settings, live)
fn row_estate(name: &str) -> (std::path::PathBuf, std::path::PathBuf, fleetd_release::release_follower::ReleaseFollowerSettings, String) {
    let root = temp_dir(name);
    let global = root.join("_global");
    fs::create_dir_all(&global).unwrap();
    let repo = root.join("main");
    fs::create_dir_all(&repo).unwrap();
    let git_ = |ws: &[&str]| assert!(std::process::Command::new("git").args(ws).current_dir(&repo).status().unwrap().success());
    git_(&["init", "-q", "."]);
    git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "live"]);
    let live = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_owned();
    git_(&["update-ref", "refs/remotes/origin/main", &live]);
    let mut s = super::follower_settings(&global, 1_700_000_000);
    s.unit_dir = global.join("systemd/user");
    (s.repo, s.hook_homes, s.enabled) = (repo.clone(), Some(global.clone()), false);
    std::fs::write(global.join("settings.json"), "{\"release.watch\": \"none\"}").unwrap();
    fs::create_dir_all(&s.estate_root).unwrap();
    let drop_in = s.unit_dir.join(format!("{}.d", s.front_unit)).join("30-front.conf");
    fs::create_dir_all(drop_in.parent().unwrap()).unwrap();
    fs::write(&drop_in, format!("[Service]\nExecStart=\nExecStart={}/releases/{}/bin/fleetd\n", s.estate_root.display(), live)).unwrap();
    (root, global, s, live)
}

/// danger: release: a sound release is undone by a word whose writer did not know that it does that.
#[test]
fn a_row_for_the_release_being_switched_is_written_only_when_its_taking_back_is_said() {
    const NOW: u64 = 1_700_000_000;
    let (root, global, s, live) = row_estate("row-trial");
    let git_ = |ws: &[&str]| { let out = std::process::Command::new("git").args(ws).current_dir(&s.repo).output().unwrap(); assert!(out.status.success(), "{out:?}"); String::from_utf8_lossy(&out.stdout).trim().to_owned() };
    let commit = |what: &str| { git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", what]); git_(&["rev-parse", "HEAD"]) };
    let (under, asked, other) = (commit("under it"), commit("asked for by name"), commit("another"));
    git_(&["update-ref", "refs/remotes/origin/main", &other]);
    let intent = serde_json::json!({"ts": NOW - 200, "phase": "intent", "sha": asked, "actor": "an-asker", "reason": "the one switch", "ttl_secs": 7200, "expires_at": NOW + 7000});
    fs::write(fleetd_release::release_follower::breakglass_ledger(&s), format!("{intent}\n")).unwrap();
    let page = |_: &str, _: &str, _: &str| Err::<(), String>("no page here".into());
    let mut host = fleetd_release::release_follower::RealHost { timeout_s: 30, lag_page: &page };
    let mut row = |sha: &str, more: &[&str]| {
        let argv = words(&[&["follow", "not-without", sha, "--actor", "a-seat", "--reason", "nothing newer goes live"][..], more].concat());
        let said = super::follow_rows(&global, &s, &mut host, &argv, NOW).unwrap();
        let stands: Vec<_> = fleetd_release::release_follow_rows::standing(&s).unwrap().into_iter().filter_map(|r| r.bad).collect();
        for bad in &stands { fs::remove_file(s.estate_root.join(format!("not-without/{bad}.json"))).unwrap(); }
        (said, stands)
    };
    let zone = fleetd_infra::time::Zone::local();
    // Asked for and not switched to yet, then on trial.
    for since in [NOW - 200, NOW - 100] {
        if since == NOW - 100 {
            let trial = serde_json::json!({"from": live, "to": asked, "at": since, "prior_drop_in": [], "prior_drop_in_mode": 420, "prior_image": "", "before": {"pid": 1, "start_ticks": 1, "boot_id": "b", "restarts": 0}, "phase": "prepared"});
            fs::write(s.estate_root.join("follow-activation.json"), trial.to_string()).unwrap();
        }
        let says = format!("THIS TAKES BACK {}, which is being switched since {} {}, asked by an-asker", &asked[..12], zone.clock_12h(since as i64), zone.abbr_at(since as i64));
        // The release goes back for a commit that it brings, as for itself.
        for (bad, more) in [(&asked, &[][..]), (&asked, &["--take-back", &other]), (&under, &[]), (&under, &["--cure", &other])] {
            let (said, stands) = row(bad, more);
            assert!(stands.is_empty() && said.as_ref().is_err_and(|why| why.contains(&says) && why.contains(&format!("--take-back {}", &asked[..12]))), "{said:?} {stands:?}");
        }
        for bad in [&asked, &under] { assert_eq!(row(&bad[..12], &["--take-back", &asked[..12].to_uppercase()]).1, std::slice::from_ref(bad), "said, and written"); }
        assert_eq!(row(&under, &["--cure", &asked]).1, std::slice::from_ref(&under), "the release holds the cure and stays");
        assert_eq!(row(&other, &[]).1, std::slice::from_ref(&other), "a row for any other commit needs no second word");
    }
    let _ = fs::remove_dir_all(&root);
}

/// The product's own arm: `fleetd tick release follow not-without BAD --ttl SECS`, measured through the flag itself.
#[test]
fn a_ttl_wish_over_the_most_a_row_may_ask_for_is_cut_and_says_so() {
    let (root, global, s, live) = row_estate("ttl-cut");
    let page = |_: &str, _: &str, _: &str| Err::<(), String>("no page here".into());
    let mut host = fleetd_release::release_follower::RealHost { timeout_s: 30, lag_page: &page };
    let most = 259_200;
    let argv = words(&["follow", "not-without", &live, "--actor", "a-seat", "--reason", "it holds back", "--ttl", &format!("{}", most + 1)]);
    let said = super::follow_rows(&global, &s, &mut host, &argv, 1_700_000_000).unwrap().expect("recorded");
    assert!(said.contains(&format!("cut to {most} s")), "the cut must be said, got {said}");
    let rows = fleetd_release::release_follow_rows::standing(&s).unwrap();
    assert_eq!(rows.len(), 1, "one row must stand, got {rows:?}");
    assert_eq!(rows[0].until, 1_700_000_000 + most, "the row must end at the most, not at the wish");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn release_follow_current_lag_reaches_the_joined_inbox_once_without_a_seat() {
    use fleetd_chat::{deliverable, pending, store::{dm_room, ChatStore}};
    let global = temp_dir("lag-inbox");
    let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let chat = root.join(crate::settings::Settings::load(&global).unwrap().chat_dir);
    fs::create_dir_all(&chat).unwrap();
    let store = ChatStore::new(&chat, &root);
    let seat = "fixture-lead";
    let room = dm_room(seat);
    let key = "release-lag/abcdef123456-1234";
    let text = fleetd_release::releaselag::render_page(key, seat, "31 commits behind");
    use fleetd_release::release_follower::{Host, RealHost};
    let lag_page = |to: &str, text: &str, key: &str| super::release_lag_page(&global, &root, to, text, key);
    let mut host = RealHost { timeout_s: 120, lag_page: &lag_page };
    let mut send = |body: &str| host.page_lag(seat, body, key);
    let roster = chat.join(".roster.json");
    for bad in ["not json", "{}", r#"{"another":{}}"#, r#"{"fixture-lead":{},"Fixture-Lead":{}}"#] {
        fs::write(&roster, bad).unwrap();
        assert!(send(&text).unwrap_err().contains("recipient UNKNOWN"));
    }
    fs::write(&roster, r#"{"fixture-lead":{}}"#).unwrap();
    assert!(send("plain speech").is_err());
    assert!(send(&fleetd_release::releaselag::render_page(key, "another", "stale")).is_err());
    assert!(!store.room_path(&room).exists());
    send(&text).unwrap();
    send(&text).unwrap();
    assert!(send(&fleetd_release::releaselag::render_page(key, seat, "changed")).is_err());
    let rows = fleetd_chat::read::read_room_all(&store, &room).unwrap();
    assert_eq!(rows.len(), 1);
    let doc = serde_json::to_value(&rows[0]).unwrap();
    let row = doc.as_object().unwrap();
    assert!(deliverable::deliverable(&store.settings(), row, seat, &room, &Default::default(), false, true), "not a beacon wake: {doc}");
    assert!(pending::is_ask(row, &[seat.into()]), "not an obligation: {doc}");
    assert_eq!(row["dm"], seat);
    assert_eq!(row["text"], text);
    assert!(!pending::is_ask(row, &["another".into()]));
    let _ = fs::remove_dir_all(global);
}

/// `status` reads the follower's record and runs no tick: it writes nothing.
fn follow_status(global: &Path) -> serde_json::Value {
    let mut last = serde_json::Value::Null;
    for status in [words(&["follow", "status", "--channel", "current"]), words(&["follow", "--channel", "current", "status"])] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_release_follower(global, &status, 1_700_000_000, &mut out, &mut err);
        assert_eq!(rc, 0, "status {status:?}: {}", String::from_utf8_lossy(&err));
        let doc: serde_json::Value = serde_json::from_slice(&out).expect("status prints JSON");
        assert_eq!(doc["channel"], "current");
        assert!(doc.get("release_lag").is_some() && doc.get("lag_settings").is_some(), "{doc}");
        assert!(!global.join(".state/release-follow-current").exists(), "status must not create the scratch dir");
        last = doc;
    }
    last
}

/// Both settings that name a seat ship empty: the follower's pages go to the lead the land service resolves from the
/// project's roster, and the inbox takes one. An estate with no lead says on /health that a page reached nobody.
#[test]
fn the_followers_pages_go_to_the_rosters_lead_when_no_setting_names_one() {
    let t = temp_dir("follow-page-seat");
    let (global, repo) = (t.join("_global"), t.join("repo"));
    let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let put = |path: &Path, doc: serde_json::Value| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, doc.to_string()).unwrap();
    };
    fs::create_dir_all(&repo).unwrap();
    put(&global.join("settings.json"), serde_json::json!({"release.follow.repo": repo}));
    put(&global.join("registry.json"), serde_json::json!({"projects": {"product": {"path": repo}}}));
    let roster = root.join("chat/.roster.json");
    let seats = |doc: serde_json::Value| {
        put(&roster, doc);
        let doc = follow_status(&global);
        (doc["page_seat"].as_str().unwrap().to_owned(), doc["lag_settings"]["seat"].as_str().unwrap().to_owned())
    };
    assert_eq!(seats(serde_json::json!({"worker": {"project": "product", "role": "builder"}})), (String::new(), String::new()), "no lead is invented");
    let both = "roster-lead".to_owned();
    assert_eq!(seats(serde_json::json!({"roster-lead": {"project": "product", "role": "lead"}})), (both.clone(), both.clone()));
    // The seat that holds the release takes both while it is on the roster and not at rest; then the lead does.
    put(&global.join("settings.json"), serde_json::json!({"release.follow.repo": repo, "incidents.board_owners": ["layer:release=holder"]}));
    let lead_row = serde_json::json!({"project": "product", "role": "lead"});
    assert_eq!(seats(serde_json::json!({"roster-lead": lead_row, "holder": {}})), ("holder".to_owned(), "holder".to_owned()));
    assert_eq!(seats(serde_json::json!({"roster-lead": lead_row})), (both.clone(), both.clone()));
    assert!(follow_status(&global)["lag_settings"]["why"].as_str().unwrap().contains("holds layer:live is gone"));
    let key = "release-not-judged/abcdef123456";
    super::release_lag_page(&global, &root, &both, &fleetd_release::releaselag::render_page(key, &both, "no canary judged it"), key).expect("the lead's inbox takes the page");

    use fleetd_console::health::FrontHealth;
    let meter = crate::meter::Meter::default();
    meter.bind_attempts(std::sync::Weak::new(), global.clone());
    assert!(meter.faults().is_empty(), "{:?}", meter.faults());
    put(&fleetd_release::release_follower::estate_root(&global).join("follow-state.json"),
        serde_json::json!({"owed_pages": {"release-not-judged/abc": {"body": "b", "since": 1, "why": "no active lead"}}}));
    assert_eq!(meter.faults(), vec!["release page release-not-judged/abc reached nobody: no active lead".to_owned()]);
    let _ = fs::remove_dir_all(&t);
}

#[test]
fn release_follow_current_lag_only_dispatches_the_exact_timer_argv() {
    let args = words(&["follow", "lag", "--channel", "current", "--timer"]);
    assert_eq!(parse_follow_default(&args), Ok(FollowSubcmd::Lag));
    for bad in [
        words(&["follow", "lag", "--timer"]),
        words(&["follow", "lag", "--channel", "prior", "--timer"]),
        words(&["follow", "lag", "--channel", "current"]),
        words(&["follow", "lag", "--timer", "--channel", "current"]),
        words(&["follow", "lag", "--channel", "current", "--timer", "--timer"]),
        words(&["follow", "lag", "--channel", "current", "--channel", "current", "--timer"]),
        words(&["follow", "lag", "--channel", "current", "--timer", "--break-glass", "abc"]),
        words(&["follow", "lag", "--channel", "current", "--timer", "run"]),
        words(&["follow", "lag", "install", "--channel", "current"]),
    ] {
        assert!(parse_follow_default(&bad).is_err(), "must refuse {bad:?}");
    }

    let global = temp_dir("current-lag");
    let estate = fleetd_release::release_follower::estate_root(&global);
    assert!(estate.starts_with(&global));
    fs::create_dir_all(&estate).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(run_release_follower(&global, &args, 1_700_000_000, &mut out, &mut err), 1);
    assert!(String::from_utf8_lossy(&err).contains("the release follower has left no record of a tick"), "{}", String::from_utf8_lossy(&err));
    assert!(out.is_empty());
    err.clear();
    fs::write(estate.join("follow-state.json"), "not json").unwrap();
    assert_eq!(run_release_follower(&global, &args, 1_700_000_300, &mut out, &mut err), 1);
    assert!(String::from_utf8_lossy(&err).contains("parse"));
    assert!(out.is_empty());
    assert!(!global.join(".state/release-follow-current").exists());
    assert!(!estate.join("follow.lock").exists());
    let _ = fs::remove_dir_all(&global);
}

#[test]
fn release_follow_current_install_enforces_guard_estate_and_40_hex_sha() {
    let t = temp_dir("current-install");
    let prior = t.join("estate");
    let current = prior.join("current");
    let units = t.join("units");
    let sha = "1e61765747e6a6f0baecb4119ae67ea6a3516974";
    fs::create_dir_all(prior.join("releases/priorsha")).expect("prior");
    std::os::unix::fs::symlink("releases/priorsha", prior.join("current")).expect("current");
    std::os::unix::fs::symlink("releases/priorsha", prior.join("front")).expect("front");
    let valid_release = current.join("releases").join(sha);
    fs::create_dir_all(valid_release.join("bin")).expect("current bin");
    fs::create_dir_all(valid_release.join("entry-points")).expect("entry-points");
    for bin in ["bin/fleetc", "bin/fabclient", "bin/fabc-client"] {
        fs::write(valid_release.join(bin), b"elf").expect("write bin");
        fs::set_permissions(valid_release.join(bin), fs::Permissions::from_mode(0o755)).expect("chmod bin");
    }
    fs::write(valid_release.join("routes-client.json"), b"{}").expect("routes-client");
    for name in ["fleet", "lab", "fab"] {
        std::os::unix::fs::symlink("../bin/fleetc", valid_release.join("entry-points").join(name)).expect("entry");
    }
    fs::create_dir_all(units.join("fleet-fleetd-current.service.d")).expect("units");
    fs::write(
        units.join("fleet-fleetd-current.service.d/30-front.conf"),
        format!("[Service]\nExecStart=\nExecStart=/usr/bin/env -u FLEET_RULES_DIR {}/bin/fleetd\n", valid_release.display()),
    )
    .expect("drop-in");
    let base_settings = fleetd_release::release_follower::ReleaseFollowerSettings {
        enabled: true,
        estate_root: current.clone(),
        repo: t.join("repo"),
        front_unit: "fleet-fleetd-current.service".into(),
        channel: fleetd_release::release_follower::CHANNEL_DEFAULT.into(),
        unit_dir: units.clone(),
        route_unit_global: None,
        scratch: t.join("scratch"),
        min_behind: 1,
        quiet_s: 1100,
        min_interval_s: 1800,
        flip_at_behind: 50,
        quiet_start: String::new(),
        quiet_end: String::new(),
        canary_s: 300,
        land_settings: t.join("land/fleet.json"),
        breakglass_ttl_s: 7200,
        client_root: t.join("clients"),
        hub_bin_dir: t.join("bin"),
        hub_bin_names: vec!["fleet".into(), "lab".into(), "fab".into()],
        hook_sock: t.join("front.sock"),
        front_state_root: t.join("front-state"),
        watch: fleetd_release::release_follow_watch::WatchSettings::off(),
        prebuild_during_watch: true,
        listed_reach_s: 0, stop_reds: 0, stop_new_reds: 0, stop_reds_heads: 0,
        build_min_cores: fleetd_release::release_follower::BUILD_MIN_CORES_DEFAULT,
        build_strict: fleetd_release::release_follower::BUILD_STRICT_DEFAULT.to_owned(),
        build_priority: fleetd_release::release_follower::BUILD_PRIORITY_DEFAULT.to_owned(),
        build_avoid_hosts: String::new(),
        build_min_core_speed: fleetd_release::release_follower::BUILD_MIN_CORE_SPEED_DEFAULT,
        lag: fleetd_release::release_follower::LagPage::default(),
        hook_homes: None,
        page_seat: String::new(),
        project_room: String::new(),
        cost_cleanroom: false,
        hold_rehearsal_s: 0,
        ready_every_s: 0,
        outputs: fleetd_release::release_follow_outputs::OutputsSettings::off(),
        release_proof_per_day: 0,
        fab_home: None,
    };

    let mut prior_settings = base_settings.clone();
    prior_settings.estate_root = prior.clone();
    let mut host = RecordingHost { calls: Vec::new() };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let rc = install_release_follower(&prior_settings, &valid_release, &mut host, &mut out, &mut err);
    assert_eq!(rc, 1, "prior estate must be refused");
    assert!(String::from_utf8_lossy(&err).contains("legacy release estate"));
    assert!(host.calls.is_empty(), "refused install must not call systemctl");
    assert!(!units.join("fleet-release-follow.service").exists());
    assert!(fs::symlink_metadata(prior.join("live")).is_err());

    // 2. Non-40-hex release dir is refused before writing units, calling systemctl, or pointing live.
    for bad_rel in [
        t.join("target"),
        current.join("releases/1e61765747e6a6f0baecb4119ae67ea6a351697"),
        current.join("releases/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
    ] {
        let mut host = RecordingHost { calls: Vec::new() };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = install_release_follower(&base_settings, &bad_rel, &mut host, &mut out, &mut err);
        assert_eq!(rc, 1, "non-40-hex {} must be refused", bad_rel.display());
        assert!(String::from_utf8_lossy(&err).contains("names no release"));
        assert!(host.calls.is_empty(), "refused install must not call systemctl");
        assert!(!units.join("fleet-release-follow.service").exists());
        assert!(fs::symlink_metadata(current.join("live")).is_err());
    }

    let mut host = RecordingHost { calls: Vec::new() };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let rc = install_release_follower(&base_settings, &valid_release, &mut host, &mut out, &mut err);
    assert_eq!(rc, 0, "valid install failed: {}", String::from_utf8_lossy(&err));
    assert!(String::from_utf8_lossy(&out).contains(&format!("live -> {}", &sha[..12])));
    let sysctl: Vec<_> = host
        .calls
        .iter()
        .filter(|c| c.first().map(String::as_str) == Some("systemctl"))
        .collect();
    assert_eq!(sysctl.len(), 3, "expected daemon-reload, enable --now of the timers and enable of the services: {:?}", host.calls);
    assert!(units.join("fleet-release-follow.service").exists());
    assert!(units.join("fleet-release-follow.timer").exists());
    assert_eq!(fs::read_link(current.join("live")).expect("live link"), PathBuf::from(format!("releases/{sha}")));
    let _ = fs::remove_dir_all(&t);
}

/// A day over zero is now one reading list of what grew; a day under zero is none.
#[test]
fn a_day_of_test_growth_is_a_reading_list_and_a_day_under_zero_none() {
    let day = |b: i64| serde_json::json!({"units": [
        {"unit": "a", "day_bytes": 30000, "grew": [{"file": "a/t.rs", "delta_bytes": 9000}]},
        {"unit": "b", "day_bytes": b, "grew": [{"file": "b/t.rs", "delta_bytes": 20000}]},
    ]});
    let files: Vec<String> = super::testsize_reading(&day(100)).into_iter().map(|f| f.0).collect();
    assert_eq!(files, ["b/t.rs", "a/t.rs"]);
    assert!(super::testsize_reading(&day(-40000)).is_empty());
    let log = "@a1 land one\n\n9\t1\trust/crates/a/src/x.rs\n5\t0\tdocs/y.md\n-\t-\tdocs/z.png\n@b2 land two\n\n3\t4\trust/crates/a/tests/x.rs\n900\t0\trust/vendor/v.rs\n@c3 land three\n\n2\t0\trust/crates/a/src/x.rs\n";
    let said = super::testsize_folder(log).unwrap();
    assert!(said.contains("rust/crates/a, +9 lines net") && said.ends_with("\n  +8 lines  a1 land one\n  +2 lines  c3 land three"), "{said}");
    assert_eq!(super::testsize_folder("@a1 land one\n\n1\t4\ta/x.rs\n"), None, "a day that shrank names nobody");
}
