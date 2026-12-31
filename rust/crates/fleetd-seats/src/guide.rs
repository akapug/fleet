//! THE GUIDE is the culture's `seat-guides/<family>.md` (the culture's `carries.seat_guides`), else its
//! `seat-guides/default.md`, with the shared text its `{{name}}` slots name filled as a role's prompt is (crate::roles
//! `fill_text`), placed between two markers. Text outside the markers is the user's and is kept byte for byte; the last
//! block keeps its place and older managed blocks are removed. Neither file means no guide, and an existing block is taken away.
//!
//! WHERE IT GOES is the file the seat's own program reads at every start:
//! - a Claude seat: [`CLAUDE_GUIDE`], a file of fleet's own in its config home's `rules/`, every `.md` of which
//!   Claude Code (2.1.348) loads beside `CLAUDE.md`. `CLAUDE.md` itself is another program's to write: Orca writes
//!   an account profile's over with one import line at every Claude start, and the guide that stood in it was gone.
//!   A render takes the block an older fleet left there out. A home whose `rules` is a link (Orca links it to the
//!   user's) keeps its guide in `CLAUDE.md`, since every session of his reads what is behind the link;
//! - Devin: `<config_home>/devin/AGENTS.md`;
//! - pi: the `CLAUDE.md` of the `--config-dir` its launch line names, which its seat extension loads (pi's own
//!   context files are off in a seat, so an AGENTS.md in its agent dir is never read);
//! - any other vendor CLI: the file [`VENDOR_GUIDE_KEY`] names for it. One file may serve every seat of a CLI on
//!   the host. agy skips a rules file with no front matter, so fleet writes it ([`FRONT_MATTER`]); OpenCode reads
//!   the file because its `opencode.json` lists it (crate::vendor_trust `ensure_opencode_config`): an `AGENTS.md`
//!   there would stand in for the owner's own rules, which OpenCode reads only when that file is absent.
//!
//! Beside the seats' files, a release's pass keeps the fleet's tool guide between its own two marks in each file
//! [`TOOL_GUIDE_FILES_KEY`] names ([`keep_tool_guide`]); a file without the marks is never written.
//!
//! A CLI with no word, a family the record does not bind and a Devin seat with no config home get nothing written, and no
//! guide ever goes in the owner's own rules file, whichever seat's home it is in.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::filecache::FileStamp;
use fleetd_infra::fs::configwrite::{self, Unsaved};
use serde_json::{Map, Value};

pub const GUIDE_BEGIN: &str =
    "<!-- fleet seat guide: begin. fleet replaces everything down to the end marker from culture/fleet/seat-guides/ -->";
pub const GUIDE_END: &str = "<!-- fleet seat guide: end -->";
const GUIDES_PART: &str = "seat-guides";

pub const RULES_HEADER_DEFAULT: &str = "# fleet seat rules — seeded at each `fleet seat launch`/`start`/`resume`. Lines you add here are kept.";
pub const RULES_FEEDBACK_DEFAULT: &str = "Feedback about fleet, the fleet or its processes goes to a fab task row (fab task add) or to the integrator in the fleet room, never to Claude Code's /feedback or /bug mechanism, which submits to Anthropic and is invisible to the fleet.";
/// The import line every Claude seat's rules file carries.
pub const RULES_IMPORT_DEFAULT: &str = "@~/.claude/CLAUDE.md";
pub const RULES_SKIP_KEY: &str = "seat.rules_imports_skip_families";
/// The file each vendor CLI's guide goes in, one `<cli>=<file>` word each: `~` is the home the seat's line launches in and
/// `{seatdir}` the seat's folder under the fleet's seats root.
pub const VENDOR_GUIDE_KEY: &str = "seats.vendor_cli_guide_file";
/// The file of fleet's own a Claude home's guide goes in.
pub const CLAUDE_GUIDE: &str = "rules/fleet-seat-guide.md";
/// The constitution a start points at, and the most characters of its page one a start prints whole.
pub const CONSTITUTION_PATH_KEY: &str = "chat.join_constitution_path";
pub const CONSTITUTION_CHARS_DEFAULT: usize = 5000;
/// The guide slot that holds page one, for a program that reads no context from its session start.
pub const PAGE_ONE_SLOT: &str = "constitution_page_one";
/// The programs whose shipped guides name [`PAGE_ONE_SLOT`]: their guide file outlives a compaction, so no start gives them
/// the page a second time.
pub const PAGE_ONE_IN_GUIDE: [&str; 2] = ["grok", "opencode"];
/// The guide slot that holds the global always-on store rules, for programs whose prompt hooks discard context.
pub const PINNED_RULES_SLOT: &str = "pinned_rules";
/// Default pinned rule byte budget matching `inject.pinned_budget` when unset.
const DEFAULT_PINNED_BUDGET: usize = 1860;
/// The guide of a family with no file of its own.
const DEFAULT_GUIDE: &str = "default";
/// Maximum byte size of a culture manifest or seat config file read by guide checks.
const GUIDE_FILE_MAX_BYTES: u64 = 1 << 20;
/// The front matter a CLI needs at the top of a rules file to read it, by CLI. agy 1.5.32 skips a file in its rules
/// folder that has none, and says nothing.
const FRONT_MATTER: [(&str, &str); 1] = [("agy", "---\ntrigger: always_on\ndescription: How a fleet seat works with its teammates, and its tools\n---\n")];

/// The seat rules seed: the header a new file starts with, the standing lines (the feedback line) and the imports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seed { pub header: String, pub lines: Vec<String>, pub imports: Vec<String>, pub skip_families: Vec<String> }

impl Seed {
    /// The seed as `settings` (a start's settings map) names it. A multi-line text setting is one line each.
    pub fn from_settings(settings: &Map<String, Value>) -> Seed {
        let lines = |key: &str| -> Vec<String> {
            let words: Vec<&str> = match settings.get(key) {
                Some(Value::String(s)) => s.lines().collect(),
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).flat_map(str::lines).collect(),
                _ => Vec::new(),
            };
            words.into_iter().map(str::trim_end).filter(|l| !l.trim().is_empty()).map(str::to_owned).collect()
        };
        Seed { header: RULES_HEADER_DEFAULT.to_owned(), lines: vec![RULES_FEEDBACK_DEFAULT.to_owned()], imports: vec![RULES_IMPORT_DEFAULT.to_owned()],
               skip_families: lines(RULES_SKIP_KEY).into_iter().map(|w| w.trim().to_owned()).collect() }
    }

    /// The seed for the rules file at `path` of a seat of `family`: None when it seeds nothing, or when `path` is the file
    /// an import points at (the owner's own rules, never a seat's: seeding it would import itself). A skipped family keeps
    /// the header and the standing lines and loses the imports. `user_home` is what `~` names in an import.
    pub fn for_file(&self, path: &Path, family: Option<&str>, user_home: &Path) -> Option<Seed> {
        if self.imports_file(path, user_home) { return None; }
        let mut seed = self.clone();
        if family.is_some_and(|f| seed.skip_families.iter().any(|s| s == f)) { seed.imports.clear(); }
        (!(seed.header.is_empty() && seed.lines.is_empty() && seed.imports.is_empty())).then_some(seed)
    }

    /// Whether an import names the file at `path`: the owner's own rules, which every seat that carries the import loads.
    pub fn imports_file(&self, path: &Path, user_home: &Path) -> bool {
        self.imported(path, user_home).iter().any(|own| same_file(own, path))
    }

    /// The files the imports name, read from the rules file at `path`.
    fn imported(&self, path: &Path, user_home: &Path) -> Vec<PathBuf> {
        let target = |import: &String| -> Option<PathBuf> {
            let rel = import.strip_prefix('@')?.trim();
            Some(match rel.strip_prefix("~/") {
                Some(rest) => user_home.join(rest),
                None if Path::new(rel).is_absolute() => PathBuf::from(rel),
                None => path.parent()?.join(rel),
            })
        };
        self.imports.iter().filter_map(target).collect()
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// `path` with the links of the folders above it followed, as far as they are on disk, and its own name kept: one spelling
/// for one place, whether or not a file is there yet.
pub(crate) fn real_place(path: &Path) -> PathBuf {
    path.ancestors().skip(1).find_map(|up| Some(std::fs::canonicalize(up).ok()?.join(path.strip_prefix(up).ok()?))).unwrap_or_else(|| path.to_path_buf())
}

pub fn with_seed(text: &str, absent: bool, seed: &Seed) -> String {
    // Only permanent lines satisfy the seed. This same write may remove or replace the old guide.
    let blocks = guide_blocks(text).unwrap_or_default();
    let mut own = Vec::new();
    let mut start = 0;
    for &(begin, end) in &blocks {
        own.push(&text[start..begin]);
        start = end;
    }
    own.push(&text[start..]);
    let has = |line: &str| own.iter().any(|part| part.lines().any(|l| l.trim_end() == line));
    let fresh = own.iter().all(|part| part.trim().is_empty());
    if !absent && !fresh && seed.imports.iter().all(|i| has(i)) { return text.to_owned(); }
    let mut add: Vec<&str> = Vec::new();
    if fresh && !seed.header.is_empty() { add.push(&seed.header); }
    for line in seed.lines.iter().chain(&seed.imports) {
        if !has(line) && !add.contains(&line.as_str()) { add.push(line); }
    }
    if add.is_empty() { return text.to_owned(); }
    let joined = add.join("\n");
    match blocks.first().map(|&(start, _)| start) {
        Some(b) => {
            let p = text[..b].trim_end_matches('\n').len();
            if p == 0 { format!("{joined}\n{}{text}", if b == 0 { "\n" } else { "" }) } else { format!("{}\n{joined}{}", &text[..p], &text[p..]) }
        }
        None if fresh => format!("{joined}\n"),
        None => format!("{text}{}{joined}\n", if text.ends_with('\n') { "" } else { "\n" }),
    }
}

/// One marker line: its start and end byte, its block name (`fleet`) and whether it ends a block.
struct Mark { start: usize, end: usize, whole: String, name: String, ends: bool }

fn word_char(c: char) -> bool { c.is_alphanumeric() || c == '_' }

fn mark_at(text: &str, at: usize) -> Option<Mark> {
    let rest = text[at..].strip_prefix("<!-- ")?;
    let name_len: usize = rest.chars().take_while(|c| word_char(*c)).map(char::len_utf8).sum();
    if name_len == 0 { return None; }
    let (name, rest) = rest.split_at(name_len);
    let rest = rest.strip_prefix(" seat guide: ")?;
    let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
    let consumed = text.len() - rest.len();
    let (body_len, ends) = if line.starts_with("begin.") {
        (line.find(" -->")?, false)
    } else if line.starts_with("end -->") {
        (3, true)
    } else {
        return None;
    };
    let end = consumed + body_len + " -->".len();
    Some(Mark { start: at, end, whole: text[at..end].to_owned(), name: name.to_owned(), ends })
}

fn guide_blocks(text: &str) -> Result<Vec<(usize, usize)>, String> {
    let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).filter(|i| *i < text.len());
    let marks: Vec<Mark> = starts.filter_map(|at| mark_at(text, at)).collect();
    if marks.iter().any(|m| !(text[m.end..].is_empty() || text[m.end..].starts_with('\n') || text[m.end..].starts_with("\r\n"))) {
        return Err("a guide marker has other text on its line; the block is left alone".into());
    }
    let pairs: Vec<(&Mark, &Mark)> = marks.as_chunks::<2>().0.iter().map(|[b, e]| (b, e)).collect();
    let distinct: std::collections::BTreeSet<&str> = pairs.iter().map(|(b, _)| b.whole.as_str()).collect();
    if marks.len() % 2 == 1 || distinct.len() < pairs.len() || pairs.iter().any(|(b, e)| b.ends || !e.ends || b.name != e.name) {
        let begins = marks.iter().filter(|m| !m.ends).count();
        return Err(format!("{begins} guide begin and {} end markers do not pair up; the block is left alone", marks.len() - begins));
    }
    Ok(pairs.iter().map(|(b, e)| (b.start, e.end)).collect())
}

pub fn with_guide(text: &str, guide: Option<&str>) -> Result<String, String> {
    let blocks = guide_blocks(text)?;
    let block = guide.filter(|g| !g.is_empty()).map(|g| format!("{GUIDE_BEGIN}\n{g}\n{GUIDE_END}")).unwrap_or_default();
    let nl_at = |t: &str, e: usize| usize::from(t[e..].starts_with('\n'));
    if let Some((&(b, mut e), older)) = blocks.split_last() {
        if block.is_empty() { e += nl_at(text, e); }
        let mut out = format!("{}{block}{}", &text[..b], &text[e..]);
        for &(b, mut e) in older.iter().rev() {
            e += nl_at(&out, e);
            e += nl_at(&out, e);
            out = format!("{}{}", &out[..b], &out[e..]);
        }
        return Ok(out);
    }
    if block.is_empty() { return Ok(text.to_owned()); }
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') { out.push('\n'); }
    if !out.is_empty() { out.push('\n'); }
    Ok(format!("{out}{block}\n"))
}

fn valid_family(family: &str) -> bool {
    !family.is_empty() && !family.starts_with('.')
        && family.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn guides_dir(culture: Option<&Path>) -> Option<Option<PathBuf>> {
    let dir = culture?;
    let part = match fleetd_infra::filecache::read_bounded(&dir.join("culture.json"), GUIDE_FILE_MAX_BYTES) {
        Ok(bytes) => {
            let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
            match doc.get("carries").and_then(|c| c.get("seat_guides")) {
                Some(Value::String(rel)) if !rel.trim().is_empty() && !rel.contains("..") && !Path::new(rel).is_absolute() => rel.trim().to_owned(),
                Some(Value::Null) | None => return Some(None),
                Some(_) => return None,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let fallback = dir.join(GUIDES_PART);
            return Some(fallback.is_dir().then_some(fallback));
        }
        Err(_) => return None,
    };
    Some(Some(dir.join(part)))
}

fn seat_guide(guides: Option<&Path>, family: &str) -> Result<Option<(String, String)>, String> {
    if !valid_family(family) { return Err("invalid seat guide family".into()); }
    let Some(dir) = guides else { return Ok(None) };
    if !dir.is_dir() { return Err(format!("seat guide source directory is absent: {}", dir.display())); }
    for name in [family, DEFAULT_GUIDE] {
        let got = configwrite::read_cached(&dir.join(format!("{name}.md"))).map_err(|e| format!("seat guide source: {e}"))?;
        if got.exists { return Ok(Some((name.to_owned(), got.content.trim_matches('\n').to_owned()))); }
    }
    Ok(None)
}

pub const TOOL_GUIDE_FILES_KEY: &str = "culture.tool_guide_files";
/// The setting that holds that guide's words.
pub const TOOL_GUIDE_KEY: &str = "culture.tool_guide";
/// The setting that holds what stands around them in these files (its heading and report line), `{guide}` for the words.
pub const TOOL_GUIDE_FRAME_KEY: &str = "culture.tool_guide_frame";

/// The files [`TOOL_GUIDE_FILES_KEY`]'s words name, `~` the user's home, each once in the words' order; a word that
/// names no absolute file is skipped.
pub(crate) fn tool_guide_files(words: &[String], user_home: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for word in words {
        let named = word.split_once('=').map_or(word.as_str(), |(_, file)| file).trim();
        let path = match named.strip_prefix("~/") {
            Some(rest) => user_home.join(rest),
            None => PathBuf::from(named),
        };
        if path.is_absolute() && !files.contains(&path) { files.push(path); }
    }
    files
}

/// One mark line, `<!-- <tool> tool guide: begin ...` or `<!-- <tool> tool guide: end -->`: the tool it names and whether it ends.
fn tool_mark(line: &str) -> Option<(&str, bool)> {
    let (tool, rest) = line.strip_prefix("<!-- ")?.split_once(" tool guide: ")?;
    if tool.is_empty() || !tool.chars().all(word_char) { return None; }
    if rest.trim_end() == "end -->" { return Some((tool, true)); }
    rest.starts_with("begin").then_some((tool, false))
}

/// What [`keep_tool_guide`] found: no file or no marks; marks and an unset frame; the block as it should be; a block that
/// was written (or, `backups` None, would be). Only the last one writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolBlock { Unmarked, Unframed, Current, Changed }

/// Put `guide`, inside `frame`, between the two marks of the file at `path`. Every byte outside the marks stays. Marks that
/// are not one begin line then one end line, an empty guide, a file that does not read and mixed newlines are refused.
// writes: each file culture.tool_guide_files names under the user's home, only between the tool guide's two marks, in a file that has them; shipped culture.tool_guide_files
pub(crate) fn keep_tool_guide(path: &Path, guide: &str, frame: &str, backups: Option<&Path>) -> Result<ToolBlock, String> {
    let refuse = |why: String| format!("tool guide: {why}");
    if matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) { return Ok(ToolBlock::Unmarked); }
    let got = configwrite::read(path).map_err(|e| refuse(e.to_string()))?;
    let text = got.content.replace("\r\n", "\n");
    let (mut begins, mut ends, mut at) = (Vec::new(), Vec::new(), 0);
    for line in text.split_inclusive('\n') {
        match tool_mark(line) {
            Some((tool, false)) => begins.push((tool, at + line.len())),
            Some((tool, true)) => ends.push((tool, at)),
            None => {}
        }
        at += line.len();
    }
    let (from, to) = match (begins.as_slice(), ends.as_slice()) {
        ([], []) => return Ok(ToolBlock::Unmarked),
        (&[(begun, from)], &[(ended, to)]) if begun == ended && from <= to => (from, to),
        _ => return Err(refuse(format!("{} begin and {} end marks do not pair up; the file is left alone", begins.len(), ends.len()))),
    };
    if frame.is_empty() { return Ok(ToolBlock::Unframed); }
    let guide = guide.trim_matches('\n');
    if guide.is_empty() { return Err(refuse(format!("{TOOL_GUIDE_KEY} holds no text; the file is left alone"))); }
    if frame.matches("{guide}").count() != 1 { return Err(refuse(format!("{TOOL_GUIDE_FRAME_KEY} does not name {{guide}} once; the file is left alone"))); }
    let body = frame.trim_matches('\n').replace("{guide}", guide);
    let content = format!("{}{body}\n{}", &text[..from], &text[to..]);
    if content == text { return Ok(ToolBlock::Current); }
    if got.newline == configwrite::Newline::Mixed { return Err(refuse("mixed newline styles; the file is left alone".into())); }
    if let Some(backups) = backups {
        configwrite::write(path, &content, &got.revision, "markdown", backups).map_err(|e| refuse(e.to_string()))?;
    }
    Ok(ToolBlock::Changed)
}

// writes: <the agent's home>/rules, ~/.gemini/config/rules, ~/.grok/rules: at a start, and again while the agent runs when it is no longer fleet's; shipped seats.dot_remedies
fn render_file(path: &Path, guide: Option<Option<&str>>, seed: Option<&Seed>, front: &str, backups: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let Some(backups) = backups else {
        let got = configwrite::read_cached(path).map_err(|e| format!("seat guide: {e}"))?;
        return Ok(rendered(&got, guide, seed, front)?.map(|_| path.to_path_buf()));
    };
    match configwrite::update(path, "markdown", backups, |got| rendered(got, guide, seed, front)) {
        Ok(wrote) => Ok(wrote.map(|w| w.path)),
        Err(Unsaved::Change(why)) => Err(why),
        Err(Unsaved::Read(e) | Unsaved::Write(e)) => Err(format!("seat guide: {e}")),
    }
}

/// The text [`render_file`] puts in a file that holds `got`, None when it already holds it.
fn rendered(got: &configwrite::Read, guide: Option<Option<&str>>, seed: Option<&Seed>, front: &str) -> Result<Option<String>, String> {
    let normalized = got.content.replace("\r\n", "\n").replace('\r', "\n");
    let blocks = |text: &str, guide| with_guide(text, guide).map_err(|why| format!("seat guide: {why}"));
    let mut content = if guide == Some(None) { blocks(&normalized, None)? } else { normalized.clone() };
    if let Some(seed) = seed { content = with_seed(&content, !got.exists, seed); }
    if let Some(guide @ Some(_)) = guide { content = blocks(&content, guide)?; }
    if !front.is_empty() && guide.flatten().is_some() && !content.starts_with("---\n") { content = format!("{front}\n{content}"); }
    if content == normalized { return Ok(None); }
    if got.newline == configwrite::Newline::Mixed {
        return Err("seat guide: mixed newline styles; the file is left alone".into());
    }
    Ok(Some(content))
}

/// Page one of the constitution at `path`: its text up to the second `# ` heading, whole, or None when there is no file or
/// the page is over `max` characters. It is never cut: a start that cannot print it whole points at the file.
pub fn constitution_page_one(path: &Path, max: usize) -> Option<String> {
    if max == 0 { return None; }
    let raw = fleetd_infra::filecache::read_bounded(path, GUIDE_FILE_MAX_BYTES).ok()?;
    let text = std::str::from_utf8(&raw).ok()?.trim();
    let page = text.find("\n# ").map_or(text, |second| text[..second].trim_end());
    (!page.is_empty() && page.chars().count() <= max).then(|| page.to_owned())
}

/// The page [`PAGE_ONE_SLOT`] holds under these settings, empty when there is none.
fn page_one_slot(settings: &Map<String, Value>, global: &Path) -> String {
    let word = settings.get(CONSTITUTION_PATH_KEY).and_then(Value::as_str).unwrap_or("").trim();
    if word.is_empty() { return String::new(); }
    let user_home = global.parent().and_then(Path::parent).unwrap_or(global);
    let path = crate::home::expand_tilde(&word.replace("{global}", &global.to_string_lossy()), user_home);
    constitution_page_one(&path, CONSTITUTION_CHARS_DEFAULT).unwrap_or_default()
}

fn pinned_rule_tag(entry_type: &str, confidence: f64) -> String {
    match entry_type {
        "prior" if confidence >= 1.0 => "PREMISE".to_owned(),
        "prior" => format!("PRIOR {confidence:.2}"),
        "lexicon" => "TERM".to_owned(),
        "heuristic" => "MOVE".to_owned(),
        "reference" => "REF".to_owned(),
        _ => String::new(),
    }
}

fn unquote_fm_value(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        serde_json::from_str::<String>(s).unwrap_or_else(|_| s[1..s.len() - 1].to_owned())
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_owned()
    }
}

#[derive(Clone)]
struct PinnedRow {
    id: String,
    entry_type: String,
    statement: String,
    gloss: String,
    confidence: f64,
    status: String,
    stamp: String,
}

#[derive(Clone)]
struct CachedAlwaysRow {
    row: PinnedRow,
    valid_until: Option<String>,
    supersedes: Vec<String>,
}

/// Bounded per-file stat-keyed cache of parsed always-on store rows so `pinned_rules_slot`
/// neither re-reads 2800+ store `.md` files nor evicts hot entries from the shared 16k `FILE_CACHE`.
const PINNED_RULES_CACHE_MAX: usize = 8192;

struct CachedPinnedFile {
    tick: u64,
    stamp: FileStamp,
    default_type: &'static str,
    parsed: Option<CachedAlwaysRow>,
    /// It calls itself always-on, whatever `parsed` made of it.
    always: bool,
}

#[derive(Default)]
struct PinnedRulesCache {
    tick: u64,
    entries: HashMap<PathBuf, CachedPinnedFile>,
    /// Files the last front found not to call themselves always-on, by [`file_mark`].
    without_rule: HashSet<u64>,
}

/// One number for a file and its state.
fn file_mark(path: &Path, stamp: &FileStamp) -> u64 {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut h = DefaultHasher::new();
    (path, stamp).hash(&mut h);
    h.finish()
}

pub fn files_without_rule() -> Vec<u64> {
    let Ok(g) = pinned_rules_cache().lock() else { return Vec::new() };
    g.entries.iter().filter(|(_, e)| !e.always).map(|(path, e)| file_mark(path, &e.stamp)).collect()
}

pub fn hold_files_without_rule(marks: Vec<u64>) {
    if let Ok(mut g) = pinned_rules_cache().lock() { g.without_rule = marks.into_iter().take(PINNED_RULES_CACHE_MAX).collect(); }
}

static PINNED_RULES_CACHE: OnceLock<Mutex<PinnedRulesCache>> = OnceLock::new();

fn pinned_rules_cache() -> &'static Mutex<PinnedRulesCache> {
    PINNED_RULES_CACHE.get_or_init(|| {
        Mutex::new(PinnedRulesCache::default())
    })
}

fn read_store_md_no_cache(path: &Path) -> Option<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = fleetd_infra::fs::open_no_follow(path, &mut opts, true).ok()?; // fail-open-allow: unreadable/symlink store markdown is skipped identically to filecache::read_bounded
    let meta = file.metadata().ok()?; // fail-open-allow: stat failure skips this store markdown file
    if !meta.is_file() || meta.len() > GUIDE_FILE_MAX_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    std::io::Read::take(file, GUIDE_FILE_MAX_BYTES + 1).read_to_end(&mut buf).ok()?; // fail-open-allow: transient read error skips this store markdown file
    (buf.len() as u64 <= GUIDE_FILE_MAX_BYTES).then_some(buf)
}

fn cached_always_row(path: &Path, default_type: &'static str) -> Option<CachedAlwaysRow> {
    let meta = std::fs::symlink_metadata(path).ok()?; // fail-open-allow: missing/unreadable store markdown is skipped
    if !meta.file_type().is_file() || meta.len() > GUIDE_FILE_MAX_BYTES {
        return None;
    }
    let stamp = FileStamp::from_meta(&meta);
    let settled = stamp.settled();
    let cache = pinned_rules_cache();
    if settled {
        if let Ok(mut g) = cache.lock() {
            let hit = g
                .entries
                .get(path)
                .is_some_and(|e| e.stamp == stamp && e.default_type == default_type);
            if hit {
                g.tick = g.tick.wrapping_add(1);
                let tick = g.tick;
                if let Some(e) = g.entries.get_mut(path) {
                    e.tick = tick;
                    return e.parsed.clone();
                }
            }
        }
    }
    let (parsed, always) = if settled && cache.lock().is_ok_and(|g| g.without_rule.contains(&file_mark(path, &stamp))) {
        (None, false)
    } else {
        let raw = read_store_md_no_cache(path)?;
        let text = String::from_utf8_lossy(&raw);
        let always = declared_load_class(&text).as_deref() == Some("always");
        (std::str::from_utf8(&raw).ok().and_then(|t| parse_always_row_raw(t, default_type)), always)
    };
    if settled && FileStamp::of_file(path) == Some(stamp) {
        if let Ok(mut g) = cache.lock() {
            if !g.entries.contains_key(path) {
                while g.entries.len() >= PINNED_RULES_CACHE_MAX {
                    let Some(oldest) = g.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                        break;
                    };
                    g.entries.remove(&oldest);
                }
            }
            g.tick = g.tick.wrapping_add(1);
            let tick = g.tick;
            g.entries.insert(
                path.to_path_buf(),
                CachedPinnedFile { tick, stamp, default_type, parsed: parsed.clone(), always },
            );
        }
    }
    parsed
}

/// The frontmatter block of a store file: the text between the opening `---` fence and the next `\n---`.
fn frontmatter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

/// One frontmatter line as (trimmed key, raw value) split at the first ':', or None — the extraction
/// [`parse_always_row_raw`] applies to every field.
fn fm_field(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.trim().split_once(':')?;
    Some((k.trim(), v))
}

/// The `load_class` a file's frontmatter declares, the last `load_class` line winning as the field map does —
/// what the `always` scan in [`cached_always_row`] and [`parse_always_row_raw`] must agree on.
fn declared_load_class(text: &str) -> Option<String> {
    let mut found = None;
    for line in frontmatter(text)?.lines() {
        if let Some(("load_class", v)) = fm_field(line) {
            found = Some(unquote_fm_value(v));
        }
    }
    found
}

fn parse_always_row_raw(text: &str, default_type: &str) -> Option<CachedAlwaysRow> {
    if declared_load_class(text).as_deref() != Some("always") {
        return None;
    }
    let fm = frontmatter(text)?;
    let mut fields: BTreeMap<&str, String> = BTreeMap::new();
    for line in fm.lines() {
        let Some((key, v)) = fm_field(line) else { continue };
        if matches!(
            key,
            "id" | "type" | "statement" | "gloss" | "confidence" | "status" | "load_class" | "project" | "keywords" | "last_updated" | "stated_ts" | "valid_until" | "supersedes"
        ) {
            fields.insert(key, unquote_fm_value(v));
        }
    }
    if fields.get("load_class").map(String::as_str) != Some("always") {
        return None;
    }
    let status = fields.remove("status").unwrap_or_default();
    if !matches!(status.as_str(), "live" | "provisional") {
        return None;
    }
    let valid_until = fields.remove("valid_until").filter(|s| !s.is_empty());
    let explicit_project = fields.get("project").map(String::as_str).unwrap_or("").trim();
    if !explicit_project.is_empty() && explicit_project != "*" {
        return None;
    }
    if fields.get("keywords").is_some_and(|kw| kw.split(',').any(|c| c.trim().starts_with("project:") && c.trim() != "project:*")) {
        return None;
    }
    let id = fields.remove("id").filter(|s| !s.is_empty())?;
    let entry_type = fields.remove("type").filter(|s| !s.is_empty()).unwrap_or_else(|| default_type.to_owned());
    let statement = fields.remove("statement").unwrap_or_default();
    let gloss = fields.remove("gloss").unwrap_or_default();
    let confidence = fields.get("confidence").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    let stamp = fields
        .remove("last_updated")
        .filter(|s| !s.is_empty())
        .or_else(|| fields.remove("stated_ts"))
        .unwrap_or_default();
    let supersedes = fields
        .remove("supersedes")
        .map(|s| s.split(',').map(|x| x.trim().trim_start_matches(['[', '"']).trim_end_matches([']', '"']).to_owned()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    Some(CachedAlwaysRow {
        row: PinnedRow { id, entry_type, statement, gloss, confidence, status, stamp },
        valid_until,
        supersedes,
    })
}

/// Global always-on store rules for [`PINNED_RULES_SLOT`], formatted whole-or-nothing under `inject.pinned_budget`
/// identically to the prompt pinned lane. Reads the store's markdown files directly so `fleetd-seats` stays light
/// without depending on `fleetd-store`. Empty when the estate holds no global always-on rules.
fn pinned_rules_slot(settings: &Map<String, Value>, global: &Path) -> String {
    let now_iso = fleetd_infra::time::UtcTimestamp::now().map(|t| t.to_string()).unwrap_or_default();
    pinned_rules_slot_at(settings, global, &now_iso)
}

fn pinned_rules_slot_at(settings: &Map<String, Value>, global: &Path, now_iso: &str) -> String {
    if !global.is_dir() {
        return String::new();
    }
    let budget = settings
        .get("inject.pinned_budget")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64)))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_PINNED_BUDGET);
    let mut roots = vec![global.to_path_buf()];
    if let Ok(adopted) = std::env::var("FLEET_ADOPTED_DIR") {
        let p = PathBuf::from(adopted.trim());
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    let mut parsed = Vec::new();
    let mut superseded_ids = std::collections::BTreeSet::new();
    for root in &roots {
        for (dir, default_type) in [("premises", "prior"), ("heuristics", "heuristic"), ("lexicon", "lexicon"), ("references", "reference")] {
            let Ok(entries) = std::fs::read_dir(root.join(dir)) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                if let Some(cached) = cached_always_row(&path, default_type) {
                    if let Some(until) = cached.valid_until.as_deref() {
                        if !now_iso.is_empty() && until <= now_iso {
                            continue;
                        }
                    }
                    for sup in cached.supersedes {
                        let bare = sup.split_once(':').map_or(sup.as_str(), |(_, id)| id);
                        superseded_ids.insert(bare.to_owned());
                    }
                    parsed.push(cached.row);
                }
            }
        }
    }
    let mut seen_keys = std::collections::BTreeSet::new();
    let mut always: Vec<PinnedRow> = parsed
        .into_iter()
        .filter(|r| !superseded_ids.contains(&r.id) && seen_keys.insert((r.entry_type.clone(), r.id.clone())))
        .collect();
    if always.is_empty() {
        return String::new();
    }
    always.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.stamp.cmp(&a.stamp))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut lines = Vec::new();
    let mut dropped = Vec::new();
    let mut used = 0usize;
    let mut footer_owed = false;
    for e in always {
        let g = e.gloss.trim();
        let body = if !g.is_empty() { g } else { e.statement.trim() };
        let tag = pinned_rule_tag(&e.entry_type, e.confidence);
        let sep = if tag.is_empty() { "" } else { " " };
        let prov = if e.status == "provisional" { "[provisional] " } else { "" };
        let line = format!("{prov}{tag}{sep}{}: {body}", e.id);
        let len = line.chars().count();
        if used.saturating_add(len) <= budget {
            used += len;
            if !g.is_empty() && g != e.statement.trim() {
                footer_owed = true;
            }
            lines.push(line);
        } else {
            dropped.push(format!("{}:{}", e.entry_type, e.id));
        }
    }
    if lines.is_empty() && dropped.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n# Always-on standing rules\n\n");
    out.push_str(&lines.join("\n"));
    if footer_owed {
        out.push_str("\n[fleet] full text: fleet store get <type>:<id>");
    }
    if !dropped.is_empty() {
        let shown: Vec<&str> = dropped.iter().take(6).map(String::as_str).collect();
        let tail = if dropped.len() > shown.len() { format!(" (+{} more)", dropped.len() - shown.len()) } else { String::new() };
        out.push_str(&format!(
            "\n[fleet pinned] {} always-on rule(s) did NOT fit the {}B rule budget ({}B charged by {} delivered) and were NOT delivered: {}{} — gloss them shorter (fleet store gloss <id> --set TEXT) or they stay dark",
            dropped.len(), budget, used, lines.len(), shown.join(", "), tail
        ));
    }
    out.push('\n');
    out
}

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// The rules file one seat's program reads: where it is, the family whose guide goes in it (None for a Claude seat that names
/// none), the folder of the program's that must stand before a release writes there (a start makes it), and its front matter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target { pub path: PathBuf, pub family: Option<String>, pub home: PathBuf, front: &'static str }

/// Whether a rules file the Claude home `home` loads holds `words`. Claude Code loads the home's `CLAUDE.md` and every `.md`
/// of its `rules/` (Claude Code 2.1.348) into every session and every helper, so a helper there needs no second copy in its
/// recipe. The file is asked, not the seat's record: a home no seat is registered on gets no guide.
pub fn home_says(home: &Path, words: &str) -> bool {
    [CLAUDE_GUIDE, "CLAUDE.md"].iter().any(|leaf| configwrite::read_cached(&home.join(leaf)).is_ok_and(|got| got.content.contains(words)))
}

/// The rules file of a program that reads only so much of one, with that limit ([`crate::recipe::Family::rules_file_max`]).
pub fn limited_rules_file(record: &Map<String, Value>) -> Option<(PathBuf, usize)> {
    let max = crate::recipe::program_row(record)?.rules_file_max?;
    Some((Reads::default().target(record).ok()??.path, max))
}

/// The words of the rules sign for a guide its program cuts, and for one written after its agent started. Writing the file
/// again moves neither (crate::seatdots).
pub const CUT_GUIDE_WORDS: &str = "bytes over what";
pub const NEXT_START_WORDS: &str = "from its next start";

/// What a guide render reads of the estate: for one start, for every record of a release's pass, or for a reader that asks
/// whether a seat's file is current.
#[derive(Debug, Clone, Default)]
pub struct Reads {
    /// The selected culture's folder (crate::identity::culture_dir). None (it does not resolve) writes and removes nothing.
    pub culture: Option<PathBuf>,
    pub seed: Seed,
    pub user_home: PathBuf,
    /// `seats.native_family`, the family of a native seat whose record names none.
    pub native_family: Option<String>,
    /// The linked homes fleet manages (`door.hook_homes`), each followed once.
    pub estate: Vec<PathBuf>,
    /// The words of [`VENDOR_GUIDE_KEY`], and the folder their `{seatdir}` is under.
    pub vendor_files: Vec<String>,
    pub seats_dir: PathBuf,
    /// The settings slots a guide's text may name (crate::roles::slot_values).
    pub slots: BTreeMap<String, String>,
}

impl Reads {
    /// Lightweight `Reads` sufficient for [`Reads::target`] and [`Reads::owners_rules`] — skips
    /// culture discovery, constitution reads, and the global store scan so hot hook paths stay fast.
    pub fn for_target(settings: &Map<String, Value>, global: &Path) -> Reads {
        let fleet_home = global.parent().unwrap_or(global);
        let words = |key: &str| -> Vec<String> {
            settings
                .get(key)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default()
        };
        Reads {
            culture: None,
            seed: Seed::from_settings(settings),
            user_home: fleet_home.parent().unwrap_or(fleet_home).to_path_buf(),
            native_family: settings
                .get("seats.native_family")
                .and_then(Value::as_str)
                .map(str::to_owned),
            estate: crate::home::estate_homes(&words(crate::seathooks::HOOK_HOMES_KEY), fleet_home),
            vendor_files: words(VENDOR_GUIDE_KEY),
            seats_dir: global.join("seats"),
            slots: BTreeMap::new(),
        }
    }

    /// `settings` is a start's settings map; `release_root` the release whose shipped cultures are read, None the running one.
    pub fn read(settings: &Map<String, Value>, global: &Path, release_root: Option<&Path>) -> Reads {
        let mut out = Reads::for_target(settings, global);
        let mut slots = crate::roles::slot_values(settings);
        slots.insert(PAGE_ONE_SLOT.to_owned(), page_one_slot(settings, global));
        slots.insert(PINNED_RULES_SLOT.to_owned(), pinned_rules_slot(settings, global));
        out.culture = crate::identity::culture_dir(global, settings, release_root);
        out.slots = slots;
        out
    }

    /// What a start on the fleet at `global` reads (the shipped settings under the host's words).
    pub fn of(global: &Path) -> Result<Reads, String> {
        Ok(Reads::read(&crate::duty::start_settings_map(global)?, global, None))
    }

    pub fn target(&self, record: &Map<String, Value>) -> Result<Option<Target>, String> {
        let Some(mut target) = self.place(record) else { return Ok(None) };
        if text(record, "harness") != Some(crate::recipe::VENDOR_CLI) {
            target.home = crate::home::config_dir(&target.home, &self.estate, &self.user_home).map_err(|e| format!("seat guide: {e}"))?;
            target.path = self.claude_file(&target.home);
        } else if target.family.as_deref() == Some("agy") {
            if let Some(parent) = target.path.parent() {
                if std::fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
                    let shared_rules = self.user_home.join(".gemini/config/rules");
                    if let (Ok(p_real), Ok(s_real)) = (std::fs::canonicalize(parent), std::fs::canonicalize(&shared_rules)) {
                        if p_real == s_real {
                            if let Some(name) = target.path.file_name() {
                                target.path = p_real.join(name);
                            }
                        }
                    }
                }
            }
        }
        Ok(Some(target))
    }

    /// The file a Claude home's guide goes in: [`CLAUDE_GUIDE`], or `CLAUDE.md` for the owner's own home, which takes none, and
    /// for a home whose `rules` is a link or no folder: nothing is written through it.
    fn claude_file(&self, home: &Path) -> PathBuf {
        let md = home.join("CLAUDE.md");
        let place = real_place(&md);
        let owners = self.seed.imported(&md, &self.user_home).iter().chain([&self.user_home.join(".claude/CLAUDE.md")]).any(|own| real_place(own) == place);
        let folder = std::fs::symlink_metadata(home.join("rules")).map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |m| m.is_dir());
        if folder && !owners { home.join(CLAUDE_GUIDE) } else { md }
    }

    fn place(&self, record: &Map<String, Value>) -> Option<Target> {
        let harness = text(record, "harness")?;
        if harness == crate::recipe::VENDOR_CLI { return self.vendor_place(record); }
        if harness != crate::recipe::CLAUDE_NATIVE && harness != crate::recipe::CLAUDE_PROXY { return None; }
        let native = self.native_family.as_deref().filter(|_| harness == crate::recipe::CLAUDE_NATIVE);
        let home = PathBuf::from(text(record, "config_home")?);
        Some(Target { path: home.join(CLAUDE_GUIDE), family: text(record, "family").or(native).map(str::to_owned), home, front: "" })
    }

    fn vendor_place(&self, record: &Map<String, Value>) -> Option<Target> {
        if let Some(dir) = crate::recipe::pi_config_dir(record).map(PathBuf::from) {
            return Some(Target { path: dir.join("CLAUDE.md"), family: Some(text(record, "family").unwrap_or("pi").to_owned()), home: dir, front: "" });
        }
        let cli = text(record, "cli")
            .or_else(|| crate::recipe::program_row(record).and_then(|f| f.cli))
            .or_else(|| text(record, "family"))?;
        let (path, home) = if cli == "devin" {
            let home = PathBuf::from(text(record, "config_home")?);
            (home.join("devin").join("AGENTS.md"), home)
        } else {
            let path = self.vendor_file(record, cli)?;
            let home = path.parent()?.parent()?.to_path_buf();
            (path, home)
        };
        let front = FRONT_MATTER.iter().find(|(c, _)| *c == cli).map_or("", |(_, text)| *text);
        Some(Target { path, family: Some(cli.to_owned()), home, front })
    }

    /// The file [`VENDOR_GUIDE_KEY`] names for `cli`, as this seat's line launches it: under its literal `HOME=`, and for Grok
    /// under its `GROK_HOME=`, which stands for `~/.grok`.
    fn vendor_file(&self, record: &Map<String, Value>, cli: &str) -> Option<PathBuf> {
        let word = self.vendor_files.iter().filter_map(|w| w.split_once('=')).find(|(c, _)| c.trim() == cli)?.1.trim();
        if let Some(rest) = word.strip_prefix("{seatdir}/") {
            let seat = text(record, "seat")?;
            let own = crate::record::seat_dir(&self.seats_dir, seat).ok()?;
            let dir = if cli == "opencode" { crate::opencodestore::seat_folder(self.seats_dir.parent()?, &self.seats_dir, seat) } else { own };
            return Some(dir.join(rest));
        }
        let line = text(record, "agent_cmd").unwrap_or_default();
        if let Some(rest) = word.strip_prefix("~/.grok/") {
            let own = crate::recipe::launch_env(line).into_iter().find(|(name, dir)| name == "GROK_HOME" && dir.starts_with('/'));
            if let Some((_, dir)) = own { return Some(Path::new(&dir).join(rest)); }
        }
        let home = crate::foldcarry::launch_home(line).unwrap_or_else(|| self.user_home.clone());
        let path = crate::home::expand_tilde(word, &home);
        path.is_absolute().then_some(path)
    }

    /// The name of the guide a family's file holds: its own, or the default two families may share. A family with neither, and
    /// a culture that does not read, answer the family's name.
    pub fn guide_name(&self, family: &str) -> String {
        let guides = guides_dir(self.culture.as_deref()).flatten();
        seat_guide(guides.as_deref(), family).ok().flatten().map_or_else(|| family.to_owned(), |(name, _)| name)
    }

    /// Whether `path` is the owner's own rules file, which every seat loads and fleet writes no guide into.
    pub fn owners_rules(&self, path: &Path) -> bool {
        same_file(&self.user_home.join(".claude/CLAUDE.md"), path) || self.seed.imports_file(path, &self.user_home)
    }

    /// What the guide block of `target`'s file should hold: Some(guide or none) sets or removes it; None (no family, or a
    /// culture that does not read, which licenses no removal) leaves it as it stands.
    fn guide(&self, target: &Target) -> Result<Option<Option<String>>, String> {
        let (Some(family), Some(guides)) = (&target.family, guides_dir(self.culture.as_deref())) else { return Ok(None) };
        if self.owners_rules(&target.path) { return Ok(Some(None)); }
        let (Some((name, said)), Some(culture)) = (seat_guide(guides.as_deref(), family)?, &self.culture) else { return Ok(Some(None)) };
        crate::roles::fill_text(culture, &self.slots, &said).map(|t| Some(Some(t))).map_err(|e| format!("seat guide {name}.md: {e}"))
    }

    /// A start writes `record`'s program no guide at all: the culture carries none for it, or nothing names its file.
    /// False when that cannot be told.
    pub fn writes_none(&self, record: &Map<String, Value>) -> bool {
        match self.target(record) {
            Ok(Some(target)) => matches!(self.guide(&target), Ok(Some(None))),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    pub fn render(&self, record: &Map<String, Value>, seeded: bool, backups: Option<&Path>) -> Result<Option<PathBuf>, String> {
        let is_claude = matches!(text(record, "harness"), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY));
        let Some(target) = self.target(record)? else { return Ok(None) };
        let guide = self.guide(&target)?;
        let guide = guide.as_ref().map(|g| g.as_deref());
        let md = target.home.join("CLAUDE.md");
        let seed = if seeded && is_claude { self.seed.for_file(&md, target.family.as_deref(), &self.user_home) } else { None };
        if !is_claude || md == target.path { return self.put(&target.path, guide, seed.as_ref(), target.front, backups); }
        let wrote = self.put(&target.path, guide, None, target.front, backups)?;
        if self.owners_rules(&md) { return Ok(wrote); }
        let cleared = self.put(&md, guide.map(|_| None), seed.as_ref(), "", backups).map_err(|why| format!("{}: {why}", md.display()))?;
        Ok(wrote.or(cleared))
    }

    /// [`render_file`], its folder made first; a file with nothing to hold is not made.
    fn put(&self, path: &Path, guide: Option<Option<&str>>, seed: Option<&Seed>, front: &str, backups: Option<&Path>) -> Result<Option<PathBuf>, String> {
        let absent = matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        if seed.is_none() && guide.is_none_or(|g| g.is_none() && absent) { return Ok(None); }
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            if backups.is_none() { return Ok(Some(path.to_path_buf())); }
            // A folder of the seat's own is made private, as every writer of one makes it.
            if parent.starts_with(&self.seats_dir) && !self.seats_dir.as_os_str().is_empty() {
                crate::home::create_private_dir(parent).map_err(|e| format!("seat guide: {e}"))?;
            } else {
                std::fs::create_dir_all(parent).map_err(|e| format!("seat guide: {}: {e}", parent.display()))?;
            }
        }
        render_file(path, guide, seed, front, backups)
    }

    /// The file `record`'s guide is in, None while there is none: for a reader that says where it is.
    pub fn held(&self, record: &Map<String, Value>) -> Option<PathBuf> {
        let path = self.target(record).ok()??.path;
        configwrite::read_cached(&path).is_ok_and(|got| got.content.contains(GUIDE_BEGIN)).then_some(path)
    }

    /// Why `record`'s program does not start with the selected culture's guide, None when it does or the seat gets none: what
    /// a render would change, or an OpenCode config that does not list the file.
    pub fn fault(&self, record: &Map<String, Value>) -> Option<String> {
        let path = match self.target(record) {
            Ok(target) => target?.path,
            Err(why) => return Some(why),
        };
        match self.render(record, false, None) {
            Err(why) => Some(why),
            Ok(Some(old)) if old != path => Some(format!("{} holds an old guide beside the current one in {}", old.display(), path.display())),
            Ok(Some(_)) if std::fs::symlink_metadata(&path).is_err() => Some(format!("no guide at {}", path.display())),
            Ok(Some(_)) => Some(format!("{} does not hold the selected culture's guide", path.display())),
            Ok(None) => {
                if !path.is_file() || text(record, "harness") != Some(crate::recipe::VENDOR_CLI) || !path.starts_with(&self.seats_dir) { return None; }
                if text(record, "cli").or_else(|| crate::recipe::program_row(record).and_then(|f| f.cli)) != Some("opencode") { return None; }
                let config = path.with_file_name("opencode.json");
                let doc: Option<Value> = fleetd_infra::filecache::read_bounded(&config, GUIDE_FILE_MAX_BYTES)
                    .ok()
                    .and_then(|bytes| fleetd_infra::json::decode(&bytes).ok());
                let listed = doc.as_ref().and_then(|d| d.get("instructions")).and_then(Value::as_array)
                    .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|p| Path::new(p) == path));
                (!listed).then(|| format!("{} does not list {}; the seat's next start does", config.display(), path.display()))
            }
        }
    }
}

#[cfg(test)]
mod pinned_rules_cache_tests {
    use super::*;

    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok()))
            .unwrap_or(0)
    }

    #[cfg(target_os = "linux")]
    // danger: stuck: guide::pinned_rules_slot walks all 2800+ store markdown files via FILE_CACHE on every /seats build and 25+ times per seat-harness dots remedy pass, thrashing the 16k FILE_CACHE and reading 10+ MB per call.
    #[test]
    fn pinned_rules_slot_caches_settled_files_without_polluting_filecache() {
        let dir = std::env::temp_dir().join(format!("fleet-guide-pinned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let premises = dir.join("premises");
        std::fs::create_dir_all(&premises).unwrap();
        for i in 0..250 {
            let body = if i < 5 {
                format!("---\nid: rule-{i}\ntype: prior\nconfidence: 1.0\nstatus: live\nload_class: always\nstatement: keep rule {i}\n---\nbody\n")
            } else {
                format!("---\nid: note-{i}\ntype: prior\nstatus: live\nload_class: on_demand\nstatement: quiet {i}\n---\n{}\n", "x".repeat(512))
            };
            std::fs::write(premises.join(format!("item-{i:03}.md")), body).unwrap();
        }
        let target = dir.join("outside.md");
        std::fs::write(&target, "---\nid: leak\ntype: prior\nconfidence: 1.0\nstatus: live\nload_class: always\nstatement: nope\n---\n").unwrap();
        std::os::unix::fs::symlink(&target, premises.join("link.md")).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let settings = Map::new();
        let first = pinned_rules_slot(&settings, &dir);
        assert!(first.contains("rule-0") && first.contains("rule-4") && !first.contains("leak"), "cold slot: {first}");
        let held_for_dir = pinned_rules_cache()
            .lock()
            .unwrap()
            .entries
            .keys()
            .filter(|p| p.starts_with(&premises))
            .count();
        assert_eq!(held_for_dir, 250, "all 250 settled regular store files must be cached in PINNED_RULES_CACHE");

        let r0 = thread_rchar();
        for _ in 0..20 {
            assert_eq!(pinned_rules_slot(&settings, &dir), first);
        }
        let warm_rchar = thread_rchar().saturating_sub(r0);
        assert!(warm_rchar < 32 * 1024, "20 warm pinned_rules_slot calls must stay < 32 KiB rchar, read {warm_rchar} B");

        // Mutations: edit, add, remove, and valid_until expiry without file rewrite.
        let edited = "---\nid: rule-0\ntype: prior\nconfidence: 1.0\nstatus: live\nload_class: always\nstatement: edited zero\n---\n";
        std::fs::write(premises.join("item-000.md"), edited).unwrap();
        assert!(pinned_rules_slot(&settings, &dir).contains("edited zero"));
        std::fs::remove_file(premises.join("item-004.md")).unwrap();
        assert!(!pinned_rules_slot(&settings, &dir).contains("rule-4"));
        std::fs::write(
            premises.join("expiring.md"),
            "---\nid: exp-1\ntype: prior\nconfidence: 1.0\nstatus: live\nload_class: always\nvalid_until: 2099-01-01T00:00:00Z\nstatement: soon gone\n---\n",
        ).unwrap();
        let _clk2 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        assert!(pinned_rules_slot_at(&settings, &dir, "2098-12-31T23:59:59Z").contains("exp-1"));
        assert!(!pinned_rules_slot_at(&settings, &dir, "2099-01-02T00:00:00Z").contains("exp-1"), "valid_until must expire live on cached entry");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `always` flag the cache carries and whether the row parsed, by file name.
    fn verdict(premises: &Path, name: &str) -> Option<(bool, bool)> {
        let path = premises.join(name);
        pinned_rules_cache().lock().unwrap().entries.get(&path).map(|e| (e.parsed.is_some(), e.always))
    }

    /// The `always` scan and [`parse_always_row_raw`] must read `load_class` the same way: a frontmatter
    /// `load_class : always` (space before the colon) the parser accepts must also call itself always-on, or the
    /// file is carried in `without_rule` and its rule drops on every later front.
    #[test]
    fn the_always_flag_and_the_parser_read_load_class_the_same_way() {
        let dir = std::env::temp_dir().join(format!("fleet-guide-always-class-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let premises = dir.join("premises");
        std::fs::create_dir_all(&premises).unwrap();
        let rule = |name: &str, load_class: &str, body: &str| {
            format!("---\nid: {name}\ntype: prior\nconfidence: 1.0\nstatus: live\n{load_class}\nstatement: rule of {name}\n---\n{body}")
        };
        std::fs::write(premises.join("spaced.md"), rule("spaced", "load_class : always", "the body says load_class: on_demand\n")).unwrap();
        std::fs::write(premises.join("plain.md"), rule("plain", "load_class: always", "")).unwrap();
        std::fs::write(premises.join("draft.md"), rule("drafted", "load_class: draft", "")).unwrap();
        std::fs::write(premises.join("draft-spaced.md"), rule("drafted-spaced", "load_class : draft", "")).unwrap();
        std::fs::write(premises.join("body-only.md"), rule("body-only", "load_class: on_demand", "a body line\nload_class: always\n")).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let settings = Map::new();
        let first = pinned_rules_slot(&settings, &dir);
        assert!(first.contains("rule of spaced") && first.contains("rule of plain"), "first front: {first}");
        assert!(!first.contains("rule of drafted") && !first.contains("rule of body-only"), "first front: {first}");

        assert_eq!(verdict(&premises, "spaced.md"), Some((true, true)), "load_class : always parses and calls itself always-on");
        assert_eq!(verdict(&premises, "plain.md"), Some((true, true)), "load_class: always parses and calls itself always-on");
        assert_eq!(verdict(&premises, "draft.md"), Some((false, false)));
        assert_eq!(verdict(&premises, "draft-spaced.md"), Some((false, false)));
        assert_eq!(verdict(&premises, "body-only.md"), Some((false, false)), "a body line is no frontmatter declaration");

        // The carry itself: held as rule-less, an always-on file's rule is gone on the next front.
        let marks = files_without_rule();
        let mark = |name: &str| {
            let path = premises.join(name);
            file_mark(&path, &FileStamp::of_file(&path).unwrap())
        };
        assert!(!marks.contains(&mark("spaced.md")), "an always-on file is never carried as rule-less");
        assert!(marks.contains(&mark("draft.md")), "a file that does not call itself always-on is carried");
        hold_files_without_rule(marks);
        for name in ["spaced.md", "plain.md"] {
            pinned_rules_cache().lock().unwrap().entries.remove(&premises.join(name));
        }
        let second = pinned_rules_slot(&settings, &dir);
        assert!(second.contains("rule of spaced") && second.contains("rule of plain"), "the next front still delivers them: {second}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
