//! Duty 5 Slice C4: health passes ported from Gen3 `fleetd/bones/`:
//! `andon.py`, `fireinbox.py`, `firered.py`, `flips.py`, `heal.py`,
//! `hookpath.py`, `lag.py`, `mood.py`, `proxyfork.py` (`pressure.py` and `afterloss.py` are pressure.rs and afterloss.rs, mounted).

#![forbid(unsafe_code)]

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::json::encode_compact_sorted;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

fn utc_seconds_str(epoch_s: f64) -> String {
    UtcTimestamp::from_unix_parts(epoch_s.floor() as i64, 0)
        .map(|ts| ts.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

pub fn clock_hm(epoch_s: f64) -> String { format!("{}Z", &utc_seconds_str(epoch_s)[11..16]) }
pub fn clock_hms(epoch_s: f64) -> String { format!("{}Z", &utc_seconds_str(epoch_s)[11..19]) }
pub fn clock_day_hm(epoch_s: f64) -> String {
    let s = utc_seconds_str(epoch_s);
    format!("{} {}Z", &s[5..10], &s[11..16])
}

fn fmt_g(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 { format!("{}", v.round() as i64) }
    else { format!("{v:.6}").trim_end_matches('0').trim_end_matches('.').to_string() }
}

fn short12(s: &str) -> String {
    s.chars().take(12).collect()
}

pub(crate) fn atomic_write_json<T: Serialize>(path: &Path, val: &T, mode: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let raw = serde_json::to_value(val).map_err(|e| e.to_string())?;
    let json = encode_compact_sorted(&raw).map_err(|e| e.to_string())?;
    replace_atomic(path, json.as_bytes(), ReplaceOptions { mode }).map_err(|e| e.to_string())
}

fn append_jsonl_row<T: Serialize>(path: &Path, val: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let raw = serde_json::to_value(val).map_err(|e| e.to_string())?;
    let mut line = encode_compact_sorted(&raw).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    let mut file = fleetd_infra::fs::open_no_follow(path, &mut opts, true).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("not a regular file".to_owned());
    }
    file.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

// ============================================================================
// 1. ANDON (`fleetd/bones/andon.py`)
// ============================================================================

pub mod andon {
    use super::*;

    pub const ITEM: &str = "andon-hooks";
    pub const STATE_FILE: &str = "andon.json";
    pub const LEDGER_FILE: &str = "andon.jsonl";
    pub const OVER: &str = "broken";
    pub const UNDER: &str = "ok";

    #[derive(Clone, Debug)]
    pub struct AndonConfig {
        pub enabled: bool,
        pub readings: usize,
        pub lift_s: f64,
        pub look_s: f64,
        pub rooms: Vec<String>,
        pub exempt_seats: Vec<String>,
        pub integrator_seat: String,
    }

    impl Default for AndonConfig {
        fn default() -> Self {
            Self {
                enabled: true, readings: 20, lift_s: 60.0, look_s: 30.0,
                rooms: vec!["seats".into()],
                exempt_seats: Vec::new(),
                integrator_seat: String::new(),
            }
        }
    }

    #[derive(Clone, Debug, Default)]
    pub struct RecentHookReading { pub state: Option<String>, pub window_s: Option<f64>, pub p99_ms: Option<f64>, pub count: usize }

    #[derive(Clone, Debug, Default)]
    pub struct HookReading { pub state: Option<String>, pub p99_ms: Option<f64>, pub bar_ms: Option<f64>, pub recent: Option<RecentHookReading> }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "do", rename_all = "lowercase")]
    pub enum AndonOwed {
        Post { room: String, text: String, key: String },
        Push { title: String, text: String },
        Pause {
            op: String, item: String,
            #[serde(skip_serializing_if = "Option::is_none")] reason: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")] resume_when: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")] owner: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")] note: Option<String>,
        },
    }

    #[derive(Clone, Debug, PartialEq)]
    pub enum DeliveryOutcome { Delivered, Skipped(String), Failed(String) }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    pub struct AndonDoc {
        pub pulled: bool, pub over: usize, pub under: usize, pub owed: Vec<AndonOwed>,
        #[serde(default)] pub exempt: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")] pub episode: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")] pub since: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")] pub lifted_at: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")] pub p99_ms: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")] pub bar_ms: Option<f64>,
    }

    fn fmt_ms(v: Option<f64>) -> String { v.map_or_else(|| "unmeasured".into(), |n| format!("{n:.0} ms")) }
    fn norm_seat(s: &str) -> String { s.trim().trim_start_matches('@').to_lowercase() }

    pub fn stop_text(p99_ms: Option<f64>, bar_ms: Option<f64>) -> String {
        format!("ANDON: hooks degraded (p99 {} > bar {}). Finish your step, start nothing new.", fmt_ms(p99_ms), fmt_ms(bar_ms))
    }

    pub fn exempt_seats(cfg: &AndonConfig) -> Vec<String> {
        let mut out = Vec::new();
        for name in cfg.exempt_seats.iter().chain(std::iter::once(&cfg.integrator_seat)) {
            let norm = norm_seat(name);
            if !norm.is_empty() && !out.contains(&norm) { out.push(norm); }
        }
        out
    }

    /// The hub's stop record: `Ok(None)` when absent (not pulled), `Err` when present but unreadable
    /// or corrupt — a record that cannot be read is never silently "not pulled" (fail-closed).
    fn load_state(state_dir: &Path) -> Result<Option<AndonDoc>, String> {
        match fleetd_infra::fs::read_regular(&state_dir.join(STATE_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("andon state corrupt: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("andon state unreadable: {e}")),
        }
    }

    pub fn read_state(state_dir: &Path) -> Option<AndonDoc> {
        load_state(state_dir).ok().flatten()
    }

    pub fn prompt_line(state_dir: &Path, seat: Option<&str>) -> Option<String> {
        let doc = read_state(state_dir)?;
        if !doc.pulled { return None; }
        if seat.is_some_and(|s| doc.exempt.iter().any(|e| e == &norm_seat(s))) { return None; }
        Some(stop_text(doc.p99_ms, doc.bar_ms))
    }

    #[derive(Debug)]
    pub struct Andon {
        pub cfg: AndonConfig, pub state_dir: PathBuf, pub doc: AndonDoc,
        pub seen_at: Option<f64>, pub error: Option<String>,
    }

    impl Andon {
        pub fn open(cfg: AndonConfig, state_dir: impl Into<PathBuf>) -> Self {
            let dir = state_dir.into();
            let (doc, error) = match load_state(&dir) {
                Ok(Some(doc)) => (doc, None),
                Ok(None) => (AndonDoc::default(), None),
                Err(err) => (AndonDoc::default(), Some(err)),
            };
            Self { cfg, state_dir: dir, doc, seen_at: None, error }
        }
        pub fn pulled(&self) -> bool { self.doc.pulled }
        fn threshold(&self) -> usize { self.cfg.readings.max(1) }
        fn rooms(&self) -> Vec<String> {
            self.cfg.rooms.iter().map(|r| r.trim_start_matches('#').to_string()).filter(|r| !r.is_empty()).collect()
        }
        fn save(&mut self) {
            if let Err(err) = atomic_write_json(&self.state_dir.join(STATE_FILE), &self.doc, 0o644) {
                self.error = Some(format!("andon state not saved: {err}"));
            }
        }
        fn log_row(&mut self, row: &Value) {
            if let Err(err) = append_jsonl_row(&self.state_dir.join(LEDGER_FILE), row) {
                self.error = Some(format!("andon ledger not written: {err}"));
            }
        }

        pub fn observe<F>(&mut self, reading: Option<&HookReading>, now: f64, mut deliver: F)
        where F: FnMut(&AndonOwed) -> DeliveryOutcome {
            if !self.cfg.enabled { return; }
            let n = self.threshold();
            let exempt = exempt_seats(&self.cfg);
            // Only persist an exempt-list change when ANDON already holds persisted or measured state; an unmeasured
            // look at rest on a fresh estate must not create andon.json out of nothing.
            let mut changed = self.doc.exempt != exempt
                && (self.doc.pulled || self.doc.over > 0 || self.seen_at.is_some());
            self.doc.exempt = exempt;
            let r = reading.cloned().unwrap_or_default();
            let state = r.state.as_deref();
            let recent = r.recent.as_ref();
            let fresh = recent.and_then(|x| x.state.as_deref());
            if matches!(state, Some(OVER | UNDER)) || matches!(fresh, Some(OVER | UNDER)) {
                self.seen_at = Some(now);
                changed = true;
                if let Some(bar) = r.bar_ms { self.doc.bar_ms = Some(bar); }
            }
            if !self.doc.pulled {
                let slow = if recent.and_then(|x| x.window_s).is_some() { fresh == Some(OVER) } else { fresh != Some(UNDER) };
                if state == Some(OVER) && slow { self.doc.over += 1; self.doc.p99_ms = r.p99_ms; }
                else if state == Some(UNDER) || fresh == Some(UNDER) { self.doc.over = 0; }
                if self.doc.over >= n { self.pull(&r, now, n); changed = true; }
            } else {
                if matches!(state, Some(OVER | UNDER)) { self.doc.p99_ms = r.p99_ms; }
                if fresh == Some(UNDER) { self.lift(&r, now, recent); changed = true; }
                else if fresh == Some(OVER) { self.doc.under = 0; }
                else if state == Some(UNDER) { self.doc.under += 1; if self.doc.under >= n { self.lift(&r, now, None); changed = true; } }
                else if state == Some(OVER) { self.doc.under = 0; }
            }
            if !self.doc.owed.is_empty() && self.deliver_owed(now, &mut deliver) { changed = true; }
            if changed { self.save(); }
        }

        fn pull(&mut self, reading: &HookReading, now: f64, n: usize) {
            let (episode, p99, bar) = (now as i64, reading.p99_ms, reading.bar_ms);
            let span = ((n as f64) * self.cfg.look_s / 60.0).floor() as i64;
            let exempt_str = if self.doc.exempt.is_empty() { "none".into() } else { self.doc.exempt.join(", ") };
            let row = format!(
                "[STORM] {} Exempt: {} (and their subagents). Lifts by itself once every hook call of the last {}s is under the bar; `fleet q stack`, `fleet pause list`.",
                stop_text(p99, bar), exempt_str, fmt_g(self.cfg.lift_s)
            );
            let key = format!("andon/{episode}");
            let mut owed: Vec<AndonOwed> = self.rooms().into_iter().map(|room| AndonOwed::Post { key: format!("{key}/pull/{room}"), room, text: row.clone() }).collect();
            owed.push(AndonOwed::Push {
                title: "ANDON: hooks degraded".into(),
                text: format!("ANDON pulled: steady hook p99 {} over the {} bar for {n} readings (~{span} min). Seats are told to finish their step and start nothing new; {exempt_str} exempt.", fmt_ms(p99), fmt_ms(bar)),
            });
            owed.push(AndonOwed::Pause {
                op: "add".into(), item: ITEM.into(),
                reason: Some(format!("ANDON: steady hook p99 {} > bar {} for {n} readings", fmt_ms(p99), fmt_ms(bar))),
                resume_when: Some(format!("every hook call of the last {}s under the bar (the andon pass lifts it automatically)", fmt_g(self.cfg.lift_s))),
                owner: self.doc.exempt.first().cloned(),
                note: None,
            });
            self.doc.pulled = true; self.doc.episode = Some(episode); self.doc.since = Some(now);
            self.doc.p99_ms = p99; self.doc.under = 0; self.doc.owed = owed;
            self.log_row(&serde_json::json!({"op":"pull","episode":episode,"at":now,"p99_ms":p99,"bar_ms":bar,"readings":n,"exempt":self.doc.exempt}));
        }

        fn lift(&mut self, reading: &HookReading, now: f64, recent: Option<&RecentHookReading>) {
            let (n, episode, bar) = (self.threshold(), self.doc.episode.unwrap_or(now as i64), reading.bar_ms.or(self.doc.bar_ms));
            let minutes = ((now - self.doc.since.unwrap_or(now)) / 60.0).floor() as i64;
            let (p99, how, window_kind) = if let Some(rec) = recent {
                (rec.p99_ms, format!("hook p99 {} under the {} bar over the last {}s ({} calls)", fmt_ms(rec.p99_ms), fmt_ms(bar), fmt_g(rec.window_s.unwrap_or(self.cfg.lift_s)), rec.count), "recent")
            } else {
                (reading.p99_ms, format!("steady hook p99 {} under the {} bar for {n} readings", fmt_ms(reading.p99_ms), fmt_ms(bar)), "steady")
            };
            let row = format!("[FYI] ANDON lifted: {how}, after {minutes} min. Work may start again.");
            let key = format!("andon/{episode}");
            let mut owed: Vec<AndonOwed> = self.rooms().into_iter().map(|room| AndonOwed::Post { key: format!("{key}/lift/{room}"), room, text: row.clone() }).collect();
            owed.push(AndonOwed::Push { title: "ANDON lifted".into(), text: format!("ANDON lifted: {how}, after {minutes} min.") });
            owed.push(AndonOwed::Pause { op: "resume".into(), item: ITEM.into(), reason: None, resume_when: None, owner: None, note: Some(format!("ANDON lifted: {how}")) });
            self.doc.pulled = false; self.doc.over = 0; self.doc.under = 0;
            self.doc.owed = owed; self.doc.lifted_at = Some(now); self.doc.p99_ms = p99;
            self.log_row(&serde_json::json!({"op":"lift","episode":episode,"at":now,"p99_ms":p99,"bar_ms":bar,"minutes":minutes,"window":window_kind}));
        }

        fn deliver_owed<F>(&mut self, now: f64, deliver: &mut F) -> bool
        where F: FnMut(&AndonOwed) -> DeliveryOutcome {
            let prev = std::mem::take(&mut self.doc.owed);
            let (mut kept, mut errors) = (Vec::new(), Vec::new());
            for item in &prev {
                let (kind, target) = match item {
                    AndonOwed::Post { room, .. } => ("post", room.as_str()),
                    AndonOwed::Push { .. } => ("push", "phone"),
                    AndonOwed::Pause { op, .. } => ("pause", op.as_str()),
                };
                match deliver(item) {
                    DeliveryOutcome::Delivered => self.log_row(&serde_json::json!({"op":"delivered","episode":self.doc.episode,"at":now,"do":kind,"to":target})),
                    DeliveryOutcome::Skipped(why) => self.log_row(&serde_json::json!({"op":"skipped","episode":self.doc.episode,"at":now,"do":kind,"to":target,"why":why})),
                    DeliveryOutcome::Failed(why) => { kept.push(item.clone()); errors.push(format!("{kind} {target}: {why}")); }
                }
            }
            let changed = kept != prev;
            self.doc.owed = kept;
            self.error = (!errors.is_empty()).then(|| errors.join("; "));
            changed
        }

        pub fn lines(&self, now: f64) -> Vec<String> {
            let n = self.threshold();
            let mut out = if self.doc.pulled {
                format!("ANDON PULLED since {} (p99 {} > bar {}; lifts when the last {}s of calls read under the bar)",
                    clock_hm(self.doc.since.unwrap_or(now)), fmt_ms(self.doc.p99_ms), fmt_ms(self.doc.bar_ms), fmt_g(self.cfg.lift_s))
            } else if self.seen_at.is_none_or(|seen| now - seen > 4.0 * self.cfg.look_s) {
                let gap = self.seen_at.map_or_else(|| "since this front started".into(), |seen| format!("for {}s", (now - seen) as i64));
                format!("ANDON UNKNOWN: no measured hook reading {gap} ({}/{n} readings over the hook bar)", self.doc.over)
            } else {
                format!("ANDON clear ({}/{n} readings over the hook bar)", self.doc.over)
            };
            if !self.doc.owed.is_empty() { out.push_str(&format!("; {} deliveries owed", self.doc.owed.len())); }
            if let Some(err) = &self.error { out.push_str("; "); out.push_str(err); }
            vec![out]
        }
    }
}

// ============================================================================
// 3. FIRE INBOX & FIRE RED (`fleetd/bones/fireinbox.py`, `firered.py`)
// ============================================================================

pub mod fire {
    use super::*;
    pub const INBOX_KEEP: usize = 4096;
    pub const OPEN: &str = "OPEN";

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct InboxRow { pub id: String, pub seat: String, pub room: String, pub path: String, pub at: f64 }

    #[derive(Clone, Debug, Default)]
    pub struct FireInboxProjection { pub order: Vec<String>, pub rows: BTreeMap<String, InboxRow> }
    impl FireInboxProjection {
        pub fn apply(&mut self, row: InboxRow) {
            let id = row.id.clone();
            if !self.rows.contains_key(&id) { self.order.push(id.clone()); }
            self.rows.insert(id, row);
            while self.rows.len() > INBOX_KEEP {
                if let Some(oldest) = self.order.first().cloned() { self.order.remove(0); self.rows.remove(&oldest); } else { break; }
            }
        }
        pub fn query(&self) -> Vec<String> {
            let recent: Vec<&InboxRow> = self.order[self.order.len().saturating_sub(20)..].iter().filter_map(|id| self.rows.get(id)).collect();
            let seats: BTreeSet<&str> = recent.iter().map(|r| r.seat.as_str()).collect();
            let seat_str = if seats.is_empty() { "no seat".into() } else { seats.into_iter().collect::<Vec<_>>().join(", ") };
            let mut out = vec![format!("rows sorted for {seat_str} (fire.inbox_seats), newest last; the record: fleet fire inbox")];
            out.extend(recent.into_iter().map(|r| format!("  {} {} #{}", r.seat, r.id, r.room)));
            out
        }
    }

    #[derive(Clone, Debug, Default)]
    pub struct FireInboxSubscriber { pub seats: Vec<String>, pub started: BTreeSet<String> }
    impl FireInboxSubscriber {
        pub fn predicate(&self, proj: &FireInboxProjection) -> Option<String> {
            if self.seats.is_empty() { return None; }
            let ids: Vec<&str> = proj.order.iter().filter(|id| !self.started.contains(id.as_str())).map(String::as_str).collect();
            (!ids.is_empty()).then(|| ids.join(" "))
        }
        pub fn fire<F>(&mut self, key: &str, proj: &FireInboxProjection, held_all: bool, mut start: F) where F: FnMut(&InboxRow) {
            for rid in key.split_whitespace() {
                if self.started.contains(rid) { continue; }
                let Some(row) = proj.rows.get(rid) else { continue; };
                self.started.insert(rid.to_string());
                if !self.seats.iter().any(|s| s == &row.seat) || held_all { continue; }
                start(row);
            }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct EpisodeRecord {
        pub id: String, pub state: String, pub judged: Option<String>, pub culprit: Option<String>,
        pub tests: Vec<String>, pub seat: Option<String>, pub subject: Option<String>, pub parent: Option<String>,
        pub routed_at: Option<f64>, pub seen_on: Option<Value>, pub claim_key: Option<String>, pub window_min: Option<f64>,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct EpisodeFocus {
        pub id: String, pub tip: Option<String>, pub culprit: Option<String>, pub tests: Vec<String>,
        pub seat: Option<String>, pub subject: Option<String>, pub base: Option<String>,
        pub routed_at: Option<f64>, pub seen_on: Option<Value>, pub claim_key: Option<String>, pub window_min: Option<f64>,
    }

    pub fn as_focus(e: &EpisodeRecord) -> EpisodeFocus {
        EpisodeFocus { id: e.id.clone(), tip: e.judged.clone(), culprit: e.culprit.clone(), tests: e.tests.clone(), seat: e.seat.clone(), subject: e.subject.clone(), base: e.parent.clone(), routed_at: e.routed_at, seen_on: e.seen_on.clone(), claim_key: e.claim_key.clone(), window_min: e.window_min }
    }
    pub fn is_due(e: &EpisodeRecord) -> bool { e.state == OPEN && e.culprit.as_deref().is_some_and(|c| !c.is_empty()) && e.routed_at.is_some() }
    pub fn red_id(tip: &str, since: f64) -> String { format!("keeper red {tip}@{}", since as i64) }
    pub fn seat_env(seat: Option<&str>, base: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut env = base.clone();
        if let Some(s) = seat.map(str::trim).filter(|s| !s.is_empty()) {
            env.remove("FLEETD_KEY_FILE");
            env.insert("FLEET_CHAT_NAME".into(), s.to_string());
        }
        env
    }

    #[derive(Clone, Debug, Default)]
    pub struct FireRedSubscriber { pub enabled: bool, pub started: BTreeSet<String>, pub recovered: bool }
    impl FireRedSubscriber {
        pub fn predicate(&mut self, episodes: &BTreeMap<String, EpisodeRecord>) -> Option<String> {
            if !self.enabled { return None; }
            self.recovered = true;
            let mut ids: Vec<&str> = episodes.values().filter(|e| is_due(e) && !self.started.contains(&e.id)).map(|e| e.id.as_str()).collect();
            ids.sort_unstable();
            (!ids.is_empty()).then(|| ids.join(" "))
        }
        pub fn fire<F>(&mut self, key: &str, episodes: &BTreeMap<String, EpisodeRecord>, mut start: F) where F: FnMut(EpisodeFocus) {
            if !self.enabled { return; }
            for eid in key.split_whitespace() {
                if self.started.contains(eid) { continue; }
                let Some(ep) = episodes.get(eid) else { continue; };
                if !is_due(ep) { continue; }
                start(as_focus(ep));
                self.started.insert(eid.to_string());
            }
        }
    }
}

// ============================================================================
// 4. FLIPS (`fleetd/bones/flips.py`)
// ============================================================================

pub mod flips {
    use super::*;
    pub const INTENT: &str = "flip-intent";

    #[derive(Clone, Debug)]
    pub struct FlipRecord { pub commit: String, pub at: f64, pub last: f64, pub action: String }

    #[derive(Clone, Debug, PartialEq)]
    pub enum FlipHold {
        Unread { note: String },
        Hold { until: f64, oid: String, why: String, note: String },
        Pass,
    }

    pub fn hold(flip: Option<&FlipRecord>, unread: bool, key: &str, opened: f64, now: f64, window_s: f64) -> FlipHold {
        if unread { return FlipHold::Unread { note: "a release journal row is unread: a short re-probe while fleetd's kernel reads it".into() }; }
        let Some(f) = flip else { return FlipHold::Pass; };
        if opened < f.at || now >= f.last + window_s { return FlipHold::Pass; }
        let (until, short) = (f.last + window_s, short12(&f.commit));
        let oid = format!("back-up/{key}@{short}");
        let why = format!("{key} went RED {}s after release {short} flipped ({})", (opened - f.at) as i64, f.action);
        let note = format!("inside release {short}'s flip window (until {}): remedy and page held; obligation {oid}", clock_hms(until));
        FlipHold::Hold { until, oid, why, note }
    }
}

// ============================================================================
// 6. LAG (`fleetd/bones/lag.py`)
// ============================================================================

pub mod lag {
    use super::*;
    pub const MOVES_KEPT: usize = 2000;
    pub const BUSY: &str = "started nothing";

    #[derive(Clone, Debug, Default)]
    pub struct VerdictInfo { pub sha: String, pub colour: Option<String>, pub unread: Option<u64>, pub why: Option<String>, pub provenance: Option<String>, pub whole: Option<bool>, pub at: f64 }
    #[derive(Clone, Debug, PartialEq)]
    pub struct LagBehind { pub since: f64, pub key: String, pub lands: Option<usize> }
    #[derive(Clone, Debug, Default)]
    pub struct LagProjection { pub moves: Vec<(f64, String)>, pub index: BTreeMap<String, usize>, pub judged: Option<String>, pub judged_at: Option<f64>, pub verdict: Option<VerdictInfo>, pub off_since: Option<f64> }

    pub fn is_whole(v: &VerdictInfo) -> bool {
        if v.provenance.as_deref() == Some("incremental") { return false; }
        v.whole.unwrap_or(v.colour.is_none())
    }

    impl LagProjection {
        pub fn apply_land_pushed(&mut self, at: f64, sha: &str) {
            if !self.index.contains_key(sha) {
                self.moves.push((at, sha.to_string()));
                self.index.insert(sha.to_string(), self.moves.len() - 1);
                if self.moves.len() > MOVES_KEPT {
                    let drop = self.moves.len() - MOVES_KEPT;
                    self.moves.drain(0..drop);
                    self.index = self.moves.iter().enumerate().map(|(i, (_, s))| (s.clone(), i)).collect();
                }
            }
            self.update_off_since(at, false);
        }
        pub fn apply_keeper_judged(&mut self, at: f64, mut v: VerdictInfo) {
            let whole = is_whole(&v);
            v.whole = Some(whole); v.at = at;
            if whole { self.judged = Some(v.sha.clone()); self.judged_at = Some(at); }
            self.verdict = Some(v);
            self.update_off_since(at, true);
        }
        fn update_off_since(&mut self, at: f64, from_judged: bool) {
            if self.judged.as_ref().is_some_and(|j| self.index.contains_key(j)) { self.off_since = None; }
            else if !self.moves.is_empty() && self.off_since.is_none() {
                self.off_since = Some(if from_judged { self.moves.last().map_or(at, |m| m.0) } else { at });
            }
        }
        pub fn behind(&self) -> Option<LagBehind> {
            let last = self.moves.last()?;
            if self.judged.as_deref() == Some(last.1.as_str()) { return None; }
            if let Some(idx) = self.judged.as_ref().and_then(|j| self.index.get(j).copied()) {
                let (since, sha) = &self.moves[idx + 1];
                return Some(LagBehind { since: *since, key: sha.clone(), lands: Some(self.moves.len() - idx - 1) });
            }
            let since = self.off_since.unwrap_or(last.0);
            Some(LagBehind { since, key: format!("off@{}", since as i64), lands: None })
        }
        fn unjudged_suffix(&self) -> String {
            let Some(v) = &self.verdict else { return String::new(); };
            if v.whole == Some(true) { return String::new(); }
            let said = v.why.as_deref().filter(|s| !s.is_empty()).map(ToString::to_string)
                .or_else(|| v.unread.filter(|&n| n > 0).map(|u| format!("{u} unread")))
                .unwrap_or_else(|| if v.provenance.as_deref() == Some("incremental") { "an incremental verdict, not a whole-suite pass".into() } else { "not a whole verdict".into() });
            let sha12 = if v.sha.is_empty() { "?".to_owned() } else { short12(&v.sha) };
            format!("; its newest verdict on {sha12} judged nothing ({said})")
        }
        pub fn query(&self, now: f64) -> Vec<String> {
            let judged = self.judged.as_deref().map_or_else(|| "nothing".to_owned(), short12);
            let aged = self.judged_at.map(|at| format!(" (judged {}m ago)", ((now - at) / 60.0).floor() as i64)).unwrap_or_default();
            let Some(lag) = self.behind() else {
                return vec![if self.moves.is_empty() { "keeper lag: UNKNOWN, no move of main read yet".into() } else { format!("keeper lag: none; it judged main's tip {judged}{aged}") }];
            };
            let counted = match lag.lands {
                Some(n) => format!("{n} land(s) behind"),
                None if self.judged.is_none() => format!("{} land(s) behind", self.moves.len()),
                None => "cannot count the lands behind (the judged tip is not one of main's moves)".into(),
            };
            vec![format!("keeper lag: {} min; it judged {judged}{aged}, {counted} since {}{}", ((now - lag.since) / 60.0).floor() as i64, clock_day_hm(lag.since), self.unjudged_suffix())]
        }
    }
}

// ============================================================================
// 7. MOOD (`fleetd/bones/mood.py`)
// ============================================================================

pub mod mood {
    use super::*;
    pub const PREFIX_PAIN: &str = "mood-pain/";
    pub const PREFIX_LOW: &str = "mood-low/";

    #[derive(Clone, Debug, Default)]
    pub struct MoodReport { pub rating: Option<i64>, pub blocker: String, pub why: String, pub word: String }

    fn contains_whole_word(haystack: &str, needle: &str) -> bool {
        let (hb, nb) = (haystack.as_bytes(), needle.as_bytes());
        if nb.is_empty() || nb.len() > hb.len() { return false; }
        let mut start = 0;
        while let Some(pos) = haystack[start..].find(needle) {
            let (idx, end) = (start + pos, start + pos + nb.len());
            if (idx == 0 || !hb[idx - 1].is_ascii_alphanumeric()) && (end == hb.len() || !hb[end].is_ascii_alphanumeric()) { return true; }
            start = idx + 1;
        }
        false
    }

    pub fn extract_pains(report: &MoodReport, known_pains: &[&str]) -> Vec<String> {
        let mut slugs = BTreeSet::new();
        let all_text = format!("{} {} {}", report.blocker, report.why, report.word).to_lowercase();
        let mut rest = all_text.as_str();
        while let Some(pos) = rest.find("pain:") {
            let after = &rest[pos + 5..];
            let len = after.bytes().take_while(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_').count();
            if len > 0 { slugs.insert(after[..len].trim_matches('-').to_string()); }
            rest = &after[len..];
        }
        let prose = if report.rating.is_some_and(|r| r >= 4) { report.blocker.to_lowercase() } else { format!("{} {}", report.blocker, report.why).to_lowercase() };
        for kp in known_pains {
            let slug = kp.trim().to_lowercase();
            if slug.is_empty() { continue; }
            if contains_whole_word(&prose, &slug) { slugs.insert(slug); }
            else if slug == "replay" && prose.contains("replay") { slugs.insert("replay".into()); }
            else if slug == "release-moves" && (prose.contains("release move") || prose.contains("release-move")) { slugs.insert("release-moves".into()); }
        }
        slugs.into_iter().filter(|s| !s.is_empty()).collect()
    }
}

// ============================================================================
// 9. PROXYFORK (`fleetd/bones/proxyfork.py`)
// ============================================================================

pub mod proxyfork {
    use super::*;
    pub const BEGIN: &str = "@@proxyfork begin";
    pub const END: &str = "@@proxyfork end";
    const FAB_LINES: [&str; 3] = ["fab:", "fab-run:", "fabd-node:"];

    #[derive(Clone, Debug, PartialEq)]
    pub struct FramedOutput { pub key: Option<String>, pub built: bool, pub rc: Option<i32>, pub out: String }
    #[derive(Clone, Debug, PartialEq)]
    pub struct FabJobInfo { pub job: Option<String>, pub cpu_s: Option<f64>, pub ran: bool }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct CheckerRow {
        pub schema: i64, pub branch: String, pub branch_tip: String, pub upstream_tip: String,
        pub status: String, pub conflict_files: Vec<String>, pub failing_packages: Vec<String>, pub test_targets: Vec<String>,
    }
    #[derive(Clone, Debug, PartialEq)]
    pub struct WatchError { pub category: String, pub detail: String }
    #[derive(Clone, Debug, PartialEq)]
    pub struct ProxyForkReport { pub overall: String, pub results: Vec<CheckerRow>, pub error_category: Option<String> }

    pub fn framed(out: &str) -> Option<FramedOutput> {
        let lines: Vec<&str> = out.split_inclusive('\n').collect();
        let begin = lines.iter().position(|l| l.starts_with(BEGIN))?;
        let end = lines[begin + 1..].iter().position(|l| l.starts_with(END)).map(|i| begin + 1 + i);
        let head: BTreeMap<_, _> = lines[begin][BEGIN.len()..].split_whitespace().filter_map(|w| w.split_once('=')).collect();
        let body: String = lines[begin + 1..end.unwrap_or(lines.len())].iter().copied().filter(|l| !FAB_LINES.iter().any(|p| l.starts_with(p))).collect();
        let rc = end.and_then(|idx| lines[idx][END.len()..].split_whitespace().find_map(|w| w.strip_prefix("rc=").and_then(|v| v.parse().ok())));
        Some(FramedOutput { key: head.get("key").map(|s| (*s).to_string()), built: head.get("built") == Some(&"1"), rc, out: body })
    }

    pub fn fab_job(out: &str) -> FabJobInfo {
        let mut info = FabJobInfo { job: None, cpu_s: None, ran: false };
        for line in out.lines() {
            if line.starts_with("fab: id=job_") && info.job.is_none() {
                info.job = line.split_once('=').and_then(|(_, r)| r.split_whitespace().next()).map(ToString::to_string);
            } else if line.starts_with("fabd-node: exit=") {
                info.ran = true;
                info.cpu_s = line.rsplit_once("cpu_s=").and_then(|(_, r)| r.split_whitespace().next()).and_then(|v| v.parse().ok());
            }
        }
        info
    }

    fn err(cat: &str, detail: impl Into<String>) -> WatchError { WatchError { category: cat.into(), detail: detail.into() } }
    fn check_text(v: Option<&Value>, field: &str) -> Result<String, WatchError> {
        let s = v.and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| err("malformed-jsonl", format!("{field} must be a non-empty string")))?;
        if s.bytes().any(|b| b < 32 || b == 127) { return Err(err("malformed-jsonl", format!("{field} contains a control character"))); }
        Ok(s.to_string())
    }
    fn check_strings(v: Option<&Value>, field: &str) -> Result<Vec<String>, WatchError> {
        let arr = v.and_then(Value::as_array).ok_or_else(|| err("malformed-jsonl", format!("{field} must be a string array")))?;
        arr.iter().map(|item| {
            let s = item.as_str().ok_or_else(|| err("malformed-jsonl", format!("{field} must be a string array")))?;
            if s.bytes().any(|b| b < 32 || b == 127) { return Err(err("malformed-jsonl", format!("{field} contains a control character"))); }
            Ok(s.to_string())
        }).collect()
    }

    pub fn parse_checker(stdout: &str, exit_code: i32) -> Result<Vec<CheckerRow>, WatchError> {
        if exit_code != 0 && exit_code != 1 { return Err(err("checker-exit", format!("checker exited {exit_code} (only 0 and 1 carry reports)"))); }
        if stdout.is_empty() || !stdout.ends_with('\n') { return Err(err("malformed-jsonl", "checker stdout is not complete newline-terminated JSONL")); }
        let mut rows = Vec::new();
        for (idx, line) in stdout.strip_suffix('\n').unwrap_or("").split('\n').enumerate() {
            let num = idx + 1;
            if line.is_empty() { return Err(err("malformed-jsonl", format!("checker stdout contains a blank record at line {num}"))); }
            let raw: Value = serde_json::from_str(line).map_err(|e| err("malformed-jsonl", format!("checker line {num} is not JSON: {e}")))?;
            let obj = raw.as_object().ok_or_else(|| err("malformed-jsonl", format!("checker line {num} is not an object")))?;
            if obj.get("schema").and_then(Value::as_i64) != Some(1) { return Err(err("malformed-jsonl", format!("checker line {num} has unsupported schema"))); }
            let status = check_text(obj.get("status"), "status")?;
            if !matches!(status.as_str(), "CLEAN" | "CONFLICT" | "TEST-FAIL") { return Err(err("malformed-jsonl", format!("checker line {num} has unknown status {status}"))); }
            let (conflicts, packages, targets) = (check_strings(obj.get("conflict_files"), "conflict_files")?, check_strings(obj.get("failing_packages"), "failing_packages")?, check_strings(obj.get("test_targets"), "test_targets")?);
            let bad = (status == "CLEAN" && (!conflicts.is_empty() || !packages.is_empty()))
                || (status == "CONFLICT" && (conflicts.is_empty() || !packages.is_empty()))
                || (status == "TEST-FAIL" && (!conflicts.is_empty() || packages.is_empty()));
            if bad { return Err(err("malformed-jsonl", format!("checker line {num} status contradicts its conflict/package evidence"))); }
            rows.push(CheckerRow { schema: 1, branch: check_text(obj.get("branch"), "branch")?, branch_tip: check_text(obj.get("branch_tip"), "branch_tip")?, upstream_tip: check_text(obj.get("upstream_tip"), "upstream_tip")?, status, conflict_files: conflicts, failing_packages: packages, test_targets: targets });
        }
        if rows.is_empty() { return Err(err("malformed-jsonl", "checker produced no branch records")); }
        if rows.iter().map(|r| r.branch.as_str()).collect::<BTreeSet<_>>().len() != rows.len() { return Err(err("duplicate-branch", "checker produced duplicate branch records")); }
        if rows.iter().map(|r| r.upstream_tip.as_str()).collect::<BTreeSet<_>>().len() != 1 { return Err(err("mixed-upstream", "checker records disagree on upstream tip")); }
        rows.sort_by(|a, b| a.branch.cmp(&b.branch));
        Ok(rows)
    }

    pub fn fingerprint(report: &ProxyForkReport) -> String {
        let val = if report.overall == "ERROR" {
            serde_json::json!({ "error": report.error_category.as_deref().unwrap_or("") })
        } else {
            let mut sorted = report.results.clone();
            sorted.sort_by(|a, b| a.branch.cmp(&b.branch));
            let branches: Vec<Value> = sorted.into_iter().map(|r| serde_json::json!({
                "branch": r.branch, "status": r.status,
                "conflict_files": r.conflict_files.into_iter().collect::<BTreeSet<_>>(),
                "failing_packages": r.failing_packages.into_iter().collect::<BTreeSet<_>>(),
            })).collect();
            serde_json::json!({ "branches": branches })
        };
        sha256_hex(encode_compact_sorted(&val).unwrap_or_default().as_bytes())[..32].to_string()
    }

    pub fn report_line(report: &ProxyForkReport, reason: Option<&str>, state_path: Option<&str>) -> String {
        let prefix = reason.filter(|r| !r.is_empty()).map_or_else(|| "proxy-fork-watch".into(), |r| format!("proxy-fork-watch {r}"));
        let detail = if report.overall == "ERROR" {
            format!("ERROR[{}]", report.error_category.as_deref().unwrap_or(""))
        } else {
            let mut sorted = report.results.clone();
            sorted.sort_by(|a, b| a.branch.cmp(&b.branch));
            let parts: Vec<String> = sorted.into_iter().map(|r| {
                let mut ex = Vec::new();
                if !r.conflict_files.is_empty() { ex.push(format!("files={}", r.conflict_files.into_iter().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(","))); }
                if !r.failing_packages.is_empty() { ex.push(format!("pkgs={}", r.failing_packages.into_iter().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(","))); }
                if ex.is_empty() { format!("{}={}", r.branch, r.status) } else { format!("{}={}({})", r.branch, r.status, ex.join(";")) }
            }).collect();
            format!("{}: {}", report.overall, parts.join("; "))
        };
        let mut line = format!("{prefix} {detail}");
        if let Some(p) = state_path.filter(|s| !s.is_empty()) { line.push_str(" | state "); line.push_str(p); }
        line.replace('@', "[at]").split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

// ============================================================================
// 10. HEAL (`fleetd/bones/heal.py`)
// ============================================================================

pub mod heal {
    use super::*;
    pub const HOUR: f64 = 3600.0;
    pub const DAY: f64 = 86400.0;
    pub const PREFIX: &str = "unearned-check/";
    pub const BAR: &str = "drift-bar/";
    pub const UNMEASURED_FILE: &str = "heal-unmeasured.json";

    #[derive(Clone, Debug)]
    pub struct HealConfig {
        pub window_days: f64, pub check_drift_fires: u64, pub check_real_max: u64,
        pub rule_min_fires: u64, pub rule_legit_share: f64, pub refusal_min_fires: u64,
        pub refusal_legit_share: f64, pub pinned_overflow_share: f64,
        pub drift_bar_window_days: f64, pub drift_bar_fires: u64,
    }
    impl Default for HealConfig {
        fn default() -> Self {
            Self { window_days: 14.0, check_drift_fires: 3, check_real_max: 0, rule_min_fires: 10, rule_legit_share: 0.5, refusal_min_fires: 5, refusal_legit_share: 0.5, pinned_overflow_share: 0.2, drift_bar_window_days: 7.0, drift_bar_fires: 3 }
        }
    }

    #[derive(Clone, Debug, Default)]
    pub struct HealCheck { pub fires: BTreeMap<i64, u64>, pub drift: BTreeMap<i64, u64>, pub drift_episodes: BTreeMap<i64, u64>, pub real: BTreeMap<i64, u64>, pub none: BTreeMap<i64, u64> }
    #[derive(Clone, Debug, Default)]
    pub struct HealRule { pub fires: BTreeMap<i64, u64>, pub lfires: BTreeMap<i64, u64>, pub legit: BTreeMap<i64, u64>, pub unmeasured: BTreeMap<i64, u64>, pub helped: BTreeMap<i64, u64>, pub harm: BTreeMap<i64, u64>, pub forces: BTreeSet<String> }
    #[derive(Clone, Debug, Default)]
    pub struct HealState { pub checks: BTreeMap<String, HealCheck>, pub rules: BTreeMap<String, HealRule>, pub seen: BTreeMap<i64, BTreeSet<String>>, pub pinned_turns: BTreeMap<i64, u64>, pub pinned_overflow: BTreeMap<i64, u64>, pub pinned_held: BTreeMap<i64, u64> }

    #[derive(Clone, Debug, PartialEq)]
    pub struct JudgedRow {
        pub item: String, pub kind: String, pub fires: u64, pub drift: u64, pub real: u64,
        pub legit: u64, pub unmeasured: u64, pub helped: u64, pub harm: u64,
        pub forces: Vec<String>, pub since: Option<f64>,
    }

    fn add_b(b: &mut BTreeMap<i64, u64>, at: f64, n: u64) { *b.entry((at / HOUR).floor() as i64).or_insert(0) += n; }
    fn sum_b(b: &BTreeMap<i64, u64>, since: f64) -> u64 { let h0 = (since / HOUR).floor() as i64; b.iter().filter(|&(&h, _)| h >= h0).map(|(_, &v)| v).sum() }
    fn is_legit(force: &str, label: &str) -> bool {
        match force { "whisper" | "steer" => matches!(label, "ignored" | "overridden-legitimately"), "block" => label == "overridden-legitimately", _ => false }
    }

    impl HealState {
        pub fn apply_check_fixed(&mut self, at: f64, item: &str, verdict: &str, fires: u64) {
            let c = self.checks.entry(item.to_string()).or_default();
            add_b(&mut c.fires, at, fires);
            match verdict {
                "DRIFT" => { add_b(&mut c.drift, at, fires); add_b(&mut c.drift_episodes, at, 1); }
                "REAL" => add_b(&mut c.real, at, 1),
                _ => add_b(&mut c.none, at, fires),
            }
        }
        pub fn apply_rule_label(&mut self, at: f64, ev_key: &str, rule: &str, force: &str, label: &str, how: &str) {
            let hour = (at / HOUR).floor() as i64;
            if !self.seen.entry(hour).or_default().insert(ev_key.to_string()) { return; }
            let r = self.rules.entry(rule.to_string()).or_default();
            r.forces.insert(force.to_string());
            add_b(&mut r.lfires, at, 1);
            if is_legit(force, label) { add_b(if how == "INFERRED" { &mut r.unmeasured } else { &mut r.legit }, at, 1); }
            else if label == "helped" { add_b(&mut r.helped, at, 1); }
            else if label == "harmful-miss" { add_b(&mut r.harm, at, 1); }
        }
        pub fn apply_rule_pinned(&mut self, at: f64, ev_key: &str, pinned: &[String], dropped: &[String], budget_measured: bool, held: usize) {
            let hour = (at / HOUR).floor() as i64;
            if !self.seen.entry(hour).or_default().insert(ev_key.to_string()) { return; }
            if budget_measured { add_b(&mut self.pinned_turns, at, 1); if !dropped.is_empty() { add_b(&mut self.pinned_overflow, at, 1); } }
            if held > 0 { add_b(&mut self.pinned_held, at, 1); }
            for ident in pinned.iter().chain(dropped.iter()).filter(|s| !s.contains(':')) {
                let r = self.rules.entry(format!("store:{ident}")).or_default();
                r.forces.insert("pinned".into());
                add_b(&mut r.fires, at, 1);
            }
        }
    }

    pub fn judge(state: &HealState, now: f64, cfg: &HealConfig) -> (Vec<JudgedRow>, Vec<JudgedRow>, Vec<JudgedRow>) {
        let (since, h0) = (now - cfg.window_days * DAY, ((now - cfg.window_days * DAY) / HOUR).floor() as i64);
        let (mut unearned, mut blind, mut harmful, mut pinned_unhelped) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (item, c) in &state.checks {
            let (drift, real) = (sum_b(&c.drift, since), sum_b(&c.real, since));
            if drift >= cfg.check_drift_fires && real <= cfg.check_real_max {
                unearned.push(JudgedRow { item: item.clone(), kind: "check".into(), fires: sum_b(&c.fires, since), drift, real, legit: 0, unmeasured: 0, helped: 0, harm: 0, forces: Vec::new(), since: None });
            }
        }
        for (rule, r) in &state.rules {
            let fires = sum_b(&r.fires, since) + sum_b(&r.lfires, since);
            if fires == 0 { continue; }
            let (helped, harm, legit, pinned) = (sum_b(&r.helped, since), sum_b(&r.harm, since), sum_b(&r.legit, since), r.forces.contains("pinned"));
            let mut unmeas = sum_b(&r.unmeasured, since);
            if pinned { unmeas = unmeas.max(fires.saturating_sub(helped + harm + legit)); }
            let starts = [&r.fires, &r.lfires, &r.legit, &r.unmeasured, &r.helped, &r.harm].into_iter().filter_map(|b| b.keys().copied().find(|&h| h >= h0)).min().map(|h| (h as f64) * HOUR);
            let row = JudgedRow { item: rule.clone(), kind: if rule.starts_with("guard:") { "refusal" } else { "rule" }.into(), fires, drift: 0, real: 0, legit, unmeasured: unmeas, helped, harm, forces: r.forces.iter().cloned().collect(), since: starts };
            if pinned { if helped == 0 && harm == 0 { pinned_unhelped.push(row); } continue; }
            let (ok, need) = if row.kind == "rule" {
                (fires >= cfg.rule_min_fires && helped == 0 && harm == 0 && (legit as f64 / fires as f64) >= cfg.rule_legit_share, cfg.rule_min_fires)
            } else {
                (fires >= cfg.refusal_min_fires && ((legit + unmeas) as f64 / fires as f64) > cfg.refusal_legit_share, cfg.refusal_min_fires)
            };
            if ok { unearned.push(row); }
            else if row.kind == "rule" && harm > 0 { harmful.push(row); }
            else if row.kind == "rule" && fires >= need && helped == 0 && harm == 0 && unmeas > 0 { blind.push(row); }
        }
        let (turns, over) = (sum_b(&state.pinned_turns, since), sum_b(&state.pinned_overflow, since));
        if !pinned_unhelped.is_empty() && turns >= cfg.rule_min_fires && (over as f64 / turns as f64) >= cfg.pinned_overflow_share {
            unearned.push(JudgedRow { item: "pinned-lane".into(), kind: "rule".into(), fires: over, drift: 0, real: 0, legit: over, unmeasured: 0, helped: 0, harm: 0, forces: vec!["pinned".into()], since: None });
        }
        let rank = |k: &str| match k { "check" => 0, "refusal" => 1, _ => 2 };
        unearned.sort_by(|a, b| rank(&a.kind).cmp(&rank(&b.kind)).then_with(|| (b.drift + b.fires).cmp(&(a.drift + a.fires))).then_with(|| a.item.cmp(&b.item)));
        blind.sort_by(|a, b| rank(&a.kind).cmp(&rank(&b.kind)).then_with(|| b.fires.cmp(&a.fires)).then_with(|| a.item.cmp(&b.item)));
        harmful.sort_by(|a, b| rank(&a.kind).cmp(&rank(&b.kind)).then_with(|| b.harm.cmp(&a.harm)).then_with(|| a.item.cmp(&b.item)));
        (unearned, blind, harmful)
    }

    pub fn bar_window(now: f64, window_days: f64) -> (f64, f64) {
        let width = window_days * DAY;
        let start = (now / width).floor() * width;
        (start, start + width)
    }

    pub fn describe(row: &JudgedRow) -> String {
        match row.kind.as_str() {
            "refusal" => format!("{} ({}): {} fires, {} went on unchanged ({} MEASURED, {} INFERRED), {} helped, {} harmful-miss",
                row.item, row.forces.join("/"), row.fires, row.legit + row.unmeasured, row.legit, row.unmeasured, row.helped, row.harm),
            "check" => format!("{}: {} red fires, {} of them drift, {} real catches", row.item, row.fires, row.drift, row.real),
            _ => format!("{} ({}): {} fires, {} went on unchanged, {} helped, {} harmful-miss", row.item, row.forces.join("/"), row.fires, row.legit, row.helped, row.harm),
        }
    }

    pub fn describe_unmeasured(row: &JudgedRow) -> String {
        format!("{} ({}): {} fires, {} helped, {} harmful-miss, {} unchanged but INFERRED (the classifier could not see the rule's effect: a rule that changes behaviour rather than text always reads this way) -- NOT MEASURABLE, not a wasted rule",
            row.item, row.forces.join("/"), row.fires, row.helped, row.harm, row.unmeasured)
    }
}

// ============================================================================
// 11. HOOKPATH (`fleetd/bones/hookpath.py`)
// ============================================================================

pub mod hookpath {
    use super::*;

    pub fn dotted_module(path: &str) -> String {
        let trimmed = path.strip_suffix(".py").unwrap_or(path).replace('/', ".");
        trimmed.strip_suffix(".__init__").unwrap_or(&trimmed).to_string()
    }

    pub fn package_inits(path: &str) -> Vec<String> {
        let mut parts: Vec<&str> = path.split('/').collect();
        parts.pop();
        if path.ends_with("/__init__.py") { parts.pop(); }
        (1..=parts.len()).map(|i| format!("{}/__init__.py", parts[..i].join("/"))).collect()
    }

    pub fn digest(units: &BTreeMap<String, String>) -> String {
        let mut buf = Vec::new();
        for (k, v) in units {
            buf.extend_from_slice(k.as_bytes());
            buf.push(0);
            buf.extend_from_slice(v.as_bytes());
            buf.push(b'\n');
        }
        sha256_hex(&buf)
    }

    struct PySpacedFormatter;
    impl serde_json::ser::Formatter for PySpacedFormatter {
        fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            w.write_all(b": ")
        }
    }

    pub fn value_sha(value: &Value) -> String {
        let mut canon = value.clone();
        canon.sort_all_objects();
        let mut buf = Vec::new();
        let mut ser = serde_json::Serializer::with_formatter(&mut buf, PySpacedFormatter);
        let _ = canon.serialize(&mut ser);
        sha256_hex(&buf)
    }
}

#[cfg(test)]
mod security_tests {
    use super::{andon, append_jsonl_row};
    use serde_json::json;

    #[test]
    fn andon_io_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("gen5-health-passes-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        let link = dir.join("andon.jsonl");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let res = append_jsonl_row(&link, &json!({"event": "pull"}));
        let content = std::fs::read_to_string(&victim).unwrap();

        let target_state = dir.join("real-andon.json");
        std::fs::write(&target_state, r#"{"pulled":true,"over":1,"under":0,"owed":[]}"#).unwrap();
        std::os::unix::fs::symlink(&target_state, dir.join(andon::STATE_FILE)).unwrap();
        let state_read = andon::read_state(&dir);

        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "append_jsonl_row must refuse symlink target");
        assert_eq!(content, "keep\n", "victim file must not be appended via symlink");
        assert!(state_read.is_none(), "andon::read_state must refuse symlinked state file");
    }

    #[test]
    fn andon_open_records_a_present_but_broken_stop_record_and_health_shows_it() {
        use super::andon::{Andon, AndonConfig, STATE_FILE};

        let dir = std::env::temp_dir().join(format!("gen5-andon-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join(STATE_FILE);

        // Absent record: not pulled, no error.
        let fresh = Andon::open(AndonConfig::default(), &dir);
        assert!(fresh.error.is_none(), "an absent andon.json is not an error: {:?}", fresh.error);
        assert!(!fresh.pulled());

        // Positive control: a well-formed pulled record still loads.
        std::fs::write(&state, br#"{"pulled":true,"over":3,"under":0,"owed":[]}"#).unwrap();
        let good = Andon::open(AndonConfig::default(), &dir);
        assert!(good.error.is_none(), "a readable andon.json is not an error: {:?}", good.error);
        assert!(good.pulled());

        // Present but corrupt: the error is recorded on Andon and shown by lines() (the health line).
        std::fs::write(&state, b"{corrupt").unwrap();
        let bad = Andon::open(AndonConfig::default(), &dir);
        let why = bad.error.clone().expect("a corrupt andon.json must set Andon.error");
        assert!(why.contains("andon"), "the error names the record: {why}");
        let lines = bad.lines(1_000_000.0);
        assert!(
            lines.iter().any(|l| l.contains(&why)),
            "the health line must carry the recorded error: {lines:?} vs {why}"
        );

        // Present but unreadable (a symlink read_regular refuses): same fail-closed error.
        std::fs::remove_file(&state).unwrap();
        let decoy = dir.join("decoy.json");
        std::fs::write(&decoy, br#"{"pulled":true,"over":3,"under":0,"owed":[]}"#).unwrap();
        std::os::unix::fs::symlink(&decoy, &state).unwrap();
        let linked = Andon::open(AndonConfig::default(), &dir);
        assert!(linked.error.is_some(), "a symlinked andon.json must set Andon.error");
        assert!(!linked.pulled(), "a refused record must not load as pulled");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn flips_hold_and_lag_query_do_not_panic_on_multibyte_utf8_shas() {
        let bad = "aaaaaaaaaaaé1234";
        let flip = flips::FlipRecord {
            commit: bad.to_owned(),
            at: 100.0,
            last: 100.0,
            action: "flip".to_owned(),
        };
        let held = flips::hold(Some(&flip), false, "probe", 110.0, 120.0, 300.0);
        assert!(matches!(held, flips::FlipHold::Hold { .. }));

        let mut lag = lag::LagProjection::default();
        lag.apply_land_pushed(100.0, &"a".repeat(40));
        lag.apply_keeper_judged(
            110.0,
            lag::VerdictInfo {
                sha: bad.to_owned(),
                whole: Some(true),
                ..Default::default()
            },
        );
        lag.apply_land_pushed(120.0, &"b".repeat(40));
        lag.apply_keeper_judged(
            130.0,
            lag::VerdictInfo {
                sha: bad.to_owned(),
                whole: Some(false),
                why: Some("partial".to_owned()),
                ..Default::default()
            },
        );
        let lines = lag.query(200.0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("aaaaaaaaaaaé"));
    }
}
