//!   tick `lane-capacity`  every `bones.lanecap.sample_s`: the resident's free-slots memos (fresh counts lanes, a stale one
//!   is UNKNOWN, a gone one is left out), each seat's family from duty 2's register, the capacity
//!   modes, the seat verdicts (the turn bit) and the plan controller's measured share, as one row
//!   appended to `<global>/.state/lane-capacity.jsonl` (the ring trims past
//!   `bones.lanecap.max_bytes`). The alert beside it is duty 5's (`lane_passes::idle_families`).
//!
//! The row builder and the ring are duty 5's (`fleetd_bones::lanecap_sample`, tested there); this module is only the tick
//! and the memo adapter that feeds it. An input that does not read FAILS the pass (nothing is appended), never a row of
//! zeros: a ledger row of empty counts would read as "no lanes run" and is worse than no row.

use super::{safe_duration, values};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::lane_passes::{idle_families, lanecap_offer_text, offer_sig, LaneCapOffer};
use fleetd_bones::lanecap_sample::{record, sample, SampleInput, SampleSeat, LEDGER};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const TICK: &str = "timer:kernel:tick:lane-capacity";
pub const MEMO_PREFIX: &str = "stopguard-slots-";
const IDLE_WINDOW_S_KEY: &str = "bones.lanecap.idle_window_s";
const IDLE_SHARE_KEY: &str = "bones.lanecap.idle_share";
const OFFER_ESCALATE_S_KEY: &str = "bones.lanecap.offer_escalate_s";
const ALERT_REPEAT_S_KEY: &str = "bones.lanecap.alert_repeat_s";
const HEADROOM_RAISE_SHARE_KEY: &str = "planpace.headroom_raise_share";
const INCIDENTS_LEAD_KEY: &str = "incidents.lead_seat";
const DEFAULT_IDLE_WINDOW_S: f64 = 900.0;
const DEFAULT_IDLE_SHARE: f64 = 0.5;
const DEFAULT_OFFER_ESCALATE_S: f64 = 1800.0;
const DEFAULT_ALERT_REPEAT_S: f64 = 3600.0;
const FOLLOW_CAP_BYTES: u64 = 8 << 20;
const MAX_OFFERS: usize = 400;
const OFFER_SENDER: &str = "bones";

type DeliverFn = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Debug)]
struct OfferEntry {
    at: f64,
    rows: Vec<String>,
    escalated: bool,
    posted: bool,
}

#[derive(Default)]
struct IdleAlertState {
    recent: VecDeque<Value>,
    told: BTreeMap<String, f64>,
    offers: BTreeMap<(String, String, String), OfferEntry>,
    meta_told: BTreeSet<String>,
}

/// One registered seat as the sample reads it, from duty 2: its state verdict (the turn bit) and its record's family.
pub struct SeatFacts {
    pub verdict: Result<String, String>,
    pub family: Option<String>,
}
/// Every registered seat's facts; Err: the register did not read.
pub type Seats = Arc<dyn Fn() -> Result<BTreeMap<String, SeatFacts>, String> + Send + Sync>;
/// The capacity modes' rows in their own order, `(key, mode, lanes)`; Err: the modes did not read.
pub type Modes = Arc<dyn Fn(f64) -> Result<Vec<(String, String, Option<i64>)>, String> + Send + Sync>;
/// `{seat: measured per-minute share}`; empty when nothing was measured this minute.
pub type Pace = Arc<dyn Fn() -> BTreeMap<String, f64> + Send + Sync>;

const FAMILY_MEMO_S: f64 = 600.0;
const MEMO_RACY_S: f64 = 2.0;
type MemoStamp = (u64, u64, u64, u32, i128, i128);
type MemoRow = (String, i64, i64, f64);

struct Tick {
    global: PathBuf,
    seats: Seats,
    modes: Modes,
    pace: Pace,
    labels: Mutex<BTreeMap<String, (String, f64)>>,
    memos: BTreeMap<String, (MemoStamp, Option<MemoRow>)>,
    idle: IdleAlertState,
    deliver: DeliverFn,
}

fn num(v: &Value, fallback: f64) -> f64 { v.as_f64().unwrap_or(fallback) }

fn dm_deliver(global: PathBuf) -> DeliverFn {
    Arc::new(move |seat: &str, text: &str, key: &str| {
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        if !chat_dir.is_dir() {
            return Ok(());
        }
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root)
            .with_settings_root(&global);
        let room = store
            .resolve_dm_target(&fleetd_chat::store::dm_room(seat))
            .map_err(|e| e.to_string())?;
        let seed = fleetd_chat::agreement::load_machine_seed(&store)
            .ok()
            .flatten();
        fleetd_chat::post::machine_row(&store, &room, OFFER_SENDER, text, seed.as_ref(), Some(key))
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

/// Unclaimed open rows by project read from `<global>/follow.jsonl` (bounded, no-follow).
fn unclaimed_rows_by_project(global: &Path) -> BTreeMap<String, Vec<String>> {
    let path = global.join("follow.jsonl");
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, FOLLOW_CAP_BYTES, false) else {
        return BTreeMap::new();
    };
    let mut latest: BTreeMap<String, Value> = BTreeMap::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) {
            if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                latest.insert(id.to_owned(), Value::Object(obj));
            }
        }
    }
    let mut by_project: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, rec) in latest {
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(state, "done" | "closed" | "archived" | "abandoned") {
            continue;
        }
        let claimed = rec
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|r| r.to_ascii_lowercase().starts_with("claimed:"));
        let owned = rec
            .get("owner")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if claimed || owned {
            continue;
        }
        let proj = rec
            .get("project")
            .or_else(|| rec.get("about"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("fleet")
            .to_owned();
        by_project.entry(proj).or_default().push(id);
    }
    by_project
}

fn escalate_text(seat: &str, rows: &[String], fam: &str, offered_at: f64, now: f64) -> String {
    let mins = ((now - offered_at).max(0.0) / 60.0).round() as u64;
    let preview: Vec<&str> = rows.iter().take(8).map(String::as_str).collect();
    format!(
        "[ACT] idle-lane offer escalation: {seat} ({fam}) has {} offered unclaimed row(s) sitting unclaimed for {mins} min: {}.",
        rows.len(),
        preview.join(", ")
    )
}

impl IdleAlertState {
    fn evaluate(
        &mut self,
        row: Value,
        now: f64,
        settings: &Map<String, Value>,
        unclaimed: &BTreeMap<String, Vec<String>>,
        deliver: &DeliverFn,
    ) {
        let window_s = num(
            settings.get(IDLE_WINDOW_S_KEY).unwrap_or(&Value::Null),
            DEFAULT_IDLE_WINDOW_S,
        )
        .max(0.0);
        let share = num(
            settings.get(IDLE_SHARE_KEY).unwrap_or(&Value::Null),
            DEFAULT_IDLE_SHARE,
        )
        .clamp(0.0, 1.0);
        let escalate_s = num(
            settings.get(OFFER_ESCALATE_S_KEY).unwrap_or(&Value::Null),
            DEFAULT_OFFER_ESCALATE_S,
        )
        .max(0.0);
        let repeat_s = num(
            settings.get(ALERT_REPEAT_S_KEY).unwrap_or(&Value::Null),
            DEFAULT_ALERT_REPEAT_S,
        )
        .max(0.0);
        let pace_line = settings
            .get(HEADROOM_RAISE_SHARE_KEY)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x > 0.0);
        let meta_lead = settings
            .get(INCIDENTS_LEAD_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        self.recent.push_back(row);
        while self
            .recent
            .front()
            .and_then(|r| r.get("at"))
            .and_then(Value::as_f64)
            .is_some_and(|at| now - at > window_s + 120.0)
        {
            self.recent.pop_front();
        }
        if window_s <= 0.0 {
            return;
        }

        let recent_slice = self.recent.make_contiguous();
        let idle = idle_families(recent_slice, window_s, share, now, pace_line);
        let mut seat_projects: BTreeMap<String, String> = BTreeMap::new();
        for (fam, got) in &idle {
            for (seat, project, _, _) in &got.seats {
                seat_projects.insert(seat.clone(), project.clone());
            }
            if got.seats.is_empty()
                || self.told.get(fam).is_some_and(|&prev| now - prev < repeat_s)
            {
                continue;
            }
            let named: Vec<(&str, i64, i64, &[String])> = got
                .seats
                .iter()
                .filter_map(|(seat, project, run, eff)| {
                    let rows = unclaimed.get(project.as_str())?;
                    (!rows.is_empty()).then_some((seat.as_str(), *run, *eff, rows.as_slice()))
                })
                .collect();
            if named.is_empty() {
                continue;
            }
            self.told.insert(fam.clone(), now);
            for (seat, running, effective, rows) in named {
                let sig = offer_sig(rows);
                let key = (fam.clone(), seat.to_owned(), sig.clone());
                let entry = self.offers.entry(key).or_insert_with(|| OfferEntry {
                    at: now,
                    rows: rows.to_vec(),
                    escalated: false,
                    posted: false,
                });
                if !entry.posted {
                    let text = lanecap_offer_text(&LaneCapOffer {
                        seat,
                        fam,
                        pct: got.pct,
                        mode: got.mode.as_deref(),
                        running,
                        effective,
                        rows,
                        window_s: window_s as u64,
                        escalate_s: escalate_s as u64,
                    });
                    let dm_key = format!("lanes-idle-offer/{fam}/{seat}/{sig}");
                    if deliver(seat, &text, &dm_key).is_ok() {
                        entry.posted = true;
                    }
                }
            }
            while self.offers.len() > MAX_OFFERS {
                if let Some(oldest) = self
                    .offers
                    .iter()
                    .min_by(|a, b| a.1.at.total_cmp(&b.1.at))
                    .map(|(k, _)| k.clone())
                {
                    self.offers.remove(&oldest);
                } else {
                    break;
                }
            }
        }

        // Sweep offers: drop claimed/closed rows, escalate once past offer_escalate_s.
        if self.offers.is_empty() {
            self.meta_told.clear();
            return;
        }
        let all_unclaimed: BTreeSet<&str> = unclaimed
            .values()
            .flat_map(|v| v.iter().map(String::as_str))
            .collect();
        let mut keys: Vec<(String, String, String)> = self.offers.keys().cloned().collect();
        keys.sort_by(|a, b| self.offers[a].at.total_cmp(&self.offers[b].at));
        for key in keys {
            let (fam, seat, sig) = (&key.0, &key.1, &key.2);
            let current_for_seat: Option<&[String]> = seat_projects
                .get(seat)
                .and_then(|p| unclaimed.get(p).map(Vec::as_slice));
            let still: Vec<String> = self.offers[&key]
                .rows
                .iter()
                .filter(|r| match current_for_seat {
                    Some(list) => list.iter().any(|x| x == *r),
                    None => all_unclaimed.contains(r.as_str()),
                })
                .cloned()
                .collect();
            if still.is_empty() {
                self.offers.remove(&key);
                continue;
            }
            let entry = self.offers.get_mut(&key).expect("key exists");
            entry.rows = still.clone();
            if entry.escalated || now - entry.at < escalate_s {
                continue;
            }
            entry.escalated = true;
            if let Some(lead) = meta_lead {
                if !self.meta_told.contains(fam) {
                    self.meta_told.insert(fam.clone());
                    let text = escalate_text(seat, &still, fam, entry.at, now);
                    let dm_key = format!("lanes-idle-escalate/{fam}/{seat}/{sig}/{lead}");
                    let _ = deliver(lead, &text, &dm_key);
                }
            }
        }
        self.meta_told
            .retain(|fam| self.offers.keys().any(|(f, _, _)| f == fam));
    }
}

fn memo_stat(path: &Path) -> Option<(MemoStamp, bool)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        if !m.is_file() {
            return None;
        }
        let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
        let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
            .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
        Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), now - changed >= MEMO_RACY_S))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// One seat's memo `(project, lanes running, lanes it may run, memo time)`, or None when the memo does not read
/// (absent, unparsable, or no counts). Read through the same no-follow bounded reader the capacity board's memo fold
/// uses; the seat's own hooks write the file. Stat-keyed per tick so unchanged memos avoid redundant reads/parses.
fn memo_of(
    global: &Path,
    seat: &str,
    cache: &mut BTreeMap<String, (MemoStamp, Option<MemoRow>)>,
) -> Option<MemoRow> {
    let path = global.join(".state").join(format!("{MEMO_PREFIX}{seat}.json"));
    let before = memo_stat(&path);
    if let Some((stamp, true)) = before {
        if let Some((cached_stamp, cached_row)) = cache.get(seat) {
            if *cached_stamp == stamp {
                return cached_row.clone();
            }
        }
    }
    let parsed = (|| -> Option<MemoRow> {
        let bytes = fleetd_infra::fs::read_regular(&path).ok()?;
        let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
        let int = |v: Option<&Value>| v.and_then(Value::as_i64);
        let project = doc.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("-").to_string();
        Some((project, int(doc.get("running"))?, int(doc.get("effective"))?, doc.get("at").and_then(Value::as_f64)?))
    })();
    if let Some((stamp, true)) = before {
        if memo_stat(&path).is_some_and(|(after, settled)| settled && after == stamp) {
            cache.insert(seat.to_owned(), (stamp, parsed.clone()));
        } else {
            cache.remove(seat);
        }
    } else {
        cache.remove(seat);
    }
    parsed
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = fleetd_bones::kernel::secs(ctx.now);
        let v = values(&self.global);
        let every = num(v.get("bones.lanecap.sample_s").unwrap_or(&Value::Null), 60.0).max(1.0);
        ctx.wake_in(safe_duration(every));
        if v.get("bones.lanecap.enabled").and_then(Value::as_bool) == Some(false) {
            return Outcome::Unchanged;
        }
        let memo_s = num(v.get("stopguard.slots_memo_s").unwrap_or(&Value::Null), 300.0);
        let gone = num(v.get("bones.lanecap.gone_after_s").unwrap_or(&Value::Null), 0.0);
        let max_bytes = num(v.get("bones.lanecap.max_bytes").unwrap_or(&Value::Null), 16_777_216.0).max(1024.0) as u64;
        let seats = match (self.seats)() {
            Ok(s) => s,
            Err(why) => return Outcome::Failed(format!("the seat register did not read: {why}")),
        };
        let families = match (self.modes)(now) {
            Ok(f) => f,
            Err(why) => return Outcome::Failed(format!("the capacity modes did not read: {why}")),
        };
        let verdict = |seat: &str| seats.get(seat).and_then(|f| f.verdict.clone().ok());
        self.memos.retain(|seat, _| seats.contains_key(seat));
        let mut held = self.labels.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows: Vec<SampleSeat> = Vec::new();
        for (seat, facts) in &seats {
            let known = held.get(seat).is_some_and(|(_, at)| now - at < FAMILY_MEMO_S);
            let family = match (&facts.family, known) {
                (Some(f), _) => {
                    held.insert(seat.clone(), (f.clone(), now));
                    f.clone()
                }
                (None, true) => held[seat].0.clone(),
                (None, false) => "-".to_string(),
            };
            let Some((project, subs, effective, at)) = memo_of(&self.global, seat, &mut self.memos) else {
                continue;
            };
            rows.push(SampleSeat { seat: seat.clone(), project, family, subs: Some(subs), effective: Some(effective), at });
        }
        drop(held);
        let pace = (self.pace)();
        let row = sample(&SampleInput {
            now,
            seats: &rows,
            verdict: &verdict,
            families: &families,
            pace: &pace,
            memo_s,
            gone_after_s: (gone > 0.0).then_some(gone),
        });
        if record(&self.global.join(".state"), &row, max_bytes) {
            let unclaimed = unclaimed_rows_by_project(&self.global);
            self.idle.evaluate(row, now, &v, &unclaimed, &self.deliver);
            Outcome::Changed
        } else {
            Outcome::Failed(format!("the lane-capacity row was not written ({LEDGER})"))
        }
    }
}

/// Mount the lane-capacity sample tick on `bones`.
pub fn mount(bones: &Bones, global: &Path, seats: Seats, modes: Modes, pace: Pace) -> Result<(), String> {
    let every = bones.settings().raw("bones.lanecap.sample_s").and_then(Value::as_f64).unwrap_or(60.0).max(1.0);
    bones
        .mount(TICK, Mount {
            inputs: Vec::new(),
            due_in: Some(safe_duration(every)),
            at_start: false,
            doc: "one lane-capacity row a minute: each seat's running and available lanes, the families' modes, and the measured pace (fleetd/lanecap.py sample)".into(),
            body: Box::new(Tick {
                global: global.to_path_buf(),
                seats,
                modes,
                pace,
                labels: Mutex::new(BTreeMap::new()),
                memos: BTreeMap::new(),
                idle: IdleAlertState::default(),
                deliver: dm_deliver(global.to_path_buf()),
            }),
        })
        .map_err(|e| format!("duty 8 lane-capacity: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_row(at: f64, run: i64, eff: i64) -> Value {
        json!({
            "at": at,
            "seats": [["worker-a", "fleet", "morph", run, eff, "turn 0"]],
            "families": {"morph": ["NORMAL", 4]},
            "pace": {}
        })
    }

    fn settings(window_s: f64, share: f64, escalate_s: f64) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(IDLE_WINDOW_S_KEY.into(), json!(window_s));
        m.insert(IDLE_SHARE_KEY.into(), json!(share));
        m.insert(OFFER_ESCALATE_S_KEY.into(), json!(escalate_s));
        m.insert(ALERT_REPEAT_S_KEY.into(), json!(3600));
        m.insert(INCIDENTS_LEAD_KEY.into(), json!("lead-seat"));
        m
    }

    #[test]
    fn idle_window_s_zero_disables_idle_family_offers() {
        let mut state = IdleAlertState::default();
        let sent = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, k| {
            sent_c.lock().unwrap().push((s.into(), t.into(), k.into()));
            Ok(())
        });
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/1".to_owned()])]);
        let cfg = settings(0.0, 0.5, 1800.0);
        state.evaluate(sample_row(1000.0, 0, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(2000.0, 0, 5), 2000.0, &cfg, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty(), "idle_window_s=0 must suppress offers");
    }

    #[test]
    fn idle_share_and_offer_escalate_s_control_offers_and_escalations() {
        let sent = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, k| {
            sent_c.lock().unwrap().push((s.into(), t.into(), k.into()));
            Ok(())
        });
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/42".to_owned()])]);

        // Family at 2/5 (40%): under idle_share=0.3 it is NOT idle.
        let mut tight = IdleAlertState::default();
        let cfg_tight = settings(100.0, 0.3, 300.0);
        tight.evaluate(sample_row(1000.0, 2, 5), 1000.0, &cfg_tight, &unclaimed, &deliver);
        tight.evaluate(sample_row(1095.0, 2, 5), 1095.0, &cfg_tight, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty(), "40% running must not trigger under idle_share=0.3");

        // Under idle_share=0.5 it IS idle: offer fires once at 1095, then escalates past offer_escalate_s=300.
        let mut state = IdleAlertState::default();
        let cfg = settings(100.0, 0.5, 300.0);
        state.evaluate(sample_row(1000.0, 2, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(1095.0, 2, 5), 1095.0, &cfg, &unclaimed, &deliver);
        {
            let got = sent.lock().unwrap();
            assert_eq!(got.len(), 1, "expected 1 offer DM: {got:?}");
            assert_eq!(got[0].0, "worker-a");
            assert!(got[0].1.contains("task/42"));
            assert!(got[0].1.contains("5 min"), "offer text must carry offer_escalate_s/60: {}", got[0].1);
        }

        // Before offer_escalate_s (at +200s): no escalation yet.
        state.evaluate(sample_row(1295.0, 2, 5), 1295.0, &cfg, &unclaimed, &deliver);
        assert_eq!(sent.lock().unwrap().len(), 1);

        // At/past offer_escalate_s (at +305s): one escalation to incidents.lead_seat.
        state.evaluate(sample_row(1400.0, 2, 5), 1400.0, &cfg, &unclaimed, &deliver);
        {
            let got = sent.lock().unwrap();
            assert_eq!(got.len(), 2, "expected 1 escalation DM: {got:?}");
            assert_eq!(got[1].0, "lead-seat");
            assert!(got[1].1.contains("escalation"));
            assert!(got[1].1.contains("task/42"));
        }

        // Subsequent pass does not duplicate escalation.
        state.evaluate(sample_row(1460.0, 2, 5), 1460.0, &cfg, &unclaimed, &deliver);
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
}
