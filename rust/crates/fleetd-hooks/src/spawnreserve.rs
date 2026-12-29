//! A launch of a spawn tool takes one lane under the record's lock before it is admitted ([`reserve`]: prune the
//! expired, refuse at the cap, else add this launch's take). Its `id` is the harness's `tool_use_id` when the payload
//! carries one, else a random token. Only a refused or undelivered answer releases immediately. A delivered
//! allow holds its lane until the matching transcript appears or the TTL expires.
//!
//! FAIL OPEN, NEVER A REFUSAL: a record that does not read or lock is `Err(why)`; `reserve` then admits unreserved,
//! exactly as an unread cap admits.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use fleetd_infra::crypto::random_bytes;
use fleetd_infra::spawnreserve::{under_lock, Take, RESERVATION_TTL_S, RESERVE_LANES_ENABLED};
use serde_json::{Map, Value};

/// Whether the payload carries a real harness `tool_use_id` that can be correlated with a subagent record or
/// `PostToolUse`/`PostToolUseFailure` completion. Calls without one (e.g. dry policy probes) must not write an
/// un-settleable row lock.
pub fn has_tool_use_id(payload: &Map<String, Value>) -> bool {
    payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && s.len() <= 128)
}

/// Check whether any live take currently holds a row in `rows`, without inserting a new take.
pub fn busy_row(
    state_root: &std::path::Path,
    rows: &[String],
    ttl: f64,
    at: f64,
) -> Result<Option<(String, String)>, String> {
    if rows.is_empty() {
        return Ok(None);
    }
    let live = fleetd_infra::spawnreserve::takes(state_root, ttl, at)?;
    for row in rows {
        if let Some((held, existing)) = live.iter().find_map(|t| t.conflicting_row(row).map(|h| (h, t))) {
            return Ok(Some((held.to_owned(), existing.owner_words())));
        }
    }
    Ok(None)
}

/// Whether the take of this call ends with its helper's own record: the record is found by the harness's call id under
/// the transcript folder Claude Code names. Antigravity's `toolCall` helpers write no such record.
pub fn settles_by_record(payload: &Map<String, Value>) -> bool {
    has_tool_use_id(payload) && session_root(payload).is_some() && !payload.contains_key("toolCall")
}

/// This launch's take id: the harness's `tool_use_id` when it names one, else a random token.
fn take_id(payload: &Map<String, Value>) -> String {
    payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(fresh_id)
}

fn fresh_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let rand = random_bytes::<6>().map(|b| b.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap_or_default();
    format!("spawn-{}-{}-{rand}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

/// The session transcript folder the census walks (`<projects>/<session id>/subagents`), from the call's
/// `transcript_path`: `<dir>/<session>.jsonl` names `<dir>/<session>/subagents`. None when the payload names none.
fn session_root(payload: &Map<String, Value>) -> Option<String> {
    let transcript = std::path::Path::new(payload.get("transcript_path").and_then(Value::as_str)?);
    let stem = transcript.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    Some(transcript.parent()?.join(stem).join("subagents").to_string_lossy().into_owned())
}

/// The TTL and whether the reservation is on.
pub fn knobs(_settings: &BTreeMap<String, Value>) -> (bool, f64) {
    (RESERVE_LANES_ENABLED, RESERVATION_TTL_S)
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReserveRowResult {
    Reserved(Take),
    /// This very call already holds its place (one call asked twice): no second take, and nothing to give back.
    Held,
    RowBusy { row: String, holder: String },
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Login {
    /// The places that number leaves over the asking seat's own cap.
    pub spare: i64,
    /// The other agents of the login, each with the instant of the count its cap was worked out from.
    pub siblings: BTreeMap<String, Option<f64>>,
}

impl Login {
    pub fn of(limit: &Value) -> Option<Login> {
        let login = limit.get("login")?;
        Some(Login {
            spare: login.get("spare")?.as_i64()?,
            siblings: login.get("siblings")?.as_object()?.iter().map(|(name, at)| (name.to_lowercase(), at.as_f64())).collect(),
        })
    }

    /// Both launch doors call this under the book lock. `held` already includes the asking seat's own takes;
    /// `cap` is the spawn limit from which the planner calculated `spare`, not a narrower live door verdict.
    pub fn full(&self, takes: &BTreeMap<String, Take>, held: i64, cap: i64) -> bool {
        held.saturating_add(self.started(takes)) >= cap.saturating_add(self.spare)
    }

    /// The siblings' starts no count holds yet: taken after their last count.
    fn started(&self, takes: &BTreeMap<String, Take>) -> i64 {
        let fresh = |t: &&Take| {
            let counted = t.seat.as_deref().and_then(|seat| self.siblings.get(&seat.to_lowercase()));
            counted.is_some_and(|at| at.is_none_or(|at| t.at >= at))
        };
        takes.values().filter(fresh).count() as i64
    }
}

/// One take of a lane, atomically: prune, check that no live take already holds any row in `rows`, sample the live
/// count, and add this launch's while `live + takes` is under `cap`, all in one critical section under the record's
/// lock.
#[allow(clippy::too_many_arguments)]
pub fn reserve_with_rows(
    state_root: &std::path::Path,
    cap: i64,
    census: impl FnOnce() -> Option<i64>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    rows: &[String],
    kind: Option<&str>,
    ttl: f64,
    at: f64,
) -> Result<ReserveRowResult, String> {
    reserve_counted(state_root, cap, None, |_| census(), payload, seat, rows, kind, ttl, at)
}

/// Pass the already-pruned count to the census so a shadow observer never reopens the book under its lock.
/// With `login`, the siblings' fresh starts count too, so two agents of one login that ask at once never pass its number.
#[allow(clippy::too_many_arguments)]
pub fn reserve_counted(
    state_root: &std::path::Path,
    cap: i64,
    login: Option<&Login>,
    census: impl FnOnce(i64) -> Option<i64>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    rows: &[String],
    kind: Option<&str>,
    ttl: f64,
    at: f64,
) -> Result<ReserveRowResult, String> {
    let explicit_id = has_tool_use_id(payload);
    let take = Take {
        id: take_id(payload),
        at,
        session: payload.get("session_id").and_then(Value::as_str).map(str::to_owned),
        seat: seat.map(str::to_owned),
        root: session_root(payload),
        // Only persist row ownership on takes with a real harness `tool_use_id` that can settle via transcript
        // correlation or `PostToolUse`/`PostToolUseFailure`.
        rows: if explicit_id { rows.to_vec() } else { Vec::new() },
        kind: kind.map(str::to_owned),
    };
    under_lock(&fleetd_infra::spawnreserve::path(state_root), |takes| {
        // Prune first: an expired or recorded take holds no lane, and this is what keeps the file from growing past
        // one TTL's launches.
        takes.retain(|_, t| t.holds(at, ttl));
        for row in rows {
            if let Some((held, existing)) = takes
                .values()
                .filter(|t| t.id != take.id)
                .find_map(|t| t.conflicting_row(row).map(|h| (h, t)))
            {
                return Ok(ReserveRowResult::RowBusy { row: held.to_owned(), holder: existing.owner_words() });
            }
        }
        // A second successful take would give two answers the same release effect.
        // An undelivered retry could then free the original launch's lane.
        if takes.contains_key(&take.id) {
            return Ok(ReserveRowResult::Held);
        }
        // Disk-live subagents (`census()`) and unappeared takes belonging to THIS session/seat are disjoint once
        // appeared takes are pruned above; add them so concurrent launches on top of existing disk-live children
        // never overshoot the cap, and isolate different seats/sessions so one seat's takes never block another.
        let own_held = takes
            .values()
            .filter(|t| t.belongs_to(take.session.as_deref(), take.seat.as_deref()))
            .count() as i64;
        let Some(live) = census(own_held) else { return Ok(ReserveRowResult::Full) };
        let held = live.saturating_add(own_held);
        if held >= cap || login.is_some_and(|l| l.full(takes, held, cap)) {
            return Ok(ReserveRowResult::Full);
        }
        takes.insert(take.id.clone(), take.clone());
        Ok(ReserveRowResult::Reserved(take))
    })?
}

/// One take of a lane, atomically: prune, sample the live count, and add this launch's while `live + takes` is under
/// `cap`, all in one critical section under the record's lock. `Ok(Some(take))` reserved; `Ok(None)` means
/// no take (unread census, duplicate id or full cap). The hook distinguishes an unread sample from a refusal.
/// `Err(why)` reports a record or lock fault.
///
/// `census` is called INSIDE the lock, after the prune and before the decision: a count sampled outside it can be
/// stale by the time the takes are read (A's record appearing after the sample drops A's take and B enters on a
/// count that no longer holds). `live` over the record's own takes is the whole answer the cap is judged on.
pub fn reserve(
    state_root: &std::path::Path,
    cap: i64,
    census: impl FnOnce() -> Option<i64>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    ttl: f64,
    at: f64,
) -> Result<Option<Take>, String> {
    match reserve_with_rows(state_root, cap, census, payload, seat, &[], None, ttl, at)? {
        ReserveRowResult::Reserved(take) => Ok(Some(take)),
        ReserveRowResult::Held | ReserveRowResult::RowBusy { .. } | ReserveRowResult::Full => Ok(None),
    }
}

/// Drop take `id`, once its answer has left. A take already gone (the TTL pruned it, or another release won) is not
/// an error.
pub fn release(state_root: &std::path::Path, id: &str) -> Result<(), String> {
    let path = fleetd_infra::spawnreserve::path(state_root);
    if !path.exists() {
        return Ok(());
    }
    under_lock(&path, |takes| takes.remove(id)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::spawnreserve::takes;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-spawnreserve-{tag}-{}-{}", std::process::id(), fresh_id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A payload for launch `n` whose transcript is `dir`'s own, so the take's `root` (`<dir>/subagents`) is a tree a
    /// test can create and read back: a fixed foreign path would settle every take on the machine's real tree, not
    /// this test's.
    fn payload(n: u64, dir: &std::path::Path) -> Map<String, Value> {
        serde_json::json!({"session_id": "sess-1", "tool_use_id": format!("toolu_{n}"),
               "transcript_path": dir.join("sess-1.jsonl").to_string_lossy()})
        .as_object()
        .unwrap()
        .clone()
    }

    fn now() -> f64 {
        fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64).unwrap_or(0.0)
    }

    /// One racing take with its lock wait retried: a timed-out reservation lock made no take and decided nothing (the
    /// door fails open on it), so it is retried rather than read as a refusal; a lock that stays broken fails here.
    fn take_waiting_out_the_lock(root: &std::path::Path, payload: &Map<String, Value>) -> bool {
        for attempt in 0..8u32 {
            match reserve(root, 3, || Some(0), payload, Some("seat-a"), 120.0, now()) {
                Ok(got) => return got.is_some(),
                Err(why) if why.contains("lock did not answer") && attempt < 7 => {
                    std::thread::park_timeout(std::time::Duration::from_millis(25));
                }
                Err(why) => panic!("reserve attempt {attempt}: {why}"),
            }
        }
        unreachable!("the loop returns or panics")
    }

    /// N launches at once against one cap: each take is exclusive, so exactly `cap` are admitted, never one more.
    /// RED ON THE OLD SOURCE: without the record's lock each of the 8 reads the same empty file and all 8 are
    /// admitted (the census overshoot this cures); the assertion on `admitted` is the tooth that fails then.
    #[test]
    fn concurrent_takes_never_overshoot_the_cap() {
        let root = scratch("concurrent");
        let admitted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let (root, admitted) = (root.clone(), std::sync::Arc::clone(&admitted));
                std::thread::spawn(move || {
                    // The record's lock is held 5 s at most (fleetd_infra::spawnreserve::LOCK_WAIT) while `write_locked` fsyncs
                    // (replace_atomic), so a slowed drive can make one of the 8 racing takes time out on the lock. That fault is the
                    // doors' fail-open case (`Err(_) => (None, None)` in hooks chains.rs), so this launch retries it and keeps racing.
                    if take_waiting_out_the_lock(&root, &payload(n, &root)) {
                        admitted.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(admitted.load(Ordering::SeqCst), 3, "exactly the cap's width is admitted");
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A take past its TTL is pruned by the next read or take, so a launch whose record never appeared frees its lane.
    #[test]
    fn an_expired_take_is_pruned_by_the_next_take() {
        let root = scratch("ttl");
        let at = now();
        assert!(reserve(&root, 2, || Some(0), &payload(1, &root), None, 120.0, at).unwrap().is_some());
        assert_eq!(takes(&root, 120.0, at + 200.0).unwrap().len(), 0, "past its TTL a take is no lane");
        assert!(reserve(&root, 1, || Some(0), &payload(2, &root), None, 120.0, at + 200.0).unwrap().is_some(), "the lane is free again");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A release drops exactly its own take, and a second release of it is not an error.
    #[test]
    fn a_release_drops_its_take_once() {
        let root = scratch("release");
        let take = reserve(&root, 2, || Some(0), &payload(1, &root), None, 120.0, now()).unwrap().unwrap();
        assert_eq!(take.id, "toolu_1");
        release(&root, &take.id).unwrap();
        release(&root, &take.id).unwrap();
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A take whose subagent record appeared in its session's tree stops holding a lane: the census counts it now.
    #[test]
    fn a_take_is_settled_by_its_subagent_record() {
        let root = scratch("settled");
        let at = now();
        let take = reserve(&root, 2, || Some(0), &payload(1, &root), None, 120.0, at).unwrap().unwrap();
        assert_eq!(take.root.as_deref(), Some(root.join("sess-1/subagents").to_str().unwrap()));
        assert_eq!(takes(&root, 120.0, at).unwrap().len(), 1, "no record yet: still holding a lane");
        let tree = root.join("sess-1/subagents");
        std::fs::create_dir_all(&tree).unwrap();
        // A record that is not THIS launch's (no id, another id) never settles it.
        std::fs::write(tree.join("agent-aaa.meta.json"), "{}").unwrap();
        std::fs::write(tree.join("agent-bbb.meta.json"), r#"{"toolUseId":"toolu_other"}"#).unwrap();
        assert_eq!(takes(&root, 120.0, at).unwrap().len(), 1, "another launch's record is not this take's");
        std::fs::write(tree.join("agent-ccc.meta.json"), r#"{"toolUseId":"toolu_1"}"#).unwrap();
        assert_eq!(takes(&root, 120.0, at).unwrap().len(), 1, "the census cannot see metadata alone");
        std::fs::write(tree.join("agent-ccc.jsonl"), "{}\n").unwrap();
        assert!(takes(&root, 120.0, at).unwrap().is_empty(), "the record correlating with this take is in the census now");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A corrupt record is an error, never an empty one: the guard admits with a note, it never reads it as "no takes".
    #[test]
    fn a_corrupt_record_is_unread_not_empty() {
        let root = scratch("corrupt");
        let path = fleetd_infra::spawnreserve::path(&root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        assert!(takes(&root, 120.0, now()).is_err());
        assert!(reserve(&root, 2, || Some(0), &payload(1, &root), None, 120.0, now()).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Disk-live subagents and held takes for the same seat add (not max), and another seat's takes never block this seat.
    #[test]
    fn reserve_adds_disk_live_and_isolates_seats() {
        let root = scratch("add-isolate");
        let at = now();
        // Seat A has 3 live subagents on disk and cap 4: 1st launch fits (3 + 0 < 4), 2nd MUST be refused (3 + 1 >= 4).
        assert!(reserve(&root, 4, || Some(3), &payload(1, &root), Some("seat-a"), 120.0, at).unwrap().is_some());
        assert!(
            reserve(&root, 4, || Some(3), &payload(2, &root), Some("seat-a"), 120.0, at).unwrap().is_none(),
            "second concurrent launch must be refused when disk_live(3) + held(1) == cap(4)"
        );
        // Seat B in a different session with 0 live subagents and cap 1 must NOT be blocked by Seat A's take.
        let payload_b = serde_json::json!({
            "session_id": "sess-b",
            "tool_use_id": "toolu_b1",
            "transcript_path": root.join("sess-b.jsonl").to_string_lossy()
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(
            reserve(&root, 1, || Some(0), &payload_b, Some("seat-b"), 120.0, at).unwrap().is_some(),
            "another seat's reservation must not block seat-b"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
