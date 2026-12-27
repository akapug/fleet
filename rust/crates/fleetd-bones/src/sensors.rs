
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{secs, Answer, Breach, Obligation};
use crate::stack_pass::{layer_state, stack_read, LayerRow, LayerState, StackItem, LAYERS};

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TICK: &str = "timer:kernel:tick:sensors";
pub const LOOK: &str = "timer:kernel:sub:sensor-look";
pub const DISAGREE_SUB: &str = "timer:kernel:sub:sensor-disagree";
pub const PAGE: &str = "sensor-page";
pub const FILE: &str = "sensor-trust.json";

/// The published board: the look's `publish` writes it, and the spawn hold (fleetd-hooks stack.board) reads it.
pub fn board_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state/sensor-board.json")
}

pub const UNCHECKED: &str = "unchecked";
pub const STAGED: &str = "staged";
pub const TRUSTED: &str = "trusted";
pub const DISAGREE: &str = "disagree";
const JUDGE: &str = "judge-1";
const KEPT: [&str; 8] = ["version", "state", "since", "agree", "disagree", "onset", "why", "last"];

/// What one reader covers: the stack watch's own window (the last `span` calls, seconds or looks) and its words.
pub use crate::stack_pass::watch::{Window, WindowUnit};
use crate::stack_pass::watch::{window_words, ResidentSettings, ResidentState};

/// A sensor's second method: (Some(true) the two agree | Some(false) they disagree | None not comparable this look, the
/// second method's reading in words), and the two readers' windows this look (None: both read one window).
pub struct Check {
    pub version: String,
    pub doc: String,
    pub compare: Compare,
    pub windows: Option<Windows>,
}

/// A second method's comparison of one item at a look's instant: (agree?, its reading in words).
pub type Compare = Box<dyn Fn(&StackItem, f64) -> (Option<bool>, String) + Send + Sync>;
/// The two readers' windows this look.
pub type Windows = Box<dyn Fn() -> (Window, Window) + Send + Sync>;

/// One stack layer as the native board lists it: (layer, title, its items).
type LayerItems = (String, String, Vec<Map<String, Value>>);

/// The stack's raw verdict rows now, or None while no stack is mounted.
pub type Rows = Arc<dyn Fn(f64) -> Option<Vec<LayerRow>> + Send + Sync>;


fn near(a: f64, b: f64, pct: f64) -> bool {
    (a - b).abs() <= a.abs().max(b.abs()) * pct / 100.0
}

fn two(a: f64, b: f64, bar: f64, pct: f64) -> bool {
    (a >= bar) == (b >= bar) || near(a, b, pct)
}

pub(crate) fn check_resident_growth(
    state: &ResidentState,
    settings: &ResidentSettings,
    agree_pct: f64,
) -> (Option<bool>, String) {
    let Some(detail) = &state.resident_growth else {
        return (None, "UNKNOWN (no resident memory growth samples)".into());
    };
    let mut compared = Vec::new();
    let mut diffs = Vec::new();
    for (unit, g) in detail {
        if g.span < settings.growth_min_s {
            continue;
        }
        let (Some(rss), Some(smaps)) = (g.mb_h, g.smaps_mbh) else {
            continue;
        };
        compared.push(format!("{unit}: status {rss:+.0} vs smaps {smaps:+.0} MB/h"));
        if !two(rss, smaps, settings.growth_mb_h, agree_pct) {
            diffs.push(format!("{unit}: status {rss:+.0} vs smaps {smaps:+.0} MB/h"));
        }
    }
    if compared.is_empty() {
        return (
            None,
            format!(
                "UNKNOWN (no comparable status/smaps floor slope of {}s for any resident)",
                settings.growth_min_s as i64
            ),
        );
    }
    if diffs.is_empty() {
        (
            Some(true),
            format!(
                "status vs smaps_rollup agree on {} resident(s) ({})",
                compared.len(),
                compared.join("; ")
            ),
        )
    } else {
        (
            Some(false),
            format!("status vs smaps_rollup disagree ({})", diffs.join("; ")),
        )
    }
}

/// The look's settings as the latest look read them, else the named defaults (before the first look no reading exists
/// to compare anyway).
fn look_settings(hub: &crate::stack_pass::look::Hub) -> crate::stack_pass::look::LookSettings {
    hub.settings.clone().unwrap_or_else(crate::stack_pass::look::LookSettings::defaults)
}

pub fn from_stack(
    hub: &crate::stack_pass::look::Held,
    live: &crate::settings::Live,
    global_dir: &std::path::Path,
) -> (Rows, BTreeMap<String, Check>) {
    use crate::stack_pass::{fmt_g, view, P99_MIN_SAMPLES};
    let ground = Arc::clone(hub);
    let rows_ground = Arc::clone(&ground);
    let rows: Rows = Arc::new(move |now| {
        let hub = hold(&rows_ground);
        Some(view::verdict(&hub, now).0)
    });
    let num = |key: &'static str| {
        let live = live.clone();
        move || live.now().num(key)
    };
    let (recent_s, agree_pct) = (num("sensors.hook_recent_s"), num("sensors.agree_pct"));
    let mut checks = BTreeMap::new();
    {
        let agree_pct = agree_pct.clone();
        let recent_s = recent_s.clone();
        let hub = Arc::clone(&ground);
        checks.insert(
            "hub.hook_p99".to_string(),
            Check {
                version: "hook-p99-1".into(),
                doc: "the last sensors.hook_recent_s of calls by time against the ring's last 512 by count".into(),
                compare: Box::new(move |_, _| {
                    let h = hold(&hub);
                    if h.at.is_none() {
                        return (None, "no hub reading yet".into());
                    }
                    let look = look_settings(&h);
                    let r = &h.reading;
                    let Some(a) = r.hook_p99_ms else {
                        return (None, "the ring's p99 is unread".into());
                    };
                    let need = look.bars.hook_min_calls.max(P99_MIN_SAMPLES);
                    let Some(b) = r.hook_recent_p99_ms else {
                        return (
                            None,
                            format!(
                                "{} calls in the last {}s (needs {})",
                                r.hook_recent_calls,
                                fmt_g(recent_s()),
                                need
                            ),
                        );
                    };
                    let same = two(a, b, look.bars.hook_p99_ms, agree_pct());
                    (
                        Some(same),
                        format!(
                            "p99 {b:.0}ms over the {} calls of the last {}s; the ring's last {} calls {a:.0}ms",
                            r.hook_recent_calls,
                            fmt_g(recent_s()),
                            r.hook_calls
                        ),
                    )
                }),
                windows: {
                    let (hub, recent_s) = (Arc::clone(&ground), num("sensors.hook_recent_s"));
                    Some(Box::new(move || {
                        let h = hold(&hub);
                        let calls = h.reading.hook_calls;
                        (
                            Window { unit: WindowUnit::Calls, span: (calls > 0).then_some(calls as f64) },
                            Window { unit: WindowUnit::Seconds, span: Some(recent_s()) },
                        )
                    }))
                },
            },
        );
    }
    {
        let agree_pct = agree_pct.clone();
        let hub = Arc::clone(&ground);
        checks.insert(
            "hub.resident_read_rate".to_string(),
            Check {
                version: "resident-read-1".into(),
                doc: "the last look alone against the window, over each resident's rchar".into(),
                compare: Box::new(move |_, _| {
                    let h = hold(&hub);
                    let Some(table) = &h.residents.resident_read else {
                        return (None, "no resident with two looks of counters yet".into());
                    };
                    let rows: Vec<(f64, f64)> =
                        table.values().filter_map(|(w, s, _)| Some((*w.as_ref()?, *s.as_ref()?))).collect();
                    if rows.is_empty() {
                        return (None, "no resident with two looks of counters yet".into());
                    }
                    let long = rows.iter().map(|r| r.0).fold(f64::NEG_INFINITY, f64::max);
                    let short = rows.iter().map(|r| r.1).fold(f64::NEG_INFINITY, f64::max);
                    let look = look_settings(&h);
                    let bar = look.residents.read_mbps;
                    (
                        Some(two(long, short, bar, agree_pct())),
                        format!("the last look alone reads {short:.1} MB/s, the window {long:.1} MB/s"),
                    )
                }),
                windows: {
                    let hub = Arc::clone(&ground);
                    Some(Box::new(move || {
                        let h = hold(&hub);
                        let look = look_settings(&h);
                        (
                            Window { unit: WindowUnit::Seconds, span: Some(look.residents.read_window_s) },
                            Window { unit: WindowUnit::Looks, span: Some(1.0) },
                        )
                    }))
                },
            },
        );
    }
    {
        let agree_pct = agree_pct.clone();
        let hub = Arc::clone(&ground);
        checks.insert(
            "hub.resident_memory_growth".to_string(),
            Check {
                version: "resident-growth-2".into(),
                doc: "each direct unit process's status VmRSS against its smaps_rollup Rss over identical endpoints"
                    .into(),
                compare: Box::new(move |_, _| {
                    let h = hold(&hub);
                    check_resident_growth(&h.residents, &look_settings(&h).residents, agree_pct())
                }),
                windows: None,
            },
        );
    }
    {
        let agree_pct = agree_pct.clone();
        let hub = Arc::clone(&ground);
        checks.insert(
            "hub.call_scopes_cpu".to_string(),
            Check {
                version: "call-cpu-1".into(),
                doc: "the scopes the hub-cost watch holds against a walk of every call scope".into(),
                compare: Box::new(move |_, _| {
                    let h = hold(&hub);
                    let Some((walk, watch, n, held)) = h.residents.call_cores else {
                        return (None, "one walk of the call scopes so far".into());
                    };
                    let Some(watch) = watch else {
                        return (None, "no hub-cost watch runs in this process".into());
                    };
                    let look = look_settings(&h);
                    let cores = h
                        .reading
                        .cores
                        .or(Some(h.residents.cores))
                        .filter(|c| *c > 0)
                        .unwrap_or(1);
                    let bar = cores as f64 * look.residents.call_cores_pct / 100.0;
                    (
                        Some(two(walk, watch, bar, agree_pct())),
                        format!(
                            "the hub-cost watch sees {watch:.1} cores over {} calls; the walk {walk:.1} over {n}",
                            held.unwrap_or(0)
                        ),
                    )
                }),
                windows: None,
            },
        );
    }
    {
        let hub = Arc::clone(&ground);
        let state_dir = global_dir.join(".state");
        let live = live.clone();
        let shell_seen_s = move || crate::settings::value(&live.now().values, "stack.fab.shell_seen_s").ok().and_then(|v| v.as_f64()).filter(|v| v.is_finite() && *v > 0.0).unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("stack.fab.shell_seen_s"));
        checks.insert(
            "fab.fab_client_binds".to_string(),
            Check {
                version: "fab-bind-1".into(),
                doc: "fleetd's `fab whoami` probe from a registered checkout against what seats' own fab calls answered inside stack.fab.shell_seen_s".into(),
                compare: Box::new(move |_, now| {
                    let h = hold(&hub);
                    let Some((_, (ok, _line))) = h.layers.fab_bind.as_ref().and_then(|t| t.good.as_ref()) else {
                        return (None, "no probe of the shell binding held".into());
                    };
                    let Some(ok) = *ok else { return (None, "no probe of the shell binding held".into()); };
                    let (seen, words) = crate::ops_passes::fabbind::seen(&state_dir, now, shell_seen_s());
                    match seen {
                        Some(seen) => (Some(seen == ok), words),
                        None => (None, words),
                    }
                }),
                windows: None,
            },
        );
    }
    (rows, checks)
}

pub fn slug(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::new();
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() { out.push(c) } else if !out.ends_with('_') { out.push('_') }
    }
    out.trim_matches('_').to_string()
}

pub fn sensor_id(layer: &str, item: &str) -> String {
    format!("{layer}.{}", slug(item))
}

#[derive(Clone, Debug, Default)]
struct Trust {
    version: String,
    state: String,
    since: Option<f64>,
    agree: u64,
    disagree: u64,
    onset: Option<f64>,
    why: Option<String>,
    last: Option<f64>,
    streak: u64,
    second: String,
    measured_at: Option<f64>,
    agreement: Option<bool>,
}

impl Trust {
    fn kept(&self) -> Value {
        let all = json!({"version": self.version, "state": self.state, "since": self.since, "agree": self.agree, "disagree": self.disagree,
               "onset": self.onset, "why": self.why, "last": self.last});
        Value::Object(KEPT.iter().map(|k| (k.to_string(), all[*k].clone())).collect())
    }
}

/// What every hook reads; `readings` is replaced whole by each look.
#[derive(Default)]
pub struct Board {
    pub at: Option<f64>,
    pub max_age_s: f64,
    pub readings: BTreeMap<String, Map<String, Value>>,
    trust: BTreeMap<String, Trust>,
    pub distrusted: BTreeSet<String>,
    /// Why the look read no stack (none mounted), or None.
    pub unread: Option<String>,
}

pub type Held = Arc<Mutex<Board>>;

fn load(path: &std::path::Path) -> BTreeMap<String, Trust> {
    let doc: Value = fleetd_infra::fs::read_regular(path).ok().and_then(|b| fleetd_infra::json::decode(&b).ok()).unwrap_or(Value::Null);
    let mut out = BTreeMap::new();
    if doc["v"] != 1 {
        return out;
    }
    for (sid, row) in doc["sensors"].as_object().into_iter().flatten() {
        let state = row["state"].as_str().unwrap_or("");
        if ![STAGED, TRUSTED, DISAGREE].contains(&state) || !row["version"].is_string() {
            continue;
        }
        out.insert(sid.clone(), Trust {
            version: row["version"].as_str().unwrap_or("").into(),
            state: state.into(),
            since: row["since"].as_f64(),
            agree: row["agree"].as_u64().unwrap_or(0),
            disagree: row["disagree"].as_u64().unwrap_or(0),
            onset: row["onset"].as_f64(),
            why: row["why"].as_str().map(str::to_owned),
            last: row["last"].as_f64(),
            ..Trust::default()
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn judge(t: &mut Trust, agree: Option<bool>, said: &str, now: f64, stage_s: f64, min_looks: u64, streak: u64, max_gap_s: f64, one_window: bool) -> bool {
    let before = t.kept();
    let last = t.last;
    t.second = said.to_string();
    t.measured_at = agree.map(|_| now);
    t.agreement = agree;
    if last.is_none_or(|l| !(0.0..=max_gap_s).contains(&(now - l))) || agree != Some(true) {
        t.since = None;
        t.agree = 0;
        if t.state != DISAGREE {
            t.state = STAGED.into();
        }
    }
    t.last = (agree == Some(true)).then_some(now);
    match agree {
        None => t.streak = 0,
        Some(true) => {
            t.streak = 0;
            if t.state == DISAGREE {
                t.state = STAGED.into();
                t.since = Some(now);
                t.agree = 0;
                t.onset = None;
            }
            t.since.get_or_insert(now);
            if last != Some(now) {
                t.agree += 1;
            }
            if t.state == STAGED && now - t.since.unwrap_or(now) >= stage_s && t.agree >= min_looks {
                t.state = TRUSTED.into();
            }
        }
        Some(false) if !one_window => t.streak = 0,
        Some(false) => {
            t.streak += 1;
            if t.streak >= streak && t.state != DISAGREE {
                t.state = DISAGREE.into();
                t.onset = Some(now);
                t.why = Some(said.to_string());
                t.disagree += 1;
            }
        }
    }
    before != t.kept()
}

struct Sensors {
    board: Held,
    rows: Rows,
    checks: BTreeMap<String, Check>,
    live: crate::settings::Live,
    global_dir: PathBuf,
}

impl Sensors {
    fn look(&self, now: f64) {
        let s = self.live.now();
        let look_s = s.num("stack.look_s");
        // This tick is the only writer. Build the next board off-lock so a slow second
        // method or write leaves the last complete board available to readers.
        let trust = hold(&self.board).trust.clone();
        let mut board = Board { at: Some(now), max_age_s: 4.0 * look_s, trust, ..Board::default() };
        if !s.flag("sensors.enabled") {
            self.publish(&board, None);
            *hold(&self.board) = board;
            return;
        }
        let Some(rows) = (self.rows)(now) else {
            board.unread = Some("no stack is mounted on this kernel (fleet q stack)".into());
            // Nothing to publish: the native door reads a missing board as no reading, as at a first start.
            *hold(&self.board) = board;
            return;
        };
        let (stage_s, min_looks) = (s.num("sensors.stage_s"), s.value("sensors.stage_min_looks").as_u64().unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_u64("sensors.stage_min_looks")));
        let streak = s.value("sensors.disagree_looks").as_u64().unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_u64("sensors.disagree_looks")).max(1);
        let max_gap_s = 4.0 * look_s;
        let (mut readings, mut disagreeing, mut moved) = (BTreeMap::new(), BTreeSet::new(), false);
        for row in &rows {
            for item in &row.items {
                let sid = sensor_id(&row.layer, &item.item);
                let mut entry = Map::new();
                for (k, v) in [("layer", json!(row.layer)), ("item", json!(item.item)), ("state", json!(item.state.as_str())),
                               ("reading", json!(item.reading)), ("bar", json!(item.bar)), ("trust", json!(UNCHECKED)), ("second", Value::Null)] {
                    entry.insert(k.into(), v);
                }
                if let Some(check) = self.checks.get(&sid) {
                    let (agree, said) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (check.compare)(item, now)))
                        .unwrap_or((None, "its second method faulted".into()));
                    let windows = check.windows.as_ref().map(|w| w());
                    let version = format!("{}:{JUDGE}", check.version);
                    if board.trust.get(&sid).is_none_or(|t| t.version != version) {
                        board.trust.insert(sid.clone(), Trust { version, state: STAGED.into(), ..Trust::default() });
                        moved = true;
                    }
                    let one_window = windows.as_ref().is_none_or(|(a, b)| a == b);
                    let t = board.trust.get_mut(&sid).expect("inserted");
                    moved |= judge(t, agree, &said, now, stage_s, min_looks, streak, max_gap_s, one_window);
                    entry.insert("trust".into(), json!(t.state));
                    entry.insert("second".into(), json!(t.second));
                    if let Some((a, b)) = &windows {
                        entry.insert("windows".into(), json!(format!("{} against {}", window_words(*a), window_words(*b))));
                    }
                    let unmeasured = json!(LayerState::Unmeasured.as_str());
                    match agree {
                        None => {
                            entry.insert("state".into(), unmeasured);
                            entry.insert("trust".into(), json!(UNCHECKED));
                            entry.insert("reading".into(), json!(format!("UNKNOWN ({})", t.second)));
                        }
                        Some(false) if !one_window => {
                            let (a, b) = windows.as_ref().expect("two windows");
                            entry.insert("state".into(), unmeasured);
                            entry.insert("parted".into(), json!(said));
                            entry.insert("reading".into(), json!(format!("two readers of different windows ({}; {}) part, as they may, so this reads unmeasured: {said} (it read {}: {})", window_words(*a), window_words(*b), item.state.as_str(), item.reading)));
                        }
                        Some(false) => {
                            entry.insert("state".into(), unmeasured);
                            entry.insert("reading".into(), json!(format!("two methods disagree, so this reads unmeasured: {} (it read {}: {})", if t.second.is_empty() { "?" } else { &t.second }, item.state.as_str(), item.reading)));
                        }
                        Some(true) => {}
                    }
                    if agree != Some(true) || t.state == DISAGREE {
                        disagreeing.insert(sid.clone());
                    }
                }
                readings.insert(sid, entry);
            }
        }
        let gone: Vec<String> = board.trust.keys().filter(|sid| !self.checks.contains_key(*sid)).cloned().collect();
        for sid in gone {
            board.trust.remove(&sid);
            moved = true;
        }
        board.distrusted = if s.flag("sensors.unmeasure_stack") { disagreeing } else { BTreeSet::new() };
        board.readings = readings;
        self.publish(&board, Some(&rows));
        if moved {
            let doc = json!({"v": 1, "sensors": board.trust.iter().map(|(k, t)| (k.clone(), t.kept())).collect::<Map<_, _>>()});
            let state = self.global_dir.join(".state");
            let _ = std::fs::create_dir_all(&state);
            let _ = fleetd_infra::fs::replace_atomic(&state.join(FILE), fleetd_infra::pyjson::dumps_value(&doc, None, true).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
        }
        *hold(&self.board) = board;
    }

    fn publish(&self, board: &Board, raw: Option<&[LayerRow]>) {
        let lowest = |rows: Vec<LayerItems>| -> Value {
            rows.into_iter().filter(|(l, _, _)| l != "work").find_map(|(layer, title, items)| {
                items.iter().any(|i| i["state"] == "broken").then(|| json!({"layer": layer, "title": title, "state": "broken", "items": items, "read_at": board.at}))
            }).unwrap_or(Value::Null)
        };
        let from_board = (board.at.is_some() && !board.readings.is_empty()).then(|| {
            let rows = LAYERS.iter().map(|(name, title)| {
                let items: Vec<Map<String, Value>> = board.readings.values().filter(|r| r["layer"] == *name)
                    .map(|r| ["item", "state", "reading", "bar"].iter().map(|k| (k.to_string(), r[*k].clone())).collect()).collect();
                (name.to_string(), title.to_string(), items)
            }).filter(|(_, _, i)| !i.is_empty()).collect();
            json!({"lowest": lowest(rows)})
        });
        let current = raw.map(|rows| {
            let adjusted: Vec<LayerRow> = rows.iter().map(|r| {
                let items: Vec<StackItem> = r.items.iter().map(|i| {
                    let distrusted = board.distrusted.contains(&sensor_id(&r.layer, &i.item)) && i.state != LayerState::Unmeasured;
                    let state = if distrusted { LayerState::Unmeasured } else { i.state };
                    let reading = if distrusted {
                        board.readings.get(&sensor_id(&r.layer, &i.item))
                            .and_then(|x| x["reading"].as_str())
                            .unwrap_or("UNKNOWN (sensor comparison is being published)")
                            .to_string()
                    } else {
                        i.reading.clone()
                    };
                    StackItem { item: i.item.clone(), state, reading, bar: i.bar.clone(), source: i.source.clone() }
                }).collect();
                LayerRow {
                    layer: r.layer.clone(),
                    title: r.title.clone(),
                    state: layer_state(&items),
                    items,
                    read_at: r.read_at.or_else(|| board.at.map(|a| a as i64)),
                    owner: r.owner.clone(),
                }
            }).collect();
            stack_read(&adjusted, board.at.unwrap_or(0.0), board.max_age_s)
        });
        let readings: Map<String, Value> = board.readings.iter().map(|(sid, r)| (sid.clone(), json!({"state": r["state"], "trust": r["trust"], "reading": r["reading"], "bar": r["bar"]}))).collect();
        let doc = json!({"v": 1, "at": board.at, "max_age_s": board.max_age_s, "board": from_board, "current": current, "readings": readings});
        let path = board_path(&self.global_dir);
        let bytes = fleetd_infra::pyjson::dumps_value(&doc, None, true);
        if fleetd_infra::fs::read_regular(&path).ok().as_deref() != Some(bytes.as_bytes()) {
            let _ = std::fs::create_dir_all(self.global_dir.join(".state"));
            let _ = fleetd_infra::fs::replace_atomic(&path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
        }
    }
}

fn lines(board: &Board, checks: &BTreeMap<String, Check>, s: &crate::settings::Settings, now: f64, args: &[String]) -> Vec<String> {
    let Some(at) = board.at else {
        return vec![if s.flag("sensors.enabled") { "sensors: no look yet (the kernel's first pass has not run)" } else { "sensors: off (setting sensors.enabled)" }.into()];
    };
    let age = now - at;
    if age < 0.0 || age > board.max_age_s {
        return vec![format!("sensors: UNKNOWN (stale board; last look {age:.0}s ago); no trusted current reading")];
    }
    if let Some(why) = &board.unread {
        return vec![format!("sensors: UNKNOWN ({why}); no sensor is read")];
    }
    let (stage_s, min_looks) = (s.num("sensors.stage_s"), s.value("sensors.stage_min_looks").as_u64().unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_u64("sensors.stage_min_looks")));
    let count = |w: &str| board.readings.values().filter(|r| r["trust"] == w).count();
    let mut out = vec![format!("sensors: {} trusted, {} staged, {} disagree, {} unchecked [read {} ago] · guidance fires from a trusted sensor only; a staged one logs what it would say (.state/{})",
        count(TRUSTED), count(STAGED), count(DISAGREE), count(UNCHECKED), fleetd_infra::time::ago_words(age), s.text("sensors.log_file"))];
    let day_hm = crate::health_passes::clock_day_hm;
    for (sid, r) in &board.readings {
        if r["trust"] == UNCHECKED {
            continue;
        }
        let str_of = |k: &str| r[k].as_str().unwrap_or("").to_string();
        out.push(format!("  {:<9} {:<18} {:<10} {} (bar {})", str_of("trust"), sid, str_of("state"), str_of("reading"), str_of("bar")));
        let t = board.trust.get(sid).cloned().unwrap_or_default();
        let words = match t.state.as_str() {
            TRUSTED => format!("trusted: agreeing since {}, {} looks", t.since.map_or("?".into(), day_hm), t.agree),
            DISAGREE => format!("DISAGREE since {}: reads unmeasured, the lead was paged once", t.onset.map_or("?".into(), day_hm)),
            _ if t.since.is_none() => "staged: no look has compared its two methods yet".into(),
            _ => format!("staged {} of {}, {} of {} looks", fleetd_infra::time::ago_words(now - t.since.unwrap_or(now)), fleetd_infra::time::ago_words(stage_s), t.agree, min_looks),
        };
        let second = r["second"].as_str().filter(|x| !x.is_empty()).map(str::to_owned).unwrap_or_else(|| checks.get(sid).map_or(String::new(), |c| c.doc.clone()));
        out.push(format!("            second method: {second} · {words}"));
        if r.get("parted").is_some() {
            out.push(format!("            observation: its readers cover different windows ({}) and part; an expected divergence, so no repair ask", str_of("windows")));
        }
    }
    let bare: Vec<(&String, &Map<String, Value>)> = board.readings.iter().filter(|(_, r)| r["trust"] == UNCHECKED).collect();
    if args.iter().any(|a| a == "--all") {
        for (sid, r) in &bare {
            out.push(format!("  {UNCHECKED:<9} {sid:<18} {:<10} {} (bar {})", r["state"].as_str().unwrap_or(""), r["reading"].as_str().unwrap_or(""), r["bar"].as_str().unwrap_or("")));
        }
    } else if !bare.is_empty() {
        out.push(format!("  unchecked (no second method, so they drive no guidance; --all reads them): {}", bare.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(", ")));
    }
    out
}

struct Tick;

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(ctx.settings().secs("stack.look_s"));
        Outcome::Changed
    }
}

struct Look {
    sensors: Arc<Sensors>,
}

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.sensors.look(secs(ctx.now));
        Outcome::Changed
    }
}

struct View(Arc<Sensors>);

impl Body for View {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let board = hold(&self.0.board);
        Some(lines(&board, &self.0.checks, &self.0.live.now(), secs(crate::clock::now_system_time()), args))
    }
}

struct Disagree {
    sensors: Arc<Sensors>,
    opener: crate::Opener,
    /// The seat a disagreement pages, read at each newly disagreeing look (`Lead`).
    lead: Lead,
    duties: crate::holder::Duties,
    key: Option<String>,
}

/// The seat paged when `sensors.lead_seat` and `stack.lead_seat` are empty, read when a sensor newly disagrees (the
/// resident binds duty 4's escalation seat, as the catalog's `sensors.lead_seat` doc says an empty value means).
pub type Lead = Arc<dyn Fn() -> Option<String> + Send + Sync>;

impl Body for Disagree {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        let onsets: Vec<(String, f64)> = hold(&self.sensors.board).trust.iter()
            .filter_map(|(sid, t)| (t.state == DISAGREE).then_some(()).and(t.onset).map(|at| (sid.clone(), at))).collect();
        let key = (!onsets.is_empty()).then(|| onsets.iter().map(|(s, at)| format!("{s}@{}", *at as i64)).collect::<Vec<_>>().join(" "));
        if key == self.key {
            return Outcome::Unchanged;
        }
        self.key = key;
        let s = self.sensors.live.now();
        let lead = || [s.text("sensors.lead_seat"), s.text("stack.lead_seat")].into_iter().find(|x| !x.is_empty()).or_else(|| (self.lead)());
        let Some(crate::holder::Asked { seat, why }) = self.duties.ask("sensors", lead) else {
            return Outcome::Changed;
        };
        for (sid, at) in onsets {
            let at = at as i64;
            let board = Arc::clone(&self.sensors.board);
            let id = sid.clone();
            let discharge: crate::kernel::Discharge = Box::new(move |now| {
                let b = hold(&board);
                let now = secs(now);
                let fresh = b.at.is_some_and(|a| (0.0..=b.max_age_s).contains(&(now - a)));
                Ok(b.trust.get(&id).filter(|t| fresh && [STAGED, TRUSTED].contains(&t.state.as_str()) && t.measured_at == b.at && t.agreement == Some(true))
                    .map(|_| format!("{id} reads the same two ways again")))
            });
            let ob = Obligation {
                id: format!("sensor/{sid}/{at}"),
                owner: seat.clone(),
                deadline: crate::clock::safe_system_time(at as f64),
                remedy: PAGE.into(),
                args: json!({"seat": seat, "sensor": sid, "at": at, "came": why}),
                why: format!("sensor {sid} reads two ways that disagree since {}; discharged when they agree", crate::health_passes::clock_hm(at as f64)),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(LOOK.into())],
                discharge,
            };
            let _ = self.opener.obligate(ob);
        }
        Outcome::Changed
    }
}

fn page(sensors: Arc<Sensors>, tell: crate::bnw::Tell) -> crate::kernel::RemedyFn {
    Box::new(move |b: &Breach| {
        let (seat, sid, at) = (b.args["seat"].as_str().unwrap_or(""), b.args["sensor"].as_str().unwrap_or(""), b.args["at"].as_i64().unwrap_or(0));
        let board = hold(&sensors.board);
        let now = secs(crate::clock::now_system_time());
        let t = board.trust.get(sid).cloned();
        let fresh = board.at.is_some_and(|a| (0.0..=board.max_age_s).contains(&(now - a)));
        if !fresh || t.as_ref().is_some_and(|t| t.measured_at != board.at) {
            return Answer::Retry { why: "UNKNOWN: sensor reading unavailable or stale".into(), after: Duration::from_secs(60) };
        }
        let Some(t) = t else {
            return Answer::Retry { why: "UNKNOWN: sensor missing from board".into(), after: Duration::from_secs(60) };
        };
        if t.state != DISAGREE {
            return Answer::Done(format!("not paged: {sid} agrees again"));
        }
        let say = format!("@{seat} sensor {sid} reads two ways that disagree since {}: {}. It reads unmeasured, is never red and fires no guidance until both agree for {} again, so fix the reading or its second check method. fleet q sensors",
            crate::health_passes::clock_hm(at as f64), t.why.as_deref().unwrap_or("?"), fleetd_infra::time::ago_words(sensors.live.now().num("sensors.stage_s")));
        drop(board);
        let say = b.args["came"].as_str().map_or(say.clone(), |why| format!("{say} {why}"));
        let esc = |v: &str| v.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;");
        let until = fleetd_infra::time::UtcTimestamp::from_unix_parts(at, 0).map(|ts| ts.format_utc_seconds()).unwrap_or_default();
        let text = format!("<ask id=\"{}\" of=\"{}\" wants=\"{}\" until=\"{}\">{}</ask>", esc(b.id), esc(seat), esc(&format!("sensor-agrees:sensor:{sid}")), esc(&until), say.replace("</ask>", "&lt;/ask>"));
        match tell(seat, &text, &format!("bones/sensor/{sid}/{at}")) {
            Ok(()) => Answer::Done(format!("paged @{seat}")),
            Err(e) => Answer::Retry { why: format!("UNKNOWN: page undelivered: {e}"), after: Duration::from_secs(60) },
        }
    })
}

pub fn mount(bones: &crate::Bones, rows: Rows, checks: BTreeMap<String, Check>, tell: crate::bnw::Tell, lead: &str) -> Result<Held, String> {
    let lead = lead.to_string();
    mount_led(bones, rows, checks, tell, Arc::new(move || Some(lead.clone())))
}

/// `mount`, its fallback lead read when a sensor newly disagrees.
pub fn mount_led(bones: &crate::Bones, rows: Rows, checks: BTreeMap<String, Check>, tell: crate::bnw::Tell, lead: Lead) -> Result<Held, String> {
    let global_dir = bones.state_root().to_path_buf();
    let board = Arc::new(Mutex::new(Board { trust: load(&global_dir.join(".state").join(FILE)), max_age_s: 4.0 * bones.settings().num("stack.look_s"), ..Board::default() }));
    let sensors = Arc::new(Sensors { board: board.clone(), rows, checks, live: bones.live(), global_dir });
    let look = Box::new(Look { sensors: sensors.clone() });
    bones.mount(LOOK, Mount { inputs: vec![Input::Job(TICK.into())], due_in: None, at_start: false, doc: "each stack item's reading and trust onto the board".into(), body: look })?;
    let sub = Box::new(Disagree { sensors: sensors.clone(), opener: bones.opener(), lead, duties: bones.duties(), key: None });
    bones.mount(DISAGREE_SUB, Mount { inputs: vec![Input::Job(LOOK.into())], due_in: None, at_start: false, doc: "a sensor newly disagreeing pages its lead once".into(), body: sub })?;
    bones.remedy(PAGE, true, page(sensors.clone(), tell))?;
    // The tick last: it runs at once, and a subscriber mounted after its first run would miss it.
    bones.mount(TICK, Mount { inputs: Vec::new(), due_in: None, at_start: true, doc: "the sensors' look, due each stack.look_s".into(), body: Box::new(Tick) })?;
    bones.project("sensors", 5, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: "each sensor's trust state, reading and second method [--all]".into(), body: Box::new(View(sensors)) })?;
    Ok(board)
}
