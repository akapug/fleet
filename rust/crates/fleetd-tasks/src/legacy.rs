//! A row past `tasks.archive_trigger_pct` has its oldest comments archived before the append (crate::archive, applied in
//! `Tasks::legacy_amend`), as on the native path.
//!
//! Auto-meld prepare and post-commit reconciliation (`crate::automeld`) run on legacy claim, handoff and update writes
//! without inventing a native task row; the claim's disclosure line is not built here. A
//! cited commit is proven before the write (crate::commitproof, in `verbs::fenced`) and rides on the row as
//! `observed.commit` or `closed_commit`.

use crate::argv::Parsed;
use crate::clock::now;
use crate::record::{closed, s, Row};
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

pub(crate) fn pick(native: Option<&Row>, legacy: Option<&Row>) -> Home {
    match (native, legacy) {
        (Some(n), _) if !closed(n) => Home::Native,
        (_, Some(l)) if open(l) => Home::Legacy,
        (Some(_), _) => Home::Native,
        (_, Some(_)) => Home::Legacy,
        _ => Home::Absent,
    }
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
    /// The rank the door mints into this write's `observed` record (the sig-v2 epistemic-rank port): `told` for
    /// the CLI door, `measured` for an in-process machine write. Set by the caller, never read from the request.
    pub(crate) observed_rank: &'static str,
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
        let note = match verb {
            "update" if !ref_paths.is_empty() => "ref update".to_owned(),
            "update" if project.is_some() => "project move".to_owned(),
            "update" if !add_labels.is_empty() || !remove_labels.is_empty() => "label update".to_owned(),
            "update" => format!("priority {}", priority.as_deref().unwrap_or_default()),
            "observed" => flag(&got.opts, "evidence").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" "),
            "claim" => String::new(),
            _ => got.text.join(" "),
        };
        if verb != "claim" && note.trim().is_empty() {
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
            observed_rank: "told",
        })
    }

    /// The amended snapshot of `prev`, the row `ledger` holds now, or None when the write would change nothing.
    pub(crate) fn change(&mut self, prev: &Row, ledger: &std::path::Path) -> Result<Option<Row>, String> {
        let (id, by, now) = (self.id.clone(), self.by.clone(), self.now);
        let status = prev.get("status").map_or("None".into(), plain);
        if self.verb == "update" {
            return Ok(self.updated(prev));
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
            comments.push(json!({"by": by, "text": self.note, "ts": now, "door": null}));
            let mut row = derived(prev, now);
            row.insert("comments".into(), Value::Array(comments));
            return Ok(Some(row));
        }
        if !open(prev) {
            return Err(format!("{id} is already {status}; nothing was recorded"));
        }
        let note = self.note.clone();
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
        let held = (self.verb == "close" && !self.qa.is_empty()).then(|| hold_why(prev, &note, self.fold.as_ref(), self.proof.is_some())).flatten();
        if let Some(why) = held {
            let asked = prev.get("qa_close").filter(|q| q.is_object());
            if labels.iter().any(|l| l.as_str() == Some(self.qa.as_str())) && asked.and_then(|a| a.get("reason")).and_then(Value::as_str) == Some(note.as_str()) {
                return Ok(None);
            }
            self.held = Some(format!("{id} is {}, NOT closed: {why}; record a check with fab task observed {id} --evidence TEXT --close", self.qa));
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
        }
        if self.verb == "close" && !text::specific(&note) && !row_evidence(&prev) {
            row.insert("closed_unverified".into(), json!({"why": "closed on a described outcome with no checkable token", "by": by, "ts": now}));
        } else {
            row.remove("closed_unverified");
        }
        Ok(Some(row))
    }

    fn updated(&mut self, prev: &Row) -> Option<Row> {
        let (by, now, why) = (self.by.clone(), self.now, self.because.clone());
        if !self.ref_paths.is_empty() {
            let (mut row, old) = crate::update::ref_fields(prev, &self.ref_paths)?;
            let shown = |list: &[String]| if list.is_empty() { "none".to_owned() } else { list.join(", ") };
            row.insert(
                "ref_correction".into(),
                json!({"from": old, "to": self.ref_paths.clone(), "by": &by, "at": now, "because": &why}),
            );
            row.insert("last_updated".into(), json!(now));
            row.insert("read_root".into(), Value::from(read_root(prev)));
            self.moved = Some(format!("ref {} -> {}", shown(&old), shown(&self.ref_paths)));
            return Some(row);
        }
        if let Some(target) = self.project.clone() {
            let (mut row, _old) = crate::update::move_fields(prev, &target, &by, now, &why)?;
            row.insert("last_updated".into(), json!(now));
            row.insert("read_root".into(), Value::from(read_root(prev)));
            self.moved = Some(target);
            return Some(row);
        }
        if !self.add_labels.is_empty() || !self.remove_labels.is_empty() {
            let (mut row, _note) = crate::update::label_fields(prev, &self.add_labels, &self.remove_labels, &by, now, &why)?;
            row.insert("last_updated".into(), json!(now));
            row.insert("read_root".into(), Value::from(read_root(prev)));
            return Some(row);
        }
        let rank = self.priority.clone().unwrap_or_default();
        let held = prev.get("priority_because").and_then(|h| h.get("because")).and_then(Value::as_str).unwrap_or("");
        if s(prev, "priority") == rank && (why.is_empty() || why == held) {
            return None;
        }
        let mut row = derived(prev, now);
        row.insert("priority".into(), Value::from(rank));
        if why.is_empty() {
            row.remove("priority_because");
        } else {
            row.insert("priority_because".into(), json!({"because": why, "by": by, "at": now}));
        }
        Some(row)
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
            "observed" if self.observed_close => format!("observed and closed {id}"),
            "observed" => format!("observed {id}"),
            "comment" => format!("commented on {id}"),
            "update" => match (&self.moved, &self.ref_paths) {
                (Some(target), paths) if paths.is_empty() => format!("moved {id} to project {target}"),
                (Some(_), paths) => format!("corrected {id}'s ref to {}", paths.join(", ")),
                (None, _) => format!("updated {id}"),
            },
            _ => format!("closed {id}"),
        }
    }
}
