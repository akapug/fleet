//! `fleet note` (gen3 fleetd/notes.py, served on `cli.run`: client/cmd/fleet/route.go:380 `serveHistorical("note")`, the words
//! router hands it here by its ledger row, ledger/duty8.jsonl `invocation:routes:fleet note`). The fleet's durable notes TO THE OWNER,
//! over one file (gen3 `<fleet global>/fleet-notes.json`, `note.file` beneath the state root), taken and given under the sibling lock
//! every writer of it shares (`<file>.lock`, gen3 fleetd/ledgerfile.py), and a receipt per write on fab's events journal
//! (`note.receipts_file`; unbound, the receipt is skipped, which is gen3's own no-fab-home arm). A note past the freshness window is
//! STALE, never deleted; `retire` folds it with the older ones and `restore` undoes that; only `rm` removes.
//!
//! Text is checked at the one write seam as gen3 checks it (fleetd/notes.py _clean_text): CRLF folded, Unicode NFC (the
//! base crate's `fleetd_infra::text::normalize_nfc`, the one copy duty 9's chat signing shares), control, format and
//! separator characters refused.

use crate::argv;
use crate::clock::{iso, now};
use crate::owner::truthy;
use crate::settings::Settings;
use crate::verbs::said;
use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::strict_ts_epoch;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// gen3 GOTO_TABS: the cockpit destinations a pointer may name besides an http(s) URL.
const GOTO_TABS: [&str; 4] = ["ledger", "chat", "roster", "board"];

/// What `fleet note` answers: stdout lines, stderr notes, the exit code, and the one line of a write with nothing to do (gen3
/// cli.run `reply_raised` over Unchanged: exit 0 and that line).
#[derive(Debug, Default)]
pub struct Answer {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i32,
    pub unchanged: Option<String>,
}

impl Answer {
    fn out(lines: Vec<String>) -> Answer {
        Answer {
            lines,
            ..Answer::default()
        }
    }

    fn refuse(rc: i32, notes: Vec<String>) -> Answer {
        Answer {
            notes,
            rc,
            ..Answer::default()
        }
    }

    fn same(subject: &str, state: &str) -> Answer {
        let line = said(subject, state);
        Answer {
            lines: vec![line.clone()],
            unchanged: Some(line),
            ..Answer::default()
        }
    }

    pub fn to_value(&self) -> Value {
        let mut out = json!({"lines": self.lines, "notes": self.notes, "rc": self.rc});
        if let Some(line) = &self.unchanged {
            out["unchanged"] = Value::from(line.as_str());
        }
        out
    }
}

/// The verb's bounds, each a setting with gen3's code constant as its default (crate::settings).
pub struct Bounds {
    pub max_keys: usize,
    pub max_text: usize,
    pub max_headline: usize,
    pub max_key_chars: usize,
    pub fresh_window_s: u64,
}

impl Bounds {
    pub fn of(st: &Settings) -> Bounds {
        Bounds {
            max_keys: st.note_max_keys,
            max_text: st.note_max_text,
            max_headline: st.note_max_headline,
            max_key_chars: st.note_max_key_chars,
            fresh_window_s: st.note_fresh_window_s,
        }
    }
}

/// gen3 _USAGE, word for word, its numbers the settings.
pub fn usage(b: &Bounds) -> String {
    format!(
        "usage: fleet note set <key> <headline...> [--detail <body...>] [--goto <tab-or-url>]
       fleet note list [--json]
       fleet note retire <key>     stop it competing for attention, KEEP it
       fleet note restore <key>    undo a retire
       fleet note rm <key>         DELETE it (destructive; retire is the undoable one)
  Fleet notes — what the fleet leaves the OWNER, on the cockpit's home tab.
  Headlines stay one line and point to collapsed detail plus ledger|chat|roster|
  board or an http(s) URL. Headlines over {} characters WARN; at most {} keys
  and {} characters across headline + detail, both hard caps refused loudly.
  The file is the fleet home's _global/fleet-notes.json.
",
        b.max_headline, b.max_keys, b.max_text
    )
}

/// `fleet note ...` over the notes file beneath `root`, as the proved seat `by` (gen3 Notes.__call__).
pub fn command(root: &Path, st: &Settings, args: &[String], by: Option<&str>) -> Answer {
    let b = Bounds::of(st);
    let notes = Notes {
        path: root.join(&st.note_file),
        receipts: (!st.note_receipts_file.is_empty())
            .then(|| PathBuf::from(&st.note_receipts_file)),
        st,
        b: &b,
    };
    let verb = args.first().map(String::as_str).unwrap_or("");
    if verb.is_empty() || verb == "help" || argv::asks_help(args) {
        // A help word anywhere asks for usage, so `fleet note set --help` never writes a note keyed --help; usage goes on
        // stdout even at exit 2 (gen3).
        let text = usage(&b);
        let mut out = Answer::out(
            text.trim_end_matches('\n')
                .split('\n')
                .map(str::to_owned)
                .collect(),
        );
        out.rc = if verb.is_empty() { 2 } else { 0 };
        return out;
    }
    // A proved key that names no seat writes as gen3's fallback name.
    let actor = by.filter(|n| !n.is_empty()).unwrap_or("agent");
    match verb {
        "list" => notes.list(args.iter().any(|a| a == "--json")),
        "set" => notes.set(&args[1..], actor),
        "retire" | "restore" => notes.retire(verb, &args[1..]),
        "rm" => notes.rm(&args[1..], actor),
        _ => {
            // The unknown verb is argv going straight to a terminal: echoed as printable ASCII (gen3).
            let safe = unicode_escape(&verb.chars().take(40).collect::<String>());
            Answer::refuse(
                2,
                vec![
                    format!(
                        "fleet note: unknown verb '{safe}'{}",
                        argv::suggest(verb, &["set", "list", "rm"])
                    ),
                    usage(&b),
                ],
            )
        }
    }
}

/// Whether a `cli.run` call's words write the notes (gen3 ops.py WRITES: note set|retire|restore|rm, not a help or a dry run).
pub fn writes(words: &[String]) -> bool {
    words.first().is_some_and(|w| w == "note")
        && words
            .get(1)
            .is_some_and(|w| matches!(w.as_str(), "set" | "retire" | "restore" | "rm"))
        && !argv::asks_help(words)
        && !words.iter().any(|w| w == "--dry-run")
}

struct Notes<'a> {
    path: PathBuf,
    receipts: Option<PathBuf>,
    st: &'a Settings,
    b: &'a Bounds,
}

/// One note as the readers see it (gen3 _project).
struct Seen {
    key: String,
    text: String,
    headline: String,
    detail: String,
    goto: Option<String>,
    by: String,
    ts: String,
    age_s: Option<i64>,
    retired: bool,
    stale: bool,
}

impl Seen {
    fn to_value(&self) -> Value {
        json!({"key": self.key, "text": self.text, "headline": self.headline, "detail": self.detail, "goto": self.goto,
               "by": self.by, "ts": self.ts, "age_s": self.age_s, "retired": self.retired, "stale": self.stale})
    }
}

impl Notes<'_> {
    /// gen3 read: FAIL-OPEN AND TOTAL. A missing, corrupt or non-map file, and every row that is not a note under a
    /// legitimate key, read as fewer notes.
    fn read(&self) -> Map<String, Value> {
        let doc = fleetd_infra::fs::read_no_follow(&self.path, 16 << 20, false)
            .ok()
            .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok());
        let Some(Value::Object(map)) = doc else {
            return Map::new();
        };
        map.into_iter()
            .filter(|(k, v)| {
                key_ok(k, self.b.max_key_chars) && v.get("text").is_some_and(Value::is_string)
            })
            .collect()
    }

    /// gen3 rows: every note, the fresh tier above the stale one, newest first within each, an undatable note first in
    /// its tier; one clock read for the whole list.
    fn rows(&self) -> Vec<Seen> {
        let at = now();
        let mut out: Vec<Seen> = self
            .read()
            .into_iter()
            .map(|(k, v)| self.project(k, &v, at))
            .collect();
        out.sort_by(|a, b| (&b.ts, &b.key).cmp(&(&a.ts, &a.key)));
        out.sort_by_key(|r| (u8::from(r.stale), u8::from(r.age_s.is_some())));
        out
    }

    /// gen3 _project: the owner-facing shape, a legacy prose row given a bounded headline on read, never rewritten.
    fn project(&self, key: String, row: &Value, at: f64) -> Seen {
        let text = launder(row.get("text").and_then(Value::as_str).unwrap_or(""));
        let stored = row.get("headline").and_then(Value::as_str);
        let explicit = stored.is_some() || row.get("detail").is_some() || row.get("goto").is_some();
        let mut detail = row
            .get("detail")
            .and_then(Value::as_str)
            .map(launder)
            .unwrap_or_default();
        let headline = if explicit {
            one_line(&launder(stored.unwrap_or(&text)))
        } else if text.contains('\n') || text.chars().count() > self.b.max_headline {
            let first = text
                .split('\n')
                .map(py_strip)
                .find(|l| !l.is_empty())
                .unwrap_or(text.as_str())
                .to_owned();
            let head = if first.chars().count() > self.b.max_headline {
                format!(
                    "{}…",
                    first
                        .chars()
                        .take(self.b.max_headline - 1)
                        .collect::<String>()
                )
            } else {
                first
            };
            detail = text.clone();
            head
        } else {
            text.clone()
        };
        // A hand-edited unsafe pointer fails closed.
        let goto = match row.get("goto") {
            None | Some(Value::Null) => None,
            Some(Value::String(g)) => clean_goto(g).ok(),
            Some(_) => None,
        };
        let ts = match row.get("ts") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(false)) => String::new(),
            Some(v) => v.to_string(),
        };
        let age_s = strict_ts_epoch(&ts).map(|wrote| ((at - wrote) as i64).max(0));
        let retired = truthy(row.get("retired"));
        let by = match row.get("by") {
            Some(Value::String(s)) if !launder(s).is_empty() => launder(s),
            Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
            Some(Value::Bool(true)) => "True".into(),
            _ => "?".into(),
        };
        Seen {
            key,
            stale: retired || age_s.is_some_and(|s| s > self.b.fresh_window_s as i64),
            text,
            headline,
            detail,
            goto,
            by,
            ts,
            age_s,
            retired,
        }
    }

    /// Strict read for mutating operations: `NotFound` is empty; unreadable, symlinked, corrupt or non-object files
    /// refuse rather than letting a write wipe existing notes.
    fn read_strict(&self) -> Result<Map<String, Value>, String> {
        let bytes = match fleetd_infra::fs::read_regular(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(format!("fleet notes could not be read ({e}) — nothing written")),
        };
        let doc = fleetd_infra::json::decode::<Value>(&bytes)
            .map_err(|e| format!("fleet notes are corrupt ({e}) — nothing written"))?;
        let Value::Object(map) = doc else {
            return Err("fleet notes are not a JSON object — nothing written".into());
        };
        Ok(map
            .into_iter()
            .filter(|(k, v)| {
                key_ok(k, self.b.max_key_chars) && v.get("text").is_some_and(Value::is_string)
            })
            .collect())
    }

    /// gen3 _update: read AND write inside one hold of the sibling lock. A mutate that refuses writes nothing.
    fn update<T>(
        &self,
        mutate: impl FnOnce(&mut Map<String, Value>) -> Result<T, String>,
    ) -> Result<T, String> {
        let held = self.lock();
        let Some(_held) = held else {
            return Err("fleet notes are locked by another writer (or the lock could not be taken) — nothing written".into());
        };
        let mut notes = self.read_strict()?;
        let out = mutate(&mut notes)?;
        let mut text =
            serde_json::to_string_pretty(&Value::Object(notes)).map_err(|e| e.to_string())?;
        text.push('\n');
        replace_atomic(&self.path, text.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("fleet notes could not be written ({e})"))?;
        Ok(out)
    }

    /// gen3 ledgerfile._lock_fd: the parent made private, the notes path never a link, the lock a private regular file.
    fn lock(&self) -> Option<LockGuard> {
        let parent = self.path.parent()?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .ok()?;
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        let lock = PathBuf::from(format!("{}.lock", self.path.display()));
        let deadline = Instant::now()
            .checked_add(self.st.ledger.lock_wait)
            .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(3600));
        LockGuard::exclusive_until(&lock, deadline, self.st.ledger.lock_poll).ok()
    }

    fn list(&self, as_json: bool) -> Answer {
        let found = self.rows();
        if as_json {
            let doc = Value::Array(found.iter().map(Seen::to_value).collect());
            let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
            return Answer::out(text.split('\n').map(str::to_owned).collect());
        }
        if found.is_empty() {
            return Answer::out(vec![
                "fleet note: no fleet notes yet — `fleet note set <key> <text>`".into(),
            ]);
        }
        // The same boundary as the web card: the CLI cannot fold, so it rules the older notes off; every note still prints.
        let at = now();
        let row = |r: &Seen| {
            format!(
                "  {} {}  — {}, {}",
                pad(&r.key, 24),
                r.headline.chars().take(80).collect::<String>(),
                r.by,
                age_word(&r.ts, at)
            )
        };
        let (fresh, older): (Vec<&Seen>, Vec<&Seen>) = found.iter().partition(|r| !r.stale);
        let mut lines: Vec<String> = fresh.iter().map(|r| row(r)).collect();
        if !older.is_empty() {
            lines.push(format!(
                "  — {} older than {}h (kept, not deleted) —",
                older.len(),
                self.b.fresh_window_s / 3600
            ));
            lines.extend(older.iter().map(|r| row(r)));
        }
        lines.push(format!(
            "  ({}/{} keys · {})",
            found.len(),
            self.b.max_keys,
            self.path.display()
        ));
        Answer::out(lines)
    }

    fn set(&self, rest: &[String], by: &str) -> Answer {
        let (key, headline, detail, goto) = match set_args(rest) {
            Ok(parsed) => parsed,
            Err(why) => {
                return Answer::refuse(2, vec![format!("fleet note: {why}"), usage(self.b)])
            }
        };
        let row = match self.clean(&key, &headline, detail.as_deref(), goto.as_deref(), by) {
            Ok(row) => row,
            Err(why) => return Answer::refuse(1, vec![format!("fleet note: {why}")]),
        };
        let key = py_strip(&key).to_owned();
        let max_keys = self.b.max_keys;
        let written = self.update(|notes| {
            if !notes.contains_key(&key) && notes.len() >= max_keys {
                let oldest = notes
                    .iter()
                    .map(|(k, v)| (v.get("ts").and_then(Value::as_str).unwrap_or(""), k))
                    .min()
                    .map(|(_, k)| k.clone())
                    .unwrap_or_default();
                return Err(format!(
                    "fleet notes hold {} keys, the cap — refusing to add '{key}'. Retire one first (fleet note retire <key>, or rm to DELETE); the oldest is '{oldest}'",
                    notes.len()
                ));
            }
            notes.insert(key.clone(), Value::Object(row.clone()));
            Ok(())
        });
        if let Err(why) = written {
            return Answer::refuse(1, vec![format!("fleet note: {why}")]);
        }
        let shown = one_line(&headline_of(&row));
        let mut out = Answer::out(vec![format!(
            "fleet note: {key} set by {}",
            row.get("by").and_then(Value::as_str).unwrap_or("agent")
        )]);
        if shown.chars().count() > self.b.max_headline {
            out.notes.push(format!(
                "fleet note: WARNING: headline renders as {} characters; owner-facing headlines should stay at or below {} characters and put the rest in --detail",
                shown.chars().count(),
                self.b.max_headline
            ));
        }
        self.receipt("note-set", &key, &headline, by);
        out
    }

    /// gen3 set_note's checks, in its order: the key, the text, the stamp, the detail, the pointer, the combined cap.
    fn clean(
        &self,
        key: &str,
        text: &str,
        detail: Option<&str>,
        goto: Option<&str>,
        by: &str,
    ) -> Result<Map<String, Value>, String> {
        let b = self.b;
        clean_key(key, b.max_key_chars)?;
        let text = clean_text(text, b.max_text)?;
        let detail = detail.map(|d| clean_text(d, b.max_text)).transpose()?;
        let goto = goto.map(clean_goto).transpose()?;
        let total = text.chars().count() + detail.as_ref().map_or(0, |d| d.chars().count());
        if total > b.max_text {
            return Err(format!(
                "note headline + detail are {total} characters — the cap is {}",
                b.max_text
            ));
        }
        // `by` is derived from the proved key, so it is laundered and bounded rather than refused.
        let by: String = launder(by).chars().take(80).collect();
        let mut row = Map::new();
        row.insert("text".into(), Value::from(text.as_str()));
        row.insert("headline".into(), Value::from(text.as_str()));
        row.insert(
            "by".into(),
            Value::from(if by.is_empty() {
                "agent".to_owned()
            } else {
                by
            }),
        );
        row.insert("ts".into(), Value::from(iso(now())));
        if let Some(d) = detail {
            row.insert("detail".into(), Value::from(d));
        }
        if let Some(g) = goto {
            row.insert("goto".into(), Value::from(g));
        }
        Ok(row)
    }

    fn retire(&self, verb: &str, rest: &[String]) -> Answer {
        let [key] = rest else {
            return Answer::refuse(2, vec![usage(self.b)]);
        };
        let want = verb == "retire";
        let existing = match self.read_strict() {
            Ok(m) => m,
            Err(why) => return Answer::refuse(1, vec![format!("fleet note: {why}")]),
        };
        if let Some(held) = existing.get(key.as_str()) {
            if truthy(held.get("retired")) == want {
                return Answer::same(
                    &format!("fleet note {verb} {key}"),
                    if want {
                        "retired"
                    } else {
                        "current (not retired)"
                    },
                );
            }
        }
        let clean = match clean_key(key, self.b.max_key_chars) {
            Ok(k) => k,
            Err(why) => return Answer::refuse(1, vec![format!("fleet note: {why}")]),
        };
        if !existing.contains_key(&clean) {
            return Answer::refuse(1, vec![format!("fleet note: no note under '{key}'")]);
        }
        let done = self.update(|notes| {
            let Some(Value::Object(row)) = notes.get_mut(&clean) else {
                return Ok(false);
            };
            if want {
                row.insert("retired".into(), Value::Bool(true));
            } else {
                row.remove("retired");
            }
            Ok(true)
        });
        match done {
            Err(why) => Answer::refuse(1, vec![format!("fleet note: {why}")]),
            Ok(false) => Answer::refuse(1, vec![format!("fleet note: no note under '{key}'")]),
            Ok(true) if want => Answer::out(vec![format!(
                "fleet note: {key} retired — folded with the older notes, still on disk; `fleet note restore {key}` undoes it"
            )]),
            Ok(true) => Answer::out(vec![format!(
                "fleet note: {key} restored — back in the current section"
            )]),
        }
    }

    fn rm(&self, rest: &[String], by: &str) -> Answer {
        let [key] = rest else {
            return Answer::refuse(2, vec![usage(self.b)]);
        };
        let clean = match clean_key(key, self.b.max_key_chars) {
            Ok(k) => k,
            Err(why) => return Answer::refuse(1, vec![format!("fleet note: {why}")]),
        };
        let gone = || {
            Answer::same(
                &format!("fleet note rm {key}"),
                "gone: no note is under that key (fleet note list names them)",
            )
        };
        // Nothing to remove takes no lock and writes no file, so a typo never creates an empty store.
        let existing = match self.read_strict() {
            Ok(m) => m,
            Err(why) => return Answer::refuse(1, vec![format!("fleet note: {why}")]),
        };
        if !existing.contains_key(&clean) {
            return gone();
        }
        match self.update(|notes| Ok(notes.remove(&clean).is_some())) {
            Err(why) => Answer::refuse(1, vec![format!("fleet note: {why}")]),
            Ok(false) => gone(),
            Ok(true) => {
                self.receipt(
                    "note-rm",
                    &clean,
                    "DELETED (destructive; retire is the undoable one)",
                    by,
                );
                Answer::out(vec![format!(
                    "fleet note: {key} DELETED — gone from disk. `fleet note retire <key>` is the undoable one"
                )])
            }
        }
    }

    /// gen3 Notes._event over pk.event's tail: one generation of rotation, one append, FAIL-OPEN (a receipt is never
    /// the truth, and its trouble never fails the write it describes).
    fn receipt(&self, verb: &str, target: &str, summary: &str, actor: &str) {
        let Some(path) = &self.receipts else {
            return;
        };
        let st = self.st;
        let _ = (|| -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_file() && m.len() > st.note_receipt_max_bytes)
            {
                let _ = std::fs::rename(path, format!("{}.1", path.display()));
            }
            let mut row = json!({"v": 1, "ts": iso(now()), "actor": if actor.is_empty() { "cli" } else { actor },
                                 "verb": verb, "target": target, "summary": cut_marked(summary, st.note_summary_width)});
            if summary.chars().count() > st.note_summary_width {
                row["summary_full"] = Value::from(cut_marked(summary, st.note_summary_max));
            }
            let mut line = fleetd_infra::json::encode(&row).map_err(std::io::Error::other)?;
            line.push(b'\n');
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true).create(true).mode(0o600);
            let mut f = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
            if !f.metadata()?.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
            f.write_all(&line)
        })();
    }
}

/// gen3 _set_args: the words before the first flag are the headline; --detail joins prose, --goto is one destination.
fn set_args(rest: &[String]) -> Result<(String, String, Option<String>, Option<String>), String> {
    if rest.len() < 2 {
        return Err("set needs a key and headline".into());
    }
    let (mut headline, mut detail, mut goto): (Vec<&str>, Option<Vec<&str>>, Option<Vec<&str>>) =
        (Vec::new(), None, None);
    let mut current = "headline";
    for token in &rest[1..] {
        match token.as_str() {
            "--detail" | "--goto" => {
                current = &token[2..];
                let slot = if current == "detail" {
                    &mut detail
                } else {
                    &mut goto
                };
                if slot.is_some() {
                    return Err(format!("{token} may appear only once"));
                }
                *slot = Some(Vec::new());
            }
            t if t.starts_with("--") => return Err(format!("unknown note set option {t}")),
            t => match current {
                "detail" => detail.get_or_insert_with(Vec::new).push(t),
                "goto" => goto.get_or_insert_with(Vec::new).push(t),
                _ => headline.push(t),
            },
        }
    }
    let headline = py_strip(&headline.join(" ")).to_owned();
    if headline.is_empty() {
        return Err("set needs a non-empty headline before --detail/--goto".into());
    }
    let detail = match detail {
        None => None,
        Some(words) => {
            let d = py_strip(&words.join(" ")).to_owned();
            if d.is_empty() {
                return Err("--detail needs a body".into());
            }
            Some(d)
        }
    };
    let goto = match goto {
        None => None,
        Some(words) if words.len() == 1 => Some(words[0].to_owned()),
        Some(_) => return Err("--goto needs exactly one tab or URL".into()),
    };
    Ok((rest[0].clone(), headline, detail, goto))
}

/// gen3 _KEY_RE: `[A-Za-z0-9._-]`, one to the cap.
fn key_ok(key: &str, max: usize) -> bool {
    (1..=max).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// gen3 _clean_key: the key stripped and judged; the refusal quotes what it was handed as printable ASCII.
fn clean_key(raw: &str, max: usize) -> Result<String, String> {
    let key = py_strip(raw);
    if key_ok(key, max) {
        return Ok(key.to_owned());
    }
    Err(format!(
        "note key is not a legitimate key: '{}' (a key is [A-Za-z0-9._-], at most {max} characters — like reboot-recovery)",
        unicode_escape(&raw.chars().take(80).collect::<String>())
    ))
}

/// gen3 _clean_text: CRLF folded to LF, NFC, stripped, and any control, format or separator character but newline and tab
/// refused; then the cap.
fn clean_text(text: &str, max: usize) -> Result<String, String> {
    if py_strip(text).is_empty() {
        return Err("note text must be a non-empty string".into());
    }
    let folded = text.replace("\r\n", "\n").replace('\r', "\n");
    // notes.py:52-58: `unicodedata.normalize("NFC", ...)`, then `.strip()`. The folding is the base crate's
    // (`fleetd_infra::text::normalize_nfc`, UAX #15 over the Unicode 16 tables), so an NFD spelling is stored
    // precomposed exactly as gen3 stores it, never refused for the spelling it arrived in.
    let text = py_strip(&fleetd_infra::text::normalize_nfc(&folded)).to_owned();
    if let Some(c) = text
        .chars()
        .find(|c| *c != '\n' && *c != '\t' && refused(*c))
    {
        return Err(format!(
            "note text may not contain control or bidi characters (found {})",
            unicode_escape(&c.to_string())
        ));
    }
    let n = text.chars().count();
    if n > max {
        return Err(format!(
            "note text is {n} characters — the cap is {max}. Say the headline here and point at the detail"
        ));
    }
    Ok(text)
}

/// gen3 _clean_goto: one cockpit destination or an absolute http(s) URL; a `javascript:` href is refused however escaped.
fn clean_goto(raw: &str) -> Result<String, String> {
    let refuse = || {
        format!(
            "note goto must be {} or an absolute http(s) URL",
            GOTO_TABS.join("|")
        )
    };
    let value = py_strip(raw);
    if value.is_empty() || value.chars().any(|c| py_space(c) || refused(c)) {
        return Err(refuse());
    }
    if GOTO_TABS.contains(&value) {
        return Ok(value.to_owned());
    }
    // urllib.parse.urlsplit's scheme (a letter, then letters, digits, + - .; folded to lower case) and netloc.
    let (scheme, rest) = value.split_once(':').ok_or_else(refuse)?;
    let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    let netloc = rest
        .strip_prefix("//")
        .map(|r| r.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    if !scheme_ok
        || !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || netloc.is_empty()
    {
        return Err(refuse());
    }
    Ok(value.to_owned())
}

/// The headline a row renders (gen3 _headline_warning's `rendered` is over the text the row was set with).
fn headline_of(row: &Map<String, Value>) -> String {
    row.get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// gen3 `" ".join(text.splitlines()).strip()`.
fn one_line(text: &str) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    py_strip(&lines.join(" ")).to_owned()
}

/// gen3 _launder: C0/C1 controls, format characters and line/paragraph separators gone; newline and tab kept.
fn launder(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !refused(*c))
        .collect()
}

/// Unicode general categories Cc, Cf, Zl and Zp (gen3 refuses each at the write seam and launders each on read).
pub(crate) fn refused(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || format_char(c)
}

/// General category Cf (Unicode 16, Python 3.14's unicodedata).
fn format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E | 0x200B..=0x200F
        | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD
        | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// Python's str.isspace.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's str.strip().
fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

/// Python's `%-Ns`: left-justified to N characters.
fn pad(s: &str, n: usize) -> String {
    let len = s.chars().count();
    format!("{s}{}", " ".repeat(n.saturating_sub(len)))
}

/// Python's `str.encode("unicode_escape").decode("ascii")`.
pub(crate) fn unicode_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ' '..='~' => out.push(c),
            c if (c as u32) < 0x100 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out
}

/// gen3 pk.cut_marked: the text unchanged when it fits, else its first `keep` characters and a notice naming both sizes.
fn cut_marked(text: &str, keep: usize) -> String {
    let total = text.chars().count();
    if total <= keep {
        return text.to_owned();
    }
    format!(
        "{} … [cut: {keep} of {total} chars]",
        text.chars().take(keep).collect::<String>()
    )
}

/// gen3 _age: a rough human age off the stamp, or the stamp itself (or ?) when it will not parse.
fn age_word(ts: &str, at: f64) -> String {
    let Some(wrote) = strict_ts_epoch(ts) else {
        return if ts.is_empty() {
            "?".into()
        } else {
            ts.to_owned()
        };
    };
    let secs = at - wrote;
    if secs < 3600.0 {
        format!("{}m ago", ((secs / 60.0).floor() as i64).max(0))
    } else if secs < 86_400.0 {
        format!("{}h ago", (secs / 3600.0).floor() as i64)
    } else {
        format!("{}d ago", (secs / 86_400.0).floor() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_keys_are_judged_at_the_seam() {
        assert_eq!(
            unicode_escape("a\u{1b}[31m\u{202e}é"),
            "a\\x1b[31m\\u202e\\xe9"
        );
        assert!(clean_text("x\u{202e}y", 2000)
            .unwrap_err()
            .contains("(found \\u202e)"));
        assert_eq!(clean_text("  a\r\nb\t ", 2000).unwrap(), "a\nb");
        assert_eq!(clean_text("e\u{301}", 2000).unwrap(), "\u{e9}");
        assert!(clean_key("../x", 64)
            .unwrap_err()
            .starts_with("note key is not a legitimate key: '../x'"));
        assert_eq!(clean_key(" ok.key-1 ", 64).unwrap(), "ok.key-1");
        assert!(clean_goto("javascript:alert(1)").is_err());
        assert_eq!(
            clean_goto("HTTPS://x.example/a").unwrap(),
            "HTTPS://x.example/a"
        );
        assert_eq!(clean_goto("board").unwrap(), "board");
        assert!(clean_goto("http:///nohost").is_err());
    }

    #[test]
    fn receipt_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-notes-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        let link = dir.join("receipts.jsonl");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let b = Bounds::of(&st);
        let notes = Notes { path: dir.join("notes.json"), receipts: Some(link), st: &st, b: &b };
        notes.receipt("note-set", "k", "sum", "actor");
        let content = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(content, "keep\n", "notes::receipt must refuse symlink target");
    }

    #[test]
    fn audit18_notes_write_verbs_refuse_corrupt_store_overwrite() {
        let dir = std::env::temp_dir().join(format!("gen5-audit18-notes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let path = dir.join(&st.note_file);
        std::fs::write(&path, "{corrupt-notes").unwrap();

        let set_ans = command(
            &dir,
            &st,
            &["set".into(), "new-key".into(), "hello".into()],
            Some("alpha"),
        );
        let after_set = std::fs::read_to_string(&path).unwrap();

        let retire_ans = command(&dir, &st, &["retire".into(), "old-key".into()], Some("alpha"));
        let rm_ans = command(&dir, &st, &["rm".into(), "old-key".into()], Some("alpha"));
        let after_all = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_ne!(set_ans.rc, 0, "fleet note set must refuse when notes.json is corrupt");
        assert_eq!(after_set, "{corrupt-notes", "fleet note set must not wipe corrupt notes.json");
        assert_ne!(retire_ans.rc, 0, "fleet note retire must refuse when notes.json is corrupt");
        assert_ne!(rm_ans.rc, 0, "fleet note rm must refuse when notes.json is corrupt");
        assert_eq!(after_all, "{corrupt-notes", "corrupt notes.json must remain intact");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn read_refuses_symlinked_notes_file() {
        let dir = std::env::temp_dir().join(format!("g5-w3-notes-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.json");
        let link = dir.join("notes.json");
        let doc = json!({"k": {"text": "secret"}});
        std::fs::write(&outside, serde_json::to_vec(&doc).unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let b = Bounds::of(&st);
        let notes = Notes { path: link, receipts: None, st: &st, b: &b };
        let got = notes.read();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_empty(), "Notes::read must refuse symlinked notes file");
    }

    #[test]
    fn lock_with_duration_max_wait_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-w3-notes-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = Settings::from_values(&Map::new()).unwrap();
        st.ledger.lock_wait = std::time::Duration::MAX;
        let b = Bounds::of(&st);
        let notes = Notes { path: dir.join("notes.json"), receipts: None, st: &st, b: &b };
        let guard = notes.lock();
        assert!(guard.is_some());
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
