
use super::{
    asks_help, caller_seat, json_answer, not_served_flag, project_key_from_global, project_lead, read_settings_map,
    refuse_lines, resolve_host, DutyHolds, DutyHostSettings, DutyRecipeSettings, SeatsDuty, HELP,
};
use crate::host::{keys, Gated, PaneHost, Settings as _, Typed};
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: fleet seat model [<seat> [<model>]] [--dry-run] [--json] [--because TEXT]\n\
Bare, each seat's recorded launch model beside the model its transcript says it runs; a mismatch is flagged.\n\
With a seat and a model, the model is recorded as the seat's launch model and applied live when the window it \
moves to holds the session's tokens, else at the session's next turn end or compact boundary that can take it. Nothing \
is changed by help.";

const SUFFIX_KEY: &str = "seat.model_window_suffix";
/// Context window token count for wide-window (`[1m]`) models.
const MODEL_WINDOW_WIDE: i64 = 1_000_000;
/// Context window token count for standard-window models.
const MODEL_WINDOW_BASE: i64 = 200_000;
const MODEL_PROBE_TTL_S: f64 = 3600.0;
pub(super) const TIERS_KEY: &str = "seat.model_tiers";
pub(super) const TIER_MODELS_KEY: &str = "seat.model_tier_models";
const WINDOWS_KEY: &str = "seat.model_windows";
const AUTO_WINDOW_KEY: &str = "seatconfig.auto_compact_window";
const QUIET_KEY: &str = "seats.rest_quiet_s";
const TAIL_KEY: &str = "seats.transcript_tail_bytes";
/// The capabilities that let a caller other than the seat or its authored project lead switch its model.
const SWITCH_CAPS_KEY: &str = "seat.model_switch_caps";
const OPTIONS: &str = "additionalModelOptionsCache";
const CATALOG: &str = "additionalModelCostsCache";
const CONFIRM_READS: usize = 3;
const CONFIRM_TAIL: usize = 24;
const READBACK_TAIL: usize = 12;
const READ_TICK_S: f64 = 0.1;
/// Turn-end wait poll stride when `seats.rest_quiet_s >= 2.0`: waiting up to 30 s for an LLM turn
/// to finish does not need 10 Hz `session_turn` polling (300x counters + transcript tail + /proc/net).
/// Pane dialog confirmation (`CONFIRM_READS`) keeps `READ_TICK_S = 0.1`, and `send()` still runs a
/// fresh `turn_end_ready(..., wait = false)` double-read right before typing `/model`.
const TURN_WAIT_TICK_S: f64 = 1.0;
const ESCAPE: &[u8] = b"\x1b";
const ENTER: &[u8] = b"\r";

struct Knobs {
    suffix: String,
    wide: i64,
    base: i64,
    ttl_s: f64,
    tiers: Vec<String>,
    tier_models: Vec<String>,
    windows: Vec<String>,
    auto_window: i64,
    quiet_s: f64,
    tail_bytes: u64,
    switch_caps: Vec<String>,
}

impl Knobs {
    fn read(global: &Path) -> Result<Knobs, String> {
        let s = read_settings_map(global)?;
        let words = |key: &str, def: &[&str]| -> Vec<String> {
            match s.get(key) {
                Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
                Some(Value::Null) => Vec::new(),
                _ => def.iter().map(|w| (*w).to_owned()).collect(),
            }
        };
        let int = |key: &str, def: i64| s.get(key).and_then(Value::as_i64).filter(|n| *n > 0).unwrap_or(def);
        let num = |key: &str, def: f64| s.get(key).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(def);
        Ok(Knobs {
            // `str(home.setting(SUFFIX_KEY) or "")`: a null suffix is empty, an absent one the shipped `[1m]`.
            suffix: match s.get(SUFFIX_KEY) { Some(Value::String(v)) => v.clone(), Some(_) => String::new(), None => "[1m]".into() },
            wide: MODEL_WINDOW_WIDE,
            base: MODEL_WINDOW_BASE,
            ttl_s: MODEL_PROBE_TTL_S,
            tiers: words(TIERS_KEY, &["haiku", "sonnet", "opus", "fable"]),
            tier_models: words(TIER_MODELS_KEY, &["haiku=claude-haiku-5-5", "sonnet=claude-sonnet-5-5", "opus=claude-opus-5-5", "fable=claude-fable-5-2"]),
            windows: words(WINDOWS_KEY, &["devin/swe-2-flash=262000", "devin/deepseek-v4-1-flash-1017-high=1050000", "deepseek-v4.1-flash-free=1000000"]),
            auto_window: int(AUTO_WINDOW_KEY, 1_000_000),
            quiet_s: num(QUIET_KEY, 30.0),
            tail_bytes: s.get(TAIL_KEY).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(64 * 1024),
            // A missing setting takes the shipped grant. Never silently add a grant or
            // salvage part of the list when a present policy does not read as words.
            switch_caps: match s.get(SWITCH_CAPS_KEY) {
                None => vec!["seats.manage".to_owned()],
                Some(Value::Array(items)) if items.iter().all(Value::is_string) => words(SWITCH_CAPS_KEY, &[]),
                Some(Value::Null) => Vec::new(),
                Some(_) => return Err(format!("{SWITCH_CAPS_KEY} must be a list of capability names")),
            },
        })
    }
}

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn launch_key(record: &Map<String, Value>) -> &'static str {
    if record.get("harness").and_then(Value::as_str) == Some("claude-proxy") { "upstream_model" } else { "model" }
}

/// The recorded launch model: [`launch_key`]'s field, else (a proxy seat an older switch wrote through `model`) `model`.
fn recorded(record: &Map<String, Value>) -> Option<&str> {
    text(record, launch_key(record)).or_else(|| text(record, "model"))
}

/// Whether a switch moves the record's `model` too: always for a seat whose launch field IS `model`; for a claude-proxy seat whenever `model` is no Claude-side alias of its own, because `model` is the `--model` its start launches with (duty/start.rs `build_start`).
fn moves_model(record: &Map<String, Value>, settings: &Map<String, Value>) -> bool {
    launch_key(record) == "model"
        || super::start_env::family_model(record, settings).is_some()
        || text(record, "model").is_none_or(|m| Some(m) == text(record, "upstream_model"))
}

/// The settings [`moves_model`] reads (the start's own map, so the family word is the one a start launches with).
fn start_settings(global: &Path) -> Map<String, Value> { super::start_settings_map(global).unwrap_or_default() }

/// The model a driven record's own launch line runs (`--model <value>`), when it carries one.
fn launch_model(record: &Map<String, Value>) -> Option<String> {
    let cmd = record.get("agent_cmd").and_then(Value::as_str)?;
    let words = crate::recipe::split_words(cmd).ok()?;
    crate::recipe::launch_model(&words)
}

/// A setting read through duty 11's fold (`SeatsDuty::fact_settings`), as [`crate::recipe::Settings`].
/// Checks `<global>/settings.json` first so an unreadable, symlink, non-regular, invalid-JSON file
/// or a direct override dropped by the fold fails closed as [`crate::recipe::Lookup::Unreadable`].
pub struct FoldSettings<'a>(pub &'a (dyn crate::host::Settings + Send + Sync), pub &'a Path);

impl crate::recipe::Settings for FoldSettings<'_> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        let map = match read_settings_map(self.1) {
            Ok(m) => m,
            Err(why) => return crate::recipe::Lookup::Unreadable(why),
        };
        let folded = self.0.get(key).ok();
        let timed = map.get("_settings_until").and_then(Value::as_object).is_some_and(|u| u.contains_key(key));
        if let Some(raw) = map.get(key) {
            if !timed && folded.as_ref() != Some(raw) {
                return crate::recipe::Lookup::Unreadable(format!("{key} in settings.json did not validate"));
            }
        }
        folded.map_or(crate::recipe::Lookup::Absent, crate::recipe::Lookup::Value)
    }
}

/// Python `str(x)` of an optional window or token count: `None` when absent.
fn py_num(n: Option<i64>) -> String { n.map_or_else(|| "None".to_owned(), |n| n.to_string()) }
fn shown(n: Option<i64>) -> String { n.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string()) }

// -- the model grammar ---------------------------------------------------------------------------------------------------

fn valid_model(model: &str) -> bool {
    let body = model.strip_suffix("[1m]").unwrap_or(model);
    let mut chars = body.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && body.len() <= 100
        && chars.all(|c| c.is_ascii_alphanumeric() || "._:/@+-".contains(c))
}

pub(super) fn tier(words: &[String], model: &str) -> Option<usize> {
    let hay = model.to_lowercase();
    let edge = |c: Option<char>| c.is_none_or(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()));
    let mut found = None;
    for (at, word) in words.iter().enumerate() {
        let word = word.trim().to_lowercase();
        if word.is_empty() { continue; }
        let hit = hay.match_indices(&word).any(|(i, _)| edge(hay[..i].chars().next_back()) && edge(hay[i + word.len()..].chars().next()));
        if hit { found = Some(at); }
    }
    found
}

fn smaller(words: &[String], launch: &str, last: &str) -> bool {
    matches!((tier(words, launch), tier(words, last)), (Some(a), Some(b)) if a < b)
}

fn canonical_model(k: &Knobs, model: &str) -> String {
    tier_model_id(&k.tier_models, &k.suffix, model)
}

/// `model` with a bare tier word (`opus`, `sonnet`,...) replaced by the exact id its `<tier>=<id>` word in `tier_models` names, the window `suffix` kept; anything else is returned as written.
pub(super) fn tier_model_id(tier_models: &[String], suffix: &str, model: &str) -> String {
    let sfx = !suffix.is_empty() && model.ends_with(suffix);
    let bare = if sfx { &model[..model.len() - suffix.len()] } else { model };
    for word in tier_models {
        if let Some((tier, actual)) = word.split_once('=') {
            if bare.eq_ignore_ascii_case(tier.trim()) {
                return format!("{}{}", actual.trim(), if sfx { suffix } else { "" });
            }
        }
    }
    model.to_owned()
}

fn model_family(model: &str) -> String {
    let low = model.to_lowercase();
    let low = low.strip_suffix("[1m]").unwrap_or(&low);
    let mut out = String::new();
    for c in low.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() { out.push(c); } else if !out.ends_with('-') { out.push('-'); }
    }
    let out = out.trim_matches('-');
    out.strip_prefix("claude-").unwrap_or(out).to_owned()
}

// -- the probe -----------------------------------------------------------------------------------------------------------

fn accepted_models(doc: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(Value::Array(rows)) = doc.get(OPTIONS) {
        out.extend(rows.iter().filter_map(|r| r.get("value").and_then(Value::as_str)).map(str::to_owned));
    }
    if let Some(Value::Object(costs)) = doc.get(CATALOG) {
        out.extend(costs.keys().filter(|k| !k.is_empty()).cloned());
    }
    out
}

fn alias_accepted(model: &str, values: &BTreeSet<String>, k: &Knobs) -> bool {
    let sfx = |m: &str| !k.suffix.is_empty() && m.ends_with(&k.suffix);
    if k.tiers.is_empty() || sfx(model) || !k.tiers.iter().any(|w| w.to_lowercase() == model.to_lowercase()) {
        return false;
    }
    let want = tier(&k.tiers, model);
    values.iter().any(|v| !sfx(v) && tier(&k.tiers, v) == want)
}

fn account_probe(account_home: Option<&str>, model: &str, k: &Knobs) -> (Option<i64>, String) {
    let Some(home) = account_home else {
        return (None, "the seat has no config home, so its account's accepted models are UNKNOWN".into());
    };
    let read = crate::wake::read::read_regular(&Path::new(home).join(".claude.json"));
    let doc = match read.map(|bytes| bytes.and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())) {
        Ok(Some(doc)) => doc,
        Ok(None) | Err(_) => return (None, "the account's accepted-model list did not read".into()),
    };
    let values = accepted_models(&doc);
    let lag = if values.is_empty() {
        "the account's accepted-model list is empty or absent".to_owned()
    } else if !values.contains(model) && !alias_accepted(model, &values, k) {
        format!("the account's accepted-model list does not name {model}")
    } else {
        return (Some(if !k.suffix.is_empty() && model.ends_with(&k.suffix) { k.wide } else { k.base }), "account accepted-model list".into());
    };
    // Claude Code fills that cache on its own schedule, so a released model reads absent from every account until it
    // does; a model the fleet's own setting names was answered before this probe. The file stays Claude Code's to
    // write.
    (None, format!("{lag}, and {WINDOWS_KEY} names no window for it"))
}

/// A claude-proxy seat's probe: the models its proxy config routes ([`crate::proxy::served_models`]) are the list
/// it may run, and `seat.model_windows` names each one's window. Claude Code fills `.claude.json`'s caches only
/// from Anthropic's own API, so [`account_probe`] read every proxy switch as UNKNOWN and deferred it forever. A
/// routed model the setting gives no window stays UNKNOWN, never the Claude base or wide window.
fn proxy_probe(record: &Map<String, Value>, model: &str, k: &Knobs) -> (Option<i64>, String) {
    let served = match crate::proxy::served_models(record) { Ok(s) => s, Err(why) => return (None, why) };
    if !served.contains(model) {
        return (None, format!("the seat's proxy config does not route {model}"));
    }
    match named_window(k, model) {
        Some(w) => (Some(w), format!("its proxy config routes it; {WINDOWS_KEY}")),
        None => (None, format!("its proxy config routes {model}, but {WINDOWS_KEY} names no window for it")),
    }
}

/// The window `seat.model_windows` names for `model` (`<model>=<tokens>`, the last word naming it wins), else None.
fn named_window(k: &Knobs, model: &str) -> Option<i64> {
    k.windows.iter().rev().find_map(|w| w.rsplit_once('=').filter(|(n, t)| *n == model && !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).and_then(|(_, t)| t.parse::<i64>().ok()).filter(|n| *n > 0))
}

fn probes_path(global: &Path) -> PathBuf { global.join(".state").join("seat-model").join("probes.json") }

fn cached_probe(global: &Path, record: &Map<String, Value>, model: &str, k: &Knobs, cache: bool) -> (Option<i64>, String) {
    let account_home = text(record, "config_home");
    let proxy = launch_key(record) == "upstream_model";
    // A native window is policy, not a probe result. A proxy must still prove it routes the model.
    if !proxy {
        if let Some(w) = named_window(k, model) { return (Some(w), WINDOWS_KEY.into()); }
    }
    let key = format!("{}{}|{model}", if proxy { "proxy:" } else { "" }, account_home.unwrap_or(""));
    let at = crate::record::now_epoch();
    let path = probes_path(global);
    let mut held = read_object(&path).unwrap_or_default();
    if let Some(Value::Object(row)) = held.get(&key) {
        let fresh = row.get("at").and_then(Value::as_f64).is_some_and(|t| at - t < k.ttl_s);
        // Older native probes also cached settings; a removed setting must not survive its removal.
        let from_setting = row.get("source").and_then(Value::as_str) == Some(WINDOWS_KEY);
        if let (Some(window), true) = (row.get("window").and_then(Value::as_i64), fresh && !from_setting) {
            return (Some(window), row.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("cached probe").to_owned());
        }
    }
    let (window, source) = if proxy { proxy_probe(record, model, k) } else { account_probe(account_home, model, k) };
    if let (Some(w), true) = (window, cache) {
        held.insert(key, json!({"window": w, "source": source, "at": at}));
        let _ = write_object(&path, &held);
    }
    (window, source)
}

fn resolve(global: &Path, record: &Map<String, Value>, model: &str, k: &Knobs, cache: bool) -> (String, Option<i64>, String) {
    let candidates = if k.suffix.is_empty() || model.ends_with(&k.suffix) { vec![model.to_owned()] } else { vec![format!("{model}{}", k.suffix), model.to_owned()] };
    let mut why = None;
    for candidate in candidates {
        let (window, source) = cached_probe(global, record, &candidate, k, cache);
        if window.is_some() { return (candidate, window, source); }
        why = Some(source);
    }
    (model.to_owned(), None, why.unwrap_or_else(|| "no variant accepted".into()))
}

// -- the transcript ------------------------------------------------------------------------------------------------------

fn transcript(record: &Map<String, Value>, k: &Knobs) -> Result<Vec<String>, String> {
    if record.get("node").is_some_and(|n| !n.is_null()) {
        return Err("the node's transcript content is not bound here".into());
    }
    let unbound = || "no transcript to read (no session bound to this seat) — a drop here cannot be seen".to_owned();
    let (Some(home), Some(session)) = (text(record, "config_home"), text(record, "session")) else { return Err(unbound()) };
    let path = crate::facts::newest_transcript(home, session).ok_or_else(unbound)?;
    crate::gather::tail_lines(&path, k.tail_bytes).ok_or_else(|| "transcript vanished or could not be read".to_owned())
}

/// A transcript row's own time. Claude Code writes it to the millisecond, which fleet's whole-second reader
/// (`parse_ts_epoch`) refuses: read so, no served turn ever came after a typed switch.
fn stamp(row: &Map<String, Value>) -> Option<f64> {
    let at = row.get("timestamp").and_then(Value::as_str)?;
    UtcTimestamp::parse_iso_utc(at).map(UtcTimestamp::as_unix_f64)
}

fn attached_model(lines: &[String], since: Option<f64>) -> Option<String> {
    for line in lines.iter().rev() {
        if !line.contains("\"attachment\"") || !line.contains("\"model\"") { continue; }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(since) = since {
            if stamp(&row).is_none_or(|s| s <= since) { continue; }
        }
        let Some(att) = row.get("attachment").and_then(Value::as_object) else { continue };
        if att.get("type").and_then(Value::as_str) == Some("model") {
            if let Some(id) = att.get("identity").and_then(|i| i.get("modelId")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Some(id.to_owned());
            }
        }
    }
    None
}

/// `fleet seat model`'s live column: the seat's own transcript ([`served_in`]), else its launch line's `--model`; no model
/// and why when neither reads. The commit-msg door's `Fleet-Model` trailer reads the same transcript rows
/// ([`fleetd_infra::transcript::served_model`]) bound to the committing session, and never a launch line.
struct Live { model: Option<String>, source: String, at: Option<f64>, tokens: Option<i64>, served: bool }

fn live(record: &Map<String, Value>, k: &Knobs) -> Live {
    let read = transcript(record, k);
    let served = read.as_ref().ok().and_then(|lines| served_in(lines));
    let tokens = read.as_ref().ok().and_then(|lines| tokens_in(lines));
    match (served, read, launch_model(record)) {
        (Some((model, at)), ..) => Live { model: Some(model), source: SERVED.into(), at, tokens, served: true },
        (None, _, Some(line)) => Live { model: Some(line), source: "launch line --model".into(), at: None, tokens, served: false },
        (None, Err(why), None) => Live { model: None, source: why, at: None, tokens, served: false },
        (None, Ok(_), None) => Live { model: None, source: UNSERVED.into(), at: None, tokens, served: false },
    }
}

const SERVED: &str = "transcript assistant message";
const UNSERVED: &str = "the transcript carries no main-chain assistant model";

/// The newest main-chain answer among `lines`: the model that served it, and when.
fn served_in(lines: &[String]) -> Option<(String, Option<f64>)> {
    lines.iter().rev().find_map(|line| {
        let model = fleetd_infra::transcript::assistant_model(line)?;
        Some((model, serde_json::from_str::<Map<String, Value>>(line).ok().as_ref().and_then(stamp)))
    })
}

/// Whether a turn served by `served` ran the model `wanted` names. Claude Code writes the served id without the window
/// suffix, and a record may name a tier by its alias, so neither is a difference; the window is judged by its own
/// evidence ([`window_said`]).
fn served_as(k: &Knobs, wanted: &str, served: &str) -> bool {
    let bare = |m: &str| m.strip_suffix(k.suffix.as_str()).unwrap_or(m).to_owned();
    crate::recipe::same_model(&bare(&canonical_model(k, wanted)), &bare(served))
}

/// What proves the wide window a record names: only a session already past the base window; else UNKNOWN.
fn window_said(k: &Knobs, recorded: Option<&str>, live: &Live) -> Option<String> {
    recorded.filter(|r| live.served && !k.suffix.is_empty() && r.ends_with(&k.suffix))?;
    Some(match live.tokens {
        Some(t) if t > k.base => format!("wider than {}: the session carries {t} tokens", k.base),
        _ => "UNKNOWN: a served id names no window".to_owned(),
    })
}

/// The model the seat's own transcript says it ANSWERED with: the newest main-chain assistant row's `message.model` ([`served_in`]); unreadable is UNKNOWN.
fn live_model(record: &Map<String, Value>, k: &Knobs) -> (Option<String>, String) {
    let lines = match transcript(record, k) { Ok(l) => l, Err(why) => return (None, why) };
    match served_in(&lines) {
        Some((m, _)) => (Some(m), SERVED.into()),
        None => (None, UNSERVED.into()),
    }
}

fn context_tokens(record: &Map<String, Value>, k: &Knobs) -> (Option<i64>, Option<String>) {
    let lines = match transcript(record, k) { Ok(l) => l, Err(why) => return (None, Some(why)) };
    match tokens_in(&lines) { Some(t) => (Some(t), None), None => (None, Some("the transcript carries no assistant usage".into())) }
}

fn tokens_in(lines: &[String]) -> Option<i64> {
    for line in lines.iter().rev() {
        if !line.contains("\"usage\"") { continue; }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        if row.get("type").and_then(Value::as_str) != Some("assistant") || crate::pytext::py_truthy(row.get("isSidechain")) { continue; }
        let Some(usage) = row.get("message").and_then(|m| m.get("usage")).and_then(Value::as_object) else { continue };
        let total: i64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter()
            .filter_map(|key| usage.get(*key).and_then(Value::as_i64)).sum();
        if total != 0 { return Some(total); }
    }
    None
}

fn context_window(global: &Path, record: &Map<String, Value>, k: &Knobs, observed: i64) -> (i64, String) {
    let mut passed = Vec::new();
    let said = |why: &str, passed: &[String]| std::iter::once(why.to_owned()).chain(passed.iter().cloned()).collect::<Vec<_>>().join("; ");
    let held = record.get("context_window").and_then(Value::as_i64).filter(|n| *n > 0);
    if let (Some(held), true) = (held, record.get("window_session").and_then(Value::as_str) == text(record, "session")) {
        if observed > held {
            passed.push(format!("record window {held} is below the observed {}k: not binding", (observed as f64 / 1000.0).round() as i64));
        } else {
            return (held, said("the record's window", &passed));
        }
    }
    if let Some((n, source)) = super::window_said(global, record, text(record, "seat").unwrap_or_default()) {
        if observed <= n { return (n, said(&source, &passed)); }
        passed.push(format!("{source} window {n} is below the observed {}k: not binding", (observed as f64 / 1000.0).round() as i64));
    }
    let model = text(record, "model");
    let named = model.and_then(|m| named_window(k, m));
    match named {
        Some(n) => (n, said(WINDOWS_KEY, &passed)),
        None => (k.auto_window, said(AUTO_WINDOW_KEY, &passed)),
    }
}

fn same_live_window(global: &Path, record: &Map<String, Value>, model: &str, tokens: Option<i64>, k: &Knobs) -> (Option<i64>, String) {
    let Some(tokens) = tokens else { return (None, "the current live context is UNKNOWN".into()) };
    let live = match live_model(record, k) { (Some(l), _) => l, (None, why) => return (None, why) };
    if live != model {
        return (None, format!("the session's exact selected model differs ({live}, target {model})"));
    }
    if resolve(global, record, model, k, false).1.is_none() {
        return (None, "the account's accepted-model caches do not name the target".into());
    }
    let (bound, provenance) = context_window(global, record, k, tokens);
    if bound >= tokens {
        return (Some(bound), format!("the live session's effective window for {live} ({provenance})"));
    }
    if tokens > 0 {
        return (Some(tokens), format!("actual live session carries {tokens} tokens as {live}"));
    }
    (None, "no positive current live context reading".into())
}

// -- the pending record --------------------------------------------------------------------------------------------------

fn state_path(global: &Path, seat: &str) -> PathBuf {
    global.join(".state").join("seat-model").join(format!("{}.json", seat.to_lowercase()))
}

fn checked_state_path(global: &Path, seat: &str) -> Result<PathBuf, String> {
    if crate::record::valid_name(seat) && !matches!(seat, "." | "..") {
        Ok(state_path(global, seat))
    } else {
        Err(format!("{seat:?} is not a valid seat name"))
    }
}

fn read_object(path: &Path) -> Option<Map<String, Value>> {
    let bytes = crate::wake::read::read_regular(path).ok().flatten()?;
    match fleetd_infra::json::decode::<Value>(&bytes).ok()? { Value::Object(m) => Some(m), _ => None }
}

// writes: fleet's own
fn write_object(path: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let bytes = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

fn pending(global: &Path, seat: &str) -> Option<Map<String, Value>> {
    let path = checked_state_path(global, seat).ok()?;
    read_object(&path).filter(|row| crate::pytext::py_truthy(row.get("model")))
}

/// `served` is the model serving the seat when the switch was asked for, so a third model served later reads as a person's
/// choice; `marks` are the moments already reached ([`TYPED`], [`REFUSED`], [`TOLD`]).
struct Intent<'a> { model: &'a str, window: Option<i64>, why: &'a str, by: Option<&'a str>, because: Option<&'a str>, previous: Option<Value>, phase: &'a str, served: Option<&'a str>, marks: &'a [&'a str] }

/// The pane took `/model`; the row waits for a turn the new model serves.
const TYPED: &str = "typed_at";
/// The pane refused the switch: no turn end tries it again, only a compact boundary.
const REFUSED: &str = "refused_at";
/// Someone who can act heard why.
const TOLD: &str = "told_at";
/// A compact boundary passed with the switch still pending.
const COMPACTED: &str = "compacted_at";

fn set_pending(global: &Path, seat: &str, i: Intent<'_>) -> Result<(), String> {
    let path = checked_state_path(global, seat)?;
    let at = crate::record::now_epoch();
    let mut row = json!({"v": 1, "seat": seat, "model": i.model, "window": i.window, "because": i.because.filter(|b| !b.is_empty()),
                     "why": i.why, "model_chosen_by": i.by, "phase": i.phase, "previous_model": i.previous.unwrap_or(Value::Null), "served": i.served, "at": at});
    let row = row.as_object_mut().expect("a pending row is an object");
    for mark in i.marks { row.insert((*mark).into(), json!(at)); }
    write_object(&path, row)
}

/// Change `seat`'s row only while it is still the switch `was` read: a newer ask that replaced it stands untouched.
fn update_pending(global: &Path, seat: &str, was: &Map<String, Value>, change: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    let path = checked_state_path(global, seat)?;
    let Some(mut row) = pending(global, seat).filter(|r| r.get("at") == was.get("at") && r.get("model") == was.get("model")) else { return Ok(()) };
    change(&mut row);
    write_object(&path, &row)
}

/// One attempt at a seat's switch at a time: a turn end and a compact boundary can fall within one turn wait. The later
/// moment waits `wait_s` for the earlier one and reads the row it left: turned away, it was lost, and a seat that then
/// rests has no next turn end to clear its row.
fn attempt_lock(global: &Path, seat: &str, wait_s: f64) -> Result<fleetd_infra::fs::LockGuard, String> {
    let path = checked_state_path(global, seat)?.with_extension("lock");
    if let Some(dir) = path.parent() { std::fs::create_dir_all(dir).map_err(|e| e.to_string())?; }
    let now = std::time::Instant::now();
    let deadline = now.checked_add(safe_duration_secs(wait_s)).unwrap_or(now);
    fleetd_infra::fs::LockGuard::exclusive_until(&path, deadline, safe_duration_secs(READ_TICK_S)).map_err(|e| format!("another attempt at this switch is running ({e})"))
}

// writes: fleet's own
fn clear_pending(global: &Path, seat: &str) {
    if let Ok(path) = checked_state_path(global, seat) {
        let _ = std::fs::remove_file(path);
    }
}

// -- the live apply ------------------------------------------------------------------------------------------------------

const MAX_WAIT_S: f64 = 86_400.0 * 365.0;

fn safe_duration_secs(s: f64) -> std::time::Duration {
    if !s.is_finite() || s <= 0.0 {
        std::time::Duration::ZERO
    } else {
        fleetd_infra::time::safe_duration_secs(s.min(MAX_WAIT_S))
    }
}

fn sleep(s: f64) {
    if s.is_finite() && s > 0.0 {
        std::thread::sleep(safe_duration_secs(s));
    }
}

/// Why a live apply did not end in a switch the pane showed.
enum Unapplied {
    /// The moment was wrong (an open turn, a person in the pane, a hold): the next turn end may take it.
    Wait(String),
    /// The pane was asked and did not take it.
    Refused(String),
    /// Confirmed, but the pane did not show the model: the next served turn decides.
    Unproven(String),
}

/// Whether the seat's own turn is over: IDLE, or WORKING on what outlives a turn (its helpers, a background shell).
/// Those hold a rest or a close, never a `/model`: the composer is free and a helper keeps its own model. A lead
/// with helpers is WORKING at nearly every turn end, so asking for IDLE alone never typed its switch.
fn turn_over(state: Option<&str>, record: &Map<String, Value>, k: &Knobs) -> bool {
    let ended = || {
        let path = crate::facts::newest_transcript(text(record, "config_home")?, text(record, "session")?)?;
        crate::working::ending(&path, k.tail_bytes)
    };
    match state {
        Some("IDLE") => true,
        Some(crate::working::WORKING) => matches!(ended(), Some(crate::working::Ending::Ended)),
        _ => false,
    }
}

fn turn_end_ready(duty: &SeatsDuty, host: &dyn PaneHost, record: &Map<String, Value>, k: &Knobs, wait: bool) -> Result<String, String> {
    if !matches!(text(record, "harness"), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) {
        return Err("only Claude Code's known model command may be typed".into());
    }
    let deadline = std::time::Instant::now()
        .checked_add(safe_duration_secs(k.quiet_s))
        .unwrap_or_else(std::time::Instant::now);
    loop {
        let (turn, turn_why) = match text(record, "session") {
            Some(session) => duty.session_turn(session, crate::record::now_epoch(), record),
            None => (None, "the record names no session".to_owned()),
        };
        let why = if turn_over(turn, record, k) {
            let live = text(record, "handle").filter(|h| host.list(None).is_ok_and(|rows| rows.iter().any(|p| p.handle == *h && p.live())));
            match live { Some(handle) => return Ok(handle.to_owned()), None => "no live pane is the seat's".to_owned() }
        } else {
            format!("turn not ended: {} ({turn_why})", turn.unwrap_or("UNKNOWN"))
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now()).as_secs_f64();
        if !wait || remaining <= 0.0 { return Err(why); }
        let tick = if k.quiet_s >= 2.0 { TURN_WAIT_TICK_S } else { READ_TICK_S };
        sleep(tick.min(remaining));
    }
}

/// [`turn_end_ready`] now, for the other command fleet types at a turn end (`/rename`, SeatsDuty::rename_session).
pub(crate) fn turn_ended(duty: &SeatsDuty, host: &dyn PaneHost, record: &Map<String, Value>) -> Result<(), String> {
    turn_end_ready(duty, host, record, &Knobs::read(&duty.global_dir)?, false).map(|_| ())
}

/// The word Claude Code's `/model` takes for `model`: the tier alias `seat.model_tier_models` maps to exactly this
/// id (the window suffix dropped), else the id itself. The confirmation and the readback still read the model's own
/// family, so an alias the harness maps elsewhere fails, never switches silently.
fn pane_form(k: &Knobs, model: &str) -> String {
    let bare = if !k.suffix.is_empty() { model.strip_suffix(k.suffix.as_str()).unwrap_or(model) } else { model };
    k.tier_models.iter()
        .filter_map(|w| w.split_once('='))
        .find(|(tier, actual)| !tier.trim().is_empty() && actual.trim().eq_ignore_ascii_case(bare))
        .map_or_else(|| model.to_owned(), |(tier, _)| tier.trim().to_owned())
}

/// The line where Claude Code says it kept its model (`Kept model as …`) in answer to THIS attempt: only below the last `/model <typed>` echo in the tail.
fn kept_model(tail: &str, typed: &str) -> Option<String> {
    answered(tail, typed).find(|l| l.contains("Kept model")).map(|l| format!("the harness kept its model ({}): `/model {typed}` was not taken", l.trim()))
}

/// Claude Code's `Set model to …` naming `family` in answer to THIS attempt. It asks "Switch model?" only when the switch
/// would lose a warm cache (2.1.356: "This conversation is cached for the current model"), so after a compaction or a
/// quiet hour this line is the whole answer.
fn set_model(tail: &str, typed: &str, family: &str) -> bool {
    answered(tail, typed).any(|l| l.contains("Set model to") && model_family(l).contains(family))
}

/// The lines below the last `/model <typed>` echo in the tail; none before the echo shows.
fn answered<'a>(tail: &'a str, typed: &str) -> impl Iterator<Item = &'a str> {
    let echo = format!("/model {typed}");
    let lines: Vec<&str> = tail.lines().collect();
    let from = lines.iter().rposition(|l| l.trim_end().ends_with(echo.as_str())).map_or(lines.len(), |at| at + 1);
    lines.into_iter().skip(from)
}

fn send(duty: &SeatsDuty, host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, model: &str, window: Option<i64>, k: &Knobs) -> Result<String, Unapplied> {
    use Unapplied::{Refused, Unproven, Wait};
    let handle = turn_end_ready(duty, host, record, k, true).map_err(Wait)?;
    // A second read closes the turn -> send gap; no screen substring alone authorizes a model switch.
    turn_end_ready(duty, host, record, k, false).map_err(|why| Wait(format!("the turn/composer changed before send: {why}")))?;
    if let Some(window) = window {
        let (latest, why) = context_tokens(record, k);
        if latest.is_none_or(|t| t > window) {
            return Err(Wait(format!("the current context no longer fits the target window{}", why.map_or_else(|| format!(" ({} > {window})", py_num(latest)), |w| format!(": {w}")))));
        }
    }
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let register = duty.register();
    let holds = DutyHolds { duty, register: &register, now: None, asking: None };
    let gated = Gated::new(host, Some(&holds), hs.number("seats.presence_settle_s").unwrap_or_else(|_| fleetd_infra::settings_read::fleet_default_f64("seats.presence_settle_s")))
        .with_harness(text(record, "harness"));
    let typed = pane_form(k, model);
    match gated.type_into(seat, &handle, &format!("/model {typed}"), &mut sleep) {
        Typed::Sent => {}
        Typed::Held { why, .. } => return Err(Wait(format!("the seat is held: {why}"))),
        Typed::Present(why) => return Err(Wait(format!("a person is present in its pane ({why})"))),
        Typed::Refused(why) => return Err(Refused(why)),
    }
    let pane = |e: crate::host::HostError| Refused(format!("the model pane failed during the guarded apply (HostError: {e})"));
    let escape = || keys::type_key(host, &handle, ESCAPE).map_err(pane);
    let family = model_family(model);
    let shown = || format!("confirmed `/model {typed}` and read the actual model on the pane");
    let mut confirmed = false;
    for _ in 0..CONFIRM_READS {
        let tail = host.tail(&handle, CONFIRM_TAIL).map_err(pane)?;
        if let Some(why) = kept_model(&tail, &typed) {
            escape()?;
            return Err(Refused(why));
        }
        if set_model(&tail, &typed, &family) { return Ok(shown()); }
        if tail.contains("Switch model?") {
            if !tail.lines().filter(|l| l.contains("Yes, switch to")).any(|l| model_family(l).contains(&family)) {
                escape()?;
                return Err(Refused("unexpected model choice in the confirmation".into()));
            }
            confirmed = true;
            break;
        }
        if tail.contains("Select a model") || tail.contains("Use /model") {
            escape()?;
            return Err(Refused("unexpected model choice rather than the confirmation".into()));
        }
        sleep(READ_TICK_S);
    }
    if !confirmed {
        escape()?;
        return Err(Refused("the harness offered no exact switch confirmation".into()));
    }
    keys::type_key(host, &handle, ENTER).map_err(pane)?;
    for _ in 0..CONFIRM_READS {
        let tail = host.tail(&handle, READBACK_TAIL).map_err(pane)?;
        if let Some(why) = kept_model(&tail, &typed) {
            escape()?;
            return Err(Refused(why));
        }
        if set_model(&tail, &typed, &family) || !tail.contains("Switch model?") && tail.lines().any(|l| model_family(l).starts_with(&family)) {
            return Ok(shown());
        }
        sleep(READ_TICK_S);
    }
    Err(Unproven("the requested model was not displayed after confirmation".into()))
}

fn safe_send(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, model: &str, window: Option<i64>, k: &Knobs) -> Result<String, Unapplied> {
    let host = resolve_host(duty, text(record, "pane_host"), "model").map_err(Unapplied::Refused)?;
    send(duty, host.as_ref(), seat, record, model, window, k)
}

fn verified(duty: &SeatsDuty, seat: &str, model: &str, because: Option<&str>, by: Option<&str>) -> Option<String> {
    let at = crate::record::now_epoch();
    let settings = start_settings(&duty.global_dir);
    let wrote = duty.register().update_map(seat, |current| {
        // A proxy seat's `model` moves only when it is no alias of its own (moves_model).
        if moves_model(current, &settings) { current.insert("model".into(), json!(model)); }
        for (key, value) in [("model_source", json!("launch")), ("upstream_model", json!(model)), ("live_model", json!(model)),
                             ("model_chosen_at", json!(at)), ("model_chosen_by", json!(by.filter(|b| !b.is_empty()))),
                             ("model_chosen_because", json!(because.filter(|b| !b.is_empty()))), ("model_apply_verified", json!("pane"))] {
            current.insert(key.into(), value);
        }
        true
    });
    match wrote {
        Ok(true) => Some("model kernel receipt is UNKNOWN on a home with no kernel mounted".into()),
        _ => Some("the model proved live but its seat record stopped reading".into()),
    }
}

fn record_live_selection(duty: &SeatsDuty, seat: &str, since: Option<f64>) -> (Option<String>, Option<String>) {
    let Ok(k) = Knobs::read(&duty.global_dir) else { return (None, None) };
    let register = duty.register();
    let Ok(Some(record)) = register.get_map(seat) else { return (None, None) };
    if record.get("error").is_some_and(|e| !e.is_null()) || !matches!(text(&record, "model_source"), Some("launch" | "adopted-launch")) {
        return (None, None);
    }
    let lines = match transcript(&record, &k) { Ok(l) => l, Err(why) => return (None, Some(why)) };
    let Some(chosen) = attached_model(&lines, since).filter(|m| valid_model(m)) else { return (None, None) };
    let settings = DutyRecipeSettings { global: &duty.global_dir };
    if crate::recipe::refusal(&settings, &record, &chosen).ok().flatten().is_some() {
        return (None, Some("the attached switch is not allowed by this seat's name".into()));
    }
    let key = launch_key(&record);
    let recorded = record.get(key).cloned();
    // An attachment names no window suffix. Read as another model it would rewrite a chosen `…[1m]` as a person's bare id,
    // which a start does not honor (start_args::start_model).
    if text(&record, key).is_some_and(|held| served_as(&k, held, &chosen)) {
        return (None, None);
    }
    let settings = start_settings(&duty.global_dir);
    let wrote = register.update_map(seat, |current| {
        if current.get(key) != recorded.as_ref() { return false; }
        let mut fields = vec![("model_apply_verified", json!("transcript attachment")), ("upstream_model", json!(chosen)), ("live_model", json!(chosen)),
            (key, json!(chosen)), ("model_source", json!("launch")), ("model_chosen_by", json!(super::start_args::CHOSEN_INTERACTIVELY)), ("model_chosen_at", json!(crate::record::now_epoch()))];
        if moves_model(current, &settings) { fields.push(("model", json!(chosen))); }
        for (key, value) in fields { current.insert(key.into(), value); }
        true
    });
    match wrote {
        Ok(true) => (Some(format!("recorded harness-confirmed interactive `{chosen}` for the next launch")), None),
        Ok(false) => (None, Some("the launch model changed during reconciliation".into())),
        Err(e) => (None, Some(format!("the interactive launch record could not be written: {e}"))),
    }
}

/// Which of a seat's own moments the consumer runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment { TurnEnd, Compact }

pub fn apply_pending(duty: &SeatsDuty, seat: &str, moment: Moment) -> (Option<String>, Option<String>) {
    let global = duty.global_dir.clone();
    if pending(&global, seat).is_none() {
        return if moment == Moment::Compact { record_live_selection(duty, seat, None) } else { (None, None) };
    }
    let k = match Knobs::read(&global) { Ok(k) => k, Err(why) => return (None, Some(why)) };
    // The attempt before this one waits as long for its turn's end, then types.
    let _held = match attempt_lock(&global, seat, 2.0 * k.quiet_s) { Ok(held) => held, Err(why) => return (None, Some(why)) };
    let Some(row) = pending(&global, seat) else { return (None, None) };
    let model = text(&row, "model").unwrap_or("").to_owned();
    let record = match duty.register().get_map(seat) { Ok(Some(r)) => r, _ => return (None, Some("the seat has no record".into())) };
    if text(&record, "harness") == Some(crate::recipe::VENDOR_CLI) {
        clear_pending(&global, seat);
        return (Some(format!("a vendor CLI takes its model at its start, so no switch to {model} waits")), None);
    }
    let not_applied = |why: String, refused: bool| {
        note_unapplied(duty, seat, &row, &record, moment, &why, refused);
        (None, Some(why))
    };
    let moment_of = |key: &str| row.get(key).and_then(Value::as_f64);
    let typed = moment_of(TYPED);
    let lines = transcript(&record, &k).unwrap_or_default();
    if let Some((on, at)) = served_in(&lines) {
        let since_typed = typed.is_none_or(|t| at.is_some_and(|a| a > t));
        if since_typed && served_as(&k, &model, &on) {
            clear_pending(&global, seat);
            return (Some(format!("{seat} is served by {on}: the switch to {model} is done")), None);
        }
        let was = text(&row, "served");
        if !served_as(&k, &model, &on) && was.is_some_and(|was| !served_as(&k, was, &on)) {
            // The harness attaches the model a person selects; a fallback it takes by itself has no attachment.
            if attached_model(&lines, moment_of("at")).is_some_and(|m| served_as(&k, &m, &on)) {
                let (kept, _) = record_live_selection(duty, seat, moment_of("at"));
                clear_pending(&global, seat);
                return (Some(format!("{on} was chosen in the pane, so the switch to {model} is withdrawn{}", kept.map_or_else(String::new, |l| format!("; {l}")))), None);
            }
            return not_applied(format!("the seat is served by {on}, neither the model it ran when this was asked nor the one asked for"), false);
        }
        if was.is_none() && matches!((tier(&k.tiers, &model), tier(&k.tiers, &on)), (Some(a), Some(b)) if a != b) {
            return not_applied(format!("the seat is served by {on}, another tier, and this older row does not say what served it when it was asked, so a person may have chosen it; ask again to switch it"), true);
        }
        if typed.is_some() && since_typed {
            return not_applied(format!("`/model` was typed and the next turn was still served by {on}"), true);
        }
    }
    if typed.is_some() { return (None, Some("typed; no turn has been served since".into())); }
    if moment == Moment::TurnEnd && row.contains_key(REFUSED) { return (None, text(&row, "why").map(str::to_owned)); }
    // A window that holds the session needs no compaction. One that is UNKNOWN waits for the first boundary, past which the
    // session is as small as it gets.
    let window = match (moment, cached_probe(&global, &record, &model, &k, false).0) {
        (Moment::Compact, _) => None,
        (Moment::TurnEnd, None) if !row.contains_key(COMPACTED) => return (None, text(&row, "why").map(str::to_owned)),
        (Moment::TurnEnd, known) => known,
    };
    let (line, why) = match safe_send(duty, seat, &record, &model, window, &k) {
        Ok(line) => (Some(line), verified(duty, seat, &model, text(&row, "because"), text(&row, "model_chosen_by"))),
        Err(Unapplied::Unproven(why)) => (None, Some(why)),
        Err(Unapplied::Wait(why)) => return not_applied(why, false),
        Err(Unapplied::Refused(why)) => return not_applied(why, true),
    };
    let wrote = update_pending(&global, seat, &row, |row| {
        row.remove(REFUSED);
        row.insert(TYPED.into(), json!(crate::record::now_epoch()));
    });
    (line, wrote.err().or(why))
}

/// Keep why a pending switch did not apply on its row, and tell the seat's lead once: at a refusal, or when a second
/// compact boundary passes with nothing but wrong moments.
fn note_unapplied(duty: &SeatsDuty, seat: &str, row: &Map<String, Value>, record: &Map<String, Value>, moment: Moment, why: &str, refused: bool) {
    let owed = !row.contains_key(TOLD) && (refused || (moment == Moment::Compact && row.contains_key(COMPACTED)));
    let told = owed && tell_lead(duty, seat, row, record, why);
    let _ = update_pending(&duty.global_dir, seat, row, |row| {
        let at = json!(crate::record::now_epoch());
        row.insert("why".into(), json!(why));
        row.insert("tried_at".into(), at.clone());
        row.remove(TYPED);
        if refused { row.insert(REFUSED.into(), at.clone()); } else { row.remove(REFUSED); }
        if told { row.insert(TOLD.into(), at.clone()); }
        if moment == Moment::Compact { row.insert(COMPACTED.into(), at); }
    });
}

/// One keyed line to the seat's lead ([`crate::lead::candidates`]), never to the seat itself. -> whether it was delivered.
fn tell_lead(duty: &SeatsDuty, seat: &str, row: &Map<String, Value>, record: &Map<String, Value>, why: &str) -> bool {
    let (Some(tell), Ok(settings)) = (&duty.seat_tell, read_settings_map(&duty.global_dir)) else { return false };
    let setting = |key: &str| settings.get(key).cloned().or_else(|| (key == "proxywatch.outbox_lead_project").then(|| json!("fleet")));
    let leads = crate::lead::candidates(&duty.global_dir, duty.chat_dir.as_deref(), record, &setting, crate::record::now_epoch());
    let Some(lead) = leads.into_iter().find(|name| !name.eq_ignore_ascii_case(seat)) else { return false };
    let model = text(row, "model").unwrap_or("");
    let body = format!("[ACT] @{lead} {seat} is not on {model} yet: {why}. Its next compaction tries once more; `fleet seat model {seat} {model}` types it now if the pane is free, and `fleet seat model {seat}` shows where it stands.");
    let key = format!("seats/pending-model/{seat}@{}", row.get("at").and_then(Value::as_f64).unwrap_or(0.0) as i64);
    tell(&lead, &body, &key).map_or_else(|why| why.starts_with(fleetd_bones::bnw::REUSED), |()| true)
}

/// Skip the worker only when there is no pending model switch and, at a compact boundary, no candidate
/// for interactive `/model` reconciliation. A missing own record can still be imported.
pub fn has_boundary_work(global: &Path, state_root: &Path, seat: &str, moment: Moment) -> bool {
    let Ok(pending_path) = checked_state_path(global, seat) else {
        return false;
    };
    if std::fs::symlink_metadata(&pending_path).is_ok_and(|m| m.is_file()) {
        return true;
    }
    if moment == Moment::TurnEnd { return false; }
    let own = crate::record::record_path(state_root, seat);
    let Some(record) = read_object(&own) else {
        // get_map can import a legacy seat. Leave indexing and any import on the worker;
        // the synchronous fast path may skip only when the old tree is absent too.
        return global.join(super::launch_tree_root(global)).try_exists().unwrap_or(true);
    };
    !record.get("error").is_some_and(|e| !e.is_null())
        && matches!(text(&record, "model_source"), Some("launch" | "adopted-launch"))
        && !record.get("node").is_some_and(|n| !n.is_null())
        && text(&record, "config_home").is_some()
        && text(&record, "session").is_some()
}

/// [`apply_pending`] for a caller that holds roots, not a duty (the hooks front), its line to a lead posted through `tell`.
pub fn apply_pending_at(global: &Path, state_root: &Path, chat_dir: Option<PathBuf>, tell: fleetd_bones::bnw::Tell, seat: &str, moment: Moment) -> (Option<String>, Option<String>) {
    apply_pending(&SeatsDuty::new(global, state_root, chat_dir).with_seat_tell(tell), seat, moment)
}

// -- the verb ------------------------------------------------------------------------------------------------------------

fn lead_refusal(duty: &SeatsDuty, caller: &str, seat: &str, record: &Map<String, Value>) -> Option<String> {
    let Some(project) = text(record, "room").or_else(|| text(record, "project")) else {
        return Some(format!("{seat}'s record names no room or project, so it has no project lead to ask; only its own seat may switch it (record the project with `fleet seat set {seat} --project NAME`)"));
    };
    let repr = crate::pytext::py_repr(project);
    let key = match project_key_from_global(&duty.global_dir, project) {
        Err(e) => return Some(format!("the project {repr} behind {seat} could not be resolved to a registry key ({e}), so its lead is UNKNOWN; only its own seat may switch it until the project registry reads")),
        Ok(None) => return Some(format!("the project {repr} behind {seat} is no registered project, so it has no authored lead; only its own seat may switch it")),
        Ok(Some(key)) => key,
    };
    match project_lead(&duty.global_dir, &key) {
        Err(e) => Some(format!("project {key}'s authored lead could not be read ({e}), so {seat} has no lead to ask; only its own seat may switch it until the registry reads")),
        Ok(Some(lead)) if lead == caller => None,
        Ok(None) => Some(format!("project {key} has no authored lead (its team names none, or names more than one), so {seat} has no project lead to ask; only its own seat may switch it (a project's team is authored in the fab home's registry-authored.json)")),
        Ok(Some(lead)) => Some(format!("only {seat} or its authored project lead ({lead}) may switch it")),
    }
}

/// Who besides the seat and its lead may switch it, as every refusal names it.
fn switch_caps_clause(caps: &[String]) -> String {
    if caps.is_empty() {
        format!("{SWITCH_CAPS_KEY} names no capability, so no other caller may")
    } else {
        format!("or a caller holding {} ({SWITCH_CAPS_KEY})", caps.join(" or "))
    }
}

fn doc(duty: &SeatsDuty, k: &Knobs, starts: &Map<String, Value>, seat: &str, record: &Map<String, Value>) -> Value {
    let fold = duty.fact_settings.as_deref().map(|s| FoldSettings(s, &duty.global_dir));
    let plain = DutyRecipeSettings { global: &duty.global_dir };
    let settings: &dyn crate::recipe::Settings = match &fold { Some(f) => f, None => &plain };
    let recorded = recorded(record);
    let running = live(record, k);
    let live = running.model.clone();
    let outside = |m: Option<&str>| m.and_then(|m| match crate::recipe::refusal(settings, record, m) { Ok(o) => o, Err(e) => Some(format!("UNKNOWN: {e}")) });
    let outside = outside(recorded).or_else(|| outside(live.as_deref()));
    let held = pending(&duty.global_dir, seat);
    // A launch line carries its own suffix, so it is compared whole.
    let agrees = |r: &str, l: &str| if running.served { served_as(k, r, l) } else { crate::recipe::same_model(r, l) };
    json!({
        "seat": seat, "recorded": recorded,
        "recorded_source": text(record, "model_source").unwrap_or(if recorded.is_some() { launch_key(record) } else { "unrecorded" }),
        "live": live, "live_source": running.source, "served_at": running.at.filter(|_| running.served).map(crate::pytext::epoch_ts),
        "window": window_said(k, recorded, &running), "start": super::start_args::start_model(record, starts),
        "pending": held.as_ref().and_then(|h| h.get("model")).cloned().unwrap_or(Value::Null),
        "pending_says": held.as_ref().map(pending_says),
        "mismatch": matches!((recorded, live.as_deref()), (Some(r), Some(l)) if !agrees(r, l)),
        "smaller": matches!((recorded, live.as_deref()), (Some(r), Some(l)) if smaller(&k.tiers, r, l)),
        "outside_name": outside,
    })
}

/// Where a pending switch stands, in words.
fn pending_says(row: &Map<String, Value>) -> String {
    let (model, why) = (text(row, "model").unwrap_or(""), text(row, "why").unwrap_or("no reason was recorded"));
    if row.contains_key(TYPED) {
        format!("switch to {model} typed, waiting for a turn it serves")
    } else if row.contains_key(REFUSED) {
        format!("switch to {model} refused, tried again at the next compact: {why}")
    } else {
        format!("switch to {model} pending the next turn end or compact that can take it: {why}")
    }
}

fn one(duty: &SeatsDuty, k: &Knobs, seat: &str, record: &Map<String, Value>, as_json: bool) -> CliAnswer {
    let d = doc(duty, k, &start_settings(&duty.global_dir), seat, record);
    if as_json { return json_answer(&d); }
    let s = |key: &str| d[key].as_str().map(str::to_owned);
    let mut line = format!("{seat}: recorded {} ({}); live {} ({})", s("recorded").unwrap_or_else(|| "none".into()), s("recorded_source").unwrap_or_default(),
                           s("live").unwrap_or_else(|| "UNKNOWN".into()), s("live_source").filter(|w| !w.is_empty()).unwrap_or_else(|| "transcript".into()));
    if let Some(start) = s("start").filter(|st| Some(st) != s("recorded").as_ref()) {
        line.push_str(&format!("; a start chooses {start}"));
    }
    if d["mismatch"] == true { line.push_str("  MISMATCH: the live model is not the recorded launch model"); }
    if d["smaller"] == true {
        line.push_str(&format!("  SMALLER: a resume would start it on a smaller tier than it runs, and is refused (`fleet seat model {seat} {}` records the live one)", s("live").unwrap_or_default()));
    }
    if let Some(outside) = s("outside_name") { line.push_str(&format!("  OUTSIDE ITS NAME: {outside}")); }
    if let Some(window) = s("window") { line.push_str(&format!("; its window: {window}")); }
    if let Some(says) = s("pending_says") { line.push_str(&format!("; {says}")); }
    CliAnswer::out(0, vec![line])
}

fn table(duty: &SeatsDuty, k: &Knobs, as_json: bool) -> CliAnswer {
    let (register, starts) = (duty.register(), start_settings(&duty.global_dir));
    let docs: Vec<Value> = register.names().unwrap_or_default().into_iter()
        .filter_map(|seat| match register.get_map(&seat) { Ok(Some(r)) if r.get("error").is_none_or(Value::is_null) => Some(doc(duty, k, &starts, &seat, &r)), _ => None })
        .collect();
    if as_json { return json_answer(&json!({"seats": docs})); }
    let mut lines: Vec<String> = docs.iter().map(|d| {
        let mut line = format!("{:<28} recorded {:<28} live {}", d["seat"].as_str().unwrap_or(""), d["recorded"].as_str().unwrap_or("none"), d["live"].as_str().unwrap_or("UNKNOWN"));
        if d["mismatch"] == true { line.push_str("  MISMATCH"); }
        if d["smaller"] == true { line.push_str("  SMALLER"); }
        if !d["outside_name"].is_null() { line.push_str("  OUTSIDE ITS NAME"); }
        if let Some(says) = d["pending_says"].as_str() { line.push_str(&format!("  ({says})")); }
        line
    }).collect();
    // A record changed fleet-wide says nothing about what runs: the seats it left behind, by their last served turn.
    let left: Vec<String> = docs.iter().filter(|d| d["mismatch"] == true && d["live_source"] == SERVED)
        .map(|d| format!("  {} served by {} at {}, recorded {}", d["seat"].as_str().unwrap_or(""), d["live"].as_str().unwrap_or(""), d["served_at"].as_str().unwrap_or("a time its row does not name"), d["recorded"].as_str().unwrap_or("none")))
        .collect();
    if !left.is_empty() {
        lines.push(format!("{} seat(s) still served by another model than recorded, by the last served turn:", left.len()));
        lines.extend(left);
    }
    if lines.is_empty() { lines.push("fleet seat model: no seat records to read".into()); }
    CliAnswer::out(0, lines)
}

enum Parsed { Words(Vec<String>, Option<String>, bool, bool), Refused(CliAnswer) }

fn parse(rest: &[String]) -> Parsed {
    let usage = |e: String| Parsed::Refused(refuse_lines(2, &format!("fleet seat model: {e}\n{USAGE}")));
    let (mut words, mut because, mut dry, mut as_json, mut i) = (Vec::new(), None::<String>, false, false, 0);
    while i < rest.len() {
        let w = rest[i].as_str();
        if HELP.contains(&w) { return usage(format!("{w} asks for usage")); }
        match w {
            "--because" => {
                if i + 1 >= rest.len() || because.is_some() { return usage("--because wants one value".into()); }
                because = Some(rest[i + 1].clone());
                i += 2;
                continue;
            }
            "--dry-run" => dry = true,
            "--json" => as_json = true,
            _ if w.starts_with("--") => {
                if let Some(h) = rest[i + 1..].iter().find(|a| HELP.contains(&a.as_str())) { return usage(format!("{h} asks for usage")); }
                return Parsed::Refused(not_served_flag(w));
            }
            _ => words.push(w.to_owned()),
        }
        i += 1;
    }
    Parsed::Words(words, because, dry, as_json)
}

/// Whether `fleet seat model` words write (duty.rs `seat_writes`): a seat and a model, not a dry run or a help ask.
pub(super) fn writes(rest: &[String]) -> bool {
    matches!(parse(rest), Parsed::Words(words, _, false, _) if words.len() == 2) && !asks_help(rest)
}

pub(super) fn serve(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, because, dry_run, as_json) = match parse(rest) { Parsed::Words(w, b, d, j) => (w, b, d, j), Parsed::Refused(ans) => return ans };
    if words.len() > 2 { return refuse_lines(2, &format!("fleet seat model: one seat and at most one model\n{USAGE}")); }
    let k = match Knobs::read(&duty.global_dir) { Ok(k) => k, Err(e) => return CliAnswer::refuse(1, format!("fleet seat model: settings did not read: {e}")) };
    let Some(seat) = words.first() else { return table(duty, &k, as_json) };
    let seat = seat.as_str();
    if !crate::record::valid_name(seat) {
        return refuse_lines(2, &format!("fleet seat model: {} is no seat name\n{USAGE}", crate::pytext::py_repr(seat)));
    }
    let register = duty.register();
    let record = match register.get_map(seat) {
        Ok(Some(r)) => r,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat model: unknown seat {}: `fleet seat add` records one", crate::pytext::py_repr(seat))),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat model: {seat}'s record did not read: {e}")),
    };
    let Some(asked) = words.get(1) else { return one(duty, &k, seat, &record, as_json) };
    let model = canonical_model(&k, asked);
    let because: String = because.unwrap_or_default().trim().chars().take(400).collect();
    if k.tiers.iter().any(|t| t.trim().eq_ignore_ascii_case(asked)) && because.is_empty() {
        return CliAnswer::refuse(2, "fleet seat model: a plain tier switch needs --because TEXT naming why".into());
    }
    if !valid_model(&model) {
        return refuse_lines(2, &format!("fleet seat model: {} is no model id\n{USAGE}", crate::pytext::py_repr(&model)));
    }
    let caller = caller_seat(call.caller_text("name").unwrap_or(""));
    if caller != seat {
        if let Some(why) = lead_refusal(duty, caller, seat, &record) {
            let held: BTreeSet<String> = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
                .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            match duty.holds_any(&held, &k.switch_caps) {
                Ok(Some(_)) => {}
                Ok(None) => return refuse_lines(2, &format!("fleet seat model: {why}; {}", switch_caps_clause(&k.switch_caps))),
                Err(e) => return CliAnswer::refuse(1, format!("fleet seat model: refused - {}", e.detail.unwrap_or_else(|| e.reason.to_owned()))),
            }
        }
    }
    let fold = duty.fact_settings.as_deref().map(|s| FoldSettings(s, &duty.global_dir));
    let plain = DutyRecipeSettings { global: &duty.global_dir };
    let settings: &dyn crate::recipe::Settings = match &fold { Some(f) => f, None => &plain };
    match crate::recipe::refusal(settings, &record, &model) {
        Ok(Some(outside)) => return CliAnswer::refuse(1, format!("fleet seat model: refused - {outside}; nothing was written")),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat model: refused - the seat's name table did not read ({e}); nothing was written")),
        Ok(None) => {}
    }
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
        return vendor(duty, seat, &record, &model, dry_run, as_json);
    }
    // A repeat is checked BEFORE the probe, which writes its cache: a do-nothing call writes nothing at all.
    let driven = record.get("agent_cmd").and_then(Value::as_str).is_some_and(|cmd| !cmd.trim().is_empty());
    let settings_map = start_settings(&duty.global_dir);
    // A proxy seat whose `model` must move with its upstream is no repeat while the two disagree: the re-run is the
    // backfill.
    let launches = !moves_model(&record, &settings_map) || launch_key(&record) == "model" || text(&record, "model") == text(&record, "upstream_model");
    let same = recorded(&record).is_some_and(|r| r == model || (!k.suffix.is_empty() && !model.ends_with(&k.suffix) && r == format!("{model}{}", k.suffix)))
        && (!driven || launch_model(&record).is_some_and(|lm| crate::recipe::same_model(&lm, &model))) && launches;
    let chosen = if launch_key(&record) == "model" {
        super::start_args::verb_chosen(&record).is_some()
    } else {
        text(&record, "model_source") == Some("launch")
    };
    // A typed switch only waits for its first served turn: typing it again adds nothing.
    let settled = pending(&duty.global_dir, seat).is_none_or(|p| p.contains_key(TYPED) && text(&p, "model") == recorded(&record));
    if same && chosen && settled {
        return CliAnswer::out(0, vec![format!("fleet seat model {seat}: already recorded as its launch model: nothing was written and nobody was told")]);
    }
    let (variant, mut window, mut source) = resolve(&duty.global_dir, &record, &model, &k, !dry_run);
    let (tokens, tokens_why) = context_tokens(&record, &k);
    // A window that holds the session's tokens applies at once; a shrink or an UNKNOWN size or window waits for the
    // compact boundary, because a mid-session shrink is the unprecomputed compaction this verb prevents.
    let mut live_now = matches!((window, tokens), (Some(w), Some(t)) if w >= t);
    if !live_now {
        if let (Some(w), why) = same_live_window(&duty.global_dir, &record, &variant, tokens, &k) {
            (window, source, live_now) = (Some(w), why, true);
        }
    }
    if dry_run {
        if as_json { return json_answer(&json!({"seat": seat, "model": variant, "window": window, "tokens": tokens, "apply_now": live_now})); }
        let mut plan = vec![format!("fleet seat model {seat} {variant} - plan (nothing changed):"), format!("  window:  {} ({source})", shown(window)),
                            format!("  tokens:  {} ({})", shown(tokens), tokens_why.as_deref().unwrap_or("transcript usage")),
                            format!("  apply:   {}", if live_now { "now, into the pane" } else { "at the next compact boundary" })];
        if source.starts_with("actual live session carries") { plan.insert(1, "  note:    live context proves a lower bound, not the model's full capacity".into()); }
        return CliAnswer::out(0, plan);
    }
    let reaimed = if driven {
        match crate::recipe::with_model(&record, &variant) {
            (Some(moved), _) => Some(moved),
            (None, why) => return CliAnswer::refuse(1, format!("fleet seat model: {}; nothing was written", why.unwrap_or_else(|| format!("its launch line cannot be aimed at {variant}")))),
        }
    } else {
        None
    };
    let chosen_at = crate::record::now_epoch();
    match register.update_map(seat, |current| {
        let key = launch_key(current);
        if moves_model(current, &settings_map) { current.insert("model".into(), json!(variant)); }
        // The chooser is stamped with the choice, so a start reads it (start_args::start_model) and an earlier interactive
        // echo's `model_chosen_by` cannot outlive it.
        for (key, value) in [(key, json!(variant)), ("model_source", json!("launch")), ("model_chosen_at", json!(chosen_at)), ("model_chosen_by", json!(caller))] { current.insert(key.into(), value); }
        if let Some(moved) = &reaimed {
            for (key, value) in moved { current.insert(key.clone(), value.clone()); }
        }
        true
    }) {
        Ok(true) => {}
        Ok(false) => return CliAnswer::refuse(1, format!("fleet seat model: {seat}'s record stopped reading; nothing was written")),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat model: {e}; nothing was written")),
    }
    let mut lines = vec![format!("fleet seat model: {seat}'s launch model is {variant} (window {}, {source}); relaunch, rehome and wake resume on it", shown(window))];
    let because_opt = Some(because.as_str()).filter(|b| !b.is_empty());
    if driven {
        clear_pending(&duty.global_dir, seat);
        if let Some(b) = because_opt { lines.push(format!("fleet seat model: {caller} asked for it because {b}")); }
        return CliAnswer::out(0, lines);
    }
    let pend = |i: Intent<'_>, lines: &mut Vec<String>| if let Err(e) = set_pending(&duty.global_dir, seat, i) { lines.push(format!("fleet seat model: the pending switch did not write: {e}")); };
    let serving = live_model(&record, &k).0;
    let intent = Intent { model: &variant, window, why: "", by: Some(caller), because: because_opt, previous: record.get("upstream_model").cloned(), phase: "live-apply", served: serving.as_deref(), marks: &[] };
    if live_now {
        let Ok(Some(record)) = register.get_map(seat) else {
            return CliAnswer::refuse(1, "fleet seat model: the requested launch model was recorded, but live apply stopped when the record stopped reading".into());
        };
        let held = attempt_lock(&duty.global_dir, seat, 0.0);
        let sent = match &held { Ok(_) => safe_send(duty, seat, &record, &variant, window, &k), Err(why) => Err(Unapplied::Wait(why.clone())) };
        match sent {
            Ok(line) => {
                let why = verified(duty, seat, &variant, Some(because_opt.unwrap_or("owner-authorized switch request")), Some(caller));
                pend(Intent { why: "typed; no turn has been served since", marks: &[TYPED], ..intent }, &mut lines);
                lines.push(format!("fleet seat model: {line}"));
                if let Some(b) = because_opt { lines.push(format!("fleet seat model: {caller} asked for it because {b}")); }
                if let Some(why) = why { lines.push(format!("fleet seat model: {why}")); }
            }
            Err(unapplied) => {
                // The caller hears a refusal here, so its lead is not told again.
                let (why, marks, next): (_, &[&str], _) = match unapplied {
                    Unapplied::Wait(why) => (why, &[], "the seat's next turn end types it"),
                    Unapplied::Refused(why) => (why, &[REFUSED, TOLD], "its next compact boundary tries once more, or re-run this command"),
                    Unapplied::Unproven(why) => (why, &[TYPED], "its next served turn decides"),
                };
                pend(Intent { why: &why, marks, ..intent }, &mut lines);
                lines.push(format!("fleet seat model: live model not switched yet ({why}); its launch record retains the requested model; {next}"));
            }
        }
    } else {
        let why = format!("window {} does not hold {} tokens", py_num(window), py_num(tokens));
        pend(Intent { why: &why, phase: "compact", ..intent }, &mut lines);
        let reason = match (window, tokens) {
            (Some(w), Some(t)) => format!("window {w} does not hold the session's {t} tokens"),
            _ => format!("the window or the session's size is UNKNOWN: {}", tokens_why.as_deref().unwrap_or(&source)),
        };
        lines.push(format!("fleet seat model: deferred to the next compact boundary ({reason})"));
    }
    CliAnswer::out(0, lines)
}

/// `fleet seat model <vendor seat> <model>`: the record's model and the line that runs it move together, or nothing is
/// written. A repeat that already agrees writes nothing.
fn vendor(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, model: &str, dry_run: bool, as_json: bool) -> CliAnswer {
    let fields = match crate::recipe::aim_at_model(record, model) {
        Ok(f) => f,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat model: refused - {seat}: {why}; nothing was written. `fleet seat set {seat} --agent-cmd ...` records a line that names one model")),
    };
    let line = |r: &Map<String, Value>| text(r, "agent_cmd").map(str::to_owned);
    let after = { let mut r = record.clone(); r.extend(fields.clone()); r };
    if dry_run {
        if as_json { return json_answer(&json!({"seat": seat, "model": model, "agent_cmd": line(&after), "apply_now": false})); }
        return CliAnswer::out(0, vec![format!("fleet seat model {seat} {model} - plan (nothing changed):"),
            format!("  line:    {}", line(&after).unwrap_or_else(|| "(none on the record; the start fills it from the model)".into())),
            "  apply:   at the next start (a vendor CLI takes its model at launch)".into()]);
    }
    if fields.iter().all(|(k, v)| record.get(k) == Some(v)) && text(record, "model_source") == Some("launch") {
        clear_pending(&duty.global_dir, seat);
        return CliAnswer::out(0, vec![format!("fleet seat model {seat}: already recorded as its launch model and its line runs it: nothing was written")]);
    }
    let chosen_at = crate::record::now_epoch();
    match duty.register().update_map(seat, |current| {
        current.extend(fields.clone());
        current.insert("model_source".into(), json!("launch"));
        current.insert("model_chosen_at".into(), json!(chosen_at));
        true
    }) {
        Ok(true) => {}
        Ok(false) => return CliAnswer::refuse(1, format!("fleet seat model: {seat}'s record stopped reading; nothing was written")),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat model: {e}; nothing was written")),
    }
    clear_pending(&duty.global_dir, seat);
    let aimed = if fields.contains_key("agent_cmd") { "its agent_cmd is aimed at it" } else { "its line names no model of its own" };
    CliAnswer::out(0, vec![format!("fleet seat model: {seat}'s launch model is {model}; {aimed}. A vendor CLI takes its model at launch: `fleet seat relaunch {seat}` starts it on {model}")])
}

#[cfg(test)]
mod tests {
    // Every estate is a temp dir and every pane is [`Fake`]: nothing here can reach a real pane host. The settings name
    // the headless host too, which refuses every send, so a path that ever resolved a host past the fake types nothing.

    use super::{apply_pending, Moment, SeatsDuty};
    use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
    use fleetd_infra::duty::{Call, Duty, Roster, WORDS_OP};
    use serde_json::{json, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct Nobody;
    impl Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> { Some(false) }
    }

    #[derive(Clone, Default)]
    struct Fake { sent: Arc<Mutex<Vec<(String, bool)>>>, aliases: Arc<Mutex<Vec<(String, String)>>>, keeps: Arc<Mutex<Option<String>>>, unasked: Arc<Mutex<bool>>, scrollback: Arc<Mutex<String>> }

    impl Fake {
        fn sent(&self) -> Vec<(String, bool)> { self.sent.lock().unwrap().clone() }
        fn asked(&self) -> Option<String> {
            self.sent().iter().rev().find_map(|(t, _)| t.strip_prefix("/model ").map(str::to_owned))
        }
    }

    impl PaneHost for Fake {
        fn name(&self) -> &str { "fake" }
        fn present(&self) -> bool { true }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            Ok(vec![Pane { handle: "h1".into(), alive: true, agent: Some("claude".into()), ..Pane::default() }])
        }
        fn start(&self, _start: &Start) -> Result<String, HostError> { Err(HostError::refused("the fake starts nothing")) }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> {
            // What earlier attempts left on the screen stays above this one's own `/model` echo.
            let earlier = self.scrollback.lock().unwrap().clone();
            let Some(asked) = self.asked() else { return Ok(format!("{earlier}> ")) };
            let echo = format!("{earlier}> /model {asked}\n");
            if let Some(kept) = self.keeps.lock().unwrap().clone() { return Ok(format!("{echo}  ⎿  {kept}\n> ")); }
            let shipped = [("haiku", "claude-haiku-5-5"), ("sonnet", "claude-sonnet-5-5"), ("opus", "claude-opus-5-5"), ("fable", "claude-fable-5-2")];
            let own = self.aliases.lock().unwrap().iter().find(|(a, _)| *a == asked).map(|(_, m)| m.clone());
            let model = own.or_else(|| shipped.iter().find(|(a, _)| *a == asked).map(|(_, m)| (*m).to_owned())).unwrap_or(asked);
            if *self.unasked.lock().unwrap() { return Ok(format!("{echo}  ⎿  Set model to {model}\n> ")); }
            let confirmed = self.sent().last().is_some_and(|(t, enter)| t == "\r" && !enter);
            Ok(if confirmed { format!("{echo}  {model}\n> ") } else { format!("{echo}Switch model?\n> 1. Yes, switch to {model}\n  2. No") })
        }
        fn send(&self, _handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            self.sent.lock().unwrap().push((text.to_owned(), enter));
            Ok(())
        }
        fn stop(&self, _handle: &str) -> Result<(), HostError> { Ok(()) }
        fn draft(&self, _handle: &str) -> Option<Draft> { Some(Ok((String::new(), DraftState::String))) }
    }

    struct Estate { base: PathBuf, global: PathBuf, chat: PathBuf, home: PathBuf, fake: Fake }

    const SEAT: &str = "alpha";
    const SESSION: &str = "s-0001";

    impl Estate {
        fn new(tag: &str) -> Estate {
            let base = std::env::temp_dir().join(format!("seat-model-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let (global, chat, home) = (base.join("global"), base.join("chat"), base.join("home"));
            for dir in [global.join("seats"), chat.clone(), home.join("projects/p"), base.join("hl")] {
                fs::create_dir_all(dir).unwrap();
            }
            let settings = json!({"seats.rest_quiet_s": 0, "seats.presence_settle_s": 0, "seats.pane_host": "headless",
                                  "seats.headless_state_root": base.join("hl").to_str().unwrap()});
            fs::write(global.join("settings.json"), settings.to_string()).unwrap();
            let account = json!({"additionalModelOptionsCache": [{"value": "claude-fable-5-2[1m]"}],
                                 "additionalModelCostsCache": {"claude-opus-5-5[1m]": {}, "claude-opus-5-5": {}}});
            fs::write(home.join(".claude.json"), account.to_string()).unwrap();
            let usage = json!({"type": "assistant", "message": {"model": "claude-fable-5-2", "usage":
                {"input_tokens": 1000, "cache_read_input_tokens": 250000, "cache_creation_input_tokens": 0}}});
            fs::write(home.join(format!("projects/p/{SESSION}.jsonl")), format!("{usage}\n")).unwrap();
            let record = json!({"seat": SEAT, "harness": "claude-native", "config_home": home.to_str().unwrap(),
                                "session": SESSION, "handle": "h1", "pane_host": "fake", "model": "claude-fable-5-2[1m]",
                                "model_source": "launch", "upstream_model": "claude-fable-5-2[1m]"});
            let estate = Estate { base, global, chat, home, fake: Fake::default() };
            // Through the register's one writer: record.rs is the sole source of a seat record's bytes (record_teeth).
            let mut map = record.as_object().cloned().unwrap();
            crate::record::put_map(&estate.duty().register(), SEAT, &mut map).unwrap();
            estate
        }
        fn turn(&self, busy: bool) {
            let t = crate::record::now_epoch();
            let counters = if busy { json!({"turn-ended-at": t - 120.0, "turn-opened-at": t - 5.0, "call-at": t - 1.0}) }
                           else { json!({"turn-ended-at": t - 1.0, "call-at": t - 30.0}) };
            let path = self.global.join(".state/reflex-state").join(SESSION).join("counters.json");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, counters.to_string()).unwrap();
        }
        fn duty(&self) -> SeatsDuty {
            let fake = self.fake.clone();
            let mut duty = SeatsDuty::new(&self.global, &self.global, Some(self.chat.clone()));
            duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(fake.clone()) as Box<dyn PaneHost>)));
            duty
        }
        fn call(&self, words: &[&str]) -> Value {
            let req = json!({"words": words});
            let who = json!({"name": SEAT, "capabilities": []});
            self.duty().call(&Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&who), roster: &Nobody, deadline: Instant::now() + Duration::from_secs(30) })
                .unwrap_or_else(|r| panic!("{words:?} refused at the seam: {r:?}"))
        }
        fn pending(&self) -> Option<Value> {
            fs::read(self.global.join(".state/seat-model").join(format!("{SEAT}.json"))).ok().map(|b| serde_json::from_slice(&b).unwrap())
        }
        fn record(&self) -> Value { Value::Object(self.duty().register().get_map(SEAT).unwrap().unwrap()) }
        /// One main-chain turn answered by `model` at `at`, the newest row of the seat's transcript, stamped to the
        /// millisecond as Claude Code stamps it.
        fn served(&self, model: &str, at: f64) {
            let path = self.home.join(format!("projects/p/{SESSION}.jsonl"));
            let row = json!({"type": "assistant", "timestamp": crate::pytext::epoch_ts(at).replace('Z', ".247Z"), "message": {"model": model, "stop_reason": "end_turn", "usage": {"input_tokens": 98563}}});
            let held = fs::read_to_string(&path).unwrap_or_default();
            fs::write(path, format!("{held}{row}\n")).unwrap();
        }
        /// A subagent of the session writes its transcript after the turn end: work in flight, the main turn over.
        fn helper_writes(&self) {
            let dir = self.home.join(format!("projects/p/{SESSION}/subagents"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("agent-a1.jsonl"), "{}\n").unwrap();
        }
    }

    impl Drop for Estate {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.base); }
    }

    fn text(v: &Value) -> String {
        ["lines", "notes"].iter().flat_map(|k| v[*k].as_array().cloned().unwrap_or_default()).filter_map(|s| s.as_str().map(str::to_owned)).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn a_mid_turn_seat_gets_a_pending_switch_not_typing() {
        let e = Estate::new("busy");
        e.turn(true);
        let out = e.call(&["seat", "model", SEAT, "claude-opus-5-5[1m]"]);
        assert_eq!(out["rc"], 0, "{out}");
        assert!(e.fake.sent().is_empty(), "nothing is typed into a mid-turn pane: {:?}", e.fake.sent());
        let said = text(&out);
        assert!(said.contains("alpha's launch model is claude-opus-5-5[1m] (window 1000000"), "{said}");
        assert!(said.contains("live model not switched yet (turn not ended: BUSY"), "{said}");
        let pending = e.pending().expect("the switch waits as a pending record");
        assert_eq!(pending["model"], "claude-opus-5-5[1m]");
        assert_eq!(pending["phase"], "live-apply");
        assert_eq!(pending["model_chosen_by"], SEAT);
        assert_eq!(pending["previous_model"], "claude-fable-5-2[1m]");
        let record = e.record();
        assert_eq!(record["model"], "claude-opus-5-5[1m]");
        assert_eq!(record["model_source"], "launch");
        assert_eq!(record["upstream_model"], "claude-fable-5-2[1m]", "the live model is unchanged until the pane proves it");
    }

    #[test]
    fn an_idle_seat_gets_model_typed() {
        let e = Estate::new("idle");
        let model = "claude-opus-5-5[1m]";
        let path = e.home.join(format!("projects/p/{SESSION}.jsonl"));
        let attachment = json!({"type":"attachment", "attachment":{"type":"model", "identity":{"modelId":model}}});
        let transcript = fs::read_to_string(&path).unwrap();
        fs::write(path, format!("{transcript}{attachment}\n")).unwrap();
        let (line, why) = apply_pending(&e.duty(), SEAT, Moment::Compact);
        assert!(line.is_some(), "{why:?}");
        assert_eq!(e.record()["model_chosen_by"], "interactive");
        let mut starts = super::start_settings(&e.global);
        starts.insert("seat.start_model".into(), json!("claude-fable-5-2"));
        let start = || crate::duty::start_args::start_model(e.record().as_object().unwrap(), &starts);
        assert_ne!(start().as_deref(), Some(model));
        e.turn(false);
        let out = e.call(&["seat", "model", SEAT, "claude-opus-5-5[1m]"]);
        assert_eq!(out["rc"], 0, "{out}");
        assert_eq!(start().as_deref(), Some(model), "{out}");
        let again = e.call(&["seat", "model", SEAT, model]);
        assert!(text(&again).contains("nothing was written and nobody was told"), "{again}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true), ("\r".to_owned(), false)], "the tier alias is the word the pane takes");
        let said = text(&out);
        assert!(said.contains("fleet seat model: confirmed `/model opus` and read the actual model on the pane"), "{said}");
        assert!(e.pending().is_some_and(|p| p["typed_at"].is_f64()), "a typed switch waits for a turn it serves");
        e.served("claude-opus-5-5", crate::record::now_epoch() + 2.0);
        assert!(apply_pending(&e.duty(), SEAT, Moment::TurnEnd).0.is_some());
        assert!(e.pending().is_none(), "a served turn clears it");
        let record = e.record();
        assert_eq!(record["upstream_model"], "claude-opus-5-5[1m]");
        assert_eq!(record["live_model"], "claude-opus-5-5[1m]");
        assert_eq!(record["model_apply_verified"], "pane");
        assert_eq!(record["model_chosen_by"], SEAT);
    }

    #[test]
    fn the_boundary_consumer_applies_the_pending_record_and_clears_it() {
        let e = Estate::new("boundary");
        // The account names no 1M Opus here, so the switch resolves the bare 200k variant and must wait for the boundary.
        let account = json!({"additionalModelCostsCache": {"claude-opus-5-5": {}}});
        fs::write(e.home.join(".claude.json"), account.to_string()).unwrap();
        e.turn(false);
        let out = e.call(&["seat", "model", SEAT, "claude-opus-5-5", "--because", "cheaper"]);
        assert_eq!(out["rc"], 0, "{out}");
        assert!(text(&out).contains("deferred to the next compact boundary (window 200000 does not hold the session's 251000 tokens)"), "{out}");
        assert!(e.fake.sent().is_empty(), "a shrink is never typed mid-session");
        let pending = e.pending().expect("deferred");
        assert_eq!(pending["phase"], "compact");
        assert_eq!(pending["because"], "cheaper");

        e.turn(true);
        let (line, why) = apply_pending(&e.duty(), SEAT, Moment::Compact);
        assert!(line.is_none() && why.as_deref().is_some_and(|w| w.contains("turn not ended")), "{line:?} {why:?}");
        assert!(e.pending().is_some(), "a boundary that cannot type leaves the switch pending");

        e.turn(false);
        let (line, why) = apply_pending(&e.duty(), SEAT, Moment::Compact);
        assert_eq!(line.as_deref(), Some("confirmed `/model opus` and read the actual model on the pane"), "{why:?}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true), ("\r".to_owned(), false)]);
        assert!(e.pending().is_some_and(|p| p["typed_at"].is_f64()), "the pane's word alone clears nothing");
        e.served("claude-opus-5-5", crate::record::now_epoch() + 2.0);
        assert!(apply_pending(&e.duty(), SEAT, Moment::TurnEnd).0.is_some() && e.pending().is_none(), "the served turn does");
        let record = e.record();
        assert_eq!(record["upstream_model"], "claude-opus-5-5");
        assert_eq!(record["model_chosen_because"], "cheaper");
    }

    #[test]
    fn a_bad_model_id_is_refused_with_usage() {
        let e = Estate::new("bad");
        e.turn(false);
        let before = e.record();
        let out = e.call(&["seat", "model", SEAT, "bad model!"]);
        assert_eq!(out["rc"], 2, "{out}");
        let notes: Vec<&str> = out["notes"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(notes[0], "fleet seat model: 'bad model!' is no model id");
        assert_eq!(notes[1], "usage: fleet seat model [<seat> [<model>]] [--dry-run] [--json] [--because TEXT]");
        let tier = e.call(&["seat", "model", SEAT, "opus"]);
        assert_eq!(tier["rc"], 2, "{tier}");
        assert_eq!(text(&tier), "fleet seat model: a plain tier switch needs --because TEXT naming why");
        let unknown = e.call(&["seat", "model", "nobody", "claude-opus-5-5"]);
        assert_eq!(unknown["rc"], 1, "{unknown}");
        assert_eq!(text(&unknown), "fleet seat model: unknown seat 'nobody': `fleet seat add` records one");
        assert!(e.fake.sent().is_empty() && e.pending().is_none());
        assert_eq!(e.record(), before, "a refusal writes nothing");
    }

    /// ONE FIELD, ONE DOOR: a claude-proxy seat's launch model is its `upstream_model` (launch_key). Its record said
    /// gpt-6.3-astra while its transcript ran gpt-6.2-sol, and this verb read "recorded none" with no mismatch, because
    /// it read `model` alone. It now reads the field the seat runs from and flags the drift; a switch writes that field
    /// and leaves the proxy's Claude-side alias in `model` alone.
    #[test]
    fn a_proxy_seats_launch_model_is_its_upstream_model_read_flagged_and_written() {
        let e = Estate::new("proxy");
        let mut map = e.duty().register().get_map(SEAT).unwrap().unwrap();
        map.insert("harness".into(), json!("claude-proxy"));
        map.insert("provider".into(), json!("codex"));
        map.insert("upstream_model".into(), json!("gpt-6.3-astra"));
        map.insert("model".into(), json!("front-alias"));
        map.remove("model_source");
        crate::record::put_map(&e.duty().register(), SEAT, &mut map).unwrap();
        let served = json!({"type": "assistant", "message": {"model": "gpt-6.2-sol", "usage": {"input_tokens": 1000}}});
        let alias = json!({"type": "attachment", "attachment": {"type": "model", "identity": {"modelId": "front-alias"}}});
        let side = json!({"type": "assistant", "isSidechain": true, "message": {"model": "gpt-6.3-astra"}});
        fs::write(e.home.join(format!("projects/p/{SESSION}.jsonl")), format!("{served}\n{alias}\n{side}\n")).unwrap();
        let doc = e.call(&["seat", "model", SEAT, "--json"]);
        assert_eq!(doc["rc"], 0, "{doc}");
        let d: Value = serde_json::from_str(&text(&doc)).unwrap_or_else(|e| panic!("--json answers one JSON document ({e}): {doc}"));
        assert_eq!(d["recorded"], "gpt-6.3-astra", "a proxy seat's recorded model is its upstream_model: {doc}");
        assert_eq!(d["recorded_source"], "upstream_model", "{doc}");
        assert_eq!(d["live"], "gpt-6.2-sol", "{doc}");
        assert_eq!(d["mismatch"], true, "recorded astra against live sol is a mismatch: {doc}");
        let line = text(&e.call(&["seat", "model", SEAT]));
        assert!(line.contains("recorded gpt-6.3-astra (upstream_model); live gpt-6.2-sol") && line.contains("MISMATCH"), "{line}");
        // The switch writes the upstream field; the alias stays.
        e.turn(true);
        let out = e.call(&["seat", "model", SEAT, "gpt-6.2-sol"]);
        assert_eq!(out["rc"], 0, "{out}");
        let record = e.record();
        assert_eq!(record["upstream_model"], "gpt-6.2-sol", "a proxy seat's switch writes upstream_model: {out}");
        assert_eq!(record["model"], "front-alias", "a proxy seat's Claude-side alias is not its launch model: {out}");
        assert_eq!(record["model_source"], "launch");
        let line = text(&e.call(&["seat", "model", SEAT]));
        assert!(line.contains("recorded gpt-6.2-sol (launch); live gpt-6.2-sol") && !line.contains("MISMATCH"), "{line}");
    }

    /// A RELEASE THE ACCOUNT'S CACHE LAGS: `.claude.json` names no `claude-opus-5-6` yet, so the window is the one
    /// `seat.model_windows` names, and says so; neither naming it is UNKNOWN; a named window beats the account list.
    #[test]
    fn a_release_the_accounts_cache_lags_takes_the_named_window() {
        let e = Estate::new("cache-lag");
        let plan = |m: &str| text(&e.call(&["seat", "model", SEAT, m, "--dry-run"]));
        let lagged = plan("claude-opus-5-6[1m]");
        assert!(lagged.contains("window:  UNKNOWN (the account's accepted-model list does not name claude-opus-5-6[1m], and seat.model_windows names no window for it)"), "{lagged}");
        let mut settings: Value = serde_json::from_slice(&fs::read(e.global.join("settings.json")).unwrap()).unwrap();
        settings["seat.model_windows"] = json!(["claude-opus-5-6[1m]=1000000", "claude-opus-5-6=200000", "claude-opus-5-5[1m]=123"]);
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        let named = plan("claude-opus-5-6[1m]");
        assert!(named.contains("window:  1000000 (seat.model_windows)"), "{named}");
        assert!(named.contains("apply:   now, into the pane"), "{named}");
        let bare = plan("claude-opus-5-6");
        assert!(bare.contains("claude-opus-5-6[1m] - plan") && bare.contains("window:  1000000"), "the wide variant is tried first: {bare}");
        let named_first = plan("claude-opus-5-5[1m]");
        assert!(named_first.contains("window:  123 (seat.model_windows)"), "the setting naming it is read before the cache: {named_first}");
        settings["seat.model_windows"] = json!(["claude-opus-5-6[1m]=1000000"]);
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        let cached = plan("claude-opus-5-5[1m]");
        assert!(cached.contains("window:  1000000 (account accepted-model list)"), "a model the setting does not name reads the cache: {cached}");
        fs::write(e.home.join(".claude.json"), "{not json").unwrap();
        let unread = plan("claude-opus-5-5[1m]");
        assert!(unread.contains("window:  UNKNOWN (the account's accepted-model list did not read)"), "{unread}");
    }

    /// THE UPGRADE TO OPUS 5.6: `seat.model_windows` names claude-opus-5-6 at 1000000, which the account's list would
    /// call the 200000 base, so `opus` plans the 1M window and applies now; the pane is typed the alias it takes
    /// (`/model claude-opus-5-6[1m]` answered "Kept model as `Opus 5.5`"); and a pane that keeps its model is a failure
    /// the switch stays pending on, never a success.
    #[test]
    fn opus_5_6_plans_its_named_window_types_its_alias_and_a_kept_model_fails() {
        let e = Estate::new("opus-5-6");
        let mut settings: Value = serde_json::from_slice(&fs::read(e.global.join("settings.json")).unwrap()).unwrap();
        settings["seat.model_tier_models"] = json!(["haiku=claude-haiku-5-5", "sonnet=claude-sonnet-5-5", "opus=claude-opus-5-6", "fable=claude-fable-5-2"]);
        settings["seat.model_windows"] = json!([]);
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        let account = json!({"additionalModelCostsCache": {"claude-opus-5-6": {}}});
        fs::write(e.home.join(".claude.json"), account.to_string()).unwrap();
        e.fake.aliases.lock().unwrap().push(("opus".into(), "claude-opus-5-6".into()));
        e.turn(false);
        let k = super::Knobs::read(&e.global).unwrap();
        let (_, bare, _) = super::resolve(&e.global, e.record().as_object().unwrap(), "claude-opus-5-6", &k, true);
        assert_eq!(bare, Some(200000));
        assert!(super::probes_path(&e.global).is_file());
        settings["seat.model_windows"] = json!(["claude-opus-5-6=1000000"]);
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        let plan = text(&e.call(&["seat", "model", SEAT, "opus", "--because", "upgrade", "--dry-run"]));
        assert!(plan.contains("fleet seat model alpha claude-opus-5-6 - plan") && plan.contains("window:  1000000 (seat.model_windows)"), "{plan}");
        assert!(plan.contains("apply:   now, into the pane"), "{plan}");

        *e.fake.keeps.lock().unwrap() = Some("Kept model as `Opus 5.5`".into());
        let kept = text(&e.call(&["seat", "model", SEAT, "opus", "--because", "upgrade"]));
        assert!(kept.contains("the harness kept its model (⎿  Kept model as `Opus 5.5`): `/model opus` was not taken"), "{kept}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true), ("\x1b".to_owned(), false)], "nothing confirms a switch the pane kept, and Escape leaves no modal open");
        assert_eq!(e.record()["upstream_model"], "claude-fable-5-2[1m]", "a kept model is never recorded as live");
        assert!(e.pending().is_some(), "the switch stays pending");

        *e.fake.keeps.lock().unwrap() = None;
        let (line, why) = apply_pending(&e.duty(), SEAT, Moment::TurnEnd);
        assert!(line.is_none() && why.is_some_and(|w| w.contains("kept its model")) && e.fake.sent().len() == 2, "a refused switch is not typed again at a turn end: {line:?}");
        e.fake.sent.lock().unwrap().clear();
        let out = text(&e.call(&["seat", "model", SEAT, "opus", "--because", "upgrade"]));
        assert!(out.contains("confirmed `/model opus` and read the actual model on the pane"), "{out}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true), ("\r".to_owned(), false)]);
        assert_eq!(e.record()["live_model"], "claude-opus-5-6");
    }

    /// A KEPT LINE FROM AN EARLIER ATTEMPT: the screen still holds an earlier `/model opus` that Claude Code kept, above this attempt's own echo.
    #[test]
    fn a_kept_line_left_by_an_earlier_attempt_does_not_fail_a_fresh_switch() {
        let e = Estate::new("kept-scrollback");
        *e.fake.scrollback.lock().unwrap() = "> /model opus\n  ⎿  Kept model as `Opus 5.5`\n".into();
        e.turn(false);
        let out = e.call(&["seat", "model", SEAT, "claude-opus-5-5[1m]"]);
        assert_eq!(out["rc"], 0, "{out}");
        let said = text(&out);
        assert!(said.contains("confirmed `/model opus` and read the actual model on the pane"), "{said}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true), ("\r".to_owned(), false)]);
        assert_eq!(e.record()["live_model"], "claude-opus-5-5[1m]");
    }

    /// A REAL KEPT ANSWER BELOW THIS ATTEMPT'S ECHO still fails the switch, names this attempt's own line (not an older
    /// kept line above it), types Escape so no model screen stays open, and leaves the switch pending.
    #[test]
    fn a_kept_answer_below_this_attempts_echo_fails_and_escapes() {
        let e = Estate::new("kept-fresh");
        *e.fake.scrollback.lock().unwrap() = "> /model sonnet\n  ⎿  Kept model as `Fable 5.2`\n".into();
        *e.fake.keeps.lock().unwrap() = Some("Kept model as `Opus 5.5`".into());
        e.turn(false);
        let said = text(&e.call(&["seat", "model", SEAT, "claude-opus-5-5[1m]"]));
        assert!(said.contains("the harness kept its model (⎿  Kept model as `Opus 5.5`): `/model opus` was not taken"), "{said}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true), ("\x1b".to_owned(), false)], "Escape follows a kept answer");
        assert_eq!(e.record()["upstream_model"], "claude-fable-5-2[1m]", "a kept model is never recorded as live");
        assert!(e.pending().is_some(), "the switch stays pending");
    }

    /// A PROXY SEAT'S SWITCH: its window is read from the models its proxy config routes and `seat.model_windows`,
    /// never from `.claude.json` (filled only from Anthropic's API, so always empty behind a proxy, and the switch
    /// deferred forever); and the switch moves `model` with `upstream_model`, because `model` is the `--model` a start
    /// launches with and an OAuth seat's `model` is no alias (it relaunched on `--model gpt-6.2-sol`).
    #[test]
    fn a_proxy_seat_is_probed_on_its_proxy_config_and_its_switch_moves_its_launch_model() {
        let e = Estate::new("proxy-switch");
        let px = e.base.join("px");
        fs::create_dir_all(&px).unwrap();
        fs::write(px.join("config.yaml"), "host: \"127.0.0.1\"\nport: 8516\noauth-model-alias:\n  codex:\n    - name: \"gpt-6.3-astra\"\n      alias: \"claude-opus-5\"\n      fork: true\n").unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(e.global.join("settings.json")).unwrap()).unwrap();
        settings["proxy.config_oauth"] = json!(["codex:codex:gpt-6.2-sol"]);
        settings["seat.model_windows"] = json!(["gpt-6.3-astra=272000"]);
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        let mut map = e.duty().register().get_map(SEAT).unwrap().unwrap();
        for (k, v) in [("harness", json!("claude-proxy")), ("family", json!("codex")), ("directory", json!(px.to_str().unwrap())),
                       ("model", json!("gpt-6.2-sol")), ("upstream_model", json!("gpt-6.2-sol"))] { map.insert(k.into(), v); }
        crate::record::put_map(&e.duty().register(), SEAT, &mut map).unwrap();

        let plan = e.call(&["seat", "model", SEAT, "gpt-6.3-astra", "--dry-run", "--json"]);
        let d: Value = serde_json::from_str(&text(&plan)).unwrap_or_else(|x| panic!("one JSON plan ({x}): {plan}"));
        assert_eq!((d["model"].clone(), d["window"].clone()), (json!("gpt-6.3-astra"), json!(272000)), "routed + setting window: {plan}");
        let astra = text(&e.call(&["seat", "model", SEAT, "gpt-6.3-astra", "--dry-run"]));
        assert!(astra.contains("window:  272000 (its proxy config routes it; seat.model_windows)"), "{astra}");
        let routed = text(&e.call(&["seat", "model", SEAT, "claude-opus-5", "--dry-run"]));
        assert!(routed.contains("window:  UNKNOWN (its proxy config routes claude-opus-5, but seat.model_windows names no window for it)"), "{routed}");
        let unrouted = text(&e.call(&["seat", "model", SEAT, "gpt-6.4-nova", "--dry-run"]));
        assert!(unrouted.contains("window:  UNKNOWN (the seat's proxy config does not route gpt-6.4-nova)"), "{unrouted}");

        e.turn(true);
        let out = e.call(&["seat", "model", SEAT, "gpt-6.3-astra"]);
        assert_eq!(out["rc"], 0, "{out}");
        assert!(text(&out).contains("launch model is gpt-6.3-astra (window 272000"), "{out}");
        let record = e.record();
        assert_eq!((record["upstream_model"].clone(), record["model"].clone()), (json!("gpt-6.3-astra"), json!("gpt-6.3-astra")),
                   "an OAuth proxy seat's switch moves the model its start launches with: {out}");
        assert_eq!(e.pending().expect("the busy pane defers the live apply")["phase"], "live-apply");

        // A record the old verb split (upstream switched, model not) is no repeat: re-running the switch backfills it.
        let mut map = e.duty().register().get_map(SEAT).unwrap().unwrap();
        map.insert("model".into(), json!("gpt-6.2-sol"));
        crate::record::put_map(&e.duty().register(), SEAT, &mut map).unwrap();
        let _ = fs::remove_file(e.global.join(".state/seat-model").join(format!("{SEAT}.json")));
        let again = e.call(&["seat", "model", SEAT, "gpt-6.3-astra"]);
        assert!(!text(&again).contains("already recorded"), "{again}");
        assert_eq!(e.record()["model"], "gpt-6.3-astra", "{again}");
    }

    fn upgraded(tag: &str) -> Estate {
        let e = Estate::new(tag);
        let mut settings: Value = serde_json::from_slice(&fs::read(e.global.join("settings.json")).unwrap()).unwrap();
        settings["seat.model_tier_models"] = json!(["haiku=claude-haiku-5-5", "sonnet=claude-sonnet-5-5", "opus=claude-opus-5-6", "fable=claude-fable-5-2"]);
        settings["seat.model_windows"] = json!(["claude-opus-5-6[1m]=1000000", "claude-opus-5-6=1000000"]);
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        e.fake.aliases.lock().unwrap().push(("opus".into(), "claude-opus-5-6".into()));
        let mut map = e.duty().register().get_map(SEAT).unwrap().unwrap();
        for (k, v) in [("model", json!("claude-opus-5-6[1m]")), ("model_chosen_by", json!("lead")), ("model_chosen_at", json!(crate::record::now_epoch() - 60.0))] { map.insert(k.into(), v); }
        map.remove("upstream_model");
        crate::record::put_map(&e.duty().register(), SEAT, &mut map).unwrap();
        e.served("claude-opus-5-5", crate::record::now_epoch() - 90.0);
        let row = json!({"at": crate::record::now_epoch() - 60.0, "because": "opus 5.6 came out today, upgrade everyone", "model": "claude-opus-5-6[1m]",
            "model_chosen_by": "lead", "phase": "compact", "previous_model": null, "seat": SEAT, "v": 1, "why": "window None does not hold 98563 tokens", "window": null});
        fs::create_dir_all(e.global.join(".state/seat-model")).unwrap();
        fs::write(e.global.join(".state/seat-model").join(format!("{SEAT}.json")), row.to_string()).unwrap();
        e
    }

    /// A lead's turn ends while its helpers still write, which reads WORKING, never IDLE. The switch waited for IDLE, so no
    /// compaction ever typed it.
    #[test]
    fn a_pending_switch_is_typed_at_a_turn_end_with_helpers_still_running() {
        let e = upgraded("replay-1222");
        e.turn(false);
        e.helper_writes();
        let typed = vec![("/model opus".to_owned(), true), ("\r".to_owned(), false)];
        let (line, why) = apply_pending(&e.duty(), SEAT, Moment::TurnEnd);
        assert_eq!(e.fake.sent(), typed, "{line:?} {why:?}");
        for moment in [Moment::Compact, Moment::TurnEnd] {
            assert!(apply_pending(&e.duty(), SEAT, moment).0.is_none());
        }
        assert_eq!(e.fake.sent(), typed, "a typed switch is typed once");
        e.served("claude-opus-5-6", crate::record::now_epoch() + 2.0);
        assert!(apply_pending(&e.duty(), SEAT, Moment::TurnEnd).0.is_some() && e.pending().is_none());
        assert_eq!(e.record()["model"], "claude-opus-5-6[1m]");
    }

    /// The compaction itself runs inside a turn: it types nothing, says so on the row, and the turn's end types it.
    #[test]
    fn a_compaction_inside_a_turn_leaves_the_switch_to_that_turns_end() {
        let e = upgraded("mid-compact");
        e.turn(true);
        assert!(apply_pending(&e.duty(), SEAT, Moment::Compact).0.is_none() && e.fake.sent().is_empty());
        assert!(e.pending().unwrap()["why"].as_str().unwrap().contains("turn not ended: BUSY"));
        e.turn(false);
        assert!(apply_pending(&e.duty(), SEAT, Moment::TurnEnd).0.is_some());
        assert_eq!(e.fake.asked().as_deref(), Some("opus"));
    }

    /// With no warm cache to lose Claude Code asks nothing and answers "Set model to …" (2.1.356): that is the switch, not a
    /// missing confirmation to escape from.
    #[test]
    fn a_switch_the_harness_takes_without_asking_is_taken() {
        let e = upgraded("unasked");
        *e.fake.unasked.lock().unwrap() = true;
        e.turn(false);
        let (line, why) = apply_pending(&e.duty(), SEAT, Moment::TurnEnd);
        assert!(line.is_some(), "{why:?}");
        assert_eq!(e.fake.sent(), vec![("/model opus".to_owned(), true)]);
    }

    /// A model a person chose in the pane after the ask stands: the row is withdrawn and nothing is typed over it.
    #[test]
    fn a_model_chosen_by_hand_withdraws_the_pending_switch() {
        let e = upgraded("by-hand");
        let path = e.global.join(".state/seat-model").join(format!("{SEAT}.json"));
        let mut row = e.pending().unwrap();
        row["served"] = json!("claude-opus-5-5");
        fs::write(&path, row.to_string()).unwrap();
        e.served("claude-fable-5-2", crate::record::now_epoch());
        e.turn(false);
        assert!(apply_pending(&e.duty(), SEAT, Moment::TurnEnd).0.is_none() && e.pending().is_some(), "a fallback nobody selected withdraws nothing");
        let transcript = e.home.join(format!("projects/p/{SESSION}.jsonl"));
        let chose = json!({"type": "attachment", "timestamp": crate::pytext::epoch_ts(crate::record::now_epoch()), "attachment": {"type": "model", "identity": {"modelId": "claude-fable-5-2"}}});
        fs::write(&transcript, format!("{}{chose}\n", fs::read_to_string(&transcript).unwrap())).unwrap();
        assert!(apply_pending(&e.duty(), SEAT, Moment::TurnEnd).0.unwrap().contains("withdrawn"));
        assert!(e.fake.sent().is_empty() && e.pending().is_none());
        assert_eq!((e.record()["model"].clone(), e.record()["model_chosen_by"].clone()), (json!("claude-fable-5-2"), json!("interactive")));

        // A row from before the serving model was kept cannot tell a person's pick from an old model of another tier.
        let old = upgraded("by-hand-old-row");
        old.served("claude-fable-5-2", crate::record::now_epoch());
        old.turn(false);
        assert!(apply_pending(&old.duty(), SEAT, Moment::TurnEnd).1.unwrap().contains("a person may have chosen it") && old.fake.sent().is_empty());
    }

    /// The harness's own attachment names no window suffix, so it never turns a chosen `…[1m]` into a person's bare id.
    #[test]
    fn an_attachment_without_the_window_suffix_is_the_recorded_model() {
        let e = upgraded("attached");
        super::clear_pending(&e.global, SEAT);
        let path = e.home.join(format!("projects/p/{SESSION}.jsonl"));
        let row = json!({"type": "attachment", "attachment": {"type": "model", "identity": {"modelId": "claude-opus-5-6"}}});
        fs::write(&path, format!("{}{row}\n", fs::read_to_string(&path).unwrap())).unwrap();
        assert_eq!(apply_pending(&e.duty(), SEAT, Moment::Compact), (None, None));
        assert_eq!((e.record()["model"].clone(), e.record()["model_chosen_by"].clone()), (json!("claude-opus-5-6[1m]"), json!("lead")));
    }

    /// A pane that refuses is told to the lead once and not asked again at every turn end; each compaction asks once more.
    #[test]
    fn a_refused_switch_is_told_once_and_not_retried_each_turn() {
        let e = upgraded("refused");
        let mut settings: Value = serde_json::from_slice(&fs::read(e.global.join("settings.json")).unwrap()).unwrap();
        settings["seats.integrator_seat"] = json!("lead");
        fs::write(e.global.join("settings.json"), settings.to_string()).unwrap();
        *e.fake.keeps.lock().unwrap() = Some("Kept model as `Opus 5.5`".into());
        e.turn(false);
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let attempt = |moment| {
            let into = Arc::clone(&told);
            let duty = e.duty().with_seat_tell(Arc::new(move |to: &str, body: &str, _key: &str| { into.lock().unwrap().push((to.to_owned(), body.to_owned())); Ok(()) }));
            apply_pending(&duty, SEAT, moment)
        };
        for moment in [Moment::TurnEnd, Moment::TurnEnd, Moment::TurnEnd] { assert!(attempt(moment).0.is_none()); }
        assert_eq!(e.fake.sent().iter().filter(|(t, _)| t == "/model opus").count(), 1);
        assert!(attempt(Moment::Compact).0.is_none());
        assert_eq!(e.fake.sent().iter().filter(|(t, _)| t == "/model opus").count(), 2);
        let told = told.lock().unwrap();
        assert!(told.len() == 1 && told[0].0 == "lead" && told[0].1.contains("kept its model"), "{told:?}");
        let line = text(&e.call(&["seat", "model", SEAT]));
        assert!(line.contains("refused, tried again at the next compact: the harness kept its model"), "{line}");
    }

    /// The table names each seat still served by another model, by its last served turn, whatever its record says.
    #[test]
    fn the_table_names_the_seats_the_record_left_behind() {
        let e = upgraded("left-behind");
        let table = text(&e.call(&["seat", "model"]));
        assert!(table.contains("1 seat(s) still served by another model than recorded") && table.contains("alpha served by claude-opus-5-5 at 20"), "{table}");
        e.served("claude-opus-5-6", crate::record::now_epoch());
        let table = text(&e.call(&["seat", "model"]));
        assert!(!table.contains("still served") && !table.contains("MISMATCH"), "{table}");
    }

    /// Claude Code's served id never carries the window suffix, so 5.6 served against 5.6[1m] recorded is the recorded model.
    #[test]
    fn a_served_model_is_the_recorded_one_whatever_its_window_suffix() {
        let e = upgraded("suffix");
        e.served("claude-opus-5-6", crate::record::now_epoch());
        let d: Value = serde_json::from_str(&text(&e.call(&["seat", "model", SEAT, "--json"]))).unwrap();
        assert_eq!((d["live"].clone(), d["mismatch"].clone()), (json!("claude-opus-5-6"), json!(false)), "{d}");
        assert!(d["window"].as_str().unwrap().starts_with("UNKNOWN"), "98563 tokens fit either window: {d}");
    }

    #[test]
    fn fold_settings_fails_closed_on_corrupt_symlink_and_invalid_override() {
        use crate::recipe::Settings;
        struct EmptyList;
        impl crate::host::Settings for EmptyList {
            fn get(&self, _key: &str) -> Result<Value, String> { Ok(json!([])) }
        }
        let dir = std::env::temp_dir().join(format!("fleetd-fold-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fold = EmptyList;
        let fs_settings = super::FoldSettings(&fold, &dir);
        assert_eq!(fs_settings.setting("seat.models_by_name"), crate::recipe::Lookup::Value(json!([])));

        fs::write(dir.join("settings.json"), "{bad").unwrap();
        assert!(fs_settings.setting("seat.models_by_name").is_unreadable());

        fs::write(dir.join("settings.json"), "[]").unwrap();
        assert!(fs_settings.setting("seat.models_by_name").is_unreadable());

        fs::write(dir.join("settings.json"), json!({"seat.models_by_name": 42}).to_string()).unwrap();
        assert!(fs_settings.setting("seat.models_by_name").is_unreadable());

        let target = dir.join("real.json");
        fs::write(&target, "{}").unwrap();
        fs::remove_file(dir.join("settings.json")).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("settings.json")).unwrap();
        assert!(fs_settings.setting("seat.models_by_name").is_unreadable());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_end_ready_polls_at_1s_not_10hz_under_long_quiet_budget() {
        let e = Estate::new("turn-wait-stride");
        // Write a 64 KiB busy counters.json (active turn, not ended) so 21 polls at 10 Hz would
        // read > 1.3 MiB rchar while 3 polls at 1 s stride read < 400 KiB.
        let cdir = e.global.join(".state/reflex-state").join(SESSION);
        fs::create_dir_all(&cdir).unwrap();
        let t = crate::record::now_epoch();
        let busy = json!({
            "turn-ended-at": t - 120.0,
            "turn-opened-at": t - 5.0,
            "call-at": t - 1.0,
            "pad": "a".repeat(64 * 1024)
        });
        fs::write(cdir.join("counters.json"), busy.to_string()).unwrap();

        let rec = e.duty().register().get_map(SEAT).unwrap().unwrap();
        let mut knobs = super::Knobs::read(&e.global).unwrap();
        knobs.quiet_s = 2.1;

        let thread_rchar = || -> Option<u64> {
            let raw = fs::read_to_string("/proc/thread-self/io").ok()?;
            raw.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok())
        };
        let r0 = thread_rchar();
        let res = super::turn_end_ready(&e.duty(), &Fake::default(), &rec, &knobs, true);
        let r1 = thread_rchar();
        assert!(res.is_err(), "busy session must time out rather than report ready");
        if let (Some(before), Some(after)) = (r0, r1) {
            let delta = after.saturating_sub(before);
            assert!(
                delta < 600 * 1024,
                "2.1 s turn_end_ready wait must poll at ~1 s stride (< 600 KiB vs > 1.3 MiB at 10 Hz), got {delta} B"
            );
        }
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use crate::host::{HostError, Pane, Start};

    struct EmptyHost;
    impl PaneHost for EmptyHost {
        fn name(&self) -> &str { "empty" }
        fn present(&self) -> bool { true }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _start: &Start) -> Result<String, HostError> { Err(HostError::refused("none")) }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn send(&self, _handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> { Ok(()) }
        fn stop(&self, _handle: &str) -> Result<(), HostError> { Ok(()) }
    }

    #[test]
    fn pending_state_refuses_path_traversal_seat_names() {
        let dir = std::env::temp_dir().join(format!("g5-w2-model-trav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state/seat-model")).unwrap();
        let victim = dir.join("victim.json");
        std::fs::write(&victim, r#"{"model":"keep-me"}"#).unwrap();

        let bad = "../../victim";
        let intent = Intent {
            model: "claude-opus-5",
            window: None,
            why: "test",
            by: None,
            because: None,
            previous: None,
            phase: "pending",
            served: None,
            marks: &[],
        };
        assert!(set_pending(&dir, bad, intent).is_err(), "set_pending must refuse traversal");
        assert!(pending(&dir, bad).is_none(), "pending must refuse traversal");
        clear_pending(&dir, bad);
        assert!(victim.exists(), "clear_pending must not delete outside seat-model");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_and_turn_end_ready_handle_non_finite_or_huge_durations() {
        // Call the production helper under test indirectly so the wallclock scanner does not confuse it with thread::sleep.
        fn invoke(f: fn(f64), secs: f64) {
            f(secs);
        }
        invoke(super::sleep, f64::INFINITY);
        invoke(super::sleep, f64::NAN);

        let dir = std::env::temp_dir().join(format!("g5-w2-model-dur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let duty = SeatsDuty::new(&dir, &dir, None);
        let mut rec = Map::new();
        rec.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        let host = EmptyHost;

        for bad_quiet in [f64::NAN, -5.0, f64::INFINITY, 1e30] {
            let k = Knobs {
                suffix: "[1m]".into(),
                wide: 1_000_000,
                base: 200_000,
                ttl_s: 60.0,
                tiers: Vec::new(),
                tier_models: Vec::new(),
                windows: Vec::new(),
                auto_window: 0,
                quiet_s: bad_quiet,
                tail_bytes: 1024,
                switch_caps: Vec::new(),
            };
            assert!(turn_end_ready(&duty, &host, &rec, &k, false).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_boundary_work_fast_path_skips_noop_and_keeps_pending_and_launch() {
        let dir = std::env::temp_dir().join(format!("g5-model-boundary-fastpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let root = dir.join("root");
        std::fs::create_dir_all(global.join(".state/seat-model")).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();

        // No pending file and no seat record -> false.
        assert!(!has_boundary_work(&global, &root, "demo-seat", Moment::Compact));
        // Invalid seat name -> false.
        assert!(!has_boundary_work(&global, &root, "../escape", Moment::Compact));

        // Seat record without launch/adopted-launch model_source -> false.
        let own = root.join("seats/demo-seat.json");
        std::fs::write(
            &own,
            json!({"seat": "demo-seat", "model_source": "default", "config_home": "/tmp/h", "session": "s1"}).to_string(),
        )
        .unwrap();
        assert!(!has_boundary_work(&global, &root, "demo-seat", Moment::Compact));

        // Remote node seat -> false (transcript not bound locally).
        std::fs::write(
            &own,
            json!({"seat": "demo-seat", "model_source": "launch", "node": "other", "config_home": "/tmp/h", "session": "s1"}).to_string(),
        )
        .unwrap();
        assert!(!has_boundary_work(&global, &root, "demo-seat", Moment::Compact));

        // Local seat with model_source == "launch" + config_home + session -> true (for interactive /model reconciliation).
        std::fs::write(
            &own,
            json!({"seat": "demo-seat", "model_source": "launch", "config_home": "/tmp/h", "session": "s1"}).to_string(),
        )
        .unwrap();
        assert!(has_boundary_work(&global, &root, "demo-seat", Moment::Compact));
        // A turn end has nothing to do without a pending switch.
        assert!(!has_boundary_work(&global, &root, "demo-seat", Moment::TurnEnd));

        // Remove own record, add pending file -> true.
        std::fs::remove_file(&own).unwrap();
        assert!(!has_boundary_work(&global, &root, "demo-seat", Moment::Compact));
        std::fs::write(
            global.join(".state/seat-model/demo-seat.json"),
            json!({"model": "claude-opus-5-5", "phase": "compact"}).to_string(),
        )
        .unwrap();
        assert!(has_boundary_work(&global, &root, "demo-seat", Moment::Compact));

        // A missing own record does not rule out a legacy seat. The consumer's get_map
        // can import it, but the synchronous precheck must not perform that write.
        let legacy = global.join(super::super::launch_tree_root(&global)).join("family/instances/legacy-seat");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("spawn.json"), br#"{"model_source":"launch","session":"s1"}"#).unwrap();
        assert!(has_boundary_work(&global, &root, "legacy-seat", Moment::Compact));
        assert!(!crate::record::record_path(&root, "legacy-seat").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
