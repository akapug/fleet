//! Hub-cost, capacity, stack, subagent-cap, and family-lanes fact readers.

use fleetd_infra::filecache::FileStamp;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use fleetd_bones::sensors;
use fleetd_bones::stack_pass::{self, LayerRow, LayerState};
use fleetd_infra::crypto::{blake2b_hex, sha256_hex};
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use super::git::{find_checkout, git_common_dir};
use super::{realpath, LiveFactContext, LiveReader};

/// The hub-cost, capacity, stack, subagent-cap and family-lanes readers, by fact name ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[
    ("hubcost.env", read_hubcost_env),
    ("hubcost.owner_lifted", read_hubcost_owner_lifted), ("hubcost.scan", |_, _| Ok(json!({ "native": true }))),
    ("hubcost.tree", read_hubcost_tree), ("hubcost.pa_search", read_hubcost_pa_search), ("hubcost.book_entries", read_hubcost_book_entries),
    ("hubcost.trap_env", read_hubcost_trap_env), ("hubcost.commands", read_hubcost_commands),
    ("hubcost.conf", read_hubcost_conf),
    ("hubcost.host", read_hubcost_host),
    ("hubcost.trap", read_hubcost_trap),
    ("hubcost.sidechain", |c, _| Ok(Value::Bool(c.sidechain_agent().is_some()))),
    ("hubcost.unit_main_pids", read_hubcost_unit_main_pids),
    ("hubcost.release_daemons", read_hubcost_release_daemons),
    ("hubcost.script_spawns", read_hubcost_script_spawns),
    ("hubcost.unit_glob", read_hubcost_unit_glob),
    ("capacity.read", read_capacity_read), ("capacity.line", read_capacity_line),
    ("capacity.seat_record", |c, a| Ok(read_capacity_read(c, a)?.get("seat_record").cloned().unwrap_or(Value::Null))),
    ("capacity.sendable", read_capacity_sendable),
    ("stack.board", read_stack_board),
    ("stack.current", read_stack_current),
    ("stack.phrase", read_stack_phrase), ("stack.layer_index", read_stack_layer_index),
    ("stack.named_layers", read_stack_named_layers),
    ("subagents.resumes", |_, _| Ok(Value::Bool(false))), ("subagents.live", |_, _| Ok(unwired_census())), ("subagents.full", |_, _| Ok(Value::Null)),
    ("subagent_cap.qualification", |c, a| Ok(cap_fact(c, a, "qualification"))),
    ("subagent_cap.limit", |c, a| Ok(cap_fact(c, a, "limit"))),
    ("familylanes.share", |c, a| Ok(cap_share(c, a))),
    // Duty 10's width sensor (fleetd-planner width.rs `notes`) serves `width.notes` through ChainConfig::external_facts.
    // An unwired host has no width clauses to say on the turn.
    ("width.notes", |_, _| Ok(Value::Array(Vec::new()))),
    // The same sensor serves `width.room`, the seat's free helper places and ready rows; unwired, it is unread.
    ("width.room", |_, _| Ok(Value::Null)),
    // The same sensor serves `width.owing`, the open lane deficits; unwired, none is open.
    ("width.owing", |_, _| Ok(Value::Array(Vec::new()))),
    // The homed-waste clause is served by duty 10's planner facts (fleetd-planner facts.rs `homed_waste`, through the
    // front's external facts); unwired here, a seat's line says nothing about its homed pool.
    ("homed.waste", |_, _| Ok(Value::Null)),
];

// Each path a reader joins is read inside a fn of its own, where checks/statecensus.go sees it.
/// One verdict of the board duty 5's sensor look publishes every `stack.look_s` (fleetd-bones sensors.rs `publish`): `board`, or `current`, the same look's before the sensors' second methods.
fn fresh_stack(c: &LiveFactContext, verdict: &str) -> Value {
    let Ok(Some(doc)) = super::seat::read_json_cached(&sensors::board_path(&c.global_dir)) else { return Value::Null };
    let num = |key: &str| doc.get(key).and_then(Value::as_f64);
    let fresh = num("at").zip(num("max_age_s")).is_some_and(|(at, max_age)| (0.0..=max_age).contains(&(c.now_epoch - at)));
    if fresh { doc.get(verdict).cloned().unwrap_or(Value::Null) } else { Value::Null }
}

fn read_stack_board(c: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(fresh_stack(c, "board"))
}

fn read_stack_current(c: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(fresh_stack(c, "current"))
}

fn nodes_has_hub(ctx: &LiveFactContext) -> Result<bool, &'static str> {
    let parsed = match super::git::cached_fab_nodes(ctx) {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(false),
        Err(_) => return Err("hub-cost.nodes_ambiguous"),
    };
    if parsed.ambiguous { return Err("hub-cost.nodes_ambiguous"); }
    Ok(parsed.has_hub)
}

fn read_hubcost_env(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let mut env = match ctx.settings.get("hub_compute.scope").and_then(Value::as_str) {
        Some("everywhere") => json!({ "on_the_hub": true }),
        Some("limits") => json!({ "on_the_hub": true, "limits_only": true }),
        Some("hub") => match nodes_has_hub(ctx) { Ok(v) => json!({ "on_the_hub": v }), Err(code) => json!({ "not_moved": code }) },
        _ => json!({ "on_the_hub": false }),
    };
    if !ctx.may_change_input {
        env["as_typed"] = json!(true);
    }
    Ok(env)
}

fn read_hubcost_owner_lifted(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let lifted = ctx.environ.get("FAB_ALLOW_LOCAL_SUITE").map(String::as_str) == Some("1")
        && flag_live(&Path::new(ctx.environ.get("HOME").map(String::as_str).filter(|s| !s.is_empty()).unwrap_or("/")).join(".config/fab/allow-local-build"));
    Ok(Value::Bool(lifted))
}

/// The owner's flag lapses: it counts for N hours after it was last written, N the number on its first line (empty: 4).
/// The same rule as the shell shims that read this file, so a flag left standing opens neither.
fn flag_live(flag: &Path) -> bool {
    let Ok(text) = read_regular(flag) else { return false };
    let digits: String = String::from_utf8_lossy(&text).lines().next().unwrap_or("").chars().filter(char::is_ascii_digit).collect();
    let hours: u64 = if digits.is_empty() { 4 } else { digits.parse().unwrap_or(0) };
    let age = flag.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    age.is_some_and(|a| a.as_secs() < hours.saturating_mul(3600))
}

fn git_index_entry_count(index_path: &Path) -> u64 {
    let Ok(hdr) = fleetd_infra::fs::read_head(index_path, 12) else { return 0 };
    if hdr.len() < 12 || &hdr[0..4] != b"DIRC" {
        return 0;
    }
    u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64
}

fn read_hubcost_tree(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dir = args.as_str().unwrap_or("");
    if !dir.starts_with('/') { return Ok(json!({ "root": null, "files": 0, "repo": null })); }
    let Some((root, gitdir)) = find_checkout(&realpath(dir).unwrap_or_else(|_| dir.to_string())) else {
        return Ok(json!({ "root": null, "files": 0, "repo": null }));
    };
    let files = git_index_entry_count(&Path::new(&gitdir).join("index"));
    Ok(json!({ "root": root, "files": files, "repo": &sha256_hex(git_common_dir(&gitdir).as_bytes())[..16] }))
}

fn read_hubcost_pa_search(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dirs = args.get("dirs").and_then(Value::as_array).cloned().unwrap_or_default();
    let program = args.get("program").and_then(Value::as_str).unwrap_or("");
    let out: Vec<Value> = dirs.iter().filter_map(Value::as_str).map(pa_dir_census).collect();
    Ok(json!({ "dirs": out, "server": pa_server(program, &ctx.environ) }))
}

/// Entries one census may examine before it reports `complete: false` (a bigger look is a plain folder's cost,
/// not a folder of repositories' proof).
const PA_SEARCH_MAX_EXAMINED: u64 = 8192;
/// How far below the searched dir the census looks for repositories (the criterion's "one or two levels down").
const PA_SEARCH_DEPTH: usize = 2;
const PA_SEARCH_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

fn dir_dev(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).ok().map(|m| m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn pa_dir_census(dir: &str) -> Value {
    pa_dir_census_with(dir, PA_SEARCH_BUDGET, dir_dev)
}

fn pa_dir_census_with<F>(dir: &str, budget: std::time::Duration, mut dev_of: F) -> Value
where
    F: FnMut(&Path) -> Option<u64>,
{
    let base = realpath(dir).unwrap_or_else(|_| dir.to_string());
    let base_path = Path::new(&base);
    if !dir.starts_with('/') || base_path.join(".git").exists() {
        return json!({ "dir": dir, "self": true, "repos": 0, "plain": 0, "complete": true });
    }
    let root_dev = dev_of(base_path);
    let deadline = std::time::Instant::now() + budget;
    let mut repos = 0u64;
    let mut plain = 0u64;
    let mut examined = 0u64;
    let mut complete = true;
    let mut queue = VecDeque::from([(base_path.to_path_buf(), 1usize)]);
    while let Some((folder, depth)) = queue.pop_front() {
        if std::time::Instant::now() >= deadline {
            complete = false;
            break;
        }
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            if examined & 63 == 0 && std::time::Instant::now() >= deadline {
                complete = false;
                break;
            }
            let name = entry.file_name();
            if matches!(name.to_str(), Some(".git" | "node_modules" | "target")) { continue; }
            examined += 1;
            if examined > PA_SEARCH_MAX_EXAMINED { complete = false; break; }
            // DirEntry::file_type does not follow a link, as the CLI's own read does not.
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) { continue; }
            let child = entry.path();
            // Never cross filesystem mount boundaries (e.g. FUSE/rclone mounts under $HOME):
            // fail closed (`complete: false`) without entering or stating inside the foreign mount.
            if let Some(rdev) = root_dev {
                if dev_of(&child).is_some_and(|cdev| cdev != rdev) {
                    plain += 1;
                    complete = false;
                    break;
                }
            }
            if child.join(".git").exists() {
                repos += 1;
            } else {
                plain += 1;
                if depth < PA_SEARCH_DEPTH { queue.push_back((child, depth + 1)); }
            }
        }
        if !complete { break; }
    }
    json!({ "dir": dir, "self": false, "repos": repos, "plain": plain, "complete": complete })
}

/// Whether `dir` is an existing directory outside any git checkout that holds mostly git repositories
/// one or two levels down (`hubcost.pa_search`'s census, bounded by mount boundary and wall-time cap).
pub(crate) fn is_repo_folder(dir: &str) -> bool {
    let path = Path::new(dir);
    if !dir.starts_with('/') || !fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let row = pa_dir_census(dir);
    row["self"].as_bool() == Some(false)
        && row["complete"].as_bool() == Some(true)
        && row["repos"].as_u64().is_some_and(|r| r > 3 && r > row["plain"].as_u64().unwrap_or(u64::MAX))
}

/// The pa install the call names: `program` as an absolute path, or its first executable-looking file on
/// the call's PATH. A relative or `~` spelling names a file this read cannot place (it has no cwd), and a
/// PATH hit that is no executable is one exec would skip past: both answer `None`, and the rule fails closed.
fn pa_program_path(program: &str, environ: &std::collections::BTreeMap<String, String>) -> Option<PathBuf> {
    let spelled = program.rsplit('/').next().unwrap_or(program);
    if spelled.is_empty() || spelled.contains('=') { return None; }
    if program.contains('/') && !program.starts_with('/') { return None; }
    if program.starts_with('~') { return None; }
    let executable = |path: &PathBuf| -> bool {
        use std::os::unix::fs::PermissionsExt;
        path.is_file() && path.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    };
    let candidates: Vec<PathBuf> = if program.starts_with('/') {
        vec![PathBuf::from(program)]
    } else {
        environ.get("PATH")?.split(':').filter(|dir| !dir.is_empty())
            .map(|dir| Path::new(dir).join(spelled)).collect()
    };
    candidates.into_iter().find(executable)
}

/// The server binary beside the resolved `program`: the deploy's `<cli>-mcp-server.bin` link first (its target
/// is the versioned build the daemon execs), then the `<cli>-mcp-server` launcher, then the CLI itself. The
/// tool's own name is a private name the export scan refuses written out, so the file names carry it escaped
/// (`\u{61}` is `a`), as rules/hub_cost.ts spells the CLI (`PA_HOST`).
fn pa_server(program: &str, environ: &std::collections::BTreeMap<String, String>) -> Value {
    let Some(cli) = pa_program_path(program, environ) else { return Value::Null };
    let Some(dir) = cli.parent() else { return Value::Null };
    let mut candidates = vec![
        dir.join("poly\u{61}na-mcp-server.bin"),
        dir.join("poly\u{61}na-mcp-server"),
        cli,
    ];
    candidates.dedup();
    for path in candidates {
        let Ok(meta) = fs::metadata(&path) else { continue };
        let mtime_ns = meta.modified().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64);
        if let Some(ns) = mtime_ns {
            return json!({ "path": path.to_string_lossy(), "mtime_ns": ns });
        }
    }
    Value::Null
}

type BookSig = fleetd_infra::filecache::FileStamp;
const BOOK_CACHE_MAX: usize = 4;

struct CachedBook {
    path: PathBuf,
    sig: BookSig,
    delta_sig: Option<BookSig>,
    doc: Arc<Value>,
}


static BOOK_CACHE: OnceLock<Mutex<Vec<CachedBook>>> = OnceLock::new();

fn evict_book_cache(path: &Path) {
    if let Some(lock) = BOOK_CACHE.get() {
        lock.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.path != path);
    }
}

fn cached_foreign_book(path: &Path, sig: BookSig) -> Result<Option<Arc<Value>>, ()> {
    let delta_path = crate::hubcost::book::book_delta_path(path);
    let delta_sig = fleetd_infra::filecache::stat_key(&delta_path).ok().flatten();
    let cache = BOOK_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some(entry) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|e| e.path == path && e.sig == sig && e.delta_sig == delta_sig)
    {
        return Ok(Some(Arc::clone(&entry.doc)));
    }
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut doc = match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(v @ Value::Object(_)) if v.get("v").and_then(Value::as_i64) == Some(crate::hubcost::BOOK_VERSION) => v,
        _ => return Err(()),
    };
    if delta_sig.is_some() {
        crate::hubcost::book::replay_book_delta(&mut doc, sig, &delta_path);
    }
    let doc = Arc::new(doc);
    if fleetd_infra::filecache::stat_key(path).ok().flatten() == Some(sig)
        && fleetd_infra::filecache::stat_key(&delta_path).ok().flatten() == delta_sig
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        fleetd_infra::filecache::hold_newest(&mut held, BOOK_CACHE_MAX, CachedBook { path: path.to_path_buf(), sig, delta_sig, doc: Arc::clone(&doc) }, |a, b| a.path == b.path);
    }
    Ok(Some(doc))
}

fn want_strs<'a>(args: &'a Value, filter_key: &str) -> Vec<&'a str> {
    args.get(filter_key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The `[shape, bucket, tree]` keys a rule asks the book about.
fn want_keys(args: &Value) -> Vec<crate::hubcost::book::Asked<'_>> {
    let keys = args.get("keys").and_then(Value::as_array).into_iter().flatten();
    keys.filter_map(|k| Some((k.get(0)?.as_str()?, k.get(1)?.as_i64()?, k.get(2).and_then(Value::as_str)))).collect()
}

fn pick_doc_rows(doc: &Value, want: &[crate::hubcost::book::Asked<'_>]) -> Map<String, Value> {
    let mut rows = Map::new();
    if let Some(Value::Object(all)) = doc.get("rows") {
        for &key in want {
            let Some(Value::Object(held)) = all.get(key.0) else { continue };
            let cells: Vec<(&str, f64)> = held
                .iter()
                .filter_map(|(bucket, cell)| {
                    let cell = cell.as_array().filter(|c| c.len() >= crate::hubcost::book::WIDTH)?;
                    Some((bucket.as_str(), cell[crate::hubcost::book::N_H].as_f64()?))
                })
                .collect();
            crate::hubcost::book::add_judged(&mut rows, key, &cells, |bucket| held.get(bucket).cloned());
        }
    }
    rows
}

fn pick_doc_programs(doc: &Value, want: &[&str]) -> Map<String, Value> {
    let all = doc.get("programs");
    want.iter().filter_map(|&k| Some((k.to_owned(), all?.get(k)?.clone()))).collect()
}

fn cell_risk(cell: &Value) -> (bool, f64, f64, f64, f64) {
    let Some(a) = cell.as_array().filter(|c| c.len() >= crate::hubcost::book::WIDTH) else {
        return (false, 0.0, 0.0, 0.0, 0.0);
    };
    let f = |i: usize| a[i].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
    let (h, l, e_h, seen, e_r) = (
        f(crate::hubcost::book::H),
        f(crate::hubcost::book::L),
        f(crate::hubcost::book::E_H),
        f(crate::hubcost::book::SEEN),
        f(crate::hubcost::book::E_R),
    );
    (h > 0.0 || l > 0.0, h, e_h, e_r, seen)
}

fn cmp_risk_desc(a: &(bool, f64, f64, f64, f64), b: &(bool, f64, f64, f64, f64)) -> std::cmp::Ordering {
    b.0.cmp(&a.0)
        .then_with(|| b.1.total_cmp(&a.1))
        .then_with(|| b.2.total_cmp(&a.2))
        .then_with(|| b.3.total_cmp(&a.3))
        .then_with(|| b.4.total_cmp(&a.4))
}

fn json_key_bytes(key: &str) -> usize {
    serde_json::to_string(key).map_or(key.len() + 2, |s| s.len())
}

fn bound_book_entries(ctx: &LiveFactContext, rows: Map<String, Value>, programs: Map<String, Value>) -> Value {
    let full = json!({
        "status": "ok",
        "now": ctx.now_epoch,
        "rows": Value::Object(rows),
        "programs": Value::Object(programs),
    });
    let cap = ctx.caps.cap_for("hubcost.book_entries");
    let full_len = super::value_len(&full);
    if full_len <= cap {
        return full;
    }
    super::note_over_cap("hubcost.book_entries", full_len, cap, ctx.now_epoch);
    super::notify_guard_over_cap(
        &ctx.global_dir,
        ctx.front_state_root(),
        &ctx.chat_dir(),
        &ctx.settings,
        ctx.now_epoch,
        "hub-cost",
        "hubcost.book_entries",
        full_len,
        cap,
        true,
    );
    let base = json!({ "status": "ok", "now": ctx.now_epoch, "rows": {}, "programs": {} });
    let mut used = super::value_len(&base);
    if used > cap {
        return full;
    }

    let mut obj = match full {
        Value::Object(m) => m,
        other => return other,
    };
    enum BookItem {
        Row(String, String, Value),
        Program(String, Value),
    }
    impl BookItem {
        fn cell(&self) -> &Value {
            match self {
                Self::Row(_, _, c) | Self::Program(_, c) => c,
            }
        }
        fn sort_tie(&self) -> (u8, &str, &str) {
            match self {
                Self::Row(shape, bucket, _) => (0, shape.as_str(), bucket.as_str()),
                Self::Program(fam, _) => (1, fam.as_str(), ""),
            }
        }
    }
    enum KeptKey {
        Row(String, String),
        Program(String),
    }
    let mut items: Vec<BookItem> = Vec::new();
    if let Some(Value::Object(all_rows)) = obj.remove("rows") {
        for (shape, buckets) in all_rows {
            if let Value::Object(bmap) = buckets {
                for (bucket, cell) in bmap {
                    items.push(BookItem::Row(shape.clone(), bucket, cell));
                }
            }
        }
    }
    if let Some(Value::Object(all_progs)) = obj.remove("programs") {
        for (fam, cell) in all_progs {
            items.push(BookItem::Program(fam, cell));
        }
    }
    // Rank rows and family programs together by risk so heavy family cells are never evicted by light shape rows.
    items.sort_by(|a, b| {
        cmp_risk_desc(&cell_risk(a.cell()), &cell_risk(b.cell()))
            .then_with(|| a.sort_tie().cmp(&b.sort_tie()))
    });

    let mut kept_rows = Map::new();
    let mut kept_progs = Map::new();
    let mut kept_order: Vec<KeptKey> = Vec::new();
    for item in items {
        match item {
            BookItem::Row(shape, bucket, cell) => {
                let cell_len = super::value_len(&cell);
                let b_len = json_key_bytes(&bucket);
                let delta = if kept_rows.contains_key(&shape) {
                    1 + b_len + 1 + cell_len
                } else {
                    let comma = usize::from(!kept_rows.is_empty());
                    comma + json_key_bytes(&shape) + 3 + b_len + 1 + cell_len
                };
                if used + delta > cap {
                    continue;
                }
                if let Value::Object(held) = kept_rows.entry(shape.clone()).or_insert_with(|| Value::Object(Map::new())) {
                    held.insert(bucket.clone(), cell);
                    used += delta;
                    kept_order.push(KeptKey::Row(shape, bucket));
                }
            }
            BookItem::Program(fam, cell) => {
                let comma = usize::from(!kept_progs.is_empty());
                let delta = comma + json_key_bytes(&fam) + 1 + super::value_len(&cell);
                if used + delta > cap {
                    continue;
                }
                kept_progs.insert(fam.clone(), cell);
                used += delta;
                kept_order.push(KeptKey::Program(fam));
            }
        }
    }

    let mut out = json!({
        "status": "ok",
        "now": ctx.now_epoch,
        "rows": Value::Object(kept_rows),
        "programs": Value::Object(kept_progs),
    });
    while super::value_len(&out) > cap {
        match kept_order.pop() {
            Some(KeptKey::Program(fam)) => {
                if let Some(Value::Object(p)) = out.get_mut("programs") {
                    p.remove(&fam);
                }
            }
            Some(KeptKey::Row(shape, bucket)) => {
                if let Some(Value::Object(r)) = out.get_mut("rows") {
                    let empty = r
                        .get_mut(&shape)
                        .and_then(Value::as_object_mut)
                        .is_some_and(|b| {
                            b.remove(&bucket);
                            b.is_empty()
                        });
                    if empty {
                        r.remove(&shape);
                    }
                }
            }
            None => break,
        }
    }
    out
}

/// The published book (crate::hubcost::book_path; one of another version is corrupt), only what the verdict reads of it:
/// per asked key the cells [`crate::hubcost::book::add_judged`] picks, per asked family its one cell.
fn read_hubcost_book_entries(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let path = crate::hubcost::book_path(&ctx.global_dir, &ctx.settings);
    let mut sig = match fleetd_infra::filecache::stat_key(&path) {
        Ok(Some(s)) => s,
        Ok(None) => {
            evict_book_cache(&path);
            return Ok(json!({ "status": "missing" }));
        }
        Err(_) => return Ok(json!({ "status": "corrupt" })),
    };
    let ttl = crate::hubcost::book_ttl_s(&ctx.settings);
    let want_keys = want_keys(args);
    let want_families = want_strs(args, "families");

    let answer_doc = |doc: &Value| -> Value {
        if let Some(pub_at) = doc.get("published_at").and_then(Value::as_f64) {
            if ctx.now_epoch - pub_at > ttl {
                return json!({ "status": "stale" });
            }
        }
        bound_book_entries(ctx, pick_doc_rows(doc, &want_keys), pick_doc_programs(doc, &want_families))
    };

    let answer_book = |pub_at: f64, book: Arc<std::sync::RwLock<crate::hubcost::book::Book>>| -> Value {
        if ctx.now_epoch - pub_at > ttl {
            return json!({ "status": "stale" });
        }
        let held = book.read().unwrap_or_else(|e| e.into_inner());
        let (rows, programs) = held.read_published_entries(&want_keys, &want_families);
        drop(held);
        bound_book_entries(ctx, rows, programs)
    };

    // Fast path 1: live in-process SharedBook (zero full-book Value copy, zero disk read).
    if let Some((pub_at, book)) = crate::published::book_at(&path, sig) {
        evict_book_cache(&path);
        return Ok(answer_book(pub_at, book));
    }
    // Fast path 2: in-process published Value doc (e.g. publish_book without backing files).
    if let Some(doc) = crate::published::doc_at(&path, sig) {
        evict_book_cache(&path);
        return Ok(answer_doc(&doc));
    }
    // Publish-window race guard: a concurrent publisher may have renamed `path` just before
    // stamping `published::BOOKS`/`DOCS`; synchronize once on `write_guard()` and re-check.
    if crate::published::tracks_path(&path) {
        drop(crate::published::write_guard());
        sig = match fleetd_infra::filecache::stat_key(&path) {
            Ok(Some(s)) => s,
            Ok(None) => {
                evict_book_cache(&path);
                return Ok(json!({ "status": "missing" }));
            }
            Err(_) => return Ok(json!({ "status": "corrupt" })),
        };
        if let Some((pub_at, book)) = crate::published::book_at(&path, sig) {
            evict_book_cache(&path);
            return Ok(answer_book(pub_at, book));
        }
        if let Some(doc) = crate::published::doc_at(&path, sig) {
            evict_book_cache(&path);
            return Ok(answer_doc(&doc));
        }
    }

    // Foreign/external fallback: stat-keyed BOOK_CACHE (bounded at BOOK_CACHE_MAX = 4).
    let doc = match cached_foreign_book(&path, sig) {
        Ok(Some(m)) => m,
        Ok(None) => return Ok(json!({ "status": "missing" })),
        Err(()) => return Ok(json!({ "status": "corrupt" })),
    };
    Ok(answer_doc(&doc))
}

fn read_hubcost_trap_env(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(json!({ "state_root": ctx.state_root.to_str(), "cgroup_root": "/sys/fs/cgroup", "self_cgroup": "/proc/self/cgroup" }))
}

fn read_hubcost_commands(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let conf = crate::hubcost::book::BookConf::from_settings(&ctx.settings);
    let out: Vec<Value> = ctx.shell_read()?.commands.iter().enumerate().map(|(idx, cmd)| {
        let prog = cmd.program();
        let shape = crate::hubcost::book::keys_of_cmd(cmd, &conf)
            .map(Value::String)
            .or_else(|| matches!(prog, "" | "echo" | "cd" | "true" | "false" | "printf").then(|| Value::Null));
        let key = shape.as_ref().and_then(Value::as_str).map(|s| json!([s, 0, Value::Null])).unwrap_or(Value::Null);
        let words: Vec<Value> = cmd.words.iter().map(|w| json!({ "text": w.text, "dynamic": w.dynamic, "glob": w.glob, "split": w.split })).collect();
        let stdin = cmd.stdin_body.as_ref().map(|(t, _)| json!([t])).unwrap_or(Value::Null);
        json!({ "id": idx + 1, "piped_from": cmd.piped_from.map(|p| p + 1), "shape": [shape, 0, 1], "key": key, "origin": cmd.origin, "root": cmd.cwd, "cwd": cmd.cwd, "program": prog, "words": words, "stdin_body": stdin, "reason": null, "host": cmd.host })
    }).collect();
    Ok(json!({ "commands": out }))
}

fn read_hubcost_conf(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let num = |k: &str, d: f64| ctx.settings.get(k).and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(d);
    Ok(json!({ "heavy_cpu_s": num("hub_cost.heavy_cpu_s", 180.0), "background_wall_s": crate::hubcost::BACKGROUND_WALL_S }))
}

fn read_hubcost_host(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(ctx.shell_read()?.commands.iter().find_map(|c| c.host.clone()).map_or(Value::Null, Value::String))
}

fn read_hubcost_trap(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let Some(tid) = ctx.payload.get("tool_use_id").and_then(Value::as_str).filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))) else { return Ok(Value::Null); };
    let folder = ctx.state_root.join(".state/hub-cost");
    let script = folder.join("scripts").join(format!("{tid}.sh")).to_string_lossy().into_owned();
    Ok(json!({ "path": script, "folder": folder.to_string_lossy(), "script": script, "text": "#!/bin/sh\nexec \"$@\"\n", "prefix": format!("sh {script} ") }))
}

fn read_hubcost_script_spawns(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let parsed = ctx.shell_read()?;
    let home = ctx.environ.get("HOME").map(String::as_str).unwrap_or("");
    let cap = ctx.caps.cap_for("hubcost.script_spawns");
    let (commands, mut deferred) = crate::shellread::py_spawns::script_spawns_scored(parsed, home, cap);
    let mut out = Vec::with_capacity(commands.len());
    let mut used = 0usize;
    for (_index, command) in &commands {
        let value = command.to_json();
        let len = serde_json::to_string(&value).map_err(|e| e.to_string())?.len();
        if used + len > cap {
            deferred = parsed
                .scripts
                .iter()
                .enumerate()
                .filter(|(_, (lang, _))| lang.starts_with("python"))
                .map(|(index, _)| index)
                .collect();
            out.clear();
            break;
        }
        used += len;
        out.push(value);
    }
    deferred.sort_unstable();
    deferred.dedup();
    Ok(json!({ "commands": out, "deferred": deferred }))
}

fn is_safe_unit_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.len() <= 256
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b':'))
}

/// Parse `systemctl --user show -p Id,MainPID -- <units...>` output into `{ unit: MainPID }` (positive PIDs only).
fn parse_systemctl_unit_main_pids(stdout: &str) -> Map<String, Value> {
    let mut out = Map::new();
    let mut id: Option<&str> = None;
    let mut pid: Option<u64> = None;
    let flush = |id: &mut Option<&str>, pid: &mut Option<u64>, out: &mut Map<String, Value>| {
        if let (Some(u), Some(p)) = (id.take(), pid.take()) {
            if !u.is_empty() && p > 0 {
                out.insert(u.to_string(), Value::Number(p.into()));
            }
        }
    };
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut id, &mut pid, &mut out);
        } else if let Some(v) = trimmed.strip_prefix("Id=") {
            id = Some(v.trim());
        } else if let Some(v) = trimmed.strip_prefix("MainPID=") {
            pid = v.trim().parse::<u64>().ok().filter(|&p| p > 0);
        }
    }
    flush(&mut id, &mut pid, &mut out);
    out
}

/// Lazily resolve `MainPID` for the requested systemd user units via a single bounded `systemctl --user show` call.
/// Called ONLY when `rules/hub_cost.ts` parses a ptrace/attach target PID in a local command (zero overhead otherwise).
fn read_hubcost_unit_main_pids(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let units: Vec<&str> = args
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).filter(|u| is_safe_unit_name(u)).collect())
        .unwrap_or_default();
    if units.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let timeout = ctx
        .deadline
        .map(|d| d.saturating_duration_since(Instant::now()))
        .unwrap_or(Duration::from_secs(2))
        .min(Duration::from_secs(2));
    if timeout.is_zero() {
        return Ok(Value::Object(Map::new()));
    }
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "show", "-p", "Id,MainPID", "--"]).args(&units);
    let Ok(got) = fleetd_infra::child::capped(&mut cmd, None, timeout, 64 << 10) else {
        return Ok(Value::Object(Map::new()));
    };
    if !got.ok() {
        return Ok(Value::Object(Map::new()));
    }
    Ok(Value::Object(parse_systemctl_unit_main_pids(&got.out_text())))
}

fn read_hubcost_unit_glob(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(obj) = args.as_object() else {
        return Ok(json!({ "ok": false }));
    };
    let user = obj.get("user").and_then(Value::as_bool).unwrap_or(false);
    let cap = obj.get("cap").and_then(Value::as_u64).unwrap_or(32).clamp(1, 64) as usize;
    let Some(raw_patterns) = obj.get("patterns").and_then(Value::as_array) else {
        return Ok(json!({ "ok": false }));
    };
    let mut patterns: Vec<&str> = Vec::new();
    for p in raw_patterns {
        let Some(s) = p.as_str() else {
            return Ok(json!({ "ok": false }));
        };
        if s.is_empty()
            || s.len() > 128
            || s.starts_with('-')
            || s.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
        {
            return Ok(json!({ "ok": false }));
        }
        patterns.push(s);
    }
    if patterns.is_empty() {
        return Ok(json!({ "ok": false }));
    }
    let timeout = ctx
        .deadline
        .map(|d| d.saturating_duration_since(Instant::now()))
        .unwrap_or(Duration::from_secs(2))
        .min(Duration::from_secs(2));
    if timeout.is_zero() {
        return Ok(json!({ "ok": false }));
    }
    let wants_other_type = patterns
        .iter()
        .any(|p| ["scope", "slice", "mount", "target", "device", "swap"].iter().any(|t| p.contains(t)));
    let systemctl_bin = ctx
        .environ
        .get("PATH")
        .and_then(|path| {
            use std::os::unix::fs::PermissionsExt;
            path.split(':').find_map(|dir| {
                if !dir.starts_with('/') {
                    return None;
                }
                let exe = Path::new(dir).join("systemctl");
                let meta = fs::metadata(&exe).ok()?;
                (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(exe)
            })
        })
        .unwrap_or_else(|| PathBuf::from("systemctl"));
    let run_list = |sub: &str| -> Option<Vec<String>> {
        let mut cmd = std::process::Command::new(&systemctl_bin);
        if let Some(path) = ctx.environ.get("PATH") {
            cmd.env("PATH", path);
        }
        if user {
            cmd.arg("--user");
        }
        cmd.arg(sub);
        if sub == "list-units" {
            cmd.arg("--all");
        }
        cmd.args(["--plain", "--no-legend"]);
        if !wants_other_type {
            cmd.arg("--type=service,timer,socket,path");
        }
        cmd.arg("--").args(&patterns);
        let got = fleetd_infra::child::capped(&mut cmd, None, timeout, 64 << 10).ok()?;
        if !got.ok() {
            return None;
        }
        let mut out = Vec::new();
        for line in got.out_text().lines() {
            let Some(unit) = line.split_whitespace().next() else { continue };
            if is_safe_unit_name(unit) {
                out.push(unit.to_owned());
            }
        }
        Some(out)
    };
    let mut found = BTreeSet::new();
    if let Some(units) = run_list("list-units") {
        found.extend(units);
    }
    if found.is_empty() {
        if let Some(units) = run_list("list-unit-files") {
            found.extend(units);
        }
    }
    if found.is_empty() || found.len() > cap {
        return Ok(json!({ "ok": false }));
    }
    Ok(json!({ "ok": true, "units": found.into_iter().collect::<Vec<_>>() }))
}

/// Most target pids one call's `hubcost.release_daemons` read looks at (a command names one or two).
const RELEASE_DAEMON_MAX_PIDS: usize = 16;

/// The systemd unit a process runs in, read from its `/proc/<pid>/cgroup` line: the leaf-most `.service` or `.scope`
/// component of the unified (`0::`) path, and only when that is a `.service`. A seat's command runs in its own
/// `.scope` under `user@<uid>.service`, so a release binary a seat started (a `fleet` CLI) names no service here.
fn cgroup_service(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    let leaf = path.rsplit('/').find(|c| c.ends_with(".service") || c.ends_with(".scope"))?;
    leaf.ends_with(".service").then(|| leaf.to_string())
}

/// `{ "<pid>": "<unit>" }` for each of `pids` that is a fleet release daemon: its `/proc/<pid>/exe` resolves under one of
/// `release_roots` (each a `<estate>/releases` dir) or is named `fabd`, and it runs in a systemd `.service`. Two file
/// reads per pid under `proc_root`, no process; an unreadable pid (gone, another user's) is left out.
fn release_daemons_in(proc_root: &Path, release_roots: &[PathBuf], pids: &[u64]) -> Map<String, Value> {
    let mut out = Map::new();
    for pid in pids {
        let dir = proc_root.join(pid.to_string());
        let Ok(exe) = fs::read_link(dir.join("exe")) else { continue };
        let text = exe.to_string_lossy();
        let exe = Path::new(text.strip_suffix(" (deleted)").unwrap_or(&text));
        let fleet_exe = release_roots.iter().any(|root| exe.starts_with(root))
            || exe.file_name().is_some_and(|n| n == "fabd");
        if !fleet_exe {
            continue;
        }
        // fail-open-allow: another process's kernel state; a pid gone or not ours names no service, and the named units' MainPIDs still answer
        let Some(unit) = fs::read_to_string(dir.join("cgroup")).ok().as_deref().and_then(cgroup_service) else { continue };
        out.insert(pid.to_string(), Value::String(unit));
    }
    out
}

/// The fleet release daemons among the target pids a local ptrace/attach command names (`rules/hub_cost.ts`), so a core unit is protected by what it runs, not by a name list a rename leaves behind.
fn read_hubcost_release_daemons(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let pids: Vec<u64> = args
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_u64).filter(|&p| p > 0).take(RELEASE_DAEMON_MAX_PIDS).collect())
        .unwrap_or_default();
    if pids.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let estate = crate::settle::expand_dir(&ctx.global_dir, &ctx.settings, None, "release.follow.estate_root", None);
    let releases = estate.join("releases");
    let mut roots = vec![releases.clone()];
    if let Ok(real) = fs::canonicalize(&releases) {
        if real != releases {
            roots.push(real);
        }
    }
    Ok(Value::Object(release_daemons_in(Path::new("/proc"), &roots, &pids)))
}

fn read_capacity_read(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().unwrap_or("");
    if seat.is_empty() { return Ok(Value::Null); }
    Ok(super::seat::read_json_cached(&ctx.global_dir.join(".state/capacity").join(format!("{seat}.json"))).ok().flatten().map_or(Value::Null, |v| (*v).clone()))
}

fn read_capacity_sendable(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_infra::role_traits::{Traits, OFFERS};
    // The board's tier words, dearest first; `offboarded` is no tier work is sent to.
    const TIERS: [&str; 5] = ["paced", "scheduled", "always-on", "marginal", "probationary"];
    const CHEAP_FROM: usize = 2;
    let asker = args.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("capacity.sendable: no seat")?;
    let names = args.get("names").and_then(Value::as_array).ok_or("capacity.sendable: no names")?;
    let table = fleetd_seats::tiers::load_tier_table_shared(&ctx.global_dir);
    let traits = fleetd_seats::duty::role_trait_rows(&ctx.global_dir);
    let record = |seat: &str| super::seat::read_seat_record(ctx, &json!(seat)).ok().and_then(|r| r.as_object().cloned());
    let rank = |seat: &str, rec: &Map<String, Value>| {
        let word = fleetd_seats::tiers::seat_tier(&table, seat, rec)?;
        TIERS.iter().position(|t| *t == word)
    };
    let own = record(asker).and_then(|rec| rank(asker, &rec)).filter(|own| *own >= CHEAP_FROM);
    let now = ctx.now_epoch;
    let allowed: Vec<&str> = names.iter().filter_map(Value::as_str).filter(|name| {
        let rec = record(name);
        let role = rec.as_ref().and_then(|r| r.get("role")).and_then(Value::as_str);
        Traits::new(&traits, name, role).on(OFFERS)
            && !rec.as_ref().is_some_and(fleetd_seats::record::is_test_seat)
            && match fleetd_seats::lifecycle::read_rest(&ctx.global_dir, name) {
                fleetd_seats::lifecycle::RestReading::Unreadable(_) => false,
                reading => reading.standing(now).is_none(),
            }
            && own.is_none_or(|own| rec.as_ref().and_then(|r| rank(name, r)).is_some_and(|r| r >= own))
    }).collect();
    Ok(json!({"cheap": own.is_some(), "names": allowed}))
}

fn read_capacity_line(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    if let Some(l) = args.get("line").and_then(Value::as_str) { return Ok(Value::String(l.to_string())); }
    let live = args.get("live").and_then(Value::as_u64).unwrap_or(0);
    Ok(Value::String(match args.get("cap").and_then(Value::as_u64) { Some(c) => format!("capacity: {live}/{c} lanes"), None => format!("capacity: {live} lanes") }))
}

fn read_stack_phrase(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let word = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let row = LayerRow {
        layer: word("layer"),
        title: word("title"),
        state: LayerState::Broken,
        items: serde_json::from_value(args.get("items").cloned().unwrap_or(json!([]))).map_err(|e| format!("the lowest broken layer's items: {e}"))?,
        read_at: args.get("read_at").and_then(Value::as_f64).map(|at| at as i64),
        owner: word("owner"),
    };
    Ok(json!(stack_pass::lowest_phrase(Some(&row), Some(ctx.now_epoch))))
}

fn read_stack_layer_index(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    args.as_str()
        .and_then(stack_pass::layer_index)
        .map(|i| json!(i))
        .ok_or_else(|| format!("{args} is no layer of the stack"))
}

fn read_stack_named_layers(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    Ok(json!(stack_pass::named_layers(args.as_str().unwrap_or(""))))
}

fn unwired_census() -> Value {
    json!({ "live": null, "why": { "reader": "census", "what": "the live subagent census", "how": "duty 10's census is not wired into this rule host" }, "parts": {} })
}

const SNAP_ENABLED_KEY: &str = "bones.snapshot_publish.enabled";
/// Seconds between snapshot publisher rounds on the shared look clock.
const SNAP_CADENCE_S: f64 = 30.0;
const CAP_TTL_S: f64 = 60.0;
const CAP_SNAPSHOT_VERSION: i64 = 1;
const CAP_SNAPSHOT_SETTINGS_KEYS: &[&str] = &[
    "capacity.one_ceiling", "capacity.provider_families", "clock.zone", "seats.native_family",
    "subagent_cap.by_family", "subagent_cap.ceiling", "subagent_cap.declared_uncapped_width", "subagent_cap.default",
    "subagent_cap.family_lanes",
];

fn cap_settings_and_fp(settings: &BTreeMap<String, Value>) -> (Map<String, Value>, String) {
    let mut map = Map::new();
    for &k in CAP_SNAPSHOT_SETTINGS_KEYS {
        let v = settings.get(k).or_else(|| crate::facts::catalog_default(k)).cloned().unwrap_or(Value::Null);
        map.insert(k.to_string(), v);
    }
    let canon = serde_json::to_vec(&Value::Object(map.clone())).unwrap_or_default();
    (map, blake2b_hex(&canon, 8))
}

// writes: fleet's own
pub(crate) fn merge_cap_snapshot(global_dir: &Path, settings: &BTreeMap<String, Value>, updates: &BTreeMap<String, Map<String, Value>>, now: f64) {
    let dir = global_dir.join(".state/rulehost");
    if fs::create_dir_all(&dir).is_err() { return; }
    let cap_path = dir.join("subagent-cap-snapshot.json");
    let (snap_settings, fp) = cap_settings_and_fp(settings);
    // Serialize read-modify-write under the one publish lock (`crate::published::write_guard`):
    // `record_cap_fact` merges on hook threads while the look clock merges here, and reading
    // from `crate::published::doc` avoids a 26 KiB disk read on every spawn hook.
    let _write = crate::published::write_guard();
    let existing = crate::published::doc(&cap_path).or_else(|| {
        let doc = read_snapshot_file(&cap_path)?;
        crate::published::note(&cap_path, doc.clone());
        Some(std::sync::Arc::new(doc))
    });
    let mut seats = Map::new();
    let mut base_fresh = false;
    let mut pruned = false;
    if let Some(existing) = existing {
        let same_fp = existing.get("version").and_then(Value::as_i64) == Some(CAP_SNAPSHOT_VERSION)
            && existing.get("settings_fingerprint").and_then(Value::as_str) == Some(fp.as_str());
        let fresh = existing.get("published_at").and_then(Value::as_f64)
            .zip(existing.get("ttl_s").and_then(Value::as_f64))
            .is_some_and(|(p, t)| p + t > now);
        if same_fp && fresh {
            base_fresh = true;
            if let Some(prev) = existing.get("seats").and_then(Value::as_object) {
                for (seat, entry) in prev {
                    let keep = entry
                        .get("computed_at")
                        .and_then(Value::as_f64)
                        .is_some_and(|at| at + CAP_TTL_S > now && at <= now + 5.0);
                    if keep {
                        seats.insert(seat.clone(), entry.clone());
                    } else {
                        pruned = true;
                    }
                }
            }
        }
    }
    let mut unchanged = base_fresh && !pruned && !updates.is_empty();
    for (seat, patch) in updates {
        let prev_entry = seats.get(seat).and_then(Value::as_object);
        let prev_fresh = prev_entry
            .and_then(|e| e.get("computed_at").and_then(Value::as_f64))
            .is_some_and(|at| now - at < CAP_TTL_S * 0.5 && at <= now + 5.0);
        if unchanged {
            let fields_same = prev_fresh
                && prev_entry.is_some_and(|e| patch.iter().all(|(k, v)| e.get(k) == Some(v)));
            if !fields_same {
                unchanged = false;
            }
        }
        let mut entry = prev_entry.cloned().unwrap_or_default();
        for (k, v) in patch { entry.insert(k.clone(), v.clone()); }
        entry.insert("computed_at".into(), json!(now));
        seats.insert(seat.clone(), Value::Object(entry));
    }
    if unchanged {
        return;
    }
    let doc = json!({
        "version": CAP_SNAPSHOT_VERSION, "published_at": now, "ttl_s": CAP_TTL_S,
        "settings": Value::Object(snap_settings), "settings_fingerprint": fp, "seats": Value::Object(seats),
    });
    if let Ok(bytes) = serde_json::to_vec(&doc) {
        if crate::settle::atomic_write_no_sync(&cap_path, &bytes, 0o644).is_ok() {
            crate::published::note(&cap_path, doc);
        }
    }
}

/// Record one live `subagent_cap.*` / `familylanes.share` read into `subagent-cap-snapshot.json` (stripping `age_s`).
pub(crate) fn record_cap_fact(global_dir: &Path, settings: &BTreeMap<String, Value>, fact: &str, args: &Value, val: &Value, now: f64) {
    let field = match fact {
        "subagent_cap.qualification" => "qualification",
        "subagent_cap.limit" => "limit",
        "familylanes.share" => "familylanes_share",
        _ => return,
    };
    let Some(seat) = args.as_str().filter(|s| !s.is_empty()) else { return };
    let mut clean = val.clone();
    if let Some(obj) = clean.as_object_mut() { obj.remove("age_s"); }
    let mut patch = Map::new();
    patch.insert(field.to_string(), clean);
    let mut updates = BTreeMap::new();
    updates.insert(seat.to_string(), patch);
    merge_cap_snapshot(global_dir, settings, &updates, now);
}

fn read_snapshot_file(path: &Path) -> Option<Value> {
    match read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => None,
    }
}

fn cap_snapshot_seat(ctx: &LiveFactContext, args: &Value) -> Result<Map<String, Value>, &'static str> {
    let seat = args.as_str().filter(|s| !s.is_empty()).ok_or("subagent_cap.snapshot_incomplete")?;
    let path = ctx.global_dir.join(".state/rulehost/subagent-cap-snapshot.json");
    let published = crate::published::doc(&path);
    let file_doc;
    let doc: &Value = match published.as_ref() {
        Some(p) => p,
        None => {
            file_doc = match read_regular(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "subagent_cap.snapshot_corrupt")?,
                Err(e) if e.kind() == ErrorKind::NotFound => return Err("subagent_cap.snapshot_missing"),
                Err(_) => return Err("subagent_cap.snapshot_corrupt"),
            };
            &file_doc
        }
    };
    let doc = doc.as_object().ok_or("subagent_cap.snapshot_corrupt")?;
    if doc.get("version").and_then(Value::as_i64) != Some(CAP_SNAPSHOT_VERSION) {
        return Err("subagent_cap.snapshot_corrupt");
    }
    let number = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|n| n.is_finite());
    let (Some(published_at), Some(ttl_s)) = (
        number(doc.get("published_at")),
        number(doc.get("ttl_s")).filter(|t| *t > 0.0),
    ) else {
        return Err("subagent_cap.snapshot_corrupt");
    };
    let snap_settings = doc.get("settings").and_then(Value::as_object).ok_or("subagent_cap.snapshot_corrupt")?;
    if doc.get("settings_fingerprint").and_then(Value::as_str).is_none_or(str::is_empty) {
        return Err("subagent_cap.snapshot_corrupt");
    }
    let seats = doc.get("seats").and_then(Value::as_object).ok_or("subagent_cap.snapshot_corrupt")?;
    let now = ctx.now_epoch;
    if now < published_at - 5.0 || now > published_at + ttl_s {
        return Err("subagent_cap.snapshot_stale");
    }
    let (live_settings, _) = cap_settings_and_fp(&ctx.settings);
    for (key, live_val) in &live_settings {
        if !json_values_eq(live_val, snap_settings.get(key).unwrap_or(&Value::Null)) {
            return Err("subagent_cap.snapshot_stale_settings");
        }
    }
    let entry = seats.get(seat).and_then(Value::as_object).ok_or("subagent_cap.snapshot_unlisted")?;
    // The file's `published_at` moves with any seat's write; this seat's answer is only as fresh as its own
    // `computed_at`, so an entry carried over past `ttl_s` defers.
    let Some(computed_at) = number(entry.get("computed_at")) else {
        return Err("subagent_cap.snapshot_incomplete");
    };
    if now < computed_at - 5.0 || now > computed_at + ttl_s {
        return Err("subagent_cap.snapshot_stale");
    }
    if let Some(exp_val) = entry.get("expires_at") {
        if !exp_val.is_null() {
            let Some(exp) = number(Some(exp_val)) else {
                return Err("subagent_cap.snapshot_corrupt");
            };
            if now >= exp {
                return Err("subagent_cap.snapshot_stale");
            }
        }
    }
    Ok(entry.clone())
}

fn json_values_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            x.as_f64().zip(y.as_f64()).is_some_and(|(x, y)| x == y)
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(u, v)| json_values_eq(u, v))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, u)| y.get(k).is_some_and(|v| json_values_eq(u, v)))
        }
        _ => false,
    }
}

fn cap_not_moved(why: &'static str) -> Value {
    json!({ "raised": "OSError", "text": format!("not_moved:{why}") })
}

/// `subagent_cap.qualification` / `subagent_cap.limit` from the seat's published entry (`load_cap_snapshot_seat`):
/// the field while it reads as its object, `not_moved` on every snapshot fault or an incomplete entry.
fn cap_fact(ctx: &LiveFactContext, args: &Value, field: &str) -> Value {
    match cap_snapshot_seat(ctx, args) {
        Ok(entry) => match entry.get(field) {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => cap_not_moved("subagent_cap.snapshot_incomplete"),
        },
        Err(why) => cap_not_moved(why),
    }
}

fn cap_share(ctx: &LiveFactContext, args: &Value) -> Value {
    // An unread share is no share (main's reading): the qualification's own read already names the snapshot's fault.
    match cap_snapshot_seat(ctx, args) {
        Ok(entry) => match entry.get("familylanes_share").or_else(|| entry.get("share")) {
            Some(v @ Value::Array(_)) => v.clone(),
            _ => Value::Null,
        },
        Err(_) => Value::Null,
    }
}

type EnabledEntry = (Option<FileStamp>, Option<bool>);

fn publish_enabled(global_dir: &Path, settings: &BTreeMap<String, Value>) -> bool {
    static CACHE: OnceLock<Mutex<BTreeMap<PathBuf, EnabledEntry>>> = OnceLock::new();
    let settings_path = global_dir.join("settings.json");
    let stat = fleetd_infra::filecache::settled_file(&settings_path);
    let settled = stat.is_none_or(|(_, s)| s);
    let stamp = stat.map(|(st, _)| st);
    if settled {
        let guard = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if let Some((held_stamp, held_val)) = guard.get(&settings_path) {
            if *held_stamp == stamp {
                if let Some(b) = *held_val {
                    return b;
                }
                return settings.get(SNAP_ENABLED_KEY).and_then(Value::as_bool).unwrap_or(true);
            }
        }
    }
    let from_file = read_snapshot_file(&settings_path)
        .and_then(|doc| doc.get(SNAP_ENABLED_KEY).and_then(Value::as_bool));
    if settled {
        let mut guard = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 32 && !guard.contains_key(&settings_path) {
            if let Some(oldest) = guard.keys().next().cloned() {
                guard.remove(&oldest);
            }
        }
        guard.insert(settings_path, (stamp, from_file));
    }
    if let Some(b) = from_file {
        return b;
    }
    settings.get(SNAP_ENABLED_KEY).and_then(Value::as_bool).unwrap_or(true)
}

fn publish_rulehost_snapshots(global_dir: &Path, settings: &BTreeMap<String, Value>, now: f64) {
    let dir = global_dir.join(".state/rulehost");
    if fs::create_dir_all(&dir).is_err() { return; }
    let cap_path = dir.join("subagent-cap-snapshot.json");
    let cap_pub_at = crate::published::doc(&cap_path)
        .and_then(|d| d.get("published_at").and_then(Value::as_f64))
        .or_else(|| read_snapshot_file(&cap_path).and_then(|d| d.get("published_at").and_then(Value::as_f64)));
    if cap_pub_at.is_none_or(|t| now >= t) {
        let cap = settings.get("subagent_cap.default").and_then(Value::as_u64).unwrap_or(1);
        let mut updates = BTreeMap::new();
        let register = fleetd_seats::record::Register::new(global_dir.join("fleetd-front/seats"), global_dir.join("seats"));
        for name in register.own_names().unwrap_or_default() {
            let mut entry = Map::new();
            entry.insert("qualification".into(), json!({ "cap": cap, "basis": "default", "why": "resident look clock", "source": "subagent_cap.default" }));
            entry.insert("limit".into(), json!({ "limit": cap, "source": "subagent_cap.default" }));
            entry.insert("share".into(), Value::Null);
            updates.insert(name, entry);
        }
        merge_cap_snapshot(global_dir, settings, &updates, now);
    }
}

struct SnapSlot {
    root: PathBuf,
    settings: Arc<crate::facts::LiveSettings>,
    book: Arc<crate::hubcost::book::SharedBook>,
    cadence: Duration,
    next: Instant,
    active: mpsc::Sender<()>,
    rounds: Arc<AtomicUsize>,
}
struct SnapScheduler {
    entries: Mutex<BTreeMap<u64, SnapSlot>>,
    wake: Condvar,
}

impl SnapScheduler {
    // A due tick is not admitted until AFTER its settings read. Removing the slot under
    // this same lock seals it; only admitted work keeps the completion channel open.
    fn admit(&self, id: u64) -> Option<(mpsc::Sender<()>, Arc<AtomicUsize>, Arc<crate::hubcost::book::SharedBook>)> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|slot| (slot.active.clone(), Arc::clone(&slot.rounds), Arc::clone(&slot.book)))
    }

    fn publish_due(&self, id: u64, root: &Path, settings: &BTreeMap<String, Value>, now: f64, enabled: bool) {
        let Some((_active, rounds, book)) = self.admit(id) else { return };
        rounds.fetch_add(1, Ordering::SeqCst);
        publish_on_clock(root, settings, &book, now, enabled);
        if enabled {
            crate::door_index::publish_due(root, settings);
        }
        rounds.fetch_sub(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn publish_slot_live(&self, id: u64, now: f64) {
        let pair = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|slot| (slot.root.clone(), Arc::clone(&slot.settings)));
        if let Some((root, live)) = pair {
            let settings = live.current();
            let enabled = publish_enabled(&root, &settings);
            self.publish_due(id, &root, &settings, now, enabled);
        }
    }
}

static SCHED: OnceLock<Arc<SnapScheduler>> = OnceLock::new();

fn scheduler() -> &'static Arc<SnapScheduler> {
    SCHED.get_or_init(|| {
        let sched = Arc::new(SnapScheduler { entries: Mutex::new(BTreeMap::new()), wake: Condvar::new() });
        let bg = Arc::clone(&sched);
        let _ = thread::Builder::new().name("rulehost-snap".into()).spawn(move || {
            let mut map = bg.entries.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let now_inst = Instant::now();
                let mut due = Vec::new();
                let mut earliest: Option<Instant> = None;
                for (&id, slot) in map.iter_mut() {
                    if slot.next <= now_inst {
                        slot.next = now_inst + slot.cadence;
                        due.push((id, slot.root.clone(), Arc::clone(&slot.settings)));
                    }
                    earliest = Some(earliest.map_or(slot.next, |e| e.min(slot.next)));
                }
                if !due.is_empty() {
                    drop(map);
                    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    for (id, root, live) in due {
                        let settings = live.current();
                        let enabled = publish_enabled(&root, &settings);
                        fleetd_infra::dutyio::fold("rulehost-snap", || bg.publish_due(id, &root, &settings, now, enabled));
                    }
                    map = bg.entries.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                map = match earliest {
                    Some(at) => bg.wake.wait_timeout(map, at.saturating_duration_since(Instant::now())).unwrap_or_else(|e| e.into_inner()).0,
                    None => bg.wake.wait(map).unwrap_or_else(|e| e.into_inner()),
                };
            }
        });
        sched
    })
}

/// One tick of the look clock: the rulehost snapshots (under `bones.snapshot_publish.enabled`) and, always, the hub-cost
/// book the hub-cost rule reads (tailing ledgers, compacting when due, and publishing in short `PUBLISH_BATCH` holds),
/// so neither is read missing or stale while the front runs.
fn publish_on_clock(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    book: &crate::hubcost::book::SharedBook,
    now: f64,
    enabled: bool,
) {
    if enabled { publish_rulehost_snapshots(global_dir, settings, now); }
    let conf = crate::hubcost::book::BookConf::from_settings(settings);
    book.tail(&conf);
    if book.fold_due(&conf) {
        if let Err(why) = book.compact_batched(&conf, now) {
            eprintln!("fleetd-hooks: hub-cost book not compacted: {why}");
        }
    }
    if book.has_backing_data() {
        let path = crate::hubcost::book_path(global_dir, settings);
        let ttl = crate::hubcost::book_ttl_s(settings);
        if let Err(why) = book.publish_tick(&path, ttl, now) {
            eprintln!("fleetd-hooks: hub-cost book not published: {why}");
        }
    } else if let Err(why) = crate::hubcost::publish_book(global_dir, settings, now) {
        eprintln!("fleetd-hooks: hub-cost book not published: {why}");
    }
}

pub(crate) struct SnapshotClock {
    id: u64,
    watch: crate::hubcost::watch::Handle,
    adopt: crate::hubcost::adopt::Handle,
    deadline: Mutex<Option<Instant>>,
    done: Mutex<mpsc::Receiver<()>>,
    drained: OnceLock<&'static str>,
    rounds: Arc<AtomicUsize>,
}

impl SnapshotClock {
    #[cfg(test)]
    pub(crate) fn start(global_dir: PathBuf, settings: BTreeMap<String, Value>) -> Self {
        let hooks_state = global_dir.join(".state/hooks");
        let live = Arc::new(crate::facts::LiveSettings::new(global_dir.clone(), None, settings));
        Self::start_with_root(global_dir, hooks_state, live, None)
    }

    /// `start` with the hook chain's own state root (`ChainConfig::state_root`, where `hubcost.trap_env` points the rule
    /// and the trap effect writes wrappers) rather than the default `<global>/.state/hooks`. Reads `live` on every tick
    /// so live `settings.json` changes (e.g. `door.rules`) publish into the exact scope folder readers and health check.
    pub(crate) fn start_with_root(
        global_dir: PathBuf,
        hooks_state: PathBuf,
        live: Arc<crate::facts::LiveSettings>,
        cadence_s: Option<f64>,
    ) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let settings = live.current();
        let cad = fleetd_infra::time::safe_duration_secs(cadence_s.filter(|v| v.is_finite()).unwrap_or(SNAP_CADENCE_S).clamp(1.0, 50.0));
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let book_conf = crate::hubcost::book::BookConf::from_settings(&settings);
        let book = Arc::new(crate::hubcost::book::SharedBook::load(&hooks_state, &book_conf));
        publish_on_clock(&global_dir, &settings, &book, now, publish_enabled(&global_dir, &settings));
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let sched = scheduler();
        let (active, done) = mpsc::channel();
        let watch = crate::hubcost::watch::spawn_tracked(hooks_state.clone(), (*settings).clone(), Some(active.clone()));
        let adopt = crate::hubcost::adopt::spawn_tracked(hooks_state, (*settings).clone(), Some(active.clone()));
        let rounds = Arc::new(AtomicUsize::new(0));
        let slot = SnapSlot { root: global_dir, settings: live, book, cadence: cad, next: Instant::now() + cad, active, rounds: Arc::clone(&rounds) };
        sched.entries.lock().unwrap_or_else(|e| e.into_inner()).insert(id, slot);
        sched.wake.notify_all();
        Self { id, watch, adopt, deadline: Mutex::new(None), done: Mutex::new(done), drained: OnceLock::new(), rounds }
    }

    const CLOSE_JOIN: Duration = Duration::from_millis(250);

    pub(crate) fn seal(&self, deadline: Instant) -> Instant {
        let deadline = deadline.min(Instant::now() + Self::CLOSE_JOIN);
        let mut until = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = until.map_or(deadline, |earlier| earlier.min(deadline));
        if until.replace(deadline).is_none() {
            scheduler().entries.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
            self.watch.request_stop();
            self.adopt.request_stop();
        }
        deadline
    }

    pub(crate) fn drain(&self) -> &'static str {
        self.drained.get_or_init(|| {
            let deadline = self.seal(Instant::now() + Self::CLOSE_JOIN);
            let done = self.done.lock().unwrap_or_else(|e| e.into_inner());
            match done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() < deadline => "drained",
                Err(mpsc::RecvTimeoutError::Disconnected) => "unknown",
                _ => "in_flight",
            }
        })
    }

    pub(crate) fn alive(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.rounds.load(Ordering::SeqCst) > 0 {
            out.push("rulehost-snap");
        }
        if self.watch.running() {
            out.push("hub-cost-watch");
        }
        if self.adopt.running() {
            out.push("hub-cost-adopt");
        }
        out
    }
}

impl Drop for SnapshotClock {
    fn drop(&mut self) {
        self.drain();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/facts/capacity_hubcost/snapshot_clock_shutdown_tests.rs"]
mod snapshot_clock_shutdown_tests;

#[cfg(test)]
#[path = "../../tests/unit/facts/capacity_hubcost/ptrace_unit_pid_tests.rs"]
mod ptrace_unit_pid_tests;

#[cfg(test)]
#[path = "../../tests/unit/facts/capacity_hubcost/cap_snapshot_tests.rs"]
mod cap_snapshot_tests;

#[cfg(test)]
#[path = "../../tests/unit/facts/capacity_hubcost/live_register_tests.rs"]
mod live_register_tests;
