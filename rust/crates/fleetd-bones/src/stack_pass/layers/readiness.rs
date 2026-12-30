//! The ready_not_live half of goal.py: subscribe to stack-fab, not the stack lead wake.
use super::{fresh, unread, LayerReads, LayerState, StackItem, LOOK};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{secs, Answer, Obligation};
use crate::stack_pass::look::Held;
use crate::{Bones, Opener};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const SUB: &str = "timer:kernel:sub:goal-ready-not-live";
const PAGE: &str = "ready-not-live-page";

pub const PROMISE: &str = "planner.promise";
pub const OVERDUE_PREFIX: &str = "default-off-overdue/";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// The planner's own validity window, not the later switch census's.
    pub promise_window: Option<std::ops::RangeInclusive<f64>>,
    pub breaches: BTreeMap<String, Page>,
    pub live: BTreeSet<String>,
    pub unknown: Vec<String>,
    pub waiting: usize,
    pub promise_fallbacks: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub subject: String,
    pub author: Option<String>,
    pub body: String,
}

impl Reading {
    /// A landing or a passing receipt is an episode, not every sample of its age.
    pub fn observe(&mut self, page: Page, commit: &str, since: f64, now: f64, bar: f64) {
        if !since.is_finite()
            || since <= 0.0
            || !now.is_finite()
            || since > now
            || !bar.is_finite()
            || bar <= 0.0
        {
            self.unknown
                .push(format!("{}: invalid clock", page.subject));
        } else if now - since <= bar {
            self.waiting += 1;
        } else {
            let key = serde_json::json!([page.subject, commit, page.author, since.to_bits()]);
            let digest = fleetd_infra::crypto::sha256_hex(key.to_string().as_bytes());
            self.breaches
                .insert(format!("ready-not-live/{digest}"), page);
        }
    }

    /// An overdue default-off switch (`until` passed while still off) is one episode per `(subject, author, due)`:
    /// paging fires once for that due date and fires again only if extended and overdue past a new date.
    pub fn observe_overdue(&mut self, page: Page, due: &str) {
        let key = serde_json::json!([page.subject, page.author, due]);
        let digest = fleetd_infra::crypto::sha256_hex(key.to_string().as_bytes());
        self.breaches
            .insert(format!("{OVERDUE_PREFIX}{digest}"), page);
    }
}

/// Taken::absorb retains a good value after an error for display. That value
/// must neither send a page nor settle one, even within the freshness window.
pub fn current(reads: &LayerReads, now: f64) -> Result<std::borrow::Cow<'_, Reading>, String> {
    if let Some(why) = reads
        .error
        .as_ref()
        .or_else(|| reads.default_off.as_ref()?.why.as_ref())
    {
        return Err(why.clone());
    }
    let age = reads
        .settings
        .as_ref()
        .ok_or("no layer settings")?
        .max_age_s();
    let (at, census) = fresh(
        reads.bound.default_off,
        &reads.default_off,
        "default-off census",
        age,
        now,
    )?;
    if !(0.0..=age).contains(&(now - at)) {
        return Err("invalid readiness timestamp".into());
    }
    let r = census.readiness.as_ref().ok_or("no readiness reading")?;
    if r.promise_window.as_ref().is_some_and(|w| w.contains(&now)) {
        return Ok(std::borrow::Cow::Borrowed(r));
    }
    // Display, opening, remedy and discharge all use this same view. Expiring
    // the planner observation must not block independent switch pages.
    let mut switches = r.clone();
    switches.promise_fallbacks = None;
    let planner = |s: &str| {
        s.strip_prefix(PROMISE)
            .is_some_and(|tail| tail.starts_with(':'))
    };
    switches.breaches.retain(|_, p| !planner(&p.subject));
    switches.live.retain(|s| !planner(s));
    Ok(std::borrow::Cow::Owned(switches))
}

pub(super) fn item(reads: &LayerReads, now: f64) -> StackItem {
    const NAME: &str = "ready not live";
    const BAR: &str = "0 breaches, 0 promise fallbacks";
    let r = match current(reads, now) {
        Ok(r) => r,
        Err(e) => return unread(NAME, e, BAR),
    };
    let state = if !r.breaches.is_empty() || r.promise_fallbacks.is_some_and(|n| n > 0) {
        LayerState::Broken
    } else if !r.unknown.is_empty() || r.promise_fallbacks.is_none() {
        LayerState::Unmeasured
    } else {
        LayerState::Ok
    };
    let promises = r
        .promise_fallbacks
        .map_or_else(|| "UNKNOWN".into(), |n| n.to_string());
    let missing = r.breaches.values().filter(|p| p.author.is_none()).count();
    let names = r
        .breaches
        .values()
        .map(|p| p.subject.as_str())
        .chain(r.unknown.iter().map(String::as_str))
        .take(4)
        .collect::<Vec<_>>()
        .join(", ");
    StackItem::new(NAME, state, format!("{} breaches ({missing} authors UNKNOWN), {} waiting, {} unread; promised capacity counted as zero: {promises}; {names}",
        r.breaches.len(), r.waiting, r.unknown.len()), BAR)
}

struct Monitor {
    hub: Held,
    opener: Opener,
}

impl Body for Monitor {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let pages = match current(&hold(&self.hub).layers, secs(ctx.now)) {
            Ok(r) => r.breaches.clone(),
            Err(why) => return Outcome::Failed(why),
        };
        let mut changed = false;
        for (id, page) in pages {
            let Some(owner) = page.author else { continue };
            let hub = Arc::clone(&self.hub);
            let subject = page.subject;
            let is_overdue = id.starts_with(OVERDUE_PREFIX);
            let breach_id = id.clone();
            let ob = Obligation {
                id,
                owner,
                deadline: ctx.now,
                remedy: PAGE.into(),
                args: serde_json::Value::Null,
                why: page.body,
                keep_breached: true,
                revisable: None,
                inputs: vec![Input::Job(LOOK.into())],
                discharge: Box::new(move |at| {
                    let h = hold(&hub);
                    let r = current(&h.layers, secs(at))?;
                    if is_overdue {
                        return Ok((!r.breaches.contains_key(&breach_id))
                            .then(|| format!("{subject} is no longer overdue")));
                    }
                    Ok(r.live
                        .contains(&subject)
                        .then(|| format!("{subject} is live")))
                }),
            };
            match self.opener.obligate(ob) {
                Ok(opened) => changed |= opened,
                Err(e) => return Outcome::Failed(e),
            }
        }
        if changed {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// Install before stack-fab's initial look. Only the verified author receives
/// the sealed obligation; retries reuse the same key and the original body.
pub fn mount(bones: &Bones, hub: &Held, tell: crate::bnw::Tell) -> Result<(), String> {
    let source = Arc::clone(hub);
    bones.remedy(
        PAGE,
        true,
        Box::new(move |b| {
            let after = fleetd_infra::time::safe_duration_secs(super::FAB_LOOK_S);
            let valid = current(&hold(&source).layers, secs(crate::clock::now_system_time()))
                .is_ok_and(|r| {
                    r.breaches.get(b.id).and_then(|p| p.author.as_deref()) == Some(b.owner)
                });
            if !valid {
                return Answer::Retry {
                    why: "no fresh proof of this breach".into(),
                    after,
                };
            }
            match tell(b.owner, b.why, b.id) {
                Ok(()) => Answer::Done(format!("paged {}", b.owner)),
                Err(why) => Answer::Retry { why, after },
            }
        }),
    )?;
    bones.mount(
        SUB,
        Mount {
            inputs: vec![Input::Job(LOOK.into())],
            due_in: None,
            at_start: false,
            doc: "Page the author of each newly ready but inactive feature".into(),
            body: Box::new(Monitor {
                hub: Arc::clone(hub),
                opener: bones.opener(),
            }),
        },
    )
}
