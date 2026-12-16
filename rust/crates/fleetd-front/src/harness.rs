//! `fleet harness <sub-verb>` (duty 1): the metaharness adapter probe and the pane/worktree custody reads, ported from
//! gen3's Rust arm (fleet-rebuild a760f49072 rust/crates/fleetd-bin/src/cli_harness.rs) onto gen5's pane-host seam
//! (`fleetd_seats::host`): each adapter's `present`, `worktree_inventory` and `stop` replace gen3's own per-host tmux/orca
//! code, so `worktree-panes` and `stop` serve the orca adapter here where gen3's port deferred it.
//!
//! Ported from `fleetd/harness.py` (`serve`, `detect`, `worktree_panes`, `seat_home_claims`) and `fleetd/seats/ops.py`
//! `harness_verb` (`may_end_pane` authorization on `stop`):
//! - bare / `-h` / `--help` / `help` prints usage on stdout (exit 0);
//! - `detect`: reads `FLEET_METAHARNESS` from the caller's peer environment (the front's same-uid read), else
//!   `seats.pane_host`; the adapter's `present()` says whether this box can reach it;
//! - `worktree-panes <path>`: fresh worktree inventory, filtered by real path; an absent host is `{"panes": []}` only
//!   when the caller says `FLEET_METAHARNESS=none|off`, else a refusal (never a fabricated empty list);
//! - `disposable-pid <pid>` / `disposable-pids <pid>...`: Orca's `/proc/<pid>` placeholder check;
//! - `seat-home-claim <root> <path> <branch>` / `seat-home-claims <root>` (stdin JSON): `seats.home_branch_template`;
//! - `stop <handle>`: enforces `may_end_pane` (own pane or `seats.manage`), then closes through the host.

use crate::server::FleetSettings;
use fleetd_infra::duty::CliAnswer;
use fleetd_seats::host::{self, Settings as _};
use fleetd_seats::pytext::py_repr;
use serde_json::{json, Value};
use std::path::{Component, Path};

/// gen3 `fleetd/harness.py` usage, verbatim.
pub const USAGE: &str = "usage: fleet harness <sub-verb> [--json]
  worktree-panes <path>            panes bound to <path> (rc 2 when the
                                   metaharness cannot be asked)
  disposable-pid <pid>             whether <pid> is a disposable room
                                   placeholder the metaharness owns
  disposable-pids <pid>...         the same, one bool per pid, in order
  seat-home-claim <root> <path> <branch>
                                   whether <path> on <branch> is a seat home
  seat-home-claims <root>          the same for a JSON list of {path, branch}
                                   rows on stdin, one bool per row, in order
  detect                           the metaharness adapter in effect, or none
  stop <handle>                    close one pane by its handle";

const VERBS: &[&str] = &[
    "detect",
    "disposable-pid",
    "disposable-pids",
    "seat-home-claim",
    "seat-home-claims",
    "stop",
    "worktree-panes",
];

const OVERRIDE_ENV: &str = host::METAHARNESS_ENV;
/// The capability that may end any pane (gen3 `seats.manage`).
const MANAGE: &str = "seats.manage";
const PROC_READ_CAP: u64 = 65536;
const PANE_FILE_CAP: u64 = 1024 * 1024;

/// The caller's word for the adapter in effect ([`host::METAHARNESS_ENV`]), as the front read its environment.
fn metaharness_word(peer_env: Option<&serde_json::Map<String, Value>>) -> &str {
    peer_env.and_then(|env| env.get(OVERRIDE_ENV)).and_then(Value::as_str).unwrap_or_default()
}

fn json_doc_line(doc: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(doc, None, true)
}

fn refuse_json(msg: String) -> CliAnswer {
    CliAnswer {
        lines: vec![json_doc_line(&json!({"error": msg}))],
        notes: vec![format!("fleet harness: {msg}")],
        rc: 2,
    }
}

/// `os.path.normpath` on the text alone (gen3 `normpath_str`).
fn normpath_str(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let abs = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for comp in Path::new(path).components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if let Some(&last) = stack.last() {
                    if last != ".." {
                        stack.pop();
                        continue;
                    }
                }
                if !abs {
                    stack.push("..");
                }
            }
            Component::Normal(s) => {
                if let Some(t) = s.to_str() {
                    stack.push(t);
                }
            }
            Component::Prefix(_) => {}
        }
    }
    if abs {
        format!("/{}", stack.join("/"))
    } else if stack.is_empty() {
        ".".to_string()
    } else {
        stack.join("/")
    }
}

fn basename_of(path: &str) -> &str {
    if path.is_empty() {
        return "";
    }
    match path.rsplit_once('/') {
        Some((_, tail)) => tail,
        None => path,
    }
}

/// `fleetd/workread_source.py` `seat_home_claims` for one row.
fn seat_home_claim_one(template: &str, root: &str, path: &str, branch: &str) -> bool {
    let norm = normpath_str(path);
    let seat = basename_of(&norm);
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if seat.is_empty() || branch.is_empty() {
        return false;
    }
    let default_rendered = format!("seat/{seat}");
    let repo_name = basename_of(root);
    let configured = render_branch_template(template, root, repo_name, seat).unwrap_or_else(|| default_rendered.clone());
    branch == configured || branch == default_rendered
}

fn render_branch_template(template: &str, repo: &str, repo_name: &str, seat: &str) -> Option<String> {
    // The template's braces are its own grammar, not any document format's: a doubled brace is a literal, the three
    // named tokens are filled in one pass (so a filled value is never re-scanned), and any other brace is refused.
    let mut rest = template;
    let mut out = String::with_capacity(template.len());
    let mut saw_seat = false;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{{") {
            out.push_str(&rest[..1]);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("}}") {
            out.push_str(&rest[..1]);
            rest = after;
        } else if let Some(after_open) = rest.strip_prefix('{') {
            let end = after_open.find('}')?;
            match &after_open[..end] {
                "seat" => {
                    out.push_str(seat);
                    saw_seat = true;
                }
                "repo" => out.push_str(repo),
                "repo_name" => out.push_str(repo_name),
                _ => return None,
            }
            rest = &after_open[end + 1..];
        } else if rest.starts_with('}') {
            return None;
        } else {
            let next = rest.find(['{', '}']).unwrap_or(rest.len());
            out.push_str(&rest[..next]);
            rest = &rest[next..];
        }
    }
    saw_seat.then_some(out)
}

/// Matches `(?:\A|/)\.config/orca/(?:shell-wrappers/[0-9A-Za-z]+/)?shell-ready/bash/rcfile\Z`.
fn matches_shell_ready(rcfile: &[u8]) -> bool {
    const SUFFIX: &[u8] = b"shell-ready/bash/rcfile";
    const PREFIX: &[u8] = b".config/orca/";
    let Some(before_suffix) = rcfile.strip_suffix(SUFFIX) else {
        return false;
    };
    let after_prefix = if let Some(rest) = before_suffix.strip_prefix(PREFIX) {
        rest
    } else if let Some(pos) = before_suffix
        .windows(PREFIX.len() + 1)
        .rposition(|w| w[0] == b'/' && &w[1..] == PREFIX)
    {
        &before_suffix[pos + 1 + PREFIX.len()..]
    } else {
        return false;
    };
    if after_prefix.is_empty() {
        return true;
    }
    if let Some(rest) = after_prefix.strip_prefix(b"shell-wrappers/") {
        if let Some(hash) = rest.strip_suffix(b"/") {
            return !hash.is_empty() && hash.iter().all(|b| b.is_ascii_alphanumeric());
        }
    }
    false
}

fn read_bounded_bytes(path: &Path, cap: u64) -> Option<Vec<u8>> {
    // The base crate's no-follow, regular-file read door: a bounded read whose refusal (absent, another uid, not a
    // regular file) is this caller's answer, and the one place the symlink and file-type rules live.
    fleetd_infra::fs::read_head(path, cap).ok()
}

/// `fleetd/seats/hosts/orca.py` `disposable_pid`.
fn is_disposable_pid(pid: &str, proc_root: &Path) -> bool {
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(n) = pid.parse::<i64>() else {
        return false;
    };
    let base = proc_root.join(pid);
    let Some(cmdline) = read_bounded_bytes(&base.join("cmdline"), PROC_READ_CAP) else {
        return false;
    };
    let Some(stat_raw) = read_bounded_bytes(&base.join("stat"), PROC_READ_CAP) else {
        return false;
    };
    let Some(children) = read_bounded_bytes(&base.join("task").join(pid).join("children"), PROC_READ_CAP) else {
        return false;
    };
    let argv: Vec<&[u8]> = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).collect();
    if argv.is_empty() {
        return false;
    }
    let exe_base = match argv[0].iter().rposition(|&b| b == b'/') {
        Some(pos) => &argv[0][pos + 1..],
        None => argv[0],
    };
    if exe_base != b"bash" || children.iter().any(|b| !b.is_ascii_whitespace()) {
        return false;
    }
    let mut rcfile: Option<&[u8]> = None;
    for (i, arg) in argv.iter().enumerate() {
        if *arg == b"--rcfile" && i + 1 < argv.len() {
            rcfile = Some(argv[i + 1]);
            break;
        }
        if let Some(val) = arg.strip_prefix(b"--rcfile=") {
            rcfile = Some(val);
            break;
        }
    }
    let Some(rcfile) = rcfile else {
        return false;
    };
    if !matches_shell_ready(rcfile) {
        return false;
    }
    let Some(close) = stat_raw.windows(2).rposition(|w| w == b") ") else {
        return false;
    };
    let fields: Vec<&[u8]> = stat_raw[close + 2..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|f| !f.is_empty())
        .collect();
    if fields.len() < 6 {
        return false;
    }
    let parse_i64 = |b: &[u8]| std::str::from_utf8(b).ok()?.parse::<i64>().ok();
    let Some(pgrp) = parse_i64(fields[2]) else {
        return false;
    };
    let Some(session) = parse_i64(fields[3]) else {
        return false;
    };
    let Some(tpgid) = parse_i64(fields[5]) else {
        return false;
    };
    fields[0] == b"S" && session == n && pgrp == n && tpgid == pgrp
}

/// `<state_root>/seats/<seat>.json`'s pane handle (gen3 `own_pane_handle`).
fn own_pane_handle(state_root: &Path, seat: &str) -> Option<String> {
    if seat.is_empty() || seat.contains('/') || seat.contains("..") {
        return None;
    }
    let raw = read_bounded_bytes(&state_root.join("seats").join(format!("{seat}.json")), PANE_FILE_CAP)?;
    let doc = fleetd_infra::json::decode::<Value>(&raw).ok()?;
    doc.get("handle").and_then(Value::as_str).map(str::to_owned)
}

/// gen3 `may_end_pane`: None to allow, else the denial sentence. `seats.manage` ends any pane; otherwise only the
/// caller's own (the recut keeper is named apart, as `fleet seat fold --switch` renames it).
fn may_end_pane(global: &Path, state_root: &Path, caller: Option<&Value>, session: Option<&str>, handle: &str) -> Option<String> {
    let caps = caller
        .and_then(|c| c.get("capabilities"))
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_str).any(|c| c == MANAGE))
        .unwrap_or(false);
    if caps {
        return None;
    }
    let name = caller.and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or("");
    let seat = fleetd_seats::foldswitch::as_keeper(global, name, session.unwrap_or(""));
    if own_pane_handle(state_root, &seat).as_deref() == Some(handle) {
        return None;
    }
    Some(format!(
        "{seat} may not end pane {handle}: it is not this seat's own pane, and it holds no {MANAGE}"
    ))
}

/// `fleet harness ...`: `args` the words after the verb; `peer_env` the caller's environment as the front read it.
pub fn serve(
    global: &Path,
    state_root: &Path,
    caller: Option<&Value>,
    session: Option<&str>,
    stdin: Option<&str>,
    peer_env: Option<&serde_json::Map<String, Value>>,
    args: &[String],
) -> CliAnswer {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    let settings = FleetSettings::new(global, state_root);
    let verb = args[0].as_str();
    let rest: Vec<&str> = args[1..].iter().filter(|a| !a.starts_with('-')).map(String::as_str).collect();

    if verb == "stop" {
        if let Some(handle) = rest.first() {
            if let Some(denied) = may_end_pane(global, state_root, caller, session, handle) {
                return CliAnswer::refuse(2, format!("fleet harness stop: refused - {denied}"));
            }
        }
    }

    if !VERBS.contains(&verb) {
        return CliAnswer {
            lines: Vec::new(),
            notes: vec![format!(
                "fleet harness: unknown sub-verb {} (known: {})",
                py_repr(verb),
                VERBS.join(", ")
            )],
            rc: 2,
        };
    }

    match verb {
        "detect" => match host::detect_for(&settings, metaharness_word(peer_env)) {
            Ok(found) => {
                let adapter = match found {
                    Some((name, _)) => Value::String(name),
                    None => Value::Null,
                };
                CliAnswer::out(0, vec![json_doc_line(&json!({"adapter": adapter}))])
            }
            Err(why) => crate::sessioncat::defer("harness", why),
        },
        "worktree-panes" => {
            let Some(path) = rest.first() else {
                return refuse_json("worktree-panes: wants a path".to_string());
            };
            let word = metaharness_word(peer_env);
            let found = match host::detect_for(&settings, word) {
                Ok(found) => found,
                Err(why) => return crate::sessioncat::defer("harness", why),
            };
            match host::PaneCensus::read(found, word) {
                Ok(census) => CliAnswer::out(0, vec![json_doc_line(&json!({"panes": census.at(Path::new(path))}))]),
                Err(why) => refuse_json(format!("worktree-panes: {why}")),
            }
        }
        "disposable-pid" => {
            let Some(pid) = rest.first() else {
                return refuse_json("disposable-pid: wants a pid".to_string());
            };
            let doc = json!({"disposable": is_disposable_pid(pid, Path::new("/proc"))});
            CliAnswer::out(0, vec![json_doc_line(&doc)])
        }
        "disposable-pids" => {
            if rest.is_empty() {
                return refuse_json("disposable-pids: wants one or more pids".to_string());
            }
            let items: Vec<Value> = rest
                .iter()
                .map(|pid| Value::Bool(is_disposable_pid(pid, Path::new("/proc"))))
                .collect();
            CliAnswer::out(0, vec![json_doc_line(&json!({"disposable": items}))])
        }
        "seat-home-claim" => {
            if rest.len() < 3 {
                return refuse_json("seat-home-claim: wants <repo-root> <worktree-path> <branch>".to_string());
            }
            let template = match settings.text("seats.home_branch_template") {
                Ok(template) => template,
                Err(_) => return crate::sessioncat::defer("harness", "cli.run.harness.setting"),
            };
            let claim = seat_home_claim_one(&template, rest[0], rest[1], rest[2]);
            CliAnswer::out(0, vec![json_doc_line(&json!({"claim": claim}))])
        }
        "seat-home-claims" => {
            let Some(root) = rest.first().copied() else {
                return refuse_json("seat-home-claims: wants <repo-root>, rows on stdin".to_string());
            };
            let raw = stdin.filter(|s| !s.is_empty()).unwrap_or("null");
            let parsed = match fleetd_infra::json::decode::<Value>(raw.as_bytes()) {
                Ok(value) => value,
                Err(e) => return refuse_json(format!("seat-home-claims: stdin is not JSON ({e})")),
            };
            let Value::Array(items) = parsed else {
                return refuse_json("seat-home-claims: stdin wants a JSON list of {path, branch} rows".to_string());
            };
            if !items.iter().all(Value::is_object) {
                return refuse_json("seat-home-claims: stdin wants a JSON list of {path, branch} rows".to_string());
            }
            let template = match settings.text("seats.home_branch_template") {
                Ok(template) => template,
                Err(_) => return crate::sessioncat::defer("harness", "cli.run.harness.setting"),
            };
            let claims: Vec<Value> = items
                .iter()
                .map(|row| {
                    let path = row.get("path").and_then(Value::as_str).unwrap_or("");
                    let branch = row.get("branch").and_then(Value::as_str).unwrap_or("");
                    Value::Bool(seat_home_claim_one(&template, root, path, branch))
                })
                .collect();
            CliAnswer::out(0, vec![json_doc_line(&json!({"claims": claims}))])
        }
        "stop" => {
            let Some(handle) = rest.first().copied() else {
                return refuse_json("stop: wants a pane handle".to_string());
            };
            let found = match host::detect_for(&settings, metaharness_word(peer_env)) {
                Ok(found) => found,
                Err(why) => return crate::sessioncat::defer("harness", why),
            };
            let Some((_name, host)) = found else {
                return refuse_json("stop: no metaharness adapter is installed".to_string());
            };
            match host.stop(handle) {
                Ok(()) => CliAnswer::out(0, vec![json_doc_line(&json!({"stopped": handle}))]),
                Err(why) => refuse_json(format!("stop: {why}")),
            }
        }
        _ => unreachable!("VERBS holds every arm"),
    }
}

/// Whether `fleet harness` writes: `stop` closes a pane; every other sub-verb reads.
pub fn writes(args: &[&str]) -> bool {
    !fleetd_infra::argv::asks_help(args) && args.first().copied() == Some("stop")
}

/// The caller-environment name `detect` reads (the front's same-uid peer read hands it in `env`).
pub const CALLER_ENV: [&str; 1] = [OVERRIDE_ENV];

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("fleetd-harness-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn shell_ready_matches_old_and_wrapper_paths() {
        assert!(matches_shell_ready(b"/fixture/.config/orca/shell-ready/bash/rcfile"));
        assert!(matches_shell_ready(b"/fixture/.config/orca/shell-wrappers/abc123XYZ/shell-ready/bash/rcfile"));
        assert!(matches_shell_ready(b".config/orca/shell-ready/bash/rcfile"));
        assert!(!matches_shell_ready(b"/fixture/.bashrc"));
        assert!(!matches_shell_ready(b"/fixture/.config/orca/shell-wrappers//shell-ready/bash/rcfile"));
    }

    #[test]
    fn seat_home_claim_matches_template_and_default() {
        assert!(seat_home_claim_one("seat/{seat}", "/repo", "/wt/seat-a", "seat/seat-a"));
        assert!(seat_home_claim_one("seat/{seat}", "/repo", "/wt/seat-a", "refs/heads/seat/seat-a"));
        assert!(!seat_home_claim_one("seat/{seat}", "/repo", "/wt/seat-a", "refs/heads/lane/foo"));
        assert!(seat_home_claim_one("{repo_name}/{seat}", "/tmp/myrepo", "/wt/seat-a", "myrepo/seat-a"));
    }

    #[test]
    fn the_branch_template_fills_its_tokens_and_refuses_anything_else() {
        assert_eq!(render_branch_template("seat/{seat}", "/r", "r", "s").as_deref(), Some("seat/s"));
        assert_eq!(render_branch_template("{repo}/{repo_name}/{seat}", "/r", "r", "s").as_deref(), Some("/r/r/s"));
        // A doubled brace is a literal, not a token.
        assert_eq!(render_branch_template("x{{y}}/{seat}", "/r", "r", "s").as_deref(), Some("x{y}/s"));
        assert_eq!(render_branch_template("{{{seat}}}", "/r", "r", "s").as_deref(), Some("{s}"));
        assert_eq!(render_branch_template("{{seat}}", "/r", "r", "s"), None);
        // A filled value is never re-scanned as template syntax.
        assert_eq!(render_branch_template("{repo}/{seat}", "/tmp/{seat}", "r", "s").as_deref(), Some("/tmp/{seat}/s"));
        assert_eq!(render_branch_template("seat/{repo_name}/{seat}", "/r", "{seat}", "s").as_deref(), Some("seat/{seat}/s"));
        // A token nobody fills refuses the template whole, as gen3's parser did.
        assert_eq!(render_branch_template("{seat}/{nope}", "/r", "r", "s"), None);
        assert_eq!(render_branch_template("no tokens", "/r", "r", "s"), None);
    }

    #[test]
    fn disposable_pid_checks_fake_proc() {
        let d = dir("disposable");
        let p = d.join("4242");
        std::fs::create_dir_all(p.join("task/4242")).unwrap();
        std::fs::write(
            p.join("cmdline"),
            b"/bin/bash\0--rcfile\0/fixture/.config/orca/shell-ready/bash/rcfile\0",
        )
        .unwrap();
        std::fs::write(p.join("stat"), b"4242 (bash) S 1 4242 4242 0 4242 0").unwrap();
        std::fs::write(p.join("task/4242/children"), b"").unwrap();
        assert!(is_disposable_pid("4242", &d));
        std::fs::write(p.join("task/4242/children"), b"9999\n").unwrap();
        assert!(!is_disposable_pid("4242", &d));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bare_help_and_unknown_subverb_answer() {
        let d = dir("usage");
        for argv in [vec![], vec!["--help".to_string()], vec!["help".to_string()]] {
            let a = serve(&d, &d, None, None, None, None, &argv);
            assert_eq!(a.rc, 0, "{argv:?}");
            assert_eq!(a.lines, USAGE.split('\n').map(str::to_owned).collect::<Vec<_>>());
        }
        let unknown = serve(&d, &d, None, None, None, None, &["nope".to_string()]);
        assert_eq!(unknown.rc, 2);
        assert!(unknown.notes[0].contains("unknown sub-verb 'nope'"), "{:?}", unknown.notes);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stop_refuses_a_pane_that_is_not_the_callers_own() {
        let d = dir("stop");
        let caller = json!({"name": "seat-a", "capabilities": ["events.append"]});
        let a = serve(&d, &d, Some(&caller), None, None, None, &["stop".to_string(), "pane-lead".to_string()]);
        assert_eq!(a.rc, 2);
        assert_eq!(
            a.notes,
            vec!["fleet harness stop: refused - seat-a may not end pane pane-lead: it is not this seat's own pane, and it holds no seats.manage".to_string()]
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
