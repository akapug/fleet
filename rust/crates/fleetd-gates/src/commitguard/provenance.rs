//! The post-commit door, when the policy is off, keeps the identity beside the sha instead:
//! `<common dir>/fleet-commit-provenance/<sha>.json` (watch/lands.rs reads it back). It never refuses.
//!
//! A claude-proxy seat with neither `provider` nor `upstream_model` on its verified record can derive the pair from its
//! own proxy config. An explicit field, even if malformed, prevents that fallback.

use std::io::Write;
use std::path::{Path, PathBuf};

use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use serde_json::Value;

use super::git::Repo;
use fleetd_infra::{seat_name::valid_name, transcript};

pub const RECORDS: &str = "fleet-commit-provenance";
pub const PRIVATE_REPOS_KEY: &str = "pushhook.provenance_private_repos";
const LOCAL_HOPS: usize = 3;
const TAG: &str = "[fleet provenance]";
/// The first session variable set names the committing session and its harness (shared with `commit_note`).
pub(crate) const SESSION_ENV: [(&str, &str); 6] = [
    ("CLAUDE_CODE_SESSION_ID", "claude"),
    ("CLAUDE_SESSION_ID", "claude"),
    ("ANTIGRAVITY_CONVERSATION_ID", "antigravity"),
    ("CODEX_SESSION_ID", "codex"),
    ("CODEX_THREAD_ID", "codex"),
    ("MUSE_SESSION_ID", "muse"),
];

/// What the policy reads that is not git: the private-repository list (fab settings).
pub type PrivateRepos<'a> = &'a dyn Fn() -> Result<Vec<String>, String>;

pub fn private_repos_of<'a>(global: &'a Path, repo: &'a Repo) -> impl Fn() -> Result<Vec<String>, String> + 'a {
    move || {
        let home = fleetd_infra::fabhome::for_global_in(global, &|k| repo.var(k));
        let fab = Product::fab(&home, Some(global), Catalog::shipped_fab());
        let (v, _) = fab.lookup(PRIVATE_REPOS_KEY, None).ok_or("UnknownKey")?;
        let v: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).map_err(|_| "ValueError")?;
        v.as_array().ok_or("TypeError")?.iter().map(|w| w.as_str().map(str::to_owned).ok_or_else(|| "TypeError".to_owned())).collect()
    }
}

fn valid_session(s: &str) -> bool {
    let n = s.chars().count();
    (1..=160).contains(&n) && !s.chars().any(|c| c.is_whitespace() || matches!(c, '=' | ':' | ';' | ','))
}

fn model_id(s: &str) -> bool {
    let core = s.strip_suffix("[1m]").unwrap_or(s);
    !core.is_empty()
        && core.len() <= 100
        && core.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && core.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-'))
}

fn session_and_harness(repo: &Repo) -> Option<(String, &'static str)> {
    let (value, harness) = SESSION_ENV.iter().find_map(|(k, h)| Some((repo.var(k)?, *h)))?;
    (value != "UNKNOWN" && valid_session(&value)).then_some((value, harness))
}

fn session_of(repo: &Repo) -> Option<String> {
    session_and_harness(repo).map(|(s, _)| s)
}

fn boolean(repo: &Repo, key: &str) -> Result<Option<bool>, String> {
    let o = repo.git(&["config", "--type=bool", "--get", key]);
    if o.rc == Some(1) && o.out.is_empty() && o.err.is_empty() {
        return Ok(None);
    }
    match (o.ok(), o.text().trim()) {
        (true, "true") => Ok(Some(true)),
        (true, "false") => Ok(Some(false)),
        _ => Err(format!("cannot read Git boolean policy {key}")),
    }
}

pub fn policy(repo: &Repo, private: PrivateRepos) -> Result<(bool, Option<String>), String> {
    let configured = boolean(repo, "fleet.provenance")?;
    let o = repo.git(&["symbolic-ref", "--quiet", "HEAD"]);
    let head = o.text();
    let over = if o.rc == Some(1) && o.out.is_empty() && o.err.is_empty() {
        None
    } else if let (true, Some(name)) = (o.ok(), head.trim().strip_prefix("refs/heads/")) {
        boolean(repo, &format!("branch.{name}.fleetProvenance"))?
    } else {
        return Err("cannot read Git branch for provenance policy".into());
    };
    if let Some(explicit) = over.or(configured) {
        return Ok((explicit, None));
    }
    let (on, why) = destination_private(repo, private);
    Ok((on, if on { None } else { why }))
}

/// A push URL with unambiguous local path semantics. Anything else is not evidence of privacy.
pub(super) fn local_path(url: &str, at: &Path) -> Option<PathBuf> {
    if url.is_empty() || url.as_bytes().iter().any(|b| b.is_ascii_control()) {
        return None;
    }
    if let Some(rest) = url.strip_prefix("file://") {
        return (rest.starts_with('/') && !rest.starts_with("//") && !rest.starts_with("/~") && !rest.contains('%'))
            .then(|| PathBuf::from(rest));
    }
    let head = url.split('/').next().unwrap_or("");
    if url.contains("://") || head.contains(':') || head.starts_with('~') || url.starts_with('-') {
        return None;
    }
    // Keep parent components until the filesystem resolves symlinks in path order.
    Some(at.join(url))
}

// A caller's checkout selectors do not describe the repository at the other end of a local URL.
const FOREIGN_SELECTORS: &[&str] = &["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_IMPLICIT_WORK_TREE"];

#[cfg(test)]
#[test]
fn local_identity_keeps_parent_components_for_filesystem_resolution() {
    let root = Path::new("/synthetic/checkout");
    let path = local_path("../peer-link/../mirror", root).unwrap();
    assert_eq!(path.as_os_str(), "/synthetic/checkout/../peer-link/../mirror");
    assert_eq!(local_path("file:///synthetic/mirror", root).as_deref(), Some(Path::new("/synthetic/mirror")));
}

pub fn destination_private(repo: &Repo, private: PrivateRepos) -> (bool, Option<String>) {
    let top = repo.root.clone();
    let (mut seen, mut slugs, mut todo) = (std::collections::BTreeSet::new(), Vec::new(), vec![(top.clone(), 0usize)]);
    while let Some((at, hops)) = todo.pop() {
        let Ok(real) = std::fs::canonicalize(&at) else {
            return (false, Some("a local push destination could not be resolved".into()));
        };
        if !seen.insert(real.clone()) {
            continue;
        }
        let here = Repo { root: real, env: repo.env.clone() };
        let drop = if hops == 0 { &[][..] } else { FOREIGN_SELECTORS };
        let read = |args: &[&str]| here.git_read(args, None, drop, usize::MAX);
        if hops != 0 {
            if !here.root.is_dir() {
                return (false, Some(format!("local remote {} is not a directory", at.display())));
            }
            let o = read(&["rev-parse", "--show-cdup"]);
            if !o.ok() || !o.text().trim().is_empty() {
                return (false, Some(format!("local remote {} is not a repository fleet can read", at.display())));
            }
        }
        let o = read(&["remote"]);
        let Some(names) = o.ok().then(|| std::str::from_utf8(&o.out).ok()).flatten() else {
            return (false, Some(format!("the remotes of {} did not read", at.display())));
        };
        for name in names.lines() {
            let u = read(&["remote", "get-url", "--push", "--all", "--end-of-options", name]);
            let urls: Vec<&str> = if u.ok() { std::str::from_utf8(&u.out).unwrap_or("").split_terminator('\n').collect() } else { Vec::new() };
            if urls.is_empty() {
                return (false, Some(format!("remote {name} names no push URL that reads")));
            }
            for url in urls {
                if let Some(path) = local_path(url, &here.root) {
                    if hops >= LOCAL_HOPS {
                        return (false, Some(format!("remote {name} is a local repository more than {LOCAL_HOPS} hops from GitHub")));
                    }
                    todo.push((path, hops + 1));
                    continue;
                }
                match super::hostpath::github_slug(url) {
                    Some(slug) => slugs.push((name.to_owned(), slug)),
                    None => return (false, Some(format!("remote {name} is not a plain GitHub repository, so its visibility is unknown"))),
                }
            }
        }
    }
    if slugs.is_empty() {
        return (true, None);
    }
    let named: Vec<String> = match private() {
        Ok(v) => v.iter().map(|s| s.to_lowercase()).collect(),
        Err(kind) => return (false, Some(format!("{PRIVATE_REPOS_KEY} did not read ({kind})"))),
    };
    for (name, slug) in slugs {
        if !named.contains(&slug.to_lowercase()) {
            return (false, Some(format!("remote {name} is {slug}, which {PRIVATE_REPOS_KEY} does not name private")));
        }
    }
    (true, None)
}

fn records_dir(repo: &Repo, global: &Path) -> PathBuf {
    match repo.var("FLEETD_SOCK") {
        Some(sock) => {
            let sock = PathBuf::from(sock);
            sock.parent().and_then(Path::parent).map_or_else(|| PathBuf::from("/"), Path::to_path_buf).join("seats")
        }
        None => global.join("fleetd-front").join("seats"),
    }
}

fn read_record(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fleetd_infra::fs::read_no_follow(path, 1 << 20, false).ok()?.0).ok()
}

fn worktree_seat(records: &Path, top: &Path) -> Option<String> {
    let want = std::fs::canonicalize(top).ok()?;
    let mut names: Vec<String> = std::fs::read_dir(records).ok()?.flatten().filter_map(|e| e.file_name().to_str().map(str::to_owned)).collect();
    names.sort();
    let found: Vec<String> = names.iter().filter_map(|n| n.strip_suffix(".json")).filter(|seat| valid_name(seat)).filter(|seat| {
        let Some(r) = read_record(&records.join(format!("{seat}.json"))) else { return false };
        r.get("seat").and_then(Value::as_str) == Some(*seat)
            && r.get("worktree").and_then(Value::as_str).filter(|w| w.starts_with('/')).and_then(|w| std::fs::canonicalize(w).ok()).is_some_and(|w| w == want)
    }).map(str::to_owned).collect();
    (found.len() == 1).then(|| found[0].clone())
}

pub type Canonical = (Vec<(String, String)>, Option<String>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestedSource {
    SeatRecord,
    ProxyDefault,
    LaunchFlag,
}

impl RequestedSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::SeatRecord => "seat-record",
            Self::ProxyDefault => "proxy-default",
            Self::LaunchFlag => "launch-flag",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelSource {
    SessionTranscript,
    SeatRecord,
    ProxyDefault,
    LaunchFlag,
    AuthoredFallback,
    Unknown,
}

impl ModelSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::SessionTranscript => "session-transcript",
            Self::SeatRecord => "seat-record",
            Self::ProxyDefault => "proxy-default",
            Self::LaunchFlag => "launch-flag",
            Self::AuthoredFallback => "authored-fallback",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelComparison {
    Match,
    Mismatch,
    Unknown,
}

impl ModelComparison {
    fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Mismatch => "mismatch",
            Self::Unknown => "unknown",
        }
    }
}

struct ModelEvidence {
    source: ModelSource,
    requested: Option<String>,
    requested_source: Option<RequestedSource>,
    observed: Option<String>,
    comparison: ModelComparison,
}

impl ModelEvidence {
    fn unknown() -> Self {
        Self {
            source: ModelSource::Unknown,
            requested: None,
            requested_source: None,
            observed: None,
            comparison: ModelComparison::Unknown,
        }
    }
}

/// Format `Fleet-Model` as `<provider>/<model>` without duplicating `<provider>/` when `model` already carries it.
pub(crate) fn format_fleet_model(provider: &str, model: &str) -> String {
    let rest = model
        .split_once('/')
        .filter(|(head, tail)| head.eq_ignore_ascii_case(provider) && !tail.is_empty())
        .map_or(model, |(_, tail)| tail);
    format!("{provider}/{rest}")
}

struct CanonicalEvidence {
    trailers: Vec<(String, String)>,
    model: Option<String>,
    evidence: ModelEvidence,
}

pub fn canonical(repo: &Repo, global: &Path) -> Result<Canonical, String> {
    let got = canonical_evidence(repo, global)?;
    Ok((got.trailers, got.model))
}

fn canonical_evidence(repo: &Repo, global: &Path) -> Result<CanonicalEvidence, String> {
    let records = records_dir(repo, global);
    let seat = match repo.var("FLEET_CHAT_NAME") {
        Some(s) => s,
        None => match worktree_seat(&records, &repo.root) {
            Some(s) => s,
            None => return Ok(CanonicalEvidence { trailers: Vec::new(), model: None, evidence: ModelEvidence::unknown() }),
        },
    };
    if !valid_name(&seat) {
        return Err("committing seat name is malformed".into());
    }
    let record = read_record(&records.join(format!("{seat}.json"))).ok_or("committing seat record is missing or malformed")?;
    if record.get("seat").and_then(Value::as_str) != Some(seat.as_str()) {
        return Err("committing seat record identity does not match".into());
    }
    let proxy = record.get("harness").and_then(Value::as_str) == Some("claude-proxy");
    let key = if proxy { "upstream_model" } else { "model" };
    let (session, session_harness) = match session_and_harness(repo) {
        Some((s, h)) => (Some(s), Some(h)),
        None => (None, None),
    };
    let is_agy = session_harness == Some("antigravity")
        || record.get("cli").and_then(Value::as_str) == Some("agy")
        || record.get("family").and_then(Value::as_str) == Some("gemini-agy");
    let (mut provider, mut recorded, mut requested_source) = match (record.get("provider"), record.get(key)) {
        (None, None) if proxy => {
            let (p, m) = fleetd_store::proxyconfig::owned_upstream_identity(&record).unzip();
            let src = m.as_ref().map(|_| RequestedSource::ProxyDefault);
            (p, m, src)
        }
        (provider, model) => {
            let p = provider.and_then(Value::as_str).filter(|p| valid_name(p)).map(str::to_owned);
            let m = model.and_then(Value::as_str).filter(|m| model_id(m)).map(str::to_owned);
            let src = m.as_ref().map(|_| RequestedSource::SeatRecord);
            (p, m, src)
        }
    };
    if provider.is_none() && record.get("provider").is_none_or(Value::is_null) && is_agy {
        provider = Some("antigravity".to_owned());
    }
    if !proxy {
        if let Some(launched) = repo.var("FLEET_LAUNCH_MODEL").filter(|m| model_id(m)) {
            recorded = Some(launched);
            requested_source = Some(RequestedSource::LaunchFlag);
        }
    }
    let here = record.get("node").is_none_or(Value::is_null);
    let served = match (here, session.as_deref()) {
        (true, Some(s)) => {
            let claude = record
                .get("config_home")
                .and_then(Value::as_str)
                .and_then(|home| transcript::served_model_matching(home, s, transcript::TAIL_BYTES, model_id));
            claude.or_else(|| {
                if !is_agy {
                    return None;
                }
                let mut homes: Vec<String> = Vec::new();
                if let Some(h) = repo.var("HOME").filter(|h| !h.is_empty()) {
                    homes.push(h);
                }
                if let Some(ch) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()) {
                    homes.push(ch.to_owned());
                    if let Some(parent) = Path::new(ch).parent().and_then(Path::to_str).filter(|p| !p.is_empty()) {
                        homes.push(parent.to_owned());
                    }
                }
                homes.into_iter().find_map(|h| transcript::served_model_matching_agy(&h, s, transcript::TAIL_BYTES, model_id))
            })
        }
        _ => None,
    };
    let format_claim = |m: &str| provider.as_deref().map_or_else(|| m.to_owned(), |p| format_fleet_model(p, m));
    let requested = recorded.as_deref().map(&format_claim);
    let observed = served.as_deref().map(&format_claim);
    let comparison = match (requested.as_deref(), observed.as_deref()) {
        (Some(r), Some(o)) if r == o => ModelComparison::Match,
        (Some(_), Some(_)) => ModelComparison::Mismatch,
        _ => ModelComparison::Unknown,
    };
    let (model, source) = match (served, recorded, requested_source) {
        (Some(s), _, _) => (Some(s), if provider.is_some() { ModelSource::SessionTranscript } else { ModelSource::Unknown }),
        (None, Some(r), Some(RequestedSource::ProxyDefault)) => (Some(r), if provider.is_some() { ModelSource::ProxyDefault } else { ModelSource::Unknown }),
        (None, Some(r), Some(RequestedSource::LaunchFlag)) => (Some(r), if provider.is_some() { ModelSource::LaunchFlag } else { ModelSource::Unknown }),
        (None, Some(r), _) => (Some(r), if provider.is_some() { ModelSource::SeatRecord } else { ModelSource::Unknown }),
        (None, None, _) => (None, ModelSource::Unknown),
    };
    let mut out = vec![("Fleet-Seat".to_owned(), seat)];
    if let Some(s) = session {
        out.push(("Fleet-Session".into(), s));
    }
    if let (Some(p), Some(m)) = (provider.as_deref(), model.as_deref()) {
        out.push(("Fleet-Model".into(), format_fleet_model(p, m)));
    }
    let evidence = ModelEvidence { source, requested, requested_source, observed, comparison };
    Ok(CanonicalEvidence { trailers: out, model, evidence })
}

fn authored_model(repo: &Repo, message: &[u8]) -> Result<Option<String>, String> {
    let o = repo.git_in(&["interpret-trailers", "--parse", "--no-divider"], Some(message));
    if !o.ok() {
        return Err("CalledProcessError".into());
    }
    let values: Vec<String> = o.out.split(|b| *b == b'\n').filter_map(|line| {
        let at = line.iter().position(|b| *b == b':')?;
        (String::from_utf8_lossy(&line[..at]).trim().eq_ignore_ascii_case("fleet-model")).then(|| String::from_utf8_lossy(&line[at + 1..]).trim().to_owned())
    }).collect();
    if values.len() != 1 || !values[0].is_ascii() {
        return Ok(None);
    }
    Ok(values[0].split_once('/').filter(|(p, m)| valid_name(p) && model_id(m)).map(|_| values[0].clone()))
}

pub(super) fn fleet_line(line: &[u8], reserved_only: bool) -> bool {
    let s = &line[line.iter().position(|b| *b != b' ' && *b != b'\t').unwrap_or(line.len())..];
    if s.len() < 6 || !s[..6].eq_ignore_ascii_case(b"fleet-") {
        return false;
    }
    let rest = &s[6..];
    let name_end = if reserved_only {
        let Some(n) = [
            "seat",
            "session",
            "model-requested-source",
            "model-requested",
            "model-observed",
            "model-comparison",
            "model-source",
            "model",
        ].iter().find(|w| rest.len() >= w.len() && rest[..w.len()].eq_ignore_ascii_case(w.as_bytes())).map(|w| w.len()) else { return false };
        n
    } else {
        rest.iter().position(|b| !(b.is_ascii_alphabetic() || *b == b'-')).unwrap_or(rest.len())
    };
    let tail = &rest[name_end..];
    let tail = &tail[tail.iter().position(|b| *b != b' ' && *b != b'\t').unwrap_or(tail.len())..];
    matches!(tail.first(), Some(b':' | b'='))
}

/// Strip `Fleet-*` trailer lines (reserved-only when `reserved_only`, or the whole `Fleet-*` family)
/// and their RFC 822 continuation lines from `raw`.
pub(crate) fn strip_fleet_trailers(raw: &[u8], reserved_only: bool) -> Vec<u8> {
    let (mut body, mut reserved) = (Vec::new(), false);
    for line in raw.split_inclusive(|b| *b == b'\n') {
        if fleet_line(line, reserved_only) {
            reserved = true;
        } else if reserved && matches!(line.first(), Some(b' ' | b'\t')) && !line.trim_ascii().is_empty() {
            continue;
        } else {
            reserved = false;
            body.extend_from_slice(line);
        }
    }
    body
}

// writes: the message file of a commit in a guarded repository; asked fleetd commit-guard install --apply
pub fn stamp_message(path: &Path, repo: &Repo, global: &Path, private: PrivateRepos, err: &mut dyn Write) -> Result<(), String> {
    let (enabled, why) = policy(repo, private)?;
    if let Some(why) = why {
        let _ = writeln!(err, "{TAG} no Fleet-* trailers: {why} (`git config fleet.provenance true` stamps here)");
    }
    let mut trailers = Vec::new();
    let mut own_model = None;
    let mut evidence = ModelEvidence::unknown();
    if enabled {
        match canonical_evidence(repo, global) {
            Ok(got) => {
                trailers = got.trailers;
                own_model = got.model;
                evidence = got.evidence;
            }
            Err(e) => {
                let _ = writeln!(err, "{TAG} omitted: {e}");
            }
        }
    }
    let original = std::fs::read(path).map_err(|_| "commit message or Git policy could not be read or rewritten".to_owned())?;
    let has = |t: &[(String, String)], k: &str| t.iter().any(|(key, _)| key == k);
    if has(&trailers, "Fleet-Seat") && !has(&trailers, "Fleet-Model") {
        match authored_model(repo, &original) {
            Ok(Some(m)) if own_model.as_deref().is_none_or(|own| m == own || m.split_once('/').map(|x| x.1) == Some(own)) => {
                trailers.push(("Fleet-Model".into(), m));
                evidence.source = ModelSource::AuthoredFallback;
            }
            Ok(_) => {}
            Err(kind) => {
                let _ = writeln!(err, "{TAG} authored model omitted: {kind}");
            }
        }
    }
    if has(&trailers, "Fleet-Seat") {
        trailers.push(("Fleet-Model-Source".into(), evidence.source.as_str().to_owned()));
        if let Some(req) = &evidence.requested {
            trailers.push(("Fleet-Model-Requested".into(), req.clone()));
        }
        if let Some(src) = evidence.requested_source {
            trailers.push(("Fleet-Model-Requested-Source".into(), src.as_str().to_owned()));
        }
        if let Some(obs) = &evidence.observed {
            trailers.push(("Fleet-Model-Observed".into(), obs.clone()));
        }
        trailers.push(("Fleet-Model-Comparison".into(), evidence.comparison.as_str().to_owned()));
    }
    let mut body = strip_fleet_trailers(&original, enabled);
    if !trailers.is_empty() {
        let mut args = vec!["interpret-trailers".to_owned(), "--no-divider".to_owned()];
        for (k, v) in &trailers {
            args.push("--trailer".into());
            args.push(format!("{k}: {v}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = repo.git_in(&args, Some(&body));
        if !o.ok() {
            return Err("commit message or Git policy could not be read or rewritten".into());
        }
        body = o.out;
    }
    if body != original {
        std::fs::write(path, &body).map_err(|_| "commit message or Git policy could not be read or rewritten".to_owned())?;
    }
    Ok(())
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// writes: fleet's own
pub fn record_optout(repo: &Repo, global: &Path, private: PrivateRepos, err: &mut dyn Write) -> Result<(), String> {
    if policy(repo, private)?.0 {
        return Ok(());
    }
    let tip = repo.git(&["rev-parse", "HEAD"]);
    let common = repo.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    if !tip.ok() || !common.ok() {
        return Err("rev-parse failed".into());
    }
    let (tip, common) = (tip.text().trim().to_lowercase(), PathBuf::from(common.text().trim()));
    if !is_sha40(&tip) || !common.is_absolute() {
        return Ok(());
    }
    let (trailers, evidence) = match canonical_evidence(repo, global) {
        Ok(got) => (got.trailers, got.evidence),
        Err(e) => {
            let _ = writeln!(err, "{TAG} opt-out post-commit identity UNKNOWN: {e}");
            (Vec::new(), ModelEvidence::unknown())
        }
    };
    let get = |k: &str| trailers.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    let (session, model, seat) = (session_of(repo), get("Fleet-Model"), get("Fleet-Seat"));
    use fleetd_infra::pyjson::PyJson;
    let list = |v: &Option<String>| PyJson::Array(v.iter().map(|s| PyJson::str(s)).collect());
    let fields = [("sha", PyJson::str(&tip)), ("session", PyJson::opt(session.as_deref())), ("sessions", list(&session)),
        ("model", PyJson::opt(model.as_deref())), ("models", list(&model)), ("seat", PyJson::opt(seat.as_deref()))];
    let ext_fields = [
        ("model_source", PyJson::str(evidence.source.as_str())),
        ("requested_model", PyJson::opt(evidence.requested.as_deref())),
        ("requested_model_source", PyJson::opt(evidence.requested_source.map(RequestedSource::as_str))),
        ("observed_model", PyJson::opt(evidence.observed.as_deref())),
        ("observed_model_source", PyJson::opt(evidence.observed.as_ref().map(|_| "session-transcript"))),
        ("model_comparison", PyJson::str(evidence.comparison.as_str())),
    ];
    let folder = common.join(RECORDS);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(format!("{tip}.json"));
    if std::fs::symlink_metadata(&path).is_ok() {
        match fleetd_infra::fs::read_no_follow(&path, 1 << 17, false).ok().and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok()) {
            Some(old) => {
                let matches = |pairs: &[(&str, PyJson)]| {
                    pairs.iter().all(|(k, v)| {
                        old.get(*k).cloned().unwrap_or(Value::Null)
                            == serde_json::from_str::<Value>(&fleetd_infra::pyjson::dumps_spaced(v)).unwrap_or(Value::Null)
                    })
                };
                let has_ext = ext_fields.iter().any(|(k, _)| old.get(*k).is_some());
                let same = matches(&fields) && (!has_ext || matches(&ext_fields));
                if !same {
                    let _ = writeln!(err, "{TAG} existing opt-out identity record differs; kept original file unchanged");
                }
            }
            None => {
                let _ = writeln!(err, "{TAG} existing opt-out identity unreadable; kept original file unchanged");
            }
        }
        return Ok(());
    }
    let mut doc = PyJson::Object(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
    doc.set("operator_fallback", PyJson::Bool(true));
    for (k, v) in ext_fields {
        doc.set(k, v);
    }
    use std::os::unix::fs::OpenOptionsExt;
    // fail-open-allow: an exclusive create (O_EXCL) of the opted-out record, never a read; a failure is said by the caller.
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map_err(|e| e.to_string())?;
    f.write_all(fleetd_infra::pyjson::dumps_spaced(&doc).as_bytes()).map_err(|e| e.to_string())
}

/// `fleetd commit-guard commit-message PATH` (commit-msg) and `fleetd commit-guard record-provenance` (post-commit).
pub fn main(word: &str, args: &[String], repo: &Repo, global: &Path, err: &mut dyn Write) -> i32 {
    let private = private_repos_of(global, repo);
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: cannot read Git worktree for provenance policy");
        return if word == "record-provenance" { 0 } else { 2 };
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    if word == "record-provenance" {
        if !args.is_empty() {
            return 2;
        }
        if let Err(e) = record_optout(&repo, global, &private, err) {
            let _ = writeln!(err, "{TAG} opted-out post-commit record UNKNOWN: {e}");
        }
        return 0; // post-commit can never unmake the commit by refusing its hook
    }
    if args.len() != 1 {
        return 2;
    }
    match stamp_message(Path::new(&args[0]), &repo, global, &private, err) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: {e}");
            2
        }
    }
}
