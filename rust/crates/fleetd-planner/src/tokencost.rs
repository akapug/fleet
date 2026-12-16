//! What a credential's tokens cost per month, per dollar of its plan, and THE one price function every token cost in fleet goes
//! through (gen3 fleetd/tokencost.py, ported whole at the ledger pin; docs/duty10-planner.md puts it in this crate's
//! `meters` cut: "one price table and cost views").
//!
//! Three parts, as gen3's module has them:
//! - the price (`ratios`, `model_price`, `price`, `usd_per_million`, `zai_credits`): input-equivalent = uncached + r x
//!   cached read + w5 x 5-minute cache write + w1 x 1-hour cache write, in input tokens of the model spent on, output beside it,
//!   and dollars only where a price is set. The weights are the vendor's own per model where its page prices the cache
//!   (`MODEL_PRICES`' cache columns), else the settings `tokencost.cache_read_ratio`, `tokencost.cache_write_5m_ratio` and
//!   `tokencost.cache_write_1h_ratio`; a model's price is a `tokencost.model_prices` word, else a plan's own price line.
//! - the fold (`classify`, `kinds_of`, `restate`, `row_state`, `Fold`): one streaming pass over the proxy-usage ledger
//!   into per (plan, account, model, seat) totals and hourly buckets, every row it leaves out counted with its reason.
//! - the conclusion (`conclusions`, `read`, `token_text`, `table`): per credential, tokens per month and per dollar of its
//!   plan, MEASURED or DOCS on every cell, and a credential with no tokens is UNKNOWN with its reason, never 0.
//!
//! The record the conclusion reads is `<state root>/.state/tokencost-usage.json`; the state root is gen3's fleet global
//! directory, as every reader of this crate takes it. Gen3's record writer is its staging pass (the export leaves it out as
//! unreachable), so no clock job here writes it either.
//!
//! The contract a ledger row is READ under (gen3 `proxyusage.Contracts`: the seat record's provider card) belongs to the
//! proxy-usage reader, which gen5 has not ported; a `Fold` takes it as a resolver (`Fold::with_contracts`), and with none
//! it reads as gen3's fold with no home bound does (Morph's rows by this module's own cohort classifier).

use crate::rooms::g;
use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
pub(crate) use fleetd_infra::json::truthy_opt as truthy;

pub const LEDGER: &str = "proxy-usage.jsonl";
pub const RECORD: &str = "tokencost-usage.json";
pub const V: i64 = 1;
pub const HOUR: f64 = 3600.0;
/// The month both plans' monthly figures use: 30 days, so a DOCS ceiling is `per_minute * 60 * 24 * 30`.
pub const MONTH_DAYS: f64 = 30.0;
/// The sustained window: the last day of an account's own real traffic.
pub const SUSTAINED_S: f64 = 86400.0;
pub const QUALITY_COMPLETE: &str = "complete";
/// The token kinds every account row carries, in the order a table lists them.
pub const KINDS: [&str; 5] = ["uncached_input", "cached_input", "cache_write", "output_non_reasoning", "output_reasoning"];

/// The contracts a provider card declares (gen3 proxyconfig.CONTRACTS, read by proxyusage).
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
pub const RECORD_MAX_AGE_KEY: &str = "tokencost.record_max_age_s";
/// The freshness bound when no setting is bound (gen3 `tokencost.MAX_AGE_S` / defaults.d/quota.json: 2 days).
pub const MAX_AGE_S: f64 = 172_800.0;
/// Catalog bounds of `tokencost.record_max_age_s` (gen3 defaults.d/quota.json: 60..=2592000).
pub const MAX_AGE_MIN_S: f64 = 60.0;
pub const MAX_AGE_MAX_S: f64 = 2_592_000.0;

/// A settings reader as the price takes it: a key's value, or None where it is unset or will not read (gen3's `setting`
/// callable; a price never fails over a setting it cannot read).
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

/// Sourced public API list prices (USD per 1M tokens) for the models fleet runs, read from vendor pricing pages on
/// 2026-11-20, in gen3's order (the shipped `tokencost.model_prices` words follow it). `cache_read` is the dollar price of
/// one million cache hits, `cache_write_5m` / `cache_write_1h` of one million tokens written to the 5-minute / 1-hour
/// cache; a row without a column falls back to the `tokencost.*_ratio` settings.
pub fn model_prices() -> Vec<(&'static str, Value)> {
    let src = |v: Value, source: &str| {
        let mut v = v;
        v["source"] = source.into();
        v["read_at"] = READ_AT.into();
        v
    };
    vec![
        ("claude-opus-5-5", src(json!({"input": 4.0, "output": 20.0, "cache_read": 0.20, "cache_write_5m": 5.0, "cache_write_1h": 8.0}), ANTHROPIC)),
        ("claude-fable-5-2", src(json!({"input": 8.0, "output": 40.0, "cache_read": 0.20, "cache_write_5m": 10.0, "cache_write_1h": 16.0}), ANTHROPIC)),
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
        ("gpt-image-2", src(json!({"input": 8.0, "output": 30.0, "note": "standard Image modality row (Text input is $5/M with no text output)"}), OPENAI)),
    ]
}

/// Models seen in the usage ledger with no public per-million-token API rate card: kept unpriced on purpose.
pub const UNSOURCED_MODELS: [(&str, &str); 2] = [
    ("devin/swe-2-flash", "Cognition publishes no standalone public per-token API price card (product-bundled in Devin Desktop/CLI); checked 2026-11-20"),
    ("devin/swe-2", "Cognition publishes no standalone public per-token API price card (product-bundled in Devin Desktop/CLI); checked 2026-11-20"),
];

/// The shipped words of `tokencost.model_prices`: `<model>:<input>/<output>` for each sourced row.
pub fn default_model_prices() -> Vec<String> {
    model_prices().iter().map(|(name, row)| format!("{name}:{}/{}", g(f0(row.get("input"))), g(f0(row.get("output"))))).collect()
}

fn price_row(model: &str) -> Option<Value> { model_prices().into_iter().find(|(name, _)| *name == model).map(|(_, row)| row) }

/// The plans, their prices and their own doc lines. Every number is DOCS unless a row of the table says MEASURED.
pub fn plans() -> Value {
    json!({
        "morph": {
            "label": "Morph Ultra",
            "usd_month": 200.0,
            "meter": "flat",
            "source": "owner record 2901a5bf (2026-11-09T20:20:41Z) quoting Morph's Ultra plan page: \"Unlimited Kimi K3 and DeepSeek V4.1 Flash for $200 a month, subject to rate limits\"; \"It removes the token meter\"; no monthly token cap on the included models",
            "cache": "cached input does not count toward either limit (same plan page)",
            "limits_per_min": {"uncached_input": 701079.0, "output": 76559.0},
            "limits_observed_429": {"total_tokens": 10000000.0,
                                    "source": "live 429 body, owner record 907cd6de (2026-11-11T18:39Z): \"Limit: 10000000 tokens/minute\""},
            "limits_source": "plan page (owner record 2901a5bf) for the per-model pair; the observed 429 for the total",
        },
        "opencode-go": {
            "label": "OpenCode Go",
            "usd_month": 10.0,
            "meter": "allowance",
            "source": "https://opencode.ai/docs/go/ (read 2026-11-13): \"$10/month\"; \"Usage limits are defined as monthly dollar amounts\"; \"5-hour — 20% of the monthly limit; weekly — 50%; and monthly — 100%\"",
            "allowance_usd_month": {"deepseek-v4.1-flash": 100.0},
            "allowance_source": "https://opencode.ai/console/go (read 2026-11-13), \"Illustrative Go and Go Plus model allowances\": DeepSeek V4.1 Flash $100 monthly usage on Go",
            "windows": {"5h": 0.20, "week": 0.50, "month": 1.00},
            "prices_usd_per_m": {"deepseek-v4.1-flash": {"input": 0.30, "cached_read": 0.006, "output": 1.20}},
            "price_source": "https://opencode.ai/docs/zen/#pricing (read 2026-11-13)",
            "cache": "cached reads are billed at $0.006/M against the allowance, 1/50 of the $0.30/M input price (Zen price list)",
        },
        "zai": {
            "label": "Z.ai GLM Coding Plan Max",
            "usd_month": null,
            "meter": "credits",
            "source": "https://docs.z.ai/devpack/overview (read 2026-11-23): Max = 28,000 credits per 5 hours and 140,000 per week; credits = (input x in + cached input x cached + output x out) / 10,000; off-peak usage counts 50%. The page prices only Lite (from $18/month), so no dollar figure is recorded here",
            "windows_credits": {"5h": 28000.0, "week": 140000.0},
            "credit_multipliers": {"glm-5.4": {"input": 4.6, "cached_read": 1.1, "output": 16.0},
                                   "glm-5.3": {"input": 6.9, "cached_read": 1.7, "output": 24.0},
                                   "glm-5.3-flash": {"input": 2.3, "cached_read": 0.56, "output": 8.0}},
            "hard_reserve": "capacity.hard_reserve zai=15: the last 15% of every window is reserved for the resident agent, never drawn",
        },
    })
}

/// The field that would record an OpenCode Go wall when one comes, and where the wall's time and to-date tokens belong.
pub fn wall() -> Value {
    json!({
        "field": "the seat proxy's own log: a request answered `| 429 |` (each OC Go seat's proxy.log), and the pane host's `rateLimits.opencodeGo` gauge (read as the `opencode-go` pool) once the key is accepted",
        "write": "on the wall, this record's account row gains `wall`: {at: <epoch of the 429>, to_date: {uncached_input, cached_input, output, total}, window: <the plan window the 429 names>}, and the row's basis stays DOCS until the wall's own numbers replace the allowance arithmetic",
    })
}

// -- Python's number reads ----------------------------------------------------------------------------------------------------

/// gen3 `_num`: a number (never a bool) as a float.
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

/// `int(x or 0)`: a float truncated toward zero.
fn i0(v: Option<&Value>) -> f64 { f0(v).trunc() }

/// Python truthiness of a JSON value.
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
fn opt(x: Option<f64>) -> Value { x.map_or(Value::Null, fv) }
pub fn ledger_path(root: &Path) -> PathBuf { root.join(LEDGER) }
/// The small record under the fleet global's .state, where the capacity reader and every other small file live.
pub fn record_path(root: &Path) -> PathBuf { root.join(".state").join(RECORD) }

/// The home's fleet global directory, refused unless it is a non-empty path (gen3 `tokencost._global`, 4cf1a9cfd1bd):
/// a home whose `global_dir` is not a path fails loud naming `global_dir`, never opening a stringified sentinel path.
pub fn global_dir(home: &Value) -> Result<PathBuf, String> {
    let val = home.get("global_dir");
    let kind = match val {
        None | Some(Value::Null) => "null",
        Some(Value::String(s)) if !s.trim().is_empty() => return Ok(PathBuf::from(s)),
        Some(Value::String(_)) => "empty string",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(_)) => "number",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    Err(format!("tokencost: home.global_dir is {kind}, not a path"))
}

pub fn ledger_path_for(home: &Value) -> Result<PathBuf, String> { Ok(ledger_path(&global_dir(home)?)) }
pub fn record_path_for(home: &Value) -> Result<PathBuf, String> { Ok(record_path(&global_dir(home)?)) }

// -- who a row belongs to (pure) -------------------------------------------------------------------------------------------

/// (plan, model_class, account) for one request row, or None for a row outside the cohorts. Morph is the `morph-` model prefix;
/// OpenCode Go is the proxy's own provider name for its openai-compatibility channel; Z.ai is GLM through `claude`. The account
/// is the row's `source` when it is the proxy's `cred:<hash prefix>` label, else the opaque `auth_index`.
pub fn classify(ev: &Value) -> Option<(String, String, String)> {
    let ev = ev.as_object()?;
    if ev.get("kind").and_then(Value::as_str) != Some("request") {
        return None;
    }
    let text = |k: &str| if truthy(ev.get(k)) { py_str(&ev[k]) } else { String::new() };
    let model = text("model");
    let provider = text("provider");
    let (plan, model_class) = if model.starts_with("morph-") {
        let class = if model.contains("dsv41flash") {
            "deepseek-v4.1-flash".to_owned()
        } else if model.contains("kimik3") {
            "kimi-k3".to_owned()
        } else {
            model.clone()
        };
        ("morph", class)
    } else if provider == "openai-compatible-opencode-go" {
        ("opencode-go", if model.is_empty() { "?".to_owned() } else { model.clone() })
    } else if model.starts_with("glm-") && provider == "claude" {
        ("zai", model.clone())
    } else {
        return None;
    };
    let source = text("source");
    let account = if source.starts_with("cred:") {
        source
    } else {
        format!("auth:{}", if truthy(ev.get("auth_index")) { py_str(&ev["auth_index"]) } else { "?".into() })
    };
    Some((plan.to_owned(), model_class, account))
}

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

/// The contract CLIProxyAPI stamped one row under, read off the row (gen3 proxyusage.written_semantics): the breakdown's own
/// `token_accounting` stamp, else a copy of the proxy's substring rule over `provider` and `executor_type`.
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

/// (uncached, cache_read, input_total) for one request row read under `contract` (gen3 proxyusage.restate): a row a `subset`
/// provider's proxy stamped `independent` holds its whole input in `uncached_tokens`, so the cache read comes out once;
/// every other row reads back as written.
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

/// One row's token kinds under ITS PROVIDER'S OWN cache contract, and the contract named: with no contract a Morph row reads
/// as `subset` (this module's own cohort classifier, gen3's fold with no home bound); a `subset` read of a row stamped
/// `independent` is `restate_row`'s inversion; every other row is returned unchanged.
pub fn restate(kinds: &BTreeMap<&'static str, f64>, plan: &str, contract: Option<&str>, ev: Option<&Value>) -> (BTreeMap<&'static str, f64>, &'static str) {
    let mut out = kinds.clone();
    let contract = if contract.is_none() && plan == "morph" { Some(SUBSET) } else { contract };
    if contract != Some(SUBSET) {
        return (out, "independent (input and cache read are separate fields, as the row was written)");
    }
    let k = |name: &str| kinds.get(name).copied().unwrap_or(0.0).trunc();
    let synthetic;
    let ev = match ev {
        Some(ev) => ev,
        None => {
            let whole = k("uncached_input").max(0.0);
            synthetic = json!({"provider": "claude", "executor_type": "ClaudeExecutor",
                               "token_breakdown": {"token_accounting": INDEPENDENT,
                                                   "input": {"total_tokens": whole + k("cached_input").max(0.0),
                                                             "uncached_tokens": whole,
                                                             "cache_read_tokens": k("cached_input").max(0.0),
                                                             "cache_write_tokens": k("cache_write").max(0.0)}}});
            &synthetic
        }
    };
    let (uncached, cache_read, input_total) = restate_row(ev, contract);
    out.insert("cached_input", cache_read);
    out.insert("uncached_input", uncached);
    out.insert("input_total", input_total);
    (out, "cache-inclusive (the provider declares subset: its input_tokens already holds cached input; uncached derived)")
}

/// One clause naming the plan's cache contract, for a row's note.
pub fn semantics_of(plan: &str) -> &'static str {
    if plan == "morph" {
        "Morph's rows are written as Anthropic-independent but Morph's input already includes cached input, so uncached is derived (input - cache read)"
    } else {
        "input and cache read are separate fields as written"
    }
}

/// One row's measurement usability, with `failed_measurable` saying whether a failed request's measured spend still
/// counts. The minutes fold answers true (gen3 40b2f11955c3: a failed request spent its input); the tokencost fold
/// answers false, because its per-account receipt is successful usage. Everything else is the one shared predicate:
/// ledger envelope, v2 breakdown, complete quality, and a clock.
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
fn zero() -> BTreeMap<&'static str, f64> { KINDS.iter().map(|k| (*k, 0.0)).collect() }
fn add(into: &mut BTreeMap<&'static str, f64>, more: &BTreeMap<&'static str, f64>) {
    for k in KINDS { *into.entry(k).or_insert(0.0) += more.get(k).copied().unwrap_or(0.0); }
}
/// Integer counts as JSON integers, the way gen3's fold writes them.
fn counts(kinds: &BTreeMap<&'static str, f64>) -> Value {
    Value::Object(KINDS.iter().map(|k| ((*k).to_owned(), json!(kinds.get(k).copied().unwrap_or(0.0) as i64))).collect())
}
fn floats(kinds: impl IntoIterator<Item = (&'static str, f64)>) -> Value {
    Value::Object(kinds.into_iter().map(|(k, v)| (k.to_owned(), fv(v))).collect())
}

// -- the fold -------------------------------------------------------------------------------------------------------------

struct Slot {
    plan: String, account: String, model: String, seat: String, rows: i64, failed: i64, unread: i64,
    tokens: BTreeMap<&'static str, f64>, hours: BTreeMap<i64, BTreeMap<&'static str, f64>>,
    first: Option<f64>, last: Option<f64>, latency_ms: f64, latency_rows: i64,
}

/// The contract a row is read under, from the seat's declared provider card (gen3 proxyusage.Contracts).
/// Send, so a fold that holds one can sit in a duty's held reading.
pub type Contracts = Box<dyn FnMut(&Value) -> Option<String> + Send>;

/// One streaming pass over the ledger into per (plan, account, model, seat) totals and hourly buckets: `feed` takes raw
/// ledger lines, `result` is the record's `accounts` block, `receipt` adds the pass's own counts.
pub struct Fold {
    ledger: Option<String>, contracts: Option<Contracts>, bytes_read: i64, lines: i64,
    accounts: BTreeMap<String, Slot>, skipped: BTreeMap<String, i64>,
    first: Option<f64>, last: Option<f64>, counted: i64, failed: i64, unread: i64, unread_tokens: i64,
}

impl Fold {
    pub fn new(ledger: Option<String>, bytes_read: i64) -> Fold {
        Fold { ledger, contracts: None, bytes_read, lines: 0, accounts: BTreeMap::new(), skipped: BTreeMap::new(),
               first: None, last: None, counted: 0, failed: 0, unread: 0, unread_tokens: 0 }
    }

    /// Read each row under the contract `contracts` resolves for it (gen3: a fold with a home bound).
    pub fn with_contracts(mut self, contracts: Contracts) -> Fold {
        self.contracts = Some(contracts);
        self
    }

    /// One ledger line. Returns true when it was folded. Never fails on a malformed line.
    pub fn feed(&mut self, raw: &[u8]) -> bool {
        self.lines += 1;
        let Ok(ev) = serde_json::from_slice::<Value>(raw) else {
            *self.skipped.entry("unparseable line".into()).or_insert(0) += 1;
            return false;
        };
        let Some((plan, model, account)) = classify(&ev) else {
            return false;
        };
        let seat = if truthy(ev.get("seat")) { py_str(&ev["seat"]) } else { "?".into() };
        let key = format!("{plan}|{account}|{model}|{seat}");
        let (state, why) = row_state(&ev);
        let contract = if state == "counted" { self.contracts.as_mut().and_then(|c| c(&ev)) } else { None };
        let slot = self.accounts.entry(key).or_insert_with(|| Slot {
            plan: plan.clone(), account, model, seat, rows: 0, failed: 0, unread: 0, tokens: zero(), hours: BTreeMap::new(),
            first: None, last: None, latency_ms: 0.0, latency_rows: 0,
        });
        if state != "counted" {
            slot.failed += 1;
            self.failed += 1;
            *self.skipped.entry(why.unwrap_or_default()).or_insert(0) += 1;
            if state == "unread" {
                slot.unread += 1;
                self.unread += 1;
                self.unread_tokens += unread_tokens(&ev);
            }
            return false;
        }
        let at = clock_of(&ev).unwrap_or(0.0);
        slot.rows += 1;
        self.counted += 1;
        let (kinds, _) = restate(&kinds_of(&ev["token_breakdown"]), &plan, contract.as_deref(), Some(&ev));
        add(&mut slot.tokens, &kinds);
        if let Some(latency) = num(ev.get("latency_ms")) {
            slot.latency_ms += latency;
            slot.latency_rows += 1;
        }
        add(slot.hours.entry(floor_div(at, HOUR)).or_insert_with(zero), &kinds);
        slot.first = Some(slot.first.map_or(at, |f| f.min(at)));
        slot.last = Some(slot.last.map_or(at, |l| l.max(at)));
        self.first = Some(self.first.map_or(at, |f| f.min(at)));
        self.last = Some(self.last.map_or(at, |l| l.max(at)));
        true
    }

    /// {kind} summed over the buckets overlapping (t0, t1], and the hours that carried any token.
    fn window(slot: &Slot, t0: f64, t1: f64) -> (BTreeMap<&'static str, f64>, i64) {
        let (mut out, mut active) = (zero(), 0);
        for (start, held) in &slot.hours {
            let start = *start as f64 * HOUR;
            if start + HOUR <= t0 || start > t1 {
                continue;
            }
            add(&mut out, held);
            if held.values().sum::<f64>() > 0.0 {
                active += 1;
            }
        }
        (out, active)
    }

    /// The record's `accounts` block keyed `plan|account|model|seat`: each with its full window, the last 24 h of its own
    /// traffic, and the rates both imply. The SUSTAINED rate is the full window's; the last day rides beside it.
    pub fn result(&self) -> Value {
        let mut accounts = Map::new();
        for (key, slot) in &self.accounts {
            let (Some(first), Some(last)) = (slot.first, slot.last) else {
                continue;
            };
            let (full, active_full) = Fold::window(slot, first - 1.0, last + 1.0);
            let (day, active_day) = Fold::window(slot, last - SUSTAINED_S, last);
            let hours = ((last - first) / HOUR).max(0.0);
            let rows = slot.rows as f64;
            accounts.insert(key.clone(), json!({
                "plan": slot.plan, "account": slot.account, "model": slot.model, "seat": slot.seat, "rows": slot.rows,
                "unread_rows": slot.unread, "unread_share": unread_share(slot.rows, slot.unread),
                "tokens_per_request": Value::Object(KINDS.iter().map(|k| ((*k).to_owned(), if slot.rows > 0 { fv(full[k] / rows) } else { Value::Null })).collect()),
                "failed_rows": slot.failed, "window": {"first": first, "last": last, "hours": hours},
                "tokens": counts(&full), "active_hours": active_full, "cache_semantics": semantics_of(&slot.plan),
                "rate_per_h": floats(KINDS.iter().map(|k| (*k, if hours > 0.0 { full[k] / hours } else { 0.0 }))),
                "last_day": {"span_s": SUSTAINED_S, "tokens": counts(&day), "active_hours": active_day,
                             "rate_per_h": floats(KINDS.iter().map(|k| (*k, day[k] / (SUSTAINED_S / HOUR))))},
                "latency_ms_avg": if slot.latency_rows > 0 { fv(slot.latency_ms / slot.latency_rows as f64) } else { Value::Null },
            }));
        }
        Value::Object(accounts)
    }

    pub fn receipt(&self, now: f64) -> Value {
        json!({"v": V, "at": now, "ledger": self.ledger, "bytes_read": self.bytes_read, "lines": self.lines,
               "request_rows_counted": self.counted, "request_rows_skipped": self.failed,
               "unread": {"counted": self.counted, "unread": self.unread, "unread_tokens": self.unread_tokens, "share": unread_share(self.counted, self.unread)},
               "skipped": self.skipped, "window": {"first": self.first, "last": self.last}, "accounts": self.result()})
    }
}

/// Python's float `x // y` (y > 0) as the integer it floors to.
fn floor_div(x: f64, y: f64) -> i64 {
    let rem = x % y;
    let mut div = (x - rem) / y;
    if rem != 0.0 && rem < 0.0 {
        div -= 1.0;
    }
    let mut floor = div.floor();
    if div - floor > 0.5 {
        floor += 1.0;
    }
    floor as i64
}

// -- the arithmetic (pure) ------------------------------------------------------------------------------------------------

/// (uncached_equivalent, total_actual) of a block's tokens: each count as `int` reads it (truncated), the derived pair every
/// table cell uses.
pub fn totals_of(tokens: &Value) -> (f64, f64) {
    let t = |k: &str| i0(tokens.get(k));
    let unc = t("uncached_input");
    let out = t("output_non_reasoning") + t("output_reasoning");
    let cached = t("cached_input");
    (unc + out, unc + cached + out + t("cache_write"))
}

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
/// input-equivalents). A valid `tokencost.model_prices` word names the model exactly; else a plan's price line that holds the
/// model; with no settings at all, the sourced shipped table. Whichever names the price, the vendor's own cache columns ride
/// along as `ratios`: a word sets the price level, the vendor's page sets the cache structure. A word that carries its own
/// cache prices (`<model>:<input>/<output>/<cache read>[/<5-minute write>[/<1-hour write>]]`) sets those columns itself, so a
/// model the shipped table does not hold is never weighed at the global `tokencost.cache_read_ratio` (12-12: gpt-6.3-astra
/// lists $0.40 cached against $8 input, 0.05, where the global ratio is 0.1).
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
        let plans = plans();
        for spec in plans.as_object().into_iter().flat_map(Map::values) {
            if let Some(line) = spec.get("prices_usd_per_m").and_then(|p| p.get(model)) {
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

/// DOCS dollars per 1M actual tokens for this plan's own price list at the row's measured mix, or why not. The line's
/// cached-read price over its input price is its read weight; a line that names no cache-write price weighs writes at 0.
pub fn usd_per_million(plan: &str, model: &str, tokens: &Value) -> Result<f64, String> {
    let plans = plans();
    let spec = plans.get(plan).cloned().unwrap_or_else(|| json!({}));
    let label = if truthy(spec.get("label")) { py_str(&spec["label"]) } else { plan.to_owned() };
    let Some(prices) = spec.get("prices_usd_per_m").and_then(|p| p.get(model)).cloned() else {
        return Err(format!("{label} has no price line for {model}"));
    };
    let n: f64 = KINDS.iter().map(|k| i0(tokens.get(*k))).sum();
    if n <= 0.0 {
        return Err("no tokens in the window".into());
    }
    let input = f0(prices.get("input"));
    let write = f0(prices.get("cache_write")) / input;
    let rates = Ratios { cache_read: f0(prices.get("cached_read")) / input, cache_write_5m: write, cache_write_1h: write };
    Ok(price(tokens, Some(rates), Some(&prices), false).usd.unwrap_or(0.0) * 1e6 / n)
}

/// Credits one token mix spends on the Z.ai plan at the standard (peak) rate, or None for a model the doc prices not.
pub fn zai_credits(model: &str, tokens: &Value) -> Option<f64> {
    let plans = plans();
    let mult = plans["zai"]["credit_multipliers"].get(model.split('[').next().unwrap_or(model))?;
    let out = f0(tokens.get("output_non_reasoning")) + f0(tokens.get("output_reasoning"));
    Some((f0(tokens.get("uncached_input")) * f0(mult.get("input")) + f0(tokens.get("cached_input")) * f0(mult.get("cached_read"))
        + out * f0(mult.get("output"))) / 10000.0)
}

/// ({kind: tokens/day}, total_actual/day, uncached_equivalent/day) from a {kind: tokens/hour} map.
fn day_pair(rate_per_h: Option<&Value>) -> (BTreeMap<&'static str, f64>, f64, f64) {
    let day: BTreeMap<&'static str, f64> = KINDS.iter().map(|k| (*k, f0(rate_per_h.and_then(|r| r.get(*k))) * 24.0)).collect();
    let unc = day["uncached_input"] + day["output_non_reasoning"] + day["output_reasoning"];
    (day.clone(), unc + day["cached_input"] + day["cache_write"], unc)
}

/// The block's full-window rate per day: ({kind}, total_actual/day, uncached_equivalent/day).
pub fn sustained_day(block: &Value) -> (BTreeMap<&'static str, f64>, f64, f64) { day_pair(block.get("rate_per_h")) }

/// DOCS price list applied to the block's MEASURED rate: dollars/month at list, or why not.
pub fn spend_per_month(block: &Value) -> Result<f64, String> {
    let text = |k: &str| block.get(k).map(py_str).unwrap_or_else(|| "None".into());
    let empty = json!({});
    let per_m = usd_per_million(&text("plan"), &text("model"), block.get("tokens").filter(|t| truthy(Some(t))).unwrap_or(&empty))?;
    let (_day, total_day, _unc) = sustained_day(block);
    Ok(per_m * total_day * MONTH_DAYS / 1e6)
}

/// What Morph's per-minute limits allow at this row's own measured latency and request size, or why not.
pub fn morph_latency_ceiling(block: &Value) -> Result<Value, String> {
    let rows = i0(block.get("rows"));
    let latency = num(block.get("latency_ms_avg"));
    let Some(latency) = latency.filter(|l| rows != 0.0 && *l != 0.0 && *l > 0.0) else {
        return Err("no latency rows in the window".into());
    };
    let empty = json!({});
    let tokens = block.get("tokens").filter(|t| truthy(Some(t))).unwrap_or(&empty);
    let (_unc_eq, total) = totals_of(tokens);
    let plans = plans();
    let spec = &plans["morph"]["limits_per_min"];
    let per_req_unc = f0(tokens.get("uncached_input")) / rows;
    let per_req_out = (f0(tokens.get("output_non_reasoning")) + f0(tokens.get("output_reasoning"))) / rows;
    let per_req_total = total / rows;
    let per_req_cache = f0(tokens.get("cached_input")) / rows;
    let minute_per_stream = per_req_total / (latency / 60000.0);
    let streams = |limit: f64, per: f64| if per != 0.0 { fv(limit * latency / 60000.0 / per) } else { Value::Null };
    Ok(json!({"latency_ms": latency,
              "tokens_per_request": {"uncached_input": per_req_unc, "cached_input": per_req_cache, "output": per_req_out, "total": per_req_total},
              "tokens_per_min_per_stream": minute_per_stream,
              "streams_for_uncached_input_limit": streams(f0(spec.get("uncached_input")), per_req_unc),
              "streams_for_output_limit": streams(f0(spec.get("output")), per_req_out),
              "streams_for_observed_429_total": streams(f0(plans["morph"]["limits_observed_429"].get("total_tokens")), per_req_total),
              "source": format!("rows' own latency_ms and token_breakdown; limits from {}", py_str(&plans["morph"]["limits_source"]))}))
}

fn allowance(model: &str) -> Option<f64> { num(plans()["opencode-go"]["allowance_usd_month"].get(model)) }

const GO_ZERO_MIX_WHY: &str = "Go monthly capacity is unknown: the measured mix costs $0 at the documented prices";

fn go_total_at_mix(tokens: &Value, model: &str, allowance_usd: f64) -> Result<f64, String> {
    let per_m = usd_per_million("opencode-go", model, tokens)?;
    if per_m == 0.0 {
        return Err(GO_ZERO_MIX_WHY.into());
    }
    Ok(allowance_usd / per_m * 1e6)
}

/// DOCS allowance at ANOTHER credential's measured mix: (total tokens/month, uncached_equivalent/month), or why not.
pub fn ocgo_at_mix(plan_tokens: &Value, model: &str, allowance_usd: Option<f64>) -> Result<(f64, f64), String> {
    let Some(allowance_usd) = allowance_usd.or_else(|| allowance(model)) else {
        return Err(format!("{model} has no documented Go monthly allowance"));
    };
    let total = go_total_at_mix(plan_tokens, model, allowance_usd)?;
    let (unc, actual) = totals_of(plan_tokens);
    if actual <= 0.0 {
        return Err("the other mix carries no tokens".into());
    }
    Ok((total, total * (unc / actual)))
}

/// DOCS: Morph's DeepSeek V4.1 Flash monthly tokens if its per-minute plan limits held continuously, beside the ceiling the
/// observed 429's total implies.
pub fn morph_rate_ceiling() -> Value {
    let plans = plans();
    let lim = &plans["morph"]["limits_per_min"];
    let (lim_unc, lim_out) = (f0(lim.get("uncached_input")), f0(lim.get("output")));
    let observed = f0(plans["morph"]["limits_observed_429"].get("total_tokens"));
    let unc = lim_unc * 60.0 * 24.0 * MONTH_DAYS;
    let out = lim_out * 60.0 * 24.0 * MONTH_DAYS;
    let total_429 = observed * 60.0 * 24.0 * MONTH_DAYS;
    json!({"uncached_input": unc, "output": out, "uncached_equivalent": unc + out, "total_tokens_429": total_429,
           "per_minute": lim, "per_minute_total_429": observed,
           "disagreement": format!("our 429 names {observed:.0} tokens/minute in total; the plan page names {lim_unc:.0} uncached input and {lim_out:.0} output per minute for DeepSeek V4.1 Flash. The plan page's pair is smaller and is the ceiling used here"),
           "source": plans["morph"]["limits_source"]})
}

/// DOCS: one OpenCode Go account's tokens/month on a model, from its monthly dollar allowance and the row's own measured mix
/// at Zen's price list: ({kind: tokens/month}, uncached_equivalent/month, total/month), or why not.
pub fn ocgo_month_ceiling(model: &Value, tokens: &Value) -> Result<(Value, f64, f64), String> {
    let model = py_str(model);
    let Some(allowance_usd) = allowance(&model) else {
        return Err(format!("{model} has no documented Go monthly allowance"));
    };
    let total = go_total_at_mix(tokens, &model, allowance_usd)?;
    let (unc, actual) = totals_of(tokens);
    if actual <= 0.0 {
        return Err("no tokens in the window".into());
    }
    let share = unc / actual;
    let month = floats(KINDS.iter().map(|k| (*k, f0(tokens.get(*k)) / actual * total)));
    Ok((month, total * share, total))
}

/// Why a measured day cannot be a sustained rate (past Morph's own per-minute limits), or None.
fn over_ceiling(tokens_day: &BTreeMap<&'static str, f64>) -> Option<String> {
    let per_min_unc = tokens_day["uncached_input"] / (24.0 * 60.0);
    let per_min_out = (tokens_day["output_non_reasoning"] + tokens_day["output_reasoning"]) / (24.0 * 60.0);
    let plans = plans();
    let lim = &plans["morph"]["limits_per_min"];
    let (lim_unc, lim_out) = (f0(lim.get("uncached_input")), f0(lim.get("output")));
    let mut over = Vec::new();
    if per_min_unc > lim_unc {
        over.push(format!("uncached input {per_min_unc:.0}/min"));
    }
    if per_min_out > lim_out {
        over.push(format!("output {per_min_out:.0}/min"));
    }
    if over.is_empty() {
        return None;
    }
    Some(format!("upper bound, not a sustained rate: this implies {}, past the plan page's {lim_unc:.0}/{lim_out:.0} per minute; the log counts every upstream POST including retries and 429s, so the estimate is bounded above by what the limits admit", over.join(" and ")))
}

// -- the conclusion -------------------------------------------------------------------------------------------------------

struct Rate {
    tokens_per_hour: BTreeMap<&'static str, f64>,
    ledger_floor_per_h: BTreeMap<&'static str, f64>,
    rows: f64,
    requests_per_h: f64,
    seats: Vec<Value>,
    unknown_seats: Vec<String>,
    window_h: Value,
    latency_ms_avg: Value,
}

fn rate_value(kinds: &BTreeMap<&'static str, f64>) -> Value { floats(KINDS.iter().map(|k| (*k, kinds[k]))) }

/// `max(...)` of JSON numbers the way Python keeps the winning object (an int stays an int).
fn max_value(values: impl IntoIterator<Item = Value>) -> Value {
    values.into_iter().fold(None::<Value>, |best, v| match &best {
        Some(b) if f0(Some(b)) >= f0(Some(&v)) => best,
        _ => Some(v),
    }).unwrap_or(Value::Null)
}

fn or_zero(v: Option<&Value>) -> Value { if truthy(v) { v.cloned().unwrap_or(Value::Null) } else { json!(0.0) } }

fn join_seats(seats: &[Value]) -> String {
    let joined = seats.iter().map(py_str).collect::<Vec<_>>().join(", ");
    if joined.is_empty() { "unrecorded".into() } else { joined }
}

/// The capacity room's per-credential token-cost conclusion, from the record the token-cost pass writes: {at, age_s, basis,
/// why, coverage, accounts, ratio}, one row per CREDENTIAL (the subscription is bought per credential).
///
/// The rate is the proxy log's requests per hour times the ledger's mean tokens per request for that seat (the ledger is a
/// SAMPLE, the log the census); a seat with log traffic and no ledger rows is UNKNOWN carrying the reason and its
/// credential's rate says `partial`; with no log rate the ledger's own rate is the rate, labelled a floor. Morph's monthly
/// number is that MEASURED rate over 30 days; an OpenCode Go account's is its DOCS allowance at the measured mix; a credential
/// with no counted rows is UNKNOWN with its reason and every number None, never 0.
pub fn conclusions(rec: &Value, now: f64) -> Value {
    let valid = rec.is_object() && fleetd_infra::json::py_eq_int(rec.get("v"), V)
        && rec.get("accounts").is_some_and(Value::is_object);
    if !valid {
        return json!({"at": null, "age_s": null, "basis": null, "why": "no token-cost measurement record (run the token-cost pass)",
                      "accounts": [], "ratio": null, "coverage": {}});
    }
    let plans = plans();
    let at = num(rec.get("at"));
    let age = at.map(|a| (now - a).max(0.0));
    let empty = json!({});
    let seat_requests = rec.get("seat_requests").filter(|s| truthy(Some(s))).unwrap_or(&empty);
    let key = |b: &Value, k: &str| b.get(k).cloned().unwrap_or(Value::Null);
    let sort_key = |v: &Value| match v {
        Value::Null => (0, String::new()),
        v => (1, py_str(v)),
    };
    // One rate per (plan, account, model), from the seats' own log rates times their own ledger means.
    type Order = (i32, String);
    type Group<'a> = (Value, Value, Value, Vec<&'a Value>);
    let mut groups: BTreeMap<(Order, Order, Order), Group<'_>> = BTreeMap::new();
    for block in rec["accounts"].as_object().into_iter().flat_map(Map::values) {
        let (plan, account, model) = (key(block, "plan"), key(block, "account"), key(block, "model"));
        groups.entry((sort_key(&plan), sort_key(&account), sort_key(&model))).or_insert_with(|| (plan, account, model, Vec::new())).3.push(block);
    }
    let mut models: Vec<(Value, Value, Value, Rate)> = Vec::new();
    for (plan, account, model, blocks) in groups.into_values() {
        let (mut per_kind, mut ledger_floor) = (zero(), zero());
        let (mut rows_total, mut rph_total, mut seats, mut unknown_seats) = (0.0, 0.0, Vec::new(), Vec::new());
        for block in &blocks {
            let seat = key(block, "seat");
            seats.push(seat.clone());
            rows_total += i0(block.get("rows"));
            let lr = block.get("rate_per_h").filter(|v| truthy(Some(v))).unwrap_or(&empty);
            for k in KINDS {
                *ledger_floor.get_mut(k).expect("every kind") += f0(lr.get(k));
            }
            let log = if truthy(Some(&seat)) { seat_requests.get(py_str(&seat)).and_then(|s| s.get("requests_per_h")).cloned() } else { None };
            let mean = block.get("tokens_per_request").filter(|v| truthy(Some(v))).unwrap_or(&empty);
            if truthy(block.get("rows")) && truthy(log.as_ref()) {
                let log = f0(log.as_ref());
                for k in KINDS {
                    *per_kind.get_mut(k).expect("every kind") += log * f0(mean.get(k));
                }
                rph_total += log;
            } else if truthy(log.as_ref()) {
                unknown_seats.push(format!("{} (log traffic, no ledger rows in the window)", py_str(&seat)));
            } else {
                for k in KINDS {
                    *per_kind.get_mut(k).expect("every kind") += f0(lr.get(k));
                }
            }
        }
        let window_h = max_value(blocks.iter().map(|b| or_zero(b.get("window").and_then(|w| w.get("hours")))));
        let latency_ms_avg = blocks.iter().find(|b| truthy(b.get("latency_ms_avg"))).map_or(Value::Null, |b| b["latency_ms_avg"].clone());
        models.push((plan, account, model, Rate { tokens_per_hour: per_kind, ledger_floor_per_h: ledger_floor, rows: rows_total,
                                                  requests_per_h: rph_total, seats, unknown_seats, window_h, latency_ms_avg }));
    }
    type Account = (Value, Value, Vec<(Value, Rate)>);
    let mut by_account: BTreeMap<(String, String), Account> = BTreeMap::new();
    for (plan, account, model, rate) in models {
        by_account.entry((py_str(&plan), py_str(&account))).or_insert_with(|| (plan, account, Vec::new())).2.push((model, rate));
    }
    let mut rows: Vec<Value> = Vec::new();
    let (mut morph_month, mut ocgo_month, mut morph_total_month, mut ocgo_total_month) = (None::<f64>, None::<f64>, None::<f64>, None::<f64>);
    let mut morph_mix: Option<Value> = None;
    for (plan, account, parts) in by_account.into_values() {
        let plan_s = py_str(&plan);
        let spec = plans.get(&plan_s).cloned().unwrap_or_else(|| json!({}));
        let label = if truthy(spec.get("label")) { spec["label"].clone() } else { plan.clone() };
        let usd_month = num(spec.get("usd_month"));
        let when: Vec<BTreeMap<&'static str, f64>> = parts.iter().map(|(_, r)| KINDS.iter().map(|k| (*k, r.tokens_per_hour[k] * 24.0)).collect()).collect();
        let tokens_day: BTreeMap<&'static str, f64> = KINDS.iter().map(|k| (*k, when.iter().fold(0.0, |s, w| s + w[k]))).collect();
        let mut unc_day = tokens_day["uncached_input"] + tokens_day["output_non_reasoning"] + tokens_day["output_reasoning"];
        let mut total_day = KINDS.iter().fold(0.0, |s, k| s + tokens_day[k]);
        let rph = parts.iter().fold(0.0, |s, (_, r)| s + r.requests_per_h);
        let unknown: Vec<String> = parts.iter().flat_map(|(_, r)| r.unknown_seats.clone()).collect();
        let rows_total = parts.iter().fold(0.0, |s, (_, r)| s + r.rows);
        let (mut parts_out, mut paid_month, mut paid_total, mut paid_spend, mut paid_why) = (Vec::<Value>::new(), 0.0, 0.0, 0.0, Vec::<String>::new());
        let mut zero_price_mix = false;
        for ((model, rate), when_m) in parts.iter().zip(&when) {
            let (_bday, btotal, bunc) = day_pair(Some(&rate_value(&rate.tokens_per_hour)));
            let tokens_m = rate_value(when_m);
            let mut detail = json!({"model": model, "rows": rate.rows as i64, "requests_per_h": rate.requests_per_h, "seats": rate.seats,
                                    "tokens_per_day_uncached_equivalent": bunc, "tokens_per_day_total": btotal, "tokens": tokens_m,
                                    "basis": null, "monthly_uncached_equivalent": null, "monthly_total": null, "why": null,
                                    "latency_ms_avg": rate.latency_ms_avg,
                                    "ledger_floor_uncached_equiv_per_day": day_pair(Some(&rate_value(&rate.ledger_floor_per_h))).2});
            let measured = if rate.requests_per_h != 0.0 { "MEASURED rate (log requests x ledger mean)" } else { "MEASURED floor (ledger tokens / elapsed hours)" };
            if rate.rows == 0.0 {
                detail["why"] = "no counted ledger rows for this seat in the window".into();
            } else if plan_s == "zai" {
                let credits = zai_credits(&py_str(model), &tokens_m);
                detail["basis"] = measured.into();
                detail["monthly_uncached_equivalent"] = fv(bunc * MONTH_DAYS);
                detail["monthly_total"] = fv(btotal * MONTH_DAYS);
                detail["credits_per_day"] = opt(credits);
                if credits.is_none() {
                    detail["why"] = format!("no credit multiplier for {} on the Z.ai plan page", py_str(model)).into();
                }
            } else if plan_s == "morph" {
                detail["basis"] = measured.into();
                detail["monthly_uncached_equivalent"] = fv(bunc * MONTH_DAYS);
                detail["monthly_total"] = fv(btotal * MONTH_DAYS);
            } else {
                match ocgo_month_ceiling(model, &tokens_m) {
                    Err(why) => {
                        zero_price_mix |= why == GO_ZERO_MIX_WHY;
                        detail["why"] = why.clone().into();
                        paid_why.push(why);
                    }
                    Ok((_tokens, unc_month, tot_month)) => {
                        detail["basis"] = "DOCS allowance".into();
                        detail["monthly_uncached_equivalent"] = fv(unc_month);
                        detail["monthly_total"] = fv(tot_month);
                        paid_month += unc_month;
                        paid_total += tot_month;
                        if let Ok(spend) = spend_per_month(&json!({"plan": plan, "model": model, "tokens": tokens_m})) {
                            paid_spend += spend;
                        }
                    }
                }
            }
            parts_out.push(detail);
        }
        let mut seats: Vec<Value> = parts.iter().flat_map(|(_, r)| r.seats.clone()).collect();
        seats.sort_by_key(|s| sort_key(s));
        seats.dedup();
        let floor_unc = parts.iter().fold(0.0, |s, (_, r)| s + day_pair(Some(&rate_value(&r.ledger_floor_per_h))).2);
        let floor_total = parts.iter().fold(0.0, |s, (_, r)| s + day_pair(Some(&rate_value(&r.ledger_floor_per_h))).1);
        let mut base = json!({"account": account, "plan": plan, "plan_label": label, "plan_usd_month": opt(usd_month), "rows": rows_total as i64,
                              "requests_per_h": rph, "window_h": max_value(parts.iter().map(|(_, r)| or_zero(Some(&r.window_h)))),
                              "models": parts_out, "seats": seats, "tokens_hour": rate_value(&tokens_day),
                              "tokens_per_day": {"uncached_input": tokens_day["uncached_input"], "cached_input": tokens_day["cached_input"],
                                                 "output": tokens_day["output_non_reasoning"] + tokens_day["output_reasoning"],
                                                 "uncached_equivalent": unc_day, "total_actual": total_day},
                              "ledger_floor_per_day": {"uncached_equivalent": floor_unc, "total_actual": floor_total}});
        let set = |row: &mut Value, pairs: Vec<(&str, Value)>| {
            for (k, v) in pairs {
                row[k] = v;
            }
        };
        if rows_total == 0.0 {
            let seats = base["seats"].as_array().cloned().unwrap_or_default();
            let why = format!("no counted ledger rows for this credential (seat{}: {})", if seats.len() != 1 { "s" } else { "" }, join_seats(&seats));
            set(&mut base, vec![("state", "UNKNOWN".into()), ("basis", Value::Null), ("tokens_month_uncached_equivalent", Value::Null),
                                ("tokens_per_dollar_month", Value::Null), ("why", why.into()), ("note", Value::Null)]);
            rows.push(base);
            continue;
        }
        let partial = (!unknown.is_empty()).then(|| format!("rate is partial: {}", unknown.join("; ")));
        if plan_s == "morph" {
            let month = unc_day * MONTH_DAYS;
            let flash = base["models"].as_array().and_then(|ps| ps.iter().find(|p| p["model"] == "deepseek-v4.1-flash").or_else(|| ps.first())).cloned().unwrap_or(Value::Null);
            let ceiling = morph_latency_ceiling(&json!({"rows": flash["rows"], "latency_ms_avg": flash["latency_ms_avg"], "tokens": flash["tokens"]})).ok();
            let over = over_ceiling(&tokens_day);
            if over.is_some() {
                base["tokens_per_day"] = json!({"uncached_input": floor_unc, "cached_input": null, "output": null,
                                                "uncached_equivalent": floor_unc, "total_actual": floor_total});
                base["upper_bound_per_day"] = json!({"uncached_equivalent": unc_day, "total_actual": total_day});
                (unc_day, total_day) = (floor_unc, floor_total);
            }
            let _ = unc_day;
            let basis = if over.is_some() || rph == 0.0 { "MEASURED floor (ledger tokens / elapsed hours)" } else { "MEASURED rate (log requests x ledger mean)" };
            let note = format!("flat ${}, no token meter; monthly is the measured rate over {} days; cached input is free of the limits and counted in total_actual, not in uncached_equivalent; {}",
                               g(usd_month.unwrap_or(0.0)), g(MONTH_DAYS), semantics_of(&plan_s));
            set(&mut base, vec![("state", "MEASURED".into()), ("basis", basis.into()), ("why", partial.clone().or(over).map_or(Value::Null, Value::from)),
                                ("tokens_month_uncached_equivalent", fv(month)),
                                ("tokens_per_dollar_month", usd_month.filter(|u| *u != 0.0).map_or(Value::Null, |u| fv(month / u))),
                                ("docs_ceiling", morph_rate_ceiling()), ("latency_ceiling", ceiling.unwrap_or(Value::Null)),
                                ("tokens_month_total", fv(total_day * MONTH_DAYS)), ("note", note.into())]);
            rows.push(base);
            (morph_month, morph_total_month) = (Some(month), Some(total_day * MONTH_DAYS));
            morph_mix = Some(flash["tokens"].clone()).filter(|t| truthy(Some(t)));
            continue;
        }
        if plan_s == "zai" {
            let credits: Vec<Option<f64>> = base["models"].as_array().into_iter().flatten().map(|p| num(p.get("credits_per_day"))).collect();
            let per_day = if credits.iter().any(Option::is_none) { None } else { Some(credits.iter().flatten().fold(0.0, |s, c| s + c)) };
            let windows = spec["windows_credits"].clone();
            let note = format!("credits windows 5h={}, week={} (Max); credits/day at the peak rate (off-peak counts half); the live headroom is the vendor meter's `zai pool`; {}; {}",
                               g(f0(windows.get("5h"))), g(f0(windows.get("week"))), py_str(&spec["hard_reserve"]), semantics_of(&plan_s));
            set(&mut base, vec![("state", "MEASURED".into()), ("basis", "MEASURED rate, credits by the plan page's multipliers".into()),
                                ("why", partial.map_or(Value::Null, Value::from)), ("tokens_month_uncached_equivalent", fv(unc_day * MONTH_DAYS)),
                                ("tokens_month_total", fv(total_day * MONTH_DAYS)), ("tokens_per_dollar_month", Value::Null),
                                ("credits_per_day", opt(per_day)), ("windows_credits", windows), ("note", note.into())]);
            rows.push(base);
            continue;
        }
        base["allowance_usd_month"] = spec.get("allowance_usd_month").cloned().unwrap_or(Value::Null);
        base["windows"] = spec.get("windows").filter(|w| truthy(Some(w))).cloned().unwrap_or_else(|| json!({}));
        if zero_price_mix {
            let why = partial.map_or_else(|| GO_ZERO_MIX_WHY.to_owned(), |p| format!("{GO_ZERO_MIX_WHY}; {p}"));
            set(&mut base, vec![("state", "UNKNOWN".into()), ("basis", Value::Null), ("why", why.into()),
                                ("tokens_month_uncached_equivalent", Value::Null), ("tokens_month_total", Value::Null),
                                ("tokens_per_dollar_month", Value::Null), ("measured_usd_month", Value::Null), ("note", Value::Null)]);
            rows.push(base);
            continue;
        }
        let why = partial.or_else(|| (paid_month == 0.0).then(|| format!(
            "only free-model traffic in this window ({}); the Go monthly allowance is spent by its paid models",
            if paid_why.is_empty() { "none".to_owned() } else { paid_why.join("; ") })));
        let note = format!("DOCS: ${}/month buys each paid model's monthly dollar allowance at 5h=20%, week=50%, month=100%; the token count is that allowance at this credential's measured mix, not an observed wall; {}",
                           g(usd_month.unwrap_or(0.0)), semantics_of(&plan_s));
        let nonzero = |x: f64| if x != 0.0 { fv(x) } else { Value::Null };
        set(&mut base, vec![("state", "MEASURED".into()), ("basis", if paid_month != 0.0 { "DOCS allowance".into() } else { Value::Null }),
                            ("why", why.map_or(Value::Null, Value::from)), ("tokens_month_uncached_equivalent", nonzero(paid_month)),
                            ("tokens_month_total", nonzero(paid_total)),
                            ("tokens_per_dollar_month", match usd_month { Some(u) if paid_month != 0.0 && u != 0.0 => fv(paid_month / u), _ => Value::Null }),
                            ("measured_usd_month", nonzero(paid_spend)), ("note", note.into())]);
        rows.push(base);
        if paid_month != 0.0 && ocgo_month.is_none() {
            (ocgo_month, ocgo_total_month) = (Some(paid_month), Some(paid_total));
        }
    }
    // A credential the fleet holds but the ledger has no row for is UNKNOWN with its reason, never absent and never 0.
    let seen: Vec<Value> = rows.iter().map(|r| r["account"].clone()).collect();
    let credentials = rec.get("credentials").and_then(Value::as_object).cloned().unwrap_or_default();
    for (account, info) in &credentials {
        if seen.contains(&Value::String(account.clone())) {
            continue;
        }
        let plan = info.get("plan").cloned().unwrap_or(Value::Null);
        let spec = plans.get(py_str(&plan)).filter(|_| !plan.is_null()).cloned().unwrap_or_else(|| json!({}));
        let seats: Vec<Value> = info.get("seats").filter(|s| truthy(Some(s))).and_then(Value::as_array).cloned().unwrap_or_default();
        rows.push(json!({"account": account, "plan": plan, "plan_label": if truthy(spec.get("label")) { spec["label"].clone() } else { plan.clone() },
                         "plan_usd_month": spec.get("usd_month").cloned().unwrap_or(Value::Null), "rows": 0, "requests_per_h": null, "window_h": null,
                         "models": [], "seats": seats, "tokens": counts(&zero()), "tokens_per_day": null, "state": "UNKNOWN", "basis": null,
                         "tokens_month_uncached_equivalent": null, "tokens_per_dollar_month": null,
                         "why": format!("no request rows in the ledger for this credential (seat{}: {})", if seats.len() != 1 { "s" } else { "" }, join_seats(&seats)),
                         "note": null}));
    }
    let mut ratio = Value::Null;
    if let (Some(morph), Some(ocgo)) = (morph_month.filter(|m| *m != 0.0), ocgo_month) {
        let at_mix = morph_mix.as_ref().and_then(|mix| ocgo_at_mix(mix, "deepseek-v4.1-flash", None).ok()).map(|(_total, unc)| unc);
        let ocgo_total = ocgo_total_month.unwrap_or(0.0);
        ratio = json!({"ocgo_accounts_per_morph": morph / ocgo, "morph_month": morph, "ocgo_month": ocgo,
                       "ocgo_month_at_morph_mix": opt(at_mix),
                       "ocgo_accounts_per_morph_at_morph_mix": at_mix.filter(|a| *a != 0.0).map_or(Value::Null, |a| fv(morph / a)),
                       "ocgo_accounts_per_morph_total_tokens": if ocgo_total != 0.0 { fv(morph_total_month.unwrap_or(0.0) / ocgo_total) } else { Value::Null },
                       "morph_month_total": opt(morph_total_month), "ocgo_month_total": opt(ocgo_total_month),
                       "basis": format!("Morph MEASURED rate (log requests x ledger mean tokens/request) over {} days vs OC Go DOCS allowance at the measured mix; the headline ratio is in uncached-equivalent tokens (uncached input + output); the second is in all tokens, cache reads included", g(MONTH_DAYS))});
    }
    let coverage: Map<String, Value> = seat_requests.as_object().into_iter().flatten()
        .map(|(seat, v)| (seat.clone(), v.get("coverage").cloned().unwrap_or(Value::Null))).collect();
    let unread = rec.get("unread").filter(|u| u.is_object()).cloned().unwrap_or_else(|| json!({
        "counted": rec.get("request_rows_counted").cloned().unwrap_or(Value::Null),
        "unread": rec.get("request_rows_unread").cloned().unwrap_or(Value::Null),
        "unread_tokens": rec.get("unread_tokens").cloned().unwrap_or(Value::Null),
    }));
    let share = unread_share(unread.get("counted").and_then(Value::as_i64).unwrap_or(0), unread.get("unread").and_then(Value::as_i64).unwrap_or(0));
    json!({"at": opt(at), "age_s": opt(age), "basis": "MEASURED rate (Morph) + DOCS allowance (OC Go)", "why": null,
           "accounts": rows, "ratio": ratio, "coverage": coverage, "unread": unread, "unread_share": share})
}

/// `tokencost.record_max_age_s` from `setting`, else the shipped default `MAX_AGE_S`: never unbounded.
/// Values outside the catalog's integer bounds `[60, 2592000]` fall back to `MAX_AGE_S`.
pub fn max_age_s(setting: Option<Setting<'_>>) -> f64 {
    setting.and_then(|s| s(RECORD_MAX_AGE_KEY)).as_ref().and_then(Value::as_f64)
        .filter(|v| v.is_finite() && v.fract() == 0.0 && (MAX_AGE_MIN_S..=MAX_AGE_MAX_S).contains(v)).unwrap_or(MAX_AGE_S)
}

/// `reading` as it is while its record is within `bound` seconds old; past it, UNKNOWN keeping only its age (gen3
/// `tokencost.stale`, `cli_capacity_tokens.rs::stale_py`). A non-finite or negative bound falls back to `MAX_AGE_S`.
pub fn stale(reading: Value, bound: f64) -> Value {
    let bound = if bound.is_finite() && bound >= 0.0 { bound } else { MAX_AGE_S };
    let Some(age) = num(reading.get("age_s")).filter(|a| *a > bound) else { return reading };
    let why = format!("token-cost record is stale: measured {}s ago, past tokencost.record_max_age_s ({}s); nothing writes it now (its staging pass was retired), so its numbers are not a reading", age as i64, bound as i64);
    json!({"at": reading.get("at").cloned().unwrap_or(Value::Null), "age_s": fv(age), "basis": null, "accounts": [], "ratio": null, "coverage": {}, "why": why})
}

/// The conclusion from the small record under the state root's .state, held to `max_bytes` and bounded in age by
/// `tokencost.record_max_age_s` from `setting` (else `MAX_AGE_S`: never unbounded).
pub fn read_with(root: &Path, now: f64, max_bytes: u64, setting: Option<Setting<'_>>) -> Value {
    let unread = |kind: &str| json!({"at": null, "age_s": null, "basis": null, "accounts": [], "ratio": null, "why": format!("token-cost record unread ({kind})")});
    let bytes = match fleetd_infra::fs::read_no_follow(&record_path(root), max_bytes, false) {
        Ok((b, _)) => b,
        Err(e) => return unread(match e.kind() {
            std::io::ErrorKind::NotFound => "FileNotFoundError",
            std::io::ErrorKind::PermissionDenied => "PermissionError",
            std::io::ErrorKind::IsADirectory | std::io::ErrorKind::InvalidInput => "IsADirectoryError",
            _ => "OSError",
        }),
    };
    match std::str::from_utf8(&bytes) {
        Err(_) => unread("UnicodeDecodeError"),
        Ok(text) => match serde_json::from_str::<Value>(text) {
            Ok(rec) => stale(conclusions(&rec, now), max_age_s(setting)),
            Err(_) => unread("JSONDecodeError"),
        },
    }
}

/// Read the token-cost record from a home descriptor whose `global_dir` must be a path (gen3 4cf1a9cfd1bd): refuses a
/// non-path `global_dir` loudly instead of opening a bogus relative path.
pub fn read_home(home: &Value, now: f64, max_bytes: u64, setting: Option<Setting<'_>>) -> Value {
    let unread = |why: String| json!({"at": null, "age_s": null, "basis": null, "accounts": [], "ratio": null,
                                      "why": format!("token-cost reader unread (TypeError: {why})")});
    if let Err(why) = record_path_for(home).and_then(|_| ledger_path_for(home)) { return unread(why); }
    read_with(&global_dir(home).expect("validated"), now, max_bytes, setting)
}

/// The conclusion from the small record under the state root's .state: one file, no fold (the capacity reader's cost rule).
/// Read through the base crate's no-follow open, held to `max_bytes` (the caller's bound; gen3's open had none), and
/// bounded in age by `tokencost.record_max_age_s` from `<root>/settings.json` (else `MAX_AGE_S`: never unbounded).
pub fn read(root: &Path, now: f64, max_bytes: u64) -> Value {
    match Settings::load(root) {
        Ok(s) => read_with(root, now, max_bytes, Some(&s.effective_at(now))),
        Err(_) => read_with(root, now, max_bytes, None),
    }
}

/// One short clause for the capacity line, or None when there is no ratio to say.
pub fn token_text(reading: &Value) -> Option<String> {
    let r = reading.get("ratio").filter(|r| truthy(Some(r)))?;
    Some(format!("token cost: {:.1} OC Go accounts = 1 Morph account in tokens/month (Morph MEASURED rate, OC Go DOCS allowance)",
                 f0(r.get("ocgo_accounts_per_morph"))))
}

fn usd(v: &Value) -> String {
    match num(Some(v)) {
        None if v.is_null() => "?".into(),
        Some(x) => format!("${}", g(x)),
        None => format!("${}", py_str(v)),
    }
}

/// A token count as the table prints it: 1.23B, 4.56M, 7.89k, or the plain number; UNKNOWN for none.
pub fn count(v: Option<f64>) -> String {
    let Some(v) = v else { return "UNKNOWN".into() };
    for (unit, div) in [("B", 1e9), ("M", 1e6), ("k", 1e3)] {
        if v.abs() >= div {
            return format!("{:.2}{unit}", v / div);
        }
    }
    format!("{v:.0}")
}

/// The compact markdown table the owner asked to see: account, plan $/mo, MEASURED tokens/day, tokens/month per dollar, the
/// MEASURED-or-DOCS marker, and the OC-Go-accounts-per-Morph ratio as its last line.
pub fn table(reading: &Value) -> String {
    let mut lines = vec![
        "| account | plan | $/mo | tokens/day MEASURED (uncached-eq) | total tokens/day (incl. cache) | tokens/month per $ (uncached-eq) | basis |".to_owned(),
        "|---|---|---|---|---|---|---|".to_owned(),
    ];
    let text = |r: &Value, k: &str| r.get(k).map(py_str).unwrap_or_else(|| "None".into());
    for r in reading.get("accounts").and_then(Value::as_array).into_iter().flatten() {
        let models = r.get("models").and_then(Value::as_array).map(|ms| ms.iter().map(|m| text(m, "model")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let models = if models.is_empty() { "?".to_owned() } else { models };
        let capacity_unknown = r.get("state").and_then(Value::as_str) != Some("MEASURED");
        if capacity_unknown && i0(r.get("rows")) == 0.0 {
            lines.push(format!("| {} ({models}) | {} | {} | UNKNOWN | UNKNOWN | UNKNOWN | UNKNOWN — {} |",
                               text(r, "account"), text(r, "plan_label"), usd(r.get("plan_usd_month").unwrap_or(&Value::Null)), text(r, "why")));
            continue;
        }
        let day = r.get("tokens_per_day").cloned().unwrap_or_else(|| json!({}));
        let per_dollar = r.get("tokens_per_dollar_month");
        let basis = if truthy(r.get("basis")) { text(r, "basis") } else { format!("UNKNOWN — {}", text(r, "why")) };
        lines.push(format!("| {} ({models}) | {} | {} | {} | {} | {} | {basis} |",
                           text(r, "account"), text(r, "plan_label"), usd(r.get("plan_usd_month").unwrap_or(&Value::Null)),
                           count(num(day.get("uncached_equivalent"))), count(num(day.get("total_actual"))),
                           if capacity_unknown || truthy(per_dollar) { count(num(per_dollar)) } else { "—".into() }));
    }
    if let Some(r) = reading.get("ratio").filter(|r| truthy(Some(r))) {
        lines.push(String::new());
        let at_mix = num(r.get("ocgo_accounts_per_morph_at_morph_mix")).filter(|x| *x != 0.0)
            .map_or(String::new(), |x| format!("; **{x:.0}** if the OC Go allowance were spent on Morph's own cache mix"));
        lines.push(format!("**{:.1} OpenCode Go accounts = 1 Morph account** in uncached-equivalent tokens/month — Morph {:.2}B vs OC Go {:.2}B per account; in all tokens (cache reads included) **{:.1} OC Go accounts = 1 Morph** (Morph {:.2}B vs OC Go {:.2}B){at_mix}.",
                           f0(r.get("ocgo_accounts_per_morph")), f0(r.get("morph_month")) / 1e9, f0(r.get("ocgo_month")) / 1e9,
                           f0(r.get("ocgo_accounts_per_morph_total_tokens")), f0(r.get("morph_month_total")) / 1e9, f0(r.get("ocgo_month_total")) / 1e9));
    } else if truthy(reading.get("why")) {
        lines.push(String::new());
        lines.push(format!("no ratio: {}", py_str(&reading["why"])));
    }
    if let Some(share) = reading.get("unread_share").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let u = reading.get("unread").cloned().unwrap_or_else(|| json!({}));
        lines.push(String::new());
        lines.push(format!("UNREAD: {share} ({} unclassified tokens); every figure above is the {} rows that folded, not the fleet's traffic",
                           count(Some(f0(u.get("unread_tokens")))), count(Some(f0(u.get("counted"))))));
    }
    lines.join("\n")
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    /// tokencost.py: `ev.get("v") != 1` and `rec.get("v") != V`, Python's equality, so 1.0 and true are version 1.
    #[test]
    fn rows_and_records_whose_version_is_a_float_one_or_true_are_read() {
        for v in [json!(1), json!(1.0), json!(true)] {
            let (_, why) = row_state(&json!({"kind": "request", "v": v}));
            assert!(!why.unwrap_or_default().starts_with("ledger row version"), "v {v}");
            let got = conclusions(&json!({"v": v, "accounts": {}}), 1000.0);
            assert_ne!(got["why"], "no token-cost measurement record (run the token-cost pass)", "v {v}");
        }
        let (_, why) = row_state(&json!({"kind": "request", "v": "1"}));
        assert!(why.unwrap_or_default().starts_with("ledger row version"));
    }
}
