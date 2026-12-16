//! Seat health sensors & reader (`seathealth.py` + `seathealthread.py`).

#![forbid(unsafe_code)]

use super::{clock_day_hm, clock_hm, compact_text, format_span};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json;
use fleetd_infra::regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

// ============================================================================
// 1. Seat Health & Health Reader (`seathealth.py` + `seathealthread.py`)
// ============================================================================

pub const SENSORS: [&str; 5] = ["api", "pane", "fold", "hang", "write"];
pub const SPINNER_SAYS: &str = "its pane shows a busy spinner: ";
pub const OVERSIZE_CLASS: &str = "request over its cap";
pub const ROWS_PER_SEAT: usize = 512;

/// Settings for seat-health sensors and remedies (no hardcodes).
#[derive(Clone, Debug)]
pub struct SeatHealthConfig {
    pub enabled: bool,
    pub look_s: f64,
    pub api_window_s: f64,
    pub api_errors: usize,
    pub api_no_success_s: f64,
    pub overload_broken_after_s: f64,
    pub pane_min: f64,
    pub errored_min: f64,
    pub transient_resume_after_s: f64,
    pub fold_share: f64,
    pub fold_target_tokens: i64,
    pub fold_bound_tokens: i64,
    pub fold_window_s: f64,
    pub reread_s: f64,
    pub continues_per_hour: usize,
}

impl Default for SeatHealthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            look_s: 60.0,
            api_window_s: 1800.0,
            api_errors: 3,
            api_no_success_s: 600.0,
            overload_broken_after_s: 180.0,
            pane_min: 10.0,
            errored_min: 5.0,
            transient_resume_after_s: 300.0,
            fold_share: 0.5,
            fold_target_tokens: 300_000,
            fold_bound_tokens: 400_000,
            fold_window_s: 1800.0,
            reread_s: 900.0,
            continues_per_hour: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneKind {
    Error,
    Busy,
    Frozen,
}

impl PaneKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PaneKind::Error => "error",
            PaneKind::Busy => "busy",
            PaneKind::Frozen => "frozen",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneMark {
    pub kind: PaneKind,
    pub words: String,
}

struct HealthRegexes {
    error_screens: Vec<(&'static str, Regex)>,
    composer: Regex,
    busy: Regex,
    spinner_tokens: Regex,
    spinner_prefix: Regex,
    spinner_mid: Regex,
    shell: Regex,
    agent_selector: Regex,
    agent_entry: Regex,
    agent_more: Regex,
    overlay: Regex,
    ids: Regex,
    context_text: Regex,
    turn_auth_or_proxy: Regex,
    turn_overload_or_rate: Regex,
}

fn health_rx() -> &'static HealthRegexes {
    static RX: OnceLock<HealthRegexes> = OnceLock::new();
    RX.get_or_init(|| {
        let elapsed = r"(?:[0-9]+h(?:\s+[0-9]+m)?(?:\s+[0-9]+s)?|[0-9]+m(?:\s+[0-9]+s)?|[0-9]+s)";
        HealthRegexes {
            error_screens: vec![
                ("api error", Regex::new(r"(?i)API Error:\s*\S").unwrap()),
                ("login prompt", Regex::new(r"(?i)Please run /login|Invalid API key|Select login method").unwrap()),
                ("connection error", Regex::new(r"(?i)Connection error|ECONNREFUSED|ENOTFOUND|socket hang up").unwrap()),
                ("crash", Regex::new(r"(?i)Segmentation fault|Traceback \(most recent call last\)|panicked at|FATAL ERROR").unwrap()),
                ("out of context", Regex::new(r"(?i)context (?:window|length) (?:exceeded|is full)|Prompt is too long").unwrap()),
            ],
            composer: Regex::new(r"(?:^|\s)[❯>]\s*$|│\s*>\s*│|⏵⏵|bypass permissions on|accept edits on|plan mode on").unwrap(),
            busy: Regex::new(r"(?i)esc to interrupt|· \d+ tokens|⎿|Running…|Thinking…").unwrap(),
            spinner_tokens: Regex::new(r"·\s*[↓↑]\s*[0-9][0-9.,]*[kKmM]?\s+tokens").unwrap(),
            spinner_prefix: Regex::new(&format!(r"[…(]\s*{elapsed}\b")).unwrap(),
            spinner_mid: Regex::new(&format!(r"(?:^|[^A-Za-z0-9_.]){elapsed}\s+·")).unwrap(),
            shell: Regex::new(r"(?:^|\s)(?:\$|%|#)\s*$|[\w.@-]+@[\w.-]+:[^$#%]*[$#%]\s*$").unwrap(),
            agent_selector: Regex::new(r"^\s*(?:←\s*\d+\s+agents?\b|●\s+main\b)").unwrap(),
            agent_entry: Regex::new(r"^\s*[●◯○]\s+\S").unwrap(),
            agent_more: Regex::new(r"^\s*↓\s+\d+\s+more\s*$").unwrap(),
            overlay: Regex::new(r"(?i)expanded subagent list|expanded builder list|subagent panel").unwrap(),
            ids: Regex::new(r#"(?:request_id|trace_id|id)["':= ]+[A-Za-z0-9_.:-]+|\b[0-9a-f]{8}-[0-9a-f-]{27,}\b|\bgw-[0-9a-f-]+\b"#).unwrap(),
            context_text: Regex::new(r"(?i)prompt is too long|context[ _](?:window|length)|too many tokens|maximum context").unwrap(),
            turn_auth_or_proxy: Regex::new(
                r"(?i)\b(?:401|403|unauthenticated|unauthorized|forbidden|authentication[ _](?:error|failed)|permission[ _](?:error|denied)|login[ _]required|invalid[ _]api[ _]key|not logged in|please run /login|select login method|invalid credential|expired token|token expired|econnrefused|connection refused|enotfound|proxy (?:error|refused|unreachable|auth|authentication|connect))\b"
            ).unwrap(),
            turn_overload_or_rate: Regex::new(
                r"(?i)\b(?:429|529|overloaded|overloaded_error|rate[ _-]?limit|usage limit|too many requests|resource_exhausted)\b"
            ).unwrap(),
        }
    })
}

/// task/13903: the tail's input box bottom edge is chrome, not the pane's state. When the tail ends at it, the row
/// the loop found decides — never the edge itself — so a working seat whose pane ends `❯` then `────` is no longer
/// paged frozen, while a pane that is only the edge still reads frozen.
fn pane_status<'a>(lines: &[&'a str]) -> Option<&'a str> {
    let rx = health_rx();
    let edge_tail = lines.last().map(|l| l.trim().trim_matches('─').is_empty()).unwrap_or(false);
    let mut selector = false;
    let mut saw_list = false;
    let mut errored = false;
    let mut found: Option<&'a str> = None;
    for &line in lines.iter().rev() {
        if rx.agent_selector.is_match(line) {
            selector = true;
            saw_list = true;
            continue;
        }
        let is_entry = rx.agent_entry.is_match(line) || rx.agent_more.is_match(line);
        let is_rule = line.trim().trim_matches('─').is_empty();
        if is_entry || is_rule {
            saw_list |= is_entry;
            errored |= rx.error_screens.iter().any(|(_, p)| p.is_match(line));
            continue;
        }
        found = Some(line);
        break;
    }
    if let Some(line) = found {
        return Some(if selector || (saw_list && !errored && rx.composer.is_match(line)) || edge_tail {
            line
        } else {
            lines.last().copied().unwrap_or(line)
        });
    }
    if saw_list { None } else { lines.last().copied() }
}

/// Classify a pane tail into error, busy-spinner, frozen, or healthy (`None`).
pub fn pane_mark(tail: &str) -> Option<PaneMark> {
    let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    let last = pane_status(&lines)?;
    let rx = health_rx();
    for (name, pat) in &rx.error_screens {
        if pat.is_match(last) {
            return Some(PaneMark {
                kind: PaneKind::Error,
                words: format!("its pane shows {name}: {}", compact_text(last, 120)),
            });
        }
    }
    if rx.composer.is_match(last) {
        return None;
    }
    if rx.spinner_tokens.is_match(last)
        || rx.spinner_prefix.is_match(last)
        || rx.spinner_mid.is_match(last)
    {
        return Some(PaneMark {
            kind: PaneKind::Busy,
            words: format!("{SPINNER_SAYS}{}", compact_text(last, 120)),
        });
    }
    if rx.busy.is_match(last) {
        return None;
    }
    if rx.shell.is_match(last) {
        return Some(PaneMark {
            kind: PaneKind::Error,
            words: format!(
                "its pane shows a shell prompt, so the CLI is gone: {}",
                compact_text(last, 120)
            ),
        });
    }
    if rx.overlay.is_match(tail) {
        return None;
    }
    Some(PaneMark {
        kind: PaneKind::Frozen,
        words: format!("its pane shows no prompt: {}", compact_text(last, 120)),
    })
}

/// Format the stale-spinner message from a `Busy` mark's words.
pub fn spinner_stale(words: &str, minutes: i64) -> String {
    let rest = words.strip_prefix(SPINNER_SAYS).unwrap_or(words);
    format!("its spinner has not moved for {minutes} min (stale read or hung subagent): {rest}")
}

const KNOWN_ERROR_CLASSES: [&str; 8] = [
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "request_too_large",
    "rate_limit_error",
    "api_error",
    "overloaded_error",
];

/// `refusal_code` - the proxy's typed content-refusal code, or None. Only the `code=` token is read, so a ledger's
/// clipped body still reads (proxygate.py:84-98). The fold engine reads it too (`fleetd-seats` re-exports this one).
pub fn refusal_code(text: &str) -> Option<String> {
    let at = text.find("PROVIDER-REFUSAL")?;
    let mut it = text[at..].split_whitespace();
    if it.next().unwrap_or("") != "PROVIDER-REFUSAL" {
        return Some("unknown".to_owned());
    }
    let (provider, model, status, code_field) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
    if !provider.starts_with("provider=") || !model.starts_with("model=") || !status.starts_with("status=") {
        return Some("unknown".to_owned());
    }
    let Some(code) = code_field.strip_prefix("code=") else { return Some("unknown".to_owned()) };
    // The lookahead `(?=\s|:\s|$)` stops at whitespace, so the token is already whitespace-free; a trailing colon
    // (`code=cyber_policy: refused`) ends the token at the colon.
    let code = code.split(':').next().unwrap_or("").to_ascii_lowercase();
    Some(if valid_refusal_code(&code) { code } else { "unknown".to_owned() })
}

/// `_CODE` - `[a-z0-9][a-z0-9_.-]{0,47}` over a whitespace-free token. proxygate.py:35.
fn valid_refusal_code(code: &str) -> bool {
    let b = code.as_bytes();
    if b.is_empty() || b.len() > 48 {
        return false;
    }
    let first = b[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'.' || *c == b'-')
}

/// Extract a bounded, safe error class from an upstream error body.
pub fn error_class(body: &str) -> String {
    if let Some(code) = refusal_code(body) {
        return format!("content refusal ({code})");
    }
    if let Ok(doc) = json::decode::<Value>(body.as_bytes()) {
        let err_type = doc.get("error").and_then(|e| e.get("type")).and_then(Value::as_str);
        let top_type = doc.get("type").and_then(Value::as_str);
        for cand in [err_type, top_type].into_iter().flatten() {
            if KNOWN_ERROR_CLASSES.contains(&cand) {
                return cand.to_string();
            }
        }
    }
    if health_rx().context_text.is_match(body) {
        return "request_too_large".to_string();
    }
    "unparsed".to_string()
}

fn response_header<'a>(row: &'a Value, name: &str) -> Option<&'a str> {
    let headers = row.get("response_headers")?.as_object()?;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case(name) {
            return match v {
                Value::String(s) => Some(s.as_str()),
                Value::Array(arr) => arr.first().and_then(Value::as_str),
                _ => None,
            };
        }
    }
    None
}

/// True when a failed ledger row is fleet's own gate refusing a request for its size.
fn is_oversize_row(row: &Value) -> bool {
    if !row.get("failed").and_then(Value::as_bool).unwrap_or(false) {
        return false;
    }
    if let Some(hdr) = response_header(row, "X-Fleet-Keygate") {
        if hdr.to_ascii_lowercase().contains("oversize") {
            return true;
        }
    }
    let body = row
        .get("fail")
        .and_then(|f| f.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    body.contains("[fleet proxy: request over the")
}

/// Stable `<status> <class> #<sha256[:16]>` signature for a failed request row.
pub fn error_sign(row: &Value) -> Option<String> {
    let fail = row.get("fail").and_then(Value::as_object);
    let status_val = fail.and_then(|f| f.get("status_code"));
    let body = fail.and_then(|f| f.get("body")).and_then(Value::as_str).unwrap_or("");
    if status_val.is_none() && body.is_empty() {
        return None;
    }
    let status = match status_val.and_then(Value::as_i64) {
        Some(n) if (100..=599).contains(&n) => n.to_string(),
        _ => "unknown-status".to_string(),
    };
    if is_oversize_row(row) {
        let digest = sha256_hex(b"oversize");
        return Some(format!("{status} {OVERSIZE_CLASS} #{}", &digest[..16]));
    }
    let normalized = health_rx().ids.replace_all(body, "<id>");
    let digest = sha256_hex(normalized.as_bytes());
    Some(format!("{status} {} #{}", error_class(body), &digest[..16]))
}

pub fn oversize_of(sign: &str) -> bool {
    sign.contains(&format!(" {OVERSIZE_CLASS} #"))
}

pub fn refusal_of(sign: &str) -> Option<String> {
    let rest = sign.split_once(" content refusal (")?.1;
    let code = rest.split_once(") #")?.0;
    (!code.is_empty()).then(|| code.to_string())
}

pub fn is_upstream_overload(sign: &str) -> bool {
    if sign.is_empty() || oversize_of(sign) || refusal_of(sign).is_some() {
        return false;
    }
    let head = sign.split_once(" #").map_or(sign, |(h, _)| h);
    let (status, cls) = head.split_once(' ').unwrap_or((head, ""));
    matches!(status, "429" | "529" | "503") || matches!(cls, "rate_limit_error" | "overloaded_error")
}

pub fn sign_remedy(sign: &str) -> Option<&'static str> {
    if sign.is_empty() {
        return None;
    }
    if oversize_of(sign) || refusal_of(sign).is_some() {
        return Some("fold");
    }
    let head = sign.split_once(" #").map_or(sign, |(h, _)| h);
    let (status, cls) = head.split_once(' ').unwrap_or((head, ""));
    if status == "413" || cls == "request_too_large" || (status == "400" && cls == "invalid_request_error") {
        return Some("fold");
    }
    if is_upstream_overload(sign) {
        return Some("wait");
    }
    None
}

// Turn-ending classification (`turn_remedy` / `ending_remedy`) lives canonically in
// `fleetd_seats::health` (covered by `fleetd-seats/tests/health_parity.rs::turn_and_ending_remedy_parity`).
pub fn remedy_target(fold_share: f64, fold_target_tokens: i64, size: i64) -> Option<i64> {
    if size <= 0 {
        return None;
    }
    let scaled = (size as f64 * fold_share) as i64;
    Some(scaled.min(fold_target_tokens))
}

pub fn foldable_cause(cause: &str) -> bool {
    if cause.is_empty() || cause.starts_with("turn error") {
        return false;
    }
    if cause.contains(" request over its cap #") || cause.contains(" content refusal (") {
        return true;
    }
    let head = cause.split_once(" #").map_or(cause, |(h, _)| h);
    let (status, cls) = head.split_once(' ').unwrap_or((head, ""));
    status == "413" || cls == "request_too_large" || (status == "400" && cls == "invalid_request_error")
}

/// One folded firing sensor entry in `SeatHealthState`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FiringSensor {
    pub since: f64,
    pub at: f64,
    pub reading: Option<String>,
    pub why: Option<String>,
    pub cause: Option<String>,
    pub remedy: Option<String>,
    /// Every remedy the run names, in order (gen3 one `ApplyRemedy` decision per name). A content refusal names
    /// both the fold and the cross-family reroute; `remedy` is gen3's single record word beside it.
    #[serde(default)]
    pub remedies: Vec<String>,
    pub wait_until: Option<f64>,
    pub source_session: Option<String>,
    pub last_ok_size: Option<i64>,
    pub fresh_s: Option<f64>,
    /// The fold sensor's placement receipt, for the page's way back (gen3 `apply` keeps `receipt`).
    pub receipt: Option<Value>,
    /// The hang sensor's screen, read once when its episode opened: the page carries it (gen3 209688a8).
    pub screen: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GateHeld {
    pub n: u64,
    pub at: f64,
    pub fresh_s: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RestedEntry {
    pub why: String,
    pub live: Option<bool>,
    pub at: f64,
    pub fresh_s: Option<f64>,
}

/// A seat the account switch left STUCK on a limit dialog (fleetd-planner autoswitch `dialog_stuck`, task/13793): its
/// kind (`unconfirmed`, `reread-failed`, `second-dialog`), why, since when, and the owed pane binding.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DialogDebt {
    pub kind: String,
    pub why: String,
    pub since: f64,
    pub debt: Value,
    pub at: f64,
    pub fresh_s: Option<f64>,
}

/// The sensor word a dialog-debt reading rides (`seat.health` events); not one of [`SENSORS`], so it opens no page:
/// the switch already told the seat's lead.
pub const DIALOG_SENSOR: &str = "dialog";

/// The line that says no sensor fires. The replay reference arm (gen3 b719927e) predates the hang sensor and prints "three";
/// its caller-facing wording is kept exactly though this port also reads hang (job_959d0a0838437d94806f47db).
pub const NONE_BROKEN: &str = "seat-health: no seat reads broken on any of its three sensors";

/// Projection state for `seat-health` (`seathealth.py`).
#[derive(Clone, Debug, Default)]
pub struct SeatHealthState {
    pub seats: BTreeMap<String, BTreeMap<String, FiringSensor>>,
    pub ok: BTreeMap<String, (f64, Option<String>)>,
    pub held: BTreeMap<String, GateHeld>,
    pub rested: BTreeMap<String, RestedEntry>,
    pub dialog: BTreeMap<String, DialogDebt>,
}

impl SeatHealthState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(sensor) = data.get("sensor").and_then(Value::as_str) else {
            return;
        };
        let fresh = data.get("fresh_s").and_then(Value::as_f64);
        if sensor == DIALOG_SENSOR {
            if data.get("firing").and_then(Value::as_bool).unwrap_or(false) {
                let text = |k: &str| data.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                let since = data.get("since").and_then(Value::as_f64).unwrap_or(ev_at);
                let debt = data.get("debt").cloned().unwrap_or(Value::Null);
                self.dialog.insert(seat.to_string(), DialogDebt { kind: text("kind"), why: text("reading"), since, debt, at: ev_at, fresh_s: fresh });
            } else {
                self.dialog.remove(seat);
            }
            return;
        }
        if !SENSORS.contains(&sensor) {
            return;
        }
        let fresh_s = data.get("fresh_s").and_then(Value::as_f64);
        if sensor == "api" {
            if let Some(last_ok) = data.get("last_ok").and_then(Value::as_f64) {
                let prev = self.ok.get(seat).map_or(0.0, |(t, _)| *t);
                if last_ok > prev {
                    let sess = data.get("last_ok_session").and_then(Value::as_str).map(String::from);
                    self.ok.insert(seat.to_string(), (last_ok, sess));
                }
            }
            if let Some(n) = data.get("held").and_then(Value::as_u64).filter(|&n| n > 0) {
                self.held.insert(seat.to_string(), GateHeld { n, at: ev_at, fresh_s });
            } else {
                self.held.remove(seat);
            }
        }
        if sensor == "pane" {
            if let Some(why) = data.get("rested").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.rested.insert(
                    seat.to_string(),
                    RestedEntry {
                        why: why.to_string(),
                        live: data.get("live").and_then(Value::as_bool),
                        at: ev_at,
                        fresh_s,
                    },
                );
            } else {
                self.rested.remove(seat);
            }
        }
        let firing = data.get("firing").and_then(Value::as_bool).unwrap_or(false);
        if firing {
            let mut since = data.get("since").and_then(Value::as_f64).unwrap_or(ev_at);
            if sensor == "api" {
                if let Some(prior) = self.seats.get(seat).and_then(|m| m.get(sensor)) {
                    let last_ok = data.get("last_ok").and_then(Value::as_f64);
                    let healed = last_ok.is_some_and(|ok| ok > prior.since);
                    if !healed {
                        since = prior.since;
                    }
                }
            }
            let entry = FiringSensor {
                since,
                at: ev_at,
                reading: data.get("reading").and_then(Value::as_str).map(String::from),
                why: data.get("why").and_then(Value::as_str).map(String::from),
                cause: data.get("cause").and_then(Value::as_str).map(String::from),
                remedy: data.get("remedy").and_then(Value::as_str).map(String::from),
                remedies: data.get("remedies").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default(),
                wait_until: data.get("wait_until").and_then(Value::as_f64),
                source_session: data.get("source_session").and_then(Value::as_str).map(String::from),
                last_ok_size: data.get("last_ok_size").and_then(Value::as_i64),
                fresh_s,
                receipt: data.get("receipt").filter(|r| !r.is_null()).cloned(),
                screen: data.get("screen").and_then(Value::as_str).map(String::from),
            };
            self.seats
                .entry(seat.to_string())
                .or_default()
                .insert(sensor.to_string(), entry);
        } else if let Some(m) = self.seats.get_mut(seat) {
            m.remove(sensor);
            if m.is_empty() {
                self.seats.remove(seat);
            }
        }
    }

    pub fn query(&self, now: f64) -> Vec<String> {
        let mut gated = self.held_lines(now);
        gated.extend(self.rested_lines(now));
        gated.extend(self.dialog_lines(now));
        if self.seats.is_empty() {
            let mut out = vec![NONE_BROKEN.into()];
            out.extend(gated);
            return out;
        }
        let (mut live, mut stale, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        for (seat, held) in &self.seats {
            for sensor in SENSORS {
                let Some(r) = held.get(sensor) else { continue };
                match r.fresh_s {
                    None => unknown.push((seat.as_str(), sensor, r)),
                    Some(w) if now - r.at < w => live.push((seat.as_str(), sensor, r)),
                    Some(_) => stale.push((seat.as_str(), sensor, r)),
                }
            }
        }
        let mut out = Vec::new();
        if !live.is_empty() {
            let unique: BTreeSet<&str> = live.iter().map(|(s, _, _)| *s).collect();
            out.push(format!("seat-health: {} seat(s) with a firing sensor", unique.len()));
            for (seat, sensor, r) in &live {
                out.push(format!(
                    "  {seat:<20} {sensor:<10} since {}: {}{}",
                    clock_day_hm(r.since),
                    r.reading.as_deref().unwrap_or("?"),
                    // More than one remedy owed is gen3's several ApplyRemedy decisions: named, never dropped.
                    if r.remedies.len() > 1 { format!(" [owed: {}]", r.remedies.join(", ")) } else { String::new() }
                ));
            }
        } else {
            out.push(NONE_BROKEN.into());
        }
        if !stale.is_empty() {
            out.push(format!(
                "seat-health: {} firing row(s) whose reading stopped arriving (not a current reading)",
                stale.len()
            ));
            for (seat, sensor, r) in &stale {
                out.push(format!(
                    "  {seat:<20} {sensor:<10} last read {} ({} ago), since {}: {}",
                    clock_day_hm(r.at),
                    format_span(now - r.at),
                    clock_day_hm(r.since),
                    r.reading.as_deref().unwrap_or("?")
                ));
            }
        }
        if !unknown.is_empty() {
            out.push(format!(
                "seat-health: {} firing row(s) whose reading age is unknown (folded before the window rode the event)",
                unknown.len()
            ));
            for (seat, sensor, r) in &unknown {
                out.push(format!(
                    "  {seat:<20} {sensor:<10} since {}, age unknown: {}",
                    clock_day_hm(r.since),
                    r.reading.as_deref().unwrap_or("?")
                ));
            }
        }
        out.extend(gated);
        out
    }

    fn held_lines(&self, now: f64) -> Vec<String> {
        let mut out = Vec::new();
        for (seat, r) in &self.held {
            if r.fresh_s.is_some_and(|w| now - r.at >= w) {
                continue;
            }
            out.push(format!(
                "  {seat:<20} limiter held {} (fleet's key gate answered, nothing reached the upstream)",
                r.n
            ));
        }
        if !out.is_empty() {
            out.insert(
                0,
                format!("seat-health: {} seat(s) the fleet limiter is holding (not broken)", out.len()),
            );
        }
        out
    }

    /// One row per seat stuck on limit-dialog debt, its reading still arriving: `  <seat> dialog since <when>: <kind>: <why>;
    /// owed <pane/session/generation>`.
    fn dialog_lines(&self, now: f64) -> Vec<String> {
        let mut out: Vec<String> = self.dialog.iter().filter(|(_, d)| !d.fresh_s.is_some_and(|w| now - d.at >= w)).map(|(seat, d)| {
            let owed = ["pane", "session", "generation"].iter().map(|k| d.debt.get(*k).and_then(Value::as_str).unwrap_or("?")).collect::<Vec<_>>().join("/");
            format!("  {seat:<20} {DIALOG_SENSOR:<10} since {}: {}: {}; owed {owed}", clock_day_hm(d.since), d.kind, compact_text(&d.why, 200))
        }).collect();
        if !out.is_empty() {
            out.insert(0, format!("seat-health: {} seat(s) stuck on limit-dialog debt (the account switch sends nothing more to that conversation generation)", out.len()));
        }
        out
    }

    fn rested_lines(&self, now: f64) -> Vec<String> {
        let (mut names, mut live) = (Vec::new(), Vec::new());
        for (seat, r) in &self.rested {
            if r.fresh_s.is_some_and(|w| now - r.at >= w) {
                continue;
            }
            names.push(seat.as_str());
            if r.live == Some(true) {
                live.push(format!(
                    "  {seat:<20} held ({}), yet its pane shows a live CLI: the hold may be stale",
                    compact_text(&r.why, 160)
                ));
            }
        }
        if names.is_empty() {
            return Vec::new();
        }
        let mut out = vec![format!(
            "seat-health: {} seat(s) held on purpose (expected, never paged): {}",
            names.len(),
            names.join(", ")
        )];
        out.extend(live);
        out
    }
}

/// Extract the quoted error snippet from a `turn_reading` string (e.g.
/// `its last turn ended on an API error at HH:MMZ ...: "<snippet>"; <remedy>`),
/// so page classification reads the error's own words rather than fleet's suffix.
fn turn_error_snippet(reading: &str) -> &str {
    if let Some((_, rest)) = reading.split_once(": \"") {
        if let Some((quoted, _)) = rest.rsplit_once("\"; ") {
            return quoted;
        }
        if let Some(quoted) = rest.strip_suffix('"') {
            return quoted;
        }
        if let Some((quoted, _)) = rest.rsplit_once('"') {
            return quoted;
        }
    }
    let body = reading.split_once(':').map_or(reading, |(_, rest)| rest);
    body.split_once("; ").map_or(body, |(head, _)| head)
}

/// Format the rescuer/lead page message for a broken seat sensor (gen3 `seathealth.page_text`). `screen` is the hang
/// sensor's screen, read once when its episode opened.
pub fn seathealth_page_text(
    seat: &str,
    sensor: &str,
    reading: &str,
    since_us: i64,
    which: &str,
    undo: &str,
    screen: Option<&str>,
) -> String {
    let head = format!(
        "[ACT] @{seat} is broken: {sensor} since {} ({which}). {reading}",
        clock_hm(since_us as f64 / 1e6)
    );
    if sensor == "fold" {
        return format!("{head} {undo}");
    }
    if sensor == "hang" {
        return format!(
            "{head}. Fleet typed nothing into it: a hung CLI does not read its input, and keys typed now land when it wakes. Read the screen below; if it is still hung, interrupt it yourself (Esc in its pane) or put it back with `fleet seat relaunch {seat}`. `fleet q seat-health` names every broken seat.\nIts screen when the hang was confirmed:\n{}",
            screen.unwrap_or("(its screen was not read)")
        );
    }
    if sensor == "write" {
        return format!(
            "{head}. Its CLI is writing disk above `seats.write_mbps_max`; do not poke it as an idle pane. Inspect what the PID is writing (e.g. `/proc/<pid>/fd` or `lsof -p <pid>`) and interrupt it or put it back with `fleet seat relaunch {seat}`. `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "api" && reading.contains("content refusal (") {
        return format!(
            "{head} The provider refused the seat's context itself, so no retry of it can pass: fold it dropping the refused turn (`fleet seat fold {seat}`; a fold drops the turn a provider refused) and resume it on the fold. A provider refusal reroutes the work rather than holding it: the same turn hands the refused work to a seat or subagent of another family, pointed at the material on disk, never re-sent to the refusing provider. `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "api" && reading.contains("upstream overload (") {
        return format!(
            "{head}. This is an upstream provider overload, not a context-window error: do not fold it; wait for the proxy hold to clear and the provider to recover. `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "api" && reading.starts_with("its last turn ended on an API error") {
        if reading.contains("its context is too large for its route") {
            return format!(
                "{head}. Its context is too large for its route, so no retry can pass: fold it (`fleet seat fold {seat}`) and resume it on the fold. `fleet q seat-health` names every broken seat."
            );
        }
        let rx = health_rx();
        let snippet = turn_error_snippet(reading);
        if !rx.turn_auth_or_proxy.is_match(snippet) {
            if reading.contains("it is walled until") || rx.turn_overload_or_rate.is_match(snippet) {
                return format!(
                    "{head}. This is an upstream rate-limit or overload turn-end error, not a context-window error: do not fold it; check `fleet seat doctor {seat}` for any active hold or reset time, and wake it once the provider recovers. `fleet q seat-health` names every broken seat."
                );
            }
            return format!(
                "{head}. Its last turn ended on a transient or upstream API error: check `fleet seat doctor {seat}` for its current hold or pane state, then wake it with a row addressed to it (`fleet chat post @{seat} \"your last turn ended on an API error; continue\"`). `fleet q seat-health` names every broken seat."
            );
        }
    }
    if sensor == "api" {
        return format!(
            "{head} None of its requests went through (fleet's own limiter's answers are not counted as failures): check its proxy and its credential, then wake it with a row addressed to it (`fleet chat post @{seat} \"your last requests failed; continue\"`). `fleet q seat-health` names every broken seat."
        );
    }
    format!(
        "{head} Rows are owed to it and its pane will not take a turn: wake it with a row addressed to it, or put it back with `fleet seat relaunch {seat}`. `fleet q seat-health` names every broken seat."
    )
}

/// Sliding-window API request ledger fold (`seathealthread._Api`).
#[derive(Clone, Debug)]
pub struct ApiRow {
    pub at: f64,
    pub failed: bool,
    pub sign: Option<String>,
    pub size: Option<i64>,
    pub session: Option<String>,
    pub held: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ApiRun {
    pub count: usize,
    pub since: Option<f64>,
    pub sign: Option<String>,
    pub held: usize,
    pub gates: Vec<String>,
    pub trying_since: Option<f64>,
    pub trying_last: Option<f64>,
    pub source_session: Option<String>,
    pub last_ok: Option<f64>,
    pub last_ok_size: Option<i64>,
    pub last_ok_session: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ApiWindow {
    pub window_s: f64,
    pub seats: BTreeMap<String, Vec<ApiRow>>,
    pub retry: BTreeMap<String, f64>,
    pub retry_s: BTreeMap<String, u64>,
}

impl ApiWindow {
    pub fn new(window_s: f64) -> Self {
        Self {
            window_s,
            seats: BTreeMap::new(),
            retry: BTreeMap::new(),
            retry_s: BTreeMap::new(),
        }
    }

    pub fn add(&mut self, seat: &str, row: ApiRow) {
        let list = self.seats.entry(seat.to_string()).or_default();
        list.push(row);
        if list.len() > ROWS_PER_SEAT {
            let excess = list.len() - ROWS_PER_SEAT;
            list.drain(0..excess);
        }
    }

    pub fn prune(&mut self, floor: f64) {
        self.seats.retain(|_, rows| {
            rows.retain(|r| r.at >= floor);
            !rows.is_empty()
        });
        let expired: Vec<String> = self
            .retry
            .iter()
            .filter(|&(_, &until)| until < floor)
            .map(|(k, _)| k.clone())
            .collect();
        for s in expired {
            self.retry.remove(&s);
            self.retry_s.remove(&s);
        }
    }

    pub fn run(&self, seat: &str, floor: f64, main_session: Option<&str>) -> ApiRun {
        let mut out = ApiRun::default();
        let Some(rows) = self.seats.get(seat) else {
            return out;
        };
        let mut signs: BTreeSet<Option<String>> = BTreeSet::new();
        let mut sessions: BTreeSet<Option<String>> = BTreeSet::new();
        let mut gates: BTreeSet<String> = BTreeSet::new();
        for row in rows.iter().rev() {
            if row.at < floor {
                continue;
            }
            if let Some(m) = main_session {
                if row.session.as_deref() != Some(m) {
                    continue;
                }
            }
            if row.held {
                out.held += 1;
                out.trying_since = Some(out.trying_since.map_or(row.at, |t| t.min(row.at)));
                out.trying_last = Some(out.trying_last.map_or(row.at, |t| t.max(row.at)));
                if let Some(ref g) = row.sign {
                    gates.insert(g.clone());
                }
                continue;
            }
            if !row.failed {
                out.last_ok = Some(row.at);
                out.last_ok_size = row.size;
                out.last_ok_session = row.session.clone();
                break;
            }
            out.count += 1;
            out.trying_since = Some(out.trying_since.map_or(row.at, |t| t.min(row.at)));
            out.trying_last = Some(out.trying_last.map_or(row.at, |t| t.max(row.at)));
            signs.insert(row.sign.clone());
            sessions.insert(row.session.clone());
        }
        out.since = out.trying_since;
        if signs.len() == 1 {
            out.sign = signs.into_iter().next().flatten();
        }
        if sessions.len() == 1 {
            out.source_session = sessions
                .into_iter()
                .next()
                .flatten()
                .filter(|s| !s.trim().is_empty());
        }
        out.gates = gates.into_iter().collect();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{pane_mark, seathealth_page_text};

    #[test]
    fn seathealth_page_text_write_sensor_guides_disk_write_not_idle_pane() {
        let reading = "WRITING: its CLI (pid 7101) wrote 22.9 MB/s to disk over 20s (write_bytes of its own threads; seats.write_mbps_max 10)";
        let msg = seathealth_page_text("neon", "write", reading, 900_000_000, "its rescuer", "", None);
        assert!(
            msg.starts_with("[ACT] @neon is broken: write since 00:15Z (its rescuer). WRITING: its CLI (pid 7101) wrote 22.9 MB/s to disk over 20s (write_bytes of its own threads; seats.write_mbps_max 10). "),
            "{msg}"
        );
        assert!(msg.contains("writing disk above `seats.write_mbps_max`"), "{msg}");
        assert!(msg.contains("fleet seat relaunch neon"), "{msg}");
        assert!(msg.ends_with("`fleet q seat-health` names every broken seat."), "{msg}");
        assert!(!msg.contains("Rows are owed to it"), "write page fell through to pane default: {msg}");
        assert!(!msg.contains("pane will not take a turn"), "write page fell through to pane default: {msg}");
    }

    /// TOOTH (task/13903, local-ai-claude 12-16 01:42Z): a working seat's pane tail is a spinner line, the composer
    /// `❯`, then the input box's bottom edge — and the box edge is the last non-empty row, so `pane_status` fell
    /// back to `lines.last()` and the seat paged as frozen with no prompt while it was taking turns. The edge is
    /// chrome: the row the loop found (the composer) decides.
    #[test]
    fn a_pane_ending_at_the_input_box_edge_is_judged_by_the_row_found_not_the_edge() {
        let spinner = "✻ Pondering… (4m 32s · ↓ 114.0k tokens)";
        let edge = "─".repeat(40);
        let tail = format!("{spinner}\n❯\n{edge}");
        let mark = pane_mark(&tail);
        assert!(mark.is_none(), "the pane ends at its composer with the input box edge under it, so it is healthy: {mark:?}");
        // The same tail WITHOUT the composer — genuinely frozen — still pages: the edge is chrome, not the cure.
        let frozen_tail = format!("{edge}\n{edge}");
        let frozen = pane_mark(&frozen_tail);
        assert!(frozen.is_some(), "a pane that is only the input box edge is still frozen: {frozen:?}");
        // A frozen row ABOVE a real spinner is still busy — the fallback must not resurrect a stale last row.
        let busy_tail = format!("Error: something broke\n{spinner}\n❯\n{edge}");
        let busy = pane_mark(&busy_tail);
        assert!(busy.is_none() || busy.as_ref().is_some_and(|m| m.kind.as_str() == "busy"),
            "the spinner under the composer reads busy or healthy, never frozen: {busy:?}");
    }
}
