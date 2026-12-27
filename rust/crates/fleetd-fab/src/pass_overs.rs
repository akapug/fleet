//! Placement pass-overs: every refusal a placement pass made, as (job, rule key, host, cores short), so per-rule waiting time can be counted.
//!
//! A pass that refuses a job again for the same rule on the same host within `placement.pass_over_gap_s` extends that
//! row (`last_ms`, `passes`), so a row is one stretch of waiting and its minutes are `last_ms - first_ms`; a longer
//! gap opens a new row. The table keeps at most `placement.pass_over_rows_max` rows (oldest first out) and none whose
//! last pass is older than `placement.pass_over_keep_s`. It lives in fabd's memory: a restart starts it empty. Read it
//! with `status.read` `{"pass_overs": true}` (read-only). A job has its own rows on its record
//! (`WAITED_ON_KEY`) as it starts after `SAID_FROM_S`, and while it waits each time one grew by `placement.pass_over_note_s`: a job
//! cancelled while it waits keeps them, and a fabd that starts takes them back (`Table::take_back`), so no release forgets a wait.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

/// `placement.pass_over_rows_max`: the most rows the table keeps (0 keeps none: the table is off).
pub const ROWS_MAX: &str = "placement.pass_over_rows_max";
pub const DEFAULT_ROWS_MAX: u64 = 20_000;
/// `placement.pass_over_keep_s`: a row whose last pass is older than this is dropped.
pub const KEEP_S: &str = "placement.pass_over_keep_s";
pub const DEFAULT_KEEP_S: u64 = 86_400;
/// `placement.pass_over_gap_s`: a refusal for the same job, rule and host within this of that row's last pass extends it.
pub const GAP_S: &str = "placement.pass_over_gap_s";
pub const DEFAULT_GAP_S: u64 = 120;
/// `placement.pass_over_note_s`: each time one reason grew by this long, a job that still waits brings its record up to date.
pub const NOTE_S: &str = "placement.pass_over_note_s";
pub const DEFAULT_NOTE_S: u64 = 60;
/// A wait this long keeps its reasons as the job starts, in the write that starts it.
pub const SAID_FROM_S: u64 = 5;
/// The job record's key for its own waits, longest first and `BESIDE_ROOM` last: `[{rule, host, wait_s, passes}]`, at most `WAITED_ON_MAX` and that one.
pub const WAITED_ON_KEY: &str = "waited_on";
const WAITED_ON_MAX: usize = 12;
/// The rule key of a wait while some node read free what the job needed, on no host: the minutes placement itself cost.
pub const BESIDE_ROOM: &str = "beside_room";
/// The rules that count a node's disk: their rows keep the figures of the last pass (`DiskThen`).
pub const DISK_RULES: &[&str] = &["disk_blocked", "land_disk_reserve"];
/// What a node's disk was judged by when it refused a job, in bytes (engine.rs build_disk_refusal): what the job needs, what the disk
/// had free, what the jobs there were charged beside it, and what those were read to have written. So a wait can be judged after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskThen { pub need: u64, pub free: u64, pub charged: u64, pub written: u64 }

impl DiskThen {
    pub fn of(refusal: &Value) -> Self {
        let [need, free, charged, written] = ["need_bytes", "free_bytes", "claimed_unpaid_bytes", "claimed_written_bytes"].map(|k| refusal[k].as_u64().unwrap_or(0));
        Self { need, free, charged, written }
    }
}

/// The refusals that say a node cannot run the job at all, so that free cores there are no room for it.
pub const NO_NODE_RULES: &[&str] = &["node_requirement_unmet", "node_held", "node_unreachable"];
/// The seconds of a record's `WAITED_ON_KEY` it waited beside room.
pub fn beside_room_s(waits: &Value) -> u64 { waits.as_array().into_iter().flatten().filter(|w| w["rule"] == BESIDE_ROOM).filter_map(|w| w["wait_s"].as_u64()).sum() }
/// The rule key of a node's outside demand (`fab want`) refusing a job's cores.
pub const FAB_WANT_RULE: &str = "fab_want";
pub const BOOKING_CURABLE_RULES: &[&str] = &["booked_cores", "claims_capacity", "insufficient_cores", "cores", "node_booked", "memory_admission"];
/// The rules that running jobs' ends lift, or a pause in new starts does: a waiting land gate refused on a node by one of
/// them starts there once the node takes nothing new (JobEngine::calm_hold). A refusal by another project's reserve, a
/// booking, the disk or a requirement is not one: keeping the node would seat no gate.
pub const HOLD_CURABLE_RULES: &[&str] = &["memory_admission", "io_settle", "node_loaded", "claims_capacity", "insufficient_cores", "cores"];
/// The setting families a refusal may name: a dotted word outside them (a host, a seat such as `build.bot`) is no rule.
const SETTING_PREFIXES: &[&str] = &["placement", "dispatch", "node", "job", "grant", "land", "reserve", "storage", "read", "ci", "launch"];

/// The table's limits, as the settings stand (store settings over the config, then the defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy { pub rows_max: usize, pub keep_ms: u64, pub gap_ms: u64 }

impl Policy {
    pub fn read(setting: impl Fn(&str) -> Option<u64>) -> Self {
        Self {
            rows_max: usize::try_from(setting(ROWS_MAX).unwrap_or(DEFAULT_ROWS_MAX)).unwrap_or(usize::MAX),
            keep_ms: setting(KEEP_S).unwrap_or(DEFAULT_KEEP_S).saturating_mul(1000),
            gap_ms: setting(GAP_S).unwrap_or(DEFAULT_GAP_S).saturating_mul(1000),
        }
    }
}

impl Default for Policy {
    fn default() -> Self { Self::read(|_| None) }
}

/// One stretch of a job waiting on one rule on one host (host None: a refusal of the job itself, such as a dispatch cap).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassOver {
    pub job: String, pub project: String, pub rule: String, pub host: Option<String>,
    /// The cores the rule left it short on that host at its last pass (0 when the rule is not a core count).
    pub cores_short: u32,
    pub first_ms: u64, pub last_ms: u64, pub passes: u64,
    /// The disk as it was at the last pass, for a refusal by `DISK_RULES`.
    #[serde(skip_serializing_if = "Option::is_none")] pub disk: Option<DiskThen>,
}

type Key = (String, String, Option<String>);
/// What one rule and host cost a job: ms, passes, and the disk at the last of them.
type Waited = (u64, u64, Option<DiskThen>);

#[derive(Debug, Default)]
pub struct Table {
    /// Rows keyed by monotonic update sequence: extending a row moves it to the back so `last_ms` stays ordered and
    /// expiry never stalls behind a refreshed front row.
    rows: BTreeMap<u64, PassOver>,
    next_seq: u64,
    /// Each (job, rule, host)'s newest row sequence; absent once evicted.
    newest: HashMap<Key, u64>,
}

impl Table {
    /// Record one pass's refusal of `job` by `rule` on `host` at `now_ms`: how long that stretch was before it, and is now, ms.
    #[allow(clippy::too_many_arguments)]
    pub fn note(&mut self, policy: Policy, now_ms: u64, job: &str, project: &str, rule: &str, host: Option<&str>, cores_short: u32, disk: Option<DiskThen>) -> (u64, u64) {
        if policy.rows_max == 0 { self.rows.clear(); self.newest.clear(); return (0, 0); }
        // Expired rows go first, so a refusal after a wait longer than placement.pass_over_keep_s opens a row of its own
        // rather than extending one the table no longer keeps.
        self.prune(policy, now_ms);
        let key: Key = (job.to_owned(), rule.to_owned(), host.map(str::to_owned));
        let mut was = 0;
        let row = match self.newest.get(&key).copied()
            .filter(|at| self.rows.get(at).is_some_and(|r| now_ms >= r.last_ms && now_ms - r.last_ms <= policy.gap_ms.min(policy.keep_ms)))
            .and_then(|at| self.rows.remove(&at))
        {
            Some(mut row) => { was = row.last_ms - row.first_ms; row.last_ms = now_ms; row.passes += 1; row.cores_short = cores_short; row.disk = disk; row }
            None => PassOver { job: job.to_owned(), project: project.to_owned(), rule: rule.to_owned(), host: host.map(str::to_owned),
                cores_short, first_ms: now_ms, last_ms: now_ms, passes: 1, disk },
        };
        let stretch = (was, row.last_ms - row.first_ms);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.rows.insert(seq, row);
        self.newest.insert(key, seq);
        self.prune(policy, now_ms);
        stretch
    }

    fn prune(&mut self, policy: Policy, now_ms: u64) {
        let floor = now_ms.saturating_sub(policy.keep_ms);
        while self.rows.len() > policy.rows_max || self.rows.first_key_value().is_some_and(|(_, r)| r.last_ms < floor) {
            let Some((seq, old)) = self.rows.pop_first() else { break };
            let key = (old.job, old.rule, old.host);
            if self.newest.get(&key) == Some(&seq) { self.newest.remove(&key); }
        }
    }

    /// The jobs a pass refused on `host` by one of `rules` at or after `since_ms`.
    pub fn refused_on(&self, host: &str, since_ms: u64, rules: &[&str]) -> std::collections::BTreeSet<String> {
        self.rows.values()
            .filter(|r| r.last_ms >= since_ms && r.host.as_deref() == Some(host) && rules.contains(&r.rule.as_str()))
            .map(|r| r.job.clone()).collect()
    }

    /// The rule that refused `job` on each host at its last pass (empty when no refusal of it is kept).
    pub fn last_refusals(&self, job: &str) -> BTreeMap<String, String> {
        // Rows are in update order, so the last pass's are the newest.
        let (mut at, mut by) = (None, BTreeMap::new());
        for r in self.rows.values().rev() {
            if at.is_some_and(|t| r.last_ms < t) { break; }
            if r.job != job { continue; }
            at = Some(r.last_ms);
            if let Some(h) = &r.host { by.entry(h.clone()).or_insert_with(|| r.rule.clone()); }
        }
        by
    }

    /// Take back what `job`'s record says it waited on (`WAITED_ON_KEY`), as stretches that end now.
    pub fn take_back(&mut self, now_ms: u64, job: &str, project: &str, waits: &Value) {
        for w in waits.as_array().into_iter().flatten().rev() {
            let Some(rule) = w["rule"].as_str() else { continue };
            let host = w["host"].as_str().map(str::to_owned);
            self.newest.insert((job.to_owned(), rule.to_owned(), host.clone()), self.next_seq);
            self.rows.insert(self.next_seq, PassOver { job: job.to_owned(), project: project.to_owned(), rule: rule.to_owned(), host, cores_short: 0,
                first_ms: now_ms.saturating_sub(w["wait_s"].as_u64().unwrap_or(0).saturating_mul(1000)), last_ms: now_ms, passes: w["passes"].as_u64().unwrap_or(1),
                disk: DiskThen::deserialize(&w["disk"]).ok() });
            self.next_seq += 1;
        }
    }

    /// What `job` waited on (`WAITED_ON_KEY`), or None when no refusal of it is kept. One entry a rule and host.
    pub fn waited_on(&self, job: &str) -> Option<Value> {
        let mut by: BTreeMap<(&str, Option<&str>), Waited> = BTreeMap::new();
        for r in self.rows.values().filter(|r| r.job == job) {
            let e = by.entry((r.rule.as_str(), r.host.as_deref())).or_default();
            e.0 += r.last_ms.saturating_sub(r.first_ms);
            e.1 += r.passes;
            e.2 = r.disk.or(e.2);
        }
        let mut rows: Vec<_> = by.into_iter().collect();
        rows.sort_by_key(|(_, (ms, ..))| std::cmp::Reverse(*ms));
        let beside = rows.iter().position(|((rule, _), _)| *rule == BESIDE_ROOM).map(|at| rows.remove(at));
        (!rows.is_empty()).then(|| rows.into_iter().take(WAITED_ON_MAX).chain(beside).map(|((rule, host), (ms, passes, disk))| {
            let mut row = json!({ "rule": rule, "host": host, "wait_s": ms / 1000, "passes": passes });
            if let Some(d) = disk { row["disk"] = json!(d); }
            row
        }).collect())
    }

    /// The rows whose last pass is at or after `since_ms` that `readable` lets the caller see, oldest first, and each
    /// rule's waiting minutes and rows over them.
    pub fn read(&self, since_ms: u64, readable: impl Fn(&PassOver) -> bool) -> Value {
        let rows: Vec<&PassOver> = self.rows.values().filter(|r| r.last_ms >= since_ms && readable(r)).collect();
        let mut by_rule: BTreeMap<&str, (f64, u64, u64)> = BTreeMap::new();
        for r in &rows {
            let e = by_rule.entry(r.rule.as_str()).or_default();
            e.0 += (r.last_ms - r.first_ms.max(since_ms).min(r.last_ms)) as f64 / 60_000.0;
            e.1 += 1;
            e.2 += r.passes;
        }
        json!({
            "rows": rows,
            "by_rule": by_rule.into_iter().map(|(rule, (minutes, rows, passes))| (rule.to_owned(), json!({
                "minutes": (minutes * 100.0).round() / 100.0, "rows": rows, "passes": passes,
            }))).collect::<serde_json::Map<String, Value>>(),
        })
    }
}

/// The rule a refusal names, as a short key: the reason's leading snake_case word where fabd wrote one
/// (`insufficient_cores`, `node_held`, `memory_admission`, `disk_blocked`, `node_loaded`, ...), else the phrase of a
/// refusal written as a sentence, else the first setting it names (`dispatch.max_inflight`), else what the refusal
/// carries (a disk refusal, a hold, a booking, a core count), else `other`.
pub fn rule_key(reason: &str, disk: bool, held: bool, booked: bool, cores_short: bool) -> String {
    let reason = reason.strip_prefix(crate::grant_release::PASSED_OVER).unwrap_or(reason).trim();
    const PHRASES: &[(&str, &str)] = &[
        ("fab want", FAB_WANT_RULE), ("booked cores leave", "booked_cores"), ("reserve threads", "reserve_threads"),
        ("exceed capacity", "claims_capacity"), ("is stalled", "stall"), ("io_settle_s", "io_settle"),
        ("is under the floor", "speed_floor"), (crate::engine::KEPT_FOR_PIN, "strict_pin"), (crate::engine::KEPT_FOR_OWED, "owed_least"), ("shadow withdrawal", "shadow_withdrawal"),
        ("higher class was left behind", "research_hold"), ("is in game mode", "game_reserve"),
    ];
    // A hold carries its holder's own words, which may hold any phrase below.
    if reason.starts_with("node_held:") { return "node_held".to_owned(); }
    // A sentence's phrase first: a host or seat named before it (`build_01 fab want ...`) is no rule.
    if let Some((_, key)) = PHRASES.iter().find(|(p, _)| reason.contains(p)) { return (*key).to_owned(); }
    let lead: String = reason.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    if lead.contains('_') && lead.starts_with(|c: char| c.is_ascii_alphabetic())
        && (lead.len() == reason.len() || reason[lead.len()..].starts_with(':')) {
        return lead.to_ascii_lowercase();
    }
    let setting = reason.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .map(|w| w.trim_end_matches('.'))
        .find(|w| w.split_once('.').is_some_and(|(a, b)| SETTING_PREFIXES.contains(&a) && !b.is_empty()
            && b.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')));
    if let Some(s) = setting { return s.to_owned(); }
    if disk { "disk".into() } else if held { "node_held".into() } else if booked { "node_booked".into() } else if cores_short { "cores".into() } else { "other".into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_key_names_the_refusal() {
        assert_eq!(rule_key("build_01 runs 0.81 busy cores per thread, past 0.5 for a land gate (placement.gate_max_runq_per_core)", false, false, false, false), "placement.gate_max_runq_per_core");
        assert_eq!(rule_key("insufficient_cores", false, false, false, true), "insufficient_cores");
        assert_eq!(rule_key("memory_admission: needs 8 GiB", false, false, false, false), "memory_admission");
        assert_eq!(rule_key("node_status_Offline", false, false, false, false), "node_status_offline");
        assert_eq!(rule_key("node-a fab want 8 leaves 2 free, under ask 4", false, false, false, false), "fab_want");
        assert_eq!(rule_key("node-b booked cores leave 2 free, under ask 4", false, false, false, true), "booked_cores");
        assert_eq!(rule_key("PASSED OVER: the pool is at dispatch.max_inflight 32", false, false, false, false), "dispatch.max_inflight");
        assert_eq!(rule_key("build_01 fab want 3 leaves 1 free, under ask 2", false, false, false, false), "fab_want");
        assert_eq!(rule_key("PASSED OVER: its seat build.bot is at dispatch.max_inflight_per_caller 4", false, false, false, false), "dispatch.max_inflight_per_caller");
        assert_eq!(rule_key("the job waits", true, false, false, false), "disk");
        assert_eq!(rule_key("the job waits", false, false, false, false), "other");
        assert_eq!(rule_key("node-a has 5 cores owed to running work reclaiming its least (job_a): 1 free beside them, under ask 2", false, false, false, false), "owed_least");
    }

    #[test]
    fn refreshed_rows_obey_the_current_cap_and_cannot_revive_expired_waits() {
        let mut t = Table::default();
        let mut p = Policy { rows_max: 3, keep_ms: 1000, gap_ms: 5000 };
        let note = |t: &mut Table, p, at, j| t.note(p, at, j, "project", "land_reserve", None, 1, None);
        note(&mut t, p, 100, "a");
        note(&mut t, p, 200, "b");
        note(&mut t, p, 900, "a");
        note(&mut t, p, 1300, "b");
        let doc = t.read(300, |r| r.job == "b");
        let passes: u64 = doc["rows"].as_array().unwrap().iter().map(|r| r["passes"].as_u64().unwrap()).sum();
        assert_eq!(passes, 1, "expired behind refreshed front: {doc}");
        t = Table::default();
        note(&mut t, p, 100, "a");
        note(&mut t, p, 200, "b");
        p.rows_max = 1;
        note(&mut t, p, 300, "b");
        assert_eq!(t.read(0, |_| true)["rows"].as_array().unwrap().len(), 1);
        note(&mut t, p, 1400, "b");
        assert_eq!(t.read(400, |_| true)["rows"][0]["passes"], 1);
    }

    #[test]
    fn an_expired_row_behind_a_refreshed_front_is_evicted_before_the_active_row() {
        let mut t = Table::default();
        let p = Policy { rows_max: 2, keep_ms: 1000, gap_ms: 5000 };
        let note = |t: &mut Table, at, j| t.note(p, at, j, "project", "land_reserve", None, 1, None);
        note(&mut t, 100, "a");
        note(&mut t, 200, "b");
        note(&mut t, 900, "a");
        // At 1300 (floor 300), b (last_ms 200) is expired while a (last_ms 900) is active:
        // adding c must drop expired b, never active a, and read(0) must see no expired b.
        note(&mut t, 1300, "c");
        let all = t.read(0, |_| true);
        let jobs: Vec<&str> = all["rows"].as_array().unwrap().iter().map(|r| r["job"].as_str().unwrap()).collect();
        assert_eq!(jobs, ["a", "c"], "expired b must go before active a: {all}");
        assert_eq!(all["rows"][0]["passes"], json!(2), "active a keeps its stretch: {all}");
    }

    #[test]
    fn repeats_extend_a_row_a_gap_opens_one_and_the_table_stays_bounded() {
        let p = Policy { rows_max: 3, keep_ms: 3_600_000, gap_ms: 120_000 };
        let mut t = Table::default();
        t.note(p, 1_000, "j1", "prj", "insufficient_cores", Some("node-a"), 4, None);
        t.note(p, 61_000, "j1", "prj", "insufficient_cores", Some("node-a"), 2, None);
        t.note(p, 61_000, "j1", "prj", "node_held", Some("node-b"), 0, None);
        let then = DiskThen { need: 20, free: 90, charged: 70, written: 3 };
        let mut kept = Table::default();
        kept.note(p, 61_000, "j0", "prj", "disk_blocked", Some("node-b"), 0, Some(then));
        let waits = kept.waited_on("j0").unwrap();
        assert_eq!(waits[0]["disk"], json!(then), "what the disk was judged by stays with the wait: {waits}");
        let mut again = Table::default();
        again.take_back(62_000, "j0", "prj", &waits);
        assert_eq!(again.waited_on("j0").unwrap()[0]["disk"], json!(then), "across a restart");
        let doc = t.read(0, |_| true);
        assert_eq!(doc["rows"].as_array().unwrap().len(), 2, "{doc}");
        assert_eq!(doc["rows"][0]["passes"], json!(2));
        assert_eq!(doc["rows"][0]["cores_short"], json!(2));
        assert_eq!(doc["by_rule"]["insufficient_cores"]["minutes"], json!(1.0));
        t.note(p, 400_000, "j1", "prj", "insufficient_cores", Some("node-a"), 4, None);
        assert_eq!(t.read(0, |_| true)["rows"].as_array().unwrap().len(), 3, "a gap past placement.pass_over_gap_s opens a row");
        t.note(p, 400_000, "j2", "prj", "other", None, 0, None);
        let doc = t.read(0, |_| true);
        assert_eq!(doc["rows"].as_array().unwrap().len(), 3, "rows_max holds");
        assert_eq!(doc["rows"][0]["rule"], json!("node_held"), "oldest out first: {doc}");
        t.note(p, 401_000, "j1", "prj", "insufficient_cores", Some("node-a"), 1, None);
        assert_eq!(t.read(0, |_| true)["rows"].as_array().unwrap().len(), 3, "the open row still extends after a pop");
        assert!(t.read(0, |r| r.job == "j2")["rows"].as_array().unwrap().len() == 1);
        // A lowered cap takes effect on the next pass, even one that only extends a row.
        t.note(p, 402_000, "j3", "prj", "other", None, 0, None);
        t.note(Policy { rows_max: 1, ..p }, 403_000, "j1", "prj", "insufficient_cores", Some("node-a"), 1, None);
        assert_eq!(t.read(0, |_| true)["rows"].as_array().unwrap().len(), 1, "rows_max read live on an extension");
        t.note(Policy { rows_max: 0, ..p }, 402_000, "j1", "prj", "x_y", None, 0, None);
        assert!(t.read(0, |_| true)["rows"].as_array().unwrap().is_empty(), "rows_max 0 is off");
    }
}
