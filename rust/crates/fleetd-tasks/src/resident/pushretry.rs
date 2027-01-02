//! The backlog is the open cards not filed by the owner and unstamped (`owner_pushed_ts` null), so nothing is lost over
//! a restart. After a push leaves, the pass takes the ledger lock, re-reads each row, and stamps it only when it is
//! still open, at the same revision, and still unstamped. It runs on the look clock: curl I/O never stalls
//! `bones-clock`, and `settings.json` writes never wake it.

use super::PushRetry;
use crate::ledger::Row;
use crate::owner::cards;
use crate::settings::text;
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use fleetd_chat::owner_cards::{card_rev, filed_by_owner, now_ts, pushed, s, Cards, CLAIM};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::oncall::call_is_open;
use fleetd_infra::time::{parse_ts_epoch, safe_duration_secs};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

pub const PASS: &str = "timer:pass:owner-push-retry";
const RETRY_DEFAULT_S: u64 = 300;
const QUIET_DEFAULT_S: u64 = 30;
const MAX_WAIT_DEFAULT_S: u64 = 300;
const PUSH_NAMED_DEFAULT: u64 = 6;

struct Knobs {
    decisions_file: String,
    retry: Duration,
    push_quiet_s: f64,
    push_max_wait_s: f64,
    push_named: usize,
    call_quiet_s: u64,
}

impl Knobs {
    fn from(root: &Path, v: &Map<String, Value>) -> Self {
        let decisions_file =
            text(v, "owner.decisions_file", "owner-decisions.jsonl").unwrap_or_else(|_| "owner-decisions.jsonl".to_owned());
        let mut retry_s = RETRY_DEFAULT_S;
        let mut push_quiet_s = QUIET_DEFAULT_S as f64;
        let mut test_env = std::collections::BTreeMap::new();
        fleetd_infra::scoped_env::apply(root, &mut test_env);
        if let Some(s) = test_env.get("FLEETD_TEST_PUSH_RETRY_S").and_then(|s| s.parse::<u64>().ok()) {
            retry_s = s.clamp(1, 86_400);
        }
        if let Some(s) = test_env.get("FLEETD_TEST_PUSH_QUIET_S").and_then(|s| s.parse::<u64>().ok()) {
            push_quiet_s = s.min(3_600) as f64;
        }
        let push_max_wait_s = MAX_WAIT_DEFAULT_S as f64;
        let push_named = PUSH_NAMED_DEFAULT as usize;
        /// Minutes a voice call stays open after quiet; formerly `console.voice_quiet_end_min`.
        const VOICE_QUIET_END_MIN: u64 = 3;
        let call_quiet_s = fleetd_infra::oncall::unclosed_min(Some(VOICE_QUIET_END_MIN)) * 60;
        Self {
            call_quiet_s,
            decisions_file,
            retry: Duration::from_secs(retry_s),
            push_quiet_s,
            push_max_wait_s,
            push_named,
        }
    }
}

fn batch_push_body(rows: &[&Row], push_named: usize) -> String {
    if rows.len() == 1 {
        return cards::card_push_body(rows[0]);
    }
    let cap = push_named.max(1);
    let mut lines = vec![format!("{} decision cards waiting:", rows.len())];
    for row in rows.iter().take(cap) {
        let id = s(row, "id");
        let title = s(row, "title");
        lines.push(format!("  - {id}: {title}"));
    }
    if rows.len() > cap {
        lines.push(format!("  ... and {} more on the work tab", rows.len() - cap));
    }
    lines.join("\n")
}

fn ready_in(rows: &[&Row], now: f64, quiet_s: f64, max_wait_s: f64) -> f64 {
    let newest = rows.iter().filter_map(|r| card_epoch(r)).reduce(f64::max);
    newest.map_or(0.0, |n| (n + quiet_s).min(oldest_epoch(rows, now) + max_wait_s) - now)
}

fn oldest_epoch(rows: &[&Row], now: f64) -> f64 {
    rows.iter().filter_map(|r| card_epoch(r)).reduce(f64::min).unwrap_or(now)
}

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
        if row.get("kind").and_then(Value::as_str).is_some_and(|k| k != "decision") {
            continue;
        }
        let Some(at) = row.get("at").and_then(Value::as_f64).filter(|v| v.is_finite()) else {
            continue;
        };
        // A batch is recorded as `id,id`.
        for id in reference.split(',').filter(|id| ids.contains(id)) {
            let prev = latest.entry(id.to_owned()).or_insert(at);
            *prev = prev.max(at);
        }
    }
    Ok(latest)
}

struct Tick {
    root: std::path::PathBuf,
    front: std::path::PathBuf,
    configured: Box<dyn Fn() -> bool + Send + Sync>,
    push: PushRetry,
    last_attempt: HashMap<(String, Option<i64>), f64>,
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let v = super::values(&self.root);
        let knobs = Knobs::from(&self.root, &v);
        if !(self.configured)() {
            ctx.wake_in(knobs.retry);
            return Outcome::Unchanged;
        }
        // The door reads the ledger under the settings' bounds (settings.rs:682); the pass reads it the same way, the
        // settings' named defaults when the file does not decode.
        let bounds = crate::settings::Settings::from_values(&v).map(|st| st.ledger).unwrap_or_default();
        let mut card_book = Cards::new(self.root.join(&knobs.decisions_file), bounds);
        if card_book.book.read().is_err() {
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
        // An attempt made before the card's current text was filed is not one of this push: a revision is owed anew.
        let due: Vec<&Row> = backlog
            .iter()
            .filter(|row| {
                let id = s(row, "id");
                let filed = card_epoch(row).unwrap_or(0.0);
                let cooling = |&ts: &f64| ts >= filed && now - ts < retry_s;
                !(self.last_attempt.get(&(id.to_owned(), card_rev(row))).is_some_and(cooling)
                    || durable.get(id).is_some_and(cooling))
            })
            .collect();
        if due.is_empty() {
            ctx.wake_in(knobs.retry);
            return Outcome::Unchanged;
        }
        let mut wait = ready_in(&due, now, knobs.push_quiet_s, knobs.push_max_wait_s);
        let left = oldest_epoch(&due, now) + knobs.push_max_wait_s - now;
        if wait <= 0.0 && left > 0.0 && call_is_open(&self.front, now as u64, knobs.call_quiet_s, 0) {
            wait = knobs.push_quiet_s.max(1.0).min(left);
        }
        if wait > 0.0 {
            ctx.wake_in(safe_duration_secs(wait.max(1.0)));
            return Outcome::Unchanged;
        }
        let ids: Vec<&str> = due.iter().map(|r| s(r, "id")).collect();
        let ids = ids.join(",");
        for row in &due {
            self.last_attempt.insert((s(row, "id").to_owned(), card_rev(row)), now);
        }
        if (self.push)(&batch_push_body(&due, knobs.push_named), "fleet decision", "decision", "decision-cards", Some(&ids)) {
            let _held = match card_book.book.lock() {
                Ok(held) => held,
                Err(why) => {
                    ctx.wake_in(knobs.retry);
                    return Outcome::Failed(unmarked(&ids, &why));
                }
            };
            if card_book.book.read().is_ok() {
                for row in &due {
                    let id = s(row, "id");
                    let rev = card_rev(row);
                    if let Some(current) = card_book.book.rows.get(id).cloned() {
                        if s(&current, "status") == "open" && card_rev(&current) == rev && !pushed(&current) {
                            let ts = now_ts();
                            let mut stamped = current;
                            stamped.insert("owner_pushed_ts".into(), json!(ts));
                            stamped.insert(CLAIM.into(), Value::Null);
                            stamped.insert("last_updated".into(), json!(ts));
                            if card_book.book.append(&stamped).is_ok() {
                                self.last_attempt.remove(&(id.to_owned(), rev));
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        ctx.wake_in(knobs.retry);
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// What the pass says when a push left and the lock to mark it was not had: the mark is what ends the retries.
fn unmarked(ids: &str, why: &str) -> String {
    format!("the push for {ids} left but is not marked, so it will be pushed again: {why}")
}

/// Mount the retry pass on `bones`, bound to the decisions ledger under `root` (the front's global dir — the same
/// file the door writes), `front` is where the console keeps its call sheets. The closures are the front's owner notifier seam (`owner::OwnerNotifier`, bound over the
/// front's `Arc<FrontOwnerNotifier>`), so the retry pushes through the SAME notifier the door uses — there is no
/// second notifier (fleetd-front lib.rs, the retry mount).
pub fn mount(
    bones: &Bones,
    root: &Path,
    front: &Path,
    configured: Box<dyn Fn() -> bool + Send + Sync>,
    push: PushRetry,
) -> Result<(), String> {
    let knobs = Knobs::from(root, &super::values(root));
    let boot = knobs.retry.min(safe_duration_secs(knobs.push_quiet_s.max(1.0)));
    bones
        .mount(
            PASS,
            Mount {
                inputs: vec![Input::File(root.join(&knobs.decisions_file))],
                due_in: Some(boot),
                at_start: false,
                doc: "the owner's decision cards: one push for those filed close together, held while his call is open, sent again when it did not leave".into(),
                body: Box::new(Tick {
                    root: root.to_path_buf(),
                    front: front.to_path_buf(),
                    configured,
                    push,
                    last_attempt: HashMap::new(),
                }),
            },
        )
        .map_err(|e| format!("duty 8 owner-push-retry: {e}"))
}
