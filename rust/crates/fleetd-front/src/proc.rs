//! `fleet proc env <pid> --keys A,B[,C]` (duty 1): print allowlisted environment values of a process, never the whole
//! map. Ported from gen3's Rust arm (fleet-rebuild a760f49072 rust/crates/fleetd-bin/src/cli_proc.rs) onto gen5's
//! seams: the allowlist is duty 11's settings fold, the argv parse is `fleetd_infra::argv::verb_parse`.
//!
//! gen3 `fleetd/seats/verbs.py` `proc` and `proc_env`:
//! - bare `fleet proc`, help words, or any sub-verb other than `env` answer the usage refusal (exit 2; lifted to stdout
//!   exit 0 by the front's `as_help` when help was asked);
//! - `--keys=A,B` is expanded to `["--keys", "A,B"]` before the parse;
//! - the allowlist is `seats.env_value_keys`, with zero hardcoded defaults; any non-allowlisted or empty key list
//!   refuses (exit 2);
//! - `/proc/<pid>/environ` is read with a bounded cap (1 MiB); unreadable/empty refuses exit 1; any multi-line value
//!   refuses exit 2; absent keys are noted on stderr; exit 0 if at least one key printed, else exit 1.

use crate::server::FleetSettings;
use fleetd_infra::argv::{asks_help, verb_parse, VerbStop};
use fleetd_infra::duty::CliAnswer;
use fleetd_seats::host::Settings as _;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// `fleetd/seats/verbs.py` `proc` / `proc_env` usage string.
pub const USAGE: &str = "usage: fleet proc env <pid> --keys A,B[,C] - print allowlisted environment values of a process, never the whole map";

/// Hard read cap for `/proc/<pid>/environ` (1 MiB).
const ENVIRON_READ_CAP: u64 = 1024 * 1024;

/// `home.setting("seats.env_value_keys")` as a set; an absent or non-list value defers (`cli.run.proc.setting`).
fn read_allowlist(settings: &FleetSettings) -> Result<BTreeSet<String>, &'static str> {
    let value = settings.get("seats.env_value_keys").map_err(|_| "cli.run.proc.setting")?;
    let Value::Array(items) = value else {
        return Err("cli.run.proc.setting_value");
    };
    let mut allowed = BTreeSet::new();
    for item in items {
        let Value::String(s) = item else {
            return Err("cli.run.proc.setting_value");
        };
        allowed.insert(s);
    }
    Ok(allowed)
}

/// procs.py `read_environ`: NUL-separated `NAME=value` rows, an empty read None (an exec's window is re-read, never
/// kept), an unreadable file None.
fn read_environ_from(proc_root: &Path, pid: i32) -> Option<BTreeMap<String, String>> {
    if pid <= 0 {
        return None;
    }
    let path = proc_root.join(pid.to_string()).join("environ");
    // The base crate's no-follow, regular-file door: anything it refuses (a pid gone, another uid's process, a
    // non-regular entry) is this function's own answer, and the caller refuses the read by name.
    let raw = match fleetd_infra::fs::read_head(&path, ENVIRON_READ_CAP) {
        Ok(raw) => raw,
        Err(_) => return None,
    };
    parse_environ(&raw)
}

fn parse_environ(raw: &[u8]) -> Option<BTreeMap<String, String>> {
    if raw.is_empty() {
        return None;
    }
    let mut env = BTreeMap::new();
    for pair in raw.split(|&b| b == 0) {
        if let Some(at) = pair.iter().position(|&b| b == b'=') {
            let k = String::from_utf8_lossy(&pair[..at]).into_owned();
            let v = String::from_utf8_lossy(&pair[at + 1..]).into_owned();
            env.insert(k, v);
        }
    }
    Some(env)
}

/// `fleet proc ...`: `args` the words after the verb; `global`/`state_root` are this front's estate paths.
pub fn serve(global: &Path, state_root: &Path, args: &[String]) -> CliAnswer {
    serve_at(&FleetSettings::new(global, state_root), Path::new("/proc"), args)
}

fn serve_at(settings: &FleetSettings, proc_root: &Path, args: &[String]) -> CliAnswer {
    if args.is_empty() || asks_help(&args[..1]) || args[0] != "env" {
        return CliAnswer::refuse(2, USAGE.to_string());
    }
    let mut expanded = Vec::with_capacity(args.len());
    for word in args {
        if let Some(val) = word.strip_prefix("--keys=") {
            expanded.push("--keys".to_string());
            expanded.push(val.to_string());
        } else {
            expanded.push(word.clone());
        }
    }
    let (words, flags) = match verb_parse(&expanded[1..], &["--keys"], &[]) {
        Ok(parsed) => parsed,
        Err(VerbStop::NotServed(word)) => {
            return CliAnswer { lines: Vec::new(), notes: vec![format!("{word} is not served here")], rc: 2 }
        }
        Err(VerbStop::Usage(_)) => return CliAnswer::refuse(2, USAGE.to_string()),
    };
    let keys_raw = flags.get("--keys").and_then(|v| v.as_deref()).unwrap_or("");
    if words.len() != 1
        || words[0].is_empty()
        || !words[0].is_ascii()
        || !words[0].bytes().all(|b| b.is_ascii_digit())
        || keys_raw.is_empty()
    {
        return CliAnswer::refuse(2, USAGE.to_string());
    }
    let allowed = match read_allowlist(settings) {
        Ok(allowed) => allowed,
        Err(why) => return crate::sessioncat::defer("proc", why),
    };
    let named: Vec<&str> = keys_raw
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .collect();
    let bad: Vec<&str> = named.iter().copied().filter(|k| !allowed.contains(*k)).collect();
    if !bad.is_empty() || named.is_empty() {
        let bad_text = if bad.is_empty() { "nothing named".to_string() } else { bad.join(", ") };
        let allowed_list: Vec<&str> = allowed.iter().map(String::as_str).collect();
        return CliAnswer::refuse(
            2,
            format!(
                "fleet proc env: {bad_text} not on the value allowlist - allowed: {}",
                allowed_list.join(", ")
            ),
        );
    }
    let pid_str = &words[0];
    let env = pid_str.parse::<i32>().ok().and_then(|pid| read_environ_from(proc_root, pid));
    let Some(env) = env else {
        return CliAnswer::refuse(
            1,
            format!("fleet proc env: /proc/{pid_str}/environ is not readable (pid gone or not ours)"),
        );
    };
    let mut lines = Vec::new();
    let mut absent = Vec::new();
    for key in &named {
        match env.get(*key) {
            Some(value) => {
                if value.contains('\n') {
                    return CliAnswer::refuse(
                        2,
                        format!("fleet proc env: {key}'s value is not a single line: refused rather than printed"),
                    );
                }
                lines.push(format!("{key}={value}"));
            }
            None => absent.push(*key),
        }
    }
    let notes = if absent.is_empty() {
        Vec::new()
    } else {
        vec![format!("fleet proc env: absent in pid {pid_str}: {}", absent.join(", "))]
    };
    let rc = if lines.is_empty() { 1 } else { 0 };
    CliAnswer { lines, notes, rc }
}

/// Whether `fleet proc` writes: it never does (it reads `/proc`).
pub fn writes(_args: &[&str]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("fleetd-proc-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn parse_environ_splits_nul_and_last_wins() {
        let raw = b"HOME=/a\0BAD\0HOME=/b\0FOO=1=2\0";
        let env = parse_environ(raw).unwrap();
        assert_eq!(env.get("HOME").map(String::as_str), Some("/b"));
        assert_eq!(env.get("FOO").map(String::as_str), Some("1=2"));
        assert!(!env.contains_key("BAD"));
        assert!(parse_environ(b"").is_none());
    }

    #[test]
    fn bare_help_and_other_subverbs_answer_the_usage() {
        let d = dir("usage");
        let settings = FleetSettings::new(&d, &d);
        for argv in ["", "-h", "exec 1"] {
            let a = serve_at(&settings, Path::new("/proc"), &words(argv));
            assert_eq!(a.rc, 2, "{argv:?}");
            assert_eq!(a.notes, vec![USAGE.to_string()], "{argv:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn allowlist_refuses_a_name_it_does_not_hold() {
        let d = dir("allowlist");
        let settings = FleetSettings::new(&d, &d);
        let a = serve_at(&settings, Path::new("/proc"), &words("env 1 --keys SECRET_X"));
        assert_eq!(a.rc, 2);
        assert!(a.notes[0].contains("SECRET_X not on the value allowlist"), "{:?}", a.notes);
        assert!(a.notes[0].contains("HOME"), "{:?}", a.notes);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn fake_proc_reads_allowlisted_values_and_rejects_multiline() {
        let d = dir("fake");
        let settings = FleetSettings::new(&d, &d);
        let proc_root = d.join("proc");
        std::fs::create_dir_all(proc_root.join("42")).unwrap();
        std::fs::write(proc_root.join("42/environ"), b"HOME=/fixture/test\0FLEET_SEAT=line1\nline2\0").unwrap();
        let a = serve_at(&settings, &proc_root, &words("env 42 --keys=HOME,CV_ENDPOINT"));
        assert_eq!(a.rc, 0);
        assert_eq!(a.lines, vec!["HOME=/fixture/test"]);
        assert_eq!(a.notes, vec!["fleet proc env: absent in pid 42: CV_ENDPOINT"]);
        let b = serve_at(&settings, &proc_root, &words("env 42 --keys FLEET_SEAT"));
        assert_eq!(b.rc, 2);
        assert!(b.notes[0].contains("not a single line"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
