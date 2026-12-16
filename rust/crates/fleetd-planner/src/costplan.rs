//! `fleet q cost-plan`: what a seat's context choices cost, computed, and the guard's back-test of that model (gen3
//! fleetd/costplan.py, read at gen3 b0f0e5a847). The price is `tokencost::price` on each request's own usage numbers; the
//! traffic is measured from the records; the plan is the exact minimum of the model over the window's own decisions.
//! Nothing is written.
//!
//! THIS PORT IS `read_proxy` AND THE BACK-TEST AROUND IT. The full plan (the asks, the batching, the cw-class range) reads
//! Claude transcripts and the plan's people inputs; this module carries the proxy-ledger half: the seat's request rows as
//! tuples, the window priced by THE price function (`tokencost::price`) and by the vendor's raw dollar columns (their
//! exact twin), the model at the window's own decisions against the window's measured cost, and the `within` verdict at
//! `BACKTEST_MARGIN`. gen3's arithmetic is ported as it stands; the model is not improved.
//!
//! THE QUALITY GATE (task/13536). gen3 `read_proxy` skipped a row on `failed` alone and read NO quality field, so a
//! request row whose input and output were zeroed while its tokens landed in `unclassified_tokens` (the proxy's
//! `quality: "inconsistent"` rows) entered the cost back-test as a real,
//! fully-billed request at zero cost: its count inflated the per-request means and its zeroed tokens deflated the cost.
//! This port classifies each row with the repo's one predicate, `tokencost::row_state` (kind/version/failed/schema/
//! quality/clock), and a row it answers `unread` for (quality != "complete") is NOT a real request: it is left out and
//! COUNTED, and the reading prints the unread share beside the back-test's actual figure with `tokencost::unread_share`
//! (never a second formatter for that sentence). Precedence (contextcost.rs:256, gen3 765d3a115df4): quality is checked
//! BEFORE failed, so a row that is both `failed: true` and not complete is counted by the failed count AND the unread
//! count, exactly as `contextcost::Fold::extract` does it; `tokencost::row_state` tests `failed` first, so this reader
//! tests quality itself before asking it. The `failed` count is read with `tokencost::truthy` (the predicate
//! `tokencost::row_state` itself tests `failed` with), as gen3's `ev.get("failed")` does, never `as_bool`: a row carrying
//! `"failed": 1` is skipped by gen3 and must be skipped here.

use crate::contextcost::py_g;
use crate::settings::Settings;
use crate::tokencost::{self, Ratios};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const HOUR: f64 = 3600.0;
/// The read stops this long past the window: the ledger's rows are a little out of clock order (gen3 read_proxy).
pub const STOP_PAST_S: f64 = 900.0;
/// A cold write: at least this share of the request's prompt written to the cache, on a prompt of at least `COLD_MIN`.
pub const COLD_SHARE: f64 = 0.5;
pub const COLD_MIN: f64 = 20_000.0;
/// A fold: a cold write into a prompt under this share of the line's previous prompt.
pub const DROP_SHARE: f64 = 0.6;
/// The model at the window's own decisions must predict the measured cost within this share (the guard's margin).
pub const BACKTEST_MARGIN: f64 = 0.15;
/// Cache lifetimes modeled by the gap ratio, seconds (Anthropic 5m/1h; Morph/Kimi KV eviction ~2m).
pub const TTL_S: [(&str, f64); 3] = [("2m", 120.0), ("5m", 300.0), ("1h", 3600.0)];
/// A keep-alive ping goes this long before the entry would expire.
pub const KEEPALIVE_LEAD_S: f64 = 30.0;
/// The fold threshold is searched on this many evenly spaced points (gen3 X_GRID).
pub const X_GRID: usize = 400;
/// The prompt a fold threshold may reach, with its source, by model prefix.
pub const CEILING: [(&str, f64, &str); 2] = [
    ("claude-", 1_000_000.0 - 33_000.0, "1M context (Anthropic models page) less Claude Code's 33k compaction reserve"),
    ("gpt-", 272_000.0, "OpenAI's short-context price tier ends at 272K input (pricing page)"),
];

/// One request as the traffic and the price read it (gen3's tuple, its fields named here rather than indexed). The proxy
/// ledger carries no stop_reason, so `stop` is always None; the field stays so a ported arithmetic reads the same.
#[derive(Clone, Debug, PartialEq)]
pub struct Req {
    pub at: f64,
    pub model: String,
    pub unc: f64,
    pub read: f64,
    pub w5: f64,
    pub w1: f64,
    pub out: f64,
    pub line: String,
    pub stop: Option<String>,
}

impl Req {
    fn prompt(&self) -> f64 {
        self.unc + self.read + self.w5 + self.w1
    }
}

/// What one ledger read saw: the request tuples in clock order, and how the gate classified the rows it passed over.
/// `counted` are rows `read_proxy` folded; `failed` are rows it skipped as failed (failed rows are not requests the model
/// prices); `unread` are rows with `quality != "complete"` — the defect task/13536 cures — and `unread_tokens` their
/// reported `unclassified_tokens`, so the printed share names the tokens the old reader billed at zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Read {
    pub reqs: Vec<Req>,
    pub counted: i64,
    pub failed: i64,
    pub unread: i64,
    pub unread_tokens: i64,
}

/// gen3 `tokens_of`: one request tuple -> tokencost's kinds.
pub fn tokens_of(r: &Req) -> Value {
    serde_json::json!({
        "uncached_input": r.unc, "cached_input": r.read, "cache_write": r.w5 + r.w1,
        "cache_write_1h": r.w1, "output_non_reasoning": r.out
    })
}

/// gen3 `raw_usd`: one request's dollars straight from the vendor's dollar columns, no ratios: the back-test's independent
/// column. None for a model without all five columns.
pub fn raw_usd(r: &Req, prices: &[(&'static str, Value)]) -> Option<f64> {
    let row = prices.iter().find(|(name, _)| *name == r.model).map(|(_, row)| row)?;
    let col = |name: &str| row.get(name).and_then(Value::as_f64);
    let (input, read, w5, w1, out) = (col("input")?, col("cache_read")?, col("cache_write_5m")?, col("cache_write_1h")?, col("output")?);
    Some((r.unc * input + r.read * read + r.w5 * w5 + r.w1 * w1 + r.out * out) / 1e6)
}

/// The window's dollars by THE price function, its raw-column twin, and the split by token kind (each kind priced alone
/// through the same function), with the request count and every unpriced model (gen3 `priced`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Priced {
    pub usd: f64,
    pub raw: Option<f64>,
    pub parts: BTreeMap<&'static str, f64>,
    pub n: usize,
    pub unpriced: Vec<String>,
}

/// A model's price row (dollars per million with its cache columns) as the price takes it, over a settings reader.
pub type PriceOf<'a> = &'a dyn Fn(&str) -> Option<Value>;

pub fn priced(reqs: &[Req], price_of: PriceOf<'_>, rates: Option<Ratios>, prices: &[(&'static str, Value)]) -> Priced {
    let mut out = Priced { parts: BTreeMap::from([("uncached", 0.0), ("cache read", 0.0), ("cache write", 0.0), ("output", 0.0)]), ..Priced::default() };
    let mut raw_ok = true;
    let mut unpriced = BTreeMap::new();
    for r in reqs {
        let Some(price) = price_of(&r.model) else {
            unpriced.insert(r.model.clone(), ());
            continue;
        };
        out.usd += tokencost::price(&tokens_of(r), rates, Some(&price), true).usd.unwrap_or(0.0);
        let got = raw_usd(r, prices);
        raw_ok = raw_ok && got.is_some();
        out.raw = Some(out.raw.unwrap_or(0.0) + got.unwrap_or(0.0));
        let kinds: [(&'static str, Value); 4] = [
            ("uncached", serde_json::json!({"uncached_input": r.unc})),
            ("cache read", serde_json::json!({"cached_input": r.read})),
            ("cache write", serde_json::json!({"cache_write": r.w5 + r.w1, "cache_write_1h": r.w1})),
            ("output", serde_json::json!({"output_non_reasoning": r.out})),
        ];
        for (kind, tokens) in kinds {
            *out.parts.entry(kind).or_insert(0.0) += tokencost::price(&tokens, rates, Some(&price), false).usd.unwrap_or(0.0);
        }
    }
    if !raw_ok {
        out.raw = None;
    }
    out.n = reqs.len();
    out.unpriced = unpriced.into_keys().collect();
    out
}

/// `{input, output, r, w5, w1, label, priced}` for one model: dollars per million, the cache ratios the price function
/// weighs with, and the vendor page the model row was read from (gen3 `unit_prices`, and `report`'s `prices` line reads
/// `MODEL_PRICES[model]["source"]`, the URL, not where a ratio came from).
#[derive(Clone, Debug, PartialEq)]
pub struct UnitPrices {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub r: f64,
    pub w5: f64,
    pub w1: f64,
    pub priced: bool,
    /// The model row's `source` URL (gen3 `MODEL_PRICES[model]["source"]`), or the module that priced it when it has none.
    pub label: String,
}

/// The vendor page a model row was read from (gen3 `report`'s `(tokencost.MODEL_PRICES.get(model) or {}).get("source",
/// "tokencost.model_prices")`): read from the module's own price table, because the resolved `price_of` value that `plan`
/// prices with does not carry the `source` key.
fn price_source<'a>(model: &str, prices: &'a [(&'static str, Value)]) -> &'a str {
    prices
        .iter()
        .find(|(name, _)| *name == model)
        .and_then(|(_, row)| row.get("source").and_then(Value::as_str))
        .unwrap_or("tokencost.model_prices")
}

pub fn unit_prices(model: &str, price_of: PriceOf<'_>, rates: Option<Ratios>) -> UnitPrices {
    let price = price_of(model).unwrap_or(Value::Null);
    let model_ratios = price.get("ratios").and_then(Value::as_object).cloned().unwrap_or_default();
    let base = rates.unwrap_or_else(tokencost::shipped_ratios);
    let pick = |name: &str, shipped: f64| model_ratios.get(name).and_then(Value::as_f64).unwrap_or(shipped);
    UnitPrices {
        input: price.get("input").and_then(Value::as_f64),
        output: price.get("output").and_then(Value::as_f64),
        r: pick("cache_read", base.cache_read),
        w5: pick("cache_write_5m", base.cache_write_5m),
        w1: pick("cache_write_1h", base.cache_write_1h),
        priced: price.is_object() && price.get("input").is_some(),
        // gen3: `(tokencost.MODEL_PRICES.get(model) or {}).get("source", "tokencost.model_prices")`.
        label: "tokencost.model_prices".to_owned(),
    }
}

// -- the traffic -----------------------------------------------------------------------------------------------------------

/// 'cold' (the request wrote at least COLD_SHARE of its prompt into the cache), 'raw' (it sent that share uncached: a fold's
/// build or a cache the harness did not use), else 'warm'. Prompts under COLD_MIN are always warm. Where the window records
/// no cache writes at all (OpenAI and Morph rows: their caches fill without a write charge), the uncached request IS the
/// cold one (gen3 `kind_of`).
pub fn kind_of(r: &Req, writes_recorded: bool) -> &'static str {
    let p = r.prompt();
    if p < COLD_MIN {
        return "warm";
    }
    if r.w5 + r.w1 >= COLD_SHARE * p {
        return "cold";
    }
    if r.unc >= COLD_SHARE * p {
        return if writes_recorded { "raw" } else { "cold" };
    }
    "warm"
}

/// The model most of the seat's requests ran on: the line's model, ties to the lexicographically smallest name (gen3
/// `main_model`'s `max(sorted(counts), key=counts)`).
pub fn main_model(reqs: &[Req]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for r in reqs {
        *counts.entry(r.model.as_str()).or_insert(0) += 1;
    }
    counts.into_iter().max_by_key(|(m, n)| (*n, std::cmp::Reverse(m.to_string()))).map(|(m, _)| m.to_owned()).unwrap_or_default()
}

/// `_default_ttl`: the cache lifetime a model runs under by default (Anthropic 1h/5m from its writes, Morph/Kimi 2m KV
/// eviction, else auto).
pub fn default_ttl(model: &str, share_1h: f64) -> &'static str {
    if model.starts_with("claude-") {
        if share_1h >= 0.5 { "1h" } else { "5m" }
    } else if model.starts_with("morph-") || model.starts_with("kimi-") {
        "2m"
    } else {
        "auto"
    }
}

/// The policies a model's vendor supports: Anthropic's two lifetimes with/without keep-alive, Morph/Kimi's ~2m KV
/// eviction, else auto (gen3 `policies`).
pub fn policies(model: &str) -> Vec<(&'static str, bool)> {
    if model.starts_with("claude-") {
        vec![("5m", false), ("1h", false), ("5m", true), ("1h", true)]
    } else if model.starts_with("morph-") || model.starts_with("kimi-") {
        vec![("2m", false), ("2m", true)]
    } else {
        vec![("auto", false)]
    }
}

/// The measured traffic of one seat's requests over the window: the model inputs the back-test's prediction reads (gen3
/// `profile`, the proxy-ledger half: no arrivals, so no batching; no `side_usd_h` until `plan` prices the side requests).
#[derive(Clone, Debug, Default)]
pub struct Profile {
    pub hours: f64,
    pub n: usize,
    pub per_h: f64,
    pub model: String,
    pub models: Vec<String>,
    pub side: Vec<Req>,
    /// The requests that were another thread of the session (a warm return far from the main prompt, or a dropped fold's
    /// whole interval): counted for the gaps line only, never folded and never priced (gen3's `other`).
    pub other: usize,
    pub c: f64,
    pub o: f64,
    pub u: f64,
    pub g: f64,
    pub g_w: f64,
    pub share_1h: f64,
    pub writes_recorded: bool,
    pub folds: Vec<Fold>,
    pub gaps: Vec<f64>,
    /// The cold requests no decision moves: a build sent uncached (`raw` tokens), or a cold write of `prompt` (gen3
    /// `misses`); and the cold gaps past the lifetime the line's writes bought (gen3 `expiries`). Only their INPUT and
    /// PROMPT are read (`hourly`'s miss term prices them at the write rate; no request is counted for them).
    pub misses: Vec<Miss>,
    pub expiries: Vec<Miss>,
    pub max_prompt: f64,
    pub writes_h: f64,
    pub growth_h: f64,
    pub traces: Vec<Vec<f64>>,
    pub trace_bounds: Vec<(f64, f64)>,
    pub unfolded: Vec<f64>,
    pub unfolded_sum: Vec<f64>,
    pub turns_how: String,
    /// Mean fold X, S, O, U and U/S, present only when the window folded at all.
    pub fold_s: Option<f64>,
    pub fold_x: Option<f64>,
    pub fold_o: Option<f64>,
    pub fold_u: Option<f64>,
    pub u_share: f64,
    /// The side requests' priced $/h (set by `plan`).
    pub side_usd_h: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fold {
    pub x: f64,
    pub s: f64,
    pub o: f64,
    pub u: f64,
    pub at: f64,
}

/// A cache miss no decision moves (gen3 `misses`/`expiries`): the tokens the request sent uncached, and its whole prompt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Miss {
    /// The uncached tokens the request sent (absent for an expiry: `None`, so `hourly` prices the prompt at `w - r`).
    pub raw: Option<f64>,
    pub prompt: f64,
}

/// gen3 `profile`: the measured traffic of one seat's requests over `[t0, t1)`. `arrivals` is None for a proxy-ledger
/// window, so `turns` says batching is not measurable here.
pub fn profile(reqs_in: &[Req], t0: f64, t1: f64) -> Profile {
    let hours = ((t1 - t0) / HOUR).max(1e-9);
    let model = main_model(reqs_in);
    let mut side: Vec<Req> = reqs_in.iter().filter(|r| r.model != model).cloned().collect();
    let mut reqs: Vec<Req> = reqs_in.iter().filter(|r| r.model == model).cloned().collect();
    reqs.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut lines: BTreeMap<String, Vec<Req>> = BTreeMap::new();
    for r in reqs.into_iter() {
        lines.entry(r.line.clone()).or_default().push(r);
    }
    let (mut folds, mut gaps, mut growth, mut warm_writes) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let writes_recorded = lines.values().flatten().any(|r| r.w5 != 0.0 || r.w1 != 0.0);
    let near = |a: f64, b: f64| a >= DROP_SHARE * b && b >= DROP_SHARE * a;

    let mut on_main: Vec<Req> = Vec::new();
    let mut raw_main: Vec<Req> = Vec::new();
    let mut others: Vec<Req> = Vec::new();
    let mut traces: Vec<Vec<f64>> = Vec::new();
    let mut cold_gaps: Vec<(f64, f64, String)> = Vec::new();
    let mut misses: Vec<(f64, f64, String)> = Vec::new();

    // A tentative fold: the drop it starts on (`old`, the main prompt before it), how many near returns contradicted it,
    // and the lengths of the five series before it, so a contradiction can roll every measurement back (gen3's
    // `provisional` tuple).
    struct Tent {
        old: Req,
        seen: usize,
        offsets: [usize; 5],
        build: Vec<Req>,
        fold: Fold,
    }

    for line in lines.values() {
        let mut main: Option<Req> = None;
        let mut build: Vec<Req> = Vec::new();
        let mut tent: Option<Tent> = None;
        let first_on_main = on_main.len();
        for r in line.iter().cloned() {
            let p = r.prompt();
            let write = r.w5 + r.w1;
            let kind = kind_of(&r, writes_recorded);
            if kind == "raw" {
                build.push(r);
                continue;
            }
            let Some(main_req) = main.clone() else {
                main = Some(r.clone());
                on_main.push(r);
                continue;
            };
            if let Some(t) = tent.take() {
                if near(p, t.old.prompt()) {
                    // The whole tentative interval belonged to another thread: its requests move to side cost, and every
                    // measurement made on it is reset before the return is processed against the old main prompt.
                    let at_offsets = t.offsets;
                    others.extend(t.build);
                    others.extend(on_main[at_offsets[0]..].iter().cloned());
                    others.append(&mut build);
                    on_main.truncate(at_offsets[0]);
                    gaps.truncate(at_offsets[1]);
                    growth.truncate(at_offsets[2]);
                    warm_writes.truncate(at_offsets[3]);
                    cold_gaps.truncate(at_offsets[4]);
                    main = Some(t.old);
                } else if kind != "cold" && near(p, main_req.prompt()) {
                    let seen = t.seen + 1;
                    if seen >= 2 {
                        // Accepted: the fold's build joins the raw requests, and the return itself is measured below
                        // against the OLD main prompt (gen3 computes `gap`/`pm` against `main` after this branch). The
                        // build is the fold's U, not a miss: gen3's `accept` (costplan.py:334-336) extends `raw_main`
                        // alone, and its per-line `misses.extend` sees only the residual `build`.
                        folds.push(t.fold);
                        raw_main.extend(t.build);
                    } else {
                        tent = Some(Tent { seen, ..t });
                    }
                } else {
                    tent = Some(t);
                }
            }
            let main_now = main.clone().unwrap_or_else(|| r.clone());
            let gap = r.at - main_now.at;
            let pm = main_now.prompt();
            if kind == "cold" && p < DROP_SHARE * pm {
                if let Some(t) = tent.take() {
                    folds.push(t.fold);
                    raw_main.extend(t.build);
                }
                let offs = [on_main.len(), gaps.len(), growth.len(), warm_writes.len(), cold_gaps.len()];
                let build = std::mem::take(&mut build);
                let u = build.iter().map(|b| b.unc).sum::<f64>();
                tent = Some(Tent {
                    old: main_now.clone(),
                    seen: 0,
                    offsets: offs,
                    build,
                    fold: Fold { x: pm, s: p, o: main_now.out, u, at: r.at },
                });
            } else if kind == "cold" {
                gaps.push(gap);
                cold_gaps.push((gap, p, r.model.clone()));
            } else if !near(p, pm) {
                others.push(r);
                continue;
            } else {
                gaps.push(gap);
                growth.push(p - pm); // net: a prompt that shrinks a little counts
                warm_writes.push(write);
            }
            main = Some(r.clone());
            on_main.push(r);
        }
        if let Some(t) = tent.take() {
            folds.push(t.fold); // the line ended on the drop: nothing came back to contradict it
            raw_main.extend(t.build);
        }
        // The line UNFOLDED: its prompt had it never folded (each fold's drop taken out), the input of `replay`.
        let seq: Vec<Req> = on_main[first_on_main..].to_vec();
        let mut trace: Vec<f64> = Vec::new();
        for (i, r) in seq.iter().enumerate() {
            if i == 0 {
                trace.push(r.prompt());
                continue;
            }
            let (p, pm) = (r.prompt(), seq[i - 1].prompt());
            let folded = kind_of(r, writes_recorded) == "cold" && p < DROP_SHARE * pm;
            let last = trace.last().copied().unwrap_or(0.0);
            trace.push(last + if folded { 0.0 } else { p - pm });
        }
        if !trace.is_empty() {
            traces.push(trace);
        }
        misses.extend(build.iter().map(|b| (b.unc, b.prompt(), b.model.clone())));
        raw_main.append(&mut build);
    }
    let other = others.len();
    side.extend(others.iter().cloned());

    let writes: f64 = on_main.iter().map(|r| r.w5 + r.w1).sum();
    let share_1h = if writes != 0.0 { on_main.iter().map(|r| r.w1).sum::<f64>() / writes } else { 0.0 };
    let ttl = default_ttl(&model, share_1h);
    let life = TTL_S.iter().find(|(name, _)| *name == ttl).map_or(300.0, |(_, s)| *s);
    // A cold request with no fold to build is an expiry (a gap past the lifetime the line's writes bought) or a miss
    // (gen3's `expiries if cold["gap"] > life else misses`); a raw build's uncached tokens are a miss already.
    let mut expiries: Vec<Miss> = Vec::new();
    let mut miss_rows: Vec<Miss> = Vec::new();
    for cold in cold_gaps {
        if cold.0 > life {
            expiries.push(Miss { raw: None, prompt: cold.1 });
        } else {
            miss_rows.push(Miss { raw: None, prompt: cold.1 });
        }
    }
    miss_rows.extend(misses.into_iter().map(|(raw, prompt, _model)| Miss { raw: Some(raw), prompt }));
    let n = on_main.len() + raw_main.len();
    let prompts: Vec<f64> = on_main.iter().map(Req::prompt).collect();
    let mean = |v: &[f64]| if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
    let mut models: Vec<String> = reqs_in.iter().map(|r| r.model.clone()).collect();
    models.sort();
    models.dedup();
    let mut out = Profile {
        hours,
        n,
        per_h: n as f64 / hours,
        model: model.clone(),
        models,
        side,
        other,
        c: mean(&prompts),
        o: if n > 0 { on_main.iter().map(|r| r.out).sum::<f64>() / n as f64 } else { 0.0 },
        u: if n > 0 { on_main.iter().filter(|r| kind_of(r, writes_recorded) == "warm").map(|r| r.unc).sum::<f64>() / n as f64 } else { 0.0 },
        g: if growth.is_empty() { 0.0 } else { (growth.iter().sum::<f64>() / growth.len() as f64).max(0.0) },
        g_w: mean(&warm_writes),
        share_1h,
        writes_recorded: writes != 0.0,
        folds: folds.clone(),
        gaps,
        misses: miss_rows,
        expiries,
        max_prompt: prompts.iter().copied().fold(0.0, f64::max),
        writes_h: warm_writes.iter().sum::<f64>() / hours,
        growth_h: growth.iter().sum::<f64>().max(0.0) / hours,
        traces: traces.clone(),
        trace_bounds: traces.iter().filter(|t| !t.is_empty()).map(|t| (t[0], t.iter().copied().fold(f64::NEG_INFINITY, f64::max))).collect(),
        unfolded: Vec::new(),
        unfolded_sum: vec![0.0],
        turns_how: "no arrival records (proxy rows): batching is not measurable here".into(),
        fold_s: None,
        fold_x: None,
        fold_o: None,
        fold_u: None,
        u_share: 0.0,
        side_usd_h: 0.0,
    };
    let mut unfolded: Vec<f64> = traces.iter().flatten().copied().collect();
    unfolded.sort_by(f64::total_cmp);
    out.unfolded = unfolded.clone();
    let mut sum = vec![0.0];
    for u in &unfolded {
        sum.push(sum.last().copied().unwrap_or(0.0) + u);
    }
    out.unfolded_sum = sum;
    if !folds.is_empty() {
        let m = folds.len() as f64;
        out.fold_s = Some(folds.iter().map(|f| f.s).sum::<f64>() / m);
        out.fold_x = Some(folds.iter().map(|f| f.x).sum::<f64>() / m);
        out.fold_o = Some(folds.iter().map(|f| f.o).sum::<f64>() / m);
        out.fold_u = Some(folds.iter().map(|f| f.u).sum::<f64>() / m);
        out.u_share = out.fold_s.map_or(0.0, |s| if s != 0.0 { out.fold_u.unwrap_or(0.0) / s } else { 0.0 });
    }
    out
}

// -- the model -------------------------------------------------------------------------------------------------------------

/// The fold threshold a model may reach, with its source (gen3 `ceiling`).
pub fn ceiling(model: &str, pf: &Profile) -> (f64, String) {
    for (prefix, n, why) in CEILING {
        if model.starts_with(prefix) {
            return (n, why.to_owned());
        }
    }
    (pf.max_prompt, "the largest prompt the window ran (no documented ceiling for this model)".into())
}

/// The input-equivalent per hour per token of mean prompt the window's gaps cost under one cache policy (gen3 `_gap_ratio`).
pub fn gap_ratio(pf: &Profile, ttl: &str, keepalive: bool, r: f64, w: f64) -> f64 {
    let Some((_, life)) = TTL_S.iter().find(|(name, _)| *name == ttl) else {
        return 0.0;
    };
    let mut total = 0.0;
    for gap in &pf.gaps {
        if keepalive {
            total += r * ((gap / (life - KEEPALIVE_LEAD_S)).ceil() - 1.0).max(0.0);
        } else if *gap > *life {
            total += w - r;
        }
    }
    total / pf.hours
}

/// (mean prompt, folds) of the window's main requests had each line folded at X down to S (gen3 `replay`).
pub fn replay(pf: &Profile, s: f64, x: f64) -> (f64, f64) {
    let us = &pf.unfolded;
    let n = us.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let k = us.partition_point(|u| *u <= x);
    let total = pf.unfolded_sum[k] + (n - k) as f64 * (s + x) / 2.0;
    let folds = if x > s {
        pf.trace_bounds.iter().map(|(first, peak)| peak.max(x) - first.max(x)).sum::<f64>() / (x - s)
    } else {
        0.0
    };
    (total / n as f64, folds)
}

/// One decision: the cache lifetime, keep-alive, added wake wait, fold target and threshold (gen3's decision dict).
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub ttl: &'static str,
    pub keepalive: bool,
    pub w: f64,
    pub s: Option<f64>,
    pub x: Option<f64>,
    pub fold_probe: bool,
}

/// $/h and its parts for one decision on a profile, at unit prices `up` (gen3 `hourly`).
pub fn hourly(pf: &Profile, d: &Decision, up: &UnitPrices) -> Hourly {
    let n = requests_per_h(pf, d.w);
    let (r, w) = (up.r, if d.ttl == "1h" { up.w1 } else { up.w5 });
    let (mut c, mut f, mut fold_ieq, mut fold_out) = (pf.c, 0.0, 0.0, 0.0);
    if !pf.traces.is_empty() {
        if let (Some(x), Some(s)) = (d.x, d.s) {
            if x > s {
                let (replay_c, nf) = replay(pf, s, x);
                c = replay_c;
                f = nf / pf.hours;
                let probe_w = if d.fold_probe { w } else { 0.0 };
                fold_ieq = f * (r * x + (w + probe_w + pf.u_share) * s);
                fold_out = f * pf.fold_o.unwrap_or(0.0);
            }
        }
    }
    let gap = if TTL_S.iter().any(|(name, _)| *name == d.ttl) { gap_ratio(pf, d.ttl, d.keepalive, r, w) * c } else { 0.0 };
    // The misses no decision moves, at their write rate over the gap a cached read would have missed (gen3: `m["raw"] or
    // (w - r) * m["prompt"]`, plus every expiry when the decision's lifetime is not one of TTL_S).
    let mut miss = pf.misses.iter().map(|m| m.raw.unwrap_or((w - r) * m.prompt)).sum::<f64>() / pf.hours;
    if !TTL_S.iter().any(|(name, _)| *name == d.ttl) {
        miss += pf.expiries.iter().map(|m| (w - r) * m.prompt).sum::<f64>() / pf.hours;
    }
    let parts = BTreeMap::from([
        ("reads", n * r * c),
        ("writes", w * pf.writes_h),
        ("uncached", n * pf.u),
        ("folds", fold_ieq),
        ("cache lost or kept alive", gap),
        ("misses", miss),
    ]);
    let ieq: f64 = parts.values().sum();
    let outp = n * pf.o + fold_out;
    let usd = if up.priced {
        up.input.map(|i| (ieq * i + outp * up.output.unwrap_or(0.0)) / 1e6 + pf.side_usd_h)
    } else {
        None
    };
    Hourly { usd, n, c, f, ieq, out: outp, parts_ieq: parts, x_closed: None }
}

/// One decision's $/h and its parts (gen3 `hourly`'s return).
#[derive(Clone, Debug, Default)]
pub struct Hourly {
    pub usd: Option<f64>,
    pub n: f64,
    pub c: f64,
    pub f: f64,
    pub ieq: f64,
    pub out: f64,
    pub parts_ieq: BTreeMap<&'static str, f64>,
    pub x_closed: Option<f64>,
}

/// Observed requests per hour minus the reduction attributable to W seconds of added wait (gen3 `requests_per_h`; with no
/// arrivals read, `lam` is absent and the observed rate stands).
pub fn requests_per_h(pf: &Profile, w: f64) -> f64 {
    // A proxy window reads no arrivals, so `lam` is never set and the observed rate stands (gen3's `if not W or "lam"`).
    let _ = w;
    pf.per_h
}

/// The decision the window's own records show: its cache lifetime, no keep-alive, no added wait, its measured fold target
/// and threshold (gen3 `actual_decision`).
pub fn actual_decision(pf: &Profile) -> Decision {
    Decision { ttl: default_ttl(&pf.model, pf.share_1h), keepalive: false, w: 0.0, s: pf.fold_s, x: pf.fold_x, fold_probe: false }
}

/// X*: the threshold of least $/h for one cache policy, wake wait and fold target, over the replay on X_GRID points and
/// the window's own threshold (gen3 `best_fold`).
#[allow(clippy::too_many_arguments)]
pub fn best_fold(pf: &Profile, ttl: &'static str, keepalive: bool, s: f64, up: &UnitPrices, ceil: f64, w: f64, fold_probe: bool) -> f64 {
    let lo = s + pf.g.max(1000.0);
    if ceil <= lo {
        return ceil;
    }
    let mut grid: Vec<f64> = (0..X_GRID).map(|i| lo + (ceil - lo) * i as f64 / (X_GRID - 1) as f64).collect();
    if let Some(x) = pf.fold_x {
        if (lo..=ceil).contains(&x) {
            grid.push(x);
        }
    }
    let base = Decision { ttl, keepalive, w, s: Some(s), x: None, fold_probe };
    grid.into_iter()
        .min_by(|a, b| {
            let ha = hourly(pf, &Decision { x: Some(*a), ..base.clone() }, up).usd.unwrap_or(0.0);
            let hb = hourly(pf, &Decision { x: Some(*b), ..base.clone() }, up).usd.unwrap_or(0.0);
            ha.total_cmp(&hb)
        })
        .unwrap_or(ceil)
}

/// The analytic X* of one steady line: X* = S + sqrt(2 G K / A) (gen3 `closed_form_x`). None without growth or a
/// cached-read slope.
pub fn closed_form_x(pf: &Profile, ttl: &str, keepalive: bool, s: f64, up: &UnitPrices, w: f64, fold_probe: bool) -> Option<f64> {
    let n = requests_per_h(pf, w);
    let (r, wc) = (up.r, if ttl == "1h" { up.w1 } else { up.w5 });
    let probe_w = if fold_probe { wc } else { 0.0 };
    let q = if up.priced { up.output.unwrap_or(0.0) / up.input.unwrap_or(0.0) } else { 0.0 };
    let a = n * r + if TTL_S.iter().any(|(name, _)| *name == ttl) { gap_ratio(pf, ttl, keepalive, r, wc) } else { 0.0 };
    let k = (r + wc + probe_w + pf.u_share) * s + pf.fold_o.unwrap_or(0.0) * q;
    if a <= 0.0 || pf.growth_h <= 0.0 {
        return None;
    }
    Some(s + (2.0 * pf.growth_h * k / a).sqrt())
}

/// The plan's people inputs the proxy half reads (gen3 DEFAULT_PEOPLE's fold_floor, latency_s, budget_usd_h).
#[derive(Clone, Debug, PartialEq)]
pub struct People {
    pub latency_s: f64,
    pub fold_floor: Option<f64>,
    pub budget_usd_h: Option<f64>,
}

impl Default for People {
    fn default() -> People {
        People { latency_s: 0.0, fold_floor: None, budget_usd_h: None }
    }
}

/// The plan: the window's own decision priced beside its best policy and threshold (gen3 `plan`, the proxy half).
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub unit_prices: Option<UnitPrices>,
    pub ceiling: (f64, String),
    pub actual_decision: Option<Decision>,
    pub at_actual: Hourly,
    pub best_decision: Option<Decision>,
    pub at_best: Hourly,
    pub candidates: Vec<(Decision, Hourly)>,
    pub over_budget: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn plan(pf: &mut Profile, price_of: PriceOf<'_>, people: &People, rates: Option<Ratios>, prices: &[(&'static str, Value)], fold_probe: bool) -> Plan {
    let model = pf.model.clone();
    let mut up = unit_prices(&model, price_of, rates);
    up.label = price_source(&model, prices).to_owned();
    let side = priced(&pf.side, price_of, rates, prices);
    pf.side_usd_h = side.usd / pf.hours;
    let act = actual_decision(pf);
    let at_act = hourly(pf, &act, &up);
    let (ceil, ceil_why) = ceiling(&model, pf);
    // No arrivals read: the batching wait W is 0 (gen3's `if "lam" in pf` gate on people.latency_s).
    let w = 0.0;
    let s = people.fold_floor.or(pf.fold_s);
    let use_probe = fold_probe && s.is_some();
    let mut cands = Vec::new();
    for (ttl, keep) in policies(&model) {
        let mut d = Decision { ttl, keepalive: keep, w, s, x: None, fold_probe: use_probe };
        if let Some(sv) = s {
            d.x = Some(best_fold(pf, ttl, keep, sv, &up, ceil, w, use_probe));
        }
        let mut got = hourly(pf, &d, &up);
        got.x_closed = s.and_then(|sv| closed_form_x(pf, ttl, keep, sv, &up, w, use_probe));
        cands.push((d, got));
    }
    let priced_: Vec<usize> = (0..cands.len()).filter(|&i| cands[i].1.usd.is_some()).collect();
    let best_i = priced_
        .into_iter()
        .min_by(|&a, &b| cands[a].1.usd.unwrap_or(0.0).total_cmp(&cands[b].1.usd.unwrap_or(0.0)))
        .unwrap_or(0);
    let (best_d, at_best) = cands[best_i].clone();
    // ONLY THE PROXY HALF IS PORTED, so this is correct TODAY and becomes wrong the moment asks are: gen3's plan sets
    // `total_best = at_best["usd"] + ask_best` (costplan.py:764) and its OVER BUDGET line prints that sum (:974), where
    // `at_best` alone is only the main line. Gen3's ledger-only path binds `asks = []` (costplan.py:1079), so `ask_best`
    // is 0 and the two agree on every window this reader can see. A porter who adds plan_asks/read_helpers (the ask half
    // `report` already leaves out, costplan.py:957-964) must add the ask dollars to `total_best` here AND to the figure
    // the OVER BUDGET line prints below, or the verb will report under budget while the asks push it over.
    let total_best = at_best.usd.unwrap_or(0.0);
    Plan {
        unit_prices: Some(up),
        ceiling: (ceil, ceil_why),
        actual_decision: Some(act),
        at_actual: at_act,
        best_decision: Some(best_d),
        at_best,
        candidates: cands,
        over_budget: people.budget_usd_h.is_some_and(|b| total_best > b),
    }
}

/// The guard (gen3 `backtest`): the window priced by THE price function and by the raw dollar columns (they must agree
/// exactly), and the model at the window's own decisions against the window's measured cost (must agree within
/// `BACKTEST_MARGIN`).
#[derive(Clone, Debug, Default)]
pub struct Backtest {
    pub actual: Priced,
    pub actual_h: f64,
    pub exact: bool,
    pub predicted_h: Option<f64>,
    pub error: Option<f64>,
    pub within: bool,
    pub profile: Profile,
    pub plan: Plan,
}

#[allow(clippy::too_many_arguments)]
pub fn backtest(reqs: &[Req], t0: f64, t1: f64, price_of: PriceOf<'_>, people: &People, rates: Option<Ratios>, prices: &[(&'static str, Value)], fold_probe: bool) -> Backtest {
    let actual = priced(reqs, price_of, rates, prices);
    let mut pf = profile(reqs, t0, t1);
    let got = plan(&mut pf, price_of, people, rates, prices, fold_probe);
    let per_h = if pf.hours != 0.0 { actual.usd / pf.hours } else { 0.0 };
    let pred = got.at_actual.usd;
    let error = match pred {
        Some(p) if per_h != 0.0 => Some((p - per_h) / per_h),
        _ => None,
    };
    let exact = actual.raw.is_some_and(|raw| (raw - actual.usd).abs() <= 1e-9 * actual.usd.abs().max(1.0));
    Backtest {
        actual,
        actual_h: per_h,
        exact,
        predicted_h: pred,
        error,
        within: error.is_some_and(|e| e.abs() <= BACKTEST_MARGIN),
        profile: pf,
        plan: got,
    }
}

// -- the records -----------------------------------------------------------------------------------------------------------

/// A contract resolver as `read_proxy` takes it (gen3 `proxyusage.Contracts.of`): the contract a row is read under, None
/// reading the row as written. The proxy reader that supplies one is not ported, so the verb passes None.
pub type Contracts<'a> = &'a dyn Fn(&Value) -> Option<String>;

/// `gen3 read_proxy`: the seat's request rows in `[t0, t1)` from the proxy ledger as request tuples, with the quality
/// gate this port adds. Rows are a little out of clock order: the read stops `STOP_PAST_S` past `t1`.
pub fn read_proxy(ledger: &Path, seat: &str, t0: f64, t1: f64, contracts: Option<Contracts<'_>>) -> std::io::Result<Read> {
    let mut out = Read::default();
    let mut file = match open_no_follow(ledger, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    let size = file.metadata()?.len();
    let start = fleetd_infra::tail::seek_since(&mut file, size, t0, 65_536, 64, ts_of).unwrap_or(0);
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    let needle = format!("\"{seat}\"").into_bytes();
    while reader.read_until(b'\n', &mut raw)? != 0 {
        if !raw.ends_with(b"\n") {
            break; // a line still being written: the next read takes it whole
        }
        // A cheap pre-filter that can only skip: a row this seat cannot be in is not decoded at all.
        if !raw.windows(9).any(|w| w == b"\"request\"") || !raw.windows(needle.len()).any(|w| w == needle.as_slice()) {
            raw.clear();
            continue;
        }
        let ev: Value = match fleetd_infra::json::decode(&raw) {
            Ok(ev) => ev,
            Err(_) => {
                raw.clear();
                continue;
            }
        };
        raw.clear();
        let Some(at) = tokencost::clock_of(&ev) else { continue };
        if at >= t1 + STOP_PAST_S {
            break;
        }
        if ev.get("seat").and_then(Value::as_str) != Some(seat) || ev.get("kind").and_then(Value::as_str) != Some("request") {
            continue;
        }
        if !(t0 <= at && at < t1) {
            continue;
        }
        if ev.get("token_breakdown").and_then(Value::as_object).is_none() {
            continue;
        }
        // Python truthiness, as gen3's `ev.get("failed")` reads it (contextcost's local `truthy` is the same rule): a row
        // carrying `"failed": 1` or `"failed": "no"` is failed to gen3, and `as_bool` would fold it as a real request.
        let failed = tokencost::truthy(ev.get("failed"));
        // The quality gate is asked FIRST, as `contextcost::Fold::extract` does it (gen3 765d3a115df4): a row that is
        // both failed and not complete counts in BOTH tallies. `tokencost::row_state` refuses a failed row before it
        // reads quality, so its `unread` answer can never be reached for such a row; the quality refusal is asked here.
        let quality_unread = ev
            .get("token_breakdown")
            .and_then(Value::as_object)
            .is_some_and(|tb| tb.get("quality").and_then(Value::as_str) != Some(tokencost::QUALITY_COMPLETE));
        let (state, _why) = tokencost::row_state(&ev);
        // A row `row_state` refuses for any reason OTHER than `failed` (not a request, a version this ledger does not
        // read, a schema other than 2, no clock) is skipped by gen3 whatever its quality, so it is counted nowhere: only
        // a `failed` refusal hides the quality answer, and only then is the gate re-asked with `failed` taken out.
        let unread = if state == "unread" {
            true
        } else if failed && quality_unread {
            let mut masked = ev.clone();
            if let Value::Object(m) = &mut masked {
                m.remove("failed");
            }
            tokencost::row_state(&masked).0 == "unread"
        } else {
            false
        };
        if unread {
            // A row whose quality is not complete carried no usable measurement of its own tokens: it is not a real
            // request, so it is left out of the back-test and counted, never folded at zero cost (task/13536).
            out.unread += 1;
            out.unread_tokens += tokencost::unread_tokens(&ev);
            if failed {
                out.failed += 1;
            }
            continue;
        }
        if failed {
            out.failed += 1;
            continue;
        }
        if state != "counted" {
            continue;
        }
        let contract = contracts.and_then(|of| of(&ev));
        let (unc, read, _inp) = tokencost::restate_row(&ev, contract.as_deref());
        let tb = ev.get("token_breakdown").and_then(Value::as_object);
        let int = |v: Option<&Value>| v.and_then(Value::as_f64).unwrap_or(0.0).trunc();
        let write = int(tb.and_then(|m| m.get("input")).and_then(|i| i.get("cache_write_tokens")));
        let outp = int(tb.and_then(|m| m.get("output")).and_then(|o| o.get("total_tokens")));
        out.reqs.push(Req {
            at,
            model: ev.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("?").to_owned(),
            unc,
            read,
            w5: write,
            w1: 0.0,
            out: outp,
            line: ev.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("-").to_owned(),
            stop: None,
        });
        out.counted += 1;
    }
    out.reqs.sort_by(|a, b| a.at.total_cmp(&b.at));
    Ok(out)
}

/// A ledger row's write time `ts` (the clock gen3's seek reads).
fn ts_of(raw: &[u8]) -> Option<f64> {
    fleetd_infra::json::decode::<Value>(raw).ok()?.get("ts")?.as_f64().filter(|t| t.is_finite())
}

// -- the verb --------------------------------------------------------------------------------------------------------------

fn usd(v: Option<f64>) -> String {
    v.map_or_else(|| "-".into(), |v| format!("${v:.2}"))
}

/// gen3 `_k`: a token count as k/M/B.
fn k(n: f64) -> String {
    for (unit, div) in [("B", 1e9), ("M", 1e6), ("k", 1e3)] {
        if n.abs() >= div {
            return format!("{:.1}{unit}", n / div);
        }
    }
    format!("{n:.0}")
}

fn when(at: f64) -> String {
    let iso = UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|u| u.format_utc_seconds()).unwrap_or_default();
    match (iso.get(5..10), iso.get(11..16)) {
        (Some(d), Some(t)) => format!("{d} {t}Z"),
        _ => iso,
    }
}

/// The verb's lines for one back-test (gen3 `report`, the proxy-ledger half: the plan's asks, batching, cw-class and
/// helper lines read transcripts and people inputs this port does not carry; the actual, recomputed, model-at-own-decisions
/// and recommended lines do). `source` names the window's records; `unread` prints the quality gate's share beside the
/// actual figure, through `tokencost::unread_share` (never a second formatter for that sentence).
pub fn report(seat: &str, source: &str, t0: f64, t1: f64, bt: &Backtest, read: &Read, people: &People) -> Vec<String> {
    let pf = &bt.profile;
    let p = &bt.plan;
    let up = p.unit_prices.clone().unwrap_or_else(|| unit_prices("", &|_: &str| None, None));
    let act = &bt.actual;
    let mut out = vec![format!(
        "cost-plan for {seat}, {} to {} ({:.2}h), from {source}",
        when(t0),
        when(t1),
        pf.hours
    )];
    if pf.n == 0 {
        out.push(format!("  no requests of {seat} in the window"));
        push_unread(&mut out, read);
        return out;
    }
    out.push(format!(
        "  actual {}/h over {} requests on {} ({} total; uncached {}, cache read {}, cache write {}, output {}){}",
        usd(Some(bt.actual_h)),
        act.n,
        pf.models.join(", "),
        usd(Some(act.usd)),
        usd(act.parts.get("uncached").copied()),
        usd(act.parts.get("cache read").copied()),
        usd(act.parts.get("cache write").copied()),
        usd(act.parts.get("output").copied()),
        if act.unpriced.is_empty() { String::new() } else { format!("; no price for {}", act.unpriced.join(", ")) }
    ));
    // The unread share rides beside the actual figure: the rows the gate left out, and the tokens they carried.
    push_unread(&mut out, read);
    out.push(format!(
        "  recomputed from the raw usage fields at the vendor's dollar columns: {} ({})",
        usd(act.raw),
        if bt.exact { "exact" } else if act.raw.is_some() { "NOT EXACT" } else { "no dollar columns" }
    ));
    out.push(format!(
        "  model at the window's own decisions: {}/h ({} of actual; the guard's margin is {}%)",
        usd(bt.predicted_h),
        bt.error.map_or_else(|| "-".into(), |e| format!("{:+.1}%", 100.0 * e)),
        (BACKTEST_MARGIN * 100.0) as i64
    ));
    out.push("  inputs (from the records unless marked):".into());
    out.push(format!(
        "    prices {}: ${} in / ${} out per M, cache read {}, 5m write {}, 1h write {} of input ({})",
        pf.model,
        up.input.map_or_else(|| "-".into(), py_g),
        up.output.map_or_else(|| "-".into(), py_g),
        py_g(up.r),
        py_g(up.w5),
        py_g(up.w1),
        up.label
    ));
    out.push(format!(
        "    requests {:.0}/h, mean prompt {}, growth {}/request, written {}/warm request, uncached {}, output {}; 1h share of writes {:.0}%",
        pf.per_h,
        k(pf.c),
        k(pf.g),
        k(pf.g_w),
        k(pf.u),
        k(pf.o),
        100.0 * pf.share_1h
    ));
    if !pf.side.is_empty() {
        let mut models: Vec<&str> = pf.side.iter().map(|r| r.model.as_str()).collect();
        models.sort_unstable();
        models.dedup();
        out.push(format!(
            "    {} requests on other models or other threads of the session ({}) priced as measured beside the line: {}/h",
            pf.side.len(),
            models.join(", "),
            usd(Some(pf.side_usd_h))
        ));
    }
    if !pf.folds.is_empty() {
        let m = pf.folds.len();
        out.push(format!(
            "    folds {m}: from {} to {}, {} output before each, {} sent uncached to build each",
            k(pf.fold_x.unwrap_or(0.0)),
            k(pf.fold_s.unwrap_or(0.0)),
            k(pf.fold_o.unwrap_or(0.0)),
            k(pf.fold_u.unwrap_or(0.0))
        ));
    } else if p.best_decision.as_ref().and_then(|d| d.s).is_some() {
        out.push(format!("    folds 0 in the window: fold evaluated from --fold-floor {} (U=0, O=0)", k(p.best_decision.as_ref().and_then(|d| d.s).unwrap_or(0.0))));
    } else {
        out.push("    folds 0 in the window: the fold decision is not evaluated".into());
    }
    let mut big = pf.gaps.clone();
    big.sort_by(f64::total_cmp);
    let big: Vec<&f64> = big.iter().rev().take(3).collect();
    out.push(format!(
        "    gaps {}; over 5m {}, over 1h {}; longest {}; misses with no fold {}, expiries {}, other threads {}",
        pf.gaps.len(),
        pf.gaps.iter().filter(|g| **g > 300.0).count(),
        pf.gaps.iter().filter(|g| **g > 3600.0).count(),
        if big.is_empty() { "-".into() } else { big.iter().map(|g| format!("{g:.0}s")).collect::<Vec<_>>().join(", ") },
        pf.misses.len(),
        pf.expiries.len(),
        pf.other
    ));
    out.push(format!("    batching: {}", pf.turns_how));
    let bd = p.best_decision.clone().unwrap_or(Decision { ttl: "auto", keepalive: false, w: 0.0, s: None, x: None, fold_probe: false });
    let ad = p.actual_decision.clone().unwrap_or_else(|| bd.clone());
    out.push(format!(
        "  recommended: cache {}{}, wait {}s for a wake's arrivals, fold {} -> {} (now {} -> {}; ceiling {}, {})",
        bd.ttl,
        if bd.keepalive { " + keep-alive" } else { "" },
        bd.w as i64,
        bd.x.map_or_else(|| "-".into(), k),
        bd.s.map_or_else(|| "-".into(), k),
        ad.x.map_or_else(|| "-".into(), k),
        ad.s.map_or_else(|| "-".into(), k),
        k(p.ceiling.0),
        p.ceiling.1
    ));
    out.push(format!(
        "  predicted {}/h for the line at the recommendation vs {}/h at its own decisions",
        usd(p.at_best.usd),
        usd(p.at_actual.usd)
    ));
    for (d, h) in &p.candidates {
        out.push(format!(
            "    cache {:<3}{:<13} fold at {} (closed form {}): {}/h",
            d.ttl,
            if d.keepalive { " + keep-alive" } else { "" },
            d.x.map_or_else(|| "-".into(), k),
            h.x_closed.map_or_else(|| "-".into(), k),
            usd(h.usd)
        ));
    }
    if p.over_budget {
        out.push(format!(
            "  OVER BUDGET: the cheapest plan the people constraints allow costs {}/h, past the pool's {}/h",
            usd(p.at_best.usd),
            usd(people.budget_usd_h)
        ));
    }
    out
}

/// Print the quality gate's unread share beside the back-test's figure: the sentence is `tokencost::unread_share`'s, and
/// only printed when there is one (a window with every row complete says nothing, as the siblings do).
fn push_unread(out: &mut Vec<String>, read: &Read) {
    if let Some(share) = tokencost::unread_share(read.counted, read.unread) {
        let toks = if read.unread_tokens > 0 { format!("; {} unclassified tokens", k(read.unread_tokens as f64)) } else { String::new() };
        out.push(format!("  window unread: {share}{toks}"));
    }
}

/// The verb's flags: the window (`--hours`, `--until`), the seat, and the people inputs the proxy half reads (`--latency`,
/// `--fold-floor`, `--budget-usd-h`).
pub fn parse_args(args: &[String], now: f64) -> Result<(String, f64, Option<f64>, People), String> {
    let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str);
    let seat = after("--seat").ok_or_else(|| {
        "cost-plan: --seat S [--hours N] [--until T] [--latency S] [--fold-floor T] [--budget-usd-h B]".to_owned()
    })?;
    let hours = match after("--hours") {
        None => 3.0,
        Some(raw) => raw.trim().parse::<f64>().map_err(|_| "cost-plan: --hours takes a number".to_owned())?,
    };
    let until = match after("--until") {
        None => None,
        Some(raw) => Some(parse_since(raw, now).ok_or_else(|| "cost-plan: --until takes an epoch or an ISO stamp".to_owned())?),
    };
    let number = |flag: &str| -> Result<Option<f64>, String> {
        match after(flag) {
            None => Ok(None),
            Some(raw) => raw.trim().parse::<f64>().map(Some).map_err(|_| format!("cost-plan: {flag} takes a number")),
        }
    };
    let people = People {
        latency_s: number("--latency")?.unwrap_or(0.0),
        fold_floor: number("--fold-floor")?,
        budget_usd_h: number("--budget-usd-h")?,
    };
    Ok((seat.to_owned(), hours, until, people))
}

/// `6h`, `90m`, `2d`, an epoch or an ISO stamp -> epoch (gen3 `costplan.parse_since`).
pub fn parse_since(word: &str, now: f64) -> Option<f64> {
    let word = word.trim();
    if let Ok(v) = word.parse::<f64>() {
        return Some(v);
    }
    let split = word.find(|c: char| !c.is_ascii_digit())?;
    let (n, unit) = word.split_at(split);
    let mult = match unit {
        "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86_400.0,
        _ => return UtcTimestamp::parse_iso_utc(word).map(|u| u.as_unix_f64()),
    };
    let n = n.parse::<f64>().ok()?;
    Some(now - n * mult)
}

/// The planner's one held reading of the proxy ledger (gen3 `Reading`).
pub struct Reading {
    root: PathBuf,
}

impl Reading {
    pub fn new(root: &Path) -> Reading {
        Reading { root: root.to_path_buf() }
    }

    /// `fleet q cost-plan --seat S [--hours N] ...`: the window's back-test for one seat, the unread share beside the
    /// actual figure. A Claude session path (transcripts, asks) is not ported; a seat with no proxy ledger bound says so.
    pub fn lines(&self, args: &[String], now: f64) -> CliAnswer {
        let (seat, hours, until, people) = match parse_args(args, now) {
            Ok(got) => got,
            Err(why) => return CliAnswer::out(2, vec![why]),
        };
        let s = Settings::load(&self.root).unwrap_or_else(|_| Settings::empty());
        let t1 = until.unwrap_or(now);
        let t0 = t1 - hours * HOUR;
        let setting = tokencost::setting_of(&s);
        let price_of = |model: &str| tokencost::model_price(model, Some(&setting));
        let rates = tokencost::ratios(Some(&setting));
        let prices = tokencost::model_prices();
        let ledger = tokencost::ledger_path(&self.root);
        let fold_probe = s.flag("compaction.fold_probe");
        let read = match read_proxy(&ledger, &seat, t0, t1, None) {
            Ok(read) => read,
            Err(e) => return CliAnswer::out(1, vec![format!("fleet q cost-plan: OSError: {e}")]),
        };
        let source = format!("the proxy ledger's request rows for seat {seat}");
        let bt = backtest(&read.reqs, t0, t1, &price_of, &people, Some(rates), &prices, fold_probe);
        CliAnswer::out(0, report(&seat, &source, t0, t1, &bt, &read, &people))
    }
}
