//! One call — `say(kind, about, to, text, still)` — carries the five notice laws so callers stop building
//! bespoke `told` sets, sidecar files, and repeat timers:
//! - **once**: silent after delivery while `still.active` holds and `repeat_after_s` is `None`;
//! - **again if worse**: fires immediately when a new named leg breaks or a measured leg grows by `worse_x` (default 1.5x);
//! - **again after N**: repeats after `repeat_after_s` seconds (with optional `onset_delay_s` before notice #1);
//! - **over after clear for N**: ends the episode only once `still.active` has stayed `false` for `clear_after_s`;
//! - **one up from the third**: notices `1..escalate_after-1` go to `to`, notice `escalate_after`+ (default 3) climbs `up`.
//!
//! The episode key is ALWAYS `(kind, about)`, never `text`. State persists atomically in
//! `<state_root>/.state/bones-say.json` (mode `0o600`, no symlink follow, fail-closed on corrupt file).
//! Not for marks inside a person's conversation.

use crate::clock::{add_instant, hold};
use fleetd_infra::filecache::{meta_stamp, FileStamp};
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Persisted episode state file under `<state_root>/.state/`.
pub const SAY_FILE: &str = "bones-say.json";
/// Growth factor a measured leg must reach to count as worse (lifted from `stack_pass/wake.rs`).
pub const WORSE_X: f64 = 1.5;
/// Default notice number that first escalates one step up ("one up from the third").
pub const ESCALATE_AFTER: usize = 3;
/// Read bound on `bones-say.json` (fail-closed on runaway or corrupt state).
const SAY_MAX_BYTES: u64 = 4 << 20;
const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(5);
const DEFAULT_LOCK_POLL: Duration = Duration::from_millis(10);

/// Persisted state of one active `(kind, about)` episode.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    /// First instant this `(kind, about)` stood active (epoch seconds).
    pub onset: f64,
    /// Number of notices delivered in this episode.
    pub sent: u64,
    /// Instant of the last delivered notice (epoch seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sent: Option<f64>,
    /// First instant `still.active` read `false` while waiting out `clear_after_s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_since: Option<f64>,
    /// Measured legs/values at the last delivered notice (`""` for a single scalar).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub named: BTreeMap<String, f64>,
    /// Escalated recipients above `to` told in this episode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub told_up: Vec<String>,
}

/// Condition, cadence, severity, and escalation parameters handed to `say(kind, about, to, text, still)`.
#[derive(Clone, Debug)]
pub struct Still {
    /// Whether the condition still holds right now. `false` moves toward ending the episode.
    pub active: bool,
    /// Current clock instant (epoch seconds).
    pub now: f64,
    /// Seconds the condition must stand continuously before notice #1 (default `0.0`).
    pub onset_delay_s: f64,
    /// Repeat interval in seconds while active (`None` = once per episode unless worse).
    pub repeat_after_s: Option<f64>,
    /// Seconds `active` must stay `false` before the episode is over (default `0.0`).
    pub clear_after_s: f64,
    /// Current severity readings by leg/item name (`""` for a scalar).
    pub measured: BTreeMap<String, f64>,
    /// Multiple a measured leg must grow by to count as worse (default [`WORSE_X`] = 1.5).
    pub worse_x: f64,
    /// 1-indexed notice number that first escalates above `to` (default `Some(3)`). `None` keeps all notices on `to`.
    pub escalate_after: Option<usize>,
    /// Escalation recipients above `to`, in order.
    pub up: Vec<String>,
    /// When `true`, stop after telling each target in `up` once (or after `escalate_after - 1` sends if `up` is empty).
    /// When `false` (default, as in `stack_pass/wake.rs`), cycle over `[to; escalate_after - 1] + up`.
    pub stop_after_up: bool,
    /// Optional replacement body when escalated above `to`; `None` sends `text`.
    pub escalated_text: Option<String>,
}

impl Still {
    /// Active condition, said once per episode (and again if worse or cleared).
    pub fn once(now: f64) -> Self {
        Self {
            active: true,
            now,
            onset_delay_s: 0.0,
            repeat_after_s: None,
            clear_after_s: 0.0,
            measured: BTreeMap::new(),
            worse_x: WORSE_X,
            escalate_after: Some(ESCALATE_AFTER),
            up: Vec::new(),
            stop_after_up: false,
            escalated_text: None,
        }
    }

    /// Clear condition: ends the episode immediately (`clear_after_s = 0.0`).
    pub fn clear(now: f64) -> Self {
        Self { active: false, ..Self::once(now) }
    }

    pub fn onset_delay(mut self, secs: f64) -> Self {
        self.onset_delay_s = secs.max(0.0);
        self
    }

    pub fn repeat_after(mut self, secs: f64) -> Self {
        self.repeat_after_s = (secs.is_finite() && secs > 0.0).then_some(secs);
        self
    }

    pub fn escalate_after(mut self, notice: Option<usize>) -> Self {
        self.escalate_after = notice.filter(|&n| n >= 1);
        self
    }

    pub fn up(mut self, recipients: Vec<String>) -> Self {
        self.up = recipients;
        self
    }

    pub fn stop_after_up(mut self, stop: bool) -> Self {
        self.stop_after_up = stop;
        self
    }

    pub fn escalated_text(mut self, text: impl Into<String>) -> Self {
        self.escalated_text = Some(text.into());
        self
    }
}

/// Payload handed to the delivery closure when `say` decides a notice is due.
#[derive(Clone, Debug)]
pub struct Delivery<'a> {
    pub kind: &'a str,
    pub about: &'a str,
    pub to: &'a str,
    pub text: &'a str,
    pub key: String,
    pub notice: u64,
    pub escalated: bool,
    pub worse: bool,
    pub onset: f64,
}

/// One due item inside [`SayBook::say_group`].
#[derive(Clone, Debug)]
pub struct GroupDue {
    pub about: String,
    pub notice: u64,
    pub escalated: bool,
    pub worse: bool,
    pub onset: f64,
}

/// Result of one `say(kind, about, to, text, still)` call.
#[derive(Clone, Debug, PartialEq)]
pub enum SayOutcome {
    Sent { to: String, notice: u64, escalated: bool, worse: bool },
    Waiting { due: f64 },
    Quiet { next_due: Option<f64> },
    Stopped { sent: u64 },
    HoldingClear { until: f64 },
    Clear { over: bool },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SayDoc {
    v: u8,
    #[serde(default)]
    episodes: BTreeMap<String, BTreeMap<String, Episode>>,
}

impl Default for SayDoc {
    fn default() -> Self {
        Self { v: 1, episodes: BTreeMap::new() }
    }
}

#[derive(Default)]
struct SayCache {
    stamp: Option<(FileStamp, bool)>,
    doc: SayDoc,
}

struct SayInner {
    path: PathBuf,
    lock_wait: (Duration, Duration),
    cache: Mutex<SayCache>,
}

/// Shared, persisted episode ledger backing `say(kind, about, to, text, still)`.
#[derive(Clone)]
pub struct SayBook(Arc<SayInner>);

impl std::fmt::Debug for SayBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SayBook").field("path", &self.0.path).finish()
    }
}

enum Decision {
    Send { to: String, notice: u64, escalated: bool, worse: bool, onset: f64 },
    Waiting { due: f64 },
    Quiet { next_due: Option<f64> },
    Stopped { sent: u64 },
}

fn norm_seat(s: &str) -> String {
    s.trim().trim_start_matches('@').to_ascii_lowercase()
}

fn is_worse(ep: &Episode, still: &Still) -> bool {
    if ep.sent == 0 || still.measured.is_empty() {
        return false;
    }
    let mult = if still.worse_x.is_finite() && still.worse_x > 1.0 { still.worse_x } else { WORSE_X };
    still.measured.iter().any(|(leg, &now_val)| match ep.named.get(leg) {
        None => !ep.named.is_empty(),
        Some(&was) => was > 0.0 && now_val.is_finite() && now_val >= was * mult,
    })
}

/// Resolve `(recipient, escalated)` for 1-indexed `notice` under `still`'s escalation law.
/// Returns `None` when `stop_after_up` is on and every escalation target has already been told.
fn target_for(to: &str, notice: u64, still: &Still) -> Option<(String, bool)> {
    let Some(escalate_at) = still.escalate_after.filter(|&k| k >= 1) else {
        return Some((to.to_owned(), false));
    };
    let primary = escalate_at.saturating_sub(1);
    if (notice as usize) <= primary {
        return Some((to.to_owned(), false));
    }
    let mut seen = BTreeSet::from([norm_seat(to), String::new()]);
    let up: Vec<String> = still
        .up
        .iter()
        .filter(|s| seen.insert(norm_seat(s)))
        .cloned()
        .collect();
    if still.stop_after_up {
        let up_idx = (notice as usize).saturating_sub(escalate_at);
        return up.get(up_idx).map(|s| (s.clone(), true));
    }
    if up.is_empty() {
        return Some((to.to_owned(), false));
    }
    let mut round = vec![to.to_owned(); primary];
    round.extend(up);
    let idx = ((notice - 1) as usize) % round.len();
    Some((round[idx].clone(), idx >= primary))
}

fn evaluate(ep: &Episode, to: &str, still: &Still) -> Decision {
    let notice = ep.sent.saturating_add(1);
    let Some((recipient, escalated)) = target_for(to, notice, still) else {
        return Decision::Stopped { sent: ep.sent };
    };
    if ep.sent == 0 {
        let due = ep.onset + still.onset_delay_s.max(0.0);
        if still.now < due {
            return Decision::Waiting { due };
        }
        return Decision::Send { to: recipient, notice, escalated, worse: false, onset: ep.onset };
    }
    let worse = is_worse(ep, still);
    if worse {
        return Decision::Send { to: recipient, notice, escalated, worse: true, onset: ep.onset };
    }
    if let Some(repeat_s) = still.repeat_after_s.filter(|s| s.is_finite() && *s > 0.0) {
        let due = ep.last_sent.unwrap_or(ep.onset) + repeat_s;
        if still.now < due {
            return Decision::Quiet { next_due: Some(due) };
        }
        return Decision::Send { to: recipient, notice, escalated, worse: false, onset: ep.onset };
    }
    Decision::Quiet { next_due: None }
}

fn apply_sent(ep: &mut Episode, recipient: &str, notice: u64, escalated: bool, still: &Still) {
    ep.sent = notice;
    ep.last_sent = Some(still.now);
    ep.clear_since = None;
    for (leg, &val) in &still.measured {
        if val.is_finite() {
            ep.named.insert(leg.clone(), val);
        }
    }
    if escalated && !ep.told_up.iter().any(|s| s.eq_ignore_ascii_case(recipient)) {
        ep.told_up.push(recipient.to_owned());
    }
}

fn apply_clear(doc: &mut SayDoc, kind: &str, about: &str, now: f64, clear_after_s: f64) -> (SayOutcome, bool) {
    let Some(by_kind) = doc.episodes.get_mut(kind) else {
        return (SayOutcome::Clear { over: false }, false);
    };
    let Some(ep) = by_kind.get_mut(about) else {
        return (SayOutcome::Clear { over: false }, false);
    };
    if clear_after_s <= 0.0 {
        by_kind.remove(about);
        return (SayOutcome::Clear { over: true }, true);
    }
    let mut dirty = false;
    let since = match ep.clear_since {
        Some(t) => t,
        None => {
            ep.clear_since = Some(now);
            dirty = true;
            now
        }
    };
    if now - since >= clear_after_s {
        by_kind.remove(about);
        return (SayOutcome::Clear { over: true }, true);
    }
    (SayOutcome::HoldingClear { until: since + clear_after_s }, dirty)
}

/// Error prefix from fleetd-chat `KeyReused`: the row for this delivery key already stands.
pub const REUSED: &str = "operation key reused with different payload";

fn is_reused_err(why: &str) -> bool {
    why.starts_with(REUSED)
}

impl SayBook {
    /// Open the shared `say` ledger under `<state_root>/.state/bones-say.json`.
    pub fn open(state_root: &Path) -> Self {
        Self::at_file(state_root.join(".state").join(SAY_FILE), (DEFAULT_LOCK_WAIT, DEFAULT_LOCK_POLL))
    }

    /// Open a `say` ledger at an explicit file path with the caller's lock wait/poll budget.
    pub fn at_file(path: PathBuf, lock_wait: (Duration, Duration)) -> Self {
        Self(Arc::new(SayInner { path, lock_wait, cache: Mutex::new(SayCache::default()) }))
    }

    fn lock_file(&self) -> Result<LockGuard, String> {
        if let Some(parent) = self.0.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("bones-say dir: {e}"))?;
        }
        let mut lock = self.0.path.as_os_str().to_os_string();
        lock.push(".lock");
        let (wait, poll) = self.0.lock_wait;
        LockGuard::exclusive_until(&PathBuf::from(lock), add_instant(Instant::now(), wait), poll)
            .map_err(|e| format!("bones-say lock unavailable: {e}"))
    }

    fn load_into(&self, cache: &mut SayCache) -> Result<(), String> {
        let meta = match std::fs::symlink_metadata(&self.0.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                cache.stamp = None;
                cache.doc = SayDoc::default();
                return Ok(());
            }
            Err(e) => return Err(format!("bones-say state unreadable: {e}")),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("bones-say state unreadable: not a regular file".into());
        }
        let (stamp, settled) = meta_stamp(&meta);
        if settled && cache.stamp == Some((stamp, true)) {
            return Ok(());
        }
        let (bytes, _) = read_no_follow(&self.0.path, SAY_MAX_BYTES, false)
            .map_err(|e| format!("bones-say state unreadable: {e}"))?;
        let doc: SayDoc = serde_json::from_slice(&bytes)
            .map_err(|e| format!("bones-say state corrupt: {e}"))?;
        if doc.v != 1 {
            return Err(format!("bones-say state corrupt: unsupported version {}", doc.v));
        }
        cache.doc = doc;
        cache.stamp = Some((stamp, settled));
        Ok(())
    }

    fn save_from(&self, cache: &mut SayCache) -> Result<(), String> {
        cache.doc.episodes.retain(|_, m| !m.is_empty());
        let bytes = serde_json::to_vec(&cache.doc).map_err(|e| format!("bones-say encode: {e}"))?;
        if let Some(parent) = self.0.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("bones-say dir: {e}"))?;
        }
        replace_atomic(&self.0.path, &bytes, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("bones-say write: {e}"))?;
        cache.stamp = std::fs::symlink_metadata(&self.0.path).ok().map(|m| meta_stamp(&m));
        Ok(())
    }

    /// Evaluate and deliver one notice under `(kind, about)` — key is ALWAYS `(kind, about)`, never `text`.
    pub fn say(
        &self,
        kind: &str,
        about: &str,
        to: &str,
        text: &str,
        still: &Still,
        mut deliver: impl FnMut(&Delivery<'_>) -> Result<(), String>,
    ) -> Result<SayOutcome, String> {
        {
            let mut cache = hold(&self.0.cache);
            self.load_into(&mut cache)?;
            if !still.active {
                if cache.doc.episodes.get(kind).is_none_or(|m| !m.contains_key(about)) {
                    return Ok(SayOutcome::Clear { over: false });
                }
            } else if let Some(ep) = cache.doc.episodes.get(kind).and_then(|m| m.get(about)) {
                if ep.clear_since.is_none() {
                    match evaluate(ep, to, still) {
                        Decision::Waiting { due } => return Ok(SayOutcome::Waiting { due }),
                        Decision::Quiet { next_due } => return Ok(SayOutcome::Quiet { next_due }),
                        Decision::Stopped { sent } => return Ok(SayOutcome::Stopped { sent }),
                        Decision::Send { .. } => {}
                    }
                }
            }
        }
        let _guard = self.lock_file()?;
        let mut cache = hold(&self.0.cache);
        self.load_into(&mut cache)?;
        if !still.active {
            let (outcome, dirty) = apply_clear(&mut cache.doc, kind, about, still.now, still.clear_after_s);
            if dirty {
                self.save_from(&mut cache)?;
            }
            return Ok(outcome);
        }
        let mut dirty = false;
        let ep_snapshot = {
            let by_kind = cache.doc.episodes.entry(kind.to_owned()).or_default();
            let ep = by_kind.entry(about.to_owned()).or_insert_with(|| {
                dirty = true;
                Episode { onset: still.now, ..Episode::default() }
            });
            if ep.clear_since.take().is_some() {
                dirty = true;
            }
            ep.clone()
        };
        match evaluate(&ep_snapshot, to, still) {
            Decision::Waiting { due } => {
                if dirty {
                    self.save_from(&mut cache)?;
                }
                Ok(SayOutcome::Waiting { due })
            }
            Decision::Quiet { next_due } => {
                if dirty {
                    self.save_from(&mut cache)?;
                }
                Ok(SayOutcome::Quiet { next_due })
            }
            Decision::Stopped { sent } => {
                if dirty {
                    self.save_from(&mut cache)?;
                }
                Ok(SayOutcome::Stopped { sent })
            }
            Decision::Send { to: recipient, notice, escalated, worse, onset } => {
                let body = if escalated {
                    still.escalated_text.as_deref().unwrap_or(text)
                } else {
                    text
                };
                let delivery = Delivery {
                    kind,
                    about,
                    to: &recipient,
                    text: body,
                    key: format!("bones/say/{kind}/{about}/{notice}"),
                    notice,
                    escalated,
                    worse,
                    onset,
                };
                match deliver(&delivery) {
                    Ok(()) => {}
                    Err(why) if is_reused_err(&why) => {}
                    Err(why) => {
                        if dirty {
                            let _ = self.save_from(&mut cache);
                        }
                        return Err(why);
                    }
                }
                if let Some(ep) = cache.doc.episodes.get_mut(kind).and_then(|m| m.get_mut(about)) {
                    apply_sent(ep, &recipient, notice, escalated, still);
                }
                self.save_from(&mut cache)?;
                Ok(SayOutcome::Sent { to: recipient, notice, escalated, worse })
            }
        }
    }

    /// Evaluate a batch of `(about, still)` items under `kind` using the exact same episode law,
    /// sending ONE formatted notice per resolved recipient group and committing marks only on delivery success.
    pub fn say_group<F, D>(
        &self,
        kind: &str,
        items: Vec<(String, Still)>,
        to: &str,
        mut format: F,
        mut deliver: D,
    ) -> Result<usize, String>
    where
        F: FnMut(&str, &[GroupDue]) -> Option<String>,
        D: FnMut(&str, &str) -> Result<(), String>,
    {
        if items.is_empty() {
            return Ok(0);
        }
        {
            let mut cache = hold(&self.0.cache);
            self.load_into(&mut cache)?;
            let by_kind = cache.doc.episodes.get(kind);
            let needs_work = items.iter().any(|(about, still)| match by_kind.and_then(|m| m.get(about)) {
                None => still.active,
                Some(ep) => !still.active || ep.clear_since.is_some() || matches!(evaluate(ep, to, still), Decision::Send { .. }),
            });
            if !needs_work {
                return Ok(0);
            }
        }
        let _guard = self.lock_file()?;
        let mut cache = hold(&self.0.cache);
        self.load_into(&mut cache)?;

        let mut dirty = false;
        let mut by_recipient: BTreeMap<String, Vec<(GroupDue, Still)>> = BTreeMap::new();
        for (about, still) in items {
            if !still.active {
                let (_, changed) = apply_clear(&mut cache.doc, kind, &about, still.now, still.clear_after_s);
                dirty |= changed;
                continue;
            }
            let ep_snapshot = {
                let by_kind = cache.doc.episodes.entry(kind.to_owned()).or_default();
                let ep = by_kind.entry(about.clone()).or_insert_with(|| {
                    dirty = true;
                    Episode { onset: still.now, ..Episode::default() }
                });
                if ep.clear_since.take().is_some() {
                    dirty = true;
                }
                ep.clone()
            };
            if let Decision::Send { to: recipient, notice, escalated, worse, onset } = evaluate(&ep_snapshot, to, &still) {
                by_recipient.entry(recipient).or_default().push((
                    GroupDue { about, notice, escalated, worse, onset },
                    still,
                ));
            }
        }

        let mut sent_items = 0usize;
        let mut first_err: Option<String> = None;
        for (recipient, group) in by_recipient {
            let due_list: Vec<GroupDue> = group.iter().map(|(d, _)| d.clone()).collect();
            let Some(body) = format(&recipient, &due_list) else { continue };
            match deliver(&recipient, &body) {
                Ok(()) => {}
                Err(why) if is_reused_err(&why) => {}
                Err(why) => {
                    if first_err.is_none() {
                        first_err = Some(why);
                    }
                    continue;
                }
            }
            for (due, still) in &group {
                if let Some(ep) = cache.doc.episodes.get_mut(kind).and_then(|m| m.get_mut(&due.about)) {
                    apply_sent(ep, &recipient, due.notice, due.escalated, still);
                    sent_items += 1;
                    dirty = true;
                }
            }
        }
        if dirty {
            self.save_from(&mut cache)?;
        }
        match first_err {
            Some(why) => Err(why),
            None => Ok(sent_items),
        }
    }

    /// Apply `clear_after_s` to every active `about` under `kind` not present in `standing`.
    pub fn reconcile_missing(
        &self,
        kind: &str,
        standing: &BTreeSet<String>,
        now: f64,
        clear_after_s: f64,
    ) -> Result<usize, String> {
        {
            let mut cache = hold(&self.0.cache);
            self.load_into(&mut cache)?;
            let any_missing = cache
                .doc
                .episodes
                .get(kind)
                .is_some_and(|m| m.keys().any(|about| !standing.contains(about)));
            if !any_missing {
                return Ok(0);
            }
        }
        let _guard = self.lock_file()?;
        let mut cache = hold(&self.0.cache);
        self.load_into(&mut cache)?;
        let missing: Vec<String> = cache
            .doc
            .episodes
            .get(kind)
            .map(|m| m.keys().filter(|about| !standing.contains(*about)).cloned().collect())
            .unwrap_or_default();
        let mut dirty = false;
        let mut cleared = 0usize;
        for about in missing {
            let (out, changed) = apply_clear(&mut cache.doc, kind, &about, now, clear_after_s);
            dirty |= changed;
            if matches!(out, SayOutcome::Clear { over: true }) {
                cleared += 1;
            }
        }
        if dirty {
            self.save_from(&mut cache)?;
        }
        Ok(cleared)
    }

    /// Immediately clear every active `about` under `kind` starting with `prefix` (except `except`, if set).
    pub fn clear_prefix(&self, kind: &str, prefix: &str, except: Option<&str>, now: f64) -> Result<usize, String> {
        {
            let mut cache = hold(&self.0.cache);
            self.load_into(&mut cache)?;
            let any = cache
                .doc
                .episodes
                .get(kind)
                .is_some_and(|m| m.keys().any(|a| a.starts_with(prefix) && except != Some(a.as_str())));
            if !any {
                return Ok(0);
            }
        }
        let _guard = self.lock_file()?;
        let mut cache = hold(&self.0.cache);
        self.load_into(&mut cache)?;
        let victims: Vec<String> = cache
            .doc
            .episodes
            .get(kind)
            .map(|m| {
                m.keys()
                    .filter(|a| a.starts_with(prefix) && except != Some(a.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let mut dirty = false;
        let mut cleared = 0usize;
        for about in victims {
            let (out, changed) = apply_clear(&mut cache.doc, kind, &about, now, 0.0);
            dirty |= changed;
            if matches!(out, SayOutcome::Clear { over: true }) {
                cleared += 1;
            }
        }
        if dirty {
            self.save_from(&mut cache)?;
        }
        Ok(cleared)
    }

    /// Read the active episode for `(kind, about)`, if any.
    pub fn episode(&self, kind: &str, about: &str) -> Option<Episode> {
        let mut cache = hold(&self.0.cache);
        self.load_into(&mut cache).ok()?;
        cache.doc.episodes.get(kind)?.get(about).cloned()
    }

    /// List currently active `about` keys under `kind`.
    pub fn active_abouts(&self, kind: &str) -> Vec<String> {
        let mut cache = hold(&self.0.cache);
        if self.load_into(&mut cache).is_err() {
            return Vec::new();
        }
        cache
            .doc
            .episodes
            .get(kind)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Heap census reading for `Kernel::census`.
    pub fn census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new("bones.kernel.say", "say.rs:SayBook", "active say episodes").read(
            &self.0.cache,
            |r, c| {
                let entries: usize = c.doc.episodes.values().map(BTreeMap::len).sum();
                let bytes: usize = c
                    .doc
                    .episodes
                    .iter()
                    .map(|(k, m)| {
                        k.capacity()
                            + m.iter()
                                .map(|(a, ep)| {
                                    a.capacity()
                                        + std::mem::size_of::<Episode>()
                                        + ep.named.keys().map(String::capacity).sum::<usize>()
                                        + ep.told_up.iter().map(String::capacity).sum::<usize>()
                                })
                                .sum::<usize>()
                    })
                    .sum();
                r.entries(entries).bytes(bytes as u64)
            },
        )
    }
}
