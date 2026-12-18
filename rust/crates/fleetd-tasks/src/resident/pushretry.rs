//! Periodic on the look clock (`"clock": "look"` in `ledger/duty5.jsonl`), with no file inputs: `settings.json` writes
//! never wake the pass, and curl I/O never stalls the main `bones-clock` thread. Each card's retry cooldown
//! (`decide.push_retry_s`) is enforced against its revision timestamp, this pass's in-memory attempt map, and the
//! durable `.state/owner-pushes.jsonl` record so restarts and adjacent ticks never duplicate pushes inside the window.
//! After a push succeeds, the pass takes the ledger lock, re-reads the current row, and stamps `owner_pushed_ts` only
//! when the card is still open, at the same revision, and still unstamped.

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
const QUIET_DEFAULT_S: u64 = 30;
const MAX_WAIT_DEFAULT_S: u64 = 300;
const PUSH_NAMED_DEFAULT: u64 = 6;

struct Knobs {
    decisions_file: String,
    retry: Duration,
    push_quiet_s: f64,
    push_max_wait_s: f64,
    push_named: usize,
}

impl Knobs {
    fn from(v: &Map<String, Value>) -> Self {
        let decisions_file =
            text(v, "owner.decisions_file", "owner-decisions.jsonl").unwrap_or_else(|_| "owner-decisions.jsonl".to_owned());
        let retry_s = count(v, "decide.push_retry_s", RETRY_DEFAULT_S, 1, 86_400).unwrap_or(RETRY_DEFAULT_S);
        let push_quiet_s = count(v, "decide.push_quiet_s", QUIET_DEFAULT_S, 0, 3_600).unwrap_or(QUIET_DEFAULT_S) as f64;
        let push_max_wait_s = count(v, "decide.push_max_wait_s", MAX_WAIT_DEFAULT_S, 0, 86_400).unwrap_or(MAX_WAIT_DEFAULT_S) as f64;
        let push_named = count(v, "decide.push_named", PUSH_NAMED_DEFAULT, 1, 100).unwrap_or(PUSH_NAMED_DEFAULT) as usize;
        Self {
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

/// Whether a batch of due cards is ready to push now under `decide.push_quiet_s` and `decide.push_max_wait_s`:
/// returns true once the newest card has been quiet for `push_quiet_s` OR the oldest card has waited `push_max_wait_s`.
fn batch_ready(rows: &[&Row], now: f64, quiet_s: f64, max_wait_s: f64) -> bool {
    if rows.len() <= 1 || quiet_s <= 0.0 {
        return true;
    }
    let oldest = rows.iter().filter_map(|r| card_epoch(r)).reduce(f64::min);
    let newest = rows.iter().filter_map(|r| card_epoch(r)).reduce(f64::max);
    match (oldest, newest) {
        (Some(o), Some(n)) => (now - n) >= quiet_s || (now - o) >= max_wait_s,
        _ => true,
    }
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
        let due: Vec<&Row> = backlog
            .iter()
            .filter(|row| {
                let id = s(row, "id");
                let rev = card_rev(row);
                let key = (id.to_owned(), rev);
                !(card_epoch(row).is_some_and(|ts| now - ts < retry_s)
                    || self.last_attempt.get(&key).is_some_and(|&ts| now - ts < retry_s)
                    || durable.get(id).is_some_and(|&ts| now - ts < retry_s))
            })
            .collect();
        if due.len() > 1 && !batch_ready(&due, now, knobs.push_quiet_s, knobs.push_max_wait_s) {
            ctx.wake_in(knobs.retry);
            return Outcome::Unchanged;
        }
        let batch_body = if due.len() > 1 {
            Some(batch_push_body(&due, knobs.push_named))
        } else {
            None
        };
        if let Some(body) = batch_body {
            let ids_ref: Vec<&str> = due.iter().map(|r| s(r, "id")).collect();
            for row in &due {
                self.last_attempt.insert((s(row, "id").to_owned(), card_rev(row)), now);
            }
            if (self.push)(&body, "fleet decision", "decision", "decision-cards", Some(&ids_ref.join(","))) {
                if let Some(_held) = card_book.book.lock() {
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
                                    if card_book.book.append(&stamped) {
                                        self.last_attempt.remove(&(id.to_owned(), rev));
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else if let Some(row) = due.first().copied() {
            let id = s(row, "id");
            let rev = card_rev(row);
            let key = (id.to_owned(), rev);
            self.last_attempt.insert(key.clone(), now);
            if (self.push)(
                &cards::card_push_body(row),
                "fleet decision",
                "decision",
                "decision-cards",
                Some(id),
            ) {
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

#[cfg(test)]
mod decide_batch_settings_tests {
    use super::*;

    fn mk_card(id: &str, title: &str, ts_iso: &str) -> Row {
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("title".into(), json!(title));
        m.insert("ts".into(), json!(ts_iso));
        m.insert("status".into(), json!("open"));
        m
    }

    #[test]
    fn knobs_read_push_quiet_max_wait_and_named_and_gate_batch() {
        let mut v = Map::new();
        v.insert("decide.push_quiet_s".into(), json!(45));
        v.insert("decide.push_max_wait_s".into(), json!(120));
        v.insert("decide.push_named".into(), json!(2));
        let k = Knobs::from(&v);
        assert_eq!(k.push_quiet_s, 45.0);
        assert_eq!(k.push_max_wait_s, 120.0);
        assert_eq!(k.push_named, 2);

        let c1 = mk_card("c1", "First", "2026-12-17T00:00:00Z");
        let c2 = mk_card("c2", "Second", "2026-12-17T00:01:00Z");
        let c3 = mk_card("c3", "Third", "2026-12-17T00:01:10Z");
        let rows = [&c1, &c2, &c3];
        let body = batch_push_body(&rows, k.push_named);
        assert!(body.contains("c1: First") && body.contains("c2: Second"));
        assert!(!body.contains("c3: Third"), "decide.push_named=2 caps named cards: {body}");
        assert!(body.contains("1 more"), "{body}");

        let base = parse_ts_epoch("2026-12-17T00:00:00Z").unwrap();
        // At t=+80s: newest is 10s ago (< 45s quiet) and oldest is 80s ago (< 120s max_wait) -> holds
        assert!(!batch_ready(&rows, base + 80.0, k.push_quiet_s, k.push_max_wait_s));
        // At t=+115s: newest is 45s ago (>= 45s quiet) -> fires
        assert!(batch_ready(&rows, base + 115.0, k.push_quiet_s, k.push_max_wait_s));
        // At t=+120s with even fresher card: oldest hit 120s max_wait -> fires
        let c4 = mk_card("c4", "Fresh", "2026-12-17T00:01:55Z");
        let rows2 = [&c1, &c4];
        assert!(batch_ready(&rows2, base + 120.0, k.push_quiet_s, k.push_max_wait_s));
    }
}
