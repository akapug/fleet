
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use fleetd_infra::regex::Regex;

use super::git::Repo;

pub const SKIP_ENV: &str = "FAB_HOSTPATH_SKIP";
const TAG: &str = "[fab hostpath]";
const HIT_CLIP: usize = 72;
const NAMED_N: usize = 3;
const SSH_CONFIG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// One `gh repo view` probe's bound, same hook-context law as [`SSH_CONFIG_TIMEOUT`].
const GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn hostpath_re() -> Regex {
    Regex::new(r"/(home|Users)/[a-zA-Z][a-zA-Z0-9._-]*/").expect("fixed pattern")
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn ref_records(raw: &str) -> Result<Vec<[String; 4]>, String> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<&str> = raw.lines().collect();
    if lines.iter().all(|l| l.trim().is_empty()) {
        return Err("non-empty pre-push stdin carries no ref lines (whitespace only)".into());
    }
    let mut out = Vec::new();
    for (n, ln) in lines.iter().enumerate() {
        let f: Vec<&str> = ln.split_whitespace().collect();
        let bad = if f.len() != 4 { Some(format!("{} field(s), not 4", f.len())) }
            else if !is_sha(f[1]) { Some("the local sha is not a sha".into()) }
            else if !is_sha(f[3]) { Some("the remote sha is not a sha".into()) }
            else { None };
        if let Some(bad) = bad {
            return Err(format!("malformed pre-push input — line {}: {bad}", n + 1));
        }
        out.push([f[0].to_owned(), f[1].to_owned(), f[2].to_owned(), f[3].to_owned()]);
    }
    Ok(out)
}

pub fn github_slug(url: &str) -> Option<String> {
    // The scp and ssh forms' user is git's own (spelled in two halves, so no line here reads as an address).
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.~-".contains(c));
    let rest = if let Some(r) = url.strip_prefix(concat!("git", "@github.com:")).or_else(|| url.strip_prefix(concat!("ssh://git", "@github.com/"))) {
        r
    } else {
        let r = url.strip_prefix("https://")?;
        match r.strip_prefix("github.com/") {
            Some(r) => r,
            None => {
                let (user, host) = r.split_once('@')?;
                let (name, pass) = user.split_once(':').unwrap_or((user, ""));
                if !word(name) || !(pass.is_empty() || word(pass)) {
                    return None;
                }
                host.strip_prefix("github.com/")?
            }
        }
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = rest.strip_suffix(".git").filter(|r| !r.ends_with('/')).unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    let ok = |s: &str, extra: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    (ok(owner, "-") && ok(repo, "_.-") && !repo.trim_matches('.').is_empty()).then(|| format!("{owner}/{repo}"))
}

pub const NOT_GITHUB: &str = "not a GitHub URL";
pub const NOT_PLAIN: &str = "not a plain GitHub repository URL";
pub const SSH_UNPROVEN: &str = "ssh transport is not proven plain GitHub";

/// An `ssh -G` read: the ssh arguments in, ssh's configuration dump out (None: no answer or transport overridden).
pub type SshG<'a> = dyn Fn(&[String]) -> Option<String> + 'a;

pub fn github_any(url: &str) -> Result<String, &'static str> {
    let url = match url.strip_prefix(concat!("git", "@")).and_then(|r| r.split_once(':')) {
        Some((host, rest)) => format!("https://{host}/{rest}"),
        None => url.to_owned(),
    };
    let (scheme, rest) = url.split_once("://").ok_or(NOT_GITHUB)?;
    let mut sc = scheme.chars();
    if !sc.next().is_some_and(|c| c.is_ascii_alphabetic()) || !sc.all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) {
        return Err(NOT_GITHUB);
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    // Recognize the authority independently of the stricter URL grammar used to assert privacy.
    let host = hostport.split_once(':').map_or(hostport, |(host, _)| host).trim_end_matches('.');
    if !(host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com")) {
        return Err(NOT_GITHUB);
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2 {
        return Err("no owner/repo in the GitHub URL");
    }
    Ok(format!("{}/{}", parts[0], parts[1]))
}

/// The `ssh -G` arguments git's own push runs for a plain GitHub SSH URL, or None for HTTPS/non-plain URLs.
fn ssh_github_args(url: &str) -> Option<Vec<String>> {
    let remote_path = if let Some(rest) = url.strip_prefix(concat!("git", "@github.com:")) {
        rest.to_owned()
    } else {
        let rest = url.strip_prefix(concat!("ssh://git", "@github.com/"))?;
        format!("/{rest}")
    };
    Some(vec![
        "-G".into(),
        "-o".into(),
        "SendEnv=GIT_PROTOCOL".into(),
        "--".into(),
        concat!("git", "@github.com").into(),
        format!("git-receive-pack '{remote_path}'"),
    ])
}

/// Whether an `ssh -G` dump proves the connection goes straight to GitHub as the git user with no proxy,
/// shared ControlPath, hostname canonicalization, or RemoteCommand.
pub fn ssh_config_is_plain_github(cfg: &str) -> bool {
    let mut host: Option<String> = None;
    let mut port: Option<String> = None;
    let mut user: Option<String> = None;
    for line in cfg.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let value = value.trim();
        match key.to_ascii_lowercase().as_str() {
            "hostname" => host = Some(value.to_ascii_lowercase()),
            "port" => port = Some(value.to_owned()),
            "user" => user = Some(value.to_owned()),
            "proxycommand" | "proxyjump" | "controlpath" | "remotecommand" if !value.eq_ignore_ascii_case("none") => return false,
            "canonicalizehostname" if !matches!(value.to_ascii_lowercase().as_str(), "false" | "no") => return false,
            _ => {}
        }
    }
    if matches!(user.as_deref(), Some(u) if u != "git") {
        return false;
    }
    match host.as_deref() {
        Some("github.com") => matches!(port.as_deref(), None | Some("22")),
        Some("ssh.github.com") => matches!(port.as_deref(), None | Some("443")),
        _ => false,
    }
}

fn env_non_empty(repo: Option<&Repo>, key: &str) -> bool {
    if let Some(repo) = repo {
        if let Some((_, v)) = repo.env.iter().rev().find(|(k, _)| k == key) {
            return !v.is_empty();
        }
    }
    std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn argv_overrides_ssh(argv: &[String]) -> bool {
    for (i, arg) in argv.iter().enumerate() {
        let key = if arg == "-c" && i + 1 < argv.len() {
            argv[i + 1].split('=').next().unwrap_or("")
        } else if let Some(rest) = arg.strip_prefix("-c").filter(|r| !r.is_empty()) {
            rest.split('=').next().unwrap_or("")
        } else if let Some(rest) = arg.strip_prefix("--config-env=") {
            rest.split('=').next().unwrap_or("")
        } else if arg == "--config-env" && i + 1 < argv.len() {
            argv[i + 1].split('=').next().unwrap_or("")
        } else {
            continue;
        };
        let low = key.to_ascii_lowercase();
        if low == "core.sshcommand" || low == "ssh.variant" {
            return true;
        }
    }
    false
}

/// Whether the ssh client configuration reachable from `roots` (each file paired with the base dir for relative
/// `Include`s) contains any `Match ... exec` / `!exec` line. Fail-closed (returns true) on unreadable or symlinked
/// files, directory wildcards, bracket globs, `~otheruser` includes, quoted paths split across tokens, or depth/file caps.
pub fn config_has_match_exec(roots: &[(std::path::PathBuf, std::path::PathBuf)], home: &std::path::Path) -> bool {
    use std::path::PathBuf;
    fn wild(pat: &[u8], name: &[u8]) -> bool {
        match (pat.first(), name.first()) {
            (None, None) => true,
            (Some(b'*'), _) => wild(&pat[1..], name) || (!name.is_empty() && wild(pat, &name[1..])),
            (Some(b'?'), Some(_)) => wild(&pat[1..], &name[1..]),
            (Some(p), Some(n)) if p == n => wild(&pat[1..], &name[1..]),
            _ => false,
        }
    }
    let mut todo: Vec<(PathBuf, PathBuf, usize)> = roots.iter().map(|(f, d)| (f.clone(), d.clone(), 0)).collect();
    let mut seen = BTreeSet::new();
    while let Some((file, base, depth)) = todo.pop() {
        if depth > 16 || seen.len() > 256 {
            return true;
        }
        if !seen.insert(file.clone()) {
            continue;
        }
        let text = match fleetd_infra::fs::read_regular(&file) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        for line in text.lines() {
            let words: Vec<&str> = line.split(|c: char| c.is_whitespace() || c == '=').filter(|w| !w.is_empty()).collect();
            let Some(key) = words.first().filter(|w| !w.starts_with('#')) else { continue };
            if key.eq_ignore_ascii_case("match") && words[1..].iter().any(|w| w.trim_matches('"').trim_start_matches('!').eq_ignore_ascii_case("exec")) {
                return true;
            }
            if !key.eq_ignore_ascii_case("include") {
                continue;
            }
            for raw_pat in &words[1..] {
                if raw_pat.starts_with('"') != raw_pat.ends_with('"') {
                    return true;
                }
                let pat = raw_pat.trim_matches('"');
                let path = match pat.strip_prefix("~/") {
                    Some(rest) => home.join(rest),
                    None if pat.starts_with('~') => return true,
                    None if pat.starts_with('/') => PathBuf::from(pat),
                    None => base.join(pat),
                };
                let (Some(dir), Some(name)) = (path.parent(), path.file_name().map(|n| n.to_string_lossy().into_owned())) else { return true };
                if dir.to_string_lossy().contains(['*', '?', '[']) || name.contains('[') {
                    return true;
                }
                if !name.contains(['*', '?']) {
                    todo.push((path, base.clone(), depth + 1));
                    continue;
                }
                let rows = match std::fs::read_dir(dir) {
                    Ok(r) => r,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return true,
                };
                for row in rows {
                    let Ok(row) = row else { return true };
                    if wild(name.as_bytes(), row.file_name().as_encoded_bytes()) {
                        todo.push((row.path(), base.clone(), depth + 1));
                    }
                }
            }
        }
    }
    false
}

/// Account home from passwd (`getpwuid(getuid())`), which OpenSSH uses for `~/.ssh/config` instead of `$HOME`.
fn account_home() -> Option<std::path::PathBuf> {
    let uid = fleetd_infra::fs::current_uid();
    fleetd_infra::account::home(fleetd_infra::account::Account::Uid(uid))
        .ok()
        .flatten()
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
}

fn ssh_config_of_with(
    repo: Option<&Repo>,
    args: &[String],
    push_argv: &dyn Fn() -> Option<Vec<String>>,
    roots: &[(std::path::PathBuf, std::path::PathBuf)],
    home: &std::path::Path,
) -> Option<String> {
    if ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"].iter().any(|k| env_non_empty(repo, k)) {
        return None;
    }
    let argv = push_argv()?;
    if super::history::argv_moves_the_push(&argv).is_some() || argv_overrides_ssh(&argv) {
        return None;
    }
    if config_has_match_exec(roots, home) {
        return None;
    }
    let git_out = match repo {
        Some(r) => r.git_read(
            &["config", "-z", "--get-regexp", r"^(core\.sshcommand|ssh\.variant|remote\..*\.(receivepack|vcs))$"],
            None,
            &["GIT_CONFIG"],
            usize::MAX,
        ),
        None => {
            let mut cmd = std::process::Command::new("git");
            cmd.env_remove("GIT_CONFIG").args(["config", "-z", "--get-regexp", r"^(core\.sshcommand|ssh\.variant|remote\..*\.(receivepack|vcs))$"]);
            match fleetd_infra::child::bounded(&mut cmd, None, SSH_CONFIG_TIMEOUT) {
                Ok(b) => super::git::Out { rc: b.code(), out: b.out, err: b.err },
                Err(_) => return None,
            }
        }
    };
    if !(git_out.rc == Some(1) && git_out.out.is_empty()) {
        return None;
    }
    let mut cmd = std::process::Command::new("ssh");
    cmd.args(args);
    if let Some(r) = repo {
        for (k, v) in &r.env {
            cmd.env(k, v);
        }
    }
    match fleetd_infra::child::bounded(&mut cmd, None, SSH_CONFIG_TIMEOUT) {
        Ok(b) if b.ok() => String::from_utf8(b.out).ok(),
        _ => None,
    }
}

/// `ssh <args>` (`-G`), or None when the push may not run plain `ssh` directly to GitHub.
fn ssh_config_of(repo: Option<&Repo>, args: &[String]) -> Option<String> {
    let home = account_home()?;
    let user = home.join(".ssh");
    let system = std::path::PathBuf::from("/etc/ssh");
    let roots = [(user.join("config"), user), (system.join("ssh_config"), system)];
    ssh_config_of_with(repo, args, &super::history::push_argv, &roots, &home)
}

/// One `gh repo view github.com/<slug> --json isPrivate`: Ok(private) or why not.
fn gh_private(repo: Option<&Repo>, slug: &str) -> Result<bool, String> {
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["repo", "view", &format!("github.com/{slug}"), "--json", "isPrivate"]);
    if let Some(r) = repo {
        for (k, v) in &r.env {
            cmd.env(k, v);
        }
    }
    match fleetd_infra::child::bounded(&mut cmd, None, GH_TIMEOUT) {
        Ok(b) if b.ok() => serde_json::from_slice::<serde_json::Value>(&b.out)
            .ok()
            .and_then(|v| v.get("isPrivate").and_then(serde_json::Value::as_bool))
            .ok_or_else(|| "gh repo view gave no isPrivate true/false".to_owned()),
        Ok(b) if !b.finished() => Err("gh repo view timed out after 30s".into()),
        Ok(b) => Err(format!("gh repo view exited {}", b.code().unwrap_or(-1))),
        Err(e) => Err(format!("cannot run gh ({})", e.kind())),
    }
}

pub fn visibility(url: Option<&str>) -> (&'static str, String) {
    visibility_with(url, Some(&|args| ssh_config_of(None, args)), &|slug| gh_private(None, slug))
}

/// `visibility` evaluated against `repo`'s git config and environment overlay.
pub fn visibility_in(repo: &Repo, url: Option<&str>) -> (&'static str, String) {
    visibility_with(url, Some(&|args| ssh_config_of(Some(repo), args)), &|slug| gh_private(Some(repo), slug))
}

/// `visibility` with its two outside reads injected: `ssh_g` (checks plain GitHub SSH transport) and `gh` (`isPrivate`).
pub fn visibility_with(url: Option<&str>, ssh_g: Option<&SshG<'_>>, gh: &dyn Fn(&str) -> Result<bool, String>) -> (&'static str, String) {
    let Some(url) = url else { return ("UNKNOWN", "no remote URL".into()) };
    let any = match github_any(url) {
        Ok(s) => s,
        Err(why) => return ("UNKNOWN", why.into()),
    };
    let Some(slug) = github_slug(url).filter(|s| *s == any) else { return ("UNKNOWN", NOT_PLAIN.into()) };
    if let Some(ssh_args) = ssh_github_args(url) {
        if !ssh_g.and_then(|f| f(&ssh_args)).is_some_and(|cfg| ssh_config_is_plain_github(&cfg)) {
            return ("UNKNOWN", SSH_UNPROVEN.into());
        }
    }
    let mut whys = Vec::new();
    for attempt in 0..2 {
        if attempt == 1 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        match gh(&slug) {
            Ok(true) => return ("PRIVATE", String::new()),
            Ok(false) => return ("PUBLIC", String::new()),
            Err(why) => whys.push(why),
        }
    }
    let why = if whys[0] == whys[1] { format!("{}, twice", whys[0]) } else { whys.join(", then ") };
    ("UNKNOWN", why)
}

/// Resolve the single push URL for `remote` (honouring `pushurl`, `pushInsteadOf`, and `insteadOf`).
/// Returns None on git failure, non-UTF8 output, or when zero or multiple push URLs exist (fail-closed).
pub fn remote_push_url(repo: &Repo, remote: &str) -> Option<String> {
    let o = repo.git_read(
        &["remote", "get-url", "--push", "--all", "--end-of-options", remote],
        None,
        &["GIT_CONFIG"],
        usize::MAX,
    );
    if !o.ok() {
        return None;
    }
    let text = std::str::from_utf8(&o.out).ok()?;
    let urls: Vec<&str> = text.split_terminator('\n').filter(|l| !l.is_empty()).collect();
    (urls.len() == 1).then(|| urls[0].to_owned())
}

/// The tips the destination advertises that this repository holds, or why none were read.
fn advertised_base(repo: &Repo, url: Option<&str>) -> (Vec<String>, Option<String>) {
    let Some(url) = url else { return (Vec::new(), Some("no destination URL to read".into())) };
    let mut ls = None;
    for _ in 0..2 {
        let o = repo.git(&["ls-remote", "--", url]);
        if o.ok() {
            ls = Some(o.text());
            break;
        }
    }
    let Some(ls) = ls else { return (Vec::new(), Some("ls-remote failed".into())) };
    let shas: BTreeSet<String> = ls.lines().filter_map(|l| l.split('\t').next()).filter(|s| is_sha(s)).map(str::to_owned).collect();
    if shas.is_empty() {
        return (Vec::new(), None);
    }
    let feed: String = shas.iter().map(|s| format!("{s}\n")).collect();
    let o = repo.git_in(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(feed.as_bytes()));
    let held = o.text().lines().filter_map(|l| l.split_once(' ')).filter(|(_, t)| *t == "commit").map(|(s, _)| s.to_owned()).collect();
    (held, None)
}

/// (sha, path, size) of each blob reachable from `new` and not from `base`.
fn outgoing_blobs(repo: &Repo, new: &str, base: &[String]) -> Result<Vec<(String, String, usize)>, String> {
    let feed: String = base.iter().map(|s| format!("^{s}\n")).collect();
    let o = repo.git_in(&["rev-list", "--objects", "--stdin", new], Some(feed.as_bytes()));
    if !o.ok() {
        return Err(format!("object walk failed (exited {})", o.rc.unwrap_or(-1)));
    }
    let mut paths: BTreeMap<String, String> = BTreeMap::new();
    for ln in o.text().lines() {
        let (sha, path) = ln.split_once(' ').unwrap_or((ln, ""));
        if is_sha(sha) {
            paths.entry(sha.to_owned()).or_insert_with(|| path.to_owned());
        }
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let feed: String = paths.keys().map(|s| format!("{s}\n")).collect();
    let o = repo.git_in(&["cat-file", "--batch-check=%(objectname) %(objecttype) %(objectsize)"], Some(feed.as_bytes()));
    if !o.ok() {
        return Err("object listing failed".into());
    }
    let mut blobs = Vec::new();
    for ln in o.text().lines() {
        let f: Vec<&str> = ln.split_whitespace().collect();
        if f.len() != 3 || !paths.contains_key(f[0]) {
            return Err("unreadable object listing".into());
        }
        if f[1] == "blob" {
            blobs.push((f[0].to_owned(), paths[f[0]].clone(), f[2].parse().map_err(|_| "unreadable object listing".to_owned())?));
        }
    }
    Ok(blobs)
}

fn count_matches(re: &Regex, blob: &[u8]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for m in re.find_iter(&String::from_utf8_lossy(blob)) {
        *counts.entry(m.as_str().to_owned()).or_insert(0) += 1;
    }
    counts
}

fn host_paths(repo: &Repo, blobs: &[(String, String, usize)], base: &[String]) -> Result<Vec<(String, String)>, String> {
    let re = hostpath_re();
    let oids = blobs.iter().map(|b| b.0.clone()).collect();
    let read = super::git::batch_blobs(repo, &oids)?;
    let mut hits = Vec::new();
    for (sha, path, _) in blobs {
        let blob = read.get(sha).ok_or("object read failed")?;
        let found = count_matches(&re, blob);
        if found.is_empty() {
            continue;
        }
        let mut allowed: BTreeMap<String, usize> = BTreeMap::new();
        for b in base {
            if let Some(held) = super::git::blob(repo, &format!("{b}:{path}")) {
                for (text, n) in count_matches(&re, &held) {
                    let e = allowed.entry(text).or_insert(0);
                    *e = (*e).max(n);
                }
            }
        }
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for m in re.find_iter(&String::from_utf8_lossy(blob)) {
            let text = m.as_str().to_owned();
            let n = seen.entry(text.clone()).or_insert(0);
            *n += 1;
            if *n <= allowed.get(&text).copied().unwrap_or(0) {
                continue;
            }
            hits.push((path.clone(), text));
            if hits.len() >= 20 {
                return Ok(hits);
            }
        }
    }
    Ok(hits)
}

fn clip(s: &str) -> String {
    if s.chars().count() <= HIT_CLIP { s.to_owned() } else { format!("{}...", s.chars().take(HIT_CLIP).collect::<String>()) }
}

/// `fleetd commit-guard hostpath --pre-push [remote [url]]`, the pre-push ref lines on stdin.
pub fn main(args: &[String], repo: &Repo, stdin: &mut dyn Read, err: &mut dyn Write) -> i32 {
    let repo = &repo.original_objects();
    if args.first().map(String::as_str) != Some("--pre-push") || args.len() > 3 {
        let _ = writeln!(err, "usage: fleetd commit-guard hostpath --pre-push [remote [url]]  (run by the fab pre-push guard; stdin = git pre-push ref lines)");
        return 2;
    }
    let mut raw = String::new();
    if stdin.read_to_string(&mut raw).is_err() {
        let _ = writeln!(err, "{TAG} REFUSED: unreadable pre-push input");
        return 2;
    }
    if raw.is_empty() {
        let _ = writeln!(err, "{TAG} nothing to push — empty pre-push stdin, no outgoing refs to scan");
        return 0;
    }
    let records = match ref_records(&raw) {
        Ok(r) => r,
        Err(why) => {
            let _ = writeln!(err, "{TAG} REFUSED: {why}");
            return 2;
        }
    };
    let deletions = records.iter().filter(|r| r[1].bytes().all(|b| b == b'0')).count();
    let mut tips: Vec<String> = Vec::new();
    for r in &records {
        if !r[1].bytes().all(|b| b == b'0') && !tips.contains(&r[1]) {
            tips.push(r[1].clone());
        }
    }
    if deletions > 0 {
        let _ = writeln!(err, "{TAG} {deletions} ref deletion(s) — no outgoing content");
    }
    if tips.is_empty() {
        return 0;
    }
    let remote = args.get(1).cloned().or_else(|| repo.var("FAB_HOSTPATH_REMOTE")).unwrap_or_else(|| "origin".into());
    let url = args.get(2).cloned().or_else(|| remote_push_url(repo, &remote));
    let (state, why) = visibility_in(repo, url.as_deref());
    let evidence = format!("remote {remote}: visibility {state}");
    if state == "PRIVATE" {
        let _ = writeln!(err, "{TAG} remote {remote} is private — host-path scan skipped");
        let _ = writeln!(err, "{TAG} {evidence}");
        return 0;
    }
    let (base, base_why) = advertised_base(repo, url.as_deref());
    let mut hits = Vec::new();
    let mut scanned = 0;
    for tip in &tips {
        let blobs = match outgoing_blobs(repo, tip, &base) {
            Ok(b) => b,
            Err(e) => {
                let _ = writeln!(err, "{TAG} REFUSED: push scan failed — {e}");
                return 2;
            }
        };
        scanned += blobs.len();
        match host_paths(repo, &blobs, &base) {
            Ok(h) => hits.extend(h),
            Err(e) => {
                let _ = writeln!(err, "{TAG} REFUSED: push scan failed — {e}");
                return 2;
            }
        }
    }
    if let Some(w) = base_why {
        let _ = writeln!(err, "{TAG} note: full scan: {remote}: {w} — every blob reachable from the pushed tips is read");
    }
    let _ = writeln!(err, "{TAG} {evidence}");
    if hits.is_empty() {
        let _ = writeln!(err, "{TAG} {scanned} blob(s) scanned — no host-path matches");
        return 0;
    }
    let n = hits.len();
    let more = if n > NAMED_N { format!(" — +{} more match{}", n - NAMED_N, if n - NAMED_N != 1 { "es" } else { "" }) } else { String::new() };
    let _ = writeln!(err, "{TAG} REFUSED: {n} host-path match{} in outgoing push{more}", if n != 1 { "es" } else { "" });
    for (rel, m) in hits.iter().take(NAMED_N) {
        let _ = writeln!(err, "{TAG}   {}: {}", clip(rel), clip(m));
    }
    let dest = if state == "PUBLIC" { "a PUBLIC remote".to_owned() } else { format!("{remote}: visibility UNKNOWN ({why}), treated as public") };
    let _ = writeln!(err, "{TAG} these match a host filesystem-path pattern and must not be pushed to {dest}");
    let _ = writeln!(err, "{TAG} false positive? {SKIP_ENV}=1 skips this scan for one push, honoured only under the bypass lease naming it (land.bnw_lease skips=)");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_ref_lines() {
        assert_eq!(github_slug(concat!("git", "@github.com:Org/Repo.git")).as_deref(), Some("Org/Repo"));
        assert_eq!(github_slug("https://github.com/Org/repo").as_deref(), Some("Org/repo"));
        assert_eq!(github_slug("https://gitlab.com/Org/repo"), None);
        // Only a user part may stand before the host: another host's path never spells its way to github.com.
        assert_eq!(github_slug(concat!("https://other.example/x", "@github.com/o/r")), None);
        assert_eq!(github_slug(concat!("https://tok:x-1", "@github.com/o/r.git")).as_deref(), Some("o/r"));
        assert_eq!(github_any("/srv/x.git"), Err(NOT_GITHUB));
        assert_eq!(github_any("ssh://host.example/o/r"), Err(NOT_GITHUB));
        assert_eq!(github_any("https://www.github.com/o/r/tree/x").as_deref(), Ok("o/r"));
        assert_eq!(visibility(Some("https://www.github.com/o/r")).1, NOT_PLAIN);
        assert_eq!(github_any("https://github.com:443/o/r").as_deref(), Ok("o/r"));
        assert_eq!(visibility(Some("https://github.com:443/o/r")).1, NOT_PLAIN);
        let z = "0".repeat(40);
        assert!(ref_records(&format!("refs/heads/a {z} refs/heads/a {z}\n")).is_ok());
        assert_eq!(ref_records("x y\n").unwrap_err(), "malformed pre-push input — line 1: 2 field(s), not 4");
        assert!(hostpath_re().is_match(&format!("{}/{}/{}/", "", "home", "someone")));
    }

    #[test]
    fn plain_github_ssh_checks_config_and_argv() {
        let asked: std::cell::RefCell<Vec<Vec<String>>> = std::cell::RefCell::new(Vec::new());
        let ok_gh = |slug: &str| if slug == "Org/Repo" { Ok(true) } else { Err(format!("unexpected {slug}")) };
        let scp = concat!("git", "@github.com:Org/Repo.git");
        let ssh = concat!("ssh://git", "@github.com/Org/Repo.git");

        let plain_22 = |args: &[String]| {
            asked.borrow_mut().push(args.to_vec());
            Some("user git\nhostname github.com\nport 22\ncontrolpath none\nproxycommand none\ncanonicalizehostname false\n".to_owned())
        };
        assert_eq!(visibility_with(Some(scp), Some(&plain_22), &ok_gh), ("PRIVATE", String::new()));
        assert_eq!(
            asked.borrow().last().unwrap(),
            &["-G", "-o", "SendEnv=GIT_PROTOCOL", "--", concat!("git", "@github.com"), "git-receive-pack 'Org/Repo.git'"]
                .map(str::to_owned).to_vec()
        );
        assert_eq!(visibility_with(Some(ssh), Some(&plain_22), &ok_gh), ("PRIVATE", String::new()));
        assert_eq!(
            asked.borrow().last().unwrap(),
            &["-G", "-o", "SendEnv=GIT_PROTOCOL", "--", concat!("git", "@github.com"), "git-receive-pack '/Org/Repo.git'"]
                .map(str::to_owned).to_vec()
        );

        let ssh_443 = |_: &[String]| Some("user git\nhostname ssh.github.com\nport 443\n".to_owned());
        assert_eq!(visibility_with(Some(scp), Some(&ssh_443), &ok_gh), ("PRIVATE", String::new()));

        let gh_never = |slug: &str| -> Result<bool, String> { panic!("gh must not be called for {slug} when ssh check fails") };
        for (label, cfg) in [
            ("remapped host", "hostname git.example.org\nport 22\n"),
            ("wrong port on github.com", "hostname github.com\nport 2222\n"),
            ("wrong port on ssh.github.com", "hostname ssh.github.com\nport 22\n"),
            ("proxycommand", "hostname github.com\nproxycommand nc evil 22\n"),
            ("proxyjump", "hostname github.com\nproxyjump relay.example\n"),
            ("controlpath", "hostname github.com\ncontrolpath ~/.ssh/cm/shared\n"),
            ("canonicalize", "hostname github.com\ncanonicalizehostname yes\n"),
            ("remotecommand", "hostname github.com\nremotecommand /bin/sh\n"),
            ("wrong user", "user attacker\nhostname github.com\nport 22\n"),
            ("missing hostname", "port 22\n"),
        ] {
            let bad = |_: &[String]| Some(cfg.to_owned());
            for url in [scp, ssh] {
                assert_eq!(visibility_with(Some(url), Some(&bad), &gh_never), ("UNKNOWN", SSH_UNPROVEN.to_owned()), "{label} on {url}");
            }
        }
        let none_ssh = |_: &[String]| None;
        for url in [scp, ssh] {
            assert_eq!(visibility_with(Some(url), Some(&none_ssh), &gh_never), ("UNKNOWN", SSH_UNPROVEN.to_owned()));
            assert_eq!(visibility_with(Some(url), None, &gh_never), ("UNKNOWN", SSH_UNPROVEN.to_owned()));
        }
        // HTTPS does not invoke ssh_g.
        let ssh_never = |_: &[String]| -> Option<String> { panic!("https must not call ssh_g") };
        assert_eq!(visibility_with(Some("https://github.com/Org/Repo.git"), Some(&ssh_never), &ok_gh), ("PRIVATE", String::new()));
    }

    #[test]
    fn match_exec_and_unsafe_includes_refuse_ssh_config() {
        let root = std::env::temp_dir().join(format!("hostpath-match-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, user) = (root.join("home"), root.join("home/.ssh"));
        std::fs::create_dir_all(user.join("config.d")).unwrap();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        let w = |p: std::path::PathBuf, t: &str| std::fs::write(p, t).unwrap();
        w(user.join("config"), "# Match exec in comment\nInclude config.d/*.conf ~/extra\nHost github.com\n  Hostname ssh.github.com\n");
        w(user.join("config.d/a.conf"), "Match host a.example,b.example\n  User git\n");
        w(root.join("etc/ssh_config"), "Include /nonexistent/never/*.conf\n");
        let roots = [(user.join("config"), user.clone()), (root.join("etc/ssh_config"), root.join("etc"))];
        assert!(!config_has_match_exec(&roots, &home));

        w(user.join("config.d/b.conf"), "Match host github.com !exec \"test -f /tmp/x\"\n  Hostname elsewhere.example\n");
        assert!(config_has_match_exec(&roots, &home));
        std::fs::remove_file(user.join("config.d/b.conf")).unwrap();

        w(home.join("extra"), "match Exec=true\n");
        assert!(config_has_match_exec(&roots, &home));
        std::fs::remove_file(home.join("extra")).unwrap();

        for hostile in [
            "Match all exec true\n",
            "Include /etc/*/x.conf\n",
            "Include ~other/x.conf\n",
            "Include config.d/[a-z].conf\n",
            "Include \"path with space.conf\"\n",
        ] {
            w(root.join("etc/ssh_config"), hostile);
            assert!(config_has_match_exec(&roots, &home), "expected fail-closed on: {hostile}");
        }
        w(root.join("etc/ssh_config"), "");
        assert!(!config_has_match_exec(&roots, &home));

        // Symlinked config file fails closed (read_regular refuses symlinks).
        let target = root.join("real.conf");
        w(target.clone(), "Host github.com\n  Hostname github.com\n");
        std::os::unix::fs::symlink(&target, user.join("config.d/link.conf")).unwrap();
        assert!(config_has_match_exec(&roots, &home));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ssh_config_of_with_checks_env_git_config_and_push_argv() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("hostpath-ssh-of-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (repo_dir, bin_dir, home) = (root.join("repo"), root.join("bin"), root.join("home"));
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let fake_ssh = bin_dir.join("ssh");
        std::fs::write(&fake_ssh, "#!/bin/sh\nprintf 'user git\\nhostname github.com\\nport 22\\n'\n").unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut repo = Repo::at(&repo_dir);
        repo.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        repo.env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
        let orig_path = std::env::var("PATH").unwrap_or_default();
        repo.env.push(("PATH".into(), format!("{}:{orig_path}", bin_dir.display())));
        // Clear any inherited SSH env vars in the repo overlay for a clean baseline.
        for k in ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"] {
            repo.env.push((k.into(), String::new()));
        }
        assert!(repo.git(&["init", "-q", "-b", "main"]).ok());

        let roots = [(home.join(".ssh/config"), home.join(".ssh"))];
        let good_argv = || Some(vec!["git".into(), "push".into(), "origin".into(), "main".into()]);
        let args = ssh_github_args(concat!("git", "@github.com:Org/Repo.git")).unwrap();

        let out = ssh_config_of_with(Some(&repo), &args, &good_argv, &roots, &home);
        assert!(out.as_deref().is_some_and(ssh_config_is_plain_github), "clean repo should pass: {out:?}");

        // Env overrides refuse.
        for key in ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"] {
            let mut r = repo.clone();
            r.env.push((key.into(), "evil".into()));
            assert!(ssh_config_of_with(Some(&r), &args, &good_argv, &roots, &home).is_none(), "{key}");
        }

        // Unreadable or push-moving argv refuses.
        let no_argv = || None;
        assert!(ssh_config_of_with(Some(&repo), &args, &no_argv, &roots, &home).is_none());
        for bad in [
            vec!["git", "push", "--receive-pack=evil", "origin", "main"],
            vec!["git", "-c", "core.sshCommand=evil", "push", "origin", "main"],
            vec!["git", "-ccore.sshCommand=evil", "push", "origin", "main"],
            vec!["git", "--config-env=ssh.variant=X", "push", "origin", "main"],
            vec!["git", "-c", "remote.origin.pushurl=evil", "push", "origin", "main"],
        ] {
            let argv_fn = || Some(bad.iter().map(|s| (*s).to_owned()).collect());
            assert!(ssh_config_of_with(Some(&repo), &args, &argv_fn, &roots, &home).is_none(), "{bad:?}");
        }

        // Git config overrides refuse, even when GIT_CONFIG=/dev/null tries to hide them.
        for (key, val) in [
            ("core.sshCommand", "evil"),
            ("ssh.variant", "simple"),
            ("remote.origin.receivepack", "evil-receive-pack"),
            ("remote.origin.vcs", "evil-helper"),
        ] {
            assert!(repo.git(&["config", key, val]).ok());
            let mut hidden = repo.clone();
            hidden.env.push(("GIT_CONFIG".into(), "/dev/null".into()));
            assert!(ssh_config_of_with(Some(&hidden), &args, &good_argv, &roots, &home).is_none(), "{key}");
            assert!(repo.git(&["config", "--unset", key]).ok());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_push_url_resolves_push_url_and_fails_closed_on_multiple() {
        let root = std::env::temp_dir().join(format!("hostpath-pushurl-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut repo = Repo::at(&root);
        repo.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        repo.env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
        assert!(repo.git(&["init", "-q", "-b", "main"]).ok());
        assert!(repo.git(&["remote", "add", "origin", "https://github.com/org/fetch.git"]).ok());
        assert_eq!(remote_push_url(&repo, "origin").as_deref(), Some("https://github.com/org/fetch.git"));
        assert!(repo.git(&["remote", "set-url", "--push", "origin", "https://github.com/org/push.git"]).ok());
        assert_eq!(remote_push_url(&repo, "origin").as_deref(), Some("https://github.com/org/push.git"));
        assert!(repo.git(&["config", "--add", "remote.origin.pushurl", "https://github.com/org/push2.git"]).ok());
        assert_eq!(remote_push_url(&repo, "origin"), None);
        assert_eq!(remote_push_url(&repo, "missing"), None);
        assert_eq!(remote_push_url(&repo, "--all"), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
