//! A project's own look at the lines of a change (`Project::judge`), for what no path says.
//!
//! The command runs in the files of the head the change lands on, never the change's, so that no change writes its own
//! judge. The changed lines are on its standard input, as `git diff -U0` prints them. It answers on its output, a line each:
//! `pass` alone, `danger NAME WORDS` with a [Danger] by its name, or `unsure WORDS`. It only adds. Anything else (a failed
//! command, too long, too much to hand it) asks a reader under [Danger::Guard]: a look that did not happen found nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fleetd_infra::child;

use crate::enter_merge::Merger;
use crate::kinds::{Danger, Oid, Place};

/// The most changed lines it is handed, in bytes. A change with more is for a reader.
const LINES: usize = 1 << 20;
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

fn look(git: &Merger, words: &[String], place: &Place, main_head: &Oid, wall: Duration) -> Result<Said, String> {
    let unread = |e: String| format!("did not run: {e}");
    let mut diff = git.command(&["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--text", "-M", "-U0", place.parent.as_str(), place.commit.as_str(), "--"]);
    let diff = child::capped(&mut diff, None, wall, LINES + 1).map_err(|e| unread(e.to_string()))?;
    if diff.out.len() > LINES {
        return Err(format!("was not asked: the changed lines are over {LINES} bytes"));
    }
    if !diff.ok() {
        return Err(unread(diff.err_text().trim().to_string()));
    }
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
    let out = child::capped(&mut judge, Some(&diff.out), wall, ANSWER + 1).map_err(|e| unread(e.to_string()))?;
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
