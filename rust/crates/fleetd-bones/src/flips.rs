//! A release flip's window over an incident that opens RED inside it, and the `incident-resume` kernel remedy
//! (gen3 `fleetd/bones/flips.py` at b0f0e5a8: `hold` at :39, the remedy at :52).
//!
//! Every release flip restarts fleetd-front, and an incident watch that probes the console can read RED in the
//! seconds after a flip for a front that is back again. Inside `incidents.flip_window_s` of the newest flip,
//! [`Flips::hold`] opens obligation `back-up/<key>@<commit>` due at the window's end and discharged when the incident
//! reads GREEN again; the watch holds its remedy and its page while it exists. At the breach the remedy
//! `incident-resume` hands the incident back to the watch (`resume(key)`), whose next pass remedies and pages as it
//! would have: only a front still down at the window's end pages.
//!
//! WHAT GEN5 READS. `current(k)` is the lands fold's `flip` — duty 4's mounted lands projection
//! (`fleetd_gates::watch::Land::lands.flip`, folded from the release journal's `release.flipped` as gen3's lands
//! projection folded it) — handed in through [`FlipNow`]: fleetd-bones sits below duty 4's crate. `_unread(src)` is
//! whether the release journal holds a flip row the lands fold has not read yet ([`journal_unread`]). The decision
//! itself (inside the window, the obligation's id and words) is [`crate::health_passes::flips::hold`], unchanged from
//! gen3.
//!
//! `incident-resume` runs the incident watch's `resume(key)`. The watch is duty 13's (`fleetd/incidents.py`, ledger
//! row `py_file:fleetd/incidents.py`): while no watch binds [`Resume`], the remedy records the breach and says the
//! watch is not bound in this resident — never that the incident was handed back.

use crate::clock::Input;
use crate::health_passes::flips::{hold as decide, FlipHold, FlipRecord};
use crate::kernel::{Answer, Breach, Obligation};
use crate::Bones;
use fleetd_infra::time::UtcTimestamp;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

/// The remedy name the ledger registers (`timer:kernel:remedy:incident-resume`, gen3 `flips.py:52`).
pub const REMEDY: &str = "incident-resume";

/// The release journal tail woken when `hold` reads an unread flip row (gen3 `flips.py:44-46` `k.notify()`).
pub const RELEASE_TAIL: &str = "timer:kernel:tail:release";

/// The newest flip the kernel read (gen3 `flips.current(k)`): the lands fold's `flip`; None when no lands fold is
/// bound or no flip was read.
pub type FlipNow = Arc<dyn Fn() -> Option<FlipRecord> + Send + Sync>;

/// Whether the release journal holds a row the lands fold has not read yet (gen3 `flips._unread(src)`).
pub type Unread = Arc<dyn Fn() -> bool + Send + Sync>;

/// The incident watch's `resume(key)` (gen3 `incidents.Owner.resume`): probe `key` on the watch's next pass, which
/// remedies and pages if it still reads RED; its words are the breach's result.
pub type Resume = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Whether the incident reads GREEN again (gen3 `hold`'s `green()`).
pub type Green = Arc<dyn Fn() -> bool + Send + Sync>;

/// The seams `flips.hold` reads: the lands flip, the release journal's unread state, and the incident watch's resume
/// door (None while no watch is bound).
#[derive(Clone)]
pub struct Flips {
    pub flip: FlipNow,
    pub unread: Unread,
    pub resume: Option<Resume>,
}

/// An epoch second as a `SystemTime`, the epoch for anything before it or not a number (gen3's `pk.now_ts` values
/// are positive; a malformed one never panics the clock).
pub fn at_time(at: f64) -> SystemTime {
    crate::clock::safe_system_time(at)
}

/// Whether the release journal `<global>/artifacts/fleet/journal.jsonl` holds a `flip_actions` row newer than the
/// lands fold's newest flip (`flip_last`, None when no flip was folded yet): gen3 `flips._unread(src)`, read here
/// from the journal's bounded tail against the fold's stamp rather than from the tail source's cursor.
pub fn journal_unread(global: &Path, actions: &[String], flip_last: Option<f64>) -> bool {
    const TAIL_BYTES: u64 = 256 << 10;
    let path = global.join("artifacts").join("fleet").join("journal.jsonl");
    // fail-open-allow: an absent or unread journal holds no row past the fold (gen3 `_unread`: OSError is False).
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
    /// gen3 `flips.hold(k, key, opened, now, window_s=, owner=, green=, resume=)`: for incident `key`, RED since
    /// `opened`: `Unread` while the release journal holds a row the kernel has not folded; `Hold` inside the newest
    /// flip's window, opening obligation `back-up/<key>@<commit>` due at the window's end and discharged when `green()`
    /// reads GREEN again; `Pass` otherwise (the watch remedies and pages as before). `inputs` are the clock inputs the
    /// discharge reads (the watch's own events), so the obligation settles when the incident reads GREEN again.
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
                // gen3 flips.py:44-46 (`k.notify()`): wake the release journal tail so the fold catches up before
                // the incident watch's short re-probe.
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
                // An obligation already open for this id answers Ok(false) and changes nothing (gen3 `k.obligate`).
                // If the kernel refuses to hold it, fall through to Pass so the watch does not drop its own page.
                if bones.obligate(ob).is_err() {
                    return FlipHold::Pass;
                }
            }
            FlipHold::Pass => {}
        }
        decision
    }
}

/// Mount the `incident-resume` remedy on `bones` (gen3 `k.remedy("incident-resume", ...)` at `flips.py:52`): at a
/// breach it calls the bound incident watch's `resume(key)`, or answers naming the watch's absence when none is
/// bound. Returns the [`Flips`] handle for the incident watch's [`Flips::hold`] calls.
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
