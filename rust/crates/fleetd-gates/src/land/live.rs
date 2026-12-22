
use super::lander::{over, override_doc};
use fleetd_infra::child::{bounded, QUIET_GIT};
use fleetd_infra::fs::read_no_follow;
use fleetd_store::settings::{catalog::Catalog, val::to_serde};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FRONTS_KEY: &str = "land.run.front_units";
const CURRENT_FRONT_UNIT_KEY: &str = "release.follow.front_unit";
const FOLLOW_FRONT_UNIT_LEGACY: &str = "release.follow.front_unit";
const PORT_KEY: &str = "console.port";
const PROBES_KEY: &str = "land.run.probe_paths";
const PROBE_WAIT_KEY: &str = "land.run.probe_wait_s";
const PROBE_RETRY_KEY: &str = "land.run.probe_retry_s";
const RESTART_TIMEOUT_KEY: &str = "land.run.restart_timeout_s";
const SETTLE_KEY: &str = "consolefollow.settle_s";
const SYSTEMCTL_KEY: &str = "land.run.systemctl";
const FRONT: &str = "front";
const DELETED: &str = " (deleted)";
const CLK_TCK_HZ: f64 = 100.0;
/// One git read's bound inside the after-land drift report: the report is advisory — a land stands
/// whatever it says — so a slow object store fails the read, never holds the door.
const DRIFT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// The ceiling on one probe attempt: above `land.run.probe_wait_s`'s law maximum (1800 s), so it only
/// ever bounds a caller that skipped the law — a defensive cap on the attempt, never a knob.
const PROBE_ATTEMPT_CAP: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug)]
pub struct LiveSettings {
    pub residents: Vec<String>,
    pub current_front_unit: String,
    pub port: u16,
    pub probe_paths: Vec<String>,
    pub probe_wait_s: f64,
    pub probe_retry_s: f64,
    pub restart_timeout_s: f64,
    pub settle_s: f64,
    pub systemctl: String,
}

impl Default for LiveSettings {
    fn default() -> Self {
        let catalog = Catalog::shipped_fleet_arc();
        let fab_catalog = Catalog::shipped_fab();
        Self {
            residents: fab_catalog.default_of(FRONTS_KEY).map(to_serde).as_ref().and_then(str_list).unwrap_or_default(),
            current_front_unit: catalog.default_of(CURRENT_FRONT_UNIT_KEY)
                .and_then(|v| v.as_str()).unwrap_or_default().to_owned(),
            port: 7433,
            probe_paths: vec!["/".into(), "/health?format=json".into()],
            probe_wait_s: 60.0,
            probe_retry_s: 1.0,
            restart_timeout_s: 120.0,
            settle_s: 420.0,
            systemctl: "systemctl".into(),
        }
    }
}

fn str_list(v: &Value) -> Option<Vec<String>> {
    v.as_array()?.iter().map(|v| v.as_str().map(str::to_owned)).collect()
}

impl LiveSettings {
    pub fn load(fleet_home: &Path, fab_home: &Path) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let fdoc = override_doc(fleet_home);
        let doc = override_doc(fab_home);
        let mut s = Self::default();
        let num = |d: &Map<String, Value>, k: &str, lo: f64, hi: f64| -> Option<f64> {
            over(d, k, now)?.as_f64().filter(|v| v.is_finite() && *v >= lo && *v <= hi)
        };
        if let Some(v) = over(&doc, FRONTS_KEY, now).and_then(str_list) {
            s.residents = v;
        }
        if let Some(v) = over(&fdoc, CURRENT_FRONT_UNIT_KEY, now)
            .or_else(|| over(&fdoc, FOLLOW_FRONT_UNIT_LEGACY, now))
            .and_then(Value::as_str)
            .filter(|v| valid_unit_name(unit_base(v)))
        {
            s.current_front_unit = v.to_owned();
        }
        if let Some(v) = num(&fdoc, PORT_KEY, 0.0, 65535.0) { s.port = v as u16; }
        if let Some(v) = num(&fdoc, SETTLE_KEY, 0.0, 3600.0) { s.settle_s = v; }
        if let Some(v) = over(&doc, PROBES_KEY, now).and_then(str_list) { s.probe_paths = v; }
        if let Some(v) = num(&doc, PROBE_WAIT_KEY, 1.0, 1800.0) { s.probe_wait_s = v; }
        if let Some(v) = num(&doc, PROBE_RETRY_KEY, 0.01, 60.0) { s.probe_retry_s = v; }
        if let Some(v) = num(&doc, RESTART_TIMEOUT_KEY, 1.0, 3600.0) { s.restart_timeout_s = v; }
        if let Some(v) = over(&doc, SYSTEMCTL_KEY, now).and_then(Value::as_str).filter(|v| !v.is_empty()) {
            s.systemctl = v.to_owned();
        }
        s
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub cwd: String,
    pub exe: Option<String>,
    pub words: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    Status(u16),
    Error(String),
}

impl ProbeResult {
    fn to_json(&self) -> Value {
        match self {
            Self::Status(code) => json!(code),
            Self::Error(err) => json!(err),
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::Status(200) => "200 OK".into(),
            Self::Status(code) => format!("NOT OK ({code})"),
            Self::Error(err) => format!("NOT OK ({err})"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartOutcome {
    Code(i32),
    Error(String),
}

impl RestartOutcome {
    fn is_ok(&self) -> bool { matches!(self, Self::Code(0)) }
    fn to_json(&self) -> Value {
        match self { Self::Code(c) => json!(c), Self::Error(e) => json!(e) }
    }
    fn summary(&self) -> String {
        match self {
            Self::Code(0) => "ok".into(),
            Self::Code(c) => format!("FAILED ({c})"),
            Self::Error(e) => format!("FAILED ({e})"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveReport {
    pub residents: BTreeMap<String, String>,
    pub restarted: BTreeMap<String, RestartOutcome>,
    pub probes: BTreeMap<String, ProbeResult>,
    pub drift: Vec<String>,
}

impl LiveReport {
    pub fn to_json(&self) -> Value {
        let mut restarted = Map::new();
        for (k, v) in &self.restarted { restarted.insert(k.clone(), v.to_json()); }
        let mut probes = Map::new();
        for (k, v) in &self.probes { probes.insert(k.clone(), v.to_json()); }
        json!({ "residents": self.residents, "restarted": restarted, "probes": probes, "drift": self.drift })
    }
}

pub(crate) trait LiveOps {
    fn current_pid(&self) -> u32;
    fn main_pid(&self, unit: &str, cfg: &LiveSettings) -> (u32, Option<String>);
    fn proc_of(&self, pid: u32) -> Option<Seen>;
    fn started_s_ago(&self, pid: u32) -> Option<f64>;
    fn restart_unit(&self, unit: &str, cfg: &LiveSettings) -> RestartOutcome;
    fn probe_url(&self, url: &str, wait: Duration, retry: Duration, answered: bool) -> ProbeResult;
    fn drift_line(&self, root: &Path, head: &str, legacy_release_root: Option<&str>, running: &str) -> String;
}

struct SystemOps;

impl LiveOps for SystemOps {
    fn current_pid(&self) -> u32 { std::process::id() }
    fn main_pid(&self, unit: &str, cfg: &LiveSettings) -> (u32, Option<String>) {
        main_pid_sys(unit, &cfg.systemctl, crate::safe_duration_secs(cfg.restart_timeout_s))
    }
    fn proc_of(&self, pid: u32) -> Option<Seen> { read_proc(Path::new("/proc"), pid) }
    fn started_s_ago(&self, pid: u32) -> Option<f64> { started_s_ago(Path::new("/proc"), pid, CLK_TCK_HZ) }
    fn restart_unit(&self, unit: &str, cfg: &LiveSettings) -> RestartOutcome {
        if !valid_unit_name(unit) {
            return RestartOutcome::Error(format!("ValueError: invalid unit name {unit:?}"));
        }
        let mut cmd = Command::new(&cfg.systemctl);
        cmd.args(["--user", "restart", "--", unit]);
        match bounded(&mut cmd, None, crate::safe_duration_secs(cfg.restart_timeout_s)) {
            Ok(done) if done.finished() => RestartOutcome::Code(done.code().unwrap_or(1)),
            Ok(_) => RestartOutcome::Error("TimeoutExpired: restart timed out".into()),
            Err(err) => RestartOutcome::Error(format!("OSError: {err}")),
        }
    }
    fn probe_url(&self, url: &str, wait: Duration, retry: Duration, answered: bool) -> ProbeResult {
        probe(url, wait, retry, answered)
    }
    fn drift_line(&self, root: &Path, head: &str, legacy_release_root: Option<&str>, running: &str) -> String {
        drift(root, head, legacy_release_root, running)
    }
}

fn strip_deleted(link: String) -> String {
    link.strip_suffix(DELETED).map(str::to_owned).unwrap_or(link)
}

pub(crate) fn read_proc(proc_root: &Path, pid: u32) -> Option<Seen> {
    let base = proc_root.join(pid.to_string());
    let cwd = std::fs::read_link(base.join("cwd")).ok()?.to_string_lossy().into_owned();
    let (raw_cmd, _) = read_no_follow(&base.join("cmdline"), 1024 * 1024, false).ok()?;
    let words = raw_cmd.split(|&b| b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
    let exe = std::fs::read_link(base.join("exe")).ok().map(|p| strip_deleted(p.to_string_lossy().into_owned()));
    Some(Seen { cwd: strip_deleted(cwd), exe, words })
}

pub(crate) fn started_s_ago(proc_root: &Path, pid: u32, clk_tck: f64) -> Option<f64> {
    if !clk_tck.is_finite() || clk_tck <= 0.0 { return None; }
    let (stat_raw, _) = read_no_follow(&proc_root.join(pid.to_string()).join("stat"), 65_536, false).ok()?;
    let (up_raw, _) = read_no_follow(&proc_root.join("uptime"), 4_096, false).ok()?;
    let stat = String::from_utf8_lossy(&stat_raw);
    let (_, after) = stat.rsplit_once(')')?;
    let start_ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let up_text = String::from_utf8_lossy(&up_raw);
    let uptime: f64 = up_text.split_whitespace().next()?.parse().ok()?;
    if !uptime.is_finite() { return None; }
    Some((uptime - (start_ticks as f64 / clk_tck)).max(0.0))
}

fn unit_base(unit: &str) -> &str {
    unit.strip_suffix(".service").unwrap_or(unit)
}

fn valid_unit_name(unit: &str) -> bool {
    !unit.is_empty() && !unit.starts_with('-') && !unit.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn main_pid_sys(unit: &str, systemctl: &str, timeout: Duration) -> (u32, Option<String>) {
    if !valid_unit_name(unit) {
        return (0, Some(format!("UNKNOWN: invalid unit name {unit:?}")));
    }
    let mut cmd = Command::new(systemctl);
    cmd.args(["--user", "show", "-p", "MainPID", "--value", "--", unit]);
    let done = match bounded(&mut cmd, None, timeout) {
        Ok(d) if d.finished() => d,
        Ok(_) => return (0, Some(format!("UNKNOWN: {systemctl} did not answer: timed out"))),
        Err(err) => return (0, Some(format!("UNKNOWN: {systemctl} did not answer: {err}"))),
    };
    if !done.ok() {
        let stderr = done.err_text();
        let brief: String = stderr.trim().chars().take(160).collect();
        return (0, Some(format!("UNKNOWN: {systemctl} exited {}: {brief}", done.code().unwrap_or(1))));
    }
    let out = done.out_text();
    let trimmed = out.trim();
    if trimmed.is_empty() { return (0, Some("not running".into())); }
    match trimmed.parse::<u32>() {
        Ok(0) => (0, Some("not running".into())),
        Ok(pid) => (pid, None),
        Err(_) => {
            let brief: String = trimmed.chars().take(40).collect();
            (0, Some(format!("UNKNOWN: {systemctl} answered '{brief}' for its MainPID")))
        }
    }
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn parse_release(text: &str) -> Option<(String, String)> {
    const MARK: &str = "/releases/";
    for tok in text.split_whitespace() {
        let Some(slash) = tok.find('/') else { continue };
        let from = &tok[slash..];
        let mut off = 0;
        while let Some(rel) = from[off..].find(MARK) {
            let pos = off + rel;
            let after = &from[pos + MARK.len()..];
            if pos > 0 && after.len() >= 40 && after.is_char_boundary(40) && is_hex40(&after[..40]) && (after.len() == 40 || after.as_bytes()[40] == b'/') {
                return Some((from[..pos].to_owned(), after[..40].to_owned()));
            }
            off = pos + 1;
        }
    }
    None
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn realpath_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) { return c; }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        if let Ok(mut c) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() { c.push(part); }
            return normalize_lexical(&c);
        }
        cur = parent;
    }
    normalize_lexical(path)
}

pub(crate) fn runs_checkout(seen: &Seen, checkout: &Path) -> (bool, Option<String>) {
    let checkout_real = realpath_best_effort(checkout);
    for path in [seen.exe.as_deref(), Some(seen.cwd.as_str())].into_iter().flatten() {
        if !path.is_empty() && parse_release(path).is_none() {
            let real = realpath_best_effort(Path::new(path));
            if real == checkout_real || real.starts_with(&checkout_real) {
                return (true, None);
            }
        }
    }
    let blind = if seen.exe.is_some() { None } else { Some("UNKNOWN: its exe could not be read; decided on its working directory alone".into()) };
    (false, blind)
}

pub(crate) fn running_release(seen: &Seen) -> Option<(String, String)> {
    seen.exe.as_deref().and_then(parse_release)
        .or_else(|| parse_release(&seen.cwd))
        .or_else(|| seen.words.iter().find_map(|w| parse_release(w)))
}

fn valid_http_token(s: &str) -> bool {
    !s.is_empty() && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url.strip_prefix("http://").ok_or_else(|| format!("ValueError: unsupported url {url}"))?;
    let (hostport, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => (rest, "/") };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| format!("ValueError: invalid port in {url}"))?),
        None => (hostport, 80),
    };
    if !valid_http_token(host) { return Err(format!("ValueError: invalid host in {url:?}")); }
    if !path.starts_with('/') || !valid_http_token(path) {
        return Err(format!("ValueError: invalid path in {url:?}"));
    }
    Ok((host.to_owned(), port, path.to_owned()))
}

fn http_get_status(host: &str, port: u16, path: &str, timeout: Duration) -> Result<u16, String> {
    if !valid_http_token(host) { return Err("ValueError: invalid HTTP host".to_owned()); }
    if !path.starts_with('/') || !valid_http_token(path) {
        return Err("ValueError: invalid HTTP path".to_owned());
    }
    let addr = (host, port).to_socket_addrs().map_err(|e| format!("OSError: {e}"))?.next()
        .ok_or_else(|| "OSError: could not resolve host".to_owned())?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("OSError: {e}"))?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| format!("OSError: {e}"))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("OSError: {e}"))?;

    // The probe needs the status, not the response body or EOF. Keep both the read time and bytes bounded.
    let started = Instant::now();
    let mut buf = [0; 4096];
    let mut used = 0;
    while used < buf.len() {
        let left = timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err("OSError: timed out reading HTTP status".into());
        }
        stream.set_read_timeout(Some(left)).map_err(|e| format!("OSError: {e}"))?;
        let n = match stream.read(&mut buf[used..]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("OSError: {e}")),
        };
        if n == 0 { break; }
        if let Some(end) = buf[used..used + n].iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&buf[..used + end]);
            let mut parts = line.split_ascii_whitespace();
            if matches!(parts.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
                if let Some(code) = parts.next().filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit())) {
                    if let Ok(code @ 100..=599) = code.parse::<u16>() {
                        return Ok(code);
                    }
                }
            }
            return Err("ValueError: bad HTTP status line".into());
        }
        used += n;
    }
    Err("ValueError: incomplete or oversized HTTP status line".into())
}

pub(crate) fn probe(url: &str, wait: Duration, retry: Duration, answered: bool) -> ProbeResult {
    let (host, port, path) = match parse_http_url(url) {
        Ok(v) => v,
        Err(e) => return ProbeResult::Error(e),
    };
    let max_dur = Duration::from_secs(crate::MAX_SAFE_SECS);
    let wait = wait.min(max_dur);
    let retry = retry.clamp(Duration::from_millis(1), max_dur);
    let cap = PROBE_ATTEMPT_CAP;
    let floor = retry.min(wait.max(Duration::from_millis(1))).min(cap);
    let deadline = Instant::now().checked_add(wait);
    loop {
        let rem = deadline.map_or(wait, |d| d.saturating_duration_since(Instant::now()));
        let timeout = rem.min(wait).clamp(floor, cap);
        let last = match http_get_status(&host, port, &path, timeout) {
            Ok(code) if answered || (200..300).contains(&code) => return ProbeResult::Status(code),
            Ok(code) => ProbeResult::Status(code),
            Err(err) => ProbeResult::Error(err),
        };
        if deadline.is_none_or(|d| Instant::now().checked_add(retry).is_none_or(|next| next >= d)) {
            return last;
        }
        std::thread::sleep(retry);
    }
}

fn valid_git_rev(rev: &str) -> bool {
    !rev.is_empty()
        && !rev.starts_with('-')
        && !rev.contains("..")
        && !rev.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

pub(crate) fn drift(root: &Path, head: &str, legacy_release_root: Option<&str>, running: &str) -> String {
    let selected = legacy_release_root
        .and_then(|r| std::fs::canonicalize(Path::new(r).join(FRONT)).ok())
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|s| is_hex40(s));
    let mut parts = vec![format!("the console runs release {}", super::git::short(running))];
    if let Some(sel) = selected {
        if sel != running {
            parts.push(format!("DRIFT: its door selects {}; restart it (fab release door restart-residents)", super::git::short(&sel)));
        } else {
            parts.push("the release its door selects".into());
        }
    }
    if !valid_git_rev(running) || !valid_git_rev(head) {
        parts.push(format!("this land's {} cannot be compared (invalid revision)", super::git::short(head)));
        return parts.join("; ");
    }
    let mut anc = Command::new("git");
    anc.args(QUIET_GIT).arg("-C").arg(root).args(["merge-base", "--is-ancestor", "--end-of-options", running, head]);
    match bounded(&mut anc, None, DRIFT_GIT_TIMEOUT).ok().and_then(|d| d.code()) {
        Some(0) => {
            let mut rev = Command::new("git");
            rev.args(QUIET_GIT).arg("-C").arg(root).args(["rev-list", "--count", "--end-of-options", &format!("{running}..{head}")]);
            let count = bounded(&mut rev, None, DRIFT_GIT_TIMEOUT).ok().filter(|d| d.ok())
                .map(|d| d.out_text().trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into());
            parts.push(format!("this land's {} is {count} commit(s) past it, live at the next release flip", super::git::short(head)));
        }
        Some(1) => {
            parts.push(format!("this land's {} is not based on it", super::git::short(head)));
        }
        _ => {
            parts.push("a commit this repository does not hold".into());
        }
    }
    parts.join("; ")
}

pub(crate) fn after_land_with(ops: &dyn LiveOps, root: &Path, head: &str, cfg: &LiveSettings, say: &mut dyn FnMut(String)) -> LiveReport {
    let mut live = LiveReport::default();
    let checkout = realpath_best_effort(root);
    let (mut running, mut restarted, mut youngest) = (false, false, None::<f64>);
    for unit in &cfg.residents {
        let (pid, why) = ops.main_pid(unit, cfg);
        let seen = if pid != 0 { ops.proc_of(pid) } else { None };
        let Some(seen) = seen else {
            live.residents.insert(unit.clone(), why.unwrap_or_else(|| format!("UNKNOWN: pid {pid} is gone")));
            continue;
        };
        running = true;
        if let Some(age) = ops.started_s_ago(pid) {
            youngest = Some(youngest.map_or(age, |y| y.min(age)));
        }
        // A unit alias can name the front that is answering this very request.
        let report_only = pid == ops.current_pid() || unit_base(unit) == unit_base(&cfg.current_front_unit);
        let (checkout_backed, blind) = runs_checkout(&seen, &checkout);
        if checkout_backed {
            if report_only {
                let status = "runs this checkout; not restarted by live-probe";
                live.residents.insert(unit.clone(), status.into());
                say(format!("live: {unit}: {status}"));
                continue;
            }
            live.residents.insert(unit.clone(), "runs this checkout".into());
            let res = ops.restart_unit(unit, cfg);
            restarted = restarted || res.is_ok();
            say(format!("live: restart {unit}: {}", res.summary()));
            live.restarted.insert(unit.clone(), res);
            continue;
        }
        let rel = running_release(&seen);
        let runs = match &rel {
            Some((_, sha)) => format!("runs release {}", super::git::short(sha)),
            None => "runs neither this checkout nor a release".into(),
        };
        let status = match blind { Some(b) => format!("{b}; {runs}"), None => runs };
        live.residents.insert(unit.clone(), status);
        if let Some((rel_root, sha)) = rel {
            let legacy_release_root = (!report_only).then_some(rel_root.as_str());
            let line = ops.drift_line(root, head, legacy_release_root, &sha);
            say(format!("live: {unit}: {line}"));
            live.drift.push(line);
        } else {
            say(format!("live: {unit} runs neither this checkout nor a door release; nothing to restart"));
        }
    }
    for (unit, why) in &live.residents {
        if why.starts_with("UNKNOWN") || why.starts_with("not running") {
            say(format!("live: {unit}: {why}"));
        }
    }
    if !running { return live; }
    let mut wait_s = if restarted { cfg.probe_wait_s } else { cfg.probe_retry_s };
    let settling = !restarted && youngest.is_some_and(|y| y < cfg.settle_s);
    if let Some(y) = youngest.filter(|_| settling) {
        wait_s = wait_s.max(cfg.settle_s - y);
        say(format!(
            "live: the console started {}s ago, inside {SETTLE_KEY} ({}s): a probe it cannot answer yet is asked again until it settles, up to {}s; any status it answers stands",
            y as i64, cfg.settle_s as i64, wait_s as i64
        ));
    }
    for path in &cfg.probe_paths {
        let url = format!("http://127.0.0.1:{}{path}", cfg.port);
        let res = ops.probe_url(&url, crate::safe_duration_secs(wait_s), crate::safe_duration_secs(cfg.probe_retry_s), settling);
        say(format!("live: probe {path}: {}", res.summary()));
        live.probes.insert(path.clone(), res);
    }
    live
}

pub fn after_land(root: &Path, head: &str, fleet_home: &Path, fab_home: &Path, say: &mut dyn FnMut(String)) -> LiveReport {
    let cfg = LiveSettings::load(fleet_home, fab_home);
    after_land_with(&SystemOps, root, head, &cfg, say)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::TcpListener;

    const RESIDENT_PID: u32 = 4242;

    struct FakeOps {
        seen: Option<Seen>,
        started: Option<f64>,
        current_pid: u32,
        restarts: RefCell<Vec<String>>,
        probes: RefCell<Vec<(String, f64, f64, bool)>>,
        drift_legacy_roots: RefCell<Vec<Option<String>>>,
    }

    impl FakeOps {
        fn new(seen: Option<Seen>, started: Option<f64>) -> Self {
            Self { seen, started, current_pid: 1234, restarts: RefCell::default(),
                probes: RefCell::default(), drift_legacy_roots: RefCell::default() }
        }
    }

    impl LiveOps for FakeOps {
        fn current_pid(&self) -> u32 { self.current_pid }
        fn main_pid(&self, _unit: &str, _cfg: &LiveSettings) -> (u32, Option<String>) { (RESIDENT_PID, None) }
        fn proc_of(&self, _pid: u32) -> Option<Seen> { self.seen.clone() }
        fn started_s_ago(&self, _pid: u32) -> Option<f64> { self.started }
        fn restart_unit(&self, unit: &str, _cfg: &LiveSettings) -> RestartOutcome {
            self.restarts.borrow_mut().push(unit.to_owned());
            RestartOutcome::Code(0)
        }
        fn probe_url(&self, url: &str, wait: Duration, retry: Duration, answered: bool) -> ProbeResult {
            self.probes.borrow_mut().push((url.to_owned(), wait.as_secs_f64(), retry.as_secs_f64(), answered));
            ProbeResult::Status(200)
        }
        fn drift_line(&self, _root: &Path, head: &str, legacy_release_root: Option<&str>, running: &str) -> String {
            self.drift_legacy_roots.borrow_mut().push(legacy_release_root.map(str::to_owned));
            format!("the console runs release {}; this land's {} is 1 commit(s) past it, live at the next release flip", &running[..12], &head[..12])
        }
    }

    fn mk_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, String) {
        let base = std::env::temp_dir().join(format!("fleet-live-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let checkout = base.join("checkout");
        let sha = "a".repeat(40);
        let release = base.join("artifacts").join("releases").join(&sha);
        std::fs::create_dir_all(checkout.join("land")).unwrap();
        std::fs::create_dir_all(release.join("bin")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        (base.clone(), base.join("checkout"), base.join("artifacts/releases").join(&sha), sha)
    }

    fn base_cfg() -> LiveSettings {
        LiveSettings {
            residents: vec!["legacy-resident.service".into()],
            port: 1,
            probe_paths: vec![],
            probe_wait_s: 0.01,
            probe_retry_s: 0.01,
            restart_timeout_s: 5.0,
            ..LiveSettings::default()
        }
    }

    fn write_overrides(home: &Path, settings: Value) {
        let global = home.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), settings.to_string()).unwrap();
    }

    #[test]
    fn resident_defaults_follow_the_fleet_catalog_and_honor_overrides() {
        // Fleet still owns the resident's identity, not the list of fronts to probe.
        let (base, _, _, _) = mk_fixture("resident-identity");
        let fleet = base.join("fleet");
        let fab = base.join("fab");
        let catalog = Catalog::shipped_fleet();
        let default = catalog.default_of(CURRENT_FRONT_UNIT_KEY).unwrap().as_str().unwrap();
        write_overrides(&fab, json!({ "release.follow.front_unit": "wrong-home.service" }));
        assert_eq!(LiveSettings::load(&fleet, &fab).current_front_unit, default);
        write_overrides(&fleet, json!({ "release.follow.front_unit": "node-a.service" }));
        assert_eq!(LiveSettings::load(&fleet, &fab).current_front_unit, "node-a.service");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn front_units_follow_the_fab_catalog_and_honor_overrides() {
        let (base, _, _, _) = mk_fixture("resident-settings");
        let fleet = base.join("fleet");
        let fab = base.join("fab");
        write_overrides(&fleet, json!({ "console.residents": ["legacy.service"], "land.run.front_units": ["wrong-home"] }));
        let catalog = Catalog::shipped_fab();
        let shipped = to_serde(catalog.default_of(FRONTS_KEY).unwrap());
        assert_eq!(json!(LiveSettings::load(&fleet, &fab).residents), shipped);

        for (settings, expected) in [
            (json!({ "land.run.front_units": ["explicit.service"] }), json!(["explicit.service"])),
            (json!({ "land.run.front_units": [] }), json!([])),
            (json!({ "land.run.front_units": ["invalid", 42] }), shipped.clone()),
            (json!({
                "land.run.front_units": ["expired"],
                "_settings_until": { "land.run.front_units": { "value": ["expired"], "until": 1 } },
            }), shipped),
            (json!({
                "land.run.front_units": ["expired"],
                "_settings_until": { "land.run.front_units": {
                    "value": ["expired"], "until": 1, "prior_present": true, "prior": ["prior"],
                } },
            }), json!(["prior"])),
        ] {
            write_overrides(&fab, settings);
            assert_eq!(json!(LiveSettings::load(&fleet, &fab).residents), expected);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn checkout_backed_current_front_and_self_alias_are_reported_and_probed_without_restart() {
        let (base, checkout, _, _) = mk_fixture("current-checkout");
        let fleet = base.join("fleet");
        let fab = base.join("fab");
        for (resident, front_override, is_self) in [
            ("fleet-fleetd-current", None, false),
            ("custom-front.service", Some("custom-front"), false),
            ("front-alias.service", None, true),
        ] {
            write_overrides(&fab, json!({
                "land.run.front_units": [resident],
                "land.run.probe_paths": ["/configured"],
                "release.follow.front_unit": "not-the-fleet-front.service",
            }));
            let mut overrides = json!({});
            if let Some(unit) = front_override {
                overrides["release.follow.front_unit"] = json!(unit);
            }
            write_overrides(&fleet, overrides);
            let cfg = LiveSettings::load(&fleet, &fab);
            // Exercise both independent checkout signals: cwd for the renamed unit, exe otherwise.
            let (cwd, exe) = if front_override.is_some() {
                (checkout.join("land"), PathBuf::from("/bin/fleetd"))
            } else {
                (base.clone(), checkout.join("bin/fleetd"))
            };
            let seen = Seen { cwd: cwd.display().to_string(), exe: Some(exe.display().to_string()), words: vec![] };
            let mut ops = FakeOps::new(Some(seen), None);
            if is_self { ops.current_pid = RESIDENT_PID; }
            let mut said = Vec::new();
            let row = after_land_with(&ops, &checkout, &"b".repeat(40), &cfg, &mut |s| said.push(s));
            let status = "runs this checkout; not restarted by live-probe";
            assert_eq!(row.residents[resident], status);
            assert!(said.contains(&format!("live: {resident}: {status}")));
            assert!(row.restarted.is_empty());
            assert!(ops.restarts.borrow().is_empty());
            assert_eq!(row.probes.get("/configured"), Some(&ProbeResult::Status(200)));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_current_release_reports_running_sha_and_ancestry_without_the_legacy_selector() {
        let (base, checkout, release, sha) = mk_fixture("current-release");
        let mut cfg = base_cfg();
        cfg.residents = vec![cfg.current_front_unit.clone()];
        let seen = Seen { cwd: release.display().to_string(), exe: Some("/bin/fleetd".into()), words: vec![] };
        let ops = FakeOps::new(Some(seen), None);
        let row = after_land_with(&ops, &checkout, &"b".repeat(40), &cfg, &mut |_| {});
        assert_eq!(*ops.drift_legacy_roots.borrow(), vec![None]);
        assert_eq!(row.residents[&cfg.current_front_unit], format!("runs release {}", &sha[..12]));
        assert_eq!(row.drift.len(), 1);
        assert!(row.drift[0].contains("1 commit(s) past it"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_release_resident_handed_the_checkout_as_an_argument_does_not_restart() {
        let (base, checkout, release, sha) = mk_fixture("arg-not-code");
        let seen = Seen {
            cwd: release.to_string_lossy().into_owned(),
            exe: Some("/usr/bin/python3.14".into()),
            words: vec!["python3.14".into(), "-S".into(), release.join("bin/fleetd").to_string_lossy().into_owned(),
                        "--registry-binding-home".into(), checkout.to_string_lossy().into_owned()],
        };
        let ops = FakeOps::new(Some(seen), None);
        let mut said = Vec::new();
        let row = after_land_with(&ops, &checkout, &"b".repeat(40), &base_cfg(), &mut |s| said.push(s));
        assert!(row.restarted.is_empty());
        assert!(ops.restarts.borrow().is_empty());
        assert_eq!(row.residents["legacy-resident.service"], format!("runs release {}", &sha[..12]));
        assert_eq!(*ops.drift_legacy_roots.borrow(), vec![Some(base.join("artifacts").display().to_string())]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_resident_whose_exe_or_cwd_is_under_checkout_restarts_but_nested_release_does_not() {
        let (base, checkout, _, sha) = mk_fixture("nested-rel");
        let nested = checkout.join("releases").join(&sha);
        std::fs::create_dir_all(nested.join("bin")).unwrap();
        let seen_nested = Seen {
            cwd: nested.to_string_lossy().into_owned(),
            exe: Some(nested.join("bin/python3.14").to_string_lossy().into_owned()),
            words: vec![],
        };
        assert_eq!(runs_checkout(&seen_nested, &checkout), (false, None));
        let seen_cwd = Seen { cwd: checkout.join("land").to_string_lossy().into_owned(), exe: Some("/usr/bin/python3.14".into()), words: vec![] };
        let ops = FakeOps::new(Some(seen_cwd), None);
        let mut said = Vec::new();
        let row = after_land_with(&ops, &checkout, &"b".repeat(40), &base_cfg(), &mut |s| said.push(s));
        assert_eq!(row.restarted.get("legacy-resident.service"), Some(&RestartOutcome::Code(0)));
        assert_eq!(row.residents["legacy-resident.service"], "runs this checkout");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unreadable_exe_outside_checkout_falls_back_to_cwd_and_says_unknown() {
        let (base, checkout, release, sha) = mk_fixture("unreadable-exe");
        let seen = Seen { cwd: release.to_string_lossy().into_owned(), exe: None, words: vec![] };
        let (restart, why) = runs_checkout(&seen, &checkout);
        assert!(!restart);
        assert!(why.as_deref().is_some_and(|w| w.starts_with("UNKNOWN")));
        let ops = FakeOps::new(Some(seen), None);
        let mut said = Vec::new();
        let row = after_land_with(&ops, &checkout, &"b".repeat(40), &base_cfg(), &mut |s| said.push(s));
        assert!(row.restarted.is_empty());
        assert_eq!(row.residents["legacy-resident.service"], format!("{}; runs release {}", why.unwrap(), &sha[..12]));
        assert!(said.iter().any(|l| l.contains("UNKNOWN: its exe could not be read")), "{said:#?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_proc_handles_deleted_suffix_and_started_s_ago_parses_stat_and_uptime() {
        let base = std::env::temp_dir().join(format!("fleet-live-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let pid_dir = base.join("42");
        std::fs::create_dir_all(&pid_dir).unwrap();
        std::os::unix::fs::symlink("/gone (deleted)", pid_dir.join("cwd")).unwrap();
        std::os::unix::fs::symlink("/rel/bin/python (deleted)", pid_dir.join("exe")).unwrap();
        std::fs::write(pid_dir.join("cmdline"), b"python3.14\0-S\0").unwrap();
        // Field 0 after `)` is state (`S`); 18 more fields (1..=18) precede starttime at index 19:
        let fields: Vec<&str> = (0..18).map(|_| "0").chain(std::iter::once("10000")).collect();
        std::fs::write(pid_dir.join("stat"), format!("42 (fleetd front) S {}\n", fields.join(" "))).unwrap();
        std::fs::write(base.join("uptime"), "400.50 100.00\n").unwrap();
        let seen = read_proc(&base, 42).expect("proc read");
        assert_eq!(seen.cwd, "/gone");
        assert_eq!(seen.exe.as_deref(), Some("/rel/bin/python"));
        assert_eq!(seen.words, vec!["python3.14", "-S"]);
        let ago = started_s_ago(&base, 42, 100.0).expect("started_s_ago");
        assert!((ago - 300.5).abs() < 1e-6, "got {ago}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_console_inside_its_settle_is_asked_until_it_settles() {
        let (base, checkout, release, _) = mk_fixture("settle-wait");
        let seen = Seen { cwd: release.to_string_lossy().into_owned(), exe: Some(release.join("bin/fleetd").to_string_lossy().into_owned()), words: vec![] };
        let mut cfg = base_cfg();
        cfg.probe_paths = vec!["/".into()];
        cfg.probe_retry_s = 1.0;
        cfg.probe_wait_s = 60.0;
        let ops = FakeOps::new(Some(seen), Some(300.0));
        let mut said = Vec::new();
        after_land_with(&ops, &checkout, &"b".repeat(40), &cfg, &mut |s| said.push(s));
        let probes = ops.probes.borrow();
        assert_eq!(probes.len(), 1);
        assert!((probes[0].1 - 120.0).abs() < 1e-6 && (probes[0].2 - 1.0).abs() < 1e-6 && probes[0].3, "got {probes:?}");
        assert!(said.iter().any(|l| l.contains("inside consolefollow.settle_s (420s)")), "{said:#?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_settled_console_is_asked_once_as_before() {
        let (base, checkout, release, _) = mk_fixture("settled-once");
        let seen = Seen { cwd: release.to_string_lossy().into_owned(), exe: Some(release.join("bin/fleetd").to_string_lossy().into_owned()), words: vec![] };
        let mut cfg = base_cfg();
        cfg.probe_paths = vec!["/".into()];
        cfg.probe_retry_s = 1.0;
        cfg.probe_wait_s = 60.0;
        for started in [Some(1200.0), None] {
            let ops = FakeOps::new(Some(seen.clone()), started);
            let mut said = Vec::new();
            after_land_with(&ops, &checkout, &"b".repeat(40), &cfg, &mut |s| said.push(s));
            let probes = ops.probes.borrow();
            assert_eq!(probes.len(), 1);
            assert!((probes[0].1 - 1.0).abs() < 1e-6 && (probes[0].2 - 1.0).abs() < 1e-6 && !probes[0].3, "got {probes:?}");
            assert!(!said.iter().any(|l| l.contains("settle")), "{said:#?}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_settling_console_that_answers_a_status_is_not_waited_on() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done, client_returned) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            assert!(stream.read(&mut buf).unwrap() > 0);
            stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\n").unwrap();
            // This normal response sends the body later. The client must not need it for the answer.
            client_returned.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let url = format!("http://127.0.0.1:{port}/health");
        let got = probe(&url, Duration::from_secs(1), Duration::from_secs(1), true);
        let _ = done.send(());
        handle.join().unwrap();
        assert_eq!(got, ProbeResult::Status(500));
    }

    #[test]
    fn prior_dbcc38594326_front_units_and_foreign_commit_drift() {
        let (base, _, _, _) = mk_fixture("dbcc3859-front-units");
        let fleet = base.join("fleet");
        let fab = base.join("fab");
        assert_eq!(LiveSettings::load(&fleet, &fab).residents, vec!["fleet-fleetd-current".to_owned()]);
        // The incident watch's units must never supply the land report's front list.
        write_overrides(&fleet, json!({ "console.residents": ["sample-other-resident"] }));
        assert_eq!(LiveSettings::load(&fleet, &fab).residents, vec!["fleet-fleetd-current"]);
        write_overrides(&fab, json!({ "land.run.front_units": ["custom-current-front"] }));
        assert_eq!(LiveSettings::load(&fleet, &fab).residents, vec!["custom-current-front".to_owned()]);

        // Foreign commit SHA not present in this repository reports "a commit this repository does not hold".
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-qm", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        let foreign = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let line = drift(&repo, &head, None, foreign);
        assert!(line.contains("a commit this repository does not hold"), "foreign SHA must not say 'not based on it': {line}");
        assert!(!line.contains("is not based on it"), "{line}");
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct StubOps;

    impl LiveOps for StubOps {
        fn current_pid(&self) -> u32 { 1234 }
        fn main_pid(&self, _unit: &str, _cfg: &LiveSettings) -> (u32, Option<String>) {
            (4242, None)
        }
        fn proc_of(&self, _pid: u32) -> Option<Seen> {
            Some(Seen { cwd: "/nonexistent".into(), exe: Some("/bin/true".into()), words: Vec::new() })
        }
        fn started_s_ago(&self, _pid: u32) -> Option<f64> {
            Some(10.0)
        }
        fn restart_unit(&self, _unit: &str, _cfg: &LiveSettings) -> RestartOutcome {
            RestartOutcome::Code(0)
        }
        fn probe_url(&self, _url: &str, _wait: Duration, _retry: Duration, _answered: bool) -> ProbeResult {
            ProbeResult::Status(200)
        }
        fn drift_line(&self, _root: &Path, _head: &str, _legacy_release_root: Option<&str>, _running: &str) -> String {
            String::new()
        }
    }

    #[test]
    fn drift_and_parse_release_handle_multibyte_utf8_without_panicking() {
        let non_ascii_40 = format!("/srv/releases/{}é", "a".repeat(39));
        assert_eq!(parse_release(&non_ascii_40), None);
        let line = drift(Path::new("/nonexistent"), "aaaaaaaaaaaé", None, "bbbbbbbbbbbé");
        assert!(line.contains("bbbbbbbbbbbé"), "got {line}");
        assert!(line.contains("a commit this repository does not hold"), "got {line}");
        assert_eq!(crate::land::git::short("aaaaaaaaaaaé"), "aaaaaaaaaaaé");
    }

    #[test]
    fn drift_rejects_leading_dash_git_option_injection() {
        let dir = std::env::temp_dir().join(format!("fleet-live-optinj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run_git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("f"), "1\n").unwrap();
        run_git(&["add", "f"]);
        run_git(&["commit", "-qm", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        let line_running = drift(&dir, &head, None, "--help");
        let line_head = drift(&dir, "--help", None, &head);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(line_running.contains("invalid revision"), "got {line_running}");
        assert!(line_head.contains("invalid revision"), "got {line_head}");
    }

    #[test]
    fn probe_rejects_crlf_and_whitespace_http_injection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let saw_req = Arc::new(AtomicBool::new(false));
        let saw_bg = Arc::clone(&saw_req);
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(mut stream) = conn {
                    saw_bg.store(true, Ordering::Relaxed);
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        });
        for bad_path in [
            "/health HTTP/1.1\r\nX-Injected: 1\r\n\r\nGET /admin",
            "/health\r\nHost: evil",
            "/health\nX-Injected: 1",
        ] {
            let url = format!("http://127.0.0.1:{port}{bad_path}");
            let got = probe(&url, Duration::from_secs(1), Duration::from_millis(20), true);
            assert!(matches!(got, ProbeResult::Error(_)), "must reject {bad_path:?}, got {got:?}");
        }
        assert!(http_get_status("127.0.0.1", port, "/health\r\nX-Injected: 1", Duration::from_secs(1)).is_err());
        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = handle.join();
        assert!(!saw_req.load(Ordering::Relaxed), "injected probe must never send TCP request");
    }

    #[test]
    fn probe_does_not_panic_on_max_duration_overflow() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(mut stream) = conn {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        });
        let url = format!("http://127.0.0.1:{port}/health");
        let got_wait = probe(&url, Duration::MAX, Duration::from_millis(50), true);
        // The wait also bounds socket I/O. Give the responder the same budget as the settling-console
        // test, not a 10 ms scheduling deadline. MAX still forces the retry check on the first 500.
        let got_retry = probe(&url, Duration::from_secs(1), Duration::MAX, false);
        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = handle.join();
        assert_eq!(got_wait, ProbeResult::Status(500));
        assert_eq!(got_retry, ProbeResult::Status(500));
    }

    #[test]
    fn after_land_with_does_not_panic_on_non_finite_live_settings() {
        let cfg = LiveSettings {
            residents: vec!["legacy-resident.service".into()],
            port: 1,
            probe_paths: vec!["/health".into()],
            probe_wait_s: f64::INFINITY,
            probe_retry_s: f64::NAN,
            restart_timeout_s: f64::INFINITY,
            settle_s: 1e30,
            ..LiveSettings::default()
        };
        let mut said = Vec::new();
        let row = after_land_with(&StubOps, Path::new("/nonexistent"), &"b".repeat(40), &cfg, &mut |s| said.push(s));
        assert_eq!(row.probes.get("/health"), Some(&ProbeResult::Status(200)));
    }

    #[test]
    fn drift_reports_ancestor_count_and_non_ancestor_lineage() {
        let dir = std::env::temp_dir().join(format!("fleet-live-drift-lineage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run_git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("f"), "1\n").unwrap();
        run_git(&["add", "f"]);
        run_git(&["commit", "-qm", "base"]);
        let base = run_git(&["rev-parse", "HEAD"]);
        std::fs::write(dir.join("f"), "2\n").unwrap();
        run_git(&["add", "f"]);
        run_git(&["commit", "-qm", "next"]);
        let next = run_git(&["rev-parse", "HEAD"]);
        run_git(&["checkout", "-q", "--orphan", "other"]);
        std::fs::write(dir.join("f"), "other\n").unwrap();
        run_git(&["add", "f"]);
        run_git(&["commit", "-qm", "unrelated"]);
        let unrelated = run_git(&["rev-parse", "HEAD"]);

        let ahead = drift(&dir, &next, None, &base);
        assert!(
            ahead.contains("is 1 commit(s) past it, live at the next release flip"),
            "ancestor drift line wrong: {ahead}"
        );
        let diverged = drift(&dir, &unrelated, None, &base);
        assert!(
            diverged.contains(&format!("this land's {} is not based on it", &unrelated[..12])),
            "non-ancestor drift line wrong: {diverged}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
