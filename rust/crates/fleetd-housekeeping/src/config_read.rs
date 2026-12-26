//! The probe is `git rev-parse --is-bare-repository`, which reads the config at startup. `git config --list` would
//! NOT work: it succeeds even on a poisoned config (it just prints the bad value), while `rev-parse` dies with the
//! "bad boolean config value" error.

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// The step's name in `ALL_STEPS` and the gc verb's `--step` list.
pub const STEP: &str = "config-read";

const CONFIG_MAX_BYTES: usize = 2 << 20;

/// One pass's outcome: `lines` always say what was walked; `acts` is one (repo, why) per keeper line posted; `errors`
/// counts the repos whose config git cannot read; `doc` is the `config_read` extra the pass record carries.
#[derive(Debug, Default)]
pub struct Got {
    pub lines: Vec<String>,
    pub acts: Vec<(String, String)>,
    pub errors: usize,
    pub doc: Value,
}

/// Walk the registered repos and check each one's shared `.git/config`. `post` sends a line to a room; `apply` persists
/// the doc and posts — a dry look checks but writes and tells nothing.
pub fn run(
    global: &Path,
    fab_global: &Path,
    settings: &crate::settings::Settings,
    apply: bool,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Got {
    run_with_prev(global, fab_global, settings, apply, None, post)
}

/// Same as [`run`], deduplicating alerts once per `(path, line)` episode against the prior pass's `config_read` doc.
pub fn run_with_prev(
    global: &Path,
    fab_global: &Path,
    settings: &crate::settings::Settings,
    apply: bool,
    prev: Option<&Value>,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Got {
    let mut got = Got::default();
    let repos = match crate::gc_work::repos(settings, global, fab_global) {
        Ok(r) => r,
        Err(e) => {
            got.lines.push(format!("{STEP}: the registry did not read ({e}); nothing checked"));
            got.errors += 1;
            got.doc = json!({"checked": 0, "unreadable": 0, "rows": []});
            return got;
        }
    };

    for (name, _, why) in &repos.unprovable {
        got.lines.push(format!("{STEP}: registry row {name} skipped ({why})"));
    }

    let prev_told: BTreeSet<(String, String)> = prev
        .and_then(|d| d.get("rows"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("told").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| {
            let p = r.get("path").and_then(Value::as_str)?;
            let l = r.get("line").and_then(Value::as_str)?;
            Some((p.to_owned(), l.to_owned()))
        })
        .collect();

    let mut checked = 0usize;
    let mut unreadable = 0usize;
    let mut rows: Vec<Value> = Vec::new();

    for path in &repos.roots {
        checked += 1;
        let path_str = path.display().to_string();
        let config = path.join(".git").join("config");
        let probe: Result<(), (String, String)> = match std::fs::symlink_metadata(&config) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(("shared .git/config is missing".to_owned(), "missing".to_owned()))
            }
            Err(e) => Err((format!("shared .git/config did not stat ({e})"), "unknown".to_owned())),
            Ok(meta) if !meta.file_type().is_file() => {
                Err(("shared .git/config is not a regular file (symlink or directory)".to_owned(), "not a regular file".to_owned()))
            }
            Ok(_) => crate::gc_loop::run_git(path, &["rev-parse", "--is-bare-repository"])
                .map(|_| ())
                .map_err(|why| {
                    let line = offending_line(&config, &why).unwrap_or_else(|| "unknown".to_owned());
                    (why, line)
                }),
        };

        if let Err((why, line)) = probe {
            unreadable += 1;
            let body = format!(
                "{STEP}: {path_str}'s shared .git/config cannot be read: {why}. The offending line is: {line}. \
                 Mend it (`git config --list` names the line), then every lane's git commands read again.",
            );
            got.lines.push(body.clone());

            let keeper = fleetd_seats::realms::keeper_of(
                global,
                Some(path),
                &[STEP, crate::gc_loop::PIECE, fleetd_seats::here!()],
            );
            let text = match keeper {
                Some(who) => format!("@{who} {body}"),
                None => body,
            };

            let already_told = prev_told.contains(&(path_str.clone(), line.clone()));
            let mut told = already_told;
            if apply && !already_told {
                match post(&settings.text("gcloop.room"), &text) {
                    Ok(()) => {
                        told = true;
                        got.acts.push((path_str.clone(), format!("keeper told: {why}")));
                        got.lines.push(format!("{STEP}: keeper told about {path_str}"));
                    }
                    Err(e) => {
                        got.lines.push(format!("{STEP}: the keeper line for {path_str} did not post ({e}); it retries next pass"));
                    }
                }
            }

            rows.push(json!({
                "path": path_str,
                "error": why,
                "line": line,
                "told": told,
            }));
        }
    }

    got.errors = unreadable;
    got.doc = json!({"checked": checked, "unreadable": unreadable, "rows": rows});
    if unreadable == 0 {
        got.lines.push(format!("{STEP}: {checked} repo{} checked, all read", if checked == 1 { "" } else { "s" }));
    }
    got
}

/// Locate the offending line in a regular `.git/config` using git's own stderr (`bad config line N` or
/// `for '<section>[.<subsec>].<key>'`), never following symlinks and never blaming unrelated valid lines.
fn offending_line(config: &Path, why: &str) -> Option<String> {
    // fail-open-allow: a config that does not read has no offending line to name; the caller still reports git's error.
    let bytes = fleetd_infra::fs::read_regular(config).ok()?;
    if bytes.len() > CONFIG_MAX_BYTES {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();

    // 1) Syntax errors: git prints `bad config line <N> in file ...`.
    if let Some(rest) = why.split("bad config line ").nth(1) {
        // Git numbers the lines of the file it names, which may be an included or the global one.
        if !rest.trim_end().ends_with(".git/config") {
            return None;
        }
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(line_no) = digits.parse::<usize>() {
            if let Some(raw) = line_no.checked_sub(1).and_then(|i| lines.get(i)) {
                // A value can be a login, and this line goes to a room: only a key or a section's name is said.
                let raw = raw.trim();
                let said = match raw.find(['=', '"']) {
                    Some(at) => format!("{} (the rest is not shown)", &raw[..=at]),
                    None if raw.starts_with('[') => raw.to_owned(),
                    None => "(not shown)".to_owned(),
                };
                return Some(format!("line {line_no}: {said}"));
            }
        }
    }

    // 2) Bad typed values: git prints `bad ... config value '<val>' for '<section>[.<subsec>].<key>'`.
    if let Some(full_key) = quoted_after(why, " for '") {
        let bad_val = quoted_after(why, "config value '");
        let (target_sec, target_sub, target_key) = split_git_key(full_key)?;
        let (mut cur_sec, mut cur_sub) = (String::new(), Option::<String>::None);
        let mut matched: Vec<(usize, String, String)> = Vec::new();
        for (idx, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if let Some((sec, sub)) = parse_section_header(trimmed) {
                cur_sec = sec;
                cur_sub = sub;
                continue;
            }
            if cur_sec != target_sec || cur_sub.as_deref() != target_sub {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else { continue };
            if k.trim().eq_ignore_ascii_case(target_key) {
                let val = strip_inline_comment(v.trim());
                matched.push((idx + 1, trimmed.to_owned(), val));
            }
        }
        if let Some((n, line, _)) = bad_val
            .and_then(|want| matched.iter().rev().find(|(_, _, v)| v == want))
            .or_else(|| matched.last())
        {
            return Some(format!("line {n}: {line}"));
        }
    }

    None
}

fn quoted_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let rest = text.split(marker).nth(1)?;
    let end = rest.find('\'')?;
    Some(&rest[..end])
}

fn split_git_key(full: &str) -> Option<(String, Option<&str>, &str)> {
    let first_dot = full.find('.')?;
    let last_dot = full.rfind('.')?;
    let sec = full[..first_dot].to_ascii_lowercase();
    let key = &full[last_dot + 1..];
    if sec.is_empty() || key.is_empty() {
        return None;
    }
    let sub = (first_dot < last_dot).then(|| &full[first_dot + 1..last_dot]);
    Some((sec, sub, key))
}

fn parse_section_header(trimmed: &str) -> Option<(String, Option<String>)> {
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?.trim();
    if let Some((sec, rest)) = inner.split_once('"') {
        let sub = rest.strip_suffix('"')?.replace("\\\"", "\"").replace("\\\\", "\\");
        return Some((sec.trim().to_ascii_lowercase(), Some(sub)));
    }
    Some((inner.to_ascii_lowercase(), None))
}

fn strip_inline_comment(val: &str) -> String {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in val.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes && matches!(ch, '#' | ';') {
            break;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}