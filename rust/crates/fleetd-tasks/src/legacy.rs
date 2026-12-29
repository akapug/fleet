//! A row past `archive::TRIGGER_PCT` has its oldest comments archived before the append (crate::archive, applied in
//! `Tasks::legacy_amend`), as on the native path.
//!
//! Auto-meld prepare and post-commit reconciliation (`crate::automeld`) run on legacy claim, handoff and update writes
//! without inventing a native task row; the claim's disclosure line is not built here. A
//! cited commit is proven before the write (crate::commitproof, in `verbs::fenced`) and rides on the row as
//! `observed.commit` or `closed_commit`.

use crate::argv::Parsed;
use crate::clock::now;
use crate::record::{closed, s, Record, Row};
use crate::text::{self, repr};
use crate::union::{Paths, Rows};
use crate::verbs::{bare_verdict, flag, hold_why, plain, row_evidence, switch, truthy, CLAIM_REF, REFS_MAX};
use serde_json::{json, Value};
use std::path::PathBuf;

pub(crate) const LEGACY_OPEN: [&str; 2] = ["open", "in_progress"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Home {
    Native,
    Legacy,
    Absent,
}

pub(crate) fn open(row: &Row) -> bool {
    LEGACY_OPEN.contains(&s(row, "status"))
}

/// The one tie-break between an id's two records, which every reader and writer of either asks: the native record, live or closed.
pub(crate) fn pick(native: Option<&Row>, legacy: Option<&Row>) -> Home {
    match (native, legacy) {
        (Some(n), Some(l)) if closed(n) && open(l) && !written_by_close(n, l) => Home::Legacy,
        (Some(n), Some(l)) if closed(n) && written_after_close(n, l) => Home::Legacy,
        (Some(_), _) => Home::Native,
        (None, Some(_)) => Home::Legacy,
        (None, None) => Home::Absent,
    }
}

/// Who a routed row says wrote it and when: each record on it that names a writer (`by`) beside a time (`ts` or `at`): a
/// comment, an observation, a correction, a rank; and its close. The union folds no history, so this is what it can say.
pub(crate) fn writes(row: &Row) -> Vec<(String, f64)> {
    fn walk(v: &Value, out: &mut Vec<(String, f64)>) {
        match v {
            Value::Array(all) => all.iter().for_each(|v| walk(v, out)),
            Value::Object(m) => {
                if let (Some(by), Some(at)) = (m.get("by").and_then(Value::as_str), first_stamp(m, &["ts", "at"])) {
                    out.push((by.to_owned(), at));
                }
                m.values().for_each(|v| walk(v, out));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    row.values().for_each(|v| walk(v, &mut out));
    out.extend(row.get("closed_by").and_then(Value::as_str).map(str::to_owned).zip(first_stamp(row, &["closed_at"])));
    out
}

/// A routed row's last write, by its own stamp.
pub(crate) fn last_write(row: &Row) -> Option<f64> {
    first_stamp(row, &["last_updated"])
}

/// When a routed row was filed.
pub(crate) fn filed(row: &Row) -> Option<f64> {
    first_stamp(row, &["created", "ts"])
}

/// When a closed routed row closed: its own stamp, else its last write.
pub(crate) fn ended(row: &Row) -> Option<f64> {
    first_stamp(row, &["closed_at", "last_updated"])
}

fn stamp_of(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite()).or_else(|| v.as_str().and_then(crate::clock::parse_stamp))
}

/// First non-null stamp field present on `row`; a present but unparseable field yields None rather than falling back to
/// an older creation stamp (`ts`).
fn first_stamp(row: &Row, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(v) = row.get(*k).filter(|v| !v.is_null()) {
            return stamp_of(v);
        }
    }
    None
}

fn close_stamps(native: &Row, legacy: &Row) -> (Option<f64>, Option<f64>) {
    let closed_at = match native.get("closed").and_then(|c| c.get("at")).filter(|v| !v.is_null()) {
        Some(v) => stamp_of(v),
        None => first_stamp(native, &["at", "ts"]),
    };
    let written = first_stamp(legacy, &["last_updated", "closed_at", "at", "ts"]);
    (written, closed_at)
}

/// Whether the open copy `legacy` is as old as `native`'s close, by both rows' own stamps: a routed row's last write is its
/// `last_updated`, and either row's else its `at` or `ts`.
fn written_by_close(native: &Row, legacy: &Row) -> bool {
    matches!(close_stamps(native, legacy), (Some(written), Some(closed)) if written <= closed)
}

/// Whether `legacy` was written strictly after `native`'s close, by both rows' own stamps.
fn written_after_close(native: &Row, legacy: &Row) -> bool {
    matches!(close_stamps(native, legacy), (Some(written), Some(closed)) if written > closed)
}

/// The routed rows that speak for their id ([`pick`]), open and closed.
pub(crate) fn routed<'a>(rows: &'a Rows, record: &'a Record) -> impl Iterator<Item = (&'a str, &'a Row)> {
    rows.rows.iter().map(|(id, row)| (id.as_str(), &**row)).filter(|(id, row)| pick(record.get(id), Some(*row)) == Home::Legacy)
}

/// Whether a routed row was continued as another row, which speaks for it.
pub(crate) fn continued(row: &Row) -> bool {
    row.get("continued_as").is_some_and(truthy)
}

/// The open rows only the routed union holds: those of [`routed`] that are open and not continued as another row.
pub(crate) fn routed_open<'a>(rows: &'a Rows, record: &'a Record) -> impl Iterator<Item = (&'a str, &'a Row)> {
    routed(rows, record).filter(|(_, row)| open(row) && !continued(row))
}

pub(crate) fn home(rows: &Rows, paths: &Paths, id: &str) -> Result<(PathBuf, String), String> {
    let held = rows.resolve(id).to_owned();
    if let Some(project) = rows.homes.get(&held) {
        return match rows.routes.get(project) {
            Some(route) => Ok((route.ledger.clone(), held)),
            None => Err(format!("{id} is homed to project {project}, whose route names no ledger")),
        };
    }
    if let Some((prefix, _)) = id.split_once('/').filter(|(p, _)| !p.is_empty() && *p != "task") {
        if let Some(route) = rows.routes.values().rev().find(|r| !r.keep_numbers && r.prefix == prefix) {
            return Ok((route.ledger.clone(), held));
        }
    }
    Ok((paths.ledger.clone(), held))
}

pub(crate) fn read_root(prev: &Row) -> String {
    let text = fleetd_infra::pyjson::dumps(&fleetd_infra::pyjson::PyJson::from(&Value::Object(prev.clone())));
    fleetd_infra::crypto::sha256_hex(text.as_bytes())[..16].to_owned()
}

/// The amended snapshot's stamp: the instant it was written and the root it was derived from.
pub(crate) fn derived(prev: &Row, now: f64) -> Row {
    let mut row = prev.clone();
    row.insert("last_updated".into(), json!(now));
    row.insert("read_root".into(), Value::from(read_root(prev)));
    row
}

/// One legacy write: the change `Union::amend` runs on the row under its ledger's lock, and the answer it makes of it.
pub(crate) struct Write {
    verb: String,
    id: String,
    by: String,
    note: String,
    closing: bool,
    observed_close: bool,
    qa: String,
    fold: Option<Result<(), String>>,
    now: f64,
    proof: Option<Value>,
    /// The message a held close answers with, and the position a repeated comment's text already holds.
    held: Option<String>,
    pub(crate) not_closed: bool,
    found: Option<usize>,
    claimed_by_you: Option<String>,
    /// `update`'s ask: the rank, the project the row moves to, or label edits, and the reason; the move's target once written.
    priority: Option<String>,
    project: Option<String>,
    add_labels: Vec<String>,
    remove_labels: Vec<String>,
    ref_paths: Vec<String>,
    because: String,
    moved: Option<String>,
    /// task/6062: `standdown`'s ask. `--until` as it was written (None for `--end WHY`, which takes the hold off), the
    /// deadline once parsed, and the first words of an ended hold's reason.
    until_asked: Option<String>,
    ends: String,
    end: bool,
    until: Option<f64>,
    was: Option<String>,
    /// The rank the door mints into this write's `observed` record (the sig-v2 epistemic-rank port): `told` for
    /// the CLI door, `measured` for an in-process machine write. Set by the caller, never read from the request.
    pub(crate) observed_rank: &'static str,
    /// Nothing is left for a hold to ask (`close::Decision::checked`).
    pub(crate) checked: bool,
    pub(crate) helper: Option<String>,
    /// What a close on the project lead's word over a row that names no path is proved on: the one honest line, kept
    /// on the row as `closed_on_word` and said in the answer. Set inside the write, which is where the row's own
    /// scope reads; None for every other write.
    answered: Option<String>,
}

impl Write {
    pub(crate) fn new(verb: &str, id: &str, by: &str, got: &Parsed, qa: &str, fold: Option<Result<(), String>>, proof: Option<Value>) -> Result<Write, String> {
        if verb == "claim" && switch(&got.opts, "force") {
            return Err(format!("--force moves a native row; {id} lives in a legacy ledger, whose claim has no fence"));
        }
        if verb == "update" && crate::update::clock_asked(got) {
            return Err(format!("{id} has no native clock record; `fleet step {id} --act TEXT --due WHEN` admits one. A row is held from dispatch, and from the idle-credit and lane-deficit nags, by `fab task comment {id} \"BLOCKED: <why>\"`"));
        }
        let (priority, project) = (flag(&got.opts, "priority").map(str::to_owned), flag(&got.opts, "project").map(str::to_owned));
        let (add_labels, remove_labels) = crate::update::label_args(got);
        let ref_paths = crate::update::ref_asked(got);
        // task/6062: `standdown` shares one argument check with native `update::standdown` so routed rows refuse
        // `--end` mixed with `--until`/`--ends`/text and oversized reasons the same way native rows do.
        let standdown_args = (verb == "standdown").then(|| crate::update::check_standdown_args(got, by)).transpose()?;
        let end = standdown_args.as_ref().is_some_and(|(ended, _)| ended.is_some());
        let note = match verb {
            "update" if !ref_paths.is_empty() => "ref update".to_owned(),
            "update" if project.is_some() => "project move".to_owned(),
            "update" if !add_labels.is_empty() || !remove_labels.is_empty() => "label update".to_owned(),
            "update" => format!("priority {}", priority.as_deref().unwrap_or_default()),
            "observed" => flag(&got.opts, "evidence").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" "),
            "claim" => String::new(),
            "standdown" => match standdown_args {
                Some((Some(why), _)) => why,
                Some((None, reason)) => reason,
                None => String::new(),
            },
            _ => got.text.join(" "),
        };
        if verb != "claim" && verb != "standdown" && note.trim().is_empty() {
            return Err(format!("a {verb} needs nonempty {}", if verb == "observed" { "evidence" } else { "text" }));
        }
        Ok(Write {
            verb: verb.to_owned(),
            id: id.to_owned(),
            by: by.to_owned(),
            note,
            closing: verb == "close" || switch(&got.opts, "close"),
            observed_close: switch(&got.opts, "close"),
            qa: qa.trim().to_owned(),
            fold,
            now: now(),
            proof,
            answered: None,
            held: None,
            found: None,
            claimed_by_you: None,
            priority,
            project,
            add_labels,
            remove_labels,
            ref_paths,
            because: crate::update::because(got),
            moved: None,
            until_asked: (verb == "standdown" && !end).then(|| flag(&got.opts, "until").unwrap_or("").to_owned()),
            ends: if verb == "standdown" && !end { flag(&got.opts, "ends").unwrap_or("").trim().to_owned() } else { String::new() },
            end,
            until: None,
            was: None,
            observed_rank: "told",
            checked: false,
            helper: None,
            not_closed: false,
        })
    }

    /// The amended snapshot of `prev`, the row `ledger` holds now, or None when the write would change nothing.
    pub(crate) fn change(&mut self, prev: &Row, ledger: &std::path::Path, root: &std::path::Path, st: &crate::settings::Settings) -> Result<Option<Row>, String> {
        let (id, by, now) = (self.id.clone(), self.by.clone(), self.now);
        let status = prev.get("status").map_or("None".into(), plain);
        if self.verb == "update" {
            return self.updated(prev);
        }
        if self.verb == "claim" {
            if !open(prev) {
                return Err(format!("{id} is {status}; nothing to claim"));
            }
            let refs: Vec<String> = prev.get("refs").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|r| match r {
                    Value::String(t) => Some(t.clone()),
                    Value::Number(_) => Some(plain(r)),
                    _ => None,
                })
                .collect();
            if let Some(held) = refs.iter().find(|r| r.starts_with(CLAIM_REF)) {
                let holder = &held[CLAIM_REF.len()..];
                if holder.to_lowercase() == by.to_lowercase() {
                    self.claimed_by_you = Some(format!("claimed by you ({held})"));
                    return Ok(None);
                }
                return Err(format!("{id} is claimed by {holder} ({held}); a second taker is refused"));
            }
            if prev.get("owner").filter(|o| truthy(o)).map_or(String::new(), plain).trim().to_lowercase() == by.to_lowercase() {
                return Err(format!("{id} is already yours (owner {by}), so it is not unclaimed work to take"));
            }
            if refs.len() >= REFS_MAX {
                return Err(format!("{id} carries {} refs, the most a row holds", refs.len()));
            }
            let mut row = derived(prev, now);
            let mut refs: Vec<Value> = refs.into_iter().map(Value::from).collect();
            refs.push(Value::from(format!("{CLAIM_REF}{by}")));
            row.insert("refs".into(), Value::Array(refs));
            return Ok(Some(row));
        }
        if self.verb == "comment" {
            // K8: an ended row in the old ledger takes no comment; the live continuation is named when it carries one.
            if !open(prev) {
                let onward = prev.get("continued_as").filter(|c| truthy(c)).map_or("none named".into(), plain);
                return Err(format!("{id} is {status} in {}, an ended row in the old ledger; nobody reads its comments. Comment on the live row ({onward}), or file one", ledger.display()));
            }
            let mut comments: Vec<Value> = prev.get("comments").and_then(Value::as_array).into_iter().flatten().filter(|c| c.is_object()).cloned().collect();
            self.found = comments.iter().rposition(|c| c.get("by").and_then(Value::as_str) == Some(by.as_str()) && c.get("text").and_then(Value::as_str) == Some(self.note.as_str())).map(|at| at + 1);
            if self.found.is_some() {
                return Ok(None);
            }
            let mut entry = json!({"by": by, "text": self.note, "ts": now, "door": null});
            if let Some(helper) = self.helper.as_deref() {
                entry.as_object_mut().unwrap().insert("helper".into(), Value::String(helper.to_owned()));
            }
            comments.push(entry);
            let mut row = derived(prev, now);
            row.insert("comments".into(), Value::Array(comments));
            return Ok(Some(row));
        }
        if self.verb == "standdown" {
            // task/6062: the hold is written in the ledger the row lives in, by the shapes the native record writes
            // (crate::update::hold_over and end_hold), so a row the stand-down verb once refused by name ("no task
            // <id> in the native record") can be stood down, renewed and ended like a native one.
            if !open(prev) {
                return Err(format!("{id} is {status}; nothing to stand down"));
            }
            let mut row = derived(prev, now);
            if self.end {
                let Some(hold) = crate::update::hold_of(prev) else { return Err(format!("{id} is not stood down")); };
                self.was = Some(crate::update::was_held(hold));
                crate::update::end_hold(&mut row, &by, &self.note, now)?;
                return Ok(Some(row));
            }
            if self.note.trim().is_empty() && crate::update::hold_of(prev).is_none() {
                return Err(format!("{id} is not stood down; a stand-down needs a reason or a row already stood down"));
            }
            let until = self.until_asked.as_deref().map(str::trim).filter(|t| !t.is_empty())
                .map(|word| crate::update::until_of(word, now)).transpose()?;
            let ends = {
                let trimmed = self.ends.trim();
                if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) }
            };
            let hold = Value::Object(crate::update::hold_over(prev, &self.note, &by, until, ends.as_deref(), now));
            let same = |key: &str| prev.get("standdown").and_then(|h| h.get(key)) == hold.get(key);
            if same("reason") && same("until") && same("by") && same("ends") {
                return Ok(None);
            }
            self.until = until;
            row.insert("standdown".into(), hold);
            return Ok(Some(row));
        }
        if !open(prev) {
            return Err(format!("{id} is already {status}; nothing was recorded"));
        }
        let note = self.note.clone();
        // A routed row that names no path of its own closes on the project lead's word, and a machine proof of an unpathed
        // row does not exist: the row keeps the one honest line beside the close it just made. The routed ledger writes no
        // `closed_on_lead_word` of its own (only the native record does), so the caller tells this write that the close
        // was on the lead's word; `checked` carries that word here (a `met-by` close has no proof, so it cannot reach
        // this).
        let on_word = self.closing
            && self.checked
            && self.proof.is_some()
            && !crate::commitproof::has_close_scope(root, st, prev, None, None)
            && self.verb == "close";
        if on_word {
            self.answered = Some(crate::commitproof::ON_YOUR_WORD.to_owned());
        }
        let land = prev.get("landed").filter(|l| l.is_object()).cloned().unwrap_or_else(|| json!({}));
        if self.verb == "observed" && !self.closing {
            if let Some(o) = prev.get("observed").filter(|o| o.is_object()) {
                if o.get("by").and_then(Value::as_str) == Some(by.as_str()) && o.get("evidence").and_then(Value::as_str) == Some(note.as_str()) && o.get("sha") == Some(land.get("sha").unwrap_or(&Value::Null)) {
                    return Ok(None);
                }
            }
        }
        if self.verb == "close" && bare_verdict(&note, prev) {
            return Err(format!("{} says only that the work is finished, and a close must say what was observed: name the path, the command, the count, the row or job id, or the quoted output that settles it (task/1117)", repr(&note)));
        }
        let mut labels: Vec<Value> = prev.get("labels").and_then(Value::as_array).cloned().unwrap_or_default();
        let held = (self.verb == "close" && !self.qa.is_empty()).then(|| hold_why(prev, &note, self.fold.as_ref(), self.proof.is_some() || self.checked)).flatten();
        if let Some(why) = held {
            self.not_closed = true;
            let asked = prev.get("qa_close").filter(|q| q.is_object());
            if labels.iter().any(|l| l.as_str() == Some(self.qa.as_str())) && asked.and_then(|a| a.get("reason")).and_then(Value::as_str) == Some(note.as_str()) {
                return Ok(None);
            }
            self.held = Some(format!("{id} is {}, not closed: {why}; record a check with fab task observed {id} --evidence {} --close{}", self.qa, fleetd_chat::meld::block::shlex_quote(&note), super::verbs::owed_verdict_flags(prev)));
            if !labels.iter().any(|l| l.as_str() == Some(self.qa.as_str())) {
                labels.push(Value::from(self.qa.as_str()));
            }
            let mut row = derived(prev, now);
            row.insert("labels".into(), Value::Array(labels));
            row.insert("qa_close".into(), json!({"reason": note, "why": why, "ts": now, "by": by, "open_children_stay": false}));
            return Ok(Some(row));
        }
        let mut prev = prev.clone();
        if self.verb == "observed" {
            // The observation is the seen-working record the QA hold asked for, so it releases the hold either way.
            let mut seen = derived(&prev, now);
            let mut observed = json!({"evidence": note, "by": by, "ts": now, "owner": land.get("owner"), "land": land.get("land"), "sha": land.get("sha"), "rank": self.observed_rank});
            if let Some(proof) = &self.proof {
                observed["commit"] = proof.clone();
            }
            seen.insert("observed".into(), observed);
            if crate::verbs::close::reverted(self.observed_rank, &note) {
                seen.remove("close_proposal");
            }
            labels.retain(|l| self.qa.is_empty() || l.as_str() != Some(self.qa.as_str()));
            seen.insert("labels".into(), Value::Array(labels));
            seen.remove("qa_close");
            if !self.closing {
                return Ok(Some(seen));
            }
            prev = seen;
        }
        let mut row = derived(&prev, now);
        for (k, v) in [("status", json!("closed")), ("closed_reason", json!(note)), ("closed_by", json!(by)), ("closed_at", json!(now)),
                       ("closed_actor_source", json!("fab")), ("closed_actor_error", Value::Null)] {
            row.insert(k.into(), v);
        }
        if self.verb == "close" {
            if let Some(proof) = &self.proof {
                row.insert("closed_commit".into(), proof.clone());
            }
            if let Some(line) = &self.answered {
                row.insert("closed_on_word".into(), json!(line));
            }
        }
        if self.verb == "close" && !text::specific(&note) && !row_evidence(&prev) {
            row.insert("closed_unverified".into(), json!({"why": "closed on a described outcome with no checkable token", "by": by, "ts": now}));
        } else {
            row.remove("closed_unverified");
        }
        Ok(Some(row))
    }

    fn updated(&mut self, prev: &Row) -> Result<Option<Row>, String> {
        let (by, now, why) = (self.by.clone(), self.now, self.because.clone());
        if !self.ref_paths.is_empty() {
            let Some((mut row, old)) = crate::update::ref_fields(prev, &self.ref_paths)? else { return Ok(None) };
            let shown = |list: &[String]| if list.is_empty() { "none".to_owned() } else { list.join(", ") };
            row.insert(
                "ref_correction".into(),
                json!({"from": old, "to": self.ref_paths.clone(), "by": &by, "at": now, "because": &why}),
            );
            row.insert("last_updated".into(), json!(now));
            row.insert("read_root".into(), Value::from(read_root(prev)));
            self.moved = Some(format!("ref {} -> {}", shown(&old), shown(&self.ref_paths)));
            return Ok(Some(row));
        }
        if let Some(target) = self.project.clone() {
            let Some((mut row, _old)) = crate::update::move_fields(prev, &target, &by, now, &why) else { return Ok(None) };
            row.insert("last_updated".into(), json!(now));
            row.insert("read_root".into(), Value::from(read_root(prev)));
            self.moved = Some(target);
            return Ok(Some(row));
        }
        if !self.add_labels.is_empty() || !self.remove_labels.is_empty() {
            let Some((mut row, _note)) = crate::update::label_fields(prev, &self.add_labels, &self.remove_labels, &by, now, &why) else { return Ok(None) };
            row.insert("last_updated".into(), json!(now));
            row.insert("read_root".into(), Value::from(read_root(prev)));
            return Ok(Some(row));
        }
        let rank = self.priority.clone().unwrap_or_default();
        let held = prev.get("priority_because").and_then(|h| h.get("because")).and_then(Value::as_str).unwrap_or("");
        if s(prev, "priority") == rank && (why.is_empty() || why == held) {
            return Ok(None);
        }
        let mut row = derived(prev, now);
        row.insert("priority".into(), Value::from(rank));
        if why.is_empty() {
            row.remove("priority_because");
        } else {
            row.insert("priority_because".into(), json!({"because": why, "by": by, "at": now}));
        }
        Ok(Some(row))
    }

    /// What the write answers once its ledger took it, or did not need to (said as unchanged by the caller).
    pub(crate) fn answer(&self, wrote: bool) -> String {
        let id = &self.id;
        if !wrote {
            return match (&self.claimed_by_you, self.found) {
                (Some(line), _) => line.clone(),
                (None, Some(at)) => format!("unchanged {id} (comment {at} carries this text)"),
                _ => format!("unchanged {id}"),
            };
        }
        if let Some(held) = &self.held {
            return held.clone();
        }
        match self.verb.as_str() {
            "claim" => format!("{id} is yours ({CLAIM_REF}{})", self.by),
            "standdown" if self.end => format!("stand-down ended {id} (was: {})", self.was.as_deref().unwrap_or("")),
            "standdown" => match self.until {
                Some(until) => format!("stood down {id} until {}", crate::clock::iso(until)),
                None if !self.ends.trim().is_empty() => format!("stood down {id}; what ends it: {}", self.ends.trim()),
                None => format!("stood down {id} with no end; what ends it? Say it in the same words: `fab task standdown {id} --ends TEXT` (or renew it with `--until WHEN`, and end it with `--end WHY`)."),
            },
            "observed" if self.observed_close => format!("observed and closed {id}"),
            "observed" => format!("observed {id}"),
            "comment" => format!("commented on {id}"),
            "update" => match (&self.moved, &self.ref_paths) {
                (Some(target), paths) if paths.is_empty() => format!("moved {id} to project {target}"),
                (Some(_), paths) => format!("corrected {id}'s ref to {}", paths.join(", ")),
                (None, _) => format!("updated {id}"),
            },
            _ => format!("closed {id}{}", self.answered.as_deref().map_or(String::new(), |line| format!(" ({line})"))),
        }
    }
}
