//! - the price (`ratios`, `model_price`, `price`): input-equivalent = uncached + r x cached read + w5 x 5-minute cache
//!   write + w1 x 1-hour cache write, in input tokens of the model spent on, output beside it, and dollars only where a
//!   price is set. The weights are the vendor's own per model where its page prices the cache (`MODEL_PRICES`' cache
//!   columns), else the settings `tokencost.cache_read_ratio`, `tokencost.cache_write_5m_ratio` and
//!   `tokencost.cache_write_1h_ratio`; a model's price is a `tokencost.model_prices` word, else a plan's own price line.
//! - the row reads (`kinds_of`, `written_semantics`, `restate_row`, `row_state`, `usage_measurement_state`,
//!   `unread_share`): how one proxy-usage ledger row is measured, shared by every live fold of that ledger (apicredit,
//!   costplan, contextcost, usagefold).

use crate::rooms::g;
use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
pub(crate) use fleetd_infra::json::truthy_opt as truthy;

pub const LEDGER: &str = "proxy-usage.jsonl";
pub const V: i64 = 1;
pub const QUALITY_COMPLETE: &str = "complete";
/// The token kinds every account row carries, in the order a table lists them.
pub const KINDS: [&str; 5] = ["uncached_input", "cached_input", "cache_write", "output_non_reasoning", "output_reasoning"];

pub const SUBSET: &str = "subset";
pub const INDEPENDENT: &str = "independent";
pub const SEPARATE_REASONING: &str = "separate-reasoning";

/// The settings the price reads: each ratio's key by its name, and the model price words.
pub const RATIO_KEYS: [(&str, &str); 3] = [
    ("cache_read", "tokencost.cache_read_ratio"),
    ("cache_write_5m", "tokencost.cache_write_5m_ratio"),
    ("cache_write_1h", "tokencost.cache_write_1h_ratio"),
];
pub const PRICES_KEY: &str = "tokencost.model_prices";

pub type Setting<'a> = &'a dyn Fn(&str) -> Option<Value>;

/// This duty's effective settings as the price reads them, at one instant for the whole lookup.
pub fn setting_of(settings: &Settings) -> impl Fn(&str) -> Option<Value> + '_ {
    use fleetd_infra::time::UtcTimestamp;
    let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    settings.effective_at(now)
}

const ANTHROPIC: &str = "https://platform.claude.com/docs/en/about-claude/pricing";
const OPENAI: &str = "https://developers.openai.com/api/docs/pricing";
const SHORT_CONTEXT: &str = "standard tier, short context (<=272K input tokens)";
const ZEN_PAGE: &str = "https://opencode.ai/docs/zen/#pricing";
const READ_AT: &str = "2026-11-20";

pub fn model_prices() -> Vec<(&'static str, Value)> {
    let src = |v: Value, source: &str| {
        let mut v = v;
        v["source"] = source.into();
        v["read_at"] = READ_AT.into();
        v
    };
    let read = |at: &str, mut v: Value| {
        v["read_at"] = at.into();
        v
    };
    vec![
        ("claude-opus-5-6", read("2026-12-23", src(json!({"input": 4.0, "output": 20.0, "cache_read": 0.20, "cache_write_5m": 5.0, "cache_write_1h": 8.0}), ANTHROPIC))),
        ("claude-opus-5-5", src(json!({"input": 4.0, "output": 20.0, "cache_read": 0.20, "cache_write_5m": 5.0, "cache_write_1h": 8.0}), ANTHROPIC)),
        ("claude-fable-5-2", src(json!({"input": 8.0, "output": 40.0, "cache_read": 0.20, "cache_write_5m": 10.0, "cache_write_1h": 16.0}), ANTHROPIC)),
        ("claude-sonnet-5-6", read("2026-12-23", src(json!({"input": 2.0, "output": 10.0, "cache_read": 0.10, "cache_write_5m": 2.50, "cache_write_1h": 4.0}), ANTHROPIC))),
        ("claude-sonnet-5-5", src(json!({"input": 2.0, "output": 10.0, "cache_read": 0.10, "cache_write_5m": 2.50, "cache_write_1h": 4.0}), ANTHROPIC)),
        ("claude-haiku-5-5", src(json!({
            "input": 0.10, "output": 0.50, "cache_read": 0.01, "cache_write_5m": 0.125, "cache_write_1h": 0.20,
            "long": {"above": 100000, "input": 0.50, "output": 2.50, "cache_read": 0.05, "cache_write_5m": 0.625, "cache_write_1h": 1.0},
            "note": "standard tier for prompts <=100k tokens; a request whose prompt (uncached + cache read + cache write) is over 100k pays the `long` row on all of it (`price(..., request=True)`)"}), ANTHROPIC)),
        ("claude-haiku-4-5-20251001", src(json!({"input": 1.0, "output": 5.0, "cache_read": 0.10, "cache_write_5m": 1.25, "cache_write_1h": 2.0}), ANTHROPIC)),
        ("deepseek-v4.1-flash", src(json!({"input": 0.30, "output": 1.20, "cache_read": 0.006}), ZEN_PAGE)),
        ("glm-5.3", src(json!({"input": 1.40, "output": 4.40}), ZEN_PAGE)),
        ("gpt-6.1-sol", src(json!({"input": 2.0, "output": 10.0, "cache_read": 0.10, "cache_write_5m": 2.0, "cache_write_1h": 2.0, "note": SHORT_CONTEXT}), OPENAI)),
        ("gpt-6.2-sol", src(json!({"input": 2.0, "output": 10.0, "cache_read": 0.10, "cache_write_5m": 2.0, "cache_write_1h": 2.0, "note": SHORT_CONTEXT}), OPENAI)),
        ("gpt-6-luna", src(json!({"input": 0.10, "output": 0.50, "cache_read": 0.01, "cache_write_5m": 0.10, "cache_write_1h": 0.10, "note": SHORT_CONTEXT}), OPENAI)),
        ("gpt-6.2-astra", src(json!({"input": 8.0, "output": 40.0, "cache_read": 0.40, "cache_write_5m": 8.0, "cache_write_1h": 8.0, "note": SHORT_CONTEXT}), OPENAI)),
        ("gpt-6.3-astra", read("2026-12-27", src(json!({
            "input": 8.0, "output": 40.0, "cache_read": 0.40, "cache_write_5m": 10.0, "cache_write_1h": 20.0,
            "long": {"above": 272000, "input": 16.0, "output": 60.0, "cache_read": 0.80, "cache_write_5m": 20.0, "cache_write_1h": 40.0},
            "note": "the two write columns are 30 minutes and 12 hours for this model; \"Above 272,000 input tokens, Long rates apply to all input and output tokens in that request.\""}), OPENAI))),
        ("gpt-image-2", src(json!({"input": 8.0, "output": 30.0, "note": "standard Image modality row (Text input is $5/M with no text output)"}), OPENAI)),
    ]
}

/// The shipped price words. Astra also ships its cache columns, in short/extended write order.
pub fn default_model_prices() -> Vec<String> {
    model_prices().iter().map(|(name, row)| {
        let rate = |key: &str| g(f0(row.get(key)));
        let mut word = format!("{name}:{}/{}", rate("input"), rate("output"));
        if *name == "gpt-6.3-astra" {
            for key in ["cache_read", "cache_write_5m", "cache_write_1h"] {
                word.push('/');
                word.push_str(&rate(key));
            }
        }
        word
    }).collect()
}

fn price_row(model: &str) -> Option<Value> { model_prices().into_iter().find(|(name, _)| *name == model).map(|(_, row)| row) }

fn plan_prices() -> Value {
    json!({
        "opencode-go": {"deepseek-v4.1-flash": {"input": 0.30, "cached_read": 0.006, "output": 1.20}},
    })
}

// -- Python's number reads ----------------------------------------------------------------------------------------------------

fn num(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64) }

/// `float(x or 0)`.
fn f0(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        Some(Value::String(s)) if !s.is_empty() => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `str(x)` of a JSON value, as Python prints it.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        _ => py_repr(v),
    }
}

/// `repr(x)` of a JSON value, as Python prints it (the `%r` of a skip reason).
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => fleetd_infra::pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => fleetd_infra::text::repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter().map(|(k, v)| format!("{}: {}", fleetd_infra::text::repr(k), py_repr(v))).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// A float as JSON, or null when it is not finite.
fn fv(x: f64) -> Value { serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number) }

/// The proxy-usage ledger under the fleet global directory.
pub fn ledger_path(root: &Path) -> PathBuf { root.join(LEDGER) }

/// One complete `token_breakdown` -> {kind: count}. A missing section counts 0 tokens, never dropped.
pub fn kinds_of(tb: &Value) -> BTreeMap<&'static str, f64> {
    let empty = Map::new();
    let inp = tb.get("input").and_then(Value::as_object).unwrap_or(&empty);
    let out = tb.get("output").and_then(Value::as_object).unwrap_or(&empty);
    let n = |section: &Map<String, Value>, key: &str| match section.get(key) {
        Some(Value::Number(v)) => v.as_f64().unwrap_or(0.0).trunc(),
        _ => 0.0,
    };
    BTreeMap::from([
        ("uncached_input", n(inp, "uncached_tokens")),
        ("cached_input", n(inp, "cache_read_tokens")),
        ("cache_write", n(inp, "cache_write_tokens")),
        ("output_non_reasoning", n(out, "non_reasoning_tokens")),
        ("output_reasoning", n(out, "reasoning_tokens")),
    ])
}

pub fn written_semantics(ev: &Value) -> Option<&'static str> {
    let stamped = ev.get("token_breakdown").filter(|t| t.is_object()).and_then(|t| t.get("token_accounting")).and_then(Value::as_str);
    if let Some(s) = [SUBSET, INDEPENDENT, SEPARATE_REASONING].into_iter().find(|c| Some(*c) == stamped) {
        return Some(s);
    }
    let text = |k: &str| if truthy(ev.get(k)) { py_str(&ev[k]).trim().to_lowercase() } else { String::new() };
    let provider = text("provider");
    let executor = text("executor_type");
    let value = format!("{provider} {executor}").trim().to_owned();
    if ["", "unknown", "unknown unknown"].contains(&value.as_str()) {
        return None;
    }
    if executor == "openaicompatexecutor" || provider == "openai-compatibility" || provider.starts_with("openai-compatible-") {
        return Some(SUBSET);
    }
    if value.contains("claude") || value.contains("anthropic") {
        return Some(INDEPENDENT);
    }
    if ["gemini", "aistudio", "antigravity", "vertex", "interaction"].iter().any(|m| value.contains(m)) {
        return Some(SEPARATE_REASONING);
    }
    if ["openai", "codex", "xai", "grok", "kimi", "qwen", "deepseek", "openrouter"].iter().any(|m| value.contains(m)) {
        return Some(SUBSET);
    }
    None
}

pub fn restate_row(ev: &Value, contract: Option<&str>) -> (f64, f64, f64) {
    let Some(inp) = ev.get("token_breakdown").filter(|t| t.is_object()).and_then(|t| t.get("input")).and_then(Value::as_object) else {
        return (0.0, 0.0, 0.0);
    };
    let count = |k: &str| match inp.get(k) {
        Some(Value::Number(v)) => v.as_f64().unwrap_or(0.0).trunc(),
        _ => 0.0,
    };
    let (uncached, cache_read) = (count("uncached_tokens"), count("cache_read_tokens"));
    let (cache_write, total) = (count("cache_write_tokens"), count("total_tokens"));
    if contract == Some(SUBSET) && written_semantics(ev) == Some(INDEPENDENT) {
        let whole = uncached.max(0.0);
        let cached = (cache_read + cache_write).max(0.0).min(whole);
        return (whole - cached, cached, whole);
    }
    (uncached, cache_read, total)
}

/// One row's measurement usability, with `failed_measurable` saying whether a failed request's measured spend still counts.
fn measurement_state(ev: &Value, failed_measurable: bool) -> (&'static str, Option<String>) {
    if ev.get("kind").and_then(Value::as_str) != Some("request") {
        return ("skipped", Some("not a request row".into()));
    }
    if !fleetd_infra::json::py_eq_int(ev.get("v"), 1) {
        let v = ev.get("v").cloned().unwrap_or(Value::Null);
        return ("skipped", Some(format!("ledger row version {}", py_repr(&v))));
    }
    if truthy(ev.get("failed")) && !failed_measurable {
        return ("skipped", Some("failed request".into()));
    }
    let Some(tb) = ev.get("token_breakdown").filter(|t| t.is_object()) else {
        return ("skipped", Some("no token_breakdown".into()));
    };
    let schema = tb.get("schema_version").cloned().unwrap_or(Value::Null);
    if schema.as_f64() != Some(2.0) {
        return ("skipped", Some(format!("token_breakdown schema_version {}", py_repr(&schema))));
    }
    let quality = tb.get("quality").cloned().unwrap_or(Value::Null);
    if quality.as_str() != Some(QUALITY_COMPLETE) {
        return ("unread", Some(format!("quality {}", py_repr(&quality))));
    }
    if num(ev.get("ts")).is_none() && num(ev.get("at")).is_none() {
        return ("skipped", Some("no clock".into()));
    }
    ("counted", None)
}

/// Whether this request row carries a usable token measurement, ignoring its success bit. The minutes fold uses this:
/// failed measured spend is real spend, while an unmeasured row is never a zero.
pub(crate) fn usage_measurement_state(ev: &Value) -> (&'static str, Option<String>) {
    measurement_state(ev, true)
}

/// ('counted', None), or ('skipped', the reason a request row is NOT folded), so the receipt states what it left out.
pub fn row_state(ev: &Value) -> (&'static str, Option<String>) {
    measurement_state(ev, false)
}

/// Tokens a row reported it could not classify (`token_breakdown.unclassified_tokens`), 0 when absent.
pub fn unread_tokens(ev: &Value) -> i64 {
    ev.get("token_breakdown").and_then(|tb| num(tb.get("unclassified_tokens"))).unwrap_or(0.0) as i64
}

/// Printed share of request rows a fold saw but could not read, or None when none were unread.
pub fn unread_share(counted: i64, unread: i64) -> Option<String> {
    let seen = counted + unread;
    (unread > 0 && seen > 0).then(|| format!("{:.1}% of rows: tokens unclassified, not folded ({unread} of {seen} request rows)", 100.0 * unread as f64 / seen as f64))
}

pub fn clock_of(ev: &Value) -> Option<f64> { num(ev.get("at")).or_else(|| num(ev.get("ts"))) }

pub type Contracts = Box<dyn FnMut(&Value) -> Option<String> + Send>;
// -- the arithmetic (pure) ------------------------------------------------------------------------------------------------

/// What one cached read, one 5-minute cache write and one 1-hour cache write weigh against one uncached input token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ratios {
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
}

impl Ratios {
    fn set(&mut self, name: &str, value: f64) {
        match name {
            "cache_read" => self.cache_read = value,
            "cache_write_5m" => self.cache_write_5m = value,
            "cache_write_1h" => self.cache_write_1h = value,
            _ => {}
        }
    }

    pub fn to_value(self) -> Value { json!({"cache_read": self.cache_read, "cache_write_5m": self.cache_write_5m, "cache_write_1h": self.cache_write_1h}) }
}

/// The shipped weights (Anthropic's published multipliers), the named defaults of the three `tokencost.*_ratio` settings.
pub fn shipped_ratios() -> Ratios {
    let mut out = Ratios { cache_read: 0.0, cache_write_5m: 0.0, cache_write_1h: 0.0 };
    let shipped = Settings::empty();
    for (name, key) in RATIO_KEYS {
        out.set(name, shipped.number(key).unwrap_or_default());
    }
    out
}

/// The weights from the settings, each its shipped default where unset, unreadable or negative.
pub fn ratios(setting: Option<Setting<'_>>) -> Ratios {
    let mut out = shipped_ratios();
    for (name, key) in RATIO_KEYS {
        if let Some(value) = setting.and_then(|s| s(key)).as_ref().and_then(Value::as_f64).filter(|v| *v >= 0.0) {
            out.set(name, value);
        }
    }
    out
}

/// Each cache column of a price row over its input price, for the columns the row carries; empty for a row with none.
pub fn cache_ratios(line: &Value) -> Map<String, Value> {
    let Some(inp) = num(line.get("input")).filter(|i| *i != 0.0) else {
        return Map::new();
    };
    ["cache_read", "cache_write_5m", "cache_write_1h"]
        .into_iter()
        .filter_map(|col| num(line.get(col)).map(|v| (col.to_owned(), fv(v / inp))))
        .collect()
}

fn is_price_rate(rate: &f64) -> bool { rate.is_finite() && *rate >= 0.0 }

/// {input, output[, ratios][, long]} dollars per million tokens for `model`, or None (the answer stays in
/// input-equivalents). A valid `tokencost.model_prices` word names the model exactly; else a plan's price line that
/// holds the model; with no settings at all, the sourced shipped table. Whichever names the price, the vendor's own
/// cache columns ride along as `ratios`: a word sets the price level, the vendor's page sets the cache structure. A
/// word that carries its own cache prices (`<model>:<input>/<output>/<cache read>[/<5-minute write>[/<1-hour
/// write>]]`) sets those columns itself, so a model the shipped table does not hold is never weighed at the global
/// `tokencost.cache_read_ratio`.
pub fn model_price(model: &str, setting: Option<Setting<'_>>) -> Option<Value> {
    let words = setting.and_then(|s| s(PRICES_KEY)).and_then(|w| w.as_array().cloned()).unwrap_or_default();
    let table = price_row(model).unwrap_or_else(|| json!({}));
    let mut got: Option<Map<String, Value>> = None;
    let mut own_cache: Map<String, Value> = Map::new();
    for word in &words {
        let word = py_str(word);
        let Some((name, prices)) = word.rsplit_once(':') else { continue };
        if name != model {
            continue;
        }
        let rate = |s: &str| s.trim().parse::<f64>().ok().filter(is_price_rate);
        let fields: Vec<Option<f64>> = prices.split('/').map(rate).collect();
        let (Some(Some(i)), Some(Some(o)), true) = (fields.first(), fields.get(1), (2..=5).contains(&fields.len())) else { continue };
        if fields.iter().any(Option::is_none) {
            continue;
        }
        got = Some(Map::from_iter([("input".to_owned(), fv(*i)), ("output".to_owned(), fv(*o))]));
        let line = json!({"input": i, "cache_read": fields.get(2).copied().flatten(), "cache_write_5m": fields.get(3).copied().flatten(),
                          "cache_write_1h": fields.get(4).copied().flatten()});
        own_cache = cache_ratios(&line);
        break;
    }
    if got.is_none() {
        let plans = plan_prices();
        for lines in plans.as_object().into_iter().flat_map(Map::values) {
            if let Some(line) = lines.get(model) {
                return Some(line.clone());
            }
        }
    }
    if got.is_none() && setting.is_none() && table.as_object().is_some_and(|t| !t.is_empty()) {
        got = Some(Map::from_iter([("input".to_owned(), fv(f0(table.get("input")))), ("output".to_owned(), fv(f0(table.get("output"))))]));
    }
    let mut got = got?;
    let mut ratios = cache_ratios(&table);
    ratios.extend(own_cache);
    if !ratios.is_empty() {
        got.insert("ratios".into(), Value::Object(ratios));
    }
    if let Some(long) = table.get("long").filter(|l| l.is_object() && truthy(l.get("above"))) {
        got.insert("long".into(), json!({"above": f0(long.get("above")), "input": f0(long.get("input")), "output": f0(long.get("output")),
                                         "ratios": cache_ratios(long)}));
    }
    Some(Value::Object(got))
}

/// Whether one request of `model` holds more input than its sourced row's `long` step, for a fold that sums requests and
/// has to keep the long ones apart ([`price`] prices a sum at the base tier).
pub fn is_long(model: &str, kinds: &BTreeMap<&'static str, f64>) -> bool {
    let above = price_row(model).and_then(|row| num(row["long"].get("above")));
    above.is_some_and(|above| KINDS[..3].iter().filter_map(|k| kinds.get(k)).sum::<f64>() > above)
}

/// What `price` answers: input-equivalent tokens, output tokens, and dollars only where a price was given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Priced {
    pub input_equivalent: f64,
    pub output: f64,
    pub usd: Option<f64>,
}

/// THE cost function: one request's (or a sum's) token kinds -> input-equivalent, output, dollars.
///
/// input_equivalent = uncached + r x cached read + w5 x 5-minute write + w1 x 1-hour write, in input tokens of the model the
/// tokens were spent on; output beside it, never folded in. `cache_write` is the WHOLE write and `cache_write_1h` (optional)
/// the part of it that was a 1-hour write. `rates` are the weights (`ratios`; the shipped ones when None); a price that
/// carries the vendor's own `ratios` weighs with those instead. `usd` is None unless `prices` ({input, output} dollars per
/// million) is given. `request` says `tokens` is ONE request, so a price with a prompt-length tier (`long`) prices the
/// whole request at that tier when its prompt is past it; a sum of requests is always priced at the base tier.
pub fn price(tokens: &Value, rates: Option<Ratios>, prices: Option<&Value>, request: bool) -> Priced {
    let mut rates = rates.unwrap_or_else(shipped_ratios);
    let unc = f0(tokens.get("uncached_input"));
    let read = f0(tokens.get("cached_input"));
    let write = f0(tokens.get("cache_write"));
    let hour = write.min(f0(tokens.get("cache_write_1h")));
    let out = f0(tokens.get("output_non_reasoning")) + f0(tokens.get("output_reasoning"));
    let mut prices = prices.filter(|p| truthy(Some(p)));
    if let Some(long) = prices.and_then(|p| p.get("long")).filter(|l| l.is_object()) {
        if request && unc + read + write > f0(long.get("above")) {
            prices = Some(long);
        }
    }
    if let Some(own) = prices.and_then(|p| p.get("ratios")).and_then(Value::as_object).filter(|r| !r.is_empty()) {
        for (name, value) in own {
            rates.set(name, value.as_f64().unwrap_or(0.0));
        }
    }
    let equiv = unc + rates.cache_read * read + rates.cache_write_5m * (write - hour) + rates.cache_write_1h * hour;
    let usd = prices.and_then(|p| {
        let input = num(p.get("input")).filter(is_price_rate)?;
        let output = num(p.get("output")).filter(is_price_rate)?;
        Some((equiv * input + out * output) / 1e6)
    });
    Priced { input_equivalent: equiv, output: out, usd }
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    /// tokencost.py: `ev.get("v") != 1`, Python's equality, so 1.0 and true are version 1.
    #[test]
    fn rows_whose_version_is_a_float_one_or_true_are_read() {
        for v in [json!(1), json!(1.0), json!(true)] {
            let (_, why) = row_state(&json!({"kind": "request", "v": v}));
            assert!(!why.unwrap_or_default().starts_with("ledger row version"), "v {v}");
        }
        let (_, why) = row_state(&json!({"kind": "request", "v": "1"}));
        assert!(why.unwrap_or_default().starts_with("ledger row version"));
    }
}
