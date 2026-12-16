//! Duty 9's reach and review-wait clocks: the owner's Gate 4 Row 18 feature asks (PLAN.md "Owner feature asks for gen5",
//! 11:00am PT: "stay reachable (every addressed row reaches the seat whole within chat.reach_s)"; 10:23-10:55am PT:
//! "review-wait is a first-class state with a clock: a review ask past chat.review_reroute_s ... re-routes to a reviewer with
//! free lanes ... with a visible queue position"). Built for gen5, not ported: gen3 has neither clock. First cut on
//! lane/gen5-d9-chat-unified-1207 (65684f2662, owner_asks.rs), re-cut here onto main's chat.wait and owed index.
//!
//! READ. `chat.pending` answers, for the asks its caller sent, each review ask's wait (`review-waiting` or
//! `review-overdue`, its age, its clock and its place in the reviewer's queue) and each addressed row past `chat.reach_s`
//! that never reached its seat.
//!
//! ACT. The resident's beacon pass runs [`sweep`]: an addressed row that has not reached its seat (no wake or delivery
//! cursor of the seat's stands past it: it never rang and was never read) within `chat.reach_s` is typed whole into the
//! seat's pane through the `fleet seat type` door (one row a seat a pass, the oldest first), and when the door refuses, its lead is told how the seat stays
//! reachable on its harness; a review ask past `chat.review_reroute_s` is rerouted once to a reviewer of another family
//! than its author's with a free lane, or its author is told none is free. Each act is latched by row and seat in
//! `<state root>/.state/reach.json` only once it went through, so a refused act is tried again on the next pass and an
//! act that went through is never repeated, across passes and restarts. The first pass a front ever runs (no latch file)
//! takes what is already overdue as its baseline and acts on none of it: a new front never floods the fleet with its
//! backlog. `0` turns either clock off.
//!
//! WHAT IS CHASED. Only a name the roster holds is a seat to reach: a mention of anything else (a machine sender such as
//! `@auto-land`, a unit, a typo) is nobody to wake, and chasing it paged a lead every pass (12-11 05:19Z, row
//! 459616ece203). A row older than `chat.reach_max_age_s` is chased by neither clock, and a meld's outcome that closed the meld
//! ([DONE]) is news, not an ask (12-13 02:04Z, one 8 days old paged a lead); both stay owed and in `chat.pending`. A meld's [HOLD]
//! turn is the poster's "still working" note, not an ask: the sweep leaves it alone, because typing it into a seat's pane reads
//! as the owner speaking in the owner's name (12-15, task/13879: stale [HOLD] rows woke nobody, then `chat.reach_s` typed them
//! into the recipient's pane as owner-authored); it stays owed and `chat.pending` still shows it, as it does an ancient row, and a
//! [HOLD] that is also an act, a mention, a question or urgent still pages. A [YIELD] turn still reaches. A [reach] note is never chased itself: it names the unreached seat without an `@`, and a row of the
//! sweep's own sender tagged [reach] is not eligible, so a note never begets a note about itself (05:24Z, bb6bfd053914).

use crate::address;
use crate::deafwake::SENDER;
use crate::names::{canonical, recipient_matches};
use crate::owedindex::{self, Query};
use crate::pending::{epoch, recipients, roster_keys, Fault, Owe, ASK_CLOSE};
use crate::render::truthy;
use crate::roster;
use crate::settings::Settings;
use crate::store::{slug, ChatStore};
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, ReplaceOptions};
use fleetd_seats::duty::TypeAs;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Swept {
    pub reached: usize,
    pub rerouted: usize,
    pub baseline: usize,
}

impl Swept {
    pub fn acted(&self) -> bool {
        self.reached > 0 || self.rerouted > 0
    }
}

/// The clocks' reading for `chat.pending` and the sweep.
#[derive(Debug, Default)]
pub(crate) struct Clocks {
    pub review_waits: Vec<Value>,
    pub reach_overdue: Vec<Value>,
    /// Every `id:seat` key still owed this pass, so the latch keeps only those.
    owed_keys: BTreeSet<String>,
    /// Each reviewer's open review asks (canonical name -> count), the queue a reroute target is picked by.
    active: BTreeMap<String, usize>,
}

/// The tag the sweep's wake line and lead note carry; a row of [`SENDER`] tagged with it is the sweep's own and never chased.
const REACH: &str = "[reach]";
const REVIEW_REROUTE: &str = "[REVIEW-REROUTE]";

fn latch_path(root: &Path) -> PathBuf {
    root.join(".state").join("reach.json")
}

fn is_review_ask(row: &Map<String, Value>) -> bool {
    if truthy(row.get("ack")) || truthy(row.get("react")) || truthy(row.get("ambient")) {
        return false;
    }
    // A reroute remains an addressed delivery, but it is not a new review to put on the clock or reassign again.
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    if row.get("from").and_then(Value::as_str).is_some_and(|from| from.eq_ignore_ascii_case(SENDER))
        && address::lead_tokens(text).contains(REVIEW_REROUTE)
    {
        return false;
    }
    if row.get("kind").and_then(Value::as_str).is_some_and(|k| k.eq_ignore_ascii_case("review")) {
        return true;
    }
    let tagged = crate::tags::form(row).is_some_and(|items| {
        items.iter().any(|it| {
            it.get("tag").and_then(Value::as_str) == Some("ask")
                && it.get("attrs").and_then(|a| a.get("kind")).and_then(Value::as_str) == Some("review")
        })
    });
    if tagged {
        return true;
    }
    if address::declared_fyi(text) {
        return false;
    }
    let lead = address::lead_tokens(text);
    let ask_shaped = address::has_tag(&lead, "ASK") || address::has_tag(&lead, "REVIEW") || address::declared_act(text)
        || crate::tags::paged_ask(row) || truthy(row.get("dm"));
    if !ask_shaped {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    ["[review]", "review", "xrev", "re-read", "reread", "cross-family read"].iter().any(|n| lower.contains(n))
}

fn reach_eligible(settings: &Settings, row: &Map<String, Value>) -> bool {
    if truthy(row.get("ack")) || truthy(row.get("react")) || truthy(row.get("ambient")) {
        return false;
    }
    let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
    if from.is_empty() || from.eq_ignore_ascii_case(ASK_CLOSE) {
        return false;
    }
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    if from.eq_ignore_ascii_case(SENDER) && text.contains(REACH) {
        return false;
    }
    if closed_meld_outcome(text) {
        return false;
    }
    !(address::declared_fyi(text) && !crate::needs_act::owner_rail(row, settings))
}

/// Whether the row is the outcome a meld closed on: an outcome block, ended by the meld's own [DONE].
fn closed_meld_outcome(text: &str) -> bool {
    text.trim_end().ends_with("[DONE]") && crate::meld::block::reported_outcome(text).is_some()
}

type SeenCache = HashMap<(String, String), Option<(u64, u64, u64)>>;
type RoomMetaCache = HashMap<String, Option<(u64, u64)>>;

/// Whether the row has reached `seat`: a wake or delivery cursor of the seat's stands at or past its end on the same file.
/// A row in a generation of the room's file the live one replaced is old and counts as reached (nothing to escalate).
/// Memoizes `seen_through` per `(room, seat)` and room metadata per `room` for the duration of one read pass.
fn reached_cached(
    store: &ChatStore,
    owe: &Owe,
    seat: &str,
    seen_cache: &mut SeenCache,
    room_meta_cache: &mut RoomMetaCache,
) -> bool {
    let seen = *seen_cache
        .entry((owe.room.clone(), seat.to_owned()))
        .or_insert_with(|| crate::wait::seen_through(store, &owe.room, seat));
    match seen {
        Some((dev, ino, off)) => (dev, ino) != (owe.dev, owe.ino) || off >= owe.end,
        None => {
            use std::os::unix::fs::MetadataExt;
            let meta = *room_meta_cache
                .entry(owe.room.clone())
                .or_insert_with(|| std::fs::metadata(store.room_path(&owe.room)).ok().map(|st| (st.dev(), st.ino())));
            meta != Some((owe.dev, owe.ino))
        }
    }
}

fn seat_field<'a>(rows: &'a Map<String, Value>, seat: &str, keys: &[&str]) -> Option<&'a Value> {
    let row = roster::seat_row(seat, rows)?;
    keys.iter().find_map(|k| row.get(*k)).filter(|v| !v.is_null())
}

fn family(rows: &Map<String, Value>, seat: &str) -> Option<String> {
    seat_field(rows, seat, &["family", "model_family"])
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

fn fold(name: &str) -> String {
    canonical(name).unwrap_or_else(|| name.to_ascii_lowercase())
}

/// How a seat on its harness stays reachable (the owner's one rule, each harness's own mechanism), from its roster row: a
/// hookless seat by the typed wake into its pane (it arms no wait), else its own beacon (`beaconcensus::own_arm`, its
/// `beacons.arm_recipes` recipe): the Monitor call where that recipe follows, else the one-shot re-armed each wake. It
/// keyed on harness words no roster row carries ("claude", "claudecode") and taught any seat it missed a Monitor.
fn mechanism_with(settings: &Settings, row: Option<&Map<String, Value>>, seat: &str) -> String {
    let record = row.cloned().unwrap_or_default();
    if record.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::hookless(h, Some(&record))) {
        return "the fleet-side typed wake into its pane (it arms no `fleet chat wait`)".to_owned();
    }
    let arm = crate::beaconcensus::own_arm(settings, &record, seat);
    if arm.warm {
        arm.call
    } else {
        format!("a background wait re-armed on every wake: `{}`", arm.command)
    }
}

/// The `fleet seat state` verdict words a review never reroutes onto, lowercased: the seat is dead, in custody
/// (archived, retired, parked), resting or walled (a rest, the wall door's own included, reads Paused), or cut off,
/// so the ask would sit exactly as unanswered as on the seat it left. 12-12 22:06Z, beacons row 57716352: a reroute
/// landed on agy-opus, "Gone - nothing is saved to resume", because the candidate list never read a seat state.
const DEAD_VERDICTS: [&str; 9] = ["gone", "archived", "retired", "paused", "cut off", "asleep", "saved only", "crashed", "parked"];

/// Whether `states` (canonical seat name -> its `fleet seat state` word) proves `name` a dead candidate. A seat no
/// verdict read for stays eligible: an unreadable census must not silence the reroute, only a proven dead seat is passed over.
fn dead_candidate(states: &BTreeMap<String, String>, name: &str) -> bool {
    states.get(&fold(name)).is_some_and(|st| DEAD_VERDICTS.contains(&st.trim().to_ascii_lowercase().as_str()))
}

/// Roster-only eligibility check for a reroute candidate (before checking live `fleet seat state` verdicts).
fn roster_candidate_eligible(
    rows: &Map<String, Value>,
    name: &str,
    val: &Value,
    author: &str,
    stalled: &str,
    author_family: Option<&str>,
) -> Option<i64> {
    let obj = val.as_object()?;
    if recipient_matches(name, author) || recipient_matches(name, stalled) || obj.get("resting").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let down = obj.get("state").and_then(Value::as_str).is_some_and(|st| {
        matches!(st.to_ascii_lowercase().as_str(), "resting" | "down" | "crashed" | "gone" | "vacant")
    });
    let free = obj.get("free_lanes").and_then(Value::as_i64).unwrap_or(1);
    let same_family = author_family.is_some_and(|af| family(rows, name).is_none_or(|cf| cf == af));
    if down || free <= 0 || same_family {
        return None;
    }
    Some(free)
}

/// A reviewer of another family than `author`'s, not `stalled`, awake and with a free lane, never a seat its
/// `fleet seat state` reads dead ([`DEAD_VERDICTS`]): the fewest open reviews first, then the most free lanes, then the name.
fn reviewer(rows: &Map<String, Value>, author: &str, stalled: &str, active: &BTreeMap<String, usize>, states: &BTreeMap<String, String>) -> Option<String> {
    let author_family = family(rows, author);
    let mut best: Option<(usize, i64, String)> = None;
    for (name, val) in rows {
        let Some(free) = roster_candidate_eligible(rows, name, val, author, stalled, author_family.as_deref()) else {
            continue;
        };
        if dead_candidate(states, name) {
            continue;
        }
        let key = (active.get(&fold(name)).copied().unwrap_or(0), -free, name.clone());
        if best.as_ref().is_none_or(|b| key < *b) {
            best = Some(key);
        }
    }
    best.map(|(_, _, name)| name)
}

/// The clocks over every owed addressed row; `sender` keeps only the asks one seat sent (`chat.pending`'s view).
pub(crate) fn read(store: &ChatStore, settings: &Settings, sender: Option<&str>, now: f64) -> Clocks {
    read_with_roster(store, settings, sender, None, now).0
}

fn read_with_roster(
    store: &ChatStore,
    settings: &Settings,
    sender: Option<&str>,
    latched: Option<&Map<String, Value>>,
    now: f64,
) -> (Clocks, Map<String, Value>) {
    let (rows, _) = roster::roster_checked(store);
    let keys = roster_keys(&rows);
    let names: BTreeSet<String> = keys.keys().cloned().collect();
    let mut faults: Vec<Fault> = Vec::new();
    let owes = owedindex::query_batch(store, &[Query::To { names, only_from_fold: None }], &mut faults).pop().unwrap_or_default();
    let mut indexed: Vec<(Option<i64>, Owe)> = owes.into_iter().map(|o| (epoch(o.row.get("ts")), o)).collect();
    indexed.sort_by(|(ta, a), (tb, b)| ta.unwrap_or(0).cmp(&tb.unwrap_or(0)).then_with(|| a.rid.cmp(&b.rid)));
    let (reroute_s, reach_s) = (settings.int("chat.review_reroute_s").max(0), settings.int("chat.reach_s").max(0));
    let max_age_s = settings.int("chat.reach_max_age_s").max(0);
    let mut out = Clocks::default();
    let mut seen_cache: SeenCache = HashMap::new();
    let mut room_meta_cache: RoomMetaCache = HashMap::new();
    for (ts_opt, owe) in &indexed {
        let from = owe.row.get("from").and_then(Value::as_str).unwrap_or("");
        let Some(ts) = *ts_opt else { continue };
        let age_s = (now - ts as f64).max(0.0);
        // Only the sweep acts, so only it passes an ancient row over; `chat.pending` (no latch) still shows it.
        let ancient = latched.is_some() && max_age_s > 0 && age_s > max_age_s as f64;
        let mine = sender.is_none_or(|s| recipient_matches(from, s));
        let review = is_review_ask(&owe.row);
        let mut reach: Option<bool> = None;
        let text = owe.row.get("text").and_then(Value::as_str).unwrap_or("");
        let mut room: Option<String> = None;
        // Roster seats only (unresolved = false): a mentioned name no seat holds has nobody to reach.
        for (cf, shown) in recipients(&owe.row, &keys, false) {
            if recipient_matches(&cf, from) || !owe.to.contains(&cf) {
                continue;
            }
            // Always record owed_keys before latch short-circuiting so `latch.retain` prunes resolved asks accurately.
            out.owed_keys.insert(format!("{}:{cf}", owe.rid));
            if review {
                let place = {
                    let n = out.active.entry(cf.clone()).or_default();
                    *n += 1;
                    *n
                };
                if mine {
                    let overdue = reroute_s > 0 && age_s >= reroute_s as f64;
                    let skip_review = ancient || latched.is_some_and(|l| {
                        !overdue || l.contains_key(&format!("review:{}:{}", owe.rid, fold(&shown)))
                    });
                    if !skip_review {
                        let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                        out.review_waits.push(json!({
                            "id": owe.rid, "room": room_slug.as_str(), "from": from, "reviewer": shown,
                            "state": if overdue { "review-overdue" } else { "review-waiting" }, "overdue": overdue,
                            "age_s": age_s, "reroute_after_s": reroute_s,
                            "remaining_s": if reroute_s > 0 { (reroute_s as f64 - age_s).max(0.0) } else { 0.0 },
                            "queue_position": place, "text": text,
                        }));
                    }
                }
            }
            if mine && !ancient && reach_s > 0 && age_s >= reach_s as f64 {
                let reach_latched = latched.is_some_and(|l| l.contains_key(&format!("{}:{}", owe.rid, fold(&shown))));
                if !reach_latched {
                    let eligible = *reach.get_or_insert_with(|| reach_eligible(settings, &owe.row));
                    if eligible && !reached_cached(store, owe, &shown, &mut seen_cache, &mut room_meta_cache) {
                        // A meld HOLD turn is the poster's "still working" note, not an ask: the reach clock leaves it alone
                        // rather than typing it whole into the seat's pane as owner-authored (task/13879, 12-15). `hold_row`
                        // is the doorbell wake law's own reading (doorbell.rs), so a HOLD that is also an act, a mention, a
                        // question or urgent still pages — the owner's "every addressed row reaches" holds; a [YIELD] turn
                        // still reaches. Only the sweep acts, so only it passes a hold turn over; chat.pending (no latch)
                        // still shows it, as it does an ancient row.
                        let hold = latched.is_some() && {
                            let names: Vec<String> = roster::aliases_for(store, &cf).into_iter().collect();
                            crate::deliverable::hold_row(settings, &owe.row, &names)
                        };
                        if !hold {
                            let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                            out.reach_overdue.push(json!({
                                "id": owe.rid, "room": room_slug.as_str(), "from": from, "seat": shown, "age_s": age_s, "threshold_s": reach_s,
                                "mechanism": mechanism_with(settings, roster::seat_row(&shown, &rows), &shown), "text": text,
                            }));
                        }
                    }
                }
            }
        }
    }
    (out, rows)
}

fn load_latch(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    match read_regular(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(Some(m)),
            _ => Err(format!("{} is not a JSON object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

fn save_latch(path: &Path, latch: &Map<String, Value>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let body = serde_json::to_vec(latch).map_err(|e| e.to_string())?;
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e:?}", path.display()))
}

/// One resident pass: reach each overdue row's seat and reroute each stalled review ask, once each (module doc).
pub fn sweep(store: &ChatStore, settings: &Settings, root: &Path, now: f64, seams: &dyn crate::deafwake::Seams) -> Result<Swept, String> {
    let path = latch_path(root);
    let first = load_latch(&path)?;
    let baseline = first.is_none();
    let mut latch = first.unwrap_or_default();
    let (clocks, rows) = read_with_roster(store, settings, None, Some(&latch), now);
    let mut done = Swept::default();
    // A latch row of a row no longer owed (acked, withdrawn, rotated away) is dropped: the latch stays as big as the owed set.
    latch.retain(|k, _| clocks.owed_keys.contains(k.trim_start_matches("review:")));
    let mark = |latch: &mut Map<String, Value>, key: String, what: &str| -> Result<(), String> {
        latch.insert(key, json!({"at": now, "act": what}));
        save_latch(&path, latch)
    };
    // One reach wake per seat a pass, its oldest unseen row first: a seat behind on many rows is typed once a pass, not
    // once a row, and the next pass carries the next.
    let mut woke: BTreeSet<String> = BTreeSet::new();
    for item in &clocks.reach_overdue {
        let (id, room, from, seat, text) = (
            item["id"].as_str().unwrap_or(""), item["room"].as_str().unwrap_or(""), item["from"].as_str().unwrap_or(""),
            item["seat"].as_str().unwrap_or(""), item["text"].as_str().unwrap_or(""),
        );
        let key = format!("{id}:{}", fold(seat));
        if latch.contains_key(&key) {
            continue;
        }
        if baseline {
            latch.insert(key, json!({"at": now, "act": "baseline"}));
            done.baseline += 1;
            continue;
        }
        if !woke.insert(fold(seat)) {
            continue;
        }
        let age = item["age_s"].as_f64().unwrap_or(0.0) as i64;
        let how = item["mechanism"].as_str().unwrap_or("");
        let line = format!("{REACH} row {id} in #{room} from {from}, {age}s past chat.reach_s and not yet seen: {text} -- stay reachable with {how}");
        let went = match seams.type_wake(seat, &line) {
            TypeAs::Sent(_) => true,
            TypeAs::Held(_) => continue,
            TypeAs::Usage | TypeAs::Refused(_) => {
                let at = seams.lead(seat).map(|l| format!("@{l} ")).unwrap_or_default();
                let note = format!("{at}{REACH} row {id} in #{room} from {from} has not reached {seat} in {age}s (chat.reach_s) and its pane refused the wake; {seat} stays reachable with {how}");
                seams.post(&note, &format!("reach:{id}:{}", fold(seat))).unwrap_or(false)
            }
        };
        if went {
            mark(&mut latch, key, "reached")?;
            done.reached += 1;
        }
    }
    let reroute_s = settings.int("chat.review_reroute_s").max(0);
    let mut active = clocks.active.clone();
    let mut states: Option<BTreeMap<String, String>> = None;
    let due_reviews: Vec<&Value> = clocks.review_waits.iter().filter(|w| w["overdue"].as_bool() == Some(true)).collect();
    for wait in &due_reviews {
        let (id, room, from, stalled) = (
            wait["id"].as_str().unwrap_or(""), wait["room"].as_str().unwrap_or(""), wait["from"].as_str().unwrap_or(""),
            wait["reviewer"].as_str().unwrap_or(""),
        );
        let key = format!("review:{id}:{}", fold(stalled));
        if latch.contains_key(&key) {
            continue;
        }
        if baseline {
            latch.insert(key, json!({"at": now, "act": "baseline"}));
            done.baseline += 1;
            continue;
        }
        let (age, place) = (wait["age_s"].as_f64().unwrap_or(0.0) as i64, wait["queue_position"].as_u64().unwrap_or(1));
        // One census walk a pass, paid only when a reroute is actually due and only for roster-eligible candidates:
        // duty 2's verdict of those seats so a dead, rested or walled candidate is passed over (module doc, 12-12 row 57716352).
        let states = states.get_or_insert_with(|| {
            let due_pairs: Vec<(&str, &str, Option<String>)> = due_reviews
                .iter()
                .filter_map(|w| {
                    let (wid, wf, ws) = (w["id"].as_str()?, w["from"].as_str()?, w["reviewer"].as_str()?);
                    if latch.contains_key(&format!("review:{wid}:{}", fold(ws))) {
                        return None;
                    }
                    Some((wf, ws, family(&rows, wf)))
                })
                .collect();
            let names: Vec<String> = rows
                .iter()
                .filter(|(name, val)| {
                    due_pairs.iter().any(|(wf, ws, af)| {
                        roster_candidate_eligible(&rows, name, val, wf, ws, af.as_deref()).is_some()
                    })
                })
                .map(|(name, _)| name.clone())
                .collect();
            if names.is_empty() {
                return BTreeMap::new();
            }
            seams.seat_states(&names).into_iter().map(|(k, v)| (fold(&k), v)).collect()
        });
        let target = reviewer(&rows, from, stalled, &active, states);
        let live = target.as_deref().and_then(|t| {
            states.get(&fold(t)).map(|st| format!("; {t} reads {st}, the live reviewer this pick verified"))
        }).unwrap_or_default();
        let body = match target.as_deref() {
            Some(t) => format!("@{t} [ASK] {REVIEW_REROUTE} review ask {id} in #{room} from {from} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s, its queue #{place}); it is yours now{live}: commit the cure off the exact tip to review/<lane> and answer with its sha, or post AGREED"),
            None => format!("@{from} [REVIEW-OVERDUE] review ask {id} in #{room} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s); no live reviewer of another family has a free lane"),
        };
        if seams.post(&body, &format!("review-reroute:{id}:{}", fold(stalled))).is_err() {
            continue;
        }
        if let Some(t) = &target {
            *active.entry(fold(t)).or_default() += 1;
        }
        mark(&mut latch, key, target.as_deref().unwrap_or("none-free"))?;
        done.rerouted += 1;
    }
    if baseline || done.baseline > 0 {
        save_latch(&path, &latch)?;
    }
    Ok(done)
}
