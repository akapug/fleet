
use crate::settings::Settings;
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::ledger_resume::{self, bits_json, bits_of, checkpoint_path, fold_kept, pace_this_thread, Checkpoint, LedgerCursor};
use serde_json::{json, Map, Value};
use fleetd_bones::clock::{Body, Ctx, Outcome};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

type MinuteAxes = BTreeMap<(String, String), (f64, f64, i64)>;
/// Checkpoint shape version: v4 folds only rows with a usable measurement and carries the excluded-row accounting.
/// Older checkpoints folded unmeasured rows as zeroes, so they are refused and refolded, never resumed.
const CHECKPOINT_V: i64 = 4;

pub const SHAPING_SOURCES: &[(&str, &[u8])] = &[
    ("rust/crates/fleetd-planner/src/usagefold.rs", include_bytes!("usagefold.rs")),
    ("rust/crates/fleetd-planner/src/tokencost.rs", include_bytes!("tokencost.rs")),
    ("rust/crates/fleetd-infra/src/ledger_resume.rs", include_bytes!("../../fleetd-infra/src/ledger_resume.rs")),
];

/// Compute the canonical `sha256:<hex>` code stamp over a slice of `(path, bytes)` shaping sources using length-prefixed
/// framing so file boundaries are unambiguous.
pub fn compute_code_stamp(sources: &[(&str, &[u8])]) -> String {
    let mut lens: Vec<[u8; 8]> = Vec::with_capacity(sources.len() * 2);
    for (name, bytes) in sources {
        lens.push((name.len() as u64).to_le_bytes());
        lens.push((bytes.len() as u64).to_le_bytes());
    }
    let mut parts: Vec<&[u8]> = Vec::with_capacity(sources.len() * 4 + 1);
    parts.push(b"usagefold-code-stamp-v1\0");
    for (i, (name, bytes)) in sources.iter().enumerate() {
        parts.push(&lens[i * 2]);
        parts.push(name.as_bytes());
        parts.push(&lens[i * 2 + 1]);
        parts.push(bytes);
    }
    format!("sha256:{}", hex_encode(&sha256(&parts)))
}

/// The current build's code stamp for the capboard usage fold checkpoint.
pub fn code_stamp() -> &'static str {
    static STAMP: OnceLock<String> = OnceLock::new();
    STAMP.get_or_init(|| compute_code_stamp(SHAPING_SOURCES)).as_str()
}

pub(crate) struct MinutesFold {
    retain_bits: u64,
    slack_bits: u64,
    floor: f64,
    minutes: BTreeMap<i64, (u64, MinuteAxes)>,
    failed_minutes: BTreeMap<i64, (u64, f64, f64, i64)>,
    kept_providers: BTreeMap<i64, (u64, BTreeMap<String, i64>)>,
    read_at: BTreeMap<String, (f64, u64)>,
    /// Excluded rows by minute bucket, then by class, so `prune` drops them with the minutes they qualify.
    excluded: BTreeMap<i64, BTreeMap<String, i64>>,
}

impl MinutesFold {
    fn new(retain_s: f64, slack_s: f64, floor: f64) -> Self {
        Self {
            retain_bits: retain_s.to_bits(),
            slack_bits: slack_s.to_bits(),
            floor,
            minutes: BTreeMap::new(),
            failed_minutes: BTreeMap::new(),
            kept_providers: BTreeMap::new(),
            read_at: BTreeMap::new(),
            excluded: BTreeMap::new(),
        }
    }

    fn prune(&mut self, floor: f64) {
        let min_bucket = (floor / 60.0).floor() as i64 * 60;
        self.minutes.retain(|&b, _| b >= min_bucket);
        self.failed_minutes.retain(|&b, _| b >= min_bucket);
        self.kept_providers.retain(|&b, _| b >= min_bucket);
        self.read_at.retain(|_, (ts, _)| *ts >= floor);
        self.excluded.retain(|&b, _| b >= min_bucket);
        self.floor = floor;
    }

    fn fold_line(&mut self, offset: u64, line: &str) {
        let Ok(ev) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { return };
        match ev["kind"].as_str() {
            Some("read") if ev["status"].as_str() == Some("READ") || ev["closed"].as_bool() == Some(true) => {
                if let (Some(seat), Some(ts)) = (ev["seat"].as_str().filter(|s| !s.is_empty()), ev["ts"].as_f64()) {
                    if ts >= self.floor {
                        let e = self.read_at.entry(seat.to_owned()).or_insert((0.0, offset));
                        if ts > e.0 { *e = (ts, offset); }
                    }
                }
            }
            Some("request") => {
                let at = ev["at"].as_f64().or_else(|| ev["ts"].as_f64()).unwrap_or(0.0);
                if at < self.floor { return; }
                let bucket = (at / 60.0).floor() as i64 * 60;
                let key = (ev["account"].as_str().or_else(|| ev["source"].as_str()).unwrap_or("").to_lowercase(), ev["model"].as_str().unwrap_or("").to_owned());
                let (state, why) = crate::tokencost::usage_measurement_state(&ev);
                if state != "counted" {
                    *self.excluded.entry(bucket).or_default().entry(why.unwrap_or_else(|| "unusable".into())).or_insert(0) += 1;
                    return;
                }
                let kinds = crate::tokencost::kinds_of(&ev["token_breakdown"]);
                let unc = kinds.get("uncached_input").copied().unwrap_or(0.0).max(0.0);
                let out_t = kinds.get("output_non_reasoning").copied().unwrap_or(0.0).max(0.0)
                    + kinds.get("output_reasoning").copied().unwrap_or(0.0).max(0.0);
                let (_, axes) = self.minutes.entry(bucket).or_insert_with(|| (offset, MinuteAxes::new()));
                let e = axes.entry(key).or_insert((0.0, 0.0, 0));
                e.0 += unc;
                e.1 += out_t;
                e.2 += 1;
                if ev["failed"].as_bool() == Some(true) {
                    let f = self.failed_minutes.entry(bucket).or_insert((offset, 0.0, 0.0, 0));
                    f.1 += unc;
                    f.2 += out_t;
                    f.3 += 1;
                } else if let Some(prov) = ev["provider"].as_str().filter(|s| !s.is_empty()) {
                    let (_, provs) = self.kept_providers.entry(bucket).or_insert_with(|| (offset, BTreeMap::new()));
                    *provs.entry(prov.to_owned()).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }
}

impl Checkpoint for MinutesFold {
    const KIND: &'static str = "proxy-usage-minutes";

    fn save(&self) -> Value {
        let mins: Vec<Value> = self.minutes.iter().map(|(&b, (off, axes))| {
            let rows: Vec<Value> = axes.iter().map(|((a, m), &(u, o, n))| json!([a, m, bits_json(u), bits_json(o), n])).collect();
            json!([b, off, rows])
        }).collect();
        let failed: Vec<Value> = self.failed_minutes.iter().map(|(&b, &(off, u, o, n))| {
            json!([b, off, bits_json(u), bits_json(o), n])
        }).collect();
        let kept_provs: Vec<Value> = self.kept_providers.iter().map(|(&b, (off, provs))| {
            let rows: Vec<Value> = provs.iter().map(|(p, &n)| json!([p, n])).collect();
            json!([b, off, rows])
        }).collect();
        let reads: Vec<Value> = self.read_at.iter().map(|(s, &(ts, off))| json!([s, bits_json(ts), off])).collect();
        let excluded: Vec<Value> = self.excluded.iter().map(|(&b, classes)| {
            let c: Map<String, Value> = classes.iter().map(|(k, &n)| (k.clone(), json!(n))).collect();
            json!([b, Value::Object(c)])
        }).collect();
        json!({"v": CHECKPOINT_V, "code_stamp": code_stamp(),
               "retain_bits": format!("{:x}", self.retain_bits), "slack_bits": format!("{:x}", self.slack_bits),
               "floor": bits_json(self.floor), "minutes_with_offsets": mins,
               "failed_minutes": failed, "kept_providers": kept_provs, "read_at": reads, "excluded": excluded})
    }

    fn load(doc: &Value) -> Option<Self> {
        let o = doc.as_object()?;
        if o.get("v")?.as_i64()? != CHECKPOINT_V { return None; }
        if o.get("code_stamp").and_then(Value::as_str) != Some(code_stamp()) { return None; }
        let (retain_bits, slack_bits, floor) = (u64::from_str_radix(o.get("retain_bits")?.as_str()?, 16).ok()?, u64::from_str_radix(o.get("slack_bits")?.as_str()?, 16).ok()?, bits_of(o.get("floor")?)?);
        let (mut minutes, mut failed_minutes, mut kept_providers, mut read_at) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
        for item in o.get("minutes_with_offsets")?.as_array()? {
            let a = item.as_array()?;
            let mut axes = MinuteAxes::new();
            for r in a.get(2)?.as_array()? {
                let r = r.as_array()?;
                axes.insert((r.first()?.as_str()?.into(), r.get(1)?.as_str()?.into()), (bits_of(r.get(2)?)?, bits_of(r.get(3)?)?, r.get(4)?.as_i64()?));
            }
            minutes.insert(a.first()?.as_i64()?, (a.get(1)?.as_u64()?, axes));
        }
        for item in o.get("failed_minutes")?.as_array()? {
            let a = item.as_array()?;
            failed_minutes.insert(a.first()?.as_i64()?, (a.get(1)?.as_u64()?, bits_of(a.get(2)?)?, bits_of(a.get(3)?)?, a.get(4)?.as_i64()?));
        }
        for item in o.get("kept_providers")?.as_array()? {
            let a = item.as_array()?;
            let mut provs = BTreeMap::new();
            for r in a.get(2)?.as_array()? {
                let r = r.as_array()?;
                provs.insert(r.first()?.as_str()?.into(), r.get(1)?.as_i64()?);
            }
            kept_providers.insert(a.first()?.as_i64()?, (a.get(1)?.as_u64()?, provs));
        }
        for item in o.get("read_at")?.as_array()? {
            let r = item.as_array()?;
            read_at.insert(r.first()?.as_str()?.into(), (bits_of(r.get(1)?)?, r.get(2)?.as_u64()?));
        }
        let mut excluded = BTreeMap::new();
        for item in o.get("excluded")?.as_array()? {
            let a = item.as_array()?;
            let classes: BTreeMap<String, i64> = a.get(1)?.as_object()?.iter().filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n))).collect();
            excluded.insert(a.first()?.as_i64()?, classes);
        }
        Some(Self { retain_bits, slack_bits, floor, minutes, failed_minutes, kept_providers, read_at, excluded })
    }

    fn rebase(&mut self, dropped: u64) -> bool {
        if self.minutes.values().any(|(o, _)| *o < dropped)
            || self.failed_minutes.values().any(|(o, _, _, _)| *o < dropped)
            || self.kept_providers.values().any(|(o, _)| *o < dropped)
            || self.read_at.values().any(|(_, o)| *o < dropped)
        {
            return false;
        }
        for (o, _) in self.minutes.values_mut() { *o -= dropped; }
        for (o, _, _, _) in self.failed_minutes.values_mut() { *o -= dropped; }
        for (o, _) in self.kept_providers.values_mut() { *o -= dropped; }
        for (_, o) in self.read_at.values_mut() { *o -= dropped; }
        true
    }
}

pub(crate) fn fold_minutes(root: &Path, s: &Settings, now: f64, slot: &mut Option<(LedgerCursor, MinutesFold)>) -> Option<Value> {
    let path = root.join("proxy-usage.jsonl");
    if !ledger_resume::has_ledger(&path) { return None; }
    let (retain_s, slack_s) = (s.number("proxyusage.axes_retain_s").unwrap_or(7_200.0), s.number("proxyusage.axes_slack_s").unwrap_or(1_800.0));
    let (floor, ckpt) = (now - retain_s - slack_s, checkpoint_path(&path, "proxy-usage-minutes"));
    if slot.is_none() { *slot = ledger_resume::load(&ckpt); }
    if let Some((_, f)) = slot.as_mut() {
        if floor < f.floor { *slot = None; } else { (f.retain_bits, f.slack_bits) = (retain_s.to_bits(), slack_s.to_bits()); f.prune(floor); }
    }
    pace_this_thread(s.number("seats.facts_cold_fold_mb_s").unwrap_or(8.0));
    let folded = fold_kept(&path, &ckpt, slot, Some(floor), || MinutesFold::new(retain_s, slack_s, floor), |f, off, line| f.fold_line(off, line));
    pace_this_thread(0.0);
    let bytes_folded = folded.ok()?;
    let (_, f) = slot.as_mut()?;
    f.prune(floor);
    let (mut reqs, mut unc, mut out_t, mut mins_doc) = (0i64, 0.0, 0.0, Map::new());
    for (&b, (_, axes)) in &f.minutes {
        let mut bm = Map::new();
        for ((a, m), &(u, o, n)) in axes { reqs += n; unc += u; out_t += o; bm.insert(format!("{a}/{m}"), json!([u, o, n])); }
        mins_doc.insert(b.to_string(), Value::Object(bm));
    }
    let (mut fail_reqs, mut fail_unc, mut fail_out) = (0i64, 0.0, 0.0);
    for &(_, u, o, n) in f.failed_minutes.values() {
        fail_unc += u;
        fail_out += o;
        fail_reqs += n;
    }
    let mut by_provider: BTreeMap<String, i64> = BTreeMap::new();
    for (_, provs) in f.kept_providers.values() {
        for (p, &n) in provs { *by_provider.entry(p.clone()).or_insert(0) += n; }
    }
    let provs_doc: Map<String, Value> = by_provider.into_iter().map(|(p, n)| (p, json!(n))).collect();
    let reads_doc: Map<String, Value> = f.read_at.iter().map(|(s, &(ts, _))| (s.clone(), json!(ts))).collect();
    // The counts that qualify the fold: how many request rows it read in this window, how many it counted, and every
    // excluded class named. `measured` is false only when rows were read and none was measurable, and `why` says so in
    // words: a bare 0 must never read as a confident measurement.
    let mut excluded: BTreeMap<String, i64> = BTreeMap::new();
    for classes in f.excluded.values() {
        for (k, &n) in classes { *excluded.entry(k.clone()).or_insert(0) += n; }
    }
    let excluded_total: i64 = excluded.values().sum();
    let rows_read = reqs + excluded_total;
    let measured = rows_read == 0 || reqs > 0;
    let why = if measured { Value::Null } else {
        Value::String(format!("no row carried a usable measurement: {rows_read} read, {excluded_total} excluded"))
    };
    Some(json!({"bytes_folded": bytes_folded, "total_requests": reqs, "total_uncached": unc, "total_output": out_t,
                "failed_requests": fail_reqs, "failed_uncached": fail_unc, "failed_output": fail_out,
                "requests_by_provider": provs_doc,
                "minutes": mins_doc, "read_at": reads_doc, "checkpoint": ckpt.to_string_lossy(),
                "request_rows_read": rows_read, "request_rows_counted": reqs, "request_rows_excluded": excluded_total,
                "excluded": excluded, "measured": measured, "why": why}))
}

pub(crate) fn publish_seat_facts(root: &Path, board: &Value, now: f64, s: &Settings, model_of: &dyn Fn(&str) -> Option<String>, accounts: Option<&crate::board::AccountReader>) {
    if !root.join(".state").is_dir() { return; }
    let names: Vec<String> = board["projects"].as_object().into_iter().flatten().flat_map(|(_, v)| v["seats"].as_array().into_iter().flatten())
        .filter_map(|r| r["seat"].as_str().map(str::to_owned)).collect();
    let on = accounts.map(|read| read(&names)).unwrap_or_default();
    let weeks = on.values().any(Result::is_ok).then(|| crate::autoswitch::read_json(&s.path(root, "planner.pace_record"), s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64).ok()).flatten();
    let mut seats = Map::new();
    let before = read_seat_facts_doc(root);
    let offs = crate::offboard::entries(s);
    for rows in board["projects"].as_object().into_iter().flatten().map(|(_, v)| v) {
        for r in rows["seats"].as_array().into_iter().flatten() {
            if let Some(name) = r["seat"].as_str() {
                let model = r["upstream_model"].as_str().map(str::trim).filter(|m| !m.is_empty() && *m != "UNKNOWN").map(str::to_owned)
                    .or_else(|| model_of(name));
                // The measured ceiling beside the authorization, when a pool or key measured it (a fallback ceiling is the
                // authorization itself, so it is not published as one): what the spawn door bounds the seat by.
                let ev = &r["effective_cap_evidence"];
                let measured = r["effective_cap"].as_i64().filter(|_| ev["fallback"] != true && ev["source"].is_string());
                // A seat whose family's meter is offboarded reads as offboarded, never as a live family (offboard.rs).
                let off = r["family"].as_str().and_then(|f| crate::offboard::hit(&offs, &[f]));
                // The places its helpers take of its limit, as the spawn door judges them, beside the one count they come from.
                let (alive, waiting) = (r["running"].as_i64(), r["parked"].as_i64());
                let taken = alive.map(|n| crate::ceilings::places_taken(r["effective_cap"].as_i64(), n, waiting, crate::ceilings::parked_x(s, Some(name), r["family"].as_str())));
                let mut row = json!({"family": if off.is_some() { json!("offboarded") } else { r["family"].clone() }, "model": model, "project": r["project"], "role": r["role"], "live": r["live"], "lanes_cap": r["cap"], "lanes_used": taken,
                    "helpers": {"working": alive.map(|n| n - waiting.unwrap_or(0)), "waiting": waiting, "alive": alive, "at": r["memo_age_s"].as_f64().map(|age| now - age)},
                    "lanes_ceiling": measured, "ceiling_source": if measured.is_some() { ev["source"].clone() } else { Value::Null }});
                if let Some(would) = r["planner_would_give"].as_u64().or_else(|| ev["parked_would"].as_u64()) {
                    row["planner_would_give"] = json!(would);
                }
                if ev["parked_on_admitting"] == true {
                    row["ceiling_parked"] = json!(true);
                }
                if measured.is_none() {
                    if let Some(why) = r["effective_why"].as_str().filter(|s| !s.is_empty()) {
                        row["ceiling_why"] = json!(why);
                        // A pool that did not read this round keeps the last ceiling it published; a parked seat's 0 and
                        // a word's count are not the pool's.
                        let prev = before.as_ref().map(|doc| &doc["seats"][name]).filter(|p| why.starts_with("pool ceiling UNKNOWN")
                            && p["ceiling_parked"] != true && !p["ceiling_source"].as_str().is_some_and(|s| s.starts_with("in force by a word")));
                        if let Some(last) = prev.and_then(|p| p["lanes_ceiling"].as_u64().or_else(|| p["ceiling_last"].as_u64())) {
                            row["ceiling_last"] = json!(last);
                        }
                    }
                }
                if board["door_b"]["pool_unread"].as_array().is_some_and(|a| a.iter().any(|x| x == name)) {
                    row["pool_unread"] = json!(true);
                }
                row["account"] = match on.get(name) {
                    Some(Ok((account, how))) => account_fact(weeks.as_ref(), account, how, now),
                    Some(Err(why)) => json!({"unknown": why}),
                    None => json!({"unknown": "no reader of its login is bound on this front"}),
                };
                if let Some(o) = off {
                    row["offboarded"] = json!({"meter": o.meter, "why": o.why, "was_family": r["family"]});
                }
                if r["step_at"].is_number() {
                    row["step_from"] = r["step_from"].clone();
                    row["step_at"] = r["step_at"].clone();
                }
                seats.insert(name.into(), row);
            }
        }
    }
    write_seat_facts(root, seats, Map::new(), None, now, now);
}

/// A seat's `account` as published: the pace record's own shortened label (the address itself is never written), when and how
/// it was verified, and what is left of its week, null when the pace record has no fresh reading of it.
fn account_fact(pace: Option<&Value>, account: &str, how: &str, now: f64) -> Value {
    let key = crate::autoswitch::rule::measured_key(account);
    let row = pace.and_then(|doc| doc["families"]["anthropic"]["fold"]["accounts"].as_array()).and_then(|rows| rows.iter().find(|row| row["key"] == key.as_str()));
    let fresh = pace.is_some_and(|doc| doc["fresh_until"].as_f64().is_some_and(|until| until >= now));
    let label = row.and_then(|row| row["label"].as_str()).map_or_else(|| {
        let (name, domain) = account.split_once('@').unwrap_or((account, "UNKNOWN"));
        format!("{}…@{domain}", name.chars().take(1).collect::<String>())
    }, str::to_owned);
    json!({"label": label, "how": how, "verified_at": now, "week_left_pct": row.filter(|row| fresh && row["state"] != "unread").map_or(Value::Null, |row| row["left_pct"].clone())})
}

/// Per-seat wordless account plan, unread ceiling reason, and parked-on-admitting flag from fresh `seat-facts.json`.
#[derive(Default)]
pub(crate) struct PublishedMeasuredDetails {
    pub(crate) without_word: BTreeMap<String, u64>,
    pub(crate) why: BTreeMap<String, String>,
    pub(crate) parked_on_admitting: std::collections::BTreeSet<String>,
}

/// Read wordless plan (`planner_would_give`), unread ceiling reason (`ceiling_why`), and parked-on-admitting marker
/// from fresh `seat-facts.json` (used by Door B's `MEASURED` decider in `fleetd-front` launch attempts).
pub(crate) fn published_measured_details(root: &Path, now: f64) -> PublishedMeasuredDetails {
    with_fresh_seat_facts(root, now, |seats| {
        let mut out = PublishedMeasuredDetails::default();
        for (name, f) in seats {
            if let Some(w) = f["planner_would_give"].as_u64() {
                out.without_word.insert(name.clone(), w);
            }
            if let Some(why) = f["ceiling_why"].as_str().filter(|s| !s.is_empty()) {
                out.why.insert(name.clone(), why.to_owned());
            }
            if f["ceiling_parked"] == true {
                out.parked_on_admitting.insert(name.clone());
            }
        }
        out
    })
}

/// When the board last published seat-facts.json.
pub(crate) fn published_at(root: &Path) -> Option<f64> {
    read_seat_facts_doc(root)?["at"].as_f64()
}

/// Each seat's published measured ceiling (`lanes_ceiling`, `ceiling_source`) while the file is within its own
/// `max_age_s` of `now`; empty when it is missing, unreadable or stale.
pub(crate) fn published_ceilings(root: &Path, now: f64) -> BTreeMap<String, (u64, String)> {
    with_fresh_seat_facts(root, now, |seats| {
        seats.iter().filter_map(|(name, f)| {
            let lanes = f["lanes_ceiling"].as_u64()?;
            Some((name.clone(), (lanes, f["ceiling_source"].as_str().unwrap_or("the board's measured ceiling").to_owned())))
        }).collect()
    })
}

/// Each seat's last published `lanes_ceiling` from `seat-facts.json` regardless of `max_age_s` (Door B Item 4:
/// without a fresh plan, fall back to the last published plan then default, never widen to the family word).
pub(crate) fn last_published_ceilings(root: &Path) -> BTreeMap<String, (u64, String)> {
    // fail-open-allow: absent or unreadable seat-facts.json falls back to default cap (1), never widens to family word
    let Some(doc) = read_seat_facts_doc(root) else { return BTreeMap::new() };
    doc["seats"].as_object().into_iter().flatten().filter_map(|(name, f)| {
        let lanes = f["lanes_ceiling"].as_u64().or_else(|| f["ceiling_last"].as_u64())?;
        Some((name.clone(), (lanes, f["ceiling_source"].as_str().unwrap_or("an earlier reading").to_owned())))
    }).collect()
}

/// Each seat's share as the last board gave it (beside a standing word, the one it would have without), and the one a
/// `capacity.lane_step_max` cut is measured from with its instant: {seat: (given, from, at)}, from the same fresh file. A
/// seat no board gave a share has none.
pub(crate) fn published_shares(root: &Path, now: f64) -> BTreeMap<String, (i64, Option<(i64, f64)>)> {
    with_fresh_seat_facts(root, now, |seats| {
        seats.iter().filter_map(|(name, f)| {
            let given = f["planner_would_give"].as_i64().or_else(|| f["lanes_ceiling"].as_i64())?;
            Some((name.clone(), (given, f["step_from"].as_i64().zip(f["step_at"].as_f64()))))
        }).collect()
    })
}

const SEAT_FACTS_CACHE_CAP: usize = 8;

type SeatFactsCacheEntry = (PathBuf, fleetd_infra::filecache::FileStamp, Arc<Value>, u64);

static SEAT_FACTS_CACHE: std::sync::OnceLock<Mutex<Vec<SeatFactsCacheEntry>>> = std::sync::OnceLock::new();

fn seat_facts_cache() -> &'static Mutex<Vec<SeatFactsCacheEntry>> {
    SEAT_FACTS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "planner.usagefold.seat_facts_cache",
                "usagefold.rs:SEAT_FACTS_CACHE",
                "SEAT_FACTS_CACHE_CAP",
            )
            .bound(SEAT_FACTS_CACHE_CAP);
            let Some(held) = SEAT_FACTS_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c.iter().map(|(_, _, _, sz)| *sz).sum();
                r.entries(c.len()).bytes(bytes)
            })])
        });
        Mutex::new(Vec::new())
    })
}

/// Stat-keyed settled read of `.state/rulehost/seat-facts.json` (0 bytes on warm calls, invalidates immediately on change).
fn read_seat_facts_doc(root: &Path) -> Option<Arc<Value>> {
    let path = root.join(".state/rulehost/seat-facts.json");
    let before = fleetd_infra::filecache::settled_file(&path);
    let cache = seat_facts_cache();
    if let Some((stamp, true)) = before {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _, _)| p == &path && *s == stamp) {
            let doc = Arc::clone(&held[pos].2);
            fleetd_infra::filecache::touch(&mut held, pos);
            return Some(doc);
        }
    }
    let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 8 << 20) else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _, _)| p != &path);
        return None;
    };
    let raw_len = bytes.len() as u64;
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _, _)| p != &path);
        return None;
    };
    let arc = Arc::new(doc);
    if let Some((stamp, true)) = before {
        if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(&mut held, SEAT_FACTS_CACHE_CAP, (path, stamp, Arc::clone(&arc), raw_len), |a, b| a.0 == b.0);
        } else {
            cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _, _)| p != &path);
        }
    } else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _, _)| p != &path);
    }
    Some(arc)
}

/// The seats of seat-facts.json while it is fresh, as an owned map.
pub(crate) fn fresh_seat_facts(root: &Path, now: f64) -> Map<String, Value> {
    with_fresh_seat_facts(root, now, Map::clone)
}

/// Borrow the seats map of `seat-facts.json` while it is within its own `max_age_s` of `now`; empty when missing,
/// unreadable, or stale.
fn with_fresh_seat_facts<R: Default>(root: &Path, now: f64, f: impl FnOnce(&Map<String, Value>) -> R) -> R {
    let Some(doc) = read_seat_facts_doc(root) else { return R::default() };
    let fresh = doc["at"].as_f64().zip(doc["max_age_s"].as_f64()).is_some_and(|(at, max)| (0.0..=max).contains(&(now - at)));
    match doc["seats"].as_object().filter(|_| fresh) {
        Some(seats) => f(seats),
        None => R::default(),
    }
}

pub(crate) fn publish_seat_facts_error(root: &Path, reason: &str, now: f64) {
    if !root.join(".state").is_dir() { return; }
    let path = root.join(".state/rulehost/seat-facts.json");
    let prev = match fleetd_infra::filecache::read_bounded(&path, 8 << 20) {
        Ok(b) => match fleetd_infra::json::decode::<Value>(&b) {
            Ok(doc) if doc.is_object() => Some(doc),
            _ => return,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    let seats = prev.as_ref().and_then(|p| p["seats"].as_object()).cloned().unwrap_or_default();
    let groups = prev.as_ref().and_then(|p| p["groups"].as_object()).cloned().unwrap_or_default();
    let at = prev.as_ref().and_then(|p| p["at"].as_f64()).unwrap_or(now);
    write_seat_facts(root, seats, groups, Some(reason), at, now);
}

fn write_seat_facts(root: &Path, seats: Map<String, Value>, groups: Map<String, Value>, last_error: Option<&str>, at: f64, now: f64) {
    let as_of = fleetd_infra::time::UtcTimestamp::from_unix_parts(at.max(0.0) as i64, 0).map(|t| t.format_utc_seconds());
    let next = json!({"v": 1, "version": "v1", "at": at, "as_of": as_of, "max_age_s": 900.0, "last_error": last_error, "seats": seats, "groups": groups});
    let path = root.join(".state/rulehost/seat-facts.json");
    if let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 8 << 20) {
        if let Ok(prev) = fleetd_infra::json::decode::<Value>(&bytes) {
            // A login verified again at a later minute is no change of a fact.
            let timeless = |doc: &Value| {
                let mut seats = doc["seats"].clone();
                for row in seats.as_object_mut().into_iter().flatten().map(|(_, row)| row) {
                    if let Some(account) = row["account"].as_object_mut() { account.remove("verified_at"); }
                }
                seats
            };
            if timeless(&prev) == timeless(&next) && prev["groups"] == next["groups"] && prev["last_error"] == next["last_error"] && prev["at"].as_f64().is_some_and(|a| now - a < 450.0) { return; }
        }
    }
    if let Some(parent) = path.parent() { let _ = fleetd_infra::fs::create_private_dirs(parent); }
    if let Ok(encoded) = fleetd_infra::json::encode(&next) { let _ = replace_atomic(&path, &encoded, ReplaceOptions { mode: 0o644 }); }
}

/// The clock job id of the seat-facts publisher's cadence.
pub const FACTS_PASS_ID: &str = "timer:pass:seat-facts";
pub const FACTS_PASS_DOC: &str = "the seat-facts publisher: the unfiltered capacity board every seats.facts_publish_s, on one worker thread \
                                  off duty 5's clock, whose pass writes <global>/.state/rulehost/seat-facts.json";

type FoldSlot = Arc<Mutex<Option<(LedgerCursor, MinutesFold)>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum LinkMark {
    Absent,
    Symlink {
        target: PathBuf,
        resolved: Option<(u64, u64)>,
    },
    Other(Option<fleetd_infra::tail::StatKey>),
}

impl LinkMark {
    fn of(path: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(path).unwrap_or_default();
                let resolved = std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
                Self::Symlink { target, resolved }
            }
            Ok(_) => Self::Other(fleetd_infra::tail::stat_key(path).ok().flatten()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::Absent,
            Err(_) => Self::Other(None),
        }
    }
}

pub(crate) struct FactsPass {
    root: PathBuf,
    sources: crate::board::Sources,
    fold: FoldSlot,
    go_fold: Arc<crate::goallowance::FoldSlot>,
    worker: Option<std::thread::JoinHandle<()>>,
    watched_link: Option<(PathBuf, LinkMark)>,
}

impl FactsPass {
    /// The first pass, one `seats.facts_publish_s` after mount, never at start: a restart over unchanged stores reads
    /// none of them (fleetd-front lifecycle.rs), and the file a running front wrote stays fresh for max_age_s across it.
    pub(crate) fn first(root: &Path) -> Duration {
        fleetd_infra::time::safe_duration_secs(Settings::load(root).ok().and_then(|s| s.number("seats.facts_publish_s")).unwrap_or(300.0).clamp(10.0, 900.0))
    }

    fn fleet_home_path(root: &Path) -> Option<PathBuf> {
        let s = Settings::load(root).ok()?;
        fleetd_seats::rehome::fleet_home(Some(&json!(s.text("accounts.fleet_home_path"))), root)
    }

    /// The switched fleet home's link: a switch of its account runs the pass at once, so no seat's facts name the account
    /// before it for a whole cadence.
    pub(crate) fn inputs(root: &Path) -> Vec<fleetd_bones::clock::Input> {
        Self::fleet_home_path(root).into_iter().map(fleetd_bones::clock::Input::File).collect()
    }

    pub(crate) fn new(root: &Path, sources: crate::board::Sources, fold: FoldSlot, go_fold: Arc<crate::goallowance::FoldSlot>) -> Self {
        let watched_link = Self::fleet_home_path(root).map(|p| {
            let mark = LinkMark::of(&p);
            (p, mark)
        });
        Self { root: root.to_path_buf(), sources, fold, go_fold, worker: None, watched_link }
    }
}

impl Body for FactsPass {
    fn wants(&mut self, trigger: &str) -> bool {
        let Some(raw) = trigger.strip_prefix("file:") else {
            return true;
        };
        let path = Path::new(raw);
        let now = LinkMark::of(path);
        if self.watched_link.as_ref().is_some_and(|(p, prev)| p == path && *prev == now) {
            return false;
        }
        self.watched_link = Some((path.to_path_buf(), now));
        true
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(Self::first(&self.root));
        if let Some((path, mark)) = &mut self.watched_link {
            *mark = LinkMark::of(path);
        }
        if self.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            return Outcome::Failed("the last seat-facts board pass is still running; none started".into());
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        let (root, sources, fold, go_fold) = (self.root.clone(), self.sources.clone(), Arc::clone(&self.fold), Arc::clone(&self.go_fold));
        let spawned = std::thread::Builder::new().name("seat-facts".into()).spawn(move || {
            fleetd_infra::dutyio::fold("seat-facts", || {
                let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
                let verb = crate::Verb { state_root: &root, caller: crate::Caller::default(), stdin: None, now, sources: &sources, deadline: None };
                let _ = crate::board::serve_held(&verb, &["--json".to_owned()], Some(Arc::clone(&fold)), Some(Arc::clone(&go_fold)), None);
            });
        });
        match spawned {
            Ok(w) => {
                self.worker = Some(w);
                Outcome::Changed
            }
            Err(e) => Outcome::Failed(format!("no seat-facts worker thread: {e}")),
        }
    }
}

impl MinutesFold {
    /// The minutes kept (by size alone) and the per-file read marks.
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, shallow_tree};
        fleetd_infra::heap::Reading::new("planner.usage_fold", "usagefold.rs:MinutesFold", "retained minutes")
            .entries(self.minutes.len() + self.read_at.len())
            .bytes(shallow_tree(&self.minutes) as u64 + bytes_of(&self.read_at))
    }
}

#[cfg(test)]
mod audit18_fail_open_state_tests {
    use super::*;

    #[test]
    fn a_measured_ceiling_is_published_and_read_back_only_while_fresh() {
        let dir = std::env::temp_dir().join(format!("usagefold-ceiling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let now = 1_700_000_000.0;
        let board = json!({"projects": {"p": {"seats": [
            {"seat": "h", "cap": 48, "running": 9, "effective_cap": 2,
             "effective_cap_evidence": {"source": "mode claude SIP: 12 lanes for 6 seats", "fallback": false}},
            {"seat": "q", "cap": 4, "running": 1, "effective_cap": 4,
             "effective_cap_evidence": {"source": "authorized cap 4", "fallback": true}},
            {"seat": "u", "cap": 3, "running": 0, "effective_cap": null, "effective_cap_evidence": {"source": null}}]}}});
        publish_seat_facts(&dir, &board, now, &Settings::from_doc(Map::new()), &|_| None, None);
        let read = published_ceilings(&dir, now + 60.0);
        let stale = published_ceilings(&dir, now + 3600.0);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read.get("h"), Some(&(2, "mode claude SIP: 12 lanes for 6 seats".to_owned())), "{read:?}");
        assert!(!read.contains_key("q") && !read.contains_key("u"), "a fallback or unread ceiling is not a measured one: {read:?}");
        assert!(stale.is_empty(), "a publication past its max_age_s bounds nothing: {stale:?}");
    }

    /// Each seat's own account is published by its label, when and how it was verified, with what is left of its week; one
    /// that is not proven is UNKNOWN with why. The address never reaches the file.
    #[test]
    fn a_seats_verified_account_is_published_by_label_and_an_unproven_one_is_unknown() {
        let dir = std::env::temp_dir().join(format!("usagefold-account-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let (now, s) = (1_700_000_000.0, Settings::load(&dir).unwrap());
        let key = crate::autoswitch::rule::measured_key("someone@example.com");
        std::fs::write(s.path(&dir, "planner.pace_record"), json!({"ts": now, "fresh_until": now + 60.0, "families": {"anthropic": {"fold": {"accounts": [
            {"key": key, "label": "s…@example.com", "state": "fresh", "left_pct": 37.0}]}}}}).to_string()).unwrap();
        let board = json!({"projects": {"p": {"seats": [{"seat": "a", "cap": 1}, {"seat": "b", "cap": 1}]}}});
        let read: crate::board::AccountReader = Arc::new(|_: &[String]| BTreeMap::from([
            ("a".to_owned(), Ok(("someone@example.com".to_owned(), "its process started after its home moved".to_owned()))),
            ("b".to_owned(), Err("its process started before that".to_owned())),
        ]));
        publish_seat_facts(&dir, &board, now, &s, &|_| None, Some(&read));
        let raw = std::fs::read_to_string(dir.join(".state/rulehost/seat-facts.json")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let doc: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["seats"]["a"]["account"], json!({"label": "s…@example.com", "how": "its process started after its home moved", "verified_at": now, "week_left_pct": 37.0}));
        assert_eq!(doc["seats"]["b"]["account"], json!({"unknown": "its process started before that"}));
        assert!(!raw.contains("someone@"), "{raw}");
    }

    #[test]
    fn audit18_publish_seat_facts_error_refuses_corrupt_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-usagefold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(".state/rulehost/seat-facts.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{corrupt-seat-facts").unwrap();

        publish_seat_facts_error(&dir, "board failed", 1_700_000_000.0);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            after, "{corrupt-seat-facts",
            "publish_seat_facts_error must not wipe corrupt/unreadable seat-facts.json with empty seats"
        );
    }

    #[test]
    fn facts_pass_ignores_target_dir_writes_but_wakes_on_symlink_retarget() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!(
            "usagefold-link-wants-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let profile_a = dir.join("profile-a");
        let profile_b = dir.join("profile-b");
        std::fs::create_dir_all(&profile_a).unwrap();
        std::fs::create_dir_all(&profile_b).unwrap();
        let link = dir.join("fleet-claude-home");
        symlink(&profile_a, &link).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({ "accounts.fleet_home_path": link.to_string_lossy() }).to_string(),
        )
        .unwrap();

        let fold: FoldSlot = Arc::new(Mutex::new(None));
        let go_fold: Arc<crate::goallowance::FoldSlot> = Arc::new(Mutex::new(None));
        let mut pass = FactsPass::new(&dir, crate::board::Sources::default(), fold, go_fold);
        let trigger = format!("file:{}", link.display());

        // Routine Claude write inside profile-a changes the target dir's mtime/ctime/size, NOT the symlink.
        std::fs::write(profile_a.join(".claude.json"), r#"{"numStartups":1}"#).unwrap();
        assert!(
            !pass.wants(&trigger),
            "writes inside the symlink target dir must not trigger seat-facts on 30s revalidate"
        );
        // Repeated revalidate wakes stay suppressed.
        std::fs::write(profile_a.join(".claude.json.2"), r#"{"numStartups":2}"#).unwrap();
        assert!(!pass.wants(&trigger), "repeated writes inside target dir must stay suppressed");

        // Non-file triggers (deadline / asked) always run.
        assert!(pass.wants("deadline"));
        assert!(pass.wants("asked"));

        // Actual account switch: atomically retarget the symlink to profile-b -> MUST wake immediately.
        let tmp_link = dir.join(".fleet-claude-home.tmp");
        symlink(&profile_b, &tmp_link).unwrap();
        std::fs::rename(&tmp_link, &link).unwrap();
        assert!(
            pass.wants(&trigger),
            "retargeting fleet-claude-home to another profile dir must wake seat-facts immediately"
        );
        // Once observed, further writes inside profile-b are suppressed again.
        std::fs::write(profile_b.join(".claude.json"), r#"{"numStartups":1}"#).unwrap();
        assert!(
            !pass.wants(&trigger),
            "writes inside the new target dir must not re-trigger seat-facts"
        );

        // Unlinking the symlink must also wake.
        std::fs::remove_file(&link).unwrap();
        assert!(pass.wants(&trigger), "unlinking fleet-claude-home must wake seat-facts");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: stuck: per-seat published_ceilings re-reads seat-facts.json uncached every seat every idle-seat tick
    #[test]
    fn published_ceilings_hits_settled_seat_facts_cache_and_invalidates_on_change() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("usagefold-ceil-cache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let now = 1_700_000_000.0;
        let seats: Vec<Value> = (0..60)
            .map(|i| {
                json!({
                    "seat": format!("seat-{i:02}"), "cap": 16, "running": 2, "effective_cap": 4,
                    "effective_cap_evidence": {"source": format!("mode claude SIP: padded reason {i:04} {}", "x".repeat(300)), "fallback": false}
                })
            })
            .collect();
        let board = json!({"projects": {"p": {"seats": seats}}});
        publish_seat_facts(&dir, &board, now, &Settings::from_doc(Map::new()), &|_| None, None);
        let sf = dir.join(".state/rulehost/seat-facts.json");
        assert!(std::fs::metadata(&sf).unwrap().len() > 20_000);
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        assert_eq!(published_ceilings(&dir, now + 30.0).get("seat-00").map(|(l, _)| *l), Some(4));
        #[cfg(target_os = "linux")]
        {
            let b0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            for _ in 0..30 {
                assert_eq!(published_ceilings(&dir, now + 30.0).get("seat-00").map(|(l, _)| *l), Some(4));
            }
            let warm = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b0);
            assert!(warm < 4096, "30 warm published_ceilings calls must hit seat-facts cache (< 4 KiB, got {warm} B)");
        }
        // Rewrite with a new ceiling and newer mtime: cache must invalidate immediately.
        let board2 = json!({"projects": {"p": {"seats": [
            {"seat": "seat-00", "cap": 16, "running": 2, "effective_cap": 7,
             "effective_cap_evidence": {"source": "mode claude OPEN", "fallback": false}}
        ]}}});
        publish_seat_facts(&dir, &board2, now + 60.0, &Settings::from_doc(Map::new()), &|_| None, None);
        assert_eq!(published_ceilings(&dir, now + 65.0).get("seat-00").map(|(l, _)| *l), Some(7));
        assert!(
            fleetd_infra::heap::registered().iter().any(|r| r.owner == "planner.usagefold.seat_facts_cache"),
            "seat-facts cache must register with heap census"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
