//! Seat wake, memory, capacity, value, idle-seat, rest-live, reserve-park & wall-park passes.

#![forbid(unsafe_code)]

use super::{clock_day_hm, compact_text, format_span, parse_ts_epoch, row_owner};
use fleetd_infra::time::pk_span;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::json;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ============================================================================
// 2. Seat Wake (`seatwake.py`)
// ============================================================================

pub const WAKE_HANDS: [&str; 6] = ["refused", "unknown", "failed", "capped", "unproven", "outside"];

pub fn is_rest_refusal(why: &str) -> bool {
    why.starts_with("RESTING (")
}

pub fn classify_wake_refusal(why: &str) -> (&'static str, &str) {
    if why.contains("UNKNOWN") {
        return ("unknown", why);
    }
    let quiet = is_rest_refusal(why)
        || ["rest", "desired-down", "stood down", "retired", "paused or frozen"]
            .iter()
            .any(|w| why.contains(w));
    (if quiet { "skip" } else { "refused" }, why)
}

pub fn first_turn_line(template: &str, seat: &str, width: Option<&str>, held: Option<i64>) -> String {
    let mut text = template.replace("{seat}", seat);
    if text.contains("{held}") || text.contains("{width}") {
        text = text
            .replace("{width}", width.unwrap_or("UNKNOWN"))
            .replace("{held}", &held.map_or_else(|| "?".to_string(), |h| h.to_string()));
    }
    text.trim().to_string()
}

/// Reserve one boot-try for `seat` in `seat-wake.json` under `LockGuard` + atomic replace.
pub fn reserve_boot_try(
    record_path: &Path,
    boot_id: &str,
    seat: &str,
    by: &str,
    now_iso: &str,
    cap: usize,
    lock_wait: Duration,
) -> Result<Result<(), String>, String> {
    if let Some(parent) = record_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let mut lock_os = record_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let _guard = LockGuard::exclusive_until(
        &PathBuf::from(lock_os),
        Instant::now() + lock_wait,
        Duration::from_millis(10),
    )
    .map_err(|e| format!("lock: {e}"))?;
    let mut doc: Value = match read_regular(record_path) {
        Ok(b) => json::decode(&b).map_err(|e| format!("decode: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"v": 1}),
        Err(e) => return Err(format!("read: {e}")),
    };
    let tries = doc.get("tries").and_then(Value::as_object);
    let same_boot = tries.and_then(|t| t.get("boot")).and_then(Value::as_str) == Some(boot_id);
    let mut seats_map = if same_boot {
        tries
            .and_then(|t| t.get("seats"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    let arr = seats_map
        .entry(seat.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let list = arr.as_array_mut().ok_or_else(|| "bad tries array".to_string())?;
    if by != "hand" && list.len() >= cap {
        let last = list.last().and_then(Value::as_object);
        let at = last.and_then(|l| l.get("at")).and_then(Value::as_str).unwrap_or("?");
        let last_by = last.and_then(|l| l.get("by")).and_then(Value::as_str).unwrap_or("?");
        return Ok(Err(format!(
            "started {} time(s) this boot (fleet_wake.resume_tries_per_boot {cap}), the last at {at} by {last_by}, and it is not up",
            list.len()
        )));
    }
    list.push(json!({"at": now_iso, "by": by}));
    doc["tries"] = json!({"boot": boot_id, "seats": seats_map});
    let mut bytes = json::encode(&doc).map_err(|e| format!("encode: {e}"))?;
    bytes.push(b'\n');
    replace_atomic(record_path, &bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("write: {e}"))?;
    Ok(Ok(()))
}

// ============================================================================
// 3. Seat Memory (`seatmem.py`)
// ============================================================================

pub const SEAT_MEM_CEILING_KEY: &str = "seats.memory_ceiling_mb";

/// Parse `<family>=<MB>` ceiling words into `{family: KiB}`.
pub fn memory_ceilings(words: &[&str]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for word in words {
        let Some((name, val)) = word.split_once('=') else { continue };
        let name = name.trim();
        let Some(mb) = py_int(val).filter(|mb| *mb > 0) else { continue };
        let mb = mb as u64;
        if !name.is_empty() {
            out.insert(name.to_string(), mb * 1024);
        }
    }
    out
}

/// A JSON number as Python's `str` prints it: an integer bare, a float with its `.0`.
fn py_number_str(v: &Value) -> String {
    match v.as_i64() {
        Some(n) if !v.is_f64() => n.to_string(),
        _ => {
            let f = v.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 && f.is_finite() { format!("{f:.1}") } else { f.to_string() }
        }
    }
}

/// Python `int(text)` over a decimal string: surrounding whitespace, an optional sign, digits a single `_` may separate.
fn py_int(text: &str) -> Option<i64> {
    let s = text.trim();
    let (neg, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let v = body.chars().filter(|c| *c != '_').collect::<String>().parse::<i64>().ok()?;
    Some(if neg { -v } else { v })
}

/// Sum `VmRSS` + `VmSwap` (KiB) from Linux `/proc/<pid>/status` text.
pub fn memory_kb_from_status(status_text: &str) -> Option<u64> {
    let (mut rss, mut swap) = (None, 0u64);
    for line in status_text.lines() {
        let Some((k, rest)) = line.split_once(':') else { continue };
        if k == "VmRSS" || k == "VmSwap" {
            let n: u64 = rest.split_whitespace().next()?.parse().ok()?;
            if k == "VmRSS" { rss = Some(n); } else { swap = n; }
        }
    }
    rss.map(|r| r + swap)
}

#[derive(Clone, Debug, Default)]
pub struct SeatMemState {
    pub seats: BTreeMap<String, (f64, Value)>,
    /// (the pass's time, {seat: {kb, ceiling_kb, why}}) of the seats the last pass read at or over their ceiling.
    pub now: Option<(f64, BTreeMap<String, Value>)>,
}

impl SeatMemState {
    /// The memory bound's last pass: the seats it read at or over their ceiling and why each was not relaunched.
    pub fn set_now(&mut self, at: f64, seats: BTreeMap<String, Value>) {
        self.now = Some((at, seats));
    }

    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        self.seats.insert(seat.to_string(), (ev_at, data.clone()));
    }

    pub fn query(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "seat-memory: {} seat(s) asked, recycled or held for passing their family's ceiling ({SEAT_MEM_CEILING_KEY})",
            self.seats.len()
        )];
        let mb = |v: Option<i64>| v.map_or_else(|| "?".into(), |kb| (kb / 1024).to_string());
        for (seat, (at, d)) in &self.seats {
            let action = d.get("action").and_then(Value::as_str).unwrap_or("");
            let pid = d.get("pid").and_then(Value::as_i64).map_or_else(|| "?".into(), |p| p.to_string());
            if action == "recycled" {
                let new_pid = d.get("new_pid").and_then(Value::as_i64).map_or_else(|| "?".into(), |p| p.to_string());
                lines.push(format!(
                    "  {seat:<26} recycled {}: pid {pid} {} MB -> pid {new_pid} {} MB, listener {}",
                    clock_day_hm(*at),
                    mb(d.get("before_kb").and_then(Value::as_i64)),
                    mb(d.get("after_kb").and_then(Value::as_i64)),
                    d.get("listener").and_then(Value::as_str).unwrap_or("UNKNOWN")
                ));
            } else {
                lines.push(format!(
                    "  {seat:<26} {action} {}: pid {pid} at {} MB over {} MB: {}",
                    clock_day_hm(*at),
                    mb(d.get("kb").and_then(Value::as_i64)),
                    mb(d.get("ceiling_kb").and_then(Value::as_i64)),
                    d.get("said").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
        if let Some((at, seats)) = &self.now {
            for (seat, d) in seats {
                lines.push(format!(
                    "  {seat:<26} now {}: {} MB over {} MB: {}",
                    clock_day_hm(*at),
                    mb(d.get("kb").and_then(Value::as_i64)),
                    mb(d.get("ceiling_kb").and_then(Value::as_i64)),
                    d.get("why").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
        lines
    }
}

// ============================================================================
// 4. Seat Capacity (`seatcapacity.py`)
// ============================================================================

pub const OPEN_TASK_STATUSES: [&str; 6] = ["open", "active", "triage", "todo", "in_progress", "claimed"];

#[derive(Clone, Debug, PartialEq)]
pub struct QueueEntry {
    pub kind: String,
    pub id: String,
    pub label: String,
    pub at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeatCapacityReading {
    pub cap: Option<i64>,
    pub cap_source: Option<String>,
    pub cap_why: Option<String>,
    pub queue: Option<Vec<QueueEntry>>,
    pub queue_why: Option<String>,
    pub first: Option<QueueEntry>,
}

/// Compute a seat's routing queue from task rows, dispatch rows, and running lane rows.
pub fn compute_seat_queue(
    seat: &str,
    lane_rows: &[Value],
    task_rows: Option<&BTreeMap<String, Value>>,
    task_why: Option<&str>,
    dispatch_rows: Option<&[Value]>,
    dispatch_why: Option<&str>,
) -> (Option<Vec<QueueEntry>>, Option<String>) {
    let running_rows: BTreeSet<String> = lane_rows
        .iter()
        .filter(|r| r.get("running").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| r.get("row").and_then(Value::as_str).map(str::to_lowercase))
        .collect();
    let running_names: BTreeSet<String> = lane_rows
        .iter()
        .filter(|r| r.get("running").and_then(Value::as_bool) == Some(true))
        .flat_map(|r| {
            ["branch", "label"]
                .into_iter()
                .filter_map(move |k| r.get(k).and_then(Value::as_str).map(String::from))
        })
        .collect();
    let want = seat.to_lowercase();
    let claim_mark = format!("claimed:{want}");
    let mut entries = Vec::new();
    let mut whys = Vec::new();
    let mut read_any = false;

    match task_rows {
        None => whys.push(task_why.unwrap_or("the task fold did not read").to_string()),
        Some(rows) => {
            read_any = true;
            if let Some(w) = task_why.filter(|s| !s.is_empty()) {
                whys.push(w.to_string());
            }
            let mut held: Vec<(&String, &Value)> = rows
                .iter()
                .filter(|(id, row)| {
                    let st = row.get("status").and_then(Value::as_str).unwrap_or("");
                    if !OPEN_TASK_STATUSES.contains(&st) {
                        return false;
                    }
                    let owned = row_owner(row).is_some_and(|o| o.to_lowercase() == want);
                    let claimed = row
                        .get("refs")
                        .and_then(Value::as_array)
                        .is_some_and(|refs| {
                            refs.iter()
                                .filter_map(Value::as_str)
                                .any(|r| r.to_lowercase() == claim_mark)
                        });
                    (owned || claimed) && !running_rows.contains(&id.to_lowercase())
                })
                .collect();
            held.sort_by(|(id_a, a), (id_b, b)| {
                let ta = a.get("ts").or_else(|| a.get("created")).and_then(parse_ts_epoch).unwrap_or(0.0);
                let tb = b.get("ts").or_else(|| b.get("created")).and_then(parse_ts_epoch).unwrap_or(0.0);
                ta.total_cmp(&tb).then_with(|| id_a.cmp(id_b))
            });
            for (id, row) in held {
                let label: String = row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(id.as_str())
                    .chars()
                    .take(80)
                    .collect();
                entries.push(QueueEntry {
                    kind: "task".into(),
                    id: id.clone(),
                    label,
                    at: row.get("ts").or_else(|| row.get("created")).and_then(parse_ts_epoch),
                });
            }
        }
    }

    match dispatch_rows {
        None => whys.push(dispatch_why.unwrap_or("no dispatch fold is bound here").to_string()),
        Some(drows) => {
            read_any = true;
            let mut open: Vec<&Value> = drows
                .iter()
                .filter(|d| {
                    let st = d.get("status").and_then(Value::as_str).unwrap_or("open");
                    let recip = d.get("recipient").and_then(Value::as_str).unwrap_or("").to_lowercase();
                    let lane = d.get("lane").and_then(Value::as_str).unwrap_or("");
                    let did = d.get("id").and_then(Value::as_str).unwrap_or("");
                    matches!(st, "open" | "held")
                        && recip == want
                        && !running_names.contains(lane)
                        && !running_rows.contains(&did.to_lowercase())
                })
                .collect();
            open.sort_by(|a, b| {
                let ka = (
                    a.get("ts").and_then(Value::as_str).unwrap_or(""),
                    a.get("id").and_then(Value::as_str).unwrap_or(""),
                );
                let kb = (
                    b.get("ts").and_then(Value::as_str).unwrap_or(""),
                    b.get("id").and_then(Value::as_str).unwrap_or(""),
                );
                ka.cmp(&kb)
            });
            for d in open {
                let lane = d
                    .get("lane")
                    .or_else(|| d.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let id = d.get("id").and_then(Value::as_str).unwrap_or(lane).to_string();
                entries.push(QueueEntry {
                    kind: "dispatch".into(),
                    id,
                    label: lane.chars().take(80).collect(),
                    at: d.get("ts").and_then(parse_ts_epoch),
                });
            }
        }
    }

    if !read_any {
        return (None, Some(if whys.is_empty() { "no queue source read".into() } else { whys.join("; ") }));
    }
    (Some(entries), (!whys.is_empty()).then(|| whys.join("; ")))
}

// ============================================================================
// 5. Seat Value (`seatvalue.py`)
// ============================================================================

pub const UNATTRIBUTED_SEAT: &str = "(unattributed)";

#[derive(Clone, Debug, Default)]
pub struct ValueCounts {
    pub lands: i64,
    pub inferred_lands: i64,
    pub closed_rows: i64,
    pub reds: i64,
    pub reverts: i64,
    pub walls: i64,
    pub wall_seconds: f64,
    pub open_walls: i64,
    pub wall_starts: f64,
    pub walls_unknown: i64,
}

impl ValueCounts {
    fn add(&mut self, other: &ValueCounts) {
        self.lands += other.lands;
        self.inferred_lands += other.inferred_lands;
        self.closed_rows += other.closed_rows;
        self.reds += other.reds;
        self.reverts += other.reverts;
        self.walls += other.walls;
        self.wall_seconds += other.wall_seconds;
        self.open_walls += other.open_walls;
        self.wall_starts += other.wall_starts;
        self.walls_unknown += other.walls_unknown;
    }

    fn sub(&mut self, other: &ValueCounts) {
        self.lands -= other.lands;
        self.inferred_lands -= other.inferred_lands;
        self.closed_rows -= other.closed_rows;
        self.reds -= other.reds;
        self.reverts -= other.reverts;
        self.walls -= other.walls;
        self.wall_seconds -= other.wall_seconds;
        self.open_walls -= other.open_walls;
        self.wall_starts -= other.wall_starts;
        self.walls_unknown -= other.walls_unknown;
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeclaredPrice {
    pub price_month: Option<f64>,
    pub price_text: Option<String>,
    pub plan: Option<String>,
    pub vendor: Option<String>,
}

type ProfileKey = (Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, bool);

#[derive(Clone, Debug)]
pub struct SeatValueState {
    pub seats: BTreeMap<String, ValueCounts>,
    pub contributions: BTreeMap<(String, String), (String, ValueCounts)>,
    pub lands: BTreeMap<String, Value>,
    pub attribution: BTreeMap<String, Value>,
    pub prices: BTreeMap<String, DeclaredPrice>,
    pub plan_prices: BTreeMap<(String, String), Option<DeclaredPrice>>,
    pub profiles: BTreeMap<String, BTreeMap<ProfileKey, i64>>,
    pub land_profiles: BTreeMap<String, (String, ProfileKey)>,
    pub wall_seats: BTreeMap<String, (String, String)>,
    pub mood: BTreeMap<String, (f64, String, Option<String>)>,
    pub gaps: BTreeMap<String, String>,
    pub review_why: Option<String>,
    pub reviews: Option<BTreeMap<String, serde_json::Map<String, Value>>>,
}

impl Default for SeatValueState {
    fn default() -> Self {
        Self {
            seats: BTreeMap::new(),
            contributions: BTreeMap::new(),
            lands: BTreeMap::new(),
            attribution: BTreeMap::new(),
            prices: BTreeMap::new(),
            plan_prices: BTreeMap::new(),
            profiles: BTreeMap::new(),
            land_profiles: BTreeMap::new(),
            wall_seats: BTreeMap::new(),
            mood: BTreeMap::new(),
            gaps: BTreeMap::new(),
            review_why: Some("review finding/confirmation owner is not yet bound".into()),
            reviews: None,
        }
    }
}

impl SeatValueState {
    fn replace(&mut self, kind: &str, id: &str, seat: Option<&str>, counts: ValueCounts) {
        let key = (kind.to_string(), id.to_string());
        if let Some((old_seat, old_counts)) = self.contributions.get(&key).cloned() {
            self.seats.entry(old_seat).or_default().sub(&old_counts);
        }
        let name = seat.unwrap_or(UNATTRIBUTED_SEAT).to_string();
        self.seats.entry(name.clone()).or_default().add(&counts);
        self.contributions.insert(key, (name, counts));
    }

    fn fold_land(&mut self, sha: &str) {
        let Some(row) = self.lands.get(sha).cloned() else { return };
        let identity = row.get("identity").and_then(Value::as_object);
        let inferred = self.attribution.get(sha).and_then(Value::as_object);
        let recorded_seat = identity
            .and_then(|i| i.get("seat").and_then(Value::as_str))
            .or_else(|| row.get("by").and_then(Value::as_str));
        let inferred_seat = inferred.and_then(|i| i.get("seat").and_then(Value::as_str));
        let seat = recorded_seat.or(inferred_seat).map(str::to_string);
        let mut guessed = identity.and_then(|i| i.get("inferred").and_then(Value::as_bool)) == Some(true);
        let can_enrich = inferred_seat.is_some_and(|s| recorded_seat.is_none() || recorded_seat == Some(s));
        if can_enrich && recorded_seat.is_none() && inferred_seat.is_some_and(|s| !s.is_empty()) {
            guessed = true;
        }
        let mut field = |name: &str| -> Option<String> {
            if let Some(v) = identity.and_then(|i| i.get(name)).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Some(v.to_string());
            }
            if can_enrich {
                if let Some(v) = inferred.and_then(|i| i.get(name)).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    if name != "seat" || recorded_seat.is_none() {
                        guessed = true;
                        return Some(v.to_string());
                    }
                }
            }
            None
        };
        let pkey: ProfileKey = (field("harness"), field("provider"), field("model"), field("account"), field("plan"), guessed);
        self.replace("land", sha, seat.as_deref(), ValueCounts { lands: 1, inferred_lands: i64::from(guessed), ..Default::default() });
        if let Some((old_seat, old_key)) = self.land_profiles.get(sha).cloned() {
            if let Some(cnt) = self.profiles.get_mut(&old_seat).and_then(|m| m.get_mut(&old_key)) {
                *cnt -= 1;
            }
        }
        let name = seat.unwrap_or_else(|| UNATTRIBUTED_SEAT.to_string());
        *self.profiles.entry(name.clone()).or_default().entry(pkey.clone()).or_insert(0) += 1;
        self.land_profiles.insert(sha.to_string(), (name, pkey));
    }

    pub fn apply(&mut self, ev_type: &str, ev_at: f64, data: &Value) {
        match ev_type {
            "land.cost" => {
                if let Some(sha) = data.get("sha").and_then(Value::as_str) {
                    let mut row = data.clone();
                    if let Some(m) = row.as_object_mut() {
                        m.insert("at".into(), json!(ev_at));
                    }
                    self.lands.insert(sha.to_string(), row);
                    self.fold_land(sha);
                }
            }
            "land.pushed" => {
                if let Some(sha) = data.get("new").and_then(Value::as_str) {
                    for commit in data.get("commits").and_then(Value::as_array).into_iter().flatten() {
                        if commit.get("sha").and_then(Value::as_str) != Some(sha) {
                            continue;
                        }
                        let trailer = commit.get("seat_trailer").and_then(Value::as_str).unwrap_or("");
                        let seats: BTreeSet<&str> = trailer.lines().map(str::trim).filter(|s| fleetd_infra::seat_name::valid_name(s)).collect();
                        if seats.len() == 1 {
                            let seat = seats.into_iter().next().unwrap_or_default();
                            self.attribution.entry(sha.to_string()).or_insert_with(|| {
                                json!({"sha": sha, "seat": seat, "inferred": true, "evidence": [format!("git Fleet-Seat trailer:{sha}")]})
                            });
                        }
                    }
                    self.lands.entry(sha.to_string()).or_insert_with(|| {
                        json!({"sha": sha, "at": ev_at, "range": {"base": data.get("old").cloned().unwrap_or(Value::Null), "head": sha}})
                    });
                    self.fold_land(sha);
                }
            }
            "seat.value_prices" => {
                let accounts = data.get("accounts").and_then(Value::as_object);
                self.prices = BTreeMap::new();
                self.plan_prices = BTreeMap::new();
                for (account, value) in accounts.into_iter().flatten() {
                    let text = |k: &str| value.get(k).and_then(Value::as_str).map(str::to_owned);
                    let price = value.get("price_month").filter(|v| v.is_number());
                    let declared = DeclaredPrice {
                        price_month: price.and_then(Value::as_f64),
                        price_text: price.map(py_number_str),
                        plan: text("plan"),
                        vendor: text("vendor"),
                    };
                    if let (Some(vendor), Some(plan)) = (declared.vendor.clone(), declared.plan.clone()) {
                        let key = (vendor, plan);
                        let slot = if self.plan_prices.contains_key(&key) { None } else { Some(declared.clone()) };
                        self.plan_prices.insert(key, slot);
                    }
                    self.prices.insert(account.clone(), declared);
                }
                self.gaps.remove("prices");
                if let Some(why) = data.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.gaps.insert("prices".into(), why.to_owned());
                }
            }
            "review.findings" => {
                if let Some(seats) = data.get("seats").and_then(Value::as_object) {
                    self.reviews = Some(seats.iter().map(|(k, v)| (k.clone(), v.as_object().cloned().unwrap_or_default())).collect());
                    self.review_why = data.get("why").and_then(Value::as_str).map(str::to_owned);
                    for name in seats.keys() {
                        self.seats.entry(name.clone()).or_default();
                    }
                    self.gaps.remove("review-findings");
                }
            }
            "seat.value_attribution" => {
                if let Some(sha) = data.get("sha").and_then(Value::as_str) {
                    self.attribution.insert(sha.to_string(), data.clone());
                    if self.lands.contains_key(sha) {
                        self.fold_land(sha);
                    }
                }
            }
            "keeper.episode" => {
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    let rev = data.get("revert").and_then(Value::as_bool).unwrap_or(false)
                        || data.get("state").and_then(Value::as_str) == Some("REVERTED");
                    self.replace(
                        "red",
                        id,
                        data.get("seat").and_then(Value::as_str),
                        ValueCounts { reds: 1, reverts: i64::from(rev), ..Default::default() },
                    );
                }
            }
            "follow.record" => {
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    let closed = data.get("state").and_then(Value::as_str) == Some("done") && id.starts_with("task/");
                    self.replace(
                        "task",
                        id,
                        data.get("owner").and_then(Value::as_str),
                        ValueCounts { closed_rows: i64::from(closed), ..Default::default() },
                    );
                }
            }
            "seat.wall_park" => {
                let seat = data.get("seat").and_then(Value::as_str);
                if let Some(wall) = data.get("wall_park").and_then(Value::as_object) {
                    if let (Some(id), Some(s)) = (wall.get("id").and_then(Value::as_str), seat) {
                        self.wall_seats.insert(s.to_string(), ("wall".into(), id.to_string()));
                        let start = wall.get("observed_at").and_then(Value::as_f64).filter(|x| x.is_finite());
                        let end = wall.get("ended_at").and_then(Value::as_f64).filter(|x| x.is_finite());
                        let ended = start.zip(end).filter(|(a, b)| b >= a);
                        let active = start.is_some() && end.is_none();
                        let counts = ValueCounts {
                            walls: 1,
                            wall_seconds: ended.map_or(0.0, |(a, b)| b - a),
                            open_walls: i64::from(active),
                            wall_starts: if active { start.unwrap_or(0.0) } else { 0.0 },
                            walls_unknown: i64::from(!(active || ended.is_some())),
                            ..Default::default()
                        };
                        self.replace("wall", id, Some(s), counts);
                    }
                } else if let Some(s) = seat {
                    if let Some((k, id)) = self.wall_seats.remove(s) {
                        if self.contributions.get(&(k.clone(), id.clone())).is_some_and(|(_, c)| c.open_walls > 0) {
                            self.replace(&k, &id, Some(s), ValueCounts { walls: 1, walls_unknown: 1, ..Default::default() });
                        }
                    }
                }
            }
            "seat.value_mood" => {
                if let (Some(seat), Some(word)) = (
                    data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    data.get("word").and_then(Value::as_str).filter(|s| !s.is_empty()),
                ) {
                    self.seats.entry(seat.to_string()).or_default();
                    let prev_at = self.mood.get(seat).map_or(f64::NEG_INFINITY, |(t, _, _)| *t);
                    if ev_at >= prev_at {
                        let lane = data.get("lane").and_then(Value::as_str).map(String::from);
                        self.mood.insert(seat.to_string(), (ev_at, word.to_string(), lane));
                    }
                }
            }
            "source.gap" => {
                if let Some(src) = data.get("source").and_then(Value::as_str) {
                    let why = data.get("why").and_then(Value::as_str).unwrap_or("source gap");
                    self.gaps.insert(src.to_string(), why.to_string());
                }
            }
            _ => {}
        }
    }

    pub fn query(&self, seat_filter: Option<&str>, now: f64) -> Vec<String> {
        let mut lines = vec![
            "seat-value: observed resident facts; gaps can undercount; closed rows are native task rows only; UNKNOWN is not zero".into(),
        ];
        let review_gap = self.review_why.clone().or_else(|| self.gaps.get("review-findings").cloned());
        let bound = self.reviews.is_some();
        let mut unknown_reviews = false;
        let unknown = |v: Option<i64>| v.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
        for (name, c) in &self.seats {
            if seat_filter.is_some_and(|f| f != name) {
                continue;
            }
            let hours = if c.walls_unknown > 0 {
                "UNKNOWN".to_string()
            } else {
                let sec = c.wall_seconds + (now * c.open_walls as f64 - c.wall_starts).max(0.0);
                format!("{:.2}", sec / 3600.0)
            };
            let mood_str = match self.mood.get(name) {
                Some((_, word, Some(lane))) => format!("{word} (lane {lane})"),
                Some((_, word, None)) => word.clone(),
                None => "UNKNOWN".into(),
            };
            let review = self.reviews.as_ref().and_then(|r| r.get(name));
            let count = |k: &str| review.and_then(|m| m.get(k)).and_then(Value::as_i64).unwrap_or(0);
            let (known_raised, known_upheld) = (count("known_raised"), count("known_upheld"));
            let (unknown_raised, unknown_upheld) = (count("unknown_raised_rows"), count("unknown_upheld_rows"));
            unknown_reviews = unknown_reviews || unknown_raised != 0 || unknown_upheld != 0;
            let clean = bound && review_gap.is_none();
            let raised = (clean && unknown_raised == 0).then_some(known_raised);
            let upheld = (clean && unknown_upheld == 0).then_some(known_upheld);
            lines.push(format!(
                "  {name}: {} lands ({} inferred), {} tasks closed, {} reds, {} reverts, {} walls, {hours} hours; mood {mood_str}; review raised/upheld {}/{}",
                c.lands, c.inferred_lands, c.closed_rows, c.reds, c.reverts, c.walls, unknown(raised), unknown(upheld)
            ));
            if raised.is_none() || upheld.is_none() {
                let b = |v: i64| unknown(bound.then_some(v));
                lines.push(format!(
                    "    review known raised/upheld {}/{}; unknown raised/upheld rows {}/{}",
                    b(known_raised), b(known_upheld), b(unknown_raised), b(unknown_upheld)
                ));
            }
            if let Some(profs) = self.profiles.get(name) {
                for (pkey, &lands) in profs {
                    if lands == 0 { continue; }
                    let (harness, provider, model, account, plan, inferred) = pkey;
                    let mut declared = account.as_ref().and_then(|a| self.prices.get(a));
                    if declared.is_none() {
                        if let (Some(p), Some(pl)) = (provider.as_ref().filter(|s| !s.is_empty()), plan.as_ref().filter(|s| !s.is_empty())) {
                            declared = self.plan_prices.get(&(p.clone(), pl.clone())).and_then(Option::as_ref);
                        }
                    }
                    let (amount, basis) = match declared {
                        Some(d) => (d.price_text.clone().unwrap_or_else(|| "UNKNOWN".into()), "current declared inventory; not historical spend"),
                        None => ("UNKNOWN".to_owned(), "unknown"),
                    };
                    lines.push(format!(
                        "    {} / {}; account {}; plan {}; monthly price {amount} ({basis}){}",
                        harness.as_deref().unwrap_or("UNKNOWN"),
                        model.as_deref().unwrap_or("UNKNOWN"),
                        account.as_deref().unwrap_or("UNKNOWN"),
                        plan.as_deref().unwrap_or("UNKNOWN"),
                        if *inferred { "; inferred metadata" } else { "" }
                    ));
                }
            }
        }
        let mut gaps = self.gaps.clone();
        if review_gap.is_some() || unknown_reviews {
            gaps.insert(
                "review".into(),
                review_gap.unwrap_or_else(|| "some finding counts or findings-answered confirmations are UNKNOWN".into()),
            );
        }
        let gap_str = gaps.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("; ");
        lines.push(format!("  gaps: {gap_str}"));
        lines
    }
}

// ============================================================================
// 6. Idle Seat & Reader (`idleseat.py` + `idleseatread.py`)
// ============================================================================

pub const IDLE_SEAT_PREFIX: &str = "idle-seat/";
pub const IDLE_SEAT_CAP_PREFIX: &str = "idle-seat-cap/";

trait RowFields {
    fn field(&self, key: &str) -> Option<&Value>;
}

impl RowFields for Value {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

impl RowFields for Map<String, Value> {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

fn canonical_seat<'a>(name: &'a str, seat_aliases: &'a BTreeMap<String, String>) -> &'a str {
    if seat_aliases.is_empty() {
        return name;
    }
    seat_aliases
        .get(&name.to_lowercase())
        .map(String::as_str)
        .unwrap_or(name)
}

fn same_seat(a: &str, b: &str, seat_aliases: &BTreeMap<String, String>) -> bool {
    a.eq_ignore_ascii_case(b)
        || canonical_seat(a, seat_aliases).eq_ignore_ascii_case(canonical_seat(b, seat_aliases))
}

/// A proposal survives handoffs, project moves, seat renames, and machine trunk proofs. Only the
/// proposing seat's (or its rename-lineage alias's) current request to this project's lead waits on
/// confirmation, not its other claimants.
pub fn awaiting_close_confirmation(
    row: &Map<String, Value>,
    seat: &str,
    seat_aliases: &BTreeMap<String, String>,
    project_matches: impl FnMut(&str) -> bool,
) -> bool {
    awaiting_close_fields_with(row, seat, seat_aliases, project_matches)
}

fn awaiting_close_fields_with(
    row: &impl RowFields,
    seat: &str,
    seat_aliases: &BTreeMap<String, String>,
    mut project_matches: impl FnMut(&str) -> bool,
) -> bool {
    let Some(proposal) = row.field("close_proposal") else {
        return false;
    };
    let proposal_matches = proposal["project"]
        .as_str()
        .is_some_and(&mut project_matches)
        && proposal["by"]
            .as_str()
            .is_some_and(|by| same_seat(by, seat, seat_aliases));
    if !proposal_matches {
        return false;
    }
    match row.field("ev").and_then(Value::as_str) {
        Some("close_proposal") => row
            .field("by")
            .and_then(Value::as_str)
            .is_some_and(|by| same_seat(by, seat, seat_aliases)),
        Some("observed") => {
            // Machine trunk proof (`observed.rank == "measured"`) stamps top-level `ev` and `by`
            // without retiring an open close proposal. CLI observations (`rank == "told"`), unranked
            // observations, and any comment posted after `close_proposal.at` still supersede it.
            let Some(observed) = row.field("observed").and_then(Value::as_object) else {
                return false;
            };
            if observed.get("rank").and_then(Value::as_str) != Some("measured") {
                return false;
            }
            if let (Some(row_by), Some(obs_by)) = (
                row.field("by").and_then(Value::as_str),
                observed.get("by").and_then(Value::as_str),
            ) {
                if !row_by.eq_ignore_ascii_case(obs_by) {
                    return false;
                }
            }
            let proposal_at = proposal.get("at").and_then(parse_ts_epoch);
            if let (Some(prop_at), Some(obs_at)) = (
                proposal_at,
                observed.get("ts").and_then(parse_ts_epoch),
            ) {
                if obs_at < prop_at {
                    return false;
                }
            }
            let superseded_by_comment = proposal_at.is_some_and(|prop_at| {
                row.field("comments")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|c| {
                        c.get("at")
                            .or_else(|| c.get("ts"))
                            .and_then(parse_ts_epoch)
                            .is_some_and(|at| at > prop_at)
                    })
            });
            !superseded_by_comment
        }
        _ => false,
    }
}

fn filed_at_fields(row: &impl RowFields) -> f64 {
    for key in ["ts", "last_updated"] {
        if let Some(at) = row.field(key).and_then(parse_ts_epoch) {
            return at;
        }
    }
    0.0
}

pub fn filed_at(row: &Value) -> f64 {
    filed_at_fields(row)
}

fn progress_at_fields(row: &impl RowFields, owner_lower: &str) -> Option<f64> {
    let touched = match row.field("touched") {
        Some(Value::Object(m)) => m.get("ts").and_then(parse_ts_epoch),
        Some(v) => parse_ts_epoch(v),
        None => None,
    };
    let mut best = touched;
    for key in ["created", "last_updated"] {
        if let Some(at) = row.field(key).and_then(parse_ts_epoch) {
            best = Some(best.map_or(at, |b| b.max(at)));
        }
    }
    if let Some(last) = row.field("at").and_then(parse_ts_epoch) {
        let by = row.field("by").and_then(Value::as_str).unwrap_or("").to_lowercase();
        if by == owner_lower {
            best = Some(best.map_or(last, |b| b.max(last)));
        }
    }
    best
}

pub fn progress_at(row: &Value, owner_lower: &str) -> Option<f64> {
    progress_at_fields(row, owner_lower)
}

/// Whether a task row is tagged as independent read/eval/batch work suitable for prioritizing during
/// end-of-cycle API-credit drain: any ref in (`needs:read-only`, `api-drain`, `helper-pool`) or any
/// label in (`read-only`, `api-drain`), matched case-insensitively after trimming.
fn is_drain_priority_row<R: RowFields>(row: &R) -> bool {
    let has_ref = row
        .field("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|r| {
            let t = r.trim();
            t.eq_ignore_ascii_case("needs:read-only")
                || t.eq_ignore_ascii_case("api-drain")
                || t.eq_ignore_ascii_case("helper-pool")
        });
    if has_ref {
        return true;
    }
    row.field("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| {
            let t = l.trim();
            t.eq_ignore_ascii_case("read-only") || t.eq_ignore_ascii_case("api-drain")
        })
}

fn row_title<R: RowFields>(row: &R, rid: &str) -> Option<String> {
    let raw = row.field("title").and_then(Value::as_str)?;
    let clean = compact_text(raw, 80);
    (!clean.is_empty() && clean != rid).then_some(clean)
}

fn has_active_blocker<R: RowFields>(row: &R) -> bool {
    row.field("operation_blockers")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|b| b.get("state").and_then(Value::as_str) != Some("clear"))
        })
}

fn has_blocked_marker<R: RowFields>(row: &R) -> bool {
    let marker = |line: &str| blocked_marker(line).is_some();
    if row.field("next").and_then(Value::as_str).and_then(|act| act.lines().next()).is_some_and(&marker) {
        return true;
    }
    row.field("comments").and_then(Value::as_array).into_iter().flatten().any(|c| {
        c.get("text").and_then(Value::as_str).into_iter().flat_map(|t| t.lines()).any(&marker)
    })
}

fn blocked_marker(line: &str) -> Option<String> {
    let t = line.trim_start_matches([' ', '\t']);
    let rest = t.strip_prefix("BLOCKED")?.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix("(proven)").map_or(rest, |r| r.trim_start_matches([' ', '\t']));
    let captured = rest.strip_prefix(':')?.trim_start_matches([' ', '\t']);
    captured.chars().next().filter(|c| !c.is_whitespace())?;
    Some(captured.trim().chars().take(200).collect())
}

#[derive(Clone, Debug)]
struct FreeRow {
    filed_at: f64,
    rid: String,
    title: Option<String>,
    marks: BTreeSet<String>,
    drain_priority: bool,
}

#[derive(Clone, Debug)]
struct HeldRow {
    filed_at: f64,
    rid: String,
    title: Option<String>,
    drain_priority: bool,
}

/// Single-walk index over open task rows for unclaimed, unstarted-held & stale-claim queries (`idleseatread.Index`).
#[derive(Clone, Debug, Default)]
pub struct IdleIndex {
    held: BTreeMap<String, usize>,
    unstarted: BTreeMap<String, Vec<HeldRow>>,
    free: BTreeMap<String, Vec<FreeRow>>,
    stale: BTreeMap<String, Vec<(usize, f64, String, String)>>,
}

impl IdleIndex {
    pub fn build(rows: &BTreeMap<String, Value>, include_stale: bool) -> Self {
        let empty = BTreeMap::new();
        Self::build_from_with(rows.iter(), include_stale, &empty, |a, b| a == b)
    }

    pub fn build_maps<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, include_stale: bool) -> Self {
        let empty = BTreeMap::new();
        Self::build_from_with(rows.iter().map(|(id, row)| (id, row.borrow())), include_stale, &empty, |a, b| a == b)
    }

    /// [`Self::build_maps`] with rename-lineage seat aliases and project alias matching for
    /// close-proposal confirmation checks.
    pub fn build_maps_resolved<R: std::borrow::Borrow<Map<String, Value>>>(
        rows: &BTreeMap<String, R>,
        include_stale: bool,
        seat_aliases: &BTreeMap<String, String>,
        same_project: impl FnMut(&str, &str) -> bool,
    ) -> Self {
        Self::build_from_with(rows.iter().map(|(id, row)| (id, row.borrow())), include_stale, seat_aliases, same_project)
    }

    fn build_from_with<'a, R: RowFields + 'a>(
        rows: impl IntoIterator<Item = (&'a String, &'a R)>,
        include_stale: bool,
        seat_aliases: &BTreeMap<String, String>,
        mut same_project: impl FnMut(&str, &str) -> bool,
    ) -> Self {
        let mut idx = Self::default();
        for (rid, row) in rows {
            let st = row.field("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(st, "open" | "in_progress") {
                continue;
            }
            let owner = row.field("owner").and_then(Value::as_str).and_then(super::row_owner_str);
            let mut marks = BTreeSet::new();
            let mut carried = matches!(
                row.field("plan_outbox").and_then(|p| p.get("state")).and_then(Value::as_str),
                Some("pending" | "accepted")
            );
            for r in row.field("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                let lower = r.to_lowercase();
                if let Some(holder) = lower.strip_prefix("claimed:") {
                    marks.insert(holder.to_owned());
                } else if r.starts_with("dispatch:") || r.strip_prefix("lane:").is_some_and(|l| !l.is_empty()) {
                    carried = true;
                }
            }
            for s in &marks {
                *idx.held.entry(s.clone()).or_insert(0) += 1;
            }
            if st == "open" && !carried && !has_active_blocker(row) && !has_blocked_marker(row) {
                let project = row.field("project").and_then(Value::as_str).filter(|p| !p.is_empty());
                let mut actionable = |seat: &str| {
                    !project.is_some_and(|p| {
                        awaiting_close_fields_with(row, seat, seat_aliases, |prop_proj| same_project(prop_proj, p))
                    })
                };
                if !marks.is_empty() || owner.as_deref().is_some_and(&mut actionable) {
                    let entry = HeldRow {
                        filed_at: filed_at_fields(row),
                        rid: rid.clone(),
                        title: row_title(row, rid),
                        drain_priority: is_drain_priority_row(row),
                    };
                    if marks.is_empty() {
                        if let Some(own) = owner.as_ref() {
                            idx.unstarted.entry(own.to_lowercase()).or_default().push(entry);
                        }
                    } else {
                        for s in marks.iter() {
                            if actionable(s) {
                                idx.unstarted.entry(s.clone()).or_default().push(entry.clone());
                            }
                        }
                    }
                }
            }
            if let Some(own) = owner {
                let mine = own.to_lowercase();
                if !marks.contains(&mine) {
                    *idx.held.entry(mine.clone()).or_insert(0) += 1;
                }
                if include_stale {
                    let only_self = marks.is_empty() || (marks.len() == 1 && marks.contains(&mine));
                    if let Some(scope) = row.field("project").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        if only_self {
                            if let Some(at) = progress_at_fields(row, &mine) {
                                let list = idx.stale.entry(scope.to_lowercase()).or_default();
                                let pos = list.len();
                                list.push((pos, at, rid.clone(), own));
                            }
                        }
                    }
                }
            } else if let Some(scope) = row.field("project").and_then(Value::as_str).filter(|s| !s.is_empty())
                .filter(|_| !has_active_blocker(row) && !has_blocked_marker(row))
            {
                idx.free
                    .entry(scope.to_lowercase())
                    .or_default()
                    .push(FreeRow {
                        filed_at: filed_at_fields(row),
                        rid: rid.clone(),
                        title: row_title(row, rid),
                        marks,
                        drain_priority: is_drain_priority_row(row),
                    });
            }
        }
        for list in idx.unstarted.values_mut() {
            list.sort_by(|a, b| a.filed_at.total_cmp(&b.filed_at).then_with(|| a.rid.cmp(&b.rid)));
        }
        for list in idx.free.values_mut() {
            list.sort_by(|a, b| a.filed_at.total_cmp(&b.filed_at).then_with(|| a.rid.cmp(&b.rid)));
        }
        idx
    }

    /// Whether `seat` has any unstarted held row or any unclaimed open row in `project`.
    pub fn has_waiting_rows(&self, seat: &str, project: Option<&str>) -> bool {
        let want = seat.to_lowercase();
        if self.unstarted.get(&want).is_some_and(|list| !list.is_empty()) {
            return true;
        }
        let scope = project.map(str::to_lowercase).filter(|s| !s.is_empty());
        scope
            .and_then(|s| self.free.get(&s))
            .is_some_and(|list| list.iter().any(|entry| !entry.marks.contains(&want)))
    }

    /// Waiting rows for an under-cap wake: `seat`'s own unstarted held rows first, then unclaimed rows of `project`,
    /// deduplicated and capped at `limit`, preserving `(filed_at, id)` order (or drain-priority order when draining).
    pub fn waiting_rows(
        &self,
        seat: &str,
        limit: usize,
        project: Option<&str>,
        drain_priority: bool,
    ) -> Vec<(String, Option<String>)> {
        let want = seat.to_lowercase();
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut push = |rid: &str, title: &Option<String>| {
            if out.len() < limit && seen.insert(rid.to_owned()) {
                out.push((rid.to_owned(), title.clone()));
            }
        };
        if let Some(held) = self.unstarted.get(&want) {
            if drain_priority {
                for e in held.iter().filter(|e| e.drain_priority) {
                    push(&e.rid, &e.title);
                }
                for e in held.iter().filter(|e| !e.drain_priority) {
                    push(&e.rid, &e.title);
                }
            } else {
                for e in held {
                    push(&e.rid, &e.title);
                }
            }
        }
        let scope = project.map(str::to_lowercase).filter(|s| !s.is_empty());
        if let Some(sc) = scope.and_then(|s| self.free.get(&s)) {
            if drain_priority {
                for e in sc.iter().filter(|e| e.drain_priority && !e.marks.contains(&want)) {
                    push(&e.rid, &e.title);
                }
                for e in sc.iter().filter(|e| !e.drain_priority && !e.marks.contains(&want)) {
                    push(&e.rid, &e.title);
                }
            } else {
                for e in sc.iter().filter(|e| !e.marks.contains(&want)) {
                    push(&e.rid, &e.title);
                }
            }
        }
        out
    }

    pub fn unclaimed(&self, seat: &str, limit: usize, project: Option<&str>) -> (usize, Vec<String>) {
        self.unclaimed_with_drain(seat, limit, project, false)
    }

    /// Unclaimed candidate rows for `seat`: when `drain_priority` is true, rows carrying independent
    /// read/eval/batch tags (`needs:read-only`, `api-drain`, `helper-pool`, or label `read-only` /
    /// `api-drain`) rank before ordinary stateful build rows, preserving `(filed_at, id)` tie-break
    /// within each bucket. When `drain_priority` is false, matches `unclaimed` byte-for-byte.
    pub fn unclaimed_with_drain(
        &self,
        seat: &str,
        limit: usize,
        project: Option<&str>,
        drain_priority: bool,
    ) -> (usize, Vec<String>) {
        let want = seat.to_lowercase();
        let scope = project.map(str::to_lowercase).filter(|s| !s.is_empty());
        let mut free = Vec::new();
        if let Some(sc) = scope.and_then(|s| self.free.get(&s)) {
            if drain_priority {
                for entry in sc {
                    if free.len() >= limit {
                        break;
                    }
                    if entry.drain_priority && !entry.marks.contains(&want) {
                        free.push(entry.rid.clone());
                    }
                }
                for entry in sc {
                    if free.len() >= limit {
                        break;
                    }
                    if !entry.drain_priority && !entry.marks.contains(&want) {
                        free.push(entry.rid.clone());
                    }
                }
            } else {
                for entry in sc {
                    if free.len() >= limit {
                        break;
                    }
                    if !entry.marks.contains(&want) {
                        free.push(entry.rid.clone());
                    }
                }
            }
        }
        (self.held.get(&want).copied().unwrap_or(0), free)
    }

    pub fn stale_claims(
        &self,
        seat: &str,
        limit: usize,
        project: Option<&str>,
        cutoff: Option<f64>,
    ) -> Vec<(String, String, f64)> {
        let (Some(proj), Some(cut)) = (project.filter(|s| !s.is_empty()), cutoff) else {
            return Vec::new();
        };
        let want = seat.to_lowercase();
        let Some(entries) = self.stale.get(&proj.to_lowercase()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (_, at, rid, owner) in entries {
            if out.len() >= limit {
                break;
            }
            if *at < cut && owner.to_lowercase() != want {
                out.push((rid.clone(), owner.clone(), *at));
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
pub struct IdleEntry {
    pub since: f64,
    pub at: f64,
    pub rows: Vec<String>,
    pub role: Option<String>,
    pub fresh_s: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct IdleSeatState {
    pub seats: BTreeMap<String, IdleEntry>,
    pub carried: BTreeMap<String, (f64, f64)>,
}

fn role_word(role: Option<&str>) -> &str {
    role.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("UNKNOWN")
}

fn is_build_slot(role: Option<&str>) -> bool {
    !is_not_build_slot(role)
}

fn is_not_build_slot(role: Option<&str>) -> bool {
    role.is_some_and(|r| {
        let t = r.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("worker")
    })
}

impl IdleSeatState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let listening = data.get("listening").and_then(Value::as_bool).unwrap_or(false);
        let held = data.get("held").and_then(Value::as_i64);
        if listening && held == Some(0) {
            let since = if let Some(cur) = self.seats.get(seat) {
                cur.since
            } else if let Some((c_since, c_until)) = self.carried.remove(seat) {
                let after_s = data.get("after_s").and_then(Value::as_f64).unwrap_or(0.0);
                if after_s > 0.0 && ev_at - c_until <= after_s { c_since } else { ev_at }
            } else {
                ev_at
            };
            let rows = data
                .get("rows")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            self.seats.insert(
                seat.to_string(),
                IdleEntry {
                    since,
                    at: ev_at,
                    rows,
                    role: data.get("role").and_then(Value::as_str).map(String::from),
                    fresh_s: data.get("fresh_s").and_then(Value::as_f64),
                },
            );
        } else if let Some(prev) = self.seats.remove(seat) {
            if held.unwrap_or(0) == 0 {
                self.carried.insert(seat.to_string(), (prev.since, ev_at));
            }
        }
    }

    pub fn query(&self, now: f64) -> Vec<String> {
        if self.seats.is_empty() {
            return vec!["idle-seat: no seat reads Listening with zero claimed rows".into()];
        }
        let (mut live, mut stale, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        for (seat, r) in &self.seats {
            match r.fresh_s {
                None => unknown.push((seat.as_str(), r)),
                Some(w) if now - r.at < w => live.push((seat.as_str(), r)),
                Some(_) => stale.push((seat.as_str(), r)),
            }
        }
        let fmt_row = |seat: &str, r: &IdleEntry| {
            let suffix = if r.rows.is_empty() { String::new() } else { format!(": {}", r.rows.join(", ")) };
            format!(
                "  {seat:<20} {:<8} empty since {}, {} unclaimed row(s){suffix}",
                role_word(r.role.as_deref()),
                clock_day_hm(r.since),
                r.rows.len()
            )
        };
        let mut out = Vec::new();
        let slots: Vec<_> = live.iter().filter(|(_, r)| is_build_slot(r.role.as_deref())).collect();
        let others: Vec<_> = live.iter().filter(|(_, r)| is_not_build_slot(r.role.as_deref())).collect();
        if !slots.is_empty() {
            out.push(format!("idle-seat: {} seat(s) Listening and empty and free build capacity", slots.len()));
            out.extend(slots.iter().map(|(s, r)| fmt_row(s, r)));
        }
        if !others.is_empty() {
            out.push(format!(
                "idle-seat: {} seat(s) Listening and empty but NOT build capacity (a lead routes work; it is not a build slot)",
                others.len()
            ));
            out.extend(others.iter().map(|(s, r)| fmt_row(s, r)));
        }
        if live.is_empty() {
            out.push("idle-seat: no seat reads Listening with zero claimed rows".into());
        }
        if !stale.is_empty() {
            out.push(format!(
                "idle-seat: {} seat(s) whose reading stopped arriving (not a current reading)",
                stale.len()
            ));
            for (seat, r) in stale {
                out.push(format!(
                    "  {seat:<20} {:<8} last read {} ({} ago), {} unclaimed row(s) then",
                    role_word(r.role.as_deref()),
                    clock_day_hm(r.at),
                    format_span(now - r.at),
                    r.rows.len()
                ));
            }
        }
        if !unknown.is_empty() {
            out.push(format!(
                "idle-seat: {} seat(s) whose reading age is unknown (folded before the window rode the event)",
                unknown.len()
            ));
            for (seat, r) in unknown {
                out.push(format!(
                    "  {seat:<20} {:<8} empty since {}, age unknown",
                    role_word(r.role.as_deref()),
                    clock_day_hm(r.since)
                ));
            }
        }
        out
    }
}

pub fn idleseat_wake_text(
    seat: &str,
    rows: &[String],
    after_min: u64,
    stale: &[(String, String, f64)],
    now: f64,
) -> String {
    let mut text = format!(
        "[ACT] @{seat} you have read Listening with no claimed rows for {after_min} min and you have a free lane."
    );
    if !rows.is_empty() {
        text.push_str(&format!(
            " {} unclaimed ledger row(s) are waiting. Take the oldest by its id and make the claim the act: `fab task claim <id>` (it refuses a row another seat holds, naming the holder; a chat post claims nothing): {}.",
            rows.len(),
            rows.join(", ")
        ));
    }
    if !stale.is_empty() {
        let items: Vec<String> = stale
            .iter()
            .map(|(rid, owner, at)| format!("{rid} (held by {owner}, no progress for {})", pk_span(now - at)))
            .collect();
        text.push_str(&format!(
            " {} claimed row(s) of your project show no progress from their holder (stale claims, task.stale_claim_h); take one you can finish with `fab task claim <id>` and say so on the row: {}.",
            stale.len(),
            items.join(", ")
        ));
    }
    text.push_str(" `fleet q idle-seat` names every empty Listening seat.");
    text
}

/// Wake text for a Listening seat whose running helpers are below its cap while rows wait.
pub fn idleseat_undercap_wake_text(
    seat: &str,
    running: i64,
    cap: i64,
    waiting: &[(String, Option<String>)],
) -> String {
    let items: Vec<String> = waiting
        .iter()
        .map(|(rid, title)| {
            match title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && *t != rid.as_str())
            {
                Some(t) => format!("{rid} ({t})"),
                None => rid.clone(),
            }
        })
        .collect();
    format!(
        "[ACT] @{seat} {running} of {cap} lanes running, these rows wait: {}.",
        items.join(", ")
    )
}

// ============================================================================
// 7. Rest Live & Reserve Park (`restlive.py` + `reservepark.py`)
// ============================================================================

pub const RESERVE_BY: &str = "hard-reserve";

#[derive(Clone, Debug, Default)]
pub struct RestLiveState {
    pub seats: BTreeMap<String, (String, f64)>,
}

impl RestLiveState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str) else { return };
        if data.get("action").and_then(Value::as_str) == Some("rest") {
            let row = data.get("row").and_then(Value::as_str).unwrap_or("-").to_string();
            self.seats.insert(seat.to_string(), (row, ev_at));
        } else {
            self.seats.remove(seat);
        }
    }

    pub fn query(&self) -> Vec<String> {
        let mut lines = vec![format!("seat-affects: {} seat(s) rested for a row's go-live", self.seats.len())];
        for (seat, (row, at)) in &self.seats {
            lines.push(format!("  {seat:<24} row {row:<12} since {}", clock_day_hm(*at)));
        }
        lines
    }
}

pub fn reserve_because(family: &str, why: &str) -> String {
    let phrase = format!("hard reserve {family}: {}", compact_text(why, 400));
    phrase.chars().take(400).collect()
}

pub fn is_our_reserve_rest(rec: &Value) -> bool {
    rec.get("by").and_then(Value::as_str) == Some(RESERVE_BY)
        && rec
            .get("because")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("hard reserve "))
}

#[derive(Clone, Debug, Default)]
pub struct ReserveParkState {
    pub seats: BTreeMap<String, (String, f64, String)>,
}

impl ReserveParkState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str) else { return };
        if data.get("action").and_then(Value::as_str) == Some("rest") {
            let fam = data.get("family").and_then(Value::as_str).unwrap_or("-").to_string();
            let why = data.get("why").and_then(Value::as_str).unwrap_or("").to_string();
            self.seats.insert(seat.to_string(), (fam, ev_at, why));
        } else {
            self.seats.remove(seat);
        }
    }

    pub fn query(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "reserve-park: {} seat(s) parked at a pool's hard reserve (capacity.hard_reserve)",
            self.seats.len()
        )];
        for (seat, (fam, at, why)) in &self.seats {
            lines.push(format!("  {seat:<24} {fam:<10} since {}  {why}", clock_day_hm(*at)));
        }
        lines
    }
}

// ============================================================================
// 8. Wall Park & Pure Cannot-Work Reducer (`wallpark.py`)
// ============================================================================

fn py_array_json(items: &[String]) -> String {
    format!("[{}]", items.join(", "))
}

fn py_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn py_float(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e16 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

pub fn make_offer_id(
    claim_id: &str,
    from_seat: &str,
    source_incarnation: &str,
    to_seat: &str,
    receiver_incarnation: &str,
    offer_generation: u64,
) -> String {
    let payload = py_array_json(&[
        py_quote(claim_id),
        py_quote(from_seat),
        py_quote(source_incarnation),
        py_quote(to_seat),
        py_quote(receiver_incarnation),
        offer_generation.to_string(),
    ]);
    sha256_hex(payload.as_bytes())[..24].to_string()
}

pub fn make_probe_attempt_id(episode_id: &str, incarnation: &str, target_at: f64) -> String {
    let payload = py_array_json(&[
        py_quote(episode_id),
        py_quote(incarnation),
        py_float(target_at),
    ]);
    sha256_hex(payload.as_bytes())[..24].to_string()
}

#[derive(Clone, Debug)]
pub struct CwSeatState {
    pub seat: String,
    pub incarnation: String,
    pub can_work: bool,
    pub free_lanes: usize,
    pub claims: Vec<String>,
    pub meter_known: bool,
    pub blocked: bool,
    pub held: bool,
    pub degraded: bool,
}

#[derive(Clone, Debug)]
pub struct CwOfferState {
    pub offer_id: String,
    pub claim_id: String,
    pub from_seat: String,
    pub to_seat: String,
    pub transferred: bool,
    pub cancelled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CannotWorkState {
    pub seats: BTreeMap<String, CwSeatState>,
    pub hub_blocked: bool,
    pub offers: BTreeMap<String, CwOfferState>,
}

impl CannotWorkState {
    pub fn available_lanes(&self, seat_name: &str, exclude_offer_id: Option<&str>) -> usize {
        if self.hub_blocked {
            return 0;
        }
        let Some(seat) = self.seats.get(seat_name) else { return 0 };
        if !seat.can_work || !seat.meter_known || seat.blocked || seat.held || seat.degraded {
            return 0;
        }
        let pending = self
            .offers
            .values()
            .filter(|o| {
                o.to_seat == seat_name
                    && !o.transferred
                    && !o.cancelled
                    && exclude_offer_id.is_none_or(|ex| o.offer_id != ex)
            })
            .count();
        seat.free_lanes.saturating_sub(pending)
    }

    pub fn seat_can_accept_work(&self, seat_name: &str) -> bool {
        self.available_lanes(seat_name, None) > 0
    }
}

#[cfg(test)]
mod idle_index_build_maps_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn build_maps_matches_build_identically_over_5000_rows() {
        let mut map_rows: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        for i in 0..4_950usize {
            let Value::Object(m) = json!({
                "id": format!("task/closed-{i:04}"),
                "status": "closed",
                "project": "alpha",
                "owner": "alice",
                "ts": 1_700_000_000.0 + i as f64,
            }) else { unreachable!() };
            map_rows.insert(format!("task/closed-{i:04}"), m);
        }
        for i in 0..50usize {
            let proj = if i % 2 == 0 { "alpha" } else { "beta" };
            let val = match i % 5 {
                0 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "open",
                    "project": proj,
                    "ts": 1_700_000_100.0 + (50 - i) as f64,
                }),
                1 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "in_progress",
                    "project": proj,
                    "owner": "alice",
                    "refs": ["claimed:alice"],
                    "touched": {"ts": 1_700_000_010.0 + i as f64},
                }),
                2 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "open",
                    "project": proj,
                    "owner": "bob",
                    "created": 1_700_000_020.0 + i as f64,
                    "at": 1_700_000_030.0 + i as f64,
                    "by": "bob",
                }),
                3 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "open",
                    "project": proj,
                    "owner": "unassigned",
                    "refs": ["claimed:carol"],
                    "last_updated": 1_700_000_200.0 + i as f64,
                }),
                _ => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "in_progress",
                    "project": proj,
                    "owner": "dave",
                    "refs": ["claimed:dave", "claimed:eve"],
                    "last_updated": 1_700_000_005.0 + i as f64,
                }),
            };
            let Value::Object(m) = val else { unreachable!() };
            map_rows.insert(format!("task/open-{i:02}"), m);
        }
        let shared = Arc::new(map_rows);
        let arc_rows: Arc<BTreeMap<String, Arc<Map<String, Value>>>> = Arc::new(
            shared.iter().map(|(k, m)| (k.clone(), Arc::new(m.clone()))).collect(),
        );
        let value_rows: BTreeMap<String, Value> = shared
            .iter()
            .map(|(k, m)| (k.clone(), Value::Object(m.clone())))
            .collect();

        for include_stale in [false, true] {
            let from_values = IdleIndex::build(&value_rows, include_stale);
            let from_maps = IdleIndex::build_maps(&shared, include_stale);
            let from_arcs = IdleIndex::build_maps(&arc_rows, include_stale);
            for seat in ["alice", "bob", "carol", "dave", "eve", "idle-worker"] {
                for proj in [Some("alpha"), Some("beta"), Some("gamma"), None] {
                    assert_eq!(
                        from_maps.unclaimed(seat, 10, proj),
                        from_values.unclaimed(seat, 10, proj),
                        "unclaimed mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                    assert_eq!(
                        from_arcs.unclaimed(seat, 10, proj),
                        from_values.unclaimed(seat, 10, proj),
                        "arc unclaimed mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                    assert_eq!(
                        from_maps.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        from_values.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        "stale_claims mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                    assert_eq!(
                        from_arcs.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        from_values.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        "arc stale_claims mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                }
            }
        }
        assert_eq!(Arc::strong_count(&shared), 1);
        assert_eq!(Arc::strong_count(&arc_rows), 1);
    }

    #[test]
    fn reserve_boot_try_refuses_symlink_and_directory_record() {
        use std::os::unix::fs::symlink;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!(
            "fleetd-bones-lifecycle-boot-try-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Live symlink to valid v1 JSON must be refused, not followed.
        let target = tmp.join("outside.json");
        std::fs::write(&target, r#"{"v": 1}"#).unwrap();
        let link = tmp.join("seat-wake-live.json");
        symlink(&target, &link).unwrap();
        let err = reserve_boot_try(
            &link,
            "boot-1",
            "alpha",
            "boot",
            "2026-12-17T10:00:00Z",
            2,
            Duration::from_secs(2),
        )
        .expect_err("live symlink record_path must fail closed");
        assert!(err.starts_with("read:"), "expected read error, got: {err}");

        // Dangling symlink must be refused with read error, not treated as NotFound.
        let dangling = tmp.join("seat-wake-dangling.json");
        symlink(tmp.join("absent-target.json"), &dangling).unwrap();
        let err = reserve_boot_try(
            &dangling,
            "boot-1",
            "alpha",
            "boot",
            "2026-12-17T10:00:00Z",
            2,
            Duration::from_secs(2),
        )
        .expect_err("dangling symlink record_path must fail closed");
        assert!(err.starts_with("read:"), "expected read error, got: {err}");

        // Directory at record_path must be refused with read error.
        let dir_rec = tmp.join("seat-wake-dir.json");
        std::fs::create_dir(&dir_rec).unwrap();
        let err = reserve_boot_try(
            &dir_rec,
            "boot-1",
            "alpha",
            "boot",
            "2026-12-17T10:00:00Z",
            2,
            Duration::from_secs(2),
        )
        .expect_err("directory record_path must fail closed");
        assert!(err.starts_with("read:"), "expected read error, got: {err}");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
