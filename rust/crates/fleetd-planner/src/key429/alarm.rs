
use super::{
    heaviest_project, line, memo_path, proxylog, read_memo, records, sources, split_text,
    transcript::NodeReader, verdict, walls, Held, Journal, JournalFollower, Reader, Row, Rows,
    BREACH, COUNT_KEY, FLOOR_KEY, OVERLOAD, SHARE_KEY, SUSTAIN_KEY, TAIL_KEY, WINDOW_KEY,
};
use crate::agentcost::Tell;
use crate::settings::Settings;
use crate::Push;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

pub(crate) const PASS_ID: &str = "timer:kernel:tick:key-429";
pub(crate) const PASS_DOC: &str = "the key 429 alarm: each upstream key's 429 rate over a sliding window, paging a named seat on breach, pushing the owner when it holds, stating dated quota walls, and writing .state/key429.json";

fn leads(dirs: &[PathBuf]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (seat, rec) in records(dirs) {
        let role = rec["role"].as_str().map(|r| r.trim().to_lowercase());
        let project = rec["project"].as_str().filter(|p| !p.is_empty());
        if role.as_deref() == Some("lead") {
            if let Some(project) = project {
                out.entry(project.to_owned()).or_insert(seat);
            }
        }
    }
    out
}

fn who(row: &Row) -> String {
    if row.families.is_empty() { row.kind.clone() } else { row.families.join(",") }
}

fn line_name(row: &Row) -> String {
    match row.provider.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => format!("bones.key429.share.{p}"),
        None => SHARE_KEY.to_owned(),
    }
}

fn split_clause(row: &Row) -> String {
    let got = split_text(row);
    if got.is_empty() { String::new() } else { format!(" Of them: {got}.") }
}

fn unsure_clause(row: &Row) -> String {
    match row.unsure.filter(|u| *u > 0) {
        None => String::new(),
        Some(u) => format!(
            " Beside them {u} failed attempts whose status the seat's harness did not record (a 429 or a 529 overload): up to {:.1}% if all were 429s, and it is paged on that.",
            100.0 * row.share_max.unwrap_or(0.0)
        ),
    }
}

fn hhmm_hm(t: Option<f64>) -> String {
    match t.filter(|t| *t != 0.0) {
        None => "?".into(),
        Some(t) => {
            let r = (t.floor() as i64).rem_euclid(86_400);
            format!("{:02}:{:02}Z", r / 3600, r % 3600 / 60)
        }
    }
}

pub(crate) fn page_text(seat: &str, row: &Row, share: f64, window_min: i64, owner_after_s: i64, sustain_windows: i64) -> String {
    format!(
        "[ACT] @{seat} key 429 alarm: upstream key cred:{} ({}) answered {} upstream 429s to {} attempts in the last {window_min} min = {:.1}%, against the {:.1}% line ({}).{}{} Hold new lanes on this key: start no new work on its seats ({}) and let running turns finish. Pausing them is advised only if the breach holds {sustain_windows} consecutive windows (bones.key429.sustain_windows); fleet pages again if it does. `fleet capacity board` prints the key's line every minute. Fleet pushes the owner if named 429s hold it past {} min.",
        row.cred, who(row), row.n429.unwrap_or(0), row.attempts.unwrap_or(0),
        100.0 * row.share.unwrap_or(0.0), 100.0 * share, line_name(row),
        split_clause(row), unsure_clause(row), row.seats.join(", "), owner_after_s / 60
    )
}

pub(crate) fn overload_text(seat: &str, row: &Row, share: f64, window_min: i64) -> String {
    let mut models: Vec<(&String, &u64)> = row.overload_models.iter().collect();
    models.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let model_str = if models.is_empty() {
        "no model named".into()
    } else {
        models.into_iter().map(|(k, v)| format!("{k} x{v}")).collect::<Vec<_>>().join(", ")
    };
    let span = match (row.overload_first, row.overload_last) {
        (Some(a), Some(b)) if a != 0.0 && b != 0.0 => ((b - a) / 60.0).floor() as i64,
        _ => 0,
    };
    format!(
        "[FYI] @{seat} key 429 provider overload: upstream key cred:{} ({}) answered {} upstream 429s to {} attempts in the last {window_min} min ({:.1}%), over the {:.1}% line ({}) only on the provider's overload: {model_str} over {span} min ({}-{}).{} The provider was out of capacity, not refusing our rate: no hold asked, no owner push. `fleet capacity board` prints the key's line.",
        row.cred, who(row), row.n429.unwrap_or(0), row.attempts.unwrap_or(0),
        100.0 * row.share.unwrap_or(0.0), 100.0 * share, line_name(row),
        hhmm_hm(row.overload_first), hhmm_hm(row.overload_last), split_clause(row)
    )
}

pub(crate) fn sustained_text(seat: &str, row: &Row, share: f64, window_min: i64, sustain_windows: i64, since: f64, now: f64) -> String {
    format!(
        "[ACT] @{seat} key 429 alarm SUSTAINED: upstream key cred:{} ({}) has passed its {:.1}% line ({}) in {sustain_windows} consecutive {window_min}-min windows, since {} min ago: {} upstream 429s to {} attempts = {:.1}% in the last one.{} A vendor can disable a key run into its limiter: Morph did on 11-23 after a week at 429s in half its minutes. Pause this key's seats now ({}).",
        row.cred, who(row), 100.0 * share, line_name(row),
        ((now - since) / 60.0).floor() as i64, row.n429.unwrap_or(0), row.attempts.unwrap_or(0),
        100.0 * row.share.unwrap_or(0.0), unsure_clause(row), row.seats.join(", ")
    )
}

pub(crate) fn clear_text(seat: &str, row: &Row, since: f64, now: f64) -> String {
    format!(
        "[FYI] @{seat} key 429 alarm cleared: cred:{} ({}) is back at {} upstream 429s of {} attempts ({:.2}%) after {} min over the line.",
        row.cred, who(row), row.n429.unwrap_or(0), row.attempts.unwrap_or(0),
        100.0 * row.share.unwrap_or(0.0), ((now - since) / 60.0).floor() as i64
    )
}

pub(crate) fn owner_text(row: &Row, since: f64, seat: Option<&str>, now: f64) -> String {
    let paged = seat.filter(|s| !s.is_empty())
        .map_or_else(|| "No seat is named to page (bones.key429.page_seat).".into(), |s| format!("@{s} was paged at the start."));
    format!(
        "Vendor key cred:{} ({}) has run over the upstream 429 line for {} min: {} 429s of {} attempts ({:.1}%) in the last window. {paged} Morph disabled a key for this pattern on 11-23.",
        row.cred, who(row), ((now - since) / 60.0).floor() as i64,
        row.n429.unwrap_or(0), row.attempts.unwrap_or(0), 100.0 * row.share.unwrap_or(0.0)
    )
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AlarmState {
    pub since: f64,
    pub seat: Option<String>,
    pub project: Option<String>,
    pub paged: bool,
    pub streak: Option<f64>,
    pub sustained_at: Option<f64>,
    pub owner_at: Option<f64>,
    pub under_since: Option<f64>,
    pub known: bool,
    pub last: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct OverloadState {
    pub since: f64,
    pub seat: Option<String>,
    pub told: bool,
    pub under_since: Option<f64>,
}

pub(crate) type ReadHook = Box<dyn FnMut(f64) -> Rows + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsStamp {
    Absent,
    File(u64, u64, u64, i64, i64, i64, i64),
}

/// The key 429 alarm body on duty 5's clock (`timer:kernel:tick:key-429`).
pub(crate) struct Pass {
    root: PathBuf,
    tell: Option<Tell>,
    push: Option<Push>,
    reader: Reader,
    journal: Option<(Vec<String>, JournalFollower)>,
    nodes: Option<((String, u64, i64), NodeReader)>,
    alarms: BTreeMap<String, AlarmState>,
    overloads: BTreeMap<String, OverloadState>,
    endings_held: BTreeMap<String, Held>,
    read_hook: Option<ReadHook>,
    record_dirs: Option<Vec<PathBuf>>,
    settings_override: Option<Settings>,
    /// Racy-clean cached `Settings` for `settings.json`, avoiding 2x `Settings::load` per 60s tick when unchanged.
    cached_settings: Option<(SettingsStamp, Settings)>,
    memo_unread: Option<String>,
}

fn load_map<T: for<'de> Deserialize<'de>>(memo: Option<&serde_json::Map<String, Value>>, field: &str) -> BTreeMap<String, T> {
    memo.and_then(|m| m.get(field))
        .and_then(|v| serde_json::from_value::<BTreeMap<String, T>>(v.clone()).ok())
        .unwrap_or_default()
}

fn every(s: &Settings) -> Duration {
    let raw = s.number("bones.key429.sample_s").unwrap_or(60.0);
    let clamped = if raw.is_finite() { raw.clamp(1.0, 86_400.0) } else { 60.0 };
    fleetd_infra::time::safe_duration_secs(clamped)
}

fn deliver(tell: Option<&Tell>, seat: Option<&str>, text: &str, key: &str) -> bool {
    let (Some(tell), Some(seat)) = (tell, seat.filter(|s| !s.is_empty())) else { return false };
    tell(seat, text, key).is_ok()
}

impl Pass {
    pub(crate) fn new(root: &Path, tell: Option<Tell>, push: Option<Push>) -> Self {
        let (memo, memo_unread) = match read_memo(root) {
            Ok(m) => (Some(m), None),
            Err(why) if why.starts_with("no pass recorded yet (") => (None, None),
            Err(why) => (None, Some(why)),
        };
        Self {
            root: root.to_path_buf(),
            tell,
            push,
            reader: Reader::default(),
            journal: None,
            nodes: None,
            alarms: load_map(memo.as_ref(), "alarms"),
            overloads: load_map(memo.as_ref(), "overloads"),
            endings_held: load_map(memo.as_ref(), "endings"),
            read_hook: None,
            record_dirs: None,
            settings_override: None,
            cached_settings: None,
            memo_unread,
        }
    }

    fn load_settings(&mut self, now: f64) -> Result<Settings, String> {
        if let Some(s) = &self.settings_override {
            return Ok(s.clone());
        }
        let path = self.root.join(crate::settings::OVERRIDES);
        let stat = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => {
                let stamp = SettingsStamp::File(
                    m.dev(),
                    m.ino(),
                    m.size(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                );
                let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
                    .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
                Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some((SettingsStamp::Absent, true)),
            _ => None,
        };
        if let Some((stamp, true)) = stat {
            if let Some((held_stamp, s)) = &self.cached_settings {
                if *held_stamp == stamp {
                    return Ok(s.clone());
                }
            }
        }
        let s = Settings::load(&self.root)?;
        if let Some((stamp, true)) = stat {
            self.cached_settings = Some((stamp, s.clone()));
        } else {
            self.cached_settings = None;
        }
        Ok(s)
    }

    #[cfg(test)]
    pub(crate) fn with_test_hooks(mut self, read: ReadHook, record_dirs: Vec<PathBuf>, settings: Settings) -> Self {
        self.read_hook = Some(read);
        self.record_dirs = Some(record_dirs);
        self.settings_override = Some(settings);
        self
    }

    pub(crate) fn first(root: &Path) -> Duration {
        every(&Settings::load(root).unwrap_or_else(|_| Settings::empty()))
    }

    fn dirs(&self, s: &Settings) -> Vec<PathBuf> {
        self.record_dirs.clone().unwrap_or_else(|| vec![crate::capacity::register_dir(&self.root, s)])
    }

    fn read_live(&mut self, s: &Settings, now: f64, window: i64, tail_bytes: u64) -> Rows {
        let dirs = self.dirs(s);
        let seats_root = s.path(&self.root, "planner.seats_dir");
        let providers = self.root.join("providers");
        let found = sources(&dirs, &seats_root, "proxy.log", Some(&providers));
        let templates = s.words("proxyaddr.units");
        let journal_on = s.flag("bones.key429.journal");
        if journal_on && self.journal.as_ref().is_none_or(|(t, _)| t != &templates) {
            self.journal = Some((templates.clone(), JournalFollower::new(proxylog::real_run(), &templates, true)));
        }
        let nodes_on = s.flag("bones.key429.nodes");
        let every_s = s.number("bones.key429.node_every").unwrap_or(3.0).max(1.0)
            * s.number("bones.key429.sample_s").unwrap_or(60.0).max(1.0);
        let timeout_s = s.number("bones.key429.node_timeout_s").unwrap_or(15.0).max(1.0) as u64;
        let ssh = {
            let v = s.text("seats.node_census_ssh");
            if v.is_empty() { "ssh".to_owned() } else { v }
        };
        let conf = (ssh.clone(), timeout_s, every_s.round() as i64);
        if nodes_on && self.nodes.as_ref().is_none_or(|(c, _)| c != &conf) {
            self.reader.node_every_s = (every_s - 1.0).max(0.0);
            self.nodes = Some((conf, NodeReader { ssh, timeout: Duration::from_secs(timeout_s), run: proxylog::real_run() }));
        }
        let journal: Option<&mut dyn Journal> = if journal_on { self.journal.as_mut().map(|(_, j)| j as &mut dyn Journal) } else { None };
        let nodes: Option<&mut dyn super::transcript::Nodes> = if nodes_on { self.nodes.as_mut().map(|(_, n)| n as &mut dyn super::transcript::Nodes) } else { None };
        self.reader.rates(&found, now, window, tail_bytes, journal, nodes, Some(&self.endings_held))
    }

    #[cfg(test)]
    pub(crate) fn fire(&mut self, now: f64) -> Result<bool, String> {
        if let Some(why) = &self.memo_unread {
            return Err(why.clone());
        }
        let s = self.load_settings(now)?;
        self.fire_with_settings(now, &s)
    }

    fn fire_with_settings(&mut self, now: f64, s: &Settings) -> Result<bool, String> {
        if let Some(why) = &self.memo_unread {
            return Err(why.clone());
        }
        if !s.flag("bones.key429.enabled") || !s.own_proxy() {
            return Ok(false);
        }
        let window = s.number(WINDOW_KEY).unwrap_or(10.0) as i64;
        let default_share = s.number(SHARE_KEY).unwrap_or(0.01);
        let floor = s.number(FLOOR_KEY).unwrap_or(100.0) as u64;
        let min_429 = s.number(COUNT_KEY).unwrap_or(10.0) as u64;
        let sustain = (s.number(SUSTAIN_KEY).unwrap_or(3.0) as i64).max(1);
        let clear_s = s.number("bones.key429.clear_after_s").unwrap_or(600.0);
        let owner_s = s.number("bones.key429.phone_after_s").unwrap_or(1800.0);
        let tail_bytes = s.number(TAIL_KEY).unwrap_or((8 << 20) as f64) as u64;
        let mut read = match self.read_hook.as_mut() {
            Some(hook) => hook(now),
            None => self.read_live(s, now, window, tail_bytes),
        };
        if let Some(held) = read.held.take() {
            self.endings_held = held;
        }
        let walls = walls::state_walls(&read.endings, s, &self.root, now);
        let mut changed = walls.iter().any(|w| w.stated);
        let mut leads_cache: Option<BTreeMap<String, String>> = None;
        let dirs = self.dirs(s);
        let page_fallback = {
            let p = s.text("bones.key429.page_seat");
            if !p.is_empty() { Some(p) } else { let l = s.text("incidents.lead_seat"); (!l.is_empty()).then_some(l) }
        };
        let mut pick_who = |row: &Row| -> (Option<String>, Option<String>) {
            let map = leads_cache.get_or_insert_with(|| leads(&dirs));
            let project = heaviest_project(row);
            let seat = project.as_ref().and_then(|p| map.get(p)).cloned().or_else(|| page_fallback.clone());
            (project, seat)
        };
        let setting = s.effective_at(now);
        let mut seen = BTreeSet::new();
        for row in &mut read.rows {
            let ident = row.cred.clone();
            seen.insert(ident.clone());
            let (share, provider) = line(row, &setting, default_share);
            let known = verdict(row, share, floor, min_429, false);
            let bounded = verdict(row, share, floor, min_429, true);
            let v = if known == BREACH || bounded == BREACH { BREACH } else { bounded };
            row.line = Some(share);
            row.provider = provider;
            row.min_429 = Some(min_429);
            row.verdict = Some(v.to_owned());
            if v == BREACH {
                let alarm = self.alarms.entry(ident.clone()).or_insert_with(|| {
                    let (project, seat) = pick_who(row);
                    AlarmState { since: now, seat, project, ..AlarmState::default() }
                });
                alarm.under_since = None;
                let streak = *alarm.streak.get_or_insert(now);
                alarm.known = alarm.known || known == BREACH;
                alarm.last = json!({
                    "attempts": row.attempts, "n429": row.n429, "unsure": row.unsure, "share": row.share,
                    "share_max": row.share_max, "line": row.line, "provider": row.provider,
                    "n429_rate": row.n429_rate, "n429_model": row.n429_model, "n429_overload": row.n429_overload, "early": row.early,
                });
                let seat_label = alarm.seat.as_deref().unwrap_or("");
                if !alarm.paged {
                    let msg = page_text(seat_label, row, share, window, owner_s as i64, sustain);
                    let key = format!("key429/{ident}/{}", alarm.since as i64);
                    if deliver(self.tell.as_ref(), alarm.seat.as_deref(), &msg, &key) {
                        alarm.paged = true;
                        changed = true;
                    }
                }
                let sustain_s = sustain.saturating_sub(1i64).saturating_mul(window).saturating_mul(60i64) as f64;
                if alarm.sustained_at.is_none() && now - streak >= sustain_s {
                    let msg = sustained_text(seat_label, row, share, window, sustain, streak, now);
                    let key = format!("key429-sustained/{ident}/{}", streak as i64);
                    if deliver(self.tell.as_ref(), alarm.seat.as_deref(), &msg, &key) {
                        alarm.sustained_at = Some(now);
                        changed = true;
                    }
                }
                if alarm.owner_at.is_none() && alarm.known && now - alarm.since >= owner_s {
                    if let Some(push) = &self.push {
                        let msg = owner_text(row, alarm.since, alarm.seat.as_deref(), now);
                        if push(&msg, "storm", "key429", "vendor key 429 alarm") {
                            alarm.owner_at = Some(now);
                            changed = true;
                        }
                    }
                }
                continue;
            }
            if v == OVERLOAD {
                let ep = self.overloads.entry(ident.clone()).or_insert_with(|| {
                    let (_, seat) = pick_who(row);
                    OverloadState { since: now, seat, told: false, under_since: None }
                });
                ep.under_since = None;
                if !ep.told {
                    let msg = overload_text(ep.seat.as_deref().unwrap_or(""), row, share, window);
                    let key = format!("key429-overload/{ident}/{}", ep.since as i64);
                    if deliver(self.tell.as_ref(), ep.seat.as_deref(), &msg, &key) {
                        ep.told = true;
                        changed = true;
                    }
                }
            } else if row.attempts.is_some() {
                if let Some(ep) = self.overloads.get_mut(&ident) {
                    let under = *ep.under_since.get_or_insert(now);
                    if now - under >= clear_s {
                        self.overloads.remove(&ident);
                    }
                }
            }
            if row.attempts.is_some() {
                if let Some(alarm) = self.alarms.get_mut(&ident) {
                    alarm.streak = None;
                    let under = *alarm.under_since.get_or_insert(now);
                    if now - under >= clear_s {
                        let msg = clear_text(alarm.seat.as_deref().unwrap_or(""), row, alarm.since, now);
                        let key = format!("key429-clear/{ident}/{}", alarm.since as i64);
                        deliver(self.tell.as_ref(), alarm.seat.as_deref(), &msg, &key);
                        self.alarms.remove(&ident);
                        changed = true;
                    }
                }
            }
        }
        self.alarms.retain(|k, _| seen.contains(k));
        self.overloads.retain(|k, _| seen.contains(k));
        let doc = json!({
            "at": now, "window_min": window, "share": default_share, "floor": floor, "min_429": min_429,
            "sustain_windows": sustain, "keys": read.rows, "alarms": self.alarms, "overloads": self.overloads,
            "unseen": read.unseen, "walls": walls, "endings": self.endings_held,
        });
        let path = memo_path(&self.root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{} dir failed ({e})", parent.display()))?;
        }
        let bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
        replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{} did not write ({e})", path.display()))?;
        Ok(changed)
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = match self.load_settings(now) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(every(&Settings::empty()));
                return Outcome::Failed(why);
            }
        };
        ctx.wake_in(every(&s));
        match self.fire_with_settings(now, &s) {
            Err(why) => Outcome::Failed(why),
            Ok(true) => Outcome::Changed,
            Ok(false) => Outcome::Unchanged,
        }
    }
}

#[cfg(test)]
mod audit18_fail_open_state_tests {
    use super::*;

    #[test]
    fn audit18_key429_alarm_refuses_corrupt_memo_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-key429-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = memo_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{corrupt-key429").unwrap();

        let mut pass = Pass::new(&dir, None, None).with_test_hooks(
            Box::new(|_| Rows::default()),
            Vec::new(),
            Settings::empty(),
        );
        let res = pass.fire(1_700_000_000.0);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(res.is_err(), "key429::alarm::Pass::fire must refuse to overwrite corrupt memo");
        assert_eq!(after, "{corrupt-key429", "corrupt key429 memo must remain intact");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn every_clamps_huge_sample_s() {
        let mut doc = serde_json::Map::new();
        doc.insert("bones.key429.sample_s".into(), json!(1e30));
        let d = every(&Settings::from_doc(doc));
        assert!(d <= Duration::from_secs(86_400), "every must clamp huge sample_s, got {d:?}");
    }

    #[test]
    fn fire_does_not_overflow_on_huge_sustain_or_window() {
        let dir = std::env::temp_dir().join(format!("g5-w3-key429-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut doc = serde_json::Map::new();
        doc.insert("bones.key429.enabled".into(), json!(true));
        doc.insert(WINDOW_KEY.into(), json!(1_000_000_000_000_000i64));
        doc.insert(SUSTAIN_KEY.into(), json!(1_000_000_000_000_000i64));
        doc.insert(FLOOR_KEY.into(), json!(10));
        doc.insert(COUNT_KEY.into(), json!(5));
        doc.insert(SHARE_KEY.into(), json!(0.01));
        let s = Settings::from_doc(doc);

        let read: ReadHook = Box::new(|_| Rows {
            rows: vec![Row {
                cred: "k1".into(),
                kind: "key".into(),
                attempts: Some(100),
                n429: Some(50),
                n429_rate: Some(50),
                share: Some(0.5),
                ..Row::default()
            }],
            ..Rows::default()
        });
        let mut pass = Pass::new(&dir, None, None).with_test_hooks(read, vec![], s);
        let res = pass.fire(1_700_000_000.0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_ok(), "fire must not overflow on huge sustain/window: {res:?}");
    }

    #[test]
    fn load_settings_caches_racy_clean_overrides_and_invalidates_on_change() {
        let dir = std::env::temp_dir().join(format!("g5-w3-key429-scache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(crate::settings::OVERRIDES);
        std::fs::write(&path, json!({"bones.key429.sample_s": 45}).to_string()).unwrap();

        let mut pass = Pass::new(&dir, None, None);
        // Far-future `now` satisfies racy-clean (`now - max(mtime, ctime) >= 2.0`) deterministically with zero sleep.
        let s1 = pass.load_settings(4_000_000_000.0).unwrap();
        assert_eq!(s1.number("bones.key429.sample_s"), Some(45.0));
        assert!(pass.cached_settings.is_some());

        let s2 = pass.load_settings(4_000_000_060.0).unwrap();
        assert_eq!(s2.number("bones.key429.sample_s"), Some(45.0));

        // Modify file size -> stamp changes -> cache invalidates immediately.
        std::fs::write(&path, json!({"bones.key429.sample_s": 120, "extra": "bump"}).to_string()).unwrap();
        let s3 = pass.load_settings(4_000_000_120.0).unwrap();
        assert_eq!(s3.number("bones.key429.sample_s"), Some(120.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn credentials_or_oauth_matches_key_and_oauth_configs_in_one_read() {
        let dir = std::env::temp_dir().join(format!("g5-w3-key429-cred-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let auth = dir.join("auth");
        std::fs::create_dir_all(&auth).unwrap();
        std::fs::write(auth.join("acct.json"), "{}").unwrap();

        let cfg_key = dir.join("key.yaml");
        std::fs::write(&cfg_key, "claude-api-key:\n  - api-key: \"sk-test-1\"\n").unwrap();
        let (ids, kind, why) = proxylog::credentials_or_oauth(&cfg_key);
        assert_eq!(kind, "key");
        assert!(why.is_none());
        assert_eq!(ids, vec![proxylog::cred("sk-test-1")]);

        let cfg_oauth = dir.join("oauth.yaml");
        std::fs::write(&cfg_oauth, format!("auth-dir: \"{}\"\n", auth.display())).unwrap();
        let (ids2, kind2, why2) = proxylog::credentials_or_oauth(&cfg_oauth);
        assert_eq!(kind2, "oauth");
        assert!(why2.is_none());
        assert_eq!(ids2, vec![proxylog::cred("acct.json")]);

        let (ids3, kind3, why3) = proxylog::credentials_or_oauth(&dir.join("missing.yaml"));
        assert!(ids3.is_empty());
        assert_eq!(kind3, "unread");
        assert!(why3.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
