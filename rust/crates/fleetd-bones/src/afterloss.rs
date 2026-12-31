//!   tick `after-only-loss`  every `bones.afteronly.sample_s`: what each loss counter of this front's own `hook.stats` added since the
//!   last pass of the same process, folded into the episode kept in `<fleet global>/.state/after-only-loss.json`.

use crate::holder::{Asked, Duties, Holders};
use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::settings::file_values;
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

pub fn clear_text(seat: &str, episode: &AfterLossEpisode, now: f64) -> String {
    format!(
        "[FYI] @{seat} hook after-work losses stopped: {} lost over {} min ({}), none since {} min ago.",
        episode.lost.values().copied().fold(0u64, u64::saturating_add),
        (episode.last_at as i64).saturating_sub(episode.since as i64).div_euclid(60),
        words(&episode.lost),
        (now as i64).saturating_sub(episode.last_at as i64).div_euclid(60)
    )
}

#[derive(Clone, Debug)]
pub struct AfterLossSettings {
    pub enabled: bool,
    pub sample_s: f64,
    pub clear_after_s: f64,
    /// The seat that holds `afteronly` (holder.rs), else `incidents.lead_seat`, else none.
    pub seat: Option<String>,
    /// Why the page came to the lead, when the holder cannot answer.
    pub why: Option<String>,
}

/// Whether the after-only hook-loss alarm tick runs.
const AFTERONLY_ENABLED: bool = true;
/// Seconds between after-only hook-loss samples.
const AFTERONLY_SAMPLE_S: f64 = 60.0;
/// Seconds of zero new losses before an after-only episode clears.
const AFTERONLY_CLEAR_AFTER_S: f64 = 1800.0;

impl AfterLossSettings {
    pub fn read(values: &Map<String, Value>) -> Result<AfterLossSettings, String> {
        AfterLossSettings::read_at(values, &Duties::new(Path::new(""), Arc::new(|_| None), Arc::new(|_| None)))
    }

    fn read_at(values: &Map<String, Value>, duties: &Duties) -> Result<AfterLossSettings, String> {
        let now = crate::settings::now_secs();
        let lead = crate::settings::timed_value(values, "incidents.lead_seat", now)?;
        let asked = duties.ask_by(&Holders::read(values, now), "afteronly", None, || lead.as_str().map(str::to_owned));
        let (seat, why) = asked.map_or((None, None), |a| (Some(a.seat), a.why));
        Ok(AfterLossSettings {
            enabled: AFTERONLY_ENABLED,
            sample_s: AFTERONLY_SAMPLE_S,
            clear_after_s: AFTERONLY_CLEAR_AFTER_S,
            seat,
            why,
        })
    }
}

/// The loss words of a `hook.stats` document, each 0 when it does not name it.
pub fn lost_counts(stats: &Value) -> BTreeMap<String, u64> {
    LOST.iter().map(|w| ((*w).to_owned(), stats.get(*w).and_then(Value::as_u64).unwrap_or(0))).collect()
}

pub struct AfterLoss {
    pub state_dir: PathBuf,
    pub pid: u32,
    pub memo: Map<String, Value>,
    /// The counts, their process and the episode as they stand on the disk.
    saved: Option<(Value, Value)>,
}

impl AfterLoss {
    pub fn open(state_dir: &Path, pid: u32) -> AfterLoss {
        let memo = read_no_follow(&state_dir.join(MEMO), MEMO_MAX, false)
            .ok()
            .and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        AfterLoss { state_dir: state_dir.to_path_buf(), pid, memo, saved: None }
    }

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
        let says = (json!([counts, self.pid]), self.memo.get("episode").cloned().unwrap_or(Value::Null));
        if self.saved.as_ref() == Some(&says) {
            return;
        }
        self.saved = std::fs::create_dir_all(&self.state_dir).map_err(|e| e.to_string()).and_then(|()| {
            replace_atomic(&self.state_dir.join(MEMO), dumps_value(&Value::Object(self.memo.clone()), None, true).as_bytes(), ReplaceOptions { mode: 0o644 })
                .map_err(|e| e.to_string())
        }).ok().map(|()| says);
    }
}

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
    duties: Duties,
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match AfterLossSettings::read_at(&file_values(&self.state_root), &self.duties) {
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
        let mut deliver = |seat: Option<&str>, text: &str, key: &str| seat.is_some_and(|seat| {
            let why = s.why.clone().filter(|_| s.seat.as_deref() == Some(seat));
            tell(seat, &Asked { seat: seat.to_owned(), why }.say(text), key).is_ok()
        });
        self.alarm.step(lost_counts(&(self.stats)()), now, &s, &mut deliver);
        if self.alarm.memo.get("episode").cloned() == before { Outcome::Unchanged } else { Outcome::Changed }
    }
}

pub fn mount(bones: &Bones, stats: Stats, tell: Tell) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let s = AfterLossSettings::read(&file_values(&root))?;
    let alarm = AfterLoss::open(&root.join(".state"), std::process::id());
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: Some(safe_duration_secs(s.sample_s)),
        at_start: false,
        doc: "each answered hook call whose after-work never reached the hook record (hook.stats settle_evicted, after_failed, after_only_*) pages the seat that holds `afteronly` once an episode".into(),
        body: Box::new(Tick { alarm, stats, tell, state_root: root, duties: bones.duties() }),
    })
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn a_quiet_pass_leaves_the_memo_and_a_loss_writes_it() {
        let dir = std::env::temp_dir().join(format!("g5-afterloss-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut alarm = AfterLoss::open(&dir, 7);
        let s = AfterLossSettings { enabled: true, sample_s: 60.0, clear_after_s: 1800.0, seat: None, why: None };
        let mut pass = |now: f64, lost: u64| {
            alarm.step(lost_counts(&json!({"after_failed": lost})), now, &s, &mut |_, _, _| false);
            std::fs::read_to_string(dir.join(MEMO)).unwrap()
        };
        let first = pass(100.0, 0);
        assert_eq!(pass(160.0, 0), first, "a quiet pass wrote the memo anew");
        let lost = pass(220.0, 2);
        assert!(lost != first && lost.contains("\"episode\""), "{lost}");
        let _ = std::fs::remove_dir_all(&dir);
    }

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
            saved: None,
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
            why: None,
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
