//! The key budgets `fleet capacity board` prints above its seat rows (gen3 fleetd/proxy429.py `budget`, `pool_line`,
//! `axes_line`; fleetd/capboard.py `_budget`, `_axes`, `budget_lines`; the Rust twin's cli_capacity_board.rs
//! `read_budgets`): one block per upstream CREDENTIAL and model, every seat and proxy that spends it summed inside it.
//!
//! THE CLASS (gen3 11-16): several seats share ONE key while each is its own row, so a shared key being refused read as
//! `0 / N` on every seat and no line summed them. The budget is the key (its `sha256[:8]`, the `cred:` spelling the
//! proxy-usage ledger carries; a key is never printed) AND the upstream model (a model with its own limit on the same key is
//! a different budget). Inside it, one row per PROXY: seats on one proxy share one row, never divided by a guess. Live
//! 12-11 19:34Z gen5 printed "key budgets UNKNOWN: the key budget reader is not built in gen5 yet".
//!
//! THE COUNTS are gen5's one reading of the proxy-usage ledger (crate::proxy429 `read_many`: requests and the 429s that
//! reached the seat over `proxy429.window_min`), never a second reader of the proxy logs: the upstream retries, local
//! cooldowns and limiter holds gen3 counted from the logs are the key 429 alarm's (crate::key429), not repeated here.
//! THE AXES (gen3 `_axes`, owner 11-16 20:05Z: "all of the stress on each apikey's model") are the board's own minutes
//! fold (crate::usagefold `fold_minutes`): uncached input and output tokens per minute on the key and model, the peak and
//! the mean over `proxyusage.axes_window_min` whole minutes ending where the meter last read every proxy of the key, each
//! against its provider card's `limits.per_minute`.
//!
//! UNKNOWN, NEVER 0: a proxy whose reading did not read is UNKNOWN naming why and left out of the totals (the pool says how
//! many of its proxies read); a seat whose credential or model cannot be read is named under `unattributed`, never summed
//! and never dropped; a meter older than `proxyusage.axes_max_age_s` or a card with no limit for the model is UNKNOWN on
//! that axis. A board with no keyed proxy among its seats says so in one line (gen3 printed nothing).
//!
//! WHERE A SEAT'S PROXY IS: the meter's one rule without its port probe (crate::key429 `sidecar_directory` asks the port;
//! the board does not open a socket per seat): the record's `proxy_dir`, else its folder, holding a config.yaml, when the
//! record names a proxy harness or a `proxy_dir`, or the ledger read the seat's requests in the window.

use crate::key429::{self, proxylog};
use crate::settings::Settings;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The two labels a key's block carries, so a seat never reads the key's aggregate as its own width (gen3 11-20).
pub const SEAT_LABEL: &str = "this seat's own line, the one it reads for its own width";
pub const KEY_LABEL: &str = "AGGREGATE of every seat and project on this key, not one seat's width";

/// The budgets over the board's seats (`(seat, record)`), read at `now`; `fold` is the board's minutes fold, None when the
/// ledger is not there.
pub fn read(root: &Path, s: &Settings, seats: &[(String, Option<Value>)], fold: Option<&Value>, now: f64) -> Value {
    let window_min = s.number("proxy429.window_min").filter(|n| *n >= 1.0 && n.fract() == 0.0)
        .map_or(crate::proxy429::DEFAULT_WINDOW_MIN, |n| n as i64);
    let seats_root = s.path(root, "planner.seats_dir");
    let names: Vec<String> = seats.iter().map(|(n, _)| n.clone()).collect();
    let counts = crate::proxy429::read_many(root, &names, now, window_min);
    let mut unattributed: Vec<Value> = Vec::new();
    // (credentials, upstream model) -> proxy folder -> its seats.
    let mut grouped: BTreeMap<(Vec<String>, String), BTreeMap<String, Vec<String>>> = BTreeMap::new();
    let mut providers: BTreeMap<String, String> = BTreeMap::new();
    static NULL: Value = Value::Null;
    for (seat, rec) in seats {
        let rec = rec.as_ref().unwrap_or(&NULL);
        let said = |k: &str| rec[k].as_str().filter(|v| !v.trim().is_empty());
        let harness = said("harness");
        let spends = counts.get(seat).is_some_and(|c| c["requests"].as_i64().is_some_and(|n| n > 0));
        let Some(proxy) = proxy_folder(rec, seat, &seats_root, spends) else {
            if harness.is_some_and(|h| h != key429::PROXY_HARNESS) {
                continue; // no sidecar and a harness that runs no proxy: it spends no key here, not an omission
            }
            unattributed.push(json!({"seat": seat, "why": "no proxy folder is named for this seat"}));
            continue;
        };
        let config = proxy.join(proxylog::KEY_FILE);
        let (ids, kind, why) = proxylog::credential_ids(&config);
        if kind == "none" {
            continue; // an OAuth proxy: a different credential kind, not a key budget and not an omission
        }
        if ids.is_empty() {
            unattributed.push(json!({"seat": seat, "why": why.unwrap_or_else(|| format!("config {} did not read", config.display()))}));
            continue;
        }
        let Some(model) = said("upstream_model") else {
            unattributed.push(json!({"seat": seat, "why": "its record names no upstream_model, so the model's own limit on this key is \
unknown and its refusal is not provably this pool's"}));
            continue;
        };
        if let Some(p) = said("provider") {
            providers.insert(seat.clone(), p.to_owned());
        }
        grouped.entry((ids, model.to_owned())).or_default().entry(proxy.to_string_lossy().into_owned()).or_default().push(seat.clone());
    }
    let pools: Vec<Value> = grouped.into_iter().map(|((creds, model), proxies)| {
        let entries: Vec<Value> = proxies.into_iter().map(|(proxy, mut group)| {
            group.sort();
            entry(&proxy, &group, &counts)
        }).collect();
        let read = entries.iter().filter(|e| e["state"] == "measured").count();
        let totals = (read > 0).then(|| {
            let sum = |k: &str| entries.iter().filter(|e| e["state"] == "measured").filter_map(|e| e[k].as_i64()).sum::<i64>();
            json!({"requests": sum("requests"), "reached": sum("reached")})
        });
        let mut all: Vec<String> = entries.iter().flat_map(|e| e["seats"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned)).collect();
        all.sort();
        let named: BTreeSet<&str> = all.iter().filter_map(|x| providers.get(x).map(String::as_str)).collect();
        let provider = (named.len() == 1).then(|| named.iter().next().copied()).flatten();
        let axes = axes(root, s, fold, &creds, &model, &entries, provider, now);
        json!({"credentials": creds, "upstream_model": model, "seats": all, "proxies": entries, "totals": totals,
               "read": read, "of": entries.len(), "axes": axes})
    }).collect();
    json!({"window_min": window_min, "pools": pools, "unattributed": unattributed, "why": null,
           "source": format!("{} over proxy429.window_min, the minutes fold over proxyusage.axes_window_min", crate::proxy429::LEDGER)})
}

/// The folder a seat's proxy runs in, or None (see the module doc).
fn proxy_folder(rec: &Value, seat: &str, seats_root: &Path, spends: bool) -> Option<PathBuf> {
    let named = rec["proxy_dir"].as_str().filter(|d| !d.trim().is_empty());
    let dir = match named {
        Some(d) => proxylog::expand(d),
        None => key429::seat_folder(rec, seat, seats_root)?,
    };
    let needs = rec["harness"].as_str() == Some(key429::PROXY_HARNESS) || named.is_some() || spends;
    (needs && dir.join(proxylog::KEY_FILE).is_file()).then_some(dir)
}

/// One proxy's row in its key: its seats' ledger readings summed, UNKNOWN when any of them did not read.
fn entry(proxy: &str, seats: &[String], counts: &BTreeMap<String, Value>) -> Value {
    let readings: Vec<&Value> = seats.iter().filter_map(|x| counts.get(x)).collect();
    let unread: Vec<String> = seats.iter().zip(&readings).filter(|(_, r)| !matches!(r["state"].as_str(), Some("measured" | "no_traffic")))
        .map(|(x, r)| format!("{x}: {}", r["why"].as_str().unwrap_or("no reading"))).collect();
    let mut out = json!({"proxy": proxy, "seats": seats, "shared": seats.len() > 1, "state": "UNKNOWN", "requests": null,
                         "reached": null, "why": null});
    if !unread.is_empty() || readings.len() != seats.len() {
        out["why"] = json!(if unread.is_empty() { "no reading".to_owned() } else { unread.join("; ") });
        return out;
    }
    let sum = |k: &str| readings.iter().filter_map(|r| r[k].as_i64()).sum::<i64>();
    out["state"] = json!("measured");
    out["requests"] = json!(sum("requests"));
    out["reached"] = json!(sum("reached"));
    out
}

/// gen3 capboard `_axes`: the key and model's uncached input and output tokens per minute, peak and mean over the window
/// ending where the meter last read every proxy of the key in full, against the provider card's limits.
#[allow(clippy::too_many_arguments)]
fn axes(root: &Path, s: &Settings, fold: Option<&Value>, creds: &[String], model: &str, entries: &[Value], provider: Option<&str>,
        now: f64) -> Value {
    let window = s.number("proxyusage.axes_window_min").unwrap_or(15.0).max(1.0) as i64;
    let max_age = s.number("proxyusage.axes_max_age_s").unwrap_or(2100.0);
    let unknown = |why: String| json!({"state": "UNKNOWN", "why": why, "window_min": window});
    let Some(fold) = fold else { return unknown(format!("the minutes fold did not read ({} is not there)", crate::proxy429::LEDGER)) };
    let read_at = |seat: &str| fold["read_at"][seat].as_f64();
    let reads: Vec<(Option<f64>, String)> = entries.iter().map(|e| {
        let seats: Vec<&str> = e["seats"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        (seats.iter().filter_map(|x| read_at(x)).reduce(f64::max), seats.join(" + "))
    }).collect();
    let unread: Vec<&str> = reads.iter().filter(|(at, _)| at.is_none()).map(|(_, who)| who.as_str()).collect();
    if !unread.is_empty() {
        return unknown(format!("the meter has no full read of {}'s proxy in the minutes fold", unread.join("; ")));
    }
    let through = reads.iter().filter_map(|(at, _)| *at).fold(f64::INFINITY, f64::min);
    if now - through > max_age {
        return unknown(format!("the meter's last full read of this key is {}s old (proxyusage.axes_max_age_s {}s): the ledger is not \
advancing", (now - through) as i64, max_age as i64));
    }
    let want: BTreeSet<String> = creds.iter().map(|c| format!("cred:{}", c.to_lowercase())).collect();
    let last = ((through / 60.0).floor() as i64) * 60 - 60;
    let (mut per, mut requests) = (Vec::new(), 0i64);
    for i in 0..window {
        let (mut u, mut o) = (0.0, 0.0);
        for (key, cell) in fold["minutes"][(last - 60 * i).to_string()].as_object().into_iter().flatten() {
            let Some((acct, m)) = key.split_once('/') else { continue };
            if want.contains(acct) && m == model {
                u += cell[0].as_f64().unwrap_or(0.0);
                o += cell[1].as_f64().unwrap_or(0.0);
                requests += cell[2].as_i64().unwrap_or(0);
            }
        }
        per.push((u, o));
    }
    let card = match provider {
        Some(p) if !p.contains('/') && !p.starts_with('.') => root.join("providers").join(p).join("config.json"),
        _ => root.join(s.text("planpace.limits_file").replace("{global}", &root.to_string_lossy())),
    };
    let max_bytes = s.number("planpace.record_max_bytes").unwrap_or(1_048_576.0).max(0.0) as u64;
    let (family, limits, limits_why) = match crate::pace::card_axes(&card, max_bytes) {
        Ok(Some((known, limits))) => {
            let family = crate::pace::family_of(model, &known);
            let got = limits.get(&family).copied().unwrap_or((None, None));
            (family, got, None)
        }
        Ok(None) => (model.to_owned(), (None, None), Some(format!("no provider card at {}", card.display()))),
        Err(why) => (model.to_owned(), (None, None), Some(why)),
    };
    let rel = card.strip_prefix(root).unwrap_or(&card).to_string_lossy().into_owned();
    let label = format!("{rel} limits.per_minute.{family}");
    let stat = |pick: fn(&(f64, f64)) -> f64, limit: Option<f64>| {
        let peak = per.iter().map(pick).reduce(f64::max);
        let mean = (!per.is_empty()).then(|| per.iter().map(pick).sum::<f64>() / per.len() as f64);
        json!({"peak": peak, "mean": mean, "limit": limit, "peak_share": limit.zip(peak).map(|(l, p)| p / l),
               "mean_share": limit.zip(mean).map(|(l, m)| m / l)})
    };
    let missing: Vec<&str> = [("uncached_input", limits.0), ("output", limits.1)].iter().filter(|(_, l)| l.is_none()).map(|(n, _)| *n).collect();
    let limits_why = limits_why.or_else(|| (!missing.is_empty()).then(|| format!("{label} states no {} limit for {family}", missing.join(" or "))));
    json!({"state": "measured", "why": null, "window_min": window, "minutes": per.len(), "through": through, "requests": requests,
           "age_s": (now - through).round() as i64, "family": family, "card": label, "limits_why": limits_why,
           "uncached_input": stat(|r| r.0, limits.0), "output": stat(|r| r.1, limits.1)})
}

fn tokens(n: Option<f64>) -> String {
    match n {
        None => "UNKNOWN".into(),
        Some(n) if n >= 1e6 => format!("{:.1}M", n / 1e6),
        Some(n) if n >= 1e3 => format!("{:.1}k", n / 1e3),
        Some(n) => format!("{}", n as i64),
    }
}

/// gen3 `axes_line`.
fn axes_line(a: &Value) -> String {
    if a["state"] != "measured" {
        return format!("    tokens on the provider's limit axes: UNKNOWN ({})", a["why"].as_str().unwrap_or("not read"));
    }
    let parts: Vec<String> = [("uncached_input", "uncached input"), ("output", "output")].iter().map(|(axis, label)| {
        let got = &a[*axis];
        match got["limit"].as_f64() {
            Some(limit) => format!("{label} used {}/min peak, {}/min mean, of {}/min ({:.0}% peak, {:.0}% mean)", tokens(got["peak"].as_f64()),
                                   tokens(got["mean"].as_f64()), tokens(Some(limit)), 100.0 * got["peak_share"].as_f64().unwrap_or(0.0),
                                   100.0 * got["mean_share"].as_f64().unwrap_or(0.0)),
            None => format!("{label} used {}/min peak, {}/min mean, of UNKNOWN ({})", tokens(got["peak"].as_f64()), tokens(got["mean"].as_f64()),
                            a["limits_why"].as_str().unwrap_or("no limit stated")),
        }
    }).collect();
    format!("    tokens, {} whole min to the meter's read {}s ago ({} requests; limits {}): {}", a["minutes"], a["age_s"], a["requests"],
            a["card"].as_str().unwrap_or("?"), parts.join("; "))
}

/// gen3 capboard `budget_lines` over proxy429 `pool_line`: each seat's own line first, then the key's AGGREGATE, then its
/// token axes; an unattributed seat by name; and one line when the board's seats hold no keyed proxy.
pub fn lines(b: &Value) -> Vec<String> {
    if let Some(why) = b["why"].as_str() {
        return vec![format!("  key budgets UNKNOWN: {why}")];
    }
    let window = b["window_min"].as_i64().unwrap_or(crate::proxy429::DEFAULT_WINDOW_MIN);
    let mut out = Vec::new();
    for pool in b["pools"].as_array().into_iter().flatten() {
        let creds: Vec<&str> = pool["credentials"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let proxies = pool["proxies"].as_array().map(Vec::as_slice).unwrap_or_default();
        for e in proxies {
            let names: Vec<&str> = e["seats"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let names = format!("{}{}", names.join(" + "), if e["shared"] == true { " (one shared proxy, not separable)" } else { "" });
            out.push(if e["state"] == "measured" {
                format!("    seat {names}: {} requests, {} 429s reached the seat — {SEAT_LABEL}", e["requests"], e["reached"])
            } else {
                format!("    seat {names}: UNKNOWN ({}) — {SEAT_LABEL}", e["why"].as_str().unwrap_or("no reading"))
            });
        }
        let model = pool["upstream_model"].as_str().unwrap_or("?");
        let mut head = match pool["totals"].as_object() {
            Some(t) => format!("{KEY_LABEL}: key {} on {model}, last {window} min: {} requests, {} 429s reached the seat", creds.join("+"),
                               t["requests"], t["reached"]),
            None => format!("{KEY_LABEL}: key {} on {model}, last {window} min: UNKNOWN (no proxy of this key read)", creds.join("+")),
        };
        let n = pool["seats"].as_array().map_or(0, Vec::len);
        head.push_str(&format!("; {n} seat{} on {} prox{}, {} of {} read", if n == 1 { "" } else { "s" }, proxies.len(),
                               if proxies.len() == 1 { "y" } else { "ies" }, pool["read"], pool["of"]));
        out.push(format!("  pool {head}"));
        if pool["axes"].is_object() {
            out.push(axes_line(&pool["axes"]));
        }
    }
    for row in b["unattributed"].as_array().into_iter().flatten() {
        out.push(format!("  key budget UNKNOWN for {}: {}", row["seat"].as_str().unwrap_or("?"), row["why"].as_str().unwrap_or("?")));
    }
    if out.is_empty() {
        out.push("  key budgets: no keyed proxy among the board's seats (each runs an OAuth proxy, a vendor CLI or no proxy)".into());
    }
    out
}
