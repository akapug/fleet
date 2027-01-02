//!   off-asks  `timer:kernel:tick:off-asks`  every `LOOK_S`, over the shipped catalogs' census: each deliberate key
//!   that is still off here for [`off_census::OFF_ASK_S`] (six hours) or more is told ONCE to the owner of
//!   the row its record names, when that row has ended (closed, done, archived, abandoned) or when its newest
//!   comment is newer than the last time this key was said; a key whose own record says the owner's typed
//!   press turns it on (`off_census::owner_press`) is never asked about. The `until` judgement in
//!   `census.overdue` is left exactly as it is, and no key's default changes.
//!
//! WHAT THE PAGE SAYS, in the row's own words: "KEY is off since HOURS. If it is better than what runs now, turn it on:
//! <CLI> settings set KEY true --because ...; if not, say on the row what is missing." The command names the key's own
//! product's settings CLI, because the write is the reader's to make and not this pass's. A key whose catalog entry is
//! not a `bool` (words, choice, text): `settings set KEY true` is refused or writes a list holding the word `true` and
//! turns nothing on, so its page says `VALUE` and names `settings explain KEY` for what the key takes.
//!
//! NOTHING IS REFUSED AND NOTHING IS TURNED ON: the page names the command and leaves the write to the person it is
//! told to. A flip row that did not read is UNKNOWN and tried again next pass; a page that did not leave is tried again
//! next pass; a key that reads on again leaves the kept set and is asked anew only if it goes off again.
//!
//! ONCE PER KEY ACROSS A START: the tell's key is the settings key (`bones/off-ask/<product>/<key>`), the keyed
//! delivery the other resident passes use, so a restart's repeat is the same keyed row the chat refuses to write twice;
//! this process also remembers what it sent and what it said, kept in `.state/off-asks/` beside the census's other
//! dates (`<global>/.state/switch-dates.json`). The first-seen-off date is kept there too: the census re-dates every
//! candidate at each look, so the six hours are measured from the first look that saw the key off, not from now.
//!
//! OFF THE CLOCK: the tick declares `"clock": "worker"` in `ledger/duty5.jsonl`, the way the not-whole pass does: the
//! census and the flip row's read run on the clock's worker thread, one at a time, and never hold bones-clock.

use super::{row_ended, tell_once, Tell};
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use fleetd_store::settings::off_census::{self, OffAsk};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:off-asks";
/// Seconds between two looks. The span a key must stand off before it is asked of is six hours, so an hour's look is on
/// time and never early.
pub const LOOK_S: f64 = 3600.0;
/// The first look after a start, as the other row watches: on a day with a version every 20 minutes a first look after
/// half an hour never comes.
const FIRST_LOOK_S: f64 = 300.0;

/// One candidate the front asks of: the census's own row, dated from the kept first-seen date, with what its flip row
/// says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    /// The settings key's product (`fleet` or `fab`).
    pub product: String,
    pub key: String,
    /// The task row the key's own record names as the one that turns it on.
    pub flip_row: String,
    /// Epoch seconds the first look saw the key off.
    pub since: i64,
    /// The flip row's owner, as `record::owner_of` answers it; empty when the row names none or a display placeholder.
    pub owner: String,
    /// The key's own entry type from the catalog (`bool`, `words`, `choice`, `text`,...; empty when the entry names none).
    pub kind: String,
}

impl Ask {
    /// The page's key: the settings key, so one ask per key for ever.
    fn key(&self) -> String {
        format!("bones/off-ask/{}/{}", self.product, self.key)
    }

    /// The command that turns the key on, in the row's own form, naming the key's own product's settings CLI. A `bool`
    /// key is turned on by `true`; a key of any other type is not: `settings set KEY true` is refused or writes a list
    /// holding the word `true` (the catalogs hold words, choice, text keys among the deliberate ones), so for those the
    /// page says `VALUE` and names `settings explain KEY`, which says what the key takes.
    fn command(&self) -> String {
        let binary = if self.product == "fleet" { "fleet" } else { "fab" };
        if self.kind == "bool" {
            format!("{binary} settings set {} true --because \"...\"", self.key)
        } else {
            format!(
                "{binary} settings set {} VALUE --because \"...\" (what it takes: {binary} settings explain {})",
                self.key, self.key
            )
        }
    }
}

/// What a flip row says of itself: whom the row is the owner of, whether it has ended, and when its newest comment was
/// written. A row that did not read answers None, which is UNKNOWN and not "no".
pub struct Flip {
    pub owner: String,
    pub ended: bool,
    pub newest: Option<f64>,
}

/// Where this pass's kept files live, beside the census's other dates (`<global>/.state/switch-dates.json`).
fn state_path(global: &std::path::Path, name: &str) -> std::path::PathBuf {
    global.join(".state").join("off-asks").join(name)
}

/// Read what was told back, so a start does not tell the same key twice. A file that does not read fails the pass: the
/// keys it names would be told again.
pub fn read_told(global: &std::path::Path, told: &mut BTreeSet<String>) -> Result<(), String> {
    let path = state_path(global, "told.json");
    let why = |e: std::io::Error| format!("what was told, {}: {e}", path.display());
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => told.extend(serde_json::from_slice::<Vec<String>>(&bytes).map_err(|e| why(std::io::Error::other(e)))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(why(e)),
    }
    Ok(())
}

/// Write what was told back, so the next start reads it.
pub fn persist_told(global: &std::path::Path, told: &BTreeSet<String>) -> Result<(), String> {
    write_set(&state_path(global, "told.json"), told)
}

/// Read the last time each key was said back, so a flip row's newer comment is measured against it.
pub fn read_said(global: &std::path::Path, out: &mut BTreeMap<String, f64>) -> Result<(), String> {
    let path = state_path(global, "said.json");
    read_doc(&path, out, "when it was said")
}

/// Write the last time each key was said back.
pub fn persist_said(global: &std::path::Path, said: &BTreeMap<String, f64>) -> Result<(), String> {
    write_map(&state_path(global, "said.json"), said)
}

/// Read the first-seen-off dates back: `product:key -> epoch seconds`, each the first look that saw the key off.
pub fn read_since(global: &std::path::Path, out: &mut BTreeMap<String, i64>) -> Result<(), String> {
    let path = state_path(global, "off-ask-dates.json");
    read_doc(&path, out, "the off keys' dates")
}

/// Write the first-seen-off dates back, so a restart dates each key from its real first look and not from now.
pub fn persist_since(global: &std::path::Path, since: &BTreeMap<String, i64>) -> Result<(), String> {
    write_map(&state_path(global, "off-ask-dates.json"), since)
}

fn read_doc<V: serde::de::DeserializeOwned>(path: &std::path::Path, out: &mut BTreeMap<String, V>, what: &str) -> Result<(), String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{what}, {}: {e}", path.display())),
    };
    let doc: BTreeMap<String, V> = serde_json::from_slice(&bytes).map_err(|e| format!("{what}, {}: {e}", path.display()))?;
    out.extend(doc);
    Ok(())
}

fn write_set(path: &std::path::Path, rows: &BTreeSet<String>) -> Result<(), String> {
    let bytes = serde_json::to_vec(rows).map_err(|e| format!("what was told: {e}"))?;
    write_bytes(path, &bytes)
}

fn write_map<V: serde::Serialize>(path: &std::path::Path, rows: &BTreeMap<String, V>) -> Result<(), String> {
    let bytes = serde_json::to_vec(rows).map_err(|e| format!("{}: {e}", path.display()))?;
    write_bytes(path, &bytes)
}

fn write_bytes(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}, {}: {e}", dir.display(), dir.display()))?;
    }
    fleetd_infra::fs::replace_atomic(path, bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}, {}: {e}", path.display(), path.display()))?;
    Ok(())
}

/// The keeps after one look: every key the census names is dated from its FIRST look and not from now, and a key the
/// census no longer names is not kept in either (it reads on again, or its catalog retired it with the release).
///
/// This runs over the census's own list and never over the judged one: a key judged is a key six hours or more off, so
/// a first look judges nothing, and dating and pruning from the judged list would leave the keeps empty for ever and
/// no key would ever stand six hours off. Pure but for the maps it holds: nothing is read or written.
pub fn kept_after_look(census_asks: &[OffAsk], since: &mut BTreeMap<String, i64>, said: &mut BTreeMap<String, f64>, now_s: f64) {
    let named: BTreeSet<String> = census_asks.iter().map(|row| format!("{}:{}", row.product, row.key)).collect();
    for row in census_asks {
        let subject = format!("{}:{}", row.product, row.key);
        since.entry(subject).or_insert_with(|| now_s as i64);
    }
    since.retain(|subject, _| named.contains(subject));
    said.retain(|subject, _| named.contains(subject));
}

/// Each candidate the census names, re-dated from the first-seen-off keep: the census fills `since` with the look that
/// named it (`off_census` dates every `OffAsk` at `now_s`), so on its own no candidate ever stands six hours off and
/// [`off_census::judge_off_asks`] would retain none, forever. A key the keep has not seen keeps the census's own date.
pub fn with_kept_dates(census_asks: Vec<OffAsk>, since: &BTreeMap<String, i64>) -> Vec<OffAsk> {
    census_asks
        .into_iter()
        .map(|mut row| {
            let subject = format!("{}:{}", row.product, row.key);
            if let Some(&at) = since.get(&subject) {
                row.since = at;
            }
            row
        })
        .collect()
}

/// Each candidate the census names that is owed a word at `now`: six hours or more off, measured from the kept
/// first-seen date, and whose flip row has ended or says a comment newer than the last time this key was said. `flip_of`
/// reads the flip row; a row that did not read is UNKNOWN and fails the pass, never an empty answer. Pure but for that
/// read: nothing is written and nothing is refused.
pub fn due(
    census_asks: &[OffAsk],
    since: &BTreeMap<String, i64>,
    said: &BTreeMap<String, f64>,
    now_s: f64,
    flip_of: &dyn Fn(&str) -> Result<Option<Flip>, String>,
) -> Result<Vec<Ask>, String> {
    let mut out = Vec::new();
    for row in census_asks {
        let subject = format!("{}:{}", row.product, row.key);
        // A key whose own record says the owner's typed press turns it on is never asked of (the row's keep).
        if row.owner_press {
            continue;
        }
        let at = since.get(&subject).copied().unwrap_or_else(|| now_s as i64);
        if (now_s - at as f64) < off_census::OFF_ASK_S {
            continue;
        }
        let flip = match flip_of(&row.flip_row) {
            Ok(Some(flip)) => flip,
            Ok(None) => {
                out.push(Ask { product: row.product.clone(), key: row.key.clone(), flip_row: row.flip_row.clone(), since: at, owner: String::new(), kind: row.kind.clone() });
                continue;
            }
            Err(why) => return Err(format!("{}: its flip row {} did not read ({why})", subject, row.flip_row)),
        };
        // Said when the flip row ended, or when its newest comment is newer than the last time this key was said.
        // `said` is keyed by the settings key (`product:key`), the same subject `since` keeps, not by the tell's key.
        let owed = flip.ended || flip.newest.is_some_and(|at| said.get(&subject).map_or(true, |last| at > *last));
        if !owed {
            continue;
        }
        out.push(Ask { product: row.product.clone(), key: row.key.clone(), flip_row: row.flip_row.clone(), since: at, owner: flip.owner, kind: row.kind.clone() });
    }
    Ok(out)
}

/// One pass: tell the owner of each owed key not yet told, and say when each key was said. `told` holds the keys this
/// process has sent and is pruned to the keys still owed. Returns the keys sent now; a page that did not leave is tried
/// again next pass.
pub fn pass(asks: &[Ask], told: &mut BTreeSet<String>, said: &mut BTreeMap<String, f64>, now_s: f64, tell: &Tell) -> Result<Vec<String>, String> {
    told.retain(|key| asks.iter().any(|a| &a.key() == key));
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    for ask in asks {
        let key = ask.key();
        if told.contains(&key) {
            continue;
        }
        if ask.owner.is_empty() {
            failed.push(format!("{}: its flip row {} names no owner", ask.key, ask.flip_row));
            continue;
        }
        let hours = ((now_s - ask.since as f64) / 3600.0).max(1.0);
        let text = format!(
            "[ASK] @{} {} is off since {:.0} hours (its row {} ended or has a newer comment). If it is better than what runs now, turn \
             it on: {}; if not, say on the row what is missing.",
            ask.owner, ask.key, hours, ask.flip_row, ask.command()
        );
        match tell_once(tell, told, &ask.owner, &text, key, &ask.key) {
            Ok(Some(key)) => {
                // `said` is keyed by the settings key (`product:key`), the same subject `since` keeps and `due` reads.
                said.insert(format!("{}:{}", ask.product, ask.key), now_s);
                sent.push(key);
            }
            Ok(None) => {}
            Err(why) => failed.push(why),
        }
    }
    if failed.is_empty() {
        Ok(sent)
    } else {
        Err(failed.join("; "))
    }
}

pub struct Binds {
    /// Duty 8's task duty, to read each flip row and its owner.
    pub tasks: Arc<crate::Tasks>,
    /// Duty 11's settings duty, whose shipped catalogs and live fold the census reads.
    pub settings: Arc<fleetd_store::SettingsDuty>,
    /// The keyed delivery the other resident passes use.
    pub tell: Tell,
}

/// Mount the tick.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let Binds { tasks, settings, tell } = binds;
    let global = bones.state_root().to_path_buf();
    super::mount_row_watch(
        bones,
        TICK,
        "each shipped-catalog settings key still off here six hours or more whose flip row closed, or names a comment \
         newer than the last time it was said, is told once to that row's owner with the command that turns it on; a key \
         whose record names the owner's press is never asked of, and nothing is turned on",
        FIRST_LOOK_S,
        move |root, now, told| {
            let global = global.as_path();
            let _ = root;
            let mut kept_told = BTreeSet::new();
            if let Err(why) = read_told(global, &mut kept_told) {
                return (LOOK_S, Outcome::Failed(why));
            }
            told.extend(kept_told);
            let mut said = BTreeMap::new();
            if let Err(why) = read_said(global, &mut said) {
                return (LOOK_S, Outcome::Failed(why));
            }
            let mut since = BTreeMap::new();
            if let Err(why) = read_since(global, &mut since) {
                return (LOOK_S, Outcome::Failed(why));
            }
            let reading = match off_census::evaluate_shipped(settings.as_ref(), now) {
                Ok(reading) => reading,
                Err(why) => return (LOOK_S, Outcome::Failed(format!("the default-off census did not read ({why})"))),
            };
            // The census dates every candidate at the look that named it, so the six hours are judged from the kept
            // first-seen-off dates and not from now. The keep is first seen and pruned over the census's own list: a
            // judged list holds nothing on a first look, and dating from it would leave the keep empty for ever.
            kept_after_look(&reading.asks, &mut since, &mut said, now);
            let dated = with_kept_dates(reading.asks, &since);
            let judged = off_census::judge_off_asks(dated, now);
            let owner_of = |id: &str| -> Result<Option<Flip>, String> {
                let Some(row) = tasks.row(id).map_err(|why| format!("{id} did not read ({why})"))? else { return Ok(None) };
                let newest = row
                    .get("comments")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.get("at").and_then(serde_json::Value::as_f64))
                    .fold(None, |best: Option<f64>, at| match best {
                        Some(best) if best >= at => Some(best),
                        _ => Some(at),
                    });
                Ok(Some(Flip { owner: crate::record::owner_of(&row).to_owned(), ended: row_ended(&row), newest }))
            };
            let asks = match due(&judged, &since, &said, now, &owner_of) {
                Ok(asks) => asks,
                Err(why) => return (LOOK_S, Outcome::Failed(why)),
            };
            let outcome = match pass(&asks, told, &mut said, now, &tell) {
                Ok(sent) if sent.is_empty() => Outcome::Unchanged,
                Ok(_) => Outcome::Changed,
                Err(why) => Outcome::Failed(why),
            };
            // `kept_after_look` above already dated and pruned both keeps to the keys this look names, so nothing else
            // prunes them here: `told` is keyed by the page's key and `said` by the settings key, and a retain that
            // matched one against the other would empty `said` at every look and ask the same owner again.
            if let Err(why) = persist_told(global, told) {
                return (LOOK_S, Outcome::Failed(why));
            }
            if let Err(why) = persist_said(global, &said) {
                return (LOOK_S, Outcome::Failed(why));
            }
            if let Err(why) = persist_since(global, &since) {
                return (LOOK_S, Outcome::Failed(why));
            }
            (LOOK_S, outcome)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::watch_test_support::sink;
    use super::*;

    const HOUR: f64 = 3600.0;
    const NOW: f64 = 1_798_000_000.0;

    fn ask(product: &str, key: &str, flip_row: &str, hours_off: f64, owner_press: bool) -> OffAsk {
        ask_kind(product, key, flip_row, hours_off, owner_press, "bool")
    }

    fn ask_kind(product: &str, key: &str, flip_row: &str, hours_off: f64, owner_press: bool, kind: &str) -> OffAsk {
        OffAsk {
            product: product.to_owned(),
            key: key.to_owned(),
            flip_row: flip_row.to_owned(),
            since: (NOW - hours_off * HOUR) as i64,
            owner_press,
            kind: kind.to_owned(),
        }
    }

    fn kept(since: &BTreeMap<String, i64>) -> BTreeMap<String, i64> {
        since.clone()
    }

    fn said_map(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect()
    }

    fn flip(owner: &str, ended: bool, newest: Option<f64>) -> impl Fn(&str) -> Result<Option<Flip>, String> {
        let (owner, ended, newest) = (owner.to_owned(), ended, newest);
        move |_| Ok(Some(Flip { owner: owner.clone(), ended, newest }))
    }

    fn unread() -> impl Fn(&str) -> Result<Option<Flip>, String> {
        |_| Err("the record did not read".into())
    }

    fn texts(said_sink: &std::sync::Mutex<Vec<(String, String, String)>>) -> Vec<String> {
        said_sink.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(_, text, _)| text.clone()).collect()
    }

    // danger: reached-people: without this test a key the catalogs make up and ship off stands off for ever after its flip row closed, and its owner is never told.
    #[test]
    fn a_key_off_six_hours_whose_flip_row_closed_is_asked_once_with_the_command_that_turns_it_on() {
        let rows = [ask("fleet", "away.statusline", "task/42", 7.0, false)];
        let since = kept(&BTreeMap::from([("fleet:away.statusline".to_owned(), (NOW - 7.0 * HOUR) as i64)]));
        let asks = due(&rows, &since, &BTreeMap::new(), NOW, &flip("holder-a", true, None)).expect("the row read");
        assert_eq!(asks.len(), 1, "one ask, not none");
        assert_eq!(asks[0].owner, "holder-a");
        let (tell, sink) = sink();
        let mut told = BTreeSet::new();
        let mut said = BTreeMap::new();
        let sent = pass(&asks, &mut told, &mut said, NOW, &tell).expect("the page left");
        assert_eq!(sent, vec!["bones/off-ask/fleet/away.statusline".to_owned()]);
        let text = &texts(&sink)[0];
        assert!(text.contains("fleet settings set away.statusline true --because"), "{text}");
        assert!(text.contains("off since 7 hours"), "{text}");
        assert!(text.contains("@holder-a"), "{text}");
        // ONCE: a second pass tells nothing, and the key stays in `told`.
        assert!(pass(&asks, &mut told, &mut said, NOW + HOUR, &tell).expect("a repeat is the chat's refusal, not a failure").is_empty());
        assert!(told.contains("bones/off-ask/fleet/away.statusline"));
        assert_eq!(said.get("fleet:away.statusline"), Some(&NOW));
    }

    // danger: reached-people: without this test a key that waits for the owner's own typed press is asked of anyway, and the owner is paged about a thing he already answered.
    #[test]
    fn a_key_whose_record_names_the_owner_press_is_never_asked_of() {
        let rows = [ask("fleet", "seats.front_pilots", "task/43", 30.0, true)];
        let since = kept(&BTreeMap::from([("fleet:seats.front_pilots".to_owned(), (NOW - 30.0 * HOUR) as i64)]));
        let asks = due(&rows, &since, &BTreeMap::new(), NOW, &flip("holder-a", true, None)).expect("no row is read");
        assert!(asks.is_empty(), "the owner's press names no ask");
    }

    // danger: reached-people: without this test a key off for less than six hours is asked of at once, and the owner is paged before the span the row names has run.
    #[test]
    fn a_key_off_less_than_six_hours_is_not_asked_of() {
        let rows = [ask("fab", "disk.auto_apply", "task/44", 5.0, false)];
        let since = kept(&BTreeMap::from([("fab:disk.auto_apply".to_owned(), (NOW - 5.0 * HOUR) as i64)]));
        let asks = due(&rows, &since, &BTreeMap::new(), NOW, &flip("holder-a", true, None)).expect("nothing read");
        assert!(asks.is_empty());
    }

    // danger: reached-people: without this test an open flip row with no newer comment is asked of at every look, and the same owner is paged again and again.
    #[test]
    fn an_open_flip_row_is_asked_of_only_when_its_newest_comment_is_newer_than_the_last_time_it_was_said() {
        let rows = [ask("fleet", "door.rules", "task/45", 7.0, false)];
        let since = kept(&BTreeMap::from([("fleet:door.rules".to_owned(), (NOW - 7.0 * HOUR) as i64)]));
        let older = &flip("holder-a", false, Some(NOW - 2.0 * HOUR));
        assert!(due(&rows, &since, &said_map(&[("fleet:door.rules", NOW - HOUR)]), NOW, older)
            .expect("the row read").is_empty(), "a comment older than the last word says nothing new");
        let newer = &flip("holder-a", false, Some(NOW));
        let asks = due(&rows, &since, &said_map(&[("fleet:door.rules", NOW - HOUR)]), NOW, newer).expect("the row read");
        assert_eq!(asks.len(), 1, "a comment newer than the last word is a better count");
        // Never said: any comment is newer than nothing.
        let never = due(&rows, &since, &BTreeMap::new(), NOW, newer).expect("the row read");
        assert_eq!(never.len(), 1);
    }

    // danger: reached-people: without this test a flip row that did not read answers "no row", and the key is dropped for ever with its owner never told.
    #[test]
    fn a_flip_row_that_did_not_read_fails_the_pass_and_is_tried_again() {
        let rows = [ask("fleet", "door.rules", "task/45", 7.0, false)];
        let since = kept(&BTreeMap::from([("fleet:door.rules".to_owned(), (NOW - 7.0 * HOUR) as i64)]));
        let why = due(&rows, &since, &BTreeMap::new(), NOW, &unread()).expect_err("UNKNOWN is not empty");
        assert!(why.contains("did not read"), "{why}");
    }

    // danger: reached-people: without this test a flip row that names no owner is told to nobody, and the page goes out empty without a word of it.
    #[test]
    fn a_flip_row_that_names_no_owner_is_a_failed_page_and_not_a_silent_one() {
        let asks = vec![Ask { product: "fleet".into(), key: "door.rules".into(), flip_row: "task/46".into(), since: (NOW - 7.0 * HOUR) as i64, owner: String::new(), kind: "words".into() }];
        let (tell, sink) = sink();
        let mut told = BTreeSet::new();
        let mut said = BTreeMap::new();
        let why = pass(&asks, &mut told, &mut said, NOW, &tell).expect_err("a page to nobody is a failed page");
        assert!(why.contains("names no owner"), "{why}");
        assert!(texts(&sink).is_empty(), "nothing was told");
    }

    #[test]
    fn a_key_that_is_not_a_bool_is_told_to_name_the_value_and_explain_it() {
        let rows = [
            ask_kind("fleet", "places.projects", "task/22542", 7.0, false, "words"),
            ask_kind("fleet", "away.ending_mode", "task/22179", 7.0, false, "choice"),
            ask_kind("fleet", "capacity.door_b.mode", "task/24873", 7.0, false, "text"),
            ask_kind("fab", "fabd_node.witness_core", "task/22249", 7.0, false, "text"),
        ];
        let since = BTreeMap::from([
            ("fleet:places.projects".to_owned(), (NOW - 7.0 * HOUR) as i64),
            ("fleet:away.ending_mode".to_owned(), (NOW - 7.0 * HOUR) as i64),
            ("fleet:capacity.door_b.mode".to_owned(), (NOW - 7.0 * HOUR) as i64),
            ("fab:fabd_node.witness_core".to_owned(), (NOW - 7.0 * HOUR) as i64),
        ]);
        let asks = due(&rows, &since, &BTreeMap::new(), NOW, &flip("holder-a", true, None)).expect("the rows read");
        assert_eq!(asks.len(), 4, "every non-bool deliberate key is owed a word");
        let (tell, sink) = sink();
        let mut told = BTreeSet::new();
        let mut said = BTreeMap::new();
        let sent = pass(&asks, &mut told, &mut said, NOW, &tell).expect("the pages left");
        assert_eq!(sent.len(), 4);
        for (ask, text) in asks.iter().zip(texts(&sink)) {
            assert!(text.contains("VALUE --because"), "{text}");
            let binary = if ask.product == "fleet" { "fleet" } else { "fab" };
            assert!(text.contains(&format!("{binary} settings set {} VALUE --because", ask.key)), "{text}");
            assert!(text.contains(&format!("{binary} settings explain {}", ask.key)), "{text}");
            assert!(!text.contains(" true --because"), "{text}");
        }
    }

    // danger: reached-people: without this test the told keys and the dates live in memory alone, so a release restart tells every owner every key again.
    #[test]
    fn what_was_told_and_the_first_seen_dates_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("off-asks-{}-{}", std::process::id(), NOW as i64));
        let told = BTreeSet::from(["bones/off-ask/fleet/away.statusline".to_owned()]);
        persist_told(&dir, &told).expect("told written");
        let mut read_back = BTreeSet::new();
        read_told(&dir, &mut read_back).expect("told read");
        assert_eq!(read_back, told);
        let said = said_map(&[("fleet:away.statusline", NOW)]);
        persist_said(&dir, &said).expect("said written");
        let mut read_back_said = BTreeMap::new();
        read_said(&dir, &mut read_back_said).expect("said read");
        assert_eq!(read_back_said, said);
        let since = BTreeMap::from([("fleet:away.statusline".to_owned(), (NOW - 7.0 * HOUR) as i64)]);
        persist_since(&dir, &since).expect("dates written");
        let mut read_back_since = BTreeMap::new();
        read_since(&dir, &mut read_back_since).expect("dates read");
        assert_eq!(read_back_since, since);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: without this test a key's six hours are measured from the release that started and not from the first look that saw it off, so nobody is told until the next restart.
    #[test]
    fn a_key_first_seen_keeps_its_first_date_across_looks() {
        let dir = std::env::temp_dir().join(format!("off-asks-dates-{}-{}", std::process::id(), NOW as i64));
        let mut since = BTreeMap::new();
        read_since(&dir, &mut since).expect("nothing kept yet");
        since.entry("fleet:away.statusline".to_owned()).or_insert_with(|| NOW as i64);
        persist_since(&dir, &since).expect("dates written");
        let mut read_back = BTreeMap::new();
        read_since(&dir, &mut read_back).expect("dates read");
        assert_eq!(read_back.get("fleet:away.statusline"), Some(&(NOW as i64)));
        // A later look keeps the first date: `or_insert_with` answers the held date, not now.
        since.entry("fleet:away.statusline".to_owned()).or_insert_with(|| (NOW + 100.0 * HOUR) as i64);
        assert_eq!(since.get("fleet:away.statusline"), Some(&(NOW as i64)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: without this test the census's candidates carry the look that named them as their date, so
    // judge_off_asks retains none of them at any look, no key is ever asked of, and its owner is never told.
    #[test]
    fn the_censuss_own_now_dated_candidates_are_asked_of_once_the_keep_has_seen_the_key_off_six_hours() {
        let keep = BTreeMap::from([("fleet:away.statusline".to_owned(), (NOW - 7.0 * HOUR) as i64)]);
        // The census dates every candidate at the look that named it, which for the first look is now itself.
        let census_now = vec![OffAsk { product: "fleet".to_owned(), key: "away.statusline".to_owned(), flip_row: "task/42".to_owned(), since: NOW as i64, owner_press: false, kind: "bool".to_owned() }];
        let kept = with_kept_dates(census_now, &keep);
        assert_eq!(kept[0].since, (NOW - 7.0 * HOUR) as i64, "the keep's date, not the census's");
        let judged = off_census::judge_off_asks(kept, NOW);
        assert_eq!(judged.len(), 1, "a key the keep has seen off seven hours is six hours off");
        let asks = due(&judged, &keep, &BTreeMap::new(), NOW, &flip("holder-a", true, None)).expect("the row read");
        assert_eq!(asks.len(), 1, "and it is owed a word");
        let (tell, sink) = sink();
        let mut told = BTreeSet::new();
        let mut said = BTreeMap::new();
        let sent = pass(&asks, &mut told, &mut said, NOW, &tell).expect("the page left");
        assert_eq!(sent, vec!["bones/off-ask/fleet/away.statusline".to_owned()]);
        assert!(texts(&sink)[0].contains("fleet settings set away.statusline true"), "with the command that turns it on");
    }

    // danger: reached-people: without this test the two keeps are pruned by the wrong key — `said` keyed by the page's
    // key and pruned against `told`, `since` dated from the judged list — so a first look dates nothing and a second
    // look asks the same owner the same key again, every hour, for ever.
    #[test]
    fn two_looks_of_one_key_tell_its_owner_once_and_never_twice() {
        let census = || vec![OffAsk { product: "fleet".to_owned(), key: "away.statusline".to_owned(), flip_row: "task/42".to_owned(), since: NOW as i64, owner_press: false, kind: "bool".to_owned() }];
        let (tell, sink) = sink();
        let mut told = BTreeSet::new();
        let mut since = BTreeMap::new();
        let mut said = BTreeMap::new();
        let flip = flip("holder-a", true, None);
        // The first look: the key is named, so it is dated from now and is not yet six hours off.
        kept_after_look(&census(), &mut since, &mut said, NOW);
        assert_eq!(since.get("fleet:away.statusline"), Some(&(NOW as i64)), "dated from the first look that saw it off");
        let first = due(&off_census::judge_off_asks(with_kept_dates(census(), &since), NOW), &since, &said, NOW, &flip).expect("the row read");
        assert!(first.is_empty(), "not yet six hours off");
        // A look seven hours later: the keep's own date is what makes it six hours off, and the owner is told once.
        let later = NOW + 7.0 * HOUR;
        let asked = due(&off_census::judge_off_asks(with_kept_dates(census(), &since), later), &since, &said, later, &flip).expect("the row read");
        assert_eq!(asked.len(), 1, "six hours off on a closed flip row");
        let sent = pass(&asked, &mut told, &mut said, later, &tell).expect("the page left");
        assert_eq!(sent, vec!["bones/off-ask/fleet/away.statusline".to_owned()]);
        assert_eq!(said.get("fleet:away.statusline"), Some(&later), "kept under the settings key, not the page's key");
        // The look after that: the key is still owed (its flip row closed), but the date keeps its first look and the
        // page's key keeps it told, so this owner is not asked again.
        kept_after_look(&census(), &mut since, &mut said, later + 3600.0);
        assert_eq!(since.get("fleet:away.statusline"), Some(&(NOW as i64)), "a later look keeps the first date");
        let next = due(&off_census::judge_off_asks(with_kept_dates(census(), &since), later + 3600.0), &since, &said, later + 3600.0, &flip).expect("the row read");
        let again = pass(&next, &mut told, &mut said, later + 3600.0, &tell).expect("no second page");
        assert!(again.is_empty(), "the key is already told");
        assert_eq!(texts(&sink).len(), 1, "one page to this owner, not two");
    }
}
