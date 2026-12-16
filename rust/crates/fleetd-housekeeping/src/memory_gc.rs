//! Gen5 port of Gen3 `fleetd/memorygc.py` and `cli_memory.rs`:
//! `fleet memory gc [--dir D] [--json]` — strictly report-only repo memory sweep.
//!
//! Scans physical `<home>/projects/<slug>/memory` directories without following
//! symlinks (`O_DIRECTORY | O_NOFOLLOW`), reads single-link regular `*.md` files
//! (`O_NOFOLLOW | O_NONBLOCK`, `nlink == 1`), parses `---` frontmatter with
//! `metadata:` fallback, classifies `expired`/`kept`/`promote`/`legacy_files`/
//! `far`/`no_check`/`duplicates`, and computes `index_changed` without writing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::text::repr as py_repr;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::settings::Settings;
use crate::CommandOutput;

const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_arch = "aarch64")]
const O_DIRECTORY: i32 = 0o40000;
#[cfg(not(target_arch = "aarch64"))]
const O_DIRECTORY: i32 = 0o200000;
#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(not(target_arch = "aarch64"))]
const O_NOFOLLOW: i32 = 0o400000;

pub const INDEX: &str = "MEMORY.md";
pub const TYPE: &str = "circumstance";
pub const NEST_PARENT: &str = "metadata";
pub const APPLY_REFUSAL: &str =
    "memory gc is report-only; archive and index writes are unavailable";
pub const USAGE: &str = concat!(
    "usage: fleet memory gc [--dir D] [--json]   (report expired circumstances and index debt; never writes; D defaults to this repo's memory folder; `fleet gc --step memory-gc` sweeps every configured home)\n",
    "       fleet memory check [--dir D] [--json]   (report unverified circumstances without running stored checks; D defaults to this repo's memory folder)",
);
pub const CHECK_HEADER: &str = "> At start and after a fold, run `fleet memory check` to list unverified circumstances. It does not run stored checks; verify facts independently before relying on them.";
const OLD_CHECK_HEADER: &str = "> At start and after a fold, run `fleet memory check`: it runs each circumstance's check below in your checkout. Trust a line only while its check holds; re-prove and renew a stale one, never re-derive it.";

/// gen3 `memorygc.CHECK_VERB`: the verb the release script serves (routes.json scripts).
pub const CHECK_VERB: &str = "fleet memory check";

/// gen3 `memorygc._COMMON`: stop words excluded from duplicate word sets, length-dispatched.
fn is_common_word(w: &str) -> bool {
    match w.len() {
        3 => matches!(
            w,
            "the" | "and" | "for" | "not" | "are" | "was" | "its" | "but" | "one"
        ),
        4 => matches!(
            w,
            "that" | "this" | "with" | "from" | "when" | "seat" | "type" | "name" | "true"
        ),
        5 => matches!(w, "every" | "seats" | "owner" | "until" | "check"),
        6 => w == "memory",
        7 => w == "written",
        8 => w == "metadata",
        9 => w == "node_type",
        11 => w == "description",
        12 => w == "circumstance",
        _ => false,
    }
}

/// Settings for `fleet memory gc`, defaulting to Gen3 catalog values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryGcSettings {
    pub max_ttl_h: f64,
    pub promote_after_renewals: i64,
    pub refused_types: Vec<String>,
    pub claude_homes: Vec<String>,
    pub fleet_home_path: String,
    pub cadence_s: f64,
    pub duplicate_similarity: f64,
    #[serde(default = "default_index_names")]
    pub index_names: Vec<String>,
}

fn default_index_names() -> Vec<String> {
    vec!["*_index.md".to_string()]
}

impl Default for MemoryGcSettings {
    fn default() -> Self {
        Self::from_settings(&Settings::default())
    }
}

impl MemoryGcSettings {
    /// gen3 fleetd/memorygc.py's `setting` reads: memory.* (catalog gc.json) and accounts.fleet_home_path (autoswitch.json).
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            max_ttl_h: s.number("memory.max_ttl_h"),
            promote_after_renewals: s.int("memory.promote_after_renewals"),
            refused_types: s.words("memory.refused_types"),
            claude_homes: s.words("memory.gc.claude_homes"),
            fleet_home_path: s.text("accounts.fleet_home_path"),
            cadence_s: s.number("memory.gc.cadence_s"),
            duplicate_similarity: s.number("memory.gc.duplicate_similarity"),
            index_names: s.words("memory.index_names"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExpiredItem {
    pub file: String,
    pub until: String,
    pub by: String,
    pub about: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FolderPlan {
    pub dir: String,
    pub refused: Option<String>,
    pub expired: Vec<ExpiredItem>,
    pub kept: Vec<String>,
    pub soonest: Option<f64>,
    pub legacy_files: Vec<(String, String)>,
    pub legacy_lines: Vec<String>,
    pub promote: Vec<(String, String)>,
    pub far: Vec<(String, String)>,
    pub no_check: Vec<String>,
    pub duplicates: Vec<(String, String, f64)>,
    pub index_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunReport {
    pub acts: Vec<Value>,
    pub would: Vec<Vec<String>>,
    pub lines: Vec<String>,
    pub errors: usize,
    pub plans: Vec<FolderPlan>,
    pub due: f64,
}

/// Harness slug for a project path: every character except ASCII alphanumeric becomes `-`.
pub fn slug(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn expand_user(raw: &str, home_override: Option<&str>) -> String {
    expand_path(raw, home_override.map(Path::new))
        .to_string_lossy()
        .into_owned()
}

fn normalize_abs(path: &str) -> String {
    let mut stack: Vec<String> = Vec::new();
    for comp in Path::new(path).components() {
        match comp {
            Component::RootDir => stack.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(s) => stack.push(s.to_string_lossy().into_owned()),
            Component::Prefix(_) => {}
        }
    }
    format!("/{}", stack.join("/"))
}

fn path_split(path: &str) -> (&str, &str) {
    let at = path.rfind('/').map_or(0, |i| i + 1);
    let (head, tail) = (&path[..at], &path[at..]);
    let trimmed = head.trim_end_matches('/');
    (if trimmed.is_empty() { head } else { trimmed }, tail)
}

/// Open each component of `path` from `/` using `O_DIRECTORY | O_NOFOLLOW` so no symlink is traversed.
fn verify_no_symlink_dir(path: &Path) -> io::Result<()> {
    let s = path.to_string_lossy();
    if !s.starts_with('/') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "relative path"));
    }
    let mut prefix = String::new();
    for part in s.split('/').filter(|p| !p.is_empty()) {
        prefix.push('/');
        prefix.push_str(part);
        OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(&prefix)?;
    }
    Ok(())
}

/// Read one single-link regular file inside an already-verified directory using `O_NOFOLLOW | O_NONBLOCK`.
fn read_single_link_file(dir: &Path, name: &str) -> io::Result<String> {
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(&path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(io::Error::other("not a single-link regular memory file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Build `{alias -> canonical, canonical -> canonical}` for configured Claude homes.
pub fn home_roots(
    settings: &MemoryGcSettings,
    fleet_home: Option<&str>,
    caller_home: Option<&str>,
    env_home: Option<&str>,
) -> HashMap<String, String> {
    let mut homes: Vec<String> = settings.claude_homes.clone();
    if !settings.fleet_home_path.is_empty() {
        homes.push(settings.fleet_home_path.clone());
    }
    if let Some(ch) = caller_home {
        if !ch.is_empty() {
            homes.push(ch.to_string());
        }
    }
    let mut roots = HashMap::new();
    for mut value in homes {
        if value.is_empty() {
            continue;
        }
        if value.contains("{fleet}") {
            let Some(fh) = fleet_home else {
                continue;
            };
            value = value.replace("{fleet}", fh);
        }
        let expanded = expand_user(&value, env_home);
        if !expanded.starts_with('/') {
            continue;
        }
        let alias = normalize_abs(&expanded);
        let canonical = fs::canonicalize(&alias)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| alias.clone());
        roots.insert(alias, canonical.clone());
        roots.insert(canonical.clone(), canonical);
    }
    roots
}

fn projects_home(canonical: &str, roots: &HashMap<String, String>) -> String {
    let linked = Path::new(canonical).join("projects");
    let is_link = fs::symlink_metadata(&linked)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if !is_link {
        return canonical.to_string();
    }
    let Ok(target) = fs::canonicalize(&linked) else {
        return canonical.to_string();
    };
    let unique: BTreeSet<&String> = roots.values().collect();
    for home in unique {
        if home != canonical {
            let hp = Path::new(home).join("projects");
            let hp_link = fs::symlink_metadata(&hp)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if !hp_link && target == hp {
                return home.clone();
            }
        }
    }
    canonical.to_string()
}

fn scope_folder(
    folder: &str,
    roots: &HashMap<String, String>,
    env_home: Option<&str>,
) -> Result<(String, String), String> {
    if folder.is_empty() {
        return Err("no folder named".to_string());
    }
    let expanded = expand_user(folder, env_home);
    let abs = if expanded.starts_with('/') {
        normalize_abs(&expanded)
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_abs(&cwd.join(&expanded).to_string_lossy())
    } else {
        expanded
    };
    let (project_dir, leaf) = path_split(&abs);
    let (projects, slug_name) = path_split(project_dir);
    let (home, component) = path_split(projects);
    match roots.get(home) {
        Some(root) if leaf == "memory" && component == "projects" && !slug_name.is_empty() => {
            Ok((projects_home(root, roots), slug_name.to_string()))
        }
        _ => Err(format!(
            "{abs} is not a repo memory folder under a configured Claude home"
        )),
    }
}

/// Find the nearest enclosing directory's physical memory folder under `claude_home`.
pub fn here(cwd: &str, claude_home: &str, roots: Option<&HashMap<String, String>>) -> Option<String> {
    let expanded = expand_user(claude_home, None);
    let canonical = fs::canonicalize(&expanded)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(expanded);
    let root = match roots {
        Some(r) => projects_home(&canonical, r),
        None => canonical,
    };
    let mut cur = PathBuf::from(normalize_abs(cwd));
    loop {
        let key = slug(&cur.to_string_lossy());
        let mem = Path::new(&root).join("projects").join(&key).join("memory");
        if verify_no_symlink_dir(&mem).is_ok() {
            return Some(mem.to_string_lossy().into_owned());
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Exact port of `memorygc.py` `caller_folder(cwd, environ, setting, fleet_home)`.
pub fn caller_folder(
    cwd: Option<&str>,
    environ: Option<&BTreeMap<String, String>>,
    settings: &MemoryGcSettings,
    fleet_home: Option<&str>,
) -> Result<(String, HashMap<String, String>), String> {
    let Some(env) = environ else {
        return Err(
            "the caller's environment is unreadable, so its Claude home is unknown".to_string(),
        );
    };
    let Some(cwd_str) = cwd.filter(|c| c.starts_with('/')) else {
        return Err("the caller's working directory is unknown".to_string());
    };
    let env_home = env.get("HOME").map(String::as_str);
    let claude_home = env
        .get("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| {
            env_home
                .filter(|h| h.starts_with('/'))
                .map(|h| format!("{}/.claude", h.trim_end_matches('/')))
        });
    let Some(claude_home) = claude_home else {
        return Err(
            "the caller has neither CLAUDE_CONFIG_DIR nor HOME, so its Claude home is unknown"
                .to_string(),
        );
    };
    let roots = home_roots(settings, fleet_home, Some(&claude_home), env_home);
    let Some(folder) = here(cwd_str, &claude_home, Some(&roots)) else {
        return Err(format!(
            "no repo memory folder for {cwd_str} under {claude_home}/projects"
        ));
    };
    Ok((folder, roots))
}

// ---------------------------------------------------------------------------
// Frontmatter parsing (exact port of memorygc.py split / _value / parse_when)
// ---------------------------------------------------------------------------

fn value_of(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() || text.starts_with('#') {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let quote = chars[0];
    if quote == '\'' || quote == '"' {
        let mut i = 1;
        while i < chars.len() {
            let ch = chars[i];
            if quote == '"' && ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == quote {
                if quote == '\'' && i + 1 < chars.len() && chars[i + 1] == '\'' {
                    i += 2;
                    continue;
                }
                let tail: String = chars[i + 1..].iter().collect();
                let tail = tail.trim();
                if tail.is_empty() || tail.starts_with('#') {
                    return chars[1..i].iter().collect();
                }
                break;
            }
            i += 1;
        }
        return text.trim_matches(quote).to_string();
    }
    let bytes = text.as_bytes();
    let mut cut = text.len();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' || bytes[i] == b'\t' {
            let mut j = i;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'#' {
                cut = i;
                break;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    text[..cut].trim_end().to_string()
}

fn key_at(line: &str, at: usize) -> Option<(&str, &str)> {
    let body = &line[at..];
    let first = body.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let end = body
        .char_indices()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .map_or(body.len(), |(i, _)| i);
    let key = &body[..end];
    let after = body[end..].trim_start_matches([' ', '\t']);
    let value = after
        .strip_prefix(':')?
        .trim_start_matches([' ', '\t'])
        .trim_end_matches([' ', '\t']);
    Some((key, value))
}

fn nested_key(line: &str) -> Option<(&str, &str)> {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    if indent == 0 {
        return None;
    }
    key_at(line, indent)
}

/// Split a leading `---` frontmatter block into `(head, body)` slices without allocating.
/// `head` holds the lines between opening and closing `---` (empty when there are none).
fn frontmatter_head_and_body(text: &str) -> Option<(&str, &str)> {
    let nl0 = text.find('\n')?;
    if text[..nl0].trim() != "---" {
        return None;
    }
    let head_start = nl0 + 1;
    let mut pos = head_start;
    loop {
        let (line, line_end, next_pos) = match text[pos..].find('\n') {
            Some(rel) => (&text[pos..pos + rel], pos + rel, pos + rel + 1),
            None => (&text[pos..], text.len(), text.len()),
        };
        if line.trim() == "---" {
            let head = if pos == head_start { "" } else { &text[head_start..pos - 1] };
            return Some((head, &text[next_pos..]));
        }
        if line_end == text.len() {
            return None;
        }
        pos = next_pos;
    }
}

/// Split `---` frontmatter block (with `metadata:` nested fallback) and body.
pub fn split_frontmatter(text: &str) -> (Option<HashMap<String, String>>, String) {
    let Some((head, body)) = frontmatter_head_and_body(text) else {
        return (None, text.to_string());
    };
    let mut fields: HashMap<String, String> = HashMap::new();
    let mut nested: Vec<(String, String)> = Vec::new();
    let mut parent: Option<String> = None;
    if !head.is_empty() {
        for line in head.split('\n') {
            if let Some((key, value)) = key_at(line, 0) {
                let key = key.to_lowercase();
                parent = Some(key.clone());
                if fields.get(&key).is_none_or(String::is_empty) {
                    fields.insert(key, value_of(value));
                }
                continue;
            }
            if let Some((key, value)) =
                nested_key(line).filter(|_| parent.as_deref() == Some(NEST_PARENT))
            {
                let key = key.to_lowercase();
                match nested.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, held)) if held.is_empty() => *held = value_of(value),
                    Some(_) => {}
                    None => nested.push((key, value_of(value))),
                }
            }
        }
    }
    for (key, value) in nested {
        if fields.get(&key).is_none_or(String::is_empty) {
            fields.insert(key, value);
        }
    }
    (Some(fields), body.to_string())
}

/// Parse UTC timestamp in `memorygc.py`'s formats via `fleetd_infra::time::UtcTimestamp`.
pub fn parse_when(text: &str) -> Option<f64> {
    let raw = value_of(text);
    if raw.is_empty() {
        return None;
    }
    if let Some(ts) = UtcTimestamp::parse_iso_utc(&raw) {
        return Some(ts.as_unix_f64());
    }
    // Handle `%Y-%m-%dT%HZ` (hour-only UTC) which `memorygc.py` also accepts.
    if let Some(stem) = raw.strip_suffix('Z').or_else(|| raw.strip_suffix('z')) {
        if let Some((date, hour)) = stem.split_once('T') {
            if hour.len() == 2 && hour.bytes().all(|b| b.is_ascii_digit()) {
                let expanded = format!("{date}T{hour}:00:00Z");
                if let Some(ts) = UtcTimestamp::parse_iso_utc(&expanded) {
                    return Some(ts.as_unix_f64());
                }
            }
        }
    }
    None
}

fn index_line(name: &str, fields: &HashMap<String, String>) -> String {
    let until = fields.get("until").and_then(|u| parse_when(u));
    let when = match until {
        Some(ep) => UtcTimestamp::from_unix_parts(ep.trunc() as i64, 0)
            .map(|ts| {
                let s = ts.format_utc_seconds(); // YYYY-MM-DDTHH:MM:SSZ
                format!("{} {}Z", &s[5..10], &s[11..13])
            })
            .unwrap_or_else(|| "?".to_string()),
        None => "?".to_string(),
    };
    let by = fields
        .get("by")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("unknown");
    let stem = name.strip_suffix(".md").unwrap_or(name);
    let title = fields
        .get("name")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or(stem);
    let desc = fields.get("description").map(String::as_str).unwrap_or("");
    if desc.is_empty() {
        format!("- [until {when}, by {by}] [{title}]({name})")
    } else {
        format!("- [until {when}, by {by}] [{title}]({name}) \u{2014} {desc}")
    }
}

fn eq_lower_ascii(s: &str, target: &str) -> bool {
    if s.is_ascii() {
        s.eq_ignore_ascii_case(target)
    } else {
        s.to_lowercase() == target
    }
}

fn scan_lower_bytes(lower: &str, visit: &mut impl FnMut(&str)) {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_lowercase() || b.is_ascii_digit()) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() {
            let c = bytes[j];
            if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-') {
                break;
            }
            j += 1;
        }
        let w = &lower[i..j];
        if j - i >= 3 && !is_common_word(w) {
            visit(w);
        }
        i = j;
    }
}

fn visit_segment(seg: &str, visit: &mut impl FnMut(&str)) {
    if !seg.is_ascii() {
        let lower = seg.to_lowercase();
        scan_lower_bytes(&lower, visit);
        return;
    }
    let bytes = seg.as_bytes();
    let mut stack = [0u8; 64];
    let mut heap = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !b.is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let mut upper = b.is_ascii_uppercase();
        let mut j = i + 1;
        while j < bytes.len() {
            let c = bytes[j];
            if !(c.is_ascii_alphanumeric() || c == b'_' || c == b'-') {
                break;
            }
            upper |= c.is_ascii_uppercase();
            j += 1;
        }
        let len = j - i;
        if len >= 3 {
            let word: &str = if !upper {
                &seg[i..j]
            } else if len <= stack.len() {
                for (dst, &src) in stack[..len].iter_mut().zip(&bytes[i..j]) {
                    *dst = src.to_ascii_lowercase();
                }
                std::str::from_utf8(&stack[..len]).expect("ASCII slice is valid UTF-8")
            } else {
                heap.clear();
                heap.push_str(&seg[i..j]);
                heap.make_ascii_lowercase();
                &heap
            };
            if !is_common_word(word) {
                visit(word);
            }
        }
        i = j;
    }
}

/// Stream gen3 `memorygc._words(text)`: the telling words of name, description and body, lowercased,
/// common words dropped, without allocating a `HashSet<String>` or copying the body.
/// May visit the same word more than once; callers deduplicate as needed.
pub fn visit_telling_words(text: &str, mut visit: impl FnMut(&str)) {
    let set_if_empty = |slot: &mut Option<String>, val: &str| {
        if slot.as_deref().is_none_or(str::is_empty) {
            *slot = Some(value_of(val));
        }
    };
    let (name, desc, body) = match frontmatter_head_and_body(text) {
        None => (None, None, text),
        Some((head, body)) => {
            let (mut name, mut desc, mut nested_name, mut nested_desc) = (None, None, None, None);
            let mut in_metadata = false;
            for line in head.split('\n').filter(|_| !head.is_empty()) {
                if let Some((key, value)) = key_at(line, 0) {
                    in_metadata = eq_lower_ascii(key, NEST_PARENT);
                    if eq_lower_ascii(key, "name") {
                        set_if_empty(&mut name, value);
                    } else if eq_lower_ascii(key, "description") {
                        set_if_empty(&mut desc, value);
                    }
                } else if let Some((key, value)) = nested_key(line).filter(|_| in_metadata) {
                    if eq_lower_ascii(key, "name") {
                        set_if_empty(&mut nested_name, value);
                    } else if eq_lower_ascii(key, "description") {
                        set_if_empty(&mut nested_desc, value);
                    }
                }
            }
            (
                name.filter(|s| !s.is_empty()).or(nested_name),
                desc.filter(|s| !s.is_empty()).or(nested_desc),
                body,
            )
        }
    };
    if let Some(name) = &name {
        visit_segment(name, &mut visit);
    }
    if let Some(desc) = &desc {
        visit_segment(desc, &mut visit);
    }
    visit_segment(body, &mut visit);
}

/// gen3 `memorygc._words(text)`: the telling words of name, description and body, lowercased, common words dropped
/// (also the memory-stamp hook's duplicate score, fleetd-hooks facts/memory.rs).
pub fn telling_words(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    visit_telling_words(text, |w| {
        if !out.contains(w) {
            out.insert(w.to_string());
        }
    });
    out
}

pub fn find_duplicates(
    files: &BTreeMap<String, String>,
    bar: f64,
) -> Vec<(String, String, f64)> {
    let names: Vec<&String> = files.keys().collect();
    let word_sets: Vec<HashSet<String>> = names
        .iter()
        .map(|n| telling_words(&files[*n]))
        .collect();
    let mut out = Vec::new();
    for i in 0..names.len() {
        let wa = &word_sets[i];
        let la = wa.len();
        if la == 0 {
            continue;
        }
        for j in (i + 1)..names.len() {
            let wb = &word_sets[j];
            let lb = wb.len();
            if lb == 0 {
                continue;
            }
            if (la.min(lb) as f64) < bar * (la.max(lb) as f64) - 1e-9 {
                continue;
            }
            let common = wa.intersection(wb).count();
            let score = common as f64 / (la + lb - common) as f64;
            if score >= bar {
                let rounded = (score * 100.0).round() / 100.0;
                out.push((names[i].clone(), names[j].clone(), rounded));
            }
        }
    }
    out
}

/// Extract referenced `*.md` filename from a standalone MEMORY.md index row.
fn parse_index_entry_filename(line: &str) -> Option<String> {
    let rest = line.strip_prefix('-')?;
    let mut rest = rest.trim_start_matches([' ', '\t']);
    if rest.len() == line.len() - 1 {
        return None;
    }
    // Optional `[until MM-DD HHZ, by ...]`
    if let Some(after_until) = rest.strip_prefix("[until ") {
        let close = after_until.find(']')?;
        let inner = &after_until[..close];
        if !inner.contains(", by ") {
            return None;
        }
        rest = after_until[close + 1..].trim_start_matches([' ', '\t']);
    }
    // `[title](file.md)`
    let after_open = rest.strip_prefix('[')?;
    let close_bracket = after_open.find(']')?;
    let after_title = &after_open[close_bracket + 1..];
    let after_paren = after_title.strip_prefix('(')?;
    let close_paren = after_paren.find(')')?;
    let fname = &after_paren[..close_paren];
    if !fname.ends_with(".md")
        || fname.contains('/')
        || fname.contains('(')
        || fname.chars().any(char::is_whitespace)
    {
        return None;
    }
    let tail = &after_paren[close_paren + 1..];
    let tail = tail.trim_end_matches([' ', '\t']);
    if tail.is_empty() {
        return Some(fname.to_string());
    }
    // Allow optional ` — description` (without `[` or `<`) and optional `(check: `...`)`
    let tail = tail.trim_start_matches([' ', '\t']);
    if let Some(desc) = tail.strip_prefix('\u{2014}') {
        if desc.contains('[') || desc.contains('<') {
            return None;
        }
        return Some(fname.to_string());
    }
    if tail.starts_with("(check:") && tail.ends_with(')') {
        return Some(fname.to_string());
    }
    None
}

/// Gen3 `memorygc.is_index(name, setting)`: `MEMORY.md`, or a name one `memory.index_names` entry
/// matches (exact filename, or `*<suffix>`), taking the basename as `os.path.basename` does.
pub fn is_index(name: &str, patterns: &[String]) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    base == INDEX
        || patterns.iter().any(|p| {
            p == base
                || (p.chars().count() > 1
                    && p.starts_with('*')
                    && base.ends_with(&p[1..]))
        })
}

/// Gen3 `memorygc._LINK.findall(line)` (`\]\(([^()\s]+\.md)\)`): each linked `.md` target, left to right.
fn md_links(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = line[from..].find("](") {
        let start = from + at + 2;
        let run = line[start..]
            .find(|c: char| c == '(' || c == ')' || c.is_whitespace())
            .map_or(line.len(), |n| start + n);
        let target = &line[start..run];
        if line[run..].starts_with(')') && target.len() > 3 && target.ends_with(".md") {
            out.push(target);
            from = run + 1;
        } else {
            from = from + at + 1;
        }
    }
    out
}

/// Gen3 `memorygc._navigation(line, setting)`: an index bullet whose every link points to another
/// index is navigation, never legacy index debt.
fn navigation(line: &str, patterns: &[String]) -> bool {
    let links = md_links(line);
    !links.is_empty() && links.iter().all(|link| is_index(link, patterns))
}

fn is_bullet_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    matches!(first, '-' | '*' | '+')
        && trimmed
            .chars()
            .nth(1)
            .is_some_and(|c| c == ' ' || c == '\t')
}

/// Inspect one memory folder under a configured home. Never writes anything.
pub fn plan_folder(
    folder: &str,
    now_s: f64,
    settings: &MemoryGcSettings,
    roots: &HashMap<String, String>,
    env_home: Option<&str>,
) -> FolderPlan {
    let (root, slug_name) = match scope_folder(folder, roots, env_home) {
        Ok(pair) => pair,
        Err(why) => {
            return FolderPlan {
                dir: folder.to_string(),
                refused: Some(why),
                ..Default::default()
            };
        }
    };
    let mem_path = Path::new(&root)
        .join("projects")
        .join(&slug_name)
        .join("memory");
    let real = mem_path.to_string_lossy().into_owned();
    let mut out = FolderPlan { dir: real.clone(), ..Default::default() };
    let unreadable = |e: io::Error| format!("{real}: memory or index unreadable without following links ({e})");

    if let Err(e) = verify_no_symlink_dir(&mem_path) {
        out.refused = Some(unreadable(e));
        return out;
    }

    let before: Option<String> = match read_single_link_file(&mem_path, INDEX) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            out.refused = Some(unreadable(e));
            return out;
        }
    };

    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let rd = match fs::read_dir(&mem_path) {
        Ok(rd) => rd,
        Err(e) => {
            out.refused = Some(unreadable(e));
            return out;
        }
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    for name in names {
        if !name.ends_with(".md") || is_index(&name, &settings.index_names) {
            continue;
        }
        if let Ok(text) = read_single_link_file(&mem_path, &name) {
            files.insert(name, text);
        }
    }

    let max_ttl = settings.max_ttl_h * 3600.0;
    let renew_bar = settings.promote_after_renewals;
    let refused_set: HashSet<String> = settings
        .refused_types
        .iter()
        .map(|s| s.to_lowercase())
        .collect();

    out.duplicates = find_duplicates(&files, settings.duplicate_similarity);

    let mut owned: BTreeMap<String, HashMap<String, String>> = BTreeMap::new();
    let mut expired_set: HashSet<String> = HashSet::new();

    for (name, text) in &files {
        let fields = split_frontmatter(text).0.unwrap_or_default();
        let typ = fields
            .get("type")
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        if !typ.is_empty() && refused_set.contains(&typ) {
            out.promote.push((
                name.clone(),
                format!("type {typ} is a base rule: `fleet store add` it, then delete the file"),
            ));
            continue;
        }
        if typ != TYPE {
            let msg = if typ.is_empty() {
                "no type: ownership requires type: circumstance".to_string()
            } else {
                format!("type '{typ}' is not circumstance")
            };
            out.legacy_files.push((name.clone(), msg));
            continue;
        }
        let until_raw = fields.get("until").map(String::as_str).unwrap_or("");
        let Some(until) = parse_when(until_raw) else {
            let msg = if until_raw.is_empty() {
                "no until: any write stamps one, or promote it to the store".to_string()
            } else {
                format!("until '{until_raw}' does not read as UTC")
            };
            out.legacy_files.push((name.clone(), msg));
            continue;
        };
        if until <= now_s {
            expired_set.insert(name.clone());
            let stem = name.strip_suffix(".md").unwrap_or(name);
            let by = fields
                .get("by")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());
            let about = fields
                .get("description")
                .filter(|s| !s.is_empty())
                .or_else(|| fields.get("name").filter(|s| !s.is_empty()))
                .cloned()
                .unwrap_or_else(|| stem.to_string());
            out.expired.push(ExpiredItem {
                file: name.clone(),
                until: until_raw.to_string(),
                by,
                about,
            });
            continue;
        }
        out.kept.push(name.clone());
        out.soonest = Some(match out.soonest {
            Some(prev) => prev.min(until),
            None => until,
        });
        if until - now_s > max_ttl {
            out.far.push((
                name.clone(),
                format!(
                    "until {until_raw} is past memory.max_ttl_h: a lasting fact is a pinned store rule (`fleet store add`, then `fleet store pin <id> <reason>`)"
                ),
            ));
        }
        let renewed = fields
            .get("renewed")
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0);
        if renewed >= renew_bar {
            out.promote.push((
                name.clone(),
                format!(
                    "renewed {renewed} times: promote it (`fleet store add`), then delete the file"
                ),
            ));
        }
        if fields.get("check").is_none_or(String::is_empty) {
            out.no_check.push(name.clone());
        }
        owned.insert(name.clone(), fields);
    }

    // Compute index_changed without writing MEMORY.md.
    let rendered: BTreeMap<String, String> = owned
        .iter()
        .map(|(n, f)| (n.clone(), index_line(n, f)))
        .collect();
    let canonical: HashMap<String, String> = rendered
        .iter()
        .map(|(n, r)| (r.clone(), n.clone()))
        .collect();

    let before_text = before.as_deref().unwrap_or("");
    let ending = if before_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut after: Vec<String> = Vec::new();
    let mut emitted: HashSet<String> = HashSet::new();
    let mut present: HashSet<String> = HashSet::new();
    let mut in_fence: Option<char> = None;

    for raw in before_text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        let line_ending = &raw[line.len()..];
        let trimmed_fence = line.trim_start_matches(' ');
        if let Some(fc) = in_fence {
            if trimmed_fence.starts_with(fc)
                && trimmed_fence.chars().take_while(|&c| c == fc).count() >= 3
            {
                in_fence = None;
            }
            after.push(raw.to_string());
            continue;
        }
        if (trimmed_fence.starts_with("```") || trimmed_fence.starts_with("~~~"))
            && line.len() - trimmed_fence.len() <= 3
        {
            in_fence = trimmed_fence.chars().next();
            after.push(raw.to_string());
            continue;
        }
        if line == OLD_CHECK_HEADER {
            continue;
        }
        if let Some(fname) = parse_index_entry_filename(line) {
            if let Some(row) = rendered.get(&fname) {
                if emitted.insert(fname) {
                    after.push(format!("{row}{line_ending}"));
                }
                continue;
            }
            if expired_set.contains(&fname) {
                continue;
            }
        }
        after.push(raw.to_string());
        present.insert(line.to_string());
        if let Some(fname) = canonical.get(line) {
            emitted.insert(fname.clone());
        } else if is_bullet_line(line) && !navigation(line, &settings.index_names) {
            out.legacy_lines.push(line.trim().to_string());
        }
    }

    let missing: Vec<String> = rendered
        .iter()
        .filter(|(n, _)| !emitted.contains(*n))
        .map(|(_, row)| format!("{row}{ending}"))
        .collect();
    if !missing.is_empty() {
        if let Some(last) = after.last_mut() {
            if !last.ends_with('\n') && !last.ends_with('\r') {
                last.push_str(ending);
            }
        }
        after.extend(missing);
    }
    if !owned.is_empty() && !present.contains(CHECK_HEADER) {
        let insert_at = if after.first().is_some_and(|l| l.starts_with("# ")) {
            1
        } else {
            0
        };
        after.insert(insert_at, format!("{CHECK_HEADER}{ending}"));
    }

    let after_text = after.concat();
    out.index_changed = after_text != before_text;
    out
}

/// gen3 memorygc._folders: only physical `projects/<slug>/memory` children of the approved homes, never through a link.
pub fn folders(roots: &HashMap<String, String>) -> Vec<String> {
    let real_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let canon: BTreeSet<&String> = roots.values().collect();
    let mut out = Vec::new();
    for root in canon {
        let projects = Path::new(root).join("projects");
        if !real_dir(Path::new(root)) || !real_dir(&projects) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&projects) else { continue };
        let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        for name in names {
            let proj = projects.join(&name);
            if real_dir(&proj) && real_dir(&proj.join("memory")) {
                out.push(format!("{root}/projects/{name}/memory"));
            }
        }
    }
    out
}

pub fn run_dirs(
    dirs: &[String],
    now_s: f64,
    settings: &MemoryGcSettings,
    roots: &HashMap<String, String>,
    env_home: Option<&str>,
) -> RunReport {
    let mut out = RunReport {
        acts: Vec::new(),
        would: Vec::new(),
        lines: Vec::new(),
        errors: 0,
        plans: Vec::new(),
        due: now_s + settings.cadence_s,
    };
    for folder in dirs {
        let p = plan_folder(folder, now_s, settings, roots, env_home);
        if let Some(ref why) = p.refused {
            out.errors += 1;
            out.lines.push(format!("memory-gc: {why}"));
            out.plans.push(p);
            continue;
        }
        for r in &p.expired {
            out.would.push(vec![
                "expired".to_string(),
                Path::new(&p.dir).join(&r.file).to_string_lossy().into_owned(),
                r.until.clone(),
            ]);
        }
        if p.index_changed {
            out.would.push(vec![
                "index".to_string(),
                Path::new(&p.dir).join(INDEX).to_string_lossy().into_owned(),
                "review".to_string(),
            ]);
        }
        if let Some(soonest) = p.soonest {
            out.due = out.due.min(soonest);
        }
        out.plans.push(p);
    }
    out
}

fn some_lines(rows: &[(String, String)], label: &str, cap: usize) -> Vec<String> {
    let mut lines: Vec<String> = rows
        .iter()
        .take(cap)
        .map(|(name, why)| format!("  {label}: {name} \u{2014} {why}"))
        .collect();
    if rows.len() > cap {
        lines.push(format!("  {label}: ... {} more", rows.len() - cap));
    }
    lines
}

pub fn format_report(got: &RunReport) -> Vec<String> {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let mut lines = Vec::new();
    for p in &got.plans {
        if p.refused.is_some() {
            continue;
        }
        lines.push(format!(
            "fleet memory gc: {}: {} kept, {} expired (not moved), index {}; debt: {} legacy file{}, {} legacy index line{}, {} to promote, {} past max ttl, {} without check, {} duplicate pair{}:",
            p.dir,
            p.kept.len(),
            p.expired.len(),
            if p.index_changed { "needs review" } else { "unchanged" },
            p.legacy_files.len(), plural(p.legacy_files.len()),
            p.legacy_lines.len(), plural(p.legacy_lines.len()),
            p.promote.len(), p.far.len(), p.no_check.len(),
            p.duplicates.len(), plural(p.duplicates.len()),
        ));
        for r in &p.expired {
            lines.push(format!("  expired: {} (by {}, until {})", r.file, r.by, r.until));
        }
        lines.extend(some_lines(&p.promote, "promote", 12));
        lines.extend(some_lines(&p.far, "flag", 12));
        lines.extend(some_lines(&p.legacy_files, "legacy", 8));
        let dup_rows: Vec<(String, String)> = p
            .duplicates
            .iter()
            .map(|(a, b, s)| {
                (a.clone(), format!("says what {b} says ({:.0}% of words shared): merge them into one", s * 100.0))
            })
            .collect();
        lines.extend(some_lines(&dup_rows, "duplicate", 12));
        for line in p.legacy_lines.iter().take(5) {
            let clipped: String = line.chars().take(110).collect();
            lines.push(format!("  legacy line kept: {clipped}"));
        }
        if p.legacy_lines.len() > 5 {
            lines.push(format!("  legacy line kept: ... {} more", p.legacy_lines.len() - 5));
        }
    }
    if got.plans.is_empty() {
        lines.push("fleet memory gc: no repo memory folder under the configured claude homes".into());
    }
    lines.extend(got.lines.iter().cloned());
    lines
}

use fleetd_infra::argv::asks_help;

/// gen3 fleetd/argv.py:92-128 `guard_tail`: once the subverb matched, every remaining word must be a known flag. A
/// `valued` flag takes one value that is not flag-shaped, once; trailing junk refuses (exit 2) naming the first junk word
/// in Python's repr, with argv.py's nearest-flag hint and the usage, before any work runs, even beside a help word; a
/// clean tail with -h/--help prints the usage, exit 0. None: proceed.
fn guard_tail(prog: &str, args: &[&str], flags: &[&str], valued: &[&str], usage: &str) -> Option<CommandOutput> {
    let (mut junk, mut want_help, mut seen) = (Vec::new(), false, Vec::new());
    let mut i = 0;
    while i < args.len() {
        let word = args[i];
        if matches!(word, "-h" | "--help") {
            want_help = true;
        } else if valued.contains(&word) {
            if seen.contains(&word) {
                return Some(CommandOutput::err(2, format!("{prog}: duplicate {word}"), json!({ "error": "duplicate" })));
            }
            seen.push(word);
            if args.get(i + 1).is_none_or(|next| next.starts_with('-')) {
                let said = format!("{prog}: {word} wants a value");
                return Some(CommandOutput::err(2, said, json!({ "error": "wants_value", "flag": word })));
            }
            i += 1;
        } else if !flags.contains(&word) {
            junk.push(word);
        }
        i += 1;
    }
    if let Some(first) = junk.first() {
        let known: Vec<&str> = flags.iter().chain(valued).copied().collect();
        let hint = fleetd_infra::argv::suggest(first, &known);
        let tail = if usage.is_empty() { String::new() } else { format!(" ({usage})") };
        let said = format!("{prog}: unknown arg {}{hint}{tail}", py_repr(first));
        return Some(CommandOutput::err(2, said, json!({ "error": "unknown_arg", "arg": first })));
    }
    want_help.then(|| CommandOutput::ok(usage, json!({ "usage": usage })))
}

/// Gen3 `memorygc.check(folder, setting, now, roots)`: report filenames by status; a `check:` is only an
/// author-supplied note. `unverified` is every kept circumstance that carries no `check:` (those are
/// `no_check`), so the two lists never overlap.
pub fn check(folder: &str, now_s: f64, settings: &MemoryGcSettings, roots: &HashMap<String, String>, env_home: Option<&str>) -> Value {
    let plan = plan_folder(folder, now_s, settings, roots, env_home);
    let no_check: HashSet<String> = plan.no_check.iter().cloned().collect();
    json!({
        "dir": plan.dir,
        "refused": plan.refused,
        "unverified": plan.kept.iter().filter(|n| !no_check.contains(*n)).cloned().collect::<Vec<String>>(),
        "no_check": plan.no_check,
        "expired": plan.expired.iter().map(|r| r.file.clone()).collect::<Vec<String>>(),
        "legacy": plan.legacy_files.iter().map(|(n, _)| n.clone()).collect::<Vec<String>>(),
    })
}

/// Gen3 `memorygc.check_lines(got)`: the report `fleet memory check` prints without `--json`.
pub fn check_lines(got: &Value) -> Vec<String> {
    let verb = CHECK_VERB;
    let at = |key: &str| got.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let strings = |rows: &[Value]| -> Vec<String> {
        rows.iter().filter_map(Value::as_str).map(String::from).collect()
    };
    if let Some(why) = got.get("refused").and_then(Value::as_str) {
        return vec![format!("{verb}: {why}")];
    }
    let dir = got.get("dir").and_then(Value::as_str).unwrap_or("");
    let unverified = strings(&at("unverified"));
    let expired = strings(&at("expired"));
    let no_check = strings(&at("no_check"));
    let legacy = strings(&at("legacy"));
    let mut lines = vec![format!(
        "{verb}: {dir}: {} unverified, {} expired, {} without a check, {} legacy (report only)",
        unverified.len(),
        expired.len(),
        no_check.len(),
        legacy.len()
    )];
    lines.extend(
        unverified
            .iter()
            .map(|n| format!("  unverified: {n} — verify independently before relying on it")),
    );
    lines.extend(
        expired
            .iter()
            .map(|n| format!("  expired: {n} — past its until, not trusted")),
    );
    lines.extend(
        no_check
            .iter()
            .map(|n| format!("  no check: {n} — no verification note supplied")),
    );
    if !legacy.is_empty() {
        let plural = if legacy.len() == 1 { "" } else { "s" };
        let shown: String = legacy.iter().take(6).cloned().collect::<Vec<String>>().join(", ");
        let shown = if legacy.len() > 6 { format!("{shown}, ...") } else { shown };
        lines.push(format!(
            "  legacy: {} file{plural} ({shown}) — verify independently before relying on them",
            legacy.len()
        ));
    }
    lines
}

/// Gen3 `memorygc.main`'s check half: `fleet memory check [--dir D] [--json]` — 0 on a report, 2 on a
/// usage error or an unavailable memory folder. The caller's own folder is `caller_folder`; `D` is the
/// folder it names, still read through the configured homes.
fn serve_check(rest: &[&str], settings: &MemoryGcSettings, now_s: f64, fleet_home: Option<&str>, cwd: Option<&str>, environ: Option<&BTreeMap<String, String>>) -> CommandOutput {
    let mut as_json = false;
    let mut dir_override: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let word = rest[i];
        i += 1;
        if word == "--dir" {
            match rest.get(i) {
                Some(value) => {
                    dir_override = Some((*value).to_string());
                    i += 1;
                }
                None => {
                    let said = format!("{CHECK_VERB}: --dir wants a value");
                    return CommandOutput::err(2, said, json!({ "error": "wants_value", "flag": "--dir" }));
                }
            }
        } else if word == "--json" {
            as_json = true;
        } else {
            let said = format!("{USAGE}\n{CHECK_VERB}: {} is not a word it takes", py_repr(word));
            return CommandOutput::err(2, said, json!({ "error": "unknown_arg", "arg": word }));
        }
    }
    let env_home = environ.and_then(|e| e.get("HOME").map(String::as_str));
    let (dirs, roots) = match dir_override {
        Some(d) => (
            vec![d],
            home_roots(settings, fleet_home, None, env_home),
        ),
        None => match caller_folder(cwd, environ, settings, fleet_home) {
            Ok((folder, roots)) => (vec![folder], roots),
            Err(why) => {
                let said = format!("{CHECK_VERB}: {why}");
                return CommandOutput { rc: 2, stdout: said, stderr: String::new(), payload: json!({ "error": "caller_folder", "detail": why }) };
            }
        },
    };
    let mut rc = 0;
    let mut stdout = String::new();
    let mut refused: Option<String> = None;
    for folder in &dirs {
        let got = check(folder, now_s, settings, &roots, env_home);
        let why = got.get("refused").and_then(Value::as_str).map(String::from);
        if why.is_some() {
            rc = 2;
        }
        if let Some(why) = why {
            refused = Some(why);
        }
        let text = if as_json {
            serde_json::to_string(&got).unwrap_or_default()
        } else {
            check_lines(&got).join("\n")
        };
        stdout = if stdout.is_empty() { text } else { format!("{stdout}\n{text}") };
    }
    let payload = json!({ "refused": refused, "rc": rc });
    CommandOutput { rc, stdout, stderr: String::new(), payload }
}

/// CLI entrypoint for `fleet memory <args...>` matching Gen3 `memorygc.py` `serve`.
pub fn serve_cli(
    args: &[&str],
    settings: &MemoryGcSettings,
    now_s: f64,
    fleet_home: Option<&str>,
    cwd: Option<&str>,
    environ: Option<&BTreeMap<String, String>>,
) -> CommandOutput {
    if asks_help(args) {
        return CommandOutput::ok(USAGE, json!({ "usage": USAGE }));
    }
    if args.first() == Some(&"check") {
        return serve_check(&args[1..], settings, now_s, fleet_home, cwd, environ);
    }
    if args.first() != Some(&"gc") {
        return CommandOutput::err(2, USAGE, json!({ "usage": USAGE }));
    }
    let rest = &args[1..];
    if let Some(answer) = guard_tail("fleet memory gc", rest, &["--apply", "--json"], &["--dir"], USAGE) {
        return answer;
    }
    if rest.contains(&"--apply") {
        return CommandOutput::err(
            2,
            format!("fleet memory gc: {APPLY_REFUSAL}"),
            json!({ "error": "apply_refused" }),
        );
    }
    let as_json = rest.contains(&"--json");
    let dir_override = rest
        .iter()
        .position(|w| *w == "--dir")
        .and_then(|at| rest.get(at + 1))
        .map(|d| d.to_string());

    let env_home = environ.and_then(|e| e.get("HOME").map(String::as_str));
    let (dirs, roots) = match dir_override {
        Some(d) => (
            vec![d],
            home_roots(settings, fleet_home, None, env_home),
        ),
        None => match caller_folder(cwd, environ, settings, fleet_home) {
            Ok((folder, roots)) => (vec![folder], roots),
            Err(why) => {
                return CommandOutput::err(
                    2,
                    format!("fleet memory gc: {why}; name the folder with --dir"),
                    json!({ "error": "caller_folder", "detail": why }),
                );
            }
        },
    };

    let got = run_dirs(&dirs, now_s, settings, &roots, env_home);
    let rc = if got.errors > 0 { 2 } else { 0 };
    let payload = json!({
        "acts": got.acts,
        "would": got.would,
        "errors": got.errors,
        "lines": got.lines,
        "plans": got.plans,
    });
    let stdout = if as_json {
        serde_json::to_string(&payload).unwrap_or_default()
    } else {
        format_report(&got).join("\n")
    };
    CommandOutput {
        rc,
        stdout,
        stderr: String::new(),
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REF_COMMON: &[&str] = &[
        "the", "and", "for", "that", "this", "with", "not", "are", "was", "from", "its", "but",
        "when", "every", "one", "seat", "seats", "owner", "type", "name", "description",
        "circumstance", "until", "written", "check", "metadata", "node_type", "memory", "true",
    ];

    fn reference_telling_words(text: &str) -> HashSet<String> {
        let (fields, body) = split_frontmatter(text);
        let fields = fields.unwrap_or_default();
        let name = fields.get("name").map_or("", String::as_str);
        let desc = fields.get("description").map_or("", String::as_str);
        let said = format!("{name} {desc} {body}").to_lowercase();
        let bytes = said.as_bytes();
        let starts = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let goes_on = |b: u8| starts(b) || b == b'_' || b == b'-';
        let mut out = HashSet::new();
        let mut i = 0;
        while i < bytes.len() {
            if !starts(bytes[i]) {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < bytes.len() && goes_on(bytes[j]) {
                j += 1;
            }
            let w = &said[i..j];
            if j - i >= 3 && !REF_COMMON.contains(&w) {
                out.insert(w.to_string());
            }
            i = j;
        }
        out
    }

    #[test]
    fn visit_telling_words_matches_reference_across_frontmatter_case_and_unicode() {
        for &w in REF_COMMON {
            assert!(is_common_word(w), "missing common word {w}");
        }
        let long_mixed = format!("SuperLongMixedCaseIdentifier_{}", "AbCdEf".repeat(14));
        let cases = [
            format!(
                "---\nname: Alpha-One\ndescription: \"Beta_Two\" # ignored comment\ntype: circumstance\nuntil: 2026-12-20T00:00Z\n---\nThe quick Fox_99 and {long_mixed} go to AB 12 123.\n"
            ),
            "---\nname: \nmetadata:\n  name: NestedName\n  description: NestedDesc\n---\nBodyWord repeated bodyword\n"
                .to_string(),
            "---\r\nNAME: CrlfTitle\r\nDESCRIPTION: EmDash \u{2014} \u{212A}elvin \u{0130}stanbul\r\n---\r\nASCII_body 99bottles\r\n"
                .to_string(),
            "---\n---\nEmptyHeadBody\n".to_string(),
            "---\n---".to_string(),
            "---\nname: unclosed\nbody_without_fence\n".to_string(),
            "Plain note without frontmatter: FooBar baz_qux-1 the memory circumstance".to_string(),
            String::new(),
        ];
        for text in &cases {
            let want = reference_telling_words(text);
            let got = telling_words(text);
            assert_eq!(got, want, "mismatch on {text:?}");
        }

        // Verify zero-copy frontmatter split directly on boundary shapes.
        assert_eq!(frontmatter_head_and_body("---\n---"), Some(("", "")));
        assert_eq!(frontmatter_head_and_body("---\n---\nbody"), Some(("", "body")));
        assert_eq!(frontmatter_head_and_body("---\nname: a\n---\n\n"), Some(("name: a", "\n")));
        assert_eq!(frontmatter_head_and_body("---\nname: a\n"), None);
        assert_eq!(frontmatter_head_and_body("plain"), None);
    }
}
