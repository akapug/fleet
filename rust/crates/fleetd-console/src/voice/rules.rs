
use std::path::Path;
use std::sync::Arc;

pub(crate) const SHIPPED: &str = include_str!("one_loop_page.txt");
pub(crate) const FILE: &str = "voice-talk-rules.md";
const MAX_BYTES: u64 = 24 * 1024;
const FIRST_LINE: &str = "written-against: sha256:";

/// The text of the file at `path`, if it may stand in; else the shipped one, and why where there is such a file.
pub(crate) fn read(path: &Path) -> (Arc<str>, Option<String>) {
    let judged = match fleetd_infra::fs::read_no_follow(path, MAX_BYTES, false) {
        Ok((bytes, _)) => String::from_utf8(bytes).map_err(|_| "it is not UTF-8 text".to_owned()).and_then(|file| judge(&file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (SHIPPED.into(), None),
        Err(e) => Err(e.to_string()),
    };
    match judged {
        Ok(text) => (text.into(), None),
        Err(why) => (SHIPPED.into(), Some(format!("The voice is told the shipped text, not {}: {why}.", path.display()))),
    }
}

fn judge(file: &str) -> Result<String, String> {
    let (first, text) = file.split_once('\n').unwrap_or((file, ""));
    if first.trim_end().strip_prefix(FIRST_LINE) != Some(fleetd_infra::crypto::sha256_hex(SHIPPED.as_bytes()).as_str()) {
        return Err("its first line does not name the shipped text it was written against".to_owned());
    }
    // An editor ends a file with a line break; the shipped text has none.
    let text = text.trim_end();
    if text.is_empty() { Err("it is empty".to_owned()) } else { Ok(text.to_owned()) }
}
