//! A repository's metadata read from its own files, with no git process (PLAN.md "SPAWN COST IS A GATE": git goes
//! through a library or one long-lived helper, never a fork per question). The kept-git layer (crate::kept) asks here
//! before it starts git. Measured on a cold `fab work list --repo R --json` over a one-commit repository (the staging
//! task-verbs step, 7 resident processes against a budget of 0): the board asked git exactly seven questions of the
//! repository's metadata, and each is answered here from the files git itself would read:
//!
//! - `worktree list --porcelain -z`: the main worktree and each `<common>/worktrees/<id>`, linked ones by path;
//! - `config --local -z --list`: `<common>/config` in git's grammar;
//! - `rev-parse --verify -q REF` and `show-ref --verify --quiet|--hash REF`: a loose ref, else `packed-refs`;
//! - `check-ref-format REF`: git's refname rules;
//! - `remote`: the remotes the repository's config names;
//! - `rev-parse --abbrev-ref --symbolic-full-name REF`: git's shortest unambiguous spelling.
//!
//! Each answer is git's own bytes, or None: a shape this reader does not hold whole is declined and git answers it. A
//! decline is never wrong; an answer that differs from git's is, and tests/gitfiles.rs holds every answer to git's on the
//! same repositories. Declined: a repository named through the environment, one this user does not own, any
//! `extensions.*` except `worktreeConfig` without a worktree file and format-0 `worktreePruneExpire`,
//! `core.bare`, `core.worktree`, an include, a
//! config git would refuse or this grammar does not hold, a legacy remotes file, a remote or ambiguity setting in the
//! global or system config, a per-worktree ref, a symbolic ref where a branch is asked, a relative or prunable linked
//! worktree, an object store with alternates, a link where a file is read, and any file past `work.git_file_bytes`
//! (0 declines everything: the rollback).

use crate::git::{How, Ran};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use fleetd_infra::filecache::FileStamp;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The environment that points git at another repository, store, namespace or config (vcs.rs SELECTION_ENV and the
/// rest git reads for these questions): set in the resident, it declines every answer.
const STEERING_ENV: [&str; 19] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_CONFIG",
    "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_ALTERNATE_REFS", "GIT_REPLACE_REF_BASE", "GIT_CEILING_DIRECTORIES",
    "GIT_REF_PARANOIA", "GIT_TEST_DEFAULT_REF_FORMAT", "GIT_DEFAULT_REF_FORMAT", "GIT_CONFIG_KEY_0",
];
/// git refs.c ref_rev_parse_rules, the spellings a short name expands to.
const RULES: [(&str, &str); 6] =
    [("", ""), ("refs/", ""), ("refs/tags/", ""), ("refs/heads/", ""), ("refs/remotes/", ""), ("refs/remotes/", "/HEAD")];
/// Symbolic refs followed before a ref reads as broken (git SYMREF_MAXDEPTH).
const SYMREF_DEPTH: usize = 5;
const ZERO: &str = "0000000000000000000000000000000000000000";

/// Whether `args` matches a local-config query `answer_local_config` can serve (checked BEFORE `Repo::open`
/// so unsupported `git config` invocations such as `--replace-all` or non-local `--get-all` never read `.git/config`).
fn supports_local_config_args(args: &[&str], how: How) -> bool {
    match args {
        ["config", "--local", "-z" | "--null", "--list"]
        | ["config", "--local", "--get-all", _]
        | ["config", "--local", "--get", _]
        | ["config", "--local", "--type=bool", "--get", _] => true,
        ["config", "--name-only", "--get-regexp", pattern]
            if *pattern == RETIRE_FILTER_ATTR_PATTERN || *pattern == RETIRE_FILTER_ATTR_PATTERN_LEGACY =>
        {
            effective_env_os("GIT_CONFIG_GLOBAL", how)
                .is_some_and(|v| v == std::ffi::OsStr::new("/dev/null"))
                && effective_env_os("GIT_CONFIG_NOSYSTEM", how).is_some()
        }
        _ => false,
    }
}

/// Whether `args` matches a read-only git query `answer_with_repo` can serve (checked BEFORE `Repo::open`
/// so unsupported commands like `worktree add`, `status`, `ls-files`, `config --replace-all`, `for-each-ref`,
/// and `rev-parse HEAD^{commit}` decline in 0 B instead of reading a large unsettled `.git/config`).
fn supports_answer_args(args: &[&str], stripped_quiet: bool, how: How) -> bool {
    match args {
        ["worktree", "list", "--porcelain", "-z"]
        | ["rev-parse", "--show-toplevel"]
        | ["rev-parse", "--absolute-git-dir"]
        | ["rev-parse", "--path-format=absolute", "--git-dir"]
        | ["rev-parse", "--path-format=absolute", "--git-common-dir"]
        | ["rev-parse", "--path-format=absolute", "--git-common-dir", "--show-toplevel"]
        | ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"]
        | ["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir"]
        | ["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir", "--show-toplevel"]
        | ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "--absolute-git-dir"]
        | ["rev-parse", "--is-shallow-repository"]
        | ["symbolic-ref", "--short", "-q" | "--quiet", "HEAD"]
        | ["symbolic-ref", "-q" | "--quiet", "--short", "HEAD"]
        | ["remote"] => true,
        ["config", ..] if !stripped_quiet => supports_local_config_args(args, how),
        ["rev-parse", "--verify", "-q" | "--quiet", name]
        | ["rev-parse", "--verify", "-q" | "--quiet", "--end-of-options", name]
        | ["rev-parse", "--verify", name]
        | ["show-ref", "--verify", "--quiet", name]
        | ["show-ref", "--verify", "--hash", name]
        | ["rev-parse", "--abbrev-ref", "--symbolic-full-name", name] => name.starts_with("refs/"),
        ["symbolic-ref", "-q" | "--quiet", name] => *name == "HEAD" || name.starts_with("refs/"),
        _ => false,
    }
}

/// git's answer to `git -C cwd ARGS` read from the repository's files, or None to let git answer. `cap` bounds every
/// file read (`work.git_file_bytes`).
pub fn answer(cwd: &Path, args: &[&str], how: How, cap: usize) -> Option<Ran> {
    if cap == 0 || how.stdin.is_some() || has_steering_env(how) {
        return None;
    }
    let (args, stripped_quiet) = strip_quiet_flags(args);
    if let ["check-ref-format", name] = args {
        if !std::fs::metadata(cwd).is_ok_and(|m| m.is_dir()) {
            return None;
        }
        return Some(Ran {
            code: if refname_ok(name.as_bytes()) { 0 } else { 1 },
            out: String::new(),
            err: String::new(),
        });
    }
    if !stripped_quiet {
        if let ["config", "--file", file, rest @ ..] = args {
            let (code, out) = answer_config_file(cwd, file, rest, cap)?;
            let out = if how.raw { out } else { out.trim().to_owned() };
            return Some(Ran { code, out, err: String::new() });
        }
    }
    if !supports_answer_args(args, stripped_quiet, how) {
        return None;
    }
    let repo = Repo::open(cwd, cap)?;
    answer_with_repo(&repo, args, stripped_quiet, how)
}

fn answer_with_repo(repo: &Repo, args: &[&str], stripped_quiet: bool, how: How) -> Option<Ran> {
    let (code, out) = match args {
        ["worktree", "list", "--porcelain", "-z"] => (0, repo.worktrees()?),
        ["config", ..] if !stripped_quiet => answer_local_config(repo, args, how)?,
        ["rev-parse", "--verify", "-q" | "--quiet", name]
        | ["rev-parse", "--verify", "-q" | "--quiet", "--end-of-options", name]
            if name.starts_with("refs/") =>
        {
            match repo.resolve(name)? {
                Some(sha) => (0, format!("{sha}\n")),
                None => (1, String::new()),
            }
        }
        ["rev-parse", "--verify", name] if name.starts_with("refs/") => {
            // Without -q, a missing ref prints a fatal diagnostic on stderr; decline to git.
            (0, format!("{}\n", repo.resolve(name)??))
        }
        ["rev-parse", "--show-toplevel"] => (0, format!("{}\n", repo.checkout_top.as_ref()?.to_str()?)),
        ["rev-parse", "--absolute-git-dir"]
        | ["rev-parse", "--path-format=absolute", "--git-dir"] => (0, format!("{}\n", repo.gitdir.to_str()?)),
        ["rev-parse", "--path-format=absolute", "--git-common-dir"] => (0, format!("{}\n", repo.common.to_str()?)),
        ["rev-parse", "--path-format=absolute", "--git-common-dir", "--show-toplevel"] => {
            (0, format!("{}\n{}\n", repo.common.to_str()?, repo.checkout_top.as_ref()?.to_str()?))
        }
        ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"] => {
            (0, format!("{}\n{}\n", repo.checkout_top.as_ref()?.to_str()?, repo.common.to_str()?))
        }
        ["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir"] => {
            (0, format!("{}\n{}\n", repo.common.to_str()?, repo.gitdir.to_str()?))
        }
        ["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir", "--show-toplevel"] => {
            (0, format!("{}\n{}\n{}\n", repo.common.to_str()?, repo.gitdir.to_str()?, repo.checkout_top.as_ref()?.to_str()?))
        }
        ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "--absolute-git-dir"] => {
            (0, format!("{}\n{}\n{}\n", repo.checkout_top.as_ref()?.to_str()?, repo.common.to_str()?, repo.gitdir.to_str()?))
        }
        ["rev-parse", "--is-shallow-repository"] => match std::fs::symlink_metadata(repo.common.join("shallow")) {
            Ok(m) if m.is_file() && m.len() > 0 => (0, "true\n".to_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (0, "false\n".to_owned()),
            _ => return None,
        },
        ["symbolic-ref", "-q" | "--quiet", name] if *name == "HEAD" || name.starts_with("refs/") => {
            repo.symbolic_ref(name)?
        }
        ["symbolic-ref", "--short", "-q" | "--quiet", "HEAD"]
        | ["symbolic-ref", "-q" | "--quiet", "--short", "HEAD"] => repo.symbolic_ref_head_short()?,
        ["show-ref", "--verify", "--quiet", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) if repo.has_object(&sha)? => (0, String::new()),
            Some(_) => return None,
            None => (1, String::new()),
        },
        ["show-ref", "--verify", "--hash", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) if repo.has_object(&sha)? => (0, format!("{sha}\n")),
            // Unlike --quiet, a missing ref is fatal and Git supplies the diagnostic.
            _ => return None,
        },
        ["remote"] => (0, repo.remotes(how)?),
        ["rev-parse", "--abbrev-ref", "--symbolic-full-name", name] if name.starts_with("refs/") => (0, format!("{}\n", repo.abbrev(name, how)?)),
        _ => return None,
    };
    let out = if how.raw { out } else { out.trim().to_owned() };
    Some(Ran { code, out, err: String::new() })
}

/// Strip leading read-only suppression flags (`GcGit::call`'s quiet prefix) that do not alter
/// ref/worktree/remote/path queries. Never applied to `config` queries, where `-c` changes output.
fn strip_quiet_flags<'a>(mut args: &'a [&'a str]) -> (&'a [&'a str], bool) {
    let mut stripped = false;
    loop {
        match args {
            ["--no-replace-objects", rest @ ..] => {
                args = rest;
                stripped = true;
            }
            ["-c", kv, rest @ ..]
                if matches!(
                    *kv,
                    "advice.graftFileDeprecated=false"
                        | "maintenance.auto=false"
                        | "gc.auto=0"
                        | "core.preloadIndex=false"
                ) =>
            {
                args = rest;
                stripped = true;
            }
            _ => break,
        }
    }
    (args, stripped)
}

const LANES_RECORD_PATTERN: &str = r"^branch\.lane/(.+)\.(fabtask|fleettask|fabtaskcorrection|fleettaskcorrection)$";
const RETIRE_FILTER_ATTR_PATTERN: &str = r"^(filter\.(lfs\.|.*\.(clean|process|required)$)|core\.attributesfile$)$";
const RETIRE_FILTER_ATTR_PATTERN_LEGACY: &str = r"^(filter\.(lfs\.|.*\.(clean|process|required)$)|core\.attributesfile$)";
const REMOTE_URL_PATTERN: &str = r"^remote\..*\.url$";
const LANE_HOLDER_PATTERN: &str = r"^branch\.lane/.*\.fableaseholder$";
const BRANCH_HOLDER_PATTERN: &str = r"^branch\..*\.fableaseholder$";

fn has_steering_env(how: How) -> bool {
    STEERING_ENV.iter().any(|k| {
        how.env.iter().any(|(ek, _)| ek == k)
            || (std::env::var_os(k).is_some() && !how.unset.contains(k))
    })
}

fn effective_env_os(name: &str, how: How) -> Option<std::ffi::OsString> {
    if let Some((_, v)) = how.env.iter().rev().find(|(k, _)| *k == name) {
        return Some(std::ffi::OsString::from(v));
    }
    if how.unset.contains(&name) {
        return None;
    }
    std::env::var_os(name)
}

/// Canonical git config key folding: section (before first `.`) and variable name (after last `.`)
/// are ASCII-lowercased; any subsection in between keeps its exact case.
fn fold_config_key(key: &str) -> Option<String> {
    if key.is_empty() || key.starts_with('-') {
        return None;
    }
    let first = key.find('.')?;
    let last = key.rfind('.')?;
    let section = &key[..first];
    let var = &key[last + 1..];
    if section.is_empty() || var.is_empty() {
        return None;
    }
    if first == last {
        Some(format!("{}.{}", section.to_ascii_lowercase(), var.to_ascii_lowercase()))
    } else {
        Some(format!(
            "{}.{}.{}",
            section.to_ascii_lowercase(),
            &key[first + 1..last],
            var.to_ascii_lowercase()
        ))
    }
}

fn has_include_entry(entries: &Entries) -> bool {
    entries
        .iter()
        .any(|(k, _)| k.starts_with("include.") || k.starts_with("includeif."))
}

fn format_config_list(entries: &Entries) -> String {
    entries
        .iter()
        .map(|(k, v)| match v {
            Some(v) => format!("{k}\n{v}\0"),
            None => format!("{k}\0"),
        })
        .collect()
}

fn answer_config_file(cwd: &Path, file: &str, rest: &[&str], cap: usize) -> Option<(i32, String)> {
    if file.is_empty() || file.starts_with('-') || !std::fs::metadata(cwd).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let path = {
        let p = Path::new(file);
        if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
    };
    let entries = load_config(&path, cap)?;
    match rest {
        ["--no-includes", "-z" | "--null", "--list"] => Some((0, format_config_list(&entries))),
        ["-z" | "--null", "--list"] => {
            if has_include_entry(&entries) {
                return None;
            }
            Some((0, format_config_list(&entries)))
        }
        ["--get-all", key] => {
            if has_include_entry(&entries) {
                return None;
            }
            let want = fold_config_key(key)?;
            let mut out = String::new();
            let mut matched = false;
            for (k, v) in entries.iter() {
                if *k == want {
                    out.push_str(v.as_deref()?);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        ["--get-regexp", pattern] if *pattern == LANES_RECORD_PATTERN => {
            if has_include_entry(&entries) {
                return None;
            }
            let mut out = String::new();
            let mut matched = false;
            for (k, v) in entries.iter() {
                if k.get(..12).is_some_and(|p| p.eq_ignore_ascii_case("branch.lane/")) {
                    if !k.starts_with("branch.lane/") {
                        // Decline mixed-case `branch.LANE/` so git's REG_ICASE rules decide.
                        return None;
                    }
                    let rest = &k[12..];
                    let Some((name, kind)) = rest.rsplit_once('.') else { continue };
                    if name.is_empty()
                        || !matches!(kind, "fabtask" | "fleettask" | "fabtaskcorrection" | "fleettaskcorrection")
                    {
                        continue;
                    }
                    let val = v.as_deref()?;
                    out.push_str(k);
                    out.push(' ');
                    out.push_str(val);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        _ => None,
    }
}

fn parse_git_bool(val: Option<&str>) -> Option<&'static str> {
    match val {
        None => Some("true\n"),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some("true\n"),
            "false" | "no" | "off" | "0" | "" => Some("false\n"),
            _ => None,
        },
    }
}

fn answer_local_config(repo: &Repo, args: &[&str], how: How) -> Option<(i32, String)> {
    if repo.worktree_config.is_some() {
        return None;
    }
    match args {
        ["config", "--local", "-z" | "--null", "--list"] => Some((0, format_config_list(&repo.config))),
        ["config", "--local", "--get-all", key] => {
            let want = fold_config_key(key)?;
            let mut out = String::new();
            let mut matched = false;
            for (k, v) in repo.config.iter() {
                if *k == want {
                    out.push_str(v.as_deref()?);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        ["config", "--local", "--get", key] => {
            let want = fold_config_key(key)?;
            let mut last: Option<&Option<String>> = None;
            for (k, v) in repo.config.iter() {
                if *k == want {
                    last = Some(v);
                }
            }
            match last {
                None => Some((1, String::new())),
                Some(v) => Some((0, format!("{}\n", v.as_deref()?))),
            }
        }
        ["config", "--local", "--type=bool", "--get", key] => {
            let want = fold_config_key(key)?;
            let mut last: Option<&Option<String>> = None;
            for (k, v) in repo.config.iter() {
                if *k == want {
                    last = Some(v);
                }
            }
            match last {
                None => Some((1, String::new())),
                Some(v) => Some((0, parse_git_bool(v.as_deref())?.to_owned())),
            }
        }
        ["config", "--name-only", "--get-regexp", pattern]
            if *pattern == RETIRE_FILTER_ATTR_PATTERN || *pattern == RETIRE_FILTER_ATTR_PATTERN_LEGACY =>
        {
            let global_dev_null = effective_env_os("GIT_CONFIG_GLOBAL", how)
                .is_some_and(|v| v == std::ffi::OsStr::new("/dev/null"));
            let no_system = effective_env_os("GIT_CONFIG_NOSYSTEM", how).is_some();
            if !global_dev_null || !no_system {
                return None;
            }
            let mut out = String::new();
            let mut matched = false;
            for (k, _) in repo.config.iter() {
                if k.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("filter.lfs.")) && !k.starts_with("filter.lfs.") {
                    return None;
                }
                let hit = k == "core.attributesfile"
                    || k.starts_with("filter.lfs.")
                    || (k.starts_with("filter.")
                        && k.matches('.').count() >= 2
                        && (k.ends_with(".clean") || k.ends_with(".process") || k.ends_with(".required")));
                if hit {
                    out.push_str(k);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        _ => None,
    }
}

fn match_known_regexp(pattern: &str, key: &str) -> Option<bool> {
    match pattern {
        REMOTE_URL_PATTERN => Some(key.starts_with("remote.") && key.ends_with(".url") && key.len() > "remote..url".len()),
        LANE_HOLDER_PATTERN => {
            if key.get(..12).is_some_and(|p| p.eq_ignore_ascii_case("branch.lane/")) && !key.starts_with("branch.lane/") {
                return None;
            }
            Some(key.starts_with("branch.lane/") && key.ends_with(".fableaseholder"))
        }
        BRANCH_HOLDER_PATTERN => {
            Some(key.starts_with("branch.") && key.ends_with(".fableaseholder") && key.len() > "branch..fableaseholder".len())
        }
        _ => None,
    }
}

/// Answer plain `git config --get KEY`, `--get-all KEY`, or known `[-z] --get-regexp PATTERN` in-process
/// when global/system/worktree config carries neither includes nor a matching entry, failing closed otherwise.
pub fn answer_config_get(cwd: &Path, args: &[&str], how: How, cap: usize) -> Option<Ran> {
    if cap == 0 || how.stdin.is_some() || crate::git::has_git_bin_override() || has_steering_env(how) {
        return None;
    }
    let query = parse_config_get_query(args)?;
    // Validate global/system config (tiny, settled-cached) BEFORE opening `.git/config` so any decline
    // on global includes/symlinks/overrides costs 0 B of repo config instead of reading 670+ KiB to discard it.
    globals_clear_for_query(&query, how)?;
    let repo = Repo::open(cwd, cap)?;
    answer_config_get_with_repo_checked(&repo, query, how)
}

enum ConfigGetQuery<'a> {
    Key { all: bool, want: String },
    Regexp { nul: bool, pattern: &'a str },
}

fn parse_config_get_query<'a>(args: &'a [&'a str]) -> Option<ConfigGetQuery<'a>> {
    match args {
        ["config", "--get-all", key] => Some(ConfigGetQuery::Key { all: true, want: fold_config_key(key)? }),
        ["config", "--get", key] => Some(ConfigGetQuery::Key { all: false, want: fold_config_key(key)? }),
        ["config", "-z" | "--null", "--get-regexp", pattern]
            if matches!(*pattern, REMOTE_URL_PATTERN | LANE_HOLDER_PATTERN | BRANCH_HOLDER_PATTERN) =>
        {
            Some(ConfigGetQuery::Regexp { nul: true, pattern })
        }
        ["config", "--get-regexp", pattern]
            if matches!(*pattern, REMOTE_URL_PATTERN | LANE_HOLDER_PATTERN | BRANCH_HOLDER_PATTERN) =>
        {
            Some(ConfigGetQuery::Regexp { nul: false, pattern })
        }
        _ => None,
    }
}

fn query_hits_key(query: &ConfigGetQuery<'_>, k: &str) -> Option<bool> {
    match query {
        ConfigGetQuery::Key { want, .. } => Some(k == want),
        ConfigGetQuery::Regexp { pattern, .. } => match_known_regexp(pattern, k),
    }
}

fn globals_clear_for_query(query: &ConfigGetQuery<'_>, how: How) -> Option<()> {
    let globals = global_configs(how)?;
    for entries in &globals {
        if has_include_entry(entries) {
            return None;
        }
        for (k, _) in entries.iter() {
            if query_hits_key(query, k)? {
                return None;
            }
        }
    }
    Some(())
}

fn answer_config_get_with_repo(repo: &Repo, query: ConfigGetQuery<'_>, how: How) -> Option<Ran> {
    globals_clear_for_query(&query, how)?;
    answer_config_get_with_repo_checked(repo, query, how)
}

fn answer_config_get_with_repo_checked(repo: &Repo, query: ConfigGetQuery<'_>, how: How) -> Option<Ran> {
    if let Some(wt) = &repo.worktree_config {
        for (k, _) in wt.iter() {
            if query_hits_key(&query, k)? {
                return None;
            }
        }
    }
    match query {
        ConfigGetQuery::Key { all, want } => {
            let mut vals = Vec::new();
            for (k, v) in repo.config.iter() {
                if *k == want {
                    vals.push(v.as_deref()?);
                }
            }
            if vals.is_empty() {
                return Some(Ran { code: 1, out: String::new(), err: String::new() });
            }
            let raw = if all {
                format!("{}\n", vals.join("\n"))
            } else {
                format!("{}\n", vals.last()?)
            };
            let out = if how.raw { raw } else { raw.trim().to_owned() };
            Some(Ran { code: 0, out, err: String::new() })
        }
        ConfigGetQuery::Regexp { nul, pattern } => {
            let mut raw = String::new();
            let mut matched = false;
            for (k, v) in repo.config.iter() {
                if match_known_regexp(pattern, k)? {
                    let val = v.as_deref()?;
                    raw.push_str(k);
                    if nul {
                        raw.push('\n');
                        raw.push_str(val);
                        raw.push('\0');
                    } else {
                        raw.push(' ');
                        raw.push_str(val);
                        raw.push('\n');
                    }
                    matched = true;
                }
            }
            let out = if how.raw { raw } else { raw.trim().to_owned() };
            Some(Ran { code: if matched { 0 } else { 1 }, out, err: String::new() })
        }
    }
}

/// Short-lived per-operation repository view reusing one parsed `.git/config` across multiple read-only queries
/// inside a single `claim_lane` pre-write check or a single `retire::snapshot` without weakening cross-call settle rules.
pub(crate) struct Session {
    repo: Repo,
}

pub(crate) fn open_session(cwd: &Path, cap: usize) -> Option<Session> {
    if cap == 0 || crate::git::has_git_bin_override() || has_steering_env(How::default()) {
        return None;
    }
    Repo::open(cwd, cap).map(|repo| Session { repo })
}

impl Session {
    pub(crate) fn answer(&self, args: &[&str], how: How) -> Option<Ran> {
        if how.stdin.is_some() || has_steering_env(how) {
            return None;
        }
        let (args, stripped_quiet) = strip_quiet_flags(args);
        if let ["check-ref-format", name] = args {
            return Some(Ran {
                code: if refname_ok(name.as_bytes()) { 0 } else { 1 },
                out: String::new(),
                err: String::new(),
            });
        }
        if !supports_answer_args(args, stripped_quiet, how) {
            return None;
        }
        answer_with_repo(&self.repo, args, stripped_quiet, how)
    }

    pub(crate) fn answer_config_get(&self, args: &[&str], how: How) -> Option<Ran> {
        if how.stdin.is_some() || has_steering_env(how) {
            return None;
        }
        let query = parse_config_get_query(args)?;
        answer_config_get_with_repo(&self.repo, query, how)
    }

    /// Read multiple `branch.<branch>.<key>` multi-valued keys in a single pass over the already-loaded config,
    /// matching `git config --get-all` semantics (declining to `None` if globals or worktree config carry includes
    /// or any matching key).
    pub(crate) fn read_branch_keys(&self, branch: &str, keys: &[&str], how: How) -> Option<Vec<Option<String>>> {
        if how.stdin.is_some() || has_steering_env(how) {
            return None;
        }
        let folded: Vec<String> = keys
            .iter()
            .map(|k| fold_config_key(&format!("branch.{branch}.{k}")))
            .collect::<Option<Vec<_>>>()?;
        let want_set: HashMap<&str, usize> = folded.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
        let globals = global_configs(how)?;
        for entries in &globals {
            if has_include_entry(entries) || entries.iter().any(|(k, _)| want_set.contains_key(k.as_str())) {
                return None;
            }
        }
        if let Some(wt) = &self.repo.worktree_config {
            if wt.iter().any(|(k, _)| want_set.contains_key(k.as_str())) {
                return None;
            }
        }
        let mut buckets: Vec<Vec<&str>> = vec![Vec::new(); keys.len()];
        for (k, v) in self.repo.config.iter() {
            if let Some(&idx) = want_set.get(k.as_str()) {
                buckets[idx].push(v.as_deref()?);
            }
        }
        Some(
            buckets
                .into_iter()
                .map(|vals| {
                    if vals.is_empty() {
                        None
                    } else {
                        let raw = format!("{}\n", vals.join("\n"));
                        Some(if how.raw { raw } else { raw.trim().to_owned() })
                    }
                })
                .collect(),
        )
    }

    /// Same membership and metadata validation as `git worktree list --porcelain -z`, emitting porcelain records
    /// ONLY for entries whose worktree path equals `target` so single-room checks skip resolving unrelated worktrees.
    pub(crate) fn single_worktree_porcelain(&self, target: &Path) -> Option<String> {
        self.repo.worktrees_matching(target)
    }
}

/// One file's bytes, read without following a link and only when it is a regular file within `cap`: Ok(None) when it
/// is not there, Err when it is there and does not read whole (the caller declines).
fn small(path: &Path, cap: usize) -> Result<Option<Vec<u8>>, ()> {
    let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(()),
    };
    if !file.metadata().map_err(|_| ())?.is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes).map_err(|_| ())?;
    if bytes.len() > cap {
        return Err(());
    }
    Ok(Some(bytes))
}

fn text(path: &Path, cap: usize) -> Result<Option<String>, ()> {
    small(path, cap)?.map(|b| String::from_utf8(b).map_err(|_| ())).transpose()
}

fn full_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One parsed config file: (section, subsection, key) lowercased as git spells them in a listing, and the value (None for
/// a key written with no `=`), in file order.
type Entries = Vec<(String, Option<String>)>;

/// Compact flat sorted table for small or unsorted `packed-refs` fallback: one contiguous byte slab for all refnames
/// and one sorted row slice of `(offset, len, raw 20-byte OID)` (28 B/entry, 2 allocations total instead of 2 `String`
/// allocations per ref plus hash-table buckets).
struct PackedTable {
    names: Box<[u8]>,
    rows: Box<[(u32, u32, [u8; 20])]>,
}

impl PackedTable {
    fn get(&self, name: &str) -> Option<String> {
        let want = name.as_bytes();
        let idx = self
            .rows
            .binary_search_by(|&(off, len, _)| {
                let start = off as usize;
                self.names[start..start + len as usize].cmp(want)
            })
            .ok()?;
        Some(hex_encode(&self.rows[idx].2))
    }

    fn heap_bytes(&self) -> usize {
        self.names
            .len()
            .saturating_add(self.rows.len().saturating_mul(std::mem::size_of::<(u32, u32, [u8; 20])>()))
            .saturating_add(std::mem::size_of::<Self>())
    }
}

enum PackedEntry {
    /// Complete parsed table for small (`< 64 KiB`) or unsorted `packed-refs`.
    Full(Arc<PackedTable>),
    /// Per-ref memoized answers from O(log N) `pread` binary search on large (`>= 64 KiB`) `sorted` `packed-refs`,
    /// never loading tens of thousands of unqueried refs (such as `refs/rescue/worktree/*`) into RAM.
    Sparse(HashMap<Box<str>, Option<[u8; 20]>>),
}

enum PackedHit {
    Full(Arc<PackedTable>),
    Sparse(Option<String>),
}

const NS_PER_SEC: i128 = 1_000_000_000;
const SETTLE_NS: i128 = 2 * NS_PER_SEC;
const PATH_KEY_COPIES: usize = 2; // PathBuf key held in both `entries` and `order`
const PACKED_REFS_CACHE_MAX: usize = 512;
const PACKED_REFS_CACHE_MAX_BYTES: usize = 8 << 20;
const PACKED_REFS_SPARSE_CAP: usize = 2048;
const CONFIG_CACHE_MAX: usize = 2048;
const CONFIG_CACHE_MAX_BYTES: usize = 16 << 20;

fn hex_encode(oid: &[u8; 20]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(40);
    for &b in oid {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

fn sparse_packed_bytes(path: &Path, refs: &HashMap<Box<str>, Option<[u8; 20]>>) -> usize {
    let names_b: usize = refs.keys().map(|k| k.len()).sum();
    let table_b = refs
        .capacity()
        .saturating_mul(std::mem::size_of::<(Box<str>, Option<[u8; 20]>)>() + 8);
    path.as_os_str()
        .len()
        .saturating_mul(PATH_KEY_COPIES)
        .saturating_add(names_b)
        .saturating_add(table_b)
        .saturating_add(128)
}

#[derive(Default)]
struct PackedRefsCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, (u64, FileStamp, usize, PackedEntry)>,
    order: BTreeMap<u64, PathBuf>,
}

impl PackedRefsCache {
    fn remove(&mut self, path: &Path) {
        if let Some((old_tick, _, old_bytes, _)) = self.entries.remove(path) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
    }

    fn touch(&mut self, path: &Path, prev: u64) {
        self.tick = self.tick.wrapping_add(1);
        let next = self.tick;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.0 = next;
        }
        if let Some(p) = self.order.remove(&prev) {
            self.order.insert(next, p);
        }
    }

    fn get(&mut self, path: &Path, stamp: FileStamp, name: &str) -> Option<PackedHit> {
        let (prev, hit) = {
            let (old_tick, cached_stamp, _, val) = self.entries.get(path)?;
            if *cached_stamp != stamp {
                return None;
            }
            let hit = match val {
                PackedEntry::Full(arc) => PackedHit::Full(Arc::clone(arc)),
                PackedEntry::Sparse(refs) => {
                    let oid = refs.get(name)?;
                    PackedHit::Sparse(oid.as_ref().map(hex_encode))
                }
            };
            (*old_tick, hit)
        };
        self.touch(path, prev);
        Some(hit)
    }

    fn evict_to_budget(&mut self, keep: Option<&Path>, max_entries: usize, max_bytes: usize) {
        while self.entries.len() > max_entries || self.total_bytes > max_bytes {
            let Some((&oldest_tick, oldest_path)) = self.order.iter().find(|(_, p)| keep.is_none_or(|k| p.as_path() != k)) else {
                break;
            };
            let oldest = oldest_path.clone();
            self.order.remove(&oldest_tick);
            if let Some((_, _, old_bytes, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            }
        }
    }

    fn put_full(&mut self, path: PathBuf, stamp: FileStamp, cost: usize, val: Arc<PackedTable>) {
        self.remove(&path);
        if PACKED_REFS_CACHE_MAX == 0 || cost > PACKED_REFS_CACHE_MAX_BYTES / 2 {
            return;
        }
        self.evict_to_budget(
            None,
            PACKED_REFS_CACHE_MAX.saturating_sub(1),
            PACKED_REFS_CACHE_MAX_BYTES.saturating_sub(cost),
        );
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.order.insert(tick, path.clone());
        self.entries.insert(path, (tick, stamp, cost, PackedEntry::Full(val)));
        self.total_bytes = self.total_bytes.saturating_add(cost);
    }

    fn put_sparse(&mut self, path: PathBuf, stamp: FileStamp, name: &str, oid: Option<[u8; 20]>) {
        if let Some((prev, old_bytes, new_bytes)) = self.entries.get_mut(&path).and_then(|(tick, cached_stamp, cost, val)| {
            if *cached_stamp != stamp {
                return None;
            }
            let PackedEntry::Sparse(refs) = val else { return None };
            if refs.len() >= PACKED_REFS_SPARSE_CAP && !refs.contains_key(name) {
                refs.clear();
            }
            refs.insert(Box::<str>::from(name), oid);
            let old_b = *cost;
            let new_b = sparse_packed_bytes(&path, refs);
            *cost = new_b;
            Some((*tick, old_b, new_b))
        }) {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
            self.touch(&path, prev);
            self.evict_to_budget(Some(&path), PACKED_REFS_CACHE_MAX, PACKED_REFS_CACHE_MAX_BYTES);
            return;
        }
        self.remove(&path);
        let mut refs = HashMap::new();
        refs.insert(Box::<str>::from(name), oid);
        let cost = sparse_packed_bytes(&path, &refs);
        if PACKED_REFS_CACHE_MAX == 0 || cost > PACKED_REFS_CACHE_MAX_BYTES / 2 {
            return;
        }
        self.evict_to_budget(
            None,
            PACKED_REFS_CACHE_MAX.saturating_sub(1),
            PACKED_REFS_CACHE_MAX_BYTES.saturating_sub(cost),
        );
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.order.insert(tick, path.clone());
        self.entries.insert(path, (tick, stamp, cost, PackedEntry::Sparse(refs)));
        self.total_bytes = self.total_bytes.saturating_add(cost);
    }
}

fn settled_regular_stamp(meta: &std::fs::Metadata) -> Option<FileStamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = i128::from(meta.mtime()).checked_mul(NS_PER_SEC)?.checked_add(i128::from(meta.mtime_nsec()))?;
    let ctime_ns = i128::from(meta.ctime()).checked_mul(NS_PER_SEC)?.checked_add(i128::from(meta.ctime_nsec()))?;
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - mtime_ns.max(ctime_ns) >= SETTLE_NS).then(|| FileStamp::from_meta(meta))
}

struct BoundedCache<V> {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, (u64, FileStamp, usize, Arc<V>)>,
    order: BTreeMap<u64, PathBuf>,
}

impl<V> Default for BoundedCache<V> {
    fn default() -> Self {
        Self { tick: 0, total_bytes: 0, entries: HashMap::new(), order: BTreeMap::new() }
    }
}

impl<V> BoundedCache<V> {
    fn remove(&mut self, path: &Path) {
        if let Some((old_tick, _, old_bytes, _)) = self.entries.remove(path) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
    }

    fn get(&mut self, path: &Path, stamp: FileStamp) -> Option<Arc<V>> {
        let (old_tick, cached_stamp, _, val) = self.entries.get(path)?;
        if *cached_stamp != stamp {
            return None;
        }
        let prev = *old_tick;
        let hit = Arc::clone(val);
        self.tick = self.tick.wrapping_add(1);
        let next = self.tick;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.0 = next;
        }
        if let Some(p) = self.order.remove(&prev) {
            self.order.insert(next, p);
        }
        Some(hit)
    }

    fn put(&mut self, path: PathBuf, stamp: FileStamp, cost: usize, val: Arc<V>, max_entries: usize, max_bytes: usize) {
        self.remove(&path);
        if max_entries == 0 || cost > max_bytes / 2 {
            return;
        }
        while self.entries.len() >= max_entries || self.total_bytes.saturating_add(cost) > max_bytes {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some((_, _, old_bytes, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.order.insert(tick, path.clone());
        self.entries.insert(path, (tick, stamp, cost, val));
        self.total_bytes = self.total_bytes.saturating_add(cost);
    }
}

static PACKED_REFS_CACHE: OnceLock<Mutex<PackedRefsCache>> = OnceLock::new();
static CONFIG_CACHE: OnceLock<Mutex<BoundedCache<Entries>>> = OnceLock::new();

fn packed_refs_cache() -> &'static Mutex<PackedRefsCache> {
    PACKED_REFS_CACHE.get_or_init(Default::default)
}

fn config_cache() -> &'static Mutex<BoundedCache<Entries>> {
    CONFIG_CACHE.get_or_init(Default::default)
}

/// Non-blocking heap census readings for `gitfiles`'s bounded `packed-refs` and `.git/config` caches.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let mut out = Vec::new();
    if let Some(c) = PACKED_REFS_CACHE.get() {
        out.push(
            Reading::new(
                "tasks.gitfiles.packed_refs",
                "gitfiles.rs:PACKED_REFS_CACHE",
                "PACKED_REFS_CACHE_MAX / PACKED_REFS_CACHE_MAX_BYTES",
            )
            .bound(PACKED_REFS_CACHE_MAX)
            .bound_bytes(PACKED_REFS_CACHE_MAX_BYTES as u64)
            .read(c, |r, held| r.entries(held.entries.len()).bytes(held.total_bytes as u64)),
        );
    }
    if let Some(c) = CONFIG_CACHE.get() {
        out.push(
            Reading::new(
                "tasks.gitfiles.config",
                "gitfiles.rs:CONFIG_CACHE",
                "CONFIG_CACHE_MAX / CONFIG_CACHE_MAX_BYTES",
            )
            .bound(CONFIG_CACHE_MAX)
            .bound_bytes(CONFIG_CACHE_MAX_BYTES as u64)
            .read(c, |r, held| r.entries(held.entries.len()).bytes(held.total_bytes as u64)),
        );
    }
    out
}

fn parse_packed_refs(body: &str) -> Option<PackedTable> {
    let mut lines = body.lines();
    if body.starts_with('#') {
        lines.next()?.strip_prefix("# pack-refs with:")?;
    }
    let mut parsed: Vec<(&str, usize, [u8; 20])> = Vec::new();
    for (seq, line) in lines.enumerate() {
        if let Some(peeled) = line.strip_prefix('^') {
            if !full_sha(peeled) {
                return None;
            }
            continue;
        }
        let (sha, refname) = line.split_once(' ')?;
        if !full_sha(sha) {
            return None;
        }
        let oid = hex(sha)?;
        parsed.push((refname, seq, oid));
    }
    parsed.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()).then_with(|| a.1.cmp(&b.1)));
    let total_name_bytes: usize = parsed.iter().map(|(r, _, _)| r.len()).sum();
    let mut names = Vec::with_capacity(total_name_bytes);
    let mut rows = Vec::with_capacity(parsed.len());
    let mut prev: Option<&str> = None;
    for (refname, _, oid) in parsed {
        if prev == Some(refname) {
            continue;
        }
        prev = Some(refname);
        let off = u32::try_from(names.len()).ok()?;
        let len = u32::try_from(refname.len()).ok()?;
        names.extend_from_slice(refname.as_bytes());
        rows.push((off, len, oid));
    }
    Some(PackedTable {
        names: names.into_boxed_slice(),
        rows: rows.into_boxed_slice(),
    })
}

fn packed_table_bytes(path: &Path, table: &PackedTable) -> usize {
    path.as_os_str()
        .len()
        .saturating_mul(PATH_KEY_COPIES)
        .saturating_add(table.heap_bytes())
        .saturating_add(128)
}

fn config_entries_bytes(path: &Path, entries: &Entries) -> usize {
    let items_b: usize = entries
        .iter()
        .map(|(k, v)| {
            k.capacity()
                .saturating_add(v.as_ref().map_or(0, String::capacity))
                .saturating_add(std::mem::size_of::<(String, Option<String>)>())
        })
        .sum();
    path.as_os_str().len().saturating_mul(PATH_KEY_COPIES).saturating_add(items_b).saturating_add(128)
}

/// Load and parse `<common>/packed-refs` whole into a compact [`PackedTable`] for small or unsorted files.
/// Returns `Some(Some(table))` when present and valid, `Some(None)` when absent, and `None` to decline fail-closed.
fn load_packed_refs(path: &Path, cap: usize) -> Option<Option<Arc<PackedTable>>> {
    let pre = match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.file_type().is_file() || m.len() > cap as u64 {
                if let Ok(mut g) = packed_refs_cache().lock() {
                    g.remove(path);
                }
                return None;
            }
            settled_regular_stamp(&m)
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            if let Ok(mut g) = packed_refs_cache().lock() {
                g.remove(path);
            }
            return Some(None);
        }
        Err(_) => return None,
    };
    let Some(body) = text(path, cap).ok()? else {
        if let Ok(mut g) = packed_refs_cache().lock() {
            g.remove(path);
        }
        return Some(None);
    };
    let Some(table) = parse_packed_refs(&body) else {
        if let Ok(mut g) = packed_refs_cache().lock() {
            g.remove(path);
        }
        return None;
    };
    let arc = Arc::new(table);
    if let Some(stamp) = pre {
        let still_same = std::fs::symlink_metadata(path)
            .ok()
            .and_then(|m| settled_regular_stamp(&m))
            .is_some_and(|s| s == stamp);
        if still_same {
            let cost = packed_table_bytes(path, &arc);
            if let Ok(mut g) = packed_refs_cache().lock() {
                g.put_full(path.to_path_buf(), stamp, cost, Arc::clone(&arc));
            }
        }
    } else if let Ok(mut g) = packed_refs_cache().lock() {
        g.remove(path);
    }
    Some(Some(arc))
}

/// Load and parse a config file through the bounded settled-stat cache; `Some(None)` when absent, `None` on decline.
fn load_config_opt(path: &Path, cap: usize) -> Option<Option<Arc<Entries>>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            if let Ok(mut g) = config_cache().lock() {
                g.remove(path);
            }
            Some(None)
        }
        _ => load_config(path, cap).map(Some),
    }
}

/// Load and parse `<common>/config` through the bounded settled-stat cache; None declines fail-closed.
fn load_config(path: &Path, cap: usize) -> Option<Arc<Entries>> {
    let pre = match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.file_type().is_file() || m.len() > cap as u64 {
                if let Ok(mut g) = config_cache().lock() {
                    g.remove(path);
                }
                return None;
            }
            settled_regular_stamp(&m)
        }
        Err(_) => {
            if let Ok(mut g) = config_cache().lock() {
                g.remove(path);
            }
            return None;
        }
    };
    if let Some(stamp) = pre {
        if let Ok(mut g) = config_cache().lock() {
            if let Some(hit) = g.get(path, stamp) {
                return Some(hit);
            }
        }
    }
    let body = text(path, cap).ok()??;
    let Some(entries) = parse_config(&body) else {
        if let Ok(mut g) = config_cache().lock() {
            g.remove(path);
        }
        return None;
    };
    let arc = Arc::new(entries);
    if let Some(stamp) = pre {
        let still_same = std::fs::symlink_metadata(path)
            .ok()
            .and_then(|m| settled_regular_stamp(&m))
            .is_some_and(|s| s == stamp);
        if still_same {
            let cost = config_entries_bytes(path, &arc);
            if let Ok(mut g) = config_cache().lock() {
                g.put(path.to_path_buf(), stamp, cost, Arc::clone(&arc), CONFIG_CACHE_MAX, CONFIG_CACHE_MAX_BYTES);
            }
        }
    } else if let Ok(mut g) = config_cache().lock() {
        g.remove(path);
    }
    Some(arc)
}

struct Repo {
    /// The checkout's own gitdir and the common dir it shares.
    gitdir: PathBuf,
    common: PathBuf,
    /// The main worktree's top: the common dir's parent, its `.git` stripped.
    top: PathBuf,
    /// Canonical worktree root for `cwd`, or `None` when `cwd` is the `.git` common dir itself.
    checkout_top: Option<PathBuf>,
    config: Arc<Entries>,
    /// Parsed `<gitdir>/config.worktree` when `extensions.worktreeConfig` is enabled and the file exists.
    worktree_config: Option<Arc<Entries>>,
    cap: usize,
    /// Per-call memo over `<common>/packed-refs` for small/unsorted fallback tables.
    packed_refs: OnceCell<Option<Option<Arc<PackedTable>>>>,
    /// Per-call memo of individual sorted binary-search lookups so repeated lookups within one call stay O(1).
    packed_single: RefCell<HashMap<String, Option<String>>>,
}

impl Repo {
    /// The repository whose checkout `cwd` is the top of (or whose `.git` common dir `cwd` is),
    /// its config read and its shape one this reader holds.
    fn open(cwd: &Path, cap: usize) -> Option<Repo> {
        let (gitdir, common, checkout_top) = match crate::vcs::common_of(cwd) {
            Some((gitdir, common)) => {
                let real = std::fs::canonicalize(cwd).ok()?;
                let top = common.parent()?;
                if gitdir == common && real != top {
                    return None;
                }
                (gitdir, common, Some(real))
            }
            None => {
                let real = std::fs::canonicalize(cwd).ok()?;
                if real.file_name()? != ".git"
                    || !real.join("HEAD").is_file()
                    || !real.join("config").is_file()
                    || !real.join("objects").is_dir()
                {
                    return None;
                }
                (real.clone(), real, None)
            }
        };
        let owner = std::fs::symlink_metadata(&common).ok()?;
        if !owner.is_dir() || owner.uid() != fleetd_infra::peer::effective_uid() || common.file_name()? != ".git" {
            return None;
        }
        let top = common.parent()?.to_path_buf();
        let config = load_config(&common.join("config"), cap)?;
        let mut worktree_config_ext = false;
        let mut format_one = false;
        let mut prune_extension = false;
        for (key, value) in config.iter() {
            match key.as_str() {
                "core.repositoryformatversion" => format_one = match value.as_deref()? {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                },
                "extensions.worktreeconfig" => worktree_config_ext = true,
                "extensions.worktreepruneexpire" => prune_extension = true,
                "core.worktree" | "core.warnambiguousrefs" => return None,
                "core.bare" if !matches!(value.as_deref()?.to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0") => return None,
                k if k.starts_with("extensions.") || k.starts_with("include.") || k.starts_with("includeif.") => return None,
                _ => {}
            }
        }
        // Only gc.worktreePruneExpire is known to Git. Format 0 ignores the unknown
        // extension; format 1 rejects it even if the version comes later in the file.
        if format_one && prune_extension {
            return None;
        }
        // When per-worktree config is enabled and `<gitdir>/config.worktree` exists, load and validate it so
        // sparse-checkout worktrees (only `core.sparseCheckout*`) stay in-process for non-conflicting reads,
        // while declining fail-closed on any repo-shape/remote/include override or `--local` config query.
        let worktree_config = if worktree_config_ext {
            let wt_path = gitdir.join("config.worktree");
            match std::fs::symlink_metadata(&wt_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Ok(m) if m.file_type().is_file() => {
                    let wt = load_config(&wt_path, cap)?;
                    for (key, value) in wt.iter() {
                        match key.as_str() {
                            "core.repositoryformatversion" | "core.worktree" | "core.warnambiguousrefs" => return None,
                            "core.bare" if !matches!(value.as_deref()?.to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0") => return None,
                            k if k.starts_with("extensions.")
                                || k.starts_with("include.")
                                || k.starts_with("includeif.")
                                || k.starts_with("remote.") =>
                            {
                                return None
                            }
                            _ => {}
                        }
                    }
                    Some(wt)
                }
                _ => return None,
            }
        } else {
            None
        };
        for legacy in ["remotes", "branches"] {
            if std::fs::read_dir(common.join(legacy)).is_ok_and(|mut d| d.next().is_some()) {
                return None;
            }
        }
        if small(&common.join("objects/info/alternates"), cap).ok()?.is_some() {
            return None;
        }
        Some(Repo {
            gitdir,
            common,
            top,
            checkout_top,
            config,
            worktree_config,
            cap,
            packed_refs: OnceCell::new(),
            packed_single: RefCell::new(HashMap::new()),
        })
    }

    /// `git symbolic-ref --short -q|--quiet HEAD`: returns `(0, "<branch>\n")` when `HEAD` points under
    /// `refs/heads/`, `(1, "")` when detached, or `None` to decline fail-closed to git.
    fn symbolic_ref_head_short(&self) -> Option<(i32, String)> {
        let (code, target) = self.symbolic_ref("HEAD")?;
        if code != 0 {
            return Some((code, target));
        }
        let short = target.strip_suffix('\n')?.strip_prefix("refs/heads/")?;
        if short.is_empty() {
            return None;
        }
        Some((0, format!("{short}\n")))
    }

    /// `git symbolic-ref -q|--quiet (HEAD|refs/...)`: returns `(0, "<target>\n")` for a symbolic ref,
    /// `(1, "")` for a detached/direct/missing ref, or `None` to decline fail-closed to git.
    fn symbolic_ref(&self, name: &str) -> Option<(i32, String)> {
        if name == "HEAD" {
            let body = text(&self.gitdir.join("HEAD"), self.cap).ok()??;
            let line = body.strip_suffix('\n')?;
            if let Some(target) = line.strip_prefix("ref: ") {
                let target = target.trim();
                if target.starts_with("refs/") && refname_ok(target.as_bytes()) {
                    return Some((0, format!("{target}\n")));
                }
                return None;
            }
            if full_sha(line) {
                return Some((1, String::new()));
            }
            return None;
        }
        if !name.starts_with("refs/")
            || ["refs/bisect/", "refs/worktree/", "refs/rewritten/"].iter().any(|p| name.starts_with(p))
            || !refname_ok(name.as_bytes())
        {
            return None;
        }
        match text(&self.common.join(name), self.cap) {
            Ok(Some(body)) => {
                let line = body.strip_suffix('\n')?;
                if let Some(target) = line.strip_prefix("ref: ") {
                    let target = target.trim();
                    if target.starts_with("refs/") && refname_ok(target.as_bytes()) {
                        return Some((0, format!("{target}\n")));
                    }
                    return None;
                }
                if full_sha(line) {
                    return Some((1, String::new()));
                }
                None
            }
            Ok(None) => {
                // Validate packed-refs health fail-closed; packed-refs never holds symbolic refs.
                let _ = self.packed(name)?;
                Some((1, String::new()))
            }
            Err(()) if self.common.join(name).is_dir() => Some((1, String::new())),
            Err(()) => None,
        }
    }

    /// A ref's object name, following symbolic refs: Some(None) when it does not exist, None to decline (a broken or
    /// unreadable ref, a per-worktree ref).
    fn resolve(&self, name: &str) -> Option<Option<String>> {
        let mut name = name.to_owned();
        for _ in 0..=SYMREF_DEPTH {
            if !name.starts_with("refs/") || ["refs/bisect/", "refs/worktree/", "refs/rewritten/"].iter().any(|p| name.starts_with(p)) || !refname_ok(name.as_bytes()) {
                return None;
            }
            match text(&self.common.join(&name), self.cap) {
                Ok(Some(body)) => {
                    let line = body.strip_suffix('\n')?;
                    if full_sha(line) {
                        return Some(Some(line.to_owned()));
                    }
                    name = line.strip_prefix("ref: ")?.trim().to_owned();
                    continue;
                }
                Ok(None) => {}
                Err(()) if self.common.join(&name).is_dir() => {}
                Err(()) => return None,
            }
            return self.packed(&name);
        }
        None
    }

    /// The object `packed-refs` names for `name`; Some(None) when it holds none.
    fn packed(&self, name: &str) -> Option<Option<String>> {
        if let Some(loaded) = self.packed_refs.get() {
            return loaded.as_ref().map(|opt| opt.as_ref().and_then(|table| table.get(name)));
        }
        if let Some(hit) = self.packed_single.borrow().get(name) {
            return Some(hit.clone());
        }
        let path = self.common.join("packed-refs");
        // Fast path 1: settled cache hit in PACKED_REFS_CACHE (0 bytes read) — either a compact Full table
        // (small/unsorted files) or a per-ref Sparse entry (large sorted files).
        let settled = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() && m.len() <= self.cap as u64 => {
                let s = settled_regular_stamp(&m);
                if let Some(stamp) = s {
                    if let Ok(mut g) = packed_refs_cache().lock() {
                        match g.get(&path, stamp, name) {
                            Some(PackedHit::Full(hit)) => {
                                let ans = hit.get(name);
                                let _ = self.packed_refs.set(Some(Some(hit)));
                                return Some(ans);
                            }
                            Some(PackedHit::Sparse(ans)) => {
                                self.packed_single.borrow_mut().insert(name.to_owned(), ans.clone());
                                return Some(ans);
                            }
                            None => {}
                        }
                    }
                }
                s
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                if let Ok(mut g) = packed_refs_cache().lock() {
                    g.remove(&path);
                }
                let _ = self.packed_refs.set(Some(None));
                return Some(None);
            }
            _ => {
                if let Ok(mut g) = packed_refs_cache().lock() {
                    g.remove(&path);
                }
                return None;
            }
        };
        // Fast path 2: O(log N) binary search over large (>= 64 KiB) sorted `packed-refs`, memoizing only the
        // queried refs in the settled Sparse cache instead of materializing tens of thousands of unqueried refs.
        {
            use fleetd_infra::revlist_cache::{binary_search_sorted_packed_ref, PackedRefStatus};
            if let Some(status) = binary_search_sorted_packed_ref(&path, name, self.cap as u64, false) {
                let cache_if_settled = |oid: Option<[u8; 20]>| {
                    if let Some(stamp) = settled {
                        let still_same = std::fs::symlink_metadata(&path)
                            .ok()
                            .and_then(|m| settled_regular_stamp(&m))
                            .is_some_and(|s| s == stamp);
                        if still_same {
                            if let Ok(mut g) = packed_refs_cache().lock() {
                                g.put_sparse(path.clone(), stamp, name, oid);
                            }
                        }
                    }
                };
                return match status {
                    PackedRefStatus::Resolved(sha) => {
                        let oid = hex(&sha)?;
                        self.packed_single.borrow_mut().insert(name.to_owned(), Some(sha.clone()));
                        cache_if_settled(Some(oid));
                        Some(Some(sha))
                    }
                    PackedRefStatus::Absent => {
                        self.packed_single.borrow_mut().insert(name.to_owned(), None);
                        cache_if_settled(None);
                        Some(None)
                    }
                    PackedRefStatus::Missing => {
                        if let Ok(mut g) = packed_refs_cache().lock() {
                            g.remove(&path);
                        }
                        self.packed_single.borrow_mut().insert(name.to_owned(), None);
                        Some(None)
                    }
                    PackedRefStatus::PresentInvalid | PackedRefStatus::Unreadable => {
                        if let Ok(mut g) = packed_refs_cache().lock() {
                            g.remove(&path);
                        }
                        None
                    }
                };
            }
        }
        let loaded = self
            .packed_refs
            .get_or_init(|| load_packed_refs(&path, self.cap))
            .as_ref()?;
        Some(loaded.as_ref().and_then(|table| table.get(name)))
    }

    /// Whether the object store holds `sha`: a loose object, or an entry of a pack's v2 index. None declines.
    fn has_object(&self, sha: &str) -> Option<bool> {
        if !full_sha(sha) {
            return None;
        }
        let objects = self.common.join("objects");
        if std::fs::symlink_metadata(objects.join(&sha[..2]).join(&sha[2..])).is_ok_and(|m| m.is_file()) {
            return Some(true);
        }
        let want = hex(sha)?;
        let Ok(entries) = std::fs::read_dir(objects.join("pack")) else {
            return Some(false);
        };
        for entry in entries {
            let path = entry.ok()?.path();
            if path.extension().is_some_and(|e| e == "idx") && idx_holds(&path, &want)? {
                return Some(true);
            }
        }
        Some(false)
    }

    /// git rev-parse --abbrev-ref --symbolic-full-name for a full ref that exists and is no symbolic ref: git's
    /// shortest spelling no other rule reads as another ref (strict, core.warnAmbiguousRefs' default).
    fn abbrev(&self, name: &str, how: How) -> Option<String> {
        if !name.starts_with("refs/") || !refname_ok(name.as_bytes()) {
            return None;
        }
        quiet_globals(how)?;
        match text(&self.common.join(name), self.cap) {
            Ok(Some(body)) if body.starts_with("ref:") => return None,
            Err(()) => return None,
            _ => {}
        }
        self.resolve(name)??;
        // --symbolic-full-name first: the name must be the only ref its own spelling reads as.
        for (pre, post) in RULES.iter().skip(1) {
            let other = format!("{pre}{name}{post}");
            if self.exists(&other)? {
                return None;
            }
        }
        for i in (1..RULES.len()).rev() {
            let (pre, post) = RULES[i];
            let Some(short) = name.strip_prefix(pre).and_then(|s| s.strip_suffix(post)) else { continue };
            if short.is_empty() {
                continue;
            }
            let mut clear = true;
            for (j, (p, q)) in RULES.iter().enumerate() {
                if j == i {
                    continue;
                }
                if j == 0 {
                    if self.gitdir.join(short).exists() || self.common.join(short).exists() {
                        return None;
                    }
                    continue;
                }
                if self.exists(&format!("{p}{short}{q}"))? {
                    clear = false;
                    break;
                }
            }
            if clear {
                return Some(short.to_owned());
            }
        }
        Some(name.to_owned())
    }

    fn exists(&self, name: &str) -> Option<bool> {
        if !refname_ok(name.as_bytes()) {
            return Some(false);
        }
        self.resolve(name).map(|o| o.is_some())
    }

    /// git remote: the names the repository's config gives a remote, sorted, each once.
    fn remotes(&self, how: How) -> Option<String> {
        quiet_globals(how)?;
        let names: BTreeSet<&str> = self.config.iter().filter_map(|(k, _)| {
            let rest = k.strip_prefix("remote.")?;
            let (name, _key) = rest.rsplit_once('.')?;
            Some(name)
        }).collect();
        Some(names.iter().map(|n| format!("{n}\n")).collect())
    }

    /// git worktree list --porcelain -z: the main worktree, then each linked one by path.
    fn worktrees(&self) -> Option<String> {
        self.worktrees_filtered(None)
    }

    fn worktrees_matching(&self, target: &Path) -> Option<String> {
        self.worktrees_filtered(Some(target))
    }

    fn worktrees_filtered(&self, target: Option<&Path>) -> Option<String> {
        let mut out = if target.is_none_or(|t| t == self.top) {
            self.porcelain(&self.top, &self.common, None, None)?
        } else {
            String::new()
        };
        let mut linked = Vec::new();
        let dir = match std::fs::read_dir(self.common.join("worktrees")) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        if let Some(dir) = dir {
            for entry in dir {
                let admin = entry.ok()?.path();
                if !std::fs::symlink_metadata(&admin).ok()?.is_dir() {
                    return None;
                }
                let named = text(&admin.join("gitdir"), self.cap).ok()??;
                let named = PathBuf::from(named.strip_suffix('\n')?);
                if !named.is_absolute() || named.file_name()? != ".git" {
                    return None;
                }
                let path = named.parent()?.to_path_buf();
                if target.is_some_and(|t| t != path) {
                    continue;
                }
                let locked = match text(&admin.join("locked"), self.cap) {
                    Ok(Some(reason)) => Some(reason.trim_matches(|c: char| c.is_ascii_whitespace()).to_owned()),
                    Ok(None) => None,
                    Err(()) => return None,
                };
                let prunable = match std::fs::symlink_metadata(&named) {
                    Ok(m) if m.is_file() => None,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if locked.is_some() {
                            None
                        } else {
                            Some("gitdir file points to non-existent location")
                        }
                    }
                    _ => return None,
                };
                linked.push((path, admin, locked, prunable));
            }
        }
        linked.sort_by(|a, b| a.0.as_os_str().as_bytes().cmp(b.0.as_os_str().as_bytes()));
        for (path, admin, locked, prunable) in linked {
            out.push_str(&self.porcelain(&path, &admin, Some(locked), prunable)?);
        }
        Some(out)
    }

    /// One worktree's porcelain record: its path, HEAD, branch or detached, lock, prunable.
    fn porcelain(&self, path: &Path, gitdir: &Path, locked: Option<Option<String>>, prunable: Option<&str>) -> Option<String> {
        let head = text(&gitdir.join("HEAD"), self.cap).ok()??;
        let head = head.strip_suffix('\n')?;
        let mut out = format!("worktree {}\0", path.to_str()?);
        if full_sha(head) {
            out.push_str(&format!("HEAD {head}\0detached\0"));
        } else {
            let branch = head.strip_prefix("ref: ")?.trim();
            if !branch.starts_with("refs/heads/") {
                return None;
            }
            let sha = self.resolve(branch)?.unwrap_or_else(|| ZERO.to_owned());
            out.push_str(&format!("HEAD {sha}\0branch {branch}\0"));
        }
        match locked {
            Some(Some(reason)) if !reason.is_empty() => out.push_str(&format!("locked {reason}\0")),
            Some(Some(_)) => out.push_str("locked\0"),
            _ => {}
        }
        if let Some(reason) = prunable {
            out.push_str(&format!("prunable {reason}\0"));
        }
        out.push('\0');
        Some(out)
    }
}

/// Some(()) when the global and system config name no remote, include or ambiguity setting, the keys that would change
/// an answer read from the repository alone.
fn quiet_globals(how: How) -> Option<()> {
    let loud = global_configs(how)?
        .iter()
        .flat_map(|entries| entries.iter())
        .any(|(k, _)| k.starts_with("remote.") || k.starts_with("include") || k == "core.warnambiguousrefs");
    (!loud).then_some(())
}

/// The global and system config files git reads beside the repository's (none when the environment names none),
/// cached in `CONFIG_CACHE` by settled stat stamp.
fn global_configs(how: How) -> Option<Vec<Arc<Entries>>> {
    let mut files = Vec::new();
    match effective_env_os("GIT_CONFIG_GLOBAL", how) {
        Some(p) => files.push(PathBuf::from(p)),
        None => {
            let home = effective_env_os("HOME", how).map(PathBuf::from)?;
            let xdg = effective_env_os("XDG_CONFIG_HOME", how)
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            files.push(xdg.join("git/config"));
            files.push(home.join(".gitconfig"));
        }
    }
    if effective_env_os("GIT_CONFIG_NOSYSTEM", how).is_none() {
        files.push(
            effective_env_os("GIT_CONFIG_SYSTEM", how)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/gitconfig")),
        );
    }
    let mut out = Vec::new();
    for f in files {
        if f == Path::new("/dev/null") {
            continue;
        }
        if let Some(entries) = load_config_opt(&f, 1 << 20)? {
            out.push(entries);
        }
    }
    Some(out)
}

fn hex(sha: &str) -> Option<[u8; 20]> {
    let mut out = [0u8; 20];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(sha.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Whether a v2 pack index lists `want`: its fan-out bounds the run of names, which are searched in place.
fn idx_holds(path: &Path, want: &[u8; 20]) -> Option<bool> {
    // fail-open-allow: an unreadable pack index answers None, which `has_object` passes up to `answer` as "let git answer" (gitfiles.rs:60, answer's None) rather than "the object is absent"; the read error never becomes a false
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let mut head = [0u8; 8];
    file.read_exact_at(&mut head, 0).ok()?;
    if head != [0xff, b't', b'O', b'c', 0, 0, 0, 2] {
        return None;
    }
    let word = |at: u64| -> Option<u32> {
        let mut b = [0u8; 4];
        file.read_exact_at(&mut b, at).ok()?;
        Some(u32::from_be_bytes(b))
    };
    let first = want[0] as u64;
    let lo = if first == 0 { 0 } else { word(8 + (first - 1) * 4)? } as u64;
    let hi = word(8 + first * 4)? as u64;
    let (mut lo, mut hi) = (lo, hi);
    let names = 8 + 256 * 4;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let mut name = [0u8; 20];
        file.read_exact_at(&mut name, names + mid * 20).ok()?;
        match name.cmp(want) {
            std::cmp::Ordering::Equal => return Some(true),
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Some(false)
}

/// git refs.c check_refname_format with no flags: at least two components; no component empty, starting with a dot or
/// ending in `.lock`; no `..`, `@{`, control character, space, `~^:?*[\`; not ending in a dot; never `@` alone.
pub fn refname_ok(name: &[u8]) -> bool {
    if name.is_empty() || name == b"@" || name.ends_with(b".") {
        return false;
    }
    let mut parts = 0;
    for part in name.split(|b| *b == b'/') {
        parts += 1;
        if part.is_empty() || part.starts_with(b".") || part.ends_with(b".lock") {
            return false;
        }
        for (i, b) in part.iter().enumerate() {
            let bad = *b < 0x20 || *b == 0x7f || b" ~^:?*[\\".contains(b)
                || (*b == b'.' && part.get(i + 1) == Some(&b'.'))
                || (*b == b'@' && part.get(i + 1) == Some(&b'{'));
            if bad {
                return false;
            }
        }
    }
    parts >= 2
}

/// git config.c's grammar over one file, or None for anything it would refuse or this reader does not hold.
pub(crate) fn parse_config(body: &str) -> Option<Entries> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let chars: Vec<char> = body.chars().collect();
    let (mut i, mut section, mut out) = (0usize, None::<String>, Vec::new());
    let blank = |c: char| c == ' ' || c == '\t' || c == '\r';
    while i < chars.len() {
        let c = chars[i];
        if blank(c) || c == '\n' {
            i += 1;
            continue;
        }
        if c == '#' || c == ';' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '[' {
            i += 1;
            let mut name = String::new();
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-' || chars[i] == '.') {
                name.push(chars[i].to_ascii_lowercase());
                i += 1;
            }
            if name.is_empty() {
                return None;
            }
            if i < chars.len() && chars[i] == ' ' {
                if name.contains('.') {
                    return None;
                }
                while i < chars.len() && chars[i] == ' ' {
                    i += 1;
                }
                if chars.get(i) != Some(&'"') {
                    return None;
                }
                i += 1;
                let mut sub = String::new();
                loop {
                    match chars.get(i)? {
                        '"' => break,
                        '\n' => return None,
                        '\\' => {
                            i += 1;
                            match chars.get(i)? {
                                '\\' | '"' => sub.push(chars[i]),
                                _ => return None,
                            }
                        }
                        ch => sub.push(*ch),
                    }
                    i += 1;
                }
                i += 1;
                name = format!("{name}.{sub}");
            }
            if chars.get(i) != Some(&']') {
                return None;
            }
            i += 1;
            section = Some(name);
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return None;
        }
        let mut key = String::new();
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-') {
            key.push(chars[i].to_ascii_lowercase());
            i += 1;
        }
        let full = format!("{}.{key}", section.as_deref()?);
        while i < chars.len() && blank(chars[i]) {
            i += 1;
        }
        match chars.get(i) {
            None | Some('\n') => {
                out.push((full, None));
                continue;
            }
            Some('#') | Some(';') => {
                out.push((full, None));
                continue;
            }
            Some('=') => i += 1,
            _ => return None,
        }
        // The value: leading space dropped, whitespace outside quotes kept as written between words and dropped at the
        // end, a comment ending it outside quotes, the escapes git reads, a backslash-newline joining the next line.
        let (mut value, mut quote, mut space, mut started) = (String::new(), false, String::new(), false);
        while let Some(&ch) = chars.get(i) {
            i += 1;
            if ch == '\n' {
                if quote {
                    return None;
                }
                break;
            }
            if !quote && blank(ch) {
                if started {
                    space.push(ch);
                }
                continue;
            }
            if !quote && (ch == ';' || ch == '#') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            value.push_str(&space);
            space.clear();
            started = true;
            match ch {
                '\\' => {
                    let esc = *chars.get(i)?;
                    i += 1;
                    match esc {
                        '\n' => {}
                        '\\' => value.push('\\'),
                        '"' => value.push('"'),
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        'b' => value.push('\u{8}'),
                        _ => return None,
                    }
                }
                '"' => quote = !quote,
                ch => value.push(ch),
            }
        }
        out.push((full, Some(value)));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refnames_are_judged_as_git_judges_them() {
        for ok in ["refs/heads/main", "refs/remotes/origin/main", "a/b", "refs/heads/ü"] {
            assert!(refname_ok(ok.as_bytes()), "{ok}");
        }
        for bad in ["main", "refs/heads/", "refs//x", "refs/.x", "refs/x.lock", "refs/a..b", "refs/a@{b", "refs/a b", "refs/x.", "@", "refs/a~1", "refs/a:b", "refs/a\\b"] {
            assert!(!refname_ok(bad.as_bytes()), "{bad}");
        }
    }

    #[test]
    fn a_config_the_grammar_does_not_hold_is_declined() {
        assert!(parse_config("[core]\n\tbare = false\n").is_some());
        assert!(parse_config("[core\n").is_none());
        assert!(parse_config("[x]\n\tk = \"open\n").is_none());
        assert!(parse_config("[x]\n\tk = a\\qb\n").is_none());
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::Repo;

    #[test]
    fn has_object_rejects_short_utf8_and_path_traversal_shas() {
        let dir = std::env::temp_dir().join(format!("g5-gitfiles-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let common = dir.join(".git");
        std::fs::create_dir_all(common.join("objects/a")).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, b"secret\n").unwrap();
        let repo = Repo {
            gitdir: common.clone(),
            common: common.clone(),
            top: dir.clone(),
            checkout_top: Some(dir.clone()),
            config: std::sync::Arc::new(Vec::new()),
            worktree_config: None,
            cap: 65_536,
            packed_refs: std::cell::OnceCell::new(),
            packed_single: std::cell::RefCell::new(std::collections::HashMap::new()),
        };
        assert_eq!(repo.has_object(""), None);
        assert_eq!(repo.has_object("a"), None);
        assert_eq!(repo.has_object("aé"), None);
        assert_eq!(repo.has_object(&format!("..{}", secret.display())), None);
        assert_eq!(repo.has_object("a/../../../secret.txt"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: live hub `tasks.gitfiles.packed_refs` (16/16, 30% bytes) and `tasks.gitfiles.config`
    /// (32/32, 47% bytes) saturate entry caps across >32 repos/worktrees, thrashing `work.claim`, `work.release`,
    /// and `task.close`; 40 settled repos must stay warm on pass 2 (< 64 KiB read).
    #[cfg(target_os = "linux")]
    #[test]
    fn gitfiles_caches_hold_more_than_thirty_two_repos_without_thrashing() {
        use super::{answer, How};
        let base = std::env::temp_dir().join(format!("g5-gitfiles-40repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sha = "a".repeat(40);
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        packed.push_str(&format!("{sha} refs/heads/main\n"));
        for k in 0..800usize {
            packed.push_str(&format!("{sha} refs/heads/lane/pad-branch-{k:04}\n"));
        }
        let mut cfg = String::from("[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n");
        for k in 0..200usize {
            cfg.push_str(&format!("[branch \"lane/pad-{k:04}\"]\n\tremote = origin\n\tmerge = refs/heads/main\n"));
        }
        let mut repos = Vec::with_capacity(40);
        for i in 0..40usize {
            let repo = base.join(format!("repo-{i:02}"));
            let git = repo.join(".git");
            std::fs::create_dir_all(git.join("objects")).unwrap();
            std::fs::create_dir_all(git.join("refs/heads")).unwrap();
            std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(git.join("config"), &cfg).unwrap();
            std::fs::write(git.join("packed-refs"), &packed).unwrap();
            repos.push(repo);
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let query_all = || {
            for repo in &repos {
                let ran = answer(repo, &["rev-parse", "--verify", "-q", "refs/heads/main"], How::default(), 1 << 20)
                    .expect("gitfiles must answer rev-parse");
                assert_eq!(ran.code, 0);
                assert_eq!(ran.out, sha);
            }
        };
        query_all();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        query_all();
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC gitfiles_40repos] warm_rchar={warm_rchar}");
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            warm_rchar < 64 * 1024,
            "warm rev-parse across 40 settled repos must read < 64 KiB, read {warm_rchar} B"
        );
    }

    /// danger: stuck: live hub `tasks.gitfiles.packed_refs` (64/64) and `tasks.gitfiles.config` (127/128)
    /// saturate entry caps at ~31-35% bytes across >128 repos/worktrees, driving 27 MB/run in fleetd-board-walk and gcloop.
    #[cfg(target_os = "linux")]
    #[test]
    fn gitfiles_caches_hold_more_than_128_repos_without_thrashing() {
        use super::{answer, How};
        let base = std::env::temp_dir().join(format!("g5-gitfiles-140repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sha = "b".repeat(40);
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        packed.push_str(&format!("{sha} refs/heads/main\n"));
        for k in 0..200usize {
            packed.push_str(&format!("{sha} refs/heads/lane/pad-branch-{k:04}\n"));
        }
        let mut cfg = String::from("[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n");
        for k in 0..60usize {
            cfg.push_str(&format!("[branch \"lane/pad-{k:04}\"]\n\tremote = origin\n\tmerge = refs/heads/main\n"));
        }
        let mut repos = Vec::with_capacity(140);
        for i in 0..140usize {
            let repo = base.join(format!("repo-{i:03}"));
            let git = repo.join(".git");
            std::fs::create_dir_all(git.join("objects")).unwrap();
            std::fs::create_dir_all(git.join("refs/heads")).unwrap();
            std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(git.join("config"), &cfg).unwrap();
            std::fs::write(git.join("packed-refs"), &packed).unwrap();
            repos.push(repo);
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let query_all = || {
            for repo in &repos {
                let ran = answer(repo, &["rev-parse", "--verify", "-q", "refs/heads/main"], How::default(), 1 << 20)
                    .expect("gitfiles must answer rev-parse");
                assert_eq!(ran.code, 0);
                assert_eq!(ran.out, sha);
            }
        };
        query_all();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        query_all();
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC gitfiles_140repos] warm_rchar={warm_rchar}");
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            warm_rchar < 128 * 1024,
            "warm rev-parse across 140 settled repos must read < 128 KiB, read {warm_rchar} B"
        );
    }

    /// danger: stuck: unsettled multi-MB sorted packed-refs after branch deletion causes work.release/work-gc to re-read 6.3 MB per lookup
    #[cfg(target_os = "linux")]
    #[test]
    fn unsettled_sorted_packed_refs_uses_binary_search_without_rereading_whole_file() {
        use super::{answer, How};
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("g5-gitfiles-bsearch-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let git = base.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("config"), "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n").unwrap();
        let target_sha = "c0ffee00112233445566778899aabbccddeeff00";
        let mut body = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for i in 0..16_000u32 {
            let sha = if i == 9_500 { target_sha } else { "0123456789abcdef0123456789abcdef01234567" };
            body.push_str(&format!("{sha} refs/heads/lane/item-{i:05}-padding-for-realistic-ref-length\n"));
        }
        assert!(body.len() > 1_200_000);
        // Intentionally unsettled (just written, inside 2s racy window).
        std::fs::write(git.join("packed-refs"), body.as_bytes()).unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let ran = answer(
                &base,
                &["rev-parse", "--verify", "-q", "refs/heads/lane/item-09500-padding-for-realistic-ref-length"],
                How::default(),
                8 << 20,
            )
            .expect("gitfiles must answer rev-parse");
            assert_eq!(ran.code, 0);
            assert_eq!(ran.out, target_sha);
        }
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            d < 512 * 1024,
            "10 unsettled rev-parse lookups on >1.2 MiB sorted packed-refs must binary-search (< 512 KiB, got {d} B)"
        );
    }

    /// danger: stuck: live fleetd-front spawns ~6 git/s primarily from fleetd-tasks/src/git.rs because
    /// locked-missing worktrees, sparse config.worktree, cwd=.git, and direct Git::run/Git::call bypass gitfiles.
    #[test]
    fn git_run_and_call_answer_metadata_queries_in_process_without_spawning_git() {
        use crate::git::{thread_git_execs, Git, How};
        use std::process::Command;
        use std::time::Duration;

        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-gitfiles-nospawn-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(&top).unwrap();
        let top = std::fs::canonicalize(&top).unwrap();
        let repo = top.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let sh = |cwd: &std::path::Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };

        sh(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "v1\n").unwrap();
        sh(&repo, &["add", "f.txt"]);
        sh(&repo, &["commit", "-q", "-m", "c1"]);
        let sha1 = sh(&repo, &["rev-parse", "HEAD"]);
        sh(&repo, &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        sh(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        sh(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        sh(&repo, &["config", "--local", "extensions.worktreeConfig", "true"]);
        sh(&repo, &["config", "--local", "branch.lane/alpha.fabLeaseHolder", "seat-a"]);

        let sparse_wt = top.join("wt-sparse");
        sh(&repo, &["worktree", "add", "-q", "-b", "lane/sparse", sparse_wt.to_str().unwrap()]);
        sh(&sparse_wt, &["config", "--worktree", "core.sparseCheckout", "true"]);
        sh(&sparse_wt, &["config", "--worktree", "core.sparseCheckoutCone", "false"]);

        let locked_missing = top.join("wt-locked-missing");
        sh(&repo, &["worktree", "add", "-q", "-b", "lane/locked-gone", locked_missing.to_str().unwrap()]);
        sh(&repo, &["worktree", "lock", "--reason", "initializing", locked_missing.to_str().unwrap()]);
        std::fs::remove_dir_all(&locked_missing).unwrap();

        let prunable_missing = top.join("wt-prunable-missing");
        sh(&repo, &["worktree", "add", "-q", "-b", "lane/prunable-gone", prunable_missing.to_str().unwrap()]);
        std::fs::remove_dir_all(&prunable_missing).unwrap();

        let common = repo.join(".git");
        let cfg_str = common.join("config").display().to_string();
        let git = Git { timeout: Duration::from_secs(30) };
        let iso = &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")];
        let how_raw = How { raw: true, read: true, env: iso, ..How::default() };
        let how_read = How { read: true, env: iso, ..How::default() };

        let before = thread_git_execs();
        let wt_list = git.call(&repo, &["worktree", "list", "--porcelain", "-z"], how_raw);
        assert!(wt_list.ok());
        assert!(wt_list.out.contains("locked initializing\0"));
        assert!(wt_list.out.contains("prunable gitdir file points to non-existent location\0"));

        let common_rev = git.call(&common, &["rev-parse", "--verify", "-q", "refs/heads/main"], how_read);
        assert_eq!((common_rev.code, common_rev.out.as_str()), (0, sha1.as_str()));

        let eoo_rev = git.call(&repo, &["rev-parse", "--verify", "-q", "--end-of-options", "refs/heads/main"], how_read);
        assert_eq!((eoo_rev.code, eoo_rev.out.as_str()), (0, sha1.as_str()));

        let gc_rev = git.call(
            &repo,
            &[
                "--no-replace-objects",
                "-c", "advice.graftFileDeprecated=false",
                "-c", "maintenance.auto=false",
                "-c", "gc.auto=0",
                "-c", "core.preloadIndex=false",
                "rev-parse", "--verify", "--quiet", "refs/heads/main",
            ],
            how_read,
        );
        assert_eq!((gc_rev.code, gc_rev.out.as_str()), (0, sha1.as_str()));

        let top_sparse = git.call(&sparse_wt, &["rev-parse", "--show-toplevel"], how_read);
        assert_eq!((top_sparse.code, top_sparse.out.as_str()), (0, sparse_wt.to_str().unwrap()));

        let paths = git.call(
            &sparse_wt,
            &["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir", "--show-toplevel"],
            how_read,
        );
        assert!(paths.ok());
        let lines: Vec<&str> = paths.out.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], common.to_str().unwrap());
        assert_eq!(lines[2], sparse_wt.to_str().unwrap());

        let sym_head = git.call(&sparse_wt, &["symbolic-ref", "-q", "HEAD"], how_read);
        assert_eq!((sym_head.code, sym_head.out.as_str()), (0, "refs/heads/lane/sparse"));

        let sym_origin = git.call(&repo, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"], how_read);
        assert_eq!((sym_origin.code, sym_origin.out.as_str()), (0, "refs/remotes/origin/main"));

        let remotes = git.call(&sparse_wt, &["remote"], how_read);
        assert_eq!((remotes.code, remotes.out.as_str()), (0, "origin"));

        let urls = git.call(&repo, &["config", "-z", "--get-regexp", r"^remote\..*\.url$"], how_read);
        assert_eq!(urls.code, 0);
        assert_eq!(urls.out, "remote.origin.url\nhttps://example.invalid/repo.git\0");

        let holders = git.call(&repo, &["config", "--get-regexp", r"^branch\.lane/.*\.fableaseholder$"], how_read);
        assert_eq!(holders.code, 0);
        assert_eq!(holders.out, "branch.lane/alpha.fableaseholder seat-a");

        let file_all = git.call(&common, &["config", "--file", &cfg_str, "--get-all", "branch.lane/alpha.fabLeaseHolder"], how_read);
        assert_eq!((file_all.code, file_all.out.as_str()), (0, "seat-a"));

        let execs = thread_git_execs() - before;
        assert_eq!(execs, 0, "expected 0 git spawns for in-process metadata queries, got {execs}");

        // Freshness after live mutations (commit on main, detach HEAD in sparse_wt, add remote beta).
        std::fs::write(repo.join("f.txt"), "v2\n").unwrap();
        sh(&repo, &["commit", "-q", "-am", "c2"]);
        let sha2 = sh(&repo, &["rev-parse", "HEAD"]);
        assert_ne!(sha1, sha2);
        sh(&sparse_wt, &["checkout", "-q", "--detach", "HEAD"]);
        sh(&repo, &["remote", "add", "beta", "https://example.invalid/beta.git"]);

        let before2 = thread_git_execs();
        let rev2 = git.call(&common, &["rev-parse", "--verify", "-q", "refs/heads/main"], how_read);
        assert_eq!((rev2.code, rev2.out.as_str()), (0, sha2.as_str()));
        let detached = git.call(&sparse_wt, &["symbolic-ref", "-q", "HEAD"], how_read);
        assert_eq!((detached.code, detached.out.as_str()), (1, ""));
        let remotes2 = git.call(&sparse_wt, &["remote"], how_read);
        assert_eq!((remotes2.code, remotes2.out.as_str()), (0, "beta\norigin"));
        assert_eq!(thread_git_execs() - before2, 0, "fresh post-mutation queries must also spawn 0 git processes");

        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn large_sorted_packed_refs_multi_ref_queries_keep_cache_compact_and_preserve_parity() {
        use super::{answer, packed_refs_cache, How};

        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-gitfiles-packedmem-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let init_bare = |dir: &std::path::Path, head: &str| {
            let g = dir.join(".git");
            std::fs::create_dir_all(g.join("objects")).unwrap();
            std::fs::create_dir_all(g.join("refs/heads")).unwrap();
            std::fs::write(g.join("HEAD"), format!("ref: {head}\n")).unwrap();
            std::fs::write(g.join("config"), "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n").unwrap();
            std::fs::canonicalize(&g).unwrap()
        };
        let repo = top.join("repo");
        let git = init_bare(&repo, "refs/heads/lane/active-00");

        let mut lines: Vec<(String, String)> = (0..20usize)
            .map(|i| (format!("refs/heads/lane/active-{i:02}"), format!("{:040x}", 0x1000_0000u64 + i as u64)))
            .chain((0..19_980usize).map(|i| (format!("refs/rescue/worktree/old-room-{i:05}-padding-name"), format!("{:040x}", 0x2000_0000u64 + i as u64))))
            .collect();
        lines.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for (r, s) in &lines {
            packed.push_str(&format!("{s} {r}\n"));
        }
        let packed_path = git.join("packed-refs");
        std::fs::write(&packed_path, packed.as_bytes()).unwrap();

        for i in 1..=15usize {
            let wt = top.join(format!("wt-{i:02}"));
            std::fs::create_dir_all(&wt).unwrap();
            let wt_canon = std::fs::canonicalize(&wt).unwrap();
            let admin = git.join("worktrees").join(format!("wt-{i:02}"));
            std::fs::create_dir_all(&admin).unwrap();
            std::fs::write(admin.join("gitdir"), format!("{}\n", wt_canon.join(".git").display())).unwrap();
            std::fs::write(admin.join("HEAD"), format!("ref: refs/heads/lane/active-{i:02}\n")).unwrap();
            std::fs::write(wt_canon.join(".git"), format!("gitdir: {}\n", std::fs::canonicalize(&admin).unwrap().display())).unwrap();
        }

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let how = How { raw: true, read: true, ..How::default() };
        let wt_out = answer(&repo, &["worktree", "list", "--porcelain", "-z"], how, 64 << 20).expect("worktree list");
        assert_eq!(wt_out.code, 0);
        for i in 0..=15usize {
            assert!(wt_out.out.contains(&format!("HEAD {:040x}\0branch refs/heads/lane/active-{i:02}\0", 0x1000_0000u64 + i as u64)));
        }
        for i in 16..20usize {
            let ran = answer(&repo, &["rev-parse", "--verify", "-q", &format!("refs/heads/lane/active-{i:02}")], How::default(), 64 << 20).unwrap();
            assert_eq!((ran.code, ran.out.as_str()), (0, format!("{:040x}", 0x1000_0000u64 + i as u64).as_str()));
        }
        for k in 0..5usize {
            assert_eq!(answer(&repo, &["rev-parse", "--verify", "-q", &format!("refs/heads/lane/missing-{k:02}")], How::default(), 64 << 20).unwrap().code, 1);
        }

        let entry_bytes = packed_refs_cache().lock().unwrap().entries.get(&packed_path).map(|e| e.2).unwrap_or(0);
        eprintln!("[METRIC packed_refs_20k_sorted] entry_bytes={entry_bytes}");
        assert!(entry_bytes > 0 && entry_bytes < 64 * 1024, "sorted 20k-ref entry must be compact sparse (< 64 KiB), got {entry_bytes} B");

        #[cfg(target_os = "linux")]
        {
            let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            let wt_out2 = answer(&repo, &["worktree", "list", "--porcelain", "-z"], how, 64 << 20).unwrap();
            let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
            assert_eq!(wt_out2.out, wt_out.out);
            assert!(warm_rchar < 64 * 1024, "warm worktree list read {warm_rchar} B");
        }

        // Unsorted fallback uses compact flat PackedTable and preserves first-occurrence-wins.
        let urepo = top.join("unsorted");
        let ugit = init_bare(&urepo, "refs/heads/main");
        let dup1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut upacked = format!("# pack-refs with: peeled fully-peeled \n{dup1} refs/heads/main\nbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/heads/main\n");
        for i in (0..10_000usize).rev() {
            upacked.push_str(&format!("{:040x} refs/heads/u-{i:05}\n", 0x3000_0000u64 + i as u64));
        }
        let upacked_path = ugit.join("packed-refs");
        std::fs::write(&upacked_path, upacked.as_bytes()).unwrap();
        let _clk2 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        assert_eq!(answer(&urepo, &["rev-parse", "--verify", "-q", "refs/heads/main"], How::default(), 64 << 20).unwrap().out, dup1);
        assert_eq!(answer(&urepo, &["rev-parse", "--verify", "-q", "refs/heads/u-05000"], How::default(), 64 << 20).unwrap().out, format!("{:040x}", 0x3000_0000u64 + 5_000));
        let ubytes = packed_refs_cache().lock().unwrap().entries.get(&upacked_path).map(|e| e.2).unwrap_or(0);
        eprintln!("[METRIC packed_refs_10k_unsorted] ubytes={ubytes}");
        assert!(ubytes > 0 && ubytes < 768 * 1024, "10k-ref unsorted PackedTable must be < 768 KiB, got {ubytes} B");

        let _ = std::fs::remove_dir_all(&top);
    }
}
