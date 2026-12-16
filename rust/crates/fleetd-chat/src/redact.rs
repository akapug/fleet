//! gen3's `fleet chat redact ID --because TEXT` (fleetd/chatread/redactrow.py): the row's body becomes a tombstone across the
//! room file, the replies that quote it, the delivery cursors and receipts that name its byte offsets, and the disk journal,
//! keeping its id and recording who redacted it and why. Each redaction is also a line in the room's ledger ({n, id, by, at,
//! because}), the one `chat.rows` sends a node's copy past its mark, so the copy rewrites the row too.
//!
//! gen3's in-memory holders of a row's words (the doorbell's queued lines, the owed-ask index, the room and search indexes,
//! the signing cursor) have no counterpart here: this crate reads every one of them from the room file, so the rewrite is
//! what they read next.

use crate::rotate::{remap_cursor, Offsets, Receipts};
use crate::rotate_flush::{
    framed_record, header_shaped, row_line, JCONT, JEND, JFRAME_HEAD, JGAP_NOTE,
};
use fleetd_infra::argv::{self, unknown_flag, Arity, Error as ArgvError, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption, ValueForm};
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore, DM_PREFIX};
use crate::types::ChatRow;
use fleetd_infra::duty::Refusal;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, sync_dir, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet chat redact ID --because TEXT";
const SIG_FIELDS: [&str; 5] = ["ksig", "payload", "next", "display_from", "addressees"];
const RECEIPTS: &str = ".delivery-receipts";

type Row = Map<String, Value>;
/// (lines, notes, rc, the answer's other fields).
pub type Answer = (Vec<String>, Vec<String>, i64, Map<String, Value>);

fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// redactrow.parse_args: (row id, reason) or the refusal.
fn parse_args(args: &[String]) -> Result<(String, String), String> {
    if let Some(bad) = unknown_flag("fleet chat redact", args, &[], &["--because"], None, &[]) { return Err(bad); }
    const GRAMMAR: Grammar<'static> = Grammar {
        flags: &[FlagSpec { name: "--because", aliases: &[], arity: Arity::Value(ValueForm::Next(NextValue::Any)), repeat: Repeat::Last }],
        positionals: Positionals::Intermixed, unknown: UnknownOption::Reject, terminator: Terminator::DoubleDash,
    };
    let parsed = argv::parse(GRAMMAR, args).map_err(|err| match err {
        ArgvError::MissingValue(_) => "fleet chat redact: --because wants a TEXT reason".into(),
        ArgvError::UnknownOption(t) | ArgvError::UnexpectedValue(t) => format!("fleet chat redact: unknown flag {} ({USAGE})", args[t.index]),
        other => format!("fleet chat redact: {other} ({USAGE})"),
    })?;
    let [target] = parsed.remaining.as_slice() else { return Err(USAGE.into()); };
    if target.text.trim().is_empty() { return Err(USAGE.into()); }
    let reason = clean(parsed.effective("--because").next().and_then(|m| m.value.as_ref()).map_or("", |v| v.text.as_str()));
    if reason.is_empty() { return Err("fleet chat redact: --because TEXT is required".into()); }
    Ok((target.text.trim().to_string(), reason))
}

fn tombstone(orig: &Row, actor: &str, reason: &str, when: &str) -> Row {
    let mut tomb = orig.clone();
    tomb.insert(
        "text".into(),
        json!(format!("[redacted by {actor} at {when} \u{2014} {reason}]")),
    );
    tomb.insert(
        "redacted".into(),
        json!({"by": actor, "at": when, "because": reason}),
    );
    for k in SIG_FIELDS {
        tomb.remove(k);
    }
    tomb
}

fn quote_scrubbed(row: &Row) -> Row {
    let mut patched = row.clone();
    patched.insert("rtext".into(), json!("[redacted]"));
    patched.insert("redacted_quote".into(), json!(true));
    patched.remove("ksig");
    patched.remove("payload");
    patched
}

fn quotes(row: &Row, id: &str) -> bool {
    row.get("reply_to").and_then(Value::as_str) == Some(id) && row.contains_key("rtext")
}

fn line_of(row: &Row) -> Vec<u8> {
    let mut out = serde_json::to_vec(row).unwrap_or_default();
    out.push(b'\n');
    out
}

fn said(room: &str, id: &str, meta: &Value) -> String {
    let get = |k: &str| {
        meta.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("?")
            .to_string()
    };
    let id8: String = id.chars().take(8).collect();
    format!("fleet chat [{room}] {id8}: already redacted (by {} at {} \u{2014} {}): nothing was written and nobody was told", get("by"), get("at"), get("because"))
}

/// Write `bytes` beside `path` and rename it over, fsynced: the new file's (dev, ino) before the rename.
fn stage_file(path: &Path, prefix: &str, bytes: &[u8]) -> std::io::Result<(PathBuf, (u64, u64))> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{prefix}{}", std::process::id()));
    let mut fh = open_no_follow(&tmp, fs::OpenOptions::new().write(true).create_new(true), false)?;
    fh.write_all(bytes)?;
    fh.sync_all()?;
    let meta = fh.metadata()?;
    Ok((tmp, (meta.dev(), meta.ino())))
}

/// What the room rewrite found: the row as it stood and its tombstone, already redacted, absent, or refused.
enum Rewrite {
    Done(Row, Row, (u64, u64), Offsets),
    Already(Row),
    Absent,
    Denied(Refusal),
}

pub struct Redactor<'a> {
    pub store: &'a ChatStore,
}

impl Redactor<'_> {
    /// redactrow.redact_answer (fails closed on foreign DMs under `identity_enforcement=on`).
    pub fn answer(&self, request: &Map<String, Value>, actor: &str) -> Answer {
        let settings = self.store.settings();
        match self.answer_gated(request, actor, &settings, &self.store.global_dir) {
            Ok(ans) => ans,
            Err(refusal) => (vec![], vec![format!("fleet chat redact: {}", refusal.reason)], 1, Map::new()),
        }
    }

    /// `chat.redact` with DM party authorization under `fleetd.identity_enforcement` (`on`/`report`).
    /// `chat.read_any_lane` is read-only and never authorizes rewriting another seat's DM.
    pub(crate) fn answer_gated(
        &self,
        request: &Map<String, Value>,
        actor: &str,
        settings: &Settings,
        root: &Path,
    ) -> Result<Answer, Refusal> {
        let none = Map::new;
        let parsed = match request.get("args") {
            None | Some(Value::Null) if request.get("id").is_some_and(|v| !v.is_null()) => {
                let id = request
                    .get("id")
                    .map(crate::render::py_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let reason = clean(request.get("because").and_then(Value::as_str).unwrap_or(""));
                if id.is_empty() || reason.is_empty() {
                    Err(USAGE.to_string())
                } else {
                    Ok((id, reason))
                }
            }
            got => {
                let args: Vec<String> = got
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                parse_args(&args)
            }
        };
        let (target, reason) = match parsed {
            Ok(p) => p,
            Err(e) => return Ok((vec![], vec![e], 2, none())),
        };
        let (exact, room) =
            match crate::locate::locate_rows(self.store, std::slice::from_ref(&target), "redact")
                .remove(0)
            {
                Ok(found) => found,
                Err(e) => return Ok((vec![], vec![format!("fleet chat: {e}")], 1, none())),
            };
        let dm_gate = slug(&room)
            .starts_with(DM_PREFIX)
            .then_some((settings, root));
        let when = crate::store::now_ts();
        let rewrite = match self.store.room_lock(&room) {
            Ok(_lock) => self.rewrite_room(&room, &exact, actor, &reason, &when, dm_gate),
            Err(e) => return Ok((vec![], vec![format!("fleet chat redact: the room stayed locked and nothing was redacted; retry ({e})")], 1, none())),
        };
        let (orig, tomb, old_ident, off_map) = match rewrite {
            Ok(Rewrite::Done(orig, tomb, old_ident, off_map)) => (orig, tomb, old_ident, off_map),
            Ok(Rewrite::Denied(refusal)) => return Err(refusal),
            Ok(Rewrite::Already(tomb)) => {
                let meta = tomb.get("redacted").cloned().unwrap_or(Value::Null);
                // A retry finishes what an incomplete redaction left: the owed-ask scrub is idempotent.
                let tomb_text = tomb.get("text").and_then(Value::as_str).unwrap_or("[redacted]");
                let owed_settings = crate::owedasks::Settings::of(self.store);
                if let Err(e) = crate::owedasks::redact_ask(self.store, &owed_settings, &exact, tomb_text) {
                    let id8: String = exact.chars().take(8).collect();
                    let extra = json!({"room": room, "id": exact, "redacted": meta, "status": "PARTIAL/INCOMPLETE", "partial": true, "errors": [e]});
                    return Ok((
                        vec![],
                        vec![format!("fleet chat [{room}] PARTIAL/INCOMPLETE redaction of {id8}: the row is redacted, but secondary cleanup failed ({e}); retry")],
                        1,
                        extra.as_object().cloned().unwrap_or_default(),
                    ));
                }
                let msg = said(&room, &exact, &meta);
                let notes = self.ledger_note(&room, &tomb);
                let rc = i64::from(!notes.is_empty());
                let extra = json!({"room": room, "id": exact, "redacted": meta, "unchanged": msg});
                return Ok((
                    vec![msg],
                    notes,
                    rc,
                    extra.as_object().cloned().unwrap_or_default(),
                ));
            }
            Ok(Rewrite::Absent) => {
                return Ok((
                    vec![],
                    vec![format!(
                        "fleet chat: no message matches id {}",
                        crate::locate::py_quote(&target)
                    )],
                    1,
                    none(),
                ))
            }
            Err(e) => {
                return Ok((
                    vec![],
                    vec![format!("fleet chat redact: failed to rewrite {room} ({e})")],
                    1,
                    none(),
                ))
            }
        };
        let meta = tomb.get("redacted").cloned().unwrap_or(Value::Null);
        let id8: String = exact.chars().take(8).collect();
        let settings = self.store.settings();
        let where_ = if room.starts_with(crate::store::DM_PREFIX) {
            " dm".to_string()
        } else if room == "main" {
            String::new()
        } else {
            format!(" #{room}")
        };
        let tomb_line = crate::wake::delivery_line(&tomb, &where_, "", &[], &settings);
        crate::doorbell::redact_room(
            self.store,
            &settings,
            &room,
            &exact,
            &tomb,
            &tomb_line,
            old_ident,
            |s| off_map.start(s),
            |e| off_map.end(e),
        );
        // Every store that holds the row's words: a seat's owed-ask ledger caches its text (redactrow.scrub).
        let tomb_text = tomb.get("text").and_then(Value::as_str).unwrap_or("[redacted]");
        let owed_settings = crate::owedasks::Settings::of(self.store);
        let errors: Vec<String> = [
            crate::owedasks::redact_ask(self.store, &owed_settings, &exact, tomb_text),
            self.rewrite_journal(&room, &exact, &orig, &tomb),
        ]
        .into_iter()
        .filter_map(Result::err)
        .collect();
        if !errors.is_empty() {
            let e = errors.join("; ");
            let extra = json!({"room": room, "id": exact, "redacted": meta, "status": "PARTIAL/INCOMPLETE", "partial": true, "errors": errors});
            return Ok((
                vec![],
                vec![format!("fleet chat [{room}] PARTIAL/INCOMPLETE redaction of {id8}: primary room rewritten, but secondary cleanup failed ({e})")],
                1,
                extra.as_object().cloned().unwrap_or_default(),
            ));
        }
        let notes = self.ledger_note(&room, &tomb);
        let rc = i64::from(!notes.is_empty());
        let extra = json!({"room": room, "id": exact, "redacted": meta});
        Ok((
            vec![format!(
                "fleet chat [{room}] redacted {id8} (by {actor} \u{2014} {reason})"
            )],
            notes,
            rc,
            extra.as_object().cloned().unwrap_or_default(),
        ))
    }

    /// redactrow._rewrite_room, under the room lock the caller holds.
    fn rewrite_room(
        &self,
        room: &str,
        exact: &str,
        actor: &str,
        reason: &str,
        when: &str,
        dm_gate: Option<(&Settings, &Path)>,
    ) -> std::io::Result<Rewrite> {
        let dm_auth = dm_gate.map(|(settings, root)| {
            let aliases = crate::roster::aliases_for(self.store, actor);
            let my_lanes: std::collections::BTreeSet<String> = aliases.iter().map(|n| dm_room(n)).collect();
            let own_lane = crate::readop::resolve_room_auth(self.store, &my_lanes, room).is_ok_and(|a| a.own_lane);
            (settings, root, aliases, own_lane)
        });
        let path = self.store.room_key_path(&slug(room));
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        let mut fh = open_no_follow(&path, &mut opts, true)?;
        let meta = fh.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "room path must be a regular file"));
        }
        let mut data = Vec::new();
        fh.read_to_end(&mut data)?;
        let old = (meta.dev(), meta.ino());
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let mut off = Offsets {
            old_starts: vec![],
            old_ends: vec![],
            new_starts: vec![],
            new_ends: vec![],
            old_size: data.len() as u64,
            new_size: 0,
        };
        let (mut orig, mut tomb): (Option<Row>, Option<Row>) = (None, None);
        let mut kept: Vec<(String, u64, u64)> = Vec::new();
        let mut start = 0usize;
        while start < data.len() {
            let end = data[start..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(data.len(), |i| start + i + 1);
            let raw = &data[start..end];
            let stripped = raw.strip_suffix(b"\n").unwrap_or(raw);
            let obj: Option<Row> = std::str::from_utf8(stripped)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| match v {
                    Value::Object(m) => Some(m),
                    _ => None,
                });
            let mut out = raw.to_vec();
            if let Some(o) = &obj {
                if o.get("id").and_then(Value::as_str) == Some(exact) {
                    if let Some((settings, root, ref aliases, own_lane)) = dm_auth {
                        let allowed = own_lane || crate::readop::is_dm_sender(aliases, o);
                        if let Err(refusal) =
                            crate::readop::enforce_lane_gate(settings, root, allowed, false)
                        {
                            return Ok(Rewrite::Denied(refusal));
                        }
                    }
                    if o.get("redacted").is_some_and(Value::is_object) {
                        return Ok(Rewrite::Already(o.clone()));
                    }
                    let t = tombstone(o, actor, reason, when);
                    out = line_of(&t);
                    orig.get_or_insert_with(|| o.clone());
                    tomb.get_or_insert(t);
                } else if quotes(o, exact) {
                    out = line_of(&quote_scrubbed(o));
                }
            }
            let ns = off.new_size;
            off.new_size += out.len() as u64;
            off.old_starts.push(start as u64);
            off.old_ends.push(end as u64);
            off.new_starts.push(ns);
            off.new_ends.push(off.new_size);
            if let Some(id) = obj
                .as_ref()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                kept.push((id.to_string(), start as u64, ns));
            }
            chunks.push(out);
            start = end;
        }
        let (Some(orig), Some(tomb)) = (orig, tomb) else {
            if let Some((settings, root, _, own_lane)) = dm_auth {
                if let Err(refusal) =
                    crate::readop::enforce_lane_gate(settings, root, own_lane, false)
                {
                    return Ok(Rewrite::Denied(refusal));
                }
            }
            return Ok(Rewrite::Absent);
        };
        let (tmp, new) = stage_file(&path, &format!(".redact-{}-", slug(room)), &chunks.concat())?;
        let receipts = Receipts {
            root: self.store.chat_dir.join(RECEIPTS),
            room,
        };
        let marked = receipts.present();
        let retained: Vec<(String, String, String)> = if marked {
            kept.iter()
                .map(|(id, os, ns)| {
                    (
                        id.clone(),
                        crate::cursor::occurrence(old.0, old.1, *os),
                        crate::cursor::occurrence(new.0, new.1, *ns),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        if marked && !receipts.stage(&retained) {
            let _ = fs::remove_file(&tmp);
            return Err(std::io::Error::other(
                "chat.redact: could not stage delivery receipts",
            ));
        }
        let install = || -> std::io::Result<()> {
            fs::rename(&tmp, &path)?;
            let _ = sync_dir(path.parent().unwrap_or(Path::new(".")));
            Ok(())
        };
        let installed = self
            .remap_cursors(room, old, new, &off, &install)
            .and_then(|committed| {
                if committed {
                    Ok(())
                } else {
                    Err(std::io::Error::other(
                        "chat.redact: cursor transaction did not commit",
                    ))
                }
            });
        if let Err(e) = installed {
            let _ = fs::remove_file(&tmp);
            if marked {
                receipts.rollback(&retained);
            }
            return Err(e);
        }
        if marked {
            receipts.finish(&retained);
        }
        Ok(Rewrite::Done(orig, tomb, old, off))
    }

    /// Every delivery cursor of the room that names the old file moves to the new one's offsets, under gen3's cursor locks,
    /// in one cursor transaction with `install` (the file replace) hanging on it (gen3 `redactrow._rewrite_room`). `None`
    /// when every cursor already names a generation other than `old`, so the caller installs directly.
    fn remap_cursors(
        &self,
        room: &str,
        old: (u64, u64),
        new: (u64, u64),
        map: &Offsets,
        install: &dyn Fn() -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let key = slug(room);
        let mut catalog =
            crate::cursor::entries(self.store, &key).map_err(std::io::Error::other)?;
        catalog.retain(|n| n.room == key);
        let paths: Vec<PathBuf> = catalog.iter().map(|n| n.path.clone()).collect();
        let _closure =
            crate::cursor::closure(self.store, &paths, false).map_err(std::io::Error::other)?;
        let mut updates: BTreeMap<PathBuf, Value> = BTreeMap::new();
        for p in &paths {
            let bytes = match read_regular(p) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let Value::Object(cur) = serde_json::from_slice::<Value>(&bytes)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            else {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "cursor is not a JSON object"));
            };
            if (
                cur.get("dev").and_then(Value::as_u64),
                cur.get("ino").and_then(Value::as_u64),
            ) != (Some(old.0), Some(old.1))
            {
                continue;
            }
            updates.insert(p.clone(), Value::Object(remap_cursor(&cur, old, new, map)));
        }
        Ok(crate::cursor::commit_with_finish(
            self.store, updates, install,
        ))
    }

    /// redactrow._redact_journal over every chat-*.log file.
    fn rewrite_journal(
        &self,
        room: &str,
        exact: &str,
        orig: &Row,
        tomb: &Row,
    ) -> Result<(), String> {
        let rd = match fs::read_dir(self.store.journal_dir()) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("journal directory unreadable ({e})")),
        };
        let mut names: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("chat-") && n.ends_with(".log"))
            })
            .collect();
        names.sort();
        let mut errors = Vec::new();
        for p in names {
            if let Err(e) = rewrite_journal_file(&p, room, exact, orig, tomb) {
                errors.push(format!(
                    "{} ({e})",
                    p.file_name().and_then(|n| n.to_str()).unwrap_or("?")
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// redactrow._ledger_note over record.
    fn ledger_note(&self, room: &str, tomb: &Row) -> Vec<String> {
        match self.record(room, tomb) {
            Ok(_) => Vec::new(),
            Err(e) => vec![format!("fleet chat redact: redacted here, but its ledger line was not written, so a node's copy keeps the row; run the same redact again ({e})")],
        }
    }

    /// redactrow.record: the tombstone's redaction in the room's ledger once.
    fn record(&self, room: &str, tomb: &Row) -> Result<bool, String> {
        let _lock = self.store.room_lock(room).map_err(|e| e.to_string())?;
        let held = read_ledger(self.store, room, None).map_err(|e| e.to_string())?;
        let id = tomb.get("id").cloned().unwrap_or(Value::Null);
        if held.iter().any(|e| e.get("id") == Some(&id)) {
            return Ok(false);
        }
        let meta = tomb.get("redacted").cloned().unwrap_or(Value::Null);
        let now = UtcTimestamp::now().map_or(0, |t| { let (s, n) = t.unix_parts(); s.saturating_mul(1_000_000_000).saturating_add(i64::from(n)) });
        let n = held
            .iter()
            .filter_map(|e| e.get("n").and_then(Value::as_i64))
            .map(|n| n + 1)
            .fold(now, i64::max);
        let entry = json!({"at": meta.get("at"), "because": meta.get("because"), "by": meta.get("by"), "id": id, "n": n});
        let path = self.store.redaction_ledger_path(room);
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
            let mut fh = open_no_follow(&path, fs::OpenOptions::new().create(true).append(true), false)?;
            if !fh.metadata()?.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "redaction ledger must be a regular file"));
            }
            let mut line = serde_json::to_vec(&entry).map_err(std::io::Error::other)?;
            line.push(b'\n');
            fh.write_all(&line)?;
            fh.sync_all()
        };
        write().map_err(|e| e.to_string())?;
        Ok(true)
    }
}

fn read_ledger(store: &ChatStore, room: &str, after: Option<i64>) -> std::io::Result<Vec<Row>> {
    let bytes = match read_regular(&store.redaction_ledger_path(room)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| match v { Value::Object(m) => Some(m), _ => None })
        .filter(|e| e.get("n").is_some_and(Value::is_i64) && e.get("id").is_some_and(Value::is_string))
        .filter(|e| after.is_none_or(|a| e["n"].as_i64().unwrap_or(0) > a))
        .map(|e| ["n", "id", "by", "at", "because"].iter().map(|k| ((*k).to_string(), e.get(*k).cloned().unwrap_or(Value::Null))).collect())
        .collect())
}

/// redactrow.ledger: the room's redactions, oldest first, past the mark `after` when one is given.
pub fn ledger(store: &ChatStore, room: &str, after: Option<i64>) -> Vec<Row> {
    read_ledger(store, room, after).unwrap_or_default()
}

/// restorejournal.trailer_candidate: the rightmost ` {row:<json>}` suffix that parses as one object.
fn trailer(body: &str) -> (Option<Row>, &str) {
    if !body.ends_with('}') {
        return (None, body);
    }
    let mut start = body.len();
    while start > 0 {
        let Some(i) = body[..start].rfind("{row:") else {
            break;
        };
        match serde_json::from_str::<Value>(&body[i + 5..body.len() - 1]) {
            Ok(Value::Object(row)) => {
                let j = if i > 0 && body.as_bytes()[i - 1] == b' ' {
                    i - 1
                } else {
                    i
                };
                return (Some(row), &body[..j]);
            }
            Ok(_) => return (None, body),
            Err(_) => start = i,
        }
    }
    (None, body)
}

fn is_hex12(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// restorejournal.restored_row's reconstruction of an unsigned record: (from, text).
fn restored(body: &str) -> (String, String) {
    let mut body = body;
    if let Some(at) = body.rfind(" {event-id:") {
        let tail = &body[at + 11..];
        if tail.len() == 13 && tail.ends_with('}') && is_hex12(&tail[..12]) {
            body = &body[..at];
        }
    }
    let author = body.split_once(": ").filter(|(f, _)| {
        (1..=40).contains(&f.len())
            && f.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    });
    let (frm, text) = author.map_or(("journal", body), |(f, t)| (f, t));
    (frm.to_string(), strip_sigtag(text).to_string())
}

/// restorejournal.JTAGTAIL: a trailing `[unsigned]`, `[BAD-SIG: ...]` or `[DEGRADED ...]` tag.
fn strip_sigtag(text: &str) -> &str {
    if !text.ends_with(']') {
        return text;
    }
    let Some(open) = text.rfind('[') else {
        return text;
    };
    let inner = &text[open + 1..text.len() - 1];
    let tag = inner == "unsigned"
        || ((inner.starts_with("BAD-SIG: ") || inner.starts_with("DEGRADED "))
            && !inner.contains(']'));
    if tag {
        text[..open].trim_end()
    } else {
        text
    }
}

/// logflush.JREC: `<ts> [<room>] <body>`.
fn jrec(line: &str) -> Option<(String, String, String)> {
    let ts = line.get(..20)?;
    UtcTimestamp::parse_utc_seconds(ts)?;
    let (room, body) = line.get(20..)?.strip_prefix(" [")?.split_once("] ")?;
    (!room.is_empty() && !room.contains(']')).then(|| (ts.to_string(), room.to_string(), body.to_string()))
}

fn is_gap(line: &str) -> bool {
    line.strip_prefix("# ")
        .and_then(jrec)
        .is_some_and(|(_, _, body)| body == JGAP_NOTE || body == format!("{JGAP_NOTE} [unsigned]"))
}

fn is_close(line: &str) -> bool {
    line.strip_prefix(JEND).is_some_and(|d| {
        d.len() == 16
            && d.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn journal_line(row: &Row, room: &str, framed: bool) -> String {
    let typed: Option<ChatRow> = serde_json::from_value(Value::Object(row.clone())).ok();
    let text = typed
        .and_then(|r| row_line(&r, room).ok())
        .unwrap_or_default();
    format!("{}\n", if framed { framed_record(&text) } else { text })
}

/// redactrow._rewrite_journal_file.
fn rewrite_journal_file(
    path: &Path,
    room: &str,
    exact: &str,
    orig: &Row,
    tomb: &Row,
) -> std::io::Result<bool> {
    let text = String::from_utf8(read_regular(path)?)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let framed_file = lines
        .first()
        .is_some_and(|l| l.trim_end_matches('\n') == JFRAME_HEAD);
    let mut out: Vec<String> = Vec::new();
    let mut changed = false;
    struct Cur {
        ts: String,
        room: String,
        body: Vec<String>,
        raw: Vec<String>,
    }
    let mut cur: Option<Cur> = None;
    let matches = |c: &Cur, body: &str| -> bool {
        if c.room != room {
            return false;
        }
        if let (Some(t), _) = trailer(body) {
            if t.get("id").and_then(Value::as_str) == Some(exact) {
                return true;
            }
        }
        if Some(c.ts.as_str()) != orig.get("ts").and_then(Value::as_str) {
            return false;
        }
        if let Some(at) = body.rfind(" {event-id:") {
            if body[at + 11..].trim_end_matches('}') == exact {
                return true;
            }
        }
        let (frm, said) = restored(body);
        Some(frm.as_str()) == orig.get("from").and_then(Value::as_str)
            && Some(said.as_str()) == orig.get("text").and_then(Value::as_str)
    };
    let mut flush = |cur: Option<Cur>, out: &mut Vec<String>| {
        let Some(c) = cur else { return };
        let body = c.body.join("\n");
        let body = body.trim_end();
        if matches(&c, body) {
            out.push(journal_line(tomb, room, framed_file));
            changed = true;
            return;
        }
        if c.room == room {
            if let (Some(t), _) = trailer(body) {
                if quotes(&t, exact) {
                    out.push(journal_line(&quote_scrubbed(&t), room, framed_file));
                    changed = true;
                    return;
                }
            }
        }
        out.extend(c.raw);
    };
    for (n, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches('\n');
        if n == 0 && line == JFRAME_HEAD {
            out.push(raw.to_string());
            continue;
        }
        if framed_file && is_close(line) {
            match cur.take() {
                Some(mut c) => {
                    c.raw.push(raw.to_string());
                    flush(Some(c), &mut out);
                }
                None => out.push(raw.to_string()),
            }
            continue;
        }
        if let Some(c) = cur
            .as_mut()
            .filter(|_| line.starts_with(JCONT) && header_shaped(line))
        {
            c.body.push(line[JCONT.len()..].to_string());
            c.raw.push(raw.to_string());
            continue;
        }
        if is_gap(line) {
            flush(cur.take(), &mut out);
            out.push(raw.to_string());
            continue;
        }
        if let Some((ts, rroom, body)) = jrec(line) {
            flush(cur.take(), &mut out);
            cur = Some(Cur {
                ts,
                room: rroom,
                body: vec![body],
                raw: vec![raw.to_string()],
            });
        } else if line.starts_with("# ") && cur.is_none() {
            out.push(raw.to_string());
        } else if let Some(c) = cur.as_mut() {
            c.body.push(line.to_string());
            c.raw.push(raw.to_string());
        } else {
            out.push(raw.to_string());
        }
    }
    flush(cur.take(), &mut out);
    drop(flush);
    if !changed {
        return Ok(false);
    }
    replace_atomic(path, out.concat().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
        ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
    })?;
    Ok(true)
}
