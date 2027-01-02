//! A project's own look at the lines of a change (`Project::judge`), for what no path says.
//!
//! The command runs in the files of the head the change lands on, never the change's, so that no change writes its own
//! judge. The changed lines are on its standard input, as `git diff --text -M -U0` prints them, except that any file of 64 KiB or
//! more whose new bytes contain a NUL byte (checked directly, never from `.gitattributes`) is handed over as one line
//! `binary PATH, N bytes` instead of its bytes. It answers on its output, a line each: `pass` alone, `danger NAME WORDS`
//! with a [Danger] by its name, or `unsure WORDS`. It only adds. Anything else (a failed command, too long, too much to
//! hand it) asks a reader under [Danger::Guard]: a look that did not happen found nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fleetd_infra::child;

use crate::enter_merge::Merger;
use crate::kinds::{Danger, Oid, Place};

/// The most changed lines it is handed, in bytes. A change with more is for a reader.
const LINES: usize = 1 << 20;
/// Cap on `git diff-tree --raw -z` output when listing changed files before building the judge input.
const LIST_CAP: usize = 4 * LINES;
/// Cap on cumulative argv bytes for `:(exclude,literal)` pathspecs passed to `git diff`.
const EXCLUDE_ARGV_CAP: usize = 128 * 1024;
/// A file under this goes to the judge whole, whatever its bytes: one NUL typed into a source file would hide its money lines.
const WHOLE_UNDER: usize = 64 << 10;
/// The most it may take, where a check of the door may take longer.
const WALL: Duration = Duration::from_secs(60);
const ANSWER: usize = 1 << 16;
/// So much of its words is kept.
const WORDS: usize = 300;
static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Each danger it names, with its words.
pub(crate) type Said = BTreeMap<Danger, String>;

pub(crate) fn ask(git: &Merger, words: &[String], place: &Place, main: &Oid, wall: Duration) -> Said {
    look(git, words, place, main, wall.min(WALL)).unwrap_or_else(|why| Said::from([(Danger::Guard, format!("the project's judge {why}"))]))
}

fn diff_for_judge(git: &Merger, place: &Place, wall: Duration) -> Result<Vec<u8>, String> {
    let unread = |e: String| format!("did not run: {e}");
    let too_big = || format!("was not asked: the changed lines are over {LINES} bytes");
    let mut list = git.command(&["diff-tree", "-r", "--no-renames", "--raw", "-z", "--no-abbrev", place.parent.as_str(), place.commit.as_str()]);
    let list = child::capped(&mut list, None, wall, LIST_CAP + 1).map_err(|e| unread(e.to_string()))?;
    if list.out.len() > LIST_CAP {
        return Err(too_big());
    }
    if list.status.is_none() {
        return Err(format!("did not answer within {} s", wall.as_secs()));
    }
    if !list.ok() {
        return Err(unread(list.err_text().trim().to_string()));
    }
    let mut rest = list.out.as_slice();
    let mut binaries = Vec::<String>::new();
    let mut summary = Vec::<u8>::new();
    let mut exclude_bytes = 0usize;
    let mut has_text = false;
    while !rest.is_empty() {
        let Some(meta_end) = rest.iter().position(|&b| b == 0) else {
            return Err(unread("diff-tree output was cut".into()));
        };
        let meta = std::str::from_utf8(&rest[..meta_end]).map_err(|e| unread(e.to_string()))?;
        rest = &rest[meta_end + 1..];
        let Some(path_end) = rest.iter().position(|&b| b == 0) else {
            return Err(unread("diff-tree path was cut".into()));
        };
        let path = std::str::from_utf8(&rest[..path_end]).map_err(|e| unread(e.to_string()))?;
        rest = &rest[path_end + 1..];
        let mut fields = meta.strip_prefix(':').ok_or_else(|| unread(format!("unexpected diff-tree line {meta:?}")))?.split(' ');
        let (_old_mode, Some(new_mode), _old_oid, Some(new_oid)) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
            return Err(unread(format!("unexpected diff-tree line {meta:?}")));
        };
        if new_mode.starts_with("100") {
            if let Some(size) = git.blob_binary_size(new_oid).map_err(unread)?.filter(|size| *size >= WHOLE_UNDER) {
                let line = format!("binary {path}, {size} bytes\n");
                if summary.len() + line.len() > LINES {
                    return Err(too_big());
                }
                summary.extend_from_slice(line.as_bytes());
                exclude_bytes = exclude_bytes.saturating_add(":(exclude,literal)".len() + path.len() + 1);
                if exclude_bytes > EXCLUDE_ARGV_CAP {
                    return Err(too_big());
                }
                binaries.push(path.to_owned());
                continue;
            }
        }
        has_text = true;
    }
    if !has_text {
        return Ok(summary);
    }
    let mut diff = git.command(&["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--text", "-M", "-U0", place.parent.as_str(), place.commit.as_str(), "--"]);
    for path in &binaries {
        diff.arg(format!(":(exclude,literal){path}"));
    }
    let room = LINES - summary.len();
    let diff = child::capped(&mut diff, None, wall, room + 1).map_err(|e| unread(e.to_string()))?;
    if diff.out.len() > room {
        return Err(too_big());
    }
    if diff.status.is_none() {
        return Err(format!("did not answer within {} s", wall.as_secs()));
    }
    if !diff.ok() {
        return Err(unread(diff.err_text().trim().to_string()));
    }
    let mut out = diff.out;
    if !summary.is_empty() {
        let sep = usize::from(!out.is_empty() && !out.ends_with(b"\n"));
        if out.len() + sep + summary.len() > LINES {
            return Err(too_big());
        }
        if sep == 1 {
            out.push(b'\n');
        }
        out.extend_from_slice(&summary);
    }
    Ok(out)
}

fn look(git: &Merger, words: &[String], place: &Place, main_head: &Oid, wall: Duration) -> Result<Said, String> {
    let unread = |e: String| format!("did not run: {e}");
    let diff = diff_for_judge(git, place, wall)?;
    let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let at = Scratch(std::env::temp_dir().join(format!("land-judge-{}-{seq}-{}", std::process::id(), place.commit)));
    let (files, index) = (at.0.join("files"), at.0.join("index"));
    std::fs::create_dir(&at.0).and_then(|()| std::fs::create_dir(&files)).map_err(|e| unread(e.to_string()))?;
    let mut main = git.command(&["--work-tree"]);
    // Always check out main's trusted tree, never place.parent (which can be an unlanded chained candidate).
    main.arg(&files).args(["read-tree", "--reset", "-u", main_head.as_str()]).env("GIT_INDEX_FILE", &index);
    git.run(main, None).map_err(unread)?;
    let (program, args) = words.split_first().ok_or_else(|| unread("no command".into()))?;
    let mut judge = Command::new(program);
    judge.args(args).current_dir(&files).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE");
    let out = child::capped(&mut judge, Some(&diff), wall, ANSWER + 1).map_err(|e| unread(e.to_string()))?;
    if out.status.is_none() {
        return Err(format!("did not answer within {} s", wall.as_secs()));
    }
    if out.out.len() > ANSWER {
        return Err(format!("answered over {ANSWER} bytes"));
    }
    if !out.ok() {
        let err = out.err_text();
        return Err(format!("failed with exit {}: {}", out.code().unwrap_or(-1), cut(err.trim())));
    }
    read(&String::from_utf8_lossy(&out.out))
}

fn read(out: &str) -> Result<Said, String> {
    let lines: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines == ["pass"] {
        return Ok(Said::new());
    }
    let rubbish = |line: &str| format!("answered what does not read: {:?}", cut(line));
    if lines.is_empty() {
        return Err(rubbish(""));
    }
    let mut said = Said::new();
    for line in lines {
        let (danger, why) = if let Some(why) = line.strip_prefix("unsure ") {
            (Danger::Guard, format!("the project's judge can not tell: {}", cut(why)))
        } else {
            let (name, why) = line.strip_prefix("danger ").and_then(|l| l.split_once(' ')).ok_or_else(|| rubbish(line))?;
            let name: Result<Danger, serde_json::Error> = serde_json::from_value(name.into());
            (name.map_err(|_| rubbish(line))?, cut(why))
        };
        said.entry(danger).or_insert(why);
    }
    Ok(said)
}

fn cut(words: &str) -> String {
    words.chars().take(WORDS).collect()
}

/// Extracts the most specific location (`FILE:LINE`, else a touched `FILE`, else the judge's trimmed words) from a
/// judge finding, returning `(location, has_line)`. Composes [`crate::lints::named_file`].
pub(crate) fn where_of(why: &str, paths: &BTreeSet<String>) -> Option<(String, bool)> {
    let strip_diff_prefix = |p: &str| -> String {
        if !paths.contains(p) {
            if let Some(rest) = p.strip_prefix("b/").filter(|rest| paths.contains(*rest)) {
                return rest.to_owned();
            }
        }
        p.to_owned()
    };
    for word in why.split_whitespace() {
        if let Some((path, Some(line))) = crate::lints::named_file(word) {
            if !path.ends_with('.') {
                return Some((format!("{}:{line}", strip_diff_prefix(path)), true));
            }
        }
        let tok = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '\'' | '"' | ',' | ';' | ':'));
        if let Some((path, line_s)) = tok.split_once(':') {
            let path = strip_diff_prefix(path.strip_prefix("./").unwrap_or(path));
            if paths.contains(&path) {
                if let Ok(line) = line_s.split(':').next().unwrap_or("").parse::<usize>() {
                    if line > 0 {
                        return Some((format!("{path}:{line}"), true));
                    }
                }
            }
        }
    }
    for word in why.split_whitespace() {
        if let Some((path, None)) = crate::lints::named_file(word) {
            let path = strip_diff_prefix(path);
            if paths.contains(&path) {
                return Some((path, false));
            }
        }
    }
    let trimmed = why.trim();
    (!trimmed.is_empty()).then(|| (trimmed.to_owned(), false))
}

/// A folder that goes when the look ends.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0); // fail-open-allow: one that stays holds main's files and no more
    }
}
