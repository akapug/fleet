//! The lead's hourly row on duty 5's clock (gen3 fleetd/queue_pull.py:634 `mount_lead_tick`, :501 `lead_tick_text`;
//! fleetd/runnext.py:874 `lead_sender`). Under `custody.trust=propose` a proposal wakes no one, so this row is how queued
//! work and custody proposals reach a lead (lead ruling 1, 11-15). `runnext.tick_s` 0 is off; the first row waits
//! `runnext.tick_first_s` after the mount, looked at each minute, then one row every `runnext.tick_s`.
//!
//! THE TEXT is gen3's fallback: gen5 has no run-next join (gen3 `planner.current()`), so the row names the top
//! `runnext.tick_top` queued rows (duty 8's `pull`), each pool's room and burn pace (gen3 `capacity.headroom` over this
//! duty's own pool rooms), and the custody proposals awaiting apply (duty 8's receipt digest). The rows the row names are
//! only READY work of `runnext.plan_project`: gen3's live join took its picks through `runnext.plan`, which held out every
//! claimed row, pending or accepted dispatch and row blocker (duty 8's `rowreason.row_block`) and offered a row only to a
//! seat of its own project; the bare pull names another project's rows and blocked ones (task/13852), so `offered` keeps
//! the project's open, unclaimed, unblocked rows in pull order and the row says there is no queued work when none is left.
//!
//! THE RECIPIENT is `runnext.tick_seat`, else the lead `runnext.plan_project`'s authored team names (duty 8's
//! `lead_of`), as one keyed DM through duty 9. Gen3's last fallback, a row in the project's home room, has no gen5
//! resolver (gen3 registry.home_room over chat's project projection): a project with no lead says why and posts nothing.
//! It reads and tells only: nothing here claims, dispatches or lands.

use crate::rooms::g;
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const PASS_ID: &str = "timer:kernel:tick:plan-lead-tick";
pub const PASS_DOC: &str = "the lead's hourly row: the top queued rows, each pool's room and pace, and the custody proposals awaiting apply, told to runnext.tick_seat or the plan project's lead";

/// gen3 `queue_pull.pull(limit=n)`: {state: ok, items} or {state: UNKNOWN, why} (duty 8, bound by the front).
pub type Pull = Arc<dyn Fn(usize) -> Value + Send + Sync>;
/// gen3 `queue_pull.digest_read`: the custody receipts, {state: OK, items} or {state: UNKNOWN, why}.
pub type Digest = Arc<dyn Fn() -> Value + Send + Sync>;
/// gen3 `projectstate.lead_of(project)`: the one lead seat its authored team names, else why not.
pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// The other duties' reads and the delivery the row uses.
#[derive(Clone, Default)]
pub struct Reads {
    pub pull: Option<Pull>,
    pub digest: Option<Digest>,
    pub lead_of: Option<LeadOf>,
    pub tell: Option<crate::agentcost::Tell>,
}

/// gen3 `lead_tick_text` without a run-next join: the queued rows, the pool headroom, the proposals awaiting apply.
/// `rooms` are this duty's pool rooms (crate::rooms `room`, with the pool's `why`), or why the capacity record did not read.
pub fn text(pull: &Value, rooms: &Result<Vec<Map<String, Value>>, String>, digest: &Value) -> String {
    let rows = if pull["state"] == "ok" {
        let said: Vec<String> = pull["items"].as_array().into_iter().flatten().map(|r| {
            let title: String = r["title"].as_str().unwrap_or_default().chars().take(60).collect();
            format!("{} {title}", r["id"].as_str().unwrap_or("None"))
        }).collect();
        if said.is_empty() { "no queued work".to_owned() } else { said.join("; ") }
    } else {
        format!("UNKNOWN: {}", pull["why"].as_str().unwrap_or("None"))
    };
    let pools = match rooms {
        Err(why) => format!("UNKNOWN ({why})"),
        Ok(rooms) if rooms.is_empty() => "no pool".to_owned(),
        Ok(rooms) => rooms.iter().map(|r| {
            let word = |k: &str| r.get(k).and_then(Value::as_str).filter(|w| !w.is_empty());
            let label = word("name").or_else(|| word("pool_id")).or_else(|| word("family")).unwrap_or("?");
            // gen3 `_pool_headroom`: a room whose quota did not read is UNKNOWN, never a measured zero. Where the members read
            // prove a floor (crate::rooms `floor_of`, what `fleet creds` prints) it says that floor and names the unread; else
            // UNKNOWN names why.
            let left = r.get("left_pct").and_then(Value::as_f64).filter(|_| r.get("quota_known") == Some(&Value::Bool(true)));
            let room = match (left, crate::rooms::floor_of(r)) {
                (Some(l), _) => format!("{}%", g(l)),
                (None, Some((pct, unread))) => format!("at least {pct}% (unread: {unread})"),
                (None, None) => match word("unread_said").map(|u| format!("unread: {u}")).or_else(|| word("why").map(str::to_owned)) {
                    Some(why) => format!("UNKNOWN ({why})"),
                    None => "UNKNOWN".to_owned(),
                },
            };
            let burn = r.get("burn_pct_h").and_then(Value::as_f64);
            format!("{label} room {room}, pace {}", burn.map_or("UNKNOWN".to_owned(), |b| format!("{b:.2}%/h")))
        }).collect::<Vec<_>>().join("; "),
    };
    let tail = if digest["state"] == "OK" {
        let proposed = digest["items"].as_array().into_iter().flatten().filter(|r| r["state"] == "proposed").count();
        format!(" Custody proposals awaiting apply: {proposed}.")
    } else {
        String::new()
    };
    format!("[ACT] run next (hourly): {rows}. Read `fleet plan`. Pool headroom: {pools}.{tail}")
}

/// Whether a row of duty 8's pull is ready to offer: open, nobody's claim (a `claimed:` ref), no pending or accepted
/// dispatch outbox, and duty 8's own row blocker clear (gen3 `runnext.plan` holds out every item whose `claimed` is set,
/// whose `outbox_state` is pending or accepted, and every item a blocker matches; `row_blocker` is gen3 `rowreason.row_block`
/// over the row's `operation_blockers`, its `BLOCKED:` act and its `BLOCKED:` comments). A row whose blocker schema did
/// not read is not proven ready and stays out.
fn ready(row: &Value) -> bool {
    let claimed = row.get("refs").and_then(Value::as_array)
        .is_some_and(|refs| refs.iter().filter_map(Value::as_str).any(|r| r.starts_with("claimed:")));
    if claimed {
        return false;
    }
    if matches!(row.get("plan_outbox").and_then(|o| o.get("state")).and_then(Value::as_str), Some("pending" | "accepted")) {
        return false;
    }
    fleetd_tasks::actuator::row_blocker(row).is_none()
}

/// The pull answer narrowed to what the lead's row may name: the first `n` ready rows of `project` (empty: every project)
/// in duty 8's pull order. A pull that did not read is returned as it came, so its UNKNOWN why is printed unchanged.
fn offered(pull: &Value, project: &str, n: usize) -> Value {
    if pull["state"] != "ok" {
        return pull.clone();
    }
    let items: Vec<Value> = pull["items"].as_array().into_iter().flatten()
        .filter(|r| project.is_empty() || r.get("project").and_then(Value::as_str) == Some(project))
        .filter(|r| ready(r))
        .take(n)
        .cloned()
        .collect();
    json!({"state": "ok", "items": items})
}

/// gen3 `mount_lead_tick`'s state: when it was mounted, whether a row went out, and the last (sent, why).
pub struct Tick {
    root: PathBuf,
    reads: Reads,
    start: Option<f64>,
    sent: bool,
    skipped_unset_said: bool,
    pub last: Option<(bool, String)>,
}

impl Tick {
    pub fn new(root: &Path, reads: Reads) -> Tick {
        Tick { root: root.to_path_buf(), reads, start: None, sent: false, skipped_unset_said: false, last: None }
    }

    /// gen3 `every`: looked at each minute until the first row goes out (or the pass notes unset recipient), then every `runnext.tick_s`.
    pub fn every_s(&self, s: &Settings) -> f64 {
        if self.sent || self.skipped_unset_said { s.number("runnext.tick_s").unwrap_or(3600.0).max(60.0) } else { 60.0 }
    }

    /// gen3 `fire(at)`: the row, unless the tick is off, still inside its first wait, or neither `runnext.plan_project`
    /// nor `runnext.tick_seat` is set. -> None when no row was due (or skipped cleanly), else whether it went out (`last` says why not).
    pub fn poll(&mut self, s: &Settings, at: f64) -> Option<bool> {
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        let (due, last) = if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            (false, (false, "runnext.tick_s is 0: the tick is off".to_owned()))
        } else if project.trim().is_empty() && tick_seat.trim().is_empty() {
            let why = "runnext.plan_project and runnext.tick_seat are unset; skipping plan-lead tick".to_owned();
            if !self.skipped_unset_said {
                self.skipped_unset_said = true;
                eprintln!("planlead: {why}");
            }
            (false, (false, why))
        } else if at - start < s.number("runnext.tick_first_s").unwrap_or(600.0) {
            self.skipped_unset_said = false;
            (false, (false, "before runnext.tick_first_s".to_owned()))
        } else {
            self.skipped_unset_said = false;
            let row = self.text(s, at);
            self.sent = true;
            (true, self.send(s, &row, at))
        };
        let sent = last.0;
        self.last = Some(last);
        due.then_some(sent)
    }

    fn text(&self, s: &Settings, at: f64) -> String {
        let n = s.number("runnext.tick_top").unwrap_or(3.0).max(0.0) as usize;
        let project = s.text("runnext.plan_project");
        let pull = self.reads.pull.as_ref().map_or_else(|| json!({"state": "UNKNOWN", "why": "no task fold is bound (duty 8's pull)"}), |p| offered(&p(usize::MAX), &project, n));
        let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, at));
        let rooms = crate::pools::read_pools(&s.path(&self.root, "planner.pace_record"), at,
                                             s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                             s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says))
            .map(|pools| pools.into_iter().map(|p| {
                // The pool's own reason for an UNKNOWN room (crate::pools `Pool::why`), which the digest names.
                let mut room = p.room;
                if let Some(why) = p.why {
                    room.entry("why").or_insert(Value::String(why));
                }
                room
            }).collect());
        let digest = self.reads.digest.as_ref().map_or_else(|| json!({"state": "UNKNOWN", "why": "actuator receipts are not bound"}), |d| d());
        text(&pull, &rooms, &digest)
    }

    /// gen3 `lead_sender`: a DM to `runnext.tick_seat`, else to the plan project's lead; a recipient nobody names is a
    /// reason, never a guess.
    fn send(&self, s: &Settings, row: &str, at: f64) -> (bool, String) {
        let project = s.text("runnext.plan_project");
        let mut seat = Some(s.text("runnext.tick_seat")).filter(|t| !t.is_empty());
        let mut why = String::new();
        if seat.is_none() {
            let Some(lead_of) = &self.reads.lead_of else {
                return (false, format!("no project registry, so no lead of {project} to tell"));
            };
            match lead_of(&project) {
                Ok(lead) => seat = Some(lead),
                Err(w) => why = w,
            }
        }
        let Some(seat) = seat else {
            return (false, format!("no lead ({why}) and no home-room fallback post is available in fleet 0.1 yet"));
        };
        let told = self.reads.tell.as_ref().map_or_else(|| Err("no delivery is bound".to_owned()), |t| t(&seat, row, &format!("plan-lead-tick@{}", at as i64)));
        match told {
            Ok(()) => (true, format!("told {seat}")),
            Err(e) => (false, format!("the DM to {seat} was refused: {e}")),
        }
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let polled = self.poll(&s, now);
        let every = self.every_s(&s);
        let clamped = if every.is_finite() { every.clamp(60.0, 86_400.0) } else { 3600.0 };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(clamped));
        match (polled, &self.last) {
            (Some(true), _) => Outcome::Changed,
            (Some(false), Some((_, why))) => Outcome::Failed(why.clone()),
            _ => Outcome::Unchanged,
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn tick_run_does_not_panic_on_huge_tick_s() {
        struct Probe {
            tick: Tick,
            tx: std::sync::mpsc::Sender<bool>,
        }
        impl Body for Probe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.tick.run(ctx)
                }));
                let ok = res.is_ok();
                let _ = self.tx.send(ok);
                res.unwrap_or_else(|_| Outcome::Failed("panicked".into()))
            }
        }

        let dir = std::env::temp_dir().join(format!("g5-w3-planlead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"runnext.tick_first_s": 0, "runnext.tick_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let bones = fleetd_bones::Bones::start(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tick = Tick::new(&dir, Reads::default());
        bones
            .mount(
                PASS_ID,
                fleetd_bones::clock::Mount {
                    inputs: vec![],
                    due_in: Some(Duration::ZERO),
                    at_start: false,
                    doc: "hardening w3 planlead probe".into(),
                    body: Box::new(Probe { tick, tx }),
                },
            )
            .unwrap();
        let ok = rx.recv_timeout(Duration::from_secs(10)).expect("probe ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "planlead Tick::run must not panic on huge tick_s");
    }

    #[test]
    fn unset_plan_project_skips_cleanly_once_and_set_project_sends() {
        let dir = std::env::temp_dir().join(format!("g5-planlead-unset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Default settings: runnext.plan_project="" and runnext.tick_seat=""
        std::fs::write(dir.join(crate::settings::OVERRIDES), json!({"runnext.tick_first_s": 0}).to_string()).unwrap();
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let told_c = told.clone();
        let mut tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|proj| Ok(format!("{proj}-lead")))),
            tell: Some(Arc::new(move |seat, _row, _key| {
                told_c.lock().unwrap().push(seat.to_owned());
                Ok(())
            })),
            ..Reads::default()
        });
        assert_eq!(tick.poll(&s, 1000.0), None, "unset plan_project must skip cleanly (not fail)");
        assert!(tick.skipped_unset_said);
        assert!(tick.last.as_ref().unwrap().1.contains("runnext.plan_project"));
        assert_eq!(tick.every_s(&s), 3600.0, "unset skip backs off to hourly tick_s");
        assert_eq!(tick.poll(&s, 4600.0), None);
        assert!(told.lock().unwrap().is_empty());

        // Configured plan_project sends to the project's lead and clears the skip latch.
        std::fs::write(
            dir.join(crate::settings::OVERRIDES),
            json!({"runnext.tick_first_s": 0, "runnext.plan_project": "alpha"}).to_string(),
        )
        .unwrap();
        let s2 = Settings::load(&dir).unwrap();
        assert_eq!(tick.poll(&s2, 8200.0), Some(true));
        assert!(!tick.skipped_unset_said);
        assert_eq!(told.lock().unwrap().as_slice(), &["alpha-lead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
