//! A repository's metadata read from its own files, with no git process (PLAN.md "SPAWN COST IS A GATE": git goes
//! through a library or one long-lived helper, never a fork per question). The kept-git layer (crate::kept) asks here
//! before it starts git. Measured on a cold `fab work list --repo R --json` over a one-commit repository (the staging
//! task-verbs step, 7 resident processes against a budget of 0): the board asked git exactly seven questions of the
//! repository's metadata, and each is answered here from the files git itself would read:
//!
//! - `worktree list --porcelain -z`: the main worktree and each `<common>/worktrees/<id>`, linked ones by path;
//! - `config --local -z --list`: `<common>/config` in git's grammar;
//! - `rev-parse --verify -q REF` and `show-ref --verify --quiet REF`: a loose ref, else `packed-refs`;
//! - `check-ref-format REF`: git's refname rules;
//! - `remote`: the remotes the repository's config names;
//! - `rev-parse --abbrev-ref --symbolic-full-name REF`: git's shortest unambiguous spelling.
//!
//! Each answer is git's own bytes, or None: a shape this reader does not hold whole is declined and git answers it. A
//! decline is never wrong; an answer that differs from git's is, and tests/gitfiles.rs holds every answer to git's on the
//! same repositories. Declined: a repository named through the environment, one this user does not own, any
//! `extensions.*` (reftable, sha256, worktree config, partial clone), `core.bare`, `core.worktree`, an include, a
//! config git would refuse or this grammar does not hold, a legacy remotes file, a remote or ambiguity setting in the
//! global or system config, a per-worktree ref, a symbolic ref where a branch is asked, a relative or prunable linked
//! worktree, an object store with alternates, a link where a file is read, and any file past `work.git_file_bytes`
//! (0 declines everything: the rollback).

use crate::git::{How, Ran};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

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

/// git's answer to `git -C cwd ARGS` read from the repository's files, or None to let git answer. `cap` bounds every
/// file read (`work.git_file_bytes`).
pub fn answer(cwd: &Path, args: &[&str], how: How, cap: usize) -> Option<Ran> {
    if cap == 0 || how.stdin.is_some() || STEERING_ENV.iter().any(|k| std::env::var_os(k).is_some() && !how.unset.contains(k)) {
        return None;
    }
    let repo = Repo::open(cwd, cap)?;
    let (code, out) = match args {
        ["worktree", "list", "--porcelain", "-z"] => (0, repo.worktrees()?),
        ["config", "--local", "-z", "--list"] => (0, repo.config_list()),
        ["rev-parse", "--verify", "-q", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) => (0, format!("{sha}\n")),
            None => (1, String::new()),
        },
        ["show-ref", "--verify", "--quiet", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) if repo.has_object(&sha)? => (0, String::new()),
            Some(_) => return None,
            None => (1, String::new()),
        },
        ["check-ref-format", name] => (if refname_ok(name.as_bytes()) { 0 } else { 1 }, String::new()),
        ["remote"] => (0, repo.remotes()?),
        ["rev-parse", "--abbrev-ref", "--symbolic-full-name", name] if name.starts_with("refs/") => (0, format!("{}\n", repo.abbrev(name)?)),
        _ => return None,
    };
    let out = if how.raw { out } else { out.trim().to_owned() };
    Some(Ran { code, out, err: String::new() })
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

struct Repo {
    /// The checkout's own gitdir and the common dir it shares.
    gitdir: PathBuf,
    common: PathBuf,
    /// The main worktree's top: the common dir's parent, its `.git` stripped.
    top: PathBuf,
    config: Entries,
    cap: usize,
}

impl Repo {
    /// The repository whose checkout `cwd` is the top of, its config read and its shape one this reader holds.
    fn open(cwd: &Path, cap: usize) -> Option<Repo> {
        let (gitdir, common) = crate::vcs::common_of(cwd)?;
        let real = std::fs::canonicalize(cwd).ok()?;
        let owner = std::fs::symlink_metadata(&common).ok()?;
        if !owner.is_dir() || owner.uid() != fleetd_infra::peer::effective_uid() || common.file_name()? != ".git" {
            return None;
        }
        let top = common.parent()?.to_path_buf();
        if gitdir == common && real != top {
            return None;
        }
        let config = parse_config(&text(&common.join("config"), cap).ok()??)?;
        for (key, value) in &config {
            let v = value.as_deref().unwrap_or("true").to_ascii_lowercase();
            let refused = key.starts_with("extensions.")
                || key.starts_with("include.")
                || key.starts_with("includeif.")
                || key == "core.worktree"
                || key == "core.warnambiguousrefs"
                || (key == "core.bare" && !matches!(v.as_str(), "false" | "no" | "off" | "0"))
                || (key == "core.repositoryformatversion" && !matches!(v.as_str(), "0" | "1"));
            if refused {
                return None;
            }
        }
        for legacy in ["remotes", "branches"] {
            if std::fs::read_dir(common.join(legacy)).is_ok_and(|mut d| d.next().is_some()) {
                return None;
            }
        }
        if small(&common.join("objects/info/alternates"), cap).ok()?.is_some() {
            return None;
        }
        Some(Repo { gitdir, common, top, config, cap })
    }

    /// git config --local -z --list: `key`, a newline and `value`, NUL-ended, or `key` NUL-ended for a key with no value, in
    /// file order.
    fn config_list(&self) -> String {
        self.config.iter().map(|(k, v)| match v {
            Some(v) => format!("{k}\n{v}\0"),
            None => format!("{k}\0"),
        }).collect()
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
        let Some(body) = text(&self.common.join("packed-refs"), self.cap).ok()? else {
            return Some(None);
        };
        let mut lines = body.lines();
        if body.starts_with('#') {
            lines.next()?.strip_prefix("# pack-refs with:")?;
        }
        for line in lines {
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
            if refname == name {
                return Some(Some(sha.to_owned()));
            }
        }
        Some(None)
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
    fn abbrev(&self, name: &str) -> Option<String> {
        if !name.starts_with("refs/") || !refname_ok(name.as_bytes()) {
            return None;
        }
        quiet_globals()?;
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
    fn remotes(&self) -> Option<String> {
        quiet_globals()?;
        let names: BTreeSet<&str> = self.config.iter().filter_map(|(k, _)| {
            let rest = k.strip_prefix("remote.")?;
            let (name, _key) = rest.rsplit_once('.')?;
            Some(name)
        }).collect();
        Some(names.iter().map(|n| format!("{n}\n")).collect())
    }

    /// git worktree list --porcelain -z: the main worktree, then each linked one by path.
    fn worktrees(&self) -> Option<String> {
        let mut out = self.porcelain(&self.top, &self.common, None)?;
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
                if !named.is_absolute() || named.file_name()? != ".git" || !std::fs::symlink_metadata(&named).is_ok_and(|m| m.is_file()) {
                    return None;
                }
                let path = named.parent()?.to_path_buf();
                let locked = match text(&admin.join("locked"), self.cap) {
                    Ok(Some(reason)) => Some(reason.trim_matches(|c: char| c.is_ascii_whitespace()).to_owned()),
                    Ok(None) => None,
                    Err(()) => return None,
                };
                linked.push((path, admin, locked));
            }
        }
        linked.sort_by(|a, b| a.0.as_os_str().as_bytes().cmp(b.0.as_os_str().as_bytes()));
        for (path, admin, locked) in linked {
            out.push_str(&self.porcelain(&path, &admin, Some(locked))?);
        }
        Some(out)
    }

    /// One worktree's porcelain record: its path, HEAD, branch or detached, lock.
    fn porcelain(&self, path: &Path, gitdir: &Path, locked: Option<Option<String>>) -> Option<String> {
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
        out.push('\0');
        Some(out)
    }
}

/// Some(()) when the global and system config name no remote, include or ambiguity setting, the keys that would change
/// an answer read from the repository alone.
fn quiet_globals() -> Option<()> {
    let loud = global_configs()?.iter().flatten().any(|(k, _)| k.starts_with("remote.") || k.starts_with("include") || k == "core.warnambiguousrefs");
    (!loud).then_some(())
}

/// The global and system config files git reads beside the repository's (none when the environment names none).
fn global_configs() -> Option<Vec<Entries>> {
    let mut files = Vec::new();
    match std::env::var_os("GIT_CONFIG_GLOBAL") {
        Some(p) => files.push(PathBuf::from(p)),
        None => {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
            files.push(xdg.join("git/config"));
            files.push(home.join(".gitconfig"));
        }
    }
    if std::env::var_os("GIT_CONFIG_NOSYSTEM").is_none() {
        files.push(std::env::var_os("GIT_CONFIG_SYSTEM").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/etc/gitconfig")));
    }
    let mut out = Vec::new();
    for f in files {
        if f == Path::new("/dev/null") {
            continue;
        }
        if let Some(body) = text(&f, 1 << 20).ok()? {
            out.push(parse_config(&body)?);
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
fn parse_config(body: &str) -> Option<Entries> {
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
            config: Vec::new(),
            cap: 65_536,
        };
        assert_eq!(repo.has_object(""), None);
        assert_eq!(repo.has_object("a"), None);
        assert_eq!(repo.has_object("aé"), None);
        assert_eq!(repo.has_object(&format!("..{}", secret.display())), None);
        assert_eq!(repo.has_object("a/../../../secret.txt"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
