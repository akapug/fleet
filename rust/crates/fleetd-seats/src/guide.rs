//! THE GUIDE is the culture's `seat-guides/<family>.md` (the culture's `carries.seat_guides`), else its
//! `seat-guides/default.md`, with the shared text its `{{name}}` slots name filled as a role's prompt is (crate::roles
//! `fill_text`), placed between two markers. Text outside the markers is the user's and is kept byte for byte; the last
//! block keeps its place and older managed blocks are removed. Neither file means no guide, and an existing block is taken away.
//!
//! WHERE IT GOES is the file the seat's own program reads at every start: - a Claude seat: [`CLAUDE_GUIDE`], a file
//! of fleet's own in its config home's `rules/`, every `.md` of which Claude Code (2.1.348) loads beside
//! `CLAUDE.md`. `CLAUDE.md` itself is another program's to write: Orca writes an account profile's over with one
//! import line at every Claude start, and the guide that stood in it was gone. A render takes the block an older
//! fleet left there out. A home whose `rules` is a link (Orca links it to the user's) keeps its guide in
//! `CLAUDE.md`, since every session of his reads what is behind the link; - Devin: `<config_home>/devin/AGENTS.md`;
//! - pi: the `CLAUDE.md` of the `--config-dir` its launch line names, which its seat extension loads (pi's own
//! context files are off in a seat, so an AGENTS.md in its agent dir is never read); - any other vendor CLI: the
//! file [`VENDOR_GUIDE_KEY`] names for it. One file may serve every seat of a CLI on the host. agy skips a rules
//! file with no front matter, so fleet writes it ([`FRONT_MATTER`]); OpenCode reads the file because its
//! `opencode.json` lists it (crate::vendor_trust `ensure_opencode_config`): an `AGENTS.md` there would stand in for
//! the owner's own rules, which OpenCode reads only when that file is absent.
//!
//! Beside the seats' files, a release's pass keeps the fleet's tool guide between its own two marks in [`TOOL_GUIDE_FILE`]
//! ([`keep_tool_guide`]); a file without the marks is never written.
//!
//! A CLI with no word, a family the record does not bind and a Devin seat with no config home get nothing written, and no
//! guide ever goes in the owner's own rules file, whichever seat's home it is in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite::{self, Unsaved};
use serde_json::{Map, Value};

pub const GUIDE_BEGIN: &str =
    "<!-- fleet seat guide: begin. fleet replaces everything down to the end marker from culture/fleet/seat-guides/ -->";
pub const GUIDE_END: &str = "<!-- fleet seat guide: end -->";
const GUIDES_PART: &str = "seat-guides";

pub const RULES_HEADER_KEY: &str = "seat.rules_header";
pub const RULES_FEEDBACK_KEY: &str = "seat.rules_feedback";
pub const RULES_IMPORTS_KEY: &str = "seat.rules_imports";
pub const RULES_SKIP_KEY: &str = "seat.rules_imports_skip_families";
/// The file each vendor CLI's guide goes in, one `<cli>=<file>` word each: `~` is the home the seat's line launches in and
/// `{seatdir}` the seat's folder under the fleet's seats root.
pub const VENDOR_GUIDE_KEY: &str = "seats.vendor_cli_guide_file";
/// The file of fleet's own a Claude home's guide goes in.
pub const CLAUDE_GUIDE: &str = "rules/fleet-seat-guide.md";
/// The constitution a start points at, and the most characters of its page one a start prints whole.
pub const CONSTITUTION_PATH_KEY: &str = "chat.join_constitution_path";
pub const CONSTITUTION_CHARS_KEY: &str = "chat.join_constitution_chars";
/// The guide slot that holds page one, for a program that reads no context from its session start.
pub const PAGE_ONE_SLOT: &str = "constitution_page_one";
/// The programs whose shipped guides name [`PAGE_ONE_SLOT`]: their guide file outlives a compaction, so no start gives them
/// the page a second time.
pub const PAGE_ONE_IN_GUIDE: [&str; 2] = ["grok", "opencode"];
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
        Seed { header: lines(RULES_HEADER_KEY).join("\n"), lines: lines(RULES_FEEDBACK_KEY), imports: lines(RULES_IMPORTS_KEY),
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

pub const TOOL_GUIDE_FILE: &str = ".codex/AGENTS.md";
/// The setting that holds that guide's words.
pub const TOOL_GUIDE_KEY: &str = "culture.tool_guide";
/// The setting that holds what stands around them in this one file (its heading and report line), `{guide}` for the words.
pub const TOOL_GUIDE_FRAME_KEY: &str = "culture.tool_guide_frame";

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
// writes: ~/.codex/AGENTS.md, only between the tool guide's two marks, in a file that has them; named culture.tool_guide_frame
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
    let max = settings.get(CONSTITUTION_CHARS_KEY).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    constitution_page_one(&path, max).unwrap_or_default()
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
    /// `settings` is a start's settings map; `release_root` the release whose shipped cultures are read, None the running one.
    pub fn read(settings: &Map<String, Value>, global: &Path, release_root: Option<&Path>) -> Reads {
        let fleet_home = global.parent().unwrap_or(global);
        let words = |key: &str| -> Vec<String> {
            settings.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
        };
        let mut slots = crate::roles::slot_values(settings);
        slots.insert(PAGE_ONE_SLOT.to_owned(), page_one_slot(settings, global));
        Reads {
            culture: crate::identity::culture_dir(global, settings, release_root),
            seed: Seed::from_settings(settings),
            user_home: fleet_home.parent().unwrap_or(fleet_home).to_path_buf(),
            native_family: settings.get("seats.native_family").and_then(Value::as_str).map(str::to_owned),
            estate: crate::home::estate_homes(&words(crate::seathooks::HOOK_HOMES_KEY), fleet_home),
            vendor_files: words(VENDOR_GUIDE_KEY),
            seats_dir: global.join("seats"),
            slots,
        }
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
            return Some(crate::record::seat_dir(&self.seats_dir, text(record, "seat")?).ok()?.join(rest));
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
