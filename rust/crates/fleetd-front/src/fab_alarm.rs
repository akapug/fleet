//! `fleetd fab-alarm --kind queue [--settings PATH] [--dry-run]`: the fab queue alarm, a one-shot site reader over the fab client's `capacity --json`, `status --json --limit 0` and `job get`, paging a chat room through `fleet chat post`.
//!
//! The judgement the Python asked of `fleetd fab-eval stack` (the queue age and its reading) is the same function here,
//! called in process (crate::fab_eval::eval_stack). The overflow kind is not ported: no unit runs it, and the routing page
//! it judged is `fleet utilization run` (the fab-utilization timer, crate::utilization).
//!
//! Exit: 0 clear, 1 a measured alarm (or a page held on churn), 2 UNKNOWN or an undelivered page.

#[path = "fab_alarm_defaults.rs"]
mod defaults;

use defaults::{FAB_CLIENT_ENV, FLEET_CLI_ENV, CURRENT_RELEASE_ENV, NODE_ASLEEP_DEFAULT, PUSH_KEY_FILE_ENV};
use fleetd_infra::json::{py_repr, py_str};
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::shell::quote as shquote;
use fleetd_infra::text::repr as repr_str;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const USAGE: &str = "usage: fleetd fab-alarm --kind queue [--settings PATH] [--dry-run]
  One pass of the fab queue alarm (fab-queue-alarm-native timer): reads the fab client, pages the settings' room
  through fleet chat post, keeps its receipts in the settings' state_file. --dry-run reads only: no state, no post.
  exit 0 clear (or some nodes' probes UNKNOWN, named in the answer), 1 alarm, 2 UNKNOWN or undelivered";

/// The page heading and the stderr name the Python used: a reader that greps either keeps reading them.
const HEAD: &str = "FAB ALARM (native site reader):";
const NAME: &str = "fab-queue-alarm-native";

const GATE_PREFIX: &str = "gate-blocked:";
const FAST_IDLE_PREFIX: &str = "fast-idle:";
/// A node whose claimed cores stand claims_idle_gap_cores or more above its busy cores while a job waits.
const CLAIMS_IDLE_PREFIX: &str = "claims-idle:";
/// A node with at least claims_idle_gap_cores lacking a usable grant-release window.
const CLAIMS_UNREAD_PREFIX: &str = "claims-unread:";
/// The queue state's record of each claims alarm's run of like passes (claims_episodes).
const CLAIMS_EPISODES: &str = "claims_episodes";
/// The fastest node standing idle while a waited job is kept off it (idle_box_alarm).
const IDLE_BOX_PREFIX: &str = "idle-box:";
const UNPARSED_KEY: &str = "unparsed-refusal";
const FINAL_STATES: [&str; 3] = ["SUCCEEDED", "FAILED", "CANCELLED"];
const GLOBAL_WAITS: [&str; 6] = ["PROJECT_NODE_CAP:", "NO_NODE_NOW:", "NODE_UNREACHABLE:", "waiting for node authority isolation",
    "CORE_BLOCKED: placement: pinned to ", "CORE_BLOCKED: placement: waiting for "];
/// fabcap.KEPT_OFF: words of a host's refusal that keep the job off that node whatever its load.
const KEPT_OFF: [&str; 9] = ["is under the floor", "holds until it has waited that long", "is not the pinned host",
    "does not hold the required", "is excluded",
    "takes only pinned jobs", "is too small for the ask", "declares no volume", "is the box fabd runs on"];
const PIN_PHRASE: &str = " is not the pinned host ";
/// fabd's rule keys for a node's refusal that freed cores do not cure (engine.rs QueueBlocker reasons): the job waits
/// there on disk, memory, a hold, a booking or reach, so idle claims on that node keep it waiting on nothing.
const APART_FROM_CORES: [&str; 7] = ["disk_blocked", "land_disk_reserve", "memory_admission", "memory_unread", "node_held", "node_booked", "node_unreachable"];

/// The Python's DEFAULTS, in its order (a settings error names the first bad key in this order).
fn defaults() -> Vec<(&'static str, Value)> {
    vec![
        ("fab_argv", json!([])), ("read_timeout_s", json!(120)), ("capacity_read_timeout_s", json!(120)),
        ("max_read_bytes", json!(4194304)), ("max_age_s", json!(300)), ("unknown_passes", json!(2)),
        ("future_skew_s", json!(10)), ("max_job_reads", json!(100)), ("queue_wait_min", json!(10)),
        ("pinned_wait_min", json!(60)), ("idle_wait_s", json!(180)), ("fast_idle_wait_min", json!(5)),
        ("holders_per_node", json!(3)), ("long_run_min", json!(90)), ("declared_factor", json!(1.5)),
        ("busy_cpu_s_per_min", json!(1)), ("repeat_min", json!(30)), ("long_repeat_min", json!(120)),
        ("overflow_min_job_min", json!(30)), ("overflow_repeat_min", json!(50)), ("overflow_max_gap_s", json!(4200)),
        ("routing_order", json!([])), ("room", json!("")), ("owner", json!("")), ("chat_name", json!("fab-alarm")),
        ("gate_blocked_page_s", json!(180)), ("gate_room", json!("")), ("gate_seats", json!([])),
        ("claims_idle_wait_min", json!(10)), ("claims_idle_gap_cores", json!(8)), ("claims_idle_seats", json!([])),
        ("claims_idle_hold_min", json!(15)), ("idle_box_cores", json!(6)), ("idle_box_min", json!(10)),
        ("state_file", json!("~/.local/state/fab-native-alarm.json")), ("post_timeout_s", json!(60)),
    ]
}

// ---------------------------------------------------------------------------------------------------------------
// Python's readings of values.

/// An UNKNOWN pass: its words, the cause its streak is keyed by, and the nodes it is about. A node-probe UNKNOWN's
/// hold is counted per node (`nodes`), never by its cause: one node's stale probe then every node's for one pass is
/// not every node held two passes. Any other UNKNOWN's hold is its cause's.
#[derive(Debug, Clone, PartialEq)]
pub struct Unknown {
    pub msg: String,
    pub cause: String,
    /// Some judged nodes' probes are unreadable and the rest answered: the pass ran, and its answer names those nodes
    /// UNKNOWN (paged once a node holds unknown_passes consecutive unread probe rounds, whatever each round's reason).
    /// Every judged node at once is no reading at all.
    pub partial: bool,
    /// The judged nodes whose probes are unread, in node order; empty for an UNKNOWN that is not one node's probe.
    pub nodes: Vec<String>,
}

fn unk(msg: impl Into<String>) -> Unknown {
    unk_c(msg, "unread")
}

fn unk_c(msg: impl Into<String>, cause: &str) -> Unknown {
    Unknown { msg: msg.into(), cause: cause.into(), partial: false, nodes: Vec::new() }
}

/// Nodes' probes the reader cannot read as current, while other judged nodes answer. A malformed probe is fabd's
/// wire shape, never one busy node, so it stays a failed pass held by its cause.
fn node_unread(e: Unknown, judged: usize, unread: Vec<String>) -> Unknown {
    let malformed = e.cause == "probe-malformed";
    let partial = unread.len() < judged && !malformed;
    Unknown { partial, nodes: if malformed { Vec::new() } else { unread }, ..e }
}

type Res<T> = Result<T, Unknown>;

/// Python's `number`: an int or a finite float (never a bool).
fn number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn is_int(v: Option<&Value>) -> bool {
    v.is_some_and(|v| v.is_i64() || v.is_u64())
}

use fleetd_infra::json::truthy_opt as truthy;

fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(k))
}

/// `(v.get(k) or {})` read as an object: a missing or non-object value reads as empty.
fn sub<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    get(v, k).filter(|x| x.is_object())
}

fn s_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// `v or "default"` as text: a truthy value's str(), else the default.
fn or_text(v: Option<&Value>, default: &str) -> String {
    if truthy(v) { py_opt(v) } else { default.to_owned() }
}

fn py_opt(v: Option<&Value>) -> String {
    v.map_or_else(|| "None".to_owned(), py_str)
}

/// ServedBy: who a job serves, the seat and lane its submit carried, as "seat/lane", or "unnamed".
fn served_by(j: &Value) -> String {
    let mut parts = Vec::new();
    for name in ["seat", "lane"] {
        if let Some(text) = sub(j, "serves").and_then(|s| s_of(get(s, name))).map(str::trim).filter(|t| !t.is_empty()) {
            parts.push(text.to_owned());
        }
    }
    if parts.is_empty() {
        "unnamed".to_owned()
    } else {
        parts.join("/")
    }
}

/// Python's type(v).__name__ of a JSON value.
fn type_name(v: Option<&Value>) -> &'static str {
    match v {
        None | Some(Value::Null) => "NoneType",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(n)) if n.is_f64() => "float",
        Some(Value::Number(_)) => "int",
        Some(Value::String(_)) => "str",
        Some(Value::Array(_)) => "list",
        Some(Value::Object(_)) => "dict",
    }
}

/// Python's `%g`.
fn g(x: f64) -> String {
    fleetd_planner::contextcost::py_g(x)
}

/// `%g` of a value (an int or a float).
fn gv(v: Option<&Value>) -> String {
    g(number(v).unwrap_or(f64::NAN))
}

/// Python's `%.0f`.
fn f0(x: f64) -> String {
    format!("{x:.0}")
}

/// Python's `s[:n]`.
pub(crate) fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub(crate) fn expanduser(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(p)),
        None if p == "~" => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(p)),
        None => PathBuf::from(p),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// fabcap (fab/bin/fabcap.py): fabd's placement refusal read against the census's host names. Its patterns are
// fixed, so they are hand scanners here (fleetd_infra::regex is for patterns a setting holds).

/// fabcap._SCALAR (`[0-9]+(?:\.[0-9]+)?(?:e[+-]?[0-9]+)?`) at the start of `s`, greedy: its length.
fn scalar(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let digits = |from: usize| b.get(from..).map_or(0, |t| t.iter().take_while(|c| c.is_ascii_digit()).count());
    let mut i = digits(0);
    if i == 0 {
        return None;
    }
    if b.get(i) == Some(&b'.') && digits(i + 1) > 0 {
        i += 1 + digits(i + 1);
    }
    if b.get(i) == Some(&b'e') {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+') | Some(b'-')) {
            j += 1;
        }
        let d = digits(j);
        if d > 0 {
            i = j + d;
        }
    }
    Some(i)
}

/// fabcap.NEEDS at the start of `s` -> (least, most when named). `full` asks the whole of `s` (fullmatch).
fn needs_at(s: &str, full: bool) -> Option<(f64, Option<f64>)> {
    let mut rest = s.strip_prefix("needs ")?;
    let n = scalar(rest)?;
    let least: f64 = rest[..n].parse().ok()?;
    rest = &rest[n..];
    let mut most = None;
    if let Some(r) = rest.strip_prefix(" of up to ") {
        if let Some(m) = scalar(r) {
            most = r[..m].parse().ok();
            rest = &r[m..];
        }
    }
    rest = rest.strip_prefix(" cores, ")?;
    let n = scalar(rest)?;
    rest = rest[n..].strip_prefix(" free on the ")?;
    if !rest.as_bytes().first().is_some_and(|c| (b'1'..=b'9').contains(c)) {
        return None;
    }
    let d = rest.bytes().take_while(u8::is_ascii_digit).count();
    rest = rest[d..].strip_prefix(" node")?;
    rest = rest.strip_prefix('s').unwrap_or(rest);
    rest = rest.strip_prefix(" it may use")?;
    (!full || rest.is_empty()).then_some((least, most))
}

/// fabcap.CALLER_HEAD.match: the caller's own waits.
fn caller_head(clause: &str) -> bool {
    if let Some(r) = clause.strip_prefix("floor ") {
        if let Some(n) = scalar(r) {
            if matches!(r.as_bytes().get(n), Some(b' ') | Some(b',')) {
                return true;
            }
        }
    }
    for lead in ["pinned to ", "excluding ", "preferring ", "waiting for "] {
        if let Some(r) = clause.strip_prefix(lead) {
            if r.chars().next().is_some_and(|c| !c.is_whitespace()) {
                return true;
            }
        }
    }
    clause.starts_with("top blocker: ")
}

/// fabcap.JUDGED.sub: drop a trailing " (judged T)".
fn strip_judged(text: &str) -> &str {
    if let Some(at) = text.rfind(" (judged ") {
        if let Some(body) = text[at + " (judged ".len()..].strip_suffix(')') {
            if !body.is_empty() && body.chars().all(|c| c.is_ascii_digit() || "TZ:.-".contains(c)) {
                return &text[..at];
            }
        }
    }
    text
}

/// A refusal code head `^[A-Z][A-Z_]*: `: (code, the text after it).
fn code_head(text: &str) -> Option<(&str, &str)> {
    let b = text.as_bytes();
    if !b.first().is_some_and(u8::is_ascii_uppercase) {
        return None;
    }
    let n = b.iter().take_while(|c| c.is_ascii_uppercase() || **c == b'_').count();
    text[n..].strip_prefix(": ").map(|rest| (&text[..n], rest))
}

/// fabcap.refusal's reading.
#[derive(Debug, Clone, Default)]
struct Refusal {
    code: Option<String>,
    least: Option<f64>,
    most: Option<f64>,
    head: Vec<String>,
    unread: Vec<String>,
    /// host -> its whole refusal (continuations joined back with "; "), in the order the reason names them.
    hosts: Vec<(String, String)>,
    /// (host, rule key) for each refusal clause fabd led with a rule key (`disk_blocked: host ...`, `host: node_held`).
    rules: Vec<(String, String)>,
}

impl Refusal {
    fn host(&self, h: &str) -> Option<&str> {
        self.hosts.iter().find(|(k, _)| k == h).map(|(_, v)| v.as_str())
    }

    /// Whether fabd refused the job on this host for something freed cores do not cure: a rule key in APART_FROM_CORES,
    /// or a disk or I/O refusal (refusal_kind). A host the reason does not name is not apart: no reading, no silence.
    fn apart_from_cores(&self, h: &str) -> bool {
        self.rules.iter().any(|(k, r)| k == h && APART_FROM_CORES.contains(&r.as_str()))
            || self.host(h).is_some_and(|c| c.split("; ").any(|part| {
                // PinHold reserves both cores and disk. Only its disk clause rules out help from freed cores.
                refusal_kind(part).is_some() || pin_disk_hold(part)
            }))
    }
}

/// One clause of a refusal as fabd's every_node_reason writes it, led by its host: `<rule_key>: <host> ...` (disk_blocked,
/// memory_admission, node_loaded) loses its key, `<host>: <rule_key>` (a reason that does not name its host) keeps its text.
/// (its host when it leads with one from the census, its rule key, the host-led clause).
fn host_clause<'a>(clause: &'a str, hosts: &BTreeSet<String>) -> (Option<&'a str>, Option<&'a str>, &'a str) {
    let (rule, clause) = match crate::fab_share::rule_prefix(clause) {
        Some((rule, rest)) => (Some(rule), rest),
        None => (None, clause),
    };
    let token = clause.split(' ').next().unwrap_or("");
    if hosts.contains(token) && clause.contains(' ') {
        return (Some(token), rule, clause);
    }
    if let Some(host) = token.strip_suffix(':').filter(|h| hosts.contains(*h)) {
        let rest = clause[token.len()..].trim_start();
        let key = rule.or_else(|| Some(rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or("")).filter(|k| k.contains('_')));
        if !rest.is_empty() {
            return (Some(host), key, clause);
        }
    }
    (None, rule, clause)
}

/// fabcap.refusal: None for a reason that is no text.
fn refusal(reason: Option<&Value>, hosts: &BTreeSet<String>) -> Option<Refusal> {
    let reason = s_of(reason)?;
    if reason.trim().is_empty() {
        return None;
    }
    let mut text = strip_judged(reason.trim());
    let mut out = Refusal::default();
    if let Some((code, rest)) = code_head(text) {
        out.code = Some(code.to_owned());
        text = rest;
    }
    text = text.strip_prefix("placement: ").unwrap_or(text);
    let mut last: Option<String> = None;
    for raw in text.split("; ").map(str::trim) {
        if raw.is_empty() {
            continue;
        }
        let (named, rule, clause) = host_clause(raw, hosts);
        // A clause no census host leads is read as it was written.
        let clause = if named.is_some() { clause } else { raw };
        if let Some(host) = named {
            if let Some(r) = rule {
                out.rules.push((host.to_owned(), r.to_owned()));
            }
            last = Some(host.to_owned());
            match out.hosts.iter_mut().find(|(k, _)| k == host) {
                Some((_, v)) => {
                    v.push_str("; ");
                    v.push_str(clause);
                }
                None => out.hosts.push((host.to_owned(), clause.to_owned())),
            }
        } else if let Some(l) = &last {
            if let Some((_, v)) = out.hosts.iter_mut().find(|(k, _)| k == l) {
                v.push_str("; ");
                v.push_str(clause);
            }
        } else {
            out.head.push(clause.to_owned());
            match needs_at(clause, true) {
                Some((least, most)) if out.least.is_none() => {
                    out.least = Some(least);
                    out.most = Some(most.unwrap_or(least));
                }
                _ if !caller_head(clause) => out.unread.push(clause.to_owned()),
                _ => {}
            }
        }
    }
    Some(out)
}

/// fabcap.refusal_kind: what one host's refusal keeps the job off that node for, "disk", "io" or None.
fn refusal_kind(clause: &str) -> Option<&'static str> {
    let token = clause.split(char::is_whitespace).next().unwrap_or("");
    let rest = &clause[token.len()..];
    if !token.is_empty() {
        // DISK_REFUSAL: `\S+ has [0-9]+ MB (?:free on its hot disk, under |of job scratch)`
        if let Some(r) = rest.strip_prefix(" has ") {
            let d = r.bytes().take_while(u8::is_ascii_digit).count();
            if d > 0 {
                if let Some(r) = r[d..].strip_prefix(" MB ") {
                    if r.starts_with("free on its hot disk, under ") || r.starts_with("of job scratch") {
                        return Some("disk");
                    }
                }
            }
        }
        // IO_REFUSAL, first arm: `\S+ is stalled \((?:[^)]*\band )?I/O `
        if let Some(r) = rest.strip_prefix(" is stalled (") {
            if r.starts_with("I/O ") {
                return Some("io");
            }
            let upto = r.find(')').unwrap_or(r.len());
            let mut from = 0;
            while let Some(at) = r[from..].find("and I/O ").map(|a| a + from) {
                if at > upto {
                    break;
                }
                if !r[..at].chars().next_back().is_some_and(is_word) {
                    return Some("io");
                }
                from = at + 1;
            }
        }
    }
    // IO_REFUSAL, second arm: `.*\bI/O pressure [0-9.]+% (?:and [^;]* )?is past placement\.admit_io_pressure_max_pct`
    const PAST: &str = "is past placement.admit_io_pressure_max_pct";
    let line = clause.split('\n').next().unwrap_or("");
    let mut from = 0;
    while let Some(at) = line[from..].find("I/O pressure ").map(|a| a + from) {
        from = at + 1;
        if line[..at].chars().next_back().is_some_and(is_word) {
            continue;
        }
        let r = &line[at + "I/O pressure ".len()..];
        let n = r.bytes().take_while(|c| c.is_ascii_digit() || *c == b'.').count();
        let Some(r) = r[n..].strip_prefix("% ").filter(|_| n > 0) else { continue };
        if r.starts_with(PAST) {
            return Some("io");
        }
        if let Some(a) = r.strip_prefix("and ") {
            let mut k = 0;
            while let Some(p) = a[k..].find(PAST).map(|p| p + k) {
                if p >= 1 && a.as_bytes()[p - 1] == b' ' && !a[..p - 1].contains(';') {
                    return Some("io");
                }
                k = p + 1;
            }
        }
    }
    None
}

/// fabcap.waiter's strict pin: the pinned host when the caller's pin is strict, else None (a row waiter() refuses
/// reads None too, as hard_pin's except does).
fn hard_pin(q: &Value) -> Option<String> {
    let cpu_millicores = match q.as_object() {
        Some(m) if m.contains_key("cpu_millicores") => m.get("cpu_millicores"),
        _ => sub(q, "resources").and_then(|r| get(r, "cpu_millicores")),
    };
    if !is_int(cpu_millicores) || cpu_millicores.and_then(Value::as_i64).is_none_or(|m| m < 0) {
        return None;
    }
    let (placement, resources) = (get(q, "placement"), get(q, "resources"));
    if (truthy(placement) && !placement.is_some_and(Value::is_object))
        || (truthy(resources) && !resources.is_some_and(Value::is_object))
    {
        return None;
    }
    let host = s_of(placement.and_then(|p| get(p, "host")))?;
    truthy(placement.and_then(|p| get(p, "strict"))).then(|| host.to_owned())
}

/// PIN_CLAUSE.fullmatch: "X is not the pinned host H" -> (X, H).
fn pin_clause(clause: &str) -> Option<(&str, &str)> {
    let x = clause.split(char::is_whitespace).next().filter(|x| !x.is_empty())?;
    let h = clause[x.len()..].strip_prefix(PIN_PHRASE)?;
    (!h.is_empty() && !h.contains(char::is_whitespace)).then_some((x, h))
}

/// PIN_CLAUSE.finditer's X words: "X is not the pinned host H" anywhere in `text`, leftmost first, never overlapping.
fn pin_clause_hosts(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(PIN_PHRASE).map(|a| a + from) {
        let x = text[from..at].chars().rev().take_while(|c| !c.is_whitespace()).map(char::len_utf8).sum::<usize>();
        let after = at + PIN_PHRASE.len();
        let h = text[after..].chars().take_while(|c| !c.is_whitespace()).map(char::len_utf8).sum::<usize>();
        if x > 0 && h > 0 {
            out.push(text[at - x..at].to_owned());
            from = after + h;
        } else {
            from = at + 1;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// The world a pass touches: the fab client, fleet chat post, the clock and node-down-watch. `SystemHost` is the real one;
// the parity test answers each from a fixture, as the Python's oracle answers its subprocess calls.

/// Why a child gave no exit: Python's exception class name (FileNotFoundError, PermissionError, OSError) or a timeout.
#[derive(Debug, Clone, PartialEq)]
pub enum RunErr {
    Os(String),
    Timeout,
}

pub trait Host {
    /// Run `argv` with `env` added to this process's environment, `stdin` fed (None: /dev/null), bounded by `timeout`
    /// -> (exit code, stdout, stderr).
    fn run(&mut self, argv: &[String], stdin: Option<&str>, env: &[(String, String)], timeout: Duration) -> Result<(i32, String, String), RunErr>;
    /// The wall clock, epoch seconds (Python's time.time()).
    fn now(&mut self) -> f64;
    /// node_asleep.down_owner(host): why node-down-watch owns this node's outage, or "".
    fn down_owner(&mut self, host: &str) -> String;
    /// An environment variable.
    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok().filter(|v| !v.is_empty())
    }
    /// shutil.which(name).
    fn which(&self, name: &str) -> Option<String> {
        which(name)
    }
    /// The fleet global dir this host's environment names, where the hourly score snapshot is; None: the cost leg is not run.
    fn score_root(&self) -> Option<PathBuf> {
        crate::listen::global_dir_with(|k| self.env(k).map(PathBuf::from)).ok()
    }
    /// Who keeps the program `name` by the claims in the seat records and can answer now; None: the settings' seats stand.
    fn keeper(&self, _name: &str) -> Option<String> {
        None
    }
}

/// The key every page about what a landed change costs begins with.
const COST_PREFIX: &str = "cost:";
/// An hourly score snapshot older than this says nothing of now.
const COST_STALE_S: f64 = 3.0 * 3600.0;

/// shutil.which: a name with a slash is itself when executable, else the first executable on PATH.
pub fn which(name: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let exe = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        return exe(Path::new(name)).then(|| name.to_owned());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| exe(p)).map(|p| p.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------------------------------------------
// Settings: the Python's DEFAULTS under the settings file, refused whole on an unknown key or a wrong type.

pub struct Settings(Map<String, Value>);

impl Settings {
    fn num(&self, k: &str) -> f64 {
        number(self.0.get(k)).unwrap_or(0.0)
    }
    fn text(&self, k: &str) -> String {
        s_of(self.0.get(k)).unwrap_or("").to_owned()
    }
    fn words(&self, k: &str) -> Vec<String> {
        self.0.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }
    fn val(&self, k: &str) -> Option<&Value> {
        self.0.get(k)
    }
}

/// settings(path): the settings file over DEFAULTS. Err carries the Python's words.
pub fn settings(doc: Option<&Value>) -> Result<Settings, String> {
    let defaults = defaults();
    let known: BTreeSet<&str> = defaults.iter().map(|(k, _)| *k).collect();
    let empty = Map::new();
    let doc = match doc {
        None => &empty,
        Some(Value::Object(m)) if m.keys().all(|k| known.contains(k.as_str())) => m,
        Some(_) => return Err("settings must be an object of known keys".into()),
    };
    let mut s = Map::new();
    for (key, default) in &defaults {
        let value = doc.get(*key).unwrap_or(default);
        if number(Some(default)).is_some() {
            if !number(Some(value)).is_some_and(|v| v > 0.0) {
                return Err(format!("{key} must be a positive finite number"));
            }
        } else if type_name(Some(value)) != type_name(Some(default)) {
            return Err(format!("{key} has the wrong type"));
        }
        s.insert((*key).to_owned(), value.clone());
    }
    for key in ["fab_argv", "routing_order", "gate_seats", "claims_idle_seats"] {
        let items = s.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        if items.iter().any(|x| !x.as_str().is_some_and(|w| !w.is_empty())) {
            return Err(format!("{key} must contain nonempty strings"));
        }
    }
    let order: Vec<String> = s.get("routing_order").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    if order.iter().collect::<BTreeSet<_>>().len() != order.len() {
        return Err("duplicate routing_order".into());
    }
    Ok(Settings(s))
}

// ---------------------------------------------------------------------------------------------------------------
// homeroots (fab/bin/homeroots.py): where fabd runs, from fleet's settings, and the fab client in fabd's
// domain-admin scope there. Read only when the settings name no fab_argv.

const FABD_KEYS: [&str; 5] = ["fabd_node.front_host", "fabd_node.host", "fabd_node.root", "fabd_node.admin_token", "fabd_node.ssh"];
const CURRENT_RELEASE_DEFAULT: &str = "~/.fleet/_global/artifacts/fleet/runtime/live";

/// homeroots.fleet_cli(): resolve the CLI override or find `fleet` on PATH.
pub(crate) fn fleet_cli(host: &dyn Host) -> Result<String, String> {
    let name = host.env(FLEET_CLI_ENV).unwrap_or_else(|| "fleet".into());
    host.which(&expanduser(&name).to_string_lossy()).ok_or_else(|| {
        format!("the fleet CLI {} is not on PATH (setting {FLEET_CLI_ENV}, default 'fleet')", repr_str(&name))
    })
}

fn arc_root(host: &dyn Host) -> PathBuf {
    if let Some(over) = host.env("ARC_HOME") {
        return expanduser(&over);
    }
    let own = expanduser("~/.arc");
    if own.join(".root-established").is_file() { own } else { expanduser("~/.fleet") }
}

/// homeroots.push_key(service): the key file a sessionless call signs with, or None.
fn push_key(host: &dyn Host, service: &str) -> Option<PathBuf> {
    if host.env("FLEETD_KEY_FILE").is_some() {
        return None;
    }
    let key = match host.env(PUSH_KEY_FILE_ENV) {
        Some(named) => expanduser(&named),
        None if !service.is_empty() => arc_root(host).join("_global").join("keys").join(format!("{service}.json")),
        None => return None,
    };
    key.is_file().then_some(key)
}

/// Parse the literal before the source label. Both can contain ` (` (`default (override refused: …)`),
/// so neither the first nor the last opening parenthesis is the boundary.
fn setting_literal(text: &str) -> Option<Value> {
    fn parse(c: &[char], i: &mut usize) -> Option<Value> {
        while c.get(*i).is_some_and(|x| x.is_whitespace()) {
            *i += 1;
        }
        match *c.get(*i)? {
            q @ ('\'' | '"') => {
                *i += 1;
                let mut s = String::new();
                loop {
                    let ch = *c.get(*i)?;
                    *i += 1;
                    if ch == q {
                        return Some(Value::String(s));
                    }
                    if ch == '\\' {
                        let e = *c.get(*i)?;
                        *i += 1;
                        s.push(match e {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            other => other,
                        });
                    } else {
                        s.push(ch);
                    }
                }
            }
            '[' => {
                *i += 1;
                let mut items = Vec::new();
                loop {
                    while c.get(*i).is_some_and(|x| x.is_whitespace()) {
                        *i += 1;
                    }
                    if c.get(*i) == Some(&']') {
                        *i += 1;
                        return Some(Value::Array(items));
                    }
                    items.push(parse(c, i)?);
                    while c.get(*i).is_some_and(|x| x.is_whitespace()) {
                        *i += 1;
                    }
                    match c.get(*i) {
                        Some(',') => *i += 1,
                        Some(']') => {}
                        _ => return None,
                    }
                }
            }
            _ => {
                let start = *i;
                while c.get(*i).is_some_and(|x| x.is_alphanumeric() || "._+-".contains(*x)) {
                    *i += 1;
                }
                let word: String = c[start..*i].iter().collect();
                match word.as_str() {
                    "None" => Some(Value::Null),
                    "True" => Some(Value::Bool(true)),
                    "False" => Some(Value::Bool(false)),
                    w => w.parse::<i64>().map(Value::from).ok().or_else(|| w.parse::<f64>().ok().map(Value::from)),
                }
            }
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let v = parse(&chars, &mut i)?;
    matches!(&chars[i..], [' ', '(', _, .., ')']).then_some(v)
}

/// Multi-key `settings get` returns one literal per key in request order. Never quote its output in an alarm.
fn fabd_settings(host: &mut dyn Host, seat: &str) -> Result<Map<String, Value>, String> {
    let cli = fleet_cli(host)?;
    let env: Vec<(String, String)> = push_key(host, seat)
        .map(|k| vec![("FLEETD_KEY_FILE".to_owned(), k.to_string_lossy().into_owned())])
        .unwrap_or_default();
    let mut argv = vec![cli, "settings".into(), "get".into()];
    argv.extend(FABD_KEYS.map(str::to_owned));
    let (rc, out, _) = host.run(&argv, None, &env, Duration::from_secs(30)).map_err(|e| {
        format!("fleet settings get: {}", match e { RunErr::Os(t) => t, RunErr::Timeout => "TimeoutExpired".into() })
    })?;
    if rc != 0 {
        return Err(format!("fleet settings get: rc {rc}"));
    }
    let mut lines = out.lines();
    let mut conf = Map::new();
    for key in FABD_KEYS {
        let line = lines.next().ok_or_else(|| format!("fleet settings get {key}: missing answer"))?;
        let value = line.strip_prefix(&format!("{key} = ")).and_then(setting_literal)
            .ok_or_else(|| format!("fleet settings get {key}: unreadable value"))?;
        conf.insert(key.to_owned(), value);
    }
    if lines.next().is_some() {
        return Err("fleet settings get: unexpected extra line".into());
    }
    Ok(conf)
}

/// A file's text through fleetd-infra's state-file door (the final component not followed, a FIFO refused).
fn read_text(path: &Path) -> std::io::Result<String> {
    String::from_utf8(fleetd_infra::fs::read_regular(path)?).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub(crate) fn hostname() -> String {
    fleetd_infra::hostname::machine_short_hostname_as_spelled()
}

/// homeroots.fabd_admin_argv(homeroots.fabd(seat)): the fab client in fabd's domain-admin scope, where fabd runs.
fn fabd_admin_argv(host: &mut dyn Host, seat: &str) -> Result<Vec<String>, String> {
    let conf = fabd_settings(host, seat)?;
    let front = conf.get("fabd_node.front_host").cloned().unwrap_or(Value::Null);
    let fhost = if truthy(Some(&front)) { front.clone() } else { conf.get("fabd_node.host").cloned().unwrap_or(Value::Null) };
    let raw = conf.get("fabd_node.root").cloned().unwrap_or(Value::Null);
    let global = crate::listen::global_dir_with(|k| host.env(k).map(PathBuf::from)).ok();
    let root = match (raw.as_str(), global) {
        (Some(r), Some(g)) => Value::String(fleetd_fab::fabd_node::expand_fleet_path(r, &g)),
        _ => raw.clone(),
    };
    let (Some(h), Some(r)) = (fhost.as_str().filter(|h| !h.is_empty()), root.as_str().filter(|r| r.starts_with('/'))) else {
        return Err(format!(
            "fleet names no fabd host and absolute root (fabd_node.front_host={}, fabd_node.host={}, fabd_node.root={})",
            py_repr(&front), py_repr(conf.get("fabd_node.host").unwrap_or(&Value::Null)), py_repr(&raw)
        ));
    };
    let ssh = conf.get("fabd_node.ssh").cloned().unwrap_or(Value::Null);
    let ssh_words: Vec<String> = match ssh.as_array() {
        Some(a) if !a.is_empty() && a.iter().all(|w| w.as_str().is_some_and(|w| !w.is_empty())) => {
            a.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()
        }
        _ => return Err(format!("fabd_node.ssh is not an argv: {}", py_repr(&ssh))),
    };
    let token = s_of(conf.get("fabd_node.admin_token"))
        .map(str::to_owned)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text("fabd_node.admin_token"));
    let token = if token.starts_with('/') { token } else { Path::new(r).join(token).to_string_lossy().into_owned() };
    let client = host.env(FAB_CLIENT_ENV).unwrap_or_else(|| {
        format!("{}/entry-points/fab", host.env(CURRENT_RELEASE_ENV).unwrap_or_else(|| CURRENT_RELEASE_DEFAULT.into()).trim_end_matches('/'))
    });
    let env = [
        format!("FABD_SOCKET={}", Path::new(r).join("state").join("run").join("fabd.sock").display()),
        format!("FABD_TOKEN_FILE={token}"),
    ];
    if h == hostname() {
        let mut argv = vec!["env".to_owned()];
        argv.extend(env);
        argv.push(expanduser(&client).to_string_lossy().into_owned());
        return Ok(argv);
    }
    let mut argv = ssh_words;
    argv.push(h.to_owned());
    argv.extend(env.iter().map(|w| shquote(w)));
    argv.push(match client.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", shquote(rest)),
        None => shquote(&client),
    });
    Ok(argv)
}

/// The pass's fab client, resolved once (the Python's FAB cache): settings fab_argv, else fabd's domain-admin client.
struct Fab {
    argv: Option<Vec<String>>,
}

impl Fab {
    fn argv(&mut self, s: &Settings, host: &mut dyn Host) -> Res<Vec<String>> {
        let named = s.words("fab_argv");
        if !named.is_empty() {
            return Ok(named);
        }
        if self.argv.is_none() {
            let got = fabd_admin_argv(host, &s.text("chat_name")).map_err(|e| unk_c(format!("where fabd runs: {e}"), "fabd-reach"))?;
            self.argv = Some(got);
        }
        Ok(self.argv.clone().unwrap_or_default())
    }

    /// read_json(s, args): one fab client read, bounded in time and bytes, as an object.
    fn read(&mut self, s: &Settings, host: &mut dyn Host, args: &[&str]) -> Res<Value> {
        let verb = args.first().copied().unwrap_or("");
        let timeout = if verb == "capacity" { s.num("capacity_read_timeout_s") } else { s.num("read_timeout_s") };
        let mut argv = self.argv(s, host)?;
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let (rc, out, _) = host.run(&argv, None, &[], fleetd_infra::time::safe_duration_secs(timeout)).map_err(|e| {
            unk_c(format!("{verb}: {}", match e { RunErr::Os(t) => t, RunErr::Timeout => "TimeoutExpired".into() }), "fab-read")
        })?;
        if rc != 0 || out.len() as f64 > s.num("max_read_bytes") {
            return Err(unk_c(format!("{verb}: exit {rc} or oversized answer"), "fab-read"));
        }
        // An answer that came but does not read is fabd's wire shape, never a restart: its own cause, not held.
        let doc: Value = serde_json::from_str(&out).map_err(|_| unk_c(format!("{verb}: invalid JSON"), "fab-malformed"))?;
        if !doc.is_object() {
            return Err(unk_c(format!("{verb}: not an object"), "fab-malformed"));
        }
        Ok(doc)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The census: both reads validated, each judged node's probe current, the running jobs and the queue matched.

fn fresh(at: Option<&Value>, now: f64, s: &Settings) -> bool {
    number(at).is_some_and(|at| -s.num("future_skew_s") <= now - at && now - at <= s.num("max_age_s"))
}

fn host_of(n: &Value) -> String {
    py_opt(get(n, "host"))
}

fn state_of(n: &Value) -> Option<&str> {
    s_of(get(n, "state"))
}

/// A node row's probe is an object or absent (null).
fn probe_shaped(n: &Value) -> bool {
    get(n, "probe").is_none_or(|p| p.is_null() || p.is_object())
}

fn probe_error(n: &Value) -> String {
    s_of(get(n, "probe_error")).filter(|w| !w.is_empty()).unwrap_or("").to_owned()
}

/// late_readable: a LATE row is read like an UP row of its last success's age, else UNKNOWN naming fabd's pending probe.
fn late_readable(n: &Value, now: f64, s: &Settings) -> Res<()> {
    let p = sub(n, "probe");
    let age = match p.and_then(|p| get(p, "stale_s")) {
        a if number(a).is_some() => a,
        _ => get(n, "stale_s"),
    };
    let why = probe_error(n);
    let why = if why.is_empty() { String::new() } else { format!(" ({})", cut(&why, 200)) };
    let host = host_of(n);
    let Some(age) = number(age) else {
        return Err(unk_c(format!("{host}: fab daemon probe pending, no completed result yet{why}"), "probe-pending-no-result"));
    };
    if !(0.0 <= age && age <= s.num("max_age_s")) {
        return Err(unk_c(format!("{host}: fab daemon probe pending, last result {} s old{why}", g(age)), "probe-stale"));
    }
    if truthy(get(n, "probe")) && !fresh(p.and_then(|p| get(p, "sampled_at")), now, s) {
        return Err(unk_c(format!("{host}: fab daemon probe pending, last result sampled at a stale or missing time{why}"), "probe-stale"));
    }
    Ok(())
}

/// probe_judgement: Err when fabd's probe of the node cannot be read as current.
fn probe_judgement(n: &Value, now: f64, s: &Settings) -> Res<()> {
    let host = host_of(n);
    if !probe_shaped(n) {
        return Err(unk_c(format!("{host}: malformed node probe ({})", type_name(get(n, "probe"))), "probe-malformed"));
    }
    let p = sub(n, "probe");
    let stale = p.and_then(|p| get(p, "stale_s")).filter(|v| !v.is_null());
    if state_of(n) == Some("LATE") {
        return late_readable(n, now, s);
    }
    let stale_bad = stale.is_some_and(|v| !number(Some(v)).is_some_and(|x| 0.0 <= x && x <= s.num("max_age_s")));
    if state_of(n) != Some("UP") || !fresh(p.and_then(|p| get(p, "sampled_at")), now, s) || stale_bad {
        let why = probe_error(n);
        let tail = if why.is_empty() {
            String::new()
        } else {
            format!("; {} ({})", or_text(get(n, "state"), "no state"), cut(&why, 200))
        };
        return Err(unk_c(format!("{host}: UNKNOWN or stale node probe{tail}"), "probe-stale"));
    }
    Ok(())
}

/// A computer fab only visits: nothing probes it, so no probe of it is read and it is never idle capacity.
fn visited(n: &Value) -> bool {
    truthy(get(n, "visited"))
}

/// probe_unread: Err naming the nodes whose probes are unread; two or more in one pass are told as one.
fn probe_unread(nodes: &[&Value], now: f64, s: &Settings) -> Res<()> {
    let mut failed = Vec::new();
    let mut causes = BTreeSet::new();
    let mut first = None;
    for n in nodes {
        if let Err(e) = probe_judgement(n, now, s) {
            // A stale sibling must not downgrade a broken wire shape to a partial reading, in either node order.
            if e.cause == "probe-malformed" { return Err(e); }
            causes.insert(e.cause.clone());
            let why = if truthy(get(n, "probe_error")) {
                py_opt(get(n, "probe_error"))
            } else if truthy(get(n, "unread_reason")) {
                py_opt(get(n, "unread_reason"))
            } else {
                e.msg.split_once(": ").map_or(e.msg.clone(), |(_, rest)| rest.to_owned())
            };
            failed.push(format!("{} {} ({})", host_of(n), or_text(get(n, "state"), "no state"), cut(&why, 120)));
            first.get_or_insert((e, host_of(n)));
        }
    }
    let Some((only, host)) = first else { return Ok(()) };
    if failed.len() == 1 {
        return Err(node_unread(only, nodes.len(), vec![host]));
    }
    let hosts: Vec<&str> = failed.iter().map(|f| f.split(' ').next().unwrap_or("")).collect();
    let every = if failed.len() == nodes.len() { " every judged node at once (a shared probe round);" } else { "" };
    let cause = if causes.len() == 1 { causes.into_iter().next().unwrap_or_default() } else { "probe-mixed".into() };
    let unread = hosts.iter().map(|h| (*h).to_owned()).collect();
    Err(node_unread(unk_c(format!("{}: UNKNOWN or stale node probe;{every} {}", hosts.join(", "), failed.join("; ")), &cause),
        nodes.len(), unread))
}

fn off(n: &Value) -> bool {
    truthy(get(n, "excluded")) || truthy(get(n, "held")) || matches!(state_of(n), Some("EXCLUDED") | Some("MAINT"))
}

/// The census's reading: the running jobs (each with its host), the churn seen and the nodes node-down-watch owns.
struct Census {
    jobs: Vec<Value>,
    /// Churn seen: running jobs moved under the census read, the queue moved under it.
    churn_running: bool,
    churn_queue: bool,
    /// host -> why, in node order.
    down: Vec<(String, String)>,
    /// host -> its UNKNOWN jobs: it went silent under them (fabd `stop_unconfirmed`), whoever pages the node itself.
    silent: Vec<(String, Vec<Value>)>,
    /// Judged nodes whose probes are unread while others answer: nothing is judged of these, all of the rest.
    unread: Option<Unknown>,
}

fn ident(v: &Value) -> (String, String) {
    (py_opt(get(v, "project_id")), py_opt(get(v, "job_id")))
}

fn census(capacity: &Value, status: &Value, now: f64, s: &Settings, tolerate_churn: bool, host: &mut dyn Host) -> Res<Census> {
    for (name, doc, key) in [("capacity", capacity, "nodes"), ("status", status, "executors")] {
        if !doc.is_object() || !fresh(get(doc, "now"), now, s) || !get(doc, key).is_some_and(Value::is_array)
            || !get(doc, "queued").is_some_and(Value::is_array)
        {
            return Err(unk(format!("{name}: missing, malformed or stale census")));
        }
        if s_of(get(doc, "scope")) != Some("all") {
            return Err(unk(format!("{name}: grant-scoped visibility cannot prove a fleet-wide alarm clear")));
        }
    }
    let nodes: Vec<&Value> = get(capacity, "nodes").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    if nodes.is_empty() || nodes.iter().any(|n| !n.is_object() || !truthy(get(n, "host"))) {
        return Err(unk("capacity: empty or malformed nodes"));
    }
    if nodes.iter().map(|n| host_of(n)).collect::<BTreeSet<_>>().len() != nodes.len() {
        return Err(unk("capacity: duplicate hosts"));
    }
    let mut down: Vec<(String, String)> = Vec::new();
    for n in &nodes {
        if !off(n) && !matches!(state_of(n), Some("UP") | Some("LATE")) {
            let why = host.down_owner(&host_of(n));
            if !why.is_empty() {
                down.push((host_of(n), why));
            }
        }
    }
    let is_down = |h: &str| down.iter().any(|(d, _)| d == h);
    let mut jobs = Vec::new();
    let mut silent: Vec<(String, Vec<Value>)> = Vec::new();
    let mut status_hosts = BTreeSet::new();
    for executor in get(status, "executors").and_then(Value::as_array).into_iter().flatten() {
        let Some(enodes) = get(executor, "nodes").and_then(Value::as_array).filter(|_| executor.is_object()) else {
            return Err(unk("status: malformed executor"));
        };
        for n in enodes {
            let Some(inflight) = get(n, "inflight").and_then(Value::as_array).filter(|_| truthy(get(n, "node"))) else {
                return Err(unk("status: missing node/inflight"));
            };
            let node = py_opt(get(n, "node"));
            status_hosts.insert(node.clone());
            let lost: Vec<Value> = inflight.iter().filter(|j| s_of(get(j, "state")) == Some("UNKNOWN")).cloned().collect();
            if !lost.is_empty() {
                silent.push((node.clone(), lost));
            }
            if is_down(&node) {
                continue;
            }
            for job in inflight {
                if !job.is_object() || !truthy(get(job, "project_id")) || !truthy(get(job, "job_id")) {
                    return Err(unk("status: missing job identity"));
                }
                if !matches!(s_of(get(job, "state")), Some("RUNNING" | "DISPATCHED" | "CANCEL_REQUESTED" | "UNKNOWN")) {
                    return Err(unk(format!("{}: running state {}", py_opt(get(job, "job_id")), py_opt(get(job, "state")))));
                }
                let mut j = job.clone();
                if let Some(m) = j.as_object_mut() {
                    m.insert("host".into(), Value::String(node.clone()));
                }
                jobs.push(j);
            }
        }
    }
    if jobs.iter().map(ident).collect::<BTreeSet<_>>().len() != jobs.len() {
        return Err(unk("status: duplicate running job identities"));
    }
    let (mut churn_running, mut churn_queue) = (false, false);
    let judged: Vec<&Value> = nodes.iter().copied().filter(|n| !off(n) && !is_down(&host_of(n))).collect();
    let probed: Vec<&Value> = judged.iter().copied().filter(|n| !visited(n)).collect();
    let unread = match probe_unread(&probed, now, s) {
        Ok(()) => None,
        Err(e) if e.partial => Some(e),
        Err(e) => return Err(e),
    };
    for n in &judged {
        let h = host_of(n);
        if unread.as_ref().is_some_and(|e| e.nodes.contains(&h)) {
            continue;
        }
        if !status_hosts.contains(&h) {
            return Err(unk(format!("{h}: no status row")));
        }
        let native: Vec<&Value> = jobs.iter().filter(|j| s_of(get(j, "host")) == Some(h.as_str())).collect();
        let running = sub(n, "running");
        let counted = number(running.and_then(|r| get(r, "jobs")));
        if counted != Some(native.len() as f64) {
            churn_running = true;
            if !tolerate_churn {
                return Err(unk(format!("{h}: running census changed; no absence judgement")));
            }
        }
        if native.iter().any(|j| !number(get(j, "cpu_millicores")).is_some_and(|m| m > 0.0)) {
            return Err(unk(format!("{h}: missing running job grant")));
        }
        let free = sub(n, "free");
        for v in [free.and_then(|f| get(f, "cores")), running.and_then(|r| get(r, "jobs"))] {
            if !number(v).is_some_and(|x| x >= 0.0) {
                return Err(unk(format!("{h}: missing capacity counts")));
            }
        }
        if !is_int(running.and_then(|r| get(r, "jobs"))) {
            return Err(unk(format!("{h}: noninteger running count")));
        }
    }
    let queues: Vec<&Vec<Value>> = [capacity, status].iter().filter_map(|d| get(d, "queued").and_then(Value::as_array)).collect();
    for q in &queues {
        if q.iter().any(|x| !x.is_object() || !truthy(get(x, "project_id")) || !truthy(get(x, "job_id"))) {
            return Err(unk("queue: missing project-qualified identity"));
        }
    }
    let ids: Vec<BTreeSet<(String, String)>> = queues.iter().map(|q| q.iter().map(ident).collect()).collect();
    if ids.iter().zip(&queues).any(|(i, q)| i.len() != q.len()) {
        return Err(unk("queue: duplicate project-qualified identity"));
    }
    if ids.first() != ids.get(1) {
        churn_queue = true;
        if !tolerate_churn {
            return Err(unk("queue changed between censuses; retry on the next scheduled pass"));
        }
    }
    Ok(Census { jobs, churn_running, churn_queue, down, silent, unread })
}

// ---------------------------------------------------------------------------------------------------------------
// The queue judgements.

enum Read {
    /// An authoritative global or caller constraint, never unused eligible room.
    Global,
    /// A per-node refusal this reader judges.
    Refused(Refusal),
    /// No reason, or a code this reader does not judge.
    Unknown,
    /// A CORE_BLOCKED reason of a shape this reader does not know: why.
    Unparsed(String),
}

fn census_hosts(nodes: &[Value]) -> BTreeSet<String> {
    nodes.iter().map(host_of).collect()
}

/// read_refusal: fabd's refusal of a queued job read against the census.
fn read_refusal(q: &Value, nodes: &[Value]) -> Read {
    let Some(reason) = s_of(get(q, "reason")).filter(|r| !r.trim().is_empty()) else { return Read::Unknown };
    if GLOBAL_WAITS.iter().any(|w| reason.starts_with(w)) {
        return Read::Global;
    }
    if !reason.starts_with("CORE_BLOCKED: placement: ") {
        return Read::Unknown;
    }
    let Some(r) = refusal(get(q, "reason"), &census_hosts(nodes)) else { return Read::Unknown };
    let Some(least) = r.least else {
        return Read::Unparsed("no \"needs N cores, F free on the N nodes it may use\" clause".into());
    };
    if !r.unread.is_empty() {
        return Read::Unparsed(format!(
            "head clause{} of no known shape: {}",
            if r.unread.len() == 1 { "" } else { "s" },
            cut(&r.unread.join("; "), 200)
        ));
    }
    if r.hosts.is_empty() {
        return Read::Unparsed("no clause names a census host".into());
    }
    if !least.is_finite() || least <= 0.0 || !number(get(q, "cores")).is_some_and(|c| least <= c) {
        return Read::Unparsed(format!("least {} is past the ask {}", g(least), py_opt(get(q, "cores"))));
    }
    Read::Refused(r)
}

fn free_of(n: &Value, k: &str) -> Option<f64> {
    number(sub(n, "free").and_then(|f| get(f, k)))
}

/// idle_candidates: Some(hosts with room fabd did not refuse), Some([]) for a global constraint, None for evidence that
/// cannot clear a page.
fn idle_candidates(q: &Value, nodes: &[Value]) -> Option<Vec<String>> {
    let r = match read_refusal(q, nodes) {
        Read::Global => return Some(Vec::new()),
        Read::Refused(r) => r,
        _ => return None,
    };
    let least = r.least.unwrap_or(f64::INFINITY);
    let rejected: BTreeSet<&str> = r.hosts.iter().map(|(h, _)| h.as_str()).collect();
    let pools: BTreeSet<String> = nodes.iter()
        .filter(|n| rejected.contains(host_of(n).as_str()) && truthy(get(n, "executor")))
        .map(|n| py_opt(get(n, "executor"))).collect();
    let room = |n: &Value, state: &str| {
        state_of(n) == Some(state) && !visited(n) && !rejected.contains(host_of(n).as_str())
            && (pools.is_empty() || pools.contains(&py_opt(get(n, "executor"))))
            && !truthy(get(n, "excluded")) && !truthy(get(n, "held"))
            && free_of(n, "cores").is_some_and(|c| c >= least)
    };
    let up: Vec<String> = nodes.iter().filter(|n| room(n, "UP")).map(host_of).collect();
    if up.is_empty() && nodes.iter().any(|n| room(n, "LATE") || room(n, "UNKNOWN")) {
        return None;
    }
    Some(up)
}

/// claimed(n): a node's claimed cores (running.claimed_cores, else running.cores), or None unread.
fn claimed(n: &Value) -> Option<f64> {
    let run = sub(n, "running");
    let v = match run.and_then(Value::as_object) {
        Some(m) if m.contains_key("claimed_cores") => m.get("claimed_cores"),
        Some(m) => m.get("cores"),
        None => None,
    };
    number(v)
}

/// A node's busy cores: fab's sum over the running jobs it could read one by one, or the node's own reading where
/// that says more.
fn busy(n: &Value) -> Option<f64> {
    let read = number(sub(n, "running").and_then(|r| get(r, "busy_cores")))?;
    let threads = number(get(n, "total_cores")).or_else(|| number(get(n, "online_cpus")));
    let node = number(sub(n, "gate_admission").and_then(|a| get(a, "busy_per_thread"))).zip(threads).map_or(0.0, |(per, threads)| ((per * threads) * 10.0).round() / 10.0);
    Some(read.max(node))
}

fn waited(q: &Value) -> f64 {
    number(get(q, "waited_s")).unwrap_or(0.0)
}

/// Python's sort key `(-waited_s, job_id)`.
fn by_wait(a: &&Value, b: &&Value) -> std::cmp::Ordering {
    waited(b).total_cmp(&waited(a)).then_with(|| py_opt(get(a, "job_id")).cmp(&py_opt(get(b, "job_id"))))
}

/// disk_holders: the claims holding `host`'s hot disk in a job.get's placement_disk, largest unpaid first, as words.
fn disk_holders(doc: &Value, host: &str, s: &Settings) -> Option<String> {
    let records = get(doc, "placement_disk").and_then(Value::as_array)?;
    let record = records.iter().find(|r| r.is_object() && s_of(get(r, "host")) == Some(host))?;
    let mut claims: Vec<&Value> = get(record, "claims").and_then(Value::as_array).into_iter().flatten().filter(|c| c.is_object()).collect();
    claims.sort_by(|a, b| {
        let key = |c: &Value| number(get(c, "unpaid_bytes")).map_or(0.0, |u| -u);
        key(a).total_cmp(&key(b))
    });
    let top = s.num("holders_per_node") as usize;
    let mb = |v: Option<&Value>| if is_int(v) { v.and_then(Value::as_i64).unwrap_or(0) >> 20 } else { 0 };
    let words: Vec<String> = claims.iter().take(top).map(|c| {
        let name = if truthy(get(c, "job_id")) { py_opt(get(c, "job_id")) } else { or_text(get(c, "key"), "UNKNOWN") };
        format!("{name} ({}, {}, {} MB unpaid of {} MB claimed, {})", or_text(get(c, "kind"), "kind UNKNOWN"),
            or_text(get(c, "source"), "source UNKNOWN"), mb(get(c, "unpaid_bytes")), mb(get(c, "claim_bytes")),
            or_text(get(c, "reading"), "reading UNKNOWN"))
    }).collect();
    if words.is_empty() {
        return Some("no claim listed".into());
    }
    let more = claims.len() as i64 - top as i64;
    Some(format!("{}{}", words.join(", "), if more > 0 { format!("; {more} more") } else { String::new() }))
}

/// Both placement alarms share one pass's queued snapshot. Failed reads count; cache hits never spend budget.
type QueueDocs = BTreeMap<(String, String), Res<Value>>;

fn queued_job<'a>(docs: &'a mut QueueDocs, q: &Value, limit: u64, get_job: &mut dyn FnMut(&Value) -> Res<Value>) -> Result<&'a Value, &'a str> {
    use std::collections::btree_map::Entry;
    let made = docs.len() as u64;
    let result = match docs.entry(ident(q)) {
        Entry::Occupied(hit) => hit.into_mut(),
        Entry::Vacant(miss) if made < limit => miss.insert(get_job(q)),
        Entry::Vacant(_) => return Err("job.get read budget (max_job_reads) exhausted"),
    };
    result.as_ref().map_err(|e| e.msg.as_str())
}

/// fast_idle_alarms: a node faster than the one carrying the most claimed cores, with room for a job's least, that fabd
/// refuses only for its hot disk or I/O pressure.
fn fast_idle_alarms(capacity: &Value, s: &Settings, docs: &mut QueueDocs, limit: u64,
    get_job: &mut dyn FnMut(&Value) -> Res<Value>) -> Alarms {
    let all: Vec<Value> = get(capacity, "nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    let nodes: Vec<&Value> = all.iter()
        .filter(|n| state_of(n) == Some("UP") && !truthy(get(n, "excluded")) && !truthy(get(n, "held")) && number(get(n, "core_speed")).is_some())
        .collect();
    let speed = |n: &Value| number(get(n, "core_speed")).unwrap_or(0.0);
    let mut slow: Option<&Value> = None;
    for n in nodes.iter().copied().filter(|n| claimed(n).is_some()) {
        let better = match slow {
            None => true,
            Some(m) => {
                let (a, b) = ((claimed(n), -speed(n), host_of(n)), (claimed(m), -speed(m), host_of(m)));
                a.0.unwrap_or(0.0).total_cmp(&b.0.unwrap_or(0.0)).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)).is_gt()
            }
        };
        if better {
            slow = Some(n);
        }
    }
    let Some(slow) = slow else { return Vec::new() };
    let mut queued: Vec<&Value> = get(capacity, "queued").and_then(Value::as_array).into_iter().flatten().collect();
    queued.sort_by(by_wait);
    let mut found: Found = Vec::new();
    for q in queued {
        if waited(q) < s.num("fast_idle_wait_min") * 60.0 {
            continue;
        }
        let Read::Refused(r) = read_refusal(q, &all) else { continue };
        for (host, clause) in &r.hosts {
            let Some(n) = nodes.iter().find(|n| host_of(n) == *host) else { continue };
            let Some(kind) = refusal_kind(clause) else { continue };
            let least = r.least.unwrap_or(f64::INFINITY);
            if speed(n) <= speed(slow) || !free_of(n, "cores").is_some_and(|c| c >= least) {
                continue;
            }
            let item = (q, r.clone(), kind, clause.clone());
            match found.iter_mut().find(|(h, _)| h == host) {
                Some((_, v)) => v.push(item),
                None => found.push((host.clone(), vec![item])),
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let mut alarms = Vec::new();
    for (host, waiting) in &found {
        let Some(n) = nodes.iter().find(|n| host_of(n) == *host) else { continue };
        let (q, _, kind, clause) = &waiting[0];
        let mut holders = None;
        if *kind == "disk" && !clause.contains("(placement.disk_claims)") {
            holders = Some(if clause.contains(" placement floor ") {
                "no job claim: its free disk is under the placement floor itself".to_owned()
            } else {
                "no job claim: its free disk is short of this job's own scratch need and the floor".to_owned()
            });
        } else if *kind == "disk" {
            let doc = queued_job(docs, q, limit, get_job);
            holders = Some(doc.ok().and_then(|d| disk_holders(d, host, s)).unwrap_or_else(|| {
                let why = match doc {
                    Err(msg) => msg.to_owned(),
                    Ok(d) if truthy(get(d, "error")) => py_opt(get(d, "error")),
                    Ok(_) => format!("no placement_disk record for {host}"),
                };
                format!("UNKNOWN (job.get {}: {why})", py_opt(get(q, "job_id")))
            }));
        }
        let jobs: Vec<String> = waiting.iter().map(|(j, jr, _, _)| format!("{} ({}, least {} of {}, {}m)",
            py_opt(get(j, "job_id")), py_opt(get(j, "project_id")), g(jr.least.unwrap_or(f64::NAN)), g(jr.most.unwrap_or(f64::NAN)),
            f0(waited(j) / 60.0))).collect();
        let mut lines = vec![
            format!("{host} (core speed {}) has {} free cores but fabd refuses it only for {}, while {} (core speed {}) carries the most claimed cores ({}); {} job(s) queued {}m or more fit there: {}",
                g(speed(n)), g(free_of(n, "cores").unwrap_or(f64::NAN)),
                if *kind == "disk" { "its hot disk" } else { "I/O pressure" }, host_of(slow), g(speed(slow)),
                g(claimed(slow).unwrap_or(f64::NAN)), waiting.len(), gv(s.val("fast_idle_wait_min")), jobs.join(", ")),
            format!("fabd on {host} for {}: {}", py_opt(get(q, "job_id")), cut(clause, 600)),
        ];
        if let Some(h) = holders {
            lines.push(format!("disk held by: {h}"));
        }
        alarms.push((format!("{FAST_IDLE_PREFIX}{host}"), lines.join("\n  ")));
    }
    alarms
}

/// keeps_off: whether fabd's refusal of one host (a Refusal.hosts clause, led by the host) keeps the job off that node
/// whatever its load.
fn keeps_off(clause: &str) -> bool {
    let why = clause.split_once(' ').map_or("", |(_, w)| w);
    KEPT_OFF.iter().any(|w| why.contains(w))
}

/// Only positive evidence from this pass: a refusal (including a timed floor), the hard floor list even when a
/// reserve yield replaced the refusal, or binding exclusions. Never infer a floor from a node's measured speed.
fn kept_off(q: &Value, hosts: &BTreeSet<String>) -> BTreeSet<String> {
    let mut off = BTreeSet::new();
    if let Some(r) = refusal(get(q, "reason"), hosts) {
        off.extend(r.hosts.into_iter().filter(|(_, clause)| keeps_off(clause)).map(|(h, _)| h));
    }
    let Some(place) = sub(q, "placement") else { return off };
    if let Some(floor) = get(place, "floor_kept_off").and_then(Value::as_array) {
        off.extend(floor.iter().filter_map(Value::as_str).filter(|h| hosts.contains(*h)).map(str::to_owned));
    }
    // An exclusion binds for the job's whole life ("avoiding", the wish that yields, keeps it off nothing).
    let waiting = sub(q, "queue").and_then(|doc| s_of(get(doc, "waiting_on"))).unwrap_or_default();
    for part in waiting.split("; ") {
        let Some((names, _)) = part.strip_prefix("excluding ").and_then(|s| s.split_once(" (FAB_EXCLUDE_HOSTS)")) else { continue };
        if !names.is_empty() && !names.contains('\n') {
            off.extend(names.split(", ").filter(|h| hosts.contains(*h)).map(str::to_owned));
        }
    }
    off
}

/// gate_job: fabd's own reading of land work, p0 or a LAND job.
fn gate_job(q: &Value) -> bool {
    s_of(get(q, "priority")) == Some("p0") || s_of(get(q, "kind")) == Some("LAND")
}

/// gate_line: one gate's page.
fn gate_line(q: &Value, nodes: &[Value], s: &Settings) -> String {
    let r = refusal(get(q, "reason"), &census_hosts(nodes)).unwrap_or_default();
    let (mut may, mut kept) = (Vec::new(), Vec::new());
    for (host, clause) in &r.hosts {
        let item = (host.clone(), cut(clause.split_once(' ').map_or("", |(_, w)| w), 240));
        if keeps_off(clause) { kept.push(item) } else { may.push(item) }
    }
    let terms: Vec<String> = r.head.iter().map(|c| cut(c, 240)).collect();
    let w = waited(q).trunc() as i64;
    let mut said = vec![format!("land gate {} ({}, {} {}) unplaced {}m{:02}s, past gate_blocked_page_s {}; fabd {}{}",
        py_opt(get(q, "job_id")), py_opt(get(q, "project_id")), or_text(get(q, "priority"), "no priority"),
        or_text(get(q, "kind"), "no kind"), w.div_euclid(60), w.rem_euclid(60), gv(s.val("gate_blocked_page_s")),
        r.code.clone().unwrap_or_else(|| "gave no refusal code".into()),
        if terms.is_empty() { String::new() } else { format!(": {}", terms.join("; ")) })];
    said.push(if may.is_empty() {
        "may use: UNKNOWN, fabd's reason names no node it may use".to_owned()
    } else {
        format!("may use ({}): {}", may.len(), may.iter().map(|(h, w)| format!("{h}: {w}")).collect::<Vec<_>>().join("; "))
    });
    if !kept.is_empty() {
        said.push(format!("kept off by its floor, pin or requires: {}",
            kept.iter().map(|(h, w)| format!("{h} ({w})")).collect::<Vec<_>>().join(", ")));
    }
    if let Some(doc) = sub(q, "queue") {
        if let Some(b) = get(doc, "blocker").filter(|b| b.is_object()) {
            let shown = if truthy(get(b, "refused")) { py_opt(get(b, "refused")) } else { py_str(b) };
            said.push(format!("queue.blocker: {}", cut(&shown, 300)));
        }
        if let Some(w) = s_of(get(doc, "waiting_on")).filter(|w| !w.is_empty()) {
            said.push(format!("waiting on: {}", cut(w, 240)));
        }
    }
    said.join("\n    ")
}

fn held_until_later(q: &Value, nodes: &[Value], now: f64) -> bool {
    let Some(host) = hard_pin(q).or_else(|| pin_wait(q).map(|w| w.0)) else { return false };
    let Some(node) = nodes.iter().find(|n| host_of(n) == host) else { return false };
    let holds = get(node, "holds").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let ends_later = |h: &Value| number(get(h, "expires_at")).is_some_and(|end| end > now);
    let booked = holds.iter().any(|h| s_of(get(h, "source")) == Some("book") && !truthy(get(h, "yielded")) && ends_later(h));
    // A node put to sleep inside its booking also has the sleep's own hold, which has no end: the booking's end is the one.
    let sleep = |h: &Value| booked && s_of(get(h, "reason")).is_some_and(|r| r.starts_with("node-power:"));
    (truthy(get(node, "held")) || booked) && !holds.is_empty() && holds.iter().all(|h| ends_later(h) || sleep(h))
}

/// How long a land gate must wait before paging: `gate_blocked_page_s`, or the soft floor's own patience when the
/// gate's reason says fabd is still holding for a faster node (`node.floor_patience_s N` / `placement.land.floor_patience_s N`).
fn gate_page_s(q: &Value, s: &Settings) -> f64 {
    let base = s.num("gate_blocked_page_s");
    let Some(reason) = s_of(get(q, "reason")) else { return base };
    let patience = ["node.floor_patience_s ", "placement.land.floor_patience_s "]
        .into_iter()
        .flat_map(|tag| reason.split(tag).skip(1))
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u64>().ok()
        })
        .max();
    patience.map_or(base, |n| base.max(n as f64))
}

/// A pin wait: (host, "held"|"excluded"|..., owner).
type PinWait = (String, String, String);

/// pin_wait: a queued job waiting only on its pin to a held or excluded node, from fabd's queue.blocker when the reply
/// carries the key, else from its reason (reason_pin_wait).
fn pin_wait(q: &Value) -> Option<PinWait> {
    if let Some(doc) = sub(q, "queue") {
        if let Some(b) = doc.as_object().and_then(|m| m.get("blocker")) {
            if !b.is_object() {
                return None;
            }
            return Some((py_opt(get(b, "host")), or_text(get(b, "node"), "held"), or_text(get(b, "owner"), "owner unknown")));
        }
    }
    reason_pin_wait(get(q, "reason"))
}

/// reason_pin_wait: fabd's exact placement shape for a pin to a held node, read from its reason.
fn reason_pin_wait(reason: Option<&Value>) -> Option<PinWait> {
    let mut text = strip_judged(s_of(reason)?.trim());
    if let Some((_, rest)) = code_head(text) {
        if rest.starts_with("placement: ") {
            text = rest;
        }
    }
    let clauses: Vec<&str> = text.strip_prefix("placement: ")?.split("; ").collect();
    let pinned: BTreeSet<&str> = clauses.iter().filter_map(|c| pin_clause(c)).map(|(_, h)| h).collect();
    if pinned.len() != 1 {
        return None;
    }
    let host = pinned.into_iter().next()?;
    let mut kept = None;
    for clause in &clauses {
        if pin_clause(clause).is_some_and(|(x, _)| x != host) {
            continue;
        }
        if *clause == format!("{host} is held") {
            kept = Some("held");
        } else if clause.starts_with(&format!("{host} is excluded by this fabd's configuration")) {
            kept = Some("excluded");
        } else if !(clause.split(' ').next() != Some(host) && clause.contains(" is excluded ")) {
            return None;
        }
    }
    kept.map(|k| (host.to_owned(), k.to_owned(), "owner not on this fabd release's wire".to_owned()))
}

type Found<'a> = Vec<(String, Vec<(&'a Value, Refusal, &'static str, String)>)>;
/// A held job: its wait, its line, the cores it needs at least and at most, and the nodes that hold it.
type Held<'a> = (f64, String, Option<f64>, Option<f64>, Vec<&'a Value>);
/// One post destination (room, seats) with the alarm keys and texts it carries.
type Group<'a> = ((String, Vec<String>), (Vec<&'a String>, Vec<String>));

fn pin_line(q: &Value, w: &PinWait, nodes: &[Value]) -> String {
    let hold = nodes.iter().find(|n| host_of(n) == w.0)
        .and_then(|n| get(n, "holds").and_then(Value::as_array).and_then(|h| h.first().cloned()));
    let by = match hold.as_ref().and_then(|h| s_of(get(h, "source"))) {
        Some("book") => "a fab book booking",
        Some("maint") => "a fab maint hold",
        Some(_) => "a hold",
        None if hold.is_some() => "a hold",
        None => "a holder not named here",
    };
    format!("waiting on its pin, not paged: {} ({}) {}m, pinned to {} ({} by {by})", py_opt(get(q, "job_id")),
        py_opt(get(q, "project_id")), f0(waited(q) / 60.0), w.0, w.1)
}

/// The seat names a page must not carry bare: every hold's holder and every queue.blocker owner in the reads, and the
/// settings' owner and gate seats (they are woken by the @mention a post leads with, never by the body).
fn seat_names(docs: &[&Value], s: &Settings) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    names.insert(s.text("owner"));
    names.extend(s.words("gate_seats"));
    for doc in docs {
        for n in get(doc, "nodes").and_then(Value::as_array).into_iter().flatten() {
            for h in get(n, "holds").and_then(Value::as_array).into_iter().flatten() {
                names.extend(s_of(get(h, "holder")).map(str::to_owned));
            }
        }
        for q in get(doc, "queued").and_then(Value::as_array).into_iter().flatten() {
            names.extend(sub(q, "queue").and_then(|d| sub(d, "blocker")).and_then(|b| s_of(get(b, "owner"))).map(str::to_owned));
        }
    }
    names.retain(|n| n.len() >= 3 && n.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c)));
    names
}

/// §text§ with every bare seat name (a whole token: no letter, digit, '-', '_' or '.' beside it) said as "its holder".
pub fn deaddress(text: &str, names: &BTreeSet<String>) -> String {
    let tokenish = |c: char| c.is_alphanumeric() || "-_.@".contains(c);
    let mut out = text.to_owned();
    for name in names {
        let mut from = 0;
        while let Some(at) = out[from..].find(name.as_str()).map(|a| a + from) {
            let end = at + name.len();
            let before = out[..at].chars().next_back();
            let after = out[end..].chars().next();
            if before.is_some_and(tokenish) || after.is_some_and(|c| c.is_alphanumeric() || "-_".contains(c)) {
                from = end;
                continue;
            }
            out.replace_range(at..end, "its holder");
            from = at + "its holder".len();
        }
    }
    out
}

/// pin_policy: the clauses of fabd's reason that name the pinned host's own refusal, else waiting_on.
fn pin_policy(q: &Value, host: &str) -> String {
    let reason = s_of(get(q, "reason")).unwrap_or("");
    // light_node::refusal emits a direct policy reason, not an uppercase placement code.
    // Match the whole host, including the possessive in unread probe messages.
    if reason.strip_prefix("light_node: ").and_then(|s| s.strip_prefix(host))
        .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with("'s "))
    {
        return cut(reason, 300);
    }
    let mut hosts: BTreeSet<String> = pin_clause_hosts(reason).into_iter().collect();
    hosts.insert(host.to_owned());
    let r = refusal(Some(&Value::String(reason.to_owned())), &hosts).unwrap_or_default();
    if let Some(kept) = r.host(host).filter(|k| !k.is_empty()) {
        return cut(kept, 300);
    }
    match sub(q, "queue").and_then(|d| s_of(get(d, "waiting_on"))).filter(|w| !w.is_empty()) {
        Some(w) => cut(w, 300),
        None => "policy UNKNOWN (fabd gave no reason)".into(),
    }
}

fn hard_pin_line(q: &Value, host: &str) -> String {
    format!("hard-pinned by its caller, judged apart: {} ({}) {}m, pinned to {host}; {}", py_opt(get(q, "job_id")),
        py_opt(get(q, "project_id")), f0(waited(q) / 60.0), pin_policy(q, host))
}

/// cores_of: a running job's claimed cores, its grant, else its cpu_millicores.
fn cores_of(j: &Value) -> f64 {
    match number(get(j, "grant")) {
        Some(g) if g > 0.0 => g,
        _ => number(get(j, "cpu_millicores")).unwrap_or(0.0) / 1000.0,
    }
}

// A site row is evidence only alongside the matching classified meter. with_queued drops
// that class if status no longer agrees with capacity, so a departed job cannot page.
fn site_oldest(capacity: &Value) -> Option<&Value> {
    use fleetd_bones::stack_pass::{queue_coverage, QueueCoverage};
    let row = capacity.get("placement")?.get("oldest_waiter")?;
    let site = match queue_coverage(capacity) {
        QueueCoverage::Complete(q) | QueueCoverage::Partial(q) => q,
        _ => return None,
    };
    let age = site.class?.fab_oldest_s?;
    (row.get("waited_s")?.as_f64()? == age && ["job_id", "project_id", "reason"].iter()
        .all(|k| row.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))).then_some(row)
}

/// holder_lines: why an old queue is old, per node that holds cores, then the oldest job's reason and the pin lines.
fn holder_lines(capacity: &Value, jobs: &[Value], s: &Settings, pins: &[String], site: Option<&Value>) -> Vec<String> {
    let top_n = s.num("holders_per_node") as usize;
    let mut held: Vec<Held> = Vec::new();
    for n in get(capacity, "nodes").and_then(Value::as_array).into_iter().flatten() {
        let host = host_of(n);
        let here: Vec<&Value> = jobs.iter().filter(|j| s_of(get(j, "host")) == Some(host.as_str())).collect();
        if here.is_empty() {
            continue;
        }
        let c = claimed(n);
        let busy = busy(n);
        held.push((c.unwrap_or(0.0), host, c, busy, here));
    }
    held.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut lines = Vec::new();
    for (_, host, c, busy, mut here) in held {
        here.sort_by(|a, b| {
            cores_of(b).total_cmp(&cores_of(a))
                .then_with(|| number(get(b, "age_s")).unwrap_or(0.0).total_cmp(&number(get(a, "age_s")).unwrap_or(0.0)))
                .then_with(|| py_opt(get(a, "job_id")).cmp(&py_opt(get(b, "job_id"))))
        });
        let named: Vec<String> = here.iter().take(top_n).map(|j| format!("{} ({}, serves {}, {} cores, asked {}m ago)", py_opt(get(j, "job_id")),
            py_opt(get(j, "project_id")), served_by(j), g(cores_of(j)),
            f0(number(get(j, "age_s")).unwrap_or(f64::NAN) / 60.0))).collect();
        let more = here.len() as i64 - top_n as i64;
        lines.push(format!("{host}: {} claimed, {} busy cores, {} job(s); top: {}{}", c.map_or("UNKNOWN".into(), g),
            busy.map_or("UNKNOWN".into(), g), here.len(), named.join(", "), if more > 0 { format!("; {more} more") } else { String::new() }));
    }
    let queued: Vec<&Value> = get(capacity, "queued").and_then(Value::as_array).into_iter().flatten().collect();
    let mut oldest: Option<&Value> = None;
    for q in &queued {
        let better = oldest.is_none_or(|o| waited(q).total_cmp(&waited(o)).then_with(|| py_opt(get(q, "job_id")).cmp(&py_opt(get(o, "job_id")))).is_gt());
        if better {
            oldest = Some(q);
        }
    }
    if let Some(o) = site.or(oldest) {
        let age = if site.is_some() { format!("{}s", f0(waited(o))) } else { format!("{}m", f0(waited(o) / 60.0)) };
        lines.push(format!("oldest queued {} ({}) {age}: {}", py_opt(get(o, "job_id")), py_opt(get(o, "project_id")),
            or_text(get(o, "reason"), "reason UNKNOWN")));
    }
    lines.extend(pins.iter().cloned());
    lines
}

// The numbers were already in capacity (running.claimed_cores, running.busy_cores, claim_by_reason) and old-queue
// printed them in its holder lines, but no key paged on the gap itself. The stack layer's "idle claimed cores" bar
// (fleetd-bones stack_pass::layers) sums the gap fleet-wide as a share and counts a node with any unsampled job as
// unread; this alarm judges each node and separates claims without a grant-release window, so it reads the same
// fields with its own per-node rule.
/// claims_idle_alarms: claims-idle:<host> for each UP node whose claimed cores stand claims_idle_gap_cores or more above
/// its busy cores while a job that may use that node (kept_off) has waited claims_idle_wait_min, naming the oldest such
/// job and what holds the claims (fabd's claim_by_reason). A node no old waiter may use pages neither leg.
/// sample_unavailable counts cores without a usable grant-release window, not jobs missing busy readings (busy_unread).
/// These cores page apart as claims-unread:<host>, only while the claims not busy could still reach the gap: a node whose
/// busy cores leave no room for one pages neither leg. A node whose claimed or busy cores are unread is no gap.
fn claims_idle_alarms(capacity: &Value, s: &Settings) -> Alarms {
    // The setting is in minutes; capacity's waited_s is in seconds.
    const SECS_PER_MIN: f64 = 60.0;
    let wait_min = s.num("claims_idle_wait_min");
    let gap = s.num("claims_idle_gap_cores");
    let nodes: Vec<Value> = get(capacity, "nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    let hosts = census_hosts(&nodes);
    let old: Vec<(&Value, BTreeSet<String>, Option<Refusal>)> = get(capacity, "queued").and_then(Value::as_array).into_iter().flatten()
        .filter(|q| waited(q) >= wait_min * SECS_PER_MIN).map(|q| (q, kept_off(q, &hosts), refusal(get(q, "reason"), &hosts))).collect();
    let mut alarms = Vec::new();
    for n in &nodes {
        if state_of(n) != Some("UP") || truthy(get(n, "excluded")) || truthy(get(n, "held")) {
            continue;
        }
        // Only the waiters that may use this node: idle claims here keep no other waiter waiting.
        let host = host_of(n);
        let mine: Vec<&Value> = old.iter().filter(|(_, off, _)| !off.contains(&host)).map(|(q, _, _)| *q).collect();
        // Of those, the waiters freed cores here would seat: fabd refused them here for cores, or named no refusal here.
        let for_cores: Vec<&Value> = old.iter().filter(|(_, off, r)| !off.contains(&host) && !r.as_ref().is_some_and(|r| r.apart_from_cores(&host)))
            .map(|(q, _, _)| *q).collect();
        let waiting_of = |them: &[&Value]| {
            // Python's max(old, key=(waited_s, job_id)): the longest wait, the greatest job id on a tie.
            them.iter().copied().max_by(|a, b| waited(a).total_cmp(&waited(b)).then_with(|| py_opt(get(a, "job_id")).cmp(&py_opt(get(b, "job_id")))))
                .map(|oldest| format!("{} job(s) waited {}m or more, oldest {} ({}) {}m", them.len(), gv(s.val("claims_idle_wait_min")),
                    py_opt(get(oldest, "job_id")), py_opt(get(oldest, "project_id")), f0(waited(oldest) / SECS_PER_MIN)))
        };
        let Some(waiting) = waiting_of(&mine) else { continue };
        let run = sub(n, "running");
        let (Some(held), Some(busy)) = (claimed(n), busy(n)) else { continue };
        let why = run.and_then(|r| sub(r, "claim_by_reason")).and_then(Value::as_object);
        let unread = number(why.and_then(|w| w.get("sample_unavailable"))).unwrap_or(0.0);
        // A job running less than its window is not judged yet, which is no fault (fabd keeps it apart from
        // sample_unavailable): its cores page neither leg, and it is not measured idle.
        let young = number(why.and_then(|w| w.get("young"))).unwrap_or(0.0);
        let claimed_idle = held - busy - unread - young;
        // Claims past the node's threads are no idle threads: what may be lent is at most its threads less its reserve
        // less what is busy. An unread thread count leaves the claimed gap as it was.
        let (threads, reserve) = (number(get(n, "total_cores")).or_else(|| number(get(n, "online_cpus"))), number(get(n, "reserve_cores")).unwrap_or(0.0));
        let physical = threads.map(|t| t - reserve - busy);
        let lendable = |claims: f64| physical.map_or(claims, |p| claims.min(p));
        let idle = lendable(claimed_idle);
        let mut named: Vec<(&String, f64)> = why.into_iter().flatten()
            .filter(|(k, _)| !matches!(k.as_str(), "sample_unavailable" | "young"))
            .filter_map(|(k, v)| number(Some(v)).filter(|v| *v > 0.0).map(|v| (k, v))).collect();
        named.sort_by(|a, b| a.0.cmp(b.0));
        let reasons = if named.is_empty() { "none named".to_owned() } else { named.iter().map(|(k, v)| format!("{k} {}", g(*v))).collect::<Vec<_>>().join(", ") };
        let reclaim = number(run.and_then(|r| get(r, "reclaimable_cores")));
        // The idle leg pages what someone can act on: a waiter freed cores here would seat, or claims fabd may reclaim.
        let idle_waiting = if for_cores.is_empty() { reclaim.filter(|r| *r > 0.0).map(|_| waiting.clone()) } else { waiting_of(&for_cores) };
        if let Some(idle_waiting) = idle_waiting.filter(|_| idle >= gap) {
            let reclaimable = reclaim.map_or_else(|| "UNKNOWN".to_owned(), g);
            let so = match (threads, physical) {
                (Some(t), Some(p)) if p < claimed_idle => format!("so {} idle of its {} threads less {} reserved ({} claimed but idle, past its threads)",
                    g(idle), g(t), g(reserve), g(claimed_idle)),
                _ => format!("so {} claimed but idle", g(idle)),
            };
            alarms.push((format!("{CLAIMS_IDLE_PREFIX}{host}"), format!(
                "{host}: {} cores claimed, {} busy, {so} (claims_idle_gap_cores {}) while {idle_waiting}; claims by reason: \
                 {reasons}; reclaimable {reclaimable}; {} cores without a usable grant-release window excluded from idle{}",
                g(held), g(busy), gv(s.val("claims_idle_gap_cores")), g(unread),
                if young > 0.0 { format!(", and {} young (under their window)", g(young)) } else { String::new() })));
        }
        // Unread claims can hide idle cores only among the claims not busy nor young, lendable as the idle leg reads them.
        if unread >= gap && lendable(claimed_idle + unread) >= gap {
            alarms.push((format!("{CLAIMS_UNREAD_PREFIX}{host}"), format!(
                "{host}: {} of {} claimed cores lack a usable grant-release window \
                 (claim_by_reason.sample_unavailable); reclaimability UNKNOWN while {waiting}; check sample span, gaps and freshness",
                g(unread), g(held))));
        }
    }
    alarms
}

/// The rule one refusal of `host` names, when it is one a reader can change.
fn kept_by(r: &Refusal, host: &str, reason: &str) -> Option<&'static str> {
    if reason.contains(&format!("land_reserve: {host} ")) {
        return Some("land_reserve");
    }
    let keyed = r.rules.iter().filter(|(h, _)| h == host).find_map(|(_, rule)| match rule.as_str() {
        "land_reserve" => Some("land_reserve"),
        "land_disk_reserve" | "disk_blocked" => Some("disk"),
        "memory_admission" | "memory_unread" => Some("memory"),
        "node_booked" => Some("booking"),
        _ => None,
    });
    keyed.or_else(|| {
        let clause = r.host(host)?;
        if clause.contains(PIN_PHRASE) || clause.contains("takes only pinned jobs") {
            return Some("pin");
        }
        clause.split("; ").any(|part| refusal_kind(part) == Some("disk")).then_some("disk")
    })
}

/// idle-box:<host>: the fastest UP node with idle_box_cores or more idle (the busy share fabd measured over its threads,
/// less its reserve) while a job has waited idle_wait_s and something kept it off this box, naming what did.
/// Nobody waiting is rest, whatever stands full elsewhere. A node held, excluded, under maintenance or in game mode is
/// not judged, and one its own claims fill is claims-idle's.
fn idle_box_alarm(capacity: &Value, s: &Settings) -> Option<(String, String)> {
    let nodes: Vec<Value> = get(capacity, "nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    let hosts = census_hosts(&nodes);
    let full = |n: &Value| claimed(n).zip(number(get(n, "budget_cores"))).is_some_and(|(c, b)| b > 0.0 && c >= b);
    let holds = |n: &Value| get(n, "holds").and_then(Value::as_array).cloned().unwrap_or_default();
    let idle = |n: &Value| {
        let busy = number(sub(n, "gate_admission").and_then(|a| get(a, "busy_per_thread")))?;
        let threads = number(get(n, "total_cores"))?;
        Some((threads * (1.0 - busy) - number(get(n, "reserve_cores")).unwrap_or(0.0)).floor())
    };
    let away = |n: &Value| state_of(n) != Some("UP") || off(n) || holds(n).iter().any(|h| s_of(get(h, "source")) == Some("maint")
        || s_of(get(h, "reason")).is_some_and(|r| r.starts_with("game")));
    let speed = |n: &Value| number(get(n, "core_speed"));
    let (node, speed_of, free) = nodes.iter().filter(|n| !away(n) && !full(n))
        .filter_map(|n| Some((n, speed(n)?, idle(n).filter(|i| *i >= s.num("idle_box_cores"))?)))
        .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| host_of(b.0).cmp(&host_of(a.0))))?;
    let host = host_of(node);
    let full_nodes: Vec<String> = nodes.iter().filter(|n| host_of(n) != host && state_of(n) == Some("UP") && full(n)).map(host_of).collect();
    let mut waiting: Vec<&Value> = get(capacity, "queued").and_then(Value::as_array).into_iter().flatten()
        .filter(|q| waited(q) >= s.num("idle_wait_s")).collect();
    waiting.sort_by(by_wait);
    if waiting.is_empty() {
        return None;
    }
    let mut kept: Vec<String> = holds(node).iter()
        .filter(|h| s_of(get(h, "source")) == Some("book") && number(get(h, "cores")).is_some_and(|c| c > 0.0))
        .map(|h| format!("booking ({} cores: {})", gv(get(h, "cores")), cut(s_of(get(h, "reason")).unwrap_or("no reason"), 120))).collect();
    for q in &waiting {
        let reason = s_of(get(q, "reason")).unwrap_or_default();
        let Some(r) = refusal(get(q, "reason"), &hosts) else { continue };
        let pinned = hard_pin(q).filter(|p| *p != host);
        let rule = pinned.as_ref().map(|_| "pin").or_else(|| kept_by(&r, &host, reason));
        let Some(words) = pinned.map(|p| format!("pinned to {p}")).or_else(|| r.host(&host).map(|c| cut(c, 160))).or_else(|| rule.map(|_| cut(reason, 160))) else {
            continue;
        };
        kept.push(format!("{} ({}: {words})", rule.unwrap_or("fabd's refusal"), py_opt(get(q, "job_id"))));
        break;
    }
    // Nothing here names the box to a waiter (no booking of its cores, and no waited job refused at it): the page would
    // say nothing anyone can act on, so this box stays quiet.
    if kept.is_empty() {
        return None;
    }
    let kept = kept.join("; ");
    let mut beside = Vec::new();
    if !full_nodes.is_empty() {
        beside.push(format!("{} full", full_nodes.join(", ")));
    }
    beside.push(format!("{} job(s) waiting", waiting.len()));
    Some((format!("{IDLE_BOX_PREFIX}{host}"), format!(
        "{host} (core speed {}) has had {} or more idle cores for {}m or more (now {}) while {}; kept off by: {kept}",
        g(speed_of), gv(s.val("idle_box_cores")), gv(s.val("idle_box_min")), g(free), beside.join(" and "))))
}

/// disk-warm-refused:<host>: a node with free cores (unclaimed plus reclaimable) at or over DISK_WARM_FREE_CORES while a
/// job waiting DISK_WARM_WAIT_S or more is refused there for its hot disk, its repo holding a warm slot there.
const DISK_WARM_PREFIX: &str = "disk-warm-refused:";
/// Free cores worth a page: a whole test run of the fleet fits in eight.
const DISK_WARM_FREE_CORES: f64 = 8.0;
/// Ten minutes: a shorter wait ends by itself when a run beside it gives its disk back.
const DISK_WARM_WAIT_S: f64 = 600.0;
/// The jobs one disk-warm line names (display only: discovery is bounded by the pass's job.get budget).
const DISK_WARM_NAMED: usize = 3;

/// A strict pin's hold of a node's hot disk (engine.rs PinHold, `<host> has N MB free on its hot disk, M MB of it kept for
/// strict pin ...`): disk freed cores do not give back, and a refusal that keeps no placement_disk record.
fn pin_disk_hold(part: &str) -> bool {
    part.contains(" MB free on its hot disk, ") && part.contains(" MB of it kept for strict pin ")
}

/// How fabd refused the job on `host` for its hot disk: Some(true) for a refusal that keeps its placement_disk record
/// (rule key disk_blocked or land_disk_reserve, or a disk refusal_kind clause), Some(false) for a strict pin's disk hold,
/// which keeps none (engine.rs: its record is not attached, so the disk-warm leg reads it as UNKNOWN), None for no disk refusal.
fn disk_refused(r: &Refusal, host: &str) -> Option<bool> {
    let parts = || r.host(host).into_iter().flat_map(|c| c.split("; "));
    if r.rules.iter().any(|(h, k)| h == host && matches!(k.as_str(), "disk_blocked" | "land_disk_reserve"))
        || parts().any(|part| refusal_kind(part) == Some("disk")) {
        return Some(true);
    }
    parts().any(pin_disk_hold).then_some(false)
}

// fast-idle names a disk refusal only on a node faster than the one carrying the most claimed cores, so a slow
// node's free cores beside its own warm slots paged nothing. This leg reports the reading; it judges no cause. The
// warm slot is placement's own reading: the placement_disk record fabd kept on the waiting job (engine.rs
// build_disk_refusal's warm_slot, scratch_need_on's WarmNeed).
/// disk_warm_alarms: disk-warm-refused:<host> from DISK_WARM_FREE_CORES on, naming the node's free cores and up to DISK_WARM_NAMED of the
/// waiting jobs found warm there, with their repo, its warm slot's bytes and the scratch need fabd charged them. Discovery
/// reads every disk-refused waiter's job.get, oldest first, within the shared budget (a warm slot is the waiting job's own
/// placement reading, never inferred from another job of its repo). A read that failed or was not made is UNKNOWN: a node
/// that found no warm job but left one unread goes into `uncertain`, which keeps its earlier page.
fn disk_warm_alarms(capacity: &Value, docs: &mut QueueDocs, limit: u64,
    get_job: &mut dyn FnMut(&Value) -> Res<Value>, uncertain: &mut BTreeSet<String>) -> Alarms {
    const MIB: u64 = 1 << 20;
    let nodes: Vec<Value> = get(capacity, "nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    let hosts = census_hosts(&nodes);
    let mut old: Vec<&Value> = get(capacity, "queued").and_then(Value::as_array).into_iter().flatten()
        .filter(|q| waited(q) >= DISK_WARM_WAIT_S).collect();
    old.sort_by(by_wait);
    let refused: Vec<(&Value, Refusal)> = old.into_iter().filter_map(|q| refusal(get(q, "reason"), &hosts).map(|r| (q, r))).collect();
    let mut alarms = Vec::new();
    for n in &nodes {
        if state_of(n) != Some("UP") || truthy(get(n, "excluded")) || truthy(get(n, "held")) {
            continue;
        }
        let host = host_of(n);
        let unclaimed = free_of(n, "cores").unwrap_or(0.0);
        let reclaim = number(sub(n, "running").and_then(|r| get(r, "reclaimable_cores"))).unwrap_or(0.0);
        if unclaimed + reclaim < DISK_WARM_FREE_CORES {
            continue;
        }
        let record = |d: &Value| get(d, "placement_disk").and_then(Value::as_array)
            .and_then(|a| a.iter().find(|r| s_of(get(r, "host")) == Some(host.as_str()))).cloned();
        let warm_of = |rec: &Value| sub(rec, "warm_slot").filter(|w| number(get(w, "held_bytes")).is_some_and(|b| b > 0.0)).cloned();
        let (mut warm, mut unknown): (Vec<(&Value, Value, Value)>, usize) = (Vec::new(), 0);
        for (q, r) in &refused {
            match disk_refused(r, &host) {
                None => continue,
                Some(false) => {
                    unknown += 1;
                    continue;
                }
                Some(true) => {}
            }
            let doc = queued_job(docs, q, limit, get_job).ok();
            // No document, or no record for this node on a refusal that keeps one: UNKNOWN, never "no warm slot".
            match doc.and_then(&record) {
                None => unknown += 1,
                Some(rec) => if let Some(w) = warm_of(&rec) {
                    warm.push((*q, rec, w));
                },
            }
        }
        let key = format!("{DISK_WARM_PREFIX}{host}");
        if warm.is_empty() {
            if unknown > 0 {
                uncertain.insert(key);
            }
            continue;
        }
        let mb = |v: Option<&Value>| number(v).map_or_else(|| "UNKNOWN".to_owned(), |b| ((b as u64) / MIB).to_string());
        let named: Vec<String> = warm.iter().take(DISK_WARM_NAMED).map(|(q, rec, w)| format!(
            "{} ({}, repo {}, warm slot {} holds {} MB, charged scratch need {} MB, required {} MB of {} MB free, {}m)",
            py_opt(get(q, "job_id")), py_opt(get(q, "project_id")), py_opt(get(q, "repo_id")), py_opt(get(w, "slot")),
            mb(get(w, "held_bytes")), mb(get(rec, "need_bytes")), mb(get(rec, "required_bytes")), mb(get(rec, "free_bytes")),
            f0(waited(q) / 60.0))).collect();
        let more = warm.len().saturating_sub(DISK_WARM_NAMED);
        alarms.push((key, format!(
            "{host}: {} free cores ({} unclaimed, {} reclaimable; {DISK_WARM_FREE_CORES} is the line) while {} job(s) waited {}s or more \
             refused there for its hot disk, their repo holding a warm slot there: {}{}{}",
            g(unclaimed + reclaim), g(unclaimed), g(reclaim), warm.len(), g(DISK_WARM_WAIT_S), named.join(", "),
            if more > 0 { format!("; {more} more") } else { String::new() },
            if unknown > 0 { format!("; {unknown} more disk-refused here UNKNOWN (job.get failed or past max_job_reads)") } else { String::new() })));
    }
    alarms
}

/// The pass's alarms, in the order the Python inserted them (its posts list them in this order).
type Alarms = Vec<(String, String)>;

fn put(alarms: &mut Alarms, key: String, text: String) {
    match alarms.iter_mut().find(|(k, _)| *k == key) {
        Some((_, t)) => *t = text,
        None => alarms.push((key, text)),
    }
}

/// `capacity` with `kept` as its queued rows and a `meter.queue` that says the same. The rows taken out leave the
/// judged queue, count and visible alike; rows a grant scope hid stay hidden, and the oldest wait is re-read from
/// the kept rows, or unknown while hidden rows remain. A meter fabd sent malformed or self-contradicting stays so,
/// for the stack door to name.
fn with_queued(capacity: &Value, kept: Vec<Value>) -> Value {
    let mut cap = capacity.clone();
    let Some(m) = cap.as_object_mut() else { return cap };
    let removed = m.get("queued").and_then(Value::as_array).map_or(0, Vec::len).saturating_sub(kept.len()) as u64;
    if removed > 0 {
        use fleetd_bones::stack_pass::{queue_coverage, QueueCoverage};
        if let Some(q) = m.get_mut("meter").and_then(|v| v.get_mut("queue")).and_then(Value::as_object_mut) {
            // Subtract from both reported numbers even on a mismatch. Underflow is invalid (null), not a healthy zero.
            for key in ["count", "visible"] {
                if let Some(n) = q.get(key).and_then(Value::as_u64) {
                    q.insert(key.into(), json!(n.checked_sub(removed)));
                }
            }
            // fabd's site-wide class (fab_count + caller_held_count == count, with their ages) cannot be re-derived
            // for a copy that took rows out: a valid one is dropped, so the door judges the kept rows as it does
            // a meter without a class; a malformed one stays for the door to name.
            const CLASS: [&str; 5] = ["fab_count", "fab_oldest_s", "fab_p95_s", "caller_held_count", "caller_held_oldest_s"];
            match queue_coverage(capacity) {
                QueueCoverage::Complete(_) => {
                    let oldest = kept.iter().filter_map(|q| number(get(q, "waited_s"))).fold(0.0, f64::max);
                    q.insert("oldest_s".into(), json!(oldest));
                    CLASS.iter().for_each(|k| { q.remove(*k); });
                }
                QueueCoverage::Partial(_) => {
                    q.insert("oldest_s".into(), Value::Null);
                    CLASS.iter().for_each(|k| { q.remove(*k); });
                }
                QueueCoverage::Invalid(_) | QueueCoverage::Legacy => {} // Do not overwrite a malformed age.
            }
        }
    }
    m.insert("queued".into(), Value::Array(kept));
    cap
}

/// How long the attempt that runs now has run, from a job.get: since its `started_ms`, the start fabd counts its
/// wall from. None when the answer names no such start.
fn running_s(job: &Value, now: f64) -> Option<f64> {
    let current = s_of(get(job, "current_attempt_id"))?;
    let attempt = get(job, "attempts")?.as_array()?.iter().find(|a| s_of(get(a, "attempt_id")) == Some(current))?;
    Some(now - number(get(attempt, "started_ms"))? / 1000.0)
}

/// queue_alarms: every queue judgement over the census. `pin_waiting` collects the pin lines as they are found (an
/// UNKNOWN later in the pass keeps them, as the Python's list does).
#[allow(clippy::too_many_arguments)]
fn queue_alarms(capacity: &Value, jobs: &[Value], s: &Settings, now: f64, get_job: &mut dyn FnMut(&Value) -> Res<Value>,
    uncertain_idle: &mut BTreeSet<String>, pin_waiting: &mut Vec<String>) -> Res<Alarms> {
    let mut alarms: Alarms = Vec::new();
    let queued: Vec<Value> = get(capacity, "queued").and_then(Value::as_array).cloned().unwrap_or_default();
    let nodes: Vec<Value> = get(capacity, "nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    for q in &queued {
        if !truthy(get(q, "job_id")) || !number(get(q, "waited_s")).is_some_and(|w| w >= 0.0) {
            return Err(unk("queue: missing identity or wait age"));
        }
    }
    for q in queued.iter().filter(|q| gate_job(q) && waited(q) >= gate_page_s(q, s) && !held_until_later(q, &nodes, now)) {
        put(&mut alarms, format!("{GATE_PREFIX}{}:{}", py_opt(get(q, "project_id")), py_opt(get(q, "job_id"))), gate_line(q, &nodes, s));
    }
    let uncleaned: Vec<String> = nodes.iter().filter_map(|n| s_of(n.get("gc").and_then(|g| g.get("error"))).map(|e| format!("{}: {e}", host_of(n)))).collect();
    if uncleaned.len() > 1 {
        put(&mut alarms, "gc-failing".into(), format!("node cleaning fails on {} nodes, and their disks fill until it runs again:\n  {}", uncleaned.len(), uncleaned.join("\n  ")));
    }
    let mut order: Vec<(usize, &Value)> = queued.iter().enumerate().collect();
    order.sort_by(|a, b| by_wait(&a.1, &b.1));
    let mut pins: Vec<(usize, String)> = order.iter().filter_map(|(i, q)| pin_wait(q).map(|w| (*i, pin_line(q, &w, &nodes)))).collect();
    let held: BTreeSet<usize> = pins.iter().map(|(i, _)| *i).collect();
    let hard: Vec<(usize, String)> = order.iter().filter(|(i, _)| !held.contains(i))
        .filter_map(|(i, q)| hard_pin(q).map(|h| (*i, hard_pin_line(q, &h)))).collect();
    pins.extend(hard.iter().cloned());
    let pinned: BTreeSet<usize> = pins.iter().map(|(i, _)| *i).collect();
    let open: Vec<Value> = queued.iter().enumerate().filter(|(i, _)| !pinned.contains(i)).map(|(_, q)| q.clone()).collect();
    let cap = with_queued(capacity, open.clone());
    pin_waiting.extend(pins.iter().map(|(_, l)| l.clone()));
    let late: Vec<&String> = hard.iter().filter(|(i, _)| waited(&queued[*i]) >= s.num("pinned_wait_min") * 60.0).map(|(_, l)| l).collect();
    if !late.is_empty() {
        let mut lines = vec![format!("{} hard-pinned job(s) waited {}m or more on their pinned node's own policy; no other node may take them (the caller's pin):",
            late.len(), gv(s.val("pinned_wait_min")))];
        lines.extend(late.iter().map(|l| (*l).clone()));
        put(&mut alarms, "pinned-wait".into(), lines.join("\n  "));
    }
    let mut req = Map::new();
    // The stack already separates caller-held rows. Keep the full class for a site reading,
    // even when the only locally visible jobs are pins.
    let site = site_oldest(capacity);
    req.insert("capacity".into(), if site.is_some() { capacity.clone() } else { cap.clone() });
    req.insert("now".into(), json!(now));
    req.insert("at".into(), json!(now));
    req.insert("queue_wait_max_min".into(), s.val("queue_wait_min").cloned().unwrap_or(Value::Null));
    let judged = crate::fab_eval::eval_stack(&req)
        .map_err(|why| unk_c(format!("fab-eval stack: exit 2: fleetd fab-eval stack: {why}"), "fab-eval"))?;
    let summary = get(&judged, "summary").cloned().unwrap_or(Value::Null);
    let Some(item) = get(&judged, "items").and_then(Value::as_array).into_iter().flatten().find(|i| s_of(get(i, "item")) == Some("unplaced jobs")) else {
        return Err(unk_c("", "error:StopIteration"));
    };
    let Some(oldest_wait) = number(get(&summary, "oldest_wait_s")) else {
        return Err(unk_c("fab-eval stack: no oldest wait in its summary", "fab-eval"));
    };
    if (site.is_some() || !open.is_empty()) && site.map_or(oldest_wait, waited) >= s.num("queue_wait_min") * 60.0 {
        let pin_lines: Vec<String> = pins.iter().map(|(_, l)| l.clone()).collect();
        let mut lines = vec![format!("{}; core holders by node:", py_opt(get(item, "reading")))];
        lines.extend(holder_lines(&cap, jobs, s, &pin_lines, site));
        put(&mut alarms, "old-queue".into(), lines.join("\n  "));
    }
    if !open.is_empty() {
        let mut unparsed = Vec::new();
        for q in &open {
            if waited(q) < s.num("idle_wait_s") {
                continue;
            }
            if let Read::Unparsed(why) = read_refusal(q, &nodes) {
                unparsed.push(format!("{} ({}) {}m: {why}; fabd reason: {}", py_opt(get(q, "job_id")), py_opt(get(q, "project_id")),
                    f0(waited(q) / 60.0), cut(s_of(get(q, "reason")).unwrap_or(""), 400)));
            }
            let key = format!("idle-capacity:{}:{}", py_opt(get(q, "project_id")), py_opt(get(q, "job_id")));
            match idle_candidates(q, &nodes) {
                None => {
                    uncertain_idle.insert(key);
                }
                Some(c) if !c.is_empty() => put(&mut alarms, key, format!(
                    "{} waits while {} have candidate cores; fabd reason: {}. Check placement requirements; free cores alone do not prove eligibility.",
                    py_opt(get(q, "job_id")), c.join(","), or_text(get(q, "reason"), "UNKNOWN"))),
                Some(_) => {}
            }
        }
        if !unparsed.is_empty() {
            let mut lines = vec![format!("{} queued job(s) carry a CORE_BLOCKED reason this alarm cannot read, so their idle-capacity and fast-idle checks are UNKNOWN; teach fabcap.refusal the shape:", unparsed.len())];
            lines.extend(unparsed);
            put(&mut alarms, UNPARSED_KEY.into(), lines.join("\n  "));
        }
    }
    let max_reads = s.num("max_job_reads").max(0.0) as u64;
    let mut docs = QueueDocs::new();
    let fast = if open.is_empty() { Vec::new() } else { fast_idle_alarms(&cap, s, &mut docs, max_reads, get_job) };
    // Reserve fresh long-run reads before disk-warm discovery. Cached placement readings still cost nothing.
    let long_runs = jobs.iter().filter(|j| number(get(j, "age_s")).is_some_and(|a| a >= s.num("long_run_min") * 60.0)).count() as u64;
    let warm_alarms = if open.is_empty() { Vec::new() } else { disk_warm_alarms(&cap, &mut docs, max_reads.saturating_sub(long_runs), get_job, uncertain_idle) };
    let mut made = docs.len() as u64;
    drop(docs);
    for (k, t) in fast.into_iter().chain(claims_idle_alarms(&cap, s)).chain(idle_box_alarm(&cap, s)).chain(warm_alarms) {
        put(&mut alarms, k, t);
    }
    for j in jobs.iter().filter(|j| s_of(get(j, "state")) != Some("UNKNOWN")) { // silent_node_alarms names those
        let Some(age) = number(get(j, "age_s")).filter(|a| *a >= 0.0) else {
            return Err(unk(format!("{}: missing job age", py_opt(get(j, "job_id")))));
        };
        if age < s.num("long_run_min") * 60.0 { // asked for since then, so it cannot have run longer: no job.get
            continue;
        }
        if made >= max_reads {
            return Err(unk("long-job read budget exhausted; prior alarms retained"));
        }
        made += 1;
        let d = get_job(j)?;
        if ident(&d) != ident(j) {
            return Err(unk("job.get identity mismatch"));
        }
        if get(&d, "terminal") == Some(&Value::Bool(true)) || s_of(get(&d, "state")).is_some_and(|st| FINAL_STATES.contains(&st)) {
            continue;
        }
        match s_of(get(&d, "state")) {
            Some("RUNNING") => {}
            Some("DISPATCHED" | "ACCEPTED" | "UNKNOWN") => continue, // it does not run yet, or its node went silent since
            _ => return Err(unk(format!("{}: no current running observation", py_opt(get(j, "job_id"))))),
        }
        let Some(ran) = running_s(&d, now).filter(|r| *r >= s.num("long_run_min") * 60.0) else {
            continue;
        };
        let wall = number(sub(&d, "resources").and_then(|r| get(r, "wall_ms")));
        let declared = wall.filter(|w| *w > 0.0).map(|w| w / 1000.0);
        if declared.is_some_and(|dcl| ran < s.num("declared_factor") * dcl) {
            continue;
        }
        let busy = sub(&d, "busy");
        let cores = number(busy.and_then(|b| get(b, "cores")));
        let working = cores.is_some_and(|c| c >= s.num("busy_cpu_s_per_min") / 60.0);
        let hint = if working {
            "Still using CPU, so probably working; ask its launcher for its expected length and declare --wall-min for the next run. Do not infer a wedge or kill it."
        } else {
            "CPU progress UNKNOWN or low; inspect fab job get and fab log. The native silence watchdog owns hang decisions; this alarm never kills."
        };
        put(&mut alarms, format!("long-run:{}:{}", py_opt(get(j, "project_id")), py_opt(get(j, "job_id"))),
            format!("{} on {}, serves {}, running {} min, asked {} min ago. {hint}", py_opt(get(j, "job_id")), py_opt(get(j, "host")),
                served_by(j), f0(ran / 60.0), f0(age / 60.0)));
    }
    Ok(alarms)
}

/// silent-node:<host>: the jobs that wait for a node to say what became of their run. fabd settles each one when the node answers
/// (`JobEngine::settle_silent`) and never by the time, so a node that stays away holds them until somebody hears of it.
fn silent_node_alarms(silent: &[(String, Vec<Value>)]) -> Alarms {
    silent.iter().map(|(host, jobs)| {
        let mut lines = vec![format!("{host} has not answered for so long that {} job(s) on it stand UNKNOWN: nobody knows whether their runs ended, so none starts again. Bring {host} back and they settle by themselves; `fab job cancel JOB` gives one up:", jobs.len())];
        lines.extend(jobs.iter().map(|j| format!("{}, serves {}, asked {} min ago", py_opt(get(j, "job_id")), served_by(j), f0(number(get(j, "age_s")).unwrap_or(0.0) / 60.0))));
        (format!("silent-node:{host}"), lines.join("\n  "))
    }).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// One pass, its state, and its delivery.

fn set(state: &mut Map<String, Value>, k: &str, v: Value) {
    state.insert(k.to_owned(), v);
}

fn strings(v: impl IntoIterator<Item = String>) -> Value {
    Value::Array(v.into_iter().map(Value::String).collect())
}

/// A pause on dispatch that has stood this long is paged: "older than 2 minutes", less the 2 min timer's slack.
const PAUSE_PAGE_S: f64 = 110.0;
const PAUSE_KEY: &str = "dispatch-paused";

/// No job is placed anywhere while dispatch is paused, and fabd's reason on each queued job names who paused it.
fn dispatch_pause_alarm(state: &mut Map<String, Value>, capacity: &Value, now: f64) -> Option<(String, String)> {
    let reason = get(capacity, "queued").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|q| s_of(get(q, "reason"))).find(|r| r.contains("dispatch paused by "));
    let Some(reason) = reason else {
        state.remove("dispatch_paused_since");
        return None;
    };
    let since = number(state.get("dispatch_paused_since")).unwrap_or(now);
    set(state, "dispatch_paused_since", json!(since));
    (now - since >= PAUSE_PAGE_S).then(|| (PAUSE_KEY.to_owned(),
        format!("dispatch has been paused for {} min or more, and no job is placed: {}", f0((now - since) / 60.0), cut(reason, 500))))
}

/// pass_once (the queue kind): -> (the kind's new state, the alarms, UNKNOWN, that UNKNOWN is the pass's answer: only
/// some nodes' probes, or a read not made held under unknown_passes).
/// One pass -> (state, alarms, unknown, answered, judged): `judged` is that the alarms were judged, so those not
/// retained may clear though some node is UNKNOWN.
fn pass_once(s: &Settings, old: &Value, host: &mut dyn Host) -> (Map<String, Value>, Alarms, bool, bool, bool) {
    let mut state = old.as_object().cloned().unwrap_or_default();
    for k in ["retained", "churn", "pin_waiting", "down"] {
        set(&mut state, k, json!([]));
    }
    let mut pin_waiting: Vec<String> = Vec::new();
    let mut fab = Fab { argv: None };
    let mut names = seat_names(&[], s);
    let mut fabd: Option<Value> = None;
    let mut unread: Option<Unknown> = None;
    let result = (|| -> Res<Alarms> {
        let cap = fab.read(s, host, &["capacity", "--json"])?;
        fabd = get(&cap, "fabd").filter(|f| f.is_object()).cloned();
        let status = fab.read(s, host, &["status", "--json", "--limit", "0"])?;
        names = seat_names(&[&cap, &status], s);
        let now = host.now();
        let c = census(&cap, &status, now, s, true, host)?;
        let mut down = c.down.clone();
        down.sort();
        set(&mut state, "down", strings(down.iter().map(|(h, why)| format!("{h}: UNKNOWN, not judged ({why})"))));
        let churn = [("queue", c.churn_queue), ("running", c.churn_running)];
        set(&mut state, "churn", strings(churn.iter().filter(|(_, on)| *on).map(|(k, _)| (*k).to_owned())));
        let posted: Vec<String> = state.get("posted").and_then(Value::as_object).map(|m| m.keys().cloned().collect()).unwrap_or_default();
        let held_on = |k: &str| (c.churn_running && k.starts_with("long-run:"))
            || (c.churn_queue && (["old-queue", "pinned-wait", PAUSE_KEY, UNPARSED_KEY].contains(&k)
                || k.starts_with("idle-capacity:") || k.starts_with(GATE_PREFIX) || k.starts_with(FAST_IDLE_PREFIX)
                || k.starts_with(DISK_WARM_PREFIX)));
        let mut retained: BTreeSet<String> = posted.iter().filter(|k| held_on(k)).cloned().collect();
        set(&mut state, "retained", strings(retained.iter().cloned()));
        let common: BTreeSet<(String, String)> = get(&status, "queued").and_then(Value::as_array).into_iter().flatten().map(ident).collect();
        let kept: Vec<Value> = get(&cap, "queued").and_then(Value::as_array).into_iter().flatten().filter(|q| common.contains(&ident(q))).cloned().collect();
        let nodes_unread = c.unread.as_ref().map_or(&[][..], |e| &e.nodes);
        retained.extend(posted.iter().filter(|k| about(k, nodes_unread)).cloned());
        let cap = without_readings(&with_queued(&cap, kept), nodes_unread);
        unread = c.unread.clone();
        let paused = dispatch_pause_alarm(&mut state, &cap, now);
        let mut uncertain = BTreeSet::new();
        let mut get_job = |j: &Value| fab.read(s, host, &["job", "get", &py_opt(get(j, "job_id")), "--project", &py_opt(get(j, "project_id"))]);
        let alarms = queue_alarms(&cap, &c.jobs, s, now, &mut get_job, &mut uncertain, &mut pin_waiting);
        // pin_waiting is the Python's state list, filled as found: an UNKNOWN after it keeps what was found.
        let mut alarms = alarms?;
        alarms.extend(silent_node_alarms(&c.silent));
        alarms.extend(paused);
        retained.extend(posted.iter().filter(|k| uncertain.contains(*k)).cloned());
        set(&mut state, "retained", strings(retained));
        Ok(alarms)
    })();
    set(&mut state, "pin_waiting", strings(pin_waiting.iter().map(|l| deaddress(l, &names))));
    let result = result.map(|alarms| alarms.into_iter().map(|(k, t)| (k, deaddress(&t, &names))).collect::<Alarms>());
    let hold = (s.num("unknown_passes") as i64).max(1);
    let (since_restart, only_start) = fabd_restart(&mut state, fabd, hold);
    let old_nodes = state.remove("unknown_nodes");
    // A read that could not be made (fabd's gateway refused or timed out, as on every release's planned restart)
    // reads nothing: its streak runs across both such causes, and each node probe's count is kept, not reset.
    let unmade = |cause: &str| UNMADE.contains(&cause);
    // Whether this pass's fab read was made at all, kept beside the streak over the passes before this one (the last 2
    // * hold - 2): one made pass ends the streak, and a read that fails every other pass never held it, and stayed
    // exit 0 with no page for good. An unmade pass is blind when unmade passes fill `hold` of those and this one.
    let unmade_now = matches!(&result, Err(e) if e.nodes.is_empty() && unmade(&e.cause));
    let keep = (2 * hold - 2).max(0) as usize;
    let mut recent: Vec<u8> = state.get("unmade_recent").and_then(Value::as_array)
        .map(|a| {
            let start = a.len().saturating_sub(keep);
            a[start..].iter().map(|v| u8::from(v.as_i64() == Some(1))).collect()
        }).unwrap_or_default();
    let filled = recent.iter().map(|&u| usize::from(u)).sum::<usize>() + usize::from(unmade_now);
    let looked = recent.len() + 1;
    recent.push(u8::from(unmade_now));
    if recent.len() > keep {
        recent.drain(..recent.len() - keep);
    }
    set(&mut state, "unmade_recent", json!(recent));
    // The window still holds an unmade pass: the unknown alarm's page stays inside its repeat bound across a made pass.
    set(&mut state, "unknown_held", json!(recent.contains(&1)));
    let judged = result.is_ok();
    let (mut alarms, e) = match result {
        Ok(alarms) => (alarms, unread),
        Err(e) => (Vec::new(), Some(e)),
    };
    match e {
        None => {
            set(&mut state, "unknown", json!(false));
            set(&mut state, "unknown_passes", json!(0));
            state.remove("unknown_cause");
            state.remove("unknown_pages");
            (state, alarms, false, false, true)
        }
        Some(e) => {
            let (passes, held) = if e.nodes.is_empty() {
                let same = s_of(state.get("unknown_cause")).is_some_and(|prev| prev == e.cause
                    || (prev.starts_with("probe-") && e.cause.starts_with("probe-")) || (unmade(prev) && unmade(&e.cause)));
                if unmade(&e.cause) {
                    if let Some(nodes) = old_nodes.clone() {
                        set(&mut state, "unknown_nodes", nodes);
                    }
                }
                let passes = if same { state.get("unknown_passes").and_then(Value::as_i64).unwrap_or(0).saturating_add(1) } else { 1 };
                (passes, format!("held {passes} consecutive {}", passes_word(passes)))
            } else {
                let held = node_holds(&e.nodes, old_nodes.as_ref(), since_restart, hold);
                set(&mut state, "unknown_nodes", Value::Object(held.iter().map(|(h, n, _)| (h.clone(), json!(n))).collect()));
                let passes = held.iter().filter(|(_, _, warming)| !warming).map(|(_, n, _)| *n).max().unwrap_or(0);
                (passes, held_words(&held, since_restart, only_start))
            };
            set(&mut state, "unknown", json!(true));
            set(&mut state, "unknown_passes", json!(passes));
            set(&mut state, "unknown_cause", json!(e.cause));
            // Blind by the window, not only by the streak: the page goes out though the streak is short.
            let blind = unmade_now && filled as i64 >= hold;
            set(&mut state, "unknown_pages", json!(blind));
            // A pure streak keeps its words; a spell a made pass broke says how many of the last passes were unmade.
            let said = if unmade_now && (filled as i64) > passes {
                format!("unmade in {filled} of the last {looked} {}", passes_word(looked as i64))
            } else {
                held
            };
            let whose = if judged { " for those nodes only" } else { "" };
            let text = deaddress(&format!("UNKNOWN: {}; {said}; prior alarms retained, not cleared{whose}", e.msg), &names);
            // The pass's answer, not its failure: some nodes' probes unread, or a read not made held under the bound.
            let answered = e.partial || (unmade(&e.cause) && !blind);
            alarms.push(("unknown".to_owned(), text));
            (state, alarms, true, answered, judged)
        }
    }
}

/// The capacity answer as the queue judgements read it: an unread node's row says UNKNOWN, so no leg judges it.
fn without_readings(capacity: &Value, unread: &[String]) -> Value {
    let mut cap = capacity.clone();
    for n in cap.get_mut("nodes").and_then(Value::as_array_mut).into_iter().flatten() {
        if unread.contains(&host_of(n)) {
            n["state"] = json!("UNKNOWN");
        }
    }
    cap
}

/// Whether an alarm key is about one of these nodes.
fn about(key: &str, hosts: &[String]) -> bool {
    [FAST_IDLE_PREFIX, CLAIMS_IDLE_PREFIX, CLAIMS_UNREAD_PREFIX, IDLE_BOX_PREFIX, DISK_WARM_PREFIX].iter()
        .any(|p| key.strip_prefix(p).is_some_and(|h| hosts.iter().any(|u| u == h)))
}

/// The causes of a fab read that could not be made at all (no answer, a refusal, a timeout, no way to reach fabd), as
/// distinct from an answer that does not read: the alarm is blind, not failed, until they hold unknown_passes passes.
const UNMADE: [&str; 2] = ["fab-read", "fabd-reach"];

fn passes_word(n: i64) -> &'static str {
    if n == 1 { "pass" } else { "passes" }
}

/// fabd_restart: passes since fabd's identity (capacity's `fabd`: its release commit and policy digest) last changed,
/// 0 when it changed this pass, capped at the hold; None when no change has been seen. The identity holds fabd's own start
/// (started_at_ms), so a restart on the same release and policy counts, and the second answer says it was only that. A
/// pass that read no identity keeps the old one.
fn fabd_restart(state: &mut Map<String, Value>, fabd: Option<Value>, hold: i64) -> (Option<i64>, bool) {
    let old = state.get("fabd").cloned().unwrap_or(Value::Null);
    let (was, since) = (get(&old, "identity").cloned(), get(&old, "since_change").and_then(Value::as_i64));
    let mut only_start = get(&old, "restarted_only").and_then(Value::as_bool).unwrap_or(false);
    let built = |v: &Value| v.as_object().map(|m| m.iter().filter(|(k, _)| *k != "started_at_ms").map(|(k, v)| (k.clone(), v.clone())).collect::<Map<String, Value>>());
    let since = match (&fabd, &was) {
        (Some(now), Some(was)) if now != was => {
            only_start = built(now) == built(was);
            Some(0)
        }
        (_, Some(_)) => since.map(|p| (p + 1).min(hold)),
        (_, None) => None,
    };
    match fabd.or(was) {
        Some(identity) => {
            let mut kept = json!({"identity": identity, "since_change": since});
            if only_start {
                kept["restarted_only"] = json!(true);
            }
            set(state, "fabd", kept);
        }
        None => {
            state.remove("fabd");
        }
    }
    (since, only_start)
}

/// node_holds: each unread node's consecutive UNKNOWN passes (the last pass's count + 1, or 1), and whether it is warming:
/// its streak began as fabd's identity changed or after it, within the hold. A warming node is named, never held.
fn node_holds(nodes: &[String], old: Option<&Value>, since_restart: Option<i64>, hold: i64) -> Vec<(String, i64, bool)> {
    nodes.iter().map(|h| {
        let n = old.and_then(|o| get(o, h)).and_then(Value::as_i64).filter(|n| *n > 0).unwrap_or(0) + 1;
        let warming = since_restart.is_some_and(|p| p < hold && n <= p + 1);
        (h.clone(), n, warming)
    }).collect()
}

/// held_words: "held N consecutive passes" when every node shares one count and none is warming (the cause's words), else
/// each count's nodes, largest first, then the warming ones.
fn held_words(held: &[(String, i64, bool)], since_restart: Option<i64>, only_start: bool) -> String {
    let first = held.first().map(|(_, n, _)| *n).unwrap_or(0);
    if held.iter().all(|(_, n, w)| !w && *n == first) {
        return format!("held {first} consecutive {}", passes_word(first));
    }
    let mut counts: Vec<(bool, i64)> = held.iter().map(|(_, n, w)| (*w, *n)).collect::<BTreeSet<_>>().into_iter().collect();
    counts.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let ago = match since_restart.unwrap_or(0) {
        0 => "this pass".to_owned(),
        p => format!("{p} {} ago", passes_word(p)),
    };
    let parts: Vec<String> = counts.iter().map(|(w, n)| {
        let hosts: Vec<&str> = held.iter().filter(|(_, c, hw)| c == n && hw == w).map(|(h, _, _)| h.as_str()).collect();
        if *w {
            let change = if only_start { "fabd restarted" } else { "fabd's release or policy changed" };
            format!("{} {n} {}, warming ({change} {ago})", hosts.join(", "), passes_word(*n))
        } else {
            format!("{} {n} consecutive {}", hosts.join(", "), passes_word(*n))
        }
    }).collect();
    format!("held per node: {}", parts.join("; "))
}

/// The pages the hourly score pass left in its snapshot (fleetd_actuators::work_cost: what a landed change costs, past its
/// limit for two readings, and again on its third day), each to the seat its part names, else the owner. The words, the
/// limits and the counting are all the pass's; this only posts them, once a key. A snapshot that did not read, or is older
/// than three hours, holds the pages already posted: it neither pages nor clears.
fn with_costs(host: &dyn Host, now: f64, mut alarms: Alarms, result: &mut Map<String, Value>, wake: &mut BTreeMap<String, Vec<String>>) -> Alarms {
    use fleetd_actuators::score;
    let Some(root) = host.score_root() else { return alarms };
    let fresh = score::load_state(&score::state_path(&root)).ok()
        .filter(|doc| number(get(&doc["costs"], "at")).is_some_and(|at| now - at <= COST_STALE_S));
    let Some(doc) = fresh else {
        let posted: Vec<String> = result.get("posted").and_then(Value::as_object)
            .map(|m| m.keys().filter(|k| k.starts_with(COST_PREFIX)).cloned().collect()).unwrap_or_default();
        if !posted.is_empty() {
            let mut retained: BTreeSet<String> = result.get("retained").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|v| v.as_str().map(str::to_owned)).collect();
            retained.extend(posted);
            set(result, "retained", strings(retained));
        }
        return alarms;
    };
    for page in doc["costs"]["pages"].as_array().into_iter().flatten() {
        let (Some(key), Some(text)) = (page["key"].as_str(), page["text"].as_str()) else { continue };
        let key = format!("{COST_PREFIX}{key}");
        if let Some(seat) = page["seat"].as_str().filter(|s| !s.is_empty()) {
            wake.insert(key.clone(), vec![seat.to_owned()]);
        }
        put(&mut alarms, key, text.to_owned());
    }
    alarms
}

/// load_state: the receipts file, refused whole when any part is malformed (no alarm is cleared on it).
fn load_state(path: &Path) -> Result<Value, String> {
    let doc: Value = match read_text(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.to_string()),
    };
    let Some(m) = doc.as_object() else { return Err("state is not an object; no alarm was cleared".into()) };
    for kind in ["queue", "overflow"] {
        let empty = json!({});
        let part = m.get(kind).unwrap_or(&empty);
        let posted = part.as_object().map(|p| p.get("posted").unwrap_or(&empty));
        let Some(posted) = posted.and_then(Value::as_object) else {
            return Err(format!("invalid {kind} state; no alarm was cleared"));
        };
        if posted.values().any(|v| number(Some(v)).is_none()) {
            return Err("invalid delivery timestamp; no alarm was cleared".into());
        }
        let job_min = get(part, "job_min").unwrap_or(&json!(0)).clone();
        if !number(Some(&job_min)).is_some_and(|j| j >= 0.0) {
            return Err("invalid overflow total; no alarm was cleared".into());
        }
        if !get(part, "overflow").unwrap_or(&empty).is_object() {
            return Err("invalid overflow observations; no alarm was cleared".into());
        }
        let streak = get(part, "unknown_passes").cloned().unwrap_or(json!(0));
        if !is_int(Some(&streak)) || streak.as_i64().is_none_or(|n| n < 0) {
            return Err("invalid UNKNOWN streak; no alarm was cleared".into());
        }
    }
    Ok(doc)
}

/// destination: a gate's page and clear go to the gate seats in the gate room, the seat the alarm names (`wake`, by
/// alarm key) woken first; a cost page to its part's seat; idle claims to the owner and claims_idle_seats; unread claims,
/// which are missing samples and nobody's to act on by themselves, to the room with no seat woken; the rest to
/// the owner.
fn destination(key: &str, s: &Settings, wake: &BTreeMap<String, Vec<String>>) -> (String, Vec<String>) {
    let gate_room = || if s.text("gate_room").is_empty() { s.text("room") } else { s.text("gate_room") };
    if key.starts_with(GATE_PREFIX) {
        let room = gate_room();
        let gate = s.words("gate_seats");
        let mut seats: Vec<String> = wake.get(key).cloned().unwrap_or_default();
        for seat in if gate.is_empty() { vec![s.text("owner")] } else { gate } {
            if !seats.contains(&seat) {
                seats.push(seat);
            }
        }
        return (room, seats);
    }
    if key.starts_with(COST_PREFIX) {
        return (s.text("room"), wake.get(key).cloned().unwrap_or_else(|| vec![s.text("owner")]));
    }
    if key.starts_with(CLAIMS_UNREAD_PREFIX) {
        return (s.text("room"), Vec::new());
    }
    if key.starts_with(CLAIMS_IDLE_PREFIX) || key.starts_with(IDLE_BOX_PREFIX) {
        let mut seats = vec![s.text("owner")];
        for seat in s.words("claims_idle_seats") {
            if !seats.contains(&seat) {
                seats.push(seat);
            }
        }
        return (s.text("room"), seats);
    }
    (s.text("room"), vec![s.text("owner")])
}

/// post: one page, `fleet chat post --room ROOM --stdin` as chat_name. Ok(delivered).
fn post(text: &str, s: &Settings, room: &str, seats: &[String], host: &mut dyn Host) -> Result<bool, String> {
    if room.is_empty() || seats.iter().any(String::is_empty) {
        return Err("room and owner must be named before posting".into());
    }
    let wake: String = if text.trim_start().starts_with("CLEARED:") { String::new() } else { seats.iter().map(|s| format!("@{s} ")).collect() };
    let argv = vec![fleet_cli(host)?, "chat".into(), "post".into(), "--room".into(), room.to_owned(), "--stdin".into()];
    let body = format!("{wake}{HEAD}\n{text}");
    let env = vec![("FLEET_CHAT_NAME".to_owned(), s.text("chat_name"))];
    match host.run(&argv, Some(&body), &env, fleetd_infra::time::safe_duration_secs(s.num("post_timeout_s"))) {
        Ok((rc, _, _)) => Ok(rc == 0),
        Err(_) => Ok(false),
    }
}

fn line(v: &Value) -> String {
    format!("{}\n", dumps_value(v, None, true))
}

/// A key that speaks in episodes: once when it has held for its hold, and once when it has been over as long.
fn in_episodes(key: &str) -> bool {
    [CLAIMS_IDLE_PREFIX, CLAIMS_UNREAD_PREFIX, IDLE_BOX_PREFIX].iter().any(|p| key.starts_with(p))
}

/// The claims legs' episodes. A node's claims swing across the gap from pass to pass while the same old jobs wait,
/// so a claims alarm speaks only once a node has shown it on every pass for claims_idle_hold_min, and an episode it
/// posted is over only once the node has been clear as long. Until then a return is the same episode, which is one
/// row and never repeats. Each alarm's current run of like passes is kept in the state: whether it shows, since
/// when, the last pass that read it, and how many. An UNKNOWN pass reads nothing and moves none; an unread node on
/// a partial pass moves none of its own; a run no pass read for longer than the hold (and max_age_s) starts again.
/// -> (the alarms due, the posted ones over).
fn claims_episodes(state: &mut Map<String, Value>, alarms: &Alarms, posted: &Map<String, Value>, unread: &[String], now: f64, s: &Settings) -> (BTreeSet<String>, BTreeSet<String>) {
    const SECS_PER_MIN: f64 = 60.0;
    let hold_of = |key: &str| s.num(if key.starts_with(IDLE_BOX_PREFIX) { "idle_box_min" } else { "claims_idle_hold_min" }) * SECS_PER_MIN;
    let old = state.remove(CLAIMS_EPISODES).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let showing: BTreeSet<&String> = alarms.iter().map(|(k, _)| k).filter(|k| in_episodes(k)).collect();
    let (mut runs, mut due, mut over) = (Map::new(), BTreeSet::new(), BTreeSet::new());
    for (key, run) in &old {
        if about(key, unread) {
            runs.insert(key.clone(), run.clone());
        }
    }
    for key in showing.iter().copied().chain(posted.keys().filter(|k| in_episodes(k))).collect::<BTreeSet<_>>() {
        if about(key, unread) {
            continue;
        }
        let (shown, hold) = (showing.contains(key), hold_of(key));
        let run = old.get(key).filter(|r| get(r, "shown").and_then(Value::as_bool) == Some(shown))
            .and_then(|r| Some((number(get(r, "since"))?, number(get(r, "last"))?, get(r, "passes").and_then(Value::as_i64)?)))
            .filter(|(_, last, _)| now - last <= hold.max(s.num("max_age_s")));
        let (since, passes) = run.map_or((now, 1), |(since, _, passes)| (since, passes.saturating_add(1)));
        if now - since >= hold {
            match (shown, posted.contains_key(key)) {
                (true, false) => due.insert(key.clone()),
                (false, true) => over.insert(key.clone()),
                _ => false,
            };
        }
        runs.insert(key.clone(), json!({"shown": shown, "since": since, "last": now, "passes": passes}));
    }
    if !runs.is_empty() {
        state.insert(CLAIMS_EPISODES.into(), Value::Object(runs));
    }
    (due, over)
}

fn alarm_map(alarms: &Alarms) -> Value {
    Value::Object(alarms.iter().map(|(k, t)| (k.clone(), Value::String(t.clone()))).collect())
}

/// What a pass printed and its exit (the Python's main()).
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn with_suffix_added(path: &Path, add: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(add);
    path.with_file_name(name)
}

fn os_words(e: &std::io::Error, path: &Path) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => format!("[Errno 2] No such file or directory: {}", repr_str(&path.to_string_lossy())),
        std::io::ErrorKind::PermissionDenied => format!("[Errno 13] Permission denied: {}", repr_str(&path.to_string_lossy())),
        _ => e.to_string(),
    }
}

/// The Python's main(): one pass of `--kind queue`, its post and its receipts. Every effect goes through `host` and the
/// state file the settings name.
pub fn main_with(args: &[String], host: &mut dyn Host) -> Outcome {
    let (mut kind, mut settings_path, mut dry_run) = (None::<String>, None::<String>, false);
    let mut words = args.iter();
    while let Some(w) = words.next() {
        match w.as_str() {
            "--kind" => kind = words.next().cloned(),
            "--settings" => settings_path = words.next().cloned(),
            "--dry-run" => dry_run = true,
            "--help" | "-h" => return Outcome { code: 0, stdout: format!("{USAGE}\n"), stderr: String::new() },
            other => return Outcome { code: 2, stdout: String::new(), stderr: format!("fleetd fab-alarm: unknown argument {other:?}\n{USAGE}\n") },
        }
    }
    match kind.as_deref() {
        None | Some("queue") => {}
        Some("overflow") => {
            return Outcome { code: 2, stdout: String::new(), stderr: "fleetd fab-alarm: --kind overflow is not ported: the routing page it judged is fleet utilization run (the fab-utilization timer)\n".into() };
        }
        Some(other) => return Outcome { code: 2, stdout: String::new(), stderr: format!("fleetd fab-alarm: --kind {other:?}: choose queue\n{USAGE}\n") },
    }
    match run_pass(settings_path.as_deref(), dry_run, host) {
        Ok((code, stdout)) => Outcome { code, stdout, stderr: String::new() },
        Err(why) => Outcome { code: 2, stdout: String::new(), stderr: format!("{NAME}: UNKNOWN: {why}\n") },
    }
}

// writes: fleet's own
fn run_pass(settings_path: Option<&str>, dry_run: bool, host: &mut dyn Host) -> Result<(i32, String), String> {
    let doc = match settings_path {
        None => None,
        Some(p) => {
            let path = Path::new(p);
            let text = read_text(path).map_err(|e| os_words(&e, path))?;
            Some(serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?)
        }
    };
    let mut s = settings(doc.as_ref())?;
    // A gate's page goes to whoever keeps this alarm; the settings' `gate_seats` name who does while nobody claims it.
    if let Some(keeper) = host.keeper(&s.text("chat_name")) {
        s.0.insert("gate_seats".into(), json!([keeper]));
    }
    let path = expanduser(&s.text("state_file"));
    if dry_run {
        let state = load_state(&path)?;
        let now = host.now();
        let old = get(&state, "queue").cloned().unwrap_or(json!({}));
        let (mut result, alarms, unknown, answered, _) = pass_once(&s, &old, host);
        let alarms = with_costs(host, now, alarms, &mut result, &mut BTreeMap::new());
        let field = |k: &str| result.get(k).cloned().unwrap_or(json!([]));
        let out = json!({"kind": "queue", "unknown": unknown, "alarms": alarm_map(&alarms), "dry_run": true,
            "retained": field("retained"), "churn": field("churn"), "pin_waiting": field("pin_waiting"), "down": field("down")});
        let retained = result.get("retained").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        return Ok((exit_code(&alarms, unknown && !answered, retained), line(&out)));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| os_words(&e, parent))?;
    }
    let lock_path = with_suffix_added(&path, ".lock");
    let lock = fleetd_infra::fs::LockGuard::exclusive_until(&lock_path, std::time::Instant::now() + Duration::from_secs(600),
        Duration::from_millis(100)).map_err(|e| os_words(&e, &lock_path))?;
    let mut state = load_state(&path)?;
    let now = host.now();
    let old = get(&state, "queue").cloned().unwrap_or(json!({}));
    let (mut result, alarms, unknown, answered, judged) = pass_once(&s, &old, host);
    let mut wake = BTreeMap::new();
    let alarms = with_costs(host, now, alarms, &mut result, &mut wake);
    let mut posted: Map<String, Value> = get(&old, "posted").and_then(Value::as_object).cloned().unwrap_or_default();
    let unread: Vec<String> = result.get("unknown_nodes").and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let (claims_due, claims_over) = if !judged { Default::default() } else { claims_episodes(&mut result, &alarms, &posted, &unread, now, &s) };
    let mut due: Vec<(&String, &String)> = Vec::new();
    for (key, text) in &alarms {
        if in_episodes(key) {
            if claims_due.contains(key) {
                due.push((key, text));
            }
            continue;
        }
        if key == "unknown" && !result.get("unknown_pages").and_then(Value::as_bool).unwrap_or(false)
            && result.get("unknown_passes").and_then(Value::as_f64).unwrap_or(0.0) < s.num("unknown_passes") {
            continue;
        }
        if key.starts_with(GATE_PREFIX) || key.starts_with(COST_PREFIX) {
            if !posted.contains_key(key) {
                due.push((key, text));
            }
            continue;
        }
        let repeat = if key.starts_with("long-run:") { s.num("long_repeat_min") } else { s.num("repeat_min") };
        if number(posted.get(key)).is_none_or(|at| now - at >= repeat * 60.0) {
            due.push((key, text));
        }
    }
    let retained: BTreeSet<String> = result.get("retained").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|v| v.as_str().map(str::to_owned)).collect();
    let cleared: Vec<String> = if !judged {
        Vec::new()
    } else if result.get("unknown_held").and_then(Value::as_bool).unwrap_or(false) {
        // A made pass between unmade ones: the page already sent covers the spell, so the alarm is not cleared from the
        // posted ones (cleared, it would page again on the next unmade pass: once every other pass).
        posted.keys().filter(|k| *k != "unknown" && !alarms.iter().any(|(a, _)| a == *k) && !retained.contains(*k)).cloned().collect()
    } else {
        posted.keys().filter(|k| !alarms.iter().any(|(a, _)| a == *k) && !retained.contains(*k)).cloned().collect()
    };
    let cleared: Vec<String> = cleared.into_iter().filter(|k| !in_episodes(k) || claims_over.contains(k)).collect();
    let mut groups: Vec<Group> = Vec::new();
    let mut group = |dest: (String, Vec<String>)| -> usize {
        match groups.iter().position(|(d, _)| *d == dest) {
            Some(i) => i,
            None => {
                groups.push((dest, (Vec::new(), Vec::new())));
                groups.len() - 1
            }
        }
    };
    let mut slots = Vec::new();
    for (key, _) in &due {
        slots.push((group(destination(key, &s, &wake)), Some(*key), None));
    }
    for key in &cleared {
        slots.push((group(destination(key, &s, &wake)), None, Some(key.clone())));
    }
    for (i, k, c) in slots {
        if let Some(k) = k {
            groups[i].1 .0.push(k);
        }
        if let Some(c) = c {
            groups[i].1 .1.push(c);
        }
    }
    let mut delivery_failed = false;
    let (mut sent, mut cleared_sent) = (Vec::new(), Vec::new());
    for ((room, seats), (keys, clears)) in &groups {
        let mut text = keys.iter().map(|k| format!("- {}", due.iter().find(|(d, _)| d == k).map_or("", |(_, t)| t.as_str()))).collect::<Vec<_>>().join("\n");
        if !clears.is_empty() {
            text.push_str(&format!("\nCLEARED: {}", clears.join(", ")));
            // An idle box's end is read a hold before the page that says so.
            for k in clears.iter().filter(|k| k.starts_with(IDLE_BOX_PREFIX)) {
                if let Some(at) = number(result.get(CLAIMS_EPISODES).and_then(|e| get(e, k)).and_then(|r| get(r, "since"))) {
                    text.push_str(&format!("\n{k} ended at {}", utc_minute(at)));
                }
            }
        }
        if post(&text, &s, room, seats, host).unwrap_or(false) {
            for k in keys {
                posted.insert((*k).clone(), json!(now));
            }
            for k in clears {
                posted.remove(k);
            }
            sent.extend(keys.iter().map(|k| (*k).clone()));
            cleared_sent.extend(clears.iter().cloned());
        } else {
            delivery_failed = true;
        }
    }
    result.insert("posted".into(), Value::Object(posted));
    if let Some(m) = state.as_object_mut() {
        m.insert("queue".into(), Value::Object(result.clone()));
    }
    let tmp = with_suffix_added(&path, ".tmp");
    std::fs::write(&tmp, line(&state)).map_err(|e| os_words(&e, &tmp))?;
    std::fs::rename(&tmp, &path).map_err(|e| os_words(&e, &path))?;
    drop(lock);
    let field = |k: &str| result.get(k).cloned().unwrap_or(json!([]));
    let out = json!({"kind": "queue", "unknown": unknown, "alarms": alarm_map(&alarms), "delivery_failed": delivery_failed,
        "posted": strings(sent), "cleared": strings(cleared_sent), "retained": strings(retained.iter().cloned()),
        "churn": field("churn"), "pin_waiting": field("pin_waiting"), "down": field("down")});
    Ok((exit_code(&alarms, (unknown && !answered) || delivery_failed, !retained.is_empty()), line(&out)))
}

/// The pass's exit: 2 when it failed (no reading, or a page undelivered), else 1 for a measured alarm or a retained
/// one, else 0. Some nodes' probes UNKNOWN is the pass's answer, not its failure: the `unknown` alarm names them
/// and pages once a node holds unknown_passes consecutive unread probe rounds, even when the reason changes, so the
/// unit stays green while one busy node misses a probe round. A fab read that could not be made is held the same
/// way: 0 under unknown_passes consecutive passes, then the page and 2.
fn exit_code(alarms: &Alarms, failed: bool, retained: bool) -> i32 {
    if failed {
        2
    } else {
        i32::from(alarms.iter().any(|(k, _)| k != "unknown") || retained)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The live host.

/// The machine this runs on: real children, the wall clock, node-down-watch's state file.
pub struct SystemHost;

impl Host for SystemHost {
    fn run(&mut self, argv: &[String], stdin: Option<&str>, env: &[(String, String)], timeout: Duration) -> Result<(i32, String, String), RunErr> {
        use std::os::unix::process::ExitStatusExt;
        // `env NAME=VALUE ... PROG` unwraps to one exec of PROG with the assignments set: env(1) would
        // exec the same image after a second execve (fleetd_infra::child::env_exec).
        let (at, pairs) = fleetd_infra::child::env_exec(argv).unwrap_or((0, Vec::new()));
        let (prog, rest) = argv.get(at..).and_then(|a| a.split_first()).ok_or_else(|| RunErr::Os("IndexError".into()))?;
        let mut cmd = std::process::Command::new(prog);
        cmd.args(rest);
        for (k, v) in &pairs {
            cmd.env(k, v);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let done = fleetd_infra::child::bounded(&mut cmd, stdin.map(str::as_bytes), timeout).map_err(|e| RunErr::Os(match e.kind() {
            std::io::ErrorKind::NotFound => "FileNotFoundError".into(),
            std::io::ErrorKind::PermissionDenied => "PermissionError".into(),
            _ => "OSError".into(),
        }))?;
        let status = done.status.ok_or(RunErr::Timeout)?;
        let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
        Ok((code, done.out_text(), done.err_text()))
    }

    fn now(&mut self) -> f64 {
        fleetd_infra::time::now_epoch()
    }

    fn down_owner(&mut self, host: &str) -> String {
        let now = self.now();
        down_owner(host, now)
    }

    fn keeper(&self, name: &str) -> Option<String> {
        fleetd_seats::realms::keeper_of(&self.score_root()?, None, &[name])
    }
}

pub fn down_owner(host: &str, now: f64) -> String {
    let settings_path = std::env::var("NODE_ASLEEP_SETTINGS").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| NODE_ASLEEP_DEFAULT.into());
    let conf: Value = read_text(&expanduser(&settings_path)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let dir = s_of(get(&conf, "down_watch_state")).filter(|d| !d.is_empty()).map(str::to_owned)
        .or_else(|| std::env::var("NODE_DOWN_WATCH_STATE").ok().filter(|d| !d.is_empty()))
        .unwrap_or_else(|| "~/.local/state/node-down-watch".into());
    let fresh_s = number(get(&conf, "down_watch_fresh_s")).unwrap_or(900.0);
    let path = expanduser(&dir).join("state.json");
    if let Ok(meta) = std::fs::metadata(&path) {
        let mtime = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
        if let Some(doc) = read_text(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            if let Some(why) = watch_owner(&doc, host, now - mtime, fresh_s) {
                return why;
            }
        }
    }
    sleep_owner(&conf, host, now)
}

/// `(state.get(key) or {}).get(host)` of node_asleep.down_owner: Some(member) with the member possibly Null-read-away,
/// None when the section is a truthy non-object (Python's AttributeError, which its `except` reads as no owner).
fn watch_member<'a>(section: Option<&'a Value>, host: &str) -> Option<Option<&'a Value>> {
    match section {
        Some(x) if truthy(Some(x)) && !x.is_object() => None,
        Some(x) if x.is_object() => Some(get(x, host).filter(|v| !v.is_null())),
        _ => Some(None),
    }
}

/// The state.json half of node_asleep.down_owner: the host's down clock, else its held entry (a falsy down reads as
/// none, as Python's `or` does), while the file is fresh -> the why, else None.
fn watch_owner(doc: &Value, host: &str, age: f64, fresh_s: f64) -> Option<String> {
    let down = watch_member(get(doc, "down"), host)?;
    let held = if down.is_some_and(|v| truthy(Some(v))) { None } else { watch_member(get(doc, "held"), host)? };
    let (rec, held) = match (down, held) {
        (Some(d), _) if truthy(Some(d)) => (d, false),
        (_, Some(h)) => (h, true),
        (Some(d), None) => (d, false),
        (None, None) => return None,
    };
    if !rec.is_object() {
        return None;
    }
    let since = number(get(rec, "since"))?;
    if !(0.0 <= age && age <= fresh_s) {
        return None;
    }
    Some(format!("node-down-watch owns it: down {}since {}{} ({})", if held { "under a hold " } else { "" },
        utc_minute(since), if truthy(get(rec, "pushed")) { ", owner paged" } else { "" },
        cut(&or_text(get(rec, "reason"), "no reason"), 160)))
}

fn sleep_owner(conf: &Value, host: &str, now: f64) -> String {
    if host.is_empty() || host.contains('/') || host.starts_with('.') {
        return String::new();
    }
    let raw = s_of(get(conf, "record_dir")).unwrap_or("${FAB_HOME:-~/.fab}/fab-asleep");
    let fab = std::env::var("FAB_HOME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "~/.fab".into());
    let path = expanduser(&raw.replace("${FAB_HOME:-~/.fab}", &fab)).join(host);
    let Some(rec) = read_text(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return String::new() };
    if !rec.is_object() {
        return String::new();
    }
    let Some(since) = number(get(&rec, "since")) else { return String::new() };
    // node_asleep.check: powered on past the wake grace and still silent is DARK, which pages.
    let grace = number(get(conf, "wake_grace_s")).unwrap_or(900.0);
    if number(get(&rec, "on_since")).is_some_and(|on| now - on >= grace) {
        return String::new();
    }
    let by = s_of(get(&rec, "by")).unwrap_or("?");
    let on = number(get(&rec, "on_since")).map(|t| format!(", power on since {}", utc_minute(t))).unwrap_or_default();
    format!("node-asleep owns it: asleep since {}, by {}{}", utc_minute(since), by, on)
}

/// time.strftime("%Y-%m-%dT%H:%MZ", time.gmtime(t)).
fn utc_minute(t: f64) -> String {
    let secs = t.floor() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = fleetd_infra::time::civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}Z", rem / 3600, rem % 3600 / 60)
}

/// `fleetd fab-alarm ...` entry point.
pub fn cli(args: &[String]) -> i32 {
    use std::io::Write as _;
    let out = main_with(args, &mut SystemHost);
    let _ = std::io::stdout().write_all(out.stdout.as_bytes());
    let _ = std::io::stderr().write_all(out.stderr.as_bytes());
    out.code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(h: &[&str]) -> BTreeSet<String> {
        h.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn filtering_cannot_make_a_contradictory_site_meter_readable() {
        use fleetd_bones::stack_pass::{queue_coverage, QueueCoverage};
        let rows = json!([{"waited_s":10}, {"waited_s":20}]);
        for (count, visible) in [(1, 2), (1, 1), (0, 0)] {
            let cap = json!({"queued":rows, "meter":{"queue":{"count":count,"visible":visible}}});
            for n in 0..=2 {
                let judged = with_queued(&cap, rows.as_array().unwrap()[..n].to_vec());
                assert!(matches!(queue_coverage(&judged), QueueCoverage::Invalid(_)), "{cap} became {judged}");
            }
        }
    }

    #[test]
    fn filtering_a_classified_site_meter_keeps_it_readable_and_keeps_contradictions_invalid() {
        use fleetd_bones::stack_pass::{queue_coverage, QueueCoverage};
        let pinned = json!({"waited_s":900, "placement":{"host":"n1", "strict":"canary"}});
        let open = json!({"waited_s":30});
        let class = json!({"fab_count":2, "fab_oldest_s":120, "fab_p95_s":120, "caller_held_count":1, "caller_held_oldest_s":900});
        for (count, visible, oldest) in [(2, 2, 900), (3, 2, 900)] {
            let mut q = json!({"count":count, "visible":visible, "oldest_s":oldest});
            for (k, v) in class.as_object().unwrap() { q[k] = v.clone(); }
            if count == 2 { q["fab_count"] = json!(1); q["fab_oldest_s"] = json!(30); q["fab_p95_s"] = json!(30); }
            let cap = json!({"queued":[pinned.clone(), open.clone()], "meter":{"queue":q}});
            assert!(!matches!(queue_coverage(&cap), QueueCoverage::Invalid(_)), "fixture must start valid: {cap}");
            let judged = with_queued(&cap, vec![open.clone()]);
            assert!(!matches!(queue_coverage(&judged), QueueCoverage::Invalid(_)), "{cap} became {judged}");
        }
        // A class fabd sent self-contradicting stays invalid after filtering.
        let bad = json!({"queued":[pinned.clone(), open.clone()], "meter":{"queue":{"count":2, "visible":2, "oldest_s":900,
            "fab_count":2, "fab_oldest_s":30, "fab_p95_s":30, "caller_held_count":1, "caller_held_oldest_s":900}}});
        assert!(matches!(queue_coverage(&bad), QueueCoverage::Invalid(_)));
        assert!(matches!(queue_coverage(&with_queued(&bad, vec![open.clone()])), QueueCoverage::Invalid(_)));
    }

    #[test]
    fn hard_pin_reports_the_light_nodes_refusal_instead_of_repeating_the_pin() {
        let mut q = json!({"job_id":"job_test", "project_id":"example", "waited_s":240,
            "cpu_millicores":2000, "placement":{"host":"small", "strict":"canary"},
            "queue":{"waiting_on":"pinned to small, hard: canary"}});
        let host = hard_pin(&q).unwrap();
        for reason in ["light_node: small has 6.0 GB free, under this job's 4.0 GB + its memory_floor_gb 3.0 GB",
                       "light_node: small's power is unread, and capabilities.light ac_only needs it on AC"] {
            q["reason"] = json!(reason);
            assert!(hard_pin_line(&q, &host).ends_with(reason), "{}", hard_pin_line(&q, &host));
        }
        q["reason"] = json!("light_node: smaller runs on battery");
        assert_eq!(pin_policy(&q, &host), "pinned to small, hard: canary");
    }

    #[test]
    fn a_gate_on_a_held_node_is_not_paged_before_the_holds_end() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        // `held` is fabd's own reading of the node, apart from its holds: a booked node is UP and not held, yet its booking
        // holds it until its end. The table's node keeps the hold it is given whatever that flag says.
        let pages = |hold: Value, now: f64, held: bool| {
            let holds = if hold.is_null() { json!([]) } else if hold.is_array() { hold } else { json!([hold]) };
            let cap = json!({"nodes": [{"host": "small", "state": if held { "MAINT" } else { "UP" }, "held": held, "holds": holds}],
                "queued": [{"job_id": "job_g", "project_id": "p", "priority": "p0", "waited_s": 226, "cpu_millicores": 2000,
                    "placement": {"host": "small", "strict": "its room"}, "reason": "NO_NODE_NOW: placement: small is held"}]});
            let nodes = cap["nodes"].as_array().unwrap();
            let q = &cap["queued"][0];
            gate_job(q) && waited(q) >= gate_page_s(q, &s) && !held_until_later(q, nodes, now)
        };
        let maint = json!({"source": "maint", "reason": "card test", "expires_at": 1000});
        let book = json!({"source": "book", "reason": "book: climb", "cores": 100, "expires_at": 1000});
        assert!(!pages(maint.clone(), 900.0, true), "nobody can act before the end");
        assert!(pages(maint, 1001.0, true), "the end has passed and the node is still held");
        assert!(pages(json!({"source": "maint", "reason": "card test", "expires_at": null}), 900.0, true), "a hold with no end");
        assert!(!pages(book.clone(), 900.0, false), "a booking with an end still to come holds the node too");
        let asleep = json!({"source": "maint", "reason": "node-power:{\"mode\":\"sleep\"}", "expires_at": null});
        assert!(!pages(json!([asleep.clone(), book.clone()]), 900.0, true), "put to sleep inside its booking");
        assert!(pages(asleep, 900.0, true), "asleep with nobody who says until when");
        assert!(pages(book, 1001.0, false), "the booking has ended and the node is still booked");
        assert!(pages(json!({"source": "book", "reason": "book: climb", "cores": 100, "expires_at": null}), 900.0, false),
            "a booking with no end");
        assert!(pages(json!(null), 900.0, false), "the node is free and the gate still waits");
    }

    #[test]
    fn a_gate_waiting_on_its_floor_patience_is_not_paged_before_patience_expires() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let pages = |waited_s: f64, reason: &str| {
            let cap = json!({
                "nodes": [{"host": "small", "state": "UP", "held": false, "holds": []}],
                "queued": [{
                    "job_id": "job_cd12fa5907c9",
                    "project_id": "p",
                    "priority": "p0",
                    "waited_s": waited_s,
                    "cpu_millicores": 2000,
                    "reason": reason
                }]
            });
            let mut get_job = |_: &Value| -> Res<Value> { Err(unk("no job is read")) };
            let alarms = queue_alarms(&cap, &[], &s, 1000.0, &mut get_job, &mut BTreeSet::new(), &mut Vec::new()).unwrap();
            alarms.iter().any(|(k, _)| k.starts_with(GATE_PREFIX))
        };
        let patience = "NO_NODE_NOW: placement: small core speed 0.3 is under the floor 0.5, which holds until 06:22Z (node.floor_patience_s 300)";
        let land_patience = "NO_NODE_NOW: placement: small core speed 0.3 is under the floor 0.5, which holds until 06:22Z (placement.land.floor_patience_s 300)";
        let short_patience = "NO_NODE_NOW: placement: small core speed 0.3 is under the floor 0.5, which holds until 06:22Z (node.floor_patience_s 60)";
        let other = "CORE_BLOCKED: placement: needs 8 cores, 0 free on the 1 nodes it may use";
        assert!(!pages(206.0, patience), "206s inside node.floor_patience_s 300 must stay silent");
        assert!(pages(301.0, patience), "301s past node.floor_patience_s 300 must page");
        assert!(pages(206.0, other), "206s with another reason must still page at gate_blocked_page_s 180");
        assert!(!pages(206.0, land_patience), "206s inside placement.land.floor_patience_s 300 must stay silent");
        assert!(pages(301.0, land_patience), "301s past placement.land.floor_patience_s 300 must page");
        assert!(!pages(100.0, short_patience), "short patience never lowers threshold below gate_blocked_page_s");
        assert!(pages(180.0, short_patience), "short patience still pages at gate_blocked_page_s");
    }

    #[test]
    fn idle_box_names_the_fastest_box_that_could_work_and_never_one_that_is_away() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let node = |host: &str, speed: f64, claimed: f64, busy: f64, holds: Value| json!({"host": host, "state": "UP",
            "core_speed": speed, "total_cores": 32, "reserve_cores": 2, "budget_cores": 30, "holds": holds,
            "gate_admission": {"busy_per_thread": busy}, "running": {"claimed_cores": claimed}});
        let away = |source: &str, reason: &str| node("fast", 1.0, 0.0, 0.0, json!([{"source": source, "reason": reason, "cores": 0}]));
        let (full, idle) = (node("full", 0.3, 30.0, 0.9, json!([])), node("idle", 0.5, 0.0, 0.0, json!([])));
        let q = json!({"job_id": "job_a", "waited_s": 600, "reason": "CORE_BLOCKED: placement: needs 8 cores, 0 free on the 1 nodes it may use; land_reserve: idle keeps 8 cores for landing work"});
        for gone in [away("maint", "swap a part"), away("book", "game-mode: on")] {
            let page = idle_box_alarm(&json!({"nodes": [full.clone(), idle.clone(), gone], "queued": [q]}), &s).unwrap();
            assert_eq!(page.0, "idle-box:idle", "{page:?}");
        }
        assert_eq!(idle_box_alarm(&json!({"nodes": [idle.clone()], "queued": []}), &s), None, "nothing waits and nothing is full");
        assert_eq!(idle_box_alarm(&json!({"nodes": [full.clone(), idle.clone()], "queued": []}), &s), None,
            "nobody waits: an idle box is rest, whatever stands full elsewhere");
        let page = idle_box_alarm(&json!({"nodes": [idle], "queued": [q]}), &s).unwrap();
        assert!(page.1.contains("kept off by: land_reserve (job_a"), "{page:?}");
    }

    #[test]
    fn refusal_reads_fabcaps_shapes() {
        let r = refusal(Some(&json!("CORE_BLOCKED: placement: needs 8 of up to 24 cores, 4 free on the 3 nodes it may use; floor 0.38, waited 60 s; build1 has 4 free cores; claims 1 MB; build2 is under the floor 0.38 (judged 2026-12-11T12:00:00Z)")), &hosts(&["build1", "build2"])).unwrap();
        assert_eq!(r.code.as_deref(), Some("CORE_BLOCKED"));
        assert_eq!((r.least, r.most), (Some(8.0), Some(24.0)));
        assert!(r.unread.is_empty(), "{:?}", r.unread);
        assert_eq!(r.hosts, vec![("build1".to_owned(), "build1 has 4 free cores; claims 1 MB".to_owned()), ("build2".to_owned(), "build2 is under the floor 0.38".to_owned())]);
        assert_eq!(refusal_kind("disk01 has 900 MB free on its hot disk, under the 1024 MB placement floor"), Some("disk"));
        assert_eq!(refusal_kind("disk01 has 900 MB of job scratch"), Some("disk"));
        assert_eq!(refusal_kind("build1 is stalled (I/O 30%, memory 2%)"), Some("io"));
        assert_eq!(refusal_kind("build1 is stalled (memory 2% and I/O 30%)"), Some("io"));
        assert_eq!(refusal_kind("build1 is stalled (memory 2%)"), None);
        assert_eq!(refusal_kind("io01 I/O pressure 31.5% is past placement.admit_io_pressure_max_pct"), Some("io"));
        assert_eq!(refusal_kind("io01 I/O pressure 31.5% and memory 4% is past placement.admit_io_pressure_max_pct"), Some("io"));
        assert_eq!(pin_clause_hosts("placement: build1 is not the pinned host build2; io01 is not the pinned host build2; build2 is held"), vec!["build1", "io01"]);
        assert_eq!(reason_pin_wait(Some(&json!("NO_NODE_NOW: placement: build1 is not the pinned host build2; build2 is held (judged 2026-12-11T12:00:00Z)"))).map(|w| w.1), Some("held".to_owned()));
        assert_eq!(utc_minute(1_796_990_519.4), "2026-12-11T12:01Z");
        assert_eq!(setting_literal("['ssh', '-o', \"BatchMode=yes\"] (default)"), Some(json!(["ssh", "-o", "BatchMode=yes"])));
        assert_eq!(setting_literal("None (override)"), Some(Value::Null));
        assert_eq!(setting_literal("'/a (b)' (default; its timed words ended 2026-12-27T00:00:00Z, these stand)"), Some(json!("/a (b)")));
        assert_eq!(setting_literal("'host' trailing (default)"), None);
    }

    use std::collections::BTreeMap;

    /// A host counting complete fabd settings reads, with only the environment it names.
    #[derive(Default)]
    struct Settings1(BTreeMap<&'static str, &'static str>, BTreeMap<&'static str, &'static str>, usize);
    impl Host for Settings1 {
        fn run(&mut self, argv: &[String], _stdin: Option<&str>, _env: &[(String, String)], _t: Duration) -> Result<(i32, String, String), RunErr> {
            assert_eq!(argv[..3], ["/bin/fleet", "settings", "get"]);
            assert_eq!(argv[3..], FABD_KEYS);
            self.2 += 1;
            let out = FABD_KEYS.map(|key| format!("{key} = {} (default)\n", self.0[key])).concat();
            Ok((0, out, String::new()))
        }
        fn now(&mut self) -> f64 { 0.0 }
        fn down_owner(&mut self, _host: &str) -> String { String::new() }
        fn env(&self, key: &str) -> Option<String> { self.1.get(key).map(|v| (*v).to_owned()) }
        fn which(&self, name: &str) -> Option<String> { (name != "absent-cli").then(|| format!("/bin/{name}")) }
    }

    #[test]
    fn profile_selects_the_cli_and_reports_the_same_override_on_failure() {
        let mut host = Settings1::default();
        assert_eq!(fleet_cli(&host).unwrap(), "/bin/fleet");
        host.1.insert(FLEET_CLI_ENV, "site-cli");
        assert_eq!(fleet_cli(&host).unwrap(), "/bin/site-cli");
        host.1.insert(FLEET_CLI_ENV, "absent-cli");
        assert!(fleet_cli(&host).unwrap_err() == format!("the fleet CLI 'absent-cli' is not on PATH (setting {FLEET_CLI_ENV}, default 'fleet')"));
    }

    #[test]
    fn an_explicit_fleetd_file_still_precedes_the_profile_override() {
        // Only is_file() matters: use an ordinary file, never a signing key.
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let mut host = Settings1::default();
        host.1.insert(PUSH_KEY_FILE_ENV, file);
        assert_eq!(push_key(&host, ""), Some(PathBuf::from(file)));
        host.1.insert("FLEETD_KEY_FILE", "explicit");
        assert_eq!(push_key(&host, ""), None);
    }

    #[test]
    fn a_node_powered_on_past_the_wake_grace_is_no_longer_owned_by_its_sleep_record() {
        let dir = std::env::temp_dir().join(format!("fab-alarm-hung-boot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hung"), r#"{"since":1760000000,"by":"fabd","on_since":1760000100}"#).unwrap();
        let conf = serde_json::json!({"record_dir": dir.to_str().unwrap(), "wake_grace_s": 900});
        assert!(sleep_owner(&conf, "hung", 1_760_000_999.0).contains("power on since"), "still waking");
        assert_eq!(sleep_owner(&conf, "hung", 1_760_001_000.0), "", "a hung boot must ring");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn node_asleep_settings_override_the_profile_fallback() {
        // Only children run inside the synthetic home. A stale marker alone must not skip either case.
        const CHILD_HOME: &str = "FLEETD_TEST_FAB_ALARM_HOME";
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            assert_eq!(std::env::current_dir().unwrap(), PathBuf::from(&home));
            assert_eq!(std::env::var_os("HOME"), Some(home));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            match std::env::var("NODE_ASLEEP_SETTINGS").unwrap().as_str() {
                "" => {
                    assert!(down_owner("build1", now).starts_with("node-down-watch owns it:"));
                    assert!(down_owner("build2", now).contains("under a hold"), "a held node is owned too");
                    assert!(!down_owner("sleepy", now).is_empty(), "a sleep record in record_dir is owned");
                    assert!(down_owner("ghost", now).is_empty(), "dark with no record and no owner still rings");
                    assert!(down_owner("slumber", now).is_empty(), "record_dir replaces the default dir");
                }
                "~/other.json" => {
                    assert!(down_owner("build1", now).is_empty());
                    assert!(down_owner("sleepy", now).is_empty());
                    assert!(!down_owner("slumber", now).is_empty(), "the default record_dir stands without a settings file");
                }
                _ => panic!("unexpected alarm test case"),
            }
            return;
        }

        let home = std::env::temp_dir().join(format!("fab-alarm-profile-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let settings = home.join(NODE_ASLEEP_DEFAULT.strip_prefix("~/").unwrap());
        assert!(settings.starts_with(&home));
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(settings, r#"{"down_watch_state":"~/watch","record_dir":"~/asleep"}"#).unwrap();
        std::fs::create_dir(home.join("watch")).unwrap();
        std::fs::write(home.join("watch/state.json"),
            r#"{"down":{"build1":{"since":1}},"held":{"build2":{"since":2,"reason":"memory change"}}}"#).unwrap();
        std::fs::create_dir(home.join("asleep")).unwrap();
        std::fs::write(home.join("asleep/sleepy"), r#"{"since":1760000000,"by":"fabd","on_since":null}"#).unwrap();
        let default_records = home.join(".fab/fab-asleep");
        std::fs::create_dir_all(&default_records).unwrap();
        std::fs::write(default_records.join("slumber"), r#"{"since":1760000000,"by":"operator","on_since":null}"#).unwrap();

        let path = std::any::type_name_of_val(&node_asleep_settings_override_the_profile_fallback);
        let (_, name) = path.split_once("::").unwrap();
        let child_home = home.canonicalize().unwrap();
        let children = ["", "~/other.json"].map(|settings| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--test-threads=1"])
                .env_clear()
                .current_dir(&child_home)
                .env(CHILD_HOME, &child_home)
                .env("HOME", &child_home)
                .env("NODE_ASLEEP_SETTINGS", settings)
                .env("NODE_DOWN_WATCH_STATE", "~/empty")
                .output();
            (settings, out)
        });
        std::fs::remove_dir_all(home).unwrap();
        for (case, out) in children {
            let out = out.unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && stdout.contains("test result: ok. 1 passed;"), "{case}: {out:?}");
        }
    }

    #[test]
    fn the_default_fabd_root_reaches_fabd_where_the_unit_runs_it() {
        let settings = BTreeMap::from([
            ("fabd_node.front_host", "'far-box'"), ("fabd_node.host", "''"), ("fabd_node.root", "'{global}/fabd'"),
            ("fabd_node.admin_token", "'state/credentials/domain-admin.token'"), ("fabd_node.ssh", "['ssh']"),
        ]);
        let mut host = Settings1(settings, BTreeMap::from([("FLEET_HOME", "/home/x/.fleet")]), 0);
        let argv = fabd_admin_argv(&mut host, "").expect("the default root resolves");
        assert_eq!(host.2, 1, "one settings call for all fabd keys");
        let want = format!("FABD_SOCKET={}/state/run/fabd.sock", fleetd_fab::fabd_node::expand_fleet_path("{global}/fabd", Path::new("/home/x/.fleet/_global")));
        assert_eq!(want, "FABD_SOCKET=/home/x/.fleet/_global/fabd/state/run/fabd.sock");
        assert!(argv.contains(&want), "{argv:?}");
        assert!(argv.contains(&"FABD_TOKEN_FILE=/home/x/.fleet/_global/fabd/state/credentials/domain-admin.token".to_owned()), "{argv:?}");

        assert!(argv.last().unwrap().ends_with("/artifacts/fleet/runtime/live/entry-points/fab"));
        host.1.insert(CURRENT_RELEASE_ENV, "/opt/release/");
        assert_eq!(fabd_admin_argv(&mut host, "").unwrap().last().unwrap(), "/opt/release/entry-points/fab");
        host.1.insert(FAB_CLIENT_ENV, "/opt/bin/fab");
        assert_eq!(fabd_admin_argv(&mut host, "").unwrap().last().unwrap(), "/opt/bin/fab");
    }
    #[test]
    fn a_dispatch_pause_is_paged_once_it_has_stood_two_minutes() {
        let paused = json!({"queued": [{"reason": "floor 0.25; dispatch paused by fabd-node-fence-x (the boot fence)"}]});
        let mut state = Map::new();
        assert_eq!(dispatch_pause_alarm(&mut state, &paused, 1000.0), None);
        let (key, text) = dispatch_pause_alarm(&mut state, &paused, 1120.0).expect("two minutes on");
        assert!(key == PAUSE_KEY && text.contains("2 min") && text.contains("fabd-node-fence-x"), "{text}");
        assert_eq!(dispatch_pause_alarm(&mut state, &json!({"queued": [{"reason": "waiting for cores"}]}), 1240.0), None);
        assert_eq!(dispatch_pause_alarm(&mut state, &paused, 1360.0), None, "a new pause is counted from its own start");
    }

    #[test]
    fn claims_idle_pages_the_gap_and_keeps_unsampled_claims_apart() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        assert_eq!((s.num("claims_idle_wait_min"), s.num("claims_idle_gap_cores")), (10.0, 8.0));
        for bad in [json!({"claims_idle_gap_cores": 0}), json!({"claims_idle_seats": [""]}), json!({"claims_idle_seats": "lead"})] {
            assert!(settings(Some(&bad)).is_err(), "{bad}");
        }
        let node = |host: &str, claimed: f64, busy: Value, why: Value| json!({"host": host, "state": "UP", "held": false,
            "running": {"claimed_cores": claimed, "busy_cores": busy, "busy_unread": 0, "claim_by_reason": why}});
        let cap = |wait: f64, nodes: Vec<Value>| json!({"nodes": nodes, "queued": [
            {"job_id": "job_a", "project_id": "prj_a", "waited_s": wait}, {"job_id": "job_b", "project_id": "prj_b", "waited_s": wait}]});
        let unsampled = node("n1", 30.0, json!(1.67), json!({"use_and_margin": 3, "sample_unavailable": 27}));
        let gap = node("n2", 20.0, json!(4.0), json!({"use_and_margin": 4, "held_back": 10, "sample_unavailable": 0}));
        let pages = claims_idle_alarms(&cap(1200.0, vec![unsampled.clone(), gap.clone()]), &s);
        assert_eq!(pages, vec![
            ("claims-unread:n1".to_owned(), "n1: 27 of 30 claimed cores lack a usable grant-release window \
                (claim_by_reason.sample_unavailable); reclaimability UNKNOWN while 2 job(s) waited 10m or more, oldest job_b (prj_b) 20m; \
                check sample span, gaps and freshness".to_owned()),
            ("claims-idle:n2".to_owned(), "n2: 20 cores claimed, 4 busy, so 16 claimed but idle (claims_idle_gap_cores 8) while 2 job(s) \
                waited 10m or more, oldest job_b (prj_b) 20m; claims by reason: held_back 10, use_and_margin 4; reclaimable UNKNOWN; \
                0 cores without a usable grant-release window excluded from idle".to_owned()),
        ]);
        // A young queue, a small gap, a held, excluded or not-UP node, and an unread busy or claim never page.
        assert!(claims_idle_alarms(&cap(300.0, vec![unsampled, gap.clone()]), &s).is_empty());
        let mut quiet = vec![node("n3", 20.0, json!(13.0), json!({})), node("n4", 20.0, Value::Null, json!({})), json!({"host": "n5", "state": "UP", "running": {"busy_cores": 0}})];
        for (k, v) in [("held", json!(true)), ("excluded", json!(true)), ("state", json!("LATE"))] {
            let mut n = gap.clone();
            n[k] = v;
            quiet.push(n);
        }
        assert!(claims_idle_alarms(&cap(1200.0, quiet), &s).is_empty());
        assert_eq!(destination("claims-idle:n2", &s, &BTreeMap::new()), ("r".to_owned(), vec!["own".to_owned()]));
        let s = settings(Some(&json!({"room": "r", "owner": "own", "claims_idle_seats": ["lead", "own"]}))).unwrap();
        assert_eq!(destination("claims-idle:n1", &s, &BTreeMap::new()), ("r".to_owned(), vec!["own".to_owned(), "lead".to_owned()]));
        assert_eq!(destination("claims-unread:n1", &s, &BTreeMap::new()), ("r".to_owned(), Vec::<String>::new()), "missing samples wake no seat");
        assert_eq!(destination("old-queue", &s, &BTreeMap::new()), ("r".to_owned(), vec!["own".to_owned()]));
    }
    #[test]
    fn kept_off_combines_timed_and_hard_floors_with_only_binding_exclusions() {
        let census = hosts(&["slow", "small", "a", "b", "fast"]);
        let mut q = json!({
            "reason": "placement: slow would finish it 80 s later than fast: the floor 0.5 holds until it has waited that long; waited 10 s",
            "placement": {"floor_kept_off": ["small", "unknown", null], "strict": false, "host": null},
            "queue": {"waiting_on": "floor 0.5, waited 10 s; excluding a, b, absent (FAB_EXCLUDE_HOSTS); avoiding fast (FAB_AVOID_HOSTS), 10 s of 60 s patience"}
        });
        assert_eq!(kept_off(&q, &census), hosts(&["slow", "small", "a", "b"]), "an exclusion binds with no --strict");
        q["placement"]["host"] = json!("fast");
        assert_eq!(kept_off(&q, &census), hosts(&["slow", "small", "a", "b"]));
    }
    /// The idle leg reports, and judges against claims_idle_gap_cores, the threads less the reserve less the busy,
    /// never the claims less the busy.
    #[test]
    fn claims_idle_counts_idle_threads_not_claims_past_the_threads() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let node = |threads: f64, busy: f64| json!({"host": "n1", "state": "UP", "held": false, "total_cores": threads, "reserve_cores": 2,
            "running": {"claimed_cores": 60.0, "busy_cores": busy, "busy_unread": 0, "reclaimable_cores": 13,
                "claim_by_reason": {"use_and_margin": 43, "protected_width": 4, "reclaimable": 13}}});
        let cap = |n: Value| json!({"nodes": [n], "queued": [{"job_id": "job_a", "project_id": "prj_a", "waited_s": 1200.0}]});
        assert_eq!(claims_idle_alarms(&cap(node(40.0, 29.08)), &s), vec![("claims-idle:n1".to_owned(),
            "n1: 60 cores claimed, 29.08 busy, so 8.92 idle of its 40 threads less 2 reserved (30.92 claimed but idle, past its threads) \
             (claims_idle_gap_cores 8) while 1 job(s) waited 10m or more, oldest job_a (prj_a) 20m; claims by reason: protected_width 4, \
             reclaimable 13, use_and_margin 43; reclaimable 13; 0 cores without a usable grant-release window excluded from idle".to_owned())]);
        // Two more busy threads leave 6.92 idle, under the gap of 8: no page, though 28.92 are claimed but idle.
        assert!(claims_idle_alarms(&cap(node(40.0, 31.08)), &s).is_empty());
        // Threads enough for the claims: the claimed gap is the idle, as before.
        let wide = claims_idle_alarms(&cap(node(128.0, 29.08)), &s);
        assert!(wide[0].1.starts_with("n1: 60 cores claimed, 29.08 busy, so 30.92 claimed but idle (claims_idle_gap_cores 8)"), "{wide:?}");
    }
    /// A young job's cores are no fault and not measured idle: they page neither the unread leg nor the idle leg.
    #[test]
    fn young_claims_page_neither_claims_leg() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let cap = json!({"nodes": [{"host": "n1", "state": "UP", "held": false,
            "running": {"claimed_cores": 30, "busy_cores": 0, "busy_unread": 5, "claim_by_reason": {"use_and_margin": 2, "young": 28}}}],
            "queued": [{"job_id": "job_a", "project_id": "prj_a", "waited_s": 1200.0}]});
        assert_eq!(claims_idle_alarms(&cap, &s), Vec::<(String, String)>::new());
    }
    /// Idle claims there kept no job waiting and nobody could act on the page. The leg pages a waiter freed cores would
    /// seat there, or claims fabd may reclaim.
    #[test]
    fn claims_idle_stays_quiet_when_every_waiter_waits_there_on_disk() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let node = |host: &str, reclaimable: f64| json!({"host": host, "state": "UP", "held": false,
            "running": {"claimed_cores": 46, "busy_cores": 18.17, "busy_unread": 0, "reclaimable_cores": reclaimable,
                "claim_by_reason": {"held_back": 6, "protected_width": 7, "use_and_margin": 23}}});
        let quiet = |host: &str| json!({"host": host, "state": "UP", "held": true, "running": {"claimed_cores": 0, "busy_cores": 0}});
        let disk = "disk_blocked: n1 has 84700 MB free on its hot disk, under this job's 23850 MB scratch need (its program family \
            `cargo test`'s p90 end occupancy, placement.scratch_family_prior) + 16711 MB claimed by 5 starting or running jobs \
            (placement.disk_claims) + node.min_free_gb 8 + storage.admission_reserve_bytes; claimed on 2 kind end use, 3 warm slot as leased, held now";
        let cores = "node_loaded: n1 reads 47.5 busy and 0.0 starting of 48 threads: 1.229 free less the 15% floor, \
            x placement.admit_overcommit_max 1.6 leaves 0, under the min 8 of ask 8";
        let waiter = |i: usize, here: &str| json!({"job_id": format!("job_{i}"), "project_id": "prj_a", "waited_s": 1200.0 + i as f64,
            "reason": format!("n4 is 1 cores short of the 8 land gate job_g needs and keeps what it frees for it; n2: node_held; {here}; \
                memory_admission: n3 has 32871 MB free, under this job's 4.9 GB memory need + the 8 GB free-RAM floor"),
            "placement": {"host": null, "strict": null, "floor_kept_off": []}});
        let cap = |reclaimable: f64, heres: &[&str]| json!({"nodes": [node("n1", reclaimable), quiet("n2"), quiet("n3"), quiet("n4")],
            "queued": heres.iter().enumerate().map(|(i, h)| waiter(i, h)).collect::<Vec<_>>()});
        // Six waiters, all disk_blocked on n1, reclaimable 0: no page.
        let pages = claims_idle_alarms(&cap(0.0, &[disk; 6]), &s);
        assert!(pages.is_empty(), "{pages:?}");
        // Disk reserved for land or for another job's strict pin is not freed by lending cores either.
        let land = "land_disk_reserve: n1 has 20 GiB free against 24 required (8 need + 0 claimed + 8 keep + 8 of 8 GiB land reserve remaining after 0 claimed, sized by ceiling)";
        let pin = "n1 has 900 MB free on its hot disk, 400 MB of it kept for strict pin job_p, waiting 60 s (node.pin_patience_s 30): the rest is under the 600 MB this job needs beside running work";
        let pages = claims_idle_alarms(&cap(0.0, &[land, pin]), &s);
        assert!(pages.is_empty(), "{pages:?}");
        // One of them refused on n1 for cores: n1 pages, naming only that waiter.
        let pages = claims_idle_alarms(&cap(0.0, &[disk, disk, cores, disk, disk, disk]), &s);
        assert_eq!(pages, vec![("claims-idle:n1".to_owned(), "n1: 46 cores claimed, 18.17 busy, so 27.83 claimed but idle \
            (claims_idle_gap_cores 8) while 1 job(s) waited 10m or more, oldest job_2 (prj_a) 20m; claims by reason: held_back 6, \
            protected_width 7, use_and_margin 23; reclaimable 0; 0 cores without a usable grant-release window excluded from idle".to_owned())]);
        // All disk_blocked but fabd may reclaim claims there: n1 pages, naming every waiter that may use it.
        let pages = claims_idle_alarms(&cap(3.0, &[disk; 6]), &s);
        assert_eq!(pages.len(), 1, "{pages:?}");
        assert!(pages[0].1.contains("while 6 job(s) waited 10m or more, oldest job_5 (prj_a) 20m;") && pages[0].1.contains("reclaimable 3;"), "{pages:?}");
    }
    /// fabd's every_node_reason leads a node's refusal with its rule key (`disk_blocked: host ...`) or, when the refusal
    /// does not name its host, writes `host: rule`; each still belongs to that host, apart from cores or not.
    #[test]
    fn refusal_reads_rule_led_host_clauses() {
        let r = refusal(Some(&json!("n4 is 1 cores short of the 8 land gate job_g needs; n2: node_held; disk_blocked: n1 has 900 MB \
            free on its hot disk, under the 1024 MB placement floor; claimed on 2 kind end use; memory_admission: n3 has 3 MB free, under \
            this job's 4.9 GB; node_loaded: n5 reads 47.5 busy, under the min 8 of ask 8")), &hosts(&["n1", "n2", "n3", "n4", "n5"])).unwrap();
        assert_eq!(r.hosts, vec![
            ("n4".to_owned(), "n4 is 1 cores short of the 8 land gate job_g needs".to_owned()),
            ("n2".to_owned(), "n2: node_held".to_owned()),
            ("n1".to_owned(), "n1 has 900 MB free on its hot disk, under the 1024 MB placement floor; claimed on 2 kind end use".to_owned()),
            ("n3".to_owned(), "n3 has 3 MB free, under this job's 4.9 GB".to_owned()),
            ("n5".to_owned(), "n5 reads 47.5 busy, under the min 8 of ask 8".to_owned()),
        ]);
        assert!(r.head.is_empty() && r.unread.is_empty(), "{r:?}");
        let apart: Vec<bool> = ["n1", "n2", "n3", "n4", "n5", "n6"].iter().map(|h| r.apart_from_cores(h)).collect();
        assert_eq!(apart, vec![true, true, true, false, false, false]);
        assert_eq!(refusal_kind(r.host("n1").unwrap()), Some("disk"));
    }
    #[test]
    fn disk_warm_refused_pages_free_cores_beside_a_disk_blocked_repo_with_a_warm_slot() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        const MB: u64 = 1 << 20;
        let reason = "disk_blocked: n1 has 30000 MB free on its hot disk, under this job's 20000 MB scratch need (its program family \
            `cargo test`'s p90 end occupancy, placement.scratch_family_prior) + 8000 MB claimed by 2 starting or running jobs \
            (placement.disk_claims) + node.min_free_gb 8 + storage.admission_reserve_bytes; claimed on 2 warm slot as leased, held now";
        let cap = json!({"nodes": [{"host": "n1", "state": "UP", "held": false, "free": {"cores": 20},
                "running": {"claimed_cores": 6, "busy_cores": 2, "busy_unread": 0, "reclaimable_cores": 4, "claim_by_reason": {"use_and_margin": 2, "reclaimable": 4}}}],
            "queued": (0..4).map(|i| json!({"job_id": format!("job_{i}"), "project_id": "prj_a", "repo_id": "rep_a", "waited_s": 900.0 + f64::from(i),
                "reason": reason, "placement": {"host": null, "strict": null, "floor_kept_off": []}})).collect::<Vec<_>>()});
        let doc = |q: &Value, warm: Option<u64>| json!({"job_id": q["job_id"], "project_id": q["project_id"], "repo_id": "rep_a", "state": "ACCEPTED",
            "placement_disk": [{"host": "n1", "free_bytes": 30000 * MB, "required_bytes": 36000 * MB, "need_bytes": 20000 * MB,
                "warm_slot": warm.map(|b| json!({"slot": 1, "held_bytes": b}))}]});
        let run = |warm: Option<u64>| {
            let mut get_job = |q: &Value| -> Res<Value> { Ok(doc(q, warm)) };
            let (mut uncertain, mut pins) = (BTreeSet::new(), Vec::new());
            queue_alarms(&cap, &[], &s, 0.0, &mut get_job, &mut uncertain, &mut pins).unwrap()
        };
        let pages = run(Some(60_000 * MB));
        let page = pages.iter().find(|(k, _)| k == "disk-warm-refused:n1").map(|(_, t)| t.clone());
        let job = |i: u32| format!("job_{i} (prj_a, repo rep_a, warm slot 1 holds 60000 MB, charged scratch need 20000 MB, required 36000 MB \
            of 30000 MB free, 15m)");
        assert_eq!(page, Some(format!("n1: 24 free cores (20 unclaimed, 4 reclaimable; 8 is the line) while 4 job(s) \
            waited 600s or more refused there for its hot disk, their repo holding a warm slot there: {}, {}, {}; 1 more", job(3), job(2), job(1))), "{pages:?}");
        // The same queue with no warm slot of the repo there: quiet.
        assert!(run(None).iter().all(|(k, _)| !k.starts_with("disk-warm-refused:")), "{:?}", run(None));

        // danger: reached-people: fast-idle spent the last read on this waiter; don't miss disk-warm-refused:n1.
        let mut cap = cap;
        cap["nodes"][0]["core_speed"] = json!(2);
        cap["nodes"].as_array_mut().unwrap().push(json!({"host":"n2", "state":"UP", "core_speed":1, "running":{"claimed_cores":20}}));
        cap["queued"].as_array_mut().unwrap().truncate(1);
        cap["queued"][0]["cores"] = json!(4);
        cap["queued"][0]["reason"] = json!(format!("CORE_BLOCKED: placement: needs 4 cores, 0 free on the 1 nodes it may use; {}",
            reason.trim_start_matches("disk_blocked: ")));
        let s = settings(Some(&json!({"room":"r", "owner":"own", "max_job_reads":1}))).unwrap();
        let mut calls = 0;
        let mut get_job = |q: &Value| { calls += 1; Ok(doc(q, Some(60_000 * MB))) };
        let pages = queue_alarms(&cap, &[], &s, 0.0, &mut get_job, &mut BTreeSet::new(), &mut Vec::new()).unwrap();
        assert_eq!(calls, 1);
        assert!(pages.iter().any(|(k, _)| k == "fast-idle:n1"), "{pages:?}");
        assert!(pages.iter().any(|(k, _)| k == "disk-warm-refused:n1"), "{pages:?}");
    }
    // danger: reached-people: node cleaning failed on every node for over an hour and nothing rang.
    #[test]
    fn cleaning_that_fails_on_more_than_one_node_rings() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let pages = |failing: usize| {
            let nodes: Vec<Value> = (0..3).map(|i| json!({"host": format!("n{i}"), "state": "UP", "gc": {"error": (i < failing).then_some("Argument list too long")}})).collect();
            let cap = json!({"nodes": nodes, "queued": []});
            let mut get_job = |_: &Value| -> Res<Value> { Err(unk("no job is read")) };
            queue_alarms(&cap, &[], &s, 0.0, &mut get_job, &mut BTreeSet::new(), &mut Vec::new()).unwrap()
        };
        assert!(pages(1).iter().all(|(k, _)| k != "gc-failing"), "one node's failure is its own");
        let rung = pages(2).into_iter().find(|(k, _)| k == "gc-failing").map(|(_, t)| t).unwrap_or_default();
        assert!(rung.contains("on 2 nodes") && rung.contains("n0: Argument list too long") && rung.contains("n1: "), "{rung}");
    }
    #[test]
    fn disk_warm_discovery_reads_every_waiter_and_keeps_its_page_on_unknown() {
        const MB: u64 = 1 << 20;
        let disk = "disk_blocked: n1 has 30000 MB free on its hot disk, under this job's 20000 MB scratch need + 8000 MB claimed by 2 \
            starting or running jobs (placement.disk_claims) + node.min_free_gb 8 + storage.admission_reserve_bytes";
        let land = "land_disk_reserve: n1 has 29 GiB free against 36 required (20 need + 8 claimed + 0 keep + 8 of 8 GiB land reserve \
            remaining after 0 claimed, sized by ceiling)";
        let pin = "n1 has 30000 MB free on its hot disk, 12000 MB of it kept for strict pin job_p, waiting 60 s (node.pin_patience_s 30): \
            the rest is under the 36000 MB this job needs beside running work";
        // (job, repo, reason, warm bytes or None, read fails), oldest first.
        let run = |jobs: &[(&str, &str, &str, Option<u64>, bool)]| {
            let cap = json!({"nodes": [{"host": "n1", "state": "UP", "held": false, "free": {"cores": 24}, "running": {"claimed_cores": 0, "busy_cores": 0}}],
                "queued": jobs.iter().enumerate().map(|(i, (id, repo, why, _, _))| json!({"job_id": id, "project_id": "prj_a", "repo_id": repo,
                    "waited_s": 2000.0 - i as f64, "reason": why})).collect::<Vec<_>>()});
            let mut get_job = |q: &Value| -> Res<Value> {
                let (_, _, _, warm, fail) = jobs.iter().find(|j| q["job_id"] == j.0).unwrap();
                if *fail {
                    return Err(unk("job.get: refused"));
                }
                Ok(json!({"job_id": q["job_id"], "placement_disk": [{"host": "n1", "free_bytes": 30000 * MB, "required_bytes": 36000 * MB,
                    "need_bytes": 20000 * MB, "warm_slot": warm.map(|b| json!({"slot": 0, "held_bytes": b}))}]}))
            };
            let mut uncertain = BTreeSet::new();
            let mut docs = QueueDocs::new();
            let alarms = disk_warm_alarms(&cap, &mut docs, 100, &mut get_job, &mut uncertain);
            (alarms, docs.len(), uncertain)
        };
        let named = |alarms: &Alarms| alarms.iter().find(|(k, _)| k == "disk-warm-refused:n1").map(|(_, t)| t.clone()).unwrap_or_default();
        // A fourth repo, the youngest and the only warm one (by land_disk_reserve): seen.
        let (alarms, reads, _) = run(&[("job_a", "rep_a", disk, None, false), ("job_b", "rep_b", disk, None, false),
            ("job_c", "rep_c", disk, None, false), ("job_d", "rep_d", land, Some(5000 * MB), false)]);
        assert!(named(&alarms).contains("1 job(s) waited 600s or more") && named(&alarms).contains("job_d (prj_a, repo rep_d, warm slot 0 holds 5000 MB"), "{alarms:?}");
        assert_eq!(reads, 4);
        // A warm job of a repo queued behind a cold one of the same repo: seen.
        let (alarms, _, _) = run(&[("job_a", "rep_a", disk, None, false), ("job_b", "rep_a", disk, Some(5000 * MB), false)]);
        assert!(named(&alarms).contains("job_b (prj_a, repo rep_a"), "{alarms:?}");
        // A failed read finds no warm job: no page, and the node's key is uncertain, so its earlier page is kept.
        let (alarms, _, uncertain) = run(&[("job_a", "rep_a", disk, None, false), ("job_b", "rep_b", disk, None, true)]);
        assert!(alarms.is_empty() && uncertain.contains("disk-warm-refused:n1"), "{alarms:?} {uncertain:?}");
        // A strict pin's disk hold keeps no record: UNKNOWN without a read, the page kept the same way.
        let (alarms, reads, uncertain) = run(&[("job_a", "rep_a", pin, Some(5000 * MB), false)]);
        assert!(alarms.is_empty() && reads == 0 && uncertain.contains("disk-warm-refused:n1"), "{alarms:?} {uncertain:?}");
        // Every read answered and no warm slot: quiet, and nothing held.
        let (alarms, _, uncertain) = run(&[("job_a", "rep_a", disk, None, false)]);
        assert!(alarms.is_empty() && uncertain.is_empty(), "{alarms:?} {uncertain:?}");
        // A warm job beside a failed read still pages, and says what it could not read.
        let (alarms, _, _) = run(&[("job_a", "rep_a", disk, Some(5000 * MB), false), ("job_b", "rep_b", disk, None, true)]);
        assert!(named(&alarms).contains("; 1 more disk-refused here UNKNOWN (job.get failed or past max_job_reads)"), "{alarms:?}");
    }
    /// Unread claims can hide idle cores only among the claims not busy (nor young), capped by the threads less the
    /// reserve less the busy, as the idle leg reads them: under claims_idle_gap_cores, no reading of them could page
    /// the idle leg, so the unread leg stays quiet too.
    #[test]
    fn claims_unread_stays_quiet_when_busy_leaves_no_room_for_a_gap() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let node = |busy: f64, threads: Value| json!({"host": "n1", "state": "UP", "held": false, "total_cores": threads, "reserve_cores": 8,
            "running": {"claimed_cores": 45, "busy_cores": busy, "busy_unread": 0, "reclaimable_cores": 0,
                "claim_by_reason": {"protected_width": 15, "use_and_margin": 9, "sample_unavailable": 21}}});
        let waiter = json!({"job_id": "job_a", "project_id": "prj_a", "waited_s": 1320.0, "placement": {"floor_kept_off": []},
            "queue": {"waiting_on": "excluding n2, n3 (FAB_EXCLUDE_HOSTS)"}});
        let pages = |n: Value| claims_idle_alarms(&json!({"nodes": [n], "queued": [waiter.clone()]}), &s);
        // Busier than claimed: no claimed core is idle, read or unread.
        assert!(pages(node(48.29, json!(48))).is_empty(), "{:?}", pages(node(48.29, json!(48))));
        // 8 claimed cores not busy, but only 3 threads past the reserve and the busy: no gap can hide there either.
        assert!(pages(node(37.0, json!(48))).is_empty(), "{:?}", pages(node(37.0, json!(48))));
        // With no thread count the claims alone bound it: 8 not busy reach the gap of 8 and page; 7.5 do not.
        assert_eq!(pages(node(37.0, Value::Null)), vec![("claims-unread:n1".to_owned(), "n1: 21 of 45 claimed cores lack a usable \
            grant-release window (claim_by_reason.sample_unavailable); reclaimability UNKNOWN while 1 job(s) waited 10m or more, \
            oldest job_a (prj_a) 22m; check sample span, gaps and freshness".to_owned())]);
        assert!(pages(node(37.5, Value::Null)).is_empty(), "{:?}", pages(node(37.5, Value::Null)));
    }
    /// Each node now counts only the waiters that may use it.
    #[test]
    fn claims_legs_count_only_waiters_that_may_use_the_node() {
        let s = settings(Some(&json!({"room": "r", "owner": "own"}))).unwrap();
        let node = |host: &str, unread: f64| json!({"host": host, "state": "UP", "held": false,
            "running": {"claimed_cores": 30, "busy_cores": 10, "busy_unread": 2, "claim_by_reason": {"use_and_margin": 30.0 - unread, "sample_unavailable": unread}}});
        // Its reason names a yield elsewhere, no floor clause: only placement.floor_kept_off says node-a is under its floor.
        let floored = json!({"job_id": "job_old", "project_id": "prj_a", "waited_s": 2400.0,
            "reason": "CORE_BLOCKED: placement: node-b yielded its game reserve", "placement": {"host": null, "strict": null, "floor_kept_off": ["node-a"]}});
        // (a) idle and unread claims on node-a, its only waiter kept off it by a hard floor: no page.
        let pages = claims_idle_alarms(&json!({"nodes": [node("node-a", 10.0)], "queued": [floored.clone()]}), &s);
        assert!(pages.is_empty(), "{pages:?}");
        // fabd's own KEPT_OFF clause keeps it off the same way (the reading gate_line makes).
        let clause = json!({"job_id": "job_old", "project_id": "prj_a", "waited_s": 2400.0,
            "reason": "CORE_BLOCKED: placement: node-a core speed 0.35 is under the floor 0.5"});
        assert!(claims_idle_alarms(&json!({"nodes": [node("node-a", 10.0)], "queued": [clause]}), &s).is_empty());
        // The node's own reading says more than the jobs fab could read one by one: no idle claims there.
        let mut full = node("node-b", 0.0);
        (full["total_cores"], full["gate_admission"]) = (json!(32), json!({"busy_per_thread": 0.9}));
        assert!(claims_idle_alarms(&json!({"nodes": [full], "queued": [floored.clone()]}), &s).is_empty());
        // (b) a newer waiter that may use node-a: node-a pages naming it, node-b names the older one.
        let newer = json!({"job_id": "job_new", "project_id": "prj_b", "waited_s": 900.0, "reason": null, "placement": {"floor_kept_off": []}});
        let pages = claims_idle_alarms(&json!({"nodes": [node("node-a", 10.0), node("node-b", 0.0)], "queued": [floored, newer]}), &s);
        assert_eq!(pages, vec![
            ("claims-idle:node-a".to_owned(), "node-a: 30 cores claimed, 10 busy, so 10 claimed but idle (claims_idle_gap_cores 8) while 1 job(s) \
                waited 10m or more, oldest job_new (prj_b) 15m; claims by reason: use_and_margin 20; reclaimable UNKNOWN; \
                10 cores without a usable grant-release window excluded from idle".to_owned()),
            ("claims-unread:node-a".to_owned(), "node-a: 10 of 30 claimed cores lack a usable grant-release window \
                (claim_by_reason.sample_unavailable); reclaimability UNKNOWN while 1 job(s) waited 10m or more, oldest job_new (prj_b) 15m; \
                check sample span, gaps and freshness".to_owned()),
            ("claims-idle:node-b".to_owned(), "node-b: 30 cores claimed, 10 busy, so 20 claimed but idle (claims_idle_gap_cores 8) while 2 job(s) \
                waited 10m or more, oldest job_old (prj_a) 40m; claims by reason: use_and_margin 30; reclaimable UNKNOWN; \
                0 cores without a usable grant-release window excluded from idle".to_owned()),
        ]);
    }
}
