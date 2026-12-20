use super::*;
use crate::SeatsDuty;
use fleetd_infra::duty::{Call, Duty, Roster, WORDS_OP};
use serde_json::json;
use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct RuntimeFixture {
    fleet_home: PathBuf,
    fab_home: PathBuf,
    proc_root: PathBuf,
    by_uuid: PathBuf,
}

thread_local! {
    static HOST: RefCell<Option<RuntimeFixture>> = const { RefCell::new(None) };
}

pub(super) fn host_override(proc_root: &Path) -> Option<(PathBuf, PathBuf)> {
    HOST.with(|host| host.borrow().as_ref().filter(|fixture| fixture.proc_root == proc_root)
        .map(|fixture| (fixture.proc_root.join("self/mountinfo"), fixture.by_uuid.clone())))
}

pub(super) fn fab_home_override(fleet_home: &Path) -> Option<PathBuf> {
    HOST.with(|host| host.borrow().as_ref().filter(|fixture| fixture.fleet_home == fleet_home)
        .map(|fixture| fixture.fab_home.clone()))
}

struct Nobody;
impl Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }

struct Fixture { root: PathBuf, duty: SeatsDuty, seat: String }
impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("fleetd-h1-entry-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let global = root.join("_global");
        let state = root.join("state");
        let work = root.join("work");
        let config = root.join("config");
        let proc = root.join("proc");
        let uuid = root.join("by-uuid");
        let fab = root.join("fab");
        let mount_uuid = format!("H1-UUID-{tag}");
        let uid = fleetd_infra::peer::effective_uid();
        for dir in [&global, &state.join("seats"), &work, &config, &proc.join("self"), &uuid] { fs::create_dir_all(dir).unwrap(); }
        for leaf in ["cache/npm", "cache/pnpm", "cache/fab", "scratch/fab/small/tmpdir", "scratch-evicted"] {
            fs::create_dir_all(work.join(uid.to_string()).join(leaf)).unwrap();
        }
        let dev = fs::metadata(&work).unwrap().dev();
        let (major, minor) = (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff), ((dev >> 12) & 0xffff_ff00) | (dev & 0xff));
        let source = root.join("synthetic-block-device");
        fs::write(&source, "").unwrap();
        std::os::unix::fs::symlink(&source, uuid.join(&mount_uuid)).unwrap();
        fs::write(proc.join("self/mountinfo"), format!("1 0 {major}:{minor} / / rw - ext4 {} rw\n", source.display())).unwrap();
        let settings = json!({"ram.work_tmp": "", "launch.workspace_enabled": true, "launch.workspace_root": work});
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        // A private Fab home per fixture, selected at the same test-only owner seam as the synthetic host roots.
        // Never read or mutate process-global FAB_HOME, and never share a settings file across libtest workers.
        fs::create_dir_all(fab.join("_global")).unwrap();
        fs::write(fab.join("_global/settings.json"), json!({
            "storage.work_root": "/synthetic/unused-default", "storage.work_mount_uuid": mount_uuid,
            "storage.work_alias_roots": [], "storage.work_archive_template": "{workspace}/{uid}/scratch-evicted",
        }).to_string()).unwrap();
        fs::write(config.join(".claude.json"), json!({"projects": {work.to_string_lossy().to_string(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let cli = root.join("inert-cli");
        fs::write(&cli, "#!/bin/sh\nprintf '%s' \"$FAB_WORK_ROOT\"\n").unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let seat = format!("h1-{tag}");
        let mut record = json!({"v": 2, "seat": seat, "harness": "claude-native", "family": "claude",
            "config_home": config, "worktree": work, "claude_exe": cli}).as_object().unwrap().clone();
        let register = crate::record::Register::new(state.join("seats"), global.join("seats")).with_global_dir(global.clone());
        crate::record::put_map(&register, &seat, &mut record).unwrap();
        HOST.with(|host| {
            assert!(host.borrow().is_none());
            *host.borrow_mut() = Some(RuntimeFixture { fleet_home: root.clone(), fab_home: fab.clone(), proc_root: proc.clone(), by_uuid: uuid });
        });
        assert_eq!(crate::duty::fab_home(&root), fab);
        assert!(fab_home_override(&root.join("unrelated-fleet")).is_none(), "override is keyed to this fixture only");
        assert_eq!(crate::duty::fab_setting(&root, "storage.work_mount_uuid"), Some(json!(mount_uuid)), "real settings reader sees this fixture's unique identity");
        let duty = SeatsDuty::new(&global, &state, None).with_runtime(proc,
            Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(Vec::new())));
        Self { root, duty, seat }
    }
    fn settings_bytes(path: &Path) -> Vec<u8> {
        let (bytes, cut) = fleetd_infra::fs::read_no_follow(path, 1024 * 1024, false).unwrap();
        assert!(!cut, "fixture settings must be read whole");
        bytes
    }
    fn select(&self, names: Value) {
        let path = self.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&Self::settings_bytes(&path)).unwrap();
        settings[CALLER_ENV_KEY] = names;
        fs::write(path, settings.to_string()).unwrap();
    }
    fn words(&self, front_arm: bool) -> Vec<String> {
        if front_arm { vec!["launch".into(), "--seat".into(), self.seat.clone(), "--no-install".into()] }
        else { vec!["seat".into(), "launch".into(), self.seat.clone()] }
    }
    fn peer(&self, key: &str, valid: bool) -> Map<String, Value> {
        json!({key: if valid { self.root.join("work") } else { self.root.join("conflicting-root") },
            "CLAUDE_CODE_PLUGIN_DIRS": "/synthetic/unmanaged", "SYNTHETIC_SECRET_TOKEN": "must-not-forward"}).as_object().unwrap().clone()
    }
    fn ask(&self, words: &[String], peer: &Map<String, Value>, admit: bool) -> (Value, Map<String, Value>) {
        let mut request = json!({"words": words, "cwd": self.root.join("work")}).as_object().unwrap().clone();
        let names = self.duty.caller_env_filter(&request);
        if !admit { request.insert("env".into(), Value::Object(peer.clone())); }
        else if !names.is_empty() {
            request.insert("env".into(), Value::Object(peer.iter().filter(|(name, _)| names.admits(name))
                .map(|(k, v)| (k.clone(), v.clone())).collect()));
        }
        let caller = json!({"name": self.seat, "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &Nobody,
            deadline: Instant::now() + Duration::from_secs(10) };
        let answer = if words.first().map(String::as_str) == Some("launch") { self.duty.launch(&call, words) } else { self.duty.call(&call) }.unwrap();
        (answer, request)
    }
    fn apply_exec(&self, answer: &Value, peer: &Map<String, Value>) -> String {
        let spec = &answer["exec"];
        let argv = spec["argv"].as_array().expect("actual exec arm");
        let mut child = std::process::Command::new(argv[0].as_str().unwrap());
        child.args(argv[1..].iter().map(|v| v.as_str().unwrap())).env_clear().current_dir(self.root.join("work"));
        for (key, value) in peer { child.env(key, value.as_str().unwrap()); }
        for name in spec["unset"].as_array().unwrap() { child.env_remove(name.as_str().unwrap()); }
        for (key, value) in spec["env"].as_object().unwrap() { child.env(key, value.as_str().unwrap()); }
        let output = child.output().unwrap();
        assert!(output.status.success(), "inert CLI failed: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) { HOST.with(|host| *host.borrow_mut() = None); let _ = fs::remove_dir_all(&self.root); }
}

#[test]
fn admitted_conflicting_roots_refuse_in_both_in_place_factory_arms() {
    let e = Fixture::new("conflict");
    let mut failures = Vec::new();
    for front in [true, false] { for key in ["FAB_WORK_ROOT", "MELD_WORK_ROOT"] {
        let peer = e.peer(key, false);
        let (answer, request) = e.ask(&e.words(front), &peer, true);
        if answer["rc"] != json!(1) || !answer.to_string().contains(&format!("workspace root conflicts with {key}")) {
            let executed = if answer["rc"] == json!(0) { e.apply_exec(&answer, &peer) } else { "not executed".into() };
            failures.push(format!("front_arm={front} key={key} admitted={:?} rc={} inert_work_root={executed:?} answer={answer}", request.get("env"), answer["rc"]));
        }
    } }
    assert!(failures.is_empty(), "{} failing input cases:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn matching_root_control_reaches_and_executes_both_in_place_factory_arms() {
    let e = Fixture::new("valid");
    for front in [true, false] { for key in ["FAB_WORK_ROOT", "MELD_WORK_ROOT"] {
        let peer = e.peer(key, true);
        let (answer, request) = e.ask(&e.words(front), &peer, true);
        assert_eq!(answer["rc"], json!(0), "front_arm={front}: {answer}");
        assert!(request["env"].get("SYNTHETIC_SECRET_TOKEN").is_none());
        assert_eq!(e.apply_exec(&answer, &peer), e.root.join("work").to_string_lossy());
    } }
}

#[test]
fn pane_control_ignores_invalid_launch_caller_and_keeps_destination_unknown() {
    let e = Fixture::new("pane");
    let words = vec!["seat".into(), "spawn".into(), e.seat.clone(), "--print".into()];
    let (answer, request) = e.ask(&words, &e.peer("FAB_WORK_ROOT", false), true);
    assert!(!request.contains_key("env"), "pane must not capture the launch caller");
    assert_eq!(answer["rc"], json!(0), "{answer}");
    let line = answer["lines"][0].as_str().unwrap();
    let output = std::process::Command::new("/bin/sh").args(["-c", line]).env_clear()
        .env("PATH", "/usr/bin:/bin").env("FAB_WORK_ROOT", "/synthetic/destination-unknown").output().unwrap();
    assert!(output.status.success(), "inert pane CLI: {output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), e.root.join("work").to_string_lossy());
}

#[test]
fn selection_setting_is_bounded_owned_and_keeps_canonical_case_and_alias_rules() {
    let e = Fixture::new("selection");
    e.select(json!(["FAB_WORK_ROOT", "NPM_CONFIG_CACHE", "npm_config_store_dir", "pnpm_config_store_dir", "MELD_CACHE_DIR",
        "ANTHROPIC_API_KEY", "FAB_SECRET_TOKEN", "FAB_*", "HOME", "PATH", "npm_config_token"]));
    for front in [true, false] {
        let request = json!({"words": e.words(front)}).as_object().unwrap().clone();
        let filter = e.duty.caller_env_filter(&request);
        for name in ["CLAUDE_CODE_PLUGIN_DIRS", "FAB_WORK_ROOT", "npm_config_cache", "NPM_CONFIG_CACHE", "nPm_CoNfIg_StOrE-dIr", "PNPM_CONFIG_STORE_DIR", "MELD_CACHE_DIR"] {
            assert!(filter.admits(name), "permitted factory alias {name}");
        }
        for name in ["ANTHROPIC_API_KEY", "FAB_SECRET_TOKEN", "FAB_*", "HOME", "PATH", "npm_config_token", "fab_work_root", "MELD_WORK_ROOT", "FAB_CACHE_DIR", "PnPm_CONFIG_STORE_DIR", "PNPM_CONFIG_STORE-DIR"] {
            assert!(!filter.admits(name), "not a selected supported factory input: {name}");
        }
    }
    let request = json!({"words": e.words(true)}).as_object().unwrap().clone();
    let held = e.duty.caller_env_filter(&request);
    e.select(json!([]));
    assert!(held.admits("FAB_WORK_ROOT"), "a request owns its setting snapshot, without leaked static allocations");
    assert!(!e.duty.caller_env_filter(&request).admits("FAB_WORK_ROOT"));
}

#[test]
fn empty_malformed_or_secret_only_selection_never_forwards_placement_or_secret_names() {
    let e = Fixture::new("empty");
    for selection in [json!([]), json!(["ANTHROPIC_API_KEY", "FAB_SECRET_TOKEN", "FAB_*"]), json!("FAB_WORK_ROOT"), Value::Null] {
        e.select(selection);
        for front in [true, false] {
            let (answer, request) = e.ask(&e.words(front), &e.peer("FAB_WORK_ROOT", false), true);
            let env = request["env"].as_object().unwrap();
            assert_eq!(env.keys().map(String::as_str).collect::<Vec<_>>(), [PLUGIN_DIRS_ENV]);
            assert_eq!(answer["rc"], json!(0), "opted-out placement inputs are not inherited: {answer}");
            assert_eq!(e.apply_exec(&answer, &e.peer("FAB_WORK_ROOT", false)), e.root.join("work").to_string_lossy());
        }
    }
}

#[test]
fn admitted_tmpdir_and_cache_aliases_keep_their_values_and_shadowed_aliases_still_validate() {
    let e = Fixture::new("aliases");
    let valid = e.root.join("work").join(fleetd_infra::peer::effective_uid().to_string()).join("caller-selected");
    fs::create_dir_all(&valid).unwrap();
    for front in [true, false] {
        for key in ["TMPDIR", "npm_config_cache", "NPM_CONFIG_CACHE", "nPm_CoNfIg_StOrE-dIr", "PNPM_CONFIG_STORE_DIR", "MELD_CACHE_DIR"] {
            let peer = json!({key: valid, PLUGIN_DIRS_ENV: "/synthetic/unmanaged"}).as_object().unwrap().clone();
            let (answer, request) = e.ask(&e.words(front), &peer, true);
            assert_eq!(request["env"][key], json!(valid), "alias {key} was not admitted");
            assert_eq!(answer["rc"], json!(0), "front_arm={front} key={key}: {answer}");
            let mut effective = peer.clone();
            for name in answer["exec"]["unset"].as_array().unwrap() { effective.remove(name.as_str().unwrap()); }
            effective.extend(answer["exec"]["env"].as_object().unwrap().clone());
            assert_eq!(effective[key], json!(valid), "caller value must remain byte-for-byte: {key}");
            assert_eq!(e.apply_exec(&answer, &peer), e.root.join("work").to_string_lossy());
        }
        let peer = json!({"npm_config_cache": valid, "NPM_CONFIG_CACHE": "/", PLUGIN_DIRS_ENV: "/synthetic/unmanaged"}).as_object().unwrap().clone();
        let (answer, request) = e.ask(&e.words(front), &peer, true);
        assert_eq!(request["env"]["NPM_CONFIG_CACHE"], json!("/"));
        assert_eq!(answer["rc"], json!(1), "a shadowed bad alias must refuse, not disappear: {answer}");
        assert!(answer.to_string().contains("work path must not be the filesystem root"), "{answer}");
    }
}

#[test]
fn shipped_selection_has_no_unconsumed_or_secret_names_and_other_routes_keep_their_contract() {
    let e = Fixture::new("defaults");
    let settings = crate::duty::start_settings_map(&e.root.join("_global")).unwrap();
    let names = settings[CALLER_ENV_KEY].as_array().unwrap();
    assert!(!names.is_empty());
    for name in names {
        assert!(factory_input(name.as_str().unwrap()).is_some(), "shipped input is outside the factory ceiling: {name}");
    }
    for words in [vec!["seat", "spawn", "x"], vec!["seat", "resume", "x"], vec!["seat", "start", "x"], vec!["seat", "recipe", "x"]] {
        let request = json!({"words": words}).as_object().unwrap().clone();
        assert!(e.duty.caller_env_filter(&request).is_empty(), "non-in-place route reads no caller env: {words:?}");
    }
    for words in [vec!["seat", "who", "x"], vec!["seat", "boot-brief", "x"], vec!["seat", "restore-launch", "x"]] {
        let request = json!({"words": words}).as_object().unwrap().clone();
        let filter = e.duty.caller_env_filter(&request);
        for name in e.duty.caller_env(&request) { assert!(filter.admits(name)); }
        assert!(!filter.admits("FAB_WORK_ROOT"), "static route must not acquire launch placement inputs: {words:?}");
    }
}

#[test]
fn injected_map_control_proves_the_factory_already_rejects_conflicting_roots() {
    let e = Fixture::new("injected");
    for front in [true, false] { for key in ["FAB_WORK_ROOT", "MELD_WORK_ROOT"] {
        // Deliberately bypass selection only in this control: this is the earlier direct-map refusal, not transport proof.
        let (answer, _) = e.ask(&e.words(front), &e.peer(key, false), false);
        assert_eq!(answer["rc"], json!(1), "{answer}");
        assert!(answer.to_string().contains(&format!("workspace root conflicts with {key}")), "{answer}");
    } }
}

// H3 uses H1's keyed Fab home and synthetic host. Only ask the factory to print; never execute its plan.
impl Fixture {
    fn lsp_box(tag: &str) -> Self {
        let e = Self::new(tag);
        let cpu = e.root.join("sys/devices/system/cpu");
        fs::create_dir_all(&cpu).unwrap();
        fs::write(cpu.join("online"), "0-3,8-11\n").unwrap();
        fs::write(e.root.join("proc/meminfo"), "MemTotal: 34078720 kB\n").unwrap(); // 32.5 GiB
        e
    }

    fn lsp_print(&self, cap: Value, dose: Value, expected: Result<u64, &str>) -> String {
        let path = self.root.join("fab/_global/settings.json");
        let mut doc: Value = serde_json::from_slice(&Self::settings_bytes(&path)).unwrap();
        doc[LSP_KEY] = cap;
        doc["_settings_until"] = json!({(LSP_KEY): dose});
        let bytes = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &bytes).unwrap();
        let mut words = self.words(false);
        words.push("--print".into());
        let (answer, _) = self.ask(&words, &Map::new(), true);
        let text = answer.to_string();
        let ledger = self.root.join("_global/.state/seat-lsp.jsonl");
        match expected {
            Ok(mb) => {
                assert_eq!(answer["rc"], json!(0), "{text}");
                assert!(text.contains(&format!(" {LSP_ENV}={mb} ")), "{text}");
                assert!(text.contains(&format!(" {LSP_LEDGER_ENV}={} ", ledger.display())), "{text}");
            }
            Err(reason) => {
                assert_eq!(answer["rc"], json!(1), "{text}");
                assert!(text.contains(reason), "{text}");
            }
        }
        assert_eq!(Self::settings_bytes(&path), bytes);
        assert!(!ledger.exists() && !self.root.join("fab/_global/.state/settings-refused.jsonl").exists());
        text
    }
}

#[test]
fn lsp_factory_derives_and_refuses_above_the_whole_gib_line() {
    let e = Fixture::lsp_box("derived");
    e.lsp_print(json!(6656), Value::Null, Ok(6656));
    let text = e.lsp_print(json!(6657), Value::Null, Err("own ceiling 6656M"));
    assert!(text.contains("seat.lsp_memory_max_mb=6657M") && text.contains("derived") && text.contains("refused rather than clamped"), "{text}");
    fs::write(e.root.join("proc/meminfo"), "MemTotal: 8388608 kB\n").unwrap();
    e.lsp_print(json!(4097), Value::Null, Err("own ceiling 4096M"));
    fs::write(e.root.join("proc/meminfo"), "MemTotal: 6291456 kB\n").unwrap();
    e.lsp_print(json!(2048), Value::Null, Err("too small to size agents.slice"));
}

#[test]
fn lsp_factory_finite_live_wins_and_unreadable_live_falls_back() {
    let e = Fixture::lsp_box("live");
    fs::write(e.root.join("proc/self/cgroup"), "0::/fixture.slice/agents.slice/fleetd.service\n").unwrap();
    let slice = e.root.join("sys/fs/cgroup/fixture.slice/agents.slice/agents-h1_live.slice");
    fs::create_dir_all(&slice).unwrap();
    let max = slice.join("memory.max");
    for raw in ["max", "broken", "+0"] {
        fs::write(&max, raw).unwrap();
        e.lsp_print(json!(6657), Value::Null, Err("own ceiling 6656M"));
    }
    fs::write(&max, (8192_u64 * 1024 * 1024).to_string()).unwrap();
    e.lsp_print(json!(8192), Value::Null, Ok(8192));
    fs::remove_file(e.root.join("proc/meminfo")).unwrap();
    e.lsp_print(json!(8193), Value::Null, Err("own ceiling 8192M"));
    fs::write(&max, "0").unwrap();
    e.lsp_print(json!(1), Value::Null, Err("own ceiling 0M"));
    let invalid = e.lsp_print(json!(0), Value::Null, Err("own ceiling 0M"));
    assert!(invalid.contains("cap from default; override refused"), "{invalid}");
    let expired = json!({"value": 6657, "until": 1, "prior_present": false});
    let text = e.lsp_print(json!(6657), expired, Err("own ceiling 0M"));
    assert!(text.contains("2048M") && text.contains("expired"), "{text}");
    fs::remove_file(max).unwrap();
    e.lsp_print(json!(100000), Value::Null, Ok(100000));
}

#[test]
fn lsp_factory_validates_effective_cap_even_when_unjudged() {
    let e = Fixture::new("effective");
    for bad in [json!(0), json!(-1), json!(true), json!(1.5), json!("2049"), json!(1048577)] {
        e.lsp_print(bad, Value::Null, Ok(2048));
    }
    for (prior, expected) in [(json!(3072), 3072), (Value::Null, 2048), (json!(-1), 2048)] {
        let dose = json!({"value": 6657, "until": 1, "prior_present": !prior.is_null(), "prior": prior});
        e.lsp_print(json!(6657), dose, Ok(expected));
    }
    let live = json!({"value": 6657, "until": 4102444800_u64, "prior_present": false});
    e.lsp_print(json!(6657), live, Ok(6657));
}
