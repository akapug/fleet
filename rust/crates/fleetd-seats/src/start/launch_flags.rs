//! The word rules themselves (the `<seat>=<flag>` shape, the refused flag names, the placeholder
//! expansion, the sweep pattern) live in `fleetd_infra::launchflags`, shared with the settings
//! grammar so a word `fleet settings set` accepts is a word a start reads the same way. This module
//! is the start's half: reading the effective settings map, minting the `{start}` token, walking the
//! seat's folder for the sweep.

use fleetd_infra::launchflags as lf;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// One resolved flag: `template` is the word's flag as written (what the sweep's pattern comes
/// from), `word` this start's argv word with `{seat_dir}` and `{start}` filled.
#[derive(Debug)]
pub struct Flag {
    pub template: String,
    pub word: String,
}

/// The `{start}` token: this start's epoch-nanosecond count as a decimal, so two starts — even two
/// inside one millisecond — never share a file name, and the name sorts by time.
fn start_token() -> String {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

/// The words setting as a start reads it: a list of words, or one bare word a hand edit left; a
/// value of any other shape names nothing (the shipped default is `[]`).
fn words_of(map: &Map<String, Value>, key: &str) -> Vec<String> {
    match map.get(key) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Some(Value::String(one)) if !one.is_empty() => vec![one.clone()],
        _ => Vec::new(),
    }
}

/// This seat's `seat.launch_flags` words for one start, in word order, placeholders filled. A word
/// naming another seat is never read; a word that names THIS seat but does not read
/// `<seat>=<-flag>` refuses the start by name — the settings grammar is the first door, this the
/// second, so a hand-edited settings file never gets a malformed flag onto a line either.
pub fn resolve(settings: &Map<String, Value>, seat: &str, seat_dir: &str) -> Result<Vec<Flag>, String> {
    let start = start_token();
    let mut out = Vec::new();
    for word in words_of(settings, lf::KEY) {
        let Some((who, flag)) = word.split_once('=') else { continue };
        if who != seat {
            continue;
        }
        if flag.is_empty() || !flag.starts_with('-') {
            return Err(format!("{seat}: seat.launch_flags word {word:?} does not read `<seat>=<-flag>`; no session was started"));
        }
        if let Some(why) = lf::refused(flag) {
            return Err(format!("{seat}: seat.launch_flags word {word:?} is refused - {flag}: {why}; no session was started"));
        }
        out.push(Flag { template: flag.to_owned(), word: lf::expand(flag, seat_dir, &start) });
    }
    Ok(out)
}

/// Every file under `root` (never following a symlink) whose absolute path `pattern` matches.
fn matches_under(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            // DirEntry::metadata is the entry's own (symlink_metadata): a link is never followed.
            let Ok(meta) = entry.metadata() else { continue };
            let path = entry.path();
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() && fleetd_infra::glob::glob_matches(&path.to_string_lossy(), pattern) {
                out.push(path);
            }
        }
    }
    out
}

/// The pattern-only sweep a real start runs (a dry run writes nothing, so it sweeps nothing): for
/// each flag template that names a `{seat_dir}`-rooted `{start}` path, files under the seat's own
/// folder matching it and older than `keep_days` are removed. A stable path a flag writes every
/// start, a path outside the folder and a keep-days of 0 or less (only a hand edit gets one past the
/// schema) are never touched. A removal that fails is said on stderr and the start goes on: stale
/// flag artifacts never refuse a seat's launch.
pub fn sweep(seat: &str, seat_dir: &Path, flags: &[Flag], keep_days: i64) -> usize {
    if keep_days <= 0 || flags.is_empty() || !seat_dir.is_dir() {
        return 0;
    }
    let dir = seat_dir.display().to_string();
    let patterns: std::collections::BTreeSet<String> = flags.iter().filter_map(|f| lf::sweep_pattern(&f.template, &dir)).collect();
    if patterns.is_empty() {
        return 0;
    }
    // keep_days past the schema's ceiling only pushes the cutoff toward the epoch: nothing is older.
    let secs = (keep_days as u64).saturating_mul(86_400);
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(secs)).unwrap_or(SystemTime::UNIX_EPOCH);
    let mut removed = 0;
    for pattern in patterns {
        for path in matches_under(seat_dir, &pattern) {
            let old = std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|m| m < cutoff);
            if !old {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    removed += 1;
                    eprintln!("fleet: {seat}: swept {} (a seat.launch_flags {{start}} file older than {keep_days} days)", path.display());
                }
                Err(err) => eprintln!("fleet: {seat}: could not sweep {}: {err}", path.display()),
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(words: Value) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert(lf::KEY.to_owned(), words);
        map
    }

    #[test]
    fn only_this_seats_words_resolve_and_refusals_name_the_flag() {
        let map = settings(serde_json::json!([
            "other=--theirs",
            "flexy=--verbose",
            "flexy=--log={seat_dir}/l-{start}.log",
        ]));
        let flags = resolve(&map, "flexy", "/f/_global/seats/flexy").unwrap();
        assert_eq!(flags.len(), 2);
        assert!(flags[0].word.contains("--verbose"));
        assert!(flags[1].word.starts_with("--log=/f/_global/seats/flexy/l-"));
        assert!(flags[1].word.ends_with(".log"));
        assert!(!flags[1].word.contains('{'), "{}", flags[1].word);
        assert!(resolve(&map, "other", "/f/_global/seats/other").unwrap()[0].word.contains("--theirs"));
        assert!(resolve(&map, "nobody", "/f/_global/seats/nobody").unwrap().is_empty());
    }

    #[test]
    fn a_refused_or_malformed_word_for_this_seat_refuses_the_start() {
        for word in ["flexy=--dangerously-skip-permissions", "flexy=--permission-mode=x", "flexy=--api-key=x", "flexy=", "flexy=plain"] {
            let map = settings(serde_json::json!([word]));
            let err = resolve(&map, "flexy", "/d").unwrap_err();
            assert!(err.contains("seat.launch_flags") && err.contains("no session was started"), "{word}: {err}");
        }
        // Another seat's refused word is never this seat's problem.
        let map = settings(serde_json::json!(["other=--dangerously-skip-permissions"]));
        assert!(resolve(&map, "flexy", "/d").unwrap().is_empty());
    }
}
