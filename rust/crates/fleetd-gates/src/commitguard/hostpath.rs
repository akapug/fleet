//! A push that sends nothing (`git push --dry-run`, the landing's hand-in) may answer PRIVATE from the kept answer of the
//! last live `gh` PRIVATE for that exact URL within `commit_guard.private_kept_s`; a push that sends asks gh every time,
//! and only a PRIVATE answer is ever kept.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use fleetd_infra::regex::Regex;
use fleetd_store::settings::{catalog::Catalog, products::Product, val};

use super::git::Repo;

pub const SKIP_ENV: &str = "FAB_HOSTPATH_SKIP";
pub(super) const PUSH_PROBE_HEADER: &str = "# ls-remote-ok ";
pub(super) const PUSH_PROBE_PRIVATE: &str = "# visibility PRIVATE";
const PUSH_PROBE_FLAG: &str = "--push-probe=";
const TAG: &str = "[fab hostpath]";
const HIT_CLIP: usize = 72;
const NAMED_N: usize = 3;
const SSH_CONFIG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// One `gh repo view` probe's bound, same hook-context law as [`SSH_CONFIG_TIMEOUT`].
const GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn hostpath_re() -> Regex {
    Regex::new(r"/(home|Users)/[a-zA-Z][a-zA-Z0-9._-]*/").expect("fixed pattern")
}

pub(super) use fleetd_infra::crypto::is_full_sha as is_sha;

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

// Shared with the author check (fleetd-hooks facts git_attribution.rs).
pub use fleetd_infra::attribution::github_slug;
use fleetd_infra::attribution::strip_prefix_ci;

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
    let (host, port, remote_path) = if let Some((host, rest)) = url.strip_prefix(concat!("git", "@")).and_then(|r| r.split_once(':')) {
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        (host, None, rest.to_owned())
    } else {
        let r = strip_prefix_ci(url, "ssh://")?.strip_prefix(concat!("git", "@"))?;
        let (hostport, rest) = r.split_once('/')?;
        let (host, port) = match hostport.split_once(':') {
            Some((h, "22")) if h.eq_ignore_ascii_case("github.com") => (h, Some("22")),
            None if hostport.eq_ignore_ascii_case("github.com") => (hostport, None),
            _ => return None,
        };
        (host, port, format!("/{rest}"))
    };
    let mut args = vec!["-G".into(), "-o".into(), "SendEnv=GIT_PROTOCOL".into()];
    if let Some(p) = port {
        args.push("-p".into());
        args.push(p.into());
    }
    args.extend([
        "--".into(),
        format!("{}{host}", concat!("git", "@")),
        format!("git-receive-pack '{remote_path}'"),
    ]);
    Some(args)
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
    config_has_match_exec_by(roots, home, (0, std::path::Path::new("/")))
}

/// The file a symlinked ssh config names, when `owner` (root, for the real check) alone could have made that link and could
/// change what it names: every folder from `under` (`/`) down to the link, and down to the target, is a real folder of
/// `owner`'s that no one else may write, so no symlink on either way can be turned after this read; the link is `owner`'s and
/// the target its closed plain file, one hop away. A distribution ships such links (systemd's
/// `/etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf`), ssh follows them, and refusing them read every ssh push as UNKNOWN.
fn owned_link_target(link: &std::path::Path, (owner, under): (u32, &std::path::Path)) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let stat = |p: &std::path::Path| std::fs::symlink_metadata(p).ok().filter(|m| m.uid() == owner);
    let closed = |m: &std::fs::Metadata| m.mode() & 0o022 == 0;
    let way_ok = |p: &std::path::Path| {
        p.starts_with(under) && p.ancestors().skip(1).take_while(|a| a.starts_with(under)).all(|a| stat(a).is_some_and(|m| m.is_dir() && closed(&m)))
    };
    if !way_ok(link) || !stat(link)?.file_type().is_symlink() {
        return None;
    }
    let target = link.parent()?.join(std::fs::read_link(link).ok()?);
    (way_ok(&target) && stat(&target).is_some_and(|m| m.is_file() && closed(&m))).then_some(target)
}

fn config_has_match_exec_by(roots: &[(std::path::PathBuf, std::path::PathBuf)], home: &std::path::Path, trust: (u32, &std::path::Path)) -> bool {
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
        let real = owned_link_target(&file, trust);
        let text = match fleetd_infra::fs::read_regular(real.as_deref().unwrap_or(&file)) {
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

/// `ssh <args>` (`-G`), or None when the push may not run plain `ssh` directly to GitHub. With no push
/// above this rung (a commit's `--readers` question) the argv vetted is the plain `git push` of this
/// repository: the same settings, environment and `ssh -G` are asked as at a push.
fn ssh_config_of(repo: Option<&Repo>, args: &[String]) -> Option<String> {
    // OpenSSH reads `~/.ssh/config` in the account's home, not in `$HOME`.
    let home = fleetd_infra::account::own_home()?;
    let user = home.join(".ssh");
    let system = std::path::PathBuf::from("/etc/ssh");
    let roots = [(user.join("config"), user), (system.join("ssh_config"), system)];
    ssh_config_of_with(repo, args, &|| super::history::push_argv_or_plain(), &roots, &home)
}

const GH_REST_FALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// One `gh repo view github.com/<slug> --json isPrivate,nameWithOwner`: Ok(private) or why not.
/// Rejects renamed/redirected repos when `nameWithOwner` does not match `slug` case-insensitively, but for the other name
/// that projects.same_address gives this very repository.
fn gh_private(repo: Option<&Repo>, slug: &str) -> Result<bool, String> {
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["repo", "view", &format!("github.com/{slug}"), "--json", "isPrivate,nameWithOwner"]);
    if let Some(r) = repo {
        for (k, v) in &r.env {
            cmd.env(k, v);
        }
    }
    let ran = fleetd_infra::child::bounded(&mut cmd, None, GH_TIMEOUT);
    if let Ok(b) = &ran {
        fleetd_store::registry_publish::visibility::heard(repo.map(|r| r.env.as_slice()).unwrap_or(&[]), b.ok(), &b.err);
    }
    match ran {
        Ok(b) if b.ok() => {
            let v = serde_json::from_slice::<serde_json::Value>(&b.out)
                .map_err(|_| "gh repo view gave invalid JSON".to_owned())?;
            let is_private = v
                .get("isPrivate")
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(|| "gh repo view gave no isPrivate true/false".to_owned())?;
            let returned = v
                .get("nameWithOwner")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "gh repo view gave no nameWithOwner".to_owned())?;
            if !returned.eq_ignore_ascii_case(slug) && !other_names(repo, slug).iter().any(|n| n.eq_ignore_ascii_case(returned)) {
                return Err("gh repo view gave mismatched nameWithOwner".to_owned());
            }
            Ok(is_private)
        }
        Ok(b) if !b.finished() => Err("gh repo view timed out after 30s".into()),
        Ok(b) if String::from_utf8_lossy(&b.err).contains("HTTP 401") => Err(SIGNED_OUT.to_owned()),
        Ok(b) => Err(format!("gh repo view exited {}", b.code().unwrap_or(-1))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err("gh is not installed (not found on PATH)".into()),
        Err(e) => Err(format!("cannot run gh ({})", e.kind())),
    }
}

// A sign-in failure explains why the read failed. It says nothing about repository identity or visibility.
const SIGNED_OUT: &str = "gh repo view: GitHub refused the gh sign-in (HTTP 401); renew the sign-in on the hub";

/// Bounded live exact-slug REST fallback via `fleetd_store::registry_publish::visibility::live_exact_slug`.
fn gh_rest_private(repo: Option<&Repo>, slug: &str) -> Result<bool, String> {
    let env: &[(String, String)] = repo.map(|r| r.env.as_slice()).unwrap_or(&[]);
    fleetd_store::registry_publish::visibility::live_exact_slug(slug, &other_names(repo, slug), env, GH_REST_FALLBACK_TIMEOUT)
}

/// Where a destination visibility verdict came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisibilitySource {
    Cache,
    Kept,
    Live,
    None,
}

/// The fab home and the fleet's global folder, as this push's environment names them.
fn homes(repo: Option<&Repo>) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    use std::path::PathBuf;
    let env = |key: &str| -> Option<String> {
        if let Some(r) = repo {
            if let Some((_, v)) = r.env.iter().rev().find(|(k, _)| k == key) {
                return Some(v.clone());
            }
        }
        std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
    };
    let fab_home = fleetd_infra::fabhome::fab_home_in(&env)?;
    let home = env("HOME");
    let cwd = std::env::current_dir().ok();
    let fleet_home = env("FLEET_HOME")
        .filter(|v| !v.is_empty())
        .map(|v| fleetd_infra::fabhome::absolute(&v, home.as_deref(), cwd.as_deref()))
        .or_else(|| home.as_deref().filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".fleet")))
        .unwrap_or_else(|| fab_home.clone());
    Some((fab_home, fleet_home.join("_global")))
}

/// The other names of the repository `slug` names, by projects.same_address alone; none when it does not read.
fn other_names(repo: Option<&Repo>, slug: &str) -> Vec<String> {
    homes(repo).map(|(_, global)| fleetd_infra::same_address::SameAddress::read(&global).other_github_names(slug)).unwrap_or_default()
}

/// Consult `judge.public_repos` and the shared host-authority visibility cache
/// (`<fab_home>/_global/.state/<judge.visibility_cache>`) ONLY for an immediate `PUBLIC` veto.
/// Public entries never expire; cached `private` is advisory only and NEVER lets a push pass
/// without a live check. A mark on any name of the repository counts.
fn cached_public_veto(repo: Option<&Repo>, slug: &str) -> bool {
    use fleetd_store::registry_publish::visibility;
    use fleetd_store::settings::{catalog::Catalog, products::Product, val};
    use std::path::Path;

    let Some((fab_home, global)) = homes(repo) else { return false };
    let others = other_names(repo, slug);
    let named = |name: &str| name.eq_ignore_ascii_case(slug) || others.iter().any(|o| o.eq_ignore_ascii_case(name));

    let settings = Product::fleet(&global, Some(&fab_home), Catalog::shipped_fleet_arc());
    if settings
        .lookup("judge.public_repos", None)
        .map(|(v, _)| v)
        .as_ref()
        .and_then(val::as_list)
        .is_some_and(|list| list.iter().any(|w| w.as_str().is_some_and(named)))
    {
        return true;
    }

    let Some(cache_name) = settings
        .lookup_host_authority("judge.visibility_cache")
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|s| !s.is_empty() && Path::new(s).file_name() == Some(s.as_ref()))
    else {
        return false;
    };
    let path = fab_home.join("_global/.state").join(cache_name);
    let Ok(Some((_, doc))) = visibility::read(&path) else { return false };
    if doc["version"] != 1 {
        return false;
    }
    let Some(repos) = doc["repos"].as_object() else { return false };
    repos
        .iter()
        .filter(|(k, _)| named(k))
        .any(|(_, r)| r["visibility"].as_str().is_some_and(|v| v.eq_ignore_ascii_case("public")))
}

/// Whether this host already knows the world reads the repository at `url`. Asks nobody, so false is no proof of private.
pub(super) fn known_public(repo: &Repo, url: &str) -> bool {
    github_any(url).is_ok_and(|slug| cached_public_veto(Some(repo), &slug))
}

pub fn visibility(url: Option<&str>) -> (&'static str, String) {
    let (state, why, _) = visibility_with_live(
        url,
        Some(&|args| ssh_config_of(None, args)),
        &|slug| cached_public_veto(None, slug),
        None,
        &|slug| gh_private(None, slug),
        &|slug| gh_rest_private(None, slug),
    );
    (state, why)
}

/// `visibility` evaluated against `repo`'s git config and environment overlay (public cache veto then live `gh` / REST fallback).
/// A push that sends nothing takes a kept PRIVATE (its why is [`KEPT`]); a push that sends asks gh every time.
pub fn visibility_in(repo: &Repo, url: Option<&str>) -> (&'static str, String) {
    let (state, why, _) = before_refusing(repo, url, false);
    (state, why)
}

/// Why a destination is PRIVATE without asking gh.
pub const KEPT: &str = "kept answer; the push that sends asks again";
const KEPT_KEY: &str = "commit_guard.private_kept_s";

/// Whether git was told to send nothing: `git [--git-dir D | -C D]... push [quiet words] --dry-run ...` and never
/// `--no-dry-run`. Any other shape is a push that sends, so that an option's value is not read as the option.
fn sends_nothing(argv: &[String]) -> bool {
    let mut words = argv.iter().skip(1).map(String::as_str);
    let mut word = words.next();
    while matches!(word, Some("--git-dir" | "-C")) {
        word = words.nth(1);
    }
    word == Some("push")
        && words.find(|w| !matches!(*w, "--quiet" | "-q" | "--porcelain")) == Some("--dry-run")
        && !words.any(|w| w.starts_with("--no-d"))
}

/// When gh last said PRIVATE of one exact push URL: a file named by the URL's sha256 that holds the unix second. No other
/// answer has a file, and one that does not read is no answer.
struct KeptPrivate {
    file: std::path::PathBuf,
    for_s: u64,
}

impl KeptPrivate {
    /// Even when disabled we need the path to forget an earlier answer.
    fn of(repo: &Repo, url: &str) -> Self {
        let global = super::nevertrack::fleet_global();
        let fab = Product::fab(&fleetd_infra::fabhome::for_global_in(&global, &|k| repo.var(k)), Some(&global), Catalog::shipped_fab());
        let for_s = fab.lookup(KEPT_KEY, None).and_then(|(v, _)| val::as_i64(&v)).and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        Self { file: global.join(".state/push-private").join(fleetd_infra::crypto::sha256_hex(url.as_bytes())), for_s }
    }

    fn now() -> Option<u64> {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs())
    }

    fn holds(&self) -> bool {
        let at = fleetd_infra::fs::read_regular(&self.file).ok().and_then(|b| std::str::from_utf8(&b).ok()?.trim_end().parse::<u64>().ok());
        at.zip(Self::now()).and_then(|(at, now)| now.checked_sub(at)).is_some_and(|age| age < self.for_s)
    }

    /// A file that cannot be written costs the next dry run one question.
    // writes: fleet's own
    fn note(&self, private: bool) {
        let (true, Some(now), Some(dir)) = (private && self.for_s > 0, Self::now(), self.file.parent()) else {
            let _ = std::fs::remove_file(&self.file);
            return;
        };
        if fleetd_infra::fs::create_private_dirs(dir).is_ok() {
            let _ = fleetd_infra::fs::replace_atomic(&self.file, format!("{now}\n").as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
        }
    }
}

/// `visibility_in` also reporting whether the proof came from the public cache veto or a live check; a kept PRIVATE
/// reports [`KEPT`] as its why.
pub(crate) fn visibility_in_source(repo: &Repo, url: Option<&str>) -> (&'static str, String, VisibilitySource) {
    source_in(repo, url, true)
}

/// The answer a door may refuse on: a failed read of the remote, and a kept PRIVATE at a door that takes none
/// (`kept_refuses`), is asked of the remote again, live; a live read that fails, once more. What that says stands.
pub(super) fn before_refusing(repo: &Repo, url: Option<&str>, kept_refuses: bool) -> (&'static str, String, VisibilitySource) {
    let mut said = visibility_in_source(repo, url);
    if kept_refuses && said.2 == VisibilitySource::Kept {
        said = source_in(repo, url, false);
    }
    if said.0 == "UNKNOWN" && said.1.contains(READ_FAILED) {
        said = source_in(repo, url, false);
    }
    said
}

/// Every failed read of `gh repo view` says it in its why.
pub(super) const READ_FAILED: &str = "gh repo view";

/// The mark behind an UNKNOWN that is only such a read, for whoever lands: then a push is not refused, it waits. A remote that
/// answers by another name was read, and has none.
pub(super) fn blind(why: &str) -> String {
    if why.contains(READ_FAILED) && !why.contains("gave mismatched") { format!(" {}", fleetd_land::enter_merge::BLIND) } else { String::new() }
}

fn source_in(repo: &Repo, url: Option<&str>, take_kept: bool) -> (&'static str, String, VisibilitySource) {
    let argv = super::history::push_argv();
    let kept = argv.as_ref().zip(url).map(|(_, u)| KeptPrivate::of(repo, u));
    let dry = argv.as_deref().is_some_and(sends_nothing);
    let (state, why, source) = visibility_with_live(
        url,
        Some(&|args| ssh_config_of(Some(repo), args)),
        &|slug| cached_public_veto(Some(repo), slug),
        kept.as_ref().filter(|k| take_kept && dry && k.for_s > 0),
        &|slug| gh_private(Some(repo), slug),
        &|slug| gh_rest_private(Some(repo), slug),
    );
    // Only the final verdict counts, including a public veto or REST fallback. A hit never renews itself.
    if let Some(kept) = kept.filter(|_| source != VisibilitySource::Kept) {
        kept.note(source == VisibilitySource::Live && state == "PRIVATE");
    }
    (state, why, source)
}

/// `visibility` with its two outside reads injected (`ssh_g` and live `gh`, no ambient cache or REST fallback).
#[cfg(test)]
fn visibility_with(url: Option<&str>, ssh_g: Option<&SshG<'_>>, gh: &dyn Fn(&str) -> Result<bool, String>) -> (&'static str, String) {
    let (state, why, _) = visibility_with_live(url, ssh_g, &|_| false, None, gh, &|_| Err("rest disabled in unit test".into()));
    (state, why)
}

/// `visibility` with SSH transport proof, public cache veto, live `gh repo view`, and live exact-slug REST fallback injected.
fn visibility_with_live(
    url: Option<&str>,
    ssh_g: Option<&SshG<'_>>,
    public_veto: &dyn Fn(&str) -> bool,
    dry_run: Option<&KeptPrivate>,
    gh_view: &dyn Fn(&str) -> Result<bool, String>,
    gh_rest: &dyn Fn(&str) -> Result<bool, String>,
) -> (&'static str, String, VisibilitySource) {
    let Some(url) = url else { return ("UNKNOWN", "no remote URL".into(), VisibilitySource::None) };
    let any = match github_any(url) {
        Ok(s) => s,
        Err(why) => return ("UNKNOWN", why.into(), VisibilitySource::None),
    };
    let Some(slug) = github_slug(url).filter(|s| *s == any) else {
        return ("UNKNOWN", NOT_PLAIN.into(), VisibilitySource::None);
    };
    if let Some(ssh_args) = ssh_github_args(url) {
        if !ssh_g.and_then(|f| f(&ssh_args)).is_some_and(|cfg| ssh_config_is_plain_github(&cfg)) {
            return ("UNKNOWN", SSH_UNPROVEN.into(), VisibilitySource::None);
        }
    }
    if public_veto(&slug) {
        return ("PUBLIC", String::new(), VisibilitySource::Cache);
    }
    if dry_run.is_some_and(KeptPrivate::holds) {
        return ("PRIVATE", KEPT.into(), VisibilitySource::Kept);
    }
    let mut whys = Vec::new();
    for attempt in 0..2 {
        if attempt == 1 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        match gh_view(&slug) {
            Ok(true) => return ("PRIVATE", String::new(), VisibilitySource::Live),
            Ok(false) => return ("PUBLIC", String::new(), VisibilitySource::Live),
            Err(why) => {
                let redirected = why.contains("mismatched nameWithOwner");
                whys.push(why);
                if redirected {
                    return ("UNKNOWN", whys.pop().unwrap_or_default(), VisibilitySource::None);
                }
            }
        }
    }
    match gh_rest(&slug) {
        Ok(true) => ("PRIVATE", String::new(), VisibilitySource::Live),
        Ok(false) => ("PUBLIC", String::new(), VisibilitySource::Live),
        Err(rest_why) => {
            let view_why = if whys[0] == whys[1] {
                format!("{}, twice", whys[0])
            } else {
                whys.join(", then ")
            };
            ("UNKNOWN", format!("{view_why}; {rest_why}"), VisibilitySource::None)
        }
    }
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

/// Reads a live `ls-remote` snapshot written by `shared-history` earlier in the same `pre-push` hook,
/// verifying exact URL match and valid `<sha>\t<refname>` lines. Returns `None` on any mismatch or error (fail-closed).
fn read_push_probe(path: &str, url: Option<&str>) -> Option<(BTreeSet<String>, bool)> {
    let url = url.filter(|u| !u.is_empty() && !u.contains(['\r', '\n']))?;
    if path.is_empty() {
        return None;
    }
    let bytes = fleetd_infra::fs::read_regular(std::path::Path::new(path)).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut lines = text.lines();
    let header = lines.next()?;
    if header.strip_prefix(PUSH_PROBE_HEADER) != Some(url) {
        return None;
    }
    let mut shas = BTreeSet::new();
    let mut private_seen = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line == PUSH_PROBE_PRIVATE {
            private_seen = true;
            continue;
        }
        if line.starts_with("# ") {
            continue;
        }
        let (sha, refname) = line.split_once('\t')?;
        if !is_sha(sha) || refname.is_empty() {
            return None;
        }
        shas.insert(sha.to_owned());
    }
    Some((shas, private_seen))
}

pub(super) fn held_from_shas(repo: &Repo, shas: &BTreeSet<String>) -> Vec<String> {
    if shas.is_empty() {
        return Vec::new();
    }
    let feed: String = shas.iter().map(|s| format!("{s}\n")).collect();
    let o = repo.git_in(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(feed.as_bytes()));
    o.text().lines().filter_map(|l| l.split_once(' ')).filter(|(_, t)| *t == "commit").map(|(s, _)| s.to_owned()).collect()
}

/// The tips the destination advertises that this repository holds, or why none were read.
fn advertised_base(repo: &Repo, url: Option<&str>, probe: Option<&BTreeSet<String>>) -> (Vec<String>, Option<String>) {
    if let Some(shas) = probe {
        return (held_from_shas(repo, shas), None);
    }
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
    (held_from_shas(repo, &shas), None)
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

/// (sha, path, 0) of each blob a commit reachable from `new` and not from `base` brings itself, a merge what differs from every
/// parent. Unlike [`outgoing_blobs`], a copy of ours of what `base` holds is one of them.
fn brought_blobs(repo: &Repo, new: &str, base: &[String]) -> Result<Vec<(String, String, usize)>, String> {
    let feed: String = base.iter().map(|s| format!("^{s}\n")).collect();
    let o = repo.git_in(&["log", "--raw", "-c", "--root", "--no-abbrev", "--no-renames", "--format=", "-z", "--stdin", new], Some(feed.as_bytes()));
    if !o.ok() {
        return Err(format!("commit walk failed (exited {})", o.rc.unwrap_or(-1)));
    }
    let (text, mut blobs) = (o.text(), BTreeSet::new());
    let mut rows = text.split('\0').map(|row| row.trim_start_matches('\n')).filter(|row| !row.is_empty());
    while let Some(row) = rows.next() {
        // One colon a parent, then a mode for each and the result's, then their ids in the same order.
        let parents = row.bytes().take_while(|b| *b == b':').count();
        let fields: Vec<&str> = row[parents..].split(' ').collect();
        let (true, Some(mode), Some(sha), Some(path)) = (parents > 0, fields.get(parents), fields.get(2 * parents + 1), rows.next()) else {
            return Err("unreadable commit walk".into());
        };
        if is_sha(sha) && !matches!(*mode, "000000" | "160000") {
            blobs.insert(((*sha).to_owned(), path.to_owned(), 0));
        }
    }
    Ok(blobs.into_iter().collect())
}

fn count_matches(re: &Regex, blob: &[u8]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for m in re.find_iter(&String::from_utf8_lossy(blob)) {
        *counts.entry(m.as_str().to_owned()).or_insert(0) += 1;
    }
    counts
}

/// One host path in an outgoing blob: the blob, the file and line it stands on.
struct Hit {
    blob: String,
    path: String,
    line: usize,
}

/// Resolve `{b}:{path}` across every advertised `base` tip in ONE `cat-file --batch-check`, deduplicate
/// held blob OIDs, fetch any not already in `already_read` in at most ONE `cat-file --batch`, and return
/// `path -> (match -> max count across base tips)`.
fn held_allowed(
    repo: &Repo,
    paths: &BTreeSet<&str>,
    base: &[String],
    already_read: &BTreeMap<String, Vec<u8>>,
    re: &Regex,
) -> Result<BTreeMap<String, BTreeMap<String, usize>>, String> {
    let mut allowed_by_path: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    if paths.is_empty() || base.is_empty() {
        return Ok(allowed_by_path);
    }
    let mut specs: Vec<&str> = Vec::with_capacity(paths.len() * base.len());
    let mut feed = String::new();
    for &path in paths {
        // A path containing CR/LF cannot sit safely on one line-delimited batch-check record; skip it
        // fail-closed so its allowed count stays 0 rather than misaligning the batch output.
        if path.contains(['\n', '\r']) {
            continue;
        }
        for b in base {
            specs.push(path);
            feed.push_str(b);
            feed.push(':');
            feed.push_str(path);
            feed.push('\n');
        }
    }
    if specs.is_empty() {
        return Ok(allowed_by_path);
    }
    let o = repo.git_in(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(feed.as_bytes()));
    if !o.ok() {
        return Err("object listing failed".into());
    }
    if !o.out.ends_with(b"\n") {
        return Err("unreadable object listing".into());
    }
    let lines: Vec<&[u8]> = o.out[..o.out.len() - 1].split(|&b| b == b'\n').collect();
    if lines.len() != specs.len() {
        return Err("unreadable object listing".into());
    }
    let mut path_oids: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut needed_oids: BTreeSet<String> = BTreeSet::new();
    for (&path, line) in specs.iter().zip(lines) {
        if let Some((oid, "blob")) = std::str::from_utf8(line).ok().and_then(|s| s.split_once(' ')) {
            if is_sha(oid) {
                if !already_read.contains_key(oid) {
                    needed_oids.insert(oid.to_owned());
                }
                path_oids.entry(path).or_default().insert(oid.to_owned());
            }
        }
    }
    let held_read = super::git::batch_blobs(repo, &needed_oids)?;
    let mut oid_counts: BTreeMap<&str, BTreeMap<String, usize>> = BTreeMap::new();
    for oids in path_oids.values() {
        for oid in oids {
            if oid_counts.contains_key(oid.as_str()) {
                continue;
            }
            let blob = held_read.get(oid).or_else(|| already_read.get(oid)).ok_or("object read failed")?;
            oid_counts.insert(oid.as_str(), count_matches(re, blob));
        }
    }
    for (&path, oids) in &path_oids {
        let entry = allowed_by_path.entry(path.to_owned()).or_default();
        for oid in oids {
            if let Some(counts) = oid_counts.get(oid.as_str()) {
                for (text, &n) in counts {
                    let e = entry.entry(text.clone()).or_insert(0);
                    *e = (*e).max(n);
                }
            }
        }
    }
    Ok(allowed_by_path)
}

fn host_paths(repo: &Repo, blobs: &[(String, String, usize)], base: &[String]) -> Result<Vec<Hit>, String> {
    let re = hostpath_re();
    let oids = blobs.iter().map(|b| b.0.clone()).collect();
    let read = super::git::batch_blobs(repo, &oids)?;
    let mut candidates: Vec<(&str, &str, &[u8])> = Vec::new();
    let mut matching_paths: BTreeSet<&str> = BTreeSet::new();
    for (sha, path, _) in blobs {
        let blob = read.get(sha).ok_or("object read failed")?;
        if re.is_match(&String::from_utf8_lossy(blob)) {
            candidates.push((sha.as_str(), path.as_str(), blob.as_slice()));
            matching_paths.insert(path.as_str());
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let allowed_by_path = held_allowed(repo, &matching_paths, base, &read, &re)?;
    let mut hits = Vec::new();
    for (sha, path, blob) in candidates {
        let allowed = allowed_by_path.get(path);
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let body = String::from_utf8_lossy(blob);
        for m in re.find_iter(&body) {
            let text = m.as_str().to_owned();
            let n = seen.entry(text.clone()).or_insert(0);
            *n += 1;
            if *n <= allowed.and_then(|a| a.get(&text)).copied().unwrap_or(0) {
                continue;
            }
            let line = body[..m.start()].matches('\n').count() + 1;
            hits.push(Hit { blob: sha.to_owned(), path: path.to_owned(), line });
            if hits.len() >= 20 {
                return Ok(hits);
            }
        }
    }
    Ok(hits)
}

/// The command that sends the push once the path is out of the file: an amend when the pushed tip brought the blob, else a
/// fixup folded into the outgoing commit that did, since a later commit leaves the path in the history it pushes.
fn cure(repo: &Repo, tip: &str, base: &[String], blob: &str) -> String {
    let feed: String = base.iter().map(|s| format!("^{s}\n")).collect();
    let o = repo.git_in(&["log", "--reverse", "--format=%H", &format!("--find-object={blob}"), "--stdin", tip], Some(feed.as_bytes()));
    let text = o.text();
    match text.lines().next().filter(|c| o.ok() && is_sha(c) && *c != tip) {
        Some(c) => {
            let c = &c[..12];
            let from = if repo.git(&["rev-parse", "-q", "--verify", &format!("{c}^")]).ok() { format!("{c}^") } else { "--root".to_owned() };
            format!("git commit -a --fixup={c} && GIT_SEQUENCE_EDITOR=true git rebase -i --autosquash {from} && git push")
        }
        None => "git commit -a --amend --no-edit && git push".to_owned(),
    }
}

fn clip(s: &str) -> String {
    if s.chars().count() <= HIT_CLIP { s.to_owned() } else { format!("{}...", s.chars().take(HIT_CLIP).collect::<String>()) }
}

fn remote_of(rest: &[String], repo: &Repo) -> String {
    rest.first().cloned().or_else(|| repo.var("FAB_HOSTPATH_REMOTE")).unwrap_or_else(|| "origin".into())
}

/// The address a push goes to, and who can read it. The remote's name is not given back: in a push by address it is the
/// address, which can hold a name or a login, and what this rung says is pasted into rooms.
fn readers(rest: &[String], repo: &Repo, probe_path: &str, kept_refuses: bool) -> (Option<String>, &'static str, String, Option<BTreeSet<String>>) {
    let remote = remote_of(rest, repo);
    let url = rest.get(1).cloned().or_else(|| remote_push_url(repo, &remote));
    let probe = read_push_probe(probe_path, url.as_deref());
    if probe.as_ref().is_some_and(|(_, private_seen)| *private_seen) {
        if let Some(slug) = url.as_deref().and_then(github_slug) {
            if !cached_public_veto(Some(repo), &slug) {
                return (url, "PRIVATE", String::new(), probe.map(|(s, _)| s));
            }
        }
    }
    let (state, why, _) = before_refusing(repo, url.as_deref(), kept_refuses);
    (url, state, why, probe.map(|(s, _)| s))
}

/// `fleetd commit-guard hostpath --pre-push [--push-probe=PATH] [remote [url]]`, the pre-push ref lines on stdin.
/// `--readers [--push-probe=PATH] [remote [url]]` says this rung's answer alone, for the push's other scan (hooks.rs PUSH):
/// PRIVATE, PUBLIC, or "UNKNOWN: why".
pub fn main(args: &[String], repo: &Repo, global: &std::path::Path, stdin: &mut dyn Read, err: &mut dyn Write) -> i32 {
    let repo = &repo.original_objects();
    let Some((mode, rest)) = args.split_first() else {
        let _ = writeln!(err, "usage: fleetd commit-guard hostpath --pre-push|--readers [{PUSH_PROBE_FLAG}PATH] [remote [url]]  (run by the fab pre-push guard; stdin = git pre-push ref lines)");
        return 2;
    };
    let mut probe_path = "";
    let mut positional: Vec<String> = Vec::with_capacity(rest.len());
    let mut after_sep = false;
    for arg in rest {
        if !after_sep && arg == "--" {
            after_sep = true;
            continue;
        }
        if !after_sep {
            if let Some(p) = arg.strip_prefix(PUSH_PROBE_FLAG) {
                probe_path = p;
                continue;
            }
        }
        positional.push(arg.clone());
    }
    let rest = positional.as_slice();
    if mode == "--readers" && rest.len() <= 2 {
        // The other scan passes on the one word PRIVATE, so a kept answer would refuse there.
        let (_, state, why, _) = readers(rest, repo, probe_path, true);
        let _ = if why.is_empty() { writeln!(err, "{state}") } else { writeln!(err, "{state}: {why}{}", blind(&why)) };
        return 0;
    }
    if mode != "--pre-push" || rest.len() > 2 {
        let _ = writeln!(err, "usage: fleetd commit-guard hostpath --pre-push|--readers [{PUSH_PROBE_FLAG}PATH] [remote [url]]  (run by the fab pre-push guard; stdin = git pre-push ref lines)");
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
    let (url, state, why, probe_shas) = readers(rest, repo, probe_path, false);
    let evidence = format!("the remote you named: visibility {state}");
    if state == "PRIVATE" {
        let _ = writeln!(err, "{TAG} the remote you named is private — host-path scan skipped");
        let _ = writeln!(err, "{TAG} {evidence}");
        return 0;
    }
    let (mut base, base_why) = advertised_base(repo, url.as_deref(), probe_shas.as_ref());
    // What the push adds past `base`: the hits, the first tip with one, and how many blobs were read.
    type Outgoing = fn(&Repo, &str, &[String]) -> Result<Vec<(String, String, usize)>, String>;
    let scan = |base: &[String], outgoing: Outgoing| -> Result<(Vec<Hit>, Option<&String>, usize), String> {
        let (mut hits, mut from_tip, mut scanned) = (Vec::new(), None, 0);
        for tip in &tips {
            let blobs = outgoing(repo, tip, base)?;
            scanned += blobs.len();
            let found = host_paths(repo, &blobs, base)?;
            if !found.is_empty() {
                from_tip.get_or_insert(tip);
            }
            hits.extend(found);
        }
        Ok((hits, from_tip, scanned))
    };
    let mut read = scan(&base, outgoing_blobs);
    let mut behind = None;
    if read.as_ref().is_ok_and(|(hits, ..)| !hits.is_empty()) {
        let (theirs, unheld) = super::upstream::tips(repo, global, &remote_of(rest, repo), url.as_deref());
        behind = unheld.filter(|(_, n)| *n > 0);
        if !theirs.is_empty() {
            base.extend(theirs);
            read = scan(&base, brought_blobs);
        }
    }
    let (hits, from_tip, scanned) = match read {
        Ok(read) => read,
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: push scan failed — {e}");
            return 2;
        }
    };
    if let Some(w) = base_why {
        let _ = writeln!(err, "{TAG} note: full scan: {w} — every blob reachable from the pushed tips is read");
    }
    let _ = writeln!(err, "{TAG} {evidence}");
    if hits.is_empty() {
        let _ = writeln!(err, "{TAG} {scanned} blob(s) scanned — no host-path matches");
        return 0;
    }
    let n = hits.len();
    let more = if n > NAMED_N { format!(" — +{} more match{}", n - NAMED_N, if n - NAMED_N != 1 { "es" } else { "" }) } else { String::new() };
    // Pasted into rooms: the file as it may be shown, its line, and nothing of what stands there.
    let mask = super::rail_private_name::Mask::of(repo);
    let path_re = hostpath_re();
    let at = |h: &Hit| format!("{}:{}", clip(&super::git::show(path_re.replace_all(&mask.shown(&h.path), "<host-path>").as_bytes())), h.line);
    // The friction ledger keeps this first line, so the file, the line and the command stand on it.
    let way = cure(repo, from_tip.map_or("HEAD", String::as_str), &base, &hits[0].blob);
    // A private remote gets it, so where that was not read this comes first: it is why the line refuses, and there is nothing to cure yet.
    let mark = blind(&why);
    let unread = if mark.is_empty() { mark } else { format!("who can read the remote: UNKNOWN: {why}{mark}; if it is not private: ") };
    let _ = writeln!(err, "{TAG} REFUSED: {unread}{n} host-path match{} in outgoing push{more}; {}: take the path out, then `{way}`",
        if n != 1 { "es" } else { "" }, at(&hits[0]));
    for h in hits.iter().take(NAMED_N) {
        let _ = writeln!(err, "{TAG}   {}: a host path", at(h));
    }
    let dest = if state == "PUBLIC" { "a PUBLIC remote".to_owned() } else { format!("the remote you named: visibility UNKNOWN ({why}), treated as public") };
    let _ = writeln!(err, "{TAG} these match a host filesystem-path pattern and must not be pushed to {dest}");
    if let Some((name, n)) = behind {
        let _ = writeln!(err, "{TAG} {}", super::upstream::fetch_line(&name, n));
    }
    let _ = writeln!(err, "{TAG} false positive? {SKIP_ENV}=1 skips this scan for one push, honoured only under the bypass lease naming it (land.bnw_lease skips=)");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_plain_dry_run_sends_nothing() {
        let says = |line: &str| sends_nothing(&line.split(' ').map(str::to_owned).collect::<Vec<_>>());
        for line in ["git push --dry-run", "git --git-dir /s push --quiet --dry-run https://x a:b", "/usr/bin/git -C /r push --porcelain --dry-run o"] {
            assert!(says(line), "{line}");
        }
        for line in ["git push o main", "git push --dry-run --no-dry-run o", "git push --dry-run o --no-dry-run", "git push -o --dry-run o", "git push o -- --dry-run",
            "git -c push push --dry-run", "git push", "git", "git --git-dir push --dry-run", "git hook run pre-push --dry-run", "git-push --dry-run"] {
            assert!(!says(line), "{line}");
        }
    }

    #[test]
    fn slugs_and_ref_lines() {
        assert_eq!(github_slug(concat!("git", "@github.com:Org/Repo.git")).as_deref(), Some("Org/Repo"));
        assert_eq!(github_slug(concat!("git", "@GITHUB.COM:Org/Repo.git")).as_deref(), Some("Org/Repo"));
        assert_eq!(github_slug(concat!("ssh://git", "@github.com:22/Org/Repo.git")).as_deref(), Some("Org/Repo"));
        assert_eq!(github_slug(concat!("ssh://git", "@GITHUB.COM:22/Org/Repo.git")).as_deref(), Some("Org/Repo"));
        assert_eq!(github_slug(concat!("ssh://git", "@github.com:2222/Org/Repo.git")), None);
        assert_eq!(github_slug("https://github.com/Org/repo").as_deref(), Some("Org/repo"));
        assert_eq!(github_slug("https://GITHUB.COM/Org/repo.git").as_deref(), Some("Org/repo"));
        assert_eq!(github_slug("https://gitlab.com/Org/repo"), None);
        // Only a user part may stand before the host: another host's path never spells its way to github.com.
        assert_eq!(github_slug(concat!("https://other.example/x", "@github.com/o/r")), None);
        assert_eq!(github_slug(concat!("https://tok:x-1", "@github.com/o/r.git")).as_deref(), Some("o/r"));
        assert_eq!(github_slug(concat!("https://tok:x-1", "@GitHub.Com/o/r.git")).as_deref(), Some("o/r"));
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
        let scp_upper = concat!("git", "@GITHUB.COM:Org/Repo.git");
        let ssh_22 = concat!("ssh://git", "@github.com:22/Org/Repo.git");
        for url in [scp, ssh, scp_upper, ssh_22] {
            assert_eq!(visibility_with(Some(url), Some(&none_ssh), &gh_never), ("UNKNOWN", SSH_UNPROVEN.to_owned()), "{url}");
            assert_eq!(visibility_with(Some(url), None, &gh_never), ("UNKNOWN", SSH_UNPROVEN.to_owned()), "{url}");
        }
        assert_eq!(visibility_with(Some(scp_upper), Some(&plain_22), &ok_gh), ("PRIVATE", String::new()));
        assert_eq!(visibility_with(Some(ssh_22), Some(&plain_22), &ok_gh), ("PRIVATE", String::new()));
        assert_eq!(
            asked.borrow().last().unwrap(),
            &["-G", "-o", "SendEnv=GIT_PROTOCOL", "-p", "22", "--", concat!("git", "@github.com"), "git-receive-pack '/Org/Repo.git'"]
                .map(str::to_owned).to_vec()
        );
        // HTTPS does not invoke ssh_g.
        let ssh_never = |_: &[String]| -> Option<String> { panic!("https must not call ssh_g") };
        assert_eq!(visibility_with(Some("https://github.com/Org/Repo.git"), Some(&ssh_never), &ok_gh), ("PRIVATE", String::new()));
    }

    // danger: secret: even after two sign-in failures, only a positive exact-name answer can prove private.
    #[test]
    fn signed_out_preserves_exact_slug_mismatch() {
        let url = Some("https://github.com/Org/Repo.git");
        let check = |veto: bool, rest: Result<bool, String>| {
            visibility_with_live(url, None, &|_| veto, None, &|_| Err(SIGNED_OUT.into()), &|_| rest.clone()).0
        };
        assert_eq!(check(true, Ok(true)), "PUBLIC");
        assert_eq!(check(false, Err("gh api repos gave mismatched or invalid visibility".into())), "UNKNOWN");
        assert_eq!(check(false, Err("gh api repos check failed".into())), "UNKNOWN");
        assert_eq!(check(false, Ok(true)), "PRIVATE");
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

        // A symlinked config file is read only when its owner is the trusted one, on a closed folder and target; else it
        // fails closed (read_regular refuses symlinks). What it names is scanned like any other file.
        use std::os::unix::fs::PermissionsExt;
        let me = (fleetd_infra::fs::current_uid(), root.as_path());
        let mode = |p: &std::path::Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let (vendor, dropin) = (root.join("vendor"), user.join("config.d"));
        std::fs::create_dir_all(&vendor).unwrap();
        let target = vendor.join("real.conf");
        w(target.clone(), "Host unix/*\n  ProxyCommand /usr/lib/proxy %h\n");
        std::os::unix::fs::symlink(&target, dropin.join("link.conf")).unwrap();
        for dir in [&root, &home, &user, &dropin, &vendor] {
            mode(dir, 0o755);
        }
        mode(&target, 0o644);
        assert!(config_has_match_exec_by(&roots, &home, (me.0 + 1, me.1)), "a link of another owner fails closed");
        assert!(!config_has_match_exec_by(&roots, &home, me), "a closed link of the trusted owner is read");
        w(target.clone(), "Match host github.com exec true\n");
        assert!(config_has_match_exec_by(&roots, &home, me), "what the link names is scanned");
        w(target.clone(), "Host github.com\n");
        for open in [&vendor, &dropin, &target, &user, &root] {
            let was = std::fs::metadata(open).unwrap().permissions();
            mode(open, was.mode() & 0o777 | 0o022);
            assert!(config_has_match_exec_by(&roots, &home, me), "others may write {}", open.display());
            std::fs::set_permissions(open, was).unwrap();
        }
        assert!(!config_has_match_exec_by(&roots, &home, me));
        // A symlink higher on either way could be turned between this read and ssh's own: the way in, then the way to the target.
        std::os::unix::fs::symlink(&dropin, root.join("door")).unwrap();
        w(root.join("etc/ssh_config"), &format!("Include {}\n", root.join("door/link.conf").display()));
        assert!(config_has_match_exec_by(&roots, &home, me), "a link reached through a symlinked folder fails closed");
        w(root.join("etc/ssh_config"), "");
        assert!(!config_has_match_exec_by(&roots, &home, me));
        std::os::unix::fs::symlink(&vendor, root.join("vendor-door")).unwrap();
        std::os::unix::fs::symlink(root.join("vendor-door/real.conf"), dropin.join("far.conf")).unwrap();
        assert!(config_has_match_exec_by(&roots, &home, me), "a target reached through a symlinked folder fails closed");
        std::fs::remove_file(dropin.join("far.conf")).unwrap();
        assert!(!config_has_match_exec_by(&roots, &home, me));
        std::os::unix::fs::symlink(dropin.join("link.conf"), dropin.join("two-hops.conf")).unwrap();
        assert!(config_has_match_exec_by(&roots, &home, me), "a link to a link fails closed");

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
    fn ssh_config_of_with_proves_the_plain_push_when_no_push_is_above() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("hostpath-ssh-nopush-{}", std::process::id()));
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
        for k in ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"] {
            repo.env.push((k.into(), String::new()));
        }
        assert!(repo.git(&["init", "-q", "-b", "main"]).ok());

        let roots = [(home.join(".ssh/config"), home.join(".ssh"))];
        let args = ssh_github_args(concat!("git", "@github.com:Org/Repo.git")).unwrap();
        // The production closure (`ssh_config_of`): no git push runs above a test process, so the proof is
        // made for the plain `git push` of this repository — an empty command line.
        let proof = &|| crate::commitguard::history::push_argv_or_plain();

        let out = ssh_config_of_with(Some(&repo), &args, proof, &roots, &home);
        assert!(out.as_deref().is_some_and(ssh_config_is_plain_github), "no push above and a plain ssh set-up is proven: {out:?}");

        // What makes a push unproven keeps doing so with no push above.
        for key in ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"] {
            let mut r = repo.clone();
            r.env.push((key.into(), "evil".into()));
            assert!(ssh_config_of_with(Some(&r), &args, proof, &roots, &home).is_none(), "{key}");
        }
        for (key, val) in [("core.sshCommand", "evil"), ("ssh.variant", "simple"), ("remote.origin.receivepack", "evil-receive-pack")] {
            assert!(repo.git(&["config", key, val]).ok());
            assert!(ssh_config_of_with(Some(&repo), &args, proof, &roots, &home).is_none(), "{key}");
            assert!(repo.git(&["config", "--unset", key]).ok());
        }

        // A pre-push hook above the guard whose push argv the walk cannot see (exec -a, a renamed git) is unproven.
        let read = |p: &str| match p {
            "/proc/200/cmdline" => Some(b"sh\0/repo/.git/hooks/pre-push\0".to_vec()),
            "/proc/200/status" => Some(b"Name:\tsh\nPPid:\t1\n".to_vec()),
            _ => None,
        };
        let hook_only = &|| crate::commitguard::history::push_argv_or_plain_of(200, &read);
        assert!(ssh_config_of_with(Some(&repo), &args, hook_only, &roots, &home).is_none(), "a pre-push hook above with no push stays unproven");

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

    #[test]
    fn pre_push_batches_held_blob_reads_and_refuses_last_of_many_files() {
        let root = std::env::temp_dir().join(format!("hostpath-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (remote, work, trace) = (root.join("remote.git"), root.join("work"), root.join("trace.jsonl"));
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let make_repo = |dir: &std::path::Path| {
            let mut r = Repo::at(dir);
            r.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
            r.env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
            r
        };
        let r_remote = make_repo(&remote);
        assert!(r_remote.git(&["init", "-q", "--bare", "-b", "main"]).ok());
        let mut repo = make_repo(&work);
        let git = |r: &Repo, args: &[&str]| {
            let o = r.git(&[&["-c", "user.name=Ann", "-c", "user.email=ann@example.com"], args].concat());
            assert!(o.ok(), "git {:?} failed: {}", args, o.err_text());
            o.text()
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        let remote_url = remote.to_string_lossy().into_owned();
        git(&repo, &["remote", "add", "origin", &remote_url]);

        let hp = |top: &str, who: &str, tail: &str| format!("/{top}/{who}/{tail}");
        let existing = hp("home", "existing", "dir/");
        let existing_bin = hp("home", "existing", "bin/");
        let planted_match = hp("Users", "planted", "");
        let planted = hp("Users", "planted", "secret/");

        // Seed 35 files on remote across 3 advertised base branches:
        // - 32 regular files + 1 path with spaces + 1 binary/CRLF file + 1 last file with spaces & colon.
        let put = |rel: &str, bytes: &[u8]| {
            let p = work.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, bytes).unwrap();
        };
        for i in 0..32 {
            put(&format!("f{i:02}.txt"), format!("base {existing}\n").as_bytes());
        }
        put("dir with space/sp file.txt", format!("space {existing}\n").as_bytes());
        let mut bin_base = b"\x00\xff\xfe\r\n".to_vec();
        bin_base.extend_from_slice(format!("{existing_bin}\r\n").as_bytes());
        put("bin.dat", &bin_base);
        let last_path = "z_last_dir/z last:file.txt";
        put(last_path, format!("pre {existing}\n").as_bytes());
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        git(&repo, &["push", "-q", "origin", "main"]);

        // Second advertised branch deletes `last_path` (exercises `<spec> missing` with spaces & colon).
        git(&repo, &["checkout", "-q", "-b", "b1"]);
        git(&repo, &["rm", "-q", last_path]);
        git(&repo, &["commit", "-q", "-m", "drop last"]);
        git(&repo, &["push", "-q", "origin", "b1"]);

        // Third advertised branch replaces `bin.dat` with an empty blob (`size == 0`).
        git(&repo, &["checkout", "-q", "-b", "b2", "main"]);
        put("bin.dat", b"");
        git(&repo, &["add", "bin.dat"]);
        git(&repo, &["commit", "-q", "-m", "empty bin"]);
        git(&repo, &["push", "-q", "origin", "b2"]);

        // Outgoing commit on main modifies all 35 files (keeping only pre-existing allowed paths on 0..33,
        // adding a brand-new empty file, and planting a NEW host path in the 35th/last file on line 3).
        git(&repo, &["checkout", "-q", "main"]);
        for i in 0..32 {
            put(&format!("f{i:02}.txt"), format!("base {existing}\nharmless {i}\n").as_bytes());
        }
        put("dir with space/sp file.txt", format!("space {existing}\nmore\n").as_bytes());
        let mut bin_out = bin_base.clone();
        bin_out.extend_from_slice(b"tail\r\n");
        put("bin.dat", &bin_out);
        put("new_empty.txt", b"");
        let mut last_out = format!("pre {existing}\r\n").into_bytes();
        last_out.extend_from_slice(b"\x00\xff\r\n");
        last_out.extend_from_slice(format!("leak {planted}\r\n").as_bytes());
        put(last_path, &last_out);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "outgoing"]);

        let new_tip = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
        let old_tip = git(&repo, &["rev-parse", "HEAD~1"]).trim().to_owned();
        let stdin_lines = format!("refs/heads/main {new_tip} refs/heads/main {old_tip}\n");

        repo.env.push(("GIT_TRACE2_EVENT".into(), trace.to_string_lossy().into_owned()));
        let _ = std::fs::remove_file(&trace);
        let args: Vec<String> = ["--pre-push", "origin", &remote_url].iter().map(|s| (*s).to_owned()).collect();
        let mut err = Vec::new();
        let rc = main(&args, &repo, std::path::Path::new("no-settings"), &mut stdin_lines.as_bytes(), &mut err);
        let err_text = String::from_utf8_lossy(&err);

        // 1. Last of 35+ files must still be refused with the exact finding.
        assert_eq!(rc, 1, "expected refusal on last file: {err_text}");
        assert!(err_text.contains("[fab hostpath] REFUSED: 1 host-path match in outgoing push"), "{err_text}");
        assert!(err_text.contains(&format!("{last_path}:3")), "{err_text}");
        assert!(!err_text.contains(&planted_match), "{err_text}");

        // 2. Parse GIT_TRACE2_EVENT start events and prove 0 `git cat-file blob` spawns and bounded `--batch`.
        let trace_raw = std::fs::read_to_string(&trace).expect("trace2 log");
        let mut starts: Vec<Vec<String>> = Vec::new();
        for line in trace_raw.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v.get("event").and_then(|e| e.as_str()) == Some("start") {
                if let Some(argv) = v.get("argv").and_then(|a| a.as_array()) {
                    starts.push(argv.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect());
                }
            }
        }
        let cat_file_blob = starts.iter().filter(|a| a.iter().any(|x| x == "cat-file") && a.iter().any(|x| x == "blob")).count();
        let cat_file_batch = starts.iter().filter(|a| a.iter().any(|x| x == "cat-file") && a.iter().any(|x| x == "--batch")).count();
        let cat_file_total = starts.iter().filter(|a| a.iter().any(|x| x == "cat-file")).count();
        assert_eq!(cat_file_blob, 0, "must spawn 0 `git cat-file blob` processes, saw {cat_file_blob} (total cat-file={cat_file_total})");
        assert!((1..=2).contains(&cat_file_batch), "expected 1..=2 `git cat-file --batch` spawns, saw {cat_file_batch}");
        assert!(cat_file_total <= 5, "expected O(1) cat-file spawns (<=5), saw {cat_file_total}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_gh_binary_names_missing_gh() {
        let mut repo = Repo::at(".");
        repo.env.push(("PATH".into(), "/nonexistent-empty-path-16565".into()));
        let err = gh_private(Some(&repo), "owner/repo").expect_err("missing gh must fail closed");
        assert!(
            err.contains("gh is not installed"),
            "missing gh must name missing binary, got: {err}"
        );
    }
}
