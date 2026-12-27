
use crate::policy::canonicalize_json;
use fleetd_infra::child::{capped, QUIET_GIT};
use fleetd_infra::crypto::{sha256_hex, Sha256Running};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::peer::effective_uid;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Number, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

const CHILD_CAP_BYTES: usize = 64 * 1024 * 1024;
const REMOTE_TIMEOUT_S: u64 = 600;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(25);
const SETTLE_MS: u64 = 250;
const HOTFIX_MARKER: &str = "HOTFIX";
const LOGIN_CONFIG: &str = "ssh_config";
const LOGIN_DRIVER: &str = "node-runner";
const PRUNE_LOG: &str = "prune.jsonl";
const PRUNE_ASIDE: &str = ".prune-";
const UNIT_PYTHON: &str = "/usr/bin/python3";
const PYTHON_PATH: &str = "$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin";
const UNIT_KILL_MODE: &str = "mixed";
const UNIT_SLICE: &str = "app.slice";
const FRONT_WANTED_BY: &str = "default.target";
const STORE_CLOSE_S: i64 = 10;
const STOP_MARGIN_S: i64 = 15;
const UNIT_RUN_TRIES: u32 = 5;
const REMOTE_LOCK_CMD: &str = concat!("fl", "ock");
const DISK_SCHEMA: &str = "fab-disk-policy/2";
const DISK_KEY_PREFIX: &str = "disk.";
const ROLE_LEVELS: &[&str] = &["keep_gb", "act_gb", "alarm_gb"];
const DISK_BASE: &str = include_str!("diskdefaults.json");
/// Where the door renders each catalog node's disk policy, under its state dir: `<state>/disk/nodes/<host>.json`.
pub const NODE_DISK_DIR: &str = "disk/nodes";
const UNIT_READ: &[&str] = &["LoadState", "Transient", "KillMode", "TimeoutStopUSec", "ExecStart", "WorkingDirectory", "Environment", "Slice"];
const USAGE: &str = "usage: fabd_node {follow,hotfix,state,digest,rows,policy,disk,prune} ...";

/// The policy keys the door writes into fabd.json at each pass, each with the fleet setting it writes from.
pub const DOOR_POLICY: &[(&str, &str)] = &[
    ("job.busy_window_s", "fabd_node.busy_window_s"), ("node.data_host", "fabd_node.data_host"),
    ("node.gc_docker_bind_roots", "fabd_node.gc_docker_bind_roots"), ("node.reboot_auto", "fabd_node.reboot_auto"),
    ("node.reboot_back_wait_s", "fabd_node.reboot_back_wait_s"), ("node.reboot_back_waits", "fabd_node.reboot_back_waits"),
    ("node.reboot_boxes", "fabd_node.reboot_boxes"), ("node.reboot_check_repo", "fabd_node.reboot_check_repo"),
    ("node.reboot_defer_paths", "fabd_node.reboot_defer_paths"), ("node.reboot_defer_procs", "fabd_node.reboot_defer_procs"),
    ("node.reboot_drain_max_s", "fabd_node.reboot_drain_max_s"), ("node.reboot_intent_argv", "fabd_node.reboot_intent_argv"),
    ("node.reboot_page_argv", "fabd_node.reboot_page_argv"), ("node.reboot_report", "fabd_node.reboot_report"),
    ("node.reboot_seats_argv", "fabd_node.reboot_seats_argv"),
    ("node.reboot_window_tz", "fabd_node.reboot_window_tz"), ("node.reboot_windows", "fabd_node.reboot_windows"),
    ("node.scheduler_host", "fabd_node.host"), ("onboard.fleets", "fabd_node.onboard_fleets"),
    ("placement.grant_within_load", "fabd_node.grant_within_load"), (crate::reserves::TABLE_KEY, "fabd_node.reserves"),
    ("witness.core", "fabd_node.witness_core"),
];

/// The fleet setting the door writes `key` from into fabd.json at each pass, when the door owns `key` (DOOR_POLICY): a
/// live config.set of it would come back as the door's value at its next pass, so config.set refuses it and names this.
pub fn door_setting(key: &str) -> Option<&'static str> { DOOR_POLICY.iter().find(|(k, _)| *k == key).map(|(_, s)| *s) }

const INHERIT: &[&str] = &[
    "fabd_node.busy_window_s", "fabd_node.gc_docker_bind_roots", "fabd_node.grant_within_load", "fabd_node.reserves",
    "fabd_node.reboot_auto", "fabd_node.reboot_boxes", "fabd_node.reboot_check_repo", "fabd_node.reboot_report", "fabd_node.reboot_seats_argv", "fabd_node.reboot_windows",
    "fabd_node.reboot_window_tz", "fabd_node.reboot_drain_max_s", "fabd_node.reboot_back_wait_s",
    "fabd_node.reboot_back_waits", "fabd_node.reboot_defer_paths", "fabd_node.reboot_defer_procs",
    "fabd_node.reboot_page_argv", "fabd_node.reboot_intent_argv",
];

const NON_INHERIT: &[&str] = &[
    "fabd_node.host", "fabd_node.root", "fabd_node.unit", "fabd_node.ssh", "fabd_node.ready_s",
    "fabd_node.onboard_fleets", "fabd_node.box_fleet", "fabd_node.grants", "fabd_node.admin_token",
    "fabd_node.keep_releases", "fabd_node.hotfix_hold", "fabd_node.witness_core", "fabd_node.front_host",
    "fabd_node.front_unit", "fabd_node.front_cpu_weight", "fabd_node.front_nice", "fabd_node.front_memory_low_gb",
    "fabd_node.data_host", "fabd_node.node_logins", "fabd_node.ssh_includes", ESTATE_ROOT_KEY,
    DEFER_RUNNING_KEY, DEFER_MAX_KEY, DEFER_DRAIN_KEY, "fabd_node.timeout_s", FENCE_REQUIRED_KEY, FENCE_ROOM_KEY,
    RESTART_INTERVAL_KEY,
];

/// The value fabd.json must state for placement.disk_claims_written, and the restarted fabd must run, before a pass lifts the boot fence (lift_dispatch_fence).
const FENCE_REQUIRED_KEY: &str = "fabd_node.required_disk_claims_written";
/// The chat room a fence the pass could not lift pages (fleet chat post --room).
const FENCE_ROOM_KEY: &str = "fabd_node.fence_alarm_room";
const FENCED_KEY: &str = "placement.disk_claims_written";

const ESTATE_ROOT_KEY: &str = "release.follow.estate_root";
const ESTATE_ROOT_LEGACY: &str = "release.follow.estate_root";
const ESTATE_ROOT_DEFAULT: &str = "{global}/artifacts/fleet/runtime";
/// fabd_node.root's shipped default: fabd's tree (`state/` is its --state-root) under the fleet home, so it is one
/// of the datastores a reboot or hub move carries with ~/.fleet. A site's override may name any path; `{global}`,
/// `{fleet}` and a leading `~` expand as the estate root's do (expand_home_path).
pub(crate) const ROOT_DEFAULT: &str = "{global}/fabd";

const DEFER_RUNNING_KEY: &str = "fabd_node.defer_restart_running_s";
/// The longest a pass holds a restart it owes: past it the pass drains fabd (DEFER_DRAIN_KEY) and restarts, so a busy fab never pins a release.
const DEFER_MAX_KEY: &str = "fabd_node.defer_restart_max_s";
/// The drain at the ceiling, in seconds: the pass pauses fabd's dispatch (admin.dispatch, the lease a rollback takes)
/// and waits up to this long, inside its own run (fabd_node.timeout_s bounds it), for the jobs past
/// DEFER_RUNNING_KEY that a restart would end to finish; then it restarts, and those still running requeue. 0 restarts at
/// the ceiling at once.
const DEFER_DRAIN_KEY: &str = "fabd_node.defer_drain_max_s";
/// How often a draining pass reads fabd's jobs and renews its pause (the lease lasts fabd.rollback_pause_ttl_s, 120 s).
const DRAIN_POLL: Duration = Duration::from_secs(10);
/// What a draining pass keeps of fabd_node.timeout_s for itself, past the restart's own budget.
const DRAIN_PASS_MARGIN_S: u64 = 60;
/// The least time, in seconds, between two restarts of fabd beside the front: a restart owed sooner after the last
/// one (follow.jsonl's newest restart row) is held in the owed-restart mark and goes on the first pass past it, so
/// a burst of releases that change fabd costs one restart, not one each. 0 never holds.
const RESTART_INTERVAL_KEY: &str = "fabd_node.restart_min_interval_s";
const RESTART_INTERVAL_DEFAULT_S: i64 = 3600;
/// `<fabd_node.root>/<this>`: the restart a pass owes and held, and since when (`{"release": <sha>, "since": <epoch s>, "unit_sha256": <the unit fabd runs>, "policy": <a policy change is owed>}`).
/// The unit and policy are written before the hold, so this file, not their diff, is what makes the next pass restart.
const DEFER_MARK: &str = "follow-defer.json";

pub(crate) type Conf = BTreeMap<String, Value>;
type FlagMap = BTreeMap<String, Vec<String>>;
type ParsedFlags = (FlagMap, BTreeSet<String>, Vec<String>);

fn default_value(key: &str) -> Option<Value> {
    Some(match key {
        "fabd_node.host" | "fabd_node.box_fleet" | "fabd_node.witness_core"
        | "fabd_node.front_host" | "fabd_node.data_host" => json!(""),
        "fabd_node.root" => json!(ROOT_DEFAULT), "fabd_node.unit" => json!("fabd-fabd-rb"),
        "fabd_node.ssh" => json!(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]),
        "fabd_node.ready_s" => json!(60), "fabd_node.onboard_fleets" | "fabd_node.grants" => json!([]),
        "fabd_node.admin_token" => json!("state/credentials/domain-admin.token"),
        "fabd_node.keep_releases" => json!(10), "fabd_node.hotfix_hold" | "fabd_node.node_logins" => json!(true),
        "fabd_node.front_unit" => json!("fleet-fabd"), "fabd_node.front_cpu_weight" => json!(1000),
        "fabd_node.front_nice" => json!(0), "fabd_node.front_memory_low_gb" => json!(2),
        "fabd_node.ssh_includes" => json!(["~/.ssh/config", "/etc/ssh/ssh_config"]),
        ESTATE_ROOT_KEY => json!(ESTATE_ROOT_DEFAULT),
        DEFER_RUNNING_KEY => json!(300), DEFER_MAX_KEY => json!(1800), DEFER_DRAIN_KEY => json!(300), "fabd_node.timeout_s" => json!(600),
        RESTART_INTERVAL_KEY => json!(RESTART_INTERVAL_DEFAULT_S),
        FENCE_REQUIRED_KEY => json!(false), FENCE_ROOM_KEY => json!(crate::node_defaults::FENCE_ALARM_ROOM),
        _ => return None,
    })
}

pub(crate) fn read_text(path: &Path) -> io::Result<String> {
    String::from_utf8(read_regular(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
fn read_text_opt(path: &Path) -> io::Result<Option<String>> {
    match read_text(path) { Ok(t) => Ok(Some(t)), Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None), Err(e) => Err(e) }
}
fn canon(p: &Path) -> PathBuf { fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }
fn release_name(p: &Path) -> String { p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() }
pub(crate) fn head_chars(s: &str, max: usize) -> &str {
    if s.len() <= max { return s; }
    let mut i = max;
    while !s.is_char_boundary(i) { i -= 1; }
    &s[..i]
}
fn obj_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn val_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }
fn json_words(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}
fn parse_json_obj(text: &str, bad_json: impl FnOnce(serde_json::Error) -> String, non_obj: &str) -> Result<Map<String, Value>, String> {
    serde_json::from_str::<Value>(text).map_err(bad_json)?.as_object().cloned().ok_or_else(|| non_obj.to_string())
}
pub(crate) fn pretty_canonical_json(v: &Value, label: &str) -> Result<String, String> {
    serde_json::to_string_pretty(&canonicalize_json(v)).map(|s| s + "\n").map_err(|e| format!("serializing {label}: {e}"))
}
fn is_safe_ascii(s: &str, extra: &[u8]) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

pub(crate) fn load_settings(fleet_home: &Path) -> Result<Conf, String> {
    let path = fleet_home.join("_global").join("settings.json");
    let flat = match read_text_opt(&path).map_err(|e| format!("fabd-node: reading {}: {e}", path.display()))? {
        Some(text) => serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("fabd-node: {}: invalid JSON: {e}", path.display()))?.as_object().cloned().unwrap_or_default(),
        None => Map::new(),
    };
    // A value past its --until is the one before it, as every other reader of the file has it.
    let flat = fleetd_infra::settings_until::until_view(&flat, now_epoch_s() as f64);
    let mut conf = Conf::new();
    for &k in NON_INHERIT {
        let raw = flat.get(k).or_else(|| (k == ESTATE_ROOT_KEY).then(|| flat.get(ESTATE_ROOT_LEGACY)).flatten());
        if let Some(v) = raw.cloned().or_else(|| default_value(k)) {
            conf.insert(k.to_string(), v);
        }
    }
    for &k in INHERIT { if let Some(v) = flat.get(k) { conf.insert(k.to_string(), v.clone()); } }
    if let Some(Value::String(raw)) = conf.get("fabd_node.root") {
        let root = expand_home_path(raw, fleet_home);
        conf.insert("fabd_node.root".into(), Value::String(root));
    }
    Ok(conf)
}

/// A path setting under the fleet home (`fleet_home`), resolved by expand_fleet_path.
pub(crate) fn expand_home_path(raw: &str, fleet_home: &Path) -> String { expand_fleet_path(raw, &fleet_home.join("_global")) }

/// A path setting as release_follower.rs `expand` reads one: `{global}` the fleet-global directory `global`, `{fleet}` its
/// parent (the fleet home), a leading `~` the home. The one resolution of fabd_node.root (shipped `{global}/fabd`):
/// this file's unit render, fabd_state.rs, and fleetd-front's fab_share.rs and fab_alarm.rs read it through here, so
/// every reader names the directory the unit's --state-root runs on; the deployment helper homeroots.py keeps the same three rules
/// (its test_homeroots.py parity cases).
pub fn expand_fleet_path(raw: &str, global: &Path) -> String {
    let fleet = global.parent().unwrap_or(global);
    let raw = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (raw.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", home.to_string_lossy()),
        _ => raw,
    }
}

pub(crate) use fleetd_infra::shell::quote as sh_quote;
pub(crate) fn conf_str<'a>(c: &'a Conf, k: &str) -> &'a str { c.get(k).and_then(Value::as_str).unwrap_or("") }
pub(crate) fn conf_i64(c: &Conf, k: &str, d: i64) -> i64 { c.get(k).and_then(Value::as_i64).unwrap_or(d) }
fn conf_bool(c: &Conf, k: &str, d: bool) -> bool { c.get(k).and_then(Value::as_bool).unwrap_or(d) }
fn conf_words(c: &Conf, k: &str) -> Vec<String> { json_words(c.get(k)) }
fn place(c: &Conf) -> &str { let f = conf_str(c, "fabd_node.front_host"); if f.is_empty() { conf_str(c, "fabd_node.host") } else { f } }
pub(crate) fn tail_chars(s: &str, max: usize) -> &str {
    if s.len() <= max { return s; }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) { i += 1; }
    &s[i..]
}
fn is_native_elf(release: &Path) -> bool { matches!(read_regular(&release.join("bin").join("fabd")), Ok(b) if b.starts_with(b"\x7fELF")) }
pub(crate) fn now_utc_iso() -> String { UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_else(|| "1970-01-01T00:00:00Z".into()) }

// ---------------------------------------------------------------------------
// Remote / local shell execution (bounded, zero Python)
// ---------------------------------------------------------------------------

enum RemoteErr { Timeout, Os(Option<i32>) }

fn remote_err_text(e: RemoteErr) -> String {
    match e { RemoteErr::Timeout => "timed out".into(), RemoteErr::Os(c) => format!("OS error (errno {c:?})") }
}
fn valid_ssh_host(host: &str) -> bool { !host.is_empty() && !host.starts_with('-') && !host.bytes().any(|b| b <= 0x20 || b == 0x7f) }
fn valid_unit_filename(name: &str) -> bool {
    valid_ssh_host(name) && !name.contains(['/', '\\', '\0']) && name != "." && !name.contains("..")
}
fn check_node_target<'a>(conf: &'a Conf, prefix: &str) -> Result<(&'a str, &'a str, &'a str), String> {
    let (host, root, unit) = (conf_str(conf, "fabd_node.host"), conf_str(conf, "fabd_node.root"), conf_str(conf, "fabd_node.unit"));
    if !valid_ssh_host(host) { return Err(format!("{prefix}: invalid fabd_node.host {host:?}")); }
    if !valid_unit_filename(unit) { return Err(format!("{prefix}: invalid fabd_node.unit {unit:?}")); }
    Ok((host, root, unit))
}

/// Explicit per-call environment overrides for [`tick_main_with_env`], allowing callers and tests to inject
/// `PATH`, `FLEET_USER_UNIT_DIR`, and fake-tool variables without mutating process-wide environment variables.
#[derive(Debug, Clone, Default)]
pub struct TickEnv {
    pub path: Option<String>,
    pub unit_dir: Option<PathBuf>,
    pub extra: BTreeMap<String, String>,
}

thread_local! {
    static TICK_ENV: std::cell::RefCell<Option<TickEnv>> = const { std::cell::RefCell::new(None) };
}

struct TickEnvGuard(Option<TickEnv>);

impl Drop for TickEnvGuard {
    fn drop(&mut self) {
        TICK_ENV.with(|cell| *cell.borrow_mut() = self.0.take());
    }
}

pub(crate) fn apply_tick_env(cmd: &mut Command) {
    TICK_ENV.with(|cell| {
        if let Some(env) = cell.borrow().as_ref() {
            if let Some(path) = &env.path {
                cmd.env("PATH", path);
            }
            if let Some(unit_dir) = &env.unit_dir {
                cmd.env("FLEET_USER_UNIT_DIR", unit_dir);
            }
            for (k, v) in &env.extra {
                cmd.env(k, v);
            }
        }
    });
}

fn remote_raw(conf: &Conf, script: &str, stdin: Option<&[u8]>, timeout_s: u64) -> Result<(i32, String), RemoteErr> {
    let mut cmd = if !conf_str(conf, "fabd_node.front_host").is_empty() {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    } else {
        let host = conf_str(conf, "fabd_node.host");
        if !valid_ssh_host(host) { return Err(RemoteErr::Os(Some(22))); }
        let ssh = conf_words(conf, "fabd_node.ssh");
        let Some((prog, rest)) = ssh.split_first() else { return Err(RemoteErr::Os(None)); };
        let mut c = Command::new(prog);
        c.args(rest).arg(host).arg(format!("sh -c {}", sh_quote(script)));
        c
    };
    apply_tick_env(&mut cmd);
    let done = capped(&mut cmd, stdin, Duration::from_secs(timeout_s), CHILD_CAP_BYTES).map_err(|e| RemoteErr::Os(e.raw_os_error()))?;
    if !done.finished() { return Err(RemoteErr::Timeout); }
    let code = done.code().unwrap_or(1);
    let mut combined = done.out;
    combined.extend_from_slice(&done.err);
    Ok((code, String::from_utf8_lossy(&combined).trim().to_string()))
}

pub(crate) fn remote(conf: &Conf, script: &str, stdin: Option<&[u8]>, timeout_s: u64) -> (i32, String) {
    match remote_raw(conf, script, stdin, timeout_s) {
        Ok(pair) => pair,
        Err(e) => (if matches!(e, RemoteErr::Timeout) { 124 } else { 127 }, remote_err_text(e)),
    }
}

fn remote_write_atomic(conf: &Conf, path: &str, mode: u32, data: &[u8]) -> Result<(), String> {
    let parent = Path::new(path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into());
    let script = format!(
        "set -e; mkdir -p {}; tmp={}.door-$$; trap 'rm -f \"$tmp\"' EXIT; cat > \"$tmp\"; chmod {:04o} \"$tmp\"; mv -T \"$tmp\" {}; trap - EXIT",
        sh_quote(&parent), sh_quote(path), mode & 0o777, sh_quote(path)
    );
    let (rc, said) = remote(conf, &script, Some(data), REMOTE_TIMEOUT_S);
    if rc != 0 { Err(format!("rc {rc}: {}", tail_chars(&said, 300))) } else { Ok(()) }
}

// ---------------------------------------------------------------------------
// Tree rows & sha256 digest
// ---------------------------------------------------------------------------

fn walk_rows(top: &Path, here: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> io::Result<()> {
    let mut entries: Vec<String> = fs::read_dir(here)?.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect::<io::Result<_>>()?;
    entries.sort();
    let mut subdirs = Vec::new();
    for name in entries {
        let path = here.join(&name);
        let rel = path.strip_prefix(top).map_err(|e| io::Error::other(e.to_string()))?.to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let mut row = format!("l {rel} ").into_bytes();
            row.extend_from_slice(fs::read_link(&path)?.as_os_str().as_bytes());
            out.insert(rel, row);
        } else if meta.is_dir() {
            let row = format!("d {rel}").into_bytes();
            out.insert(rel, row);
            subdirs.push(path);
        } else {
            let (hash, exec) = (sha256_hex(&read_regular(&path)?), u8::from(meta.permissions().mode() & 0o100 != 0));
            let row = format!("f {rel} {exec} {hash}").into_bytes();
            out.insert(rel, row);
        }
    }
    for sub in subdirs { walk_rows(top, &sub, out)?; }
    Ok(())
}

fn tree_rows(top: &Path) -> io::Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    walk_rows(top, top, &mut out)?;
    Ok(out)
}

fn tree_digest(top: &Path) -> io::Result<String> {
    let map = tree_rows(top)?;
    let mut vals: Vec<&Vec<u8>> = map.values().collect();
    vals.sort();
    let mut h = Sha256Running::new();
    for row in vals { h.update(row); h.update(b"\n"); }
    Ok(h.hexdigest())
}

fn remote_rows_script(dir: &str) -> String {
    format!(
        "set -e; cd {} && find . -mindepth 1 | LC_ALL=C sort | while IFS= read -r p; do r=${{p#./}}; \
         if [ -L \"$p\" ]; then printf 'l %s %s\\n' \"$r\" \"$(readlink -- \"$p\")\"; \
         elif [ -d \"$p\" ]; then printf 'd %s\\n' \"$r\"; \
         else case \"$(stat -c '%A' -- \"$p\")\" in ???[xs]*) x=1;; *) x=0;; esac; \
         h=$(sha256sum -- \"$p\"); printf 'f %s %s %s\\n' \"$r\" \"$x\" \"${{h%% *}}\"; fi; done",
        sh_quote(dir)
    )
}

fn remote_digest(conf: &Conf, dir: &str) -> (i32, String) {
    remote(conf, &format!("({}) | LC_ALL=C sort | sha256sum | awk '{{print $1}}'", remote_rows_script(dir)), None, REMOTE_TIMEOUT_S)
}

fn is_safe_rel_path(rel: &str) -> bool {
    !rel.is_empty() && !rel.starts_with('/') && !rel.contains('\0')
        && rel.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn parse_remote_rows(output: &str) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    for line in output.lines().filter(|l| !l.is_empty()) {
        if line.as_bytes().get(1) != Some(&b' ') { return None; }
        let rest = &line[2..];
        let rel = match line.as_bytes()[0] {
            b'd' => rest,
            b'l' => rest.split_once(' ')?.0,
            b'f' => {
                let (before, hash) = rest.rsplit_once(' ')?;
                let (rel, bit) = before.rsplit_once(' ')?;
                if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || (bit != "0" && bit != "1") { return None; }
                rel
            }
            _ => return None,
        };
        if !is_safe_rel_path(rel) { return None; }
        out.insert(rel.to_string(), line.as_bytes().to_vec());
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Door policy & node SSH logins
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LoginSpec { user: Option<String>, identity: Option<String> }

const PRIOR_FLOAT_POLICY_KEYS: &[&str] = &[
    "admit.circuit_headroom", "dispatch.load_fall_wake_cores", "fab.learn_factor",
    "fab.learn_family_factor", "fab.learn_family_quantile", "fab.learn_family_trial_share",
    "fab.overrun_move_min_gain", "job.grant_release_grow_share", "job.grant_release_margin",
    "job.memory_high_ask_factor", "job.memory_max_ask_factor", "job.top_sample_s",
    "job.underuse_share", "monitor.min_poll_s", "node.autosleep_load_max",
    "node.compute_memory_percent", "node.gc_store_share_min", "placement.admit_overcommit_max",
    "placement.finish_spread_max", "placement.gate_floor.min_core_speed",
    "placement.gate_max_runq_per_core", "placement.land_max_load_per_thread",
    "placement.learned_claim_max_factor", "placement.meter_factor", "placement.rank_tie_margin",
    "placement.role_weight", "placement.saturation_load_per_thread",
    "placement.timing_max_load_per_thread",
];

fn default_float_policy_keys() -> BTreeSet<String> {
    PRIOR_FLOAT_POLICY_KEYS.iter().map(|&k| k.to_string()).collect()
}

fn coerce_json_float(v: &Value) -> Value {
    const MAX_EXACT_F64_INT: i64 = 1_i64 << 53;
    let Value::Number(n) = v else { return v.clone(); };
    if n.is_f64() { return v.clone(); }
    n.as_i64()
        .filter(|&i| (-MAX_EXACT_F64_INT..=MAX_EXACT_F64_INT).contains(&i))
        .and_then(|i| Number::from_f64(i as f64))
        .map_or_else(|| v.clone(), Value::Number)
}

struct DoorPolicyDoc { set: Map<String, Value>, drop: Vec<String>, logins: Option<Vec<String>>, float_keys: BTreeSet<String> }

fn release_service_defaults_opt(release: &Path) -> Option<Map<String, Value>> {
    read_text(&release.join("fabd").join("defaults.json")).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("service").and_then(Value::as_object).cloned())
}

fn release_service_defaults(release: &Path) -> Map<String, Value> {
    release_service_defaults_opt(release).unwrap_or_default()
}

fn door_policy(conf: &Conf, release: &Path) -> DoorPolicyDoc {
    let (mut set, mut drop, mut float_keys) = (Map::new(), Vec::new(), default_float_policy_keys());
    match release_service_defaults_opt(release) {
        Some(known) => {
            float_keys.extend(known.iter().filter(|(_, v)| v.is_f64()).map(|(k, _)| k.clone()));
            for &(key, setting) in DOOR_POLICY {
                let value = if key == "node.scheduler_host" { Some(Value::String(place(conf).to_string())) }
                    else { conf.get(setting).cloned().or_else(|| known.get(key).cloned()) };
                match (known.get(key), value) {
                    (Some(kv), Some(v)) => {
                        let v = if kv.is_f64() { coerce_json_float(&v) } else { v };
                        if v != *kv { set.insert(key.to_string(), v); } else { drop.push(key.to_string()); }
                    }
                    _ => drop.push(key.to_string()),
                }
            }
        }
        None => {
            for &(key, setting) in DOOR_POLICY {
                let host = (key == "node.scheduler_host").then(|| Value::String(place(conf).to_string())).filter(|h| h != "");
                match host.as_ref().or_else(|| conf.get(setting)).filter(|&v| !v.is_null() && default_value(setting).as_ref() != Some(v)) {
                    Some(v) => { set.insert(key.to_string(), if float_keys.contains(key) { coerce_json_float(v) } else { v.clone() }); }
                    None => drop.push(key.to_string()),
                }
            }
        }
    }
    let logins = conf_bool(conf, "fabd_node.node_logins", true).then(|| conf_words(conf, "fabd_node.ssh_includes"));
    DoorPolicyDoc { set, drop, logins, float_keys }
}

fn is_login_host(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphanumeric()) && b.all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}
fn is_login_user(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_lowercase() || c == b'_') && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(&c))
}
fn is_login_identity(s: &str) -> bool { is_safe_ascii(s, b"._/~+-") }
fn is_login_include(s: &str) -> bool { is_safe_ascii(s, b"._/~+*-") }

fn parse_login_rows(text: &str, label: &str) -> Result<Vec<(String, LoginSpec)>, String> {
    let doc: toml::Table = toml::from_str(text).map_err(|e| format!("node inventory {label}: invalid TOML: {e}"))?;
    let mut out: Vec<(String, LoginSpec)> = Vec::new();
    let Some(nodes) = doc.get("node").and_then(toml::Value::as_array) else { return Ok(out); };
    for tbl in nodes.iter().filter_map(toml::Value::as_table) {
        if !tbl.contains_key("login") || tbl.get("status").and_then(toml::Value::as_str) == Some("decommissioned") { continue; }
        let host_opt = tbl.get("host").and_then(toml::Value::as_str);
        let where_s = format!("node inventory {label}: {} login", host_opt.unwrap_or("None"));
        let Some(host) = host_opt.filter(|h| is_login_host(h)) else { return Err(format!("{where_s}: the host {:?} is not a plain host name", tbl.get("host"))); };
        let Some(lt) = tbl.get("login").and_then(toml::Value::as_table).filter(|t| !t.is_empty() && t.keys().all(|k| k == "user" || k == "identity")) else {
            return Err(format!("{where_s} must be a table of user and/or identity"));
        };
        let mut spec = LoginSpec::default();
        if let Some(u) = lt.get("user") { spec.user = Some(u.as_str().filter(|s| is_login_user(s)).ok_or_else(|| format!("{where_s}.user {u:?} is not plain ssh config text"))?.to_string()); }
        if let Some(id) = lt.get("identity") { spec.identity = Some(id.as_str().filter(|s| is_login_identity(s)).ok_or_else(|| format!("{where_s}.identity {id:?} is not plain ssh config text"))?.to_string()); }
        if let Some((_, prev)) = out.iter_mut().find(|(h, _)| h == host) { *prev = spec; } else { out.push((host.to_string(), spec)); }
    }
    Ok(out)
}

fn render_logins(logins: &[(String, LoginSpec)], includes: &[String]) -> Result<String, String> {
    let bad: Vec<&String> = includes.iter().filter(|p| !is_login_include(p)).collect();
    if !bad.is_empty() { return Err(format!("fabd_node.ssh_includes {bad:?} is not plain ssh config text")); }
    let mut lines = vec![format!("{} (`fleetd tick fabd_node`) from the inventory rows' `login`; a hand edit goes.", crate::node_contact::RENDERED_LOGINS)];
    for (host, login) in logins {
        lines.push(format!("Host {host}"));
        if let Some(u) = &login.user { lines.push(format!("    User {u}")); }
        if let Some(id) = &login.identity { lines.push(format!("    IdentityFile {id}")); lines.push("    IdentitiesOnly yes".into()); }
    }
    lines.push("Host *".into());
    for inc in includes { lines.push(format!("Include {inc}")); }
    Ok(lines.join("\n") + "\n")
}

pub(crate) fn own_config(argv: &[String]) -> Option<&str> {
    for (i, w) in argv.iter().enumerate() {
        if w == "-F" { return argv.get(i + 1).map(String::as_str); }
        if let Some(rest) = w.strip_prefix("-F").filter(|r| !r.is_empty()) { return Some(rest); }
    }
    None
}

// writes: fleet's own
fn apply_logins_with_io<R, W, D>(
    conf: &mut Map<String, Value>, state_dir: &str, includes: &[String],
    mut read_file: R, mut write_file: W, mut remove_file: D, say: &mut dyn FnMut(&str),
) -> Result<bool, String>
where R: FnMut(&str) -> Result<Option<String>, String>, W: FnMut(&str, &str) -> Result<(), String>, D: FnMut(&str) -> Result<(), String> {
    let cfg_path = Path::new(state_dir).join(LOGIN_CONFIG).to_string_lossy().into_owned();
    let mut runners: Vec<String> = conf.get("executors").and_then(Value::as_object).map(|m| {
        m.iter().filter(|(_, ex)| val_str(ex, "driver") == Some(LOGIN_DRIVER)).map(|(k, _)| k.clone()).collect()
    }).unwrap_or_default();
    runners.sort();
    let mut logins: Vec<(String, LoginSpec)> = Vec::new();
    let mut owned: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in &runners {
        let ex = conf["executors"][name].as_object().cloned().unwrap_or_default();
        let argv = { let w = json_words(ex.get("ssh")); if w.is_empty() { vec!["ssh".into()] } else { w } };
        if let Some(other) = own_config(&argv).filter(|&o| o != cfg_path) {
            say(&format!("WARNING: executor {name} reads its own ssh config {other}, so the door renders no node logins for it"));
            continue;
        }
        if let Some(nf) = obj_str(&ex, "nodes_file").filter(|s| !s.is_empty()) {
            let full = Path::new(state_dir).join(nf).to_string_lossy().into_owned();
            if let Some(text) = read_file(&full)? {
                for (host, login) in parse_login_rows(&text, &full)? {
                    if let Some((_, prev)) = logins.iter().find(|(h, _)| h == &host) {
                        if prev != &login { return Err(format!("node inventories name two logins for {host}: {prev:?} and {login:?}")); }
                    } else { logins.push((host, login)); }
                }
            }
        }
        owned.insert(name.clone(), argv);
    }
    let text = (!logins.is_empty()).then(|| render_logins(&logins, includes)).transpose()?;
    let mut changed = false;
    if text != read_file(&cfg_path)? {
        match &text {
            None => { remove_file(&cfg_path)?; say(&format!("door logins: removed {cfg_path}: no inventory row names a login")); }
            Some(body) => {
                write_file(&cfg_path, body)?;
                let sum = logins.iter().map(|(h, l)| format!("{h} as {}", l.user.as_deref().unwrap_or("its own user"))).collect::<Vec<_>>().join(", ");
                say(&format!("door logins: wrote {cfg_path}: {sum}"));
            }
        }
        changed = true;
    }
    for (name, argv) in owned {
        let (mut bare, mut skip) = (Vec::new(), false);
        for w in &argv { if !skip && !w.starts_with("-F") { bare.push(w.clone()); } skip = w == "-F"; }
        let mut want = Vec::new();
        if let Some(first) = bare.first() { want.push(first.clone()); }
        if text.is_some() { want.extend(["-F".into(), cfg_path.clone()]); }
        if bare.len() > 1 { want.extend_from_slice(&bare[1..]); }
        if want == argv { continue; }
        if let Some(ex) = conf.get_mut("executors").and_then(Value::as_object_mut).and_then(|m| m.get_mut(&name)).and_then(Value::as_object_mut) {
            ex.insert("ssh".into(), json!(want));
        }
        say(&format!("door logins: executor {name} ssh = {}", want.join(" ")));
        changed = true;
    }
    Ok(changed)
}

fn apply_policy_core<R, W, D>(
    conf_text: Option<String>, state_dir: &str, doc: &DoorPolicyDoc,
    read_file: R, write_file: W, remove_file: D, say: &mut dyn FnMut(&str),
) -> Result<Option<String>, String>
where R: FnMut(&str) -> Result<Option<String>, String>, W: FnMut(&str, &str) -> Result<(), String>, D: FnMut(&str) -> Result<(), String> {
    // The scheduler's host is written of itself: without a file to follow it is no setting left unwritten.
    let Some(raw) = conf_text else { return if doc.set.keys().all(|k| k == "node.scheduler_host") { Ok(None) } else { Err("fabd.json does not exist".into()) }; };
    let mut root = parse_json_obj(&raw, |e| format!("invalid fabd.json: {e}"), "fabd.json root must be a JSON object")?;
    let held = root.get("policy").and_then(Value::as_object).cloned().unwrap_or_default();
    let owned: BTreeSet<&str> = DOOR_POLICY.iter().map(|(k, _)| *k).collect();
    let unowned: Vec<String> = held.keys().filter(|k| !owned.contains(k.as_str())).map(|k| format!("policy.{k}")).collect();
    if !unowned.is_empty() { say(&format!("WARNING: hand-set policy keys outside door ownership: {} (preserved)", unowned.join(", "))); }
    let drop_set: BTreeSet<&str> = doc.drop.iter().map(String::as_str).collect();
    let mut policy: Map<String, Value> = held.iter().filter(|(k, _)| !drop_set.contains(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    for (k, v) in &doc.set {
        let mut value = v.clone();
        if k == crate::reserves::TABLE_KEY {
            // Fleet settings carry structured lists as JSON text; the policy command can supply the array directly.
            // Validate with the daemon's parser before writing anything, including adjacent login files.
            if let Some(raw) = v.as_str() {
                value = serde_json::from_str(raw).map_err(|e| format!("fabd_node.reserves: invalid JSON: {e}"))?;
            }
            crate::reserves::parse_table(&value).map_err(|e| format!("fabd_node.reserves: {e}"))?;
        }
        policy.insert(k.clone(), value);
    }
    for (k, v) in &mut policy {
        if doc.float_keys.contains(k) { *v = coerce_json_float(v); }
    }
    let logins_changed = doc.logins.as_deref().map_or(Ok(false), |inc| apply_logins_with_io(&mut root, state_dir, inc, read_file, write_file, remove_file, say))?;
    if policy == held && !logins_changed { return Ok(None); }
    for key in held.keys().chain(policy.keys()).collect::<BTreeSet<_>>() {
        match (held.get(key), policy.get(key)) {
            (Some(old), None) => {
                let setting = DOOR_POLICY.iter().find(|(k, _)| *k == key.as_str()).map_or("its setting", |(_, s)| *s);
                say(&format!("door policy: removed {key} (was {}): {setting} is unset or the release default; set it to keep a value", serde_json::to_string(old).unwrap_or_default()));
            }
            (None, Some(new)) => say(&format!("door policy: set {key} = {}", serde_json::to_string(new).unwrap_or_default())),
            (Some(old), Some(new)) if old != new => say(&format!("door policy: set {key} = {} (was {})", serde_json::to_string(new).unwrap_or_default(), serde_json::to_string(old).unwrap_or_default())),
            _ => {}
        }
    }
    root.insert("policy".into(), Value::Object(policy));
    pretty_canonical_json(&Value::Object(root), "fabd.json").map(Some)
}

// writes: fleet's own
pub(crate) fn write_private_local(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("creating {}: {e}", p.display()))?; }
    replace_atomic(path, text.as_bytes(), ReplaceOptions { mode: mode & 0o777 }).map_err(|e| format!("writing {}: {e}", path.display()))
}

// writes: fleet's own
fn write_policy_local(path: &Path, doc: &DoorPolicyDoc, say: &mut dyn FnMut(&str)) -> Result<bool, String> {
    let raw = read_text_opt(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mode = if raw.is_some() { fs::symlink_metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600) } else { 0o600 };
    let state_dir = canon(path.parent().unwrap_or_else(|| Path::new("."))).to_string_lossy().into_owned();
    let updated = apply_policy_core(
        raw, &state_dir, doc,
        |p| read_text_opt(Path::new(p)).map_err(|e| format!("reading {p}: {e}")),
        |p, body| write_private_local(Path::new(p), body, 0o600),
        |p| fs::remove_file(p).map_err(|e| format!("removing {p}: {e}")),
        say,
    )?;
    if let Some(text) = updated { write_private_local(path, &text, mode)?; return Ok(true); }
    Ok(false)
}

fn remote_read_opt(conf: &Conf, path: &str) -> Result<Option<(String, u32)>, String> {
    let script = format!("if [ ! -e {p} ]; then exit 44; fi; stat -c '%a' -- {p}; cat -- {p}", p = sh_quote(path));
    let (rc, out) = remote(conf, &script, None, REMOTE_TIMEOUT_S);
    if rc == 44 { return Ok(None); }
    if rc != 0 { return Err(format!("reading {path} failed (rc {rc}): {}", tail_chars(&out, 300))); }
    let (mode_line, body) = out.split_once('\n').unwrap_or((&out, ""));
    Ok(Some((body.to_string(), u32::from_str_radix(mode_line.trim(), 8).unwrap_or(0o600))))
}

fn apply_policy(conf: &Conf, release: &Path, say: &mut dyn FnMut(&str)) -> Result<bool, String> {
    let (doc, root) = (door_policy(conf, release), conf_str(conf, "fabd_node.root"));
    let fabd_json = format!("{root}/state/fabd.json");
    let mut lines: Vec<String> = Vec::new();
    let err_wrap = |e: String| format!("fabd-node: writing the door's policy into {}:{fabd_json} failed: {e}", place(conf));
    let changed = if !conf_str(conf, "fabd_node.front_host").is_empty() {
        write_policy_local(Path::new(&fabd_json), &doc, &mut |l| lines.push(l.to_string())).map_err(err_wrap)?
    } else {
        let (raw, mode) = remote_read_opt(conf, &fabd_json).map_err(err_wrap)?.map_or((None, 0o600), |(b, m)| (Some(b), m));
        let updated = apply_policy_core(
            raw, &format!("{root}/state"), &doc,
            |p| Ok(remote_read_opt(conf, p)?.map(|(b, _)| b)),
            |p, b| remote_write_atomic(conf, p, 0o600, b.as_bytes()),
            |p| { let (rc, s) = remote(conf, &format!("rm -f -- {}", sh_quote(p)), None, REMOTE_TIMEOUT_S); if rc != 0 { Err(format!("rm {p} failed (rc {rc}): {s}")) } else { Ok(()) } },
            &mut |l| lines.push(l.to_string()),
        ).map_err(err_wrap)?;
        if let Some(text) = updated { remote_write_atomic(conf, &fabd_json, mode, text.as_bytes()).map_err(err_wrap)?; true } else { false }
    };
    for line in lines { say(&format!("fabd-node: {line}")); }
    Ok(changed)
}


pub(crate) fn toml_to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s.clone()),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Datetime(dt) => Value::String(dt.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(t.iter().map(|(k, val)| (k.clone(), toml_to_json(val))).collect()),
    }
}

/// A node catalog's rows: (host, its `[node.disk]` table).
type NodeDiskRows = Vec<(String, Map<String, Value>)>;

/// Every live `[[node]]` row of the node catalog (`<fab home>/nodes.toml`), as (host, its `[node.disk]` table, empty when
/// it has none). A decommissioned row is no node. Err: the catalog is there and does not read, which says nothing of its nodes.
fn node_disk_rows() -> Result<NodeDiskRows, String> {
    let fab = TICK_ENV
        .with(|cell| cell.borrow().as_ref().and_then(|e| e.extra.get("FAB_HOME")).map(PathBuf::from))
        .or_else(fleetd_infra::fabhome::fab_home);
    let Some(path) = fab.map(|f| f.join("nodes.toml")) else { return Ok(Vec::new()); };
    let Some(text) = read_text_opt(&path).map_err(|e| format!("{}: {e}", path.display()))? else { return Ok(Vec::new()); };
    let doc = toml::from_str::<toml::Table>(&text).map_err(|e| format!("{}: invalid TOML: {}", path.display(), e.message()))?;
    let Some(nodes) = doc.get("node").and_then(toml::Value::as_array) else { return Ok(Vec::new()); };
    Ok(nodes.iter().filter_map(toml::Value::as_table)
        .filter(|tbl| tbl.get("status").and_then(toml::Value::as_str) != Some("decommissioned"))
        .filter_map(|tbl| {
            let host = tbl.get("host").and_then(toml::Value::as_str).filter(|h| !h.is_empty())?;
            let disk = tbl.get("disk").and_then(toml::Value::as_table)
                .and_then(|d| toml_to_json(&toml::Value::Table(d.clone())).as_object().cloned()).unwrap_or_default();
            Some((host.to_owned(), disk))
        })
        .collect())
}

/// A host that may name its own policy file under [`NODE_DISK_DIR`].
fn node_file_name_ok(host: &str) -> bool {
    !host.starts_with('.') && host.len() <= 128 && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_disk_name(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_lowercase()) && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn disk_action_fields(action: &str) -> Option<&'static [&'static str]> {
    Some(match action {
        "reap-unused-images" => &["idle_days", "pressure_idle_days", "stale_containers", "when"],
        "delete-if-identical-to-master" => &["paths", "masters", "idle_days", "pressure_idle_days", "when"],
        "sort-by-content" => &["paths", "idle_days", "pressure_idle_days", "when"],
        _ => return None,
    })
}

fn disk_field_kind(f: &str) -> &'static str {
    match f { "paths" | "masters" => "words", "idle_days" | "pressure_idle_days" => "number", "when" => "when", "stale_containers" => "stale_containers", _ => "text" }
}

fn disk_kind_of(v: &Value) -> &'static str {
    match v { Value::Bool(_) => "bool", Value::Number(n) if n.is_i64() || n.is_u64() => "int", Value::Number(_) => "number", Value::Array(_) => "words", _ => "text" }
}

fn disk_value_error(kind: &str, v: &Value) -> Option<&'static str> {
    match kind {
        "when" => (!matches!(v.as_str(), Some("always" | "pressure"))).then_some("must be one of always, pressure"),
        "stale_containers" => (!matches!(v.as_str(), Some("remove" | "keep"))).then_some("must be one of remove, keep"),
        "verdict" => (!matches!(v.as_str(), Some("keep" | "gc"))).then_some("must be one of keep, gc"),
        "bool" => (!v.is_boolean()).then_some("must be true or false"),
        "int" => (!v.as_i64().is_some_and(|n| n >= 0)).then_some("must be a whole number >= 0"),
        "number" => (!v.as_f64().is_some_and(|n| !v.is_boolean() && n.is_finite() && n >= 0.0)).then_some("must be a number >= 0"),
        "text" => (!v.is_string()).then_some("must be text"),
        _ => (!v.as_array().is_some_and(|a| a.iter().all(|x| x.as_str().is_some_and(|s| !s.is_empty())))).then_some("must be a list of words"),
    }
}
fn check_disk_val(kind: &str, v: &Value, ctx: &str) -> Result<(), String> {
    match disk_value_error(kind, v) { Some(why) => Err(format!("{ctx} {why}")), None => Ok(()) }
}
fn find_obj_mut<'a>(arr: &'a mut [Value], key: &str, want: &str) -> Option<&'a mut Map<String, Value>> {
    arr.iter_mut().find_map(|x| x.as_object_mut().filter(|o| obj_str(o, key) == Some(want)))
}

fn check_disk_policy(pol: &Map<String, Value>, defaults: &BTreeMap<String, &'static str>, w: &str) -> Result<(), String> {
    let mut cnames = BTreeSet::new();
    for cv in pol.get("classes").and_then(Value::as_array).ok_or_else(|| format!("{w}: missing classes"))? {
        let c = cv.as_object().ok_or_else(|| format!("{w}: a class needs a name"))?;
        let name = obj_str(c, "name").filter(|n| is_disk_name(n)).ok_or_else(|| format!("{w}: a class needs a name"))?;
        if !cnames.insert(name) { return Err(format!("{w}: class names repeat: {name}")); }
        let act = obj_str(c, "action").unwrap_or("");
        let fields = disk_action_fields(act).ok_or_else(|| format!("{w}: class {name} has action {act:?}"))?;
        let mut allowed: BTreeSet<&str> = ["name", "action", "owner", "disk"].into_iter().collect();
        allowed.extend(fields);
        if let Some(bad) = c.keys().find(|k| !allowed.contains(k.as_str())) { return Err(format!("{w}: class {name} has unknown field {bad}")); }
        if let Some(miss) = ["name", "action", "owner"].iter().chain(fields).find(|k| !c.contains_key(**k)) { return Err(format!("{w}: class {name} is missing {miss}")); }
        for &k in fields { check_disk_val(disk_field_kind(k), &c[k], &format!("{w}: class {name} {k}"))?; }
        if c.get("pressure_idle_days").and_then(Value::as_f64) > c.get("idle_days").and_then(Value::as_f64) {
            return Err(format!("{w}: class {name} pressure_idle_days exceeds idle_days"));
        }
    }
    let mut rids = BTreeSet::new();
    for rv in pol.get("content").and_then(|c| c.get("rules")).and_then(Value::as_array).ok_or_else(|| format!("{w}: missing content.rules"))? {
        let r = rv.as_object().ok_or_else(|| format!("{w}: invalid content rule"))?;
        let id = obj_str(r, "id").filter(|s| is_disk_name(s)).ok_or_else(|| format!("{w}: invalid content rule id"))?;
        if !rids.insert(id) { return Err(format!("{w}: content rule names repeat: {id}")); }
        let (kind, verdict) = (obj_str(r, "kind").unwrap_or(""), obj_str(r, "verdict").unwrap_or(""));
        if !matches!(kind, "dir" | "file" | "elf") || !matches!(verdict, "keep" | "gc")
            || r.keys().any(|k| !matches!(k.as_str(), "id" | "kind" | "verdict" | "names" | "why")) { return Err(format!("{w}: content rule {id} invalid")); }
        if kind != "elf" && (disk_value_error("words", r.get("names").unwrap_or(&Value::Null)).is_some() || r.get("names").and_then(Value::as_array).is_none_or(Vec::is_empty)) {
            return Err(format!("{w}: content rule {id} needs a list of names"));
        }
    }
    for (role, dv) in pol.get("disks").and_then(Value::as_object).ok_or_else(|| format!("{w}: missing disks"))? {
        let d = dv.as_object().ok_or_else(|| format!("{w}: disk {role} must be an object"))?;
        if !d.get("path").is_some_and(Value::is_string) || ROLE_LEVELS.iter().any(|k| disk_value_error("number", d.get(*k).unwrap_or(&Value::Null)).is_some()) {
            return Err(format!("{w}: disk {role} needs a path and keep_gb, act_gb, alarm_gb"));
        }
        let (keep, act, alarm) = (d["keep_gb"].as_f64().unwrap_or(0.0), d["act_gb"].as_f64().unwrap_or(0.0), d["alarm_gb"].as_f64().unwrap_or(0.0));
        if !(keep >= act && act >= alarm) { return Err(format!("{w}: disk {role} wants keep_gb >= act_gb >= alarm_gb")); }
    }
    for lk in ["never", "kept_paths"] { check_disk_val("words", pol.get(lk).unwrap_or(&Value::Null), &format!("{w}: disk.{lk}"))?; }
    for (k, v) in pol.get("settings").and_then(Value::as_object).ok_or_else(|| format!("{w}: missing settings"))? {
        let &kind = defaults.get(k).ok_or_else(|| format!("{w}: unknown setting {k:?}"))?;
        check_disk_val(kind, v, &format!("{w}: setting {DISK_KEY_PREFIX}{k}"))?;
    }
    Ok(())
}

fn disk_obj_mut<'a>(pol: &'a mut Map<String, Value>, role: &str) -> Option<&'a mut Map<String, Value>> {
    pol.get_mut("disks").and_then(Value::as_object_mut).and_then(|m| m.get_mut(role)).and_then(Value::as_object_mut)
}
fn class_obj_mut<'a>(pol: &'a mut Map<String, Value>, cn: &str) -> Option<&'a mut Map<String, Value>> {
    pol.get_mut("classes").and_then(Value::as_array_mut).and_then(|a| find_obj_mut(a, "name", cn))
}

fn apply_disk_settings(pol: &mut Map<String, Value>, overrides: &Map<String, Value>, w: &str) -> Result<(), String> {
    for (k, v) in overrides {
        let Some(rest) = k.strip_prefix(DISK_KEY_PREFIX) else { continue; };
        let ctx = format!("{w}: setting {k}");
        if let Some(s) = pol.get_mut("settings").and_then(Value::as_object_mut).filter(|s| s.contains_key(rest)) {
            check_disk_val(disk_kind_of(&s[rest]), v, &ctx)?; s.insert(rest.to_string(), v.clone()); continue;
        }
        if rest == "never" || rest == "kept_paths" {
            check_disk_val("words", v, &ctx)?; pol.insert(rest.to_string(), v.clone()); continue;
        }
        if let Some((a, b)) = rest.split_once('.') {
            if let Some(d) = ROLE_LEVELS.contains(&b).then(|| disk_obj_mut(pol, a)).flatten() {
                check_disk_val("number", v, &ctx)?; d.insert(b.to_string(), v.clone()); continue;
            }
            if let Some((id, f)) = rest.strip_prefix("content.").and_then(|t| t.split_once('.')) {
                if let Some(r) = pol.get_mut("content").and_then(|c| c.get_mut("rules")).and_then(Value::as_array_mut).and_then(|a| find_obj_mut(a, "id", id)) {
                    let kind = match (f, obj_str(r, "kind")) { ("names", k) if k != Some("elf") => Some("words"), ("verdict", _) => Some("verdict"), _ => None };
                    if let Some(kind) = kind { check_disk_val(kind, v, &ctx)?; r.insert(f.to_string(), v.clone()); continue; }
                }
            }
            if let Some((cn, f)) = rest.strip_prefix("class.").and_then(|t| t.split_once('.')) {
                if let Some(c) = class_obj_mut(pol, cn).filter(|c| disk_action_fields(obj_str(c, "action").unwrap_or("")).is_some_and(|fs| fs.contains(&f))) {
                    check_disk_val(disk_field_kind(f), v, &ctx)?; c.insert(f.to_string(), v.clone()); continue;
                }
            }
        }
        return Err(format!("{w}: unknown setting {k:?}"));
    }
    Ok(())
}

fn apply_disk_catalog(pol: &mut Map<String, Value>, cat: &Map<String, Value>, w: &str) -> Result<(), String> {
    for (k, v) in cat {
        if pol.get("disks").and_then(Value::as_object).is_some_and(|d| d.contains_key(k)) {
            let tbl = v.as_object().ok_or_else(|| format!("{w}: disk {k} takes path, keep_gb, act_gb, alarm_gb"))?;
            for (f, x) in tbl {
                if f != "path" && !ROLE_LEVELS.contains(&f.as_str()) { return Err(format!("{w}: disk {k} unknown field {f}")); }
                check_disk_val(if f == "path" { "text" } else { "number" }, x, &format!("{w}: disk {k} {f}"))?;
            }
            if let Some(d) = disk_obj_mut(pol, k) { for (f, x) in tbl { d.insert(f.clone(), x.clone()); } }
        } else if k == "never" || k == "kept_paths" {
            check_disk_val("words", v, &format!("{w}: {k}"))?;
            if let (Some(arr), Some(add)) = (pol.get_mut(k).and_then(Value::as_array_mut), v.as_array()) {
                for item in add { if !arr.contains(item) { arr.push(item.clone()); } }
            }
        } else if k == "class" {
            let tbl = v.as_object().ok_or_else(|| format!("{w}: class must be a table of class names"))?;
            for (cn, fv) in tbl {
                let cls = class_obj_mut(pol, cn).ok_or_else(|| format!("{w}: unknown class {cn:?}"))?;
                let allowed = disk_action_fields(obj_str(cls, "action").unwrap_or("")).unwrap_or(&[]);
                let fobj = fv.as_object().filter(|o| o.keys().all(|fk| allowed.contains(&fk.as_str())))
                    .ok_or_else(|| format!("{w}: class {cn} takes {}", allowed.join(", ")))?;
                for (fk, val) in fobj { cls.insert(fk.clone(), val.clone()); }
            }
        } else { return Err(format!("{w}: unknown key {k:?}")); }
    }
    Ok(())
}

fn merge_disk_policy(text: &str, base: &str, mut cat: Map<String, Value>, w: &str) -> Result<Value, String> {
    let mut pol = parse_json_obj(text, |e| format!("{}: invalid JSON: {e}", base), &format!("{}: policy root must be an object", base))?;
    if obj_str(&pol, "schema") != Some(DISK_SCHEMA) { return Err(format!("{}: schema want {DISK_SCHEMA}", base)); }
    for req in ["settings", "disks", "never", "kept_paths", "content", "classes"] {
        if !pol.contains_key(req) { return Err(format!("{}: missing {req}", base)); }
    }
    let defaults: BTreeMap<String, &'static str> = pol["settings"].as_object()
        .ok_or_else(|| format!("{}: no settings object", base))?.iter().map(|(k, v)| (k.clone(), disk_kind_of(v))).collect();
    check_disk_policy(&pol, &defaults, base)?;
    if !cat.is_empty() {
        pol.insert("node".into(), cat.remove("node").unwrap_or(Value::Null));
        if let Some(sv) = cat.remove("settings") {
            let sobj = sv.as_object().ok_or_else(|| format!("{w} settings: settings must be an object"))?;
            apply_disk_settings(&mut pol, sobj, &format!("{w} settings"))?;
        }
        apply_disk_catalog(&mut pol, &cat, w)?;
        check_disk_policy(&pol, &defaults, w)?;
    }
    Ok(canonicalize_json(&Value::Object(pol)))
}

fn write_disk_with<R, W>(doc: &Value, read_existing: R, write_body: W) -> Result<bool, String>
where R: FnOnce() -> Option<String>, W: FnOnce(&str) -> Result<(), String> {
    if read_existing().is_some_and(|t| serde_json::from_str::<Value>(&t).is_ok_and(|cur| cur == *doc)) { return Ok(false); }
    write_body(&pretty_canonical_json(doc, "disk policy")?)?;
    Ok(true)
}

fn write_disk_local(path: &Path, doc: &Value) -> Result<bool, String> {
    write_disk_with(doc, || read_text(path).ok(), |body| write_private_local(path, body, 0o600))
}

/// Write one rendered policy at `path` in the door's state: here when the door runs on this host, else over its login.
fn write_disk_at(conf: &Conf, path: &str, doc: &Value) -> Result<bool, String> {
    if !conf_str(conf, "fabd_node.front_host").is_empty() {
        return write_disk_local(Path::new(path), doc).map_err(|e| format!("fabd-node: writing the disk policy {}:{path} failed: {e}", place(conf)));
    }
    write_disk_with(
        doc,
        || remote_read_opt(conf, path).ok().flatten().map(|(s, _)| s),
        |body| remote_write_atomic(conf, path, 0o600, body.as_bytes())
            .map_err(|e| format!("fabd-node: writing the disk policy {}:{path} failed: {e}", conf_str(conf, "fabd_node.host"))),
    )
}

/// Remove each `<host>.json` in `dir` that `keep` does not name (a node the catalog dropped, or whose row is refused).
// writes: fleet's own
fn prune_node_disk(conf: &Conf, dir: &str, keep: &BTreeSet<String>) -> Result<bool, String> {
    if !conf_str(conf, "fabd_node.front_host").is_empty() {
        let Ok(rd) = fs::read_dir(dir) else { return Ok(false) };
        let mut changed = false;
        for name in rd.flatten().filter_map(|e| e.file_name().into_string().ok()) {
            if name.ends_with(".json") && !keep.contains(&name) {
                fs::remove_file(Path::new(dir).join(&name)).map_err(|e| format!("fabd-node: removing {dir}/{name}: {e}"))?;
                changed = true;
            }
        }
        return Ok(changed);
    }
    let words: Vec<String> = keep.iter().map(|k| sh_quote(k)).collect();
    let script = format!(
        "d={}; [ -d \"$d\" ] || exit 0; for f in \"$d\"/*.json; do [ -e \"$f\" ] || continue; n=${{f##*/}}; k=0; for w in {}; do [ \"$w\" = \"$n\" ] && k=1; done; [ $k = 1 ] || {{ rm -f -- \"$f\" && echo \"$n\"; }}; done",
        sh_quote(dir), if words.is_empty() { "''".to_owned() } else { words.join(" ") });
    let (rc, said) = remote(conf, &script, None, REMOTE_TIMEOUT_S);
    if rc != 0 { return Err(format!("fabd-node: pruning {dir} failed (rc {rc}): {}", tail_chars(&said, 300))); }
    Ok(!said.trim().is_empty())
}

/// Render the disk policy of this door's own host into `<state>/disk.json` (storage.rs reads its cushion there) and of every catalog node into `<state>/`[`NODE_DISK_DIR`]`/<host>.json`, which node_gc reads for that node's pass (its cold tier and `disk.cold_mirrors_pct`) and carries to the node.
fn apply_disk(conf: &Conf, release: &Path, say: &mut dyn FnMut(&str)) -> Result<bool, String> {
    let shipped = release.join("fabd").join("diskdefaults.json");
    let (text, base) = if shipped.is_file() {
        (read_text(&shipped).map_err(|e| format!("fabd-node: {}: {e}", shipped.display()))?, shipped.display().to_string())
    } else {
        (DISK_BASE.to_owned(), "fabd's shipped diskdefaults.json".to_owned())
    };
    let render = |host: &str, mut cat: Map<String, Value>| {
        cat.insert("node".into(), Value::String(host.to_owned()));
        merge_disk_policy(&text, &base, cat, &format!("nodes.toml [node.disk] of {host}"))
    };
    let rows = match node_disk_rows() {
        Ok(rows) => rows,
        Err(e) => {
            say(&format!("fabd-node: WARNING: the node catalog does not read ({e}), so every node keeps the disk policy it has"));
            return Ok(false);
        }
    };
    let own = rows.iter().find(|(h, _)| h == place(conf)).map(|(_, d)| d.clone()).unwrap_or_default();
    let doc = render(place(conf), own).map_err(|e| format!("fabd-node: rendering the disk policy for {} failed: {e}", place(conf)))?;
    let state = format!("{}/state", conf_str(conf, "fabd_node.root"));
    let mut changed = write_disk_at(conf, &format!("{state}/disk.json"), &doc)?;
    let dir = format!("{state}/{NODE_DISK_DIR}");
    let mut keep = BTreeSet::new();
    for (host, cat) in rows {
        if !node_file_name_ok(&host) {
            say(&format!("fabd-node: WARNING: node {host:?} gets no disk policy: its name is no plain file name"));
            continue;
        }
        match render(&host, cat) {
            Ok(node_doc) => {
                changed |= write_disk_at(conf, &format!("{dir}/{host}.json"), &node_doc)?;
                keep.insert(format!("{host}.json"));
            }
            Err(e) => say(&format!("fabd-node: WARNING: node {host} gets no disk policy, so its gc pass moves nothing to a cold tier: {e}")),
        }
    }
    Ok(prune_node_disk(conf, &dir, &keep)? || changed)
}

// ---------------------------------------------------------------------------
// Prune (LockGuard + /proc custody scan + prune.jsonl)
// ---------------------------------------------------------------------------

fn is_real_dir(m: &fs::Metadata) -> bool { m.is_dir() && !m.file_type().is_symlink() }
fn named_release(link: &str) -> Option<&str> {
    let (a, b) = link.trim().split_once('/')?;
    (a == "releases" && !b.is_empty() && !b.contains(['/', '\0']) && !b.starts_with('.')).then_some(b)
}

fn previous_release(root: &Path, live: &str, names: &[String]) -> (Option<String>, Option<&'static str>) {
    if let Ok(text) = read_text(&root.join("follow.jsonl")) {
        for line in text.lines().rev() {
            if let Some(rel) = serde_json::from_str::<Value>(line).ok().and_then(|v| val_str(&v, "was").map(str::to_string))
                .and_then(|was| named_release(&was).filter(|&w| w != live && names.iter().any(|n| n == w)).map(str::to_string)) {
                return (Some(rel), Some("follow.jsonl"));
            }
        }
    }
    names.iter().find(|n| n.as_str() != live).map_or((None, None), |o| (Some(o.clone()), Some("newest other")))
}

fn is_gone_errno(e: &io::Error) -> bool { e.kind() == io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(2 | 3)) }

fn pid_reads(pid: &str, paths: &[String]) -> (BTreeSet<String>, Vec<&'static str>, BTreeSet<&'static str>) {
    let base = Path::new("/proc").join(pid);
    let (mut held, mut unread, mut gone) = (BTreeSet::new(), Vec::new(), BTreeSet::new());
    for name in ["exe", "cwd"] {
        match fs::read_link(base.join(name)) {
            Ok(t) => {
                let real = canon(&t);
                let rs = real.to_string_lossy();
                for p in paths { if rs == p.as_str() || rs.starts_with(&format!("{p}/")) { held.insert(p.clone()); } }
            }
            Err(e) => { unread.push(name); if is_gone_errno(&e) { gone.insert(name); } }
        }
    }
    for name in ["cmdline", "environ"] {
        match read_regular(&base.join(name)) {
            Ok(blob) => { for p in paths { let n = p.as_bytes(); if !n.is_empty() && blob.windows(n.len()).any(|w| w == n) { held.insert(p.clone()); } } }
            Err(e) => { unread.push(name); if is_gone_errno(&e) { gone.insert(name); } }
        }
    }
    (held, unread, gone)
}

fn settled_blank(pid: &str, unread: &[&'static str], gone: &BTreeSet<&'static str>) -> bool {
    let state = read_text(&Path::new("/proc").join(pid).join("stat")).ok()
        .and_then(|t| t.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().next()).map(str::to_string)).unwrap_or_default();
    if state == "Z" || state == "X" || unread.iter().all(|u| gone.contains(u)) { return true; }
    let mut s = unread.to_vec();
    s.sort_unstable();
    s == ["cwd", "environ", "exe"]
}

fn proc_holders(paths: &[String]) -> (BTreeSet<String>, Vec<String>) {
    let Ok(rd) = fs::read_dir("/proc") else { return (BTreeSet::new(), vec!["/proc does not list".into()]); };
    let (own, self_pid) = (effective_uid(), std::process::id().to_string());
    let pids: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != &self_pid && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).collect();
    let mut held = BTreeSet::new();
    let look = |pid: &str, held: &mut BTreeSet<String>| -> Option<String> {
        if fs::metadata(Path::new("/proc").join(pid)).ok()?.uid() != own { return None; }
        let (found, unread, gone) = pid_reads(pid, paths);
        held.extend(found);
        (!unread.is_empty() && !settled_blank(pid, &unread, &gone)).then(|| format!("pid {pid}: {} unread", unread.join(", ")))
    };
    let doubted: Vec<String> = pids.into_iter().filter(|p| look(p, &mut held).is_some()).collect();
    if !doubted.is_empty() { thread::sleep(Duration::from_millis(SETTLE_MS)); }
    let still = doubted.into_iter().filter_map(|p| look(&p, &mut held)).collect();
    (held, still)
}

// writes: fleet's own
fn remove_sealed(path: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if !is_real_dir(&m) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing to remove non-directory or symlink"));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(m.permissions().mode() | 0o700))?;
    for entry in fs::read_dir(path)? {
        let child = entry?.path();
        if fs::symlink_metadata(&child).is_ok_and(|cm| is_real_dir(&cm)) { remove_sealed(&child)?; }
    }
    fs::remove_dir_all(path)
}

// writes: fleet's own
pub(crate) fn append_line(path: &Path, line: &str) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o644);
    let mut file = open_no_follow(path, &mut opts, true)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "append target must be a regular file"));
    }
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    file.write_all(buf.as_bytes())
}

// writes: fleet's own
fn prune_with_holders<H>(root: &Path, keep: i64, apply: bool, holders: H, say: &mut dyn FnMut(&str)) -> Result<i32, String>
where H: FnOnce(&[String]) -> (BTreeSet<String>, Vec<String>) {
    let releases = root.join("releases");
    let _guard = LockGuard::exclusive_until(&root.join(".follow.lock"), Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| format!("prune: locking {}/.follow.lock: {e}", root.display()))?;
    let live = fs::read_link(root.join("tree")).ok().and_then(|t| named_release(&t.to_string_lossy()).map(str::to_string));
    let mut entries: Vec<String> = match fs::read_dir(&releases) {
        Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("prune: listing {}: {e}", releases.display())),
    };
    entries.sort();
    let Some(live) = live.filter(|l| entries.iter().any(|e| e == l)) else {
        say(&format!("prune: refused: {}/tree names no release here, so every release stays", root.display()));
        return Ok(3);
    };
    let stale: Vec<String> = entries.iter()
        .filter(|e| e.starts_with(PRUNE_ASIDE) && fs::symlink_metadata(releases.join(e)).is_ok_and(|m| is_real_dir(&m)))
        .cloned().collect();
    let mut dated: Vec<(u128, String)> = entries.iter().filter(|n| !n.starts_with('.')).filter_map(|name| {
        let m = fs::symlink_metadata(releases.join(name)).ok().filter(is_real_dir)?;
        let mt = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0u128, |d| d.as_nanos());
        Some((mt, name.clone()))
    }).collect();
    dated.sort_by(|a, b| b.cmp(a));
    let names: Vec<String> = dated.into_iter().map(|(_, n)| n).collect();
    let (previous, source) = previous_release(root, &live, &names);
    let keep_n = usize::try_from(keep.max(0)).unwrap_or(usize::MAX);
    let newest: BTreeSet<&str> = names.iter().take(keep_n).map(String::as_str).collect();
    let (mut real_map, mut path_set) = (BTreeMap::new(), BTreeSet::new());
    for name in &names {
        let joined = releases.join(name);
        let (js, rs) = (joined.to_string_lossy().into_owned(), canon(&joined).to_string_lossy().into_owned());
        path_set.insert(rs.clone()); path_set.insert(js); real_map.insert(name.as_str(), rs);
    }
    let (held, doubt) = holders(&path_set.into_iter().collect::<Vec<_>>());
    for why in &doubt { say(&format!("prune: custody unknown, every release kept: {why}")); }
    let mut removed = 0usize;
    for name in &names {
        let mut reasons = Vec::new();
        if name == &live { reasons.push("live".to_string()); }
        if previous.as_deref() == Some(name.as_str()) { reasons.push(format!("previous ({})", source.unwrap_or("unknown"))); }
        if newest.contains(name.as_str()) { reasons.push(format!("keep-{keep}")); }
        let js = releases.join(name).to_string_lossy().into_owned();
        if held.contains(&real_map[name.as_str()]) || held.contains(&js) { reasons.push("live-process".to_string()); }
        if !doubt.is_empty() { reasons.push("custody-unknown".to_string()); }
        if !reasons.is_empty() { say(&format!("prune: keep {name} ({})", reasons.join(", "))); continue; }
        let size = crate::fabd_state::tree_bytes(&releases.join(name));
        if !apply { say(&format!("prune: would remove releases/{name} ({size} bytes)")); continue; }
        let aside = releases.join(format!("{PRUNE_ASIDE}{name}-{}", std::process::id()));
        fs::rename(releases.join(name), &aside).map_err(|e| format!("prune: renaming releases/{name}: {e}"))?;
        let row = json!({ "at": now_utc_iso(), "bytes": size, "live": live, "previous": previous, "release": name }).to_string();
        append_line(&root.join(PRUNE_LOG), &row).map_err(|e| format!("prune: writing {PRUNE_LOG}: {e}"))?;
        remove_sealed(&aside).map_err(|e| format!("prune: deleting {}: {e}", aside.display()))?;
        let prev_s = previous.as_deref().unwrap_or("none");
        say(&format!("prune: removed releases/{name} ({size} bytes; live {}, previous {})", head_chars(&live, 12), head_chars(prev_s, 12)));
        removed += 1;
    }
    for name in stale {
        if apply {
            remove_sealed(&releases.join(&name)).map_err(|e| format!("prune: removing leftover {name}: {e}"))?;
            say(&format!("prune: removed leftover releases/{name}"));
        } else { say(&format!("prune: would remove leftover releases/{name}")); }
    }
    if apply {
        say(&format!("prune: {removed} of {} release(s) removed, {} kept", names.len(), names.len() - removed));
    } else { say(&format!("prune: dry run over {} release(s); nothing removed", names.len())); }
    Ok(0)
}

fn apply_prune(conf: &Conf, say: &mut dyn FnMut(&str)) -> i32 {
    let (root, keep) = (conf_str(conf, "fabd_node.root"), conf_i64(conf, "fabd_node.keep_releases", 10));
    let qr = sh_quote(root);
    let script = format!(
        "b={qr}/tree/bin/fleetd; if [ -x \"$b\" ] && [ \"$(head -c 4 \"$b\" 2>/dev/null)\" = \"$(printf '\\177ELF')\" ]; then \
         exec \"$b\" tick fabd_node prune {qr} {keep} --apply; fi; \
         cd {qr} || exit 3; exec 9>.follow.lock; {REMOTE_LOCK_CMD} 9; \
         live=$(readlink tree 2>/dev/null || true); live=${{live#releases/}}; \
         if [ -z \"$live\" ] || [ ! -d \"releases/$live\" ]; then printf 'prune: refused: %s/tree names no release here, so every release stays\\n' {qr}; exit 3; fi; \
         list=$(for d in releases/*; do [ -d \"$d\" ] && [ ! -L \"$d\" ] || continue; n=${{d#releases/}}; printf '%s %s\\n' \"$(stat -c '%Y' -- \"$d\")\" \"$n\"; done | sort -rn); \
         prev=$(awk -F'\"' '{{for(i=1;i<NF;i++) if($i==\"was\") print $(i+2)}}' follow.jsonl 2>/dev/null | sed 's|^releases/||' | tac | while IFS= read -r w; do [ -n \"$w\" ] && [ \"$w\" != \"$live\" ] && [ -d \"releases/$w\" ] && {{ echo \"$w\"; break; }}; done); \
         if [ -z \"$prev\" ]; then prev=$(printf '%s\\n' \"$list\" | awk -v l=\"$live\" '$2!=l {{print $2; exit}}'); fi; \
         idx=0; printf '%s\\n' \"$list\" | while IFS=' ' read -r _ts n; do [ -n \"$n\" ] || continue; idx=$((idx+1)); \
         if [ \"$n\" = \"$live\" ] || [ \"$n\" = \"$prev\" ] || [ \"$idx\" -le {keep} ]; then continue; fi; \
         aside=\"releases/{PRUNE_ASIDE}$n-$$\"; mv \"releases/$n\" \"$aside\" && chmod -R u+w \"$aside\" && rm -rf \"$aside\" && echo \"prune: removed releases/$n\"; done; \
         for s in releases/{PRUNE_ASIDE}*; do [ -e \"$s\" ] || continue; chmod -R u+w \"$s\" && rm -rf \"$s\" && echo \"prune: removed leftover $s\"; done"
    );
    let (rc, said) = remote(conf, &script, None, REMOTE_TIMEOUT_S);
    for line in said.lines().filter(|l| l.starts_with("prune: ") && !l.starts_with("prune: keep ") && !l.starts_with("prune: 0 of ")) {
        say(&format!("fabd-node: {line}"));
    }
    if rc != 0 { say(&format!("fabd-node: prune on {} exited {rc}: {}", conf_str(conf, "fabd_node.host"), tail_chars(&said, 300))); }
    rc
}

// ---------------------------------------------------------------------------
// Shipping (whole + delta)
// ---------------------------------------------------------------------------

fn clear_sh(path: &str) -> String { let q = sh_quote(path); format!("{{ [ ! -e {q} ] || chmod -R u+w {q}; }} && rm -rf {q}") }
fn nul_bytes(items: &[&String]) -> Vec<u8> { items.iter().flat_map(|r| r.as_bytes().iter().copied().chain([0])).collect() }
fn delta_fail(say: &mut dyn FnMut(&str), step: &str, reason: impl std::fmt::Display) -> Option<String> {
    say(&format!("fabd-node: delta step {step} failed: {reason}; shipping whole"));
    None
}
fn delta_remote(conf: &Conf, say: &mut dyn FnMut(&str), step: &str, script: &str, stdin: Option<&[u8]>) -> Option<String> {
    match remote_raw(conf, script, stdin, REMOTE_TIMEOUT_S) {
        Ok((0, out)) => Some(out),
        Ok((rc, _)) => delta_fail(say, step, format!("exited {rc}")),
        Err(e) => delta_fail(say, step, remote_err_text(e)),
    }
}

fn ship_whole(conf: &Conf, release: &Path, incoming: &str) -> Result<String, String> {
    let commit = release_name(release);
    let c12 = head_chars(&commit, 12);
    let mut tar_cmd = Command::new("tar");
    tar_cmd.arg("-C").arg(release.parent().unwrap_or_else(|| Path::new("."))).arg("-czf").arg("-").arg("--").arg(&commit);
    apply_tick_env(&mut tar_cmd);
    let tar = capped(&mut tar_cmd, None, Duration::from_secs(REMOTE_TIMEOUT_S), CHILD_CAP_BYTES).map_err(|e| format!("fabd-node: tar failed for {c12}: {e}"))?;
    if !tar.ok() { return Err(format!("fabd-node: tar failed for {c12} (rc {:?})", tar.code())); }
    let qi = sh_quote(incoming);
    let (rc, said) = remote(conf, &format!("{} && mkdir -p {qi} && tar -xzpf - -C {qi}", clear_sh(incoming)), Some(&tar.out), REMOTE_TIMEOUT_S);
    if rc != 0 { return Err(format!("fabd-node: shipping {c12} to {} failed (rc {rc}): {}", conf_str(conf, "fabd_node.host"), tail_chars(&said, 300))); }
    Ok("whole".into())
}

fn ship_delta(conf: &Conf, release: &Path, incoming: &str, say: &mut dyn FnMut(&str)) -> Option<String> {
    let commit = release.file_name()?.to_string_lossy().into_owned();
    let root = conf_str(conf, "fabd_node.root");
    let said = delta_remote(conf, say, "base", &format!("readlink {}/tree", sh_quote(root)), None)?;
    let base = said.lines().next_back().unwrap_or("").trim();
    let Some(base_name) = named_release(base).filter(|&b| b != commit) else {
        return delta_fail(say, "base", "no usable previous release");
    };
    let said = delta_remote(conf, say, "rows", &remote_rows_script(&format!("{root}/{base}")), None)?;
    let Some(theirs) = parse_remote_rows(&said) else { return delta_fail(say, "rows", "invalid row response"); };
    if theirs.is_empty() { return delta_fail(say, "rows", "empty row set"); }
    let mine = match tree_rows(release) { Ok(m) => m, Err(e) => return delta_fail(say, "rows", format!("OS error (errno {:?})", e.raw_os_error())) };
    let changed: Vec<&String> = mine.iter().filter(|(r, row)| theirs.get(*r) != Some(*row)).map(|(r, _)| r).collect();
    let mut drop: Vec<&String> = theirs.iter().filter(|(r, row)| mine.get(*r) != Some(*row)).map(|(r, _)| r).collect();
    drop.sort(); drop.reverse();
    let top = format!("{incoming}/{commit}");
    let qt = sh_quote(&top);
    let copy_sh = format!("{} && mkdir -p {} && cp -a {}/{} {qt} && chmod -R u+w {qt} && cd {qt} && xargs -0 -r rm -rf --", clear_sh(incoming), sh_quote(incoming), sh_quote(root), sh_quote(base));
    delta_remote(conf, say, "copy", &copy_sh, Some(&nul_bytes(&drop)))?;
    let mut tar_cmd = Command::new("tar");
    tar_cmd.arg("-C").arg(release).args(["--no-recursion", "--null", "-T", "-", "-czf", "-"]);
    apply_tick_env(&mut tar_cmd);
    let tar = match capped(&mut tar_cmd, Some(&nul_bytes(&changed)), Duration::from_secs(REMOTE_TIMEOUT_S), CHILD_CAP_BYTES) {
        Ok(t) if t.finished() => t,
        Ok(_) => return delta_fail(say, "tar", "timed out"),
        Err(e) => return delta_fail(say, "tar", format!("OS error (errno {:?})", e.raw_os_error())),
    };
    if !tar.ok() { return delta_fail(say, "tar", format!("exited {}", tar.code().unwrap_or(1))); }
    delta_remote(conf, say, "extract", &format!("tar -xzpf - -C {qt}"), Some(&tar.out))?;
    Some(format!("delta {} of {} from {}", changed.len(), mine.len(), head_chars(base_name, 12)))
}

// ---------------------------------------------------------------------------
// Unit planning, stop budget, interpreter detection, and switch
// ---------------------------------------------------------------------------

fn stop_budget_s(release: &Path) -> i64 {
    let s = release_service_defaults(release);
    let part = |k, d| s.get(k).and_then(Value::as_i64).unwrap_or(d).max(0);
    part("service.drain_s", 0)
        .saturating_add(part("service.stop_drain_s", crate::DEFAULT_STOP_DRAIN_S as i64))
        .saturating_add(STORE_CLOSE_S)
        .saturating_add(part("gateway.restart_backoff_s", 2))
}

fn span_s(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() { return None; }
    if t == "infinity" { return Some(f64::INFINITY); }
    let mut total = 0.0f64;
    for w in t.split_whitespace() {
        let i = w.trim_end_matches(|c: char| c.is_ascii_lowercase()).len();
        let num: f64 = w[..i].parse().ok()?;
        if !num.is_finite() || num < 0.0 { return None; }
        let factor = match if i == w.len() { "s" } else { &w[i..] } {
            "us" => 1e-6, "ms" => 1e-3, "s" | "sec" => 1.0, "min" => 60.0, "h" => 3600.0, "d" => 86400.0, _ => return None,
        };
        total += num * factor;
        if !total.is_finite() { return None; }
    }
    Some(total)
}

fn prop_str<'a>(st: &'a BTreeMap<String, String>, k: &str) -> &'a str { st.get(k).map_or("", String::as_str) }
fn or_unread(s: &str) -> &str { if s.is_empty() { "unread" } else { s } }
fn switch_timeout_s(ready: u64, budget: i64) -> u64 {
    ready.saturating_add(budget.saturating_add(STOP_MARGIN_S).max(0) as u64).saturating_add(120)
}
fn parse_pid_val(s: &str) -> Value { s.trim().parse::<i64>().map(Value::from).unwrap_or_else(|_| json!(0)) }

fn serve_argv(bin: String, root: &str, python: Option<&str>) -> Vec<String> {
    let mut w = Vec::new();
    if let Some(py) = python { w.extend([py.to_string(), "-I".into()]); }
    w.extend([bin, "--state-root".into(), format!("{root}/state"), "serve".into()]);
    w
}

fn unit_state(conf: &Conf) -> Option<BTreeMap<String, String>> {
    let props = UNIT_READ.iter().map(|p| format!("-p {p}")).collect::<Vec<_>>().join(" ");
    let (rc, said) = remote(conf, &format!("systemctl --user show {props} {}", sh_quote(conf_str(conf, "fabd_node.unit"))), None, REMOTE_TIMEOUT_S);
    (rc == 0).then(|| said.lines().filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect())
}

fn release_tag(release: &Path) -> Option<String> {
    let tags: BTreeSet<String> = fs::read_dir(release.join("fabd").join("__pycache__")).ok()?.flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".pyc")?.rsplit_once('.').map(|(_, t)| t.to_string())).collect();
    if tags.len() != 1 { return None; }
    let tag = tags.into_iter().next()?;
    let minor = tag.strip_prefix("cpython-3")?;
    (!minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())).then_some(tag)
}

fn node_python(conf: &Conf, release: &Path) -> (Option<String>, Option<String>) {
    if is_native_elf(release) { return (None, None); }
    let Some(tag) = release_tag(release) else { return (Some(UNIT_PYTHON.into()), None); };
    let name = format!("python3.{}", &tag["cpython-3".len()..]);
    let script = format!("p=$(PATH={PYTHON_PATH} command -v {name}) && [ \"$(\"$p\" -I -c 'import sys; print(sys.implementation.cache_tag)')\" = {tag} ] && echo \"python=$p\"");
    let (rc, said) = remote(conf, &script, None, REMOTE_TIMEOUT_S);
    if rc == 0 {
        if let Some(found) = said.lines().next_back().and_then(|l| l.strip_prefix("python=")).filter(|p| p.starts_with('/')) {
            return (Some(found.to_string()), None);
        }
    }
    let warn = format!(
        "the release's bytecode is {tag} and {} has no {name} on {PYTHON_PATH} (the node suite's toolchain row provisions it), so {} keeps {UNIT_PYTHON} and compiles what it imports at each start",
        conf_str(conf, "fabd_node.host"), conf_str(conf, "fabd_node.unit")
    );
    (Some(UNIT_PYTHON.into()), Some(warn))
}

fn unit_words(conf: &Conf, python: Option<&str>) -> Vec<String> {
    let root = conf_str(conf, "fabd_node.root");
    serve_argv(format!("{root}/tree/bin/fabd"), root, python)
}

fn unit_argvs(state: &BTreeMap<String, String>) -> Vec<String> {
    let (mut out, mut rest) = (Vec::new(), prop_str(state, "ExecStart"));
    while let Some(pos) = rest.find("argv[]=") {
        let after = &rest[pos + 7..];
        let Some(end) = after.find(" ;") else { break; };
        out.push(after[..end].to_string());
        rest = &after[end + 2..];
    }
    out
}

fn unit_python_mismatch(state: &BTreeMap<String, String>, conf: &Conf, python: Option<&str>) -> Option<String> {
    let py = python?;
    let argvs = unit_argvs(state);
    if argvs.len() != 1 { return None; }
    let words: Vec<&str> = argvs[0].split(' ').collect();
    let want = unit_words(conf, Some(py));
    (words.len() == want.len() && words[1..].iter().zip(&want[1..]).all(|(a, b)| *a == b.as_str()) && words[0] != py).then(|| words[0].to_string())
}

fn unit_differs(state: &BTreeMap<String, String>, conf: &Conf, python: Option<&str>) -> Vec<String> {
    let mut d = Vec::new();
    let (argvs, want) = (unit_argvs(state), unit_words(conf, python).join(" "));
    if argvs.as_slice() != std::slice::from_ref(&want) && unit_python_mismatch(state, conf, python).is_none() {
        d.push(format!("ExecStart {}, not {want}", if argvs.is_empty() { "unread".into() } else { argvs.join(" | ") }));
    }
    let (root, wd, slice) = (conf_str(conf, "fabd_node.root"), prop_str(state, "WorkingDirectory"), prop_str(state, "Slice"));
    if wd != root { d.push(format!("WorkingDirectory {}, not {root}", or_unread(wd))); }
    match state.get("Environment").map(String::as_str) {
        Some("") => {}
        Some(e) => d.push(format!("Environment {e}, which a re-made unit would drop")),
        None => d.push("Environment unread, which a re-made unit would drop".into()),
    }
    if slice != UNIT_SLICE { d.push(format!("Slice {}, not {UNIT_SLICE}", or_unread(slice))); }
    d
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitAction { Restart, Recreate, Refuse }

fn unit_plan(state: Option<&BTreeMap<String, String>>, budget_s: i64, conf: &Conf, python: Option<&str>) -> (UnitAction, String, bool) {
    let Some(st) = state else { return (UnitAction::Refuse, "the node did not answer systemctl show, so the unit is unknown".into(), false); };
    let load = prop_str(st, "LoadState");
    if load == "not-found" { return (UnitAction::Recreate, "no unit is loaded (LoadState not-found)".into(), false); }
    if load != "loaded" { return (UnitAction::Refuse, format!("the unit is neither loaded nor absent (LoadState {})", or_unread(load)), false); }
    let (km, raw_stop) = (prop_str(st, "KillMode"), prop_str(st, "TimeoutStopUSec"));
    let mut wrong = Vec::new();
    if km != UNIT_KILL_MODE { wrong.push(format!("KillMode {}, not {UNIT_KILL_MODE}", or_unread(km))); }
    if span_s(raw_stop).is_none_or(|s| s.is_nan() || s <= budget_s as f64) {
        wrong.push(format!("TimeoutStopSec {}, not past the {budget_s} s stop budget", or_unread(raw_stop)));
    }
    if let Some(other) = unit_python_mismatch(st, conf, python) { wrong.push(format!("ExecStart runs {other}, not the release's {}", python.unwrap_or(""))); }
    if !wrong.is_empty() && prop_str(st, "Transient") != "yes" {
        return (UnitAction::Restart, format!("a unit file defines it, so its definition is left as it is: {}", wrong.join("; ")), true);
    }
    if !wrong.is_empty() {
        let differs = unit_differs(st, conf, python);
        if !differs.is_empty() {
            return (UnitAction::Restart, format!("a re-made unit would not match it ({}), so its definition is left as it is: {}", differs.join("; "), wrong.join("; ")), true);
        }
        return (UnitAction::Recreate, wrong.join("; "), false);
    }
    (UnitAction::Restart, format!("KillMode {km}, TimeoutStopSec {raw_stop}"), false)
}

fn unit_properties(budget_s: i64) -> [String; 2] { [format!("KillMode={UNIT_KILL_MODE}"), format!("TimeoutStopSec={}", budget_s.max(0).saturating_add(STOP_MARGIN_S))] }

fn unit_start_sh(conf: &Conf, action: UnitAction, budget_s: i64, python: Option<&str>) -> String {
    let unit = sh_quote(conf_str(conf, "fabd_node.unit"));
    if action == UnitAction::Restart { return format!("systemctl --user restart {unit}"); }
    let root = sh_quote(conf_str(conf, "fabd_node.root"));
    let argv = unit_words(conf, python).iter().map(|w| sh_quote(w)).collect::<Vec<_>>().join(" ");
    let props = unit_properties(budget_s).iter().map(|p| format!("-p {}", sh_quote(p))).collect::<Vec<_>>().join(" ");
    format!(
        "{{ systemctl --user stop {unit} 2>/dev/null || true; }}; n=0; \
         until systemctl --user reset-failed {unit} 2>/dev/null; \
         systemd-run --user --quiet --collect --unit={unit} {props} --working-directory={root} {argv}; do \
         n=$((n+1)); if [ $n -ge {UNIT_RUN_TRIES} ]; then systemctl --user start {unit} 2>/dev/null || true; \
         printf 'systemd-run could not make %s again in {UNIT_RUN_TRIES} tries; the unit as it stood was started: %s\\n' {unit} \"$(systemctl --user is-active {unit})\"; exit 4; fi; sleep 1; done"
    )
}

fn remote_answers_sh(conf: &Conf) -> String {
    let sock = sh_quote(&format!("{}/state/run/fabd.sock", conf_str(conf, "fabd_node.root")));
    format!("{{ (command -v nc >/dev/null 2>&1 && nc -U -z -w 2 {sock} 2>/dev/null) || (command -v socat >/dev/null 2>&1 && socat -t 0 -T 2 OPEN:/dev/null,rdonly UNIX-CONNECT:{sock} 2>/dev/null); }}")
}

fn switch_node(conf: &Conf, name: &str, action: UnitAction, budget: i64, python: Option<&str>) -> (i32, String) {
    let ready = conf_i64(conf, "fabd_node.ready_s", 60).max(0) as u64;
    let (qr, qn, qu) = (sh_quote(conf_str(conf, "fabd_node.root")), sh_quote(name), sh_quote(conf_str(conf, "fabd_node.unit")));
    let script = format!(
        "set -e; cd {qr}; exec 9>.follow.lock; {REMOTE_LOCK_CMD} 9; was=$(readlink tree || true); \
         ln -sfn releases/{qn} tree.new && mv -T tree.new tree; {}; \
         i=0; until systemctl --user is-active -q {qu} && {}; do i=$((i+1)); \
         [ $i -le {} ] || {{ echo \"not ready after {ready}s\"; exit 3; }}; sleep 0.5; done; \
         pid=$(systemctl --user show -p MainPID --value {qu}); \
         printf 'RECEIPT\\t%s\\t%s\\t%s\\t%s\\n' \"$(date -u +%FT%TZ)\" \"$was\" \"$(readlink tree)\" \"$pid\"",
        unit_start_sh(conf, action, budget, python), remote_answers_sh(conf), ready.saturating_mul(2)
    );
    let (rc, said) = remote(conf, &script, None, switch_timeout_s(ready, budget));
    if rc != 0 { return (rc, said); }
    let parts: Vec<&str> = said.lines().next_back().unwrap_or("").split('\t').collect();
    if parts.len() == 5 && parts[0] == "RECEIPT" {
        let row = json!({ "at": parts[1], "was": parts[2], "now": parts[3], "pid": parse_pid_val(parts[4]) }).to_string();
        let _ = remote(conf, &format!("cd {qr} && cat >> follow.jsonl"), Some(format!("{row}\n").as_bytes()), 30);
        return (0, row);
    }
    (0, said)
}

// ---------------------------------------------------------------------------
// Hotfix marker & lineage hold
// ---------------------------------------------------------------------------

fn is_commit_hex(s: &str) -> bool { (7..=40).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }
fn is_hotfix_label(s: &str) -> bool { s.len() <= 40 && is_safe_ascii(s, b"._-") }

fn read_marker(text: &str) -> BTreeMap<String, String> {
    text.lines().filter_map(|l| l.split_once('=')).filter(|(k, _)| !k.trim().is_empty())
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect()
}

fn home_repo(release: &Path) -> Option<String> {
    let val: Value = serde_json::from_str(&read_text(&release.join("artifact-manifest.json")).ok()?).ok()?;
    val_str(&val, "home_repo").filter(|s| !s.is_empty()).map(str::to_string)
}

fn live_hotfix(conf: &Conf) -> Option<(String, BTreeMap<String, String>)> {
    let script = format!("cd {} 2>/dev/null || exit 0; t=$(readlink tree 2>/dev/null) || exit 0; [ -f \"$t/{HOTFIX_MARKER}\" ] || exit 0; echo \"tree=$t\"; cat \"$t/{HOTFIX_MARKER}\"", sh_quote(conf_str(conf, "fabd_node.root")));
    let (rc, said) = remote(conf, &script, None, REMOTE_TIMEOUT_S);
    if rc != 0 || !said.starts_with("tree=") { return None; }
    let (first, rest) = said.split_once('\n').unwrap_or((&said, ""));
    Some((first[5..].trim().to_string(), read_marker(rest)))
}

const GIT_SELECT_ENV: [&str; 5] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn resolve_git_dir(repo: &Path) -> Option<PathBuf> {
    if repo.as_os_str().is_empty() || repo.as_os_str().as_bytes().contains(&0) { return None; }
    let dot = repo.join(".git");
    if let Ok(md) = fs::symlink_metadata(&dot) {
        if md.is_dir() { return Some(dot); }
        if md.is_file() {
            let Ok(bytes) = read_regular(&dot) else { return None; };
            let target = std::str::from_utf8(&bytes).ok()?.lines().next()?.strip_prefix("gitdir:")?.trim();
            if target.is_empty() || target.contains('\0') { return None; }
            let p = Path::new(target);
            let resolved = if p.is_absolute() { p.to_path_buf() } else { repo.join(p) };
            return fs::symlink_metadata(&resolved).is_ok_and(|m| m.is_dir()).then_some(resolved);
        }
        return None;
    }
    (fs::symlink_metadata(repo.join("HEAD")).is_ok_and(|m| m.is_file())
        && fs::symlink_metadata(repo.join("objects")).is_ok_and(|m| m.is_dir()))
    .then(|| repo.to_path_buf())
}

fn git_run(repo: &str, args: &[&str]) -> Result<(i32, Vec<u8>), String> {
    let git_dir = resolve_git_dir(Path::new(repo)).ok_or_else(|| format!("git: {repo:?} is not a git repository"))?;
    let mut cmd = Command::new("git");
    apply_tick_env(&mut cmd);
    for k in GIT_SELECT_ENV { cmd.env_remove(k); }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(QUIET_GIT)
        .args(["-c", "core.fsmonitor=false"])
        .arg("--git-dir")
        .arg(git_dir)
        .args(args);
    let done = capped(&mut cmd, None, Duration::from_secs(60), CHILD_CAP_BYTES).map_err(|e| format!("git failed: {e}"))?;
    if !done.finished() { return Err("git timed out".into()); }
    let code = done.code().unwrap_or(1);
    let mut out = done.out;
    out.extend_from_slice(&done.err);
    Ok((code, out))
}

fn hotfix_hold(conf: &Conf, release: &Path, commit: &str) -> (Option<String>, Option<String>) {
    if !conf_bool(conf, "fabd_node.hotfix_hold", true) { return (None, None); }
    let Some((tree, marker)) = live_hotfix(conf) else { return (None, None); };
    if tree == format!("releases/{commit}") { return (None, None); }
    let source = prop_str(&marker, "source");
    let reason = marker.get("reason").map(String::as_str).filter(|s| !s.is_empty()).unwrap_or("none given");
    let where_s = format!("{}:{}/tree names the hotfix {tree} (source {}, reason: {reason})", conf_str(conf, "fabd_node.host"), conf_str(conf, "fabd_node.root"), if source.is_empty() { "none" } else { source });
    let why = if !is_commit_hex(source) {
        "its marker names no source commit, so no release can be shown to carry it".to_string()
    } else {
        let repo = home_repo(release);
        let rc = (!commit.is_empty() && !commit.starts_with('-') && !commit.contains('\0')).then(|| repo.as_deref().and_then(|r| git_run(r, &["merge-base", "--is-ancestor", "--end-of-options", source, commit]).ok().map(|(c, _)| c))).flatten();
        if rc == Some(0) {
            return (None, Some(format!("fabd-node: {where_s}; release {} carries the hotfix's source {}, so it replaces the hotfix", head_chars(commit, 12), head_chars(source, 12))));
        }
        if rc == Some(1) { format!("release {commit} does not descend from {source} (git merge-base --is-ancestor in {})", repo.as_deref().unwrap_or("none named")) }
        else { format!("the lineage of {source} against {commit} did not read (repo {}, git rc {rc:?})", repo.as_deref().unwrap_or("none named")) }
    };
    (Some(format!("fabd-node: REFUSED: {where_s}; {why}, so the node stays on the hotfix. Land the fix on main and the next release that carries it replaces the hotfix; fabd_node.hotfix_hold false replaces it anyway")), None)
}

// ---------------------------------------------------------------------------
// Front-host managed unit & follow / plan / hotfix verbs
// ---------------------------------------------------------------------------

pub(crate) fn front_unit_path(conf: &Conf) -> Result<PathBuf, String> {
    let unit = conf_str(conf, "fabd_node.front_unit");
    if !valid_unit_filename(unit) { return Err(format!("fabd-node: invalid fabd_node.front_unit {unit:?}")); }
    let override_dir = TICK_ENV.with(|cell| cell.borrow().as_ref().and_then(|e| e.unit_dir.clone()));
    let dir = if let Some(dir) = override_dir {
        dir
    } else {
        let raw = std::env::var("FLEET_USER_UNIT_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "~/.config/systemd/user".into());
        match (raw.strip_prefix('~'), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
            _ => PathBuf::from(raw),
        }
    };
    Ok(dir.join(format!("{unit}.service")))
}

fn is_plain_unit_word(w: &str) -> bool { is_safe_ascii(w, b"._/+-") }

fn front_unit_text(conf: &Conf, release: &Path, python: Option<&str>, budget_s: i64) -> Result<String, String> {
    let root = conf_str(conf, "fabd_node.root");
    let rel_name = release_name(release);
    // pick_release has already resolved the live link or explicit pin. Use the same path as the preflight.
    let words = serve_argv(release.join("bin/fabd").to_string_lossy().into_owned(), root, python);
    if !is_plain_unit_word(root) || !is_plain_unit_word(&rel_name) || !words.iter().all(|w| is_plain_unit_word(w)) {
        return Err(format!("fabd-node: the front unit's command line or root is not plain unit text: {}", words.join(" ")));
    }
    Ok(format!(
        "[Unit]\nDescription=fabd, the fab scheduler beside the fleetd front, on release {rel_name}\n\n\
         [Service]\nType=simple\nWorkingDirectory={root}\nExecStart={}\nKillMode={UNIT_KILL_MODE}\n\
         TimeoutStopSec={}\nRestart=on-failure\nRestartSec=5\nSlice={UNIT_SLICE}\nCPUWeight={}\n\
         Nice={}\nMemoryLow={}G\n\n[Install]\nWantedBy={FRONT_WANTED_BY}\n",
        words.join(" "), budget_s.max(0).saturating_add(STOP_MARGIN_S),
        conf_i64(conf, "fabd_node.front_cpu_weight", 1000), conf_i64(conf, "fabd_node.front_nice", 0), conf_i64(conf, "fabd_node.front_memory_low_gb", 2),
    ))
}

fn resolve_python(conf: &Conf, release: &Path, say: &mut dyn FnMut(&str)) -> Option<String> {
    let (python, short) = node_python(conf, release);
    if let Some(w) = short { say(&format!("fabd-node: WARNING: {w}")); }
    python
}

fn switch_and_report(conf: &Conf, target: (&str, &str, &str), action: UnitAction, budget: i64, python: Option<&str>, say: &mut dyn FnMut(&str)) -> Result<(), String> {
    let ((name, shown, prefix), host, unit) = (target, conf_str(conf, "fabd_node.host"), conf_str(conf, "fabd_node.unit"));
    let (rc, said) = switch_node(conf, name, action, budget, python);
    if rc != 0 { return Err(format!("{prefix}: {unit} on {host} did not come back on {shown} (rc {rc}): {}", tail_chars(&said, 300))); }
    say(&format!("{prefix}: {unit} on {host} restarted on {shown}: {}", said.lines().next_back().unwrap_or("")));
    Ok(())
}

fn check_front_schema(release: &Path, state: &Path, unit: &str) -> Result<(), String> {
    let bin = release.join("bin/fabd");
    let refuse = |why: &str| format!("fabd-node: REFUSED: schema preflight for {}: {why}; leaving {unit} unchanged", bin.display());
    if !bin.is_absolute() || !state.is_absolute() {
        return Err(refuse("the selected binary and state directory must have absolute paths"));
    }
    if !is_native_elf(release) {
        return Err(refuse("the selected release does not have a readable native bin/fabd"));
    }
    let mut check_cmd = Command::new(&bin);
    check_cmd.arg("--state-root").arg(state).arg("check-schema");
    apply_tick_env(&mut check_cmd);
    let checked = capped(&mut check_cmd, None, Duration::from_secs(10), 4096)
        .map_err(|e| refuse(&format!("cannot run check-schema: {e}")))?;
    if !checked.finished() {
        return Err(refuse("check-schema timed out"));
    }
    if !checked.ok() {
        return Err(refuse(&format!("check-schema failed (rc {:?}): {}", checked.code(), tail_chars(checked.err_text().trim(), 400))));
    }
    if checked.out.as_slice() != crate::daemon::SCHEMA_CHECK_OK.as_bytes() {
        return Err(refuse("no check-schema compatibility reply from the selected release"));
    }
    Ok(())
}

/// The bin/fabd digest a release's artifact-manifest.json records (the mint's record_digests), or None when it records none.
fn fabd_digest(release: &Path) -> Option<String> {
    let doc: Value = serde_json::from_str(&read_text(&release.join("artifact-manifest.json")).ok()?).ok()?;
    let d = doc.get("record_digests")?.get("bin/fabd")?.get("sha256")?.as_str()?;
    (d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit())).then(|| d.to_ascii_lowercase())
}

/// The release a front unit runs: the one whose bin/fabd its ExecStart names.
fn unit_release(text: &str) -> Option<PathBuf> {
    let words = text.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
    let bin = Path::new(words.split_ascii_whitespace().find(|w| w.ends_with("/bin/fabd"))?);
    bin.parent()?.parent().map(Path::to_path_buf)
}

/// Whether the front unit `on_disk` may stay as it is while `release` is selected: (the release it runs, the bin/fabd digest
/// both record) when it runs another release, recording the same fabd build, and nothing else of the unit would change
/// (interpreter, stop budget, the unit settings). Anything unread restarts, as before.
fn same_fabd(conf: &Conf, release: &Path, on_disk: &str, python: Option<&str>, budget: i64, checked: bool) -> Option<(String, String)> {
    let kept = unit_release(on_disk)?;
    if canon(&kept) == canon(release) || !kept.join("bin/fabd").is_file() { return None; }
    let kept_python = if checked { None } else { node_python(conf, &kept).0 };
    if kept_python.as_deref() != python || stop_budget_s(&kept) != budget || front_unit_text(conf, &kept, python, budget).ok()? != on_disk { return None; }
    let digest = fabd_digest(release)?;
    (fabd_digest(&kept)? == digest).then(|| (release_name(&kept), digest))
}

/// The fabd beside the front as one look finds it, by systemd and its socket. Only `Down` is systemd's word that it does not
/// run: a pass that took `Starting` or `Unread` for it restarted a live fabd past every hold.
enum FrontFabd { Up, Starting, Down, Unread(String) }

// writes: fleet's own
fn follow_front(release: &Path, conf: &Conf, require_schema_check: bool, say: &mut dyn FnMut(&str)) -> Result<i32, String> {
    let commit = release_name(release);
    let c12 = head_chars(&commit, 12);
    let (unit, root, fh) = (conf_str(conf, "fabd_node.front_unit"), conf_str(conf, "fabd_node.root"), conf_str(conf, "fabd_node.front_host"));
    let state = Path::new(root).join("state");
    let database = fs::symlink_metadata(state.join(crate::sqlite_store::FABD_DB_FILE_NAME));
    let checked = require_schema_check || !matches!(database, Err(e) if e.kind() == io::ErrorKind::NotFound);
    if checked {
        check_front_schema(release, &state, unit)?;
    } else if !state.is_dir() {
        return Err(format!("fabd-node: {root}/state is not here, so no fabd state lives on {fh} yet; copy or initialize state there before starting fabd"));
    }
    // A state move or export (fabd_state.rs) holds this lock while fabd is stopped: a pass never restarts it mid-act.
    let _follow_lock = LockGuard::exclusive_until(&Path::new(root).join(".follow.lock"), Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| format!("fabd-node: locking {root}/.follow.lock (a fabd state move or export holds it while fabd is stopped): {e}"))?;
    let mark = Path::new(root).join(DEFER_MARK);
    let owed = read_defer_mark(&mark)?;
    let policy_changed = apply_policy(conf, release, say)?;
    if policy_changed {
        // Said at once: the next pass reads this policy as unchanged, so a pass that fails below would lose the restart.
        let since = owed.as_ref().map_or_else(now_epoch_s, |o| o.since);
        write_defer_mark(&mark, &commit, &DeferMark { since, unit: owed.as_ref().and_then(|o| o.unit.clone()), policy: true })?;
    }
    if apply_disk(conf, release, say)? { say(&format!("fabd-node: {unit}'s disk policy updated on {fh}")); }
    let python = if checked { None } else { resolve_python(conf, release, say) };
    let budget = stop_budget_s(release);
    let (text, path) = (front_unit_text(conf, release, python.as_deref(), budget)?, front_unit_path(conf)?);
    let on_disk = read_text_opt(&path).map_err(|e| format!("fabd-node: reading {}: {e}", path.display()))?;
    let unit_changed = on_disk.as_deref() != Some(text.as_str());
    let (qu, sock) = (sh_quote(unit), format!("{root}/state/run/fabd.sock"));
    let look = |timeout_s| match remote(conf, &format!("systemctl --user is-active -q {qu}"), None, timeout_s) {
        (0, _) if fleetd_infra::accept::connect(Path::new(&sock)).is_ok() => FrontFabd::Up,
        (0, _) => FrontFabd::Starting,
        (3 | 4, _) => FrontFabd::Down,
        (rc, said) => FrontFabd::Unread(format!("rc {rc}: {}", tail_chars(&said, 200))),
    };
    let ready = conf_i64(conf, "fabd_node.ready_s", 60).max(0) as u64;
    // A fabd that is starting re-adopts its jobs before it binds its socket: it gets fabd_node.ready_s, as after a restart.
    let come_up = |timeout_s| {
        let until = Instant::now() + Duration::from_secs(ready);
        loop {
            match look(timeout_s) {
                FrontFabd::Starting if Instant::now() < until => thread::sleep(Duration::from_millis(500)),
                seen => return seen,
            }
        }
    };
    let up = match come_up(30) {
        FrontFabd::Up => true,
        FrontFabd::Down => false,
        FrontFabd::Starting => { say(&format!("fabd-node: WARNING: {unit} is active and took no call on {sock} for {ready}s; it is restarted")); false }
        FrontFabd::Unread(why) => return Err(format!("fabd-node: whether {unit} runs on {fh} did not read ({why}), so nothing is restarted; the next pass looks again")),
    };
    let owed_since = owed.as_ref().map(|o| o.since);
    // The unit is written just before the restart it owes, so while it still reads as it did when the restart was first
    // held, fabd runs what it names; with no policy change held either, a live that came back to that leaves nothing owed.
    let unit_now = on_disk.as_deref().map(|t| sha256_hex(t.as_bytes()));
    let owes = owed.as_ref().is_some_and(|o| o.policy || o.unit.is_none() || o.unit != unit_now);
    let settle = |say: &mut dyn FnMut(&str)| -> Result<(), String> {
        if owed.is_none() { return Ok(()); }
        fs::remove_file(&mark).map_err(|e| format!("fabd-node: clearing the owed-restart mark {}: {e}", mark.display()))?;
        say(&format!("fabd-node: the restart {unit} owed is dropped: live came back to what it runs"));
        Ok(())
    };
    let fence = state.join(crate::engine::DISPATCH_FENCE_REL);
    // A release that changes nothing fabd runs leaves it up on the release its unit names. Decided before the unit is
    // written, so the unit, the process and fabd's own release_commit agree.
    if unit_changed && !policy_changed && !owes {
        if let Some((kept, digest)) = on_disk.as_deref().and_then(|t| same_fabd(conf, release, t, python.as_deref(), budget, checked)) {
            if up {
                if fence.exists() { lift_fence_here(conf, &state, &fence, say)?; }
                settle(say)?;
                let k12 = head_chars(&kept, 12);
                note_kept(Path::new(root), &json!({ "kept": kept, "selected": commit, "fabd_sha256": digest, "unit": unit }))?;
                say(&format!(
                    "fabd-node: {unit} keeps release {k12} on {fh}: {c12}'s bin/fabd is the same build (sha256 {}) and fabd's policy and unit settings are unchanged, so it is not restarted",
                    head_chars(&digest, 16),
                ));
                return Ok(0);
            }
        }
    }
    let kept = node_attempts_outlive(&state, switch_timeout_s(ready, budget));
    let mut drain = None;
    if up {
        if !unit_changed && !policy_changed && !owes {
            // A fence an earlier pass left (its check failed, or it stopped before the check) is checked again each pass.
            if fence.exists() { lift_fence_here(conf, &state, &fence, say)?; }
            settle(say)?;
            say(&format!("fabd-node: {unit} already runs {c12} on {fh}")); return Ok(0);
        }
        // A held restart leaves the unit on the release fabd runs (it is written below, just before the restart), so the
        // unit, the process and fabd's release_commit agree, and the mark says what is owed and since when.
        let runs = on_disk.as_deref().and_then(unit_release).map_or_else(|| "a release its unit does not name".to_owned(), |r| release_name(&r));
        // The mark is written first, so the restart stays owed whatever this pass decides.
        let first = owed.clone().unwrap_or(DeferMark { since: now_epoch_s(), unit: unit_now.clone(), policy: false });
        let owe = DeferMark { policy: first.policy || policy_changed, ..first };
        write_defer_mark(&mark, &commit, &owe)?;
        match restart_hold(conf, &commit, &mark, owe.since, kept, last_restart_s(Path::new(root)))? {
            Owed::Hold(hold) => { say(&format!("{hold}; {unit} runs {} until then", head_chars(&runs, 12))); return Ok(0); }
            Owed::Go(line) => if let Some(line) = line { say(&line); },
            Owed::Drain { min_s, held } => match drain_for_restart(conf, &commit, min_s, held, budget, kept, say) {
                Ok(done) => drain = Some(done),
                Err(hold) => { say(&hold); return Ok(0); }
            },
        }
    }
    // A paused fabd that is not restarted is resumed, never left fenced to its lease's end.
    let resume_drain = |drain: &Option<Value>, say: &mut dyn FnMut(&str)| {
        if let Some(id) = drain.as_ref().and_then(|d| d.get("pause_id")).and_then(Value::as_str) {
            if let Err(r) = admin_dispatch(conf, "resume", id, None, crate::now_ms().saturating_add(600_000)) { say(&format!("fabd-node: WARNING: resuming fabd's dispatch after the failed restart: {}", r.said)); }
        }
    };
    if unit_changed {
        write_private_local(&path, &text, 0o644)
            .inspect_err(|_| resume_drain(&drain, say))
            .map_err(|e| format!("fabd-node: writing {}: {e}", path.display()))?;
        // `enable` reloads the manager itself unless told not to, and the manager answers no one during a reload: one is enough.
        let enable = format!("systemctl --user enable --no-reload -q {}", sh_quote(&format!("{unit}.service")));
        let (rc, said) = remote(conf, &format!("{enable} && systemctl --user daemon-reload"), None, 120);
        if rc != 0 {
            // Put the unit back as it was, so it names the release fabd runs and the next pass writes and reloads it again.
            let back = match on_disk.as_deref() {
                Some(old) => write_private_local(&path, old, 0o644).map_err(|e| e.to_string()),
                None => fs::remove_file(&path).map_err(|e| e.to_string()),
            };
            resume_drain(&drain, say);
            let back = back.err().map(|e| format!("; putting the unit back failed too ({e})")).unwrap_or_default();
            return Err(format!("fabd-node: {} was written and systemd did not take it (rc {rc}): {}; the unit is put back as it was{back} and the restart stays owed", path.display(), tail_chars(&said, 300)));
        }
        say(&format!("fabd-node: wrote {} for release {c12}", path.display()));
    }
    // The restarted fabd boots with dispatch fenced (engine DispatchLease::at_boot) and admits nothing until this pass has
    // read its effective disk policy (lift_dispatch_fence). The fence stays on any failure below: fail closed.
    let fence_id = format!("fabd-node-fence-{c12}");
    write_private_local(&fence, &format!("{fence_id}\n"), 0o600)
        .inspect_err(|_| resume_drain(&drain, say))
        .map_err(|e| format!("fabd-node: writing the dispatch fence {}: {e}", fence.display()))?;
    let (rc, said) = remote(conf, &format!("systemctl --user restart {qu}"), None, switch_timeout_s(ready, budget));
    if rc != 0 {
        resume_drain(&drain, say);
        return Err(format!("fabd-node: {unit} on {fh} did not come back on {c12} (rc {rc}): {}", tail_chars(&said, 300)));
    }
    if !(0..=ready.saturating_mul(2)).any(|_| matches!(look(15), FrontFabd::Up) || { thread::sleep(Duration::from_millis(500)); false }) {
        return Err(format!("fabd-node: {unit} on {fh} did not come back on {c12} (rc 3): not ready after {ready}s"));
    }
    lift_fence_here(conf, &state, &fence, say)?;
    let pid = parse_pid_val(&remote(conf, &format!("systemctl --user show -p MainPID --value {qu}"), None, 15).1);
    let mut row = json!({ "at": now_utc_iso(), "now": commit, "unit": unit, "pid": pid });
    // A restart the pass held says how long (the owed-restart mark's since), and the drain that ended the hold.
    if let Some(since) = owed_since { row["deferred_s"] = json!(now_epoch_s().saturating_sub(since)); }
    if let Some(d) = drain { row["drain"] = d; }
    let row = row.to_string();
    append_line(&Path::new(root).join("follow.jsonl"), &row).map_err(|e| format!("fabd-node: appending {root}/follow.jsonl: {e}"))?;
    match fs::remove_file(&mark) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("fabd-node: {unit} restarted on {c12}, and its owed-restart mark {} did not clear: {e}", mark.display())),
    }
    say(&format!("fabd-node: {unit} on {fh} restarted on {c12}: {row}"));
    Ok(0)
}

fn now_epoch_s() -> u64 { std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) }

/// Lift the dispatch fence the fabd beside the front booted under, or keep it and page (lift_dispatch_fence).
// writes: fleet's own
fn lift_fence_here(conf: &Conf, state: &Path, fence: &Path, say: &mut dyn FnMut(&str)) -> Result<(), String> {
    let text = read_text(fence).unwrap_or_default();
    let id = text.lines().next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| crate::engine::BOOT_FENCE_ID.to_owned());
    // A pass that resumed and then could not clear the fence left this mark (FENCE_LIFTING): its retry has nothing to lift.
    let lifting = text.lines().nth(1).map(str::trim) == Some(FENCE_LIFTING);
    let required = conf.get(FENCE_REQUIRED_KEY).and_then(Value::as_bool).unwrap_or(false);
    let room = conf_str(conf, FENCE_ROOM_KEY).to_owned();
    let fabd_json = read_text_opt(&state.join("fabd.json")).map_err(|e| e.to_string());
    let deadline = crate::now_ms().saturating_add(600_000);
    let mut said: Vec<String> = Vec::new();
    let out = lift_dispatch_fence(
        fabd_json, &id, required, lifting,
        || admin_dispatch(conf, "status", &id, None, deadline).map_err(|r| r.said),
        FenceSteps {
            mark: || fs::write(fence, format!("{id}\n{FENCE_LIFTING}\n")).map_err(|e| format!("marking {}: {e}", fence.display())),
            pause: || admin_dispatch(conf, "pause", &id, Some("the restarted fabd was found open past its boot fence; the fabd-node pass closed it"), deadline).map(|_| ()).map_err(|r| r.said),
            resume: || admin_dispatch(conf, "resume", &id, None, deadline).map(|_| ()).map_err(|r| r.said),
        },
        |text| {
            let mut cmd = std::process::Command::new("fleet");
            cmd.args(["chat", "post", "--room", &room, text]);
            apply_tick_env(&mut cmd);
            match cmd.output() {
                Ok(o) if o.status.success() => said.push(format!("fabd-node: paged #{room}")),
                Ok(o) => said.push(format!("fabd-node: WARNING: paging #{room} failed (rc {:?}): {}", o.status.code(), tail_chars(String::from_utf8_lossy(&o.stderr).trim(), 200))),
                Err(e) => said.push(format!("fabd-node: WARNING: paging #{room} failed: {e}")),
            }
        },
    );
    for l in said { say(&l); }
    let line = out?;
    match fs::remove_file(fence) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => say(&format!("fabd-node: WARNING: the fence was lifted and {} did not clear ({e}); the next restart boots fenced again and is checked again", fence.display())),
    }
    say(&line);
    Ok(())
}

const FENCE_LIFTING: &str = "lifting";

/// What lifting the fence does to the restarted fabd, in order: mark the fence file FENCE_LIFTING, then resume; `pause`
/// closes a dispatch that was open when it should have been fenced.
pub(crate) struct FenceSteps<M, P, R> { pub mark: M, pub pause: P, pub resume: R }

pub(crate) fn lift_dispatch_fence<M, P, R>(
    fabd_json: Result<Option<String>, String>, id: &str, required: bool, lifting: bool,
    status: impl FnOnce() -> Result<Value, String>, steps: FenceSteps<M, P, R>, mut alarm: impl FnMut(&str),
) -> Result<String, String>
where M: FnOnce() -> Result<(), String>, P: FnOnce() -> Result<(), String>, R: FnOnce() -> Result<(), String> {
    let stated = match &fabd_json {
        Ok(Some(text)) => serde_json::from_str::<Value>(text).map_err(|e| format!("fabd.json does not parse: {e}"))
            .map(|doc| doc.get("policy").and_then(|p| p.get(FENCED_KEY)).cloned()),
        Ok(None) => Err("fabd.json is missing".to_owned()),
        Err(e) => Err(format!("fabd.json does not read: {e}")),
    };
    let status = status();
    let effective = status.as_ref().map(|s| s.get("disk_policy").and_then(|p| p.get(FENCED_KEY)).cloned()).map_err(Clone::clone);
    let (paused, holder) = status.as_ref().ok().map_or((None, None), |s| (s.get("dispatch_paused").and_then(Value::as_bool), s.get("pause_id").and_then(Value::as_str)));
    let want = json!(required);
    let wrong = match (&stated, &effective) {
        (Err(e), _) => Some(e.clone()),
        (Ok(None), _) => Some(format!("fabd.json states no policy.{FENCED_KEY}; this rollout needs it stated as {required}")),
        (Ok(Some(v)), _) if *v != want => Some(format!("fabd.json states policy.{FENCED_KEY} = {v}, not the {required} {FENCE_REQUIRED_KEY} requires")),
        (_, Err(e)) => Some(format!("the restarted fabd's status did not read: {e}")),
        (_, Ok(None)) => Some(format!("the restarted fabd reports no effective {FENCED_KEY} (admin.dispatch disk_policy)")),
        (_, Ok(Some(v))) if *v != want => Some(format!("the restarted fabd runs {FENCED_KEY} = {v}, not {required}")),
        _ => None,
    };
    let held = paused == Some(true) && holder == Some(id);
    // A retry after this fence's own resume: dispatch open under the right policy is the lift already done.
    if wrong.is_none() && lifting && paused == Some(false) {
        return Ok(format!("fabd-node: dispatch fence {id} was lifted by an earlier pass (its marker did not clear); the fabd runs {FENCED_KEY} = {required}"));
    }
    let wrong = wrong.or_else(|| (!held).then(|| match (paused, holder) {
        (Some(true), h) => format!("dispatch is paused under {}, not the boot fence's lease", h.unwrap_or("?")),
        _ => "the restarted fabd did not boot fenced: dispatch was open".to_owned(),
    }));
    if let Some(why) = wrong {
        let state = match paused {
            Some(true) => format!("dispatch STAYS PAUSED under {}", holder.unwrap_or("?")),
            Some(false) => match (steps.pause)() {
                Ok(()) => format!("dispatch was OPEN and is PAUSED under {id} now"),
                Err(e) => format!("dispatch is OPEN: pausing it under {id} FAILED ({e})"),
            },
            None => format!("dispatch state UNKNOWN (status did not read); a fabd that booted under the fence holds it under {id}"),
        };
        let text = format!("fabd-node: {state}: {why}. Fix fabd.json (or {FENCE_REQUIRED_KEY}) and run the pass again, or admin.dispatch resume {id} by hand once the disk policy is right.");
        alarm(&text);
        return Err(text);
    }
    let fail = |e: String, alarm: &mut dyn FnMut(&str)| {
        let text = format!("fabd-node: dispatch STAYS PAUSED under {id}: the disk policy is right ({FENCED_KEY} = {required}) and {e}");
        alarm(&text);
        text
    };
    (steps.mark)().map_err(|e| fail(format!("the fence file did not mark: {e}"), &mut alarm))?;
    (steps.resume)().map_err(|e| fail(format!("the resume failed: {e}"), &mut alarm))?;
    Ok(format!("fabd-node: dispatch fence {id} lifted: fabd.json states and the restarted fabd runs {FENCED_KEY} = {required}"))
}

/// The restart a pass owes: since when, the sha256 of the unit as it read when the restart was first held (what fabd runs;
/// None in a mark that does not say), and whether a policy change is part of it (true in a mark that does not say).
#[derive(Clone)]
struct DeferMark {
    since: u64,
    unit: Option<String>,
    policy: bool,
}

/// The restart that is owed: the mark a held pass left, or None when no pass held one. A mark that does not read
/// fails the pass closed: its "since" is what lets the ceiling fire, so it is never guessed.
fn read_defer_mark(mark: &Path) -> Result<Option<DeferMark>, String> {
    let Some(text) = read_text_opt(mark).map_err(|e| format!("fabd-node: reading the owed-restart mark {}: {e}", mark.display()))? else { return Ok(None) };
    serde_json::from_str::<Value>(&text).ok().and_then(|v| Some(Some(DeferMark {
        since: v.get("since").and_then(Value::as_u64)?,
        unit: val_str(&v, "unit_sha256").map(str::to_owned),
        policy: v.get("policy") != Some(&Value::Bool(false)),
    })))
        .ok_or_else(|| format!("fabd-node: the owed-restart mark {} has no \"since\" ({}); remove it to start the hold over", mark.display(), head_chars(text.trim(), 120)))
}

fn write_defer_mark(mark: &Path, commit: &str, owe: &DeferMark) -> Result<(), String> {
    write_private_local(mark, &json!({ "release": commit, "since": owe.since, "unit_sha256": owe.unit, "policy": owe.policy }).to_string(), 0o644)
        .map_err(|e| format!("fabd-node: writing the owed-restart mark: {e}"))
}

/// Whether a restart keeps fabd's node attempts: a node holds a lost session's attempt node.lifeline_adopt_grace_s (fabd.json's
/// policy, else node_runner's default) for the restarted fabd to re-adopt, so when that outlasts the restart's own bound
/// (`switch_s`, switch_timeout_s) a node attempt costs the restart nothing. A policy that does not read keeps none: every
/// running job then holds the restart, as before re-adoption.
fn node_attempts_outlive(state: &Path, switch_s: u64) -> bool {
    read_text_opt(&state.join("fabd.json")).ok().flatten()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .map(|v| v.get("policy").and_then(|p| p.get("node.lifeline_adopt_grace_s")).and_then(Value::as_u64)
            .unwrap_or(crate::node_runner::DEFAULT_LIFELINE_ADOPT_GRACE_S))
        .is_some_and(|grace| grace >= switch_s)
}

/// fabd's RUNNING jobs a restart would end (all of them, unless `kept`: then not those it re-adopts, engine
/// `restart_keeps`) that have run past `min_s`, oldest first, with their ages in seconds. A job's age counts from
/// when it last entered the queue (`queued_ms`, else `created_ms`, as the engine's queue wait does): its attempt began
/// after that, so no job reads younger than it is (`updated_ms` moves with every grant resize, so it would).
fn running_past(jobs: &[crate::store::JobRecord], min_s: u64, now_ms: u64, kept: bool) -> Vec<(String, u64)> {
    oldest_first(jobs.iter().filter(|j| !(kept && crate::engine::restart_keeps(j))), now_ms, min_s)
}

/// fabd's RUNNING jobs, read once for every hold a pass weighs (running_past, land_gates).
fn running_jobs(state_root: &Path) -> Result<Vec<crate::store::JobRecord>, String> {
    Ok(crate::sqlite_store::read_jobs(state_root, 0)?.into_iter().filter(|j| j.state == crate::store::JobState::Running).collect())
}

/// The land gates fabd runs (engine `land_gate_class`: the land queue's train gate, its pre-gates and land-authority gates),
/// oldest first, whatever their age: a restart never goes in the middle of one, re-adopted or not.
fn land_gates(jobs: &[crate::store::JobRecord], now_ms: u64) -> Vec<(String, u64)> {
    oldest_first(jobs.iter().filter(|j| crate::engine::land_gate_class(j.land_priority, &j.extra).is_some()), now_ms, 0)
}

fn oldest_first<'a>(jobs: impl Iterator<Item = &'a crate::store::JobRecord>, now_ms: u64, min_s: u64) -> Vec<(String, u64)> {
    let mut old: Vec<(String, u64)> = jobs
        .map(|j| { let base = if j.queued_ms > 0 { j.queued_ms } else { j.created_ms }; (j.job_id.clone(), now_ms.saturating_sub(base) / 1000) })
        .filter(|&(_, age)| min_s == 0 || age > min_s)
        .collect();
    old.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    old
}

/// When a pass last restarted fabd: the newest follow.jsonl row naming the release it restarted onto (`now`), or None.
fn last_restart_s(root: &Path) -> Option<u64> {
    let text = read_text_opt(&root.join("follow.jsonl")).ok()??;
    let row = text.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v.get("now").is_some())?;
    u64::try_from(UtcTimestamp::parse_rfc3339(val_str(&row, "at")?)?.unix_parts().0).ok()
}

/// What a pass does with the restart it owes (restart_hold).
enum Owed {
    /// Hold it this pass: the line that says why.
    Hold(String),
    /// Restart now, saying the line when there is one.
    Go(Option<String>),
    /// The hold is past fabd_node.defer_restart_max_s: drain fabd (drain_for_restart), then restart.
    Drain { min_s: u64, held: u64 },
}

/// The restart a pass owes: held inside fabd_node.restart_min_interval_s of the last restart, then while fabd runs a land
/// gate or a job the restart would end (`running_past`, `kept`) past fabd_node.defer_restart_running_s: Hold(the line),
/// Go when nothing holds it, Drain once a gate or job hold has lasted fabd_node.defer_restart_max_s (Go, said, when
/// fabd_node.defer_drain_max_s is 0). The caller wrote `mark` first, so the restart stays owed whatever this pass decides;
/// jobs that do not read hold the restart (fail closed) and fail the pass.
fn restart_hold(conf: &Conf, commit: &str, mark: &Path, since: u64, kept: bool, last_restart: Option<u64>) -> Result<Owed, String> {
    let (c12, unit, root) = (head_chars(commit, 12), conf_str(conf, "fabd_node.front_unit"), conf_str(conf, "fabd_node.root"));
    let now = now_epoch_s();
    let owed = format!("owed since {} ({}s)", UtcTimestamp::from_unix_parts(i64::try_from(since).unwrap_or(0), 0).map_or_else(|| since.to_string(), UtcTimestamp::format_utc_seconds), now.saturating_sub(since));
    let gap = u64::try_from(conf_i64(conf, RESTART_INTERVAL_KEY, RESTART_INTERVAL_DEFAULT_S)).unwrap_or(0);
    if let Some(ago) = last_restart.map(|t| now.saturating_sub(t)).filter(|&ago| ago < gap) {
        return Ok(Owed::Hold(format!(
            "fabd-node: defer restart onto {c12}, {owed}: {unit} last restarted {ago}s ago, inside {RESTART_INTERVAL_KEY} {gap}s; it goes on the first pass {}s from now or later",
            gap - ago,
        )));
    }
    let min_s = u64::try_from(conf_i64(conf, DEFER_RUNNING_KEY, 300)).unwrap_or(0);
    // Jobs that do not read hold the restart (fail closed), unless fabd_node.defer_restart_running_s is 0, which never
    // holds on an unread state (as before land gates were read): the restart goes, and says the jobs did not read.
    let jobs = match running_jobs(&Path::new(root).join("state")) {
        Ok(jobs) => jobs,
        Err(e) if min_s == 0 => return Ok(Owed::Go(Some(format!(
            "fabd-node: restart onto {c12}: fabd's jobs did not read ({e}), so no land gate is known to run, and {DEFER_RUNNING_KEY} is 0"
        )))),
        Err(e) => return Err(format!(
            "fabd-node: defer restart onto {c12}, {owed}: fabd's jobs did not read ({e}), so {unit} keeps running and is not restarted; the restart stays owed in {}",
            mark.display(),
        )),
    };
    let (held, max_s) = (now.saturating_sub(since), u64::try_from(conf_i64(conf, DEFER_MAX_KEY, 1800)).unwrap_or(0));
    let gates = land_gates(&jobs, crate::now_ms());
    let old = if min_s == 0 { Vec::new() } else { running_past(&jobs, min_s, crate::now_ms(), kept) };
    // A land gate holds whatever fabd_node.defer_restart_running_s says, and like a long job only up to the max hold.
    let what = match (gates.first(), old.first()) {
        (None, None) => return Ok(Owed::Go(None)),
        (Some((job, age)), _) => format!("{} land gate(s) run on fabd (oldest {job} {age}s)", gates.len()),
        (None, Some((job, age))) => format!("{} running jobs past {min_s}s that a restart ends (oldest {job} {age}s)", old.len()),
    };
    if held < max_s {
        return Ok(Owed::Hold(format!("fabd-node: defer restart onto {c12}, {owed}: {what}; held {held}s of {DEFER_MAX_KEY} {max_s}s")));
    }
    if conf_i64(conf, DEFER_DRAIN_KEY, 300) <= 0 {
        return Ok(Owed::Go(Some(format!(
            "fabd-node: restart onto {c12} anyway: held {held}s, past {DEFER_MAX_KEY} {max_s}s, and {DEFER_DRAIN_KEY} is 0; {what} end and requeue"
        ))));
    }
    Ok(Owed::Drain { min_s, held })
}

/// Where the fabd beside the front takes a domain admin's call, and the token of one (fabd_node.admin_token, under
/// fabd_node.root unless absolute).
fn admin_door(conf: &Conf) -> Result<(PathBuf, Option<String>), crate::client_cli::AdminRefusal> {
    let root = Path::new(conf_str(conf, "fabd_node.root"));
    let tok = Path::new(conf_str(conf, "fabd_node.admin_token"));
    let tok = if tok.is_absolute() { tok.to_path_buf() } else { root.join(tok) };
    let token = read_text_opt(&tok).map_err(|e| crate::client_cli::AdminRefusal { exit: 1, code: None, said: format!("reading {}: {e}", tok.display()) })?
        .map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
    Ok((root.join("state/run/fabd.sock"), token))
}

/// Ask fabd to add one project for its first test (admin.project.onboard, server.rs op_member_onboard). `seat` is the
/// member the front proved (fleetd-land right.rs member_of) and `box_root` the box's shared fab client root, whose login
/// gets the four rights of a test there. The op is fixed here, so a caller can ask fabd for nothing else by this way.
/// Whether the project is new; Err is what fabd, or the way to it, said.
pub fn onboard_member_project(fleet_home: &Path, box_root: &Path, project: &str, seat: &str, reserved_prefix: &str) -> Result<bool, String> {
    let conf = load_settings(fleet_home)?;
    let key = box_root.join("id_ed25519.pub");
    let text = read_text_opt(&key).map_err(|e| format!("reading {}: {e}", key.display()))?.unwrap_or_default();
    let login = text.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    if login.is_empty() { return Err(format!("the box has no shared fab login ({} is not there). Next: an admin enrolls one", key.display())); }
    let (sock, token) = admin_door(&conf).map_err(|r| r.said)?;
    let body = Map::from_iter([("project", project), ("seat", seat), ("login", login.as_str()), ("reserved_prefix", reserved_prefix)].map(|(k, v)| (k.to_owned(), json!(v))));
    let answer = crate::client_cli::admin_rpc(&sock, token, "admin.project.onboard", body).map_err(|r| r.said)?;
    Ok(answer["onboarded"] == true || answer["result"]["onboarded"] == true)
}

/// One admin.dispatch call to the fabd this pass restarts (its lease is the one a
/// rollback takes): `pause` fences fabd's dispatch until the lease lapses (fabd.rollback_pause_ttl_s) or `not_after_ms`,
/// `renew` extends it, `resume` lifts it. A pause's `reason` rides in each queued job's reason beside the id, so the
/// queue says a drain, not a rollback. The token is fabd_node.admin_token, under fabd_node.root unless absolute. Each action
/// is safe to repeat, so a call the socket lost (exit 94, no answer of fabd's) is asked again for up to fabd_node.ready_s:
/// one lost call left dispatch paused until the next pass, or sent a restart under the jobs its drain waited for.
fn admin_dispatch(conf: &Conf, action: &str, id: &str, reason: Option<&str>, not_after_ms: u64) -> Result<Value, crate::client_cli::AdminRefusal> {
    let (sock, token) = admin_door(conf)?;
    let mut body = Map::new();
    body.insert("action".into(), json!(action));
    body.insert("pause_id".into(), json!(id));
    body.insert("not_after_ms".into(), json!(not_after_ms));
    if let Some(r) = reason { body.insert("reason".into(), json!(r)); }
    let until = Instant::now() + Duration::from_secs(conf_i64(conf, "fabd_node.ready_s", 60).max(0) as u64);
    loop {
        match crate::client_cli::admin_rpc(&sock, token.clone(), "admin.dispatch", body.clone()) {
            Err(lost) if lost.exit == 94 && Instant::now() < until => thread::sleep(Duration::from_millis(500)),
            said => return said,
        }
    }
}

/// The drain at fabd_node.defer_restart_max_s, before the restart it owes: pause fabd's dispatch so no new attempt
/// starts, then wait, reading fabd's jobs and renewing the pause every DRAIN_POLL, until no land gate runs and no job has run past `min_s` or
/// fabd_node.defer_drain_max_s passes (cut to what fabd_node.timeout_s leaves the pass past the restart's own budget).
/// Every stage is said. Ok(what the drain did, for follow.jsonl): the restart goes, and whatever still runs requeues;
/// the restarted fabd holds no pause, since the lease lives in the process. Err(the hold line): another lease holds
/// dispatch (a rollback in flight), so this pass holds the restart. A pause fabd will not take (no token, no answer)
/// is said and the restart goes, as the ceiling did before the drain.
fn drain_for_restart(conf: &Conf, commit: &str, min_s: u64, held: u64, budget: i64, kept: bool, say: &mut dyn FnMut(&str)) -> Result<Value, String> {
    let (c12, root) = (head_chars(commit, 12), conf_str(conf, "fabd_node.root"));
    let max_s = conf_i64(conf, DEFER_MAX_KEY, 1800);
    let want = u64::try_from(conf_i64(conf, DEFER_DRAIN_KEY, 300)).unwrap_or(0);
    let ready = conf_i64(conf, "fabd_node.ready_s", 60).max(0) as u64;
    let pass_s = u64::try_from(conf_i64(conf, "fabd_node.timeout_s", 600)).unwrap_or(600);
    let bound = want.min(pass_s.saturating_sub(switch_timeout_s(ready, budget)).saturating_sub(DRAIN_PASS_MARGIN_S));
    let id = format!("fabd-node-drain-{c12}");
    let not_after = crate::now_ms().saturating_add(bound.saturating_add(120).saturating_mul(1000));
    let cut = if bound < want { format!(", cut from {want}s to what fabd_node.timeout_s {pass_s}s leaves past the restart") } else { String::new() };
    say(&format!(
        "fabd-node: drain before restart onto {c12}: held {held}s, past {DEFER_MAX_KEY} {max_s}s; pausing fabd's dispatch (admin.dispatch {id}) up to {bound}s ({DEFER_DRAIN_KEY}{cut}) for the jobs past {min_s}s that a restart ends to finish"
    ));
    match admin_dispatch(conf, "pause", &id, Some(&format!("fabd-node drain before restart onto {c12}")), not_after) {
        Ok(_) => {}
        Err(r) if r.code.as_deref() == Some("CONFLICT") => {
            return Err(format!("fabd-node: defer restart onto {c12}: fabd's dispatch is held under another lease ({}), a rollback's; the restart stays owed", r.said));
        }
        Err(r) => {
            say(&format!("fabd-node: WARNING: drain before restart onto {c12}: fabd did not take the pause ({}); the restart goes now and its running jobs requeue", r.said));
            return Ok(json!({ "pause_id": id, "outcome": "not paused", "s": 0 }));
        }
    }
    let (state, start) = (Path::new(root).join("state"), Instant::now());
    // What the drain waits for: the land gates fabd runs, then the jobs past min_s a restart ends, oldest first each.
    let waiting = |jobs: &[crate::store::JobRecord]| {
        let mut w = land_gates(jobs, crate::now_ms());
        // min_s 0 holds for no job (fabd_node.defer_restart_running_s 0), so a gate-only drain waits for its gates alone.
        let long = if min_s == 0 { Vec::new() } else { running_past(jobs, min_s, crate::now_ms(), kept) };
        let more: Vec<(String, u64)> = long.into_iter().filter(|(j, _)| !w.iter().any(|(g, _)| g == j)).collect();
        w.extend(more);
        w
    };
    let (outcome, left) = loop {
        let old = match running_jobs(&state) {
            Ok(jobs) => waiting(&jobs),
            Err(e) => { say(&format!("fabd-node: WARNING: drain before restart onto {c12}: fabd's jobs did not read ({e}); the restart goes now")); break ("unread", None); }
        };
        if old.is_empty() { break ("drained", Some(old)); }
        let spent = start.elapsed();
        if spent.as_secs() >= bound { break ("bound", Some(old)); }
        thread::sleep(DRAIN_POLL.min(Duration::from_secs(bound).saturating_sub(spent)));
        if let Err(r) = admin_dispatch(conf, "renew", &id, None, not_after) {
            say(&format!("fabd-node: WARNING: drain before restart onto {c12}: the pause did not renew ({}); the restart goes now", r.said));
            break ("lease lost", running_jobs(&state).ok().map(|j| waiting(&j)));
        }
    };
    let s = start.elapsed().as_secs();
    let requeue = left.as_ref().map_or(Value::Null, |l| json!(l.len()));
    match (outcome, left.as_ref().and_then(|l| l.first())) {
        ("drained", _) => say(&format!("fabd-node: drained for restart onto {c12} in {s}s: no land gate runs and no job runs past {min_s}s; restarting")),
        (_, Some((job, age))) => say(&format!(
            "fabd-node: restart onto {c12} after a {s}s drain ({outcome}): {} land gates and running jobs past {min_s}s end and requeue (oldest {job} {age}s)", left.as_ref().map_or(0, Vec::len)
        )),
        _ => say(&format!("fabd-node: restart onto {c12} after a {s}s drain ({outcome})")),
    }
    Ok(json!({ "pause_id": id, "outcome": outcome, "s": s, "requeue": requeue }))
}

fn plan(release_arg: Option<&Path>, fleet_home: &Path, say: &mut dyn FnMut(&str)) -> Result<i32, String> {
    let conf = load_settings(fleet_home)?;
    if nothing_to_follow(release_arg, &conf) { say("fabd-node: plan: fabd_node.host is empty, so no node runs fabd; nothing to do"); return Ok(0); }
    let release = pick_release(release_arg, &conf, fleet_home, say)?;
    let commit = release_name(&release);
    if !conf_str(&conf, "fabd_node.front_host").is_empty() {
        let (python, _) = node_python(&conf, &release);
        let (text, unit_path) = (front_unit_text(&conf, &release, python.as_deref(), stop_budget_s(&release))?, front_unit_path(&conf)?);
        say(&format!("fabd-node: plan: fabd runs beside the front on {}; this pass would render {} as:\n{text}", conf_str(&conf, "fabd_node.front_host"), unit_path.display()));
        let runs = read_text_opt(&unit_path).ok().flatten().as_deref().and_then(unit_release).map(|r| release_name(&r));
        let mark = Path::new(conf_str(&conf, "fabd_node.root")).join(DEFER_MARK);
        let owed = read_defer_mark(&mark)?.map(|DeferMark { since, .. }| format!(
            "a restart is owed since {} ({})", UtcTimestamp::from_unix_parts(i64::try_from(since).unwrap_or(0), 0).map_or_else(|| since.to_string(), UtcTimestamp::format_utc_seconds), mark.display(),
        ));
        say(&format!("fabd-node: plan: {} runs {}; {}", conf_str(&conf, "fabd_node.front_unit"), runs.as_deref().unwrap_or("a release its unit does not name"), owed.as_deref().unwrap_or("no restart is owed")));
        say("fabd-node: plan: nothing was changed");
        return Ok(0);
    }
    if conf_str(&conf, "fabd_node.host").is_empty() { say("fabd-node: plan: fabd_node.host is empty, so no node runs fabd; nothing to do"); return Ok(0); }
    let (host, root, unit) = check_node_target(&conf, "fabd-node")?;
    let (rc, said) = remote(&conf, &format!("readlink {}/tree", sh_quote(root)), None, 60);
    let live = if rc == 0 { said.lines().next_back().unwrap_or("") } else { "" };
    let (budget, (python, short)) = (stop_budget_s(&release), node_python(&conf, &release));
    let (action, why, _) = unit_plan(unit_state(&conf).as_ref(), budget, &conf, python.as_deref());
    say(&format!("fabd-node: plan: {host}:{root}/tree names {}; this pass would point it at releases/{commit}", if live.is_empty() { "nothing" } else { live }));
    let warn_s = short.map(|s| format!(" (WARNING: {s})")).unwrap_or_default();
    say(&format!("fabd-node: plan: the unit's interpreter would be {}{warn_s}", python.as_deref().unwrap_or("native-elf")));
    let (refusal, note) = hotfix_hold(&conf, &release, &commit);
    if let Some(r) = refusal { say(&format!("fabd-node: plan: would keep the hotfix and change nothing: {r}")); say("fabd-node: plan: nothing was changed"); return Ok(0); }
    if let Some(n) = note { say(&format!("fabd-node: plan: {n}")); }
    match action {
        UnitAction::Refuse => say(&format!("fabd-node: plan: would change nothing: {why}")),
        UnitAction::Recreate => say(&format!("fabd-node: plan: would stop {unit} and make it again ({why}): {}", unit_properties(budget).join(" "))),
        UnitAction::Restart => say(&format!("fabd-node: plan: would restart {unit} as it is ({why})")),
    }
    say("fabd-node: plan: nothing was changed");
    Ok(0)
}

/// `<estate>/live`, with the estate root expanded as release_follower.rs `expand` does: `{global}` the fleet home's _global,
/// `{fleet}` the fleet home, a leading `~` the home.
/// An estate root that is not a non-empty text is an error, never the empty path.
fn live_link(conf: &Conf, fleet_home: &Path) -> Result<PathBuf, String> {
    let raw = conf.get(ESTATE_ROOT_KEY).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("fabd-node: {ESTATE_ROOT_KEY} is {}, not an estate root, so this pass cannot find live", conf.get(ESTATE_ROOT_KEY).map_or("unset".to_string(), Value::to_string)))?;
    Ok(PathBuf::from(expand_home_path(raw, fleet_home)).join("live"))
}

/// Who gave this pass its --release: the systemd unit it runs in (the last part of its cgroup), else its command line.
fn pass_owner() -> String {
    match read_text(Path::new("/proc/self/cgroup")) {
        Ok(t) => t.lines().filter_map(|l| l.rsplit('/').next()).find(|u| u.ends_with(".service"))
            .map_or_else(|| "its command line".to_string(), |u| format!("{u}'s ExecStart")),
        Err(e) => format!("its command line (/proc/self/cgroup unread: {e})"),
    }
}

fn pick_release(release_arg: Option<&Path>, conf: &Conf, fleet_home: &Path, say: &mut dyn FnMut(&str)) -> Result<PathBuf, String> {
    let link = live_link(conf, fleet_home)?;
    let live = match fs::canonicalize(&link) {
        Ok(l) => Some(l),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("fabd-node: reading the live link {}: {e}", link.display())),
    };
    let Some(arg) = release_arg else {
        return live.ok_or_else(|| format!("fabd-node: {} names no release here, and no --release was given", link.display()));
    };
    let pinned = canon(arg);
    match live.as_ref() {
        None => say(&format!("fabd-node: no live link at {}; this pass runs --release {}", link.display(), arg.display())),
        Some(l) if *l != pinned => say(&format!(
            "fabd-node: hold: {} pins this pass to {} with --release {}; live ({}) is {} and is not selected",
            pass_owner(), head_chars(&release_name(&pinned), 12), arg.display(), link.display(), head_chars(&release_name(l), 12),
        )),
        Some(_) => {}
    }
    Ok(pinned)
}

/// No fabd to move (no front host, no node host) and no --release to check: a fresh estate has no live link either, so the
/// pass says so and is done before it looks for one.
fn nothing_to_follow(release_arg: Option<&Path>, conf: &Conf) -> bool {
    release_arg.is_none() && conf_str(conf, "fabd_node.front_host").is_empty() && conf_str(conf, "fabd_node.host").is_empty()
}

/// The release fabd stays on when live went back for a fault that is not fabd's; None: this pass follows live.
fn kept_over_a_setback(release_arg: Option<&Path>, live: &Path, conf: &Conf, fleet_home: &Path, say: &mut dyn FnMut(&str)) -> Result<Option<PathBuf>, String> {
    let link = live_link(conf, fleet_home)?;
    if conf_str(conf, "fabd_node.front_host").is_empty() || release_arg.is_some_and(|a| a != link) { return Ok(None); }
    let (path, record) = (front_unit_path(conf)?, link.with_file_name("follow-state.json"));
    let text = read_text_opt(&path).map_err(|e| format!("fabd-node: reading {}: {e}", path.display()))?;
    let Some(runs) = text.as_deref().and_then(unit_release).filter(|r| canon(r) != canon(live)) else { return Ok(None) };
    let state: Value = match read_text_opt(&record).map(|t| t.map(|t| serde_json::from_str(&t))) {
        Ok(None) => return Ok(None),
        Ok(Some(Ok(v))) => v,
        Ok(Some(Err(e))) => { say(&format!("fabd-node: WARNING: {} does not read ({e}), so why live moved is unknown and fabd follows it", record.display())); return Ok(None); }
        Err(e) => { say(&format!("fabd-node: WARNING: {} does not read ({e}), so why live moved is unknown and fabd follows it", record.display())); return Ok(None); }
    };
    let (was, now) = (release_name(&runs), release_name(live));
    let Some(back) = state.get("taken_back").filter(|b| val_str(b, "sha") == Some(was.as_str()) && val_str(b, "relief") == Some(now.as_str())) else { return Ok(None) };
    let Some(units) = back.get("units").and_then(Value::as_array) else { return Ok(None) };
    let (units, unit) = (json_words(Some(&Value::Array(units.clone()))), conf_str(conf, "fabd_node.front_unit"));
    if units.iter().any(|u| *u == format!("{unit}.service")) { return Ok(None); }
    let root = Path::new(conf_str(conf, "fabd_node.root"));
    if let Err(e) = check_front_schema(&runs, &root.join("state"), unit) {
        say(&format!("fabd-node: {unit} follows live back to {}: {e}", head_chars(&now, 12)));
        return Ok(None);
    }
    let fault = if units.is_empty() { "the front's own fault".to_owned() } else { format!("the fault of {}", units.join(", ")) };
    let why = format!("{} was taken back for {fault}, not fabd's", head_chars(&was, 12));
    note_kept(root, &json!({ "kept": was, "selected": now, "unit": unit, "why": why }))?;
    say(&format!("fabd-node: {unit} stays on {}; live is {}: {why}", head_chars(&was, 12), head_chars(&now, 12)));
    Ok(Some(runs))
}

/// Append `row`, that fabd was kept on one release (`kept`) while another was `selected`, to follow.jsonl, once.
fn note_kept(root: &Path, row: &Value) -> Result<(), String> {
    let follow = root.join("follow.jsonl");
    let last = last_row(&follow);
    if last.as_ref().is_some_and(|v| ["kept", "selected"].iter().all(|k| v.get(k) == row.get(k))) { return Ok(()); }
    let mut row = row.clone();
    row["at"] = json!(now_utc_iso());
    append_line(&follow, &row.to_string()).map_err(|e| format!("fabd-node: appending {}: {e}", follow.display()))
}

fn last_row(follow: &Path) -> Option<Value> {
    read_text_opt(follow).ok().flatten().and_then(|t| t.lines().next_back().and_then(|l| serde_json::from_str(l).ok()))
}

/// What `fab capacity` says when live is not the release this fabd runs from: both, and why. None: they are the same, or
/// fabd runs from no estate.
pub(crate) fn live_note(release: &Path, root: &Path) -> Option<(String, String)> {
    let releases = release.parent().filter(|p| p.ends_with("releases"))?;
    let (runs, live) = (release_name(release), release_name(&fs::canonicalize(releases.with_file_name("live")).ok()?));
    if runs == live { return None; }
    let row = last_row(&root.join("follow.jsonl")).filter(|v| val_str(v, "kept") == Some(runs.as_str()) && val_str(v, "selected") == Some(live.as_str()));
    let why = row.map_or_else(|| "fabd-node's next pass follows live".to_owned(), |v| val_str(&v, "why").unwrap_or("live's fabd is the same build").to_owned());
    let line = format!("fabd runs {}, live is {}: {why}", head_chars(&runs, 12), head_chars(&live, 12));
    Some((live, line))
}

fn follow(release_arg: Option<&Path>, fleet_home: &Path, require_schema_check: bool, say: &mut dyn FnMut(&str)) -> Result<i32, String> {
    let conf = load_settings(fleet_home)?;
    if nothing_to_follow(release_arg, &conf) { say("fabd-node: fabd_node.host is empty, so no node runs fabd; nothing to do"); return Ok(0); }
    let mut release = pick_release(release_arg, &conf, fleet_home, say)?;
    if let Some(runs) = kept_over_a_setback(release_arg, &release, &conf, fleet_home, say)? { release = runs; }
    let commit = release_name(&release);
    let c12 = head_chars(&commit, 12);
    if !release.join("artifact-manifest.json").is_file() { return Err(format!("fabd-node: {} is no release (no artifact-manifest.json)", release.display())); }
    if !conf_str(&conf, "fabd_node.front_host").is_empty() { return follow_front(&release, &conf, require_schema_check, say); }
    if conf_str(&conf, "fabd_node.host").is_empty() { say("fabd-node: fabd_node.host is empty, so no node runs fabd; nothing to do"); return Ok(0); }
    let (host, root, unit) = check_node_target(&conf, "fabd-node")?;
    let (refusal, note) = hotfix_hold(&conf, &release, &commit);
    if let Some(r) = refusal { say(&r); return Err(r); }
    if let Some(n) = note { say(&n); }
    let dest = format!("{root}/releases/{commit}");
    let same = remote(&conf, &format!("test \"$(readlink {}/tree)\" = releases/{} && systemctl --user is-active -q {} && {} && echo same", sh_quote(root), sh_quote(&commit), sh_quote(unit), remote_answers_sh(&conf)), None, 60).1.ends_with("same");
    let have = same || remote(&conf, &format!("test -d {} && echo have", sh_quote(&dest)), None, 60).1.ends_with("have");
    if !have {
        let incoming = format!("{root}/releases/.in-{commit}-{}", std::process::id());
        let mine = tree_digest(&release).map_err(|e| format!("fabd-node: digesting {}: {e}", release.display()))?;
        let mut how = match ship_delta(&conf, &release, &incoming, say) { Some(h) => h, None => ship_whole(&conf, &release, &incoming)? };
        let (mut rc, mut theirs) = remote_digest(&conf, &format!("{incoming}/{commit}"));
        if (rc != 0 || theirs.lines().next_back() != Some(mine.as_str())) && how != "whole" {
            say(&format!("fabd-node: the {how} copy of {c12} does not match (node {}); shipping it whole", tail_chars(&theirs, 120)));
            how = ship_whole(&conf, &release, &incoming)?;
            (rc, theirs) = remote_digest(&conf, &format!("{incoming}/{commit}"));
        }
        if rc != 0 || theirs.lines().next_back() != Some(mine.as_str()) {
            return Err(format!("fabd-node: the node's copy of {c12} does not match (local {}, node {}); left in {incoming}", head_chars(&mine, 16), tail_chars(&theirs, 200)));
        }
        let (qi, qd, qs) = (sh_quote(&incoming), sh_quote(&dest), sh_quote(&format!("{incoming}/{commit}")));
        let (rc, said) = remote(&conf, &format!("chmod u+w {qs} && mv -T {qs} {qd} && chmod -R a-w {qd} && rmdir {qi}"), None, REMOTE_TIMEOUT_S);
        if rc != 0 { return Err(format!("fabd-node: placing {c12} failed (rc {rc}): {}", tail_chars(&said, 300))); }
        say(&format!("fabd-node: shipped {c12} to {host}:{dest} as {how} (digest {})", head_chars(&mine, 16)));
    }
    let policy_changed = apply_policy(&conf, &release, say)?;
    if policy_changed { say(&format!("fabd-node: {unit}'s policy changed (the lines above); it restarts to read it")); }
    if apply_disk(&conf, &release, say)? { say(&format!("fabd-node: {unit}'s disk policy updated on {host}")); }
    let (budget, python, state) = (stop_budget_s(&release), resolve_python(&conf, &release, say), unit_state(&conf));
    let (action, why, warn) = unit_plan(state.as_ref(), budget, &conf, python.as_deref());
    let mismatch = state.as_ref().is_some_and(|st| unit_python_mismatch(st, &conf, python.as_deref()).is_some());
    if same && !policy_changed && !(action == UnitAction::Recreate && mismatch) {
        apply_prune(&conf, say); say(&format!("fabd-node: {unit} already runs {c12} on {host}")); return Ok(0);
    }
    if action == UnitAction::Refuse { return Err(format!("fabd-node: {unit} on {host} is left as it is, on its release: {why}")); }
    if action == UnitAction::Recreate { say(&format!("fabd-node: {unit} on {host} is made again ({why}): {}", unit_properties(budget).join(" "))); }
    else if warn { say(&format!("fabd-node: WARNING: {unit} on {host}: {why}")); }
    switch_and_report(&conf, (&commit, c12, "fabd-node"), action, budget, python.as_deref(), say)?;
    apply_prune(&conf, say);
    Ok(0)
}

fn is_safe_hotfix_path(p: &str) -> bool {
    is_safe_rel_path(p) && !p.starts_with(':') && !p.contains(['\n', '\r'])
}

#[allow(clippy::too_many_arguments)]
fn hotfix(
    release_arg: &Path, fleet_home: &Path, commit: &str, reason: &str,
    repo_arg: Option<&str>, label_arg: Option<&str>, paths: &[String], plan_only: bool, say: &mut dyn FnMut(&str),
) -> Result<i32, String> {
    let release = canon(release_arg);
    let (base, conf) = (release_name(&release), load_settings(fleet_home)?);
    if !conf_str(&conf, "fabd_node.front_host").is_empty() {
        return Err("fabd-node: hotfix: fabd runs beside the front on the selected release in place; land the fix and select its release".into());
    }
    if conf_str(&conf, "fabd_node.host").is_empty() { return Err("fabd-node: hotfix: fabd_node.host is empty, so no node runs fabd".into()); }
    let (host, root, unit) = check_node_target(&conf, "fabd-node: hotfix")?;
    if base.is_empty() || base.starts_with(['.', '-']) || base.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("fabd-node: hotfix: invalid release name {base:?}"));
    }
    if let Some(bad) = paths.iter().find(|p| !is_safe_hotfix_path(p)) {
        return Err(format!("fabd-node: hotfix: invalid path {bad:?}"));
    }
    if commit.is_empty() || commit.starts_with('-') || commit.contains('\0') { return Err(format!("fabd-node: hotfix: {commit} is no commit")); }
    let repo = repo_arg.map(str::to_string).or_else(|| home_repo(&release))
        .ok_or_else(|| format!("fabd-node: hotfix: no --repo, and {}'s manifest names no home_repo", release.display()))?;
    let (rc, out) = git_run(&repo, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{commit}^{{commit}}")])?;
    let source = String::from_utf8_lossy(&out).trim().to_string();
    if rc != 0 || !is_commit_hex(&source) { return Err(format!("fabd-node: hotfix: {commit} is no commit in {repo}")); }
    let (parent, s12) = (format!("{source}^"), head_chars(&source, 12));
    let mut diff_args: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-textconv", "--binary", &parent, &source, "--"];
    diff_args.extend(paths.iter().map(String::as_str));
    let (rc, diff) = git_run(&repo, &diff_args)?;
    if rc != 0 || diff.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(format!("fabd-node: hotfix: {s12}'s diff is empty or did not read (rc {rc}): {}", tail_chars(&String::from_utf8_lossy(&diff), 300)));
    }
    let label = label_arg.unwrap_or_else(|| head_chars(&source, 10));
    if !is_hotfix_label(label) { return Err(format!("fabd-node: hotfix: label {label:?} is not [A-Za-z0-9._-]{{1,40}}")); }
    let name = format!("{}-hotfix-{label}", head_chars(&base, 10));
    let marker = format!("source={source}\nbase={base}\nreason={}\nat={}\npaths={}\n",
        reason.split_whitespace().collect::<Vec<_>>().join(" "), now_utc_iso(), if paths.is_empty() { "all".into() } else { paths.join(" ") });
    let where_s = format!("{host}:{root}");
    if plan_only {
        say(&format!("fabd-node: hotfix plan: would copy {where_s}/releases/{base} to releases/{name}, apply {s12}'s diff ({} bytes), write {HOTFIX_MARKER} (source={s12}), point tree at it and restart {unit}", diff.len()));
        say("fabd-node: hotfix plan: nothing was changed");
        return Ok(0);
    }
    let python = resolve_python(&conf, &release, say);
    let incoming = format!("releases/.in-{name}-{}", std::process::id());
    let (qr, qb, qn, qi, qm, qf) = (sh_quote(root), sh_quote(&base), sh_quote(&name), sh_quote(&incoming), sh_quote(&marker), sh_quote(HOTFIX_MARKER));
    let script = format!(
        "set -e; cd {qr}; exec 9>.follow.lock; {REMOTE_LOCK_CMD} 9; \
         [ -d releases/{qb} ] || {{ printf 'releases/%s is not on the node; run a follow pass on it first\\n' {qb}; exit 4; }}; \
         [ ! -e releases/{qn} ] || {{ printf 'releases/%s already exists\\n' {qn}; exit 4; }}; \
         trap 'chmod -R u+w {qi} 2>/dev/null; rm -rf {qi}' EXIT; \
         cp -a releases/{qb} {qi}; chmod -R u+w {qi}; \
         (cd {qi} && unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES && GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CEILING_DIRECTORIES=\"$(dirname \"$(pwd)\")\" git apply -p1 --whitespace=nowarn -); \
         printf '%s' {qm} > {qi}/{qf}; mv -T {qi} releases/{qn}; trap - EXIT; chmod -R a-w releases/{qn}; echo placed"
    );
    let (rc, said) = remote(&conf, &script, Some(&diff), REMOTE_TIMEOUT_S);
    if rc != 0 || !said.ends_with("placed") { return Err(format!("fabd-node: hotfix: making releases/{name} on {where_s} failed (rc {rc}), the tree is as it was: {}", tail_chars(&said, 400))); }
    say(&format!("fabd-node: hotfix: made {where_s}/releases/{name}: {} plus {s12}'s diff, marked source={source}", head_chars(&base, 12)));
    let budget = stop_budget_s(&release);
    let (action, why, warn) = unit_plan(unit_state(&conf).as_ref(), budget, &conf, python.as_deref());
    if action == UnitAction::Refuse { return Err(format!("fabd-node: hotfix: releases/{name} is made, and {unit} on {host} is left as it is, on its release: {why}")); }
    if warn { say(&format!("fabd-node: WARNING: {unit} on {host}: {why}")); }
    switch_and_report(&conf, (&name, &name, "fabd-node: hotfix"), action, budget, python.as_deref(), say)?;
    say(&format!("fabd-node: hotfix: rollback: ln -sfn releases/{base}"));
    Ok(0)
}

// ---------------------------------------------------------------------------
// CLI entry point (`fleetd tick fabd_node ...`)
// ---------------------------------------------------------------------------

fn usage_err(msg: impl std::fmt::Display) -> (i32, String) { (2, format!("{USAGE}\nfabd_node: error: {msg}")) }
fn first_flag<'a>(v: &'a FlagMap, k: &str) -> Option<&'a str> { v.get(k).and_then(|x| x.first()).map(String::as_str) }
fn say_changed(changed: bool, say: &mut dyn FnMut(&str)) -> i32 { say(if changed { "changed" } else { "same" }); 0 }
fn req_pos<'a>(rest: &'a [String], n: usize, msg: &str) -> Result<&'a [String], (i32, String)> {
    if rest.len() == n { Ok(rest) } else { Err(usage_err(msg)) }
}

fn parse_flags(rest: &[String], valued: &[&str], repeatable: &[&str], switches: &[&str]) -> Result<ParsedFlags, String> {
    let (mut vals, mut sw, mut pos): ParsedFlags = (BTreeMap::new(), BTreeSet::new(), Vec::new());
    let mut i = 0;
    while i < rest.len() {
        let cur = rest[i].as_str();
        if switches.contains(&cur) { sw.insert(cur.to_string()); i += 1; continue; }
        let (k, inline) = cur.split_once('=').map_or((cur, None), |(a, b)| (a, Some(b)));
        if valued.contains(&k) || repeatable.contains(&k) {
            let v = match inline {
                Some(v) => { i += 1; v.to_string() }
                None => { let Some(v) = rest.get(i + 1) else { return Err(usage_err(format!("argument {k}: expected one argument")).1); }; i += 2; v.clone() }
            };
            let entry = vals.entry(k.to_string()).or_default();
            if repeatable.contains(&k) { entry.push(v); } else { *entry = vec![v]; }
        } else if cur.starts_with('-') { return Err(usage_err(format!("unrecognized arguments: {cur}")).1); }
        else { pos.push(cur.to_string()); i += 1; }
    }
    Ok((vals, sw, pos))
}

fn parse_no_pos(rest: &[String], valued: &[&str], repeatable: &[&str], switches: &[&str]) -> Result<(FlagMap, BTreeSet<String>), (i32, String)> {
    let (v, sw, pos) = parse_flags(rest, valued, repeatable, switches).map_err(|e| (2, e))?;
    if !pos.is_empty() { return Err(usage_err(format!("unrecognized arguments: {}", pos[0]))); }
    Ok((v, sw))
}

pub fn tick_main(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    tick_main_with_env(args, &TickEnv::default(), out, err)
}

/// Like [`tick_main`], with explicit per-call environment overrides (`PATH`, `FLEET_USER_UNIT_DIR`, extra vars)
/// scoped to this thread so concurrent callers never touch process-wide environment variables.
pub fn tick_main_with_env(args: &[String], env: &TickEnv, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let prev = TICK_ENV.with(|cell| cell.borrow_mut().replace(env.clone()));
    let _guard = TickEnvGuard(prev);
    let Some((verb, rest)) = args.split_first() else {
        let _ = writeln!(err, "{}", usage_err("the following arguments are required: verb").1);
        return 2;
    };
    let mut say = |line: &str| { let _ = writeln!(out, "{line}"); };
    let res: Result<i32, (i32, String)> = match verb.as_str() {
        // Follower checks this on the exact fleetd before a route timer may follow its live link.
        "schema-guard-version" => req_pos(rest, 0, "schema-guard-version takes no arguments")
            .map(|_| { say("fabd-node-schema-guard/1"); 0 }),
        "follow" => parse_no_pos(rest, &["--release", "--fleet-home"], &[], &["--plan", "--require-schema-check"]).and_then(|(v, sw)| {
            let Some(home) = first_flag(&v, "--fleet-home") else { return Err(usage_err("--fleet-home is required")); };
            let rel = first_flag(&v, "--release").map(Path::new);
            if sw.contains("--plan") { plan(rel, Path::new(home), &mut say) } else { follow(rel, Path::new(home), sw.contains("--require-schema-check"), &mut say) }.map_err(|e| (1, e))
        }),
        "hotfix" => parse_no_pos(rest, &["--release", "--fleet-home", "--commit", "--reason", "--repo", "--label"], &["--path"], &["--plan"]).and_then(|(v, sw)| {
            let (Some(rel), Some(home), Some(sha), Some(why)) = (first_flag(&v, "--release"), first_flag(&v, "--fleet-home"), first_flag(&v, "--commit"), first_flag(&v, "--reason")) else {
                return Err(usage_err("--release, --fleet-home, --commit, --reason are required"));
            };
            hotfix(Path::new(rel), Path::new(home), sha, why, first_flag(&v, "--repo"), first_flag(&v, "--label"), v.get("--path").map_or(&[], Vec::as_slice), sw.contains("--plan"), &mut say).map_err(|e| (1, e))
        }),
        "state" => match rest.split_first() {
            Some((v, words)) => parse_no_pos(words, &["--fleet-home", "--to", "--from"], &[], &["--apply", "--restart", "--start"])
                .and_then(|(vals, sw)| crate::fabd_state::tick(v, &vals, &sw, &mut say).map_err(|e| (1, e))),
            None => Err(usage_err(crate::fabd_state::USAGE)),
        },
        "digest" => req_pos(rest, 1, "digest takes DIR").and_then(|p| tree_digest(Path::new(&p[0])).map(|d| { say(&d); 0 }).map_err(|e| (1, format!("fabd-node: digest {}: {e}", p[0])))),
        "rows" => req_pos(rest, 1, "rows takes DIR").and_then(|p| {
            tree_rows(Path::new(&p[0]))
                .and_then(|m| serde_json::to_string(&Value::Object(m.into_iter().map(|(k, v)| (k, Value::String(String::from_utf8_lossy(&v).into_owned()))).collect())).map_err(io::Error::other))
                .map(|s| { say(&s); 0 }).map_err(|e| (1, format!("fabd-node: rows {}: {e}", p[0])))
        }),
        "policy" => req_pos(rest, 2, "policy takes FILE DOC").and_then(|p| {
            serde_json::from_str::<Value>(&p[1]).map_err(|e| (1, format!("fabd-node: invalid policy doc JSON: {e}"))).and_then(|v| {
                let doc = DoorPolicyDoc {
                    set: v.get("set").and_then(Value::as_object).cloned().unwrap_or_default(),
                    drop: json_words(v.get("drop")),
                    logins: v.get("logins").and_then(|l| l.get("includes")).filter(|x| x.is_array()).map(|x| json_words(Some(x))),
                    float_keys: default_float_policy_keys(),
                };
                write_policy_local(Path::new(&p[0]), &doc, &mut say).map(|c| say_changed(c, &mut say)).map_err(|e| (1, e))
            })
        }),
        "disk" => req_pos(rest, 2, "disk takes FILE DOC").and_then(|p| {
            serde_json::from_str::<Value>(&p[1]).map_err(|e| (1, format!("fabd-node: invalid disk doc JSON: {e}")))
                .and_then(|doc| write_disk_local(Path::new(&p[0]), &doc).map(|c| say_changed(c, &mut say)).map_err(|e| (1, e)))
        }),
        "prune" => parse_flags(rest, &[], &[], &["--apply"]).map_err(|e| (2, e)).and_then(|(_, sw, pos)| {
            if pos.len() != 2 { return Err(usage_err("prune takes ROOT KEEP [--apply]")); }
            let keep = pos[1].parse::<i64>().map_err(|_| usage_err(format!("invalid keep int: {}", pos[1])))?;
            prune_with_holders(Path::new(&pos[0]), keep, sw.contains("--apply"), proc_holders, &mut say).map_err(|e| (1, e))
        }),
        "probe-sock" => req_pos(rest, 1, "probe-sock takes SOCK").map(|p| i32::from(fleetd_infra::accept::connect(Path::new(&p[0])).is_err())),
        other => Err(usage_err(format!("invalid choice: {other:?}"))),
    };
    match res { Ok(rc) => rc, Err((rc, msg)) => { let _ = writeln!(err, "{msg}"); rc } }
}

pub fn node_scope_check(params: &Value) -> Value {
    const NODE_RUNS: &[(&str, &str)] = &[
        ("console.port", "console off on node"), ("web.bind", "console off on node"),
        ("owner_web.port", "kernel-chosen loopback port"), ("tuning.enabled", "no door timer on node"),
        ("saiddone.enabled", "hook rung on a seat's own turn"), ("quote_check.enabled", "hook rung on a seat's own turn"),
        ("bones.snapshot_publish.enabled", "node resident publishes rulehost snapshots for its own seats"),
        ("lead.hand_steer_enabled", "hook rung on a seat's own turn"), ("unsourced.enabled", "hook rung on a seat's own turn"),
        ("spawn_door.lastgood.enabled", "a spawn-door hook rung on a seat's own Agent or Task call (spawn_lastgood), a note only that reads git in the caller's own worktree: a node's resident answers its seats' hooks"),
        ("refocus.enabled", "hook rung on a seat's own turn"), ("owner_directives.enabled", "hook rung on a seat's own turn"),
        ("owner_asks.enabled", "hook rung on a seat's own turn"), ("inject.enabled", "hook rung on a seat's own turn"),
        ("map.inject.enabled", "hook rung on a seat's own turn"), ("repeat.enabled", "hook rung on a seat's own turn"),
        ("launch.workspace_enabled", "seat launch cache placement"), ("bones.idleseat.enabled", "in-memory read per seat on box"),
        ("bones.enabled", "kernel answers fleet q on a node; hub acts carry node=false"),
    ];
    let hub = |k: &str| k == "enabled" || k.ends_with(".enabled") || k.ends_with("_enabled") || k.ends_with(".collect") || k.ends_with(".port") || k.ends_with(".bind") || k.ends_with("seat_wake") || k.ends_with("force_all_homes");
    let (runs, ovr) = (NODE_RUNS.iter().copied().collect::<BTreeMap<_, _>>(), params.get("overrides").and_then(Value::as_object));
    let (mut undisposed, mut effective) = (Vec::<String>::new(), Map::new());
    if let Some(keys) = params.get("keys").and_then(Value::as_object) {
        for (k, e) in keys {
            if hub(k) && e.get("node").is_none() && !runs.contains_key(k.as_str()) { undisposed.push(k.clone()); }
            effective.insert(k.clone(), ovr.and_then(|o| o.get(k)).or_else(|| e.get("node")).or_else(|| e.get("default")).cloned().unwrap_or(Value::Null));
        }
    }
    undisposed.sort();
    let nr: Map<String, Value> = runs.into_iter().map(|(k, v)| (k.into(), json!(v))).collect();
    json!({"ok": undisposed.is_empty(), "undisposed": undisposed, "effective": effective, "node_runs": nr})
}

#[cfg(test)]
mod fence_tests {
    use super::*;

    const ID: &str = "fabd-node-fence-x";

    struct Run { out: Result<String, String>, resumed: bool, paused: bool, marked: bool, pages: Vec<String> }

    fn run_held(fabd_json: Option<&str>, required: bool, effective: Option<Value>, lease: (bool, Option<&str>), lifting: bool) -> Run {
        let (mut resumed, mut paused, mut marked, mut pages) = (false, false, false, Vec::new());
        let status = || effective.map(|e| json!({ "dispatch_paused": lease.0, "pause_id": lease.1, "disk_policy": e })).ok_or_else(|| "no answer".to_owned());
        let steps = FenceSteps { mark: || { marked = true; Ok(()) }, pause: || { paused = true; Ok(()) }, resume: || { resumed = true; Ok(()) } };
        let out = lift_dispatch_fence(Ok(fabd_json.map(str::to_owned)), ID, required, lifting, status, steps, |t| pages.push(t.to_owned()));
        Run { out, resumed, paused, marked, pages }
    }

    fn run(fabd_json: Option<&str>, required: bool, effective: Option<Value>) -> Run { run_held(fabd_json, required, effective, (true, Some(ID)), false) }

    fn eff(b: bool) -> Option<Value> { Some(json!({ "placement.disk_claims": true, "placement.disk_claims_written": b, "placement.learned_scratch": true })) }

    const FALSE: &str = r#"{"policy":{"placement.disk_claims_written":false}}"#;

    #[test]
    fn the_fence_lifts_only_on_an_explicit_false_the_restarted_fabd_runs() {
        let r = run(Some(FALSE), false, eff(false));
        assert!(r.out.is_ok() && r.marked && r.resumed && r.pages.is_empty(), "{:?}", r.out);
        for (doc, effective, why) in [
            (Some(r#"{"policy":{}}"#), eff(true), "missing key"),
            (Some(r#"{"policy":{}}"#), eff(false), "missing key, even with the fabd at false"),
            (Some(r#"{"policy":{"placement.disk_claims_written":true}}"#), eff(true), "true stated"),
            (Some(FALSE), eff(true), "fabd runs true"),
            (Some(FALSE), Some(json!({})), "fabd reports no policy"),
            (Some(FALSE), None, "status unread"),
            (None, eff(false), "fabd.json missing"),
        ] {
            let r = run(doc, false, effective);
            assert!(r.out.is_err() && !r.resumed && !r.marked && r.pages.len() == 1, "{why}: {:?}", r.out);
            let said = if why == "status unread" { "dispatch state UNKNOWN" } else { "dispatch STAYS PAUSED under fabd-node-fence-x" };
            assert!(r.pages[0].contains(said), "{why}: {:?}", r.pages);
        }
        // The credit turned on by hand: fabd.json and the setting both say true.
        let r = run(Some(r#"{"policy":{"placement.disk_claims_written":true}}"#), true, eff(true));
        assert!(r.out.is_ok() && r.resumed);
    }

    #[test]
    fn the_fence_lifts_only_the_lease_the_fabd_booted_under() {
        let r = run_held(Some(FALSE), false, eff(false), (false, None), false);
        assert!(r.out.is_err() && r.paused && !r.resumed && r.pages.len() == 1, "{:?}", r.out);
        assert!(r.pages[0].contains("did not boot fenced") && r.pages[0].contains("is PAUSED under"), "{:?}", r.pages);
        let r = run_held(Some(FALSE), false, eff(false), (true, Some("rollback-7")), false);
        assert!(r.out.is_err() && !r.paused && !r.resumed && r.pages[0].contains("paused under rollback-7"), "{:?}", r.out);
        // The recovery case: marked, resumed, marker left; the retry clears it without a page.
        let r = run_held(Some(FALSE), false, eff(false), (false, None), true);
        assert!(r.out.as_ref().is_ok_and(|l| l.contains("lifted by an earlier pass")) && !r.paused && !r.resumed && r.pages.is_empty(), "{:?}", r.out);
        for (doc, effective) in [(Some(FALSE), eff(true)), (Some(r#"{"policy":{}}"#), eff(false)), (None, eff(false))] {
            let r = run_held(doc, false, effective, (false, None), true);
            assert!(r.out.is_err() && r.paused && !r.resumed && r.pages.len() == 1, "{:?}", r.out);
            assert!(r.pages[0].contains("was OPEN and is PAUSED under fabd-node-fence-x"), "{:?}", r.pages);
        }
        // A marked fence whose restart booted fenced again lifts as usual.
        let r = run_held(Some(FALSE), false, eff(false), (true, Some(ID)), true);
        assert!(r.out.is_ok() && r.resumed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_s_matches_prior_units() {
        assert_eq!(span_s("45s"), Some(45.0));
        assert_eq!(span_s("1min 2s"), Some(62.0));
        assert_eq!(span_s("500ms"), Some(0.5));
        assert_eq!(span_s("infinity"), Some(f64::INFINITY));
        assert_eq!(span_s(""), None);
        assert_eq!(span_s("soon"), None);
    }

    #[test]
    fn render_logins_puts_host_star_before_includes_and_refuses_bad_text() {
        let logins = vec![("node-one".into(), LoginSpec { user: Some("fabuser".into()), identity: Some("~/.ssh/fab_key".into()) })];
        let text = render_logins(&logins, &["~/.ssh/config".into(), "/etc/ssh/ssh_config".into()]).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(&lines[lines.len() - 3..], &["Host *", "Include ~/.ssh/config", "Include /etc/ssh/ssh_config"]);
        assert!(render_logins(&logins, &["~/.ssh/config\nHost node-one".into()]).is_err());
    }

    #[test]
    fn unit_plan_handles_refuse_recreate_and_warn_cases() {
        let mut conf = Conf::new();
        conf.insert("fabd_node.root".into(), json!("/node"));
        conf.insert("fabd_node.unit".into(), json!("fabd-fabd-rb"));
        assert_eq!(unit_plan(None, 47, &conf, None).0, UnitAction::Refuse);
        let mut st = BTreeMap::from([("LoadState".into(), "not-found".into())]);
        assert_eq!(unit_plan(Some(&st), 47, &conf, None).0, UnitAction::Recreate);
        st.insert("LoadState".into(), "masked".into());
        assert_eq!(unit_plan(Some(&st), 47, &conf, None).0, UnitAction::Refuse);
        st.extend([("LoadState".into(), "loaded".into()), ("Transient".into(), "no".into()), ("KillMode".into(), "control-group".into()), ("TimeoutStopUSec".into(), "45s".into())]);
        assert_eq!((unit_plan(Some(&st), 47, &conf, None).0, unit_plan(Some(&st), 47, &conf, None).2), (UnitAction::Restart, true));
        st.extend([
            ("Transient".into(), "yes".into()), ("WorkingDirectory".into(), "/node".into()),
            ("Environment".into(), String::new()), ("Slice".into(), UNIT_SLICE.into()),
            ("ExecStart".into(), "{ path=/node/tree/bin/fabd ; argv[]=/node/tree/bin/fabd --state-root /node/state serve ; }".into()),
        ]);
        assert_eq!(unit_plan(Some(&st), 47, &conf, None).0, UnitAction::Recreate);
        st.extend([("KillMode".into(), "mixed".into()), ("TimeoutStopUSec".into(), "1min 2s".into())]);
        assert_eq!(unit_plan(Some(&st), 47, &conf, None).0, UnitAction::Restart);
    }

    #[test]
    fn door_policy_reserves_survive_reload_and_reject_bad_tables_before_write() {
        let ts = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir().join(format!("reserves-{}-{ts}", std::process::id()));
        let state = home.join("state");
        let release = home.join("release");
        let global = home.join("_global");
        for dir in [&state, &release, &global] { fs::create_dir_all(dir).unwrap(); }
        let path = state.join("fabd.json");
        fs::write(&path, json!({"policy":{"placement.reserves":[{"owner":"game"}]},"other":42}).to_string()).unwrap();
        let pass = |raw: &str| {
            fs::write(global.join("settings.json"), json!({
                "fabd_node.root": home, "fabd_node.front_host":"fixture", "fabd_node.node_logins":false,
                "fabd_node.reserves":raw
            }).to_string()).unwrap();
            apply_policy(&load_settings(&home)?, &release, &mut |s| assert!(!s.contains("outside door ownership"), "{s}"))
        };
        let table = json!([{"owner":"project","project":"p","host":"node-a","cores":4},{"owner":"land","lend_share":0.25}]);
        let boot = || crate::daemon::load_fab_config(&state, Some(Path::new("fixture.sock")), None).unwrap();
        assert!(pass(&table.to_string()).unwrap());
        assert_eq!(boot().extra[crate::reserves::TABLE_KEY], table);
        assert!(!pass(&table.to_string()).unwrap());
        let stable = fs::read(&path).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&stable).unwrap()["other"], 42);
        for invalid in ["[", r#"[{"owner":"game","lend_share":2}]"#] {
            assert!(pass(invalid).unwrap_err().contains("fabd_node.reserves"));
            assert_eq!(fs::read(&path).unwrap(), stable);
        }
        assert!(pass("[]").unwrap());
        assert_eq!(boot().extra[crate::reserves::TABLE_KEY], json!([]));
        fs::create_dir_all(release.join("fabd")).unwrap();
        fs::write(release.join("fabd/defaults.json"), r#"{"service":{"job.busy_window_s":300}}"#).unwrap();
        assert!(pass(&table.to_string()).unwrap());
        assert!(!boot().extra.contains_key(crate::reserves::TABLE_KEY));
        fs::remove_dir_all(home).unwrap();
    }

    /// fabd.json's door-owned keys follow the fleet settings on a release that ships no fabd/defaults.json, as every
    /// native one does. A set key stays, and one reverted, set to null, set back to its default or past its --until
    /// leaves the file, so the fabd the pass restarts runs its own default. danger: revert: a fab setting is rolled
    /// back, said to be at its default, and fabd goes on with the old value.
    #[test]
    fn a_door_setting_put_back_to_its_default_is_the_default_in_fabd() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
        let ts = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fabd-node-back-{}-{ts}", std::process::id()));
        let _cleanup = Cleanup(dir.clone());
        let (release, state, home) = (dir.join("release"), dir.join("node/state"), dir.join("fleet"));
        for d in [&release, &state, &home.join("_global")] { fs::create_dir_all(d).unwrap(); }
        let fabd_json = state.join("fabd.json");
        fs::write(&fabd_json, r#"{"policy":{"custom.by_hand":7,"node.scheduler_host":"old-hub"}}"#).unwrap();
        // One pass of the door over these settings, then what the fabd it restarts starts with.
        let pass = |over: Value| {
            let mut doc = json!({ "fabd_node.front_host": "hubbox", "fabd_node.node_logins": false, "fabd_node.root": dir.join("node") });
            doc.as_object_mut().unwrap().extend(over.as_object().unwrap().clone());
            fs::write(home.join("_global/settings.json"), doc.to_string()).unwrap();
            let changed = apply_policy(&load_settings(&home).unwrap(), &release, &mut |_| {}).unwrap();
            let policy = serde_json::from_str::<Value>(&read_text(&fabd_json).unwrap()).unwrap()["policy"].clone();
            (changed, policy, crate::daemon::load_fab_config(&state, Some(Path::new("fixture.sock")), None).unwrap())
        };
        let bare = json!({ "custom.by_hand": 7, "node.scheduler_host": "hubbox" });
        let set = json!({ "fabd_node.busy_window_s": 60, "fabd_node.reboot_auto": ["node-a"], "fabd_node.grant_within_load": false });
        let dosed = |until: u64| {
            let mut doc = set.clone();
            doc["_settings_until"] = json!({ "fabd_node.busy_window_s": { "value": 60, "until": until, "prior": null, "prior_present": false },
                "fabd_node.reboot_auto": { "value": ["node-a"], "until": until, "prior": null, "prior_present": false },
                "fabd_node.grant_within_load": { "value": false, "until": until, "prior": null, "prior_present": false } });
            doc
        };
        for (how, back) in [("reverted", json!({})), ("its end passed", dosed(1)),
            ("null", json!({ "fabd_node.busy_window_s": null, "fabd_node.reboot_auto": null, "fabd_node.grant_within_load": null }))] {
            let (changed, policy, cfg) = pass(dosed(32_503_680_000));
            assert!(changed && cfg.grant_policy.busy_window_s == 60, "{how}: {policy}");
            assert_eq!(policy, json!({ "custom.by_hand": 7, "job.busy_window_s": 60, "node.reboot_auto": ["node-a"],
                "node.scheduler_host": "hubbox", "placement.grant_within_load": false }));
            let (changed, policy, cfg) = pass(back.clone());
            assert!(changed, "{how}: the pass owes fabd a restart");
            assert_eq!(policy, bare, "{how}");
            assert_eq!(cfg.grant_policy.busy_window_s, crate::grant_release::DEFAULT_BUSY_WINDOW_S, "{how}");
            assert!(!pass(back).0, "{how}: the next pass finds nothing to do");
        }
        // A release that ships its defaults decides as it did.
        fs::create_dir_all(release.join("fabd")).unwrap();
        fs::write(release.join("fabd/defaults.json"), json!({ "service": { "job.busy_window_s": 60, "placement.grant_within_load": true, "node.scheduler_host": "" } }).to_string()).unwrap();
        assert_eq!(pass(set.clone()).1, json!({ "custom.by_hand": 7, "node.scheduler_host": "hubbox", "placement.grant_within_load": false }));
    }

    #[test]
    fn door_policy_and_inherit_cover_every_reboot_key() {
        let reboot: Vec<&(&str, &str)> = DOOR_POLICY.iter().filter(|(k, _)| k.starts_with("node.reboot_")).collect();
        assert_eq!(reboot.len(), 14);
        for &&(k, s) in &reboot {
            assert_eq!(s, format!("fabd_{k}"));
            assert!(INHERIT.contains(&s));
        }
    }

    #[test]
    fn coerce_json_float_only_promotes_exact_integers() {
        for (raw, want) in [(json!(0), "0.0"), (json!(4), "4.0"), (json!(-3), "-3.0"), (json!(0.0), "0.0"), (json!(0.5), "0.5")] {
            let out = coerce_json_float(&raw);
            assert!(out.is_f64(), "expected float token for {raw}, got {out}");
            assert_eq!(out.to_string(), want);
        }
        assert_eq!(coerce_json_float(&json!(true)), json!(true));
        assert_eq!(coerce_json_float(&json!("4")), json!("4"));
        assert_eq!(coerce_json_float(&json!(null)), json!(null));
        let huge = coerce_json_float(&json!(u64::MAX));
        assert!(huge.is_u64(), "u64::MAX must not round lossily into f64: {huge}");
    }

    #[test]
    fn fabd_json_roundtrip_preserves_and_repairs_prior_float_policy_keys() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }

        let ts = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fabd-flt-{}-{ts}", std::process::id()));
        let _cleanup = Cleanup(dir.clone());
        let current_rel = dir.join("current-rel");
        let prior_rel = dir.join("prior-rel");
        let state = dir.join("node").join("state");
        let home = dir.join("fleet");
        fs::create_dir_all(current_rel.join("bin")).unwrap();
        fs::create_dir_all(prior_rel.join("fabd")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(home.join("_global")).unwrap();
        fs::write(
            home.join("_global").join("settings.json"),
            json!({
                "fabd_node.front_host": "hubbox",
                "fabd_node.root": dir.join("node").to_string_lossy()
            }).to_string(),
        ).unwrap();
        fs::write(
            prior_rel.join("fabd").join("defaults.json"),
            json!({
                "service": {
                    "fab.learn_family_trial_share": 0.5,
                    "job.memory_high_ask_factor": 4.0,
                    "job.memory_max_ask_factor": 0.0,
                    "node.compute_memory_percent": 90.0,
                    "placement.meter_factor": 2.0,
                    "custom.float_knob": 3.0,
                    "job.cpu_quota_percent_per_core": 125,
                    "node.scheduler_host": ""
                }
            }).to_string(),
        ).unwrap();

        let conf = load_settings(&home).unwrap();
        let fabd_json = state.join("fabd.json");

        fs::write(
            &fabd_json,
            r#"{"policy":{"fab.learn_family_trial_share":0.0,"job.cpu_quota_percent_per_core":125,"job.memory_high_ask_factor":4.0,"job.memory_max_ask_factor":0.0,"node.scheduler_host":"hubbox","placement.meter_factor":2.0}}"#,
        ).unwrap();
        let mut override_conf = conf.clone();
        override_conf.insert("fabd_node.busy_window_s".into(), json!(180));
        assert!(apply_policy(&override_conf, &current_rel, &mut |_| {}).unwrap());
        let raw_preserved = read_text(&fabd_json).unwrap();
        for needle in [
            "\"fab.learn_family_trial_share\": 0.0",
            "\"job.memory_high_ask_factor\": 4.0",
            "\"job.memory_max_ask_factor\": 0.0",
            "\"placement.meter_factor\": 2.0",
            "\"job.cpu_quota_percent_per_core\": 125",
        ] {
            assert!(raw_preserved.contains(needle), "expected {needle} in:\n{raw_preserved}");
        }
        assert!(!raw_preserved.contains("\"job.cpu_quota_percent_per_core\": 125.0"));
        let parsed: Value = serde_json::from_str(&raw_preserved).unwrap();
        for k in ["fab.learn_family_trial_share", "job.memory_high_ask_factor", "job.memory_max_ask_factor", "placement.meter_factor"] {
            assert!(parsed["policy"][k].is_f64(), "{k} must stay JSON float: {parsed}");
        }
        assert!(parsed["policy"]["job.cpu_quota_percent_per_core"].is_u64());

        fs::write(
            &fabd_json,
            r#"{"policy":{"custom.float_knob":3,"fab.learn_family_trial_share":0,"job.cpu_quota_percent_per_core":125,"job.grant_release_grow_share":1,"job.grant_release_margin":2,"job.memory_high_ask_factor":4,"node.compute_memory_percent":90,"node.scheduler_host":"hubbox","placement.admit_overcommit_max":2,"placement.mem_floor_gb":4,"placement.memory_claims":true,"placement.meter_factor":2,"placement.rank_tie_margin":0}}"#,
        ).unwrap();
        let cfg_int = crate::daemon::load_fab_config(&state, None, None).unwrap();
        assert!((cfg_int.compute_memory_percent - 90.0).abs() < 1e-9);
        assert!((cfg_int.admit_overcommit_max - 2.0).abs() < 1e-9);
        assert!((cfg_int.memory_policy.mem_floor_gb - 4.0).abs() < 1e-9);
        assert!((cfg_int.grant_policy.grant_release_margin - 2.0).abs() < 1e-9);
        assert!((cfg_int.grant_policy.grant_release_grow_share - 1.0).abs() < 1e-9);
        assert!(cfg_int.rank_tie_margin.abs() < 1e-9);
        assert!(cfg_int.extra.get("fab.learn_family_trial_share").and_then(Value::as_f64).is_some_and(|v| v.abs() < 1e-9));
        assert!(cfg_int.extra.get("job.memory_high_ask_factor").and_then(Value::as_f64).is_some_and(|v| (v - 4.0).abs() < 1e-9));

        assert!(apply_policy(&conf, &prior_rel, &mut |_| {}).unwrap(), "rollback pass must repair int-typed float keys");
        let raw_repaired = read_text(&fabd_json).unwrap();
        for needle in [
            "\"custom.float_knob\": 3.0",
            "\"fab.learn_family_trial_share\": 0.0",
            "\"job.grant_release_grow_share\": 1.0",
            "\"job.grant_release_margin\": 2.0",
            "\"job.memory_high_ask_factor\": 4.0",
            "\"node.compute_memory_percent\": 90.0",
            "\"placement.admit_overcommit_max\": 2.0",
            "\"placement.meter_factor\": 2.0",
            "\"placement.rank_tie_margin\": 0.0",
            "\"job.cpu_quota_percent_per_core\": 125",
            "\"placement.mem_floor_gb\": 4",
            "\"placement.memory_claims\": true",
        ] {
            assert!(raw_repaired.contains(needle), "expected {needle} in:\n{raw_repaired}");
        }
        assert!(!raw_repaired.contains("\"placement.mem_floor_gb\": 4.0"));
        assert!(!apply_policy(&conf, &prior_rel, &mut |_| {}).unwrap(), "second rollback pass must be idempotent");

        let cfg_float = crate::daemon::load_fab_config(&state, None, None).unwrap();
        assert!((cfg_float.compute_memory_percent - 90.0).abs() < 1e-9);
        assert!((cfg_float.admit_overcommit_max - 2.0).abs() < 1e-9);
        assert!((cfg_float.memory_policy.mem_floor_gb - 4.0).abs() < 1e-9);
        assert!((cfg_float.grant_policy.grant_release_margin - 2.0).abs() < 1e-9);
        assert!((cfg_float.grant_policy.grant_release_grow_share - 1.0).abs() < 1e-9);
        assert!(cfg_float.rank_tie_margin.abs() < 1e-9);
        assert!(cfg_float.extra.get("fab.learn_family_trial_share").and_then(Value::as_f64).is_some_and(|v| v.abs() < 1e-9));
        assert!(cfg_float.extra.get("job.memory_high_ask_factor").and_then(Value::as_f64).is_some_and(|v| (v - 4.0).abs() < 1e-9));

        fs::write(&fabd_json, r#"{"policy":{"fab.learn_family_trial_share":0,"job.memory_high_ask_factor":4}}"#).unwrap();
        assert!(apply_policy(&conf, &current_rel, &mut |_| {}).unwrap());
        let raw_current = read_text(&fabd_json).unwrap();
        assert!(raw_current.contains("\"fab.learn_family_trial_share\": 0.0"), "{raw_current}");
        assert!(raw_current.contains("\"job.memory_high_ask_factor\": 4.0"), "{raw_current}");
        assert!(!apply_policy(&conf, &current_rel, &mut |_| {}).unwrap());

        fs::write(&fabd_json, r#"{"policy":{"fab.learn_family_trial_share":0,"job.memory_high_ask_factor":4}}"#).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = tick_main(&["policy".into(), fabd_json.to_string_lossy().into_owned(), "{}".into()], &mut out, &mut err);
        assert_eq!(rc, 0, "stderr={}", String::from_utf8_lossy(&err));
        let raw_cli = read_text(&fabd_json).unwrap();
        assert!(raw_cli.contains("\"fab.learn_family_trial_share\": 0.0"), "{raw_cli}");
        assert!(raw_cli.contains("\"job.memory_high_ask_factor\": 4.0"), "{raw_cli}");
    }
}

#[cfg(test)]
mod fabd_node_hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let ts = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "fabd-node-harden-{tag}-{}-{n}-{ts}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_seed(repo: &Path) -> String {
        fs::create_dir_all(repo.join("fabd")).unwrap();
        let run = |args: &[&str]| -> String {
            let mut cmd = Command::new("git");
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(QUIET_GIT)
                .arg("-C")
                .arg(repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@e",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args);
            let done = capped(&mut cmd, None, Duration::from_secs(30), 1024 * 1024).unwrap();
            assert!(done.ok(), "git {:?} failed: {}", args, done.err_text());
            done.out_text().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(repo.join("fabd/a.txt"), "v1\n").unwrap();
        fs::write(repo.join("fabd/b.txt"), "v1\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "c1"]);
        fs::write(repo.join("fabd/a.txt"), "v2\n").unwrap();
        fs::write(repo.join("fabd/b.txt"), "v2\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "c2"]);
        run(&["rev-parse", "HEAD"])
    }

    #[test]
    fn head_chars_handles_multibyte_utf8_without_panic() {
        assert_eq!(head_chars("abcdef", 4), "abcd");
        let s = "aééééééé";
        let cut = head_chars(s, 12);
        assert!(cut.len() <= 12);
        assert_eq!(cut, "aééééé");
        assert_eq!(head_chars("🔥🔥🔥", 10), "🔥🔥");
    }

    #[test]
    fn git_run_refuses_upward_repo_escape_and_symlink_git_dir() {
        let s = Scratch::new("git-escape");
        let repo = s.path().join("repo");
        let head = git_seed(&repo);

        // 1) A non-git subdirectory inside a parent git repo must not walk upward via `git -C`.
        let nested = repo.join("nested-non-repo");
        fs::create_dir_all(&nested).unwrap();
        let up = git_run(
            nested.to_str().unwrap(),
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{head}^{{commit}}"),
            ],
        );
        assert!(
            !matches!(&up, Ok((0, _))),
            "git_run escaped upward from nested non-repo into parent repo: {up:?}"
        );

        // 2) An empty repo path must never fall back to the caller's working directory.
        let empty = git_run("", &["rev-parse", "--git-dir"]);
        assert!(
            !matches!(&empty, Ok((0, _))),
            "git_run accepted empty repo path: {empty:?}"
        );

        // 3) A symlinked `.git` entry must be refused rather than followed.
        let fake = s.path().join("fake-symlink-repo");
        fs::create_dir_all(&fake).unwrap();
        symlink(repo.join(".git"), fake.join(".git")).unwrap();
        let sym = git_run(
            fake.to_str().unwrap(),
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{head}^{{commit}}"),
            ],
        );
        assert!(
            !matches!(&sym, Ok((0, _))),
            "git_run followed symlinked .git: {sym:?}"
        );

        // 4) Real repo still works cleanly via --git-dir.
        let (rc, out) = git_run(
            repo.to_str().unwrap(),
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{head}^{{commit}}"),
            ],
        )
        .unwrap();
        assert_eq!(rc, 0);
        assert_eq!(String::from_utf8_lossy(&out).trim(), head);
    }

    #[test]
    fn hotfix_refuses_ext_diff_rce_pathspec_magic_and_marker_injection() {
        let s = Scratch::new("hotfix-sec");
        let repo = s.path().join("repo");
        let head = git_seed(&repo);

        let pwn = s.path().join("extdiff-pwned");
        let mut cfg = Command::new("git");
        cfg.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("-C")
            .arg(&repo)
            .args([
                "config",
                "diff.external",
                &format!("sh -c 'touch {}'", pwn.display()),
            ]);
        assert!(capped(&mut cfg, None, Duration::from_secs(10), 65536).unwrap().ok());

        let home = s.path().join("fleet");
        fs::create_dir_all(home.join("_global")).unwrap();
        fs::write(
            home.join("_global/settings.json"),
            json!({
                "fabd_node.host": "a-node",
                "fabd_node.root": s.path().join("node").to_string_lossy(),
                "fabd_node.ready_s": 1
            })
            .to_string(),
        )
        .unwrap();
        let rel = s.path().join("releases").join("1".repeat(40));
        fs::create_dir_all(&rel).unwrap();
        fs::write(
            rel.join("artifact-manifest.json"),
            json!({ "home_repo": repo.to_string_lossy() }).to_string(),
        )
        .unwrap();

        let res = hotfix(&rel, &home, &head, "audit", None, None, &[], true, &mut |_| {});
        assert!(!pwn.exists(), "hotfix executed diff.external from repo config!");
        assert!(res.is_ok(), "hotfix plan should succeed safely with --no-ext-diff: {res:?}");

        let magic = hotfix(
            &rel,
            &home,
            &head,
            "audit",
            None,
            None,
            &[":(exclude)fabd/a.txt".to_string()],
            true,
            &mut |_| {},
        );
        assert!(magic.is_err(), "hotfix must refuse git pathspec magic: {magic:?}");

        let nl = hotfix(
            &rel,
            &home,
            &head,
            "audit",
            None,
            None,
            &["fabd/a.txt\nsource=0000000000000000000000000000000000000000".to_string()],
            true,
            &mut |_| {},
        );
        assert!(nl.is_err(), "hotfix must refuse newline in --path");

        let bad_rel = s
            .path()
            .join("releases")
            .join("1111111111\nsource=0000000000000000000000000000000000000000");
        fs::create_dir_all(&bad_rel).unwrap();
        fs::write(
            bad_rel.join("artifact-manifest.json"),
            json!({ "home_repo": repo.to_string_lossy() }).to_string(),
        )
        .unwrap();
        let bad_base = hotfix(&bad_rel, &home, &head, "audit", None, None, &[], true, &mut |_| {});
        assert!(bad_base.is_err(), "hotfix must refuse newline in release basename: {bad_base:?}");
    }

    #[test]
    fn append_line_refuses_fifo_without_blocking() {
        let s = Scratch::new("fifo");
        let fifo = s.path().join("prune.jsonl");
        let mut mk = Command::new("mkfifo");
        mk.arg(&fifo);
        assert!(capped(&mut mk, None, Duration::from_secs(5), 4096).unwrap().ok());

        let fifo_bg = fifo.clone();
        let row = json!({"release": "abc"}).to_string();
        let row_bg = row.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let res = append_line(&fifo_bg, &row_bg);
            let _ = tx.send(res);
        });
        let Ok(res) = rx.recv_timeout(Duration::from_millis(500)) else {
            let _drain = open_no_follow(&fifo, OpenOptions::new().read(true), true);
            let _ = worker.join();
            panic!("append_line blocked on FIFO instead of failing nonblocking");
        };
        let _ = worker.join();
        assert!(res.is_err(), "append_line must refuse a FIFO");

        let _reader = open_no_follow(&fifo, OpenOptions::new().read(true), true).unwrap();
        assert!(
            append_line(&fifo, &row).is_err(),
            "append_line must refuse a FIFO even with an active reader"
        );

        let reg = s.path().join("ok.jsonl");
        append_line(&reg, &row).unwrap();
        assert_eq!(read_text(&reg).unwrap().trim(), row);
    }

    #[test]
    fn remove_sealed_and_prune_refuse_symlinks() {
        let s = Scratch::new("sym-prune");
        let victim = s.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep.txt"), "precious").unwrap();

        let link = s.path().join("link-to-victim");
        symlink(&victim, &link).unwrap();
        let err = remove_sealed(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "expected InvalidInput, got {err:?}");
        assert!(victim.join("keep.txt").exists(), "symlink target must remain untouched");

        let root = s.path().join("root");
        let live_name = "a".repeat(40);
        fs::create_dir_all(root.join("releases").join(&live_name)).unwrap();
        symlink(format!("releases/{live_name}"), root.join("tree")).unwrap();
        symlink(&victim, root.join("releases").join(".prune-evil-1")).unwrap();
        // What an earlier prune left half removed goes too, and the dry run names it (danger: lost-data).
        let leftover = root.join("releases").join(".prune-old-2");
        fs::create_dir_all(&leftover).unwrap();
        let mut dry = Vec::new();
        prune_with_holders(&root, 1, false, |_| (BTreeSet::new(), Vec::new()), &mut |l| dry.push(l.to_owned())).unwrap();
        assert!(leftover.is_dir() && dry.contains(&"prune: would remove leftover releases/.prune-old-2".to_owned()), "{dry:?}");

        let rc = prune_with_holders(
            &root,
            1,
            true,
            |_| (BTreeSet::new(), Vec::new()),
            &mut |_| {},
        )
        .expect("prune must not fail or follow a .prune-* symlink");
        assert_eq!(rc, 0);
        assert!(victim.join("keep.txt").exists(), "victim dir must remain untouched");
        assert!(!leftover.exists(), "the leftover the dry run named is gone");
    }

    #[test]
    fn parse_remote_rows_and_ship_delta_refuse_path_traversal() {
        let hex64 = "0".repeat(64);
        assert!(parse_remote_rows("d ../state\n").is_none());
        assert!(parse_remote_rows("d /tmp/victim\n").is_none());
        assert!(parse_remote_rows("d .\n").is_none());
        assert!(parse_remote_rows("d a//b\n").is_none());
        assert!(parse_remote_rows(&format!("f ../secret 0 {hex64}\n")).is_none());
        assert!(parse_remote_rows(&format!("f ok 0 {}\n", "g".repeat(64))).is_none());
        assert!(parse_remote_rows("l ../escape target\n").is_none());
        let ok = parse_remote_rows(&format!("d bin\nf bin/fabd 1 {hex64}\nl bin/cur fabd\n")).unwrap();
        assert_eq!(ok.len(), 3);

        let s = Scratch::new("delta-base");
        let calls_log = s.path().join("ssh-calls.log");
        let fake_ssh = s.path().join("fake-ssh");
        fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\necho \"$2\" >> '{}'\ncase \"$2\" in *readlink*) echo 'releases/..' ;; *) exit 1 ;; esac\n",
                calls_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

        let rel = s.path().join("releases").join("b".repeat(40));
        fs::create_dir_all(&rel).unwrap();
        let mut conf = Conf::new();
        conf.insert("fabd_node.ssh".into(), json!([fake_ssh.to_string_lossy()]));
        conf.insert("fabd_node.host".into(), json!("a-node"));
        conf.insert("fabd_node.root".into(), json!(s.path().join("node").to_string_lossy()));

        let mut msgs = Vec::new();
        let res = ship_delta(&conf, &rel, &s.path().join("incoming").to_string_lossy(), &mut |l| {
            msgs.push(l.to_string());
        });
        assert!(res.is_none());
        assert!(
            msgs.iter().any(|m| m.contains("delta step base failed")),
            "expected ship_delta to refuse releases/.. at step base, got {msgs:?}"
        );
        let calls = read_text(&calls_log).unwrap();
        assert_eq!(calls.lines().count(), 1, "ship_delta must stop at step base, saw: {calls}");
    }

    #[test]
    fn span_s_and_unit_plan_reject_nan_inf_and_negative() {
        assert_eq!(span_s("NaN"), None);
        assert_eq!(span_s("NaNs"), None);
        assert_eq!(span_s("INF"), None);
        assert_eq!(span_s("-INF"), None);
        assert_eq!(span_s("-5s"), None);
        assert_eq!(span_s("1e308h"), None);
        assert_eq!(span_s("infinity"), Some(f64::INFINITY));

        let mut conf = Conf::new();
        conf.insert("fabd_node.root".into(), json!("/node"));
        conf.insert("fabd_node.unit".into(), json!("fabd-fabd-rb"));
        let st = BTreeMap::from([
            ("LoadState".into(), "loaded".into()),
            ("Transient".into(), "yes".into()),
            ("KillMode".into(), "mixed".into()),
            ("TimeoutStopUSec".into(), "NaN".into()),
            ("WorkingDirectory".into(), "/node".into()),
            ("Environment".into(), String::new()),
            ("Slice".into(), UNIT_SLICE.into()),
            (
                "ExecStart".into(),
                "{ path=/node/tree/bin/fabd ; argv[]=/node/tree/bin/fabd --state-root /node/state serve ; }".into(),
            ),
        ]);
        let (action, _, _) = unit_plan(Some(&st), 47, &conf, None);
        assert_eq!(action, UnitAction::Recreate, "NaN TimeoutStopUSec must not pass stop budget check");
    }

    // A CLIENT WAITS THROUGH THE WHOLE RESTART THE UNIT ALLOWS. The door's gateway sshd is fabd's child, so from the
    // stop until the next fabd binds it every door address refuses, and a call that finds it so waits
    // client.door_restart_wait_s for the next fabd. systemd lets the stop run TimeoutStopSec (the stop budget plus
    // STOP_MARGIN_S) before its SIGKILL, and the next fabd has DEFAULT_STARTUP_WAIT_MS to bind.
    #[test]
    fn shipped_client_door_wait_covers_the_unit_stop_and_the_next_start() {
        let shipped: Value = serde_json::from_str(include_str!("../../../../go/fabclient/client-settings.json")).unwrap();
        let wait = shipped["client.door_restart_wait_s"].as_i64().expect("client.door_restart_wait_s is shipped");
        let s = Scratch::new("door-wait-window");
        let window = stop_budget_s(s.path())
            .saturating_add(STOP_MARGIN_S)
            .saturating_add((crate::DEFAULT_STARTUP_WAIT_MS / 1000) as i64);
        assert!(wait >= window, "client.door_restart_wait_s {wait} s is shorter than the {window} s a restart may close the door");
    }

    #[test]
    fn budget_and_timeout_arithmetic_saturate_and_front_unit_refuses_injected_release_name() {
        let s = Scratch::new("overflow-unit");
        let rel = s.path().join("releases").join("c".repeat(40));
        fs::create_dir_all(rel.join("fabd")).unwrap();
        fs::write(
            rel.join("fabd/defaults.json"),
            json!({ "service": { "service.drain_s": i64::MAX } }).to_string(),
        )
        .unwrap();

        assert_eq!(stop_budget_s(&rel), i64::MAX);
        assert_eq!(switch_timeout_s(u64::MAX, i64::MAX), u64::MAX);
        assert_eq!(
            unit_properties(i64::MAX),
            [format!("KillMode={UNIT_KILL_MODE}"), format!("TimeoutStopSec={}", i64::MAX)]
        );

        let mut conf = Conf::new();
        conf.insert("fabd_node.root".into(), json!("/node"));
        let unit_ok = front_unit_text(&conf, &rel, None, i64::MAX).unwrap();
        assert!(unit_ok.contains(&format!("TimeoutStopSec={}", i64::MAX)));

        let evil_link = s.path().join("rel\nExecStartPre=pwn");
        symlink(&rel, &evil_link).unwrap();
        let inj = front_unit_text(&conf, &evil_link, None, 30);
        assert!(inj.is_err(), "front_unit_text must refuse newline in release name: {inj:?}");
    }

    // danger: lost-data: multi-syscall writeln! on an O_APPEND file interleaves concurrent appends mid-line and corrupts ledgers
    #[test]
    fn append_line_issues_one_write_syscall_per_call_and_never_interleaves_concurrent_lines() {
        let s = Scratch::new("append-line-atomic");
        let single = s.path().join("single.log");
        #[cfg(target_os = "linux")]
        {
            let syscw = || -> u64 {
                fs::read_to_string("/proc/thread-self/io")
                    .expect("/proc/thread-self/io")
                    .lines()
                    .find_map(|l| l.strip_prefix("syscw: ")?.parse().ok())
                    .expect("syscw line")
            };
            const N: u64 = 20;
            let before = syscw();
            for i in 0..N {
                append_line(&single, &format!("row-{i}")).unwrap();
            }
            let delta = syscw().saturating_sub(before);
            assert_eq!(
                delta, N,
                "append_line must issue 1 write(2) syscall per call (got {delta} for {N} calls)"
            );
        }

        let conc = std::sync::Arc::new(s.path().join("concurrent.log"));
        let pad = "x".repeat(64);
        let mut handles = Vec::new();
        for tid in 0..8usize {
            let p = std::sync::Arc::clone(&conc);
            let pad = pad.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..100usize {
                    append_line(&p, &format!("t{tid}:i{i}:{pad}")).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let content = fs::read_to_string(conc.as_ref()).unwrap();
        let mut lines: Vec<&str> = content.lines().collect();
        lines.sort_unstable();
        let pad_ref = pad.as_str();
        let mut expected: Vec<String> = (0..8usize)
            .flat_map(|tid| (0..100usize).map(move |i| format!("t{tid}:i{i}:{pad_ref}")))
            .collect();
        expected.sort_unstable();
        assert_eq!(lines, expected.iter().map(String::as_str).collect::<Vec<_>>());
    }
}
