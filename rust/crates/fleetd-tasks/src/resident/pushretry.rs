//! `timer:pass:owner-push-retry` — the push-retry leg of gen3's `Batch` (fleetd/ownerqueue.py:1269 @8080922c11):
//! a card whose owner push did not leave is pushed again, inside the window, until it leaves or is answered.
//!
//! gen3 `Batch.flush` (:1319): the backlog is `_claim_backlog` (:729) — open rows, not filed by the owner, not yet
//! reached, sorted (ts,id) — pushed as ONE batch; when the push fails, the timer re-arms at `decide.push_retry_s`
//! (:1333, :1347). `boot()` (:1296) arms the same window at start, so a push a crash cut off goes again. gen5 has no
//! adoption (`decide.adopt*` absent), so the backlog is the unreached cards alone. The CLI door pushes its ONE card
//! inline (owner/cards.rs) and stamps the reach itself; this pass is the retry leg: a card whose push did not leave is
//! open, not filed by the owner, and unstamped (`owner_pushed_ts` null), and each owed card gets at most one push per
//! `decide.push_retry_s` window through the door's own body arm (gen3 pushed the backlog as one batch; gen5 has no
//! consolidation — a documented divergence, not a missing one). gen3's quiet-window arm (`note`,
//! `decide.push_quiet_s`/`push_max_wait_s`) has no gen5 settings and no gen5 reader: this pass is the retry leg alone.
//!
//! Periodic on the look clock (`"clock": "look"` in `ledger/duty5.jsonl`), with no file inputs: `settings.json` writes
//! never wake the pass, and curl I/O never stalls the main `bones-clock` thread. Each card's retry cooldown
//! (`decide.push_retry_s`) is enforced against its revision timestamp, this pass's in-memory attempt map, and the
//! durable `.state/owner-pushes.jsonl` record so restarts and adjacent ticks never duplicate pushes inside the window.
//! After a push succeeds, the pass takes the ledger lock, re-reads the current row, and stamps `owner_pushed_ts` only
//! when the card is still open, at the same revision, and still unstamped.
//!
//! The boot arm is the mount's `due_in` with `at_start: false` (gen3 `Batch.boot()`, ownerops.py:376): the first run
//! reads the settings and the ledger, and pushes whatever the tree already owes.

use super::PushRetry;
use crate::ledger::Row;
use crate::owner::cards;
use crate::settings::{count, text};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use fleetd_chat::owner_cards::{card_rev, filed_by_owner, now_ts, pushed, s, Cards, CLAIM};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::parse_ts_epoch;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

pub const PASS: &str = "timer:pass:owner-push-retry";
const RETRY_DEFAULT_S: u64 = 300;

/// The two settings the pass reads, each under its own key with gen3's default when the key is absent or does not
/// read (the shared lenient reader, `values`): a retry that guesses a ledger or a window is worse than none, but a
/// settings file that does not decode must not stop the arm — gen3's own defaults are the floor.
struct Knobs {
    decisions_file: String,
    retry: Duration,
}

impl Knobs {
    fn from(v: &Map<String, Value>) -> Self {
        let decisions_file =
            text(v, "owner.decisions_file", "owner-decisions.jsonl").unwrap_or_else(|_| "owner-decisions.jsonl".to_owned());
        let retry_s = count(v, "decide.push_retry_s", RETRY_DEFAULT_S, 1, 86_400).unwrap_or(RETRY_DEFAULT_S);
        Self { decisions_file, retry: Duration::from_secs(retry_s) }
    }
}

/// gen3 `_unreached_open` (:718) + `_claim_backlog` (:729), minus adoption (gen5 has none): the open cards this tree
/// owes a push, oldest first — open, never a card the owner filed to a seat (its push would tell him about his own
/// request), and not yet reached (`owner_pushed_ts` null — gen5 files cards unclaimed and the door stamps the reach
/// only when a push leaves, so an unstamped open card is exactly a card whose push did not take).
fn owed<'a>(rows: impl Iterator<Item = &'a Row>) -> Vec<Row> {
    let mut out: Vec<Row> = rows
        .filter(|r| s(r, "status") == "open" && !filed_by_owner(r) && !pushed(r))
        .cloned()
        .collect();
    out.sort_by(|a, b| (s(a, "ts"), s(a, "id")).cmp(&(s(b, "ts"), s(b, "id"))));
    out
}

/// The card's current-revision timestamp as UTC epoch seconds (`rev_ts`, falling back to `last_updated` then `ts`).
fn card_epoch(row: &Row) -> Option<f64> {
    ["rev_ts", "last_updated", "ts"]
        .into_iter()
        .find_map(|k| row.get(k).and_then(Value::as_str).and_then(parse_ts_epoch))
}

/// Latest durable push attempt epoch (`at`) per card id from `<root>/.state/owner-pushes.jsonl` (duty 14's ledger).
/// An absent file means no prior attempts; an unreadable existing file is returned as an error so the pass fails closed.
fn durable_attempts(root: &Path, ids: &HashSet<&str>) -> Result<HashMap<String, f64>, String> {
    let mut latest = HashMap::new();
    if ids.is_empty() {
        return Ok(latest);
    }
    let path = root.join(".state").join("owner-pushes.jsonl");
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match open_no_follow(&path, &mut opts, false) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(latest),
        Err(e) => return Err(format!("the owner-pushes ledger cannot be read ({}): {e}", path.display())),
    };
    for line in BufReader::new(file).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => return Err(format!("the owner-pushes ledger cannot be read ({}): {e}", path.display())),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(reference) = row.get("ref").and_then(Value::as_str) else {
            continue;
        };
        if !ids.contains(reference) {
            continue;
        }
        if row.get("kind").and_then(Value::as_str).is_some_and(|k| k != "decision") {
            continue;
        }
        let Some(at) = row.get("at").and_then(Value::as_f64).filter(|v| v.is_finite()) else {
            continue;
        };
        latest
            .entry(reference.to_owned())
            .and_modify(|prev: &mut f64| {
                if at > *prev {
                    *prev = at;
                }
            })
            .or_insert(at);
    }
    Ok(latest)
}

/// gen3 `Batch.flush` (:1319): push each owed card past its cooldown, lock+re-read before stamping, re-arm.
/// Never raises into the clock: a notifier must not break a pass.
struct Tick {
    root: std::path::PathBuf,
    configured: Box<dyn Fn() -> bool + Send + Sync>,
    push: PushRetry,
    last_attempt: HashMap<(String, Option<i64>), f64>,
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let v = super::values(&self.root);
        let knobs = Knobs::from(&v);
        if !(self.configured)() {
            // gen3 Batch.flush (:1328): an unconfigured notifier has no backlog; nothing runs. The arm still re-arms,
            // so a configured notifier later is caught.
            ctx.wake_in(knobs.retry);
            return Outcome::Unchanged;
        }
        // The door reads the ledger under the settings' bounds (settings.rs:682); the pass reads it the same way, the
        // settings' named defaults when the file does not decode.
        let bounds = crate::settings::Settings::from_values(&v).map(|st| st.ledger).unwrap_or_default();
        let mut card_book = Cards::new(self.root.join(&knobs.decisions_file), bounds);
        if card_book.book.read().is_err() {
            // gen3 Batch.flush (:1329-1334): a backlog that cannot be read re-arms at push_retry_s and returns 0.
            ctx.wake_in(knobs.retry);
            return Outcome::Failed("the decisions ledger cannot be read; retries wait".into());
        }
        self.last_attempt.retain(|(id, _), _| {
            card_book
                .book
                .rows
                .get(id)
                .is_some_and(|r| s(r, "status") == "open" && !filed_by_owner(r) && !pushed(r))
        });
        let backlog = owed(card_book.book.rows.values());
        if backlog.is_empty() {
            // gen3 Batch: "nothing runs when no card waits". The re-arm is this pass's own (periodic): a card whose
            // inline push failed has no file event to wake on, so the deadline is the only arm.
            ctx.wake_in(knobs.retry);
            return Outcome::Unchanged;
        }
        let now = super::secs(ctx.now);
        let retry_s = knobs.retry.as_secs_f64();
        let backlog_ids: HashSet<&str> = backlog.iter().map(|r| s(r, "id")).collect();
        let durable = match durable_attempts(&self.root, &backlog_ids) {
            Ok(map) => map,
            Err(why) => {
                ctx.wake_in(knobs.retry);
                return Outcome::Failed(why);
            }
        };
        let mut changed = false;
        for row in &backlog {
            let id = s(row, "id");
            let rev = card_rev(row);
            let key = (id.to_owned(), rev);
            // Enforce decide.push_retry_s cooldown against:
            // 1. card's own rev_ts/last_updated/ts (prevents immediate re-push right after file/revise),
            // 2. this pass's in-memory last attempt for (id, rev),
            // 3. durable .state/owner-pushes.jsonl attempts (survives restarts).
            if card_epoch(row).is_some_and(|ts| now - ts < retry_s)
                || self.last_attempt.get(&key).is_some_and(|&ts| now - ts < retry_s)
                || durable.get(id).is_some_and(|&ts| now - ts < retry_s)
            {
                continue;
            }
            self.last_attempt.insert(key.clone(), now);
            // gen3 flush (:1337-1341): title/kind/source/ref as the door's push; ref is the card id (one card per
            // push here, so gen3's joined-ids ref is the id itself). The body is the door's own one-card arm.
            if (self.push)(
                &cards::card_push_body(row),
                "fleet decision",
                "decision",
                "decision-cards",
                Some(id),
            ) {
                // gen3 `_record_reached` (:753): take the writer lock, re-read the current row, and stamp only if the
                // card is still open, at the same revision, and still unstamped (matches owner/cards.rs:292-305 so a
                // concurrent verdict, withdrawal, dismissal, or revision is never overwritten or resurrected).
                if let Some(_held) = card_book.book.lock() {
                    if card_book.book.read().is_ok() {
                        if let Some(current) = card_book.book.rows.get(id).cloned() {
                            if s(&current, "status") == "open" && card_rev(&current) == rev && !pushed(&current) {
                                let ts = now_ts();
                                let mut stamped = current;
                                stamped.insert("owner_pushed_ts".into(), json!(ts));
                                stamped.insert(CLAIM.into(), Value::Null);
                                stamped.insert("last_updated".into(), json!(ts));
                                if card_book.book.append(&stamped) {
                                    self.last_attempt.remove(&key);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        // gen3 flush (:1344-1347): a push that did not take re-arms at push_retry_s. This pass is periodic, so it
        // re-arms either way while the front is up — the arm never sleeps on a card the door left unstamped.
        ctx.wake_in(knobs.retry);
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// Mount the retry pass on `bones`, bound to the decisions ledger under `root` (the front's global dir — the same
/// file the door writes). The closures are the front's owner notifier seam (`owner::OwnerNotifier`, bound over the
/// front's `Arc<FrontOwnerNotifier>`), so the retry pushes through the SAME notifier the door uses — there is no
/// second notifier (fleetd-front lib.rs, the retry mount).
pub fn mount(
    bones: &Bones,
    root: &Path,
    configured: Box<dyn Fn() -> bool + Send + Sync>,
    push: PushRetry,
) -> Result<(), String> {
    // The boot arm (gen3 `Batch.boot()`, ownerops.py:376): read `decide.push_retry_s` via the lenient per-key reader
    // so an unrelated invalid setting does not reset the boot window to 300 s.
    let retry = Knobs::from(&super::values(root)).retry;
    bones
        .mount(
            PASS,
            Mount {
                inputs: Vec::new(),
                due_in: Some(retry),
                at_start: false,
                doc: "the owner-push retry arm: an open unpushed decision card whose push did not leave is pushed again inside the window".into(),
                body: Box::new(Tick {
                    root: root.to_path_buf(),
                    configured,
                    push,
                    last_attempt: HashMap::new(),
                }),
            },
        )
        .map_err(|e| format!("duty 8 owner-push-retry: {e}"))
}
