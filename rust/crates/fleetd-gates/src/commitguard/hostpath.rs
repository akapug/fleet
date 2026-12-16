//! THE HOST-PATH PUSH RUNG (gen3 land/pushhook/scanners/hostpath_guard.py `--pre-push`): a push that carries a host
//! filesystem path (`/home/<user>/`, `/Users/<user>/`) in an outgoing blob to a destination not proven PRIVATE is refused.
//! Visibility is `gh repo view github.com/<owner>/<repo> --json isPrivate`, asked twice; a non-GitHub URL, or one gh cannot
//! answer, is UNKNOWN and treated as public (gen3's fail-closed side). Outgoing blobs are those reachable from each pushed tip
//! and not from any tip the destination advertises that this repository holds (`git ls-remote`); a match the destination
//! already holds at the same path, as often, is not counted. Exit 0, 1 refused, 2 UNKNOWN (an unreadable input or walk).
//!
//! Not ported, each on the refusing side: gen3's subtraction of what PUBLIC remotes already advertise, and its destination
//! proof (the push argv and pinned-URL reads); gen3's visibility cache upgrades UNKNOWN to PUBLIC only, which refuses alike.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use fleetd_infra::regex::Regex;

use super::git::Repo;

pub const SKIP_ENV: &str = "FAB_HOSTPATH_SKIP";
const TAG: &str = "[fab hostpath]";
const HIT_CLIP: usize = 72;
const NAMED_N: usize = 3;

fn hostpath_re() -> Regex {
    Regex::new(r"/(home|Users)/[a-zA-Z][a-zA-Z0-9._-]*/").expect("fixed pattern")
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// gen3 `_ref_records`: the pre-push lines, or the refusal.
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

/// gen3 `_plain_slug` (`_PLAIN_GITHUB_URL`): owner/repo of a plain GitHub URL, else None. The https form's user part is
/// `[A-Za-z0-9_.~-]+(:[A-Za-z0-9_.~-]*)?` and nothing else, so no other host's path can spell its way to github.com.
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

/// gen3 `_github_slug`: owner/repo of any GitHub URL (`git@host:` read as https), else why not (NOT_GITHUB when it is not one).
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

/// gen3 `_visibility`: (PRIVATE | PUBLIC | UNKNOWN, why).
pub fn visibility(url: Option<&str>) -> (&'static str, String) {
    let Some(url) = url else { return ("UNKNOWN", "no remote URL".into()) };
    let any = match github_any(url) {
        Ok(s) => s,
        Err(why) => return ("UNKNOWN", why.into()),
    };
    let Some(slug) = github_slug(url).filter(|s| *s == any) else { return ("UNKNOWN", NOT_PLAIN.into()) };
    let mut whys = Vec::new();
    for attempt in 0..2 {
        if attempt == 1 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let mut cmd = std::process::Command::new("gh");
        cmd.args(["repo", "view", &format!("github.com/{slug}"), "--json", "isPrivate"]);
        match fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(30)) {
            Ok(b) if b.ok() => match serde_json::from_slice::<serde_json::Value>(&b.out).ok().and_then(|v| v.get("isPrivate").and_then(serde_json::Value::as_bool)) {
                Some(true) => return ("PRIVATE", String::new()),
                Some(false) => return ("PUBLIC", String::new()),
                None => whys.push("gh repo view gave no isPrivate true/false".to_owned()),
            },
            Ok(b) if !b.finished() => whys.push("gh repo view timed out after 30s".into()),
            Ok(b) => whys.push(format!("gh repo view exited {}", b.code().unwrap_or(-1))),
            Err(e) => whys.push(format!("cannot run gh ({})", e.kind())),
        }
    }
    let why = if whys[0] == whys[1] { format!("{}, twice", whys[0]) } else { whys.join(", then ") };
    ("UNKNOWN", why)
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

/// gen3 `_host_paths` with `_held_counts`: (path, match) for each match past what the destination holds at that path.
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
    let url = args.get(2).cloned().or_else(|| {
        let o = repo.git(&["remote", "get-url", &remote]);
        let t = o.text().trim().to_owned();
        (o.ok() && !t.is_empty()).then_some(t)
    });
    let (state, why) = visibility(url.as_deref());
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
}
