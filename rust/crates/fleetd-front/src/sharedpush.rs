//! `timer:pass:shared-owner-push`: hands committed shared-room `Commit.tell` rows that name this
//! Fleet's owner (`OWNER`) on to the console's ONE push (`fleetd-actuators::notify_cli::owner_push`
//! -> `HubLeg` -> `fleetd-console/src/push.rs::PushHub`), with the same voice-call quiet hold,
//! retry cooldown, `notify.phone_kinds` / `console.push_enabled` / `notify.phone` / `alive.notifications`
//! switches, and durable once-per-row memory across restarts. It is also the clock of the shared rooms: once an hour it
//! ends the questions nobody answered in their project's time, and when a Fleet's visit is over it clears up after it. Zero syscalls while `chat.shared_rooms` is empty.

use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::oncall::{call_is_open, unclosed_min};
use fleetd_infra::time::safe_duration_secs;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const PASS: &str = "timer:pass:shared-owner-push";
const SOURCE: &str = "shared-rooms";
const KIND: &str = "decision";
const RETRY_DEFAULT_S: u64 = 300;
const CALL_HOLD_STEP_S: f64 = 10.0;
const MAX_WAIT_S: f64 = 300.0;
const MAX_TELL_AGE_S: f64 = 86_400.0;
/// How often the questions nobody answered are looked through.
const OLD_CALLS_S: f64 = 3600.0;
/// When clearing up after a visit that did not go is tried again.
const VISIT_AGAIN_S: f64 = 60.0;
/// Minutes a voice call stays open after quiet; formerly `console.voice_quiet_end_min`.
const VOICE_QUIET_END_MIN: u64 = 3;

#[derive(Default)]
struct DurableRef {
    settled: bool,
    latest_at: f64,
}

/// Read `<global>/.state/owner-pushes.jsonl` for durable `shared-rooms` push history on `refs`.
/// Absent file => empty map; unreadable existing file fails closed so restarts never double-push.
fn durable_refs(global: &Path, refs: &HashSet<&str>) -> Result<HashMap<String, DurableRef>, String> {
    let mut out = HashMap::new();
    if refs.is_empty() {
        return Ok(out);
    }
    let path = fleetd_actuators::notify_cli::ledger_path(global);
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match open_no_follow(&path, &mut opts, false) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(format!("owner-pushes ledger unreadable ({}): {e}", path.display())),
    };
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| format!("owner-pushes ledger unreadable ({}): {e}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if row.get("source").and_then(Value::as_str) != Some(SOURCE) {
            continue;
        }
        let Some(reference) = row.get("ref").and_then(Value::as_str) else {
            continue;
        };
        if !refs.contains(reference) {
            continue;
        }
        let at = row.get("at").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(0.0);
        let settled = row.get("accepted").and_then(Value::as_bool) == Some(true)
            && matches!(row.get("phase").and_then(Value::as_str), Some("outcome" | "suppressed"));
        let entry = out.entry(reference.to_owned()).or_default();
        entry.settled |= settled;
        entry.latest_at = entry.latest_at.max(at);
    }
    Ok(out)
}

fn retry_s(global: &Path) -> f64 {
    let mut env = BTreeMap::new();
    fleetd_infra::scoped_env::apply(global, &mut env);
    env.get("FLEETD_TEST_PUSH_RETRY_S")
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(RETRY_DEFAULT_S, |s| s.clamp(1, 86_400)) as f64
}

struct SharedPush {
    global: PathBuf,
    state_root: PathBuf,
    shared: Arc<fleetd_chat::fleets::Shared>,
    last_attempt: HashMap<String, f64>,
    old_calls_at: f64,
}

impl Body for SharedPush {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        let mut clock = OLD_CALLS_S;
        if !self.shared.home.projects().is_empty() {
            // A clock set back does not hold it up.
            if (now - self.old_calls_at).abs() >= OLD_CALLS_S {
                self.old_calls_at = now;
                if let Err(why) = self.shared.home.end_old_calls((now * 1000.0) as u64) {
                    eprintln!("{PASS}: old questions stay open: {why}");
                }
            }
            match self.shared.end_visits() {
                Ok(next) => clock = next.map_or(clock, |ms| clock.min((ms as f64 / 1000.0 - now).max(1.0))),
                Err(why) => {
                    eprintln!("{PASS}: a visit is over and not cleared up yet: {why}");
                    clock = VISIT_AGAIN_S;
                }
            }
            ctx.wake_in(safe_duration_secs(clock));
        }
        let pending = self.shared.home.pending_owner_tells();
        if pending.is_empty() {
            self.last_attempt.clear();
            return Outcome::Unchanged;
        }
        let retry = retry_s(&self.global);
        let pages: Vec<String> = pending.iter().map(|t| t.page()).collect();
        let ref_set: HashSet<&str> = pages.iter().map(String::as_str).collect();
        let durable = match durable_refs(&self.global, &ref_set) {
            Ok(map) => map,
            Err(why) => {
                ctx.wake_in(safe_duration_secs(retry.min(clock)));
                return Outcome::Failed(why);
            }
        };

        let mut mark_done: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut to_send = Vec::new();
        for (tell, page) in pending.into_iter().zip(pages) {
            let already = durable.get(&page).is_some_and(|d| d.settled);
            let expired = tell.at > 0 && now - (tell.at as f64 / 1000.0) > MAX_TELL_AGE_S;
            if already || expired {
                self.last_attempt.remove(&tell.entry_id);
                mark_done.entry(tell.project_id).or_default().push(tell.entry_id);
            } else {
                to_send.push((tell, page));
            }
        }

        let mut next_wake: Option<f64> = None;
        let mut bump_wake = |s: f64| {
            let s = s.max(1.0);
            next_wake = Some(next_wake.map_or(s, |cur: f64| cur.min(s)));
        };

        if !to_send.is_empty() {
            if fleetd_actuators::notify_cli::owner_unreachable_note(&self.global).is_some() {
                bump_wake(retry);
            } else {
                let call_quiet_s = unclosed_min(Some(VOICE_QUIET_END_MIN)) * 60;
                let on_call = call_is_open(&self.state_root, now as u64, call_quiet_s, 0);
                for (tell, page) in to_send {
                    let cooling = |ts: f64| now - ts < retry;
                    if let Some(&ts) = self.last_attempt.get(&tell.entry_id).filter(|&&ts| cooling(ts)) {
                        bump_wake(retry - (now - ts));
                        continue;
                    }
                    if let Some(d) = durable.get(&page).filter(|d| d.latest_at > 0.0 && cooling(d.latest_at)) {
                        bump_wake(retry - (now - d.latest_at));
                        continue;
                    }
                    let created_s = if tell.at > 0 { tell.at as f64 / 1000.0 } else { now };
                    let left = created_s + MAX_WAIT_S - now;
                    if on_call && left > 0.0 {
                        bump_wake(CALL_HOLD_STEP_S.min(left));
                        continue;
                    }
                    let (title, body) = tell.push_title_and_body();
                    self.last_attempt.insert(tell.entry_id.clone(), now);
                    if fleetd_actuators::notify_cli::owner_push(&self.global, &body, &title, KIND, SOURCE, Some(&page)) {
                        self.last_attempt.remove(&tell.entry_id);
                        mark_done.entry(tell.project_id).or_default().push(tell.entry_id);
                    } else {
                        bump_wake(retry);
                    }
                }
            }
        }

        let mut changed = false;
        for (pid, ids) in mark_done {
            if self.shared.home.mark_owner_told(&pid, &ids).unwrap_or(false) {
                changed = true;
            }
        }
        if let Some(wait) = next_wake {
            ctx.wake_in(safe_duration_secs(wait.min(clock)));
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }
}

pub fn mount(
    bones: &Arc<fleetd_bones::Bones>,
    global: &Path,
    state_root: &Path,
    chat: Arc<fleetd_chat::ChatDuty>,
) -> Result<(), String> {
    let Some(shared) = chat.shared() else {
        return Ok(());
    };
    // Weak ref avoids an Arc cycle between Bones (holding this pass) and SharedRooms (holding the sink).
    let wake = Arc::downgrade(bones);
    shared.home.bind_owner_tell(Arc::new(move |_| {
        if let Some(b) = wake.upgrade() {
            let _ = b.ask(PASS);
        }
    }));
    bones
        .mount(
            PASS,
            Mount {
                inputs: vec![Input::File(global.join("settings.json")), Input::File(fleetd_chat::fleets::fleets_book_path(state_root))],
                due_in: None,
                at_start: true,
                doc: "shared-room rows whose Commit.tell names the owner go through the console's one push, once each, held during his call".into(),
                body: Box::new(SharedPush {
                    global: global.to_path_buf(),
                    state_root: state_root.to_path_buf(),
                    shared,
                    last_attempt: HashMap::new(),
                    old_calls_at: 0.0,
                }),
            },
        )
        .map_err(|e| format!("duty 9 shared-owner-push: {e}"))
}
