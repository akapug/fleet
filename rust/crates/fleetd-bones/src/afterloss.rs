//! The after-only loss alarm on duty 5's clock: gen3 fleetd/bones/afterloss.py (8262f656f1, 164 lines), moved here. A hook
//! call this front answered whose after-work (the turn's end edge, the in-flight tools, the call edge) never reached the hook
//! record pages a named seat, once an episode, and one [FYI] when the losses stop.
//!
//!   tick `after-only-loss`  every `bones.afteronly.sample_s`: what each loss counter of this front's own `hook.stats` added since the
//!                          last pass of the same process, folded into the episode kept in `<fleet global>/.state/after-only-loss.json`.
//!
//! THE CLASS (gen3 11-27, meld-1795760379 H1): before the alarm nothing read the loss counts, so a lost Stop left its seat
//! BUSY, then UNKNOWN, until its next turn, with no word to anyone.
//!
//! WHAT IS A LOSS HERE (divergence `afteronly-loss-reads-the-one-front`). gen3 had two fronts: fleetd-rs answered natively and
//! handed the after-work to the Python front over `hook.after`, so gen3 read fleetd-rs's `hook.share` after_only counters on
//! run/fleetd-native.sock and the Python front's `Host.counts`. gen5 is one front that answers and settles its own calls (duty
//! 6, fleetd-hooks duty.rs), so there is no native socket and no relay; the class's counters are this front's own:
//! `settle_evicted` (an answered call dropped unsettled past its bound), `after_failed` (a settlement whose after-work failed),
//! and `after_only_invalid` / `after_only_failed` (a `hook.after` hand-back that did not parse or did not settle). The page
//! names those counters and the record, never a native socket. The episode, the once-an-episode page, the clear after
//! `bones.afteronly.clear_after_s` and the same-process rule are gen3's: counters count from this process's start, so a pass
//! judges what moved since the last pass of the same pid, and a restart's counts are all new.

use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::settings::{file_values, value};
use crate::Bones;
use fleetd_infra::fs::{read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub const TICK: &str = "timer:kernel:tick:after-only-loss";
pub const MEMO: &str = "after-only-loss.json";
const MEMO_MAX: u64 = 4 << 20;

fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}
/// This front's `hook.stats` counters that are an answered call whose record was never written.
pub const LOST: [&str; 4] = ["settle_evicted", "after_failed", "after_only_invalid", "after_only_failed"];

/// This front's `hook.stats` document (duty 6's `HooksDuty::stats`), read once a pass.
pub type Stats = Arc<dyn Fn() -> Value + Send + Sync>;
/// One keyed DM to a seat: (seat, text, key) (fleetd_bones::bnw::Tell).
pub type Tell = crate::bnw::Tell;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AfterLossEpisode {
    pub since: f64,
    #[serde(default)]
    pub last_at: f64,
    pub seat: Option<String>,
    pub lost: BTreeMap<String, u64>,
    pub paged: bool,
}

/// What each counter added since `before`: everything when the run is not the same one, or a counter went back (gen3 `moved`).
pub fn moved(now_counts: &BTreeMap<String, u64>, before: Option<&BTreeMap<String, u64>>, same_run: bool) -> BTreeMap<String, u64> {
    now_counts
        .iter()
        .map(|(word, &n)| {
            let was = if same_run { before.and_then(|b| b.get(word).copied()).unwrap_or(0) } else { 0 };
            (word.clone(), if n >= was { n - was } else { n })
        })
        .collect()
}

fn words(lost: &BTreeMap<String, u64>) -> String {
    lost.iter().filter(|(_, n)| **n > 0).map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ")
}

/// The page (gen3 `page_text`, its native socket gone: divergence `afteronly-loss-reads-the-one-front`).
pub fn page_text(seat: &str, lost: &BTreeMap<String, u64>) -> String {
    format!(
        "[ACT] @{seat} hook after-work LOST: {} answered hook call(s) never reached the hook record ({}). Each is a turn edge, \
         in-flight tool or call edge never written (the front's settlement, fleetd-hooks settle): a seat may read BUSY, then \
         UNKNOWN, until its next turn, and autofold and relaunch wait on it. Read the front's hook.stats settle_evicted, \
         after_failed and after_only_*; the record is <fleet global>/.state/{MEMO}.",
        lost.values().copied().fold(0u64, u64::saturating_add),
        words(lost)
    )
}

/// The all-clear (gen3 `clear_text`, without its "native").
pub fn clear_text(seat: &str, episode: &AfterLossEpisode, now: f64) -> String {
    format!(
        "[FYI] @{seat} hook after-work losses stopped: {} lost over {} min ({}), none since {} min ago.",
        episode.lost.values().copied().fold(0u64, u64::saturating_add),
        (episode.last_at as i64).saturating_sub(episode.since as i64).div_euclid(60),
        words(&episode.lost),
        (now as i64).saturating_sub(episode.last_at as i64).div_euclid(60)
    )
}

/// The alarm's settings, read live at each pass (gen3 `pk.setting_or` with the catalog's defaults).
#[derive(Clone, Debug)]
pub struct AfterLossSettings {
    pub enabled: bool,
    pub sample_s: f64,
    pub clear_after_s: f64,
    /// `bones.afteronly.page_seat`, else `incidents.lead_seat`, else none.
    pub seat: Option<String>,
}

impl AfterLossSettings {
    pub fn read(values: &Map<String, Value>) -> Result<AfterLossSettings, String> {
        let get = |key: &str| value(values, key);
        let text = |key: &str| get(key).map(|v| v.as_str().unwrap_or_default().to_owned());
        let seat = Some(text("bones.afteronly.page_seat")?).filter(|s| !s.is_empty())
            .or(Some(text("incidents.lead_seat")?).filter(|s| !s.is_empty()));
        Ok(AfterLossSettings {
            enabled: get("bones.afteronly.enabled")?.as_bool().unwrap_or_default(),
            sample_s: get("bones.afteronly.sample_s")?.as_f64().unwrap_or_default(),
            clear_after_s: get("bones.afteronly.clear_after_s")?.as_f64().unwrap_or_default(),
            seat,
        })
    }
}

/// The loss words of a `hook.stats` document, each 0 when it does not name it.
pub fn lost_counts(stats: &Value) -> BTreeMap<String, u64> {
    LOST.iter().map(|w| ((*w).to_owned(), stats.get(*w).and_then(Value::as_u64).unwrap_or(0))).collect()
}

/// The alarm's state: the memo as it read (gen3 `_load`: a memo that does not read is {}), so a key this port does not
/// write (gen3's `native` reading) is kept as it was.
pub struct AfterLoss {
    pub state_dir: PathBuf,
    pub pid: u32,
    pub memo: Map<String, Value>,
}

impl AfterLoss {
    pub fn open(state_dir: &Path, pid: u32) -> AfterLoss {
        let memo = read_no_follow(&state_dir.join(MEMO), MEMO_MAX, false)
            .ok()
            .and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        AfterLoss { state_dir: state_dir.to_path_buf(), pid, memo }
    }

    /// One pass (gen3 `fire`): `deliver(seat, text, key)` answers whether the row is written. The episode is kept as
    /// the object it read, its numbers as written.
    pub fn step(&mut self, counts: BTreeMap<String, u64>, now: f64, s: &AfterLossSettings, deliver: &mut dyn FnMut(Option<&str>, &str, &str) -> bool) {
        if !s.enabled {
            return;
        }
        let last = self.memo.get("front").and_then(Value::as_object);
        let before: Option<BTreeMap<String, u64>> =
            last.and_then(|l| l.get("counts")).and_then(|c| serde_json::from_value(c.clone()).ok());
        let same = last.and_then(|l| l.get("pid")).and_then(Value::as_u64) == Some(u64::from(self.pid));
        let lost: BTreeMap<String, u64> = moved(&counts, before.as_ref(), same).into_iter().filter(|(_, n)| *n > 0).collect();
        self.memo.insert("front".into(), json!({"counts": counts, "pid": self.pid, "at": now}));
        let mut episode: Option<Map<String, Value>> = self.memo.get("episode").and_then(Value::as_object).cloned();
        // gen3 writes the episode key only when an episode opens, grows or clears; a quiet pass leaves the memo's as it read.
        let mut touched = false;
        if !lost.is_empty() {
            touched = true;
            let ep = episode.get_or_insert_with(|| {
                let mut ep = Map::new();
                ep.insert("since".into(), json!(now));
                ep.insert("seat".into(), json!(s.seat));
                ep.insert("lost".into(), json!({}));
                ep.insert("paged".into(), json!(false));
                ep
            });
            let held = ep.entry("lost").or_insert_with(|| json!({}));
            if let Some(held) = held.as_object_mut() {
                for (word, n) in &lost {
                    let was = held.get(word).and_then(Value::as_u64).unwrap_or(0);
                    held.insert(word.clone(), json!(was.saturating_add(*n)));
                }
            }
            ep.insert("last_at".into(), json!(now));
            if !fleetd_infra::json::truthy_opt(ep.get("paged")) {
                let v = view(ep);
                let text = page_text(v.seat.as_deref().unwrap_or("None"), &v.lost);
                let paged = deliver(v.seat.as_deref(), &text, &format!("after-only-loss/{}", v.since as i64));
                ep.insert("paged".into(), json!(paged));
            }
        } else if let Some(ep) = &episode {
            let v = view(ep);
            if now - v.last_at >= s.clear_after_s {
                if fleetd_infra::json::truthy_opt(ep.get("paged")) {
                    let text = clear_text(v.seat.as_deref().unwrap_or("None"), &v, now);
                    deliver(v.seat.as_deref(), &text, &format!("after-only-loss-clear/{}", v.since as i64));
                }
                episode = None;
                touched = true;
            }
        }
        if touched {
            self.memo.insert("episode".into(), episode.map_or(Value::Null, Value::Object));
        }
        self.memo.insert("at".into(), json!(now));
        // gen3 `_save`: a memo that does not write is the next pass's to write; the alarm itself never stops on it.
        let _ = std::fs::create_dir_all(&self.state_dir).map_err(|e| e.to_string()).and_then(|()| {
            replace_atomic(&self.state_dir.join(MEMO), dumps_value(&Value::Object(self.memo.clone()), None, true).as_bytes(), ReplaceOptions { mode: 0o644 })
                .map_err(|e| e.to_string())
        });
    }
}

/// An episode object read as the texts read it: `last_at` falls back to `since` (gen3 `episode.get("last_at", episode["since"])`).
fn view(ep: &Map<String, Value>) -> AfterLossEpisode {
    let num = |k: &str| ep.get(k).filter(|v| v.is_number()).and_then(Value::as_f64);
    let since = num("since").unwrap_or_default();
    AfterLossEpisode {
        since,
        last_at: num("last_at").unwrap_or(since),
        seat: ep.get("seat").and_then(Value::as_str).map(str::to_owned),
        lost: ep.get("lost").and_then(Value::as_object).map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_u64()?))).collect()).unwrap_or_default(),
        paged: fleetd_infra::json::truthy_opt(ep.get("paged")),
    }
}

struct Tick {
    alarm: AfterLoss,
    stats: Stats,
    tell: Tell,
    state_root: PathBuf,
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match AfterLossSettings::read(&file_values(&self.state_root)) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        ctx.wake_in(safe_duration_secs(s.sample_s));
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let before = self.alarm.memo.get("episode").cloned();
        let tell = Arc::clone(&self.tell);
        // gen3 kernel.deliver: no seat is no delivery ("no seat or no delivery bound"), so the page waits for one.
        let mut deliver = |seat: Option<&str>, text: &str, key: &str| seat.is_some_and(|seat| tell(seat, text, key).is_ok());
        self.alarm.step(lost_counts(&(self.stats)()), now, &s, &mut deliver);
        if self.alarm.memo.get("episode").cloned() == before { Outcome::Unchanged } else { Outcome::Changed }
    }
}

/// Mount the tick over this front's `hook.stats` (`stats`), paging through duty 5's DM lane (`tell`); first due at
/// `bones.afteronly.sample_s` (gen3 `mount`).
pub fn mount(bones: &Bones, stats: Stats, tell: Tell) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let s = AfterLossSettings::read(&file_values(&root))?;
    let alarm = AfterLoss::open(&root.join(".state"), std::process::id());
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: Some(safe_duration_secs(s.sample_s)),
        at_start: false,
        doc: "each answered hook call whose after-work never reached the hook record (hook.stats settle_evicted, after_failed, after_only_*) pages bones.afteronly.page_seat once an episode".into(),
        body: Box::new(Tick { alarm, stats, tell, state_root: root }),
    })
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn clear_text_and_page_text_saturate_extreme_timestamps_and_counters() {
        let mut lost = BTreeMap::new();
        lost.insert("after_failed".to_string(), u64::MAX);
        lost.insert("settle_evicted".to_string(), 1);
        let page = page_text("lead", &lost);
        assert!(page.contains(&u64::MAX.to_string()));
        let ep = AfterLossEpisode {
            since: -1e20,
            last_at: 100.0,
            seat: Some("lead".into()),
            lost,
            paged: true,
        };
        let cleared = clear_text("lead", &ep, 200.0);
        assert!(cleared.contains("losses stopped"));
    }

    #[test]
    fn afterloss_step_saturates_counter_overflow() {
        let dir = std::env::temp_dir().join(format!("g5-afterloss-w2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut alarm = AfterLoss {
            state_dir: dir.clone(),
            pid: 7,
            memo: Map::new(),
        };
        alarm.memo.insert(
            "episode".into(),
            json!({
                "since": 100.0,
                "last_at": 100.0,
                "seat": "lead",
                "lost": {"after_failed": u64::MAX},
                "paged": true,
            }),
        );
        let settings = AfterLossSettings {
            enabled: true,
            sample_s: 60.0,
            clear_after_s: 1800.0,
            seat: Some("lead".into()),
        };
        let mut counts = BTreeMap::new();
        counts.insert("after_failed".to_string(), 1);
        let mut deliver = |_seat: Option<&str>, _text: &str, _key: &str| true;
        alarm.step(counts, 200.0, &settings, &mut deliver);
        let got = alarm
            .memo
            .get("episode")
            .and_then(|e| e.get("lost"))
            .and_then(|l| l.get("after_failed"))
            .and_then(Value::as_u64);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, Some(u64::MAX));
    }
}
