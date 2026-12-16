//! `fleet capacity tokens [--json]`: gen3 capboard's `_tokens` renderer over the token-cost conclusion this crate already
//! reaches (`tokencost::read`/`conclusions`/`stale`/`max_age_s`). The reader is not re-derived here: a credential with no
//! tokens in its window is UNKNOWN with its reason, a record past `tokencost.record_max_age_s` is UNKNOWN with its age and
//! never its numbers, and the ratio and `measured N ago` lines are part of the human form — all of that is `tokencost`'s.
//! This module is the verb: the guard, the `--json` byte shape (`json.dumps(reading, sort_keys=True)`), the rc, and the
//! lines gen3's client prints.

use crate::tokencost;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use serde_json::Value;

/// The bound the record is held to (gen3's open had none; the board's read keeps this convention).
const MAX_BYTES: u64 = 16 << 20;

pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    let flags = match crate::capverbs::guard("tokens", rest, &["--json"], &[]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    // gen3 `tokencost.read(home)`: the one small record under the state root's .state, bounded in age by this duty's
    // `tokencost.record_max_age_s` (not hardcoded: `read` loads it through `Settings`), UNKNOWN past that with its age.
    let reading = tokencost::read(call.state_root, call.now, MAX_BYTES);
    if flags.contains_key("--json") {
        // gen3 `json.dumps(reading, sort_keys=True, default=str)`: sorted object keys, Python's separators and spellings.
        return CliAnswer::out(rc_of(&reading), vec![fleetd_infra::pyjson::dumps_value(&reading, None, true)]);
    }
    CliAnswer::out(rc_of(&reading), lines(&reading))
}

/// `0 if reading.get("accounts") else 1`: an empty read is rc 1 with its UNKNOWN line, never a confident zero.
fn rc_of(reading: &Value) -> i32 {
    let accounts = reading["accounts"].as_array().map_or(0, Vec::len);
    if accounts == 0 { 1 } else { 0 }
}

/// The human form, line for line as `_tokens` prints it.
fn lines(reading: &Value) -> Vec<String> {
    let accounts = reading["accounts"].as_array().cloned().unwrap_or_default();
    if accounts.is_empty() {
        return vec![format!(
            "fleet capacity tokens: UNKNOWN ({}): no per-credential token cost to say",
            reading["why"].as_str().unwrap_or("no record")
        )];
    }
    let mut out = vec![
        "fleet capacity tokens — tokens/month per credential, in uncached-equivalent tokens (uncached input + output, the \
unit Morph's limits meter); cached input is beside it, free of Morph's limits and metered by OpenCode Go"
            .to_owned(),
    ];
    for r in &accounts {
        // `r.get("account")`, `plan_label`, `plan_usd_month`; a credential without a MEASURED state keeps its row as UNKNOWN.
        let head = format!(
            "  {} ({}, ${}/mo",
            s_of(&r["account"]),
            s_of(&r["plan_label"]),
            s_of(&r["plan_usd_month"])
        );
        if r["state"].as_str() != Some("MEASURED") {
            out.push(format!("{head}): UNKNOWN ({})", s_of(&r["why"])));
            continue;
        }
        // `", ".join(str(m.get("model")) for m in r.get("models") or ())`: the model names the rate was read on.
        let models: Vec<String> = r["models"].as_array().into_iter().flatten().map(|m| s_of(&m["model"])).collect();
        let day = &r["tokens_per_day"];
        // `_count(r["tokens_per_dollar_month"]) if r.get("tokens_per_dollar_month") else "UNKNOWN"`.
        let per_dollar = match r["tokens_per_dollar_month"].as_f64() {
            Some(f) if f != 0.0 => tokencost::count(Some(f)),
            _ => "UNKNOWN".to_owned(),
        };
        // `r.get("basis") or r.get("why")`.
        let basis = match r["basis"].as_str() {
            Some(b) if !b.is_empty() => b.to_owned(),
            _ => s_of(&r["why"]),
        };
        out.push(format!(
            "{head}, {}): {} uncached-eq/day, {} total/day, {per_dollar} uncached-eq tokens/month per $ [{basis}]",
            models.join(", "),
            count_v(&day["uncached_equivalent"]),
            count_v(&day["total_actual"]),
        ));
    }
    // The OC-Go-accounts-per-Morph ratio, when the record carries one.
    let ratio = &reading["ratio"];
    if ratio.is_object() {
        out.push(format!(
            "  {:.1} OC Go accounts = 1 Morph account in uncached-equivalent tokens/month (Morph {:.2}B, OC Go {:.2}B); \
{:.1} in all tokens; {:.0} at Morph's own cache mix",
            f(ratio.get("ocgo_accounts_per_morph")),
            f(ratio.get("morph_month")) / 1e9,
            f(ratio.get("ocgo_month")) / 1e9,
            f(ratio.get("ocgo_accounts_per_morph_total_tokens")),
            f(ratio.get("ocgo_accounts_per_morph_at_morph_mix")),
        ));
    }
    // `measured N ago`: seconds under an hour, hours past it.
    if let Some(age) = reading["age_s"].as_f64() {
        let ago = if age < 3600.0 { format!("{}s", age as i64) } else { format!("{}h", (age / 3600.0) as i64) };
        out.push(format!("  measured {ago} ago (the token-cost pass writes this record; the numbers are that pass's)"));
    }
    // The traffic the fold could not read, beside every figure above: a token count over an unread hole must say so,
    // never read as complete (gen3 tokencost.table's UNREAD line; the qualification task/13535 names).
    if let Some(share) = reading["unread_share"].as_str().filter(|s| !s.is_empty()) {
        let unread = &reading["unread"];
        let n = |k: &str| tokencost::count(Some(unread[k].as_f64().unwrap_or(0.0)));
        out.push(format!(
            "UNREAD: {share} ({} unclassified tokens); every figure above is the {} rows that folded, not the fleet's traffic",
            n("unread_tokens"),
            n("counted"),
        ));
    }
    out
}

fn f(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

/// `_count(v)`: `UNKNOWN` for no number, else the B/M/k form (e.g. a null `tokens_per_day` never prints a 0).
fn count_v(v: &Value) -> String {
    tokencost::count(v.as_f64())
}

/// Python's `str()` of a value as `%s` prints it: a string bare, `None` for null, a number its own spelling, a bool its
/// word. (The UNKNOWN reason and the plan labels are strings; this keeps a null plan price as `None`, as gen3 does.)
fn s_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => fleetd_infra::pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
        },
        other => fleetd_infra::pyjson::dumps_value(other, None, false),
    }
}
