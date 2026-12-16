//! Self-healing's subscriptions and remedies (gen3 fleetd/bones/heal.py `mount`, `unmeasured_record`, `plan`/`proposal`,
//! `pointers`): `unearned` opens unearned-check/<item> on the lead seat per unearned row (at most `heal.max_open`) and
//! posts its evidence and act, `heal-post` posts the lead once more at its breach; `drift-bar` opens drift-bar/<test>@<window>
//! for a test past `heal.drift_bar.fires` and `drift-bar-page` pages it; `unmeasured-record` keeps the not-measurable
//! backlog on disk. Each runs when the labels or inject tail folds, as gen3's subscriptions run on its projection's fold.
//!
//! The presence reader, the keeper's judge logs and the land ledger resolve the measured checkout, which only duty 4
//! names: `timer:kernel:deferred:heal` (heal/sources.rs) mounts them on the clock's first pass once `bind_measured`
//! lands, and the projection reads presence through its fold's state. Not here: the `episodes` and `sessions`
//! projections and the trunk keeper's escalation seat — a drift-bar owner falls back to the lead, as gen3 reads it
//! with neither bound, and no proposal names a session. The store door is the caller's (`Door`); with none bound a
//! rule's proposal asks the lead to read it.

use super::sources::{self, Look};
use super::{bar_owner, bar_window, describe, g, head, hm, judge, over_bar, BarOwner, Fold, HealSettings, Row, BAR, HOUR, PREFIX, UNMEASURED_FILE};
use crate::bnw::Tell;
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{secs, Answer, Breach, Obligation, State};
use crate::tails::py_str;
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The seat the obligations are on when `heal.lead_seat` is empty.
pub type Lead = Arc<dyn Fn() -> Option<String> + Send + Sync>;

type Entries = BTreeMap<String, Value>;
type Dry = Box<dyn Fn(&[String]) -> Result<(), String> + Send + Sync>;

/// The store as a proposal reads it: `entries` the live entries by id (None: no store here), `dry` the door's own dry
/// check of a verb's argv (heal never re-implements a verb's rules: it asks the verb).
pub struct Door {
    pub entries: Box<dyn Fn() -> Option<Entries> + Send + Sync>,
    pub dry: Dry,
}

/// gen3 `SETTLE`: what measurement ends a not-measurable entry.
const SETTLE: &str = "a MEASURED `helped` or `ignored` label from calibrate (a `how: MEASURED` row for this rule), or a demotion; a rule that changes behaviour rather than text can only ever draw INFERRED labels, so the blind rows are the whisper rules whose effect calibrate cannot observe: an `act-did-not-name-the-rule` is a non-observation, never a verdict";
const RECORD_DOC: &str = "rules the heal classifier cannot see (unmeasured(), never unearned()): a suspension of judgement, NOT a conviction. An entry leaves when the rule is measured, demoted, gone from the code, or its fires age out.";
/// The jobs whose folds move the heal projection, plus presence's re-read event: the subscriptions re-evaluate when
/// any of them changes (gen3's kernel marks them dirty on each source's fold and on `presence._publish`).
const TAILS: [&str; 4] = [
    "timer:kernel:tail:labels",
    "timer:kernel:tail:inject",
    "timer:kernel:tail:land-cost",
    "timer:kernel:source:keeper-logs",
];
/// Upper bound on `Heal::posted` entries retained across discharged obligations.
const MAX_POSTED: usize = 256;
const RECORD_MAX_BYTES: u64 = 4 << 20;

fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

fn add_system_time(base: std::time::SystemTime, dur: Duration) -> std::time::SystemTime {
    base.checked_add(dur)
        .or_else(|| base.checked_add(Duration::from_secs(86_400 * 365)))
        .unwrap_or(base)
}

fn tails() -> Vec<Input> {
    TAILS.iter()
        .map(|t| Input::Job((*t).into()))
        .chain(std::iter::once(Input::Event("heal.presence".into())))
        .collect()
}

/// Python's `%s` of a seat that may be None.
fn said(seat: &Option<String>) -> &str {
    seat.as_deref().unwrap_or("None")
}

struct Heal {
    fold: Fold,
    s: HealSettings,
    lead: Lead,
    tell: Tell,
    door: Door,
    opener: Opener,
    /// Each unearned-check this mount opened: the seat it is on now and its text (gen3 keeps them in `ob.args`).
    posted: Mutex<BTreeMap<String, (Option<String>, String)>>,
    record: PathBuf,
}

impl Heal {
    fn lead_seat(&self) -> Option<String> {
        Some(self.s.lead_seat.clone()).filter(|s| !s.is_empty()).or_else(|| (self.lead)().filter(|s| !s.is_empty()))
    }

    fn deliver(&self, seat: Option<&str>, text: &str, key: &str) -> Result<(), String> {
        seat.map_or(Err("no seat or no delivery bound".into()), |seat| (self.tell)(seat, text, key))
    }

    fn unearned(&self, now: f64) -> Vec<Row> {
        judge(&hold(&self.fold), now, &self.s).0
    }

    fn blind(&self, now: f64) -> Vec<Row> {
        judge(&hold(&self.fold), now, &self.s).1
    }

    /// gen3 `presence.generation` riding the edge-triggered keys: a re-read that moves a row in or out re-fires.
    fn generation(&self) -> u64 {
        hold(&self.fold).presence.as_ref().map_or(0, |p| p.generation())
    }

    /// gen3 `record_crossing`: the blind rows' items, fires and starts; `clear` while a record is on disk and none is blind.
    fn record_key(&self, now: f64) -> Option<String> {
        let mut rows = self.blind(now);
        rows.sort_by(|a, b| a.item.cmp(&b.item));
        if !rows.is_empty() {
            let key = rows.iter().map(|r| format!("{}:{}:{:?}", r.item, r.fires, r.since)).collect::<Vec<_>>().join("|");
            return Some(format!("{key}|g{}", self.generation()));
        }
        self.record.exists().then(|| format!("clear|g{}", self.generation()))
    }

    /// gen3 `unmeasured_record` + `record_fire`: one entry per blind rule, `first_seen` its counted record's start or a v2
    /// record's earlier stamp; written whole when it changed. No obligation: a suspension is not a conviction.
    fn record_fire(&self, now: f64) -> Result<(), String> {
        let held = fleetd_infra::fs::read_no_follow(&self.record, RECORD_MAX_BYTES, false)
            .ok()
            .and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok());
        let trusted = held.as_ref().filter(|h| h.get("v").and_then(Value::as_f64) == Some(2.0));
        let before = trusted.and_then(|h| h.get("rows")).and_then(Value::as_object);
        let mut out = Map::new();
        for row in self.blind(now) {
            let carried = before.and_then(|b| b.get(&row.item)).and_then(|o| o.get("first_seen")).and_then(Value::as_f64);
            let first = [carried, row.since].into_iter().flatten().min_by(f64::total_cmp).unwrap_or(now);
            let entry = json!({"item": row.item, "kind": row.kind, "forces": row.forces, "fires": row.fires, "helped": row.helped,
                               "harm": row.harm, "unmeasured": row.unmeasured, "first_seen": first, "settle": SETTLE});
            out.insert(row.item, entry);
        }
        let doc = json!({"v": 2, "doc": RECORD_DOC, "rows": out});
        if held.as_ref() == Some(&doc) {
            return Ok(());
        }
        let fail = |e: String| format!("{}: {e}", self.record.display());
        let bytes = fleetd_infra::json::encode(&doc).map_err(|e| fail(e.to_string()))?;
        if let Some(dir) = self.record.parent() {
            std::fs::create_dir_all(dir).map_err(|e| fail(e.to_string()))?;
        }
        fleetd_infra::fs::replace_atomic(&self.record, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o644 })
            .map_err(|e| fail(e.to_string()))
    }

    /// gen3 `crossing`: the open-able rows' items and the seat they go to.
    fn unearned_key(&self, now: f64) -> Option<String> {
        let rows = self.unearned(now);
        let items: Vec<&str> = rows.iter().take(self.s.max_open).map(|r| r.item.as_str()).collect();
        (!items.is_empty()).then(|| format!("{}\n{}", items.join("|"), said(&self.lead_seat())))
    }

    /// gen3 `fire`: open each row's obligation once and post it; an open one whose seat changed moves to the new lead.
    fn unearned_fire(&self, at: std::time::SystemTime) -> Result<(), String> {
        let (now, seat) = (secs(at), self.lead_seat());
        let entries = (self.door.entries)();
        let mut failed = Vec::new();
        for row in self.unearned(now).into_iter().take(self.s.max_open) {
            let oid = format!("{PREFIX}{}", row.item);
            if let Some(ob) = self.opener.held(&oid) {
                let mut posted = hold(&self.posted);
                let (was, text) = posted.get(&oid).cloned().unwrap_or_default();
                if ob.state == State::Open && seat != was {
                    self.opener.reown(&oid, seat.as_deref().unwrap_or("unowned"));
                    posted.insert(oid.clone(), (seat.clone(), text.clone()));
                    let post = format!("[ACT] @{} self-healing: {text}. Obligation {oid}; fleet q heal", said(&seat));
                    let _ = self.deliver(seat.as_deref(), &post, &format!("heal/{oid}/{}", said(&seat)));
                }
                continue;
            }
            let prop = proposal(&row, entries.as_ref(), &self.door);
            let text = format!("{}. {prop}.{}", describe(&row), pointers(&row));
            // The query line is the evidence AND the act: when the evidence alone fills the 300-char why, the act is kept.
            let why = if text.chars().count() <= 300 { text.clone() } else { head(&prop, 300) };
            let (fold, s, item) = (Arc::clone(&self.fold), self.s.clone(), row.item.clone());
            let ob = Obligation {
                id: oid.clone(),
                owner: seat.clone().unwrap_or_else(|| "unowned".into()),
                deadline: add_system_time(at, safe_duration_secs(self.s.answer_hours * HOUR)),
                remedy: "heal-post".into(),
                args: json!({"seat": seat, "text": text}),
                why,
                keep_breached: false,
                revisable: None,
                inputs: tails(),
                discharge: Box::new(move |at| {
                    // gen3 `still`: the row still unearned keeps it open; PENDING keeps it open on a guess never;
                    // `gone` discharges it as earned out, anything else as no longer unearned.
                    if judge(&hold(&fold), secs(at), &s).0.iter().any(|r| r.item == item) {
                        return Ok(None);
                    }
                    // Read presence off the fold at discharge time: `timer:kernel:deferred:heal` binds it after
                    // obligations may already be open (gen3's `still` reads the live `presence` object the same way).
                    let presence = hold(&fold).presence.clone();
                    let Some(presence) = &presence else {
                        return Ok(Some(format!("{item} no longer reads unearned (a real catch, a demotion, a narrowing, or its fires aged out)")));
                    };
                    match presence.look(&item, None) {
                        Look::Pending => Ok(None),
                        Look::Gone(why) => Ok(Some(format!("{item} earned out: it is gone from the code that runs ({why})"))),
                        _ => Ok(Some(format!("{item} no longer reads unearned (a real catch, a demotion, a narrowing, or its fires aged out)"))),
                    }
                }),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{oid}: {e}"));
                continue;
            }
            {
                let mut posted = hold(&self.posted);
                posted.retain(|id, _| self.opener.held(id).is_some());
                while posted.len() >= MAX_POSTED {
                    let _ = posted.pop_first();
                }
                posted.insert(oid.clone(), (seat.clone(), text.clone()));
            }
            let post = format!("[ACT] @{} self-healing: {text}. Obligation {oid}; fleet q heal", said(&seat));
            let _ = self.deliver(seat.as_deref(), &post, &format!("heal/{oid}"));
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }

    fn bar_key(&self, now: f64) -> Option<String> {
        let (rows, _) = over_bar(&hold(&self.fold), now, &self.s);
        let start = bar_window(now, self.s.drift_bar_window_days).0 as i64;
        let key = rows.iter().map(|r| format!("{}@{start}", r.item)).collect::<Vec<_>>().join("|");
        // gen3's bar_crossing key carries presence.generation: an owner not yet read holds its row back a pass, and a
        // re-read that moves it re-fires (the obligation id is per test per window, so a re-fire opens nothing twice).
        (!key.is_empty()).then(|| format!("{key}|g{}", self.generation()))
    }

    /// gen3 `bar_fire`: one obligation per test per window, due at once; its breach is the page. The owner is the
    /// test's declared seat (presence), else the lead; PENDING holds the row back a pass, never a guess.
    fn bar_fire(&self, at: std::time::SystemTime) -> Result<(), String> {
        let now = secs(at);
        let presence = hold(&self.fold).presence.clone();
        let (rows, end) = over_bar(&hold(&self.fold), now, &self.s);
        let start = bar_window(now, self.s.drift_bar_window_days).0 as i64;
        let mut failed = Vec::new();
        for row in rows {
            let oid = format!("{BAR}{}@{start}", row.item);
            if self.opener.held(&oid).is_some() {
                continue;
            }
            // gen3 `bar_owner`: declared owner, else (no episodes projection in gen5) the lead.
            let (owner, why_owner) = match bar_owner(&row.item, presence.as_deref()) {
                BarOwner::Pending => continue, // its file is not read at the running commit yet: page the right seat next pass
                BarOwner::Seat { seat, why } => (Some(seat), why),
                BarOwner::None => (None, None),
            };
            let seat = owner.or_else(|| self.lead_seat());
            let owner_said = match &seat {
                Some(s) => format!("@{s}"),
                None => "unowned".into(),
            };
            let why_said = why_owner.map_or(String::new(), |w| format!(" ({w})"));
            let text = format!(
                "{} red on drift {} times in the {}d window to {} (heal.drift_bar.fires {}); owner {}{}. A drift red is a test \
                 that went red and was fixed by editing only tests or manifests, so the fix changed no product code: fix the \
                 stem or the test, or say why it stays. fleet q heal",
                row.item,
                row.drift,
                g(self.s.drift_bar_window_days),
                hm(Some(end)),
                self.s.drift_bar_fires,
                owner_said,
                why_said
            );
            let (fold, item) = (Arc::clone(&self.fold), row.item.clone());
            let ob = Obligation {
                id: oid.clone(),
                owner: seat.clone().unwrap_or_else(|| "unowned".into()),
                deadline: at,
                remedy: "drift-bar-page".into(),
                args: json!({"seat": seat, "item": row.item, "drift": row.drift, "window_end": end, "text": text}),
                why: head(&text, 300),
                keep_breached: false,
                revisable: None,
                inputs: Vec::new(),
                discharge: Box::new(move |at| {
                    // gen3 `still`: the window closing discharges; PENDING keeps it open; `gone` earns it out.
                    if secs(at) >= end {
                        return Ok(Some(format!("the drift-bar window closed at {}", hm(Some(end)))));
                    }
                    let presence = hold(&fold).presence.clone();
                    let Some(presence) = &presence else { return Ok(None) };
                    match presence.look(&item, None) {
                        Look::Pending => Ok(None),
                        Look::Gone(why) => Ok(Some(format!("{item} earned out: it is gone from the code that runs ({why})"))),
                        _ => Ok(None),
                    }
                }),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{oid}: {e}"));
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }
}

#[derive(Clone, Copy)]
enum Which {
    Record,
    Unearned,
    Bar,
}

/// One subscription: fired once per new key, never on a pass whose key did not move (gen3 kernel `_evaluate`).
struct Sub {
    heal: Arc<Heal>,
    which: Which,
    key: Option<String>,
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let key = match self.which {
            Which::Record => self.heal.record_key(now),
            Which::Unearned => self.heal.unearned_key(now),
            Which::Bar => self.heal.bar_key(now),
        };
        if key.is_none() || key == self.key {
            self.key = key;
            return Outcome::Unchanged;
        }
        self.key = key;
        let fired = match self.which {
            Which::Record => self.heal.record_fire(now),
            Which::Unearned => self.heal.unearned_fire(ctx.now),
            Which::Bar => self.heal.bar_fire(ctx.now),
        };
        fired.map_or_else(Outcome::Failed, |()| Outcome::Unchanged)
    }
}

/// Mount self-healing's three subscriptions and two remedies on `bones` (nothing while `heal.enabled` is off): `tell`
/// carries the posts and pages, `lead` names the seat when `heal.lead_seat` is empty, `door` is the store proposals read.
pub fn mount(bones: &Bones, tell: Tell, lead: Lead, door: Door) -> Result<(), String> {
    let Some(fold) = bones.healing().cloned() else { return Ok(()) };
    let s = HealSettings::from_values(&bones.settings().values);
    let record = bones.state_root().join(".state").join(UNMEASURED_FILE);
    let posted = Mutex::default();
    let heal = Arc::new(Heal { fold, s, lead, tell, door, opener: bones.opener(), posted, record });
    let h = Arc::clone(&heal);
    bones.remedy("drift-bar-page", true, Box::new(move |b: &Breach| {
        let seat = b.args["seat"].as_str().map(str::to_owned);
        let text = format!("[ACT] @{} bones drift bar: {}. Obligation {}", said(&seat), b.args["text"].as_str().unwrap_or(""), b.id);
        match h.deliver(seat.as_deref(), &text, &format!("bones/{}", b.id)) {
            Ok(()) => Answer::Done(format!("acted (paged {})", said(&seat))),
            Err(why) => Answer::Retry { why: format!("UNKNOWN (page undelivered: {why})"), after: safe_duration_secs(h.s.page_retry_s) },
        }
    }))?;
    let h = Arc::clone(&heal);
    bones.remedy("heal-post", true, Box::new(move |b: &Breach| {
        let args = || (b.args["seat"].as_str().map(str::to_owned), b.args["text"].as_str().unwrap_or("").to_owned());
        let (orig, text) = hold(&h.posted).get(b.id).cloned().unwrap_or_else(args);
        let seat = h.lead_seat().or_else(|| orig.clone());
        let key = if seat == orig { format!("heal/breach/{}", b.id) } else { format!("heal/breach/{}/{}", b.id, said(&seat)) };
        let post = format!("[ACT] @{} {} is still unearned after {} h: {text}. fleet q heal", said(&seat), b.id, h.s.answer_text);
        match h.deliver(seat.as_deref(), &post, &key) {
            Ok(()) => Answer::Done(format!("acted (posted {})", said(&seat))),
            Err(why) => Answer::Retry { why: format!("UNKNOWN (post undelivered: {why})"), after: Duration::from_secs(60) },
        }
    }))?;
    let subs = [
        ("unmeasured-record", Which::Record, "the not-measurable backlog, kept on disk as .state/heal-unmeasured.json"),
        ("unearned", Which::Unearned, "each unearned item opens unearned-check/<item> on the lead seat"),
        ("drift-bar", Which::Bar, "a test past heal.drift_bar.fires in one window opens drift-bar/<test>@<window>"),
    ];
    for (name, which, doc) in subs {
        let body = Box::new(Sub { heal: Arc::clone(&heal), which, key: None });
        bones.mount(&format!("timer:kernel:sub:{name}"), Mount { inputs: tails(), due_in: None, at_start: true, doc: doc.into(), body })?;
    }
    // gen3 `Deferred("heal", ...)`: the checkout-bound sources — presence, keeper-logs, land-cost — mount on the
    // clock's first pass once duty 4's `bind_measured` resolves the checkout (heal/sources.rs).
    let presence = sources::Presence::new();
    sources::mount_deferred(bones, presence, &heal.fold, &heal.s)?;
    Ok(())
}

/// gen3 `pointers`: where the lead reads why. With no `sessions` projection only a check names `cv touched`.
fn pointers(row: &Row) -> String {
    if row.kind != "check" {
        return String::new();
    }
    let path = match row.item.split_once(':') {
        Some((path, _)) => path.to_string(),
        None => format!("{}.py", row.item.replace('.', "/")),
    };
    format!(" Who touched it: cv touched {path}.")
}

fn id_of(e: &Value) -> String {
    e.get("id").map_or("None".into(), py_str)
}

/// gen3 `_lookup`: the entry `ident` names, else the ONE entry whose id starts with it (an inject line truncates ids).
fn lookup<'a>(ident: &str, entries: Option<&'a Entries>) -> Option<&'a Value> {
    let entries = entries.filter(|e| !e.is_empty())?;
    entries.get(ident).or_else(|| {
        let hits: Vec<&Value> = entries.iter().filter(|(k, _)| k.starts_with(ident)).map(|(_, v)| v).collect();
        (hits.len() == 1).then(|| hits[0])
    })
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

/// gen3 `plan()[0]`: the lead's next act for an item, every command held to the store door's dry check first.
fn proposal(row: &Row, entries: Option<&Entries>, door: &Door) -> String {
    if row.item == "pinned-lane" {
        return pinned_plan(row, entries, door);
    }
    match row.kind {
        "rule" => rule_plan(row, entries, door),
        "refusal" => "ask: does this refusal protect anything outside the refused turn? narrow or remove it in a lane (guards are code)".into(),
        _ => "ask the agents of the lanes that made and fixed it why it went red and the fix changed no product code, and fix the stem (the check or the manifest it reads); a check is never removed from here".into(),
    }
}

/// gen3 `_rule_plan`: an always-lane rule is demoted; a jit rule loses the cell that fired it most, if the door takes it.
fn rule_plan(row: &Row, entries: Option<&Entries>, door: &Door) -> String {
    let ident = row.item.split_once(':').map_or("", |(_, b)| b);
    let Some(e) = lookup(ident, entries) else {
        return format!("ask: '{ident}' is not in the store this reader can see, so no command is proposed; read it with `fleet store get {ident}`");
    };
    let ident = id_of(e);
    let class = e.get("load_class").filter(|v| crate::tails::truthy(Some(v))).map_or("jit".into(), py_str);
    if class == "always" {
        return demote_plan(&ident, row, door);
    }
    let keywords = e.get("keywords").filter(|v| crate::tails::truthy(Some(v))).map(py_str).unwrap_or_default();
    let have: BTreeSet<String> = keywords.split(',').map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()).collect();
    let mut tried = Vec::new();
    for (n, cell) in &row.cells {
        if !have.contains(&cell.trim().to_lowercase()) {
            continue;
        }
        match (door.dry)(&argv(&["keywords", &ident, "--remove", cell])) {
            Ok(()) => {
                return format!(
                    "proposal: fleet store keywords {ident} --remove {cell}  (self-healing: {n} of its {} fires came through this \
                     cell, none helped; undo: fleet store keywords {ident} --add {cell})",
                    row.fires
                )
            }
            Err(why) => tried.push(format!("{cell} ({why})")),
        }
    }
    if !tried.is_empty() {
        let tried = tried[..tried.len().min(3)].join("; ");
        return format!("ask: every cell that fired '{ident}' is refused by the door: {tried}. Narrow it by hand with `fleet store get {ident}`");
    }
    format!("ask: '{ident}' fired {} times with no cell recorded, so no keyword can be named; read it with `fleet store get {ident}`", row.fires)
}

fn demote_plan(ident: &str, row: &Row, door: &Door) -> String {
    let reason = format!("self-healing: {} fires in the window, none helped, none missed", row.fires);
    match (door.dry)(&argv(&["demote", ident, &reason])) {
        Ok(()) => format!("proposal: fleet store demote {ident} {reason} (undo: fleet store demote {ident} --undo <why>)"),
        Err(err) => format!("ask: the door refuses `fleet store demote {ident}` ({err}); read it with `fleet store get {ident}`"),
    }
}

/// gen3 `_pinned_plan`: the pinned rules to unpin, most fires first, each the door accepts; the refused ones named.
fn pinned_plan(row: &Row, entries: Option<&Entries>, door: &Door) -> String {
    let reason = "self-healing: no measured help";
    let (mut unpin, mut refused) = (Vec::new(), Vec::new());
    for r in &row.rules {
        let ident = r.item.split_once(':').map_or("", |(_, b)| b);
        let ident = lookup(ident, entries).map_or(ident.to_string(), id_of);
        match (door.dry)(&argv(&["demote", &ident, reason])) {
            Ok(()) => unpin.push(ident),
            Err(_) => refused.push(ident),
        }
    }
    if unpin.is_empty() {
        return format!(
            "ask: none of the {} rules the ledger saw fire is in the always lane, so no demote is proposed; the lane's overflow \
             is the inject cap, not these rules. Read it with `fleet store pinned --stats`",
            row.rules.len()
        );
    }
    let cmds: Vec<String> = unpin.iter().take(5).map(|i| format!("fleet store demote {i} {reason}")).collect();
    let mut out = format!(
        "proposal: unpin the rules the lane cannot deliver ({} of {} measured turns the pinned set did not fit; their help is \
         UNMEASURED, not zero, because calibrate never labels a pinned fire), most fires first: {} (reversible: --undo)",
        row.fires,
        row.turns,
        cmds.join("; ")
    );
    if unpin.len() > 5 {
        out += &format!("; +{} more, same shape", unpin.len() - 5);
    }
    if !refused.is_empty() {
        let names = refused[..refused.len().min(4)].join(", ");
        out += &format!(
            ". The door refuses demote on {} more (not in the always lane, so the lane's overflow is the inject cap, not them): {names}",
            refused.len()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heal_posted_prunes_discharged_obligations_and_enforces_cap() {
        let root = std::env::temp_dir().join(format!("g5-heal-posted-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let bones = Bones::start(&root).unwrap();
        let fold: Fold = Arc::new(Mutex::new(super::super::HealState::default()));
        let mut s = HealSettings::from_values(&Map::new());
        s.max_open = 10;
        s.check_drift_fires = 1;
        s.check_real_max = 0;
        let heal = Heal {
            fold: Arc::clone(&fold),
            s,
            lead: Arc::new(|| Some("lead-a".into())),
            tell: Arc::new(|_, _, _| Ok(())),
            door: Door { entries: Box::new(|| None), dry: Box::new(|_| Ok(())) },
            opener: bones.opener(),
            posted: Mutex::default(),
            record: root.join(".state").join(UNMEASURED_FILE),
        };
        // Simulate 300 stale discharged entries already sitting in `posted`, then fire one new check.
        {
            let mut p = hold(&heal.posted);
            for i in 0..300 {
                p.insert(format!("{PREFIX}old-check-{i}"), (Some("lead-a".into()), format!("old text {i}")));
            }
        }
        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let ts = secs(now);
        {
            let mut st = hold(&fold);
            st.apply(
                "check.fixed",
                ts - 60.0,
                "k-fresh",
                &json!({"item": "fresh.check", "verdict": "DRIFT", "fires": 3}),
                7.0,
            );
        }
        heal.unearned_fire(now).unwrap();
        let remaining = hold(&heal.posted).len();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            remaining <= 256,
            "Heal::posted must prune discharged obligations and stay bounded <= 256, got {remaining}"
        );
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn unearned_fire_guards_non_finite_and_huge_answer_hours() {
        for bad_hours in [f64::NAN, -1.0, f64::INFINITY, 1e20] {
            let root = std::env::temp_dir().join(format!(
                "g5-heal-mount-w2-{}-{}",
                std::process::id(),
                bad_hours.to_bits()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join(".state")).unwrap();
            let bones = Bones::start(&root).unwrap();
            let fold: Fold = Arc::new(Mutex::new(super::super::HealState::default()));
            let mut s = HealSettings::from_values(&Map::new());
            s.answer_hours = bad_hours;
            s.check_drift_fires = 1;
            s.check_real_max = 0;
            let heal = Heal {
                fold: Arc::clone(&fold),
                s,
                lead: Arc::new(|| Some("lead-a".into())),
                tell: Arc::new(|_, _, _| Ok(())),
                door: Door { entries: Box::new(|| None), dry: Box::new(|_| Ok(())) },
                opener: bones.opener(),
                posted: Mutex::default(),
                record: root.join(".state").join(UNMEASURED_FILE),
            };
            let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let ts = secs(now);
            hold(&fold).apply(
                "check.fixed",
                ts - 60.0,
                "k-fresh",
                &json!({"item": "fresh.check", "verdict": "DRIFT", "fires": 3}),
                7.0,
            );
            let res = heal.unearned_fire(now);
            let _ = std::fs::remove_dir_all(&root);
            assert!(res.is_ok(), "unearned_fire failed for answer_hours={bad_hours}: {res:?}");
        }
    }
}
