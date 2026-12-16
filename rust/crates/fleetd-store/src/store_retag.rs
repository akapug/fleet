//! `fleet store keywords`'s writes (gen3 fleetd/hooks/store/write.py `retag`, `_retag_update`, `_retag_legacy`;
//! writecmd.py `keywords`): the legacy `--add/--remove/--set` widen-or-narrow, and the bound `fleet.store.retag/1`
//! transaction fleetd/calibrate.py writes through. A bound call names the state root, the entry's type and physical path,
//! and an operation id; `--expect` holds the write to the bytes the caller rehearsed against, the receipt rides in the
//! entry's own `evidence_log` (its `after_state` the hash of the artifact without that field), `--inspect-operation`
//! reads the operation's standing, and `--undo-operation` takes it back only while the entry is as the operation left it.
//!
//! ONE KEYWORDS WRITER, EDITING THE ARTIFACT IN PLACE. gen3 re-renders the entry through its type's writer; for an entry
//! gen3's writer wrote, that changes exactly the keyword line (a heuristic's `trigger:` and its body's trigger line),
//! `last_updated:` (not a lexicon's) and `evidence_log:`, and this module edits exactly those lines under the entry
//! directory's fence, so every other byte stays the author's. The one divergence: gen3 would also rewrite a hand-authored
//! entry into its writer's canonical shape; here such an entry keeps its shape and gains only those lines.

use crate::events::receipts;
use crate::store_cmd_argv::{parse_argv, ParsedArgs};
use crate::store_cmd_read::{find_typed, parse_typed_id};
use crate::store_model::{lock_dir, parse_entry, parse_frontmatter, publish, scoped_roots, Fence, StoreEntry};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::pyjson::{self, PyJson};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

pub const CONTRACT: &str = "fleet.store.retag/1";
/// gen3 `write._KEYWORD_TYPES`.
const KEYWORD_TYPES: [&str; 4] = ["prior", "heuristic", "reference", "lexicon"];
/// gen3 `writecmd.RETAG_FLAGS`: any one of them takes the contract branch.
const RETAG_FLAGS: [&str; 7] =
    ["--expect", "--operation", "--undo-operation", "--inspect-operation", "--state-root", "--entry-path", "--json"];
const RETEST: &str = "  now RETEST: replay the incident's own calls in order (fleet store resolve --act '<command or PreToolUse JSON>') and name how many steps before the deciding act the rule arrives; then fleet store resolve \"<words>\" with a must-MISS control from ordinary traffic";

/// One bound retag/1 request: gen3 `write.retag`'s guarded arguments.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub id: String,
    pub ctype: Option<String>,
    pub state_root: Option<String>,
    pub entry_path: Option<String>,
    pub operation: Option<String>,
    pub expect: Option<String>,
    pub undo: Option<String>,
    pub inspect: bool,
    pub add: Option<String>,
    pub remove: Option<String>,
    pub replace: Option<String>,
    pub project: Option<String>,
}

impl Request {
    fn of(ns: &ParsedArgs, project: Option<&str>) -> Request {
        let get = |k: &str| ns.get(k).map(str::to_string);
        Request {
            id: ns.at(0).to_string(),
            ctype: get("--type"),
            state_root: get("--state-root"),
            entry_path: get("--entry-path"),
            operation: get("--operation"),
            expect: get("--expect"),
            undo: get("--undo-operation"),
            inspect: ns.has("--inspect-operation"),
            add: get("--add"),
            remove: get("--remove"),
            replace: get("--set"),
            project: project.map(str::to_string),
        }
    }
}

fn s(v: &str) -> PyJson {
    PyJson::Str(v.to_string())
}

fn truthy(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| !s.is_empty())
}

/// `os.path.realpath`: the resolved path, or the path as given when it does not resolve.
fn realpath(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()))
}

fn text_of(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// gen3 `_kw_list`: a keyword CSV as an ordered list, whitespace collapsed, case-insensitive duplicates dropped.
pub fn kw_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let k = part.split_whitespace().collect::<Vec<_>>().join(" ");
        if !k.is_empty() && !out.iter().any(|o| o.to_lowercase() == k.to_lowercase()) {
            out.push(k);
        }
    }
    out
}

/// gen3 `_artifact_state`: the hash of the artifact without its frontmatter's `evidence_log:` line (a receipt cannot hash
/// itself).
pub fn artifact_state(text: &str) -> String {
    let mut fences = 0;
    let mut kept = String::new();
    for line in text.split_inclusive('\n') {
        if line.trim() == "---" {
            fences += 1;
        }
        if fences == 1 && line.trim_start_matches([' ', '\t']).starts_with("evidence_log:") {
            continue;
        }
        kept.push_str(line);
    }
    sha256_hex(kept.as_bytes())
}

/// gen3 `_write_operand`: reconcile a `type:` prefix on the id with `--type`. -> (the id, the type).
fn write_operand(eid: &str, ctype: Option<&str>) -> Result<(String, Option<String>), String> {
    let ctype = ctype.map(|t| if t == "premise" { "prior" } else { t });
    let typed = eid.trim().split_once(':').and_then(|(_, tail)| parse_typed_id(eid).0.map(|t| (t, tail)));
    if let (Some(c), Some((want, _))) = (ctype, typed) {
        if c != want {
            return Err(format!("'{eid}' names type {want}, and --type names {c}; drop one"));
        }
    }
    let ctype = ctype.map(str::to_string).or_else(|| typed.map(|(t, _)| t.to_string()));
    if let Some(c) = ctype.as_deref().filter(|c| !KEYWORD_TYPES.contains(c)) {
        return Err(format!("unknown --type '{c}' (one of: {})", KEYWORD_TYPES.join(", ")));
    }
    Ok((typed.map(|(_, tail)| tail.to_string()).unwrap_or_else(|| eid.to_string()), ctype))
}

// -- the artifact's lines ------------------------------------------------------------------------------------------

/// An entry file's lines, its frontmatter between `open` and `close`.
struct Doc {
    lines: Vec<String>,
    open: usize,
    close: usize,
    etype: String,
}

impl Doc {
    fn of(text: &str, etype: &str) -> Result<Doc, String> {
        let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let mut fences = lines.iter().enumerate().filter(|(_, l)| l.trim() == "---").map(|(i, _)| i);
        match (fences.next(), fences.next()) {
            (Some(open), Some(close)) => Ok(Doc { lines, open, close, etype: etype.to_string() }),
            _ => Err("the entry has no frontmatter to write".into()),
        }
    }

    fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn at(&self, key: &str) -> Option<usize> {
        (self.open + 1..self.close).find(|&i| self.lines[i].trim_start_matches([' ', '\t']).strip_prefix(key).is_some_and(|r| r.starts_with(':')))
    }

    fn indent(&self) -> String {
        ["type", "id", "term"]
            .iter()
            .find_map(|k| self.at(k))
            .map(|i| self.lines[i].chars().take_while(|c| *c == ' ' || *c == '\t').collect())
            .unwrap_or_else(|| "  ".into())
    }

    /// Set `key: value` in place, else insert it after the first of `after` the frontmatter holds, else at its end.
    fn set(&mut self, key: &str, value: &str, after: &[&str]) {
        let line = |indent: &str| format!("{indent}{key}: {value}");
        if let Some(i) = self.at(key) {
            let indent: String = self.lines[i].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
            self.lines[i] = line(&indent);
            return;
        }
        let at = after.iter().find_map(|k| self.at(k)).map(|i| i + 1).unwrap_or(self.close);
        let indent = self.indent();
        self.lines.insert(at, line(&indent));
        self.close += 1;
    }

    /// Insert `key: value` before the first of `before` when the frontmatter lacks it, else replace it in place.
    fn set_before(&mut self, key: &str, value: &str, before: &[&str]) {
        if self.at(key).is_some() {
            return self.set(key, value, &[]);
        }
        let at = (self.open + 1..self.close)
            .find(|&i| before.iter().any(|k| self.lines[i].trim_start_matches([' ', '\t']).strip_prefix(k).is_some_and(|r| r.starts_with(':'))))
            .unwrap_or(self.close);
        let indent = self.indent();
        self.lines.insert(at, format!("{indent}{key}: {value}"));
        self.close += 1;
    }

    fn remove_field(&mut self, key: &str) {
        if let Some(i) = self.at(key) {
            self.lines.remove(i);
            self.close -= 1;
        }
    }

    /// gen3 `_set_entry_keywords` as each type's writer serializes it.
    fn keywords(&mut self, keywords: &str) {
        match self.etype.as_str() {
            "heuristic" => {
                let trig = keywords.trim().to_string();
                self.set("trigger", &trig, &["move"]);
                let mark = "**Trigger pattern** (when it fires): ";
                let shown = if trig.is_empty() { "(none authored)" } else { trig.as_str() };
                if let Some(i) = (self.close + 1..self.lines.len()).find(|&i| self.lines[i].starts_with(mark)) {
                    self.lines[i] = format!("{mark}{shown}");
                }
            }
            "lexicon" => {
                let kw = keywords.split_whitespace().collect::<Vec<_>>().join(" ");
                if kw.is_empty() {
                    self.remove_field("keywords");
                } else {
                    self.set("keywords", &kw, &["definition"]);
                }
            }
            "reference" => self.set("keywords", keywords, &["url"]),
            _ => self.set("keywords", keywords, &["domain", "status"]),
        }
    }

    /// The writer's `last_updated:` (it falls back to `stated_ts`); a lexicon's writer renders none.
    fn last_updated(&mut self, value: &str, stated: &str) {
        if self.etype != "lexicon" {
            self.set("last_updated", if value.is_empty() { stated } else { value }, &["stated_ts"]);
        }
    }

    /// The `evidence_log:` line where the type's writer puts it.
    fn evidence(&mut self, rows: &[PyJson]) {
        let value = pyjson::dumps_utf8(&PyJson::Array(rows.to_vec()));
        let before: &[&str] = match self.etype.as_str() {
            "lexicon" => &["retired_ts", "retired_why", "valid_until", "examples"],
            "prior" => &["confidence_history", "policy_kind", "policy_members", "policy_reason", "gloss", "gates", "pin"],
            _ => &["project", "supersedes", "replaced_by", "xrev_by", "xrev_ts", "retired_ts", "retired_why", "retracted_ts", "retracted_by", "retracted_owner_said", "valid_until"],
        };
        self.set_before("evidence_log", &value, before);
    }
}

/// The entry as the retag reads it, under its directory's fence: the parsed row, its text, and its raw fields.
struct Held {
    path: PathBuf,
    text: String,
    entry: StoreEntry,
    fields: std::collections::HashMap<String, String>,
    fence: Fence,
    _lock: fleetd_infra::fs::LockGuard,
}

impl Held {
    fn take(home: &Path, found: &StoreEntry, project: Option<&str>) -> Result<Held, String> {
        let path = found.path.clone();
        let dir = path.parent().ok_or_else(|| format!("'{}' has no parent directory", found.id))?;
        let fence = Fence::of(home);
        let lock = lock_dir(dir, fence).map_err(|e| e.to_string())?;
        let raw = fleetd_infra::fs::read_regular(&path).map_err(|e| format!("'{}': {e}", found.id))?;
        let text = String::from_utf8(raw).map_err(|e| format!("'{}': {e}", found.id))?;
        let root = scoped_roots(home, &BTreeMap::new(), project)
            .into_iter()
            .find(|r| r.name == found.source_root)
            .ok_or_else(|| format!("'{}': root {} not in this lens", found.id, found.source_root))?;
        let entry = parse_entry(&path, &text, &root).ok_or_else(|| format!("'{}' no longer parses", found.id))?;
        let fields = parse_frontmatter(&text).0;
        Ok(Held { path, text, entry, fields, fence, _lock: lock })
    }

    fn field(&self, key: &str) -> String {
        self.fields.get(key).cloned().unwrap_or_default()
    }

    /// gen3's parsed `keywords`: a heuristic's trigger.
    fn keywords(&self) -> String {
        if self.entry.entry_type == "heuristic" {
            self.fields.get("trigger").or_else(|| self.fields.get("keywords")).cloned().unwrap_or_default()
        } else {
            self.field("keywords")
        }
    }

    fn evidence(&self) -> Vec<PyJson> {
        match self.fields.get("evidence_log").and_then(|raw| pyjson::loads(raw)) {
            Some(PyJson::Array(rows)) => rows,
            _ => Vec::new(),
        }
    }

    fn publish(&self, text: &str) -> Result<(), String> {
        publish(&self.path, text.as_bytes(), self.fence).map_err(|e| e.to_string())
    }
}

fn kind_is(r: &PyJson, kind: &str, op: Option<&str>) -> bool {
    r.get("kind").and_then(PyJson::as_str) == Some(kind) && op.is_none_or(|op| r.get("operation").and_then(PyJson::as_str) == Some(op))
}

/// gen3 `_retag_update`: the keyword list after the request. Refuses an empty result; equal to `before` writes nothing.
fn after_of(id: &str, before: &[String], add: Option<&str>, remove: Option<&str>, replace: Option<&str>) -> Result<Vec<String>, String> {
    let after = match replace {
        Some(r) => kw_list(r),
        None => {
            let drop: Vec<String> = kw_list(remove.unwrap_or("")).iter().map(|k| k.to_lowercase()).collect();
            let mut after: Vec<String> = before.iter().filter(|k| !drop.contains(&k.to_lowercase())).cloned().collect();
            for k in kw_list(add.unwrap_or("")) {
                if !after.iter().any(|a| a.to_lowercase() == k.to_lowercase()) {
                    after.push(k);
                }
            }
            after
        }
    };
    if after.is_empty() {
        return Err(format!(
            "that would leave '{id}' with NO keywords \u{2014} nothing could ever resolve it, and an entry no probe reaches is retired without a receipt; use `store retire` to retire it on the record"
        ));
    }
    Ok(after)
}

/// The write `_retag_update` makes once the list changed: the keywords, `last_updated`, and the evidence with the
/// receipt (when one rides) appended, its `after_state` the artifact's hash without that field.
fn write_update(held: &Held, joined: &str, receipt: Option<PyJson>, ts: &str) -> Result<(), String> {
    let mut doc = Doc::of(&held.text, &held.entry.entry_type)?;
    doc.keywords(joined);
    doc.last_updated(ts, &held.field("stated_ts"));
    let Some(mut receipt) = receipt else {
        return held.publish(&doc.text());
    };
    let mut rows = held.evidence();
    receipt.set("after_state", s(""));
    rows.push(receipt.clone());
    doc.evidence(&rows);
    let state = artifact_state(&doc.text());
    receipt.set("after_state", s(&state));
    *rows.last_mut().expect("the receipt was just pushed") = receipt;
    doc.evidence(&rows);
    held.publish(&doc.text())
}

/// A fresh receipt operation (gen3 `uuid.uuid4().hex`).
fn uuid_hex() -> String {
    let mut b = fleetd_infra::crypto::random_bytes::<16>().unwrap_or([0; 16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The receipt `_retag_update` appends (gen3's key order).
fn receipt_of(held: &Held, head: Vec<(&str, PyJson)>, joined: &str, ts: &str) -> PyJson {
    let mut r = PyJson::Object(head.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
    r.set("kind", s("store.retag"));
    r.set("ts", s(ts));
    r.set("before_keywords", s(&held.keywords()));
    r.set("before_last_updated", s(&held.field("last_updated")));
    r.set("after_keywords", s(joined));
    r.set("after_state", s(""));
    r
}

// -- the bound transaction -----------------------------------------------------------------------------------------

/// `fleet store keywords <words>` when they write (gen3 commands.py's dispatch: an id and `--add/--remove/--set` or any
/// retag/1 flag): (stdout, stderr, rc). None: the words are a read, or do not parse (the caller's parse refuses them).
pub fn keywords(home: &Path, words: &[&str], project: Option<&str>, actor: &str, now: f64) -> Option<(String, String, u8)> {
    let ns = parse_argv("keywords", words).ok()?;
    if ns.pos.is_empty() {
        return None;
    }
    if RETAG_FLAGS.iter().any(|f| ns.has(f)) {
        return Some(command(home, &ns, project, actor, now));
    }
    ["--add", "--remove", "--set"].iter().any(|f| ns.has(f)).then(|| legacy(home, &ns, project, actor, now))
}

/// `fleet store keywords <id> --type T --state-root R --entry-path P --operation OP --json [...]`: gen3
/// `writecmd.keywords`' contract branch. -> (stdout, stderr, rc).
fn command(home: &Path, ns: &ParsedArgs, project: Option<&str>, actor: &str, now: f64) -> (String, String, u8) {
    let r = Request::of(ns, project);
    let full = [&r.ctype, &r.state_root, &r.entry_path, &r.operation].iter().all(|v| truthy(v));
    if !full || !ns.has("--json") {
        let refusal = PyJson::obj([
            ("contract", s(CONTRACT)),
            ("status", s("refused")),
            ("error", s("retag/1 requires the complete root, typed identity, operation and JSON contract")),
        ]);
        return (format!("{}\n", pyjson::dumps_spaced(&refusal)), String::new(), 2);
    }
    let (answer, rc) = answer(home, &r, actor, now);
    (format!("{}\n", pyjson::dumps_spaced(&answer)), String::new(), rc)
}

/// The contract's envelope for `r` over the store at `home` (gen3 `home.global_dir()`), its keys sorted as gen3's
/// `json.dumps(..., sort_keys=True)` writes them; rc 1 for a refusal.
pub fn answer(home: &Path, r: &Request, actor: &str, now: f64) -> (PyJson, u8) {
    match transact(home, r, actor, now) {
        Ok(answer) => (answer, 0),
        Err(error) => {
            let o = |v: &Option<String>| PyJson::opt(v.as_deref());
            let refusal = PyJson::obj([
                ("contract", s(CONTRACT)),
                ("error", s(&error)),
                ("id", s(&r.id)),
                ("operation", o(&r.operation)),
                ("path", o(&r.entry_path)),
                ("state_root", o(&r.state_root)),
                ("status", s("refused")),
                ("type", o(&r.ctype)),
            ]);
            (refusal, 1)
        }
    }
}

/// gen3 `write.retag`'s guarded path. Ok: the envelope; Err: the refusal's words.
fn transact(home: &Path, r: &Request, actor: &str, now: f64) -> Result<PyJson, String> {
    let ctype = r.ctype.as_deref().unwrap_or("");
    let op = r.operation.as_deref().unwrap_or("");
    let (root, entry_path) = (r.state_root.as_deref().unwrap_or(""), r.entry_path.as_deref().unwrap_or(""));
    let shaped = !op.is_empty() && op.len() <= 128 && op.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b));
    if !(Path::new(root).is_absolute() && Path::new(entry_path).is_absolute() && KEYWORD_TYPES.contains(&ctype) && shaped) {
        return Err("retag/1 requires an explicit state root, entry identity, type and operation".into());
    }
    if realpath(Path::new(root)) != realpath(home) {
        return Err("retag/1 state root binding mismatch".into());
    }
    let (eid, ctype) = write_operand(&r.id, Some(ctype))?;
    let ctype = ctype.unwrap_or_default();
    let project = r.project.as_deref().filter(|p| !p.is_empty());
    let selected = find_typed(home, &eid, project, Some(&[ctype.as_str()][..]), now)
        .filter(|e| realpath(&e.path) == realpath(Path::new(entry_path)))
        .ok_or("retag/1 entry identity mismatch")?;
    let held = Held::take(home, &selected, project)?;
    if held.entry.entry_type != ctype || held.entry.id != selected.id {
        return Err("retag/1 entry identity changed".into());
    }
    let id = held.entry.id.clone();
    let answer = |status: &str| -> Result<PyJson, String> {
        let bytes = fleetd_infra::fs::read_regular(&held.path).map_err(|e| format!("'{id}': {e}"))?;
        Ok(PyJson::obj([
            ("contract", s(CONTRACT)),
            ("digest", s(&sha256_hex(&bytes))),
            ("id", s(&id)),
            ("operation", s(op)),
            ("path", s(&text_of(&realpath(&held.path)))),
            ("state_root", s(&text_of(&realpath(Path::new(root))))),
            ("status", s(status)),
            ("type", s(&ctype)),
        ]))
    };
    let evidence = held.evidence();
    let receipt = evidence.iter().position(|e| kind_is(e, "store.retag", Some(op)));
    let undone = evidence.iter().any(|e| kind_is(e, "store.retag.undo", Some(op)));
    let latest = evidence.iter().rposition(|e| kind_is(e, "store.retag", None));
    let owned = receipt.is_some_and(|i| {
        Some(i) == latest && evidence[i].get("after_state").and_then(PyJson::as_str) == Some(artifact_state(&held.text).as_str())
    });
    let standing = if undone {
        "undone"
    } else if owned {
        "applied"
    } else if receipt.is_some() {
        "changed"
    } else {
        "not_applied"
    };
    if r.inspect {
        return answer(standing);
    }
    let ts = crate::time::iso_utc(now).unwrap_or_default();
    if let Some(undo) = r.undo.as_deref().filter(|u| !u.is_empty()) {
        if undo != op || truthy(&r.add) || truthy(&r.remove) || r.replace.is_some() {
            return Err("retag/1 undo must name only its original operation".into());
        }
        if undone {
            return answer("undone");
        }
        let Some(i) = receipt else {
            return answer("not_applied");
        };
        if !owned {
            return Err("retag/1 entry changed after this operation; undo refused".into());
        }
        let field = |k: &str| evidence[i].get(k).and_then(PyJson::as_str).unwrap_or("").to_string();
        let mut doc = Doc::of(&held.text, &ctype)?;
        doc.keywords(&field("before_keywords"));
        doc.last_updated(&field("before_last_updated"), &held.field("stated_ts"));
        let mut rows = evidence.clone();
        rows.push(PyJson::obj([("kind", s("store.retag.undo")), ("operation", s(op)), ("ts", s(&ts))]));
        doc.evidence(&rows);
        held.publish(&doc.text())?;
        receipts::record(home, actor, "store.retag.undo", &id, op, now);
        return answer("undone");
    }
    let request = PyJson::obj([("add", PyJson::opt(r.add.as_deref())), ("remove", PyJson::opt(r.remove.as_deref())), ("replace", PyJson::opt(r.replace.as_deref()))]);
    if let Some(i) = receipt {
        let same = match evidence[i].get("request") {
            Some(PyJson::Object(pairs)) => pairs.len() == 3 && ["add", "remove", "replace"].iter().all(|k| evidence[i].get("request").and_then(|q| q.get(k)) == request.get(k)),
            _ => false,
        };
        if !same {
            return Err("retag/1 operation already names another request".into());
        }
        return answer(standing);
    }
    let digest = sha256_hex(held.text.as_bytes());
    if r.expect.as_deref() != Some(digest.as_str()) {
        return Err("retag/1 entry changed before the write".into());
    }
    if r.replace.is_some() && (truthy(&r.add) || truthy(&r.remove)) {
        return Err("--set cannot be combined with --add/--remove".into());
    }
    let before = kw_list(&held.keywords());
    let after = after_of(&id, &before, r.add.as_deref(), r.remove.as_deref(), r.replace.as_deref())?;
    if after == before {
        return answer("not_applied");
    }
    let joined = after.join(",");
    let head = vec![("operation", s(op)), ("request", request), ("before_digest", s(&digest))];
    write_update(&held, &joined, Some(receipt_of(&held, head, &joined, &ts)), &ts)?;
    receipts::record(home, actor, "store.retag", &id, &format!("{} -> {} keywords", before.len(), after.len()), now);
    answer("applied")
}

// -- the legacy write ----------------------------------------------------------------------------------------------

/// Refuse empty `--add`/`--remove` CSVs and malformed `route:`/`notice:`/`answer:` declaring cells on legacy writes.
/// `--set` with an empty CSV is left to [`after_of`] so it answers gen3's exact "NO keywords" refusal.
fn validate_legacy_csv(raw: &str, require_non_empty: bool, check_decl: bool) -> Result<(), String> {
    let parsed = kw_list(raw);
    if require_non_empty && parsed.is_empty() {
        return Err(format!("'{raw}' parsed as 0 cells — refusing empty keyword CSV"));
    }
    if check_decl {
        for k in &parsed {
            let low = k.to_ascii_lowercase();
            for prefix in ["route:", "notice:", "answer:"] {
                if let Some(rest) = low.strip_prefix(prefix) {
                    if rest.trim().is_empty() {
                        return Err(format!(
                            "invalid declaring cell '{k}' — '{prefix}' requires a non-empty target"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// `fleet store keywords <id> --add/--remove/--set` (gen3 `_retag_legacy` and writecmd `keywords`' report). An
/// entry already carrying a bound receipt gets one for this write too, under a fresh operation, so an undo of the bound
/// operation can tell the entry moved on.
fn legacy(home: &Path, ns: &ParsedArgs, project: Option<&str>, actor: &str, now: f64) -> (String, String, u8) {
    let refuse = |why: String| (String::new(), format!("fleet store keywords: {why}\n"), 1);
    let (add, remove, replace) = (ns.get("--add"), ns.get("--remove"), ns.get("--set"));
    if replace.is_some() && (add.is_some_and(|a| !a.is_empty()) || remove.is_some_and(|r| !r.is_empty())) {
        return refuse("--set replaces the whole list; do not combine it with --add/--remove".into());
    }
    for (raw, require_non_empty, check_decl) in [
        (replace, false, true),
        (add, true, true),
        (remove, true, false),
    ] {
        if let Some(raw) = raw {
            if let Err(why) = validate_legacy_csv(raw, require_non_empty, check_decl) {
                return refuse(why);
            }
        }
    }
    let eid = ns.at(0);
    let (id, ctype) = match write_operand(eid, ns.get("--type")) {
        Ok(v) => v,
        Err(why) => return refuse(why),
    };
    let types: Vec<&str> = ctype.as_deref().map(|t| vec![t]).unwrap_or_else(|| KEYWORD_TYPES.to_vec());
    let Some(found) = find_typed(home, &id, project, Some(types.as_slice()), now) else {
        if let Some(c) = ctype.as_deref() {
            if let Some(seen) = find_typed(home, &id, project, None, now) {
                return refuse(format!("'{id}' resolves as type {} \u{2014} no {c} entry carries that id", seen.entry_type));
            }
        }
        return refuse(format!("'{id}' not found"));
    };
    let held = match Held::take(home, &found, project) {
        Ok(h) => h,
        Err(why) => return refuse(why),
    };
    let before = kw_list(&held.keywords());
    let after = match after_of(&held.entry.id, &before, add, remove, replace) {
        Ok(a) => a,
        Err(why) => return refuse(why),
    };
    if after != before {
        let ts = crate::time::iso_utc(now).unwrap_or_default();
        let joined = after.join(",");
        let guarded = held.evidence().iter().any(|e| kind_is(e, "store.retag", None));
        let receipt = guarded.then(|| receipt_of(&held, vec![("operation", s(&uuid_hex()))], &joined, &ts));
        if let Err(why) = write_update(&held, &joined, receipt, &ts) {
            return refuse(why);
        }
        receipts::record(home, actor, "store.retag", &held.entry.id, &format!("{} -> {} keywords", before.len(), after.len()), now);
    }
    let was: Vec<String> = before.iter().map(|k| k.to_lowercase()).collect();
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let mut out = format!("fleet store: '{}' [{}] now carries {} keyword{}\n", held.entry.id, held.entry.entry_type, after.len(), plural(after.len()));
    for (flag, raw) in [("--set", replace), ("--add", add), ("--remove", remove)] {
        let cells = kw_list(raw.unwrap_or(""));
        if cells.is_empty() {
            continue;
        }
        let _ = writeln!(out, "  {flag} parsed as {} cell{}:", cells.len(), plural(cells.len()));
        for k in cells {
            let had = was.contains(&k.to_lowercase());
            let mark = match flag {
                "--add" => if had { "=" } else { "+" },
                "--remove" => if had { "-" } else { "?" },
                _ => "|",
            };
            let _ = writeln!(out, "    {mark} {k}");
        }
    }
    let _ = writeln!(out, "  entry now holds {} cell{}:", after.len(), plural(after.len()));
    for k in &after {
        let _ = writeln!(out, "    | {k}");
    }
    let _ = writeln!(out, "{RETEST}");
    (out, String::new(), 0)
}
