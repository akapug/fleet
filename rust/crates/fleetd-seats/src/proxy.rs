//! Every outside effect is a trait ([`Runner`], [`Transient`], [`Answers`], [`Clock`], [`Sleep`]) bundled as [`Units`],
//! so a temp estate drives the same paths a live `systemctl`/`systemd-run` does and no test starts a unit. The real ones
//! ([`SystemUnits`]) run through fleetd-infra's bounded child runner.

use serde_json::{Map, Value};
use std::path::Path;
use std::time::Duration;

/// `proxy.ProxyError`: the proxy could not be found or started; nothing past the named step was done.
pub type ProxyError = String;

pub type Setting<'a> = &'a dyn Fn(&str) -> Option<Value>;

const CLAUDE_PROXY: &str = crate::recipe::CLAUDE_PROXY;
const VENDOR_CLI: &str = crate::recipe::VENDOR_CLI;

/// `_LIVE`: the states of a unit that holds or may again hold a process.
const LIVE: [&str; 4] = ["active", "activating", "reloading", "deactivating"];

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
    let raw = crate::wake::read::read_regular(Path::new(&join(&directory, "config.yaml"))).ok()??;
    let text = String::from_utf8_lossy(&raw);
    port_in_config(&text)
}

/// The model ids the seat's proxy config routes: every `name` and `alias` of its `oauth-model-alias` rows and of
/// the `models` rows of its `openai-compatibility` and `codex-api-key` entries, read from the config [`proxy_port`]
/// reads (the proxy it rides, `proxy_dir`, else its own `directory`). A claude-proxy seat's `.claude.json` model
/// caches are filled only from Anthropic's own API, so they are empty behind a proxy; this list is what the seat
/// may run. Only those two keys are kept from the file; Err says why none were read.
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

/// The `name`/`alias` values under `oauth-model-alias`, and under each `openai-compatibility` or `codex-api-key` entry's `models` (a provider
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
            "openai-compatibility" | "codex-api-key" => {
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

/// Whether a start or relaunch renders the seat's `<directory>/config.yaml` through the wired renderer (`SeatsDuty::proxy_ensure`): a claude-proxy seat with a directory whose proxy fleet runs.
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
    let raw = std::fs::read(proc_root.join(pid).join("cgroup")).unwrap_or_default();
    let text = String::from_utf8_lossy(&raw);
    let path = text.trim().lines().last()?.split("::").last()?;
    let name = path.trim_end_matches('/').rsplit('/').next()?;
    (!name.is_empty() && !name.ends_with(".slice")).then(|| name.to_owned())
}

/// `proxyaddr.argv_of`: NUL-separated argv words; [] once the pid is gone.
fn argv_of(pid: &str, proc_root: &Path) -> Vec<String> {
    let raw = std::fs::read(proc_root.join(pid).join("cmdline")).unwrap_or_default();
    raw.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect()
}

/// `proxyaddr.config_of(argv)`: the `-config` path on a proxy's argv.
pub fn config_of(argv: &[String]) -> Option<String> {
    for (at, word) in argv.iter().enumerate() {
        if word == "-config" { return argv.get(at + 1).cloned(); }
        if let Some(rest) = word.strip_prefix("-config=") { return Some(rest.to_owned()); }
    }
    None
}

fn comm_of(pid: &str, proc_root: &Path) -> Option<String> {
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

/// Whether `path` resolves to an existing regular file with at least one execute bit set.
fn is_executable_file(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

/// Linux `/proc/<pid>/comm` truncates executable basenames to 15 bytes (`TASK_COMM_LEN - 1`).
fn comm_for_exe(path: &str) -> Option<String> {
    let base = Path::new(path).file_name()?.to_str()?;
    if base.is_empty() { return None; }
    let bytes = base.as_bytes();
    Some(String::from_utf8_lossy(&bytes[..bytes.len().min(15)]).into_owned())
}

/// `proxy.found(record, setting, proc)`: [(pid, unit)] of the seat's own proxy processes: the config.yaml on their argv
/// is the seat's, or their unit is its. A proc root that will not list is a ProxyError.
pub fn found(record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path) -> Result<Vec<(String, Option<String>)>, ProxyError> {
    let seat = text(record, "seat").ok_or("record names no seat")?;
    let config = realpath(&config_path(record).ok_or_else(|| format!("{seat} has no directory on its record, so no config.yaml names its proxy"))?);
    let units = words(setting, "proxyaddr.units");
    let transient = (!seat.is_empty()).then(|| transient_unit(record));
    let mut names: Vec<String> = ["cli-proxy-api", "cli-proxy-api-devin"].into_iter().map(str::to_owned).collect();
    for raw in [
        text(record, "proxy_exe").filter(|e| !e.is_empty()),
        family_exe(record, setting),
        setting("seats.proxy_exe").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()),
    ].into_iter().flatten() {
        let expanded = expanduser(&raw);
        let resolved = realpath(&expanded);
        for candidate in [expanded.as_str(), resolved.as_str()] {
            if let Some(c) = comm_for_exe(candidate) {
                if !names.contains(&c) { names.push(c); }
            }
        }
    }
    let entries = std::fs::read_dir(proc_root).map_err(|_| format!("the process table will not read: {}", proc_root.display()))?;
    let mut pids: Vec<(u64, String)> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter_map(|n| n.parse::<u64>().ok().map(|p| (p, n))).collect();
    pids.sort();
    let mut out = Vec::new();
    for (_, pid) in pids {
        let unit = unit_of(&pid, proc_root);
        if unit.as_deref().is_some_and(|u| transient.as_deref() == Some(u))
            || unit_seat(unit.as_deref(), &units).as_deref() == Some(seat.as_str())
        {
            out.push((pid, unit));
            continue;
        }
        let Some(comm) = comm_of(&pid, proc_root) else { continue };
        let comm_match = names.iter().any(|n| n == &comm) || comm.starts_with("cli-proxy-api.");
        if comm_match && config_of(&argv_of(&pid, proc_root)).is_some_and(|given| realpath(&given) == config) {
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

/// Whether `unit`'s own ExecStart runs `exe` on `config`.
pub fn serves_exe(unit: &str, config: &str, exe: &str, run: &dyn Runner) -> bool {
    let (code, said) = run.run(&argv(&["show", unit, "-p", "ExecStart"]));
    if code != 0 { return false; }
    let (want_cfg, want_exe) = (realpath(config), realpath(exe));
    execstart_argvs(&said).iter().any(|a| {
        a.first().is_some_and(|bin| realpath(bin) == want_exe)
            && config_of(a).is_some_and(|given| realpath(&given) == want_cfg)
    })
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

/// `proxy.confirm(...)`: Ok once `unit` is active and the seat's port answers, within 15s; else the
/// unit is stopped and the error names its state. A failed, gone or auto-restarting unit is not waited on.
pub fn confirm(record: &Map<String, Value>, unit: &str, _setting: Setting<'_>, units: &dyn Units) -> Result<(), ProxyError> {
    let port = proxy_port(record);
    const PROXY_START_WAIT_S: f64 = 15.0;
    let wait_s = PROXY_START_WAIT_S;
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

/// Inspect the block form emitted by fleetd-store's pool_routing/dump_map. The
/// rendered config, not a later setting change, is what this process will use.
fn needs_pro_last(text: &str) -> bool {
    let mut routing = false;
    let (mut weighted, mut reserve) = (false, false);
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') { continue; }
        if !line.starts_with(' ') {
            routing = line.trim_end() == "routing:";
        } else if routing {
            if let Some(value) = line.strip_prefix("  strategy:") {
                weighted = yaml_scalar(value).as_deref() == Some("quota-weighted");
            } else if let Some(value) = line.strip_prefix("  weighting:") {
                reserve = yaml_scalar(value).as_deref() == Some("reset-aware-pro-last");
            }
        }
    }
    weighted && reserve
}

/// Top-level `codex-pool-policy-path` in the rendered `config.yaml`, if configured.
fn codex_pool_policy_path_in_config(text: &str) -> Result<Option<String>, ProxyError> {
    let mut found = None;
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("codex-pool-policy-path:") else { continue };
        let trimmed = rest.trim();
        if trimmed.is_empty() || matches!(trimmed, "null" | "~" | "\"\"" | "''") {
            found = None;
            continue;
        }
        let path = yaml_scalar(trimmed)
            .ok_or_else(|| "codex-pool-policy-path in config.yaml is malformed".to_owned())?;
        found = Some(path);
    }
    Ok(found)
}

/// CLIProxyAPI fails closed on every Codex account (`auth_not_found`) if `codex-pool-policy-path`
/// points to a missing, unreadable, or invalid policy file. Ensure a valid private policy file
/// exists BEFORE starting any proxy whose `config.yaml` configures one.
fn ensure_codex_pool_policy_for_config(config: &str) -> Result<(), ProxyError> {
    let raw = crate::wake::read::read_regular(Path::new(config))
        .map_err(|e| format!("could not read proxy config {config}: {e}"))?
        .ok_or_else(|| format!("proxy config {config} is absent"))?;
    if let Some(policy_path) = codex_pool_policy_path_in_config(&String::from_utf8_lossy(&raw))? {
        fleetd_infra::codex_pool_policy::ensure_valid(Path::new(&policy_path))?;
    }
    Ok(())
}

/// Old CLIProxyAPI silently normalizes unknown weighting names to reset-aware.
/// Use its pre-config help banner, never a login or a live management request.
fn check_proxy_build(exe: &str, config: &str, setting: Setting<'_>) -> Result<(), ProxyError> {
    const PIN: &str = "proxy.routing_pro_last_commit";
    let raw = crate::wake::read::read_regular(Path::new(config))
        .map_err(|e| format!("could not read proxy routing at {config}: {e}"))?
        .ok_or_else(|| format!("proxy config {config} is absent"))?;
    if !needs_pro_last(&String::from_utf8_lossy(&raw)) { return Ok(()); }
    let valid = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let required = setting(PIN).and_then(|v| v.as_str().map(str::to_owned)).filter(|s| valid(s))
        .ok_or_else(|| format!("{PIN} must name a full CLIProxyAPI commit"))?;
    if !Path::new(exe).is_absolute() { return Err(format!("{PIN} requires an absolute proxy executable path")); }
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("-h").env_clear().current_dir("/");
    let help = fleetd_infra::child::capped(&mut cmd, None, CALL_TIMEOUT, 8192).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{PIN}: proxy binary {exe} is not installed")
        } else {
            format!("{PIN}: could not check {exe}: {e}")
        }
    })?;
    let banner = help.out_text();
    let actual = banner.lines().next().filter(|_| help.ok())
        .and_then(|s| s.strip_prefix("CLIProxyAPI Version: "))
        .and_then(|s| s.split_once(", Commit: "))
        .and_then(|(_, rest)| rest.split_once(", BuiltAt: "))
        .map(|(sha, _)| sha).filter(|s| valid(s))
        .ok_or_else(|| format!("{PIN}: {exe} -h did not confirm a CLIProxyAPI commit"))?;
    if !actual.eq_ignore_ascii_case(&required) {
        return Err(format!("{exe} reports {actual}, but {PIN} requires {required}; refusing reset-aware-pro-last"));
    }
    Ok(())
}

/// Whether the seat's own proxy is gone, on a positive read only: the process table lists none, and the user manager says
/// each unit name it may have is inactive, failed or not loaded. A read that fails is no death, and neither is a unit the
/// manager is about to start again (`activating`).
pub fn dead(record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path, units: &dyn Units) -> bool {
    matches!(found(record, setting, proc_root), Ok(pids) if pids.is_empty())
        && units_of(record, setting).iter().all(|u| matches!(active(u, units).as_str(), "inactive" | "failed"))
}

/// The seconds between a proxy's death and its service manager's next start of it: the `morph-proxy@` template's own.
const RESTART_SEC: u64 = 3;

/// The restart lines of a transient proxy unit.
fn restart_lines() -> Vec<String> {
    vec![
        "Restart=on-failure".to_owned(),
        format!("RestartSec={RESTART_SEC}"),
        "StartLimitIntervalSec=300".to_owned(),
        // The first start counts against the limit too (3 retries + 1 initial start).
        "StartLimitBurst=4".to_owned(),
    ]
}

/// Resolve a configured proxy executable: expand `~/`, prefer the configured path when present on disk,
/// otherwise fall back to finding its basename on `path_env` (so `cli-proxy-api` installed on `PATH` works
/// without editing `seats.proxy_exe`). When absent everywhere, returns the expanded configured path so
/// downstream missing-binary checks name it clearly.
fn resolve_proxy_exe_with_path(configured: &str, path_env: Option<&std::ffi::OsStr>) -> String {
    let expanded = expanduser(configured);
    if Path::new(&expanded).is_file() {
        return expanded;
    }
    if let Some(base) = Path::new(&expanded).file_name().and_then(|n| n.to_str()) {
        if let Some(found) = fleetd_infra::cv::which_on(path_env, base) {
            return found.to_string_lossy().into_owned();
        }
    }
    expanded
}

/// `proxy.start(...)`: start the seat's own proxy unless one runs, and confirm it is up -> what was done, in words.
pub fn start(record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path, units: &dyn Units) -> Result<String, ProxyError> {
    let seat = text(record, "seat").ok_or("record names no seat")?;
    let config = config_path(record).ok_or_else(|| format!("{seat} has no directory on its record, so no config.yaml names its proxy"))?;
    let pinned = match text(record, "proxy_exe").filter(|e| !e.is_empty()) {
        Some(raw) => {
            let expanded = expanduser(&raw);
            if !is_executable_file(&expanded) {
                return Err(format!("{seat}'s pinned proxy_exe {expanded} is not an existing executable file (refusing to fall back)"));
            }
            Some(expanded)
        }
        None => None,
    };
    let all = units_of(record, setting);
    let templates = &all[..all.len() - 1];
    let serving: Vec<&String> = templates.iter().filter(|u| match pinned.as_deref() {
        Some(exe) => serves_exe(u, &config, exe, units),
        None => serves(u, &config, units),
    }).collect();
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
    if !fleetd_infra::parts::own_proxy(setting(fleetd_infra::parts::PROXY).as_ref().and_then(Value::as_str)) {
        return Err(format!("{seat}: fleet starts no proxy (proxy.provider is theirs or none) and no process holds {config}; start your own, or set proxy.provider to ours"));
    }
    if !Path::new(&config).is_file() {
        return Err(format!("{seat} has no config.yaml at {config}: nothing names its proxy"));
    }
    ensure_codex_pool_policy_for_config(&config)?;
    if let Some(unit) = serving.first() {
        let (code, said) = units.run(&argv(&["start", "--", unit]));
        if code != 0 { return Err(format!("the user manager would not start {unit}: {said}")); }
        confirm(record, unit, setting, units)?;
        return Ok(format!("started {unit}"));
    }
    let exe = match pinned {
        Some(expanded) => expanded,
        None => {
            let configured = family_exe(record, setting)
                .or_else(|| setting("seats.proxy_exe").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()))
                .ok_or_else(|| format!("{seat} names no proxy exe: record, seats.proxy_exe_families and seats.proxy_exe are all empty"))?;
            resolve_proxy_exe_with_path(&configured, std::env::var_os("PATH").as_deref())
        }
    };
    let unit = transient_unit(record);
    let live = LIVE.contains(&active(&unit, units).as_str());
    if live && proxy_port(record).is_some_and(|port| units.answers(port, 1.0)) {
        return Ok(format!("already running ({})", unit.strip_suffix(".service").unwrap_or(&unit)));
    }
    check_proxy_build(&exe, &config, setting)?;
    if live {
        // A transient unit that holds the name and serves nothing.
        units.run(&argv(&["stop", "--", &unit]));
    }
    const SERVICE_TIER_SLICE: &str = "fleet.slice";
    let slice = SERVICE_TIER_SLICE;
    let bare = unit.strip_suffix(".service").unwrap_or(&unit);
    let (code, said) = units.run_transient(bare, &exe, &config, slice, &restart_lines());
    if code != 0 { return Err(format!("the user manager would not run {exe} for {seat}: {said}")); }
    confirm(record, &unit, setting, units)?;
    Ok(format!("started {bare} ({exe} -config {config})"))
}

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

/// The record field naming the user unit that runs a `proxy_external` seat's proxy: a start that finds its port
/// down asks the user manager to start that unit; a name with anything but unit-name characters is no unit.
pub const EXTERNAL_UNIT: &str = "proxy_unit";

/// A name the user manager takes as one unit, and no option: unit-name characters only, never a leading dash.
pub fn unit_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.@:".contains(c))
}

/// Whether a start of this seat brings its proxy up itself ([`ensure_for_start`]): its own proxy, or an outside one whose
/// unit its record names. A seat that rides another's proxy, or an outside one with no unit named, has to find it up.
pub fn start_brings_it(record: &Map<String, Value>) -> bool {
    if text(record, "harness").as_deref() != Some(CLAUDE_PROXY) { return false; }
    if external(record) { return text(record, EXTERNAL_UNIT).is_some_and(|u| unit_name(&u)); }
    own(record).is_none()
}

/// Start the external unit `unit` and wait, up to 15s, for `port` to answer. The unit is not
/// fleet's: one that does not come up is left as the user manager has it, never stopped.
fn start_external(unit: &str, port: i64, _setting: Setting<'_>, units: &dyn Units) -> Result<(), ProxyError> {
    const PROXY_START_WAIT_S: f64 = 15.0;
    let wait_s = PROXY_START_WAIT_S;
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

pub fn ensure_for_start(seat: &str, record: &Map<String, Value>, setting: Setting<'_>, proc_root: &Path, units: &dyn Units) -> Option<String> {
    if text(record, "harness").as_deref() != Some(CLAUDE_PROXY) { return None; }
    let probe_s = 2.0;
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
    if let Some(route) = text(&record, "front_route").filter(|_| crate::proxytriple::freeze_on_wall(setting)) {
        const FREEZE_FRONT_PORT_OFFSET: i64 = 20_000;
        let front_port = crate::proxytriple::route_url(Path::new(route.as_str())).ok()
            .and_then(|url| crate::proxytriple::route_port(&url))
            .map_or(port + FREEZE_FRONT_PORT_OFFSET, i64::from);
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

pub trait Transient {
    fn run_transient(&self, unit: &str, exe: &str, config: &str, slice: &str, lines: &[String]) -> (i32, String);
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
    fn term(&self, pid: i32) -> bool;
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
    fn run_transient(&self, unit: &str, exe: &str, config: &str, slice: &str, lines: &[String]) -> (i32, String) {
        let present = if exe.contains('/') {
            Path::new(exe).is_file()
        } else {
            fleetd_infra::cv::which(exe).is_some()
        };
        if !present {
            return (1, format!("proxy binary {exe} is not installed (not found at {exe} or on PATH)"));
        }
        let mut cmd = std::process::Command::new("systemd-run");
        cmd.args(["--user", "--collect", "--quiet", &format!("--slice={slice}")]);
        for line in lines { cmd.args(["-p", line]); }
        cmd.args(["--unit", unit, "--", exe, "-config", config]);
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

    #[test]
    fn proxy_exe_falls_back_to_path_and_names_missing_binary() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("proxy-exe-16565-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        let seat_dir = root.join("seat");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&seat_dir).unwrap();
        let fake_proxy = bin_dir.join("cli-proxy-api-test-16565");
        std::fs::write(&fake_proxy, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_proxy, std::fs::Permissions::from_mode(0o755)).unwrap();

        // When configured path is absent, fall back to finding the binary by basename on PATH.
        let resolved = resolve_proxy_exe_with_path(
            &root.join("missing-dir/cli-proxy-api-test-16565").to_string_lossy(),
            Some(bin_dir.as_os_str()),
        );
        assert_eq!(resolved, fake_proxy.to_string_lossy(), "must fall back to PATH binary");

        // SystemUnits::run_transient must clearly name a missing proxy binary rather than failing opaquely.
        let units = SystemUnits::default();
        let missing = root.join("no-such-cli-proxy-api");
        let (code, msg) = units.run_transient(
            "fleet-proxy-test",
            &missing.to_string_lossy(),
            &seat_dir.join("config.yaml").to_string_lossy(),
            "fleet.slice",
            &[],
        );
        assert_ne!(code, 0);
        assert!(
            msg.contains("is not installed"),
            "missing proxy binary must name missing binary, got: {msg}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: revert: undetected versioned proxy processes survive stop or trigger duplicate launches.
    #[test]
    fn found_and_stop_recognize_transient_unit_and_truncated_versioned_comm() {
        use std::sync::{atomic::{AtomicUsize, Ordering}, Mutex};
        #[derive(Default)]
        struct StopUnits { calls: Mutex<Vec<String>>, termed: Mutex<Vec<i32>>, waited: AtomicUsize }
        impl Runner for StopUnits {
            fn run(&self, w: &[String]) -> (i32, String) {
                self.calls.lock().unwrap().push(w.join(" "));
                match w.first().map(String::as_str) {
                    Some("stop") => (0, String::new()),
                    Some("show") => (0, "LoadState=not-found\nActiveState=inactive\nSubState=dead\n".into()),
                    _ => (1, "unexpected".into()),
                }
            }
        }
        impl Transient for StopUnits { fn run_transient(&self, _: &str, _: &str, _: &str, _: &str, _: &[String]) -> (i32, String) { (0, String::new()) } }
        impl Answers for StopUnits { fn answers(&self, _: i64, _: f64) -> bool { false } }
        impl Clock for StopUnits { fn now(&self) -> f64 { 0.0 } fn sleep(&self, _: f64) {} }
        impl StopEffects for StopUnits {
            fn term(&self, pid: i32) -> bool { self.termed.lock().unwrap().push(pid); true }
            fn wait_gone(&self, _: u32, _: f64) -> bool { self.waited.fetch_add(1, Ordering::SeqCst); true }
        }
        let root = std::env::temp_dir().join(format!("proxy-found-14636-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (seat_dir, other_dir, proc_root) = (root.join("seat"), root.join("other"), root.join("proc"));
        for d in [&seat_dir, &other_dir, &proc_root] { std::fs::create_dir_all(d).unwrap(); }
        let (cfg, other_cfg) = (seat_dir.join("config.yaml"), other_dir.join("config.yaml"));
        std::fs::write(&cfg, "port: 48317\n").unwrap();
        std::fs::write(&other_cfg, "port: 48318\n").unwrap();
        for (pid, comm, cmd, cg) in [
            ("101", "cli-proxy-api.v", format!("/bin/cli-proxy-api.v8.1.40-helm.1\0-config\0{}\0", cfg.display()), Some("0::/fleet.slice/fleet-proxy-s1.service")),
            ("102", "cli-proxy-api.v", format!("/bin/cli-proxy-api.v8.1.40-helm.1\0-config\0{}\0", cfg.display()), None),
            ("103", "my-custom-proxy", format!("/opt/bin/my-custom-proxy-v99\0-config\0{}\0", cfg.display()), None),
            ("104", "cat", format!("cat\0-config\0{}\0", cfg.display()), None),
            ("105", "cli-proxy-api.v", format!("/bin/cli-proxy-api.v8.1.40-helm.1\0-config\0{}\0", other_cfg.display()), None),
        ] {
            let p = proc_root.join(pid);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(p.join("cmdline"), cmd).unwrap();
            if let Some(cg) = cg { std::fs::write(p.join("cgroup"), format!("{cg}\n")).unwrap(); }
        }
        let rec: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "seat": "s1", "directory": seat_dir.to_string_lossy(), "proxy_exe": "/opt/bin/my-custom-proxy-v99",
        })).unwrap();
        let sv = serde_json::json!({"proxyaddr.units": ["morph-proxy@%s.service"]});
        let setting = |k: &str| sv.get(k).cloned();
        assert_eq!(found(&rec, &setting, &proc_root).unwrap(), vec![
            ("101".into(), Some("fleet-proxy-s1.service".into())), ("102".into(), None), ("103".into(), None),
        ]);
        let units = StopUnits::default();
        assert_eq!(stop(&rec, &setting, 5.0, &proc_root, &units, &units).unwrap(), 3);
        assert!(units.calls.lock().unwrap().iter().any(|c| c == "stop -- fleet-proxy-s1.service"));
        assert_eq!(*units.termed.lock().unwrap(), vec![102, 103]);
        assert_eq!(units.waited.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&root);
    }
}
