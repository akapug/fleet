use super::{now_ms, FabConfig, FabError, FabStore, JobEngine};
use crate::store::{BookingEndRecord, BookingState, JobState, StoreSnapshot};
use std::collections::{BTreeMap, BTreeSet};
use serde_json::{json, Value};
use super::unplaced::provider;
use crate::placement_health::{BOOKED_BY_KEY, CI_BACKLOG_ASK_KEY, IDLE_WARNED_KEY, SLOW_TOLD_KEY, YIELDED_KEY};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
use std::time::Duration;

pub(crate) fn attempt_key(index: usize) -> String { format!("booking_notice:{index}") }

pub(super) fn planned(config: &FabConfig) -> bool {
    config.extra.get("node.book_end_notice_planned").and_then(Value::as_bool).unwrap_or_else(|| {
        ["node.book_end_notice_argv", "node.reboot_page_argv"].iter()
            .any(|k| config.extra.get(*k).and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
    })
}

// Keep only current deadlines. A renewed window is a different key; neither a warning nor a
// maintenance expiry is a booking end. The latter keeps its existing durable retry record.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Expiry {
    node: String,
    holder: String,
    what: String,
    until: u64,
    expired: bool,
}

// Per daemon: None = delivered; Some = earliest retry. Drop entries on release or replacement.
pub(super) type Attempts = BTreeMap<Expiry, Option<u64>>;

struct Policy {
    warning: u64,
    dm: Vec<String>,
    page: Vec<String>,
    timeout: Duration,
    retry: u64,
    give_up: u64,
}

impl Policy {
    fn from_config(config: &FabConfig) -> Self {
        let argv = |key: &str| config.extra.get(key).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
        let seconds = |key: &str, default| config.extra.get(key).and_then(Value::as_u64).unwrap_or(default);
        Self {
            warning: seconds("node.hold_expiry_warning_s", 300),
            dm: argv("node.book_end_notice_argv"), page: argv("node.reboot_page_argv"),
            timeout: Duration::from_secs(seconds("node.book_end_notice_timeout_s", 30).max(1)),
            retry: seconds("node.book_end_notice_retry_s", 300).max(1),
            give_up: seconds("node.book_end_notice_give_up_s", 3600),
        }
    }

    fn due(&self, snap: &StoreSnapshot, i: usize, now: u64) -> bool {
        snap.booking_ends[i].notice == "pending" && snap.extra.get(&attempt_key(i))
            .and_then(|a| a["notice_at"].as_u64()).is_none_or(|at| now.saturating_sub(at) >= self.retry)
    }

    fn expiries(&self, snap: &StoreSnapshot, now: u64) -> BTreeSet<Expiry> {
        let mut due = BTreeSet::new();
        if self.dm.is_empty() && self.page.is_empty() { return due; }
        let mut add = |node: &str, who: &str, what: String, until: u64| {
            if who.is_empty() || until >= crate::node_drain::NO_END_S || until > now.saturating_add(self.warning)
                || now.saturating_sub(until) > self.give_up { return; }
            let holder = crate::sqlite_store::holder_name(who, &snap.principals);
            due.insert(Expiry { node: node.to_owned(), holder, what, until, expired: until <= now });
        };
        for b in snap.bookings.values().chain(snap.displaced_bookings.values()) {
            // The actual ACTIVE deadline includes any delay waiting to drain. advance_bookings handles the end.
            let until = b.expires_ms / 1000;
            if b.state == BookingState::Active && until > now && until - now <= self.warning {
                add(&b.host, &b.owner, format!("booking {}", b.prior_id()), until);
            }
        }
        for h in snap.node_holds.values().chain(snap.red_holds.values()).chain(snap.under_holds.values().flatten()) {
            // A shared hold lasts to the last holder's deadline, not necessarily this holder's.
            if let Some(meta) = h.extra.get("prior_reason").and_then(Value::as_str).and_then(crate::node_lifecycle::parse_maint_metadata) {
                for (id, member) in meta.holders {
                    let who = if member.name.is_empty() { &id } else { &member.name };
                    if let Ok(until) = u64::try_from(member.until) { add(&h.host, who, "maintenance hold".into(), until); }
                }
            } else if let Some(until) = h.expires_ms {
                add(&h.host, &h.holder, "maintenance hold".into(), until / 1000);
            }
        }
        due
    }

    /// Each recipient hears it on its own route; delivered when any of them was, else every route's reason.
    fn deliver_each(&self, to: &[String], text: &str) -> Result<(), String> {
        let (mut any, mut why) = (false, Vec::new());
        for who in to {
            match self.deliver(who, text) { Ok(()) => any = true, Err(e) => why.push(format!("{who}: {e}")) }
        }
        if any { Ok(()) } else { Err(why.join("; ")) }
    }

    /// To the seat itself, never the shared page.
    fn deliver_own(&self, holder: &str, text: &str) -> Result<(), String> {
        if self.dm.is_empty() || !crate::route_read::is_fabd_atom(holder) {
            return Err("the holder is no seat name or node.book_end_notice_argv is empty".to_owned());
        }
        let argv: Vec<_> = self.dm.iter().map(|word| word.replace("{holder}", holder)).collect();
        provider(&argv, text, self.timeout)
    }

    fn deliver(&self, holder: &str, text: &str) -> Result<(), String> {
        let Err(why) = self.deliver_own(holder, text) else { return Ok(()) };
        provider(&self.page, &format!("@{holder} {text} (its own notice: {why})"), self.timeout)
            .map_err(|err| format!("{why}; page: {err}"))
    }
}

/// A stamp's wall clock, `{Day} {HH}:{MM}Z`.
pub(crate) fn said(t: u64) -> String {
    let day = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(t / 86400 % 7) as usize];
    format!("{day} {:02}:{:02}Z", t / 3600 % 24, t / 60 % 60)
}

/// What a notice rides: a booking, or a running job.
enum Rides { Booking { host: String, book_id: String }, Job(String) }

/// A notice not yet delivered (a hold_without_work warning, a ci_backlog_yield yield, a job past its family's time): what
/// it rides, the record (`key`) there that carries its delivery state, and the names it goes to.
struct Warning { on: Rides, key: &'static str, to: Vec<String>, text: String }

/// The running jobs whose submitter has not yet been told they are far past their family's time.
fn slow_notices(snap: &StoreSnapshot, policy: &Policy, now: u64) -> Vec<Warning> {
    if policy.dm.is_empty() { return Vec::new(); }
    snap.jobs.values().filter(|j| j.state == JobState::Running).filter_map(|j| {
        let told = j.extra.get(SLOW_TOLD_KEY)?;
        let tried = told.get("notice_at").and_then(Value::as_u64);
        if told.get("notice").and_then(Value::as_str) != Some("pending") || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        let to = told.get("to")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        Some(Warning { on: Rides::Job(j.job_id.clone()), key: SLOW_TOLD_KEY, to, text: told.get("text")?.as_str()?.to_owned() })
    }).collect()
}

fn idle_warnings(snap: &StoreSnapshot, policy: &Policy, now: u64) -> Vec<Warning> {
    if policy.dm.is_empty() && policy.page.is_empty() { return Vec::new(); }
    let mut out = yield_notices(snap, policy, now);
    out.extend(snap.bookings.values().filter_map(|b| {
        let w = b.extra.get(IDLE_WARNED_KEY)?;
        let tried = w.get("notice_at").and_then(Value::as_u64);
        if w.get("notice").and_then(Value::as_str) != Some("pending") || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        let names = |v: Option<&Value>| v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str)
            .map(|n| crate::sqlite_store::holder_name(n, &snap.principals)).collect::<Vec<_>>()).unwrap_or_default();
        let to = names(w.get("to"));
        let holder = crate::sqlite_store::holder_name(&b.owner, &snap.principals);
        let by = b.extra.get(BOOKED_BY_KEY).and_then(Value::as_str).map(|n| crate::sqlite_store::holder_name(n, &snap.principals))
            .filter(|n| *n != holder).map(|n| format!(", booked by {n}")).unwrap_or_default();
        let release = w.get("release_at").and_then(Value::as_u64).unwrap_or(now);
        let book_id = b.key();
        let text = format!("fab booking {book_id} of {} (holder {holder}{by}) shows no work on {}: fab releases it at its first placement-health sweep from {}. Work outside fab keeps it while it loads {}, and a card booking keeps it when its purpose names its cards (cards=CARD)",
            b.host, b.host, said(release), b.host);
        (!to.is_empty()).then(|| Warning { on: Rides::Booking { host: b.host.clone(), book_id }, key: IDLE_WARNED_KEY, to, text })
    }));
    out
}

/// A booking's CI-backlog records, each told to its holder seat with the queue it names: a yield (by the sweep, or at
/// the booking's start) and an ask (`booking.ci_backlog_new=ask`).
fn yield_notices(snap: &StoreSnapshot, policy: &Policy, now: u64) -> Vec<Warning> {
    snap.bookings.values().flat_map(|b| [YIELDED_KEY, CI_BACKLOG_ASK_KEY].map(|key| (b, key))).filter_map(|(b, key)| {
        let y = b.extra.get(key)?;
        let tried = y.get("notice_at").and_then(Value::as_u64);
        if y.get("notice").and_then(Value::as_str) != Some("pending") || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        let holder = crate::sqlite_store::holder_name(&b.owner, &snap.principals);
        let to = vec![holder.clone()];
        let book_id = b.key();
        // A yield records what it gave back; an ask's booking still holds it.
        let held = |k: &str| (if key == YIELDED_KEY { y.get(k) } else { b.extra.get(k) }).and_then(Value::as_u64);
        let gave: Vec<String> = [("cores", "cores"), ("mem_gb", "GB of memory")].iter()
            .filter_map(|(k, unit)| held(k).map(|n| format!("{n} {unit}"))).collect();
        let gave = if gave.is_empty() { "the whole node".to_owned() } else { gave.join(" and ") };
        let at = y.get("at").and_then(Value::as_u64).unwrap_or(now);
        let why = y.get("why").and_then(Value::as_str).unwrap_or("");
        let text = if key == CI_BACKLOG_ASK_KEY {
            let yield_at = y.get("yield_at").and_then(Value::as_u64).unwrap_or(now);
            format!("fab booking {book_id} of {} (holder {holder}) was made while fab work waits for it: {why}. It yields {gave} by itself at {} while that work still waits, unless you yield it first (fab book {} yield --id {book_id} --why WHY) or end it.",
                b.host, said(yield_at), b.host)
        } else {
            format!("fab booking {book_id} of {} (holder {holder}) YIELDED {gave} to queued fab work at {}: {why}. The booking stays on record without them; work it still needs takes them back through fab book {} --prio N.",
                b.host, said(at), b.host)
        };
        (!to.is_empty()).then(|| Warning { on: Rides::Booking { host: b.host.clone(), book_id }, key, to, text })
    }).collect()
}

fn deliver_warning(store: &Mutex<Box<dyn FabStore>>, policy: &Policy, w: &Warning) -> Result<(), FabError> {
    let now = now_ms() / 1000;
    let sent = match w.on {
        Rides::Booking { .. } => policy.deliver_each(&w.to, &w.text),
        Rides::Job(_) => w.to.iter().try_for_each(|who| policy.deliver_own(who, &w.text)),
    };
    let mut guard = store.lock().map_err(|_| FabError::internal("booking notice store lock poisoned"))?;
    let snap = guard.snapshot_mut();
    let extra = match &w.on {
        Rides::Booking { host, book_id } => snap.bookings.find_mut(host, book_id).map(|b| &mut b.extra),
        Rides::Job(id) => snap.jobs.get_mut(id).map(|j| &mut j.extra),
    };
    let Some(mark) = extra.and_then(|x| x.get_mut(w.key)).and_then(Value::as_object_mut) else { return Ok(()) };
    let at = mark.get("at").and_then(Value::as_u64).unwrap_or(now);
    let (state, note) = match sent {
        Ok(()) => ("sent", None),
        Err(err) if now.saturating_sub(at) >= policy.give_up => {
            eprintln!("fabd: notice ({}) UNDELIVERED ({err}): {}", w.key, w.text);
            ("undelivered", Some(err.chars().take(200).collect::<String>()))
        }
        Err(err) => ("pending", Some(format!("tried: {}", err.chars().take(190).collect::<String>()))),
    };
    mark.insert("notice".to_owned(), json!(state));
    mark.insert("notice_at".to_owned(), json!(now));
    mark.insert("notice_note".to_owned(), json!(note));
    guard.commit()
}

fn notice_text(row: &BookingEndRecord) -> String {
    // Planned ends can go to the site's shared page. Do not quote free-form purpose text there or
    // reconstruct an inaccurate deadline from rounded hours and the time a draining booking was requested.
    if row.rule == "planned" {
        return format!("fab booking {} of {} (holder {}) ENDED at {}: its booked hours ran out. Book again if needed.",
            row.book_id, row.node, row.holder, said(row.ended_at));
    }
    let start = row.book.get("at").and_then(Value::as_u64).filter(|&n| n != 0).unwrap_or(row.ended_at);
    let hours = row.book.get("hours").and_then(Value::as_u64).unwrap_or_default();
    let purpose = row.book.get("purpose").and_then(Value::as_str).filter(|s| !s.is_empty())
        .map(|s| format!(", purpose: {}", s.chars().take(120).collect::<String>())).unwrap_or_default();
    let rule = match row.rule.as_str() {
        "operator" => "fab book end --why (an operator ended it for that reason)",
        "drain_cap" => "node.book_drain_max_hours (still running fab work at its drain cap)",
        "displaced_expired" => "its booked hours ran out while another record held the node",
        "displaced_dropped" => "a third record took the node while it was already displaced",
        "maint_clear" => "fab maint clear (an operator cleared the node's record)",
        other => other,
    };
    format!("fab booking {} of {} (holder {}{purpose}) ENDED at {}, planned end {}: {} (by {}; rule: {rule}). Its booked cores and the cards its purpose declared are no longer held: book again if the run still needs them. `fab book list --ended` keeps this record.",
        row.book_id, row.node, row.holder, said(row.ended_at), said(start.saturating_add(hours.saturating_mul(3600))), row.why, row.by)
}

// One worker across overlapping dispatch rounds. Neither provider runs under a store lock.
struct Busy(Arc<AtomicBool>);
impl Drop for Busy {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

impl JobEngine {
    pub(super) fn start_booking_notices(&self) {
        if self.booking_notice_busy.swap(true, Ordering::Acquire) { return; }
        let busy = Busy(Arc::clone(&self.booking_notice_busy));
        let policy = Policy::from_config(&self.config);
        let now = now_ms() / 1000;
        let (due, mut windows, warnings) = {
            let Ok(store) = self.lock_store() else { return };
            let snap = store.snapshot();
            let ends: Vec<_> = (0..snap.booking_ends.len()).filter(|&i| policy.due(snap, i, now)).collect();
            (ends, policy.expiries(snap, now), idle_warnings(snap, &policy, now).into_iter().chain(slow_notices(snap, &policy, now)).collect::<Vec<_>>())
        };
        let attempts = Arc::clone(&self.expiry_notices);
        {
            let mut sent = attempts.lock().unwrap_or_else(|e| e.into_inner());
            sent.retain(|key, _| windows.contains(key));
            windows.retain(|key| sent.get(key).is_none_or(|retry| retry.is_some_and(|at| at <= now)));
        }
        if due.is_empty() && windows.is_empty() && warnings.is_empty() { return; }
        let store = Arc::clone(&self.store);
        let draining = Arc::clone(&self.draining);
        let started = std::thread::Builder::new().name("fabd-book-end".into()).spawn(move || {
            let _busy = busy;
            for w in &warnings {
                if draining.load(Ordering::Acquire) { return; }
                if let Err(err) = deliver_warning(&store, &policy, w) { eprintln!("fabd: cannot record a notice's delivery ({}): {err}", w.key); }
            }
            for key in windows {
                if draining.load(Ordering::Acquire) { return; }
                // A previous provider may have blocked across a renewal, release or deadline.
                let now = now_ms() / 1000;
                {
                    let Ok(guard) = store.lock() else { return };
                    if !policy.expiries(guard.snapshot(), now).contains(&key) { continue; }
                }
                let status = if key.expired { "EXPIRED" } else { "EXPIRING" };
                let text = format!("fab {} on {} (holder {}) {status} at {}. Check your reservation before continuing work.",
                    key.what, key.node, key.holder, said(key.until));
                let retry = policy.deliver(&key.holder, &text).err().map(|err| {
                    eprintln!("fabd: expiry notice UNDELIVERED ({err}): {text}");
                    now.saturating_add(policy.retry)
                });
                attempts.lock().unwrap_or_else(|e| e.into_inner()).insert(key, retry);
            }
            for i in due {
                if draining.load(Ordering::Acquire) { break; }
                if let Err(err) = deliver_one(&store, &policy, i) {
                    eprintln!("fabd: cannot record booking end notice: {err}");
                    break;
                }
            }
        });
        if let Err(err) = started { eprintln!("fabd: cannot start booking end notices: {err}"); }
    }
}

/// A booking end goes to its holder; one placement_health released also goes to the caller who made it, when another.
fn end_recipients(row: &BookingEndRecord, principals: &BTreeMap<String, crate::store::Principal>) -> Vec<String> {
    let mut to = vec![row.holder.clone()];
    if row.rule == "hold_without_work" {
        if let Some(by) = row.book.get(BOOKED_BY_KEY).and_then(Value::as_str).map(|n| crate::sqlite_store::holder_name(n, principals)).filter(|n| *n != row.holder) {
            to.push(by);
        }
    }
    to
}

fn deliver_one(store: &Mutex<Box<dyn FabStore>>, policy: &Policy, i: usize) -> Result<(), FabError> {
    let lock = || store.lock().map_err(|_| FabError::internal("booking notice store lock poisoned"));
    let now = now_ms() / 1000;
    let (row, tried, principals) = {
        let guard = lock()?;
        let snap = guard.snapshot();
        if !policy.due(snap, i, now) { return Ok(()); }
        let mut row = snap.booking_ends[i].clone();
        row.holder = crate::sqlite_store::holder_name(&row.holder, &snap.principals);
        row.by = crate::sqlite_store::holder_name(&row.by, &snap.principals);
        (row, snap.extra.contains_key(&attempt_key(i)), snap.principals.clone())
    };
    let text = notice_text(&row);
    let sent = if !tried && policy.give_up > 0 && now.saturating_sub(row.ended_at) >= policy.give_up {
        Err("never tried within node.book_end_notice_give_up_s".to_owned())
    } else { policy.deliver_each(&end_recipients(&row, &principals), &text) };
    let (state, note) = match sent {
        Ok(()) => ("sent", None),
        Err(err) if now.saturating_sub(row.ended_at) >= policy.give_up => {
            eprintln!("fabd: booking end notice UNDELIVERED to {} ({err}): {text}", row.holder);
            ("undelivered", Some(err.chars().take(200).collect::<String>()))
        }
        Err(err) => ("pending", Some(format!("tried: {}", err.chars().take(190).collect::<String>()))),
    };
    let mut guard = lock()?;
    let snap = guard.snapshot_mut();
    if snap.booking_ends[i].notice != "pending" { return Ok(()); }
    snap.booking_ends[i].notice = state.to_owned();
    snap.extra.insert(attempt_key(i), json!({"notice_at": now, "notice_note": note}));
    guard.commit()
}
