
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

pub(crate) const SHIPPED: &str = include_str!("voice_talk_rules.txt");
pub(crate) const FILE: &str = "voice-talk-rules.md";
const MAX_BYTES: u64 = 16 * 1024;
const FIRST_LINE: &str = "written-against: sha256:";

/// The `@` lines a text shows the model, each look-up by its topic.
fn forms(text: &str) -> BTreeSet<String> {
    let lines = text.lines().filter(|line| line.starts_with('@'));
    lines.map(|line| line.split_whitespace().take(if line.starts_with("@look ") { 2 } else { 1 }).collect::<Vec<_>>().join(" ")).collect()
}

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
    let holds = forms(text);
    match forms(SHIPPED).into_iter().find(|form| !holds.contains(form)) {
        Some(form) => Err(format!("it has no line that begins with {form}")),
        None => Ok(text.to_owned()),
    }
}
