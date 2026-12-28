//! The fold: one transcript read line by line into what the answer says about it.
//!
//! A line that does not parse is a line skipped, never a refusal; a fold resumes where it stopped while the
//! file only grew.
//!

use super::*;

#[derive(Clone, Copy)]
pub(super) struct Req {
    pub at: Option<f64>,
    pub ctx: i64,
    pub cr: i64,
    pub cw: i64,
    pub inp: i64,
    pub out: i64,
}

pub(super) struct Comp {
    pub at: Option<f64>,
    pub pre: i64,
    pub post: i64,
    pub trig: String,
    /// `len(reqs)` when the compaction was read: the index of the first request after it.
    pub k: usize,
}

pub(super) struct Part {
    pub kind: &'static str,
    pub name: String,
    pub chars: i64,
    pub cjk: i64,
}

#[derive(Clone, Copy)]
pub(super) struct First {
    pub at: Option<f64>,
    pub ctx: i64,
    pub cr: i64,
    pub cw: i64,
    pub inp: i64,
}

#[derive(Default)]
pub(super) struct After {
    pub boundary: Option<usize>,
    pub first: Option<First>,
    pub first_index: Option<usize>,
    pub parts: Vec<Part>,
    pub sealed: bool,
}

pub(super) struct Ups {
    pub ts: JsonValue,
    pub text: String,
    pub command: String,
}

/// One transcript's fold, keyed by the workspace's one file stamp.
pub(super) struct Fold {
    pub key: FileStamp,
    pub offset: u64,
    pub lines: u64,
    /// Message ids seen, oldest first, at most [`IDS_KEEP`], with the request each one is.
    pub ids: VecDeque<String>,
    pub id_at: HashMap<String, usize>,
    pub reqs: Vec<Req>,
    pub comp: Vec<Comp>,
    pub after: After,
    pub ups: VecDeque<Ups>,
    pub cwd: Option<String>,
    pub summaries: Vec<i64>,
}

impl Fold {
    pub(super) fn new(key: FileStamp) -> Self {
        Fold {
            key,
            offset: 0,
            lines: 0,
            ids: VecDeque::new(),
            id_at: HashMap::new(),
            reqs: Vec::new(),
            comp: Vec::new(),
            after: After::default(),
            ups: VecDeque::new(),
            cwd: None,
            summaries: Vec::new(),
        }
    }

    /// `_part`: a floor part's text added to its (kind, name) row, unless the floor is sealed.
    fn part(&mut self, kind: &'static str, name: String, text: Option<&JsonValue>) {
        let Some(text) = str_of(text) else { return };
        self.part_text(kind, name, &text);
    }

    fn part_text(&mut self, kind: &'static str, name: String, text: &str) {
        if self.after.sealed {
            return;
        }
        let (chars, wide) = (text.chars().count() as i64, cjk(text));
        match self.after.parts.iter_mut().find(|p| p.kind == kind && p.name == name) {
            Some(p) => {
                p.chars += chars;
                p.cjk += wide;
            }
            None => self.after.parts.push(Part { kind, name, chars, cjk: wide }),
        }
    }
}

/// The line's record, parsed once on first need; nothing where the line is no JSON object.
struct Line<'a> {
    bytes: &'a [u8],
    rec: Option<Option<JsonMap<String, JsonValue>>>,
}

impl<'a> Line<'a> {
    fn rec(&mut self) -> Option<&JsonMap<String, JsonValue>> {
        if self.rec.is_none() {
            let text = std::str::from_utf8(self.bytes).ok()?;
            let doc: JsonValue = serde_json::from_str(text.trim_end_matches(['\n', '\r'])).ok()?;
            self.rec = Some(doc.as_object().cloned());
        }
        self.rec.as_ref().and_then(|r| r.as_ref())
    }
}

/// `_consume`: fold one complete transcript line.
pub(super) fn consume(f: &mut Fold, bytes: &[u8], home: &str) {
    let head = &bytes[..bytes.len().min(ATTACH_LOOK)];
    let mut line = Line { bytes, rec: None };
    if has(head, b"\"compact_boundary\"") {
        let Some(rec) = line.rec() else { return };
        if is_str(get(rec, "type"), "system") && is_str(get(rec, "subtype"), "compact_boundary") && !truthy(get(rec, "isSidechain"))
        {
            let meta = obj_of(get(rec, "compactMetadata"));
            let pre = int_of(meta.and_then(|m| m.get("preTokens")));
            let post = int_of(meta.and_then(|m| m.get("postTokens")));
            let trig = str_or(meta.and_then(|m| m.get("trigger")), "auto");
            let at = stamp(get(rec, "timestamp"));
            f.comp.push(Comp { at, pre, post, trig, k: f.reqs.len() });
            f.after = After { boundary: Some(f.comp.len() - 1), ..After::default() };
            return;
        }
    }
    if has(head, b"\"api-request-shape\"") {
        let Some(rec) = line.rec() else { return };
        if is_str(get(rec, "type"), "api-request-shape") && !truthy(get(rec, "isSidechain")) {
            f.after.sealed = true;
            return;
        }
    }
    if has(head, b"\"attachment\"") && (has(head, b"UserPromptSubmit") || !f.after.sealed) {
        let Some(rec) = line.rec() else { return };
        if is_str(get(rec, "type"), "attachment") && !truthy(get(rec, "isSidechain")) {
            attachment(f, rec, home);
        }
        return;
    }
    if !f.after.sealed && has(bytes, b"\"isCompactSummary\"") {
        let Some(rec) = line.rec() else { return };
        if get(rec, "isCompactSummary").and_then(JsonValue::as_bool).unwrap_or(false) && !truthy(get(rec, "isSidechain")) {
            let content = obj_of(get(rec, "message")).and_then(|m| m.get("content"));
            let text = match content {
                Some(JsonValue::String(s)) => s.clone(),
                other => serde_json::to_string(other.unwrap_or(&JsonValue::Null)).unwrap_or_default(),
            };
            f.part_text("summary", "compaction summary".to_owned(), &text);
            if f.after.boundary.is_some() {
                f.summaries.push(text.chars().count() as i64);
            }
            return;
        }
    }
    if !has(bytes, b"\"usage\"") || !has(bytes, b"\"role\":\"assistant\"") {
        return;
    }
    let Some(rec) = line.rec() else { return };
    if !is_str(get(rec, "type"), "assistant") || truthy(get(rec, "isSidechain")) {
        return;
    }
    let Some(msg) = obj_of(get(rec, "message")) else { return };
    let Some(usage) = msg.get("usage").filter(|u| u.is_object()) else { return };
    if let Some(cwd) = str_of(get(rec, "cwd")) {
        f.cwd = Some(cwd);
    }
    let cr = int_of(usage.get("cache_read_input_tokens"));
    let cw = int_of(usage.get("cache_creation_input_tokens"));
    let inp = int_of(usage.get("input_tokens"));
    let out = int_of(usage.get("output_tokens"));
    let ctx = inp + cr + cw;
    let row = Req { at: stamp(get(rec, "timestamp")), ctx, cr, cw, inp, out };
    let mid = match get(msg, "id") {
        m if !truthy(m) => None,
        Some(JsonValue::String(s)) => Some(s.clone()),
        _ => None,
    };
    let at = match mid.as_ref().and_then(|m| f.id_at.get(m)) {
        Some(&at) => {
            f.reqs[at] = row;
            at
        }
        None => {
            let at = f.reqs.len();
            if let Some(m) = mid {
                f.id_at.insert(m.clone(), at);
                f.ids.push_back(m);
                if f.ids.len() > IDS_KEEP {
                    if let Some(old) = f.ids.pop_front() {
                        f.id_at.remove(&old);
                    }
                }
            }
            f.reqs.push(row);
            at
        }
    };
    let after = &mut f.after;
    if after.first.is_none() && row.ctx > 0 {
        after.first_index = Some(at);
        after.sealed = true;
    }
    if after.first_index == Some(at) {
        after.first = Some(First { at: row.at, ctx: row.ctx, cr, cw, inp });
    }
}

/// `_attachment`: what an attachment record adds to the floor's parts, or the hook text a turn was told.
fn attachment(f: &mut Fold, rec: &JsonMap<String, JsonValue>, home: &str) {
    let Some(a) = get(rec, "attachment").filter(|a| a.is_object()) else { return };
    let ty = a.get("type");
    let event = a.get("hookEvent");
    if is_str(event, "UserPromptSubmit") && (is_str(ty, "hook_success") || is_str(ty, "hook_additional_context")) {
        let mut text = match a.get("content") {
            Some(JsonValue::Array(items)) => Some(join("\n", &texts(items.iter()))),
            Some(JsonValue::String(s)) => Some(s.clone()),
            _ => None,
        };
        if text.as_ref().is_none_or(|t| t.is_empty()) {
            text = Some(str_or(a.get("stdout"), ""));
        }
        let text = text.unwrap_or_default();
        if !text.is_empty() {
            let command = str_or(a.get("command"), "");
            f.ups.push_back(Ups { ts: get(rec, "timestamp").cloned().unwrap_or(JsonValue::Null), text, command });
            while f.ups.len() > TEXT_KEEP {
                f.ups.pop_front();
            }
        }
        return;
    }
    if f.after.sealed {
        return;
    }
    let joined = |key: &str, sep: &str| join(sep, &texts(py_iter(a.get(key)).iter()));
    if is_str(ty, "instructions") {
        for file in py_iter(a.get("files")) {
            if file.is_object() {
                let path = tilde(file.get("path"), home);
                let kind = if path.ends_with("/memory/MEMORY.md") { "memory" } else { "claude_md" };
                f.part(kind, path, file.get("content"));
            }
        }
    } else if is_str(ty, "invoked_skills") {
        for skill in py_iter(a.get("skills")) {
            if skill.is_object() {
                let name = str_or(skill.get("name"), "?");
                f.part("skill", name, skill.get("content"));
            }
        }
    } else if is_str(ty, "deferred_tools_delta") {
        let text = joined("addedLines", "\n");
        f.part_text("listing", "deferred tool names".to_owned(), &text);
    } else if is_str(ty, "agent_listing_delta") {
        let text = joined("addedLines", "\n");
        f.part_text("listing", "agent listing".to_owned(), &text);
    } else if is_str(ty, "mcp_instructions_delta") {
        let text = joined("addedBlocks", "\n\n");
        f.part_text("listing", "MCP server instructions".to_owned(), &text);
    } else if is_str(ty, "skill_listing") {
        let text = str_or(a.get("content"), "");
        f.part_text("listing", "skill listing".to_owned(), &text);
    } else if is_str(ty, "hook_additional_context") && is_str(event, "SessionStart") {
        let text = match a.get("content") {
            Some(JsonValue::Array(items)) => join("\n", &texts(items.iter())),
            other => str_or(other, ""),
        };
        f.part_text("hook", "SessionStart hook text".to_owned(), &text);
    } else if RESTORED.iter().any(|r| is_str(ty, r)) {
        let text = serde_json::to_string(a).unwrap_or_default();
        f.part_text("restored", "restored files, tasks and environment".to_owned(), &text);
    }
}

/// `_tilde(path)`: a path under the home spelled from `~`.
fn tilde(path: Option<&JsonValue>, home: &str) -> String {
    let path = str_or(path, "");
    let prefix = format!("{home}/");
    if path.starts_with(&prefix) { format!("~{}", &path[home.len()..]) } else { path }
}

/// `os.path.expanduser("~")` from `$HOME`, or the root where it is unset.
pub(super) fn user_home() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let home = home.trim_end_matches('/');
    if home.is_empty() { "/".to_owned() } else { home.to_owned() }
}

/// The fold of `path`, resumed when the file only grew; a shrink, a new file, or a same-size rewrite starts over.
pub(super) fn fold_read(slot: &Slot, path: &Path, home: &str) -> Result<(), std::io::Error> {
    let mut held = relock(&slot.fold);
    let meta = fs::metadata(path)?;
    let key = FileStamp::from_meta(&meta);
    let mut fold = held.take();
    let packed = transcript::partly_packed(path);
    let other = |f: &Fold| if packed { f.key != key } else { (f.key.ino, f.key.dev) != (key.ino, key.dev) || key.len < f.offset };
    if fold.as_ref().is_some_and(other) {
        fold = None;
    }
    if let Some(f) = fold.as_ref() {
        if f.key.len == key.len && f.key.mtime == key.mtime && f.key.mtime_nsec == key.mtime_nsec {
            *held = fold;
            return Ok(());
        }
        if f.key.len == key.len && (f.key.mtime != key.mtime || f.key.mtime_nsec != key.mtime_nsec) {
            fold = None;
        }
    }
    let mut fold = fold.unwrap_or_else(|| Fold::new(key));
    *relock(&slot.reading) = Some((fold.offset, key.len));
    let done = (|| -> Result<(), std::io::Error> {
        if meta.is_dir() {
            return Err(std::io::Error::other("a transcript is not a directory"));
        }
        // The fold opens a packed transcript through the one reader that unpacks it.
        let mut file = if transcript::partly_packed(path) { transcript::open(path)? } else { File::open(path)? };
        let end = if packed { file.metadata()?.len() } else { key.len };
        file.seek(SeekFrom::Start(fold.offset))?;
        let mut reader = BufReader::with_capacity(1 << 20, file);
        let (mut pos, mut buf) = (fold.offset, Vec::new());
        let mut advised_to = pos;
        const ADVISE_STRIDE: u64 = 16 << 20;
        while pos < end {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 || buf.last() != Some(&b'\n') {
                break;
            }
            pos += n as u64;
            fold.lines += 1;
            if fold.lines & 4095 == 0 {
                *relock(&slot.reading) = Some((pos, end));
            }
            if end >= fleetd_infra::fs::COLD_FADVISE_BYTES && pos.saturating_sub(advised_to) >= ADVISE_STRIDE {
                fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), advised_to, pos - advised_to);
                advised_to = pos;
            }
            consume(&mut fold, &buf, home);
        }
        if end >= fleetd_infra::fs::COLD_FADVISE_BYTES && pos > advised_to {
            fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), advised_to, pos - advised_to);
        }
        drop(reader);
        fold.offset = pos;
        Ok(())
    })();
    *relock(&slot.reading) = None;
    done?;
    fold.key = key;
    *held = Some(fold);
    Ok(())
}