//! REALM TURNINGS: the page of what has turned in a seat's realm, named in the record of its keeper
//! (`turnings_file`, beside `best_ever`) and carried through every compaction and fold like his owner words.
//!
//! The keeper writes the page, one line when something of its realm turns, the dearest first. This module only reads it:
//! `<= 6000 chars` from the top, cut at a whole line, so what is carried is whole lines and the dearest line is never the one
//! left out. A seat that names no page, or one that does not read (gone, a folder, not text), is carried as before.
//!
//! Read by the compaction carry (fleetd-hooks powercompact, beside [`crate::best`]) and the fold notice (duty/folding.rs).

use serde_json::{Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The record field that names the page: an absolute or `~/` path, or a name under the first journal folder.
pub const FIELD: &str = "turnings_file";
/// The characters of the page that ride a carry, from its top.
pub const MAX_CHARS: usize = 6000;
/// What the heading starts with, and what a pointer finds the page's path after.
pub const HEAD_START: &str = "REALM TURNINGS (";
const HEAD_END: &str = ", dearest first, <= 6000 chars):";

/// `compaction.fold_journal_dirs` (crate::fold::JOURNAL_DIRS_SETTING): a page named without a folder is read from the first.
fn journal_dir(setting: Option<&Value>, home: &Path) -> Option<PathBuf> {
    let first = setting?.as_array()?.iter().find_map(Value::as_str).filter(|d| !d.trim().is_empty())?;
    Some(fleetd_infra::fs::configwrite::expand_path(first, Some(home)))
}

/// Where the record's page is: the name as an absolute path, `~/` under `home`, else under the first journal folder.
pub fn resolve(file: &str, journal_dirs: Option<&Value>, home: &Path) -> Option<PathBuf> {
    let path = fleetd_infra::fs::configwrite::expand_path(file.trim(), Some(home));
    if path.is_absolute() {
        return Some(path);
    }
    journal_dir(journal_dirs, home).map(|dir| dir.join(path))
}

/// The top of `text` that fits `max` characters, whole lines only (a first line that alone is too long is cut at a
/// character), and how many lines were left out.
pub fn top(text: &str, max: usize) -> (String, usize) {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let (mut kept, mut used) = (0, 0);
    for line in &lines {
        let next = used + line.chars().count() + usize::from(kept > 0);
        if next > max {
            break;
        }
        used = next;
        kept += 1;
    }
    if kept == 0 {
        return (lines.first().map_or_else(String::new, |l| l.chars().take(max).collect()), lines.len().saturating_sub(1));
    }
    (lines[..kept].join("\n"), lines.len() - kept)
}

/// The page at `path`, read at most `MAX_CHARS` characters deep; None when it is not a readable, non-empty regular file.
fn read(path: &Path) -> Option<String> {
    // fail-open-allow: a page that is gone or does not read carries nothing, and a seat is carried as before
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // Four bytes a character at most: the top of a page needs no more, whatever the file's size.
    let mut bytes = Vec::new();
    file.take(u64::try_from(MAX_CHARS * 4 + 4).ok()?).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

/// The block a record's page makes, "" when it names none or the page is empty or does not read.
pub fn carried_from(record: &Map<String, Value>, journal_dirs: Option<&Value>, home: &Path) -> String {
    let Some(file) = record.get(FIELD).and_then(Value::as_str).filter(|f| !f.trim().is_empty()) else { return String::new() };
    let Some(path) = resolve(file, journal_dirs, home) else { return String::new() };
    let Some(text) = read(&path) else { return String::new() };
    let (page, left) = top(&text, MAX_CHARS);
    let more = if left == 0 { String::new() } else { format!("\n({left} more line(s) past {MAX_CHARS} chars; the whole page: {})", path.display()) };
    format!("{HEAD_START}{}{HEAD_END}\n{page}{more}", path.display())
}

/// `seat`'s page block off its record; "" for none. A record that does not read carries no page (BEST EVER says that case).
pub fn carried(global_dir: &Path, state_root: &Path, seat: &str, journal_dirs: Option<&Value>) -> String {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    match crate::best::record(global_dir, state_root, seat) {
        Ok(Some(record)) => carried_from(&record, journal_dirs, &home),
        _ => String::new(),
    }
}

/// The one line that stands for a page with no room in an answer, naming where it is; "" when `block` holds no page.
pub fn pointer(block: &str) -> String {
    let Some(from) = block.find(HEAD_START) else { return String::new() };
    let rest = &block[from + HEAD_START.len()..];
    let path = rest.find(HEAD_END).map_or("", |end| &rest[..end]);
    format!("REALM TURNINGS: your realm page did not fit beside the owner's words here; read it now: {path}")
}
