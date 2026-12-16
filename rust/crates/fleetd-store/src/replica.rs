//! Gen3's `replica.since` (`fleetd/replica.py`): the hub's half of the hubless pull. The feed is
//! the hub's own bytes, named by where they live, never by a path on the hub's disk:
//!
//! ```text
//! store/adopted/F, store/fleet-global/SUB/F             the store roots the store owner reads
//! store/project/P/SUB/F, store/adopted-project/P/D/F   a project's roots, for each project asked for
//! reflexes/global/F, reflexes/project/P/F              the reflex files
//! settings/fleet.json, settings/fab.json               each product's host override
//! state/NAME                                           the records `fleet burn` reads (`replica.state_records`)
//! ```
//!
//! A cursor is `(epoch, projects, seq)`. Past it, an answer carries the changed bodies, at most
//! `replica.page_bytes` of them. A cursor from another epoch, another project set, or no cursor at
//! all gets the manifest instead (`{item: sha256}`), and the node asks for the bodies it lacks by
//! name (`want`). With nothing new the call holds, looking again every `replica.tick_ms`, until
//! `replica.hold_ms` (clamped to four fifths of the handler deadline). The route table marks this op
//! `waits`, so a held call parks out of the call pool.
//!
//! Divergence named, not stubbed: `state/hub-pool-policy.json` is gen3's *virtual* record, produced
//! by duty 5's capacity reading (`fleetd/burnread.py` `Reading.pool_policy`) and the resident pace
//! producer. Neither is composed in gen5, so the item is absent here — read from disk if some
//! producer writes it, never invented. Likewise the reflex folders are duty 6's files
//! (`fleetd/hooks/reflex.py`), read where they live; an absent folder is not an item.
//!
//! Every setting below folds gen3's way (`handlers.fold._lookup(key)[0]`): the fleet host override
//! over the shipped catalog, so a key the host does not set answers its shipped default. That fold is
//! load-bearing for `replica.state_records`, whose default names the nine burn records: a feed that read
//! only the host file would serve no `state/*` item at all.

use crate::settings::catalog::Catalog;
use crate::settings::products::Product;
use crate::settings::val;
use crate::store_model::{scoped_roots, StoreRoot};
use crate::time;
use base64ct::{Base64, Encoding};
use fleetd_infra::crypto;
use fleetd_infra::duty::{Call, Duty, Refusal, Writes};
use fleetd_infra::fs::open_no_follow;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The op this duty answers; its route row is duty 11's in the route table.
pub const OPS: [&str; 1] = ["replica.since"];

/// The settings this feed reads (`fleetd/defaults.d/fleetd.json`): every number a team might change.
const PAGE_KEY: &str = "replica.page_bytes";
const HOLD_KEY: &str = "replica.hold_ms";
const TICK_KEY: &str = "replica.tick_ms";
const PROJECTS_KEY: &str = "replica.projects";
const RECORDS_KEY: &str = "replica.state_records";
/// Shipped defaults, read when the settings file and catalog cannot answer.
const DEFAULT_PAGE_BYTES: usize = 4_000_000;
const DEFAULT_HOLD_MS: u64 = 25_000;
const DEFAULT_TICK_MS: u64 = 1_000;

fn refusal(code: &'static str, detail: impl Into<String>) -> Refusal {
    Refusal::with(code, detail)
}

fn invalid() -> Refusal {
    refusal(
        "invalid_request",
        "replica.since: cursor an object, projects names, want item names and hold_ms a count",
    )
}

/// One item name segment: a letter, digit or `_@+-` first, then those plus `.`, no leading dot
/// (`replica._SEGMENT`).
fn segment_ok(part: &str) -> bool {
    let mut chars = part.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '+' | '-') => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '+' | '-'))
}

/// The second segment each item head admits, or None for a head whose second segment is free
/// (`replica._HEADS`).
fn head_names(head: &str) -> Option<Option<&'static [&'static str]>> {
    match head {
        "store" => Some(Some(&[
            "adopted",
            "fleet-global",
            "project",
            "adopted-project",
        ])),
        "reflexes" => Some(Some(&["global", "project"])),
        "settings" | "state" => Some(None),
        _ => None,
    }
}

/// Whether `item` is a name the feed makes: what a node writes under its replica, so nothing the hub
/// says escapes it (`replica.item_ok`).
pub fn item_ok(item: &str) -> bool {
    if item.chars().count() > 512 {
        return false;
    }
    let parts: Vec<&str> = item.split('/').collect();
    if parts.len() < 2 || !parts[1..].iter().all(|p| segment_ok(p)) {
        return false;
    }
    let Some(known) = head_names(parts[0]) else {
        return false;
    };
    match known {
        None => true,
        Some(names) => {
            let name = parts[1];
            names.contains(&name)
                && parts.len() >= if matches!(name, "project" | "adopted-project") { 4 } else { 3 }
        }
    }
}

/// The project an item belongs to, or None for the hub's global items (`replica.project_of`).
pub fn project_of(item: &str) -> Option<&str> {
    let parts: Vec<&str> = item.split('/').collect();
    if matches!(parts.first(), Some(&"store") | Some(&"reflexes"))
        && matches!(parts.get(1), Some(&"project") | Some(&"adopted-project"))
    {
        parts.get(2).copied()
    } else {
        None
    }
}

/// A body as gen3 puts it on the wire: `{text}` when it is UTF-8, `{b64}` otherwise (`_encode`).
fn encode_body(body: &[u8]) -> Map<String, Value> {
    let mut out = Map::new();
    match std::str::from_utf8(body) {
        Ok(text) => {
            out.insert("text".into(), Value::from(text));
        }
        Err(_) => {
            out.insert("b64".into(), Value::from(Base64::encode_string(body)));
        }
    }
    out
}

/// A file's identity: a write in place or by rename changes one of these (`FileSig`'s members).
type Sig = (u64, i128, u64);

/// What the feed holds for one item: its sha when it is there (None once it went), and where it lives.
struct HeldItem {
    sha: Option<String>,
    path: PathBuf,
    sig: Sig,
}

/// The feed's counter, its held items and each item's last-change seq (`Feed.items`, `Feed.order`).
#[derive(Default)]
struct Held {
    seq: u64,
    rows: HashMap<String, HeldItem>,
    seqs: HashMap<String, u64>,
    /// Item names, oldest change first.
    order: Vec<String>,
}

impl Held {
    fn heap_bytes(&self) -> u64 {
        let rows_table = self.rows.capacity() * (std::mem::size_of::<(String, HeldItem)>() + 1);
        let rows_inner: usize = self
            .rows
            .iter()
            .map(|(k, v)| {
                k.capacity()
                    + v.sha.as_ref().map_or(0, String::capacity)
                    + v.path.as_os_str().len()
            })
            .sum();
        let seqs_table = self.seqs.capacity() * (std::mem::size_of::<(String, u64)>() + 1);
        let seqs_keys: usize = self.seqs.keys().map(String::capacity).sum();
        let order_bytes = self.order.capacity() * std::mem::size_of::<String>()
            + self.order.iter().map(String::capacity).sum::<usize>();
        (rows_table + rows_inner + seqs_table + seqs_keys + order_bytes) as u64
    }
}

enum RefreshUpdate {
    Present(String, PathBuf, Sig, String),
    Gone(String, PathBuf, Sig),
}

enum AnswerPlan {
    Want {
        seq: u64,
        items: Vec<(String, Option<PathBuf>)>,
    },
    Full {
        seq: u64,
        manifest: Map<String, Value>,
    },
    Changes {
        after: u64,
        items: Vec<(String, u64, bool, Option<PathBuf>)>,
    },
}

/// Duty 11's replica feed: `replica.since` over one state root.
pub struct ReplicaDuty {
    state_root: PathBuf,
    /// The settings fold gen3's `Feed` reads (`handlers.fold._lookup(key)[0]`): the fleet product, so a
    /// key with no host override answers its shipped default. `replica.state_records` alone defaults to
    /// the nine burn records, and a feed that read only the host file would serve no `state/*` item at
    /// all (`fleetd/defaults.d/fleetd.json`).
    fleet: Product,
    fab_home: Option<PathBuf>,
    epoch: String,
    /// Serializes disk inventory walks and file hashes so concurrent refreshes never apply stale
    /// signatures out of order while keeping `held` unlocked across all filesystem I/O.
    refresh_lock: Mutex<()>,
    held: Mutex<Held>,
    held_entries: AtomicUsize,
    held_bytes: AtomicU64,
}

// Only the single-caller regression test can attribute contention to the reader itself.
#[cfg(test)]
thread_local! {
    static CHECKED_READS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

impl ReplicaDuty {
    pub fn new(state_root: &Path) -> Self {
        Self::new_in(state_root, &fleetd_infra::fabhome::process_env)
    }

    /// As `new`, resolving `fab_home` over the supplied environment (`fleetd_infra::fabhome::composed_in`
    /// for `<fleet_home>/_global`, or `FAB_HOME` via `fabhome::absolute` else `<state_root>/.fab`),
    /// matching `SettingsDuty::new`.
    pub(crate) fn new_in(state_root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let fab_home = fleetd_infra::fabhome::for_global_in(state_root, env);
        Self::with_fab_home(state_root, Some(&fab_home))
    }

    /// As `new`, with fab's home named explicitly (its `_global/settings.json` is `settings/fab.json`).
    pub fn with_fab_home(state_root: &Path, fab_home: Option<&Path>) -> Self {
        let (fleet_cat, _) = Catalog::shipped_merged_arcs();
        Self {
            state_root: state_root.to_path_buf(),
            fleet: Product::fleet(state_root, fab_home, fleet_cat),
            fab_home: fab_home.map(Path::to_path_buf),
            epoch: crypto::hex_encode(&crypto::random_bytes::<16>().unwrap_or([0; 16])),
            refresh_lock: Mutex::new(()),
            held: Mutex::new(Held::default()),
            held_entries: AtomicUsize::new(0),
            held_bytes: AtomicU64::new(0),
        }
    }

    fn sync_snapshot(&self, held: &Held) {
        self.held_entries.store(held.rows.len(), Ordering::Relaxed);
        self.held_bytes.store(held.heap_bytes(), Ordering::Relaxed);
    }

    /// `feed.setting(key)`: the fleet fold's lookup over the host override and the shipped catalog.
    fn setting(&self, key: &str) -> Option<val::Value> {
        self.fleet.lookup(key, None).map(|(v, _)| v)
    }

    fn setting_u64(&self, key: &str, fallback: u64) -> u64 {
        self.setting(key)
            .and_then(|v| val::as_i64(&v))
            .filter(|n| *n > 0)
            .map(|n| n as u64)
            .unwrap_or(fallback)
    }

    fn words(&self, key: &str) -> Vec<String> {
        let value = self.setting(key);
        let Some(rows) = value.as_ref().and_then(val::as_list) else {
            return Vec::new();
        };
        rows.iter()
            .filter_map(|v| match v {
                val::Value::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn settings_files(&self) -> Vec<(&'static str, PathBuf)> {
        let mut out = vec![("fleet", self.state_root.join("settings.json"))];
        if let Some(home) = &self.fab_home {
            out.push(("fab", home.join("_global").join("settings.json")));
        }
        out
    }

    /// Every item the feed would hold right now, in walk order, with its file's signature: the store
    /// roots (global, then each project's), the reflex folders, the settings overrides and the burn
    /// records.
    fn inventory(&self, projects: &[String]) -> Vec<(String, PathBuf, Sig)> {
        #[cfg(test)]
        if CHECKED_READS.get().is_some() {
            assert!(self.held.try_lock().is_ok(), "held locked during inventory");
        }
        let mut out = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut triples: BTreeSet<(String, String, PathBuf)> = BTreeSet::new();
        // The feed reads with no caller's environment, as gen3's `replica.since` does
        // (`store_roots(&self.fleet_global, &BTreeMap::new(), project)`, ca45711a21): no
        // `FLEET_ADOPTED_DIR` — the daemon's own included — names the adopted root.
        let environ = BTreeMap::new();
        let mut roots: Vec<StoreRoot> = scoped_roots(&self.state_root, &environ, None);
        for project in projects {
            roots.extend(scoped_roots(&self.state_root, &environ, Some(project)));
        }
        for root in &roots {
            // The culture's shipped store is not an item (a node runs the release it pulled), and a
            // root reached twice is one root (`replica.Feed._store`).
            if root.name == "culture"
                || !triples.insert((root.name.to_string(), root.scope.clone(), root.dir.clone()))
            {
                continue;
            }
            let head = root_item(root);
            for (rel, path, sig) in walk_store(root) {
                let item = format!("{head}/{rel}");
                if item_ok(&item) && seen.insert(item.clone()) {
                    out.push((item, path, sig));
                }
            }
        }
        let fleet_home = self.state_root.parent().unwrap_or(&self.state_root);
        let mut folders = vec![(
            "reflexes/global".to_string(),
            fleet_home.join("_global").join("reflexes"),
        )];
        for project in projects {
            folders.push((
                format!("reflexes/project/{project}"),
                fleet_home.join(project).join("reflexes"),
            ));
        }
        for (head, folder) in folders {
            for (name, path, sig) in walk_reflexes(&folder) {
                let item = format!("{head}/{name}");
                if item_ok(&item) && seen.insert(item.clone()) {
                    out.push((item, path, sig));
                }
            }
        }
        for (product, path) in self.settings_files() {
            let item = format!("settings/{product}.json");
            if let Some(sig) = stamp_of(&path) {
                if seen.insert(item.clone()) {
                    out.push((item, path, sig));
                }
            }
        }
        let state_dir = self.state_root.join(".state");
        for name in self.words(RECORDS_KEY) {
            let item = format!("state/{name}");
            if !item_ok(&item) {
                continue;
            }
            let path = state_dir.join(&name);
            if let Some(sig) = stamp_of(&path) {
                if seen.insert(item.clone()) {
                    out.push((item, path, sig));
                }
            }
        }
        out
    }

    /// One file's bytes, read no-follow so a substituted link never answers for it. A file that will not
    /// read is reported gone by the caller, as gen3's `_store` reports an unreadable entry, never a body.
    fn read_file(&self, path: &Path) -> Option<Vec<u8>> {
        let mut options = OpenOptions::new();
        options.read(true);
        // fail-open-allow: gen3 replica reads an unreadable store entry as absent, never as its bytes.
        let mut file = open_no_follow(path, &mut options, true).ok()?;
        let mut body = Vec::new();
        #[cfg(test)]
        if let Some(reads) = CHECKED_READS.get() {
            assert!(self.held.try_lock().is_ok(), "held locked reading {path:?}");
            CHECKED_READS.set(Some(reads + 1));
        }
        file.read_to_end(&mut body).ok()?;
        Some(body)
    }

    /// Refresh inventory and build the in-memory answer plan without holding `self.held` across any
    /// filesystem walk or file read, so census readers and concurrent snapshots never see a busy lock.
    fn refresh_and_plan(
        &self,
        cursor: Option<&Value>,
        projects: &[String],
        want: Option<&[String]>,
    ) -> AnswerPlan {
        let _refresh = self.refresh_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.inventory(projects);
        let present: BTreeSet<String> = now.iter().map(|(item, _, _)| item.clone()).collect();
        let changed: Vec<(String, PathBuf, Sig)> = {
            let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            now.into_iter()
                // A row the feed last reported gone (sha None) has a change to report again when the item is back,
                // even with the signature it left with: gen3's `_store` reads every path back whose `(sig, e)`
                // returns after it left `root.files`, and puts it back in `items`. Comparing the signature alone
                // kept a file moved away and put back unchanged gone forever.
                .filter(|(item, _, sig)| !held.rows.get(item).is_some_and(|row| row.sha.is_some() && row.sig == *sig))
                .collect()
        };
        let mut updates = Vec::with_capacity(changed.len());
        for (item, path, sig) in changed {
            match self.read_file(&path) {
                Some(body) => {
                    let sha = crypto::sha256_hex(&body);
                    updates.push(RefreshUpdate::Present(item, path, sig, sha));
                }
                // Gone since the walk, or unreadable: not a change this pass (gen3 `_file` returns).
                None => {
                    if fs::symlink_metadata(&path).is_err() {
                        updates.push(RefreshUpdate::Gone(item, path, sig));
                    }
                }
            }
        }
        let scope: BTreeSet<&str> = projects.iter().map(String::as_str).collect();
        let mine = |item: &str| match project_of(item) {
            None => true,
            Some(project) => scope.contains(project),
        };
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let mut mutated = !updates.is_empty();
        for upd in updates {
            match upd {
                RefreshUpdate::Present(item, path, sig, sha) => {
                    note(&mut held, &item, Some(sha), path, sig);
                }
                RefreshUpdate::Gone(item, path, sig) => {
                    note(&mut held, &item, None, path, sig);
                }
            }
        }
        let gone: Vec<String> = held
            .rows
            .iter()
            .filter(|(item, row)| row.sha.is_some() && mine(item) && !present.contains(*item))
            .map(|(item, _)| item.clone())
            .collect();
        if !gone.is_empty() {
            mutated = true;
        }
        for item in gone {
            if let Some(row) = held.rows.get(&item) {
                let (path, sig) = (row.path.clone(), row.sig);
                note(&mut held, &item, None, path, sig);
            }
        }
        if mutated {
            self.sync_snapshot(&held);
        }
        let seq = held.seq;
        if let Some(want) = want {
            let items = want
                .iter()
                .map(|item| {
                    // gen3 asks the held body only for a name it makes in scope; anything else is `gone`.
                    let path = if item_ok(item) && mine(item) {
                        held.rows
                            .get(item)
                            .and_then(|row| row.sha.as_ref().map(|_| row.path.clone()))
                    } else {
                        None
                    };
                    (item.clone(), path)
                })
                .collect();
            return AnswerPlan::Want { seq, items };
        }
        let after = cursor.and_then(|c| {
            let epoch_same = c.get("epoch").and_then(Value::as_str) == Some(self.epoch.as_str());
            let projects_same = c.get("projects").and_then(Value::as_array).is_some_and(|p| {
                let mut given: Vec<&str> = p.iter().filter_map(Value::as_str).collect();
                given.sort_unstable();
                given == projects
            });
            (epoch_same && projects_same)
                .then(|| c.get("seq").and_then(Value::as_u64))
                .flatten()
        });
        let Some(after) = after else {
            let mut manifest = Map::new();
            for (item, row) in held.rows.iter() {
                if let Some(sha) = &row.sha {
                    if mine(item) {
                        manifest.insert(item.clone(), Value::from(sha.clone()));
                    }
                }
            }
            return AnswerPlan::Full { seq, manifest };
        };
        let mut items = Vec::new();
        for item in held.order.iter() {
            let Some(row) = held.rows.get(item) else {
                continue;
            };
            let Some(seq_at) = row_seq(&held, item) else {
                continue;
            };
            if seq_at <= after {
                continue;
            }
            let in_scope = mine(item);
            let path = if in_scope {
                row.sha.as_ref().map(|_| row.path.clone())
            } else {
                None
            };
            items.push((item.clone(), seq_at, in_scope, path));
        }
        AnswerPlan::Changes { after, items }
    }

    /// One answer (`Feed.answer`): bodies for `want`, the manifest for a cursor of another epoch or
    /// project set, else the changes past it.
    fn answer(
        &self,
        cursor: Option<&Value>,
        projects: &[String],
        want: Option<&[String]>,
        page_bytes: usize,
    ) -> Value {
        let plan = self.refresh_and_plan(cursor, projects, want);
        let mut out = Map::new();
        out.insert("epoch".into(), Value::from(self.epoch.clone()));
        out.insert("projects".into(), json!(projects));
        out.insert("at".into(), Value::from(time::now()));

        match plan {
            AnswerPlan::Want { seq, items } => {
                let mut bodies = Vec::new();
                let mut size = 0usize;
                let mut rest = Vec::new();
                for (item, path) in items {
                    let body = path.as_deref().and_then(|p| self.read_file(p));
                    match body {
                        None => bodies.push(json!({"item": item, "gone": true})),
                        Some(body) => {
                            if !bodies.is_empty() && size + body.len() > page_bytes {
                                rest.push(Value::from(item));
                                continue;
                            }
                            size += body.len();
                            let mut row = encode_body(&body);
                            row.insert("item".into(), Value::from(item));
                            row.insert("sha".into(), Value::from(crypto::sha256_hex(&body)));
                            bodies.push(Value::Object(row));
                        }
                    }
                }
                out.insert("bodies".into(), Value::Array(bodies));
                out.insert("rest".into(), Value::Array(rest));
                out.insert("seq".into(), Value::from(seq));
                Value::Object(out)
            }
            AnswerPlan::Full { seq, manifest } => {
                out.insert("full".into(), Value::Bool(true));
                out.insert("seq".into(), Value::from(seq));
                out.insert("manifest".into(), Value::Object(manifest));
                Value::Object(out)
            }
            AnswerPlan::Changes { after, items } => {
                let mut sent = Vec::new();
                let mut last = after;
                let mut size = 0usize;
                let mut more = false;
                for (item, seq_at, in_scope, path) in items {
                    if !in_scope {
                        last = seq_at;
                        continue;
                    }
                    match path.as_deref().map(|p| self.read_file(p)) {
                        None | Some(None) => {
                            last = seq_at;
                            sent.push(json!({"item": item, "gone": true}));
                        }
                        Some(Some(body)) => {
                            if !sent.is_empty() && size + body.len() > page_bytes {
                                // The cursor stays at the last SENT seq, so the next page starts here, not past it.
                                more = true;
                                break;
                            }
                            last = seq_at;
                            size += body.len();
                            let mut out_row = encode_body(&body);
                            out_row.insert("item".into(), Value::from(item));
                            out_row.insert("sha".into(), Value::from(crypto::sha256_hex(&body)));
                            sent.push(Value::Object(out_row));
                        }
                    }
                }
                out.insert("changes".into(), Value::Array(sent));
                out.insert("seq".into(), Value::from(last));
                out.insert("more".into(), Value::Bool(more));
                Value::Object(out)
            }
        }
    }
}

/// An item's last-change seq, held beside the order (`Feed.order[item]`).
fn row_seq(held: &Held, item: &str) -> Option<u64> {
    held.seqs.get(item).copied()
}

/// The store entries a walk keeps: every regular `.md` file whose name does not start a dot segment
/// (`_entry_files`, then the name grammar).
fn store_entry(name: &str) -> bool {
    name.ends_with(".md") && segment_ok(name)
}

/// Record one change: the item moves to the end of the order with the next seq (`Feed._note`).
fn note(held: &mut Held, item: &str, sha: Option<String>, path: PathBuf, sig: Sig) {
    let unchanged = match (held.rows.get(item).and_then(|r| r.sha.as_ref()), sha.as_ref()) {
        (Some(was), Some(now)) => was == now,
        (None, None) => true,
        _ => false,
    };
    if unchanged {
        if let Some(row) = held.rows.get_mut(item) {
            row.path = path;
            row.sig = sig;
        }
        return;
    }
    held.seq += 1;
    held.seqs.insert(item.to_string(), held.seq);
    held.rows.insert(
        item.to_string(),
        HeldItem {
            sha,
            path,
            sig,
        },
    );
    held.order.retain(|name| name != item);
    held.order.push(item.to_string());
}

/// The beats the duty answers on the wire, one per call.
impl Duty for ReplicaDuty {
    /// The replica feed's held items (values by size alone) and their order.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{bytes_of, shallow_hash};
        vec![fleetd_infra::heap::Reading::new("store.replica.held", "replica.rs:Held", "replica.state_records")
            .read(&self.held, |r, h| r.entries(h.rows.len()).bytes(shallow_hash(&h.rows) as u64 + bytes_of(&h.seqs) + bytes_of(&h.order)))]
    }

    fn number(&self) -> u8 {
        11
    }

    fn ops(&self) -> &[&'static str] {
        &OPS
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let request = call.request;
        // gen3 reads every member with `request.get`, so a member sent as JSON null is None (the
        // absent case) and only a member of the wrong type is refused.
        let cursor = match request.get("cursor") {
            None | Some(Value::Null) => None,
            Some(v @ Value::Object(_)) => Some(v),
            Some(_) => return Err(invalid()),
        };
        let projects: Vec<String> = match request.get("projects") {
            None | Some(Value::Null) => self.words(PROJECTS_KEY),
            Some(Value::Array(rows)) if rows.iter().all(|p| p.as_str().is_some_and(segment_ok)) => {
                let mut got: Vec<String> = rows
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                got.sort();
                got.dedup();
                got
            }
            Some(_) => return Err(invalid()),
        };
        let want: Option<Vec<String>> = match request.get("want") {
            None | Some(Value::Null) => None,
            Some(Value::Array(rows)) if rows.iter().all(Value::is_string) => Some(
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            ),
            Some(_) => return Err(invalid()),
        };
        let hold_ms = match request.get("hold_ms") {
            None | Some(Value::Null) => self.setting_u64(HOLD_KEY, DEFAULT_HOLD_MS),
            Some(v) => match v.as_u64() {
                Some(ms) => ms,
                None => return Err(invalid()),
            },
        };
        let page = self.setting_u64(PAGE_KEY, DEFAULT_PAGE_BYTES as u64) as usize;
        let tick = Duration::from_millis(self.setting_u64(TICK_KEY, DEFAULT_TICK_MS));
        // Hold under four fifths of what the front gave this call (gen3 `handler_timeout * 0.8`).
        let hold = Duration::from_millis(hold_ms).min(call.left().mul_f64(0.8));
        let deadline = Instant::now() + hold;
        let before_seq = cursor.and_then(|c| c.get("seq").and_then(Value::as_u64));
        loop {
            let got = self.answer(cursor, &projects, want.as_deref(), page);
            let fresh = want.is_some()
                || got.get("full").and_then(Value::as_bool) == Some(true)
                || got
                    .get("changes")
                    .and_then(Value::as_array)
                    .is_some_and(|c| !c.is_empty())
                || got.get("seq").and_then(Value::as_u64) != before_seq;
            if fresh || Instant::now() + tick > deadline {
                return Ok(got);
            }
            std::thread::sleep(tick.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn writes(&self, _op: &str) -> Option<Writes> {
        None
    }
}

/// The `store/...` name a root's files hang under (`replica._root_item`).
fn root_item(root: &StoreRoot) -> String {
    if matches!(root.name, "adopted" | "fleet-global") {
        return format!("store/{}", root.name);
    }
    let project = root
        .scope
        .split_once(':')
        .map(|(_, p)| p)
        .unwrap_or(&root.scope);
    if root.name == "adopted-project" {
        // A claude project memory folder is `<projects>/<slug of the cwd>/memory`: the slug tells two apart.
        let norm = normalize(&root.dir);
        let slug: Vec<String> = [norm.parent(), Some(&norm)]
            .into_iter()
            .flatten()
            .filter_map(|p| p.file_name())
            .map(|s| s.to_string_lossy().trim_start_matches('.').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        return format!("store/adopted-project/{project}/{}", slug.join("-"));
    }
    format!("store/project/{project}")
}

/// `os.path.normpath` for an absolute path: drop `.` segments and fold `..`.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The entry files under a store root's scan directories, as (path under the root, path, signature). The
/// owner's walk takes every regular `.md` file and names it by its path inside the root, so a nested
/// entry keeps its directories (`replica._store` -> `os.path.relpath(path, triple[2])`).
fn walk_store(root: &StoreRoot) -> Vec<(String, PathBuf, Sig)> {
    let mut out = Vec::new();
    // The prefix is the root itself: `dirs()` are its subdirectories for a fleet root, and for an
    // adopted root the root IS the scanned dir, so its parent would double `adopted/`.
    let under = root.dir.as_path();
    for dir in root.dirs() {
        for (name, path, sig) in walk_dir(&dir, store_entry) {
            let rel = path
                .strip_prefix(under)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(name);
            out.push((rel, path, sig));
        }
    }
    out
}

/// A reflex folder's files: `reflex-*.md`, which is what the reflex reader lists
/// (`replica._listing`).
fn walk_reflexes(dir: &Path) -> Vec<(String, PathBuf, Sig)> {
    walk_dir(dir, |name| {
        name.starts_with("reflex-") && name.ends_with(".md")
    })
}

fn walk_dir(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<(String, PathBuf, Sig)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            keep(&name).then(|| (name, e.path()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .filter_map(|(name, path)| stamp_of(&path).map(|sig| (name, path, sig)))
        .collect()
}

/// A regular file's (len, mtime_ns, ino), or None when it is absent or not a regular file.
fn stamp_of(path: &Path) -> Option<Sig> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    let (mtime_ns, ino) = {
        use std::os::unix::fs::MetadataExt;
        (
            i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            meta.ino(),
        )
    };
    #[cfg(not(unix))]
    let (mtime_ns, ino) = (0, 0);
    Some((meta.len(), mtime_ns, ino))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lock-free O(1) heap-census snapshot of `ReplicaDuty`'s held feed state.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct ReplicaHeldSnapshot {
        entries: usize,
        bytes: u64,
    }

    impl ReplicaDuty {
        /// Lock-free O(1) snapshot of the feed's held item count and heap bytes.
        fn held_snapshot(&self) -> ReplicaHeldSnapshot {
            ReplicaHeldSnapshot {
                entries: self.held_entries.load(Ordering::Relaxed),
                bytes: self.held_bytes.load(Ordering::Relaxed),
            }
        }
    }

    #[test]
    fn item_names_follow_gen3s_grammar() {
        assert!(item_ok("store/fleet-global/premises/a.md"));
        assert!(item_ok("store/project/alpha/premises/a.md"));
        assert!(item_ok("store/adopted-project/alpha/dir-memory/a.md"));
        assert!(item_ok("reflexes/global/reflex-one.md"));
        assert!(item_ok("settings/fleet.json"));
        assert!(item_ok("state/hub-pool-policy.json"));
        assert!(!item_ok("store/nowhere/a.md"), "unknown store head");
        assert!(
            !item_ok("store/project/a.md"),
            "project needs a segment below it"
        );
        assert!(!item_ok("store/fleet-global/../a.md"), "no ..");
        assert!(!item_ok("store/fleet-global/.hidden.md"), "no leading dot");
        assert!(!item_ok("other/thing"));
    }

    #[test]
    fn an_item_belongs_to_the_project_its_name_carries() {
        assert_eq!(project_of("store/fleet-global/premises/a.md"), None);
        assert_eq!(
            project_of("store/project/alpha/premises/a.md"),
            Some("alpha")
        );
        assert_eq!(
            project_of("store/adopted-project/beta/dir-memory/a.md"),
            Some("beta")
        );
        assert_eq!(project_of("settings/fleet.json"), None);
    }

    #[test]
    fn a_body_rides_as_text_or_b64() {
        assert_eq!(encode_body(b"hello")["text"], "hello");
        assert!(encode_body(&[0xff, 0x00])["b64"].is_string());
    }

    #[test]
    fn replica_answer_does_not_hold_held_mutex_across_disk_reads() {
        let dir = std::env::temp_dir().join(format!(
            "gen5-replica-busy-lock-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let premises = global.join("premises");
        fs::create_dir_all(&premises).unwrap();
        let payload = "p".repeat(8192);
        let mut want = Vec::new();
        for i in 0..250usize {
            let name = format!("prior-item-{i:04}.md");
            fs::write(premises.join(&name), format!("---\nid: item-{i}\n---\n{payload}\n")).unwrap();
            want.push(format!("store/fleet-global/premises/{name}"));
        }

        let duty = ReplicaDuty::with_fab_home(&global, None);
        CHECKED_READS.set(Some(0));
        // A cold manifest reads each file to hash it; warm answers read only the bodies.
        let full = duty.answer(None, &[], None, DEFAULT_PAGE_BYTES);
        assert_eq!(full["manifest"].as_object().unwrap().len(), 250);
        assert_eq!(CHECKED_READS.replace(Some(0)), Some(250), "refresh reads");
        let snap = duty.held_snapshot();
        assert_eq!(snap.entries, 250, "held_snapshot must count all held items: {snap:?}");
        assert!(snap.bytes >= 250 * 64, "held_snapshot must report real heap bytes: {snap:?}");
        // Even while refresh_lock is held (simulating an active disk walk), held.try_lock() and
        // held_snapshot() both succeed immediately without blocking.
        {
            let _refresh = duty.refresh_lock.lock().unwrap();
            assert!(duty.held.try_lock().is_ok(), "held must not be locked during refresh walk");
            assert_eq!(duty.held_snapshot(), snap);
        }

        let got = duty.answer(None, &[], Some(&want), DEFAULT_PAGE_BYTES);
        let bodies = got["bodies"].as_array().unwrap();
        assert_eq!(bodies.len(), 250);
        assert!(bodies.iter().all(|row| row["text"].is_string()));
        assert_eq!(CHECKED_READS.replace(Some(0)), Some(250), "want reads");

        let cursor = json!({"epoch": full["epoch"], "projects": [], "seq": 0});
        let delta = duty.answer(Some(&cursor), &[], None, DEFAULT_PAGE_BYTES);
        assert_eq!(delta["changes"], got["bodies"]);
        assert_eq!(CHECKED_READS.take(), Some(250), "changes reads");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression for READ-AFTER P2 on 61143ec2f: `ReplicaDuty::new` resolves `fab_home` via
    /// `fleetd_infra::fabhome::composed` matching `SettingsDuty::new` (so `<estate>/.fleet/_global`
    /// serves `<estate>/.fab/_global/settings.json` as `settings/fab.json` even with `FAB_HOME` unset),
    /// and expands/normalizes `FAB_HOME` through `fabhome::absolute` for both `_global` and opaque roots.
    #[test]
    fn replica_new_resolves_composed_fab_home_and_expands_pinned_fab_home() {
        let dir = std::env::temp_dir().join(format!(
            "gen5-replica-fabhome-cure-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let global = dir.join(".fleet/_global");
        let fab_global = dir.join(".fab/_global");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&fab_global).unwrap();
        fs::write(global.join("settings.json"), "{\"x\":1}\n").unwrap();
        fs::write(fab_global.join("settings.json"), "{\"fab\":true}\n").unwrap();

        // Unset FAB_HOME: `<estate>/.fleet/_global` resolves sibling `<estate>/.fab` and serves settings/fab.json.
        let duty = ReplicaDuty::new_in(&global, &|_| None);
        assert_eq!(duty.fab_home.as_deref(), Some(dir.join(".fab").as_path()));
        let got = duty.answer(None, &[], None, 4_000_000);
        let manifest = got["manifest"].as_object().expect("manifest");
        assert!(
            manifest.contains_key("settings/fab.json"),
            "ReplicaDuty::new must include settings/fab.json from sibling .fab: {manifest:?}"
        );
        assert!(
            manifest.contains_key("settings/fleet.json"),
            "ReplicaDuty::new must include settings/fleet.json: {manifest:?}"
        );

        // Pinned FAB_HOME with `~` and `..` expands and normalizes via fabhome::absolute.
        let home_str = dir.to_string_lossy().into_owned();
        let env_tilde = |k: &str| match k {
            "FAB_HOME" => Some("~/x/../custom-fab".to_string()),
            "HOME" => Some(home_str.clone()),
            _ => None,
        };
        let pinned_global = ReplicaDuty::new_in(&global, &env_tilde);
        assert_eq!(
            pinned_global.fab_home.as_deref(),
            Some(dir.join("custom-fab").as_path())
        );

        // Opaque root (not ending in `_global`): expands FAB_HOME via fabhome::absolute, else `<root>/.fab`.
        let opaque = dir.join("opaque-root");
        let pinned_opaque = ReplicaDuty::new_in(&opaque, &env_tilde);
        assert_eq!(
            pinned_opaque.fab_home.as_deref(),
            Some(dir.join("custom-fab").as_path())
        );
        let default_opaque = ReplicaDuty::new_in(&opaque, &|_| None);
        assert_eq!(
            default_opaque.fab_home.as_deref(),
            Some(opaque.join(".fab").as_path())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A store file moved away and put back unchanged (same inode, mtime and size) is reported present again: the
    /// feed's held row is marked gone (sha None) while it is away, and the signature it left with must not hide it
    /// when it returns. Gen3's `_store` puts the path back in `items` because its `root.files` map loses the path
    /// while it is away.
    #[test]
    fn a_store_file_moved_away_and_put_back_unchanged_is_reported_present_again() {
        let dir = std::env::temp_dir().join(format!(
            "gen5-replica-back-unchanged-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let premises = global.join("premises");
        fs::create_dir_all(&premises).unwrap();
        let path = premises.join("back-again.md");
        fs::write(&path, "---\nid: back-again\n---\nbody\n").unwrap();
        let away = dir.join("away.md");

        let duty = ReplicaDuty::with_fab_home(&global, None);
        let full = duty.answer(None, &[], None, DEFAULT_PAGE_BYTES);
        let cursor = json!({"epoch": full["epoch"], "projects": [], "seq": 0});
        let item = "store/fleet-global/premises/back-again.md";
        assert!(full["manifest"].as_object().unwrap().contains_key(item), "{full:?}");

        fs::rename(&path, &away).unwrap();
        let gone = duty.answer(Some(&cursor), &[], None, DEFAULT_PAGE_BYTES);
        let gone_seq = gone["seq"].clone();
        assert!(
            gone["changes"].as_array().unwrap().iter().any(|c| c["item"] == item && c["gone"] == true),
            "moving the file away is a gone change: {gone:?}"
        );

        fs::rename(&away, &path).unwrap();
        let cursor = json!({"epoch": full["epoch"], "projects": [], "seq": gone_seq});
        let back = duty.answer(Some(&cursor), &[], None, DEFAULT_PAGE_BYTES);
        assert!(
            back["changes"].as_array().unwrap().iter().any(|c| c["item"] == item && c["sha"].is_string() && c["text"].is_string()),
            "a file put back unchanged is reported present again: {back:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
