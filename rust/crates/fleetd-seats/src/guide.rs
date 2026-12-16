//! A seat's family guide, rendered at every launch, and at every green release flip (duty/lifecycle.rs `guides_sync_in`), into the always-on rules file its CLI reads (gen3 fleetd/seatconfig.py
//! `seat_guide`, `with_guide`, `plan_guide`, `apply_guide`, `render_guide`, `_render_vendor_guide`, lines 300-450 at
//! a760f49072; called from fleetd/seats/verbs.py `_start` and `fleet launch` after `prepare_home`).
//!
//! THE GUIDE is the culture's `seat-guides/<family>.md` (the culture's `carries.seat_guides`), else its
//! `seat-guides/default.md`, with the shared text its `{{name}}` slots name filled as a role's prompt is (crate::roles
//! `fill_text`), placed between two markers. Text outside the markers is the user's and is kept byte for byte; the last
//! block keeps its place and older managed blocks are removed. Neither file means no guide, and an existing block is taken away.
//!
//! WHERE IT GOES is the file the seat's own program reads at every start:
//! - a Claude seat: [`CLAUDE_GUIDE`], a file of fleet's own in its config home's `rules/`, every `.md` of which Claude Code
//!   (2.1.348) loads beside `CLAUDE.md`. `CLAUDE.md` itself is another program's to write: Orca writes an account profile's
//!   over with one import line at every Claude start, and the guide that stood in it was gone. A render takes the block an
//!   older fleet left there out. A home whose `rules` is a link (Orca links it to the user's) keeps its guide in `CLAUDE.md`,
//!   since every session of his reads what is behind the link;
//! - Devin: `<config_home>/devin/AGENTS.md` (the dir its `XDG_CONFIG_HOME` names, where `devin rules show AGENTS` lists it
//!   always-on, measured 11-23);
//! - pi: the `CLAUDE.md` of the `--config-dir` its launch line names, which its seat extension loads (pi's own context files
//!   are off in a seat, so an AGENTS.md in its agent dir is never read);
//! - any other vendor CLI: the file [`VENDOR_GUIDE_KEY`] names for it. One file may serve every seat of a CLI on the host.
//!   agy skips a rules file with no front matter, so fleet writes it ([`FRONT_MATTER`]); OpenCode reads the file because its
//!   `opencode.json` lists it (crate::vendor_trust `ensure_opencode_config`): an `AGENTS.md` there would stand in for the
//!   owner's own rules, which OpenCode reads only when that file is absent.
//!
//! A CLI with no word, a family the record does not bind and a Devin seat with no config home get nothing written, and no
//! guide ever goes in the owner's own rules file, whichever seat's home it is in.
//!
//! WHY (12-13, family-culture-parity G5): gen5 shipped no port of this render, so every guide stood at the last gen3 launch:
//! the Devin seats' AGENTS.md (11-29, 12-03) still told them to land "by plain git per AGENTS.md", and the codex homes'
//! blocks lacked the assistant-tool prebug line the culture added after the cutover.
//!
//! THE SEAT RULES SEED goes in a Claude seat's `CLAUDE.md` at a start (gen2 fleet/seat_launch_assets.py `_seed_seat_rules`,
//! `RULES_HEADER` :3640, setting `seat.rules_imports`): a config home's `CLAUDE.md` that is absent, or that lacks one of
//! `seat.rules_imports`, gets the lines it lacks of the seed (`seat.rules_header` on a new file only, then
//! `seat.rules_feedback` and each import) ahead of any guide block, so a proxy seat loads the owner's rules and says where
//! fleet feedback goes. A file that carries every import is not touched by it; the seat's own lines are kept; a family
//! `seat.rules_imports_skip_families` names (gen2's lite profile, task/11204) gets no import; and the owner's own rules
//! file, the one an import points at, is never seeded. Gen3's `plan_guide` minted no import (divergence
//! `seat-rules-seed-at-launch`); 12-14 a seat home with no CLAUDE.md loaded neither until a hand copy (Meta 08:51Z gate 10).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite;
use serde_json::{Map, Value};

/// The begin marker a rendered file carries: it names where guides come from, not which culture (gen3 `GUIDE_BEGIN`).
pub const GUIDE_BEGIN: &str =
    "<!-- fleet seat guide: begin. fleet replaces everything down to the end marker from culture/fleet/seat-guides/ -->";
/// The end marker (gen3 `GUIDE_END`).
pub const GUIDE_END: &str = "<!-- fleet seat guide: end -->";
/// The culture part that holds the guides when its `culture.json` names none (gen3 culturepaths `LAYOUT`).
const GUIDES_PART: &str = "seat-guides";

/// The seed's settings (gen2 `RULES_HEADER`, `seat_catalog.FEEDBACK_RULE`, `seat.rules_imports`, the lite profile's
/// `exclude_rules`), each read from the start's settings map (shipped default under the host's words).
pub const RULES_HEADER_KEY: &str = "seat.rules_header";
/// The line that says where fleet feedback goes (gen2 `seat_catalog.FEEDBACK_RULE`).
pub const RULES_FEEDBACK_KEY: &str = "seat.rules_feedback";
/// The import lines every seat's rules file carries (gen2 `seat.rules_imports`).
pub const RULES_IMPORTS_KEY: &str = "seat.rules_imports";
/// The families whose seats get no import (gen2's lite `exclude_rules`): a small window the owner's rules would fill.
pub const RULES_SKIP_KEY: &str = "seat.rules_imports_skip_families";
/// The file each vendor CLI's guide goes in, one `<cli>=<file>` word each: `~` is the home the seat's line launches in and
/// `{seatdir}` the seat's folder under the fleet's seats root.
pub const VENDOR_GUIDE_KEY: &str = "seats.vendor_cli_guide_file";
/// The file of fleet's own a Claude home's guide goes in.
pub const CLAUDE_GUIDE: &str = "rules/fleet-seat-guide.md";
/// The guide of a family with no file of its own.
const DEFAULT_GUIDE: &str = "default";
/// The front matter a CLI needs at the top of a rules file to read it, by CLI. agy 1.5.32 skips a file in its rules folder that
/// has none, and says nothing (measured 12-16).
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

/// `text` with the seed's missing lines in it (gen2 `_seed_seat_rules`). `absent`: the file does not exist. A file that
/// exists and carries every import is returned as it is. Otherwise each standing line and import the file lacks (a whole
/// line, trailing blanks aside) is written, after the header when the file is new or holds nothing of the seat's own (empty,
/// or fleet's guide alone), ahead of the first
/// guide block (after the last line of the seat's own text above it), else at the end. Every other byte stays.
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

/// The marker at `at` (a line start), as gen3's `(?m)^<!-- (\w+) seat guide: (begin\.[^\n]*?|end) -->` reads it.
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

/// The managed blocks' byte spans, or why the markers are left alone (gen3 `_guide_blocks`): a marker with other text on
/// its line, or begin and end markers that do not pair up, is never guessed at.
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

/// `text` with the guide's block in it (gen3 `with_guide`): the last block is replaced where it stands, older blocks are
/// removed, a file with none gets the block appended after one blank line, and no guide removes every block.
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

/// The folder the selected culture keeps its seat guides in (`carries.seat_guides`, else `seat-guides` when present on a
/// manifest-less culture): None when no culture folder resolves (a failed read, which licenses no removal), Some(None)
/// when the culture carries no guides (gen3 `culturepaths.py:115`).
pub fn guides_dir(culture: Option<&Path>) -> Option<Option<PathBuf>> {
    let dir = culture?;
    let part = match fleetd_infra::fs::read_regular(&dir.join("culture.json")) {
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

/// The name and text of the guide a family gets (gen3 `seat_guide`): its own file's, else the culture's default, else None.
fn seat_guide(guides: Option<&Path>, family: &str) -> Result<Option<(String, String)>, String> {
    if !valid_family(family) { return Err("invalid seat guide family".into()); }
    let Some(dir) = guides else { return Ok(None) };
    if !dir.is_dir() { return Err(format!("seat guide source directory is absent: {}", dir.display())); }
    for name in [family, DEFAULT_GUIDE] {
        let got = configwrite::read(&dir.join(format!("{name}.md"))).map_err(|e| format!("seat guide source: {e}"))?;
        if got.exists { return Ok(Some((name.to_owned(), got.content.trim_matches('\n').to_owned()))); }
    }
    Ok(None)
}

/// Render one file's seed and guide block (gen3 `plan_guide` + `apply_guide`, gen2 `_seed_seat_rules`): -> the path when it
/// was written, None when it already held both. `guide` None leaves the block as it stands; Some(None) removes it, before the
/// seed goes in. The
/// config writer refuses links, nonregular files and a file that changed under the read. `backups` None is a dry run: the
/// path that would be written, or the refusal, and no byte written. `front` heads a file that holds a guide and starts with no
/// front matter of its own.
fn render_file(path: &Path, guide: Option<Option<&str>>, seed: Option<&Seed>, front: &str, backups: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let got = configwrite::read(path).map_err(|e| format!("seat guide: {e}"))?;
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
    let Some(backups) = backups else { return Ok(Some(path.to_path_buf())) };
    configwrite::write(path, &content, &got.revision, "markdown", backups).map(|w| Some(w.path)).map_err(|e| format!("seat guide: {e}"))
}

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// The rules file one seat's program reads: where it is, the family whose guide goes in it (None for a Claude seat that names
/// none), the folder of the program's that must stand before a release writes there (a start makes it), and its front matter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target { pub path: PathBuf, pub family: Option<String>, pub home: PathBuf, front: &'static str }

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
        Reads {
            culture: crate::identity::culture_dir(global, settings, release_root),
            seed: Seed::from_settings(settings),
            user_home: fleet_home.parent().unwrap_or(fleet_home).to_path_buf(),
            native_family: settings.get("seats.native_family").and_then(Value::as_str).map(str::to_owned),
            estate: crate::home::estate_homes(&words(crate::seathooks::HOOK_HOMES_KEY), fleet_home),
            vendor_files: words(VENDOR_GUIDE_KEY),
            seats_dir: global.join("seats"),
            slots: crate::roles::slot_values(settings),
        }
    }

    /// What a start on the fleet at `global` reads (the shipped settings under the host's words).
    pub fn of(global: &Path) -> Result<Reads, String> {
        Ok(Reads::read(&crate::duty::start_settings_map(global)?, global, None))
    }

    /// The file `record`'s guide goes in, a Claude home's estate link followed once (`door.hook_homes`, gen3
    /// `seatconfig.py:141` `seat_config_dir`) so the writer opens its real parent; None for a seat that gets nothing written.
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
        // gen3 seathooks.vendor_cli -> procs.vendor_comm (via recipe::family_of): a live vendor-CLI seat's record carries its own
        // family id with no `cli` field and names the vendor's command in `agent_cmd`.
        let cli = text(record, "cli")
            .or_else(|| crate::recipe::family_of(record).and_then(|f| f.cli))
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

    /// Render `record`'s guide into its program's file (gen3 verbs.py `_start`, after admission and before the pane): the first
    /// path written, None when every file already held its text or the seat gets none. A Claude seat's `CLAUDE.md` is written
    /// after it: the guide block goes when the guide is in a file of its own, and `seeded` puts in the seed ([`Seed::for_file`],
    /// [`with_seed`]), family or not. `backups` None is a dry run: the path a render would write, nothing touched.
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
        configwrite::read(&path).is_ok_and(|got| got.content.contains(GUIDE_BEGIN)).then_some(path)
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
                if text(record, "cli").or_else(|| crate::recipe::family_of(record).and_then(|f| f.cli)) != Some("opencode") { return None; }
                let config = path.with_file_name("opencode.json");
                let doc: Option<Value> = fleetd_infra::fs::read_regular(&config).ok().and_then(|bytes| fleetd_infra::json::decode(&bytes).ok());
                let listed = doc.as_ref().and_then(|d| d.get("instructions")).and_then(Value::as_array)
                    .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|p| Path::new(p) == path));
                (!listed).then(|| format!("{} does not list {}; the seat's next start does", config.display(), path.display()))
            }
        }
    }
}
