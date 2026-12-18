//! Every release flip restarts fleetd-front, and an incident watch that probes the console can read RED in the
//! seconds after a flip for a front that is back again. Inside `incidents.flip_window_s` of the newest flip,
//! [`Flips::hold`] opens obligation `back-up/<key>@<commit>` due at the window's end and discharged when the incident
//! reads GREEN again; the watch holds its remedy and its page while it exists. At the breach the remedy
//! `incident-resume` hands the incident back to the watch (`resume(key)`), whose next pass remedies and pages as it
//! would have: only a front still down at the window's end pages.

use crate::clock::Input;
use crate::health_passes::flips::{hold as decide, FlipHold, FlipRecord};
use crate::kernel::{Answer, Breach, Obligation};
use crate::Bones;
use fleetd_infra::time::UtcTimestamp;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

pub const REMEDY: &str = "incident-resume";

pub const RELEASE_TAIL: &str = "timer:kernel:tail:release";

pub type FlipNow = Arc<dyn Fn() -> Option<FlipRecord> + Send + Sync>;

pub type Unread = Arc<dyn Fn() -> bool + Send + Sync>;

pub type Resume = Arc<dyn Fn(&str) -> String + Send + Sync>;

pub type Green = Arc<dyn Fn() -> bool + Send + Sync>;

/// The seams `flips.hold` reads: the lands flip, the release journal's unread state, and the incident watch's resume
/// door (None while no watch is bound).
#[derive(Clone)]
pub struct Flips {
    pub flip: FlipNow,
    pub unread: Unread,
    pub resume: Option<Resume>,
}

pub fn at_time(at: f64) -> SystemTime {
    crate::clock::safe_system_time(at)
}

pub fn journal_unread(global: &Path, actions: &[String], flip_last: Option<f64>) -> bool {
    const TAIL_BYTES: u64 = 256 << 10;
    let path = global.join("artifacts").join("fleet").join("journal.jsonl");
    let Ok((bytes, cut)) = fleetd_infra::fs::read_no_follow(&path, TAIL_BYTES, true) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut body: &str = &text;
    if cut {
        // The tail starts mid-file: drop the partial first line.
        body = body.split_once('\n').map_or("", |(_, rest)| rest);
    }
    for line in body.lines() {
        let Ok(row) = fleetd_infra::json::decode::<serde_json::Value>(line.as_bytes()) else { continue };
        let action = row.get("action").and_then(serde_json::Value::as_str);
        if !action.is_some_and(|a| actions.iter().any(|x| x == a)) {
            continue;
        }
        // Match `tails::release` and `LandsProjection::run`: rows with missing, null, or empty `commit` are never
        // folded into `lands.flip`, so they must not wedge `FlipHold::Unread`.
        if !row.get("commit").and_then(serde_json::Value::as_str).is_some_and(|c| !c.is_empty()) {
            continue;
        }
        let Some(at) = row
            .get("ts")
            .and_then(serde_json::Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map(|ts| ts.as_unix_f64())
        else {
            continue;
        };
        if flip_last.is_none_or(|last| at > last) {
            return true;
        }
    }
    false
}

impl Flips {
    #[allow(clippy::too_many_arguments)]
    pub fn hold(
        &self,
        bones: &Bones,
        key: &str,
        opened: f64,
        now: f64,
        window_s: f64,
        owner: &str,
        green: Green,
        inputs: Vec<Input>,
    ) -> FlipHold {
        let decision = decide((self.flip)().as_ref(), (self.unread)(), key, opened, now, window_s);
        match decision {
            FlipHold::Unread { .. } => {
                let _ = bones.ask(RELEASE_TAIL);
            }
            FlipHold::Hold { until, ref oid, ref why, .. } => {
                let (key_s, owner_s, oid_s, why_s) = (key.to_owned(), owner.to_owned(), oid.clone(), why.clone());
                let ob = Obligation {
                    id: oid_s,
                    owner: owner_s.clone(),
                    deadline: at_time(until),
                    remedy: REMEDY.into(),
                    args: json!({"key": key_s, "seat": owner_s}),
                    why: why_s,
                    keep_breached: false,
                    revisable: None,
                    inputs,
                    discharge: Box::new(move |_| Ok(green().then(|| format!("{key_s} read GREEN again")))),
                };
                if bones.obligate(ob).is_err() {
                    return FlipHold::Pass;
                }
            }
            FlipHold::Pass => {}
        }
        decision
    }
}

pub fn mount(bones: &Bones, flips: Flips) -> Result<Flips, String> {
    let resume = flips.resume.clone();
    bones.remedy(
        REMEDY,
        false,
        Box::new(move |b: &Breach| {
            let key = b.args.get("key").and_then(serde_json::Value::as_str).unwrap_or("");
            match &resume {
                Some(r) => Answer::Done(r(key)),
                None => Answer::Done(format!(
                    "{key} still RED at its release flip window's end: no incident watch is bound in this resident yet, \
                     so nothing re-probes or pages"
                )),
            }
        }),
    )?;
    Ok(flips)
}
