//! `fab task place`, the placement door (gen3 fleetd/places.py, served on task.place by fleetd/ownerops.py:656-660): a
//! listed row goes to a seat with room as the row's own claim, `claimed:<seat>`, with the door's claim record on the row
//! (`placed`), written in one append under the task record's lock. A refusal is named, writes nothing on the row, and leaves
//! its line in the door's ledger; a repeat is unchanged and leaves nothing.
//!
//! Built: the parse, the whole judgement (switch and allow-list, the list ref, the brief's revision, the row's claim, a
//! lapsed placement read off the record, the seat's allow-list and the row's shape), hold, and release of a live
//! placement. Not built: the room. Gen3 rests it on the seat's live lane record (fleetd/bones/laneendread.py, which reads
//! the hook host's live-session census `laneledger.seat_rows`, built on `fleetd/seats/procs.py`) and its declared lanes
//! (`fleetd/lane_advisor.py`); the live-session census is duty 2's (ledger/rows.jsonl rows `py_file:fleetd/seats/procs.py`
//! and `py_file:fleetd/seats/proctree.py`; docs/duty8-tasks.md:359 "8 calls 2's census API and owns no /proc reads"),
//! which gen5 has not built, so every place and move that passes the judgement is refused `stale-sensor` by name and
//! nothing is written, as gen3 refuses a lane record that did not read (places.py:430-433). With no placement written,
//! the pick-up and renewal on `fab task claim` (places.progressed) and the lapse evidence about a seat (Door.deaf) have
//! nothing to read and are not built. A seat's family is UNKNOWN (gen3 reads it off the seat record,
//! capacity.model_family), so a `needs:strong` row fits no seat.

use crate::clock::{iso, now};
use crate::record::{closed, f, s, Expect, Record, Row};
use crate::settings::Settings;
use crate::text::repr;
use crate::verbs::{obj, said, stamp, Say, CLAIM_REF};
use crate::Caller;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// gen3 places.py:701-702.
pub(crate) const USAGE: &str = "usage: fab task place ID (--on SEAT | --move-to SEAT | --hold WHY) --role ROLE --brief REV [--why TEXT] | place ID --release WHY";
/// A row on the list, what it asks of its seat, and its first reader (places.py:69-71).
pub(crate) const LIST_REF: &str = "place:listed";
pub(crate) const NEEDS_STRONG: &str = "needs:strong";
pub(crate) const READER: &str = "reader:";
/// The census gen3 reads the room from, and why gen5 cannot.
const NO_CENSUS: &str = "fleet 0.1 has no lane census yet, so no seat's room reads";

/// One parsed call (places.py:705-723).
struct Call {
    act: &'static str,
    id: String,
    seat: Option<String>,
    role: Option<String>,
    revision: Option<String>,
    why: Option<String>,
}

fn parse(args: &[String]) -> Result<Call, String> {
    let Some(id) = args.first().filter(|a| !a.starts_with("--")) else {
        return Err(USAGE.into());
    };
    let names = [
        ("--on", "on"),
        ("--move-to", "move"),
        ("--hold", "hold"),
        ("--release", "release"),
        ("--role", "role"),
        ("--brief", "revision"),
        ("--why", "why"),
    ];
    let mut got: Map<String, Value> = Map::new();
    let mut i = 1;
    while i < args.len() {
        let name = names
            .iter()
            .find(|(flag, _)| *flag == args[i])
            .map(|(_, n)| *n);
        let (Some(name), Some(value)) = (name, args.get(i + 1)) else {
            return Err(format!(
                "{} is not a place flag, or has no value; {USAGE}",
                repr(&args[i])
            ));
        };
        if got.contains_key(name) {
            return Err(format!("{} given twice", args[i]));
        }
        got.insert(name.into(), Value::from(value.as_str()));
        i += 2;
    }
    let acts: Vec<&str> = ["on", "move", "hold", "release"]
        .into_iter()
        .filter(|a| got.contains_key(*a))
        .collect();
    if acts.len() != 1 {
        return Err(format!(
            "exactly one of --on, --move-to, --hold, --release; {USAGE}"
        ));
    }
    let act = match acts[0] {
        "on" => "place",
        "move" => "move",
        "hold" => "hold",
        _ => "release",
    };
    let word = |k: &str| got.get(k).and_then(Value::as_str).map(str::to_owned);
    Ok(Call {
        act,
        id: id.clone(),
        seat: word("on").or_else(|| word("move")),
        role: word("role"),
        revision: word("revision"),
        why: word("hold")
            .or_else(|| word("release"))
            .or_else(|| word("why")),
    })
}

/// `fab task place ...` (places.py:719-729): the outcome's line on stdout, a refusal on stderr with its name, exit 1; a
/// call that does not parse, exit 2. `root` is the state root the door's ledger lives beneath.
pub(crate) fn command(
    record: &mut Record,
    root: &Path,
    mut say: Say,
    args: &[String],
    caller: &Caller,
) -> Result<Say, String> {
    let call = match parse(args) {
        Ok(call) => call,
        Err(e) => return Ok(say.fail(2, &format!("fab task place: {e}"))),
    };
    // places.projects and the briefs are read at every door act, no restart (gen3 defaults.d/queue.json).
    let st = Settings::load(root)?;
    let by = caller.name.unwrap_or("");
    let at = now();
    let outcome = act(record, &st, &call, by, at)?;
    let (key, refusal) = match &outcome {
        Outcome::Same(line) => {
            say.out(line);
            return Ok(say);
        }
        Outcome::Acted { line, key } => {
            say.out(line);
            (Some(key.clone()), None)
        }
        Outcome::Refused(name, why) => {
            let on = call
                .seat
                .as_deref()
                .map(|s| format!(" on {s}"))
                .unwrap_or_default();
            say = say.fail(
                1,
                &format!(
                    "fab task place: refused {name}: {} {}{on}: {why}",
                    call.act, call.id
                ),
            );
            (None, Some((*name, why.clone())))
        }
    };
    // places.py:297-299 every act and refusal, one line; never fails the act (ledger_append, :570-585).
    log(
        &root.join(&st.places_ledger_file),
        &json!({"at": at, "ok": refusal.is_none(), "act": call.act, "row": call.id, "seat": call.seat, "by": by,
                "role": call.role, "key": key, "refusal": refusal.as_ref().map(|r| r.0),
                "why": refusal.map(|r| r.1)}),
    );
    Ok(say)
}

enum Outcome {
    Acted { line: String, key: String },
    Same(String),
    Refused(&'static str, String),
}

/// What the judgement writes: a ref dropped in the same append, and the door's claim record.
struct Plan {
    drop: Option<String>,
    placed: Row,
}

/// Err is a record that did not read or write: UNKNOWN, never a refusal.
fn act(
    record: &mut Record,
    st: &Settings,
    call: &Call,
    by: &str,
    at: f64,
) -> Result<Outcome, String> {
    // places.py:241-252 the call itself.
    let bad = |why: String| Outcome::Refused("bad-call", why);
    if by.is_empty() {
        return Ok(bad("no proved acting seat".into()));
    }
    if matches!(call.act, "hold" | "release")
        && call.why.as_deref().is_none_or(|w| w.trim().is_empty())
    {
        return Ok(bad(format!("{} says why", call.act)));
    }
    if call.act != "release"
        && (call.role.as_deref().is_none_or(str::is_empty)
            || call.revision.as_deref().is_none_or(str::is_empty))
    {
        return Ok(bad(format!(
            "--role and --brief (the brief revision you read) go with {}",
            call.act
        )));
    }
    let wrote = record.locked(|r| {
        // The one step (places.py:266-284): judged under the record's lock, against the row as it stands there.
        let rec = r.get(&call.id).cloned();
        let plan = match judge(st, rec.as_ref(), call, by, at) {
            Ok(plan) => plan,
            Err(halt) => return Ok(Err(halt)),
        };
        let rec = rec.expect("judged present");
        // follow.py:2508-2538 Follow.mark: drop in the same append, the claim record set, the act named.
        let mut refs: Vec<Value> = rec
            .get("refs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(drop) = &plan.drop {
            refs.retain(|r| r.as_str() != Some(drop));
        }
        let key = s(&plan.placed, "key").to_owned();
        let mut row = rec.clone();
        row.insert("refs".into(), Value::Array(refs));
        row.insert(
            "rev".into(),
            Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1),
        );
        row.insert("placed".into(), Value::Object(plan.placed.clone()));
        let note = format!(
            "{} {key}{}",
            call.act,
            call.why
                .as_deref()
                .map(|w| format!(": {w}"))
                .unwrap_or_default()
        );
        stamp(&mut row, call.act, by, Value::from(note), at);
        r.publish(row, Expect::Row(&rec))?;
        Ok(Ok(said_line(call, &plan.placed)))
    });
    Ok(match wrote? {
        Ok((line, key)) => Outcome::Acted { line, key },
        Err(Halt::Same(state)) => {
            Outcome::Same(said(&format!("fab task place {}", call.id), &state))
        }
        Err(Halt::Refused(name, why)) => Outcome::Refused(name, why),
    })
}

/// places.py:549-556 the acted line, and the key it acted under.
fn said_line(call: &Call, placed: &Row) -> (String, String) {
    let key = s(placed, "key").to_owned();
    let line = match call.act {
        "hold" => format!("held {} ({key}): {}", call.id, s(placed, "why")),
        _ => format!(
            "released {} from {} ({key}): {}",
            call.id,
            s(placed, "seat"),
            s(placed, "why")
        ),
    };
    (line, key)
}

enum Halt {
    Same(String),
    Refused(&'static str, String),
}

fn no(name: &'static str, why: String) -> Halt {
    Halt::Refused(name, why)
}

/// places.py:310-381 Door._judge, to the room.
fn judge(st: &Settings, rec: Option<&Row>, call: &Call, by: &str, at: f64) -> Result<Plan, Halt> {
    let rid = call.id.as_str();
    let Some(rec) = rec else {
        return Err(no("empty-demand", format!("no record {rid}")));
    };
    if closed(rec) {
        return Err(no("empty-demand", format!("{rid} is {}", s(rec, "state"))));
    }
    // taskrows.tagged_project: `about` wins over `project`.
    let project = crate::verbs::tagged_project(rec);
    let Some(allowed) = project_seats(&st.places_projects, project) else {
        return Err(no(
            "switched-off",
            format!(
                "project {} is not in places.projects",
                project.unwrap_or("UNKNOWN")
            ),
        ));
    };
    let refs: Vec<&str> = rec
        .get("refs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let holder = refs.iter().find_map(|r| r.strip_prefix(CLAIM_REF));
    let placed = obj(rec, "placed");
    let live = door_claim(rec, holder);
    if call.act == "release" {
        let (Some(live), Some(holder)) = (live, holder) else {
            return Err(no("not-placed", format!("{rid} carries no live placement")));
        };
        if by != holder && by != s(live, "by") {
            return Err(no(
                "not-placed",
                format!(
                    "only {holder} (holding) or {} (placer) releases it",
                    s(live, "by")
                ),
            ));
        }
        let mut released = live.clone();
        for (k, v) in [
            ("state", json!("released")),
            ("released", json!(at)),
            ("why", json!(call.why)),
            ("released_by", json!(by)),
        ] {
            released.insert(k.into(), v);
        }
        return Ok(Plan {
            drop: Some(format!("{CLAIM_REF}{holder}")),
            placed: released,
        });
    }
    if !refs.contains(&LIST_REF) {
        return Err(no(
            "empty-demand",
            format!("{rid} is not on the list (no {LIST_REF} ref)"),
        ));
    }
    let role = call.role.as_deref().unwrap_or("");
    let revision = call.revision.as_deref().unwrap_or("");
    let current =
        brief_revision(&st.places_briefs, role).map_err(|why| no("brief-withdrawn", why))?;
    if current != revision {
        return Err(no(
            "brief-revised",
            format!("role {role}'s brief reads {current} now, not {revision}"),
        ));
    }
    let why = call.why.clone().unwrap_or_default();
    if call.act == "hold"
        && holder.is_none()
        && placed.is_some_and(|p| s(p, "state") == "held" && s(p, "why") == why)
    {
        let p = placed.expect("checked");
        return Err(Halt::Same(format!(
            "held ({}): {}",
            s(p, "key"),
            s(p, "why")
        )));
    }
    let (mut drop, mut lapsed_on) = (None, Value::Null);
    if let Some(holder) = holder {
        let Some(live) = live else {
            return Err(no(
                "row-claimed",
                format!("{rid} is claimed by {holder} (its own claim)"),
            ));
        };
        let seat = call.seat.as_deref();
        if matches!(call.act, "place" | "move")
            && seat == Some(holder)
            && s(live, "role") == role
            && s(live, "brief") == revision
            && !lapsed(live, at)
        {
            let state = if s(live, "state") == "picked" {
                "picked up".to_owned()
            } else {
                format!(
                    "waits for pick-up until {}",
                    iso(f(live, "until").unwrap_or(0.0))
                )
            };
            return Err(Halt::Same(format!(
                "{} on {holder} ({}, {state})",
                s(live, "state"),
                s(live, "key")
            )));
        }
        if lapsed(live, at) {
            // places.py:351-355 a lapsed placement is dropped in the same append, its evidence about the seat carried.
            drop = Some(format!("{CLAIM_REF}{holder}"));
            lapsed_on = json!({"seat": holder, "at": live.get("until"), "row": rid});
        } else if call.act == "move" && seat != Some(holder) {
            if s(live, "state") != "placed" {
                let picked = f(live, "picked").unwrap_or(at);
                return Err(no("move-unreleased", format!("{holder} picked {rid} up at {}; it releases it first (`fab task place {rid} --release WHY`)", iso(picked))));
            }
            drop = Some(format!("{CLAIM_REF}{holder}"));
        } else {
            let hint = if call.act == "place" && seat != Some(holder) {
                "; MOVE moves it"
            } else {
                ""
            };
            return Err(no(
                "row-claimed",
                format!("{rid} is placed on {holder} (key {}){hint}", s(live, "key")),
            ));
        }
    } else if call.act == "move" {
        return Err(no(
            "not-placed",
            format!("{rid} is on no seat, so there is nothing to move; place it"),
        ));
    }
    let key = placed
        .map(|p| s(p, "key"))
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("role-{role}-{rid}"));
    if call.act == "hold" {
        // A hold reaches here with no claim on the row, or a lapsed one it drops (places.py:366-367 cannot fire).
        let placed = json!({"key": key, "role": role, "seat": null, "by": by, "at": at, "state": "held",
                            "brief": revision, "why": why, "lapsed": lapsed_on});
        return Ok(Plan {
            drop,
            placed: placed.as_object().cloned().unwrap_or_default(),
        });
    }
    let seat = call.seat.as_deref().unwrap_or("");
    if !allowed.iter().any(|a| a == seat) {
        return Err(no(
            "seat-not-allowed",
            format!(
                "places.projects does not name {seat} for project {}",
                project.unwrap_or("")
            ),
        ));
    }
    if refs.contains(&format!("{READER}{seat}").as_str()) {
        return Err(no(
            "seat-not-allowed",
            format!("{seat} is {rid}'s reader, so not its builder"),
        ));
    }
    if refs.contains(&NEEDS_STRONG) {
        // places.py:390-395; gen5 reads no seat record, so the family is UNKNOWN and no strong row fits.
        let mut strong: Vec<&str> = st
            .strong_families
            .iter()
            .map(|w| w.trim())
            .filter(|w| !w.is_empty())
            .collect();
        strong.sort();
        strong.dedup();
        let named = if strong.is_empty() {
            "none".to_owned()
        } else {
            strong.join(", ")
        };
        return Err(no("seat-not-allowed", format!("{rid} needs a strong seat (places.strong_families: {named}); {seat}'s family is UNKNOWN")));
    }
    room(call)
}

/// places.py:425-433 the room: the seat's lane record did not read.
fn room(call: &Call) -> Result<Plan, Halt> {
    Err(no(
        "stale-sensor",
        format!(
            "the lane record of {} did not read: {NO_CENSUS}",
            call.seat.as_deref().unwrap_or("")
        ),
    ))
}

/// places.py:112-127 the seats `places.projects` lets the door load for `project` (`project=seat+seat`), or None.
fn project_seats(words: &[String], project: Option<&str>) -> Option<Vec<String>> {
    let want = project.unwrap_or("");
    let mut found = None;
    for word in words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        if let Some((name, rest)) = word.split_once('=') {
            if !name.trim().is_empty() && name.trim() == want {
                found = Some(
                    rest.trim()
                        .split('+')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                );
            }
        }
    }
    found
}

/// places.py:130-139 the first 12 hex of the role's brief file's sha256.
pub(crate) fn brief_revision(words: &[String], role: &str) -> Result<String, String> {
    let mut path = None;
    for word in words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        if let Some((name, rest)) = word.split_once('=') {
            if !name.trim().is_empty() && name.trim() == role {
                path = Some(rest.trim().to_owned());
            }
        }
    }
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return Err(format!(
            "places.briefs names no brief for role {}",
            repr(role)
        ));
    };
    // places.py:136 `open(os.path.expanduser(path), "rb")`: expanduser rewrites a LEADING `~` as the home directory, so
    // bare `~` is `$HOME`, `~/x` is `$HOME/x`, and `~user` is that user's home; a `~` anywhere else and a spelled-out
    // absolute path are left as they are.
    const MAX_BRIEF_BYTES: u64 = 4 << 20;
    let full = expanduser(&path);
    let read = fleetd_infra::fs::shared_target(Path::new(&full))
        .and_then(|target| fleetd_infra::fs::read_no_follow(&target, MAX_BRIEF_BYTES, false));
    match read {
        Ok((bytes, _)) => Ok(fleetd_infra::crypto::sha256_hex(&bytes)[..12].to_owned()),
        Err(e) => Err(format!(
            "the brief {path} does not read: {}",
            crate::text::strerror(&e)
        )),
    }
}

/// places.py:136 gen3 reads the brief through `os.path.expanduser`. Python's rule: a path starting `~` gets its leading
/// `~` or `~user` replaced by the home directory named; anything else is returned unchanged. `~` alone is `$HOME`;
/// `~user` is that account's home from the passwd map (gen3 gets it from the OS). An account that does not resolve
/// leaves the path as written, so the read reports the path the settings named, never a wrong one.
fn expanduser(path: &str) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_owned();
    };
    let (user, tail) = match rest.split_once('/') {
        Some((user, _)) => (user, &rest[user.len()..]),
        None => (rest, ""),
    };
    if user.is_empty() {
        return match std::env::var("HOME") {
            Ok(home) => format!("{home}{tail}"),
            Err(_) => path.to_owned(),
        };
    }
    match passwd_home(user) {
        Some(home) => format!("{home}{tail}"),
        None => path.to_owned(),
    }
}

/// An account's home directory from `/etc/passwd` (gen3's `os.path.expanduser` reads the same map through the C
/// library). None when the account is not named.
fn passwd_home(user: &str) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != user {
            return None;
        }
        fields.nth(4).map(str::to_owned)
    })
}

/// places.py:163-168 the row's placement when it is the claim the row carries.
pub(crate) fn door_claim<'a>(rec: &'a Row, holder: Option<&str>) -> Option<&'a Row> {
    obj(rec, "placed").filter(|p| {
        matches!(s(p, "state"), "placed" | "picked")
            && !s(p, "seat").is_empty()
            && Some(s(p, "seat")) == holder
    })
}

/// places.py:171-181 a live claim past its `until` (no running lane is read: duty 2's census).
pub(crate) fn lapsed(live: &Row, at: f64) -> bool {
    match live.get("until") {
        None | Some(Value::Null) => 0.0 <= at,
        Some(v) => v.as_f64().is_none_or(|until| until <= at),
    }
}

fn log(path: &Path, doc: &Value) {
    let Ok(line) = serde_json::to_string(doc) else {
        return;
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    if let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        if file.metadata().is_ok_and(|m| m.is_file()) {
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{expanduser, passwd_home};

    // Expected values come from running `python3 -c 'import os; ...print(os.path.expanduser(p))'` (DECISIONS.md:18).
    #[test]
    fn expanduser_matches_pythons_rule_for_a_leading_tilde() {
        let home = std::env::var("HOME").unwrap_or_default();
        // `~` alone and `~/x` are the invoking user's home; not a rewrite of any other `~`.
        assert_eq!(expanduser("~"), home);
        assert_eq!(expanduser("~/brief.md"), format!("{home}/brief.md"));
        // A non-leading tilde, and an empty string, are returned unchanged.
        assert_eq!(expanduser("rel/~/brief.md"), "rel/~/brief.md");
        assert_eq!(expanduser(""), "");
        // An ordinary absolute path is untouched.
        assert_eq!(expanduser("/abs/brief.md"), "/abs/brief.md");
        // `~<user>` names that account's home from passwd; when the account is unknown, the path is unchanged. Derive
        // the expected value from the same passwd map, so the test asserts the RULE, not a specific account.
        let me = std::env::var("USER").unwrap_or_default();
        if let Some(h) = passwd_home(&me) {
            assert_eq!(
                expanduser(&format!("~{me}/brief.md")),
                format!("{h}/brief.md")
            );
        }
        let unknown = "~no-such-account-8f3a/brief.md";
        assert_eq!(expanduser(unknown), unknown);
    }

    #[test]
    fn log_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-places-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        let link = dir.join("places.jsonl");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        super::log(&link, &serde_json::json!({"ev": "place"}));
        let content = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(content, "keep\n", "places::log must refuse symlink target");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn brief_revision_rejects_oversized_brief_without_oom() {
        let dir = std::env::temp_dir().join(format!("g5-w3-places-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("brief.md");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len((4 << 20) + 1).unwrap();
        drop(f);
        let res = brief_revision(&[format!("coder={}", big.display())], "coder");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "oversized brief must be refused");
    }
}
