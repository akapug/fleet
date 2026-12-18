//! It writes, under `<global>/.state/rulehost/`:
//! - `door-index/scopes.json`: the registry's first-match table, stamped with `registry.json`'s
//!   `(exists, mtime_ns, size, ino)` and a monotonic `generation`, so the reader never parses the
//!   registry itself and can tell a changed registry from a stale table;
//! - `door-index/<scope_key>/manifest.json` + its immutable `gen-<n>.json` bundle: the route
//!   vocabulary, the `act.edit.*` globs, and one bucket per route of the entries that declare it
//!   (`{id, line, pinned, sensor_cells, steer, latch_slug}`), read by `door.store_routes` /
//!   `door.store_entries` (`facts/lane_stop.rs`) through [`crate::door_store`];
//! - `gloss.json`: `{route: best gloss}` for `store.gloss` (`meld-first`), the best-ranked
//!   (confidence, then recency) glossed entry per route over the whole shared store.
//!
//! Rounds repeat: every scope is skipped when its store files, rules, adopted dir and the scopes
//! generation are unchanged, and a bundle whose content did not move is never rewritten. The
//! publisher is mounted on the resident look clock next to the plan-pace/cap snapshots
//! (`facts::capacity_hubcost`), never on a hook call's path; a one-shot hook process does not run it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fleetd_infra::crypto::blake2b_hex;
use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_store::store_model::{self, ScopedFile, StoreEntry, StoreRoot};
use serde_json::{json, Map, Value};

pub const SNAPSHOT_VERSION: i64 = 1;

const SENSOR_ROUTE: &str = "sensor.";
const PROMPT_ROUTE: &str = "arrival.prompt";

/// One round's outcome. Errors are kept, never raised: an unwritten snapshot ages out and its
/// reader goes cold, which is the same answer a failed Python round left.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// The generation of the scopes table this round published (or re-used), None when it did not read.
    pub scopes_generation: Option<u64>,
    /// Scope bundles written this round.
    pub scopes_published: usize,
    /// Scope bundles skipped as unchanged.
    pub scopes_skipped: usize,
    /// Whether `gloss.json` was rewritten this round.
    pub gloss_written: bool,
    /// A scope bundle whose write failed.
    pub scopes_failed: usize,
    /// Store inputs that existed and would not read, by scope (`None` is the global scope).
    pub unread: Vec<(Option<String>, String)>,
}

pub fn door_index_root(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("rulehost").join("door-index")
}

/// `<global>/.state/rulehost/gloss.json`, the map `store.gloss` reads for `meld-first`.
pub fn gloss_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("rulehost").join("gloss.json")
}

/// `hashlib.blake2b(data, digest_size=8).hexdigest()`, the 16-lowercase-hex key both sides share.
fn blake2b_8_hex(data: &[u8]) -> String {
    blake2b_hex(data, 8)
}

pub fn scope_key(project: Option<&str>, adopted: &str, rules: &BTreeSet<String>) -> String {
    // Python `json.dumps(..., sort_keys=True)` orders the keys adopted < project < rules; serde_json
    // spells each string as json.dumps(ensure_ascii=False) does for the path/rule text involved
    // (quotes and backslashes escaped, control chars \u00XX, non-ASCII left whole) and writes
    // compact separators. The rules are inserted in sorted order, de-duplicated, empties dropped.
    let doc = json!({
        "adopted": adopted,
        "project": project.unwrap_or(""),
        "rules": rules.iter().filter(|r| !r.is_empty()).collect::<Vec<_>>(),
    });
    let canon = serde_json::to_string(&doc).unwrap_or_default();
    blake2b_8_hex(canon.as_bytes())
}

/// CPython `home._slug_path(path)`: `/` becomes `-`, then anything outside `[A-Za-z0-9-]` becomes `-`.
fn slug_path(path: &str) -> String {
    path.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '-' })
        .collect()
}

pub fn adopted_dir(global_dir: &Path, environ: &BTreeMap<String, String>) -> String {
    if let Some(v) = environ
        .get("FLEET_ADOPTED_DIR")
        .or_else(|| environ.get("MELD_ADOPTED_DIR"))
        .filter(|s| !s.is_empty())
    {
        return v.clone();
    }
    let user_home = global_dir
        .parent()
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if user_home.is_empty() {
        return String::new();
    }
    Path::new(&user_home)
        .join(".claude")
        .join("projects")
        .join(slug_path(&user_home))
        .join("memory")
        .to_string_lossy()
        .into_owned()
}

pub fn scope_rules(global_dir: &Path, settings: &BTreeMap<String, Value>) -> BTreeSet<String> {
    let mut rules = BTreeSet::new();
    if let Some(arr) = settings.get("door.rules").and_then(Value::as_array) {
        for r in arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
            rules.insert(r.to_string());
        }
    }
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&global_dir.join("local-names.json")) {
        if let Ok(doc) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(arr) = doc.get("door-rules").and_then(Value::as_array) {
                for r in arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    rules.insert(r.to_string());
                }
            }
        }
    }
    rules
}

/// What the clock mounts: one round at the wall clock now, with this process's environment.
/// `bones.snapshot_publish.enabled` is the caller's switch (the look clock reads it once) and the
/// clock's own cadence (`bones.snapshot_publish_s`, at most 50 s) is this round's cadence, so a
/// round here always publishes.
pub fn publish_due(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Report {
    let now = fleetd_infra::time::UtcTimestamp::now()
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .unwrap_or(0.0);
    let environ: BTreeMap<String, String> = std::env::vars().collect();
    publish(global_dir, settings, &environ, now)
}

/// One publish round: the scopes table, then the global scope and every registered project's
/// scope, then the gloss map. `now` is epoch seconds.
pub fn publish(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    now: f64,
) -> Report {
    let mut report = Report::default();
    let rules = scope_rules(global_dir, settings);
    let adopted = adopted_dir(global_dir, environ);
    let Some((scopes_gen, table)) = publish_scopes(global_dir) else {
        return report;
    };
    report.scopes_generation = Some(scopes_gen);

    let mut targets: Vec<Option<String>> = vec![None];
    let mut seen = BTreeSet::new();
    for (_prefix, name) in &table {
        if seen.insert(name.clone()) {
            targets.push(Some(name.clone()));
        }
    }

    let mut base: Option<Loaded> = None;
    // The held-scope memo is bounded by this round's scopes, not a count: a count under the registry's scope total
    // evicted every round and the skip never held.
    let mut round_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for (idx, project) in targets.iter().enumerate() {
        let loaded = load_rows(global_dir, environ, project.as_deref(), now, base.as_ref());
        for path in &loaded.unread {
            report.unread.push((project.clone(), path.clone()));
        }
        // Nothing read and something unread: keep the previous bundle rather than replace a good
        // index with an empty one (a door note that cannot see the store must not read "no rule").
        if !loaded.unread.is_empty() && loaded.rows().is_empty() {
            continue;
        }
        let key = scope_key(project.as_deref(), &adopted, &rules);
        let dir = door_index_root(global_dir).join(&key);
        round_dirs.insert(dir.clone());
        match publish_scope(
            &dir,
            project.as_deref(),
            &loaded,
            &rules,
            &adopted,
            scopes_gen,
            now,
        ) {
            ScopeOutcome::Published => report.scopes_published += 1,
            ScopeOutcome::Skipped => report.scopes_skipped += 1,
            ScopeOutcome::Failed => report.scopes_failed += 1,
        }
        // The gloss is one global view (project None, no scope fence), built on the round that
        // already read the global roots.
        if idx == 0 && publish_gloss(global_dir, &loaded, &rules) {
            report.gloss_written = true;
        }
        if idx == 0 {
            base = Some(loaded);
        }
    }
    let index_root = door_index_root(global_dir);
    with_memo(|m| m.scopes_by_dir.retain(|dir, _| !dir.starts_with(&index_root) || round_dirs.contains(dir)));
    report
}

thread_local! {
    /// Store parses (`rows_of`) this thread ran: an unchanged round must run none (gate 2's read rate).
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Loaded {
    /// Loaded on first use: a scope and gloss whose files did not move never pay the load. The load
    /// reads through the store's stat-keyed parsed-file cache (`rows_of_read_shared`, the JIT lens's
    /// read), so the scopes of one round share each settled file's parse instead of each reading it.
    rows: std::cell::OnceCell<Vec<Arc<StoreEntry>>>,
    scoped: Vec<ScopedFile>,
    roots: Vec<StoreRoot>,
    unread: Vec<String>,
    global_dir: PathBuf,
    now: f64,
}

impl Loaded {
    fn rows(&self) -> &[Arc<StoreEntry>] {
        self.rows.get_or_init(|| {
            PARSES.with(|c| c.set(c.get() + 1));
            let racy = fleetd_store::store_jit::racy_s(&self.global_dir);
            store_model::rows_of_read_shared(&self.global_dir, &self.roots, &self.scoped, racy, self.now).rows
        })
    }
}

/// Whether two walks found the same files under the same roots (the memo's change test).
fn same_files(a: &[ScopedFile], b: &[ScopedFile]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.root_idx == y.root_idx && x.sig == y.sig)
}

fn load_rows(
    global_dir: &Path,
    environ: &BTreeMap<String, String>,
    project: Option<&str>,
    now: f64,
    base: Option<&Loaded>,
) -> Loaded {
    let roots: Vec<StoreRoot> = store_model::scoped_roots(global_dir, environ, project);
    let (mut scoped, mut unread) = match base {
        Some(base) if project.is_some() && roots.starts_with(&base.roots) => {
            let offset = base.roots.len();
            let (mut extra, extra_unread) = store_model::scoped_walk(&roots[offset..]);
            for file in &mut extra {
                file.root_idx += offset;
            }
            let mut scoped = base.scoped.clone();
            scoped.extend(extra);
            let mut unread = base.unread.clone();
            unread.extend(extra_unread.iter().map(|u| u.named()));
            (scoped, unread)
        }
        _ => {
            let (files, unread) = store_model::scoped_walk(&roots);
            (files, unread.iter().map(|u| u.named()).collect())
        }
    };
    // One coherent list: a root that appeared between the two walks is still read next round.
    scoped.retain(|f| f.root_idx < roots.len());
    unread.sort();
    unread.dedup();
    Loaded { rows: std::cell::OnceCell::new(), scoped, roots, unread, global_dir: global_dir.to_path_buf(), now }
}

// ---------------------------------------------------------------- memo

/// Per global dir: the registry stamp, the scope table and the published generation.
type ScopesMemo = (Stamp, Vec<(String, String)>, u64);

#[derive(Default)]
struct Memo {
    /// Per global dir: the registry stamp, the scope table and the published generation.
    scopes: BTreeMap<PathBuf, ScopesMemo>,
    scopes_by_dir: BTreeMap<PathBuf, HeldScope>,
    /// Per global dir: the store files and rules the gloss was built from.
    gloss: BTreeMap<PathBuf, (Vec<ScopedFile>, BTreeSet<String>)>,
}

/// Keep a per-path memo bounded: a hundred globals in one process is a test's shape, not a front's.
fn hold<K: Ord + Clone, V>(map: &mut BTreeMap<K, V>, key: K, value: V) {
    const MAX: usize = 64;
    if map.len() >= MAX && !map.contains_key(&key) {
        if let Some(oldest) = map.keys().next().cloned() {
            map.remove(&oldest);
        }
    }
    map.insert(key, value);
}

/// What one scope last published, so a round with nothing moved can skip it without reading its bundle.
struct HeldScope {
    files: Vec<ScopedFile>,
    rules: BTreeSet<String>,
    adopted: String,
    scopes_gen: u64,
    bundle: PathBuf,
}

static MEMO: Mutex<Option<Memo>> = Mutex::new(None);

fn with_memo<T>(f: impl FnOnce(&mut Memo) -> T) -> T {
    let mut held = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    f(held.get_or_insert_with(Memo::default))
}

type Stamp = (bool, Option<u64>, Option<u64>, Option<u64>);

fn registry_stamp(global_dir: &Path) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    match fs::metadata(global_dir.join("registry.json")) {
        Ok(meta) => (
            true,
            meta.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64),
            Some(meta.len()),
            Some(meta.ino()),
        ),
        Err(_) => (false, None, None, None),
    }
}

fn stamp_matches(doc: &Value, stamp: &Stamp) -> bool {
    doc.get("registry_exists").and_then(Value::as_bool) == Some(stamp.0)
        && doc.get("registry_mtime_ns").and_then(Value::as_u64) == stamp.1
        && doc.get("registry_size").and_then(Value::as_u64) == stamp.2
        && doc.get("registry_ino").and_then(Value::as_u64) == stamp.3
}

// ---------------------------------------------------------------- scopes.json

fn publish_scopes(global_dir: &Path) -> Option<(u64, Vec<(String, String)>)> {
    let path = door_index_root(global_dir).join("scopes.json");
    let stamp = registry_stamp(global_dir);
    let table = fleetd_store::scope_table(global_dir);

    if let Some((held_stamp, held_table, gen)) = with_memo(|m| m.scopes.get(global_dir).cloned()) {
        if held_stamp == stamp && held_table == table && path.is_file() {
            return Some((gen, table));
        }
    }

    let previous = read_json(&path);
    let prev_gen = previous
        .as_ref()
        .and_then(|d| d.get("generation"))
        .and_then(Value::as_u64);
    let rows: Vec<Value> = table
        .iter()
        .map(|(prefix, project)| json!({"prefix": prefix, "project": project}))
        .collect();
    if let Some(prev) = &previous {
        if let Some(gen) = prev_gen {
            if prev.get("version").and_then(Value::as_i64) == Some(SNAPSHOT_VERSION)
                && prev.get("scopes") == Some(&Value::Array(rows.clone()))
                && stamp_matches(prev, &stamp)
            {
                with_memo(|m| hold(&mut m.scopes, global_dir.to_path_buf(), (stamp, table.clone(), gen)));
                return Some((gen, table));
            }
        }
    }

    // No generation on disk (wiped or corrupt): a clock floor puts the rebuilt table above any
    // generation the warm reader may have counted, so it is not read as cold until the registry moves.
    let now = fleetd_infra::time::UtcTimestamp::now()
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .unwrap_or(0.0);
    let gen = match prev_gen {
        Some(g) => g + 1,
        None => (now * 1_000_000.0) as u64,
    };
    let doc = json!({
        "version": SNAPSHOT_VERSION,
        "generation": gen,
        "registry_exists": stamp.0,
        "registry_mtime_ns": stamp.1,
        "registry_size": stamp.2,
        "registry_ino": stamp.3,
        "scopes": rows,
    });
    write_json(&path, &doc).ok()?;
    with_memo(|m| hold(&mut m.scopes, global_dir.to_path_buf(), (stamp, table.clone(), gen)));
    Some((gen, table))
}

// ---------------------------------------------------------------- one scope

enum ScopeOutcome {
    Published,
    Skipped,
    Failed,
}

fn publish_scope(
    dir: &Path,
    project: Option<&str>,
    loaded: &Loaded,
    rules: &BTreeSet<String>,
    adopted: &str,
    scopes_gen: u64,
    now: f64,
) -> ScopeOutcome {
    if with_memo(|m| {
        m.scopes_by_dir.get(dir).is_some_and(|held| {
            same_files(&held.files, &loaded.scoped)
                && held.rules == *rules
                && held.adopted == adopted
                && held.scopes_gen == scopes_gen
                && held.bundle.is_file()
        })
    }) {
        return ScopeOutcome::Skipped;
    }

    let built = build_scope(project, loaded.rows(), &loaded.roots, rules, scopes_gen, now);
    let manifest_path = dir.join("manifest.json");
    let previous = read_json(&manifest_path);
    let prev_gen = previous
        .as_ref()
        .and_then(|d| d.get("generation"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if prev_gen > 0 {
        if let Some(prev) = previous
            .as_ref()
            .and_then(|d| d.get("bundle").and_then(Value::as_str).map(str::to_string))
            .filter(|name| safe_bundle_name(name))
            .and_then(|name| {
                let bundle = dir.join(&name);
                read_json(&bundle).map(|doc| (bundle, doc))
            })
        {
            let (prev_bundle, mut prev_core) = prev;
            if let Some(obj) = prev_core.as_object_mut() {
                obj.remove("generation");
            }
            if prev_core == built.core {
                with_memo(|m| {
                    m.scopes_by_dir.insert(
                        dir.to_path_buf(),
                        HeldScope {
                            files: loaded.scoped.clone(),
                            rules: rules.clone(),
                            adopted: adopted.to_string(),
                            scopes_gen,
                            bundle: prev_bundle,
                        },
                    )
                });
                return ScopeOutcome::Skipped;
            }
        }
    }

    let gen = prev_gen + 1;
    let bundle_name = format!("gen-{gen}.json");
    let mut bundle = built.core;
    if let Some(obj) = bundle.as_object_mut() {
        obj.insert("generation".into(), json!(gen));
    }
    let manifest = json!({
        "version": SNAPSHOT_VERSION,
        "scope_key": dir.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        "generation": gen,
        "scopes_generation": scopes_gen,
        "bundle": bundle_name,
        "watched_dirs": built.watched_dirs,
        "missing_root_paths": built.missing_root_paths,
        "missing_root_parents": built.missing_root_parents,
        "next_expiry_epoch": built.next_expiry_epoch,
    });
    if write_json(&dir.join(&bundle_name), &bundle).is_err()
        || write_json(&manifest_path, &manifest).is_err()
    {
        return ScopeOutcome::Failed;
    }
    // Keep the current and the previous generation so an in-flight reader finishes cleanly.
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("gen-")
                && name.ends_with(".json")
                && name != bundle_name
                && name != format!("gen-{}.json", gen.saturating_sub(1))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    with_memo(|m| {
        m.scopes_by_dir.insert(
                        dir.to_path_buf(),
                        HeldScope {
                files: loaded.scoped.clone(),
                rules: rules.clone(),
                adopted: adopted.to_string(),
                scopes_gen,
                bundle: dir.join(&bundle_name),
            },
        )
    });
    ScopeOutcome::Published
}

struct BuiltScope {
    core: Value,
    watched_dirs: Vec<String>,
    missing_root_paths: Vec<String>,
    missing_root_parents: Vec<String>,
    next_expiry_epoch: Option<f64>,
}

fn build_scope(
    project: Option<&str>,
    rows: &[Arc<StoreEntry>],
    roots: &[StoreRoot],
    rules: &BTreeSet<String>,
    scopes_gen: u64,
    now: f64,
) -> BuiltScope {
    struct Row {
        id: String,
        confidence: f64,
        recency: f64,
        line: String,
        moments: Vec<String>,
        sensor_cells: Vec<String>,
        pinned: bool,
    }
    let mut kept: Vec<Row> = Vec::new();
    for e in rows {
        if !e.injects_into(project, true) {
            continue;
        }
        if !fleetd_store::store_resolve::jit_candidate(e) || store_model::expired(e, now) {
            continue;
        }
        let declared = store_model::routes(&e.keywords);
        let cells: Vec<String> = declared
            .iter()
            .filter(|r| r.starts_with(SENSOR_ROUTE))
            .cloned()
            .collect();
        let moments: BTreeSet<String> = if cells.is_empty() {
            declared
        } else {
            let rest: BTreeSet<String> = declared
                .iter()
                .filter(|r| !r.starts_with(SENSOR_ROUTE))
                .cloned()
                .collect();
            if rest.is_empty() {
                BTreeSet::from([PROMPT_ROUTE.to_string()])
            } else {
                rest
            }
        };
        kept.push(Row {
            id: e.id.clone(),
            confidence: e.confidence,
            recency: store_model::recency(if e.last_updated.is_empty() {
                &e.stated_ts
            } else {
                &e.last_updated
            }),
            line: entry_line_full(e),
            moments: moments.into_iter().collect(),
            pinned: rules.contains(&e.id) && cells.is_empty(),
            sensor_cells: cells,
        });
    }

    let mut buckets: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, row) in kept.iter().enumerate() {
        for moment in &row.moments {
            buckets.entry(moment.clone()).or_default().push(i);
        }
    }
    let mut edit_routes = BTreeSet::new();
    for (route, idxs) in buckets.iter_mut() {
        if route.starts_with("act.edit.") {
            edit_routes.insert(route.clone());
        }
        let (mut sensed, mut pinned, mut rest) = (Vec::new(), Vec::new(), Vec::new());
        for &i in idxs.iter() {
            if !kept[i].sensor_cells.is_empty() {
                sensed.push(i);
            } else if kept[i].pinned {
                pinned.push(i);
            } else {
                rest.push(i);
            }
        }
        rest.sort_by(|&a, &b| {
            kept[b]
                .confidence
                .total_cmp(&kept[a].confidence)
                .then_with(|| kept[b].recency.total_cmp(&kept[a].recency))
        });
        sensed.extend(pinned);
        sensed.extend(rest);
        *idxs = sensed;
    }
    let buckets_json: Map<String, Value> = buckets
        .iter()
        .map(|(route, idxs)| {
            let items: Vec<Value> = idxs
                .iter()
                .map(|&i| {
                    let row = &kept[i];
                    let steer = format!("door.store.{}", row.id);
                    json!({
                        "id": row.id,
                        "line": row.line,
                        "pinned": row.pinned,
                        "sensor_cells": row.sensor_cells,
                        "steer": steer,
                        "latch_slug": pk_slug(&steer),
                    })
                })
                .collect();
            (route.clone(), Value::Array(items))
        })
        .collect();
    let routes: Vec<&String> = buckets.keys().collect();
    let next_expiry_epoch = rows
        .iter()
        .filter(|e| e.injects_into(project, true))
        .map(|e| e.valid_until.trim())
        .filter(|v| !v.is_empty())
        .filter_map(fleetd_store::time::iso_epoch)
        .filter(|t| *t > now)
        .fold(f64::INFINITY, f64::min);
    let (watched_dirs, missing_root_paths, missing_root_parents) = watch_targets(roots);
    BuiltScope {
        core: json!({
            "version": SNAPSHOT_VERSION,
            "scopes_generation": scopes_gen,
            "routes": routes,
            "edit_routes": edit_routes,
            "buckets": buckets_json,
        }),
        watched_dirs,
        missing_root_paths,
        missing_root_parents,
        next_expiry_epoch: next_expiry_epoch.is_finite().then_some(next_expiry_epoch),
    }
}

fn watch_targets(roots: &[StoreRoot]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut watched = BTreeSet::new();
    let mut missing = BTreeSet::new();
    let mut parents = BTreeSet::new();
    for root in roots {
        for dir in root.dirs() {
            if dir.is_dir() {
                watched.insert(dir);
            } else {
                missing.insert(dir.clone());
                let mut parent = dir.parent();
                while let Some(p) = parent {
                    if p.is_dir() {
                        parents.insert(p.to_path_buf());
                        break;
                    }
                    parent = p.parent();
                }
            }
        }
    }
    let names = |set: BTreeSet<PathBuf>| set.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
    (names(watched), names(missing), names(parents))
}

// ---------------------------------------------------------------- gloss.json

/// Publish the flat `{route: gloss}` map `store.gloss` reads.
fn publish_gloss(global_dir: &Path, loaded: &Loaded, rules: &BTreeSet<String>) -> bool {
    let files = &loaded.scoped;
    let path = gloss_path(global_dir);
    if with_memo(|m| {
        m.gloss
            .get(global_dir)
            .is_some_and(|(f, r)| same_files(f, files) && r == rules)
            && path.is_file()
    }) {
        return false;
    }
    let mut best: BTreeMap<String, (f64, f64, String)> = BTreeMap::new();
    for e in loaded.rows() {
        if !fleetd_store::store_resolve::jit_candidate(e) || e.gloss.trim().is_empty() {
            continue;
        }
        let declared = store_model::routes(&e.keywords);
        if declared.iter().any(|r| r.starts_with(SENSOR_ROUTE)) {
            continue;
        }
        let recency = store_model::recency(if e.last_updated.is_empty() {
            &e.stated_ts
        } else {
            &e.last_updated
        });
        for route in declared {
            let rank = (e.confidence, recency);
            let slot = best
                .entry(route)
                .or_insert((f64::NEG_INFINITY, f64::NEG_INFINITY, String::new()));
            if rank > (slot.0, slot.1) {
                *slot = (rank.0, rank.1, e.gloss.trim().to_string());
            }
        }
    }
    let doc: Map<String, Value> = best
        .into_iter()
        .map(|(route, (_, _, gloss))| (route, Value::String(gloss)))
        .collect();
    let ok = write_json(&path, &Value::Object(doc)).is_ok();
    if ok {
        with_memo(|m| hold(&mut m.gloss, global_dir.to_path_buf(), (files.to_vec(), rules.clone())));
    }
    ok
}

// ---------------------------------------------------------------- helpers

fn entry_line_full(e: &StoreEntry) -> String {
    let prov = if e.status == store_model::STATUS_PROVISIONAL {
        "[provisional] "
    } else {
        ""
    };
    let body = {
        let gloss = e.gloss.trim();
        if gloss.is_empty() {
            e.statement.as_str()
        } else {
            gloss
        }
    };
    if e.entry_type == "capability" {
        return format!("{prov}TOOL {body}");
    }
    let tag = crate::pinned::line_tag(&e.entry_type, e.confidence);
    let sep = if tag.is_empty() { "" } else { " " };
    format!("{prov}{tag}{sep}{}: {body}", e.id)
}

/// `pk.slug(s, cap=60)`: the latch name's slug, the same as the old hook's latch path.
fn pk_slug(s: &str) -> String {
    let replaced: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect();
    let low = replaced.trim_matches('-').to_lowercase();
    let cut: String = low.chars().take(60).collect();
    if cut.is_empty() {
        "default".to_string()
    } else {
        cut
    }
}

/// A manifest's bundle name is one plain file name: never a path out of the scope dir.
fn safe_bundle_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

fn read_json(path: &Path) -> Option<Value> {    match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(_) => None,
    }
}

fn write_json(path: &Path, doc: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(doc).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| std::io::Error::other(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct Scratch {
        root: PathBuf,
        global: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "door-index-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&root);
            let global = root.join("home").join(".fleet").join("_global");
            fs::create_dir_all(&global).unwrap();
            Self { root, global }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn now() -> f64 {
        1_800_000_000.0
    }

    fn environ() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn entry(dir: &Path, id: &str, confidence: f64, gloss: &str, keywords: &str, extra: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(format!("prior-{id}.md")),
            format!(
                "---\nname: prior-{id}\nmetadata:\n  type: prior\n  id: {id}\n  statement: {id} holds.\n  \
                 gloss: {gloss}\n  confidence: {confidence:.2}\n  load_class: jit\n  status: live\n  \
                 keywords: {keywords}\n  stated_ts: 2026-11-01T00:00:00Z\n{extra}---\n\n{id} holds.\n"
            ),
        )
        .unwrap();
    }

    fn settings(rules: &[&str]) -> BTreeMap<String, Value> {
        let mut s = BTreeMap::new();
        s.insert("door.rules".to_string(), json!(rules));
        s
    }

    #[test]
    fn scope_key_is_the_canonical_key() {
        let rules: BTreeSet<String> = ["b-rule".to_string(), "a-rule".to_string()].into_iter().collect();
        // Independently computed with CPython:
        // json.dumps({"adopted": "/h/.claude/projects/-h/memory", "project": "demo", "rules": ["a-rule", "b-rule"]},
        //            sort_keys=True, separators=(",", ":"))
        // then hashlib.blake2b(canon.encode(), digest_size=8).hexdigest().
        assert_eq!(scope_key(Some("demo"), "/h/.claude/projects/-h/memory", &rules), "0894dc38af4528ab");
        // The rule set is a set: order and repeats cannot move the key.
        let other: BTreeSet<String> = ["a-rule".to_string(), "b-rule".to_string(), "a-rule".to_string()].into_iter().collect();
        assert_eq!(scope_key(Some("demo"), "/h/.claude/projects/-h/memory", &other), "0894dc38af4528ab");
        // The global scope is the empty project.
        assert_ne!(scope_key(None, "/h/.claude/projects/-h/memory", &rules), "0894dc38af4528ab");
    }

    #[test]
    fn publishes_scopes_bundles_and_gloss() {
        let s = Scratch::new("publish");
        fs::write(
            s.global.join("registry.json"),
            json!({"projects": {"demo": {"name": "demo", "path": "/srv/demo"}}}).to_string(),
        )
        .unwrap();
        entry(&s.global.join("premises"), "push-guard", 0.10, "Check the branch first.", "route:act.cmd.git.push, push", "");
        entry(&s.global.join("premises"), "push-helper", 0.90, "Push carefully.", "route:act.cmd.git.push", "");
        entry(&s.global.join("premises"), "edit-rule", 0.50, "", "route:act.edit.rust/**, rust", "");
        entry(&s.global.join("heuristics"), "sensor-rule", 0.80, "Sensor speaks.", "route:sensor.land.main.broken, route:act.spawn", "");
        let project_dir = s.root.join("home").join(".fleet").join("demo");
        entry(&project_dir.join("premises"), "demo-own", 0.70, "Only demo.", "route:act.fleet.demo", "  project: demo\n");

        let settings = settings(&["push-guard"]);
        let report = publish(&s.global, &settings, &environ(), now());
        let scopes_gen = report.scopes_generation.expect("scopes published");

        let scopes = read_json(&door_index_root(&s.global).join("scopes.json")).unwrap();
        assert_eq!(scopes["version"], json!(SNAPSHOT_VERSION));
        assert_eq!(scopes["generation"], json!(scopes_gen));
        assert_eq!(scopes["registry_exists"], json!(true));
        assert_eq!(
            scopes["scopes"],
            json!([
                {"prefix": "/srv/demo-wt", "project": "demo"},
                {"prefix": "/srv/demo", "project": "demo"},
            ])
        );

        let adopted = adopted_dir(&s.global, &environ());
        let rules = scope_rules(&s.global, &settings);
        let global_key = scope_key(None, &adopted, &rules);
        let global_dir = door_index_root(&s.global).join(&global_key);
        let manifest = read_json(&global_dir.join("manifest.json")).unwrap();
        assert_eq!(manifest["scope_key"], json!(global_key));
        assert_eq!(manifest["scopes_generation"], json!(scopes_gen));
        let bundle = read_json(&global_dir.join(manifest["bundle"].as_str().unwrap())).unwrap();
        assert_eq!(bundle["generation"], manifest["generation"]);
        assert_eq!(bundle["scopes_generation"], json!(scopes_gen));
        let routes: Vec<&str> = bundle["routes"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(routes.contains(&"act.cmd.git.push"), "{routes:?}");
        assert!(routes.contains(&"act.edit.rust/**"), "{routes:?}");
        assert!(routes.contains(&"act.spawn"), "{routes:?}");
        assert_eq!(bundle["edit_routes"], json!(["act.edit.rust/**"]));
        // Pinned first even at the lower confidence, then the rest by (confidence, recency) descending.
        let push: Vec<&str> = bundle["buckets"]["act.cmd.git.push"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["id"].as_str())
            .collect();
        assert_eq!(push, ["push-guard", "push-helper"]);
        assert_eq!(bundle["buckets"]["act.cmd.git.push"][0]["pinned"], json!(true));
        assert_eq!(bundle["buckets"]["act.cmd.git.push"][1]["pinned"], json!(false));
        assert_eq!(bundle["buckets"]["act.cmd.git.push"][0]["line"], json!("PRIOR 0.10 push-guard: Check the branch first."));
        assert_eq!(bundle["buckets"]["act.spawn"][0]["sensor_cells"], json!(["sensor.land.main.broken"]));

        // The project scope is fenced: demo's own entry speaks there, not in the global scope.
        let demo_key = scope_key(Some("demo"), &adopted, &rules);
        let demo_manifest = read_json(&door_index_root(&s.global).join(&demo_key).join("manifest.json")).unwrap();
        let demo_bundle = read_json(&door_index_root(&s.global).join(&demo_key).join(demo_manifest["bundle"].as_str().unwrap())).unwrap();
        assert!(demo_bundle["buckets"]["act.fleet.demo"].as_array().is_some_and(|a| !a.is_empty()));
        assert!(bundle["buckets"].get("act.fleet.demo").is_none());

        // gloss.json: the best-ranked gloss per route, flat as `store.gloss` reads it.
        let gloss = read_json(&gloss_path(&s.global)).unwrap();
        assert_eq!(gloss["act.cmd.git.push"], json!("Push carefully."));
        assert_eq!(gloss["act.edit.rust/**"], Value::Null);
    }

    #[test]
    fn a_second_round_writes_nothing() {
        let s = Scratch::new("repeat");
        fs::write(s.global.join("registry.json"), json!({"projects": {}}).to_string()).unwrap();
        entry(&s.global.join("premises"), "one-rule", 0.5, "One.", "route:act.fleet.one", "");
        let settings = settings(&[]);
        let first = publish(&s.global, &settings, &environ(), now());
        assert_eq!(first.scopes_published, 1, "{first:?}");
        let manifest_path = door_index_root(&s.global)
            .join(scope_key(None, &adopted_dir(&s.global, &environ()), &scope_rules(&s.global, &settings)))
            .join("manifest.json");
        let before = read_json(&manifest_path).unwrap();

        let second = publish(&s.global, &settings, &environ(), now());
        assert_eq!(second.scopes_published, 0, "{second:?}");
        assert_eq!(second.scopes_skipped, 1, "{second:?}");
        assert!(!second.gloss_written);
        assert_eq!(read_json(&manifest_path).unwrap(), before);
    }

    /// An unchanged round reads stats only; a changed store file is parsed again.
    #[test]
    fn an_unchanged_round_parses_no_store_file() {
        let s = Scratch::new("noparse");
        fs::write(
            s.global.join("registry.json"),
            json!({"projects": {"demo": {"name": "demo", "path": "/srv/demo"}}}).to_string(),
        )
        .unwrap();
        entry(&s.global.join("premises"), "one-rule", 0.5, "One.", "route:act.fleet.one", "");
        let settings = settings(&[]);
        let parses = || PARSES.with(std::cell::Cell::get);
        publish(&s.global, &settings, &environ(), now());
        let before = parses();
        let second = publish(&s.global, &settings, &environ(), now());
        assert_eq!(second.scopes_published, 0, "{second:?}");
        assert_eq!(parses(), before, "an unchanged round parsed the store: {second:?}");

        entry(&s.global.join("premises"), "two-rule", 0.5, "Two.", "route:act.fleet.two", "");
        let third = publish(&s.global, &settings, &environ(), now());
        assert!(parses() > before, "a changed store file was not parsed: {third:?}");
        assert!(third.scopes_published >= 1, "{third:?}");
    }

    /// The live registry held 290 projects (291 scopes) against a memo bound of 64: every round
    /// evicted most held scopes, so the skip never held and every round loaded them all again.
    #[test]
    fn an_unchanged_round_loads_nothing_past_the_memo_bound() {
        let s = Scratch::new("manyscopes");
        let projects: Map<String, Value> = (0..70)
            .map(|i| (format!("p{i}"), json!({"name": format!("p{i}"), "path": format!("/srv/p{i}")})))
            .collect();
        fs::write(s.global.join("registry.json"), json!({"projects": projects}).to_string()).unwrap();
        entry(&s.global.join("premises"), "one-rule", 0.5, "One.", "route:act.fleet.one", "");
        let settings = settings(&[]);
        let loads = || PARSES.with(std::cell::Cell::get);
        let first = publish(&s.global, &settings, &environ(), now());
        assert!(first.scopes_published + first.scopes_skipped > 64, "{first:?}");
        let before = loads();
        let second = publish(&s.global, &settings, &environ(), now());
        assert_eq!(second.scopes_published, 0, "{second:?}");
        assert_eq!(loads(), before, "an unchanged round past the memo bound loaded the store: {second:?}");
    }

    #[test]
    fn a_registry_change_bumps_the_scopes_generation() {
        let s = Scratch::new("registry");
        fs::write(s.global.join("registry.json"), json!({"projects": {}}).to_string()).unwrap();
        let settings = settings(&[]);
        let first = publish(&s.global, &settings, &environ(), now()).scopes_generation.unwrap();
        fs::write(
            s.global.join("registry.json"),
            json!({"projects": {"demo": {"name": "demo", "path": "/srv/demo"}}}).to_string(),
        )
        .unwrap();
        let second = publish(&s.global, &settings, &environ(), now()).scopes_generation.unwrap();
        assert!(second > first, "{second} !> {first}");
        let scopes = read_json(&door_index_root(&s.global).join("scopes.json")).unwrap();
        assert_eq!(scopes["generation"], json!(second));
        assert_eq!(scopes["scopes"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_door_rules_change_moves_the_scope_key() {
        let s = Scratch::new("rules");
        fs::write(s.global.join("registry.json"), json!({"projects": {}}).to_string()).unwrap();
        entry(&s.global.join("premises"), "one-rule", 0.5, "One.", "route:act.fleet.one", "");
        let before = scope_key(None, "", &scope_rules(&s.global, &settings(&[])));
        let after = scope_key(None, "", &scope_rules(&s.global, &settings(&["one-rule"])));
        assert_ne!(before, after);
    }

    #[test]
    fn the_warm_door_store_reads_the_published_scope() {
        let s = Scratch::new("warm");
        fs::write(s.global.join("registry.json"), json!({"projects": {}}).to_string()).unwrap();
        entry(&s.global.join("premises"), "push-guard", 0.10, "Check the branch first.", "route:act.cmd.git.push", "");
        let settings = settings(&["push-guard"]);
        let report = publish(&s.global, &settings, &environ(), now());
        let service = crate::door_store::DoorStoreWarmService::start(crate::door_store::DoorStoreConfig::default()).unwrap();
        let root = door_index_root(&s.global);
        assert_eq!(service.warm_root(&root), 1);
        let key = scope_key(None, &adopted_dir(&s.global, &environ()), &scope_rules(&s.global, &settings));
        match service.read_scope(&root.join(key), true) {
            crate::door_store::ScopeRead::Ok(snap) => {
                assert!(snap.routes.iter().any(|r| r == "act.cmd.git.push"));
                assert_eq!(snap.scopes_generation, report.scopes_generation.unwrap());
                assert_eq!(snap.buckets["act.cmd.git.push"][0]["id"], json!("push-guard"));
            }
            other => panic!("expected a warm scope, got {other:?}"),
        }
    }

    #[test]
    fn adopted_dir_is_the_structural_memory_store() {
        let global = PathBuf::from("/srv/owner/.fleet/_global");
        assert_eq!(
            adopted_dir(&global, &environ()),
            "/srv/owner/.claude/projects/-srv-owner/memory"
        );
        let mut env = BTreeMap::new();
        env.insert("FLEET_ADOPTED_DIR".to_string(), "/tmp/adopted".to_string());
        assert_eq!(adopted_dir(&global, &env), "/tmp/adopted");
    }
}
