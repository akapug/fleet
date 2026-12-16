//! LAUNCH SMOKE OVER THE ESTATE LAYOUT (Fix-Class launch-path-untested-in-estate-layout, meta c2a0019e). On 12-14 tip
//! 4173c0e82f shipped two launch-breakers no tooth saw, only a review did (5492f612a7): the seat guide opened the
//! symlinked `~/.fleet/fleet-claude-home` as a parent with O_NOFOLLOW (ENOTDIR on 16 Claude-native seats), and the shipped
//! `culture/plain` (no culture.json, no seat-guides/) refused every launch. Each had a narrow tooth; nothing started a seat
//! of every family that renders config at launch in a home laid out like the hub's. This does, through the real door
//! (`fleet seat start`, the start_seat path that resume, relaunch and the wall's wake share), with a pane host that only
//! records the one start it is asked for.
//!
//! The fixture mirrors the hub as read on 12-14 (stat/readlink, read-only): `<fleet_home>/fleet-claude-home` is a symlink
//! to `~/.config/orca/claude-profiles/<id>/home`, whose `CLAUDE.md` is a regular file and whose `skills` links
//! `~/.claude/skills` (itself a link to `_global/skills-hub`); the codex proxy home `_global/seats/codex/claude` is a real
//! folder whose `skills` links the hub; `vendor-devin-a` and `vendor-agy-a` are vendor-cli records with no `cli`
//! field (`family` vendor-devin-a / gemini-agy, the CLI only in `agent_cmd`); the live culture is `arc` (seat-guides
//! codex.md and devin.md only) and the core ships `plain` (rules.md only).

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
        let raw = std::env::temp_dir().join(format!("gen5-launch-smoke-{culture}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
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
        fs::write(global.join("settings.json"), json!({"fleet.culture": culture, "seats.start_confirm_s": 0,
            "seats.blocking_prompt_watch_s": 0, "ram.work_tmp": ""}).to_string()).unwrap();

        let (w, dcfg, acfg) = (wt.to_string_lossy().into_owned(), devin_cli.join("config"), agy.join(".config"));
        let seats = [
            ("fleet-seats-expert", json!({"harness": "claude-native", "claude_exe": claude.to_string_lossy(), "config_home": fleet_home.join("fleet-claude-home").to_string_lossy()})),
            ("codex", json!({"harness": "claude-proxy", "family": "codex", "directory": codex.to_string_lossy(), "config_home": codex.join("claude").to_string_lossy()})),
            ("vendor-devin-a", json!({"harness": "vendor-cli", "family": "vendor-devin-a", "config_home": dcfg.to_string_lossy(),
                "agent_cmd": format!("env XDG_DATA_HOME={} XDG_CONFIG_HOME={} devin --config {}/config.json --permission-mode dangerous", devin_cli.display(), dcfg.display(), dcfg.display())})),
            ("vendor-agy-a", json!({"harness": "vendor-cli", "family": "gemini-agy", "config_home": acfg.to_string_lossy(),
                "agent_cmd": format!("env HOME={} XDG_CONFIG_HOME={} AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy --dangerously-skip-permissions --model gemini-4-neon-medium", agy.display(), acfg.display())})),
        ];
        let census = crate::census::Census::default();
        let mut duty = SeatsDuty::new(&global, &state, None).with_runtime(user.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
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
            ("fleet-seats-expert", &["CLAUDE_CONFIG_DIR=", "claude"]),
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
    fs::write(e.global.join("settings.json"), json!({"fleet.culture":"arc", "seats.start_confirm_s":0, "ram.work_tmp":"",
        "seat.rules_imports_skip_families":["codex"], "seat.rules_header":"header", "seat.rules_feedback":"feedback"}).to_string()).unwrap();
    let path = e.global.join("seats/codex/claude/CLAUDE.md");
    fs::write(&path, "").unwrap();
    let (rc, text) = e.start("codex");
    assert_eq!(rc, 0, "{text}");
    assert_eq!(fs::read_to_string(path).unwrap(), "header\nfeedback\n");
}

/// THE SEAT RULES SEED AT LAUNCH (gen2 fleet/seat_launch_assets.py `_seed_seat_rules` and `RULES_HEADER` :3640, setting
/// `seat.rules_imports`; gen3's `plan_guide` rendered only the guide block and gen5 ported only that). Meta 12-14 08:51Z,
/// gate 10: a proxy seat's home had no CLAUDE.md, so the seat loaded neither the owner's rules nor the feedback line until a
/// hand copy. A launch into an empty home writes the seed (header, feedback line, each import) in its CLAUDE.md; a
/// second launch writes nothing; a home with the seat's own lines keeps them and gains only what it lacks; a family the
/// skip list names gets no import; and the owner's own `~/.claude`, the file the import points at, is never seeded.
#[test]
fn a_launch_seeds_the_seat_rules_file_once_and_keeps_the_seats_lines() {
    const IMPORT: &str = "@~/.claude/CLAUDE.md";
    let e = Estate::new("arc");
    let shipped = |key: &str| super::settings::shipped_defaults().get(key).and_then(Value::as_str).map(str::to_owned);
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
    let header = shipped("seat.rules_header").expect("seat.rules_header is a shipped setting");
    let feedback = shipped("seat.rules_feedback").expect("seat.rules_feedback is a shipped setting");
    assert_eq!(fresh_md, format!("{header}\n{feedback}\n{IMPORT}\n"), "the seed is the header, the feedback line, then each import");
    let kept_md = md(&kept);
    assert!(kept_md.starts_with("my own line\n\nanother of mine\n"), "the seat's own lines are kept in place:\n{kept_md}");
    assert!(kept_md.lines().any(|l| l == IMPORT) && kept_md.lines().any(|l| l == feedback), "a home lacking the import gains it:\n{kept_md}");
    assert!(!kept_md.contains(&header), "a file that exists gets no header written into it:\n{kept_md}");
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

    // A family the skip list names (a small local model's window, gen2's lite profile) gets the header and the feedback line
    // and no import.
    let s = Estate::new("arc");
    fs::write(s.global.join("settings.json"), json!({"fleet.culture": "arc", "seats.start_confirm_s": 0, "ram.work_tmp": "",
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

/// A START SAYS WHEN IT WILL STOP AT THE TRUST PAGE (task/13832; 12-15: a seat stopped at Claude Code's folder-trust page
/// with no warning, the cursor on "No, exit"). `start` and `resume`, and their --dry-run, print the words `fleet seat rehome`
/// says for the same reading (`home::start_trust`) when the home does not trust the folder. The start still happens and no
/// trust is written; a folder the home trusts, and a vendor CLI's start, print nothing of it.
#[test]
fn a_start_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "fleet-seats-expert";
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
                assert_eq!((rc, e.host.starts.lock().unwrap().len()), (0, usize::from(!dry)), "the start still happens: {case}");
                let words = format!("WARNING the target home does not trust the repository {}, so no trust is seeded: the seat's next start will \
stop at Claude Code's folder-trust page until someone answers it", e.wt.display());
                assert_eq!(text.contains(&words), !trusted, "{case}");
                assert_eq!(text.contains("trust"), !trusted, "{case}");
                let doc: Value = serde_json::from_str(&fs::read_to_string(e.profile.join(".claude.json")).unwrap()).unwrap();
                assert_eq!(doc["projects"][e.wt.to_str().unwrap()]["hasTrustDialogAccepted"] == json!(true), trusted, "no trust is written: {case}");
            }
        }
    }
    let e = Estate::new("arc");
    let (rc, text) = e.start("vendor-devin-a");
    assert!(rc == 0 && !text.contains("WARNING"), "a vendor CLI meets no Claude page: {text}");
}

/// The words a start says for an untrusted folder, as the test above reads them: one wording from `StartTrust::warning`.
fn untrusted_words(wt: &Path) -> String {
    format!("WARNING the target home does not trust the repository {}, so no trust is seeded: the seat's next start will \
stop at Claude Code's folder-trust page until someone answers it", wt.display())
}

/// `fleet seat launch` execs the seat in the caller's shell, so its answer is an exec spec: the warning rides the answer's
/// notes (printed before the exec, go/client/cmd/fleet/seat.go cliFinishEnd), and nothing is printed for a trusted folder.
#[test]
fn seat_launch_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "fleet-seats-expert";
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
    }
}

/// `fleet launch --seat S` is the same in-place start under its own name (duty 1's verb, duty 2's start), so it says the
/// same words, and nothing for a trusted folder.
#[test]
fn fleet_launch_says_when_it_will_stop_at_the_folder_trust_page() {
    const SEAT: &str = "fleet-seats-expert";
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
    const SEAT: &str = "fleet-seats-expert";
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

const PREFLIGHT_SEAT: &str = "fleet-seats-expert";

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
    for word in [&missing, "not installed", "PATH", "Install it", "no session was started"] {
        assert!(text.contains(word), "{words:?}: refusal must name {word}: {text}");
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
        assert_eq!(&s.argv[2], line, "the line runs as it was written");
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
        for word in [gone.to_str().unwrap(), "is not there", "git worktree add", "--cwd", "no session was started"] {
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

/// A HOOKLESS SEAT SPAWNED WITH NO KEY OF ITS OWN HAS NO WAY IN (a custody rule, read first): a harness that runs no
/// fleet hook is reached only through its pane, and with no key of its own every fleet command in it is refused; a seat
/// that goes looking for one can read another seat's private key (12-15). Spawn refuses before a home is written or a
/// pane is placed, and names the seat_keys pass that makes the key (and when) - never a gen3 door gen5 does not carry.
/// A seat with its own key spawns as today, and an empty `seats.key_dir` ("start seats with no key") is not an absent key.
#[test]
fn spawn_of_a_hookless_seat_with_no_key_refuses_before_launching_or_writing() {
    let e = Estate::new("arc");
    let before = tree(&e.user);
    let (rc, text) = e.words(&["seat", "spawn", "vendor-devin-a", "--no-first-turn"]);
    assert_eq!(rc, 1, "a hookless seat with no key of its own must be refused: {text}");
    assert!(!text.contains("scripts/"), "the refusal names no dead gen3 door: {text}");
    let word = crate::duty::fleetd_word();
    assert!(text.contains(&format!("`{word} tick seat_keys --enrol-missing --apply`")),
        "the refusal names the pass that makes the key: {text}");
    let every = super::settings::shipped_defaults().get("seats.key_check_every").and_then(Value::as_str).expect("seats.key_check_every is a shipped setting").to_owned();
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
    fs::write(e.global.join("settings.json"), json!({"fleet.culture": "arc", "seats.start_confirm_s": 0, "ram.work_tmp": "", "seats.key_dir": ""}).to_string()).unwrap();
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

/// AN AGY START TRUSTS ITS OWN WORKTREE, IN THE HOME ITS LAUNCH LINE NAMES (gen3 seathooks.py `for_vendor` :1102 called
/// `ensure_agy_workspace` at every start's hooks half; the port c6c7c07c8f carried the function and no caller). 12-15: a seat
/// started on a home that had not seen its worktree stopped at agy's "Do you trust the contents of this project?".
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
