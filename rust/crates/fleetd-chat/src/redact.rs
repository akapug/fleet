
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
const JOURNAL_DAY_MARGIN_DAYS: i64 = 2;
const JOURNAL_MTIME_MARGIN_S: f64 = 86_400.0;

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

/// The row without its words; one that has none already stays as it is.
fn tombstone(orig: &Row, actor: &str, reason: &str, when: &str) -> Row {
    let bare = orig.get("text").and_then(Value::as_str).is_some_and(|text| text.starts_with("[redacted by "));
    if bare || orig.get("redacted").is_some_and(Value::is_object) {
        return orig.clone();
    }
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
    with(row, "rtext", json!("[redacted]"))
}

/// The row with `value` in the place of what stood in `field`. No signature is left that was made over the old words.
pub fn with(row: &Row, field: &str, value: Value) -> Row {
    if row.get(field) == Some(&value) {
        return row.clone();
    }
    let mut patched = row.clone();
    patched.insert(field.into(), value);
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
    /// The row is not there, and the rows that quote it are clean.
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
            Ok(_lock) => self.rewrite_room(&room, &exact, actor, &|row| tombstone(row, actor, &reason, &when), dm_gate),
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
                        "fleet chat: no message matches id {} (fleet chat read)",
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
        let errors = self.settle(&room, &exact, &orig, &tomb, old_ident, &off_map);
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

    /// The row stands in its room as `tomb` now: every other place that held its words follows. -> what failed.
    fn settle(&self, room: &str, exact: &str, orig: &Row, tomb: &Row, old_ident: (u64, u64), off_map: &Offsets) -> Vec<String> {
        let settings = self.store.settings();
        let where_ = if room.starts_with(crate::store::DM_PREFIX) {
            " dm".to_string()
        } else if room == "main" {
            String::new()
        } else {
            format!(" #{room}")
        };
        let tomb_line = crate::wake::delivery_line(tomb, &where_, "", &[], &settings);
        crate::doorbell::redact_room(
            self.store,
            &settings,
            room,
            exact,
            tomb,
            &tomb_line,
            old_ident,
            |s| off_map.start(s),
            |e| off_map.end(e),
        );
        // Every store that holds the row's words: a seat's owed-ask ledger caches its text (redactrow.scrub).
        let tomb_text = tomb.get("text").and_then(Value::as_str).unwrap_or("[redacted]");
        let owed_settings = crate::owedasks::Settings::of(self.store);
        [
            crate::owedasks::redact_ask(self.store, &owed_settings, exact, tomb_text),
            self.rewrite_journal(room, exact, orig, &|_| tomb.clone()),
        ]
        .into_iter()
        .filter_map(Result::err)
        .collect()
    }

    /// The words of row `id`, which was written to `room` in second `at`, go as [`Self::answer`] makes them go.
    pub fn take_back(&self, room: &str, id: &str, at: i64, actor: &str, reason: &str) -> Result<(), String> {
        let when = crate::store::now_ts();
        self.rewrite(room, id, at, actor, reason, &|row| tombstone(row, actor, reason, &when))
    }

    /// Row `id`, which was written to `room` in second `at`, becomes what `change` makes of it wherever it stands: in the
    /// room, in what waits to be typed, in the owed asks and in the disk journal, which alone holds a row that has left the
    /// room file since. Rows that quote it keep no quote. What `change` leaves as it is stays so; no such row: no error.
    pub fn rewrite(&self, room: &str, id: &str, at: i64, actor: &str, reason: &str, change: &dyn Fn(&Row) -> Row) -> Result<(), String> {
        let room = self.store.resolve_dm_target(room).map_err(|e| e.to_string())?;
        let found = {
            let _lock = self.store.room_lock(&room).map_err(|e| e.to_string())?;
            match self.rewrite_room(&room, id, actor, change, None) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Rewrite::Absent,
                found => found.map_err(|e| e.to_string())?,
            }
        };
        let errors: Vec<String> = match &found {
            Rewrite::Done(orig, new, old_ident, off_map) => self.settle(&room, id, orig, new, *old_ident, off_map),
            // It may stand in the journal still: it has left the room, or an earlier try got no further than this.
            _ => {
                let orig = json!({"id": id, "ts": fleetd_infra::time::epoch_ts(at)}).as_object().cloned().unwrap_or_default();
                let asks = match &found {
                    Rewrite::Already(row) => crate::owedasks::redact_ask(self.store, &crate::owedasks::Settings::of(self.store), id, row.get("text").and_then(Value::as_str).unwrap_or_default()),
                    _ => Ok(()),
                };
                [asks, self.rewrite_journal(&room, id, &orig, change)].into_iter().filter_map(Result::err).collect()
            }
        };
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        // A node's copy of the room learns that the row it holds is no longer the row.
        if matches!(found, Rewrite::Done(..)) {
            let mark = json!({"id": id, "redacted": {"by": actor, "at": crate::store::now_ts(), "because": reason}});
            self.record(&room, &mark.as_object().cloned().unwrap_or_default())?;
        }
        Ok(())
    }

    /// redactrow._rewrite_room, under the room lock the caller holds.
    fn rewrite_room(
        &self,
        room: &str,
        exact: &str,
        actor: &str,
        change: &dyn Fn(&Row) -> Row,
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
        let (mut start, mut quoted) = (0usize, false);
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
                            crate::readop::enforce_lane_gate_for(settings, root, allowed, false, Some(crate::readop::LaneAsk::Found))
                        {
                            return Ok(Rewrite::Denied(refusal));
                        }
                    }
                    let t = change(o);
                    if t == *o {
                        return Ok(Rewrite::Already(t));
                    }
                    out = line_of(&t);
                    orig.get_or_insert_with(|| o.clone());
                    tomb.get_or_insert(t);
                } else if quotes(o, exact) {
                    out = line_of(&quote_scrubbed(o));
                    quoted |= out != raw;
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
        let found = orig.zip(tomb);
        if found.is_none() {
            if let Some((settings, root, _, own_lane)) = dm_auth {
                if let Err(refusal) =
                    crate::readop::enforce_lane_gate_for(settings, root, own_lane, false, Some(crate::readop::LaneAsk::Found))
                {
                    return Ok(Rewrite::Denied(refusal));
                }
            }
            if !quoted {
                return Ok(Rewrite::Absent);
            }
        }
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
        Ok(found.map_or(Rewrite::Absent, |(orig, tomb)| Rewrite::Done(orig, tomb, old, off)))
    }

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
        tomb: &dyn Fn(&Row) -> Row,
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
            if !journal_file_may_hold_row(&p, orig) {
                continue;
            }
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

/// restorejournal.restored_row's reconstruction of an unsigned record: (from, text).
fn restored(body: &str) -> (String, String) {
    let mut body = body;
    if let Some(at) = body.rfind(" {event-id:") {
        let tail = &body[at + 11..];
        if tail.len() == 13 && tail.ends_with('}') && fleetd_infra::crypto::is_lower_hex(&tail[..12], 12) {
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

/// Parse an exact daily journal filename `chat-YYYY-MM-DD.log` as UTC days since 1970-01-01.
/// Returns `None` for any non-dated filename or invalid calendar date so callers fail closed.
fn parse_journal_file_day(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    let date = name.strip_prefix("chat-")?.strip_suffix(".log")?;
    let (y, m, d) = fleetd_infra::time::parse_date(date)?;
    Some(fleetd_infra::time::days_from_civil(y, m, d))
}

/// Fail-closed double-key temporal guard for `chat.redact` journal scans.
/// Clamps the effective row timestamp to `min(orig_ts, now)` so a fast client/node clock or forged
/// future timestamp can never skip today's journal or the 2-day margin before today.
/// Returns `false` (safe to skip) ONLY when BOTH:
/// 1. `path` is a strict daily `chat-YYYY-MM-DD.log` whose UTC day is strictly before `eff_day - 2`
///    (48h calendar-day margin covering all UTC offsets, clock skew, and midnight flush boundaries), AND
/// 2. `path` is a regular file (`symlink_metadata`, no-follow) whose `mtime` is strictly before
///    `eff_epoch_s - 86_400.0` (24h before `min(orig_ts, now)` — so any backfilled, appended, or
///    rewritten historical file, as well as any symlink, directory, unreadable metadata, or pre-1970
///    mtime, is always scanned).
fn journal_file_may_hold_row(path: &Path, orig: &Row) -> bool {
    let Some(orig_ts) = orig
        .get("ts")
        .and_then(Value::as_str)
        .and_then(UtcTimestamp::parse_iso_utc)
    else {
        return true;
    };
    let Some(now_ts) = UtcTimestamp::now() else {
        return true;
    };
    let Some(file_day) = parse_journal_file_day(path) else {
        return true;
    };
    let eff_secs = orig_ts.unix_parts().0.min(now_ts.unix_parts().0);
    let eff_day = eff_secs.div_euclid(86_400);
    if file_day >= eff_day.saturating_sub(JOURNAL_DAY_MARGIN_DAYS) {
        return true;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return true;
    };
    if !meta.file_type().is_file() {
        return true;
    }
    let Ok(modified) = meta.modified() else {
        return true;
    };
    let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) else {
        return true;
    };
    let mtime_s = since_epoch.as_secs_f64();
    let eff_epoch_s = orig_ts.as_unix_f64().min(now_ts.as_unix_f64());
    mtime_s >= eff_epoch_s - JOURNAL_MTIME_MARGIN_S
}

/// redactrow._rewrite_journal_file.
fn rewrite_journal_file(
    path: &Path,
    room: &str,
    exact: &str,
    orig: &Row,
    tomb: &dyn Fn(&Row) -> Row,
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
            // A line without its row, of a row that has left the room, says who and what and no more.
            let row = trailer(body).0.unwrap_or_else(|| {
                let (from, text) = restored(body);
                let mut row = json!({"from": from, "text": text}).as_object().cloned().unwrap_or_default();
                row.extend(orig.clone());
                row
            });
            let new = tomb(&row);
            if new != row {
                out.push(journal_line(&new, room, framed_file));
                changed = true;
                return;
            }
            out.extend(c.raw);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "fleetd-chat-redact-p13v-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("chat")).unwrap();
            Self(root)
        }

        fn store(&self) -> ChatStore {
            let store = ChatStore::new(self.0.join("chat"), &self.0);
            store.ensure_dirs().unwrap();
            fs::create_dir_all(store.journal_dir()).unwrap();
            store
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn redact_req(id: &str, because: &str) -> Map<String, Value> {
        let mut req = Map::new();
        req.insert("id".into(), json!(id));
        req.insert("because".into(), json!(because));
        req
    }

    fn fake_ksig() -> Value {
        json!({"v": 1, "pk": "00".repeat(32), "sig": "11".repeat(64)})
    }

    fn write_room_rows(store: &ChatStore, room: &str, rows: &[Value]) {
        let mut bytes = Vec::new();
        for row in rows {
            bytes.extend(serde_json::to_vec(row).unwrap());
            bytes.push(b'\n');
        }
        fs::write(store.room_path(room), bytes).unwrap();
    }

    fn framed_journal(entries: &[String]) -> String {
        let mut out = format!("{JFRAME_HEAD}\n");
        for entry in entries {
            out.push_str(entry);
        }
        out
    }

    fn signed_journal_entry(row: &Value, room: &str) -> String {
        let map = row.as_object().cloned().unwrap();
        journal_line(&map, room, true)
    }

    fn raw_trailer_journal_entry(ts_header: &str, room: &str, from: &str, text: &str, row: &Value) -> String {
        let canon = serde_json::to_string(row).unwrap();
        let line = format!("{ts_header} [{room}] {from}: {text} {{row:{canon}}}");
        format!("{}\n", framed_record(&line))
    }

    fn set_mtime_utc(path: &Path, iso: &str) {
        let ts = UtcTimestamp::parse_iso_utc(iso).expect("valid utc timestamp");
        let (secs, nanos) = ts.unix_parts();
        let st = UNIX_EPOCH + Duration::new(u64::try_from(secs).expect("post-epoch"), nanos);
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_times(FileTimes::new().set_modified(st)).unwrap();
    }

    fn write_large_historical_journal(path: &Path, ts: &str, target_bytes: usize, mtime_iso: &str) {
        let padding = "x".repeat(4000);
        let line = format!("{ts} [ops] alice: hist-{padding} {{event-id:deadbeef0001}}");
        let record = format!("{}\n", framed_record(&line));
        let mut content = String::with_capacity(target_bytes + record.len() + 64);
        content.push_str(JFRAME_HEAD);
        content.push('\n');
        while content.len() < target_bytes {
            content.push_str(&record);
        }
        fs::write(path, content).unwrap();
        set_mtime_utc(path, mtime_iso);
    }

    #[test]
    fn redact_skips_historical_daily_journals_and_drops_rchar() {
        let scratch = Scratch::new("rchar");
        let store = scratch.store();
        let target_id = "a10000000001";
        let reply_id = "a10000000002";
        let secret = "TOP-SECRET-PART13V-TARGET";

        let target_row = json!({
            "id": target_id,
            "ts": "2026-12-19T12:00:00Z",
            "from": "alice",
            "text": secret,
            "ksig": fake_ksig(),
        });
        let reply_row = json!({
            "id": reply_id,
            "ts": "2026-12-19T12:05:00Z",
            "from": "carol",
            "text": "acknowledging that message",
            "reply_to": target_id,
            "rfrom": "alice",
            "rts": "2026-12-19T12:00:00Z",
            "rtext": secret,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store, "ops", &[target_row.clone(), reply_row.clone()]);

        let jdir = store.journal_dir();
        write_large_historical_journal(
            &jdir.join("chat-2026-10-01.log"),
            "2026-10-01T10:00:00Z",
            4_500_000,
            "2026-10-01T23:59:00Z",
        );
        write_large_historical_journal(
            &jdir.join("chat-2026-12-02.log"),
            "2026-12-02T10:00:00Z",
            4_500_000,
            "2026-12-02T23:59:00Z",
        );
        let today_log = jdir.join("chat-2026-12-19.log");
        fs::write(
            &today_log,
            framed_journal(&[
                signed_journal_entry(&target_row, "ops"),
                signed_journal_entry(&reply_row, "ops"),
            ]),
        )
        .unwrap();
        set_mtime_utc(&today_log, "2026-12-19T12:06:00Z");

        let req = redact_req(target_id, "leak");
        let before = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar");
        let (_, notes, rc, _) = Redactor { store: &store }.answer(&req, "bob");
        let after = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar");
        let read_bytes = after.saturating_sub(before);
        eprintln!("part13v_redact_rchar_bytes={read_bytes}");

        assert_eq!(rc, 0, "redact failed: notes={notes:?}");
        let today_after = fs::read_to_string(&today_log).unwrap();
        assert!(!today_after.contains(secret), "target secret and quote must be scrubbed from today's journal");
        assert!(today_after.contains("[redacted by bob"), "tombstone must be written to today's journal");
        let room_after = fs::read_to_string(store.room_path("ops")).unwrap();
        assert!(!room_after.contains(secret), "secret must be scrubbed from room");
        assert!(room_after.contains("\"redacted_quote\":true"), "reply quote must be marked redacted in room");
        assert!(
            read_bytes < 256 * 1024,
            "chat.redact read {read_bytes} bytes (>= 256 KiB); historical daily logs were not skipped"
        );
    }

    #[test]
    fn redact_fail_closed_scans_backfilled_old_date_file_with_recent_mtime() {
        let scratch = Scratch::new("backfill");
        let store = scratch.store();
        let target_id = "a20000000001";
        let secret = "BACKFILLED-SECRET-2A";
        let target_row = json!({
            "id": target_id,
            "ts": "2026-12-19T12:00:00Z",
            "from": "alice",
            "text": secret,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store, "ops", std::slice::from_ref(&target_row));

        let backfilled = store.journal_dir().join("chat-2026-12-02.log");
        fs::write(&backfilled, framed_journal(&[signed_journal_entry(&target_row, "ops")])).unwrap();
        // mtime is >= orig_ts - 86400s (within 24h before orig), so the guard MUST scan it.
        set_mtime_utc(&backfilled, "2026-12-18T12:00:01Z");

        let (_, notes, rc, _) = Redactor { store: &store }.answer(&redact_req(target_id, "leak"), "bob");
        assert_eq!(rc, 0, "redact failed: notes={notes:?}");
        let body = fs::read_to_string(&backfilled).unwrap();
        assert!(!body.contains(secret), "backfilled historical file with recent mtime must be scrubbed");
        assert!(body.contains("[redacted by bob"), "tombstone must replace backfilled row");
    }

    #[test]
    fn redact_fail_closed_scans_boundary_days_minus_1_and_minus_2_with_old_mtime() {
        let scratch = Scratch::new("boundary-days");
        let store = scratch.store();
        let target_id = "a30000000001";
        let secret = "BOUNDARY-DAY-SECRET-2B";
        let target_row = json!({
            "id": target_id,
            "ts": "2026-12-19T00:05:00Z",
            "from": "alice",
            "text": secret,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store, "ops", std::slice::from_ref(&target_row));

        let day_minus_1 = store.journal_dir().join("chat-2026-12-18.log");
        let day_minus_2 = store.journal_dir().join("chat-2026-12-17.log");
        let content = framed_journal(&[signed_journal_entry(&target_row, "ops")]);
        fs::write(&day_minus_1, &content).unwrap();
        fs::write(&day_minus_2, &content).unwrap();
        // Even with mtime > 24h before orig, the 2-day calendar margin forces scanning.
        set_mtime_utc(&day_minus_1, "2026-12-16T00:00:00Z");
        set_mtime_utc(&day_minus_2, "2026-12-15T00:00:00Z");

        let (_, notes, rc, _) = Redactor { store: &store }.answer(&redact_req(target_id, "leak"), "bob");
        assert_eq!(rc, 0, "redact failed: notes={notes:?}");
        for (label, path) in [("orig_day - 1", &day_minus_1), ("orig_day - 2", &day_minus_2)] {
            let body = fs::read_to_string(path).unwrap();
            assert!(!body.contains(secret), "{label} file must be scrubbed even with old mtime");
            assert!(body.contains("[redacted by bob"), "{label} file must carry tombstone");
        }
    }

    #[test]
    fn redact_fail_closed_scans_non_dated_journal_filename_with_old_mtime() {
        let scratch = Scratch::new("non-dated");
        let store = scratch.store();
        let target_id = "a40000000001";
        let secret = "NON-DATED-SECRET-2C";
        let target_row = json!({
            "id": target_id,
            "ts": "2026-12-19T12:00:00Z",
            "from": "alice",
            "text": secret,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store, "ops", std::slice::from_ref(&target_row));

        let legacy = store.journal_dir().join("chat-legacy.log");
        let invalid_cal = store.journal_dir().join("chat-2026-02-30.log");
        let content = framed_journal(&[signed_journal_entry(&target_row, "ops")]);
        fs::write(&legacy, &content).unwrap();
        fs::write(&invalid_cal, &content).unwrap();
        set_mtime_utc(&legacy, "2026-10-01T00:00:00Z");
        set_mtime_utc(&invalid_cal, "2026-10-01T00:00:00Z");

        let (_, notes, rc, _) = Redactor { store: &store }.answer(&redact_req(target_id, "leak"), "bob");
        assert_eq!(rc, 0, "redact failed: notes={notes:?}");
        for (label, path) in [("chat-legacy.log", &legacy), ("chat-2026-02-30.log", &invalid_cal)] {
            let body = fs::read_to_string(path).unwrap();
            assert!(!body.contains(secret), "{label} must be scrubbed fail-closed");
            assert!(body.contains("[redacted by bob"), "{label} must carry tombstone");
        }
    }

    #[test]
    fn redact_fail_closed_scans_historical_file_when_orig_ts_missing_or_unparseable() {
        // Subcase 1: unparseable orig["ts"]
        let scratch_bad = Scratch::new("bad-ts");
        let store_bad = scratch_bad.store();
        let id_bad = "a50000000001";
        let secret_bad = "UNPARSEABLE-TS-SECRET-2D";
        let row_bad = json!({
            "id": id_bad,
            "ts": "not-a-timestamp",
            "from": "alice",
            "text": secret_bad,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store_bad, "ops", std::slice::from_ref(&row_bad));
        let old_bad = store_bad.journal_dir().join("chat-2026-10-01.log");
        fs::write(
            &old_bad,
            framed_journal(&[raw_trailer_journal_entry(
                "2026-10-01T10:00:00Z",
                "ops",
                "alice",
                secret_bad,
                &row_bad,
            )]),
        )
        .unwrap();
        set_mtime_utc(&old_bad, "2026-10-01T23:59:00Z");

        let (_, notes, rc, _) = Redactor { store: &store_bad }.answer(&redact_req(id_bad, "leak"), "bob");
        assert_eq!(rc, 0, "redact with unparseable ts failed: notes={notes:?}");
        let body_bad = fs::read_to_string(&old_bad).unwrap();
        assert!(!body_bad.contains(secret_bad), "old journal must be scrubbed when orig ts is unparseable");

        // Subcase 2: missing orig["ts"]
        let scratch_missing = Scratch::new("missing-ts");
        let store_missing = scratch_missing.store();
        let id_missing = "a50000000002";
        let secret_missing = "MISSING-TS-SECRET-2D";
        let row_missing = json!({
            "id": id_missing,
            "from": "alice",
            "text": secret_missing,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store_missing, "ops", std::slice::from_ref(&row_missing));
        let old_missing = store_missing.journal_dir().join("chat-2026-10-01.log");
        fs::write(
            &old_missing,
            framed_journal(&[raw_trailer_journal_entry(
                "2026-10-01T10:00:00Z",
                "ops",
                "alice",
                secret_missing,
                &row_missing,
            )]),
        )
        .unwrap();
        set_mtime_utc(&old_missing, "2026-10-01T23:59:00Z");

        let (_, notes, rc, _) = Redactor { store: &store_missing }.answer(&redact_req(id_missing, "leak"), "bob");
        assert_eq!(rc, 0, "redact with missing ts failed: notes={notes:?}");
        let body_missing = fs::read_to_string(&old_missing).unwrap();
        assert!(!body_missing.contains(secret_missing), "old journal must be scrubbed when orig ts is missing");
    }

    #[test]
    fn redact_scrubs_later_day_reply_quoting_orig() {
        let scratch = Scratch::new("later-reply");
        let store = scratch.store();
        let target_id = "a60000000001";
        let reply_id = "a60000000002";
        let secret = "QUOTED-LATER-DAY-SECRET-2E";
        let orig_row = json!({
            "id": target_id,
            "ts": "2026-12-18T12:00:00Z",
            "from": "alice",
            "text": secret,
            "ksig": fake_ksig(),
        });
        let reply_row = json!({
            "id": reply_id,
            "ts": "2026-12-19T12:00:00Z",
            "from": "carol",
            "text": "following up next day",
            "reply_to": target_id,
            "rfrom": "alice",
            "rts": "2026-12-18T12:00:00Z",
            "rtext": secret,
            "ksig": fake_ksig(),
        });
        write_room_rows(&store, "ops", &[orig_row.clone(), reply_row.clone()]);

        let day18 = store.journal_dir().join("chat-2026-12-18.log");
        let day19 = store.journal_dir().join("chat-2026-12-19.log");
        fs::write(&day18, framed_journal(&[signed_journal_entry(&orig_row, "ops")])).unwrap();
        fs::write(&day19, framed_journal(&[signed_journal_entry(&reply_row, "ops")])).unwrap();
        set_mtime_utc(&day18, "2026-12-18T12:01:00Z");
        set_mtime_utc(&day19, "2026-12-19T12:01:00Z");

        let (_, notes, rc, _) = Redactor { store: &store }.answer(&redact_req(target_id, "leak"), "bob");
        assert_eq!(rc, 0, "redact failed: notes={notes:?}");
        let body18 = fs::read_to_string(&day18).unwrap();
        let body19 = fs::read_to_string(&day19).unwrap();
        assert!(!body18.contains(secret), "orig day journal must be scrubbed");
        assert!(body18.contains("[redacted by bob"), "orig day journal must carry tombstone");
        assert!(!body19.contains(secret), "later-day quoting reply journal must be scrubbed");
    }

    #[test]
    fn journal_file_may_hold_row_unit_boundaries_and_fail_closed() {
        let scratch = Scratch::new("guard-unit");
        let dir = scratch.0.join("j");
        fs::create_dir_all(&dir).unwrap();

        let orig = json!({"ts": "2026-12-19T12:00:00Z"}).as_object().cloned().unwrap();
        let bad_ts = json!({"ts": "garbage"}).as_object().cloned().unwrap();
        let no_ts = Map::new();

        // Both conditions met: orig_day - 3 and mtime strictly < orig_epoch_s - 86400s -> skip (false).
        let skip_path = dir.join("chat-2026-12-16.log");
        fs::write(&skip_path, b"").unwrap();
        set_mtime_utc(&skip_path, "2026-12-18T11:59:59Z");
        assert!(!journal_file_may_hold_row(&skip_path, &orig));
        assert!(journal_file_may_hold_row(&skip_path, &bad_ts));
        assert!(journal_file_may_hold_row(&skip_path, &no_ts));

        // Exact mtime boundary (orig_epoch_s - 86400s) -> fail closed (true).
        set_mtime_utc(&skip_path, "2026-12-18T12:00:00Z");
        assert!(journal_file_may_hold_row(&skip_path, &orig));

        // Exact day boundary (orig_day - 2) even with ancient mtime -> fail closed (true).
        let day_m2 = dir.join("chat-2026-12-17.log");
        fs::write(&day_m2, b"").unwrap();
        set_mtime_utc(&day_m2, "2026-10-01T00:00:00Z");
        assert!(journal_file_may_hold_row(&day_m2, &orig));

        // Invalid calendar date and non-dated filename -> fail closed (true).
        let bad_cal = dir.join("chat-2026-02-30.log");
        fs::write(&bad_cal, b"").unwrap();
        set_mtime_utc(&bad_cal, "2026-10-01T00:00:00Z");
        assert!(journal_file_may_hold_row(&bad_cal, &orig));

        let extra = dir.join("chat-extra.log");
        fs::write(&extra, b"").unwrap();
        set_mtime_utc(&extra, "2026-10-01T00:00:00Z");
        assert!(journal_file_may_hold_row(&extra, &orig));

        // Missing file (unreadable metadata) -> fail closed (true).
        assert!(journal_file_may_hold_row(&dir.join("chat-2026-10-01.log"), &orig));

        // Symlink and directory with historical name -> fail closed (true) so read_regular refuses them.
        let link_path = dir.join("chat-2026-10-02.log");
        std::os::unix::fs::symlink(&skip_path, &link_path).unwrap();
        assert!(journal_file_may_hold_row(&link_path, &orig));

        let dir_path = dir.join("chat-2026-10-03.log");
        fs::create_dir(&dir_path).unwrap();
        assert!(journal_file_may_hold_row(&dir_path, &orig));

        // Pre-1970 mtime -> fail closed (true) when the filesystem supports setting pre-epoch times.
        let pre_epoch = dir.join("chat-2026-10-04.log");
        fs::write(&pre_epoch, b"").unwrap();
        if let Some(before_1970) = UNIX_EPOCH.checked_sub(Duration::from_secs(3600)) {
            let f = fs::OpenOptions::new().write(true).open(&pre_epoch).unwrap();
            if f.set_times(FileTimes::new().set_modified(before_1970)).is_ok() {
                assert!(journal_file_may_hold_row(&pre_epoch, &orig));
            }
        }
    }

    #[test]
    fn redact_clamps_future_row_ts_to_now_and_scrubs_today_journal() {
        let scratch = Scratch::new("future-ts");
        let store = scratch.store();
        let now_ts = UtcTimestamp::now().expect("current UTC timestamp");
        let now_secs = now_ts.unix_parts().0;
        let future_ts = UtcTimestamp::from_unix_parts(now_secs + 5 * 86_400, 0)
            .expect("future UTC timestamp")
            .format_utc_seconds();
        let today_date = &now_ts.format_utc_seconds()[..10];
        let minus_two_date = &UtcTimestamp::from_unix_parts(now_secs - 2 * 86_400, 0)
            .expect("now-2d UTC timestamp")
            .format_utc_seconds()[..10];

        let target_id = "f11100000001";
        let secret = "FUTURE-CLOCK-SECRET-5D-AHEAD";
        let orig_row = json!({
            "id": target_id,
            "ts": future_ts,
            "from": "alice",
            "text": secret,
            "ksig": fake_ksig(),
        });
        let orig_map = orig_row.as_object().cloned().unwrap();
        write_room_rows(&store, "ops", std::slice::from_ref(&orig_row));

        let today_log = store.journal_dir().join(format!("chat-{today_date}.log"));
        fs::write(&today_log, framed_journal(&[signed_journal_entry(&orig_row, "ops")])).unwrap();
        set_mtime_utc(&today_log, &now_ts.format_utc_seconds());

        let minus_two_log = store.journal_dir().join(format!("chat-{minus_two_date}.log"));
        fs::write(&minus_two_log, b"").unwrap();
        set_mtime_utc(&minus_two_log, "2026-10-01T00:00:00Z");

        assert!(
            journal_file_may_hold_row(&today_log, &orig_map),
            "a row with ts 5 days ahead of now must never skip today's journal"
        );
        assert!(
            journal_file_may_hold_row(&minus_two_log, &orig_map),
            "clamping to now must preserve the 2-day margin before today"
        );

        let (_, notes, rc, _) = Redactor { store: &store }.answer(&redact_req(target_id, "leak"), "bob");
        assert_eq!(rc, 0, "redact failed: notes={notes:?}");
        let body = fs::read_to_string(&today_log).unwrap();
        assert!(!body.contains(secret), "future-ts secret must be scrubbed from today's journal");
        assert!(body.contains("[redacted by bob"), "tombstone must replace future-ts row in today's journal");
    }
}
