//! `fab release nightly`: Gen5 Duty 7 port of gen3 `fabd/releaserun.py`, `fabd/releaseread.py`,
//! `fabd/releasepublic.py`, and `fabd/releaseverb.py`.

use crate::argv::NightlyOptions;
use crate::{door, validate_sha, CommandOutput, ExitCode, ReleaseError, ReleaseSettings};
use fleetd_infra::child::{capped, QUIET_GIT};
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, HeldDirectory, LockGuard, ReplaceOptions};
use fleetd_infra::regex::Regex;
use fleetd_infra::time::{civil_from_days, days_from_civil, parse_date, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const STATE_SUBDIR: &str = ".state/release-nightly";
const HISTORY_NAME: &str = "verdicts.jsonl";
const HISTORY_VERSION: i64 = 3;
const EVIDENCE_CONTRACT: &str = "fleet-gen3-nightly-v1";
const VERDICT_EVENT: &str = "release-nightly-verdict";
const GREEN: &str = "GREEN";
const RED: &str = "RED";
const UNKNOWN: &str = "UNKNOWN";
const MISSING: &str = "MISSING";
const TIMER: &str = "timer";
const MANUAL: &str = "manual";
const SOURCE_ENV: &str = "FAB_RELEASE_NIGHTLY_SOURCE";
const HOST_ENV: &str = "FAB_RELEASE_NIGHTLY_HOST";
const TARGETS_KEY: &str = "releasenightly.targets";
const NEEDED_KEY: &str = "releasenightly.nightly_needed";
const NATIVE_MARK: &str = "routes.json";
const GEN1_MARKS: [&str; 2] = ["fab/__init__.py", "scripts/release/release.py"];
const BUILD_OUT: &str = ".nightly-fronts";
const WALLS_NAME: &str = "release-build-walls.json";
const WALLS_KEPT: usize = 20;
const TIMER_AT: &str = "02:30:00";
const DUE_GRACE_H: i64 = 3;
const TRUNK_FETCH_WALL_S: u64 = 600;
const BUILD_TIMEOUT_S: u64 = 3600;
const MINT_TIMEOUT_S: u64 = 3600;
const CENSUS_TIMEOUT_S: u64 = 900;
const PUBLIC_TIMEOUT_S: u64 = 900;
const MAX_INPUT_BYTES: usize = 1024 * 1024;
const STEP_REASON_CHARS: usize = 300;
const ROW_REASON_CHARS: usize = 500;
const STEPS: [&str; 8] = ["source", "trunk", "keeper", "build", "public", "mint", "census", "cleanup"];
const PROMOTION: [&str; 4] = ["keeper", "build", "mint", "census"];
const PRIVATE_FILES: [&str; 2] = ["local-names.json", "private-needles.txt"];
const HISTORY_FIELDS: [&str; 18] = [
    "v", "contract", "event", "id", "at", "started", "night", "source", "verdict",
    "step", "reason", "trunk", "candidate", "host", "wall_s", "log", "target", "steps",
];

fn env_var(k: &str) -> Option<String> { std::env::var(k).ok().filter(|v| !v.is_empty()) }
fn is_sha40(s: &str) -> bool { validate_sha(s, 40).is_ok() }
fn realpath(p: &Path) -> PathBuf { fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }
fn short12(s: &str) -> &str { &s[..s.chars().take(12).map(char::len_utf8).sum()] }
fn clip(s: &str, max: usize) -> String { s.chars().take(max).collect() }
fn night_of(epoch: i64) -> String { let (y, m, d) = Zone::local().date_at(epoch); format!("{y:04}-{m:02}-{d:02}") }
fn utc_stamp(epoch: i64) -> String { UtcTimestamp::from_unix_parts(epoch, 0).map(UtcTimestamp::format_utc_seconds).unwrap_or_else(|| "1970-01-01T00:00:00Z".into()) }

fn fab_home() -> Option<PathBuf> {
    env_var("FAB_HOME").or_else(|| env_var("FLEET_HOME")).or_else(|| env_var("MELD_HOME")).map(PathBuf::from)
        .or_else(|| env_var("HOME").map(|h| PathBuf::from(h).join(".fab")))
}

fn fab_global(settings: &ReleaseSettings) -> PathBuf {
    fab_home().map(|h| h.join("_global")).or_else(|| settings.global_root.clone()).unwrap_or_else(|| settings.estate_root.clone())
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" { return env_var("HOME").map_or_else(|| PathBuf::from(raw), PathBuf::from); }
    if let Some(rest) = raw.strip_prefix("~/") { if let Some(h) = env_var("HOME") { return PathBuf::from(h).join(rest); } }
    PathBuf::from(raw)
}

fn config_env_path() -> PathBuf {
    env_var("XDG_CONFIG_HOME").map(PathBuf::from)
        .or_else(|| env_var("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config")).join("fab/release-nightly.env")
}

fn valid_atom(s: &str, lower_only: bool) -> bool {
    let b = s.as_bytes();
    (1..=63).contains(&b.len())
        && (if lower_only { b[0].is_ascii_lowercase() || b[0].is_ascii_digit() } else { b[0].is_ascii_alphanumeric() })
        && b.iter().all(|c| (if lower_only { c.is_ascii_lowercase() || c.is_ascii_digit() } else { c.is_ascii_alphanumeric() }) || matches!(c, b'.' | b'_' | b'-'))
}

fn configured_host() -> Option<String> {
    let mut host = env_var(HOST_ENV).map(|s| s.trim().to_owned()).unwrap_or_default();
    if host.is_empty() {
        // fail-open-allow: gen3 releaseread.py configured_host returns None when release-nightly.env is absent or unreadable
        if let Ok(bytes) = read_regular(&config_env_path()) {
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Some((HOST_ENV, v)) = line.trim().split_once('=') { host = v.trim().to_owned(); }
            }
        }
    }
    valid_atom(&host, false).then_some(host)
}

#[derive(Clone, Debug)]
struct FabConf(Map<String, Value>);

impl FabConf {
    fn load(settings: &ReleaseSettings) -> Result<Self, String> {
        let path = if !settings.door.fab_settings_path.trim().is_empty() { expand_tilde(&settings.door.fab_settings_path) } else { fab_global(settings).join("settings.json") };
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self(Map::new())),
            Err(e) => return Err(format!("fab settings {} do not read: {e}", path.display())),
        };
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("fab settings {} are not valid JSON: {e}", path.display()))?;
        doc.as_object().cloned().map(Self).ok_or_else(|| format!("fab settings {} is not a JSON object", path.display()))
    }
    fn text(&self, key: &str, default: &str) -> String { self.0.get(key).and_then(Value::as_str).unwrap_or(default).to_owned() }
    fn int_val(&self, key: &str, default: i64) -> Result<i64, String> {
        match self.0.get(key) {
            None => Ok(default),
            Some(v) if !v.is_boolean() => v.as_i64().ok_or_else(|| format!("{key} is not an integer")),
            Some(_) => Err(format!("{key} is not an integer")),
        }
    }
    fn float_val(&self, key: &str, default: f64) -> Result<f64, String> {
        match self.0.get(key) {
            None => Ok(default),
            Some(v) if !v.is_boolean() => v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| format!("{key} is not a number")),
            Some(_) => Err(format!("{key} is not a number")),
        }
    }
    fn words(&self, key: &str, default: &[&str]) -> Result<Vec<String>, String> {
        match self.0.get(key) {
            None => Ok(default.iter().map(|s| (*s).to_owned()).collect()),
            Some(v) => v.as_array().and_then(|a| a.iter().map(|x| x.as_str().map(str::to_owned)).collect()).ok_or_else(|| format!("{key} is not a list of strings")),
        }
    }
    fn needed(&self) -> (usize, Option<String>) {
        match self.0.get(NEEDED_KEY) {
            None => (1, None),
            Some(v) if !v.is_boolean() && v.as_i64().is_some_and(|n| n >= 1) => (v.as_i64().unwrap_or(1) as usize, None),
            Some(other) => (1, Some(format!("{NEEDED_KEY} read {other}, which is not a positive whole number, so the shipped default 1 stands"))),
        }
    }
}

fn git_cmd(dir: &Path, args: &[&str], timeout_s: u64, extra_env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(QUIET_GIT).args(args).env("GIT_TERMINAL_PROMPT", "0");
    for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_COMMON_DIR", "GIT_NAMESPACE"] {
        cmd.env_remove(k);
    }
    for (k, v) in extra_env { cmd.env(k, v); }
    match capped(&mut cmd, None, Duration::from_secs(timeout_s.max(1)), 4 << 20) {
        Ok(g) if g.finished() => (g.code(), g.out_text(), g.err_text()),
        Ok(_) => (None, String::new(), format!("git {} timed out after {timeout_s}s", args.first().copied().unwrap_or(""))),
        Err(e) => (None, String::new(), e.to_string()),
    }
}

fn repo_state_dir(fab: &Path, root: &Path) -> PathBuf {
    let base = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ident = fleetd_infra::routeread::project_identity(root);
    let keyed = fab.join(format!("{base}-{}", &sha256_hex(ident.as_bytes())[..8]));
    let legacy = fab.join(&base);
    if keyed.is_dir() || !legacy.is_dir() { return keyed; }
    match read_regular(&legacy.join(".repo-id")) {
        Err(e) if e.kind() == ErrorKind::NotFound => legacy,
        Ok(b) if String::from_utf8_lossy(&b).trim() == ident => legacy,
        _ => keyed,
    }
}

fn live_release_dir(estate: &Path, d: &door::DoorSettings) -> Option<PathBuf> {
    let releases = realpath(&estate.join(&d.releases_dir));
    [&d.front_link, &d.current_link].into_iter().find_map(|link| {
        fs::canonicalize(estate.join(link)).ok().filter(|r| r.is_dir() && r.parent() == Some(releases.as_path()))
    })
}

fn home_repo(estate: &Path, d: &door::DoorSettings) -> Option<PathBuf> {
    let manifest = live_release_dir(estate, d)?.join(&d.manifest_filename);
    // fail-open-allow: gen3 releaseread.py home_repo falls back to tree/cwd when manifest is absent or unreadable
    let doc: Value = serde_json::from_slice(&read_regular(&manifest).ok()?).ok()?;
    doc.get("home_repo").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
}

fn script_tree(estate: &Path, d: &door::DoorSettings, root: &Path, rel: &str) -> PathBuf {
    live_release_dir(estate, d).filter(|l| l.join(rel).is_file()).unwrap_or_else(|| root.to_path_buf())
}

fn selected_path(repo_opt: Option<&str>, conf: &FabConf, settings: &ReleaseSettings) -> PathBuf {
    let raw = repo_opt.map(str::to_owned).unwrap_or_else(|| {
        let s = conf.text("releasenightly.repo", "");
        if !s.is_empty() { s } else if let Some(h) = home_repo(&settings.estate_root, &settings.door) { h.to_string_lossy().into_owned() }
        else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).to_string_lossy().into_owned() }
    });
    expand_tilde(&raw)
}

fn release_repo(repo_opt: Option<&str>, conf: &FabConf, settings: &ReleaseSettings) -> PathBuf {
    let path = realpath(&selected_path(repo_opt, conf, settings));
    let (rc, out, _) = git_cmd(&path, &["rev-parse", "--show-toplevel"], 30, &[]);
    if rc == Some(0) && !out.trim().is_empty() { PathBuf::from(out.trim()) } else { path }
}

fn history_path(settings: &ReleaseSettings, root: &Path) -> PathBuf {
    fab_global(settings).join(STATE_SUBDIR).join(sha256_hex(fleetd_infra::routeread::project_identity(root).as_bytes())).join(HISTORY_NAME)
}

fn is_forge_name(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().all(|c| c == '.')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_github_repo(url: &str) -> Option<(String, String)> {
    let (host, raw_path) = if let Some(rest) = ["https://", "http://", "ssh://", "git://"].iter().find_map(|p| url.strip_prefix(p)) {
        let (ah, path) = rest.split_once('/')?;
        let hp = ah.rsplit_once('@').map_or(ah, |(_, h)| h);
        (hp.split_once(':').map_or(hp, |(h, _)| h), path)
    } else if !url.starts_with('-') {
        let (left, path) = url.split_once(':')?;
        if path.starts_with('/') || path.contains(char::is_whitespace) || left.contains('/') { return None; }
        (left.rsplit_once('@').map_or(left, |(_, h)| h), path)
    } else { return None };
    if host.is_empty() || host.contains(char::is_whitespace) || raw_path.contains(char::is_whitespace) { return None; }
    let t = raw_path.trim_end_matches('/');
    let mut parts = t.strip_suffix(".git").unwrap_or(t).split('/');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next());
    (c.is_none() && is_forge_name(a) && is_forge_name(b)).then(|| (host.to_owned(), format!("{a}/{b}")))
}

fn public_identity(public: &str, gh_repo: Option<&str>) -> Result<(String, String), String> {
    if public.is_empty() || public.starts_with('-') { return Err("--public must name a repository".into()); }
    if let Some(rest) = public.strip_prefix("https://").or_else(|| public.strip_prefix("http://")) {
        if rest.split('/').next().unwrap_or("").contains('@') { return Err("--public refuses credential-bearing URLs".into()); }
    }
    let (selected, inferred) = match parse_github_repo(public) {
        Some((host, slug)) if host.eq_ignore_ascii_case("github.com") => (format!("https://github.com/{slug}.git"), Some(slug)),
        _ => if let Some(rest) = public.strip_prefix("file://") {
            let path = rest.strip_prefix("localhost").unwrap_or(rest);
            if !path.starts_with('/') { return Err("--public file URL must name an absolute local path".into()); }
            (path.to_owned(), None)
        } else if public.contains("://") {
            let rest = public.strip_prefix("https://").ok_or("--public accepts credential-free HTTPS or an absolute local path")?;
            let auth = rest.split('/').next().unwrap_or("");
            if auth.is_empty() || auth.contains('@') || rest.contains('?') || rest.contains('#') {
                return Err("--public accepts credential-free HTTPS or an absolute local path".into());
            }
            (public.to_owned(), None)
        } else if Path::new(public).is_absolute() { (public.to_owned(), None) }
        else { return Err("--public must be an absolute local path or HTTPS URL".into()); },
    };
    let gh = gh_repo.filter(|s| !s.is_empty());
    let identity = gh.map(str::to_owned).or_else(|| inferred.clone()).unwrap_or_default();
    let mut parts = identity.split('/');
    if !matches!((parts.next(), parts.next(), parts.next()), (Some(a), Some(b), None) if is_forge_name(a) && is_forge_name(b)) {
        return Err("a local or non-GitHub --public needs --gh-repo OWNER/NAME".into());
    }
    if let (Some(inf), Some(explicit)) = (&inferred, gh) {
        if !inf.eq_ignore_ascii_case(explicit) { return Err("--gh-repo does not match --public's GitHub repository".into()); }
    }
    Ok((selected, identity))
}

fn qualify_trunk_ref(root: &Path, raw: &str) -> String {
    let s = raw.trim();
    if s.starts_with("refs/") { return s.to_owned(); }
    if !s.is_empty() {
        if let Some((first, _)) = s.split_once('/') {
            let (rc, remotes, _) = git_cmd(root, &["remote"], 15, &[]);
            if rc == Some(0) && remotes.lines().any(|r| r.trim() == first) { return format!("refs/remotes/{s}"); }
        }
        return format!("refs/heads/{s}");
    }
    if let (Some(0), sym, _) = git_cmd(root, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"], 15, &[]) {
        if !sym.trim().is_empty() { return sym.trim().to_owned(); }
    }
    if let (Some(0), remotes, _) = git_cmd(root, &["remote"], 15, &[]) {
        if remotes.lines().any(|r| r.trim() == "origin") { return "refs/remotes/origin/main".into(); }
    }
    if let (Some(0), head, _) = git_cmd(root, &["symbolic-ref", "--quiet", "HEAD"], 15, &[]) {
        if !head.trim().is_empty() { return head.trim().to_owned(); }
    }
    "refs/heads/main".into()
}

fn release_target(root: &Path, trunk: Option<&str>, public: Option<&str>, gh_repo: Option<&str>, conf: &FabConf) -> Result<Map<String, Value>, String> {
    let selected_ref = trunk.map(str::to_owned).unwrap_or_else(|| conf.text("releasenightly.trunk_ref", ""));
    let full = qualify_trunk_ref(root, &selected_ref);
    if !(full.starts_with("refs/heads/") || full.starts_with("refs/remotes/")) || git_cmd(root, &["check-ref-format", &full], 15, &[]).0 != Some(0) {
        return Err("release trunk must name a branch or remote-tracking ref, not a tag or revision expression".into());
    }
    let mut target = Map::from_iter([("repo".into(), json!(fleetd_infra::routeread::project_identity(root))), ("trunk_ref".into(), json!(full))]);
    let mut pub_url = public.map(str::to_owned).unwrap_or_else(|| conf.text("releasenightly.public_url", ""));
    let gh = gh_repo.map(str::to_owned).unwrap_or_else(|| conf.text("releasenightly.gh_repo", ""));
    if !gh.is_empty() && pub_url.is_empty() {
        let (rc, out, _) = git_cmd(root, &["remote", "get-url", "aspublic"], 15, &[]);
        if rc != Some(0) || out.trim().is_empty() { return Err("--gh-repo requires --public or an aspublic remote".into()); }
        pub_url = out.trim().to_owned();
    }
    if !pub_url.is_empty() {
        let (selected, identity) = public_identity(&pub_url, Some(&gh))?;
        target.insert("public".into(), json!(selected));
        target.insert("gh_repo".into(), json!(identity));
    }
    Ok(target)
}

#[derive(Clone, Debug, Default)]
struct TargetKwargs { repo: Option<String>, trunk: Option<String>, public: Option<String>, gh_repo: Option<String>, hub_dir: Option<String>, host_dir: Option<String> }

#[derive(Clone, Debug)]
struct TargetSpec { name: Option<String>, label: Option<String>, kwargs: TargetKwargs, problem: Option<String>, setting: Option<String>, check_repo: bool, is_catalog: bool }

fn row_problem(row: &Value, seen: &BTreeSet<String>, inherited_after: usize) -> Option<String> {
    let obj = row.as_object().filter(|o| o.values().all(Value::is_string));
    let Some(obj) = obj else { return Some("it is not a JSON object of text fields".into()); };
    const KNOWN_F: [&str; 7] = ["name", "hub_dir", "private_dir", "repo", "trunk_ref", "public_url", "gh_repo"];
    let mut extra: Vec<&str> = obj.keys().map(String::as_str).filter(|k| !KNOWN_F.contains(k)).collect();
    if !extra.is_empty() { extra.sort(); return Some(format!("it carries unknown field(s) {} (known: {})", extra.join(", "), KNOWN_F.join(", "))); }
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_atom(name, true) { return Some("its name is missing or not a plain lowercase name".into()); }
    if seen.contains(name) { return Some("its name repeats an earlier row's".into()); }
    let bad: Vec<&str> = ["repo", "hub_dir", "private_dir"].into_iter()
        .filter(|f| obj.get(*f).and_then(Value::as_str).is_some_and(|v| !v.starts_with('/') && !v.starts_with("~/"))).collect();
    if !bad.is_empty() { return Some(format!("{} must be an absolute or ~/ path", bad.join(" and "))); }
    if !obj.contains_key("repo") && inherited_after > 1 { return Some("only one row may name no repo (the inherited target)".into()); }
    None
}

fn repo_problem(spec: &TargetSpec, conf: &FabConf, settings: &ReleaseSettings) -> Option<String> {
    if !spec.check_repo { return None; }
    let path = selected_path(spec.kwargs.repo.as_deref(), conf, settings);
    if path.is_dir() && fs::read_dir(&path).is_ok() { return None; }
    let st = if path.exists() { "unreadable" } else { "missing" };
    Some(format!("the repository {} is {st}, so this target cannot run; fix {}", path.display(), spec.setting.as_deref().unwrap_or("releasenightly.repo")))
}

fn refuse_shared_evidence(specs: &mut [TargetSpec], conf: &FabConf, settings: &ReleaseSettings) {
    let mut claims: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, s) in specs.iter().enumerate() {
        if s.problem.is_some() || repo_problem(s, conf, settings).is_some() { continue; }
        let root = release_repo(s.kwargs.repo.as_deref(), conf, settings);
        if let Ok(t) = release_target(&root, s.kwargs.trunk.as_deref(), s.kwargs.public.as_deref(), s.kwargs.gh_repo.as_deref(), conf) {
            claims.entry(serde_json::to_string(&Value::Object(t)).unwrap_or_default()).or_default().push(idx);
        }
    }
    for (key, group) in claims.into_iter().filter(|(_, g)| g.len() > 1) {
        let names: Vec<String> = group.iter().map(|&i| specs[i].name.clone().unwrap_or_default()).collect();
        for &idx in &group {
            let mine = specs[idx].name.clone().unwrap_or_default();
            let others: Vec<String> = names.iter().filter(|n| **n != mine).map(|n| format!("'{n}'")).collect();
            specs[idx].problem = Some(format!(
                "row '{mine}' resolves to the same release target as row {} ({key}), so their evidence and streaks would be one; give each row of {TARGETS_KEY} its own repo or trunk_ref",
                others.join(", ")
            ));
        }
    }
}

fn select_targets(opts: &NightlyOptions, conf: &FabConf, settings: &ReleaseSettings) -> Result<Vec<TargetSpec>, String> {
    if opts.target.is_none() && (opts.repo.is_some() || opts.trunk.is_some() || opts.public_url.is_some() || opts.gh_repo.is_some()) {
        return Ok(vec![TargetSpec {
            name: None, label: None, problem: None, setting: None, check_repo: false, is_catalog: false,
            kwargs: TargetKwargs { repo: opts.repo.clone(), trunk: opts.trunk.clone(), public: opts.public_url.clone(), gh_repo: opts.gh_repo.clone(), hub_dir: opts.hub_dir.clone(), host_dir: None },
        }]);
    }
    let raw = conf.text(TARGETS_KEY, r#"[{"name":"default"}]"#);
    let rows = match serde_json::from_str::<Value>(&raw).map_err(|e| format!("{TARGETS_KEY} is not JSON ({e})"))
        .and_then(|v| match v { Value::Array(a) if !a.is_empty() => Ok(a), _ => Err(format!("{TARGETS_KEY} is not a non-empty JSON list of rows")) })
    {
        Ok(r) => r,
        Err(why) => return Ok(vec![TargetSpec {
            name: Some(TARGETS_KEY.into()), label: None, kwargs: TargetKwargs::default(), setting: Some(TARGETS_KEY.into()), check_repo: false, is_catalog: true,
            problem: Some(format!("{why}, so no target can be told; fix it with `fab settings set {TARGETS_KEY} '<JSON list of rows>' --because '<why>'` or `fab settings revert {TARGETS_KEY}`")),
        }]),
    };
    let (mut specs, mut seen, mut inherited) = (Vec::new(), BTreeSet::new(), 0usize);
    for (i, row) in rows.iter().enumerate() {
        let own = row.as_object().is_none_or(|o| o.contains_key("repo"));
        let prob = row_problem(row, &seen, inherited + usize::from(!own));
        if !own && prob.is_none() { inherited += 1; }
        let name = row.as_object().and_then(|o| o.get("name")).and_then(Value::as_str)
            .filter(|s| valid_atom(s, true) && !seen.contains(*s)).map(str::to_owned).unwrap_or_else(|| format!("row {}", i + 1));
        seen.insert(name.clone());
        let kwargs = if prob.is_some() { TargetKwargs::default() } else {
            let o = row.as_object().expect("checked");
            let get = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_owned).or_else(|| own.then(String::new));
            TargetKwargs {
                repo: get("repo"), trunk: get("trunk_ref"), public: get("public_url"), gh_repo: get("gh_repo"),
                hub_dir: o.get("hub_dir").and_then(Value::as_str).map(str::to_owned),
                host_dir: o.get("private_dir").and_then(Value::as_str).map(|s| expand_tilde(s).to_string_lossy().into_owned()),
            }
        };
        let setting = if own { format!("the repo field of row '{name}' of {TARGETS_KEY}") } else { "releasenightly.repo".into() };
        specs.push(TargetSpec {
            problem: prob.map(|p| format!("row {} ({name}) of {TARGETS_KEY}: {p}; fix that row", i + 1)),
            name: Some(name), label: None, kwargs, setting: Some(setting), check_repo: true, is_catalog: false,
        });
    }
    let multi = specs.len() > 1;
    for s in &mut specs {
        if multi { s.label = s.name.clone(); }
        if opts.target.is_some() && s.name == opts.target {
            if let Some(v) = &opts.repo { s.kwargs.repo = Some(v.clone()); }
            if let Some(v) = &opts.trunk { s.kwargs.trunk = Some(v.clone()); }
            if let Some(v) = &opts.public_url { s.kwargs.public = Some(v.clone()); }
            if let Some(v) = &opts.gh_repo { s.kwargs.gh_repo = Some(v.clone()); }
        }
    }
    refuse_shared_evidence(&mut specs, conf, settings);
    if let Some(want) = &opts.target {
        if !specs.first().is_some_and(|s| s.is_catalog) {
            let names: Vec<String> = specs.iter().filter_map(|s| s.name.clone()).collect();
            specs.retain(|s| s.name.as_deref() == Some(want.as_str()));
            if specs.is_empty() { return Err(format!("no target '{want}' in {TARGETS_KEY}; its targets: {}", names.join(", "))); }
        }
    }
    if let Some(hd) = &opts.hub_dir { for s in &mut specs { s.kwargs.hub_dir = Some(hd.clone()); } }
    Ok(specs)
}

fn head_prefix(spec: &TargetSpec) -> String {
    spec.label.as_deref().map_or_else(|| "fab release nightly: ".into(), |l| format!("fab release nightly [{l}]: "))
}

fn ts_opt(v: Option<&Value>) -> Option<f64> { v.filter(|x| !x.is_boolean()).and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0) }

fn unique_names(v: Option<&Value>) -> Option<Vec<&str>> {
    let arr = v?.as_array()?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().filter(|s| !s.is_empty())?;
        if !seen.insert(s) { return None; }
        out.push(s);
    }
    Some(out)
}

fn incremental_valid(proof: &Value) -> bool {
    let Some(p) = proof.as_object() else { return false };
    let (Some(prior), Some(rerun), Some(cleared), Some(recovered), Some(lands)) = (
        p.get("prior").and_then(Value::as_object), p.get("rerun").and_then(Value::as_object),
        p.get("cleared").and_then(Value::as_object), p.get("recovered").and_then(Value::as_object),
        p.get("lands").and_then(Value::as_array).filter(|l| !l.is_empty()),
    ) else { return false };
    let (Some(prior_red), Some(rerun_mods), Some(cleared_mods), Some(cleared_red), Some(rec_mods), Some(rec_lands)) = (
        unique_names(prior.get("red")), unique_names(rerun.get("modules")).filter(|v| !v.is_empty()),
        unique_names(cleared.get("modules")), unique_names(cleared.get("red")),
        unique_names(recovered.get("modules")), unique_names(recovered.get("lands")),
    ) else { return false };
    if prior.get("sha").and_then(Value::as_str).is_none_or(|s| !is_sha40(s)) || ts_opt(prior.get("at")).is_none()
        || ts_opt(rerun.get("at")).is_none() || rerun.get("log").and_then(Value::as_str).is_none_or(str::is_empty) { return false; }
    fn to_set<'a>(v: &[&'a str]) -> BTreeSet<&'a str> { v.iter().copied().collect() }
    let union: BTreeSet<&str> = cleared_mods.iter().chain(rec_mods.iter()).copied().collect();
    if to_set(&prior_red) != to_set(&cleared_red) || to_set(&rerun_mods) != union { return false; }
    let (mut tips, mut rec_tips, mut rec_found) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for row in lands {
        let Some(r) = row.as_object() else { return false };
        let Some(sha) = r.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s)) else { return false };
        if !tips.insert(sha) || !matches!(r.get("said").and_then(Value::as_str), Some("PASS" | "NO NEW RED")) { return false; }
        match r.get("selection").and_then(Value::as_str) {
            Some("own") => {}
            Some("recovered") => {
                let Some(rm) = unique_names(r.get("recovered")) else { return false };
                rec_tips.insert(sha);
                rec_found.extend(rm);
            }
            _ => return false,
        }
    }
    to_set(&rec_lands) == rec_tips && to_set(&rec_mods) == rec_found
}

fn pressured_reds(d: &Map<String, Value>) -> usize {
    let confirmed = d.get("confirm_nodes").and_then(Value::as_object).filter(|m| !m.is_empty());
    let raw = d.get("module_nodes").and_then(Value::as_object);
    let titled = confirmed.or(raw);
    let mut mods: BTreeSet<&str> = BTreeSet::new();
    for m in [titled, raw].into_iter().flatten() { mods.extend(m.keys().map(String::as_str)); }
    let empty = Map::new();
    let load = d.get("node_load").and_then(Value::as_object).unwrap_or(&empty);
    let speed = |r: &Value| r.as_object()?.get("speed").filter(|v| !v.is_boolean()).and_then(Value::as_f64);
    d.get("red").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|&test| {
        let module = mods.iter().copied().filter(|m| test == *m || test.starts_with(&format!("{m}."))).max_by_key(|m| m.len());
        let host = module.and_then(|m| titled.and_then(|t| t.get(m))).and_then(Value::as_str);
        let raw_other = module.and_then(|m| raw.and_then(|r| r.get(m))).and_then(Value::as_str).filter(|f| Some(*f) != host);
        let slow = host.and_then(|h| load.get(h)).and_then(speed).is_some_and(|mine| {
            load.iter().filter(|(h, _)| Some(h.as_str()) != raw_other).filter_map(|(_, r)| speed(r)).reduce(f64::max).is_some_and(|b| mine < 0.7 * b)
        });
        let quiet = host.and_then(|h| load.get(h)).and_then(Value::as_object).and_then(|r| r.get("quiet_cores")).filter(|v| !v.is_boolean()).and_then(Value::as_f64);
        slow || quiet.is_some_and(|q| q <= 0.0)
    }).count()
}

struct KeeperView { tip: String, colour: &'static str, provenance: &'static str, modules: i64, why: Option<String> }

fn mainstate_view(d: &Map<String, Value>) -> KeeperView {
    let provenance = if d.get("incremental").is_some_and(|v| !v.is_null() && v != &json!(false)) { "incremental" }
        else if d.get("whole").and_then(Value::as_bool) == Some(true) { "whole" } else { "focused" };
    let tip = d.get("sha").and_then(Value::as_str).unwrap_or("?").to_owned();
    let modules = d.get("modules").and_then(Value::as_i64).unwrap_or(0);
    let unk = |why: &str| KeeperView { tip: tip.clone(), colour: UNKNOWN, provenance, modules, why: Some(why.to_owned()) };
    let Some(sha) = d.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s)) else { return unk("incomplete keeper publication"); };
    if d.get("tree").and_then(Value::as_str).is_none_or(|s| !is_sha40(s))
        || d.get("by").and_then(Value::as_str).is_none_or(str::is_empty)
        || ts_opt(d.get("at")).is_none() || ts_opt(d.get("published_at")).is_none()
        || d.get("whole").and_then(Value::as_bool).is_none() || d.get("suite").and_then(Value::as_bool).is_none()
        || d.get("green").and_then(Value::as_bool).is_none() || modules <= 0 { return unk("incomplete keeper publication"); }
    let (Some(red), Some(unread), Some(_new)) = (unique_names(d.get("red")), unique_names(d.get("unread")), unique_names(d.get("new"))) else {
        return unk("incomplete keeper publication");
    };
    let Some(order) = d.get("main_order").and_then(Value::as_object) else { return unk("incomplete keeper publication"); };
    let Some(frontier) = unique_names(order.get("frontier")) else { return unk("incomplete keeper publication"); };
    if order.get("version").and_then(Value::as_i64) != Some(1) || frontier.is_empty() || !frontier.iter().all(|s| is_sha40(s)) || !frontier.contains(&sha) {
        return unk("incomplete keeper publication");
    }
    if let Some(w) = order.get("why") { return unk(w.as_str().filter(|s| !s.is_empty()).unwrap_or("incomplete keeper publication")); }
    if frontier.len() != 1 { return unk("unrelated judged ancestry"); }
    let suspect = pressured_reds(d);
    if !unread.is_empty() || suspect > 0 {
        let mut p = Vec::new();
        if !unread.is_empty() { p.push(format!("{} module(s) unread", unread.len())); }
        if suspect > 0 { p.push(format!("{suspect} red(s) confirmed only under load")); }
        return unk(&p.join("; "));
    }
    let inc = d.get("incremental").filter(|v| !v.is_null());
    if inc.is_some_and(|p| !incremental_valid(p)) { return unk("incomplete incremental provenance"); }
    let row_at = ts_opt(d.get("published_at")).unwrap_or(0.0);
    if let Some(run) = d.get("red_run").filter(|r| !r.is_null()) {
        if !(run.is_object() && ts_opt(run.get("at")).is_some_and(|a| a <= row_at) && run.get("tip").and_then(Value::as_str).is_some_and(is_sha40)) {
            return unk("invalid red-run publication clock");
        }
    }
    let (whole, suite, green) = (d["whole"] == json!(true), d["suite"] == json!(true), d["green"] == json!(true));
    if green && (!red.is_empty() || !whole || !suite) { return unk("inconsistent whole-suite green provenance"); }
    if !red.is_empty() { KeeperView { tip, colour: RED, provenance, modules, why: None } }
    else if whole && suite && green {
        if inc.is_some() { KeeperView { tip, colour: "PROVISIONAL", provenance, modules, why: Some("incremental: no whole-suite run on this tip yet".into()) } }
        else { KeeperView { tip, colour: GREEN, provenance, modules, why: None } }
    } else { unk("not a whole-suite green publication") }
}

type JsonObj = Map<String, Value>;

fn load_keeper(root: &Path) -> Result<(JsonObj, Vec<JsonObj>), String> {
    let fab = fab_home().ok_or("no fab home")?;
    let path = repo_state_dir(&fab, root).join(".state/trunk-keeper.json");
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Map::new(), Vec::new())),
        Err(e) => return Err(format!("{} does not read: {e}", path.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
    let obj = doc.as_object().ok_or("keeper state is not a JSON object")?;
    let judged = match obj.get("judged") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err("the keeper's judged record is not an object".into()),
    };
    let history = match obj.get("whole_green") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.iter().filter_map(|v| v.as_object().cloned()).filter(|m| m.get("incremental").is_none_or(Value::is_null)).collect(),
        _ => return Err("the keeper's whole_green record is not a list".into()),
    };
    Ok((judged, history))
}

fn newest_whole_green(root: &Path, judged: &Map<String, Value>, history: &[Map<String, Value>], tip: &str) -> Result<Map<String, Value>, String> {
    let (mut seen, mut cands) = (BTreeSet::new(), Vec::new());
    for row in (!judged.is_empty()).then_some(judged).into_iter().chain(history.iter()) {
        if mainstate_view(row).colour != GREEN { continue; }
        let Some(sha) = row.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s)) else { continue };
        if !seen.insert(sha.to_owned()) { continue; }
        if sha != tip && git_cmd(root, &["merge-base", "--is-ancestor", sha, tip], 30, &[]).0 != Some(0) { continue; }
        cands.push(row.clone());
    }
    if cands.is_empty() { return Err(format!("the keeper records no whole-suite GREEN on trunk {}'s line", short12(tip))); }
    if cands.len() == 1 { return Ok(cands.remove(0)); }
    let mut args = vec!["merge-base", "--independent"];
    args.extend(cands.iter().filter_map(|r| r.get("sha").and_then(Value::as_str)));
    let (rc, out, err) = git_cmd(root, &args, 30, &[]);
    let maximal: BTreeSet<&str> = if rc == Some(0) { out.split_whitespace().collect() } else { BTreeSet::new() };
    let mut top: Vec<_> = cands.into_iter().filter(|r| r.get("sha").and_then(Value::as_str).is_some_and(|s| maximal.contains(s))).collect();
    if top.len() != 1 {
        let mut shorts: Vec<String> = maximal.iter().map(|s| short12(s).to_owned()).collect();
        shorts.sort();
        let detail = if !shorts.is_empty() { shorts.join(", ") } else if err.trim().is_empty() { "merge-base unread".into() } else { clip(err.trim(), 120) };
        return Err(format!("the keeper's whole-suite greens are not one line ({detail}), so none is provably the newest"));
    }
    Ok(top.remove(0))
}

fn keeper_step(root: &Path, tip: &str, judged: &Map<String, Value>, history: &[Map<String, Value>]) -> (&'static str, String, Option<String>) {
    let fact = mainstate_view(judged);
    if fact.why.as_deref() == Some("incomplete keeper publication") { return (UNKNOWN, "incomplete keeper publication".into(), None); }
    if fact.colour != RED && (fact.provenance == "incremental" || fact.colour != GREEN) {
        return match newest_whole_green(root, judged, history, tip) {
            Err(why) if fact.provenance == "incremental" => (UNKNOWN, format!("the trunk keeper's verdict on {} is incremental: it re-ran only the reds and the lands' selections, never the whole suite, so the night cannot mint from it, and {why}", short12(&fact.tip)), None),
            Err(why) => (UNKNOWN, format!("the trunk keeper's last verdict answers no whole-suite question on {} ({}) and {why}", short12(tip), fact.why.as_deref().unwrap_or(fact.colour)), None),
            Ok(entry) => {
                let g = mainstate_view(&entry);
                let tail = if fact.provenance == "incremental" { format!(" (its last verdict, on {}, is incremental)", short12(&fact.tip)) }
                    else { format!(" (its last verdict reads {}: {})", fact.colour, fact.why.as_deref().unwrap_or("no whole-suite answer")) };
                (GREEN, format!("the trunk keeper's whole suite is GREEN at {} ({} modules); main's head {} is not judged whole-suite{tail}", short12(&g.tip), g.modules, short12(tip)), entry.get("sha").and_then(Value::as_str).map(str::to_owned))
            }
        };
    }
    if fact.tip != tip && git_cmd(root, &["merge-base", "--is-ancestor", &fact.tip, tip], 30, &[]).0 != Some(0) {
        return (UNKNOWN, format!("the trunk keeper last judged {}, which is not on trunk {}'s line, and has not judged the tip", short12(&fact.tip), short12(tip)), None);
    }
    let mut reason = fact.why.unwrap_or_else(|| format!("the trunk keeper's whole suite is {} at {} ({} modules)", fact.colour, short12(&fact.tip), fact.modules));
    if fact.colour == RED {
        let reds: Vec<&str> = judged.get("red").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).take(5).collect();
        reason.push_str("; confirmed red: ");
        reason.push_str(&reds.join(", "));
    }
    if fact.tip != tip { reason.push_str(&format!("; trunk tip {} not judged yet", short12(tip))); }
    (fact.colour, reason, Some(fact.tip))
}

fn append_log(log: &Path, text: &str) {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    if let Ok(mut fh) = open_no_follow(log, &mut opts, false) { let _ = fh.write_all(text.as_bytes()); }
}

fn log_slice_from(log: &Path, since: usize) -> String {
    // fail-open-allow: gen3 releaserun.py _read_from/_tail returns empty string when night log cannot be read
    let Ok(bytes) = read_regular(log) else { return String::new() };
    String::from_utf8_lossy(&bytes[since.min(bytes.len())..]).into_owned()
}

fn log_tail(log: &Path, since: usize) -> String {
    log_slice_from(log, since).lines().rev().find(|l| !l.trim().is_empty()).map(|l| clip(l, 200)).unwrap_or_default()
}

fn run_logged(argv: &[String], log: &Path, cwd: &Path, timeout_s: u64, env_set: &[(&str, &str)], env_remove: &[&str]) -> Option<i32> {
    let (prog, rest) = argv.split_first()?;
    append_log(log, &format!("\n$ {}\n", argv.join(" ")));
    let mut cmd = Command::new(prog);
    cmd.args(rest).current_dir(cwd);
    for k in env_remove { cmd.env_remove(k); }
    for (k, v) in env_set { cmd.env(k, v); }
    match capped(&mut cmd, None, Duration::from_secs(timeout_s.max(1)), 32 << 20) {
        Ok(got) if got.finished() => {
            if !got.out.is_empty() { append_log(log, &String::from_utf8_lossy(&got.out)); }
            if !got.err.is_empty() { append_log(log, &String::from_utf8_lossy(&got.err)); }
            got.code()
        }
        Ok(_) => { append_log(log, &format!("nightly step failed to run: timed out after {timeout_s}s\n")); None }
        Err(e) => { append_log(log, &format!("nightly step failed to run: {e}\n")); None }
    }
}

fn refresh_release_trunk(root: &Path, ref_name: &str) -> Result<String, String> {
    if let Some(rest) = ref_name.strip_prefix("refs/remotes/") {
        let (remote, branch) = rest.split_once('/').filter(|(r, b)| !r.is_empty() && !b.is_empty() && !r.starts_with('-'))
            .ok_or("remote-tracking trunk has no remote/branch pair")?;
        let (rc, _, err) = git_cmd(root, &["fetch", "--quiet", remote, &format!("+refs/heads/{branch}:{ref_name}")],
            TRUNK_FETCH_WALL_S, &[("GIT_HTTP_LOW_SPEED_LIMIT", "1000"), ("GIT_HTTP_LOW_SPEED_TIME", "120")]);
        if rc != Some(0) {
            let detail = if !err.trim().is_empty() { err.trim().to_owned() } else { format!("exit {}", rc.map_or("timeout".into(), |c| c.to_string())) };
            return Err(format!("selected trunk fetch failed: {detail}"));
        }
    } else {
        let (rc, remotes, _) = git_cmd(root, &["remote"], 15, &[]);
        if rc != Some(0) || !remotes.trim().is_empty() {
            return Err("a local trunk is accepted only for a proven no-remote repository; select its remote-tracking ref".into());
        }
    }
    let (rc, out, _) = git_cmd(root, &["rev-parse", "--verify", "--end-of-options", &format!("{ref_name}^{{commit}}")], 30, &[]);
    let sha = out.trim();
    (rc == Some(0) && is_sha40(sha)).then(|| sha.to_owned()).ok_or_else(|| "selected trunk does not resolve to a full commit SHA".into())
}

fn gen1_refusal(root: &Path, sha: &str) -> Option<String> {
    let has = |p: &str| git_cmd(root, &["cat-file", "-e", &format!("{sha}:{p}")], 30, &[]).0 == Some(0);
    let gen1: Vec<&str> = GEN1_MARKS.into_iter().filter(|p| has(p)).collect();
    if !gen1.is_empty() || !has(NATIVE_MARK) {
        let why = if !gen1.is_empty() { format!("it carries legacy {}", gen1.join(", ")) } else { format!("no {NATIVE_MARK} at its top") };
        return Some(format!("{} at {} is not a fleet 0.1 tree ({why}), so nothing of it runs; select fleet's checkout: `fab settings revert releasenightly.repo`, or --repo", root.display(), short12(sha)));
    }
    None
}

fn push_proof_prefix(raw: &str) -> Result<String, String> {
    let ok = (2..=96).contains(&raw.len()) && raw.ends_with('-') && raw.as_bytes()[0].is_ascii_alphanumeric()
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !ok { return Err("push proof key prefix must be safe key text of 2..96 characters ending in '-'".into()); }
    if raw.starts_with("keeper-") || "keeper-".starts_with(raw) { return Err("push proof key prefix must not overlap the keeper key prefix".into()); }
    Ok(raw.to_owned())
}

fn build_argv(root: &Path, sha: &str, client_tree: &str, conf: &FabConf) -> Result<Vec<String>, String> {
    let prefix = push_proof_prefix(&conf.text("push.tests_key_prefix", "push-proof-"))?;
    let (prio, cores, min_spd, comp_use) = (
        conf.text("release.build_priority", "p0"), conf.int_val("release.build_cores", 2)?,
        conf.float_val("release.build_min_core_speed", 0.3)?, conf.text("release.build_compiler_use", "rust"),
    );
    let requires = conf.words("release.build_requires", &["compiler=go", "compiler=rust"])?;
    let entropy = random_bytes::<12>().map(|b| hex_encode(&b)).unwrap_or_else(|_| format!("{:024x}", std::process::id()));
    let label = if prefix.len() + "release-".len() + entropy.len() > 128 - "signal-".len() { "" } else { "release-" };
    let mut argv = vec!["fab".into(), "build".into(), "--repo".into(), root.display().to_string(), "--ref".into(), sha.into(), "--key".into(), format!("{prefix}{label}{entropy}")];
    if prio != "default" { argv.extend(["--priority".into(), prio]); }
    argv.extend(["--cores".into(), cores.to_string(), "--exact".into(), "release fronts use their declared compiler cores".into()]);
    if min_spd > 0.0 { argv.extend(["--min-core-speed".into(), format!("{min_spd}")]); }
    if comp_use != "none" { argv.extend(["--compiler-use".into(), comp_use]); }
    for req in requires { argv.extend(["--require".into(), req]); }
    for art in ["fleetc", "fabc", "fleetd-core-smoke", "fleetd-rs", "fleetd-core-smoke.debug", "fleetd-rs.debug"] {
        argv.extend(["--artifact".into(), format!("{BUILD_OUT}/{art}")]);
    }
    let script = r#"sh scripts/build-fleetc.sh --binary "$1/fleetc" "$2" && sh scripts/build-fabc.sh "$1/fabc" && sh scripts/build-fleetd-core-smoke.sh --binary "$1/fleetd-core-smoke" && sh scripts/build-fleetd-rs.sh --binary "$1/fleetd-rs""#;
    argv.extend(["--".into(), "sh".into(), "-c".into(), script.into(), "nightly-build".into(), BUILD_OUT.into(), client_tree.into()]);
    Ok(argv)
}

fn walls_path(log: &Path) -> PathBuf { log.parent().and_then(Path::parent).unwrap_or_else(|| Path::new(".")).join(WALLS_NAME) }

fn fab_node_speed(node: &str) -> Option<f64> {
    let got = capped(Command::new("fab").args(["nodes", "--json"]), None, Duration::from_secs(30), 4 << 20).ok()?;
    let doc: Value = got.ok().then(|| serde_json::from_slice(&got.out).ok()).flatten()?;
    let list = doc.as_array().or_else(|| doc.get("nodes").and_then(Value::as_array))?;
    list.iter().find(|r| r.get("node").or_else(|| r.get("host")).and_then(Value::as_str) == Some(node))?
        .get("core_speed").filter(|v| !v.is_boolean()).and_then(Value::as_f64)
}

fn last_build_work(log: &Path) -> Option<f64> {
    // fail-open-allow: gen3 releaserun.py last_build_work returns None when release-build-walls.json is absent or unreadable
    let rows: Vec<Value> = serde_json::from_slice(&read_regular(&walls_path(log)).ok()?).ok()?;
    let last = rows.last()?.as_object()?;
    let wall = last.get("wall_s").filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|&w| w > 0.0)?;
    let speed = last.get("node").and_then(Value::as_str).and_then(fab_node_speed).filter(|&s| s > 0.0 && s <= 1.0);
    Some(speed.map_or(wall, |s| wall * s))
}

fn record_build_wall(log: &Path, sha: &str, node: Option<&str>, wall: f64, now_secs: u64) {
    let path = walls_path(log);
    // fail-open-allow: gen3 releaserun.py record_build_wall starts a fresh list when walls file is absent or unreadable
    let mut rows: Vec<Value> = read_regular(&path).ok().and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok())
        .map(|v| v.into_iter().filter(Value::is_object).collect()).unwrap_or_default();
    rows.push(json!({ "sha": sha, "node": node, "wall_s": (wall * 10.0).round() / 10.0, "at": now_secs }));
    if rows.len() > WALLS_KEPT { rows.drain(..rows.len() - WALLS_KEPT); }
    if let Ok(mut body) = serde_json::to_vec(&rows) { body.push(b'\n'); let _ = replace_atomic(&path, &body, ReplaceOptions { mode: 0o600 }); }
}

fn build_step(root: &Path, sha: &str, work: &Path, log: &Path, conf: &FabConf, now_secs: u64) -> (&'static str, String, Option<[PathBuf; 4]>) {
    let (rc, tree_out, _) = git_cmd(root, &["rev-parse", &format!("{sha}:client")], 30, &[]);
    if rc != Some(0) || tree_out.trim().is_empty() { return (RED, format!("the candidate {} has no client tree to build", short12(sha)), None); }
    let argv = match build_argv(root, sha, tree_out.trim(), conf) {
        Ok(a) => a,
        Err(e) => return (UNKNOWN, format!("release build settings do not read: {e}"), None),
    };
    let since = fs::metadata(log).map(|m| m.len() as usize).unwrap_or(0);
    let fetched = work.join("fronts");
    if let Err(e) = fs::create_dir_all(&fetched) { return (UNKNOWN, format!("cannot create fronts dir: {e}"), None); }
    let replace_x = conf.float_val("release.build_replace_x", 2.0).unwrap_or(0.0);
    let expect_s = (replace_x > 0.0).then(|| last_build_work(log).map(|w| w.round() as i64)).flatten();
    let (fetched_s, expect_str, replace_str) = (fetched.display().to_string(), expect_s.map(|v| v.to_string()).unwrap_or_default(), format!("{replace_x}"));
    let mut env_set = vec![("FAB_ARTIFACT_DIR", fetched_s.as_str())];
    if expect_s.is_some() { env_set.extend([("FAB_EXPECT_S", expect_str.as_str()), ("FAB_REPLACE_X", replace_str.as_str())]); }
    let began = Instant::now();
    let Some(rc_code) = run_logged(&argv, log, work, BUILD_TIMEOUT_S, &env_set, &["FAB_EXPECT_S", "FAB_REPLACE_X"]) else {
        return (UNKNOWN, format!("the build job could not be sent: {}", log_tail(log, since)), None);
    };
    let wall = began.elapsed().as_secs_f64();
    let said = log_slice_from(log, since);
    let moved = Regex::new(r"fab: job job_[0-9a-f]+: (re-placed from \S+ after [^\n]*)").ok()
        .and_then(|re| re.captures_iter(&said).last().map(|c| c[1].to_owned()));
    let replaced = moved.as_deref().map(|m| format!("; {m}")).unwrap_or_default();
    let mut dirs: Vec<PathBuf> = fs::read_dir(&fetched).ok().into_iter().flatten().filter_map(Result::ok).map(|e| e.path()).collect();
    dirs.sort();
    let mut found: Vec<[PathBuf; 4]> = dirs.into_iter().filter_map(|job| {
        let b = job.join(BUILD_OUT);
        let set = [b.join("fleetc"), b.join("fabc"), b.join("fleetd-core-smoke"), b.join("fleetd-rs")];
        set.iter().all(|p| p.is_file()).then_some(set)
    }).collect();
    if rc_code != 0 || found.len() != 1 {
        return (RED, format!("the build job on fabd's choice exited {rc_code} with {} set(s) of fronts back{replaced}: {}", found.len(), log_tail(log, since)), None);
    }
    let running_node = Regex::new(r"fab: job (job_[0-9a-f]+): RUNNING (\S+)").ok()
        .and_then(|re| re.captures_iter(&said).last().map(|c| c[2].to_owned()));
    if moved.is_none() { record_build_wall(log, sha, running_node.as_deref(), wall, now_secs); }
    (GREEN, format!("fleetc, fabc, fleetd-core-smoke and fleetd-rs of {} built on fabd's choice{replaced}", short12(sha)), Some(found.remove(0)))
}

fn stage_private_inputs(hub_dir: &str, work: &Path, host_dir: Option<&str>) -> Result<PathBuf, &'static str> {
    let dest = match host_dir {
        Some(hd) => {
            let sel = expand_tilde(hd);
            if !sel.is_absolute() || sel.components().any(|c| matches!(c, Component::ParentDir)) || sel.components().count() < 2 { return Err("ValueError"); }
            work.join("private-host").join(sel.strip_prefix("/").map_err(|_| "ValueError")?)
        }
        None => work.join("private"),
    };
    let base = expand_tilde(hub_dir);
    if hub_dir.is_empty() || !base.is_absolute() || base.components().any(|c| matches!(c, Component::ParentDir)) || fs::canonicalize(&base).map_err(|_| "OSError")? != base {
        return Err("ValueError");
    }
    let own_uid = fs::metadata("/proc/self").map_err(|_| "OSError")?.uid();
    let held = HeldDirectory::open(&base).map_err(|_| "OSError")?;
    let mut blobs = Vec::with_capacity(2);
    for name in PRIVATE_FILES {
        let f = held.open_read(std::ffi::OsStr::new(name)).map_err(|_| "OSError")?;
        let info = f.metadata().map_err(|_| "OSError")?;
        if !info.is_file() || info.nlink() != 1 || info.uid() != own_uid || (info.mode() & 0o077) != 0 { return Err("ValueError"); }
        let mut buf = Vec::new();
        f.take((MAX_INPUT_BYTES + 1) as u64).read_to_end(&mut buf).map_err(|_| "OSError")?;
        if buf.len() > MAX_INPUT_BYTES { return Err("ValueError"); }
        blobs.push((name, buf));
    }
    let names_doc: Value = serde_json::from_slice(&blobs[0].1).map_err(|_| "ValueError")?;
    let ok = names_doc.as_object().is_some_and(|o| ["private-names", "export-private-names"].iter()
        .any(|k| o.get(*k).and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())))));
    if !ok { return Err("ValueError"); }
    if host_dir.is_some() {
        let t = work.join("private-host");
        fs::create_dir(&t).map_err(|_| "OSError")?;
        let _ = fs::set_permissions(&t, fs::Permissions::from_mode(0o700));
        if let Some(p) = dest.parent() { fs::create_dir_all(p).map_err(|_| "OSError")?; }
    }
    fs::create_dir(&dest).map_err(|_| "OSError")?;
    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o700));
    for (name, data) in blobs {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        open_no_follow(&dest.join(name), &mut opts, false).map_err(|_| "OSError")?.write_all(&data).map_err(|_| "OSError")?;
    }
    Ok(dest)
}

#[allow(clippy::too_many_arguments)]
fn public_step(root: &Path, sha: &str, target: &Map<String, Value>, hub_dir: &str, host_dir: Option<&str>, work: &Path, log: &Path, tree: &Path) -> (&'static str, String) {
    if !work.is_absolute() || fs::canonicalize(work).ok().as_deref() != Some(work) {
        return (RED, "public scratch path is symlink-derived; nothing read or written".into());
    }
    let private = match stage_private_inputs(hub_dir, work, host_dir) {
        Ok(p) => p,
        Err(kind) => return (RED, format!("private export inputs refused ({kind}); nothing public was read or written")),
    };
    let (pub_url, gh_repo) = (target["public"].as_str().unwrap_or(""), target["gh_repo"].as_str().unwrap_or(""));
    let (work_s, xdg_s) = (work.display().to_string(), work.join(".config").display().to_string());
    let scrub_rm: Vec<String> = std::env::vars().map(|(k, _)| k).filter(|k| k.starts_with("GIT_") && k != "GIT_CEILING_DIRECTORIES").collect();
    let scrub_refs: Vec<&str> = scrub_rm.iter().map(String::as_str).collect();
    let scrub_set = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ALLOW_PROTOCOL", "file:https"), ("HOME", work_s.as_str()), ("CURL_HOME", work_s.as_str()), ("XDG_CONFIG_HOME", xdg_s.as_str())];
    let mut clone = Command::new("git");
    clone.args(["-c", "credential.helper=", "clone", "--mirror", "--no-hardlinks", "--", pub_url, &work.join("public.git").display().to_string()]).current_dir(work);
    for k in &scrub_refs { clone.env_remove(k); }
    for (k, v) in &scrub_set { clone.env(k, v); }
    match capped(&mut clone, None, Duration::from_secs(PUBLIC_TIMEOUT_S), 4 << 20) {
        Ok(g) if g.finished() && g.ok() => {}
        Ok(g) if g.finished() => return (RED, "read-only public backup failed; nothing published".into()),
        _ => return (UNKNOWN, "read-only public backup could not run; nothing published".into()),
    }
    let argv = vec![
        "python3".into(), "-I".into(), tree.join("scripts/export.py").display().to_string(), sha.into(),
        "--repo".into(), root.display().to_string(), "--check".into(),
        "--names-file".into(), private.join(PRIVATE_FILES[0]).display().to_string(),
        "--needles-file".into(), private.join(PRIVATE_FILES[1]).display().to_string(),
    ];
    match run_logged(&argv, log, work, PUBLIC_TIMEOUT_S, &scrub_set, &scrub_refs) {
        None => (UNKNOWN, "native export checks could not run; nothing published".into()),
        Some(0) => (GREEN, format!("read-only public backup and native export checks passed for {gh_repo}; no tags or publication")),
        Some(_) => (RED, "native export checks refused; nothing published (see the nightly log)".into()),
    }
}

fn line_source(root: &Path, trunk: &str, work: &Path) -> Result<PathBuf, String> {
    let line = work.join("line");
    let (rc, _, err) = git_cmd(work, &["clone", "--shared", "--no-tags", "--no-checkout", "--quiet", &root.display().to_string(), &line.display().to_string()], 600, &[]);
    if rc != Some(0) { let e = err.trim(); return Err(format!("git clone: {}", &e[e.len().saturating_sub(200)..])); }
    let (rc, _, err) = git_cmd(&line, &["checkout", "--quiet", "-B", "main", trunk], 600, &[]);
    if rc != Some(0) { let e = err.trim(); return Err(format!("git checkout: {}", &e[e.len().saturating_sub(200)..])); }
    Ok(line)
}

#[allow(clippy::too_many_arguments)]
fn mint_step(root: &Path, sha: &str, trunk: &str, fronts: Option<&[PathBuf; 4]>, sealed: bool, work: &Path, log: &Path, tree: &Path) -> (&'static str, String) {
    let line = match line_source(root, trunk, work) {
        Ok(p) => p,
        Err(why) => return (UNKNOWN, format!("the trunk line for the door could not be staged: {why}")),
    };
    let mut argv = vec!["python3".into(), "-I".into(), tree.join("scripts/deploy.py").display().to_string(),
        "mint".into(), sha.into(), "--source".into(), line.display().to_string(), "--home-repo".into(), root.display().to_string()];
    if !sealed {
        if let Some(f) = fronts {
            argv.extend(["--fleetc".into(), f[0].display().to_string(), "--fabc".into(), f[1].display().to_string(), "--fleetd-rs".into(), f[3].display().to_string()]);
        }
    }
    let since = fs::metadata(log).map(|m| m.len() as usize).unwrap_or(0);
    match run_logged(&argv, log, root, MINT_TIMEOUT_S, &[], &[]) {
        None => (UNKNOWN, format!("the door's mint could not run: {}", log_tail(log, since))),
        Some(0) if sealed => (GREEN, format!("the door reused the release already sealed at {}; it selected nothing", short12(sha))),
        Some(0) => (GREEN, format!("the door minted {}; it selected nothing", short12(sha))),
        Some(code) => (RED, format!("the door refused to mint {} (exit {code}): {}", short12(sha), log_tail(log, since))),
    }
}

fn census_bars<'a>(failed: &'a [&'a Value]) -> Vec<(String, Vec<&'a Value>)> {
    let (mut order, mut map): (Vec<String>, BTreeMap<String, Vec<&'a Value>>) = (Vec::new(), BTreeMap::new());
    for &row in failed {
        let Some(o) = row.as_object() else { continue };
        let seat = o.get("seat").and_then(Value::as_str).unwrap_or("");
        let bar = if let Some(rest) = seat.strip_prefix('(') { rest.split(')').next().unwrap_or(rest).split(' ').next().unwrap_or("").to_owned() }
            else if seat.starts_with("registry:") { "registry".into() } else { "seats".into() };
        if !map.contains_key(&bar) { order.push(bar.clone()); }
        map.entry(bar).or_default().push(row);
    }
    order.into_iter().map(|b| { let rs = map.remove(&b).unwrap_or_default(); (b, rs) }).collect()
}

fn census_step(sha: &str, work: &Path, log: &Path, tree: &Path) -> (&'static str, String) {
    let out = work.join("census.json");
    let argv = vec!["python3".into(), "-I".into(), tree.join("scripts/release_census.py").display().to_string(), "--flip".into(), sha.into(), "--json".into()];
    append_log(log, &format!("\n$ {} > {}\n", argv.join(" "), out.display()));
    let code = run_logged(&argv, &out, work, CENSUS_TIMEOUT_S, &[], &[]);
    let text = match read_regular(&out) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => { append_log(log, &format!("the census report did not read: {e}\n")); return (UNKNOWN, format!("the census of a flip to {} (exit {:?}) gave no readable report: {e}", short12(sha), code)); }
    };
    let failed = match text.find('{').ok_or_else(|| "no JSON object in census output".to_owned()).and_then(|pos| {
        let report = serde_json::Deserializer::from_str(&text[pos..]).into_iter::<Value>().next().ok_or("empty JSON")?.map_err(|e| e.to_string())?;
        report.get("failed").and_then(Value::as_array).cloned().ok_or_else(|| "its failed list is not a list".to_owned())
    }) {
        Ok(f) => f,
        Err(why) => { append_log(log, &format!("the census report did not read: {why}\n")); return (UNKNOWN, format!("the census of a flip to {} (exit {:?}) gave no readable report: {why}", short12(sha), code)); }
    };
    append_log(log, &text);
    if !matches!(code, Some(0 | 1)) { return (UNKNOWN, format!("the census of a flip to {} exited {:?}", short12(sha), code)); }
    let (mut owed, mut breaks) = (0usize, Vec::new());
    for row in &failed {
        let is_owed = row.as_object().is_some_and(|o| {
            let (seat, why) = (o.get("seat").and_then(Value::as_str).unwrap_or(""), o.get("why").and_then(Value::as_str).unwrap_or(""));
            why.contains(&format!("move_seat.py --seat {seat} --release {sha}"))
        });
        if is_owed { owed += 1; } else { breaks.push(row); }
    }
    if code == Some(1) && failed.is_empty() { return (UNKNOWN, format!("the census of a flip to {} failed and named no break", short12(sha))); }
    if !breaks.is_empty() {
        let bars = census_bars(&breaks);
        let tally: Vec<String> = bars.iter().map(|(b, rs)| format!("{b} {}", rs.len())).collect();
        let first: Vec<String> = breaks.iter().take(3).map(|r| format!("{}: {}", r.get("seat").and_then(Value::as_str).unwrap_or(""), clip(r.get("why").and_then(Value::as_str).unwrap_or(""), 120))).collect();
        return (RED, format!("a flip to {} breaks {} in {} bar(s) ({}): {}", short12(sha), breaks.len(), bars.len(), tally.join(", "), first.join("; ")));
    }
    (GREEN, format!("a flip to {} breaks nothing the promotion's own re-pair of {owed} seat(s) does not cure", short12(sha)))
}

fn no_symlink_parents(path: &Path) -> Result<(), String> {
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().map_err(|e| e.to_string())?.join(path) };
    if abs.ancestors().skip(1).any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())) {
        return Err("ledger parent contains a symlink".into());
    }
    Ok(())
}

fn append_verdict(path: &Path, row: &Value) -> bool {
    (|| -> Result<(), String> {
        if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| e.to_string())?; }
        no_symlink_parents(path)?;
        let _guard = LockGuard::exclusive_until(&path.with_extension("jsonl.lock"), Instant::now() + Duration::from_secs(30), Duration::from_millis(20)).map_err(|e| e.to_string())?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true).mode(0o600);
        let mut f = open_no_follow(path, &mut opts, false).map_err(|e| e.to_string())?;
        let meta = f.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.nlink() != 1 { return Err("ledger is not a private regular file".into()); }
        let mut bytes = serde_json::to_vec(row).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        f.write_all(&bytes).and_then(|()| f.sync_all()).map_err(|e| e.to_string())
    })().is_ok()
}

fn checked_events(path: &Path) -> Result<Vec<Value>, String> {
    no_symlink_parents(path)?;
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut f = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.nlink() != 1 { return Err("ledger is not a private regular file".into()); }
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    std::str::from_utf8(&bytes).map_err(|e| e.to_string())?.lines().filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l.trim()).map_err(|e| e.to_string())).collect()
}

fn is_stamp_z(s: &str) -> Option<i64> { UtcTimestamp::parse_rfc3339(s).filter(|t| t.format_utc_seconds() == s).map(|t| t.unix_parts().0) }

fn well_formed_row(row: &Value) -> bool {
    let Some(o) = row.as_object() else { return false };
    if o.len() != HISTORY_FIELDS.len() || !HISTORY_FIELDS.iter().all(|k| o.contains_key(*k)) { return false; }
    if o["v"].as_i64() != Some(HISTORY_VERSION) || o["v"].is_boolean() || o["contract"] != json!(EVIDENCE_CONTRACT)
        || o["event"] != json!(VERDICT_EVENT) || !matches!(o["source"].as_str(), Some(TIMER | MANUAL)) { return false; }
    let Some(verdict) = o["verdict"].as_str().filter(|v| matches!(*v, GREEN | RED | UNKNOWN)) else { return false };
    let Some(reason) = o["reason"].as_str() else { return false };
    let step_ok = if verdict == GREEN { o["step"].is_null() } else { o["step"].as_str().is_some_and(|s| STEPS.contains(&s)) };
    let (Some(st), Some(fin)) = (o["started"].as_str().and_then(is_stamp_z), o["at"].as_str().and_then(is_stamp_z)) else { return false };
    let Some(wall_s) = o["wall_s"].as_i64().filter(|_| !o["wall_s"].is_boolean()) else { return false };
    let id_ok = o["id"].as_str().is_some_and(|s| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    if !step_ok || reason.chars().count() > ROW_REASON_CHARS || fin < st || !id_ok || wall_s < 0
        || (wall_s - (fin - st)).abs() > 1 || o["night"].as_str().is_none_or(|n| parse_date(n).is_none()) { return false; }
    let opt_str = |v: &Value| v.is_null() || v.as_str().is_some_and(|s| !s.is_empty());
    if !opt_str(&o["host"]) || !opt_str(&o["log"]) || o["log"].as_str().is_some_and(|l| !Path::new(l).is_absolute()) { return false; }
    if ["trunk", "candidate"].iter().any(|k| !o[*k].is_null() && !o[*k].as_str().is_some_and(is_sha40)) { return false; }
    if let Some(t) = o["target"].as_object() {
        let k_ok = (t.len() == 2 && t.contains_key("repo") && t.contains_key("trunk_ref"))
            || (t.len() == 4 && ["repo", "trunk_ref", "public", "gh_repo"].iter().all(|k| t.contains_key(*k)));
        if !k_ok || !t.values().all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            || !t.get("trunk_ref").and_then(Value::as_str).is_some_and(|r| r.starts_with("refs/heads/") || r.starts_with("refs/remotes/")) { return false; }
    } else if !o["target"].is_null() { return false; }
    let Some(steps) = o["steps"].as_array() else { return false };
    let mut said = BTreeMap::new();
    for s in steps {
        let Some(so) = s.as_object().filter(|m| m.len() == 3) else { return false };
        let (Some(sn), Some(sv), Some(_)) = (
            so.get("step").and_then(Value::as_str).filter(|x| STEPS.contains(x)),
            so.get("verdict").and_then(Value::as_str).filter(|v| matches!(*v, GREEN | RED | UNKNOWN)),
            so.get("reason").and_then(Value::as_str),
        ) else { return false };
        if said.insert(sn, sv).is_some() { return false; }
    }
    if verdict == GREEN {
        let has_pub = o["target"].as_object().is_some_and(|t| t.contains_key("public"));
        !o["target"].is_null() && !o["trunk"].is_null() && !o["candidate"].is_null()
            && PROMOTION.iter().all(|s| said.get(s) == Some(&GREEN)) && (!has_pub || said.get("public") == Some(&GREEN))
            && said.values().all(|v| *v == GREEN)
    } else {
        said.get(o["step"].as_str().unwrap_or("")).copied().unwrap_or(verdict) == verdict
    }
}

fn run_one(kw: &TargetKwargs, source: &str, conf: &FabConf, settings: &ReleaseSettings, now_secs: u64) -> (Value, Option<bool>, PathBuf) {
    let (began, started) = (Instant::now(), now_secs as i64);
    let root = release_repo(kw.repo.as_deref(), conf, settings);
    let hist = history_path(settings, &root);
    let mut host = configured_host();
    let hub_dir = kw.hub_dir.clone().unwrap_or_else(|| conf.text("releasenightly.hub_dir", ""));
    let nonce = random_bytes::<8>().map(|b| hex_encode(&b)).unwrap_or_else(|_| format!("{:016x}", std::process::id()));
    let log = hist.parent().unwrap_or_else(|| Path::new(".")).join("logs").join(format!("{}-{source}-{nonce}.log", utc_stamp(started).replace(['-', ':'], "")));
    let (mut steps, mut trunk_sha, mut cand_sha): (Vec<Value>, Option<String>, Option<String>) = (Vec::new(), None, None);
    let target_res = release_target(&root, kw.trunk.as_deref(), kw.public.as_deref(), kw.gh_repo.as_deref(), conf);
    let target_val = target_res.as_ref().ok().map(|m| Value::Object(m.clone())).unwrap_or(Value::Null);
    let finish = |verdict: &str, step: Option<&str>, reason: String, steps: &mut Vec<Value>, trunk: &Option<String>, cand: &Option<String>, host: &Option<String>| {
        if let Some(st) = step {
            if !steps.iter().any(|r| r["step"].as_str() == Some(st)) {
                steps.push(json!({ "step": st, "verdict": verdict, "reason": clip(&reason, STEP_REASON_CHARS) }));
            }
        }
        let elapsed = began.elapsed().as_secs() as i64;
        let id = random_bytes::<16>().map(|b| hex_encode(&b)).unwrap_or_else(|_| format!("{:032x}", std::process::id()));
        let row = json!({
            "v": HISTORY_VERSION, "contract": EVIDENCE_CONTRACT, "event": VERDICT_EVENT, "id": id,
            "at": utc_stamp(started + elapsed), "started": utc_stamp(started), "night": night_of(started), "source": source,
            "verdict": verdict, "step": if verdict == GREEN { Value::Null } else { json!(step) }, "reason": clip(&reason, ROW_REASON_CHARS),
            "trunk": trunk, "candidate": if verdict == GREEN { json!(cand) } else { Value::Null }, "host": host, "wall_s": elapsed.max(0),
            "log": if log.exists() { json!(log.display().to_string()) } else { Value::Null }, "target": target_val, "steps": steps,
        });
        let rec = append_verdict(&hist, &row);
        (row, Some(rec), hist.clone())
    };
    let target = match target_res {
        Ok(t) => t,
        Err(why) => return finish(UNKNOWN, Some("source"), why, &mut steps, &trunk_sha, &cand_sha, &host),
    };
    let trunk_ref = target["trunk_ref"].as_str().unwrap_or("");
    let deploy_tree = script_tree(&settings.estate_root, &settings.door, &root, "scripts/deploy.py");
    if let Some(p) = log.parent() { if let Err(e) = fs::create_dir_all(p) { return finish(UNKNOWN, Some("source"), format!("cannot create the night's log: {e}"), &mut steps, &trunk_sha, &cand_sha, &host); } }
    let mut lo = OpenOptions::new();
    lo.create(true).append(true);
    match open_no_follow(&log, &mut lo, false) {
        Ok(mut fh) => { let _ = writeln!(fh, "fab release nightly: {source} run of {} ({trunk_ref}) from {}", root.display(), deploy_tree.display()); }
        Err(e) => return finish(UNKNOWN, Some("source"), format!("cannot create the night's log: {e}"), &mut steps, &trunk_sha, &cand_sha, &host),
    }
    let sha = match refresh_release_trunk(&root, trunk_ref) {
        Ok(s) => s,
        Err(why) => return finish(UNKNOWN, Some("trunk"), format!("trunk {trunk_ref} could not be fetched fresh and resolved: {why}"), &mut steps, &trunk_sha, &cand_sha, &host),
    };
    trunk_sha = Some(sha.clone());
    steps.push(json!({ "step": "trunk", "verdict": GREEN, "reason": format!("trunk {} fetched fresh", short12(&sha)) }));
    if let Some(refused) = gen1_refusal(&root, &sha) { return finish(UNKNOWN, Some("source"), refused, &mut steps, &trunk_sha, &cand_sha, &host); }
    steps.push(json!({ "step": "source", "verdict": GREEN, "reason": format!("a fleet 0.1 tree at {}", short12(&sha)) }));
    let (judged, history) = match load_keeper(&root) {
        Ok(pair) => pair,
        Err(e) => return finish(UNKNOWN, Some("keeper"), format!("the trunk keeper's record does not read: {e}"), &mut steps, &trunk_sha, &cand_sha, &host),
    };
    let (kv, kr, cand_opt) = keeper_step(&root, &sha, &judged, &history);
    steps.push(json!({ "step": "keeper", "verdict": kv, "reason": clip(&kr, STEP_REASON_CHARS) }));
    if kv != GREEN { return finish(kv, Some("keeper"), kr, &mut steps, &trunk_sha, &cand_sha, &host); }
    let candidate = cand_opt.unwrap_or_else(|| sha.clone());
    cand_sha = Some(candidate.clone());
    let wn = random_bytes::<6>().map(|b| hex_encode(&b)).unwrap_or_else(|_| format!("{}", std::process::id()));
    let work = log.parent().unwrap_or_else(|| Path::new(".")).join(format!(".night-{wn}"));
    if let Err(e) = fs::create_dir(&work) { return finish(UNKNOWN, Some("build"), format!("cannot create the night's scratch directory: {e}"), &mut steps, &trunk_sha, &cand_sha, &host); }
    let _ = fs::set_permissions(&work, fs::Permissions::from_mode(0o700));
    let work = realpath(&work);
    let outcome = (|| -> (&str, Option<&str>, String) {
        let sealed = settings.estate_root.join(&settings.door.releases_dir).join(&candidate).is_dir();
        let fronts = if sealed {
            host = None;
            steps.push(json!({ "step": "build", "verdict": GREEN, "reason": format!("the release is already sealed at {}, so no fronts are built", short12(&candidate)) }));
            None
        } else {
            let moved = host.as_deref().map(|h| format!("legacy build host {h} is not pinned; capabilities and release.build_min_core_speed select the node; ")).unwrap_or_default();
            host = None;
            let (bv, br, fr) = build_step(&root, &candidate, &work, &log, conf, now_secs);
            let full = format!("{moved}{br}");
            steps.push(json!({ "step": "build", "verdict": bv, "reason": clip(&full, STEP_REASON_CHARS) }));
            if bv != GREEN { return (bv, Some("build"), full); }
            fr
        };
        if target.contains_key("public") {
            let (pv, pr) = public_step(&root, &candidate, &target, &hub_dir, kw.host_dir.as_deref(), &work, &log, &script_tree(&settings.estate_root, &settings.door, &root, "scripts/export.py"));
            steps.push(json!({ "step": "public", "verdict": pv, "reason": clip(&pr, STEP_REASON_CHARS) }));
            if pv != GREEN { return (pv, Some("public"), pr); }
        } else if !hub_dir.is_empty() || kw.host_dir.is_some() {
            return (UNKNOWN, Some("public"), "--hub-dir/private_dir needs a public rehearsal (--public or releasenightly.public_url)".into());
        }
        let sealed_now = settings.estate_root.join(&settings.door.releases_dir).join(&candidate).is_dir();
        let (mv, mr) = mint_step(&root, &candidate, &sha, fronts.as_ref(), sealed_now, &work, &log, &deploy_tree);
        steps.push(json!({ "step": "mint", "verdict": mv, "reason": clip(&mr, STEP_REASON_CHARS) }));
        if mv != GREEN { return (mv, Some("mint"), mr); }
        let (cv, cr) = census_step(&candidate, &work, &log, &script_tree(&settings.estate_root, &settings.door, &root, "scripts/release_census.py"));
        steps.push(json!({ "step": "census", "verdict": cv, "reason": clip(&cr, STEP_REASON_CHARS) }));
        if cv != GREEN { return (cv, Some("census"), cr); }
        (GREEN, None, format!("a release can be cut from {}: keeper GREEN, minted (nothing selected), and a flip breaks nothing the re-pair does not cure", short12(&candidate)))
    })();
    if fs::remove_dir_all(&work).is_err() {
        return finish(UNKNOWN, Some("cleanup"), format!("nightly scratch cleanup failed: {}", work.display()), &mut steps, &trunk_sha, &cand_sha, &host);
    }
    finish(outcome.0, outcome.1, outcome.2, &mut steps, &trunk_sha, &cand_sha, &host)
}

fn due_night_days(now: i64) -> i64 {
    let z = Zone::local();
    let (y, m, d) = z.date_at(now);
    let today = days_from_civil(y, m, d);
    if (now + z.offset_at(now)).rem_euclid(86_400) >= (2 * 3600 + 30 * 60 + DUE_GRACE_H * 3600) { today } else { today - 1 }
}

fn day_iso(days: i64) -> String { let (y, m, d) = civil_from_days(days); format!("{y:04}-{m:02}-{d:02}") }

fn night_verdict<'a>(rows: &[&'a Value]) -> (&'static str, Option<&'a Value>) {
    for want in [RED, GREEN, UNKNOWN] {
        if let Some(last) = rows.iter().rev().find(|r| r["verdict"].as_str() == Some(want)) { return (want, Some(*last)); }
    }
    (MISSING, None)
}

fn run_line(label: &str, r: &Value) -> String {
    let step = r["step"].as_str().map(|s| format!(" at {s}")).unwrap_or_default();
    format!("  {label}: {} {}{step}, trunk {} on {}, {} s; log {}",
        r["at"].as_str().unwrap_or("?"), r["verdict"].as_str().unwrap_or("?"),
        short12(r["trunk"].as_str().unwrap_or("unknown")), r["host"].as_str().unwrap_or("no host"),
        r["wall_s"].as_i64().unwrap_or(0), r["log"].as_str().unwrap_or("none"))
}

fn shared_status_lines() -> Vec<String> {
    let ep = config_env_path();
    let host_line = configured_host().map_or_else(
        || format!("  host: NOT CONFIGURED, so a run is MISSING; `--install-timer --host HOST` writes {}", ep.display()),
        |h| format!("  host: {h} ({})", ep.display()),
    );
    vec![format!("  timer: fab-release-nightly.timer, nightly at {TIMER_AT}"), host_line]
}

fn target_status(spec: &TargetSpec, conf: &FabConf, settings: &ReleaseSettings, now_secs: u64) -> (i32, Vec<String>, String) {
    let head = head_prefix(spec);
    if let Some(why) = spec.problem.clone().or_else(|| repo_problem(spec, conf, settings)) { return (3, vec![format!("{head}MISSING \u{2014} {why}")], MISSING.into()); }
    let root = release_repo(spec.kwargs.repo.as_deref(), conf, settings);
    let target = match release_target(&root, spec.kwargs.trunk.as_deref(), spec.kwargs.public.as_deref(), spec.kwargs.gh_repo.as_deref(), conf) {
        Ok(t) => t,
        Err(why) => return (3, vec![format!("{head}UNKNOWN target \u{2014} {why}")], UNKNOWN.into()),
    };
    let path = history_path(settings, &root);
    let (want, needed_why) = conf.needed();
    let rows = match checked_events(&path) {
        Ok(r) => r,
        Err(why) => {
            let mut ls = vec![format!("{head}UNKNOWN: the nightly record {} cannot be read whole ({why}), so it counts nothing until it is repaired", path.display())];
            if spec.label.is_none() { ls.extend(shared_status_lines()); }
            return (3, ls, UNKNOWN.into());
        }
    };
    if let Some(bad) = rows.iter().position(|r| !well_formed_row(r)) {
        let mut ls = vec![format!("{head}UNKNOWN: the nightly record {} cannot be read whole (entry {} is not a complete {EVIDENCE_CONTRACT} nightly verdict), so it counts nothing until it is repaired", path.display(), bad + 1)];
        if spec.label.is_none() { ls.extend(shared_status_lines()); }
        return (3, ls, UNKNOWN.into());
    }
    let tv = Value::Object(target.clone());
    let matching: Vec<&Value> = rows.iter().filter(|r| r.get("target") == Some(&tv)).collect();
    let timer_rows: Vec<&Value> = matching.iter().copied().filter(|r| r["source"].as_str() == Some(TIMER)).collect();
    let mut by_night: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for r in &timer_rows { if let Some(n) = r["night"].as_str() { by_night.entry(n).or_default().push(*r); } }
    let now = now_secs as i64;
    let mut day = if by_night.contains_key(night_of(now).as_str()) { let (y, m, d) = Zone::local().date_at(now); days_from_civil(y, m, d) } else { due_night_days(now) };
    let mut count = 0usize;
    let stop = loop {
        let iso = day_iso(day);
        let (v, row) = night_verdict(by_night.get(iso.as_str()).map_or(&[], Vec::as_slice));
        if v != GREEN {
            break (iso, v, row.and_then(|r| r["step"].as_str()), row.and_then(|r| r["reason"].as_str()).filter(|s| !s.is_empty()).unwrap_or("no nightly run was recorded that night").to_owned());
        }
        count += 1;
        day -= 1;
    };
    let last_red = timer_rows.iter().rev().find(|r| r["verdict"].as_str() == Some(RED)).copied();
    let extra = if count > want { format!(" (a streak of {count})") } else { String::new() };
    let red_s = last_red.map(|r| format!("{} {}", r["night"].as_str().unwrap_or("?"), r["step"].as_str().unwrap_or("?"))).unwrap_or_else(|| "none".into());
    let mut streak = format!("{} of {want} consecutive green nightlies{extra}; last red: {red_s}", count.min(want));
    if let Some(w) = needed_why { streak.push_str(&format!(" [{w}]")); }
    let mut ls = vec![format!("{head}{streak}")];
    if spec.label.is_some() { ls.push(format!("  repo {}, trunk {}", root.display(), target["trunk_ref"].as_str().unwrap_or("?"))); }
    ls.push(format!("  the streak stops at {}: {}{} \u{2014} {}", stop.0, stop.1, stop.2.map(|s| format!(" at {s}")).unwrap_or_default(), stop.3));
    if let Some(r) = timer_rows.last() { ls.push(run_line("last nightly", r)); } else if spec.label.is_some() { ls.push("  last nightly: none recorded".into()); }
    if let Some(r) = matching.iter().rev().find(|r| r["source"].as_str() == Some(MANUAL)) { ls.push(run_line("last manual run", r)); }
    if spec.label.is_none() { ls.extend(shared_status_lines()); }
    (if count >= want { 0 } else { 1 }, ls, format!("{} of {want}", count.min(want)))
}

/// Execute `fab release nightly run [...]` (gen3 `fabd/releaseverb.py` + `fabd/releaserun.py`).
pub fn serve_nightly_run(settings: &ReleaseSettings, opts: &NightlyOptions, now_secs: u64) -> CliAnswer {
    let conf = match FabConf::load(settings) { Ok(c) => c, Err(e) => return CliAnswer::refuse(3, format!("fab release nightly: UNKNOWN \u{2014} {e}")) };
    let specs = match select_targets(opts, &conf, settings) { Ok(s) => s, Err(w) => return CliAnswer::refuse(2, format!("fab release nightly: {w}")) };
    let source = if opts.timer && env_var(SOURCE_ENV).as_deref() == Some(TIMER) { TIMER } else { MANUAL };
    let (mut lines, mut notes, mut codes, mut words) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for spec in &specs {
        let head = head_prefix(spec);
        let (row, rec, hist) = if let Some(why) = spec.problem.clone().or_else(|| repo_problem(spec, &conf, settings)) {
            (json!({ "verdict": UNKNOWN, "step": "source", "reason": why, "trunk": null, "host": null, "wall_s": 0, "log": null }), None, PathBuf::new())
        } else { run_one(&spec.kwargs, source, &conf, settings, now_secs) };
        let (v, step_s) = (row["verdict"].as_str().unwrap_or(UNKNOWN), row["step"].as_str().map(|s| format!(" at {s}")).unwrap_or_default());
        lines.push(format!("{head}{v}{step_s} \u{2014} {} (trunk {} on {}, {} s; log {})",
            row["reason"].as_str().unwrap_or(""), short12(row["trunk"].as_str().unwrap_or("unknown")),
            row["host"].as_str().unwrap_or("no host"), row["wall_s"].as_i64().unwrap_or(0), row["log"].as_str().unwrap_or("none")));
        if rec == Some(false) { notes.push(format!("{head}this run could not be recorded in {}, so its night reads MISSING", hist.display())); }
        codes.push(if rec == Some(false) { 3 } else { match v { GREEN => 0, RED => 1, _ => 3 } });
        words.push((spec.name.clone().unwrap_or_default(), format!("{v}{step_s}")));
    }
    if specs.iter().any(|s| s.label.is_some()) {
        lines.push(format!("fab release nightly: targets: {}", words.iter().map(|(n, w)| format!("{n} {w}")).collect::<Vec<_>>().join(", ")));
    }
    CliAnswer { lines, notes, rc: codes.into_iter().max().unwrap_or(3) }
}

/// Execute `fab release nightly [status] [...]` (gen3 `fabd/releaseread.py`).
pub fn serve_nightly_status(settings: &ReleaseSettings, opts: &NightlyOptions, now_secs: u64) -> CliAnswer {
    let conf = match FabConf::load(settings) { Ok(c) => c, Err(e) => return CliAnswer::refuse(3, format!("fab release nightly: UNKNOWN \u{2014} {e}")) };
    let specs = match select_targets(opts, &conf, settings) { Ok(s) => s, Err(w) => return CliAnswer::refuse(2, format!("fab release nightly: {w}")) };
    let (mut lines, mut codes, mut summary) = (Vec::new(), Vec::new(), Vec::new());
    for spec in &specs {
        let (code, ls, word) = target_status(spec, &conf, settings, now_secs);
        lines.extend(ls);
        codes.push(code);
        summary.push(format!("{} {word}", spec.name.clone().unwrap_or_default()));
    }
    if specs.iter().any(|s| s.label.is_some()) {
        lines.extend(shared_status_lines());
        lines.push(format!("fab release nightly: targets: {}", summary.join(", ")));
    }
    CliAnswer { lines, notes: Vec::new(), rc: codes.into_iter().max().unwrap_or(3) }
}

pub(crate) fn answer_to_output(ans: CliAnswer) -> Result<CommandOutput, ReleaseError> {
    let exit = match ans.rc { 0 => ExitCode::Ok, 1 => ExitCode::Err, 2 => ExitCode::Usage, _ => ExitCode::Blocked };
    Ok(CommandOutput::with_exit(exit, ans.lines.join("\n"), ans.notes.join("\n"), None))
}
