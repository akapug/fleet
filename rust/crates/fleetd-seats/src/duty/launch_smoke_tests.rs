
use super::*;
use crate::host::{Draft, HostError, Pane, PaneHost, Start};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A pane host that records placement and start requests without holding a pane.
#[derive(Clone, Default)]
struct Recorder { places: Arc<AtomicU64>, starts: Arc<Mutex<Vec<Start>>> }
impl PaneHost for Recorder {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn place(&self, _: &Start, _: Option<&str>, _: Option<&str>) -> Result<Option<String>, HostError> {
        self.places.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }
    fn start(&self, start: &Start) -> Result<String, HostError> {
        let mut all = self.starts.lock().unwrap();
        all.push(start.clone());
        Ok(format!("term_{}", all.len()))
    }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
    fn draft(&self, _: &str) -> Option<Draft> { None }
    fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> { Ok(()) }
}

struct NoRoster;
impl fleetd_infra::duty::Roster for NoRoster {
    fn known(&self, _: &str) -> Option<bool> { Some(false) }
}

const PROFILE: &str = "abbbbef4-5209-47b3-984f-85aad30fe47f";
const CLAUDE_MD: &str = "@~/.claude/CLAUDE.md\n";

struct Estate { user: PathBuf, global: PathBuf, profile: PathBuf, wt: PathBuf, claude: PathBuf, duty: SeatsDuty, host: Recorder }

impl Drop for Estate {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.user); }
}

fn trust(home: &Path, wt: &Path) {
    let doc = json!({"projects": {wt.to_string_lossy(): {"hasTrustDialogAccepted": true}}});
    fs::write(home.join(".claude.json"), doc.to_string()).unwrap();
}

// The recorder never runs this; only its existence and mode are inputs to launch preparation.
fn stub_agent(path: &Path) {
    fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Estate {
    fn new(culture: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!("fleetd-launch-smoke-{culture}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::DirBuilder::new().mode(0o700).create(&raw).unwrap();
        let user = fs::canonicalize(&raw).unwrap();
        let claude = user.join("claude");
        stub_agent(&claude);
        let fleet_home = user.join(".fleet");
        let global = fleet_home.join("_global");
        let state = global.join("fleetd-front");
        let hub = global.join("skills-hub");
        let wt = user.join("dev/wt");
        let profile = user.join(".config/orca/claude-profiles").join(PROFILE).join("home");
        let codex = global.join("seats/codex");
        let devin_cli = global.join("seats/vendor-devin-a/devin-cli");
        let agy = fleet_home.join("agy-homes/acct2");
        for d in [state.join("seats"), state.join("run"), global.join(".state/seat-archive"), hub.join("probe"), wt.clone(), profile.clone(),
                  user.join(".claude"), codex.join("claude"), devin_cli.join("config"), agy.join(".config"), agy.join(".gemini"), user.join("proc")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(hub.join("probe/SKILL.md"), "---\nname: probe\n---\n").unwrap();
        // ~/.claude/skills -> the hub; the profile home's skills -> ~/.claude/skills; fleet-claude-home -> the profile home.
        symlink(&hub, user.join(".claude/skills")).unwrap();
        symlink(user.join(".claude/skills"), profile.join("skills")).unwrap();
        symlink(&profile, fleet_home.join("fleet-claude-home")).unwrap();
        fs::write(profile.join("CLAUDE.md"), CLAUDE_MD).unwrap();
        trust(&profile, &wt);
        symlink(&hub, codex.join("claude/skills")).unwrap();
        fs::write(codex.join("claude/CLAUDE.md"), CLAUDE_MD).unwrap();
        fs::write(codex.join("config.yaml"), "host: 127.0.0.1\nport: 48317\n").unwrap();
        trust(&codex.join("claude"), &wt);
        // The cultures: the hub's arc (guides for codex and devin only) and the core's plain (no manifest, no guides).
        let cultures = global.join("cultures");
        fs::create_dir_all(cultures.join("arc/seat-guides")).unwrap();
        fs::write(cultures.join("arc/culture.json"), r#"{"name": "arc", "carries": {"rules": "rules.md", "seat_guides": "seat-guides"}}"#).unwrap();
        fs::write(cultures.join("arc/seat-guides/codex.md"), "# codex guide\n\n- smoke line codex\n").unwrap();
        fs::write(cultures.join("arc/seat-guides/devin.md"), "# devin guide\n\n- smoke line devin\n").unwrap();
        fs::create_dir_all(cultures.join("plain")).unwrap();
        fs::write(cultures.join("plain/rules.md"), "# plain\n").unwrap();
        fs::write(global.join("settings.json"), json!({"fleet.culture": culture,
            "ram.work_tmp": ""}).to_string()).unwrap();

        let (w, dcfg, acfg) = (wt.to_string_lossy().into_owned(), devin_cli.join("config"), agy.join(".config"));
        let seats = [
            ("demo-expert", json!({"harness": "claude-native", "claude_exe": claude.to_string_lossy(), "config_home": fleet_home.join("fleet-claude-home").to_string_lossy()})),
            ("codex", json!({"harness": "claude-proxy", "family": "codex", "directory": codex.to_string_lossy(), "config_home": codex.join("claude").to_string_lossy()})),
            ("vendor-devin-a", json!({"harness": "vendor-cli", "family": "vendor-devin-a", "config_home": dcfg.to_string_lossy(),
                "agent_cmd": format!("env XDG_DATA_HOME={} XDG_CONFIG_HOME={} devin --config {}/config.json --permission-mode dangerous", devin_cli.display(), dcfg.display(), dcfg.display())})),
            ("vendor-agy-a", json!({"harness": "vendor-cli", "family": "gemini-agy", "config_home": acfg.to_string_lossy(),
                "agent_cmd": format!("env HOME={} XDG_CONFIG_HOME={} AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy --dangerously-skip-permissions --model gemini-4-neon-medium", agy.display(), acfg.display())})),
        ];
        let census = crate::census::Census::default();
        let mut duty = SeatsDuty::new(&global, &state, None).with_runtime(user.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
        duty.timings.start_confirm_s = Some(0.0);
        duty.timings.blocking_prompt_watch_s = Some(0.0);
        let host = Recorder::default();
        let built = host.clone();
        duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
        let register = duty.register();
        for (seat, mut rec) in seats {
            for (k, v) in [("v", json!(2)), ("seat", json!(seat)), ("worktree", json!(w)), ("pane_host", json!("orca"))] {
                rec[k] = v;
            }
            record::put_map(&register, seat, rec.as_object_mut().unwrap()).unwrap();
        }
        Estate { user, global, profile, wt, claude, duty, host }
    }

    fn start(&self, seat: &str) -> (i64, String) { self.words(&["seat", "start", seat, "--no-first-turn"]) }

    fn words(&self, words: &[&str]) -> (i64, String) {
        let ans = self.answer(words);
        let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
            .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap_or(-1), text)
    }

    /// The whole answer of one `fleetd` call, for a verb whose reply is not lines and notes alone (a launch's exec spec).
    fn answer(&self, words: &[&str]) -> Value {
        let req = json!({"op": WORDS_OP, "words": words});
        let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        self.duty.call(&call).expect("SeatsDuty::call answered")
    }

    /// `fleet launch` is duty 1's verb, served by this duty's own `launch` method (fleetd-front duty.rs routes it), so the
    /// test asks that door directly.
    fn front_launch(&self, words: &[&str]) -> Value {
        let all: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
        let req = json!({"op": WORDS_OP, "words": words});
        let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        self.duty.launch(&call, &all).expect("SeatsDuty::launch answered")
    }
}

/// Every family that renders config at launch starts, under the hub's culture and under the core's plain one: the pane
/// host is asked for exactly one start per seat, in the seat's tree, on the line its record names. Every (culture, seat)
/// is tried and every miss is named, so one breaker never hides another.
#[test]
fn every_launch_rendering_family_starts_in_the_estate_layout() {
    let mut misses: Vec<String> = Vec::new();
    for culture in ["arc", "plain"] {
        let e = Estate::new(culture);
        let wanted: [(&str, &[&str]); 4] = [
            ("demo-expert", &["CLAUDE_CONFIG_DIR=", "claude"]),
            ("codex", &["CLAUDE_CONFIG_DIR=", "claude"]),
            ("vendor-devin-a", &["devin --config", "--permission-mode dangerous"]),
            ("vendor-agy-a", &["agy --dangerously-skip-permissions"]),
        ];
        for (seat, words) in wanted {
            let before = e.host.starts.lock().unwrap().len();
            let (rc, text) = e.start(seat);
            let starts = e.host.starts.lock().unwrap().clone();
            if rc != 0 || starts.len() != before + 1 {
                misses.push(format!("[{culture}] {seat} did not start (rc {rc}, {} start(s)): {text}", starts.len() - before));
                continue;
            }
            let got = &starts[before];
            if got.seat != seat || Path::new(&got.cwd) != e.wt.as_path() {
                misses.push(format!("[{culture}] {seat} started as {:?} in {:?}", got.seat, got.cwd));
            }
            for word in words.iter().filter(|w| !got.line.contains(**w)) {
                misses.push(format!("[{culture}] {seat}'s line does not run {word:?}: {}", got.line));
            }
        }
        // The linked home stays a link and its real CLAUDE.md keeps the owner's line; the guide lands where the culture says.
        let link = e.global.parent().unwrap().join("fleet-claude-home");
        if !fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) { misses.push(format!("[{culture}] fleet-claude-home is no longer a link")); }
        if !fs::read_to_string(e.profile.join("CLAUDE.md")).unwrap_or_default().starts_with(CLAUDE_MD) { misses.push(format!("[{culture}] the profile's CLAUDE.md lost its line")); }
        let codex_md = fs::read_to_string(e.global.join("seats/codex/claude/rules/fleet-seat-guide.md")).unwrap_or_default();
        let agents = e.global.join("seats/vendor-devin-a/devin-cli/config/devin/AGENTS.md");
        let has_guide = codex_md.contains(crate::guide::GUIDE_BEGIN) && codex_md.contains("smoke line codex");
        let devin_guide = fs::read_to_string(&agents).unwrap_or_default().contains("smoke line devin");
        match culture {
            "arc" if !has_guide || !devin_guide => misses.push(format!("[arc] guides not rendered: codex {has_guide}, vendor-devin-a {devin_guide}")),
            "plain" if codex_md.contains(crate::guide::GUIDE_BEGIN) || agents.parent().is_some_and(Path::exists) => {
                misses.push(format!("[plain] a guide block or an empty devin folder was written: {codex_md}"));
            }
            _ => {}
        }
    }
    assert!(misses.is_empty(), "launch smoke over the estate layout:\n{}", misses.join("\n"));
}


/// A start refuses a home whose entry is a link out of the home and of fleet's folders, before it writes anything
/// there, and says where the link leads and the way on.
// danger: refusal: a planted link would have the seat's config written to, and read from, a folder that is not the seat's
#[test]
fn a_start_refuses_a_home_whose_entry_links_out_of_fleets_folders() {
    // Each entry, and whether its link has something behind it.
    for (entry, there) in [("skills", true), ("agents", true), ("agents", false), ("settings.json", true), ("CLAUDE.md", true), (".claude.json", true)] {
        let e = Estate::new("arc");
        let (home, outside) = (e.global.join("seats/codex/claude"), e.user.join("elsewhere").join(entry));
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        if there && entry.contains('.') { fs::write(&outside, "{}").unwrap(); } else if there { fs::create_dir(&outside).unwrap(); }
        let link = home.join(entry);
        if fs::symlink_metadata(&link).is_ok() { fs::remove_file(&link).unwrap(); }
        symlink(&outside, &link).unwrap();
        let before = tree(&e.user.join("elsewhere"));
        let held = tree(&home);
        let (rc, text) = e.start("codex");
        assert_eq!((rc, e.host.starts.lock().unwrap().len()), (1, 0), "{entry} there={there}: {text}");
        for word in [link.to_str().unwrap(), outside.to_str().unwrap(), "or remove", "No session was started"] {
            assert!(text.contains(word), "{entry} there={there} does not say {word:?}: {text}");
        }
        assert!(tree(&e.user.join("elsewhere")) == before && tree(&home) == held, "{entry} there={there}: a refused start writes nothing");
    }
}

/// The hub's shared home links its `agents` into the user's own `~/.claude`, outside fleet's folders, on purpose: it starts.
#[test]
fn a_home_whose_agents_link_into_the_users_own_claude_folder_starts() {
    let e = Estate::new("arc");
    let users = e.user.join(".claude/agents");
    fs::create_dir(&users).unwrap();
    symlink(&users, e.profile.join("agents")).unwrap();
    let (rc, text) = e.start("demo-expert");
    assert_eq!((rc, e.host.starts.lock().unwrap().len()), (0, 1), "{text}");
}

#[test]
fn seed_keeps_the_import_when_the_old_guide_is_replaced() {
    let e = Estate::new("arc");
    let path = e.global.join("seats/codex/claude/CLAUDE.md");
    let old = crate::guide::with_guide("personal line\n", Some(CLAUDE_MD)).unwrap();
    fs::write(&path, old).unwrap();
    let (rc, text) = e.start("codex");
    assert_eq!(rc, 0, "{text}");
    let rendered = fs::read_to_string(&path).unwrap();
    assert!(rendered.starts_with("personal line\n") && rendered.contains(CLAUDE_MD), "missing permanent import: {rendered}");
    assert!(!rendered.contains(crate::guide::GUIDE_BEGIN), "the old block goes: {rendered}");
    assert!(fs::read_to_string(path.with_file_name("rules/fleet-seat-guide.md")).unwrap().contains("smoke line codex"));
    assert_eq!(e.start("codex").0, 0);
    assert_eq!(fs::read_to_string(path).unwrap(), rendered);
}

#[test]
fn seed_fills_an_existing_empty_lite_file_without_imports() {
    let e = Estate::new("arc");
    fs::write(e.global.join("settings.json"), json!({"fleet.culture":"arc", "ram.work_tmp":"",
        "seat.rules_imports_skip_families":["codex"]}).to_string()).unwrap();
    let path = e.global.join("seats/codex/claude/CLAUDE.md");
    fs::write(&path, "").unwrap();
    let (rc, text) = e.start("codex");
    assert_eq!(rc, 0, "{text}");
    assert_eq!(fs::read_to_string(path).unwrap(), format!("{}\n{}\n", crate::guide::RULES_HEADER_DEFAULT, crate::guide::RULES_FEEDBACK_DEFAULT));
}

#[test]
fn a_launch_seeds_the_seat_rules_file_once_and_keeps_the_seats_lines() {
    const IMPORT: &str = "@~/.claude/CLAUDE.md";
    let e = Estate::new("arc");
    let add = |seat: &str, home: &Path, own: Option<&str>| {
        fs::create_dir_all(home).unwrap();
        if let Some(text) = own { fs::write(home.join("CLAUDE.md"), text).unwrap(); }
        trust(home, &e.wt);
        let mut rec = json!({"v": 2, "seat": seat, "harness": "claude-native", "config_home": home.to_string_lossy(),
                              "worktree": e.wt.to_string_lossy(), "pane_host": "orca"});
        record::put_map(&e.duty.register(), seat, rec.as_object_mut().unwrap()).unwrap();
    };
    let fresh = e.global.join("seats/seed-fresh/claude");
    let kept = e.global.join("seats/seed-kept/claude");
    let owner = e.user.join(".claude");
    add("seed-fresh", &fresh, None);
    add("seed-kept", &kept, Some("my own line\n\nanother of mine\n"));
    add("seed-owner", &owner, None);
    for seat in ["seed-fresh", "seed-kept", "seed-owner"] {
        let (rc, text) = e.start(seat);
        assert_eq!(rc, 0, "{seat} did not start: {text}");
    }
    let md = |home: &Path| fs::read_to_string(home.join("CLAUDE.md")).unwrap_or_default();
    let fresh_md = md(&fresh);
    assert!(fresh_md.lines().any(|l| l == IMPORT), "a launch into an empty home seeds the owner's import:\n{fresh_md}");
    let header = crate::guide::RULES_HEADER_DEFAULT;
    let feedback = crate::guide::RULES_FEEDBACK_DEFAULT;
    assert_eq!(fresh_md, format!("{header}\n{feedback}\n{IMPORT}\n"), "the seed is the header, the feedback line, then each import");
    let kept_md = md(&kept);
    assert!(kept_md.starts_with("my own line\n\nanother of mine\n"), "the seat's own lines are kept in place:\n{kept_md}");
    assert!(kept_md.lines().any(|l| l == IMPORT) && kept_md.lines().any(|l| l == feedback), "a home lacking the import gains it:\n{kept_md}");
    assert!(!kept_md.contains(header), "a file that exists gets no header written into it:\n{kept_md}");
    assert!(!owner.join("CLAUDE.md").exists(), "the owner's own rules file, the import's target, is never seeded");

    // A second launch rewrites nothing: same bytes, same inode change time.
    let stamp = |home: &Path| { use std::os::unix::fs::MetadataExt; let m = fs::metadata(home.join("CLAUDE.md")).unwrap(); (m.ino(), m.ctime(), m.ctime_nsec()) };
    let before = (stamp(&fresh), stamp(&kept));
    for seat in ["seed-fresh", "seed-kept"] {
        let (rc, text) = e.start(seat);
        assert_eq!(rc, 0, "{seat} did not start again: {text}");
    }
    assert_eq!((md(&fresh), md(&kept)), (fresh_md, kept_md), "a second launch changes no byte");
    assert_eq!((stamp(&fresh), stamp(&kept)), before, "a second launch writes nothing");

    let s = Estate::new("arc");
    fs::write(s.global.join("settings.json"), json!({"fleet.culture": "arc", "ram.work_tmp": "",
        "seat.rules_imports_skip_families": ["claude"]}).to_string()).unwrap();
    let skip = s.global.join("seats/seed-skip/claude");
    fs::create_dir_all(&skip).unwrap();
    trust(&skip, &s.wt);
    let mut rec = json!({"v": 2, "seat": "seed-skip", "harness": "claude-native", "config_home": skip.to_string_lossy(),
                          "worktree": s.wt.to_string_lossy(), "pane_host": "orca"});
    record::put_map(&s.duty.register(), "seed-skip", rec.as_object_mut().unwrap()).unwrap();
    let (rc, text) = s.start("seed-skip");
    assert_eq!(rc, 0, "seed-skip did not start: {text}");
    assert_eq!(md(&skip), format!("{header}\n{feedback}\n"), "a skipped family is seeded without the import");
}

#[test]
fn a_start_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "demo-expert";
    for trusted in [false, true] {
        for verb in ["start", "resume"] {
            for dry in [false, true] {
                let e = Estate::new("arc");
                fs::create_dir_all(e.wt.join(".git")).unwrap();
                if !trusted { fs::write(e.profile.join(".claude.json"), r#"{"projects": {}}"#).unwrap(); }
                let register = e.duty.register();
                let mut rec = register.get_map(SEAT).unwrap().unwrap();
                rec.insert("session".into(), json!("11111111-2222-3333-4444-555555555555"));
                record::put_map(&register, SEAT, &mut rec).unwrap();
                let mut words = vec!["seat", verb, SEAT, "--no-first-turn"];
                if dry { words.push("--dry-run"); }
                let (rc, text) = e.words(&words);
                let case = format!("{verb} trusted={trusted} dry={dry}: {text}");
                if !trusted && !dry {
                    assert_eq!((rc, e.host.starts.lock().unwrap().len()), (1, 0), "plain start refuses before opening a pane: {case}");
                    assert!(text.contains("folder-trust page") && text.contains("trust"), "{case}");
                } else {
                    assert_eq!((rc, e.host.starts.lock().unwrap().len()), (0, usize::from(!dry)), "trusted or dry-run succeeds: {case}");
                    let words = format!("WARNING the target home does not trust the repository {}, so no trust is seeded: the seat's next start will \
stop at Claude Code's folder-trust page until someone answers it", e.wt.display());
                    assert_eq!(text.contains(&words), !trusted, "{case}");
                    assert_eq!(text.contains("trust"), !trusted, "{case}");
                }
                let doc: Value = serde_json::from_str(&fs::read_to_string(e.profile.join(".claude.json")).unwrap()).unwrap();
                assert_eq!(doc["projects"][e.wt.to_str().unwrap()]["hasTrustDialogAccepted"] == json!(true), trusted, "no trust is written: {case}");
            }
        }
    }
    let e = Estate::new("arc");
    let (rc, text) = e.start("vendor-devin-a");
    assert!(rc == 0 && !text.contains("WARNING"), "a vendor CLI meets no Claude page: {text}");
}

// danger: refusal: a start refused in front of the page the owner's own table answers; or one let into a folder nobody vouched for.
#[test]
fn a_start_goes_on_only_where_the_table_answers_the_folder_trust_page() {
    const SEAT: &str = "demo-expert";
    const OLD: &str = "Do you trust the files in this folder? => option: Yes, proceed";
    const QUICK: &str = "Quick safety check: Is this a project you created or one you trust? => option: Yes, I trust this folder";
    const FOLDER: &str = "Trust this folder? => option: Yes, I trust this folder";
    const REPOSITORY: &str = "Trust this repository? => option: Yes, I trust this repository";
    let owners = || json!(["Trust this repository?", OLD, QUICK, FOLDER]);
    let all = || json!([REPOSITORY, OLD, QUICK, FOLDER]);
    // The folder the seat starts in, made under the registered checkout's side: "main" is that checkout itself.
    for (case, rows, watch_s, registry, folder, goes_on) in [
        ("the table answers, a registered checkout", owners(), 1, "authored", "main", true),
        ("the table answers, a linked worktree its repository attests", all(), 1, "authored", "linked", true),
        ("the linked worktree's own page is named only", owners(), 1, "authored", "linked", false),
        ("a folder that only claims the repository", all(), 1, "authored", "claims", false),
        ("a clone inside the registered checkout", all(), 1, "authored", "nested", false),
        ("the table names the page only", json!(["Trust this repository?", "Do you trust the files in this folder?", "Quick safety check: Is this a project you created or one you trust?", "Trust this folder?"]), 1, "authored", "main", false),
        ("one heading is not answered", json!([OLD, QUICK]), 1, "authored", "main", false),
        ("a naming row stands before the answering one", json!(["Trust this folder?", OLD, QUICK, FOLDER]), 1, "authored", "main", false),
        ("a row picks the option that leaves", json!([OLD, QUICK, "Trust this folder? => option: No, exit"]), 1, "authored", "main", false),
        ("a row presses a bare Enter", json!([OLD, QUICK, "Trust this folder? => enter"]), 1, "authored", "main", false),
        ("the table does not read", json!({"Trust this folder?": "yes"}), 1, "authored", "main", false),
        ("the table is empty", json!([]), 1, "authored", "main", false),
        ("no start is watched", owners(), 0, "authored", "main", false),
        ("a folder no project registered", all(), 1, "none", "main", false),
        ("a repository the disk scan alone met", all(), 1, "scan", "main", false),
        ("a repository registered as external", all(), 1, "external", "main", false),
        ("a registry that does not read", all(), 1, "broken", "main", false),
        ("the home said no to the folder", all(), 1, "authored", "declined", false),
        ("the home said no to the main checkout itself", all(), 1, "authored", "main-no", false),
        ("the home said no to the linked worktree's repository", all(), 1, "authored", "linked-main-no", false),
        ("the home said no to the linked worktree of a repository it has no word on", all(), 1, "authored", "linked-no", false),
    ] {
        for verb in ["start", "resume"] {
            let mut e = Estate::new("arc");
            e.duty.timings.blocking_prompt_watch_s = Some(f64::from(watch_s));
            let case = format!("{verb}, {case}");
            let base = fs::canonicalize(&e.wt).unwrap();
            fs::create_dir_all(base.join(".git/worktrees/room")).unwrap();
            let cwd = match folder {
                "main" | "main-no" => base.clone(),
                "nested" => { fs::create_dir_all(base.join("vendor/got/.git")).unwrap(); base.join("vendor/got") }
                _ => {
                    let room = base.parent().unwrap().join("room");
                    fs::create_dir_all(&room).unwrap();
                    fs::write(room.join(".git"), format!("gitdir: {}/.git/worktrees/room\n", base.display())).unwrap();
                    if folder != "claims" {
                        fs::write(base.join(".git/worktrees/room/gitdir"), format!("{}/.git\n", room.display())).unwrap();
                        fs::write(base.join(".git/worktrees/room/commondir"), "../..\n").unwrap();
                    }
                    room
                }
            };
            let doc = match folder {
                "declined" => json!({"projects": {base.to_str().unwrap(): {"hasTrustDialogAccepted": true}, cwd.to_str().unwrap(): {"hasTrustDialogAccepted": false}}}),
                "main-no" | "linked-main-no" => json!({"projects": {base.to_str().unwrap(): {"hasTrustDialogAccepted": false}}}),
                "linked-no" => json!({"projects": {cwd.to_str().unwrap(): {"hasTrustDialogAccepted": false}}}),
                _ => json!({"projects": {}}),
            };
            fs::write(e.profile.join(".claude.json"), doc.to_string()).unwrap();
            let settings_at = e.global.join("settings.json");
            let mut settings: Value = serde_json::from_slice(&fs::read(&settings_at).unwrap()).unwrap();
            settings["seats.blocking_prompts"] = rows.clone();
            fs::write(&settings_at, settings.to_string()).unwrap();
            let entry = json!({"projects": {"acme": {"path": base}}}).to_string();
            fs::write(e.global.join("registry.json"), &entry).unwrap();
            let authored = match registry {
                "authored" => entry,
                "external" => json!({"projects": {"acme": {"path": base, "external": true}}}).to_string(),
                "broken" => "{".to_owned(),
                _ => json!({"projects": {}}).to_string(),
            };
            fs::write(e.global.join("registry-authored.json"), authored).unwrap();
            let register = e.duty.register();
            let mut rec = register.get_map(SEAT).unwrap().unwrap();
            rec.insert("session".into(), json!("11111111-2222-3333-4444-555555555555"));
            rec.insert("worktree".into(), json!(cwd));
            record::put_map(&register, SEAT, &mut rec).unwrap();

            let (rc, text) = e.words(&["seat", verb, SEAT, "--no-first-turn"]);
            assert_eq!((rc, e.host.starts.lock().unwrap().len()), if goes_on { (0, 1) } else { (1, 0) }, "{case}: {text}");
            assert_eq!(text.contains("folder-trust page there is answered by seats.blocking_prompts, for 1 s"), goes_on, "{case}: {text}");
            assert_eq!(text.contains("until someone answers it"), !goes_on, "{case}: {text}");
            let kept: Value = serde_json::from_slice(&fs::read(e.profile.join(".claude.json")).unwrap()).unwrap();
            assert_eq!(kept.get("projects"), doc.get("projects"), "{case}: no trust is seeded");
        }
    }
}

/// The words a start says for an untrusted folder, as the test above reads them: one wording from `StartTrust::warning`.
fn untrusted_words(wt: &Path) -> String {
    format!("WARNING the target home does not trust the repository {}, so no trust is seeded: the seat's next start will \
stop at Claude Code's folder-trust page until someone answers it", wt.display())
}

// danger: stuck: a plain start that knows its next page is Claude Code's trust page must refuse before opening a pane
#[test]
fn a_plain_start_that_knows_its_next_page_is_the_trust_page_refuses_before_opening_a_pane() {
    const SEAT: &str = "demo-expert";
    for verb in ["start", "resume"] {
        let e = Estate::new("arc");
        let trusted_parent = e.wt.parent().unwrap().to_path_buf();
        fs::create_dir_all(e.wt.join(".git")).unwrap();
        fs::write(
            e.profile.join(".claude.json"),
            json!({"projects": {trusted_parent.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        ).unwrap();
        let register = e.duty.register();
        let mut rec = register.get_map(SEAT).unwrap().unwrap();
        rec.insert("session".into(), json!("11111111-2222-3333-4444-555555555555"));
        record::put_map(&register, SEAT, &mut rec).unwrap();
        let (rc, text) = e.words(&["seat", verb, SEAT, "--no-first-turn"]);
        assert_eq!(rc, 1, "plain {verb} on untrusted repo must refuse: {text}");
        assert_eq!(e.host.starts.lock().unwrap().len(), 0, "no pane may be opened before trust refusal ({verb}): {text}");
        assert!(text.contains(trusted_parent.to_str().unwrap()), "refusal must name a trusted folder ({verb}): {text}");
    }
}

/// `fleet seat launch` execs the seat in the caller's shell, so its answer is an exec spec: the warning rides the answer's notes (printed before the exec, go/client/cmd/fleet/seat.go cliFinishEnd).
#[test]
fn seat_launch_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "demo-expert";
    for trusted in [false, true] {
        let e = Estate::new("arc");
        fs::create_dir_all(e.wt.join(".git")).unwrap();
        if !trusted { fs::write(e.profile.join(".claude.json"), r#"{"projects": {}}"#).unwrap(); }
        let ans = e.answer(&["seat", "launch", SEAT]);
        let text = ans.to_string();
        let case = format!("trusted={trusted}: {text}");
        assert_eq!(ans["rc"], json!(0), "the launch still answers an exec spec: {case}");
        assert!(ans.get("exec").is_some(), "the launch execs in this shell: {case}");
        let words = untrusted_words(&e.wt);
        assert_eq!(text.contains(&words), !trusted, "{case}");
        assert_eq!(text.contains("trust"), !trusted, "{case}");
        let said = ans["notes"].as_array().and_then(|notes| notes.first()).and_then(Value::as_str).unwrap_or("");
        assert!(said.contains("takes over this terminal") && said.contains(SEAT) && said.contains("fleet seat start"), "the launch must say it takes over this terminal before the exec: {case}");
    }
}

/// `fleet launch --seat S` is the same in-place start under its own name (duty 1's verb, duty 2's start), so it says the
/// same words, and nothing for a trusted folder.
#[test]
fn fleet_launch_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "demo-expert";
    for trusted in [false, true] {
        let e = Estate::new("arc");
        fs::create_dir_all(e.wt.join(".git")).unwrap();
        if !trusted { fs::write(e.profile.join(".claude.json"), r#"{"projects": {}}"#).unwrap(); }
        let ans = e.front_launch(&["launch", "--seat", SEAT]);
        let text = ans.to_string();
        let case = format!("trusted={trusted}: {text}");
        assert_eq!(ans["rc"], json!(0), "the launch still answers an exec spec: {case}");
        assert!(ans.get("exec").is_some(), "the launch execs in this shell: {case}");
        let words = untrusted_words(&e.wt);
        assert_eq!(text.contains(&words), !trusted, "{case}");
        assert_eq!(text.contains("trust"), !trusted, "{case}");
    }
}

/// THE AUTOSWITCH RELAUNCH: the off-home move asks `fleet seat relaunch SEAT --now WHY` as the kernel
/// (fleetd-front lib.rs `AutoswitchSeams::relaunch` -> `relaunch_as_kernel`). A Claude seat moved onto a home that never
/// trusted its checkout would resume deaf at the folder-trust page, so the relaunch's own answer says it, as start does.
#[test]
fn the_autoswitch_relaunch_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "demo-expert";
    for trusted in [false, true] {
        let e = Estate::new("arc");
        fs::create_dir_all(e.wt.join(".git")).unwrap();
        if !trusted { fs::write(e.profile.join(".claude.json"), r#"{"projects": {}}"#).unwrap(); }
        let register = e.duty.register();
        let mut rec = register.get_map(SEAT).unwrap().unwrap();
        rec.insert("session".into(), json!("11111111-2222-3333-4444-555555555555"));
        record::put_map(&register, SEAT, &mut rec).unwrap();
        let (ans, _) = e.duty.relaunch_as_kernel("fleet-autoswitch", &[SEAT.to_owned(), "--no-drain".to_owned(), "--no-first-turn".to_owned()]);
        let text = ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join("\n");
        let case = format!("trusted={trusted}: {text}");
        assert_eq!(ans.rc, 0, "the relaunch still starts the seat: {case}");
        assert_eq!(e.host.starts.lock().unwrap().len(), 1, "the seat is started once: {case}");
        let words = untrusted_words(&e.wt);
        assert_eq!(text.contains(&words), !trusted, "{case}");
        assert_eq!(text.contains("trust"), !trusted, "{case}");
    }
}

/// Every path under `root` with its bytes (a link's target), sorted: an unchanged tree means nothing was written.
fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                out.push((format!("{rel}/"), Vec::new()));
                walk(root, &path, out);
            } else if meta.file_type().is_symlink() {
                out.push((rel, fs::read_link(&path).unwrap().to_string_lossy().into_owned().into_bytes()));
            } else {
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

const PREFLIGHT_SEAT: &str = "demo-expert";

fn assert_spawn_refuses_missing_argv0(flag: Option<&str>) {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    // A bare command unique to this fixture, not a machine-dependent missing `claude`.
    let missing = format!("{}-missing-argv0", e.user.file_name().unwrap().to_str().unwrap());
    let register = e.duty.register();
    let mut rec = register.get_map(PREFLIGHT_SEAT).unwrap().unwrap();
    rec.insert("claude_exe".into(), json!(missing));
    record::put_map(&register, PREFLIGHT_SEAT, &mut rec).unwrap();

    let before = tree(&e.user);
    let mut words = vec!["seat", "spawn", PREFLIGHT_SEAT, "--no-first-turn"];
    words.extend(flag);
    let (rc, text) = e.words(&words);
    let places = e.host.places.load(Ordering::Relaxed);
    let starts = e.host.starts.lock().unwrap().len();
    let unchanged = tree(&e.user) == before;
    assert_eq!((rc, places, starts, unchanged), (1, 0, 0, true),
        "{words:?}: expected refusal without placement, start, or filesystem changes: {text}");
    for word in [&missing, "not installed on this computer", "start fleetd again", "no session was started"] {
        assert!(text.contains(word), "{words:?}: refusal must name {word}: {text}");
    }
    for word in ["pane host", "Fleet service"] {
        assert!(!text.contains(word), "{words:?}: refusal must not name {word}: {text}");
    }
}

#[test]
fn spawn_argv0_lookup_uses_the_recipe_path_and_cwd() {
    let e = Estate::new("arc");
    let name = "agent-fixture";
    let bin = e.wt.join("bin");
    fs::create_dir(&bin).unwrap();
    let exe = bin.join(name);
    fs::write(&exe, "not executable yet").unwrap();
    // The start omits a good inherited candidate when it sets PATH, and ignores a non-executable one.
    let base = e.user.join("host-bin");
    fs::create_dir(&base).unwrap();
    stub_agent(&base.join(name));
    let mut start = crate::recipe::Start { argv: vec![name.into()], cwd: e.wt.to_string_lossy().into_owned(),
        env: BTreeMap::from([("PATH".into(), "bin".into())]), ..Default::default() };
    assert!(start.pin_pane_program(Some(base.as_os_str())).is_err());
    stub_agent(&exe);
    start.pin_pane_program(Some(base.as_os_str())).unwrap();
    assert_eq!(start.argv[0], exe.to_str().unwrap());

    // A seat prefix shadows the base PATH and, like the pane line, wins over a prior PATH assignment.
    start.argv[0] = name.into();
    start.env.insert("PATH".into(), base.to_string_lossy().into_owned());
    start.path_prefix = Some("bin".into());
    start.pin_pane_program(Some(base.as_os_str())).unwrap();
    assert_eq!(start.argv[0], exe.to_str().unwrap());

    // Explicit relative program names never search PATH.
    start.argv[0] = format!("./{name}");
    assert!(start.pin_pane_program(Some(base.as_os_str())).is_err());
}

/// The agent behind a shell start (every vendor CLI's line, and Claude Code behind a proxy) is looked up too: /bin/sh is
/// always there, so its own lookup says nothing about the agent.
#[test]
fn spawn_looks_up_the_agent_a_shell_start_runs() {
    let e = Estate::new("arc");
    let name = "agent-fixture";
    let base = e.user.join("host-bin");
    fs::create_dir(&base).unwrap();
    let start = |words: &[&str]| crate::recipe::Start { argv: words.iter().map(|w| (*w).to_owned()).collect(),
        cwd: e.wt.to_string_lossy().into_owned(), ..Default::default() };
    let pin = |start: &mut crate::recipe::Start| start.pin_pane_program(Some(base.as_os_str()));
    let lines = [
        format!("cd /x && exec {name} --model m --prompt 'read it; then && go on'"),
        format!("env -u A B=c {name} --config d"),
        format!("cd '/a b' && OC=/d && export X=\"$OC\" && exec {name}"),
        format!("cd /x && exec {name} --prompt '&&'"),
        format!("cd '&&' && exec {name} --prompt ';' --yes"),
    ];
    for line in &lines {
        let err = pin(&mut start(&["/bin/sh", "-c", line])).unwrap_err();
        assert!(err.contains(name) && err.contains("not installed"), "{line}: {err}");
    }
    let proxied = ["/bin/sh", "-c", crate::proxytriple::TOKEN_EXEC, "/t/token", name, "--model", "m"];
    assert!(pin(&mut start(&proxied)).unwrap_err().contains(name));

    stub_agent(&base.join(name));
    for line in &lines {
        let mut s = start(&["/bin/sh", "-c", line]);
        pin(&mut s).unwrap();
        // Only the program word changes, to the file that was checked.
        let mut wanted = crate::recipe::split_words(line).unwrap();
        *wanted.iter_mut().find(|w| *w == name).unwrap() = base.join(name).to_string_lossy().into_owned();
        assert_eq!(crate::recipe::split_words(&s.argv[2]).unwrap(), wanted, "{line} -> {}", s.argv[2]);
    }
    let mut s = start(&proxied);
    pin(&mut s).unwrap();
    assert_eq!(s.argv[4], base.join(name).to_str().unwrap(), "the pane runs the program that was checked");

    // What cannot be read plainly is not refused.
    for line in ["cd /x && PATH=/y:$PATH exec nowhere-agent", "exec \"$BIN\" --x", "exec ~/nowhere-agent", "./nowhere-agent", "bash /x/run.sh", "true; nowhere-agent",
        ". /x/env && nowhere-agent", "nowhere-agent '&&'", ""] {
        assert_eq!(pin(&mut start(&["/bin/sh", "-c", line])), Ok(()), "{line}");
    }
}

#[test]
fn spawn_finds_a_program_installed_into_local_bin_after_the_front_started() {
    let e = Estate::new("arc");
    let name = "agent-fixture";
    let home = e.user.join("home");
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join(name);
    fs::write(&exe, "not executable yet").unwrap();
    let host_path = std::ffi::OsStr::new("/bin:/usr/bin");
    let mut start = crate::recipe::Start { argv: vec![name.into()], cwd: e.wt.to_string_lossy().into_owned(),
        env: BTreeMap::from([("HOME".into(), home.to_string_lossy().into_owned())]), ..Default::default() };
    // Nothing executable of that name yet: the new words, never the old PATH/pane-host ones.
    let err = start.pin_pane_program(Some(host_path)).unwrap_err();
    for word in [name, "is not installed on this computer", "start fleetd again", "no session was started"] {
        assert!(err.contains(word), "the refusal must name {word}: {err}");
    }
    for word in ["pane host", "Fleet service", "PATH"] {
        assert!(!err.contains(word), "the refusal must not name {word}: {err}");
    }
    // A word that names a path is never looked up in .local/bin, even with the program sitting there.
    start.argv[0] = format!("./{name}");
    assert!(start.pin_pane_program(Some(host_path)).is_err());
    // Installed while the front ran: the next start finds it by its full path.
    stub_agent(&exe);
    start.argv[0] = name.into();
    start.pin_pane_program(Some(host_path)).unwrap();
    assert_eq!(start.argv[0], exe.to_str().unwrap());
    // A program the PATH holds still wins over the .local/bin copy.
    let other = e.user.join("host-bin");
    fs::create_dir(&other).unwrap();
    stub_agent(&other.join(name));
    start.argv[0] = name.into();
    start.pin_pane_program(Some(other.as_os_str())).unwrap();
    assert_eq!(start.argv[0], other.join(name).to_str().unwrap());
}

#[test]
fn spawn_finds_a_program_installed_into_opencode_bin_after_the_front_started() {
    let e = Estate::new("arc");
    let name = "agent-fixture";
    let home = e.user.join("home");
    let bin = home.join(".opencode/bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join(name);
    fs::write(&exe, "not executable yet").unwrap();
    let host_path = std::ffi::OsStr::new("/bin:/usr/bin");
    let mut start = crate::recipe::Start { argv: vec![name.into()], cwd: e.wt.to_string_lossy().into_owned(),
        env: BTreeMap::from([("HOME".into(), home.to_string_lossy().into_owned())]), ..Default::default() };
    let err = start.pin_pane_program(Some(host_path)).unwrap_err();
    for word in [name, "is not installed on this computer", "start fleetd again", "no session was started"] {
        assert!(err.contains(word), "the refusal must name {word}: {err}");
    }
    for word in ["pane host", "Fleet service", "PATH"] {
        assert!(!err.contains(word), "the refusal must not name {word}: {err}");
    }
    start.argv[0] = format!("./{name}");
    assert!(start.pin_pane_program(Some(host_path)).is_err());
    stub_agent(&exe);
    start.argv[0] = name.into();
    start.pin_pane_program(Some(host_path)).unwrap();
    assert_eq!(start.argv[0], exe.to_str().unwrap());
}

#[test]
fn spawn_of_a_seat_whose_program_is_only_in_local_bin_starts_it_by_full_path() {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let home = e.user.join("home");
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("claude");
    stub_agent(&exe);
    let register = e.duty.register();
    let mut rec = register.get_map(PREFLIGHT_SEAT).unwrap().unwrap();
    rec.insert("claude_exe".into(), json!("claude"));
    rec.insert("launch_env".into(), json!({"HOME": home.to_string_lossy()}));
    record::put_map(&register, PREFLIGHT_SEAT, &mut rec).unwrap();
    let (rc, text) = e.words(&["seat", "spawn", PREFLIGHT_SEAT, "--no-first-turn"]);
    assert_eq!(rc, 0, "{text}");
    let starts = e.host.starts.lock().unwrap();
    assert_eq!(starts.len(), 1, "{text}");
    assert!(starts[0].line.contains(exe.to_str().unwrap()), "the pane runs the full path it was found at: {}", starts[0].line);
}

/// A seat of an estate run by a service whose PATH holds no agent program: `program` lies only in HOME/.local/bin.
fn line_of_a_stopped_seat(seat: &str, program: &str, rec: Value, verb: &[&str], settings: Value) -> (PathBuf, String) {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let home = e.user.join("home");
    let exe = home.join(".local/bin").join(program);
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    stub_agent(&exe);
    // A vendor start takes its HOME from the process, not from the record's launch_env, so its program is put where the
    // lookup of this test reaches it: at the end of the PATH the lookup is given (the recorder runs no pane).
    if rec.get("harness").is_some() { e.duty.program_path = Some(format!("/bin:/usr/bin:{}", exe.parent().unwrap().display()).into()); }
    let settings_path = e.global.join("settings.json");
    let mut held: Map<String, Value> = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    held.extend(settings.as_object().unwrap().clone());
    fs::write(&settings_path, serde_json::to_string(&held).unwrap()).unwrap();
    let register = e.duty.register();
    let mut held = register.get_map(seat).unwrap().unwrap_or_default();
    held.extend(rec.as_object().unwrap().clone());
    for (k, v) in [("v", json!(2)), ("seat", json!(seat)), ("worktree", json!(e.wt.to_string_lossy())), ("pane_host", json!("orca")),
        ("launch_env", json!({"HOME": home.to_string_lossy()})), ("session", json!("11111111-2222-3333-4444-555555555555"))] {
        held.insert(k.into(), v);
    }
    record::put_map(&register, seat, &mut held).unwrap();
    let mut words = vec!["seat", verb[0], seat, "--no-first-turn"];
    words.extend(&verb[1..]);
    let (rc, text) = e.words(&words);
    assert_eq!(rc, 0, "{text}");
    let starts = e.host.starts.lock().unwrap();
    assert_eq!(starts.len(), 1, "{text}");
    (exe, starts[0].line.clone())
}

// danger: reached-people: the window of a seat whose line says the bare word closes at once and it does not come back.
#[test]
fn resume_and_relaunch_name_a_program_only_in_local_bin_by_full_path() {
    for verb in [&["resume"][..], &["relaunch", "--now"][..]] {
        let (exe, line) = line_of_a_stopped_seat(PREFLIGHT_SEAT, "claude", json!({"claude_exe": "claude"}), verb, json!({}));
        assert!(line.contains(exe.to_str().unwrap()), "{verb:?} runs the full path it was found at: {line}");
    }
}

// danger: reached-people: /bin/sh runs a vendor CLI's line and finds no bare word off the service's PATH.
#[test]
fn a_vendor_line_names_the_found_program_with_the_resume_words_beside_it() {
    for verb in ["spawn", "resume"] {
        let (exe, line) = line_of_a_stopped_seat("cx-seat", "codex", json!({"harness": "vendor-cli", "cli": "codex", "model": "codex-m1"}), &[verb], json!({
            "seats.vendor_cli_cmd": ["codex=cd {worktree} && exec env FX=codex codex --auto"],
            "seats.vendor_cli_model": ["codex=codex-m1"], "seats.key_dir": ""}));
        let beside = if verb == "resume" { format!("{} resume 11111111-2222-3333-4444-555555555555", exe.display()) } else { format!("{} --auto", exe.display()) };
        assert!(line.contains(&beside), "{verb}: {line}");
        assert!(line.contains("FX=codex"), "only the program word changes: {line}");
    }
}

/// Only a spawn refuses a program found nowhere: the others keep the bare word, which the pane's own PATH may hold.
// danger: refusal: without it a resume could begin to refuse a program only the pane's own PATH holds.
#[test]
fn resume_of_a_program_found_nowhere_still_starts_with_the_bare_word() {
    let missing = format!("agent-nowhere-{}", std::process::id());
    let (_, line) = line_of_a_stopped_seat(PREFLIGHT_SEAT, "claude", json!({"claude_exe": missing}), &["resume"], json!({}));
    assert!(line.contains(&format!(" {missing} ")), "{line}");
}

// danger: reached-people: `seat add` refuses an installed OpenCode as not installed.
#[test]
fn a_program_on_the_path_does_not_hide_one_only_in_its_makers_folder() {
    let e = Estate::new("arc");
    let exe = e.user.join(".opencode/bin/ocfixture");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    stub_agent(&exe);
    fs::write(e.global.join("settings.json"), json!({"seats.vendor_cli_cmd": ["shfixture=exec {bin}", "ocfixture=exec {bin}"],
        "seats.vendor_cli_bin": ["shfixture=sh", "ocfixture=ocfixture"]}).to_string()).unwrap();
    let found: BTreeMap<String, bool> = crate::duty::agent_programs(&e.global).unwrap().into_iter().collect();
    assert_eq!((found.get("shfixture"), found.get("ocfixture")), (Some(&true), Some(&true)), "{found:?}");
}

// danger: refusal: without the makers' folder in the lookup, this spawn refuses a program that is installed.
#[test]
fn spawn_of_a_vendor_cli_whose_program_is_only_in_opencode_bin_starts_it_by_full_path() {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let exe = e.user.join(".opencode/bin/ocfixture");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    stub_agent(&exe);
    // The catalog words the public export gives opencode, under a name no real PATH holds.
    let settings_path = e.global.join("settings.json");
    let mut settings: Map<String, Value> = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    settings.insert("seats.vendor_cli_cmd".into(), json!(["ocfixture=cd {worktree} && exec {bin} --auto"]));
    settings.insert("seats.vendor_cli_bin".into(), json!(["ocfixture=ocfixture"]));
    settings.insert("seats.vendor_cli_model".into(), json!(["ocfixture=m1"]));
    // A hookless harness's spawn wants a key file of its own; the fixture enrols none, so the key dir is off.
    settings.insert("seats.key_dir".into(), json!(""));
    fs::write(&settings_path, serde_json::to_string(&settings).unwrap()).unwrap();
    let config_home = e.global.join("seats/oc-seat");
    fs::create_dir_all(&config_home).unwrap();
    let register = e.duty.register();
    let mut rec = json!({"harness": "vendor-cli", "cli": "ocfixture", "model": "m1", "config_home": config_home.to_string_lossy()});
    for (k, v) in [("v", json!(2)), ("seat", json!("oc-seat")), ("worktree", json!(e.wt.to_string_lossy())), ("pane_host", json!("orca"))] {
        rec[k] = v;
    }
    record::put_map(&register, "oc-seat", rec.as_object_mut().unwrap()).unwrap();
    let (rc, text) = e.words(&["seat", "spawn", "oc-seat", "--no-first-turn"]);
    assert_eq!(rc, 0, "{text}");
    let starts = e.host.starts.lock().unwrap();
    assert_eq!(starts.len(), 1, "{text}");
    assert!(starts[0].line.contains(exe.to_str().unwrap()), "the pane runs the full path the catalog resolved: {}", starts[0].line);
}

/// A seat whose pane is on another node is not judged by the programs of this one.
#[test]
fn spawn_looks_up_no_program_of_another_nodes_seat() {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let missing = format!("{}-missing-argv0", e.user.file_name().unwrap().to_str().unwrap());
    let register = e.duty.register();
    for (node, rc) in [("hub", 1), ("another-node", 0)] {
        let mut rec = register.get_map(PREFLIGHT_SEAT).unwrap().unwrap();
        rec.insert("claude_exe".into(), json!(missing));
        rec.insert("node".into(), json!(node));
        record::put_map(&register, PREFLIGHT_SEAT, &mut rec).unwrap();
        let (got, text) = e.words(&["seat", "spawn", PREFLIGHT_SEAT, "--no-first-turn", "--print"]);
        assert_eq!(got, rc, "{node}: {text}");
    }
}

/// The spawn half of `a_seat_whose_folder_is_gone_is_not_stopped_and_gets_no_pane`.
#[test]
fn spawn_refuses_a_missing_folder_before_pane_or_home_effects() {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let gone = e.user.join("gone");
    let register = e.duty.register();
    let mut rec = register.get_map(PREFLIGHT_SEAT).unwrap().unwrap();
    rec.insert("worktree".into(), json!(gone));
    record::put_map(&register, PREFLIGHT_SEAT, &mut rec).unwrap();
    let before = tree(&e.user);
    for flag in [None, Some("--print")] {
        let mut words = vec!["seat", "spawn", PREFLIGHT_SEAT, "--no-first-turn"];
        words.extend(flag);
        let (rc, text) = e.words(&words);
        assert_eq!(rc, 1, "{text}");
        for word in [gone.to_str().unwrap(), "is not there", &format!("fleet seat set {PREFLIGHT_SEAT} --cwd DIR"), "no session was started"] {
            assert!(text.contains(word), "{words:?}: the refusal must say {word}: {text}");
        }
    }
    assert_eq!(e.host.places.load(Ordering::Relaxed), 0, "no pane was placed");
    assert!(e.host.starts.lock().unwrap().is_empty() && tree(&e.user) == before, "nothing started and nothing written");
}

#[test]
fn spawn_refuses_missing_argv0_before_pane_or_home_effects() {
    assert_spawn_refuses_missing_argv0(None);
}

#[test]
fn spawn_print_refuses_missing_argv0_before_pane_or_home_effects() {
    for flag in ["--print", "--dry-run"] {
        assert_spawn_refuses_missing_argv0(Some(flag));
    }
}

#[test]
fn spawn_with_executable_argv0_prints_then_reaches_the_pane_host() {
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let exe = e.claude.to_str().unwrap();
    let before = tree(&e.user);
    let (rc, text) = e.words(&["seat", "spawn", PREFLIGHT_SEAT, "--no-first-turn", "--print"]);
    assert_eq!(rc, 0, "an executable argv[0] has a plan: {text}");
    assert!(text.contains(exe), "the plan names the fixture executable: {text}");
    assert_eq!(e.host.places.load(Ordering::Relaxed), 0, "a plan asks for no placement");
    assert!(e.host.starts.lock().unwrap().is_empty(), "a plan starts no pane");
    assert!(tree(&e.user) == before, "a plan changes no fixture files");

    let (rc, text) = e.words(&["seat", "spawn", PREFLIGHT_SEAT, "--no-first-turn"]);
    assert_eq!(rc, 0, "an executable argv[0] reaches the fake host: {text}");
    assert_eq!(e.host.places.load(Ordering::Relaxed), 1, "one placement: {text}");
    let starts = e.host.starts.lock().unwrap();
    assert_eq!(starts.len(), 1, "one pane start: {text}");
    assert_eq!(starts[0].seat, PREFLIGHT_SEAT);
    assert!(starts[0].line.contains(exe), "the pane line uses the fixture executable");
    assert!(e.profile.join("settings.json").is_file(), "a real spawn prepares the fixture home");
}

/// A HOOKLESS SEAT SPAWNED WITH NO KEY OF ITS OWN HAS NO WAY IN (a custody rule, read first): a harness that runs no fleet hook is reached only through its pane, and with no key of its own every fleet command in it is refused; a seat that goes looking for one can read another seat's private key.
#[test]
fn spawn_of_a_hookless_seat_with_no_key_refuses_before_launching_or_writing() {
    let e = Estate::new("arc");
    let before = tree(&e.user);
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 1, "a hookless seat with no key of its own must be refused: {text}");
    assert!(!text.contains("scripts/"), "the refusal names no dead legacy door: {text}");
    // The pass is named by the command line its timer runs (CHECK_ARGV, bounded by 600 s).
    let word = crate::duty::fleetd_word();
    let release = std::path::Path::new(&word).parent().and_then(std::path::Path::parent).unwrap().display().to_string();
    assert!(text.contains(&format!("`timeout 600 {release}/bin/fleetd tick seat_keys --enrol-missing --apply`")),
        "the refusal names the pass that makes the key: {text}");
    let every = crate::keycheck::CHECK_EVERY;
    assert!(text.contains(&format!("within {every}")), "the refusal says when the check makes it ({every}): {text}");
    assert!(e.host.starts.lock().unwrap().is_empty(), "no pane was started: {text}");
    assert_eq!(tree(&e.user), before, "a refused spawn writes nothing");

    // A plan starts nothing, so it is shown, and it says what a real spawn would meet.
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn", "--print"]);
    assert_eq!(rc, 0, "--print shows the plan of a seat with no key: {text}");
    assert!(text.contains("a real spawn now is refused") && text.contains("--enrol-missing --apply"), "the plan names the missing key: {text}");
    assert!(e.host.starts.lock().unwrap().is_empty(), "a plan starts no pane: {text}");

    // The same seat with its own key spawns as today.
    fs::create_dir_all(e.global.join("keys")).unwrap();
    fs::write(e.global.join("keys/vendor-devin-a.json"), "{\"public_key_hex\":\"0011223344556677\"}\n").unwrap();
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 0, "a seat with its own key spawns: {text}");
    assert_eq!(e.host.starts.lock().unwrap().len(), 1, "one pane was started: {text}");
}

/// A seat whose record names another node has its key made there, and no pass mints one for it here (crate::keycheck): the refusal
/// names the one command that enrols that key's public half, never a pass that will not make it, and a seat whose half is kept
/// here spawns.
#[test]
fn spawn_of_a_hookless_seat_on_another_node_asks_for_its_public_half() {
    let e = Estate::new("arc");
    let register = e.duty.register();
    let mut record = register.get_map("vendor-devin-a").unwrap().unwrap();
    record.insert("node".into(), json!("node-a"));
    record::put_map(&register, "vendor-devin-a", &mut record).unwrap();
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 1, "a hookless seat with no enrolled key is refused: {text}");
    let word = crate::duty::fleetd_word();
    assert!(text.contains(&format!("`{word} tick seat_keys --seat vendor-devin-a --enrol-only --public-half FILE --apply`")) && text.contains("node-a"), "{text}");
    assert!(!text.contains("--enrol-missing"), "no pass makes this seat's key: {text}");
    assert!(e.host.starts.lock().unwrap().is_empty(), "no pane was started: {text}");

    fs::create_dir_all(e.global.join("keys/public")).unwrap();
    fs::write(e.global.join("keys/public/vendor-devin-a.json"), "{}").unwrap();
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 0, "a seat whose key lives on its node spawns: {text}");
    assert_eq!(e.host.starts.lock().unwrap().len(), 1, "one pane was started: {text}");
}

/// An EMPTY `seats.key_dir` is "start seats with no key", the operator's choice, never a key file that is absent: spawn
/// goes on as today (it sets no FLEETD_KEY_FILE and mints nothing).
#[test]
fn spawn_with_an_empty_key_dir_goes_on_as_today() {
    let e = Estate::new("arc");
    fs::write(e.global.join("settings.json"), json!({"fleet.culture": "arc", "ram.work_tmp": "", "seats.key_dir": ""}).to_string()).unwrap();
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 0, "an empty key dir is no refusal: {text}");
    assert_eq!(e.host.starts.lock().unwrap().len(), 1, "one pane was started: {text}");
    assert!(!e.global.join("keys").exists(), "spawn mints no key: {text}");
}

/// A KEY PATH THAT CANNOT BE READ IS AN ERROR, NEVER "ABSENT": a file where the seat key directory belongs leaves the
/// seat's key path unreadable (ENOTDIR), and every start that reads it refuses instead of starting the seat bare.
#[test]
fn a_key_path_that_cannot_be_read_is_an_error_never_absent() {
    let e = Estate::new("arc");
    fs::write(e.global.join("keys"), "not a directory").unwrap();
    let (rc, text) = e.words(&["seat", "recipe", "vendor-devin-a", "--json"]);
    assert_eq!(rc, 1, "an unreadable key path must refuse a recipe: {text}");
    assert!(text.contains("unreadable"), "the refusal says the key path did not read: {text}");
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 1, "an unreadable key path must refuse a spawn: {text}");
    assert!(text.contains("unreadable"), "the refusal says the key path did not read: {text}");
    assert!(e.host.starts.lock().unwrap().is_empty(), "no pane was started: {text}");
}

#[test]
fn an_agy_start_trusts_its_worktree_in_the_home_its_launch_line_names_and_only_there() {
    let rel = ".gemini/antigravity-cli/settings.json";
    let trusted = |path: &Path| -> Value { fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null) };
    let e = Estate::new("plain");
    let (own, named) = (e.user.join(rel), e.user.join(".fleet/agy-homes/acct2").join(rel));
    fs::create_dir_all(named.parent().unwrap()).unwrap();
    fs::write(&named, json!({"theme": "dark", "trustedWorkspaces": ["/another/tree"]}).to_string()).unwrap();
    let (rc, text) = e.start("vendor-agy-a");
    assert_eq!(rc, 0, "{text}");
    assert_eq!(trusted(&named), json!({"theme": "dark", "trustedWorkspaces": ["/another/tree", e.wt]}), "{text}");
    assert!(fs::symlink_metadata(&own).is_err(), "the fleet user's own agy file is not this launch's");
    // The displaced bytes go where every config backup goes, beside the one writer's lock, never into the account's home.
    assert!(fs::symlink_metadata(e.user.join(".fleet/agy-homes/acct2/.cache")).is_err(), "no backups in the account's home");
    assert!(e.user.join(".cache/fleet/config-backups").is_dir(), "the backups are the fleet user's");
    // A second start finds it there and writes nothing.
    let before = fs::read(&named).unwrap();
    assert_eq!(e.start("vendor-agy-a").0, 0);
    assert_eq!(fs::read(&named).unwrap(), before);

    // With no HOME word, or behind a `cd`, the line's own home is still the one read.
    for (cmd, at, not) in [("agy --model gemini-x".to_owned(), &own, &named),
                           (format!("cd {} && exec env HOME={} agy --model gemini-x", e.wt.display(), e.user.join(".fleet/agy-homes/acct2").display()), &named, &own)] {
        let _ = (fs::remove_file(&own), fs::remove_file(&named));
        let register = e.duty.register();
        let mut rec = register.get_map("vendor-agy-a").unwrap().unwrap();
        rec.insert("agent_cmd".into(), json!(cmd));
        record::put_map(&register, "vendor-agy-a", &mut rec).unwrap();
        let (rc, text) = e.start("vendor-agy-a");
        assert_eq!((rc, trusted(at)), (0, json!({"trustedWorkspaces": [e.wt]})), "{cmd}: {text}");
        assert!(fs::symlink_metadata(not).is_err(), "{cmd}: only the line's own home");
    }
}

/// The account switch links an account's agy settings to the default home's (`autoswitch.agy_shared` names settings.json):
/// the entry goes into the file agy reads there, and the link stays a link.
#[test]
fn an_agy_start_trusts_its_worktree_through_the_settings_link_the_account_switch_makes() {
    let rel = ".gemini/antigravity-cli/settings.json";
    let e = Estate::new("plain");
    let (shared, named) = (e.user.join(rel), e.user.join(".fleet/agy-homes/acct2").join(rel));
    for f in [&shared, &named] {
        fs::create_dir_all(f.parent().unwrap()).unwrap();
    }
    fs::write(&shared, "{\"trustedWorkspaces\": []}").unwrap();
    symlink(&shared, &named).unwrap();
    let (rc, text) = e.start("vendor-agy-a");
    assert_eq!(rc, 0, "{text}");
    assert_eq!(fs::read_link(&named).unwrap(), shared, "the link stands");
    let doc: Value = serde_json::from_slice(&fs::read(&named).unwrap()).unwrap();
    assert_eq!(doc, json!({"trustedWorkspaces": [e.wt]}));
}

/// A trust file that is no list of folders is the owner's to mend: the start refuses in words, keeps every byte, starts nothing.
#[test]
fn an_agy_start_refuses_a_trust_file_it_cannot_read() {
    for bytes in ["not json", "{\"trustedWorkspaces\": \"all\"}"] {
        let e = Estate::new("plain");
        let named = e.user.join(".fleet/agy-homes/acct2/.gemini/antigravity-cli/settings.json");
        fs::create_dir_all(named.parent().unwrap()).unwrap();
        fs::write(&named, bytes).unwrap();
        let (rc, text) = e.start("vendor-agy-a");
        assert!(rc != 0 && text.contains("folder trust") && text.contains("no session was started"), "{bytes}: rc {rc}: {text}");
        assert_eq!(fs::read_to_string(&named).unwrap(), bytes);
        assert!(e.host.starts.lock().unwrap().is_empty(), "{text}");
    }
}

/// The paid-family money gate (`recipe::paid_refusal`) must hold on every served seat-start path:
/// start, spawn, resume, relaunch, and `fleet launch --seat` refuse a family in `seat.metered_families`
/// not admitted in `seat.paid_families_allowed` (including a native Claude seat resolved through
/// `seats.native_family`), fail closed on an unreadable `seat.metered_families`, and still admit
/// non-metered or explicitly allowed families.
#[test]
fn paid_refusal_gates_served_seat_start_paths() {
    let e = Estate::new("plain");
    fs::create_dir_all(e.global.join("keys")).unwrap();
    fs::write(e.global.join("keys/vendor-devin-a.json"), "{}").unwrap();
    let write_settings = |doc: Value| {
        fs::write(e.global.join("settings.json"), doc.to_string()).unwrap();
    };
    write_settings(json!({
        "fleet.culture": "plain",
        "ram.work_tmp": "",
        "seat.metered_families": ["vendor-devin-a", "claude"],
        "seat.paid_families_allowed": []
    }));

    // 1. Served `fleet seat start`, `spawn`, and `relaunch` on a metered vendor family refuse with zero panes started.
    for argv in [
        &["seat", "start", "vendor-devin-a", "--no-first-turn"][..],
        &["seat", "spawn", "vendor-devin-a", "--no-first-turn"][..],
        &["seat", "relaunch", "vendor-devin-a", "--now", "--no-first-turn"][..],
    ] {
        let (rc, text) = e.words(argv);
        assert_ne!(rc, 0, "{argv:?} must refuse metered family: {text}");
        assert!(text.contains("METERED") && text.contains("seat.paid_families_allowed"), "{argv:?}: {text}");
        assert!(!text.contains(": fleet seat "), "{argv:?} must not double-prefix verb label: {text}");
    }

    // 2. Served `fleet launch --seat` refuses a metered family before returning an exec spec.
    let launch_ans = e.front_launch(&["launch", "--seat", "vendor-devin-a"]);
    let launch_rc = launch_ans["rc"].as_i64().unwrap_or(0);
    let launch_text = ["lines", "notes"].iter().filter_map(|k| launch_ans.get(*k).and_then(Value::as_array))
        .flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
    assert_ne!(launch_rc, 0, "fleet launch --seat must refuse metered family: {launch_ans}");
    assert!(launch_text.contains("METERED") && launch_text.contains("seat.paid_families_allowed"), "{launch_text}");
    assert!(launch_ans.get("exec").is_none(), "refused fleet launch must not emit exec spec: {launch_ans}");

    // 3. A native Claude seat with no explicit `family` resolves via shipped `seats.native_family` ("claude") and refuses.
    let (rc, text) = e.start("demo-expert");
    assert_ne!(rc, 0, "native claude seat must refuse when 'claude' is metered: {text}");
    assert!(text.contains("METERED") && text.contains("'claude'"), "{text}");

    // 4. Served `fleet seat resume` refuses a metered family too.
    {
        let register = e.duty.register();
        let mut rec = register.get_map("demo-expert").unwrap().unwrap();
        rec.insert("session".into(), json!("11111111-2222-3333-4444-555555555555"));
        record::put_map(&register, "demo-expert", &mut rec).unwrap();
    }
    let (rc, text) = e.words(&["seat", "resume", "demo-expert", "--no-first-turn"]);
    assert_ne!(rc, 0, "fleet seat resume must refuse metered family: {text}");
    assert!(text.contains("METERED"), "{text}");

    // None of the refused starts opened a pane.
    assert!(e.host.starts.lock().unwrap().is_empty(), "refused starts must not invoke host.start");

    // 5. A non-metered family (`codex`) still starts normally.
    let (rc, text) = e.start("codex");
    assert_eq!(rc, 0, "non-metered family must still start: {text}");
    assert_eq!(e.host.starts.lock().unwrap().len(), 1);

    // 6. Once the owner admits `vendor-devin-a` in `seat.paid_families_allowed`, it starts.
    write_settings(json!({
        "fleet.culture": "plain",
        "ram.work_tmp": "",
        "seat.metered_families": ["vendor-devin-a", "claude"],
        "seat.paid_families_allowed": ["vendor-devin-a"]
    }));
    let (rc, text) = e.start("vendor-devin-a");
    assert_eq!(rc, 0, "allow-listed metered family must start: {text}");
    assert_eq!(e.host.starts.lock().unwrap().len(), 2);

    // 7. A corrupt `seat.metered_families` fails closed instead of silently admitting starts.
    write_settings(json!({
        "fleet.culture": "plain",
        "ram.work_tmp": "",
        "seat.metered_families": 42
    }));
    let (rc, text) = e.start("vendor-devin-a");
    assert_ne!(rc, 0, "corrupt seat.metered_families must fail closed: {text}");
    assert_eq!(e.host.starts.lock().unwrap().len(), 2);
}

#[test]
fn a_walled_seat_rested_by_hand_with_its_folder_gone_is_resumed_by_one_wall_door_pass() {
    use crate::wake::{read, rest, Reader};
    use crate::walldoor;
    let mut e = Estate::new("arc");
    e.duty.program_path = Some("/bin:/usr/bin".into());
    let seat = PREFLIGHT_SEAT;
    let repo = e.user.join("dev/repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("-C").arg(&repo).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "trunk"]);
    // A room made again fetches its trunk, so the fixture's remote answers.
    git(&["remote", "add", "origin", "."]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let room = e.user.join("dev/repo-wt/seats").join(seat);
    trust(&e.profile, &room);
    let register = e.duty.register();
    let mut rec = register.get_map(seat).unwrap().unwrap();
    rec.insert("worktree".into(), json!(room));
    rec.insert("session".into(), json!("0f5c1d2e-7a3b-4c4d-9e8f-walled00grok"));
    record::put_map(&register, seat, &mut rec).unwrap();

    // The wall door's own wall: its dated rest and its open entry, an hour ahead.
    let now = record::now_epoch();
    let end = now + 3600.0;
    let derived = rest::mark(&e.global, seat, "walled until the weekly reset by its error's stated wait", walldoor::BY, walldoor::ROLE, Some(end), now - 60.0).unwrap();
    fs::write(e.global.join(".state").join(walldoor::RECORD), json!({seat: {"until": end, "since": now - 120.0, "rest_at": derived.at,
        "resume_at": end, "resumed": null, "released": null, "stopped": false, "rerouted": [], "source": "its error"}}).to_string()).unwrap();
    let before = read::rest_record(&e.global, seat);
    let (rc, said) = e.words(&["seat", "rest", seat]);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("is resting"), "{said}");
    match (&before, read::rest_record(&e.global, seat)) {
        (Reader::Read(a), Reader::Read(b)) => assert_eq!((&a.at, &a.because, &a.by), (&b.at, &b.because, &b.by), "the bare call wrote no rest: {said}"),
        _ => panic!("its rest record does not read: {before:?}"),
    }
    let (rc, said) = e.words(&["seat", "rest", seat, "--ends", "the wall's own end"]);
    assert_eq!(rc, 0, "{said}");

    // One wall door pass past the wall's end: the pool's meter reads clear, the door's own resume door is bound, and the
    // pane waker finds no pane (its pane was closed), on any node whether or not a pane host is present there.
    struct NoPane;
    impl crate::walldoor::Waker for NoPane {
        fn resume(&self, _: &str, _: &str, _: &str) -> Result<Option<(String, String)>, String> { Ok(None) }
        fn typed_rows(&self, _: &str) -> std::collections::BTreeMap<String, Value> { std::collections::BTreeMap::new() }
    }
    let (lanes, tickets, tell) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None), |_: &str, _: &str, _: &str| {});
    let seams = walldoor::Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: Some(&NoPane), quiet: None, tell: &tell, hands: None };
    let meter = |_: &str, window: &str, _: f64| -> Result<f64, String> { Err(format!("its {window} window reads 10% used")) };
    let lines = e.duty.wall_door_turn(&walldoor::Door::new(&e.global), &seams, &|_| None, &meter, end + 1.0);
    assert!(room.is_dir(), "its gone room is made again: {lines:?}\n{said}");
    let starts = e.host.starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 1, "it is resumed once, nobody acting: {lines:?}\n{said}");
    assert_eq!(starts[0].seat, seat);
    match read::rest_record(&e.global, seat) {
        Reader::Read(r) => assert!(rest::over(&r, end + 1.0), "its rest is over: {r:?}"),
        other => panic!("its rest record does not read: {other:?}"),
    }
}
