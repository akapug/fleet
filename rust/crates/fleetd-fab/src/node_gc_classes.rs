//! node.gc_classes: the declared classes of a node's gc pass (gen3 fabd/executors.py GC_SH, the
//! "Declared classes" block). Each class is `NAME|IDLE_DAYS|GLOB`; each match of its glob is one tree or file, past its
//! class when the newest write anywhere in it is older than IDLE_DAYS. A match that is a link, sits under or holds a
//! node.gc_never scope (each entry a shell pattern, as gen3's `case` and docker_gc's BindDirs read it, under every home,
//! raw and resolved, both directions), carries `.fab-keep` (a dangling one too), or whose tree cannot be walked is left
//! (an unreadable one reads UNKNOWN). Nothing outside the declared globs is listed. Every class reports each pass, 0
//! included; a class with no name is skipped, as gen3 skips it.
//!
//! The node's run inventory rides the same pass (`worker_inventory`, gen3 GC_SH over `$HOME/fab/logs`, `$HOME/fab/out`
//! and the hot base, `$HOME` being `<node root>/home`): old logs and stale out/ entries with gen3's live and gate holds,
//! and the hot/jobs entries no run record keys, which gen3's record-keyed gc never reaps.
//!
//! Preview only: this module lists what a pass would delete and deletes nothing. gen5 has no node-owned destructive
//! pass yet, and the apply arm waits for one that rechecks each candidate's identity, scope and holds at removal (a dry
//! list is not an apply receipt). `fabd gc-classes --dry` lists what it sees on the node running it. The hub's node.gc
//! reads neither a node's login home nor its node root: those name paths on the node, and the same paths in the hub's
//! filesystem are the hub's. The report lines are gen3's dry words.
//!
//! Past gen3: a glob that is empty, neither `~/` nor absolute, or holds `..` lists nothing, and a match that is or holds
//! a login home (resolved) is left: gen3 leaves those only because a never scope sits inside them.
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// What one dry pass over the classes found: its report lines (gen3's dry words), the trees past their idle days, the
/// bytes they hold, and the paths a pass would delete.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClassPass { pub lines: Vec<String>, pub trees: usize, pub bytes: u64, pub deleted: Vec<PathBuf> }

/// What the node pass found in the node's run inventory (gen3 GC_SH): logs and out/ entries past the hold, those held
/// live (`socket-retained`, or a `.spec` without `.exit`/`.orphaned`) or by a gate (`gate-*` logs, `.fab-gate-authority`
/// out dirs), and the record-less hot/jobs entries idle past the hold (their keys and bytes), with those left unread.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorkerGcInventory {
    pub old_logs: u64, pub stale_out: u64,
    pub held_live_logs: u64, pub held_gate_logs: u64, pub held_live_out: u64, pub held_gate_out: u64,
    pub orphan_hot: Vec<String>, pub orphan_hot_bytes: u64, pub held_unread_hot: u64,
}

fn unix_now_s(now: Option<u64>) -> u64 {
    now.unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()))
}
fn lexists(path: &Path) -> bool { std::fs::symlink_metadata(path).is_ok() }

fn real_dir(p: &Path, bound: Option<&Path>, what: &str) -> Result<PathBuf, String> {
    let meta = std::fs::symlink_metadata(p).map_err(|e| format!("{what} {} unavailable: {e}", p.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() { return Err(format!("{what} {} must be a real directory", p.display())); }
    let canon = std::fs::canonicalize(p).map_err(|e| format!("{what} {} unreadable: {e}", p.display()))?;
    if bound.is_some_and(|b| !canon.starts_with(b)) { return Err(format!("{what} {} escapes the node root", p.display())); }
    Ok(canon)
}

fn opt_real_dir(p: &Path, bound: Option<&Path>, what: &str) -> Result<Option<PathBuf>, String> {
    match std::fs::symlink_metadata(p) {
        Ok(_) => Ok(Some(real_dir(p, bound, what)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{what} {} unavailable: {e}", p.display())),
    }
}

fn read_entries(dir: &Path, what: &str) -> Result<Vec<(PathBuf, std::fs::Metadata, std::ffi::OsString)>, String> {
    std::fs::read_dir(dir).map_err(|e| format!("read {what}: {e}"))?.map(|entry| {
        let entry = entry.map_err(|e| format!("{what} entry: {e}"))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("stat {what}: {e}"))?;
        Ok((path, meta, entry.file_name()))
    }).collect()
}

/// `~/` (or a bare `~`) at the head of `pattern` as `home`.
fn under_home(pattern: &str, home: &Path) -> String {
    if pattern == "~" { return home.to_string_lossy().into_owned(); }
    match pattern.strip_prefix("~/") { Some(rest) => format!("{}/{rest}", home.to_string_lossy().trim_end_matches('/')), None => pattern.to_owned() }
}

/// bash `compgen -G` over one absolute pattern: each `/` component with a wildcard (`*`, `?`, `[`) matches the names
/// in its directory (a leading dot only by a pattern with one), the rest are taken as written; sorted as bash lists them.
fn expand(pattern: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::from("/")];
    for comp in pattern.components().skip(1) {
        let word = comp.as_os_str().to_string_lossy().into_owned();
        let mut next = Vec::new();
        for base in &found {
            if word.contains(['*', '?', '[']) {
                let Ok(dir) = std::fs::read_dir(base) else { continue };
                let mut names: Vec<String> = dir.flatten().map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| (!n.starts_with('.') || word.starts_with('.')) && crate::steps::glob_matches(n, &word)).collect();
                names.sort();
                next.extend(names.into_iter().map(|n| base.join(n)));
            } else {
                let p = base.join(&word);
                if lexists(&p) { next.push(p); }
            }
        }
        found = next;
    }
    found
}

/// The never scopes: each node.gc_never entry under each home, as written (a shell pattern) and resolved, trailing `/`
/// trimmed (gen3: NEV_V and NEV_R; docker_gc BindDirs: kept and its realpath).
fn never_forms(never: &[String], homes: &[&Path]) -> Vec<String> {
    let mut forms = Vec::new();
    for entry in never.iter().filter(|g| !g.is_empty()) {
        let bases: Vec<Option<&Path>> = if entry == "~" || entry.starts_with("~/") { homes.iter().map(|h| Some(*h)).collect() } else { vec![None] };
        for base in bases {
            let raw = base.map_or_else(|| entry.clone(), |h| under_home(entry, h));
            let kept = raw.trim_end_matches('/').to_owned();
            let real = resolve_pattern(&kept);
            forms.push(kept);
            forms.push(real);
        }
    }
    forms
}

/// A never pattern with its literal head resolved: the components before the first wildcard one are canonicalized (a
/// link above the scope reads as its target), the rest kept as written. gen3's `realpath -e` of a pattern fails and
/// keeps the raw form, so a wildcard scope under a linked home read only raw there; here it reads resolved too.
fn resolve_pattern(pattern: &str) -> String {
    let path = Path::new(pattern);
    let comps: Vec<Component<'_>> = path.components().collect();
    let cut = comps.iter().position(|c| c.as_os_str().to_string_lossy().contains(['*', '?', '['])).unwrap_or(comps.len());
    let head: PathBuf = comps[..cut].iter().collect();
    let Ok(real) = std::fs::canonicalize(&head) else { return pattern.to_owned() };
    let tail: PathBuf = comps[cut..].iter().collect();
    if tail.as_os_str().is_empty() { real.to_string_lossy().into_owned() } else { real.join(tail).to_string_lossy().into_owned() }
}

/// Is `path` (its raw or resolved form) inside a never scope, or does it hold one (gen3 `case "$P/" in $NV/*` and
/// `case "$NV/" in "$P"/*`, for P and PR against NV and NVR)? A scope's pattern matches across `/`, as a `case` does.
fn covered(path: &str, real: &str, forms: &[String]) -> bool {
    [path, real].iter().any(|p| {
        let p_slash = format!("{}/", p.trim_end_matches('/'));
        forms.iter().any(|f| crate::docker_gc::fnmatch_case(&p_slash, &format!("{f}/*")) || format!("{f}/").starts_with(&p_slash))
    })
}

/// The newest write anywhere in `path` (seconds), its apparent bytes, or None when any of it cannot be read.
fn newest_and_size(path: &Path) -> Option<(u64, u64)> {
    let meta = path.symlink_metadata().ok()?;
    let stamp = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let (mut newest, mut bytes) = (stamp, if meta.is_dir() { 0 } else { meta.len() });
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).ok()? {
            let (n, b) = newest_and_size(&entry.ok()?.path())?;
            newest = newest.max(n);
            bytes = bytes.saturating_add(b);
        }
    }
    Some((newest, bytes))
}

/// One dry pass of `classes` (`NAME|IDLE_DAYS|GLOB` each) in `home` (the node login's: `~/`), sparing every `never`
/// pattern read under each of `homes`, at `now` (seconds; None: the clock). It deletes nothing.
pub fn class_pass(classes: &[String], never: &[String], home: &Path, homes: &[&Path], now: Option<u64>) -> ClassPass {
    let now = unix_now_s(now);
    let forms = never_forms(never, homes);
    let all_homes: Vec<&Path> = homes.iter().copied().chain(std::iter::once(home)).collect();
    let homes_real: Vec<PathBuf> = all_homes.iter().map(|h| std::fs::canonicalize(h).unwrap_or_else(|_| h.to_path_buf())).collect();
    let mut out = ClassPass::default();
    for line in classes.iter().filter(|l| !l.is_empty()) {
        let mut parts = line.splitn(3, '|');
        let (name, days, glob) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if name.is_empty() { continue; }
        let Some(days) = Some(days).filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse::<u64>().ok()) else {
            out.lines.push(format!("class {name}: UNKNOWN idle_days '{days}'; nothing freed"));
            continue;
        };
        let pattern = PathBuf::from(under_home(glob, home));
        if glob.is_empty() || !pattern.is_absolute() || pattern.components().any(|c| c == Component::ParentDir) {
            out.lines.push(format!("class {name}: UNKNOWN glob '{glob}' is not a ~/ or absolute path free of ..; nothing freed"));
            continue;
        }
        let (mut class_bytes, mut class_trees) = (0u64, 0usize);
        for path in expand(&pattern) {
            if path.symlink_metadata().map_or(true, |m| m.file_type().is_symlink()) { continue; }
            let Ok(real) = std::fs::canonicalize(&path) else {
                out.lines.push(format!("class {name}: UNKNOWN scope {}; left", path.display()));
                continue;
            };
            if homes_real.iter().any(|h| h.starts_with(&real)) || all_homes.iter().any(|h| h.starts_with(&path)) {
                out.lines.push(format!("class {name}: UNKNOWN {} holds a login home; left", path.display()));
                continue;
            }
            if covered(&path.to_string_lossy(), &real.to_string_lossy(), &forms) || lexists(&path.join(".fab-keep")) { continue; }
            let Some((newest, bytes)) = newest_and_size(&path) else {
                out.lines.push(format!("class {name}: UNKNOWN {} unreadable; left", path.display()));
                continue;
            };
            if now.saturating_sub(newest) <= days.saturating_mul(86_400) { continue; }
            out.trees += 1;
            out.lines.push(format!("class {name}: [DRY] would delete {}", path.display()));
            class_bytes = class_bytes.saturating_add(bytes);
            class_trees += 1;
            out.deleted.push(path);
        }
        out.bytes = out.bytes.saturating_add(class_bytes);
        out.lines.push(format!("class {name}: [DRY] would free {class_bytes} bytes in {class_trees} tree(s)"));
    }
    out.lines.push(format!("classes: {} tree(s) past their idle days", out.trees));
    out
}

/// The node pass over the run inventory under `root` (the node root: logs in `home/fab/logs`, out/ in `home/fab/out`), the
/// hot base `hot` (None: `root/hot`; gen3's FAB_HOT_BASE), keeping `days` (gen3 `-mtime +DAYS`), at `now` (seconds;
/// None: the clock). Read in this filesystem only: run it on the node. A root, logs or out/ that is missing, a link, or
/// escapes the root fails closed; nothing is deleted.
pub fn worker_inventory(root: &Path, hot: Option<&Path>, days: u64, now: Option<u64>) -> Result<WorkerGcInventory, String> {
    use std::fs;
    let root = real_dir(root, None, "node root")?;
    let logs_dir = real_dir(&root.join("home/fab/logs"), Some(&root), "logs")?;
    let out_dir = real_dir(&root.join("home/fab/out"), Some(&root), "out/")?;
    let (hot_path, hot_bound) = match hot { Some(h) => (h.to_path_buf(), None), None => (root.join("hot"), Some(root.as_path())) };
    let hot_dir = opt_real_dir(&hot_path, hot_bound, "hot base")?;
    let jobs_dir = match hot_dir.as_deref() {
        Some(hot) => opt_real_dir(&hot.join("jobs"), Some(hot), "hot/jobs")?,
        None => None,
    };
    let now = unix_now_s(now);
    let cutoff = days.saturating_add(1).saturating_mul(86_400);
    let is_old = |meta: &fs::Metadata| -> Result<bool, String> {
        let mt = meta.modified().map_err(|e| format!("mtime unreadable: {e}"))?.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        Ok(now.saturating_sub(mt) >= cutoff)
    };
    let is_live = |key: &str| -> bool {
        if crate::path_segment(key).is_err() { return true; }
        if jobs_dir.as_deref().is_some_and(|jobs| lexists(&jobs.join(key).join("socket-retained"))) { return true; }
        lexists(&logs_dir.join(format!("{key}.spec"))) && !lexists(&logs_dir.join(format!("{key}.exit"))) && !lexists(&logs_dir.join(format!("{key}.orphaned")))
    };
    let mut inv = WorkerGcInventory::default();
    let mut stack = vec![logs_dir.clone()];
    while let Some(dir) = stack.pop() {
        for (path, meta, name) in read_entries(&dir, "logs")? {
            if meta.file_type().is_symlink() { continue; }
            if meta.is_dir() { stack.push(path); continue; }
            if !meta.is_file() || !is_old(&meta)? { continue; }
            let Some(name) = name.to_str() else { continue };
            if name.starts_with("gate-") { inv.held_gate_logs += 1; continue; }
            if is_live(name.rsplit_once('.').map_or(name, |(stem, _)| stem)) { inv.held_live_logs += 1; continue; }
            inv.old_logs += 1;
        }
    }
    for (path, meta, name) in read_entries(&out_dir, "out/")? {
        if !is_old(&meta)? { continue; }
        let Some(name) = name.to_str() else { continue };
        if meta.is_dir() && lexists(&path.join(".fab-gate-authority")) { inv.held_gate_out += 1; continue; }
        if is_live(name) { inv.held_live_out += 1; continue; }
        inv.stale_out += 1;
    }
    // Record-less hot/jobs entries: a key with any run record is the records' to reap (above, and gen3's record path);
    // one with none, no claim (a running job's `claims/<key>`, made at its start and removed at its end), and no
    // socket-retained, idle past the hold, is reapable. Listed only.
    if let Some(jobs) = jobs_dir.as_deref() {
        let mut recorded = std::collections::BTreeSet::new();
        for entry in fs::read_dir(&logs_dir).map_err(|e| format!("read logs: {e}"))? {
            let entry = entry.map_err(|e| format!("log entry: {e}"))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some((stem, _)) = name.rsplit_once('.') {
                recorded.insert(stem.to_owned());
            }
            recorded.insert(name.split('.').next().unwrap_or(name).to_owned());
        }
        let mut found: Vec<(String, u64)> = Vec::new();
        for entry in fs::read_dir(jobs).map_err(|e| format!("read hot/jobs: {e}"))? {
            let entry = entry.map_err(|e| format!("hot/jobs entry: {e}"))?;
            let Some(key) = entry.file_name().to_str().map(str::to_owned) else { continue };
            // On a separate hot mount this is GC's own custody, not a job or a reap candidate.
            if key == ".gc-quarantine" { continue; }
            let path = entry.path();
            if fs::symlink_metadata(&path).map_or(true, |m| m.file_type().is_symlink() || !m.is_dir()) { continue; }
            if crate::path_segment(&key).is_err() || recorded.contains(&key) { continue; }
            if lexists(&root.join("claims").join(&key)) || lexists(&path.join("socket-retained")) { continue; }
            let Some((newest, bytes)) = newest_and_size(&path) else { inv.held_unread_hot += 1; continue };
            if now.saturating_sub(newest) < cutoff { continue; }
            found.push((key, bytes));
        }
        found.sort();
        inv.orphan_hot_bytes = found.iter().map(|(_, b)| *b).fold(0u64, u64::saturating_add);
        inv.orphan_hot = found.into_iter().map(|(k, _)| k).collect();
    }
    Ok(inv)
}

/// The node pass's report lines for `inv` (gen3's dry words for logs and out/, then the record-less hot/jobs entries).
pub fn inventory_lines(inv: &WorkerGcInventory) -> Vec<String> {
    vec![
        format!("DRY would-delete {} old logs, {} stale out/ entries", inv.old_logs, inv.stale_out),
        format!(
            "DRY would-delete {} record-less hot/jobs dir(s), {} bytes{}{}", inv.orphan_hot.len(), inv.orphan_hot_bytes,
            if inv.orphan_hot.is_empty() { String::new() } else { format!(": {}", inv.orphan_hot.join(" ")) },
            if inv.held_unread_hot > 0 { format!(" ({} left unread: UNKNOWN)", inv.held_unread_hot) } else { String::new() },
        ),
    ]
}

/// gen3 defaults.json node.gc_never; its node.gc_classes default is empty.
pub const DEFAULT_NEVER: [&str; 4] = ["~/.fab", "~/.fleet", "~/.config", "~/.ssh"];

/// node.gc_classes and node.gc_never as `get` reads them (a policy map), gen3's defaults where unset. Each must be a list
/// of strings, as gen3's policy holds them.
pub fn classes_and_never<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Result<(Vec<String>, Vec<String>), String> {
    let list = |key: &str, default: &[&str]| -> Result<Vec<String>, String> {
        match get(key) {
            None | Some(Value::Null) => Ok(default.iter().map(|s| (*s).to_owned()).collect()),
            Some(Value::Array(items)) => items.iter().map(|v| v.as_str().map(str::to_owned).ok_or_else(|| format!("policy.{key} must be a list of strings"))).collect(),
            Some(_) => Err(format!("policy.{key} must be a list of strings")),
        }
    };
    Ok((list("node.gc_classes", &[])?, list("node.gc_never", &DEFAULT_NEVER)?))
}

/// FABD_JSON as fabd itself reads it (daemon::apply_settings_doc: the `service` block, the `policy` block over it, then
/// top-level keys over both), so the dry pass reads the policy the daemon runs: a key set in only one block is read from
/// that block, and a value fabd would refuse is refused here too.
pub fn policy_file(doc: &Value) -> Result<crate::FabConfig, String> {
    let mut cfg = crate::FabConfig::default();
    crate::daemon::apply_settings_doc(&mut cfg, doc)?;
    Ok(cfg)
}

/// Scan only in the filesystem namespace of the local dry command.
fn local_preview(login_home: Option<&str>, classes: &[String], never: &[String]) -> ClassPass {
    let Some(home) = login_home.filter(|h| !h.is_empty()).map(Path::new) else {
        return ClassPass { lines: vec!["classes: UNKNOWN, no local login home; nothing listed".into()], ..ClassPass::default() };
    };
    if !home.is_dir() {
        return ClassPass { lines: vec![format!("classes: UNKNOWN, local login home {} is not a readable directory; nothing listed", home.display())], ..ClassPass::default() };
    }
    class_pass(classes, never, home, &[home], None)
}

/// The command's usage. Every `[--FLAG WORD]` in it takes a value (tests/node_gc_classes.rs reads the flags from here).
pub const USAGE: &str = "usage: fabd gc-classes --dry [--home DIR] [--policy FABD_JSON] [--root NODE_ROOT [--hot DIR] [--days N]]";

/// The word after a value flag. One that ends argv, is empty, or is another flag is refused with the usage: a flag
/// given no value never falls back to its default.
fn value_of(flag: &str, next: Option<&String>) -> Result<String, String> {
    next.filter(|v| !v.is_empty() && !v.starts_with("--")).cloned().ok_or_else(|| format!("fabd gc-classes: {flag} needs a value\n{USAGE}"))
}

fn load_policy(path: Option<&str>) -> Result<crate::FabConfig, String> {
    let doc: Value = match path {
        None => Value::Null,
        Some(p) => {
            let bytes = fleetd_infra::fs::read_regular(Path::new(p)).map_err(|e| format!("policy unreadable: {e}"))?;
            serde_json::from_slice(&bytes).map_err(|e| format!("policy unreadable: {e}"))?
        }
    };
    policy_file(&doc).map_err(|e| format!("policy refused: {e}"))
}

/// `fabd gc-classes --dry [--home DIR] [--policy FABD_JSON] [--root NODE_ROOT [--hot DIR] [--days N]]`: the node's gc pass
/// on this box, dry. The classes, never scopes and keep days come from FABD_JSON as fabd reads it (policy_file), gen3's
/// defaults without one, and a policy fabd would refuse is refused; DIR defaults to $HOME. With --root, the run inventory
/// under NODE_ROOT (hot base DIR, default NODE_ROOT/hot), keeping N days (default the policy's node.gc_keep_days, else
/// gen3's 7). Without --dry it refuses: there is no destructive pass to run.
pub fn cmd(argv: &[String]) -> i32 {
    let (mut dry, mut home, mut policy) = (false, std::env::var("HOME").ok(), None::<String>);
    let (mut root, mut hot, mut days) = (None::<String>, None::<String>, None::<String>);
    let mut args = argv.iter();
    while let Some(a) = args.next() {
        let taken = match a.as_str() {
            "--dry" => { dry = true; Ok(()) }
            "--home" => value_of(a, args.next()).map(|v| home = Some(v)),
            "--policy" => value_of(a, args.next()).map(|v| policy = Some(v)),
            "--root" => value_of(a, args.next()).map(|v| root = Some(v)),
            "--hot" => value_of(a, args.next()).map(|v| hot = Some(v)),
            "--days" => value_of(a, args.next()).map(|v| days = Some(v)),
            other => Err(format!("fabd gc-classes: unknown argument {other}\n{USAGE}")),
        };
        if let Err(why) = taken { eprintln!("{why}"); return 2; }
    }
    if !dry { eprintln!("fabd gc-classes: only --dry runs; fleet 0.1 has no destructive class pass"); return 2; }
    // A named policy that cannot be read refuses: gen3's defaults would list against classes it never declared.
    let cfg = match load_policy(policy.as_deref()) {
        Ok(cfg) => cfg,
        Err(e) => { eprintln!("fabd gc-classes: {e}"); return 1; }
    };
    let days = match days.as_deref().map(str::parse::<u64>) {
        None => cfg.gc_keep_days,
        Some(Ok(d)) => d,
        Some(Err(_)) => { eprintln!("fabd gc-classes: --days must be a whole number\n{USAGE}"); return 2; }
    };
    let mut unknown = false;
    match root.as_deref() {
        None if hot.is_some() => { eprintln!("fabd gc-classes: --hot needs --root\n{USAGE}"); return 2; }
        None => println!("inventory: not read (no --root)"),
        Some(r) => match worker_inventory(Path::new(r), hot.as_deref().map(Path::new), days, None) {
            Ok(inv) => { println!("== fab gc (keep last {days}d) =="); for line in inventory_lines(&inv) { println!("{line}"); } }
            Err(e) => { println!("inventory: UNKNOWN, {e}; nothing listed"); unknown = true; }
        },
    }
    let pass = match classes_and_never(|k| cfg.extra.get(k)) {
        Ok((classes, never)) => local_preview(home.as_deref(), &classes, &never),
        Err(e) => ClassPass { lines: vec![format!("classes: UNKNOWN, {e}; nothing listed")], ..ClassPass::default() },
    };
    for line in &pass.lines { println!("{line}"); }
    i32::from(unknown || pass.lines.iter().any(|l| l.starts_with("classes: UNKNOWN")))
}
