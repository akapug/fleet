//! Git, shared-checkout, public-push, work-claims, and fab-node fact readers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use fleetd_infra::time::UtcTimestamp;
use fleetd_store::store_jit::FileSig;
use serde_json::{json, Map, Value};

use super::{read_json_opt, realpath, LiveFactContext, LiveReader};
use crate::shellread::{Command as ShellCommand, Word as ShellWord};

const STASH_TAIL_BYTES: u64 = 64 << 10;
const GIT_OUTPUT_CAP: usize = 512 << 10;

/// The git, shared-checkout, public-push, work-claims and fab-node readers, by fact name ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[
    ("git.calls", read_git_calls), ("git.push_words", |c, _| read_git_push_words(c)),
    ("public.known", read_public_known), ("shared.top", read_shared_top), ("shared.opted_in", read_shared_opted_in),
    ("shared.followed", read_shared_followed),
    ("claims.state", |c, _| read_claims_state(c)), ("fab.node", read_fab_node),
    ("git.head", |_, a| read_git_head(a)), ("git.worktree", |_, a| read_git_worktree(a)),
    ("git.stash_top", |_, a| read_git_stash_top(a)), ("git.common_dir", |_, a| read_git_common_dir(a)),
    ("git.remote_slugs", read_git_remote_slugs), ("git.push_to", read_git_push_to), ("git.checked_out_ref", |_, a| read_git_checked_out_ref(a)),
    ("git.clean_ff", |_, a| read_git_clean_ff(a)),
    ("git.ignored", |c, a| read_git_ignored(Some(c), a)), ("git.tracked", |_, a| read_git_tracked(a)), ("git.rev_parse", |c, a| super::git_attribution::read_git_rev_parse(Some(c), a)),
    ("git.published_tips", |c, a| super::git_attribution::read_git_published_tips(Some(c), a)),
    ("git.other_remote_tips", |c, a| super::git_attribution::read_git_other_remote_tips(Some(c), a)),
    ("git.scan_commits", |c, a| super::git_attribution::read_git_scan_commits(Some(c), a)),
    ("git.path_log", |_, a| super::path_log::read(a)), ("realm.of", read_realm_of),
];

/// `realm.of`: the seat that keeps each named path, by the one lookup ([`fleetd_seats::realms`]), past the caller's own.
fn read_realm_of(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_seats::realms::{Keeper, Realms};
    let at = args.get("at").and_then(Value::as_str).ok_or("realm.of wants at: string")?;
    let paths = args.get("paths").and_then(Value::as_array).ok_or("realm.of wants paths: string[]")?;
    let setting = |key: &str| ctx.settings.get(key).cloned();
    let realms = Realms { global: &ctx.global_dir, state_root: ctx.front_state_root(), chat_dir: None, setting: &setting, now: ctx.now_epoch };
    let (claims, own) = (realms.claims(), super::seat::resolved_seat(ctx));
    Ok(paths.iter().filter_map(Value::as_str).filter(|p| p.contains('/')).filter_map(|path| match realms.keeper(&claims, path, Some(Path::new(at))) {
        Keeper::One { seat, .. } if !own.as_deref().is_some_and(|own| own.eq_ignore_ascii_case(&seat)) => Some(json!({"path": path, "seat": seat})),
        _ => None,
    }).collect())
}

fn word_json(w: &ShellWord, with_glob: bool) -> Value {
    let mut m = Map::new();
    m.insert("text".into(), Value::String(w.text.clone()));
    m.insert("dynamic".into(), Value::Bool(w.dynamic));
    if with_glob || w.glob { m.insert("glob".into(), Value::Bool(w.glob)); }
    Value::Object(m)
}

#[cfg(test)]
thread_local! {
    static GIT_CMD_REALPATH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_BOUNDED_GIT_SPAWNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn git_cmd_realpath_calls() -> usize {
    GIT_CMD_REALPATH_CALLS.with(std::cell::Cell::get)
}

fn git_cmd_realpath(path: &str) -> Result<String, String> {
    #[cfg(test)]
    GIT_CMD_REALPATH_CALLS.with(|c| c.set(c.get() + 1));
    realpath(path)
}

fn resolve_dir(base: Option<&str>, sub: &str) -> Option<String> {
    let joined = if sub.starts_with('/') { sub.to_string() } else { format!("{}/{sub}", base?) };
    git_cmd_realpath(&joined).ok()
}

struct ParsedGit<'a> { at: Option<String>, verb: &'a str, rest: &'a [ShellWord], help: bool }

/// Zero-allocation, zero-syscall pass to locate a local `git` command's subcommand verb and index.
fn find_git_verb(cmd: &ShellCommand) -> Option<(&str, usize)> {
    if cmd.origin == "remote" || cmd.program() != "git" { return None; }
    let (mut i, args) = (0, cmd.args());
    while i < args.len() {
        let w = &args[i];
        if w.dynamic {
            i += 1;
            continue;
        }
        let t = w.text.as_str();
        if t == "-C" {
            args.get(i + 1)?;
            i += 2;
        } else if t.starts_with("-C") || t.starts_with("--git-dir=") || t.starts_with("--work-tree=")
            || t == "--bare" || t.starts_with("--bare=")
        {
            i += 1;
        } else if matches!(t, "--git-dir" | "--work-tree" | "-c" | "--namespace" | "--super-prefix" | "--config-env" | "--attr-source") {
            i += 2;
        } else if t.starts_with('-') {
            i += 1;
        } else {
            return Some((t, i));
        }
    }
    None
}

fn git_opt_takes_value(verb: &str, flag: &str) -> bool {
    if !flag.starts_with('-') || flag.len() < 2 || flag.contains('=') {
        return false;
    }
    let long_val = match verb {
        "push" => matches!(flag, "--repo" | "--rep") || is_valued_push_opt(flag),
        "commit" => matches!(
            flag,
            "-m" | "--message" | "-F" | "--file" | "-C" | "--reuse-message" | "-c" | "--reedit-message"
                | "--fixup" | "--squash" | "--author" | "--date" | "-t" | "--template" | "--cleanup"
                | "--trailer" | "--pathspec-from-file"
        ),
        "clean" => matches!(flag, "-e" | "--exclude"),
        "stash" => matches!(flag, "-m" | "--message" | "--pathspec-from-file"),
        "reset" | "add" => matches!(flag, "--pathspec-from-file" | "--chmod"),
        "checkout" | "switch" => matches!(flag, "-b" | "-B" | "-c" | "-C" | "--orphan" | "--conflict" | "--pathspec-from-file"),
        "restore" => matches!(flag, "-s" | "--source" | "--conflict" | "--pathspec-from-file"),
        "merge" => matches!(flag, "-m" | "-F" | "--file" | "-s" | "--strategy" | "-X" | "--strategy-option" | "--cleanup" | "--into-name"),
        "fetch" | "pull" => matches!(
            flag,
            "--depth" | "--deepen" | "--shallow-since" | "--shallow-exclude" | "--negotiation-tip"
                | "--upload-pack" | "--refmap" | "-j" | "--jobs" | "-o" | "--server-option"
                | "-s" | "--strategy" | "-X" | "--strategy-option"
        ),
        "rebase" => matches!(flag, "--onto" | "-s" | "--strategy" | "-X" | "--strategy-option" | "-x" | "--exec" | "--empty"),
        "config" => matches!(flag, "-f" | "--file" | "--blob" | "--type" | "--default"),
        "cherry-pick" | "revert" => matches!(flag, "-m" | "--mainline" | "-s" | "--strategy" | "-X" | "--strategy-option" | "--cleanup"),
        "am" => matches!(flag, "--directory" | "--exclude" | "--include" | "--whitespace" | "--patch-format" | "--quoted-cr" | "-C" | "-p"),
        "update-ref" => flag == "-m",
        "worktree" => matches!(flag, "-b" | "-B") || (flag.len() >= 5 && "--reason".starts_with(flag)),
        _ => false,
    };
    if long_val || flag.starts_with("--") {
        return long_val;
    }
    let short_val_chars: &str = match verb {
        "push" => "o",
        "commit" => "mFCct",
        "clean" => "e",
        "stash" => "m",
        "checkout" | "switch" => "bBcC",
        "restore" => "s",
        "merge" => "mFsX",
        "fetch" | "pull" => "josX",
        "rebase" => "sXx",
        "config" => "f",
        "cherry-pick" | "revert" => "msX",
        "am" => "Cp",
        "update-ref" => "m",
        "worktree" => "bB",
        _ => "",
    };
    if short_val_chars.is_empty() {
        return false;
    }
    let body = &flag[1..];
    for (idx, ch) in body.char_indices() {
        if short_val_chars.contains(ch) {
            return idx + ch.len_utf8() == body.len();
        }
    }
    false
}

fn wants_help(verb: &str, rest: &[ShellWord]) -> bool {
    let mut i = 0;
    while i < rest.len() {
        let w = &rest[i];
        if w.dynamic {
            return false;
        }
        let t = w.text.as_str();
        if t == "--" {
            return false;
        }
        if matches!(t, "-h" | "--help" | "--help-all") {
            return true;
        }
        if git_opt_takes_value(verb, t) {
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

/// Resolve `-C` / `cwd` (at most one `realpath` per `-C` or final `cwd`, never double-canonicalizing) and `help`
/// ONLY after `find_git_verb` has already matched the requested verb.
fn finish_git_cmd<'a>(cmd: &'a ShellCommand, verb: &'a str, verb_idx: usize) -> ParsedGit<'a> {
    let args = cmd.args();
    let (mut at, mut resolved, mut i) = (cmd.cwd.clone(), false, 0);
    while i < verb_idx {
        let w = &args[i];
        if w.dynamic {
            at = None;
            resolved = true;
            i += 1;
            continue;
        }
        let t = w.text.as_str();
        if t == "-C" {
            let next = &args[i + 1];
            at = if next.dynamic { None } else { resolve_dir(at.as_deref(), &next.text) };
            resolved = true;
            i += 2;
        } else if let Some(dir) = t.strip_prefix("-C") {
            at = resolve_dir(at.as_deref(), dir);
            resolved = true;
            i += 1;
        } else if matches!(t, "--git-dir" | "--work-tree") {
            at = None;
            resolved = true;
            i += 2;
        } else if t.starts_with("--git-dir=") || t.starts_with("--work-tree=") || t == "--bare" || t.starts_with("--bare=") {
            at = None;
            resolved = true;
            i += 1;
        } else if matches!(t, "-c" | "--namespace" | "--super-prefix" | "--config-env" | "--attr-source") {
            i += 2;
        } else {
            i += 1;
        }
    }
    let at = if resolved { at } else { at.and_then(|d| git_cmd_realpath(&d).ok()) };
    let rest = &args[verb_idx + 1..];
    let help = wants_help(verb, rest);
    ParsedGit { at, verb, rest, help }
}

/// `path` from `base`, links followed where it exists; a folder not there yet is read by its spelling, so its parents
/// still say whose checkout it would be in.
fn place(base: Option<&str>, path: &str) -> Option<String> {
    let joined = if path.starts_with('/') { path.to_string() } else { format!("{}/{path}", base?) };
    Some(git_cmd_realpath(&joined).unwrap_or_else(|_| fleetd_infra::shell::normpath(&joined)))
}

/// Every folder whose tracked files, index or HEAD the command at `verb_idx` may write; None: one that cannot be said.
/// `cmd` is read with `dirs_on_disk`: a cd that names a folder that is there is taken to have moved the shell, one that
/// names a folder that is not may leave the command where it stood. `-C` moves each; `--work-tree`, `--git-dir` and the command's
/// own GIT_WORK_TREE, GIT_DIR name the folder themselves.
fn places(cmd: &ShellCommand, verb_idx: usize) -> Vec<Option<String>> {
    let bases: Vec<Option<String>> = match &cmd.cwds {
        Some(cwds) if !cwds.is_empty() => cwds.clone(),
        Some(_) => vec![None],
        None => vec![cmd.cwd.clone()],
    };
    let args = &cmd.args()[..verb_idx];
    let mut out: Vec<Option<String>> = Vec::new();
    for base in bases {
        let mut at = base.and_then(|d| place(None, &d));
        let settled = |w: &ShellWord| (!w.dynamic).then(|| w.text.clone());
        let (mut tree, mut dir) = (
            cmd.assigns.iter().find(|(n, _)| n == "GIT_WORK_TREE").map(|(_, w)| settled(w)),
            cmd.assigns.iter().find(|(n, _)| n == "GIT_DIR").map(|(_, w)| settled(w)),
        );
        let (mut unread, mut i) = (false, 0);
        while i < args.len() {
            let (w, t) = (&args[i], args[i].text.as_str());
            if w.dynamic {
                unread = true;
            } else if matches!(t, "-C" | "--work-tree" | "--git-dir") {
                let value = args.get(i + 1).and_then(settled);
                match t {
                    "-C" => at = value.and_then(|v| place(at.as_deref(), &v)),
                    "--work-tree" => tree = Some(value),
                    _ => dir = Some(value),
                }
                i += 1;
            } else if let Some(v) = t.strip_prefix("--work-tree=") {
                tree = Some(Some(v.to_string()));
            } else if let Some(v) = t.strip_prefix("--git-dir=") {
                dir = Some(Some(v.to_string()));
            } else if let Some(v) = t.strip_prefix("-C") {
                at = place(at.as_deref(), v);
            } else if matches!(t, "-c" | "--namespace" | "--super-prefix" | "--config-env" | "--attr-source") {
                i += 1;
            }
            i += 1;
        }
        let named = [&tree, &dir].map(|n| n.as_ref().map(|v| v.as_deref().and_then(|v| place(at.as_deref(), v))));
        let mut found: Vec<Option<String>> = named.into_iter().flatten().collect();
        if tree.is_none() || dir.is_none() {
            found.push(at);
        }
        if unread {
            found = vec![None];
        }
        for one in found {
            if !out.contains(&one) {
                out.push(one);
            }
        }
    }
    out
}

fn is_valued_push_opt(t: &str) -> bool {
    if t.contains('=') {
        return false;
    }
    if matches!(t, "-o" | "--recurse-submodules") {
        return true;
    }
    [("--push-option", 5), ("--receive-pack", 6), ("--exec", 4)]
        .into_iter()
        .any(|(full, min_len)| t.len() >= min_len && t.len() <= full.len() && full.starts_with(t))
}

fn parse_push_words(rest: &[ShellWord]) -> (Vec<String>, Vec<ShellWord>) {
    let (mut flags, mut pos, mut repo_opt, mut after_dd, mut i) = (Vec::new(), Vec::new(), None, false, 0);
    while i < rest.len() {
        let (w, t) = (&rest[i], rest[i].text.as_str());
        if !after_dd && !w.dynamic && t == "--" { after_dd = true; i += 1; continue; }
        if !after_dd && !w.dynamic && t.starts_with('-') {
            flags.push(t.to_string());
            if matches!(t, "--repo" | "--rep") {
                if let Some(val) = rest.get(i + 1) {
                    if val.split {
                        pos.push(val.clone());
                    }
                    repo_opt = Some(val.clone());
                }
                i += 2;
            } else if t.len() >= 8 && "--no-repo".starts_with(t) {
                repo_opt = None;
                i += 1;
            } else if let Some(val) = t.strip_prefix("--repo=").or_else(|| t.strip_prefix("--rep=")) {
                let mut rw = w.clone();
                rw.text = val.to_string();
                repo_opt = Some(rw);
                i += 1;
            } else if is_valued_push_opt(t) {
                i += 2;
            } else {
                i += 1;
            }
        } else if !after_dd
            && w.dynamic
            && !w.split
            && w.literal_prefix
                .as_deref()
                .is_some_and(|p| p.starts_with("--repo=") || p.starts_with("--rep="))
        {
            let val = t
                .strip_prefix("--repo=")
                .or_else(|| t.strip_prefix("--rep="))
                .unwrap_or("");
            let mut rw = w.clone();
            rw.text = val.to_string();
            repo_opt = Some(rw);
            i += 1;
        } else {
            pos.push(w.clone());
            i += 1;
        }
    }
    if pos.is_empty() {
        if let Some(r) = repo_opt {
            pos.push(r);
        }
    }
    (flags, pos)
}

/// The `git push` inside `git subtree push` (git-subtree(1)): its first other word is the repository. Options stand
/// anywhere among the words. None for another subtree verb; a verb the shell settles may be a push to anywhere.
fn parse_subtree_push(rest: &[ShellWord]) -> Option<(Vec<String>, Vec<ShellWord>)> {
    let (mut words, mut i) = (Vec::new(), 0);
    while i < rest.len() {
        let w = &rest[i];
        let valued = !w.dynamic && matches!(w.text.as_str(), "-P" | "--prefix" | "-b" | "--branch" | "--annotate" | "--onto" | "-m" | "--message");
        if w.dynamic || !w.text.starts_with('-') {
            words.push(w.clone());
        }
        i += if valued { 2 } else { 1 };
    }
    let verb = words.first()?;
    match (verb.dynamic, verb.text.as_str()) {
        (true, _) => Some((Vec::new(), words)),
        (false, "push") => Some((Vec::new(), words.split_off(1))),
        _ => None,
    }
}

fn read_git_calls(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let verbs: Vec<String> = match args {
        Value::String(s) => vec![s.clone()],
        Value::Object(m) => m.get("verbs").and_then(Value::as_array)
            .ok_or("git.calls wants {verbs}")?.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => return Err("git.calls wants {verbs}".into()),
    };
    let writes = ctx.settings.get("shared_checkout.write_verbs").and_then(Value::as_array);
    let mut on_disk: Option<Result<crate::shellread::Read, String>> = None;
    let mut out = Vec::new();
    for (at, cmd) in ctx.shell_read()?.commands.iter().enumerate() {
        let Some((verb, idx)) = find_git_verb(cmd) else { continue };
        if !verbs.iter().any(|v| v == verb) { continue; }
        // Only a verb that may write a checkout pays for the second reading and the folders it asks for.
        let found = writes.is_some_and(|w| w.iter().any(|v| v == verb)).then(|| {
            let read = on_disk.get_or_insert_with(|| ctx.read_shell(true));
            read.as_ref().ok().and_then(|r| r.commands.get(at)).map_or_else(|| vec![None], |c| places(c, idx))
        });
        let p = finish_git_cmd(cmd, verb, idx);
        let words = match p.verb {
            "push" => Some(parse_push_words(p.rest)),
            "subtree" => parse_subtree_push(p.rest),
            _ => None,
        };
        let push = words.map(|(flags, pos)| {
            json!({ "flags": flags, "positional": pos.iter().map(|w| word_json(w, false)).collect::<Vec<_>>() })
        });
        let env: Map<String, Value> = cmd.assigns.iter()
            .map(|(name, w)| (name.clone(), if w.dynamic { Value::Null } else { Value::String(w.text.clone()) })).collect();
        out.push(json!({
            "at": p.at, "places": found, "start": ctx.scalars.cwd,
            "verb": p.verb, "help": p.help, "push": push, "env": env,
            "rest": p.rest.iter().map(|w| word_json(w, false)).collect::<Vec<_>>(),
        }));
    }
    Ok(Value::Array(out))
}

pub(crate) fn read_git_push_words(ctx: &LiveFactContext) -> Result<Value, String> {
    let mut out = Vec::new();
    for cmd in &ctx.shell_read()?.commands {
        let Some((verb, idx)) = find_git_verb(cmd) else { continue };
        if verb != "push" { continue; }
        let p = finish_git_cmd(cmd, verb, idx);
        let (_, pos) = parse_push_words(p.rest);
        out.push(json!({
            "at": p.at, "help": p.help,
            "args": cmd.args().iter().map(|w| w.text.clone()).collect::<Vec<_>>(),
            "assigns": cmd.assigns.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            "rest": p.rest.iter().map(|w| word_json(w, true)).collect::<Vec<_>>(),
            "positional": pos.iter().map(|w| word_json(w, true)).collect::<Vec<_>>(),
        }));
    }
    Ok(Value::Array(out))
}

pub(crate) fn find_git_dir(start: &str) -> Option<String> {
    find_checkout(start).map(|(_, gitdir)| gitdir)
}

/// The checkout `start` lies in: its top folder and its git dir. The two are apart in a worktree, whose `.git` is a
/// file naming `<main>/.git/worktrees/<name>`: the git dir's parent is no checkout there.
pub(crate) fn find_checkout(start: &str) -> Option<(String, String)> {
    let mut cur = PathBuf::from(start);
    loop {
        let dot = cur.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot) {
            if meta.is_dir() { return Some((cur.to_str()?.to_string(), dot.to_str()?.to_string())); }
            if meta.is_file() {
                if let Some(target) = fleetd_infra::filecache::read_bounded(&dot, 64 << 10)
                    .ok()
                    .and_then(|b| std::str::from_utf8(&b).ok().and_then(|t| t.trim().strip_prefix("gitdir:")).map(|s| s.trim().to_string()))
                {
                    let resolved = if target.starts_with('/') { target } else { cur.join(target).to_string_lossy().into_owned() };
                    return Some((cur.to_str()?.to_string(), realpath(&resolved).unwrap_or(resolved)));
                }
            }
        }
        if !cur.pop() { return None; }
    }
}

pub(crate) fn git_common_dir(gitdir: &str) -> String {
    if let Some(rel) = fleetd_infra::filecache::read_bounded(&Path::new(gitdir).join("commondir"), 64 << 10)
        .ok()
        .and_then(|b| std::str::from_utf8(&b).ok().map(|t| t.trim().to_string()))
        .filter(|rel| !rel.is_empty())
    {
        let joined = if rel.starts_with('/') { rel } else { Path::new(gitdir).join(rel).to_string_lossy().into_owned() };
        return realpath(&joined).unwrap_or(joined);
    }
    gitdir.to_string()
}

pub(crate) fn head_branch(gitdir: &str) -> Option<String> {
    let head = fleetd_infra::filecache::read_bounded(&Path::new(gitdir).join("HEAD"), 64 << 10).ok()?;
    String::from_utf8_lossy(&head).trim().strip_prefix("ref:").map(str::trim).and_then(|r| r.strip_prefix("refs/heads/")).map(str::to_string)
}

pub(crate) fn git_head_info(dir: &str) -> (Option<String>, Option<String>) {
    let Some(gitdir) = find_git_dir(dir) else { return (None, None); };
    let branch = head_branch(&gitdir);
    (Some(gitdir), branch)
}

fn abs_arg<'a>(fact: &str, args: &'a Value) -> Result<&'a str, String> {
    let d = args.as_str().ok_or_else(|| format!("{fact} wants an absolute directory"))?;
    if !d.starts_with('/') { return Err(format!("{fact} wants an absolute directory, not {d:?}")); }
    Ok(d)
}

fn read_git_head(args: &Value) -> Result<Value, String> {
    let (gitdir, branch) = git_head_info(abs_arg("git.head", args)?);
    Ok(json!({ "gitdir": gitdir, "branch": branch }))
}

fn read_git_worktree(args: &Value) -> Result<Value, String> {
    let real = realpath(abs_arg("git.worktree", args)?)?;
    let (gitdir, branch) = git_head_info(&real);
    let linked = gitdir.as_deref().is_some_and(|g| fs::metadata(Path::new(g).join("commondir")).is_ok_and(|m| m.is_file()));
    Ok(json!({ "linked": linked, "branch": branch }))
}

fn read_git_common_dir(args: &Value) -> Result<Value, String> {
    Ok(Value::String(git_common_dir(args.as_str().ok_or("git.common_dir wants a path")?)))
}

fn read_git_checked_out_ref(args: &Value) -> Result<Value, String> {
    let dir = args.as_str().ok_or("git.checked_out_ref wants a directory")?;
    let r = find_git_dir(dir)
        .and_then(|gd| {
            fleetd_infra::filecache::read_bounded(&Path::new(&gd).join("HEAD"), 64 << 10)
                .ok()
                .and_then(|b| std::str::from_utf8(&b).ok().and_then(|t| t.trim().strip_prefix("ref:")).map(|s| s.trim().to_string()))
        });
    Ok(r.map_or(Value::Null, Value::String))
}

const CLEAN_FF_STATUS_SECS: Duration = Duration::from_secs(3);
/// Cap for `git status --porcelain` output: any byte means dirty, past this reads null (fail-closed).
const CLEAN_FF_STATUS_MAX: usize = 64 << 10;
const CLEAN_FF_READ_MAX: u64 = 1 << 20;

fn read_clean_ff_text(path: &Path) -> Option<String> {
    let bytes = fleetd_infra::filecache::read_bounded(path, CLEAN_FF_READ_MAX).ok()?;
    std::str::from_utf8(&bytes).ok().map(str::to_owned)
}

fn read_git_clean_ff(args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.clean_ff wants {top, remote, branch}")?;
    let top = obj.get("top").and_then(Value::as_str).ok_or("git.clean_ff top must be a string")?;
    let remote = obj.get("remote").and_then(Value::as_str).ok_or("git.clean_ff remote must be a string")?;
    let branch = obj.get("branch").and_then(Value::as_str).ok_or("git.clean_ff branch must be a string")?;
    if !top.starts_with('/') {
        return Err(format!("git.clean_ff wants an absolute top, not {top:?}"));
    }
    let dot = PathBuf::from(format!("{}/.git", top.trim_end_matches('/')));
    let plain = !remote.is_empty() && remote != "." && remote != ".." && !remote.contains('/') && !remote.contains('\0');
    let mut known = false;
    let mut tracks: Option<String> = None;
    let mut head: Option<String> = None;
    if let Some(cfg) = read_clean_ff_text(&dot.join("config")) {
        for line in git_cfg_lines(&cfg) {
            if plain && line.section == "remote" && line.sub == remote {
                known = true;
            }
            if line.section == "branch" && line.sub == branch && line.key == "remote" && !line.value.is_empty() {
                tracks = Some(line.value);
            }
        }
    }
    if plain {
        let head_path = dot.join("refs/remotes").join(remote).join("HEAD");
        if let Some(text) = read_clean_ff_text(&head_path) {
            let prefix = format!("ref: refs/remotes/{remote}/");
            if let Some(named) = text.trim().strip_prefix(prefix.as_str()) {
                if !named.is_empty() {
                    head = Some(named.to_string());
                }
            }
        }
    }
    let mut cmd = Command::new("git");
    cmd.args(["-C", top, "--no-optional-locks", "status", "--porcelain", "-unormal"]);
    let clean = match fleetd_infra::child::capped(&mut cmd, None, CLEAN_FF_STATUS_SECS, CLEAN_FF_STATUS_MAX) {
        Ok(got) if got.ok() => Value::Bool(got.out.is_empty()),
        _ => Value::Null,
    };
    Ok(json!({
        "remote": known,
        "tracks": tracks,
        "head": head,
        "clean": clean,
    }))
}

fn read_git_stash_top(args: &Value) -> Result<Value, String> {
    let Some(gitdir) = find_git_dir(abs_arg("git.stash_top", args)?) else {
        return Ok(json!({ "subject": "", "proven": false }));
    };
    let common = git_common_dir(&gitdir);
    if Path::new(&common).join("reftable").is_dir() { return Ok(json!({ "subject": "", "proven": false })); }
    let (log_path, ref_path) = (Path::new(&common).join("logs/refs/stash"), Path::new(&common).join("refs/stash"));
    let ref_absent = || {
        fs::symlink_metadata(&ref_path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let buf = match fleetd_infra::fs::read_no_follow(&log_path, STASH_TAIL_BYTES, true) {
        Ok((buf, _)) => buf,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({ "subject": "", "proven": ref_absent() }));
        }
        Err(_) => return Ok(json!({ "subject": "", "proven": false })),
    };
    if buf.is_empty() {
        return Ok(json!({ "subject": "", "proven": ref_absent() }));
    }
    match String::from_utf8_lossy(&buf).lines().rev().find(|l| !l.trim().is_empty()).and_then(|l| l.split_once('\t')) {
        Some((_, subj)) => Ok(json!({ "subject": subj.trim(), "proven": true })),
        None => Ok(json!({ "subject": "", "proven": false })),
    }
}

/// A remote address in the parts that say whose repository it is.
struct Address {
    host: String,
    ssh: bool,
    /// `owner/repo`, the shape every GitHub repository's path has.
    slug: String,
}

/// GitHub's own names: ssh.github.com is its ssh over port 443, and www.github.com redirects to it.
fn is_github(host: &str) -> bool {
    ["github.com", "ssh.github.com", "www.github.com"].iter().any(|name| host.trim_end_matches('.').eq_ignore_ascii_case(name))
}

/// The parts of an address whose path is two names; None for a path, another scheme, and any longer path.
fn parse_address(url: &str) -> Option<Address> {
    let u = url.trim();
    let (host, ssh, path) = if let Some((scheme, after)) = u.split_once("://") {
        let sch = scheme.to_ascii_lowercase();
        if !matches!(sch.as_str(), "https" | "http" | "ssh" | "git" | "git+ssh" | "ssh+git") {
            return None;
        }
        let (authority, rest) = after.split_once('/')?;
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = match hostport.split_once(':') {
            Some((h, port)) => {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                h
            }
            None => hostport,
        };
        (host, sch.contains("ssh"), rest)
    } else if let Some((lhs, rest)) = u.split_once(':') {
        if lhs.is_empty() || lhs.contains('/') {
            return None;
        }
        (lhs.rsplit_once('@').map_or(lhs, |(_, h)| h), true, rest)
    } else {
        return None;
    };
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed).trim_end_matches('/');
    let mut parts = trimmed.split('/');
    let (owner, repo) = (parts.next()?.trim(), parts.next()?.trim());
    if owner.is_empty()
        || repo.is_empty()
        || parts.next().is_some()
        || owner.chars().any(char::is_whitespace)
        || repo.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(Address { host: host.trim_matches(['[', ']']).to_string(), ssh, slug: format!("{owner}/{repo}") })
}

/// The most of one ssh config file that is read; a longer one is said not to read.
const SSH_CONFIG_MAX: u64 = 256 << 10;

/// The machine an ssh address's host leads to, from the files ssh reads and never from ssh: the first HostName a block that
/// holds for the host gives (ssh_config(5)), else the host itself. Err: what stands before any HostName and is not settled here.
/// `home` is the caller's own, as ssh takes it: a HOME the command sets moves git's config and not ssh's.
fn ssh_machine(home: Option<&str>, host: &str) -> Result<String, String> {
    let user = home.map(|h| (Path::new(h).join(".ssh"), "config"));
    for (base, file) in user.into_iter().chain([(PathBuf::from("/etc/ssh"), "ssh_config")]) {
        if let Some(name) = ssh_host_name(&base.join(file), &base, home, host, false)? {
            return Ok(name);
        }
    }
    Ok(host.to_string())
}

fn ssh_host_name(file: &Path, base: &Path, home: Option<&str>, host: &str, included: bool) -> Result<Option<String>, String> {
    let shown = match home.and_then(|h| file.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => file.display().to_string(),
    };
    let text = match fs::canonicalize(file).and_then(|real| fleetd_infra::fs::read_no_follow(&real, SSH_CONFIG_MAX, false)) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("{shown} does not read")),
    };
    let mut holds = true;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (key, rest) = line.split_at(line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len()));
        let key = key.to_ascii_lowercase();
        if !matches!(key.as_str(), "host" | "match" | "hostname" | "include" | "canonicalizehostname") || (!holds && !matches!(key.as_str(), "host" | "match")) {
            continue;
        }
        if key == "match" {
            return Err(format!("a Match block in {shown} may name its machine"));
        }
        let rest = rest.trim_start();
        let words = ssh_words(rest.strip_prefix('=').unwrap_or(rest))
            .ok_or_else(|| format!("{shown} has a quote or a backslash in a line that may name its machine"))?;
        match key.as_str() {
            "host" => {
                let hit = |p: &str| fleetd_infra::glob::fnmatch_case(host, &p.replace('[', "[[]"));
                holds = words.iter().any(|p| hit(p)) && !words.iter().any(|p| p.strip_prefix('!').is_some_and(hit));
            }
            "hostname" => {
                let name = words.first().map(|w| w.replace("%h", host)).unwrap_or_default();
                if name.is_empty() || name.contains('%') {
                    return Err(format!("its HostName in {shown} holds a token"));
                }
                return Ok(Some(name));
            }
            "include" if included => return Err(format!("{shown} has an Include inside an included file")),
            "include" => {
                for word in &words {
                    for path in ssh_included(word, base, home).ok_or_else(|| format!("{shown} has an Include of {word}"))? {
                        if let Some(name) = ssh_host_name(&path, base, home, host, true)? {
                            return Ok(Some(name));
                        }
                    }
                }
            }
            _ if words.first().is_some_and(|w| !w.eq_ignore_ascii_case("no")) => {
                return Err(format!("{shown} turns CanonicalizeHostname on"));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// An ssh config line's arguments; None where a backslash or an open quote leaves them unread.
fn ssh_words(text: &str) -> Option<Vec<String>> {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    for c in text.chars() {
        match (quote, c) {
            (_, '\\') => return None,
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '#') if word.is_none() => break,
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

/// The files one Include word names, in the order ssh reads them. None: a user's home, a variable or a pattern above the last
/// name, which are not read here.
fn ssh_included(word: &str, base: &Path, home: Option<&str>) -> Option<Vec<PathBuf>> {
    let path = match word.strip_prefix("~/") {
        Some(rest) => Path::new(home?).join(rest),
        None => base.join(word),
    };
    let wild = |s: &str| s.contains(['*', '?', '[']);
    let (dir, last) = (path.parent()?, path.file_name()?.to_str()?);
    if (word.starts_with('~') && !word.starts_with("~/")) || word.contains(['$', '%']) || wild(dir.to_str()?) {
        return None;
    }
    if !wild(last) {
        return Some(vec![path]);
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return (e.kind() == std::io::ErrorKind::NotFound).then(Vec::new),
    };
    let mut names: Vec<String> = entries.map(|e| e.ok()?.file_name().into_string().ok()).collect::<Option<_>>()?;
    names.retain(|n| (last.starts_with('.') || !n.starts_with('.')) && fleetd_infra::glob::fnmatch_case(n, last));
    names.sort();
    Some(names.into_iter().map(|n| dir.join(n)).collect())
}

/// One line of a git config file: its section and key folded to lower case, the subsection as written ("" for none). A
/// section's own header is a line with an empty key.
#[derive(Clone)]
struct GitCfgLine {
    section: String,
    sub: String,
    key: String,
    value: String,
}

const GIT_CONFIG_CACHE_MAX_ENTRIES: usize = 512;
const GIT_CONFIG_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const NS_PER_SEC: i64 = 1_000_000_000;
const GIT_CONFIG_RACY_NS: i64 = 2 * NS_PER_SEC;

pub(super) type GitConfigStamp = (u64, u64, u64, i64, i64);

pub(super) struct CachedGitConfig {
    push_lines: Vec<GitCfgLine>,
    branch_lease_values: BTreeMap<(String, String), String>,
    has_worktree_config_ext: bool,
    has_hiderefs_or_include: bool,
    has_url_rewrite: bool,
    has_excludes_file: bool,
    remote_push_refspecs: BTreeSet<String>,
    all_remotes: Vec<String>,
    guard_profile: Option<String>,
    approx_bytes: usize,
}

#[derive(Default)]
struct GitConfigCache {
    tick: u64,
    total_bytes: usize,
    entries: BTreeMap<PathBuf, (u64, GitConfigStamp, Arc<CachedGitConfig>)>,
}

static GIT_CONFIG_CACHE: OnceLock<Mutex<GitConfigCache>> = OnceLock::new();

fn git_config_cache() -> &'static Mutex<GitConfigCache> {
    GIT_CONFIG_CACHE.get_or_init(Default::default)
}

fn git_config_evict(path: &Path) {
    if let Some(c) = GIT_CONFIG_CACHE.get() {
        if let Ok(mut guard) = c.lock() {
            if let Some((_, _, cfg)) = guard.entries.remove(path) {
                guard.total_bytes = guard.total_bytes.saturating_sub(cfg.approx_bytes);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_CLOCK_SHIFT_NS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

fn git_unix_now_ns() -> Option<i128> {
    let base = fleetd_infra::time::unix_now_ns()?;
    #[cfg(test)]
    let base = base.saturating_add(i128::from(TEST_GIT_CLOCK_SHIFT_NS.with(std::cell::Cell::get)));
    Some(base)
}

fn git_config_stamp(meta: &fs::Metadata) -> (GitConfigStamp, bool) {
    use std::os::unix::fs::MetadataExt as _;
    let mtime_ns = meta.mtime().saturating_mul(NS_PER_SEC).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(NS_PER_SEC).saturating_add(meta.ctime_nsec());
    let now_ns = git_unix_now_ns();
    let settled = now_ns.is_some_and(|now| now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(GIT_CONFIG_RACY_NS));
    ((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns), settled)
}

fn parse_cached_git_config(bytes: &[u8]) -> Arc<CachedGitConfig> {
    let text = String::from_utf8_lossy(bytes);
    let low = text.to_ascii_lowercase();
    let has_hiderefs_or_include = low.contains("hiderefs") || low.contains("[include");
    let guard_prof = guard_profile(&text);
    let mut has_worktree_config_ext = false;
    let mut has_url_rewrite = false;
    let mut has_excludes_file = false;
    let mut remote_push_refspecs = BTreeSet::new();
    let mut all_remotes: Vec<String> = Vec::new();
    let mut push_lines = Vec::new();
    let mut branch_lease_values: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut approx_bytes: usize = 128 + guard_prof.as_ref().map_or(0, String::capacity);
    for line in git_cfg_lines(&text) {
        if line.section == "remote" && !line.sub.is_empty() && !all_remotes.contains(&line.sub) {
            approx_bytes = approx_bytes.saturating_add(24 + line.sub.capacity());
            all_remotes.push(line.sub.clone());
        }
        if line.section == "branch"
            && !line.sub.is_empty()
            && matches!(line.key.as_str(), "fableaseholder" | "fableaseends")
            && !line.value.is_empty()
        {
            let k = (line.sub.clone(), line.key.clone());
            let entry_bytes = 64 + k.0.capacity() + k.1.capacity() + line.value.capacity();
            if let Some(prev) = branch_lease_values.insert(k, line.value.clone()) {
                approx_bytes = approx_bytes.saturating_sub(prev.capacity()).saturating_add(line.value.capacity());
            } else {
                approx_bytes = approx_bytes.saturating_add(entry_bytes);
            }
        }
        if line.section == "remote"
            && !line.sub.is_empty()
            && line.key == "push"
            && remote_push_refspecs.insert(line.sub.clone())
        {
            approx_bytes = approx_bytes.saturating_add(48 + line.sub.capacity());
        }
        if line.section == "url" && matches!(line.key.as_str(), "insteadof" | "pushinsteadof") {
            has_url_rewrite = true;
        }
        if line.section == "core" && line.key == "excludesfile" {
            has_excludes_file = true;
        }
        if line.section == "extensions"
            && line.key == "worktreeconfig"
            && !matches!(line.value.to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0")
        {
            has_worktree_config_ext = true;
        }
        let keep = matches!((line.section.as_str(), line.key.as_str()), ("include" | "includeif", "path"))
            || (!line.value.is_empty()
                && matches!(
                    (line.section.as_str(), line.key.as_str()),
                    ("remote", "url" | "pushurl" | "pushdefault")
                        | ("branch", "pushremote" | "remote")
                        | ("url", "insteadof" | "pushinsteadof")
                ));
        if keep {
            approx_bytes = approx_bytes.saturating_add(
                96 + line.section.capacity() + line.sub.capacity() + line.key.capacity() + line.value.capacity(),
            );
            push_lines.push(line);
        }
    }
    Arc::new(CachedGitConfig {
        push_lines,
        branch_lease_values,
        has_worktree_config_ext,
        has_hiderefs_or_include,
        has_url_rewrite,
        has_excludes_file,
        remote_push_refspecs,
        all_remotes,
        guard_profile: guard_prof,
        approx_bytes,
    })
}

/// Bounded, settled-stat-keyed, symlink-refusing cache for git config files (`.git/config`,
/// `config.worktree`, included configs). Refuses symlinks and non-regular files fail-closed.
/// When `ctx` is present, also consults/populates `ctx.git_configs` (stat-validated per call, never
/// caching unsettled configs across calls) so multiple rungs inside one hook call read an unsettled
/// `.git/config` once while immediately invalidating on any mid-call edit.
fn cached_git_config_in(ctx: Option<&LiveFactContext>, path: &Path) -> Result<Arc<CachedGitConfig>, std::io::Error> {
    let evict_call = |p: &Path| {
        if let Some(ctx) = ctx {
            if let Ok(mut m) = ctx.git_configs.lock() {
                m.remove(p);
            }
        }
    };
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            git_config_evict(path);
            evict_call(path);
            return Err(e);
        }
    };
    if !meta.file_type().is_file() {
        git_config_evict(path);
        evict_call(path);
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "git config is not a regular file"));
    }
    let (stamp, settled) = git_config_stamp(&meta);
    if settled {
        if let Ok(mut c) = git_config_cache().lock() {
            let hit = c.entries.get(path).and_then(|(_, cached_stamp, cfg)| {
                (*cached_stamp == stamp).then(|| Arc::clone(cfg))
            });
            if let Some(cfg) = hit {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(path) {
                    entry.0 = tick;
                }
                return Ok(cfg);
            }
        }
    }
    if let Some(ctx) = ctx {
        if let Ok(m) = ctx.git_configs.lock() {
            if let Some((cached_stamp, cfg)) = m.get(path) {
                if *cached_stamp == stamp {
                    return Ok(Arc::clone(cfg));
                }
            }
        }
    }
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) => {
            git_config_evict(path);
            evict_call(path);
            return Err(e);
        }
    };
    let parsed = parse_cached_git_config(&bytes);
    let post_ok = if settled || ctx.is_some() {
        fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .is_some_and(|m| git_config_stamp(&m).0 == stamp)
    } else {
        false
    };
    if settled && post_ok && parsed.approx_bytes <= GIT_CONFIG_CACHE_MAX_BYTES / 2 {
        if let Ok(mut c) = git_config_cache().lock() {
            if let Some((_, _, old)) = c.entries.remove(path) {
                c.total_bytes = c.total_bytes.saturating_sub(old.approx_bytes);
            }
            while c.entries.len() >= GIT_CONFIG_CACHE_MAX_ENTRIES
                || c.total_bytes.saturating_add(parsed.approx_bytes) > GIT_CONFIG_CACHE_MAX_BYTES
            {
                let Some(oldest) = c.entries.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) else {
                    break;
                };
                if let Some((_, _, old)) = c.entries.remove(&oldest) {
                    c.total_bytes = c.total_bytes.saturating_sub(old.approx_bytes);
                }
            }
            c.tick = c.tick.wrapping_add(1);
            let tick = c.tick;
            c.total_bytes = c.total_bytes.saturating_add(parsed.approx_bytes);
            c.entries.insert(path.to_path_buf(), (tick, stamp, Arc::clone(&parsed)));
        }
    }
    if let Some(ctx) = ctx.filter(|_| post_ok) {
        if let Ok(mut m) = ctx.git_configs.lock() {
            if m.len() < GIT_CONFIG_CACHE_MAX_ENTRIES || m.contains_key(path) {
                m.insert(path.to_path_buf(), (stamp, Arc::clone(&parsed)));
            }
        }
    }
    Ok(parsed)
}

/// Fail-closed check for `hiderefs` or `[include` in a git config file, backed by `GIT_CONFIG_CACHE`.
pub(super) fn config_needs_ls_remote(ctx: Option<&LiveFactContext>, cfg_path: &Path) -> bool {
    match cached_git_config_in(ctx, cfg_path) {
        Ok(cfg) => cfg.has_hiderefs_or_include,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn load_settled_simple_configs(ctx: Option<&LiveFactContext>, at: &str) -> Option<Vec<Arc<CachedGitConfig>>> {
    for env_key in [
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_DIR",
        "GIT_COMMON_DIR",
    ] {
        if std::env::var_os(env_key).is_some() {
            return None;
        }
    }
    let skip_global = match std::env::var_os("GIT_CONFIG_GLOBAL") {
        None => false,
        Some(v) if v == std::ffi::OsStr::new("/dev/null") => true,
        Some(_) => return None,
    };
    let skip_system = std::env::var_os("GIT_CONFIG_NOSYSTEM").is_some();
    let (gitdir, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(at))?;
    // Legacy remotes/ and branches/ directories bypass git config; fail closed when non-empty.
    for legacy in ["remotes", "branches"] {
        match fs::read_dir(common.join(legacy)) {
            Ok(mut d) => {
                if d.next().is_some() {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    let common_cfg = common.join("config");
    let mut paths: Vec<PathBuf> = Vec::with_capacity(4);
    if !skip_system {
        paths.push(PathBuf::from("/etc/gitconfig"));
    }
    if !skip_global {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")));
        if let Some(x) = xdg {
            paths.push(x.join("git/config"));
        }
        if let Some(h) = home {
            paths.push(h.join(".gitconfig"));
        }
    }
    paths.push(common_cfg);

    let mut loaded = Vec::with_capacity(paths.len() + 1);
    let mut has_worktree_config_ext = false;
    for path in paths {
        let cfg = match cached_git_config_in(ctx, &path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if cfg.has_hiderefs_or_include || cfg.has_url_rewrite {
            return None;
        }
        has_worktree_config_ext |= cfg.has_worktree_config_ext;
        loaded.push(cfg);
    }
    if has_worktree_config_ext {
        let wt_cfg = gitdir.join("config.worktree");
        match cached_git_config_in(ctx, &wt_cfg) {
            Ok(cfg) => {
                if cfg.has_hiderefs_or_include || cfg.has_url_rewrite {
                    return None;
                }
                loaded.push(cfg);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(loaded)
}

/// Zero-spawn replacement for `git remote get-url [--push] --all -- <target>` backed by settled `GIT_CONFIG_CACHE`.
/// Returns `None` on any complex/unsettled/overridden config so callers fall back cleanly to spawning `git`.
pub(super) fn remote_urls_no_spawn(ctx: Option<&LiveFactContext>, at: &str, target: &str, push: bool) -> Option<Vec<String>> {
    if target.is_empty() {
        return None;
    }
    let configs = load_settled_simple_configs(ctx, at)?;
    let (mut urls, mut pushurls) = (Vec::new(), Vec::new());
    for cfg in &configs {
        for line in &cfg.push_lines {
            if line.section == "remote" && line.sub == target {
                if line.key == "url" {
                    urls.push(line.value.clone());
                } else if line.key == "pushurl" {
                    pushurls.push(line.value.clone());
                }
            }
        }
    }
    if push && !pushurls.is_empty() {
        Some(pushurls)
    } else {
        Some(urls)
    }
}

/// Zero-spawn replacement for `git config --get-all remote.<name>.push` backed by settled `GIT_CONFIG_CACHE`.
pub(super) fn remote_has_push_refspec_no_spawn(ctx: Option<&LiveFactContext>, at: &str, target: &str) -> Option<bool> {
    if target.is_empty() {
        return None;
    }
    let configs = load_settled_simple_configs(ctx, at)?;
    Some(configs.iter().any(|cfg| cfg.remote_push_refspecs.contains(target)))
}

/// Zero-spawn replacement for `resolve_default_target` backed by settled `GIT_CONFIG_CACHE`.
pub(super) fn default_push_target_no_spawn(ctx: Option<&LiveFactContext>, at: &str, branch: Option<&str>) -> Option<String> {
    let configs = load_settled_simple_configs(ctx, at)?;
    let (mut push_remote, mut push_default, mut branch_remote) = (None, None, None);
    for cfg in &configs {
        for line in &cfg.push_lines {
            if line.section == "remote" && line.sub.is_empty() && line.key == "pushdefault" {
                push_default = Some(line.value.clone());
            } else if let Some(b) = branch {
                if line.section == "branch" && line.sub == b {
                    if line.key == "pushremote" {
                        push_remote = Some(line.value.clone());
                    } else if line.key == "remote" {
                        branch_remote = Some(line.value.clone());
                    }
                }
            }
        }
    }
    Some(push_remote.or(push_default).or(branch_remote).unwrap_or_else(|| "origin".to_owned()))
}

/// Zero-spawn replacement for `git remote` backed by settled `GIT_CONFIG_CACHE`.
pub(super) fn remote_names_no_spawn(ctx: Option<&LiveFactContext>, at: &str) -> Option<Vec<String>> {
    let configs = load_settled_simple_configs(ctx, at)?;
    let mut names = Vec::new();
    for cfg in &configs {
        for r in &cfg.all_remotes {
            if !names.contains(r) {
                names.push(r.clone());
            }
        }
    }
    Some(names)
}

impl GitCfgLine {
    /// The line `git -c name=value` writes: `section.key`, or `section.sub.key` with a subsection that may hold dots.
    fn named(name: &str, value: String) -> Self {
        let (section, rest) = name.split_once('.').unwrap_or((name, ""));
        let (sub, key) = rest.rsplit_once('.').unwrap_or(("", rest));
        Self { section: section.to_ascii_lowercase(), sub: sub.into(), key: key.to_ascii_lowercase(), value }
    }
}

type CfgChars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Read `branch.<branch>.fableaseholder` and `branch.<branch>.fableaseends` in one cached config lookup.
pub(super) fn branch_lease(ctx: Option<&LiveFactContext>, common: &str, branch: &str) -> Option<(String, Option<String>)> {
    let cfg = cached_git_config_in(ctx, &Path::new(common).join("config")).ok()?;
    let holder = cfg.branch_lease_values.get(&(branch.to_owned(), "fableaseholder".to_owned()))?.clone();
    let ends = cfg.branch_lease_values.get(&(branch.to_owned(), "fableaseends".to_owned())).cloned();
    Some((holder, ends))
}

/// A git config file's lines as git reads them (config.c get_value, parse_value): a key may follow its header on one
/// line, a value may go on past a backslash at a line's end, and `[remote.x]` is the old spelling of `[remote "x"]`.
fn git_cfg_lines(text: &str) -> Vec<GitCfgLine> {
    let mut out = Vec::new();
    let (mut section, mut sub) = (String::new(), String::new());
    let mut it = text.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(ch) = it.next() {
        let (key, value) = match ch {
            '#' | ';' => {
                it.by_ref().find(|c| *c == '\n');
                continue;
            }
            c if c.is_whitespace() => continue,
            '[' => {
                (section, sub) = git_cfg_header(&mut it);
                (String::new(), String::new())
            }
            first => {
                let mut key = first.to_ascii_lowercase().to_string();
                while let Some(c) = it.next_if(|c| !matches!(c, '=' | '\n' | '#' | ';')) {
                    key.push(c.to_ascii_lowercase());
                }
                let value = if it.next_if_eq(&'=').is_some() { git_cfg_value(&mut it) } else { String::new() };
                (key.trim().to_string(), value)
            }
        };
        out.push(GitCfgLine { section: section.clone(), sub: sub.clone(), key, value });
    }
    out
}

fn git_cfg_header(it: &mut CfgChars<'_>) -> (String, String) {
    let (mut name, mut sub, mut quoted) = (String::new(), String::new(), false);
    while let Some(ch) = it.next() {
        match ch {
            '\n' => break,
            '"' => quoted = !quoted,
            '\\' if quoted => sub.extend(it.next()),
            _ if quoted => sub.push(ch),
            ']' => break,
            _ => name.push(ch.to_ascii_lowercase()),
        }
    }
    let name = name.trim();
    match name.split_once(|c: char| c == '.' || c.is_whitespace()) {
        Some((section, old)) if sub.is_empty() => (section.to_string(), old.trim().to_string()),
        _ => (name.to_string(), sub),
    }
}

fn git_cfg_value(it: &mut CfgChars<'_>) -> String {
    let (mut out, mut keep, mut quoted) = (String::new(), 0, false);
    while let Some(ch) = it.next() {
        match ch {
            '\n' => break,
            '#' | ';' if !quoted => {
                it.by_ref().find(|c| *c == '\n');
                break;
            }
            '"' => {
                quoted = !quoted;
                keep = out.len();
            }
            '\\' => {
                match it.next() {
                    Some('\n') | None => continue,
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('b') => out.push('\x08'),
                    Some(other) => out.push(other),
                }
                keep = out.len();
            }
            c if c.is_whitespace() && !quoted => {
                if !out.is_empty() {
                    out.push(c);
                }
            }
            c => {
                out.push(c);
                keep = out.len();
            }
        }
    }
    out.truncate(keep);
    out
}

fn longest_rewrite(url: &str, rules: &[(String, String)]) -> Option<String> {
    let mut best: Option<(&str, &str)> = None;
    for (prefix, base) in rules {
        if !prefix.is_empty() && url.starts_with(prefix.as_str())
            && best.is_none_or(|(p, _)| prefix.len() > p.len())
        {
            best = Some((prefix.as_str(), base.as_str()));
        }
    }
    best.map(|(prefix, base)| format!("{base}{}", &url[prefix.len()..]))
}

/// What a `git push` takes from git's config: each remote's addresses, the address rewrites, and the remotes a push that
/// names none goes to.
#[derive(Default)]
struct PushConfig {
    /// Each remote's `url` values and its `pushurl` values.
    remotes: BTreeMap<String, (Vec<String>, Vec<String>)>,
    instead_of: Vec<(String, String)>,
    push_instead_of: Vec<(String, String)>,
    push_default: Vec<String>,
    /// Each branch's `pushRemote` values and its `remote` values.
    branches: BTreeMap<String, (Vec<String>, Vec<String>)>,
}

impl PushConfig {
    fn take(&mut self, line: GitCfgLine) {
        let GitCfgLine { section, sub, key, value } = line;
        if value.is_empty() {
            return;
        }
        match (section.as_str(), key.as_str()) {
            ("remote", "url") => self.remotes.entry(sub).or_default().0.push(value),
            ("remote", "pushurl") => self.remotes.entry(sub).or_default().1.push(value),
            ("remote", "pushdefault") if sub.is_empty() => self.push_default.push(value),
            ("branch", "pushremote") => self.branches.entry(sub).or_default().0.push(value),
            ("branch", "remote") => self.branches.entry(sub).or_default().1.push(value),
            ("url", "insteadof") => self.instead_of.push((value, sub)),
            ("url", "pushinsteadof") => self.push_instead_of.push((value, sub)),
            _ => {}
        }
    }

    /// The remote of a push from `branch` that names none, as git picks it (remote.c pushremote_for_branch): the branch's
    /// pushRemote, else remote.pushDefault, else the branch's remote, else the only remote there is, else origin.
    fn default_remote(&self, branch: Option<&str>) -> String {
        let (push, fetch) = branch.and_then(|b| self.branches.get(b)).map_or((None, None), |(p, f)| (p.last(), f.last()));
        let only = || self.remotes.keys().next().filter(|_| self.remotes.len() == 1);
        push.or(self.push_default.last()).or(fetch).or_else(only).map_or_else(|| "origin".to_string(), Clone::clone)
    }
}

/// The config that governs a push from one directory: `now` is what the files say, `may` is what may hold as well (a
/// conditional include, and what the same command writes before the push). An address in `may` never hides one in `now`.
#[derive(Default)]
struct PushScope {
    now: PushConfig,
    may: PushConfig,
    /// An included file that could not be read, so a name missing here may stand in it.
    unread: bool,
    /// `extensions.worktreeConfig = true` seen in the repository's config or any file included from it.
    has_worktree_config_ext: bool,
    /// The repository's own config read, and git finds no `remotes/NAME` or `branches/NAME` file beside it (gitremotes(7)).
    no_remote_files: bool,
    /// The worktree's top, which a path remote is read from; none outside a repository.
    top: Option<PathBuf>,
    branch: Option<String>,
    /// The caller's home, where ssh reads its config, and the command's own `GIT_SSH_COMMAND` where that names another.
    ssh_home: Option<String>,
    ssh_moved: bool,
}

/// What a command puts in a push's environment over its caller's; None where the shell has yet to settle the value.
type PushEnv = BTreeMap<String, Option<String>>;

impl PushScope {
    /// Read the files git reads, in its order: system, global, the common config, the worktree's own where
    /// `extensions.worktreeConfig` is on, then the lines the environment holds. Err: what cannot be read of it, and the form
    /// that can.
    fn read(ctx: &LiveFactContext, dir: &str, own: &PushEnv) -> Result<Self, String> {
        let given = |name: &str| own.get(name).cloned().unwrap_or_else(|| ctx.environ.get(name).cloned()).filter(|v| !v.is_empty());
        let caller = ctx.environ.get("HOME").filter(|h| !h.is_empty());
        let env = |name: &str| given(name).map(|v| match (v.strip_prefix("~/"), caller) {
            (Some(rest), Some(home)) => Path::new(home).join(rest),
            _ => Path::new(dir).join(v),
        });
        let home = env("HOME");
        let unsettled = |name: &str| matches!(own.get(name), Some(None));
        let mut scope = Self {
            // As an include that does not read: a name no config here holds may stand in the file the shell picks.
            unread: ["HOME", "XDG_CONFIG_HOME", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"].into_iter().any(unsettled),
            ssh_home: caller.cloned(),
            ssh_moved: unsettled("GIT_SSH_COMMAND") || given("GIT_SSH_COMMAND")
                .is_some_and(|v| v.split_whitespace().any(|w| w.starts_with("-F") || w.to_ascii_lowercase().contains("hostname"))),
            ..Self::default()
        };
        if !own.contains_key("GIT_CONFIG_NOSYSTEM") && !ctx.environ.contains_key("GIT_CONFIG_NOSYSTEM") {
            scope.load(ctx, &env("GIT_CONFIG_SYSTEM").unwrap_or_else(|| "/etc/gitconfig".into()), home.as_deref(), true, 0);
        }
        if own.contains_key("GIT_CONFIG_GLOBAL") || ctx.environ.contains_key("GIT_CONFIG_GLOBAL") {
            if let Some(path) = env("GIT_CONFIG_GLOBAL") {
                scope.load(ctx, &path, home.as_deref(), true, 0);
            }
        } else {
            let xdg = env("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
            for path in [xdg.map(|x| x.join("git/config")), home.as_ref().map(|h| h.join(".gitconfig"))].into_iter().flatten() {
                scope.load(ctx, &path, home.as_deref(), true, 0);
            }
        }
        let picks = ["GIT_DIR", "GIT_COMMON_DIR"];
        let plain = |name: &str, why: &str| format!("{name} names the repository it pushes from, and {why}; push with `git -C DIR push REMOTE BRANCH` and no {name}");
        if let Some(name) = picks.into_iter().find(|n| unsettled(n)) {
            return Err(plain(name, "the shell has yet to settle it"));
        }
        if let Some(gitdir) = env("GIT_DIR").map(|d| d.to_string_lossy().into_owned()).or_else(|| find_git_dir(dir)) {
            let common = env("GIT_COMMON_DIR").unwrap_or_else(|| PathBuf::from(git_common_dir(&gitdir)));
            let common_cfg_path = common.join("config");
            let own_cfg = cached_git_config_in(Some(ctx), &common_cfg_path).map_err(|_| match picks.into_iter().find(|n| given(n).is_some()) {
                Some(name) => plain(name, "no git config reads there"),
                None => format!("the git config of {dir} does not read; mend it (`git config --list` names the line), then push"),
            })?;
            scope.apply_loaded(ctx, &common_cfg_path, &own_cfg, home.as_deref(), true, 0);
            if scope.has_worktree_config_ext {
                scope.load(ctx, &Path::new(&gitdir).join("config.worktree"), home.as_deref(), own_cfg.has_worktree_config_ext, 0);
            }
            scope.no_remote_files = ["remotes", "branches"].iter().all(|kind| match fs::read_dir(common.join(kind)) {
                Ok(mut files) => files.next().is_none(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            });
            scope.top = Path::new(dir).ancestors().find(|d| d.join(".git").symlink_metadata().is_ok()).map(Path::to_path_buf);
            scope.branch = head_branch(&gitdir);
        }
        scope.take_environment(ctx, own, &given, home.as_deref())?;
        Ok(scope)
    }

    /// The config lines the environment holds (git-config(1) GIT_CONFIG_COUNT), which git reads after every file.
    fn take_environment(&mut self, ctx: &LiveFactContext, own: &PushEnv, given: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Result<(), String> {
        let unread = |name: &str| format!("{name} sets a git config line nobody here can read; set it with `git config` in its own command, then push without {name}");
        let held = |name: &str| own.contains_key(name) || given(name).is_some();
        if held("GIT_CONFIG_PARAMETERS") {
            return Err(unread("GIT_CONFIG_PARAMETERS"));
        }
        if !held("GIT_CONFIG_COUNT") {
            return Ok(());
        }
        let count: usize = given("GIT_CONFIG_COUNT").and_then(|n| n.trim().parse().ok()).ok_or_else(|| unread("GIT_CONFIG_COUNT"))?;
        for i in 0..count {
            let (key, value) = (format!("GIT_CONFIG_KEY_{i}"), format!("GIT_CONFIG_VALUE_{i}"));
            let name = given(&key).ok_or_else(|| unread(&key))?;
            let line = GitCfgLine::named(&name, given(&value).unwrap_or_default());
            let settled = !matches!(own.get(&value), Some(None)) && held(&value);
            match (line.section.as_str(), line.key.as_str()) {
                ("include" | "includeif", "path") if settled => self.include(ctx, Path::new("/"), &line, home, true, 0),
                _ if settled => self.now.take(line),
                ("remote", "url" | "pushurl" | "pushdefault") | ("branch", "remote" | "pushremote") | ("url" | "include" | "includeif", _) => {
                    return Err(unread(&value));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// One config file and, as git does at that line, the files it includes: a missing one holds nothing, and one past a
    /// plain local path (or past git's own depth of ten) is `unread`. A conditional include is never evaluated: it may hold.
    fn load(&mut self, ctx: &LiveFactContext, path: &Path, home: Option<&Path>, sure: bool, depth: u8) {
        if path == Path::new("/dev/null") {
            return;
        }
        let cfg = match fs::canonicalize(path).and_then(|real| cached_git_config_in(Some(ctx), &real)) {
            Ok(cfg) => cfg,
            Err(e) => {
                self.unread |= e.kind() != std::io::ErrorKind::NotFound;
                return;
            }
        };
        self.apply_loaded(ctx, path, &cfg, home, sure, depth);
    }

    fn apply_loaded(&mut self, ctx: &LiveFactContext, path: &Path, cfg: &CachedGitConfig, home: Option<&Path>, sure: bool, depth: u8) {
        self.has_worktree_config_ext |= cfg.has_worktree_config_ext;
        for line in &cfg.push_lines {
            if matches!(line.section.as_str(), "include" | "includeif") && line.key == "path" {
                self.include(ctx, path, line, home, sure, depth);
            } else if sure {
                self.now.take(line.clone());
            } else {
                self.may.take(line.clone());
            }
        }
    }

    fn include(&mut self, ctx: &LiveFactContext, from: &Path, line: &GitCfgLine, home: Option<&Path>, sure: bool, depth: u8) {
        let target = match (line.value.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => from.parent().unwrap_or(Path::new("/")).join(&line.value),
        };
        if line.value.is_empty() || line.value.starts_with("%(") || target.components().any(|c| c.as_os_str().as_encoded_bytes().starts_with(b"~")) || depth >= 10 {
            self.unread = true;
        } else {
            self.load(ctx, &target, home, sure && line.section == "include", depth + 1);
        }
    }

    /// Every address a push to `name` may go to, rewritten as git rewrites it; None when no config here holds the name and it is
    /// neither an address nor a path.
    fn addresses(&self, name: &str) -> Option<Vec<String>> {
        let none = (Vec::new(), Vec::new());
        let (urls, pushurls) = self.now.remotes.get(name).unwrap_or(&none);
        let (may_urls, may_pushurls) = self.may.remotes.get(name).unwrap_or(&none);
        let own = [name.to_string()];
        let fetched = urls.iter().filter(|_| pushurls.is_empty()).chain(may_urls);
        let mut raw: Vec<(&String, bool)> = fetched.map(|u| (u, false)).chain(pushurls.iter().chain(may_pushurls).map(|u| (u, true))).collect();
        let held = !raw.is_empty();
        if !held {
            raw.push((&own[0], false));
        }
        let mut out = Vec::new();
        for (url, push_only) in raw {
            // git's pushInsteadOf rewrites a url and never a pushurl.
            let for_push = if push_only { None } else { longest_rewrite(url, &self.now.push_instead_of) };
            out.push(for_push.or_else(|| longest_rewrite(url, &self.now.instead_of)).unwrap_or_else(|| url.clone()));
            let rules = self.may.push_instead_of.iter().chain(&self.may.instead_of);
            out.extend(rules.filter_map(|(prefix, base)| url.strip_prefix(prefix.as_str()).map(|rest| format!("{base}{rest}"))));
        }
        let path = || self.top.as_ref().is_some_and(|top| top.join(name).exists());
        (held || out.iter().any(|u| u != name) || name.contains(['/', ':']) || name == "." || path()).then_some(out)
    }

    /// The remotes a push that names none may go to. `moved`: the branches the command may have moved to, and whether git
    /// could have given each a remote the config does not hold yet (a first checkout, a new upstream): then any remote.
    fn default_remotes(&self, moved: &[(String, bool)]) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = self.may.push_default.iter().cloned().collect();
        names.extend(self.may.branches.values().flat_map(|(push, fetch)| push.iter().chain(fetch).cloned()));
        if self.may.remotes.contains_key("origin") || (self.now.remotes.is_empty() && names.is_empty()) {
            names.extend(self.may.remotes.keys().cloned());
        }
        for (branch, open) in moved {
            let held = self.now.branches.contains_key(branch) || !self.now.push_default.is_empty();
            if branch.is_empty() || (*open && !held) {
                names.extend(self.now.remotes.keys().chain(self.may.remotes.keys()).cloned());
            } else {
                names.insert(self.now.default_remote(Some(branch)));
            }
        }
        // What the files say now is dropped only where it names nothing and the command itself gives a remote.
        let now = self.now.default_remote(self.branch.as_deref());
        if names.is_empty() || self.addresses(&now).is_some() {
            names.insert(now);
        }
        names
    }

    /// Whether nothing git reads here names a place to push to: a repository, every config file of it read, and no remote, no
    /// address rewrite and no remote file in any. A push to a remote's name from there fails in git and reaches nobody.
    fn remoteless(&self) -> bool {
        self.no_remote_files && !self.unread && [&self.now, &self.may].into_iter()
            .all(|c| c.remotes.is_empty() && c.instead_of.is_empty() && c.push_instead_of.is_empty())
    }

    /// Every GitHub repository a push to `name` may reach, and why an address of it cannot be said.
    fn slugs(&self, name: &str) -> (BTreeSet<String>, Option<String>) {
        let (mut slugs, mut untold) = (BTreeSet::new(), None);
        for address in self.addresses(name).unwrap_or_default().iter().filter_map(|u| parse_address(u)) {
            match self.on_github(&address) {
                Ok(true) => {
                    slugs.insert(address.slug);
                }
                Ok(false) => {}
                Err(why) => untold = Some(why),
            }
        }
        (slugs, untold)
    }

    /// Whether an address is GitHub's, by its own host or by the machine ssh takes that host for.
    fn on_github(&self, address: &Address) -> Result<bool, String> {
        let host = &address.host;
        if !address.ssh || is_github(host) {
            return Ok(is_github(host));
        }
        if self.ssh_moved {
            return Err(format!("its GIT_SSH_COMMAND may give the ssh host `{host}` another machine; push without it"));
        }
        ssh_machine(self.ssh_home.as_deref(), host).map(|name| is_github(&name)).map_err(|why| {
            format!("the ssh host `{host}` may be another machine: {why}; put a `Host {host}` block with its HostName at the top of ~/.ssh/config, then push")
        })
    }
}

fn read_git_remote_slugs(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dir = args.as_str().ok_or("git.remote_slugs wants a directory")?;
    let Some(scope) = find_git_dir(dir).and_then(|_| PushScope::read(ctx, dir, &PushEnv::new()).ok()) else { return Ok(Value::Null) };
    let mut slugs = Map::new();
    for name in scope.now.remotes.keys().chain(scope.may.remotes.keys()) {
        let (goes, untold) = scope.slugs(name);
        let mut goes = goes.into_iter();
        if let (Some(slug), None, None) = (goes.next(), goes.next(), untold) {
            slugs.insert(name.clone(), Value::String(slug));
        }
    }
    Ok(Value::Object(slugs))
}

/// `git.push_to` (host.d.ts): where a push goes, with the config lines its own command writes first.
fn read_git_push_to(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    #[derive(serde::Deserialize)]
    struct Ask {
        dir: String,
        to: Vec<String>,
        moved: Vec<(String, bool)>,
        set: Vec<(String, Option<String>)>,
        #[serde(default)]
        env: PushEnv,
    }
    let ask: Ask = serde_json::from_value(args.clone()).map_err(|e| format!("git.push_to wants {{dir, to, moved, set, env}}: {e}"))?;
    let mut scope = match PushScope::read(ctx, &ask.dir, &ask.env) {
        Ok(scope) => scope,
        Err(why) => return Ok(json!({ "slugs": [], "unknown": [], "unsettled": false, "untold": why, "remoteless": false })),
    };
    let mut dark = BTreeSet::new();
    let mut unsettled = false;
    for (name, value) in ask.set {
        let open = value.is_none();
        let line = GitCfgLine::named(&name, value.unwrap_or_default());
        if !open {
            scope.may.take(line);
        } else if line.sub.is_empty() || line.section == "branch" {
            unsettled |= ask.to.is_empty();
        } else {
            dark.insert(line.sub);
        }
    }
    let names = if ask.to.is_empty() { scope.default_remotes(&ask.moved) } else { ask.to.iter().cloned().collect() };
    unsettled |= names.iter().any(|n| dark.contains(n));
    let mut unknown: Vec<&String> = names.iter().filter(|n| scope.addresses(n).is_none() && !dark.contains(*n)).collect();
    // The words of a named push are one remote's names (before and after a rename): one known is enough.
    if !ask.to.is_empty() && unknown.len() < names.len() {
        unknown.clear();
    }
    if scope.unread && !unknown.is_empty() {
        unsettled = true;
        unknown.clear();
    }
    let (mut slugs, mut untold) = (BTreeSet::new(), None);
    for (goes, why) in names.iter().map(|n| scope.slugs(n)) {
        slugs.extend(goes);
        untold = untold.or(why);
    }
    let remoteless = dark.is_empty() && scope.remoteless();
    Ok(json!({ "slugs": slugs, "unknown": unknown, "unsettled": unsettled, "untold": untold, "remoteless": remoteless }))
}

/// How a bounded git call ended: it exited (with its code and capped stdout), the deadline killed it, or it never
/// ran (no deadline could be made, or git did not spawn).
pub(crate) enum GitRun {
    Exited(i32, String),
    OutOfTime,
    Failed,
}

pub(crate) fn run_git_bounded_ex(at: &str, args: &[&str], seconds: f64) -> GitRun {
    run_git_bounded_ex_with(None, at, args, seconds)
}

fn is_full_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn dag_cache_eligible(at: &str, no_replace: bool) -> bool {
    let Some((_, common)) = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(at)) else {
        return false;
    };
    if common.join("shallow").exists() || common.join("info/grafts").exists() {
        return false;
    }
    if !no_replace && fs::read_dir(common.join("refs/replace")).ok().is_some_and(|mut it| it.next().is_some()) {
        return false;
    }
    true
}

fn resolve_oid_or_commit_ref(at: &Path, spec: &str) -> Option<String> {
    if is_full_oid(spec) {
        return Some(spec.to_ascii_lowercase());
    }
    fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(at, spec)
}

#[derive(Clone)]
struct NoCacheRunErr;

impl fleetd_infra::revlist_cache::CachedFailure for NoCacheRunErr {
    fn cached_failure() -> Self {
        Self
    }
}

fn bounded_git_fastpath(at: &str, args: &[&str], seconds: f64) -> Option<GitRun> {
    let (no_replace, rest) = match args.first() {
        Some(&"--no-replace-objects") => (true, &args[1..]),
        _ => (false, args),
    };
    let at_path = Path::new(at);
    match rest {
        ["show-ref", "--verify", "--hash", full_ref]
            if full_ref.starts_with("refs/heads/") || full_ref.starts_with("refs/remotes/") =>
        {
            let oid = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(at_path, full_ref)?;
            Some(GitRun::Exited(0, format!("{oid}\n")))
        }
        ["rev-parse", "--show-toplevel"] => {
            let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(at_path)?;
            Some(GitRun::Exited(0, format!("{}\n", top.display())))
        }
        ["rev-parse", spec]
        | ["rev-parse", "--verify", spec]
        | ["rev-parse", "--verify", "--quiet" | "-q", spec]
        | ["rev-parse", "--verify", "--end-of-options", spec]
        | ["rev-parse", "--verify", "--quiet" | "-q", "--end-of-options", spec]
            if !spec.starts_with('-') =>
        {
            let oid = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(at_path, spec)?;
            Some(GitRun::Exited(0, format!("{oid}\n")))
        }
        ["merge-base", "--is-ancestor", anc, tip] if !anc.starts_with('-') && !tip.starts_with('-') => {
            if !dag_cache_eligible(at, no_replace) {
                return None;
            }
            let (anc_oid, tip_oid) = (resolve_oid_or_commit_ref(at_path, anc)?, resolve_oid_or_commit_ref(at_path, tip)?);
            match fleetd_infra::revlist_cache::is_ancestor(at_path, &anc_oid, &tip_oid, || {
                match run_git_bounded_spawn(None, at, args, seconds) {
                    GitRun::Exited(0, _) => Ok(true),
                    GitRun::Exited(1, _) => Ok(false),
                    other => Err(other),
                }
            }) {
                Ok(true) => Some(GitRun::Exited(0, String::new())),
                Ok(false) => Some(GitRun::Exited(1, String::new())),
                Err(run) => Some(run),
            }
        }
        ["merge-base", a, b] if !a.starts_with('-') && !b.starts_with('-') => {
            if !dag_cache_eligible(at, no_replace) {
                return None;
            }
            let (a_oid, b_oid) = (resolve_oid_or_commit_ref(at_path, a)?, resolve_oid_or_commit_ref(at_path, b)?);
            match fleetd_infra::revlist_cache::merge_base_oid(at_path, &a_oid, &b_oid, || {
                match run_git_bounded_spawn(None, at, args, seconds) {
                    GitRun::Exited(0, out) => {
                        let base = out.trim();
                        if is_full_oid(base) { Ok(Some(base.to_ascii_lowercase())) } else { Err(GitRun::Exited(0, out)) }
                    }
                    GitRun::Exited(1, _) => Ok(None),
                    other => Err(other),
                }
            }) {
                Ok(Some(oid)) => Some(GitRun::Exited(0, format!("{oid}\n"))),
                Ok(None) => Some(GitRun::Exited(1, String::new())),
                Err(run) => Some(run),
            }
        }
        ["rev-list", "--count", range]
        | ["rev-list", "--count", "--first-parent", range]
        | ["rev-list", "--first-parent", "--count", range]
            if !range.starts_with('-') && !range.contains("...") =>
        {
            if !dag_cache_eligible(at, no_replace) {
                return None;
            }
            let (base_spec, tip_spec) = range.split_once("..")?;
            if base_spec.is_empty() || tip_spec.is_empty() || tip_spec.contains("..") {
                return None;
            }
            let (base_oid, tip_oid) = (resolve_oid_or_commit_ref(at_path, base_spec)?, resolve_oid_or_commit_ref(at_path, tip_spec)?);
            let first_parent = rest.contains(&"--first-parent");
            let mut failed_run: Option<GitRun> = None;
            let compute = || match run_git_bounded_spawn(None, at, args, seconds) {
                GitRun::Exited(0, out) => out.trim().parse::<u64>().map_err(|_| {
                    failed_run = Some(GitRun::Exited(0, out));
                    NoCacheRunErr
                }),
                other => {
                    failed_run = Some(other);
                    Err(NoCacheRunErr)
                }
            };
            let res = if first_parent {
                fleetd_infra::revlist_cache::count_first_parent(at_path, &base_oid, &tip_oid, compute)
            } else {
                fleetd_infra::revlist_cache::count_one_way(at_path, &base_oid, &tip_oid, compute)
            };
            match res {
                Ok(n) => Some(GitRun::Exited(0, format!("{n}\n"))),
                Err(_) => failed_run,
            }
        }
        _ => None,
    }
}

fn run_git_bounded_spawn(git_bin: Option<&Path>, at: &str, args: &[&str], seconds: f64) -> GitRun {
    #[cfg(test)]
    TEST_BOUNDED_GIT_SPAWNS.with(|c| c.set(c.get() + 1));
    let mut cmd = match git_bin {
        Some(bin) => Command::new(bin),
        None => Command::new("git"),
    };
    cmd.arg("-C")
        .arg(at)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(seconds.clamp(0.005, 30.0)), GIT_OUTPUT_CAP) {
        // A signal has no exit code. In particular, never invent merge-base's definitive “no” (1).
        Ok(got) if got.finished() => got.code().map_or(GitRun::Failed, |code| GitRun::Exited(code, got.out_text())),
        Ok(_) => GitRun::OutOfTime,
        Err(_) => GitRun::Failed,
    }
}

pub(crate) fn run_git_bounded_ex_with(git_bin: Option<&Path>, at: &str, args: &[&str], seconds: f64) -> GitRun {
    if git_bin.is_none() {
        if let Some(ans) = bounded_git_fastpath(at, args, seconds) {
            return ans;
        }
    }
    run_git_bounded_spawn(git_bin, at, args, seconds)
}

pub(crate) fn run_git_bounded(at: &str, args: &[&str], seconds: f64) -> Option<(i32, String)> {
    match run_git_bounded_ex(at, args, seconds) {
        GitRun::Exited(rc, out) => Some((rc, out)),
        _ => None,
    }
}

const GIT_IGNORED_CACHE_MAX_ENTRIES: usize = 512;
const GIT_IGNORED_MAX_DEPTH: usize = 32;

type IgnoreStampVec = Vec<Option<GitConfigStamp>>;

#[derive(Default)]
struct GitIgnoredCache {
    tick: u64,
    entries: BTreeMap<(PathBuf, String), (u64, IgnoreStampVec, bool)>,
}

static GIT_IGNORED_CACHE: OnceLock<Mutex<GitIgnoredCache>> = OnceLock::new();

fn git_ignored_cache() -> &'static Mutex<GitIgnoredCache> {
    GIT_IGNORED_CACHE.get_or_init(Default::default)
}

fn opt_settled_stamp(path: &Path) -> Option<(Option<GitConfigStamp>, bool)> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            let (st, settled) = git_config_stamp(&m);
            Some((Some(st), settled))
        }
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some((None, true)),
        Err(_) => None,
    }
}

fn ignore_cache_key_and_stamps(ctx: Option<&LiveFactContext>, dir: &str, path: &str) -> Option<((PathBuf, String), IgnoreStampVec)> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(Path::new(dir))?;
    let (gitdir, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(dir))?;
    let raw_target = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Path::new(dir).join(path)
    };
    let norm = PathBuf::from(fleetd_infra::shell::normpath(raw_target.to_str()?));
    let rel = norm.strip_prefix(&top).ok()?;
    let rel_str = rel.to_str()?;
    if rel_str.is_empty() || rel.components().count() > GIT_IGNORED_MAX_DEPTH {
        return None;
    }
    // Decline caching if repo or system config declares core.excludesFile or [include*].
    for cfg_path in [common.join("config"), PathBuf::from("/etc/gitconfig")] {
        match cached_git_config_in(ctx, &cfg_path) {
            Ok(cfg) if cfg.has_excludes_file || cfg.has_hiderefs_or_include => return None,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    let mut watch_paths = vec![
        gitdir.join("index"),
        common.join("info/exclude"),
        common.join("config"),
        PathBuf::from("/etc/gitconfig"),
    ];
    let mut cur = top.clone();
    watch_paths.push(cur.join(".gitignore"));
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            cur.push(comp);
            watch_paths.push(cur.join(".gitignore"));
        }
    }
    let mut stamps = Vec::with_capacity(watch_paths.len());
    for wp in &watch_paths {
        let (st, settled) = opt_settled_stamp(wp)?;
        if !settled {
            return None;
        }
        stamps.push(st);
    }
    Some(((common, rel_str.to_owned()), stamps))
}

fn read_git_ignored(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let arr = args.as_array().ok_or("git.ignored wants [dir, path]")?;
    let (Some(dir), Some(path)) = (arr.first().and_then(Value::as_str), arr.get(1).and_then(Value::as_str)) else { return Ok(Value::Null); };
    let cache_handle = git_ignored_cache();
    let cache_probe = ignore_cache_key_and_stamps(ctx, dir, path);
    if let Some((ref key, ref stamps)) = cache_probe {
        if let Ok(mut c) = cache_handle.lock() {
            let hit = c.entries.get(key).and_then(|(_, saved, ignored)| (saved == stamps).then_some(*ignored));
            if let Some(ignored) = hit {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(key) {
                    entry.0 = tick;
                }
                return Ok(Value::Bool(ignored));
            }
        }
    }
    let ans = match run_git_bounded(dir, &["check-ignore", "-q", "--", path], 2.0) {
        Some((0, _)) => Some(true),
        Some((1, _)) => Some(false),
        _ => None,
    };
    if let (Some(ignored), Some((key, stamps))) = (ans, cache_probe) {
        if ignore_cache_key_and_stamps(ctx, dir, path).is_some_and(|(k2, s2)| k2 == key && s2 == stamps) {
            if let Ok(mut c) = cache_handle.lock() {
                if !c.entries.contains_key(&key) && c.entries.len() >= GIT_IGNORED_CACHE_MAX_ENTRIES {
                    if let Some(oldest) = c.entries.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) {
                        c.entries.remove(&oldest);
                    }
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert(key, (tick, stamps, ignored));
            }
        }
    }
    Ok(ans.map_or(Value::Null, Value::Bool))
}

/// `git.tracked {dir, paths}`: true ONLY when `dir` sits inside a git checkout and EVERY path in `paths` resolves
/// (following symlinks via `canonicalize`) to an existing regular file strictly inside that checkout's worktree root
/// that `git ls-files` tracks. Missing, untracked, symlink-escaping, `.git/*`, or non-checkout paths return false.
fn read_git_tracked(args: &Value) -> Result<Value, String> {
    let ask = args.as_object().ok_or("git.tracked wants {dir, paths}")?;
    let dir = ask.get("dir").and_then(Value::as_str).ok_or("git.tracked wants dir: string")?;
    let raw_paths = ask.get("paths").and_then(Value::as_array).ok_or("git.tracked wants paths: string[]")?;
    if !dir.starts_with('/') || raw_paths.is_empty() || raw_paths.len() > 64 {
        return Ok(Value::Bool(false));
    }
    let Some((0, top_raw)) = run_git_bounded(dir, &["rev-parse", "--show-toplevel"], 2.0) else {
        return Ok(Value::Bool(false));
    };
    let top_trimmed = top_raw.trim();
    if top_trimmed.is_empty() {
        return Ok(Value::Bool(false));
    }
    let Ok(top_canon) = fs::canonicalize(top_trimmed) else {
        return Ok(Value::Bool(false));
    };
    let mut rels: Vec<String> = Vec::with_capacity(raw_paths.len());
    for item in raw_paths {
        let Some(p) = item.as_str() else { return Ok(Value::Bool(false)); };
        if p.is_empty() || p.contains('\0') {
            return Ok(Value::Bool(false));
        }
        let joined = if p.starts_with('/') { PathBuf::from(p) } else { Path::new(dir).join(p) };
        let Ok(canon) = fs::canonicalize(&joined) else { return Ok(Value::Bool(false)); };
        if !canon.is_file() {
            return Ok(Value::Bool(false));
        }
        let Ok(rel) = canon.strip_prefix(&top_canon) else { return Ok(Value::Bool(false)); };
        let Some(rel_str) = rel.to_str() else { return Ok(Value::Bool(false)); };
        if rel_str.is_empty() || rel_str == ".git" || rel_str.starts_with(".git/") {
            return Ok(Value::Bool(false));
        }
        let owned = rel_str.to_string();
        if !rels.contains(&owned) {
            rels.push(owned);
        }
    }
    if rels.is_empty() {
        return Ok(Value::Bool(false));
    }
    let Some(top_str) = top_canon.to_str() else { return Ok(Value::Bool(false)); };
    let mut git_args: Vec<&str> = vec!["--literal-pathspecs", "ls-files", "-z", "--full-name", "--"];
    git_args.extend(rels.iter().map(String::as_str));
    let Some((0, out)) = run_git_bounded(top_str, &git_args, 2.0) else {
        return Ok(Value::Bool(false));
    };
    let tracked: std::collections::HashSet<&str> = out.split('\0').filter(|s| !s.is_empty()).collect();
    Ok(Value::Bool(rels.iter().all(|r| tracked.contains(r.as_str()))))
}

fn str_list(obj: &Map<String, Value>, key: &str, lower: bool) -> Vec<String> {
    obj.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str)
        .map(|s| if lower { s.to_ascii_lowercase() } else { s.to_string() }).collect()).unwrap_or_default()
}

/// Read live or lapsed whole-setting `_settings_until` metadata for `judge.outward_allowed` from
/// `<global>/settings.json` so refusals can name when the override ends or ended.
fn read_outward_setting_until(ctx: &LiveFactContext) -> (Option<String>, Option<Value>) {
    use fleetd_infra::settings_until::{format_until_iso, parse_until_value, same_value, RECORDS};
    const KEY: &str = "judge.outward_allowed";
    let Some(doc_arc) = super::seat::live_settings_doc(&ctx.global_dir) else {
        return (None, None);
    };
    let Some(doc) = doc_arc.as_object() else {
        return (None, None);
    };
    let Some(current) = doc.get(KEY) else {
        return (None, None);
    };
    let Some(rec) = doc
        .get(RECORDS)
        .and_then(Value::as_object)
        .and_then(|m| m.get(KEY))
        .and_then(Value::as_object)
    else {
        return (None, None);
    };
    let Some(rec_val) = rec.get("value") else {
        return (None, None);
    };
    if !same_value(rec_val, current) {
        return (None, None);
    }
    let Some(exp) = rec.get("until").and_then(parse_until_value) else {
        return (None, None);
    };
    let until_iso = match rec.get("until") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => format_until_iso(exp),
    };
    let Some(until_iso) = until_iso else {
        return (None, None);
    };
    if ctx.now_epoch < exp {
        return (Some(until_iso), None);
    }
    let words: Vec<String> = rec_val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (None, Some(json!({ "until": until_iso, "words": words })))
}

const OUTWARD_RULING_CACHE_MAX_ENTRIES: usize = 16;
const OUTWARD_RULING_CACHE_MAX_BYTES: usize = 256 * 1024;

type OutwardRulingKey = (PathBuf, usize, Vec<String>);
type OutwardRulingStamp = (u64, u64, u64, i64, i64, u32, u32);

#[derive(Default)]
struct OutwardRulingCache {
    tick: u64,
    total_bytes: usize,
    entries: BTreeMap<OutwardRulingKey, (u64, OutwardRulingStamp, usize, Value)>,
}

static OUTWARD_RULING_CACHE: OnceLock<Mutex<OutwardRulingCache>> = OnceLock::new();

fn outward_ruling_cache() -> &'static Mutex<OutwardRulingCache> {
    OUTWARD_RULING_CACHE.get_or_init(Default::default)
}

fn outward_ruling_evict_path(path: &Path) {
    if let Some(c) = OUTWARD_RULING_CACHE.get() {
        if let Ok(mut guard) = c.lock() {
            let keys: Vec<OutwardRulingKey> = guard
                .entries
                .keys()
                .filter(|(p, _, _)| p == path)
                .cloned()
                .collect();
            for k in keys {
                if let Some((_, _, bytes, _)) = guard.entries.remove(&k) {
                    guard.total_bytes = guard.total_bytes.saturating_sub(bytes);
                }
            }
        }
    }
}

fn outward_ruling_stamp(meta: &fs::Metadata) -> (OutwardRulingStamp, bool) {
    use std::os::unix::fs::MetadataExt as _;
    let mtime_ns = meta.mtime().saturating_mul(NS_PER_SEC).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(NS_PER_SEC).saturating_add(meta.ctime_nsec());
    let now_ns = fleetd_infra::time::unix_now_ns();
    let settled = now_ns.is_some_and(|now| now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(GIT_CONFIG_RACY_NS));
    ((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns, meta.mode(), meta.uid()), settled)
}

fn read_outward_ruling(ctx: &LiveFactContext) -> Value {
    use fleetd_chat::owner_cards::{filed_by_owner, DECISIONS_LEDGER, OWNER};
    use fleetd_chat::settings::Settings as ChatSettings;
    use fleetd_infra::ledger::{Bounds, Fault, Ledger};

    const KEY: &str = "judge.outward_allowed";
    const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
    let path = ctx.global_dir.join(DECISIONS_LEDGER);
    let pre_meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            outward_ruling_evict_path(&path);
            return json!({ "status": "none" });
        }
        Err(e) => {
            outward_ruling_evict_path(&path);
            return json!({ "status": "unread", "why": format!("cannot stat {}: {e}", path.display()) });
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            outward_ruling_evict_path(&path);
            return json!({ "status": "unread", "why": format!("{} is not a regular file", path.display()) });
        }
        Ok(meta) => meta,
    };
    let max_bytes = ctx
        .settings
        .get("console.decisions_read_bytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1024)
        .unwrap_or(DEFAULT_MAX_BYTES);

    let chat_settings = ChatSettings::new(&ctx.global_dir);
    let mut owner_names: BTreeSet<String> = fleetd_chat::needs_act::owner_names(&chat_settings)
        .into_iter()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    owner_names.insert(OWNER.to_owned());

    let (stamp, settled) = outward_ruling_stamp(&pre_meta);
    let cache_key: OutwardRulingKey = (path.clone(), max_bytes, owner_names.iter().cloned().collect());
    if settled {
        if let Ok(mut c) = outward_ruling_cache().lock() {
            let hit = c.entries.get(&cache_key).and_then(|(_, cached_stamp, _, val)| {
                (*cached_stamp == stamp).then(|| val.clone())
            });
            if let Some(val) = hit {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(&cache_key) {
                    entry.0 = tick;
                }
                return val;
            }
        }
    }

    let fmt_fault = |f: Fault| match f {
        Fault::Read(why) => format!("cannot read {}: {why}", path.display()),
        Fault::NotPrivate => format!("cannot read {}: not a private regular file", path.display()),
        other => format!("cannot read {}: {other:?}", path.display()),
    };
    let mut ledger = match Ledger::open_bounded(path.clone(), Bounds::default(), Some(max_bytes)) {
        Ok(l) => l,
        Err(f) => return json!({ "status": "unread", "why": fmt_fault(f) }),
    };
    let tail = match ledger.read_bounded_jsonl(max_bytes) {
        Ok(t) => t,
        Err(f) => return json!({ "status": "unread", "why": fmt_fault(f) }),
    };

    let mut folded: BTreeMap<String, (Option<usize>, Map<String, Value>)> = BTreeMap::new();
    for (seq, maybe_row) in tail.rows.into_iter().enumerate() {
        let Some(row) = maybe_row else {
            return json!({ "status": "unread", "why": format!("{} contains a non-object JSON line", path.display()) });
        };
        let kind = row.get("kind");
        if !(matches!(kind, None | Some(Value::Null)) || kind.and_then(Value::as_str) == Some("decision")) {
            continue;
        }
        let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let has_verdict = row.get("verdict").is_some_and(Value::is_object);
        let entry = folded.entry(id.to_owned()).or_insert_with(|| (None, Map::new()));
        if has_verdict && entry.0.is_none() {
            entry.0 = Some(seq);
        }
        entry.1 = row;
    }

    let mut newest: Option<(i64, u32, usize, Value)> = None;
    for (card_id, (verdict_seq, row)) in folded {
        if filed_by_owner(&row) {
            continue;
        }
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "decided" | "delivered") {
            continue;
        }
        let Some(verdict) = row.get("verdict").and_then(Value::as_object) else {
            continue;
        };
        let door_ok = verdict
            .get("door")
            .and_then(Value::as_str)
            .is_some_and(|d| !d.trim().is_empty());
        let by_ok = verdict
            .get("by")
            .and_then(Value::as_str)
            .is_some_and(|b| owner_names.contains(&b.trim().to_lowercase()));
        if !door_ok || !by_ok {
            continue;
        }
        let Some(ts_str) = verdict.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let Some(ts) = UtcTimestamp::parse_rfc3339(ts_str).or_else(|| UtcTimestamp::parse_iso_utc(ts_str)) else {
            continue;
        };
        let Some(auth) = verdict.get("authorize").and_then(Value::as_object) else {
            continue;
        };
        if auth.get("kind").and_then(Value::as_str) != Some("settings")
            || auth.get("key").and_then(Value::as_str) != Some(KEY)
        {
            continue;
        }
        let Some(action) = auth.get("action").and_then(Value::as_str) else {
            continue;
        };
        let payload = match action {
            "revert" => json!({ "status": "reverted", "card": card_id, "ts": ts_str }),
            "set" => {
                let Some(arr) = auth.get("value").and_then(Value::as_array) else {
                    continue;
                };
                if !arr.iter().all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) {
                    continue;
                }
                let words: Vec<String> = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
                json!({ "status": "set", "card": card_id, "ts": ts_str, "words": words })
            }
            _ => continue,
        };
        let (secs, nanos) = ts.unix_parts();
        let seq = verdict_seq.unwrap_or(0);
        let key = (secs, nanos, seq);
        if newest.as_ref().is_none_or(|(s, n, q, _)| key >= (*s, *n, *q)) {
            newest = Some((secs, nanos, seq, payload));
        }
    }

    let out = newest.map_or_else(|| json!({ "status": "none" }), |(_, _, _, v)| v);
    if settled && out.get("status").and_then(Value::as_str) != Some("unread") {
        let post_ok = fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .is_some_and(|m| outward_ruling_stamp(&m).0 == stamp);
        if post_ok {
            let approx_bytes = 128
                + path.as_os_str().len()
                + cache_key.2.iter().map(|s| s.capacity() + 24).sum::<usize>()
                + fleetd_infra::heap::HeapSize::heap_bytes(&out);
            if approx_bytes <= OUTWARD_RULING_CACHE_MAX_BYTES / 2 {
                if let Ok(mut c) = outward_ruling_cache().lock() {
                    if let Some((_, _, old_bytes, _)) = c.entries.remove(&cache_key) {
                        c.total_bytes = c.total_bytes.saturating_sub(old_bytes);
                    }
                    while c.entries.len() >= OUTWARD_RULING_CACHE_MAX_ENTRIES
                        || c.total_bytes.saturating_add(approx_bytes) > OUTWARD_RULING_CACHE_MAX_BYTES
                    {
                        let Some(oldest) = c.entries.iter().min_by_key(|(_, (t, _, _, _))| *t).map(|(k, _)| k.clone()) else {
                            break;
                        };
                        if let Some((_, _, old_bytes, _)) = c.entries.remove(&oldest) {
                            c.total_bytes = c.total_bytes.saturating_sub(old_bytes);
                        }
                    }
                    c.tick = c.tick.wrapping_add(1);
                    let tick = c.tick;
                    c.total_bytes = c.total_bytes.saturating_add(approx_bytes);
                    c.entries.insert(cache_key, (tick, stamp, approx_bytes, out.clone()));
                }
            }
        }
    }
    out
}

/// `public.known`: the setting's slugs and the public rows of the visibility file, and beside them its private rows. No file is a list with nothing on it;
/// a file that is there and yields nothing though it should is `unread`, never an empty list.
fn read_public_known(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("public.known wants object")?;
    let mut known: BTreeSet<String> = str_list(obj, "public_repos", true).into_iter().filter(|s| !s.is_empty()).collect();
    let mut private = BTreeSet::new();
    let mut unknown = BTreeSet::new();
    let mut unread = None;
    if let Some(cache) = obj.get("visibility_cache").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        use fleetd_store::registry_publish::visibility;
        let path = ctx.fab_home().join("_global/.state").join(cache);
        match visibility::read(&path) {
            Ok(None) => {}
            Err(why) => unread = Some(why),
            // The writer's shape: {"version": 1, "repos": {slug: {visibility, why, checked_at}}}. A public row counts at any age.
            Ok(Some((_, doc))) => match doc.get("repos").and_then(Value::as_object) {
                None => unread = Some(format!("{} holds no \"repos\" table", path.display())),
                Some(repos) => {
                    // gh prints PUBLIC where the file's writer wrote public, so a row written by hand may hold either.
                    let said = |row: &Value| row.get("visibility").and_then(Value::as_str).map(str::to_ascii_lowercase);
                    if !repos.is_empty() && repos.values().all(|row| said(row).is_none()) {
                        unread = Some(format!("{}: no row of it says a visibility", path.display()));
                    } else if doc["version"] != 1 {
                        unread = Some(format!("{}: unsupported visibility version", path.display()));
                    }
                    let ttl = ctx.settings.get("judge.visibility_private_ttl_s").and_then(Value::as_u64);
                    for (slug, row) in repos {
                        let slug = slug.to_ascii_lowercase();
                        if said(row).as_deref() == Some("public") {
                            known.insert(slug);
                        } else if visibility::fresh_private(row, ctx.now_epoch, ttl) {
                            private.insert(slug);
                        } else {
                            unknown.insert(slug);
                        }
                    }
                }
            },
        }
    }
    let (outward_until, outward_expired) = read_outward_setting_until(ctx);
    let outward_ruling = read_outward_ruling(ctx);
    Ok(json!({
        "known": known,
        "private": private,
        "unknown": unknown,
        "unread": unread,
        "outward_until": outward_until,
        "outward_expired": outward_expired,
        "outward_ruling": outward_ruling,
    }))
}

const REGISTRY_CACHE_CAP: usize = 16;
const REGISTRY_RELS: [&str; 3] = ["projects.json", "registry.json", ".state/registry.json"];

pub(crate) struct CachedRegistry {
    pub(crate) projects: BTreeMap<String, Value>,
    /// Pre-resolved `(realpath, project_key)` pairs in `BTreeMap` key order for `project_for_cwd`.
    pub(crate) roots: Vec<(String, String)>,
}

struct HeldRegistry {
    global_dir: PathBuf,
    sigs: [Option<FileSig>; 3],
    reg: Arc<CachedRegistry>,
}

pub(crate) fn file_sig(path: PathBuf) -> Option<FileSig> {
    fs::metadata(&path).ok().map(|m| FileSig::of(path, &m))
}

pub(crate) fn cached_registry(ctx: &LiveFactContext) -> Arc<CachedRegistry> {
    static CACHE: OnceLock<Mutex<Vec<HeldRegistry>>> = OnceLock::new();
    let sigs = REGISTRY_RELS.map(|rel| file_sig(ctx.global_dir.join(rel)));
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|h| h.global_dir == ctx.global_dir && h.sigs == sigs) {
            let reg = Arc::clone(&held[pos].reg);
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            return reg;
        }
    }
    let mut projects = BTreeMap::new();
    for rel in REGISTRY_RELS {
        if let Ok(Some(Value::Object(map))) = read_json_opt(&ctx.global_dir.join(rel)) {
            projects = match map.get("projects") {
                Some(Value::Object(p)) => p.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                _ => map.into_iter().collect(),
            };
            break;
        }
    }
    let roots = projects
        .iter()
        .filter_map(|(k, v)| proj_path(v).map(|root| (root, k.clone())))
        .collect();
    let reg = Arc::new(CachedRegistry { projects, roots });
    let wall = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(ctx.now_epoch);
    let racy = fleetd_store::store_jit::racy_s(&ctx.global_dir);
    if sigs.iter().flatten().all(|sig| wall - sig.changed_s() >= racy) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|h| h.global_dir != ctx.global_dir);
        while held.len() >= REGISTRY_CACHE_CAP {
            held.remove(0);
        }
        held.push(HeldRegistry {
            global_dir: ctx.global_dir.clone(),
            sigs,
            reg: Arc::clone(&reg),
        });
    }
    reg
}

fn proj_path(v: &Value) -> Option<String> {
    v.get("path").or_else(|| v.get("root")).or_else(|| v.get("checkout"))
        .and_then(Value::as_str).map(|p| realpath(p).unwrap_or_else(|_| p.to_string()))
}

pub(crate) fn shared_top_of(ctx: &LiveFactContext, path: &str, rail: &str) -> Option<String> {
    if !path.starts_with('/') { return None; }
    let gitdir = find_git_dir(&realpath(path).unwrap_or_else(|_| path.to_string()))?;
    let gd = Path::new(&gitdir);
    if gd.join("commondir").is_file() || !fs::read_dir(gd.join("worktrees")).ok().is_some_and(|mut it| it.next().is_some()) {
        return None;
    }
    let top = gd.parent().and_then(Path::to_str)?;
    let profile = cached_git_config_in(Some(ctx), &gd.join("config"))
        .ok()
        .and_then(|cfg| cfg.guard_profile.clone());
    if !profile.is_some_and(|p| rail.split(',').map(str::trim).any(|w| !w.is_empty() && w == p)) {
        return None;
    }
    let top_real = realpath(top).unwrap_or_else(|_| top.to_string());
    let reg = cached_registry(ctx).roots.iter().any(|(root, _)| root == &top_real);
    reg.then_some(top_real)
}

fn read_shared_top(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("shared.top wants object")?;
    let (path, rail) = (obj.get("path").and_then(Value::as_str).unwrap_or(""), obj.get("rail_profile").and_then(Value::as_str).unwrap_or(""));
    Ok(shared_top_of(ctx, path, rail).map_or(Value::Null, Value::String))
}

fn guard_profile(config: &str) -> Option<String> {
    Config::read(config)
        .ok()?
        .get("fab \"guard\"", "profile")
        .map(|value| value.trim().to_string())
}

/// One `[section]` of a git/INI config, read the way `configparser.RawConfigParser` reads it in `_git.remote_slugs` and
/// `shared_checkout._shared_top`. This is CPython's `_read_inner`/`_handle_continuation_line`/`_handle_option` ported,
/// not an INI grammar guessed at: a real `git config` indents its FIRST option with a tab, and treating every indented
/// line as a continuation (as a naive reader does) drops the whole of `[core]`.
///
/// The rules, as CPython means them:
/// - a line's `clean` text is its strip()ped form with a `#`/`;` comment removed (a full-line comment is any line whose
///   stripped form starts with one; there are no inline comment prefixes here, so `a # c` keeps the `#`);
/// - a line is a CONTINUATION only when a section and an option are open AND its indent (the offset of its first
///   non-space character) is GREATER than the indent the current option's first line had; its clean text is appended to
///   that option's value with a newline;
/// - a BLANK line is kept in the value (empty_lines_in_values), resetting nothing; a line that is ONLY a comment is
///   dropped and no more;
/// - a `[header]` is any `[` ... `]`, the header being everything between; a repeated section merges into the first;
/// - an option is `name = value` or `name : value` (the name may hold spaces, is `rstrip`ped, and is lowercased);
///   the value is stripped and the LAST of a repeated name wins;
/// - a line with no delimiter, or an option before any section, is a parse error: the whole read is `Err`, which both
///   Python callers turn into their own null answer.
#[derive(Debug, Default)]
struct Config {
    sections: Vec<(String, BTreeMap<String, String>)>,
}

/// `_CommentSpec.strip` with no inline prefixes: remove a `^[#;].*` from the text and rstrip. `_Line.clean` is this over
/// the line's `strip()`.
fn clean_line(text: &str) -> String {
    let trimmed = text.trim();
    let mut out = trimmed;
    if let Some(first) = trimmed.chars().next() {
        if first == '#' || first == ';' {
            // A full-line comment: everything from the first character on.
            out = "";
        }
    }
    out.trim_end().to_string()
}

/// The count of leading whitespace CHARACTERS (CPython's `NONSPACECRE.search(line).start()`, a character offset).
fn indent_of(text: &str) -> usize {
    text.chars().take_while(|c| c.is_whitespace()).count()
}

impl Config {
    fn read(text: &str) -> Result<Config, String> {
        let mut out = Config::default();
        let mut cur: Option<usize> = None;
        let mut optname: Option<String> = None;
        // The indent the current option's first line had; a deeper line continues it.
        let mut indent_level: i64 = -1;
        let mut errors: Vec<String> = Vec::new();
        for (lineno, raw) in text.split('\n').enumerate() {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            let clean = clean_line(line);
            let raw_trimmed = line.trim();
            if clean.is_empty() {
                // A blank line, or one that is only a comment: CPython's `not line.clean` branch. A blank line is
                // appended to an open value; a comment-only line (`line.has_comments`) is not. Neither closes the
                // option, and neither is ever an option or a continuation: a `# note` in a real git config must not
                // fail the whole read (which would answer null where Python answers the remotes).
                if raw_trimmed.is_empty() && cur.is_some() && optname.is_some() {
                    if let (Some(at), Some(key)) = (cur, optname.as_ref()) {
                        if let Some(value) = out.sections[at].1.get_mut(key) {
                            value.push('\n');
                        }
                    }
                }
                continue;
            }
            let cur_indent = indent_of(line) as i64;
            // A continuation: a section and option are open and this line is indented deeper than the option's own line.
            let continues = cur.is_some() && optname.is_some() && cur_indent > indent_level;
            if continues {
                if let (Some(at), Some(key)) = (cur, optname.as_ref()) {
                    if let Some(value) = out.sections[at].1.get_mut(key) {
                        value.push('\n');
                        value.push_str(&clean);
                    }
                }
                continue;
            }
            indent_level = cur_indent;
            // A section header: the first `[` ... last `]`? CPython's SECTCRE is `\[(.+)\]`, greedy, on `clean`.
            if let Some(rest) = clean.strip_prefix('[') {
                if let Some(end) = rest.rfind(']') {
                    let name = rest[..end].to_string();
                    let at = match out.sections.iter().position(|(held, _)| *held == name) {
                        Some(at) => at,
                        None => {
                            out.sections.push((name, BTreeMap::new()));
                            out.sections.len() - 1
                        }
                    };
                    cur = Some(at);
                    optname = None;
                    continue;
                }
            }
            if cur.is_none() {
                return Err(format!("line {lineno}: an option before any section"));
            }
            // An option: `name` then `=` or `:` then `value` (CPython's OPTCRE, `(.*?)\s*(=|:)\s*(.*)$`), the name
            // rstripped and lowercased and the value stripped.
            let cut = clean.find(['=', ':']);
            let Some(cut) = cut else {
                errors.push(format!("line {}: {clean:?} is not an option", lineno + 1));
                continue;
            };
            let key = clean[..cut].trim_end().to_lowercase();
            if key.is_empty() {
                errors.push(format!("line {}: an option with no name", lineno + 1));
                continue;
            }
            let value = clean[cut + 1..].trim().to_string();
            let at = cur.expect("a section is open");
            out.sections[at].1.insert(key.clone(), value);
            optname = Some(key);
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        Ok(out)
    }

    /// `parser.get(section, option, fallback="")`, option case-folded as configparser's own `optionxform` does. A value
    /// the reader left as a joined list is joined with newlines and rstripped, as `_join_multiline_values` does.
    fn get(&self, section: &str, option: &str) -> Option<&str> {
        let option = option.to_lowercase();
        self.sections
            .iter()
            .find(|(name, _)| name == section)
            .and_then(|(_, opts)| opts.get(&option))
            .map(|value| value.trim_end())
    }
}

/// The shared checkout `fleet shared-ff` moves: `shared_ff.checkout`, else the `home_repo` of the running release.
fn read_shared_followed(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let named = ctx.settings.get("shared_ff.checkout").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let path = named.or_else(|| fleetd_seats::oldcopy::home_repo(super::state_claim::running_release_root().as_deref()));
    Ok(path.map_or(Value::Null, |p| Value::String(realpath(&p).unwrap_or(p))))
}

pub(crate) fn shared_opted_in(ctx: &LiveFactContext, top: &str, opted: &[String]) -> bool {
    if opted.is_empty() || top.is_empty() { return false; }
    let base = Path::new(top).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if opted.iter().any(|p| p == base) { return true; }
    let top_real = realpath(top).unwrap_or_else(|_| top.to_string());
    let reg = cached_registry(ctx);
    reg.roots.iter().any(|(root, k)| {
        root == &top_real
            && opted.iter().any(|p| {
                p == k
                    || reg.projects.get(k).and_then(|v| v.get("name")).and_then(Value::as_str)
                        == Some(p.as_str())
            })
    })
}

fn read_shared_opted_in(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("shared.opted_in wants object")?;
    let (top, opted) = (obj.get("top").and_then(Value::as_str).unwrap_or(""), str_list(obj, "projects", false));
    Ok(Value::Bool(shared_opted_in(ctx, top, &opted)))
}

fn read_claims_state(ctx: &LiveFactContext) -> Result<Value, String> {
    let now = ctx.now_epoch;
    let settings = match fleetd_tasks::settings::Settings::load(&ctx.global_dir) {
        Ok(s) => s,
        Err(why) => return Ok(json!({ "state": null, "now_mono": now, "unreadable": why, "book": null })),
    };
    let book = fleetd_tasks::custody::Book::open(&ctx.global_dir, &settings);
    let at = book.path().to_string_lossy();
    let mut grants = match book.read() {
        Ok(g) => g,
        Err(why) => return Ok(json!({ "state": null, "now_mono": now, "unreadable": why, "book": at })),
    };
    grants.now = now;
    let mut state = Map::new();
    if let Some(fence) = grants.rows.get(fleetd_tasks::custody::FENCE) {
        state.insert(fleetd_tasks::custody::FENCE.into(), fence.clone());
    }
    for (resource, grant) in grants.all_live() {
        let mut row = grant.clone();
        if let Some(end) = fleetd_tasks::custody::Grants::end(grant) {
            row.insert("exp_mono".into(), json!(end));
        }
        state.insert(resource.to_string(), Value::Object(row));
    }
    Ok(json!({ "state": state, "now_mono": now, "unreadable": null, "book": at }))
}

pub(crate) fn fab_nodes_path(ctx: &LiveFactContext) -> PathBuf {
    ctx.environ.get("FAB_NODES").filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| ctx.fab_home().join("nodes.toml"))
}

const FAB_NODES_CACHE_CAP: usize = 64;
const FAB_NODES_RACY_NS: i64 = 2_000_000_000;

type FabNodesStamp = (u64, u64, u64, i64, i64);

#[derive(Clone, Debug)]
pub(crate) struct ParsedFabNodes {
    pub hub_names: Vec<String>,
    pub nodes: Vec<(String, Vec<String>)>,
    pub has_hub: bool,
    pub ambiguous: bool,
}

impl ParsedFabNodes {
    fn parse(text: &str) -> Self {
        let ambiguous = text.contains("\"\"\"") || text.contains("'''");
        let has_hub = !ambiguous
            && text.lines().any(|l| {
                let t = l.trim();
                t == "[hub]" || t.starts_with("[hub]") || t.starts_with("[hub.")
            });
        let (mut in_hub, mut in_node, mut cur_host, mut cur_names, mut hub_names, mut nodes) =
            (false, false, None, Vec::new(), Vec::new(), Vec::new());
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            if line.starts_with('[') {
                if in_node {
                    if let Some(h) = cur_host.take() { nodes.push((h, std::mem::take(&mut cur_names))); } else { cur_names.clear(); }
                }
                let hdr: String = line.split('#').next().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
                in_hub = hdr == "[hub]";
                in_node = hdr == "[[node]]";
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let (key, val) = (k.trim(), v.split('#').next().unwrap_or("").trim());
            let unq = val.trim_matches(['"', '\'']);
            if in_hub && matches!(key, "host" | "tailnet_alias") && !unq.is_empty() { hub_names.push(unq.to_ascii_lowercase()); }
            else if in_node && key == "host" && !unq.is_empty() { cur_host = Some(unq.to_string()); cur_names.push(unq.to_ascii_lowercase()); }
            else if in_node && key == "tailnet_alias" && !unq.is_empty() { cur_names.push(unq.to_ascii_lowercase()); }
            else if in_node && key == "ssh_aliases" {
                for item in val.trim_matches(['[', ']']).split(',') {
                    let a = item.trim().trim_matches(['"', '\'']);
                    if !a.is_empty() { cur_names.push(a.to_ascii_lowercase()); }
                }
            }
        }
        if in_node { if let Some(h) = cur_host { nodes.push((h, cur_names)); } }
        ParsedFabNodes { hub_names, nodes, has_hub, ambiguous }
    }

    fn approx_bytes(&self) -> u64 {
        let hub_b: u64 = self.hub_names.iter().map(|s| s.capacity() as u64 + 24).sum();
        let node_b: u64 = self.nodes.iter().map(|(h, ns)| {
            h.capacity() as u64 + 48 + ns.iter().map(|s| s.capacity() as u64 + 24).sum::<u64>()
        }).sum();
        64 + hub_b + node_b
    }
}

#[derive(Default)]
struct FabNodesCache {
    tick: u64,
    entries: BTreeMap<PathBuf, (u64, FabNodesStamp, bool, Arc<ParsedFabNodes>)>,
}

static FAB_NODES_CACHE: OnceLock<Mutex<FabNodesCache>> = OnceLock::new();

fn fab_nodes_cache() -> &'static Mutex<FabNodesCache> {
    FAB_NODES_CACHE.get_or_init(Default::default)
}

pub(crate) fn nodes_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = Vec::new();
    if let Some(c) = FAB_NODES_CACHE.get() {
        out.push(
            fleetd_infra::heap::Reading::new(
                "hooks.facts.fab_nodes",
                "facts/git.rs:FAB_NODES_CACHE",
                "nodes.toml files",
            )
            .bound(FAB_NODES_CACHE_CAP)
            .read(c, |r, held| {
                let bytes: u64 = held.entries.iter().map(|(p, (_, _, _, v))| p.as_os_str().len() as u64 + v.approx_bytes()).sum();
                r.entries(held.entries.len()).bytes(bytes).estimate()
            }),
        );
    }
    if let Some(c) = GIT_CONFIG_CACHE.get() {
        out.push(
            fleetd_infra::heap::Reading::new(
                "hooks.git.config_files",
                "facts/git.rs:GIT_CONFIG_CACHE",
                "settled-stat-keyed git config files (PushScope, shared.top, attribution)",
            )
            .bound(GIT_CONFIG_CACHE_MAX_ENTRIES)
            .bound_bytes(GIT_CONFIG_CACHE_MAX_BYTES as u64)
            .read(c, |r, held| {
                r.entries(held.entries.len()).bytes(held.total_bytes as u64).estimate()
            }),
        );
    }
    if let Some(c) = OUTWARD_RULING_CACHE.get() {
        out.push(
            fleetd_infra::heap::Reading::new(
                "hooks.git.outward_ruling",
                "facts/git.rs:OUTWARD_RULING_CACHE",
                "settled-stat-keyed verified outward ruling from owner-decisions.jsonl",
            )
            .bound(OUTWARD_RULING_CACHE_MAX_ENTRIES)
            .bound_bytes(OUTWARD_RULING_CACHE_MAX_BYTES as u64)
            .read(c, |r, held| {
                r.entries(held.entries.len()).bytes(held.total_bytes as u64).estimate()
            }),
        );
    }
    if let Some(c) = GIT_IGNORED_CACHE.get() {
        out.push(
            fleetd_infra::heap::Reading::new(
                "hooks.git.ignored",
                "facts/git.rs:GIT_IGNORED_CACHE",
                "settled-stat-keyed git check-ignore cache",
            )
            .bound(GIT_IGNORED_CACHE_MAX_ENTRIES)
            .read(c, |r, held| {
                let bytes: u64 = held
                    .entries
                    .iter()
                    .map(|((p, rel), (_, st, _))| {
                        96 + p.as_os_str().len() as u64 + rel.capacity() as u64 + (st.len() as u64) * 48
                    })
                    .sum();
                r.entries(held.entries.len()).bytes(bytes).estimate()
            }),
        );
    }
    out
}

fn fab_nodes_stamp(meta: &fs::Metadata) -> (FabNodesStamp, bool) {
    use std::os::unix::fs::MetadataExt as _;
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let now_ns = fleetd_infra::time::unix_now_ns();
    let settled = now_ns.is_some_and(|now| now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(FAB_NODES_RACY_NS));
    ((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns), settled)
}

/// Cached read & parse of `nodes.toml` (follows symlinks as `fs::read_to_string` does), returning `Ok(None)` on NotFound.
pub(crate) fn cached_fab_nodes(ctx: &LiveFactContext) -> Result<Option<Arc<ParsedFabNodes>>, std::io::Error> {
    let path = fab_nodes_path(ctx);
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut c) = fab_nodes_cache().lock() { c.entries.remove(&path); }
            return Ok(None);
        }
        Err(e) => {
            if let Ok(mut c) = fab_nodes_cache().lock() { c.entries.remove(&path); }
            return Err(e);
        }
    };
    let (stamp, settled) = fab_nodes_stamp(&meta);
    if settled {
        if let Ok(mut c) = fab_nodes_cache().lock() {
            let hit = c.entries.get(&path).and_then(|(_, cached_stamp, cached_settled, parsed)| {
                (*cached_stamp == stamp && *cached_settled).then(|| Arc::clone(parsed))
            });
            if let Some(parsed) = hit {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(&path) {
                    entry.0 = tick;
                }
                return Ok(Some(parsed));
            }
        }
    }
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut c) = fab_nodes_cache().lock() { c.entries.remove(&path); }
            return Ok(None);
        }
        Err(e) => {
            if let Ok(mut c) = fab_nodes_cache().lock() { c.entries.remove(&path); }
            return Err(e);
        }
    };
    let parsed = Arc::new(ParsedFabNodes::parse(&text));
    if let Ok(post) = fs::metadata(&path) {
        let (post_stamp, post_settled) = fab_nodes_stamp(&post);
        if post_stamp == stamp && post_settled {
            if let Ok(mut c) = fab_nodes_cache().lock() {
                if !c.entries.contains_key(&path) && c.entries.len() >= FAB_NODES_CACHE_CAP {
                    if let Some(oldest) = c.entries.iter().min_by_key(|(_, (t, _, _, _))| *t).map(|(k, _)| k.clone()) {
                        c.entries.remove(&oldest);
                    }
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert(path, (tick, post_stamp, true, Arc::clone(&parsed)));
            }
        }
    }
    Ok(Some(parsed))
}

fn read_fab_node(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(name) = args.as_str().filter(|s| !s.is_empty()) else { return Ok(Value::Null); };
    let parsed = match cached_fab_nodes(ctx) {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(Value::Null),
        Err(_) => return Ok(json!({ "not_moved": "file-write.remote" })),
    };
    let needle = name.to_ascii_lowercase();
    if parsed.hub_names.iter().any(|n| n == &needle) { return Ok(Value::Null); }
    Ok(parsed.nodes.iter().find(|(_, ns)| ns.iter().any(|n| n == &needle)).map_or(Value::Null, |(h, _)| Value::String(h.clone())))
}

#[cfg(test)]
mod guard_profile_tests {
    use super::guard_profile;

    #[test]
    fn profile_matches_git_config_section_parsing() {
        let cases = [
            ("[fab \"guard\"]\n\tProfile = sample\n", Some("sample")),
            (
                "# repo settings\n[fab \"guard\"] ; section note\n\t; profile note\n\tProfile = sample\n",
                Some("sample"),
            ),
            (
                "[fab \"guard\"]\n\tProfile = sample # literal value text\n",
                Some("sample # literal value text"),
            ),
            (
                "[fab \"guard\"]\n\tProfile = first\n[fab \"guard\"] # section note\n\tprofile = sample\n",
                Some("sample"),
            ),
        ];
        for (config, expected) in cases {
            assert_eq!(guard_profile(config).as_deref(), expected, "{config:?}");
        }
    }
}

#[cfg(test)]
mod git_facts_security_tests {
    use super::*;
    use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
    use crate::host::FactHost;
    use crate::Event;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-hooks-git-sec-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir scratch");
        dir
    }

    fn make_host(cwd: &Path, command: &str) -> CallFactHost {
        let mut payload = Map::new();
        payload.insert("tool_name".into(), json!("Bash"));
        payload.insert("tool_input".into(), json!({ "command": command }));
        payload.insert("cwd".into(), json!(cwd.to_string_lossy().into_owned()));
        let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        CallFactHost::with_live_readers(Arc::new(LiveFactContext::new(
            cwd.to_path_buf(),
            cwd.to_path_buf(),
            scalars,
            payload,
            BTreeMap::new(),
            Arc::new(BTreeMap::new()),
            Arc::new(FactCaps::default()),
            None,
        )))
    }

    #[test]
    fn dynamic_pre_verb_words_do_not_drop_git_calls_and_mark_at_uncertain() {
        let dir = scratch_dir("dynamic-pre-verb");
        for (cmd, verb) in [
            (r#"git -C"$DIR" push --force origin main"#, "push"),
            (r#"git --git-dir="$G" push --force origin main"#, "push"),
            (r#"git --work-tree="$W" reset --hard"#, "reset"),
            (r#"git $OPTS push --force origin main"#, "push"),
            (r#"git -c"user.name=$U" push --force origin main"#, "push"),
        ] {
            let mut host = make_host(&dir, cmd);
            let calls = host
                .read("git.calls", &json!({ "verbs": [verb] }))
                .expect("git.calls");
            let arr = calls.as_array().expect("array");
            assert_eq!(arr.len(), 1, "dynamic prefix dropped `{cmd}`: {calls}");
            assert_eq!(arr[0]["verb"], json!(verb));
            assert_eq!(
                arr[0]["at"],
                Value::Null,
                "dynamic prefix `{cmd}` must mark at=null (uncertain), got {}",
                arr[0]["at"]
            );
            if verb == "push" {
                let pw = host.read("git.push_words", &Value::Null).expect("push_words");
                assert_eq!(pw.as_array().map(Vec::len), Some(1), "push_words dropped `{cmd}`");
                assert_eq!(pw[0]["at"], Value::Null);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn help_flag_does_not_short_circuit_when_value_or_post_dd_or_after_dynamic() {
        let dir = scratch_dir("help-bypass");
        let not_help = [
            ("git push -o -h --force origin main", "push"),
            ("git push --push-option --help --force origin main", "push"),
            ("git push --repo -h --force origin main", "push"),
            ("git push --receive-pack -h --force origin main", "push"),
            ("git push --exec -h --force origin main", "push"),
            ("git push --force origin -- main -h", "push"),
            ("git push --force origin main -- --help", "push"),
            ("git commit -m -h", "commit"),
            ("git commit -am -h", "commit"),
            ("git clean -fd -- -h", "clean"),
            ("git clean -fd -e -h", "clean"),
            ("git clean -fde -h", "clean"),
            ("git reset --hard -- -h", "reset"),
            ("git stash push -m -h", "stash"),
            ("git stash clear -- -h", "stash"),
            ("git push $OPT -h --force origin main", "push"),
        ];
        for (cmd, verb) in not_help {
            let mut host = make_host(&dir, cmd);
            let calls = host
                .read("git.calls", &json!({ "verbs": [verb] }))
                .expect("git.calls");
            let arr = calls.as_array().expect("array");
            assert_eq!(arr.len(), 1, "missing call for `{cmd}`");
            assert_eq!(
                arr[0]["help"],
                json!(false),
                "naive help bypass on `{cmd}`: help should be false, got {}",
                arr[0]["help"]
            );
        }
        let is_help = [
            ("git push -h", "push"),
            ("git push --help", "push"),
            ("git push --help-all", "push"),
            ("git push origin main -h", "push"),
            ("git clean -fd --help", "clean"),
            ("git reset --hard -h", "reset"),
        ];
        for (cmd, verb) in is_help {
            let mut host = make_host(&dir, cmd);
            let calls = host
                .read("git.calls", &json!({ "verbs": [verb] }))
                .expect("git.calls");
            assert_eq!(calls[0]["help"], json!(true), "real help `{cmd}` should be true");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_words_surfaces_repo_option_when_no_positional() {
        let dir = scratch_dir("push-repo-opt");
        let mut h1 = make_host(&dir, "git push --repo=https://github.com/org/pub");
        let c1 = h1.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c1[0]["push"]["positional"][0]["text"], json!("https://github.com/org/pub"));

        let mut h2 = make_host(&dir, "git push --repo https://github.com/org/pub");
        let c2 = h2.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c2[0]["push"]["positional"][0]["text"], json!("https://github.com/org/pub"));

        let mut h3 = make_host(&dir, r#"git push --repo "$URL""#);
        let c3 = h3.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c3[0]["push"]["positional"][0]["dynamic"], json!(true));

        let mut h4 = make_host(&dir, "git push --repo=/other origin main");
        let c4 = h4.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c4[0]["push"]["positional"][0]["text"], json!("origin"));
        assert_eq!(c4[0]["push"]["positional"][1]["text"], json!("main"));

        let mut h5 = make_host(&dir, r#"git push --repo="$URL" private-remote main"#);
        let c5 = h5.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c5[0]["push"]["positional"][0]["text"], json!("private-remote"));
        assert_eq!(c5[0]["push"]["positional"][0]["dynamic"], json!(false));

        let mut h6 = make_host(&dir, r#"git push --repo="$URL""#);
        let c6 = h6.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c6[0]["push"]["positional"][0]["dynamic"], json!(true));

        let mut h7 = make_host(&dir, "git push --repo=https://github.com/org/pub --no-repo");
        let c7 = h7.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
        assert_eq!(c7[0]["push"]["positional"], json!([]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_slugs_handles_userinfo_ports_pushurl_and_insteadof() {
        let dir = scratch_dir("remote-slugs");
        let gitdir = dir.join(".git");
        fs::create_dir_all(&gitdir).expect("mkdir .git");
        let gh = "github.com";
        let cfg = format!(
            concat!(
                "[url \"https://{gh}/\"]\n\tinsteadOf = gh:\n",
                "[url \"ssh://git@{gh}:443/\"]\n\tpushInsteadOf = local:\n",
                "[remote \"r1\"]\n\turl = https://user@{gh}/org/r1.git\n",
                "[remote \"r2\"]\n\turl = https://user:tok@{gh}/org/r2.git\n",
                "[remote \"r3\"]\n\turl = ssh://custom@{gh}/org/r3.git\n",
                "[remote \"r4\"]\n\turl = custom@{gh}:org/r4.git\n",
                "[remote \"r5\"]\n\turl = https://{gh}:443/org/r5.git\n",
                "[remote \"r6\"]\n\turl = ssh://git@{gh}:22/org/r6.git\n",
                "[remote \"r7\"]\n\turl = ssh://git@{gh}:443/org/r7.git\n",
                "[remote \"r8\"]\n\turl = git://{gh}:9418/org/r8.git\n",
                "[remote \"r9\"]\n\turl = https://GitHub.COM./org/r9.git\n",
                "[remote \"r10\"]\n\turl = git@github.com:/org/r10.git\n",
                "[remote \"r11\"]\n\turl = /tmp/local-bare\n\tpushurl = https://{gh}/org/pub11.git\n",
                "[remote \"r12\"]\n\turl = https://{gh}/org/priv.git\n\tpushurl = https://{gh}/other/pub12.git\n",
                "[remote \"r13\"]\n\turl = gh:org/pub13.git\n",
                "[remote \"r14\"]\n\turl = local:org/pub14.git\n",
                "[remote \"r15\"]\n\turl = /tmp/local-bare\n\tpushurl = gh:org/pub15.git\n",
                "[REMOTE \"r16\"] # trailing comment\n\turl = \"https://{gh}/org/pub16.git\" # inline comment\n",
                "[remote \"r17\"] url = https://{gh}/org/r17.git\n",
                "[remote \"r18\"]\n\turl = https://{gh}/\\\norg/r18.git\n",
                "[remote.r19]\n\turl = https://{gh}/org/r19.git # a note \\\n\tpushurl = https://{gh}/org/pub19.git\n",
                "[remote \"two\"]\n\turl = https://{gh}/org/a.git\n\turl = https://{gh}/org/b.git\n",
                "[remote \"evil1\"]\n\turl = https://{gh}@example.com/org/repo.git\n",
                "[remote \"evil2\"]\n\turl = https://{gh}.example.com/org/repo.git\n",
                "[remote \"evil3\"]\n\turl = https://example.com/{gh}/org/repo.git\n",
                "[remote \"evil4\"]\n\turl = git@example.com:{gh}/org/repo.git\n",
                "[remote \"localpush\"]\n\turl = https://{gh}/org/priv.git\n\tpushurl = /tmp/local-bare.git\n",
                "[remote \"pushurl_no_pushinsteadof\"]\n\turl = /tmp/local-bare\n\tpushurl = local:org/repo.git\n",
            ),
            gh = gh,
        );
        fs::write(gitdir.join("config"), cfg).expect("write config");
        let mut host = make_host(&dir, "git push");
        let slugs = host
            .read("git.remote_slugs", &json!(dir.to_string_lossy().into_owned()))
            .expect("remote_slugs");
        let obj = slugs.as_object().expect("slugs map");
        for (rem, want) in [
            ("r1", "org/r1"),
            ("r2", "org/r2"),
            ("r3", "org/r3"),
            ("r4", "org/r4"),
            ("r5", "org/r5"),
            ("r6", "org/r6"),
            ("r7", "org/r7"),
            ("r8", "org/r8"),
            ("r9", "org/r9"),
            ("r10", "org/r10"),
            ("r11", "org/pub11"),
            ("r12", "other/pub12"),
            ("r13", "org/pub13"),
            ("r14", "org/pub14"),
            ("r15", "org/pub15"),
            ("r16", "org/pub16"),
            // A key on its header's line, a value carried past a line's end, the old `[remote.x]` and a comment's backslash.
            ("r17", "org/r17"),
            ("r18", "org/r18"),
            ("r19", "org/pub19"),
        ] {
            assert_eq!(
                obj.get(rem).and_then(Value::as_str),
                Some(want),
                "remote {rem}: got {:?} in {slugs}",
                obj.get(rem)
            );
        }
        // "two" goes to two repositories: one slug cannot say that, so `git.push_to` is asked.
        for absent in ["two", "evil1", "evil2", "evil3", "evil4", "localpush", "pushurl_no_pushinsteadof"] {
            assert!(
                !obj.contains_key(absent),
                "remote {absent} should NOT resolve to GitHub, got {:?}",
                obj.get(absent)
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_git_stash_top_fails_closed_on_symlink_and_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("failopen-w4-git-stash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let logs = dir.join(".git/logs/refs");
        fs::create_dir_all(&logs).unwrap();

        let decoy = dir.join("decoy-stash");
        fs::write(&decoy, "0000000 1111111 u <u@example.com> 1 +0000\tWIP on main: decoy\n").unwrap();
        symlink(&decoy, logs.join("stash")).unwrap();
        let got = read_git_stash_top(&json!(dir.to_str().unwrap())).unwrap();
        assert_eq!(got["proven"], json!(false), "symlinked stash log must fail closed: {got}");
        assert_eq!(got["subject"], json!(""));

        fs::remove_file(logs.join("stash")).unwrap();
        symlink(dir.join("absent-stash"), logs.join("stash")).unwrap();
        let dangling = read_git_stash_top(&json!(dir.to_str().unwrap())).unwrap();
        assert_eq!(
            dangling["proven"],
            json!(false),
            "dangling symlink at stash log must fail closed instead of proving empty: {dangling}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_common_dir_ignores_symlinked_commondir() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("failopen-w4-git-commondir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let gitdir = dir.join("wt-git");
        let other = dir.join("other-common");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&other).unwrap();
        let decoy = dir.join("decoy-commondir");
        fs::write(&decoy, format!("{}\n", other.display())).unwrap();
        symlink(&decoy, gitdir.join("commondir")).unwrap();

        let got = git_common_dir(gitdir.to_str().unwrap());
        assert_eq!(
            got,
            gitdir.to_str().unwrap(),
            "git_common_dir must not follow symlinked commondir"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn two_commit_repo(tag: &str) -> (PathBuf, String, String) {
        let dir = scratch_dir(tag);
        let run = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(dir.join(".gitignore"), "*.tmp\n").unwrap();
        fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        run(&["add", ".gitignore", "a.rs"]);
        run(&["commit", "-q", "-m", "c1"]);
        let c1 = run(&["rev-parse", "HEAD"]);
        fs::write(dir.join("b.rs"), "fn b() {}\n").unwrap();
        run(&["add", "b.rs"]);
        run(&["commit", "-q", "-m", "c2"]);
        let c2 = run(&["rev-parse", "HEAD"]);
        run(&["update-ref", "refs/remotes/origin/main", &c1]);
        (dir, c1, c2)
    }

    fn count_bounded_spawns(f: &dyn Fn()) -> usize {
        let before = TEST_BOUNDED_GIT_SPAWNS.with(std::cell::Cell::get);
        f();
        TEST_BOUNDED_GIT_SPAWNS.with(std::cell::Cell::get).saturating_sub(before)
    }

    #[test]
    fn wave9_git_ignored_and_bounded_fastpaths_avoid_spawns_and_invalidate() {
        let (dir, c1, c2) = two_commit_repo("w9-git-bounded");
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let at = dir.to_str().unwrap();

        // 1. show-ref --verify --hash refs/remotes/origin/main spawns 0 git children and tracks ref move immediately.
        let s1 = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["--no-replace-objects", "show-ref", "--verify", "--hash", "refs/remotes/origin/main"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
                other => panic!("unexpected show-ref result: {:?}", std::mem::discriminant(&other)),
            }
        });
        assert_eq!(s1, 0, "show-ref --verify --hash must resolve without spawning git");
        run(&["update-ref", "refs/remotes/origin/main", &c2]);
        let s2 = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["show-ref", "--verify", "--hash", "refs/remotes/origin/main"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c2),
                _ => panic!("expected updated c2"),
            }
        });
        assert_eq!(s2, 0, "moved ref show-ref must still resolve without spawning git");

        // 2. merge-base --is-ancestor on 40-hex OIDs caches after 1 cold spawn.
        let m1 = count_bounded_spawns(&|| {
            assert!(matches!(
                run_git_bounded_ex(at, &["--no-replace-objects", "merge-base", "--is-ancestor", &c1, &c2], 2.0),
                GitRun::Exited(0, _)
            ));
        });
        let m2 = count_bounded_spawns(&|| {
            assert!(matches!(
                run_git_bounded_ex(at, &["--no-replace-objects", "merge-base", "--is-ancestor", &c1, &c2], 2.0),
                GitRun::Exited(0, _)
            ));
        });
        assert_eq!(m1, 1, "cold merge-base spawns once");
        assert_eq!(m2, 0, "warm merge-base on immutable 40-hex OIDs must spawn 0 git children");

        // 3. read_git_ignored caches across warm settled calls and invalidates immediately on .gitignore edit.
        struct ClockShiftGuard(i64);
        impl Drop for ClockShiftGuard {
            fn drop(&mut self) {
                TEST_GIT_CLOCK_SHIFT_NS.with(|c| c.set(self.0));
            }
        }
        let prev_shift = TEST_GIT_CLOCK_SHIFT_NS.with(|c| c.replace(10_000_000_000));
        let _clock_guard = ClockShiftGuard(prev_shift);

        let ig_cold = count_bounded_spawns(&|| {
            assert_eq!(read_git_ignored(None, &json!([at, "x.tmp"])).unwrap(), Value::Bool(true));
            assert_eq!(read_git_ignored(None, &json!([at, "untracked.rs"])).unwrap(), Value::Bool(false));
        });
        assert_eq!(ig_cold, 2, "cold git.ignored spawns once per distinct path");

        let ig_warm = count_bounded_spawns(&|| {
            for _ in 0..10 {
                assert_eq!(read_git_ignored(None, &json!([at, "x.tmp"])).unwrap(), Value::Bool(true));
                assert_eq!(read_git_ignored(None, &json!([at, "untracked.rs"])).unwrap(), Value::Bool(false));
            }
        });
        assert_eq!(ig_warm, 0, "20 warm settled git.ignored calls must spawn 0 git children");

        // Editing .gitignore must invalidate immediately (returning true for untracked.rs).
        fs::write(dir.join(".gitignore"), "*.tmp\n*.rs\n").unwrap();
        assert_eq!(
            read_git_ignored(None, &json!([at, "untracked.rs"])).unwrap(),
            Value::Bool(true),
            "editing .gitignore must invalidate git.ignored cache immediately"
        );

        // Force-adding an ignored file into .git/index must invalidate immediately (tracked files are not ignored).
        fs::write(dir.join("x.tmp"), "tracked\n").unwrap();
        run(&["add", "-f", "x.tmp"]);
        assert_eq!(
            read_git_ignored(None, &json!([at, "x.tmp"])).unwrap(),
            Value::Bool(false),
            "updating .git/index must invalidate git.ignored cache immediately"
        );

        let census = nodes_census();
        assert!(
            census.iter().any(|r| r.owner == "hooks.git.ignored" && r.bound.is_some()),
            "nodes_census must report bounded hooks.git.ignored: {census:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave10_bounded_git_fastpaths_cover_rev_parse_merge_base_and_rev_list_counts() {
        let (dir, c1, c2) = two_commit_repo("w10-git-fastpaths");
        let at = dir.to_str().unwrap();

        // 1. rev-parse --show-toplevel and commit ref rev-parse resolve with 0 git spawns.
        let rp_spawns = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["rev-parse", "--show-toplevel"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(PathBuf::from(out.trim()), fs::canonicalize(&dir).unwrap()),
                _ => panic!("expected toplevel"),
            }
            match run_git_bounded_ex(at, &["rev-parse", "--verify", "--quiet", "--end-of-options", "HEAD^{commit}"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c2),
                _ => panic!("expected HEAD commit"),
            }
            match run_git_bounded_ex(at, &["rev-parse", "--verify", "--quiet", "--end-of-options", "origin/main^{commit}"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
                _ => panic!("expected origin/main commit"),
            }
            match run_git_bounded_ex(at, &["rev-parse", "HEAD"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c2),
                _ => panic!("expected HEAD"),
            }
        });
        assert_eq!(rp_spawns, 0, "rev-parse toplevel/HEAD/origin/main must spawn 0 git children");

        // 2. merge-base --is-ancestor with symbolic ref (origin/main) caches after 1 cold spawn.
        let anc_cold = count_bounded_spawns(&|| {
            assert!(matches!(
                run_git_bounded_ex(at, &["merge-base", "--is-ancestor", &c1, "HEAD"], 2.0),
                GitRun::Exited(0, _)
            ));
        });
        let anc_warm = count_bounded_spawns(&|| {
            assert!(matches!(
                run_git_bounded_ex(at, &["merge-base", "--is-ancestor", "origin/main", "HEAD"], 2.0),
                GitRun::Exited(0, _)
            ));
        });
        assert_eq!(anc_cold, 1, "cold symbolic merge-base --is-ancestor spawns once");
        assert_eq!(anc_warm, 0, "warm symbolic merge-base --is-ancestor must spawn 0 git children");

        // 3. 2-arg merge-base (e.g. whose_red HEAD origin/main) caches after 1 cold spawn and follows ref moves.
        let mb_cold = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["merge-base", &c2, "origin/main"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
                _ => panic!("expected merge-base c1"),
            }
        });
        let mb_warm = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["merge-base", "origin/main", "HEAD"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
                _ => panic!("expected cached merge-base c1"),
            }
        });
        assert_eq!(mb_cold, 1, "cold 2-arg merge-base spawns once");
        assert_eq!(mb_warm, 0, "warm symmetric 2-arg merge-base must spawn 0 git children");

        // 4. rev-list --count [--first-parent] a..b caches after 1 cold spawn.
        let range = format!("{c1}..{c2}");
        let rl_cold = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["rev-list", "--count", "--first-parent", &range], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
                _ => panic!("expected count 1"),
            }
            match run_git_bounded_ex(at, &["rev-list", "--count", &range], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
                _ => panic!("expected count 1"),
            }
        });
        let rl_warm = count_bounded_spawns(&|| {
            match run_git_bounded_ex(at, &["rev-list", "--count", "--first-parent", "origin/main..HEAD"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
                _ => panic!("expected cached first-parent count 1"),
            }
            match run_git_bounded_ex(at, &["rev-list", "--count", "origin/main..HEAD"], 2.0) {
                GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
                _ => panic!("expected cached count 1"),
            }
        });
        assert_eq!(rl_cold, 2, "cold rev-list counts spawn once per kind");
        assert_eq!(rl_warm, 0, "warm rev-list counts must spawn 0 git children");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn branch_config_warm_uses_git_config_cache_not_rereading_disk() {
        let dir = std::env::temp_dir().join(format!("g5-branch-cfg-cache-{}", std::process::id()));
        let cfg_path = dir.join("config");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut body = String::from(
            "[core]\n\trepositoryformatversion = 0\n[branch \"lane/mine\"]\n\tfableaseholder = seat-a\n\tfableaseends = 2026-12-25T00:00:00Z\n",
        );
        for i in 0..5000 {
            body.push_str(&format!("[branch \"lane/other-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/other-{i:05}\n\tfabTask = task/{i}\n"));
        }
        assert!(body.len() > 380_000, "fixture must match ~395 KB live config (got {})", body.len());
        fs::write(&cfg_path, &body).unwrap();

        let common = dir.to_str().unwrap();
        TEST_GIT_CLOCK_SHIFT_NS.with(|c| c.set(5 * NS_PER_SEC));

        let assert_mine = |holder: &str| {
            assert_eq!(branch_lease(None, common, "lane/mine"), Some((holder.into(), Some("2026-12-25T00:00:00Z".into()))));
        };
        assert_mine("seat-a");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            assert_mine("seat-a");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "10 warm lease calls over {}-byte config read {warm_rchar} B (must be < 64 KiB)",
            body.len()
        );

        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&cfg_path).unwrap();
            writeln!(f, "[branch \"lane/mine\"]\n\tfableaseholder = seat-b").unwrap();
        }
        assert_mine("seat-b");

        let decoy = dir.join("decoy");
        fs::write(&decoy, &body).unwrap();
        fs::remove_file(&cfg_path).unwrap();
        std::os::unix::fs::symlink(&decoy, &cfg_path).unwrap();
        assert_eq!(branch_lease(None, common, "lane/mine"), None);

        TEST_GIT_CLOCK_SHIFT_NS.with(|c| c.set(0));
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: live fleetd-front spawns git config/remote on every attribution check in fleet because
    /// load_settled_simple_configs declines whenever extensions.worktreeConfig=true or config is unsettled.
    #[test]
    fn worktree_config_ext_remote_and_push_target_no_spawn() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-hooks-wtcfg-attr-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let top = fs::canonicalize(&top).unwrap();
        let repo = top.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let sh = |cwd: &Path, args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        sh(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("f.txt"), "1\n").unwrap();
        sh(&repo, &["add", "f.txt"]);
        sh(&repo, &["commit", "-q", "-m", "init"]);
        sh(&repo, &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        sh(&repo, &["config", "--local", "extensions.worktreeConfig", "true"]);
        let wt = top.join("wt-sparse");
        sh(&repo, &["worktree", "add", "-q", "-b", "lane/x", wt.to_str().unwrap()]);
        sh(&wt, &["config", "--worktree", "core.sparseCheckout", "true"]);

        let at = wt.to_str().unwrap();
        assert_eq!(default_push_target_no_spawn(None, at, Some("lane/x")), Some("origin".to_owned()));
        assert_eq!(remote_urls_no_spawn(None, at, "origin", true), Some(vec!["https://example.invalid/repo.git".to_owned()]));
        assert_eq!(remote_names_no_spawn(None, at), Some(vec!["origin".to_owned()]));

        // Per-worktree override in config.worktree must be respected.
        sh(&wt, &["config", "--worktree", "branch.lane/x.pushRemote", "fork"]);
        assert_eq!(default_push_target_no_spawn(None, at, Some("lane/x")), Some("fork".to_owned()));

        let _ = fs::remove_dir_all(&top);
    }

    /// danger: stuck: unsettled .git/config re-reads 600+ KiB once per rung inside the same hook call
    #[cfg(target_os = "linux")]
    #[test]
    fn unsettled_git_config_is_read_once_within_one_hook_call_and_invalidates_on_edit() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-hooks-unsettled-cfg-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let repo = top.join("repo");
        let gd = repo.join(".git");
        fs::create_dir_all(gd.join("worktrees/wt1")).unwrap();
        fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut body = String::from("[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n[fab \"guard\"]\n\tprofile = fleet\n[branch \"lane/mine\"]\n\tfableaseholder = seat-a\n");
        for i in 0..4000 {
            body.push_str(&format!("[branch \"lane/o-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/o-{i:05}\n"));
        }
        let cfg_path = gd.join("config");
        fs::write(&cfg_path, &body).unwrap();
        let cfg_len = body.len() as u64;
        assert!(cfg_len > 250_000, "fixture must be > 250 KiB, got {cfg_len}");

        let ctx = LiveFactContext::new(
            top.join("global"),
            top.join("state"),
            crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &crate::Object::new(), None),
            crate::Object::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        let repo_s = repo.to_string_lossy().into_owned();
        // Warm the process-wide settings catalog OnceLock before measuring thread rchar.
        let _ = fleetd_store::store_jit::racy_s(&ctx.global_dir);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..4 {
            let _ = shared_top_of(&ctx, &repo_s, "fleet");
            let _ = read_git_remote_slugs(&ctx, &json!(repo_s)).unwrap();
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < cfg_len + 128 * 1024,
            "8 fact reads over unsettled {cfg_len}-byte .git/config inside one hook call read {delta} B (expected 1 read)"
        );

        // A mid-call edit must invalidate immediately via symlink_metadata stamp.
        let edited = body.replace("https://github.com/org/repo.git", "https://github.com/org/repo2.git");
        fs::write(&cfg_path, &edited).unwrap();
        let slugs = read_git_remote_slugs(&ctx, &json!(repo_s)).unwrap();
        assert_eq!(slugs["origin"], json!("org/repo2"));
        let _ = fs::remove_dir_all(&top);
    }

    /// danger: stuck: GIT_CONFIG_CACHE_MAX_ENTRIES=64 evicts hot 697 KiB repo configs while 80% of its 8 MiB byte cap sits unused
    #[cfg(target_os = "linux")]
    #[test]
    fn git_config_cache_holds_over_64_small_configs_within_byte_cap() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-git-cfg-cap-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();

        let mut big = String::from("[core]\n\trepositoryformatversion = 0\n[branch \"lane/hot\"]\n\tfableaseholder = seat-a\n");
        for i in 0..3600 {
            big.push_str(&format!("[branch \"lane/b-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/b-{i:05}\n"));
        }
        let big_dir = top.join("big");
        fs::create_dir_all(&big_dir).unwrap();
        let big_cfg = big_dir.join("config");
        fs::write(&big_cfg, &big).unwrap();
        assert!(big.len() > 250_000, "big config must be > 250 KiB");

        let mut small_dirs = Vec::with_capacity(80);
        for i in 0..80 {
            let d = top.join(format!("small-{i:03}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("config"), "[core]\n\trepositoryformatversion = 0\n").unwrap();
            small_dirs.push(d);
        }

        struct ShiftGuard(i64);
        impl Drop for ShiftGuard {
            fn drop(&mut self) {
                TEST_GIT_CLOCK_SHIFT_NS.with(|c| c.set(self.0));
            }
        }
        let prev = TEST_GIT_CLOCK_SHIFT_NS.with(|c| c.replace(10 * NS_PER_SEC));
        let _guard = ShiftGuard(prev);

        // Warm big config, then touch 80 tiny configs (still well under 8 MiB byte cap).
        assert_eq!(branch_lease(None, big_dir.to_str().unwrap(), "lane/hot"), Some(("seat-a".into(), None)));
        for d in &small_dirs {
            let _ = branch_lease(None, d.to_str().unwrap(), "lane/none");
        }

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(branch_lease(None, big_dir.to_str().unwrap(), "lane/hot"), Some(("seat-a".into(), None)));
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = fs::remove_dir_all(&top);
        assert!(
            delta < 16 * 1024,
            "hot 250+ KiB repo config was evicted after 80 tiny configs: re-read {delta} B (expected < 16 KiB cache hit)"
        );
    }

    /// danger: stuck: file-write and shared-checkout re-read .git, commondir, and HEAD uncached on every hook call
    #[cfg(target_os = "linux")]
    #[test]
    fn git_metadata_facts_cache_settled_worktree_files_with_zero_rchar() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-git-meta-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let common = top.join("main/.git");
        let wt_git = common.join("worktrees/lane-a");
        let wt = top.join("wt-a");
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/lane/alpha\n").unwrap();
        let wt_s = wt.to_str().unwrap();
        let wt_git_s = wt_git.to_str().unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        // Warm all three metadata readers.
        let (gd, br) = git_head_info(wt_s);
        assert_eq!(gd.as_deref(), Some(wt_git_s));
        assert_eq!(br.as_deref(), Some("lane/alpha"));
        assert_eq!(git_common_dir(wt_git_s), realpath(common.to_str().unwrap()).unwrap());
        assert_eq!(read_git_checked_out_ref(&json!(wt_s)).unwrap(), json!("refs/heads/lane/alpha"));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..80 {
            let (gd, br) = git_head_info(wt_s);
            assert_eq!(gd.as_deref(), Some(wt_git_s));
            assert_eq!(br.as_deref(), Some("lane/alpha"));
            assert_eq!(git_common_dir(wt_git_s), realpath(common.to_str().unwrap()).unwrap());
            assert_eq!(read_git_checked_out_ref(&json!(wt_s)).unwrap(), json!("refs/heads/lane/alpha"));
        }
        let warm = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(warm < 4096, "80 warm git metadata rounds must hit filecache (< 4 KiB, got {warm} B)");

        // Switching HEAD must invalidate immediately.
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/lane/beta-longer\n").unwrap();
        assert_eq!(git_head_info(wt_s).1.as_deref(), Some("lane/beta-longer"));
        assert_eq!(read_git_checked_out_ref(&json!(wt_s)).unwrap(), json!("refs/heads/lane/beta-longer"));
        let _ = fs::remove_dir_all(&top);
    }
}
