//! A proxy seat's own proxy at a start: find it, start it, confirm it (gen3 `fleetd/seats/proxy.py`; lifted nearly whole
//! from gen3's Rust port rust/crates/fleetd-bin/src/cli_lifecycle/proxy.rs at fleet-rebuild 8262f656f1, message text
//! included). A seat whose proxy is a transient user unit (`fleet-proxy-<seat>.service`, `systemd-run --user`) loses
//! it at a reboot: gen3's start refusal (cli_seat_lifecycle.rs `start_refusal`, verbs.py `_start`) probes the seat's
//! port and starts the proxy before any start, resume, spawn, wake or relaunch; gen5 does the same through
//! [`ensure_for_start`].
//!
//! Every outside effect is a trait ([`Runner`], [`Transient`], [`Answers`], [`Clock`], [`Sleep`]) bundled as [`Units`],
//! so a temp estate drives the same paths a live `systemctl`/`systemd-run` does and no test starts a unit. The real ones
//! ([`SystemUnits`]) run through fleetd-infra's bounded child runner.
//!
//! `proxy.stop` (gen3 `proxy.py:126`, with its SIGTERM/`wait_gone`): the seat's own proxy ended for `fleet seat down`.
//! NOT ported (named): `proxyaddr`'s netlink watcher half (duty 13's).

use serde_json::{Map, Value};
use std::path::Path;
use std::time::Duration;

/// `proxy.ProxyError`: the proxy could not be found or started; nothing past the named step was done.
pub type ProxyError = String;

/// One setting as the estate reads it (gen3 `home.setting`): None when it does not resolve.
pub type Setting<'a> = &'a dyn Fn(&str) -> Option<Value>;

/// The harness whose seats run a proxy of their own (gen3 `harnesses.CLAUDE_PROXY`).
const CLAUDE_PROXY: &str = crate::recipe::CLAUDE_PROXY;
const VENDOR_CLI: &str = crate::recipe::VENDOR_CLI;

/// `_LIVE`: the states of a unit that holds or may again hold a process.
const LIVE: [&str; 4] = ["active", "activating", "reloading", "deactivating"];

/// How long one `systemctl`/`systemd-run` call may take before it is no answer (gen3 ran them unbounded).
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

fn text(record: &Map<String, Value>, key: &str) -> Option<String> {
    record.get(key).and_then(Value::as_str).map(str::to_owned)
}


/// `str(value)` for the refusal sentences (Python's spelling of None, True, an int).
fn py_str(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_owned(),
        _ => default.to_owned(),
    }
}

fn words(setting: Setting<'_>, key: &str) -> Vec<String> {
    match setting(key) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Some(Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

fn number(setting: Setting<'_>, key: &str) -> Option<f64> {
    setting(key).and_then(|v| v.as_f64()).filter(|f| f.is_finite())
}

/// Python's `repr(float)` for the seconds a refusal names (`15.0`, `2.5`).
fn py_float(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e16 { format!("{f:.1}") } else { format!("{f}") }
}

/// `os.path.join(directory, name)`.
fn join(directory: &str, name: &str) -> String {
    Path::new(directory).join(name).to_string_lossy().into_owned()
}

/// `os.path.realpath` (not strict): a path that does not resolve is compared as written.
fn realpath(path: &str) -> String {
    std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_owned())
}

/// `os.path.expanduser`: a leading `~/` is the user's home.
fn expanduser(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) if !home.is_empty() => join(&home, rest),
        _ => path.to_owned(),
    }
}

/// `proxy.config_path(record)`.
pub fn config_path(record: &Map<String, Value>) -> Option<String> {
    text(record, "directory").filter(|d| !d.is_empty()).map(|d| join(&d, "config.yaml"))
}

/// `harnesses.proxy_port(record)`: the port the seat's config.yaml names (`^port:\s*(\d+)\s*$`), read from the proxy it
/// rides (`proxy_dir`) or its own directory.
pub fn proxy_port(record: &Map<String, Value>) -> Option<i64> {
    let directory = text(record, "proxy_dir").filter(|d| !d.is_empty()).or_else(|| text(record, "directory").filter(|d| !d.is_empty()))?;
    // gen3 harnesses.proxy_port answers None for a config.yaml that will not read: the start finds no port to probe and goes
    // on, as gen3's start refusal does.
    let raw = crate::wake::read::read_regular(Path::new(&join(&directory, "config.yaml"))).ok()??;
    let text = String::from_utf8_lossy(&raw);
    port_in_config(&text)
}

/// The model ids the seat's proxy config routes: every `name` and `alias` of its `oauth-model-alias` rows and of the
/// `models` rows of its `openai-compatibility` entries, read from the config [`proxy_port`] reads (the proxy it rides,
/// `proxy_dir`, else its own `directory`). A claude-proxy seat's `.claude.json` model caches are filled only from
/// Anthropic's own API, so they are empty behind a proxy (12-13, fleet-codex); this list is what the seat may run. Only
/// those two keys are kept from the file; Err says why none were read.
pub fn served_models(record: &Map<String, Value>) -> Result<std::collections::BTreeSet<String>, String> {
    let directory = text(record, "proxy_dir").filter(|d| !d.is_empty()).or_else(|| text(record, "directory").filter(|d| !d.is_empty()))
        .ok_or_else(|| "the seat has no directory, so no proxy config names the models it routes".to_owned())?;
    let path = join(&directory, "config.yaml");
    let raw = crate::wake::read::read_regular(Path::new(&path))
        .map_err(|e| format!("its proxy config {path} did not read ({e})"))?
        .ok_or_else(|| format!("its proxy config {path} is absent"))?;
    let served = models_in_config(&String::from_utf8_lossy(&raw));
    if served.is_empty() { return Err(format!("its proxy config {path} routes no model")); }
    Ok(served)
}

/// The `name`/`alias` values under `oauth-model-alias`, and under each `openai-compatibility` entry's `models` (a provider
/// entry's own `name` is not a model), in the block render the renderer writes (fleetd-store proxyconfig.rs `dump_yaml`).
fn models_in_config(text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    let (mut section, mut models_at) = ("", None::<usize>);
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let body = line.trim_start();
        if body.is_empty() || body.starts_with('#') { continue; }
        let indent = line.len() - body.len();
        if indent == 0 {
            section = body.split(':').next().unwrap_or("");
            models_at = None;
            continue;
        }
        let item = body.strip_prefix('-').map_or(body, str::trim_start);
        let column = line.len() - item.len();
        match section {
            "oauth-model-alias" => {}
            "openai-compatibility" => {
                if models_at.is_some_and(|m| column <= m) { models_at = None; }
                if item.starts_with("models:") { models_at = Some(column); continue; }
                if models_at.is_none() { continue; }
            }
            _ => continue,
        }
        for key in ["name:", "alias:"] {
            if let Some(model) = item.strip_prefix(key).and_then(yaml_scalar) { out.insert(model); }
        }
    }
    out
}

/// One plain or quoted YAML scalar (a JSON-quoted string as the renderer writes it, a single-quoted one, or a bare word).
fn yaml_scalar(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let value = if raw.starts_with('"') {
        serde_json::from_str::<String>(raw).ok()?
    } else if let Some(inner) = raw.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        inner.replace("''", "'")
    } else {
        raw.split(" #").next().unwrap_or("").trim().to_owned()
    };
    Some(value).filter(|v| !v.is_empty())
}

fn port_in_config(text: &str) -> Option<i64> {
    for line in text.lines() {
        let t = line.strip_suffix('\r').unwrap_or(line);
        let Some(rest) = t.strip_prefix("port:") else { continue };
        let rest = rest.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() && rest[digits.len()..].trim().is_empty() {
            return digits.parse().ok();
        }
    }
    None
}

/// A proxy run outside fleet (`proxy_external` on its record, `fleet seat set <seat> --external-proxy-port PORT [--unit UNIT]`):
/// fleet probes its port and never renders its config or stops it; a start that finds it down starts only the unit its
/// record names (`proxy_unit`, [`EXTERNAL_UNIT`]).
pub fn external(record: &Map<String, Value>) -> bool {
    fleetd_infra::json::truthy_opt(record.get("proxy_external"))
}

/// Whether a start or relaunch renders the seat's `<directory>/config.yaml` through the wired renderer
/// (`SeatsDuty::proxy_ensure`): a claude-proxy seat with a directory whose proxy fleet runs. A proxy run outside fleet is
/// never rendered: its config is not fleet's, and the renderer's no-upstream refusal refused its whole start (12-12 05:50Z,
/// fleet-rebuild-qwen-2 on port 45163).
pub fn renders_config(record: &Map<String, Value>) -> bool {
    text(record, "harness").as_deref() == Some(CLAUDE_PROXY)
        && text(record, "directory").is_some_and(|s| !s.trim().is_empty())
        && !external(record)
}

/// `proxy.own(record)`: None when the seat runs its own proxy, else why it has none to act on.
pub fn own(record: &Map<String, Value>) -> Option<String> {
    let seat = text(record, "seat").unwrap_or_default();
    let harness = text(record, "harness");
    if harness.as_deref() != Some(CLAUDE_PROXY) && harness.as_deref() != Some(VENDOR_CLI) {
        return Some(format!("{seat} is not a proxy seat: it has no proxy of its own"));
    }
    if external(record) {
        return Some(format!("{seat}'s proxy on port {} is run outside fleet", py_str(record.get("proxy_port"), "None")));
    }
    if fleetd_infra::json::truthy_opt(record.get("proxy_dir")) {
        return Some(format!("{seat} rides the proxy in {} and has none of its own", py_str(record.get("proxy_dir"), "")));
    }
    if harness.as_deref() == Some(VENDOR_CLI) && !matches!(record.get("proxy_port"), Some(Value::Number(n)) if n.is_i64() || n.is_u64()) && !matches!(record.get("proxy_port"), Some(Value::Bool(_))) {
        return Some(format!("{seat} names no proxy port on its record: it has no proxy of its own"));
    }
    if config_path(record).is_none() {
        return Some(format!("{seat} has no directory on its record, so no config.yaml names its proxy"));
    }
    None
}

/// `proxyaddr.unit_of(pid, proc)`: the systemd unit a pid runs in, from its cgroup's leaf; a `.slice` leaf is none.
fn unit_of(pid: &str, proc_root: &Path) -> Option<String> {
    // fail-open-allow: a pid gone between the listing and this read runs in no unit (gen3 proxyaddr.unit_of).
    let raw = std::fs::read(proc_root.join(pid).join("cgroup")).unwrap_or_default();
    let text = String::from_utf8_lossy(&raw);
    let path = text.trim().lines().last()?.split("::").last()?;
    let name = path.trim_end_matches('/').rsplit('/').next()?;
    (!name.is_empty() && !name.ends_with(".slice")).then(|| name.to_owned())
}

/// `proxyaddr.argv_of`: NUL-separated argv words; [] once the pid is gone.
fn argv_of(pid: &str, proc_root: &Path) -> Vec<String> {
    // fail-open-allow: a pid gone since the listing has no argv, so it names no config (gen3 proxyaddr.argv_of).
    let raw = std::fs::read(proc_root.join(pid).join("cmdline")).unwrap_or_default();
    raw.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect()
}

/// `proxyaddr.config_of(argv)`: the `-config` path on a proxy's argv.
fn config_of(argv: &[String]) -> Option<String> {
    for (at, word) in argv.iter().enumerate() {
        if word == "-config" { return argv.get(at + 1).cloned(); }
        if let Some(rest) = word.strip_prefix("-config=") { return Some(rest.to_owned()); }
    }
    None
}

fn comm_of(pid: &str, proc_root: &Path) -> Option<String> {
    // fail-open-allow: a pid gone since the listing has no comm and is no proxy (gen3 comm_of).
    let raw = std::fs::read(proc_root.join(pid).join("comm")).unwrap_or_default();
    (!raw.is_empty()).then(|| String::from_utf8_lossy(&raw).trim().to_owned())
}

/// `proxyaddr.unit_seat(unit, units)`: the seat a `proxyaddr.units` template names for `unit`, when it is a valid name.
fn unit_seat(unit: Option<&str>, units: &[String]) -> Option<String> {
    let unit = unit?;
    units.iter().filter(|t| t.matches("%s").count() == 1 && t.ends_with(".service")).find_map(|template| {
        let (head, tail) = template.split_once("%s")?;
        let seat = unit.strip_prefix(head)?.strip_suffix(tail)?;
        crate::record::valid_name(seat).then(|| seat.to_owned())
    })
}

/// `proxy.found(record, setting, proc)`: [(pid, unit)] of the seat's own proxy processes: the config.yaml on their argv
/// is the seat's, or their unit is its. A proc root that will not list is a ProxyError.
pub fn found(record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path) -> Result<Vec<(String, Option<String>)>, ProxyError> {
    let seat = text(record, "seat").ok_or("record names no seat")?;
    let config = realpath(&config_path(record).ok_or_else(|| format!("{seat} has no directory on its record, so no config.yaml names its proxy"))?);
    let (units, names) = (words(setting, "proxyaddr.units"), words(setting, "proxyaddr.processes"));
    let entries = std::fs::read_dir(proc_root).map_err(|_| format!("the process table will not read: {}", proc_root.display()))?;
    let mut pids: Vec<(u64, String)> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter_map(|n| n.parse::<u64>().ok().map(|p| (p, n))).collect();
    pids.sort();
    let mut out = Vec::new();
    for (_, pid) in pids {
        let unit = unit_of(&pid, proc_root);
        if unit_seat(unit.as_deref(), &units).as_deref() == Some(seat.as_str()) {
            out.push((pid, unit));
            continue;
        }
        let Some(comm) = comm_of(&pid, proc_root) else { continue };
        if names.contains(&comm) && config_of(&argv_of(&pid, proc_root)).is_some_and(|given| realpath(&given) == config) {
            out.push((pid, unit));
        }
    }
    Ok(out)
}

/// `proxy.transient_unit(record)`.
pub fn transient_unit(record: &Map<String, Value>) -> String {
    format!("fleet-proxy-{}.service", text(record, "seat").unwrap_or_default())
}

/// `proxy.units_of(record, setting)`: every unit name a start may have given the seat: each `proxyaddr.units` template's
/// instance, then the transient one.
pub fn units_of(record: &Map<String, Value>, setting: Setting<'_>) -> Vec<String> {
    let seat = text(record, "seat").unwrap_or_default();
    let mut out: Vec<String> = words(setting, "proxyaddr.units").into_iter()
        .filter(|t| t.matches("%s").count() == 1 && t.ends_with(".service"))
        .map(|t| t.replacen("%s", &seat, 1))
        .collect();
    out.push(transient_unit(record));
    out
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// `proxy.unit_state(unit, run)`: {key: value} of one unit as the user manager says; {} when it will not say.
pub fn unit_state(unit: &str, run: &dyn Runner) -> std::collections::BTreeMap<String, String> {
    let (code, said) = run.run(&argv(&["show", unit, "-p", "LoadState", "-p", "ActiveState", "-p", "SubState", "-p", "Result", "-p", "ExecMainStatus"]));
    if code != 0 { return Default::default(); }
    said.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

fn active(unit: &str, run: &dyn Runner) -> String {
    unit_state(unit, run).get("ActiveState").cloned().unwrap_or_default()
}

fn state_line(state: &std::collections::BTreeMap<String, String>) -> String {
    let parts: Vec<String> = ["ActiveState", "SubState", "Result", "ExecMainStatus"].iter().filter_map(|k| state.get(*k).map(|v| format!("{k}={v}"))).collect();
    if parts.is_empty() { "no state from the user manager".to_owned() } else { parts.join(" ") }
}

/// `proxy.serves(unit, config, run)`: whether `unit`'s own ExecStart runs a proxy on `config`.
pub fn serves(unit: &str, config: &str, run: &dyn Runner) -> bool {
    let (code, said) = run.run(&argv(&["show", unit, "-p", "ExecStart"]));
    if code != 0 { return false; }
    let want = realpath(config);
    execstart_argvs(&said).iter().any(|a| config_of(a).is_some_and(|given| realpath(&given) == want))
}

/// `re.findall(r"argv\[\]=([^;]*)", said)`, each split on whitespace.
fn execstart_argvs(said: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = said;
    while let Some(at) = rest.find("argv[]=") {
        rest = &rest[at + "argv[]=".len()..];
        let end = rest.find(';').unwrap_or(rest.len());
        out.push(rest[..end].split_whitespace().map(str::to_owned).collect());
        rest = &rest[end..];
    }
    out
}

/// `proxy.confirm(...)`: Ok once `unit` is active and the seat's port answers, within `seats.proxy_start_wait_s`; else the
/// unit is stopped and the error names its state. A failed, gone or auto-restarting unit is not waited on.
pub fn confirm(record: &Map<String, Value>, unit: &str, setting: Setting<'_>, units: &dyn Units) -> Result<(), ProxyError> {
    let port = proxy_port(record);
    let wait_s = number(setting, "seats.proxy_start_wait_s").ok_or("seats.proxy_start_wait_s has no answer")?;
    let end = units.now() + wait_s;
    loop {
        let state = unit_state(unit, units);
        let now_active = state.get("ActiveState").map(String::as_str).unwrap_or("");
        if now_active == "active" && port.is_none_or(|p| units.answers(p, 1.0)) {
            return Ok(());
        }
        if now_active == "failed" || now_active == "inactive" || state.get("SubState").map(String::as_str) == Some("auto-restart") || units.now() >= end {
            break;
        }
        units.sleep(0.5);
    }
    units.run(&argv(&["stop", "--", unit]));
    units.run(&argv(&["reset-failed", "--", unit]));
    let on = port.map(|p| format!(" on port {p}")).unwrap_or_default();
    Err(format!("{unit} did not come up{on} in {}s ({}); it was stopped, never left looping", py_float(wait_s), state_line(&unit_state(unit, units))))
}

/// `proxy.family_exe(record, setting)`: the program `seats.proxy_exe_families` names for the seat's family
/// (`<family prefix>=<program>`, longest prefix wins).
pub fn family_exe(record: &Map<String, Value>, setting: Setting<'_>) -> Option<String> {
    let family = text(record, "family").or_else(|| text(record, "seat")).unwrap_or_default();
    words(setting, "seats.proxy_exe_families").into_iter()
        .filter_map(|w| w.split_once('=').map(|(p, e)| (p.to_owned(), e.to_owned())))
        .filter(|(p, e)| !p.is_empty() && !e.is_empty() && family.starts_with(p.as_str()))
        .max_by_key(|(p, _)| p.len())
        .map(|(_, e)| e)
}

/// `proxy.start(...)`: start the seat's own proxy unless one runs, and confirm it is up -> what was done, in words.
pub fn start(record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path, units: &dyn Units) -> Result<String, ProxyError> {
    let seat = text(record, "seat").ok_or("record names no seat")?;
    let config = config_path(record).ok_or_else(|| format!("{seat} has no directory on its record, so no config.yaml names its proxy"))?;
    let all = units_of(record, setting);
    let templates = &all[..all.len() - 1];
    let serving: Vec<&String> = templates.iter().filter(|u| serves(u, &config, units)).collect();
    for unit in templates {
        if !serving.contains(&unit) && LIVE.contains(&active(unit, units).as_str()) {
            // A wrong unit left looping under the seat's name is never its proxy.
            units.run(&argv(&["stop", "--", unit]));
        }
    }
    let pids = found(record, setting, proc_root)?;
    if !pids.is_empty() {
        if let Some(port) = proxy_port(record) {
            if units.answers(port, 1.0) {
                return Ok("already running".to_owned());
            }
            let list: Vec<&str> = pids.iter().map(|(pid, _)| pid.as_str()).collect();
            return Err(format!(
                "proxy pid(s) {} hold {config} in /proc but port {port} does not answer",
                list.join(", ")
            ));
        }
        return Ok("already running".to_owned());
    }
    if !Path::new(&config).is_file() {
        return Err(format!("{seat} has no config.yaml at {config}: nothing names its proxy"));
    }
    if let Some(unit) = serving.first() {
        let (code, said) = units.run(&argv(&["start", "--", unit]));
        if code != 0 { return Err(format!("the user manager would not start {unit}: {said}")); }
        confirm(record, unit, setting, units)?;
        return Ok(format!("started {unit}"));
    }
    let exe = text(record, "proxy_exe").filter(|e| !e.is_empty())
        .or_else(|| family_exe(record, setting))
        .or_else(|| setting("seats.proxy_exe").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()))
        .map(|e| expanduser(&e))
        .ok_or_else(|| format!("{seat} names no proxy exe: record, seats.proxy_exe_families and seats.proxy_exe are all empty"))?;
    let unit = transient_unit(record);
    if LIVE.contains(&active(&unit, units).as_str()) {
        if let Some(port) = proxy_port(record) {
            if units.answers(port, 1.0) {
                return Ok(format!("already running ({})", unit.strip_suffix(".service").unwrap_or(&unit)));
            }
        }
        // A transient unit that holds the name and serves nothing.
        units.run(&argv(&["stop", "--", &unit]));
    }
    let slice = setting("servicetier.slice").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty())
        .ok_or("servicetier.slice has no answer: the transient proxy unit names no slice")?;
    let bare = unit.strip_suffix(".service").unwrap_or(&unit);
    let (code, said) = units.run_transient(bare, &exe, &config, &slice);
    if code != 0 { return Err(format!("the user manager would not run {exe} for {seat}: {said}")); }
    confirm(record, &unit, setting, units)?;
    Ok(format!("started {bare} ({exe} -config {config})"))
}

/// `proxy.stop` (gen3 `proxy.py:126`): end the seat's own proxy and wait, on the kernel's word, for it to go. -> how many
/// processes or looping units it had. A unit in a restart loop has no pid between its tries, so the seat's own unit names
/// ([`units_of`]) are asked too: one that is live with no process found is stopped by name. A unit live and refusing to
/// stop, or a pid that does not end in `wait_s`, is a ProxyError.
pub fn stop(record: &Map<String, Value>, setting: Setting<'_>, wait_s: f64, proc_root: &Path, units: &dyn Units, effects: &dyn StopEffects) -> Result<usize, ProxyError> {
    let seat = text(record, "seat").unwrap_or_default();
    let held = found(record, setting, proc_root)?;
    let mut stopped: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (pid, unit) in &held {
        if let Some(unit) = unit.as_deref().filter(|u| u.ends_with(".service")) {
            if units.run(&argv(&["stop", "--", unit])).0 == 0 {
                stopped.insert(unit.to_owned());
                continue;
            }
        }
        if let Ok(pid) = pid.parse::<i32>() {
            let _ = effects.term(pid);
        }
    }
    let mut looping = 0usize;
    for unit in units_of(record, setting) {
        if stopped.contains(&unit) || !LIVE.contains(&active(&unit, units).as_str()) {
            continue;
        }
        let (code, said) = units.run(&argv(&["stop", "--", &unit]));
        if code != 0 {
            return Err(format!("{seat}'s unit {unit} is live and would not stop: {said}"));
        }
        looping += 1;
    }
    for (pid, _unit) in &held {
        let ended = pid.parse::<u32>().map(|pid| effects.wait_gone(pid, wait_s)).unwrap_or(false);
        if !ended {
            return Err(format!("{seat}'s proxy (pid {pid}) did not end in {wait_s}s"));
        }
    }
    Ok(held.len() + looping)
}

/// The record field naming the user unit that runs a `proxy_external` seat's proxy (12-12 hub G4 RED 4: the qwen seats'
/// cc_gate runs as `qwen4-cc-gate-<seat>`): a start that finds its port down asks the user manager to start that unit; a name with anything but unit-name characters is no unit.
pub const EXTERNAL_UNIT: &str = "proxy_unit";

/// A name the user manager takes as one unit, and no option: unit-name characters only, never a leading dash.
pub fn unit_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.@:".contains(c))
}

/// Start the external unit `unit` and wait, up to `seats.proxy_start_wait_s`, for `port` to answer. The unit is not
/// fleet's: one that does not come up is left as the user manager has it, never stopped.
fn start_external(unit: &str, port: i64, setting: Setting<'_>, units: &dyn Units) -> Result<(), ProxyError> {
    let wait_s = number(setting, "seats.proxy_start_wait_s").ok_or("seats.proxy_start_wait_s has no answer")?;
    let (code, said) = units.run(&argv(&["start", "--", unit]));
    if code != 0 { return Err(format!("the user manager would not start {unit}: {said}")); }
    let end = units.now() + wait_s;
    loop {
        if units.answers(port, 1.0) { return Ok(()); }
        if units.now() >= end { break; }
        units.sleep(0.5);
    }
    Err(format!("{unit} started and port {port} did not answer in {}s ({})", py_float(wait_s), state_line(&unit_state(unit, units))))
}

/// gen3 cli_seat_lifecycle.rs `start_refusal`'s proxy leg (verbs.py `_start`): before a claude-proxy seat starts, its
/// proxy answers on its port within `seats.proxy_probe_s`, or fleet starts it ([`start`]); a proxy run outside fleet is
/// only probed. None: go on with the start; Some(why): refuse it, naming why.
pub fn ensure_for_start(seat: &str, record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path, units: &dyn Units) -> Option<String> {
    if text(record, "harness").as_deref() != Some(CLAUDE_PROXY) { return None; }
    let Some(probe_s) = number(setting, "seats.proxy_probe_s") else {
        return Some("seats.proxy_probe_s has no answer, so its proxy's port was not probed".to_owned());
    };
    let mut record = record.clone();
    record.entry("seat".to_owned()).or_insert_with(|| Value::String(seat.to_owned()));
    if external(&record) {
        let Some(port) = record.get("proxy_port").and_then(Value::as_i64) else {
            return Some(format!("{seat}'s proxy is run outside fleet and its record names no proxy_port"));
        };
        if units.answers(port, probe_s) { return None; }
        let Some(unit) = text(&record, EXTERNAL_UNIT).filter(|u| unit_name(u)) else {
            return Some(format!("{seat}'s proxy on port {port} is down, and it is run outside fleet: whoever runs it restarts it; its record names no {EXTERNAL_UNIT} for fleet to start"));
        };
        return start_external(&unit, port, setting, units).err().map(|e| format!("{seat}'s proxy on port {port} is run outside fleet by {unit}, which is down: {e}"));
    }
    let Some(port) = proxy_port(&record) else {
        return Some(format!("{seat} has no readable proxy port in config.yaml (missing or unreadable config.yaml); refusing to start"));
    };
    // gen3 wallfront.py `ensure` (fleetd/seats/wallfront.py:167, task/12113): a walled claude-proxy seat's start is
    // refused unless its wall-hold front answers. The front's port: an existing valid route keeps its port; a missing
    // route recovers on the upstream proxy port plus proxy.freeze_front_port_offset (gen 1's port rule). Out-of-range
    // ports refuse, and a listener that does not answer refuses (an occupied unproven one never takes the start).
    if let Some(route) = text(&record, "front_route").filter(|_| crate::proxytriple::freeze_on_wall(setting)) {
        let offset = number(setting, "proxy.freeze_front_port_offset").unwrap_or(20_000.0);
        let front_port = crate::proxytriple::route_url(Path::new(route.as_str())).ok()
            .and_then(|url| crate::proxytriple::route_port(&url))
            .map_or((port as f64 + offset) as i64, i64::from);
        if !(1..65_536).contains(&front_port) || front_port == port {
            return Some(format!("{seat} has front_route {route} and proxy.freeze_on_wall is on, but its wall-hold front port {front_port} is invalid or is its upstream; refusing to start"));
        }
        if !units.answers(front_port, probe_s) {
            return Some(format!("{seat} has front_route {route} and proxy.freeze_on_wall is on, but its wall-hold front on port {front_port} did not answer; refusing to start"));
        }
    }
    if units.answers(port, probe_s) { return None; }
    if let Some(why) = own(&record) { return Some(format!("{seat}'s proxy on port {port} is down: {why}")); }
    start(&record, setting, proc_root, units).err().map(|e| format!("{seat}'s proxy on port {port} is down and did not start: {e}"))
}

// ---------------------------------------------------------------- the outside effects

/// `systemctl --user <words>` -> (exit code, what it said; a refusal's last 300 characters).
pub trait Runner {
    fn run(&self, words: &[String]) -> (i32, String);
}

/// `systemd-run --user --collect --quiet --slice=<slice> --unit <unit> -- <exe> -config <config>` (gen3 `proxy._transient`):
/// the proxy as a transient user unit in fleet's own slice.
pub trait Transient {
    fn run_transient(&self, unit: &str, exe: &str, config: &str, slice: &str) -> (i32, String);
}

/// The seat's port probe: a bare TCP connect to 127.0.0.1:port within `timeout_s`.
pub trait Answers {
    fn answers(&self, port: i64, timeout_s: f64) -> bool;
}

/// Monotonic seconds and the confirm loop's sleep; tests drive them by hand.
pub trait Clock {
    fn now(&self) -> f64;
    fn sleep(&self, seconds: f64);
}

/// Every outside effect a proxy start makes.
pub trait Units: Runner + Transient + Answers + Clock {}
impl<T: Runner + Transient + Answers + Clock> Units for T {}

/// The two stop effects `proxy.stop` needs: SIGTERM a proxy pid and wait on the kernel's word for its end. Every
/// `Units` gets the real ones; a test fake implements this trait to observe them.
pub trait StopEffects: Send + Sync {
    /// SIGTERM one proxy pid (gen3 `proxy.stop`'s `kill(pid, signal.SIGTERM)`); false when the kernel did not take it.
    fn term(&self, pid: i32) -> bool;
    /// Block on the kernel's word that `pid` ended within `seconds` (gen3 `procs.wait_gone`).
    fn wait_gone(&self, pid: u32, seconds: f64) -> bool;
}

/// The real SIGTERM (`fleetd_infra::proc::term_pid`) and pidfd wait (`fleetd_infra::wait::wait_gone`).
pub struct RealStop;
impl StopEffects for RealStop {
    fn term(&self, pid: i32) -> bool { fleetd_infra::proc::term_pid(pid) }
    fn wait_gone(&self, pid: u32, seconds: f64) -> bool {
        let secs = if seconds.is_finite() && seconds > 0.0 { seconds.min(86_400.0 * 365.0) } else { 0.0 };
        fleetd_infra::wait::wait_gone(pid, Some(fleetd_infra::time::safe_duration_secs(secs))).unwrap_or(false)
    }
}


/// The real user manager, port and clock.
pub struct SystemUnits {
    started: std::time::Instant,
}

impl Default for SystemUnits {
    fn default() -> Self { SystemUnits { started: std::time::Instant::now() } }
}

fn said(out: std::io::Result<fleetd_infra::child::Bounded>) -> (i32, String) {
    match out {
        Ok(done) if done.finished() => {
            let mut said = String::from_utf8_lossy(&done.out).into_owned();
            said.push_str(&String::from_utf8_lossy(&done.err));
            let said = said.trim().to_owned();
            let code = done.status.and_then(|s| s.code()).unwrap_or(1);
            let tail = if code != 0 { said.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect() } else { said };
            (code, tail)
        }
        Ok(_) => (1, format!("no answer in {}s", CALL_TIMEOUT.as_secs())),
        Err(e) => (1, e.to_string()),
    }
}

impl Runner for SystemUnits {
    fn run(&self, words: &[String]) -> (i32, String) {
        let mut cmd = std::process::Command::new("systemctl");
        cmd.arg("--user").args(words);
        said(fleetd_infra::child::bounded(&mut cmd, None, CALL_TIMEOUT))
    }
}

impl Transient for SystemUnits {
    fn run_transient(&self, unit: &str, exe: &str, config: &str, slice: &str) -> (i32, String) {
        let mut cmd = std::process::Command::new("systemd-run");
        cmd.args(["--user", "--collect", "--quiet", &format!("--slice={slice}"), "--unit", unit, "--", exe, "-config", config]);
        said(fleetd_infra::child::bounded(&mut cmd, None, CALL_TIMEOUT))
    }
}

impl Answers for SystemUnits {
    fn answers(&self, port: i64, timeout_s: f64) -> bool {
        let Ok(port) = u16::try_from(port) else { return false };
        let secs = if timeout_s.is_finite() { timeout_s.clamp(0.001, 600.0) } else { 0.001 };
        let wait = fleetd_infra::time::safe_duration_secs(secs);
        std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), wait).is_ok()
    }
}

impl Clock for SystemUnits {
    fn now(&self) -> f64 { self.started.elapsed().as_secs_f64() }
    fn sleep(&self, seconds: f64) {
        if seconds.is_finite() && seconds > 0.0 {
            std::thread::sleep(fleetd_infra::time::safe_duration_secs(seconds.min(86_400.0 * 365.0)));
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn system_units_answers_and_sleep_guard_nan_and_non_finite() {
        let units = SystemUnits::default();
        assert!(!units.answers(0, f64::NAN));
        assert!(!units.answers(0, f64::INFINITY));
        units.sleep(f64::NAN);
        units.sleep(f64::INFINITY);
        units.sleep(f64::NEG_INFINITY);
        units.sleep(-1.0);
    }

    /// The models a proxy config routes: the OAuth rows' names and aliases, and the openai entries' `models` rows; a
    /// provider entry's own `name`, its keys and every other block are not models.
    #[test]
    fn models_in_config_reads_the_rows_and_nothing_else() {
        let text = concat!(
            "host: \"127.0.0.1\"\nport: 8516\napi-keys:\n  - \"bearer\"\n",
            "oauth-model-alias:\n  codex:\n    - name: \"gpt-6.3-astra\"\n      alias: \"claude-opus-5\"\n      fork: true\n",
            "openai-compatibility:\n  - name: \"morph\"\n    base-url: \"https://x.invalid/v1\"\n    api-key-entries:\n      - api-key: \"k\"\n",
            "    models:\n      - name: \"morph-dsv41flash-1017\"\n        alias: \"morph-ds41f\"\n",
            "  - name: \"other\"\n    models:\n      - name: 'up-two'\n        alias: plain # note\n",
            "routing:\n  name: \"not-a-model\"\n",
        );
        let got: Vec<String> = models_in_config(text).into_iter().collect();
        assert_eq!(got, ["claude-opus-5", "gpt-6.3-astra", "morph-ds41f", "morph-dsv41flash-1017", "plain", "up-two"]);
        assert!(models_in_config("host: x\nport: 1\n").is_empty());
    }
}
