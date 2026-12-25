//! One [`PinnedSource`] per host: the configured entries, the fenced store rows held between calls while their file
//! signatures stand (fleetd-store's `store_jit::lane` law), the project lens, and the settings the restore's own
//! `compaction.rules_chars` bound reads.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fleetd_infra::time::UtcTimestamp;
use fleetd_store::store_jit::FileSig;
use fleetd_store::store_model::{
    expired, gate_ids, rows_of_read_shared, scoped_files, scoped_roots_in_release, StoreEntry, StoreRoot,
};
use fleetd_store::ProjectLens;
use serde_json::Value;

use crate::pinned::{needs_corpus, pinned_admission, pinned_lane, PinnedConfig, PinnedEntry, PinnedLane};
use crate::Object;

/// Default maximum number of `(store_dir, project)` lenses kept warm concurrently in [`PinnedSource`]
/// (`inject.index_projects_max`, catalog default 64).
const PINNED_LENS_CAP: usize = 64;

/// The prepared [`PinnedLane`] of one lens, held while every file signature under its roots is unchanged and no
/// row's `valid_until` has passed. Only the pruned pinned lane (`always` + transitive gate targets) is retained —
/// never the full store corpus — so multi-project lenses cost tens of KiB rather than tens of MiB.
struct HeldRows {
    lens: (PathBuf, Option<String>),
    roots: Vec<StoreRoot>,
    files: Vec<FileSig>,
    until: f64,
    lane: Option<Arc<PinnedLane>>,
}

fn gate_target_slug(gid: &str, cap: usize) -> String {
    let g = gid.trim_matches(fleetd_infra::shell::is_py_space);
    if let Some((etype, rest)) = g.split_once(':') {
        let etype = etype.trim_matches(fleetd_infra::shell::is_py_space);
        let rest = rest.trim_matches(fleetd_infra::shell::is_py_space);
        if !etype.is_empty() && !rest.is_empty() {
            return fleetd_infra::text::pk_slug(rest, cap);
        }
    }
    fleetd_infra::text::pk_slug(g, cap)
}

/// Build the sorted [`PinnedLane`] directly from eligible [`StoreEntry`] refs, converting and retaining ONLY
/// `always` entries and their transitive `gates` targets (never allocating `PinnedEntry` clones for unrelated rows).
fn prepare_pinned_lane(configured: &[PinnedEntry], rows: &[&StoreEntry], slug_cap: usize) -> Option<PinnedLane> {
    let mut candidates = Vec::new();
    candidates.extend(configured.iter().filter(|e| e.load_class == "always").cloned());
    candidates.extend(rows.iter().filter(|e| e.load_class == "always").map(|e| pinned_entry(e)));
    if candidates.is_empty() {
        return None;
    }
    let mut lane = pinned_lane(&candidates, Vec::new());
    if lane.always.is_empty() {
        return None;
    }
    if needs_corpus(&lane.always) {
        let mut needed: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut frontier: Vec<String> = Vec::new();
        for e in &lane.always {
            needed.insert(fleetd_infra::text::pk_slug(&e.id, slug_cap));
            for g in e.gates.iter().map(|s| s.trim_matches(fleetd_infra::shell::is_py_space)).filter(|s| !s.is_empty()) {
                let target = gate_target_slug(g, slug_cap);
                if needed.insert(target.clone()) {
                    frontier.push(target);
                }
            }
        }
        let mut by_slug_cfg: std::collections::HashMap<String, Vec<&PinnedEntry>> = std::collections::HashMap::new();
        for e in configured {
            by_slug_cfg.entry(fleetd_infra::text::pk_slug(&e.id, slug_cap)).or_default().push(e);
        }
        let mut by_slug_store: std::collections::HashMap<String, Vec<&StoreEntry>> = std::collections::HashMap::new();
        for e in rows {
            by_slug_store.entry(fleetd_infra::text::pk_slug(&e.id, slug_cap)).or_default().push(e);
        }
        while let Some(target) = frontier.pop() {
            if let Some(matches) = by_slug_cfg.get(&target) {
                for m in matches {
                    for g in m.gates.iter().map(|s| s.trim_matches(fleetd_infra::shell::is_py_space)).filter(|s| !s.is_empty()) {
                        let next = gate_target_slug(g, slug_cap);
                        if needed.insert(next.clone()) {
                            frontier.push(next);
                        }
                    }
                }
            }
            if let Some(matches) = by_slug_store.get(&target) {
                for m in matches {
                    for g in gate_ids(&m.gates) {
                        let next = gate_target_slug(g, slug_cap);
                        if needed.insert(next.clone()) {
                            frontier.push(next);
                        }
                    }
                }
            }
        }
        let mut corpus = Vec::new();
        for e in configured {
            if needed.contains(&fleetd_infra::text::pk_slug(&e.id, slug_cap)) {
                corpus.push(e.clone());
            }
        }
        for e in rows {
            if needed.contains(&fleetd_infra::text::pk_slug(&e.id, slug_cap)) {
                corpus.push(pinned_entry(e));
            }
        }
        lane.corpus = corpus;
    }
    Some(lane)
}

pub struct PinnedSource {
    entries: Vec<PinnedEntry>,
    store_dir: Option<PathBuf>,
    release_root: Option<PathBuf>,
    settings: Arc<BTreeMap<String, Value>>,
    pinned: PinnedConfig,
    projects: Option<ProjectLens>,
    rows: Mutex<Vec<HeldRows>>,
}

impl PinnedSource {
    /// The pinned lanes held per store lens read, for the heap census: one entry per lens, each lane's corpus counted
    /// (main holds the built lane, not its fenced rows, so its bytes read UNKNOWN).
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new("hooks.pinned_rows", "pinnedlane.rs:PinnedSource::rows", "store lenses read").read(&self.rows, |r, held| {
            r.entries(held.iter().filter_map(|h| h.lane.as_ref()).map(|l| l.corpus.len()).sum())
        })
    }

    pub(crate) fn new(
        entries: Vec<PinnedEntry>,
        store_dir: Option<PathBuf>,
        release_root: Option<PathBuf>,
        settings: Arc<BTreeMap<String, Value>>,
        pinned: PinnedConfig,
    ) -> Self {
        let projects = store_dir.as_deref().map(ProjectLens::new);
        Self { entries, store_dir, release_root, settings, pinned, projects, rows: Mutex::new(Vec::new()) }
    }

    pub(crate) fn project_for_cwd(&self, cwd: &str) -> Option<String> {
        self.projects.as_ref()?.project_for_cwd(cwd)
    }

    /// The project this call's store read is scoped to: the registry's answer for the payload's cwd.
    pub(crate) fn project_of(&self, payload: &Object) -> Option<String> {
        self.project_for_cwd(payload.get("cwd").and_then(Value::as_str)?)
    }
}

pub(crate) fn valid_seat_record_name(seat: &str) -> bool {
    !seat.is_empty()
        && seat.len() <= 64
        && seat != "."
        && seat != ".."
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn seat_project_in(roots: &[&std::path::Path], seat: &str) -> Option<String> {
    if !valid_seat_record_name(seat) {
        return None;
    }
    let file_name = format!("{seat}.json");
    for root in roots {
        let path = root.join("seats").join(&file_name);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            Ok(_) => {}
        }
        let Ok((bytes, truncated)) = fleetd_infra::fs::read_no_follow(&path, 64 * 1024, false) else {
            return None;
        };
        if truncated {
            return None;
        }
        let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else {
            return None;
        };
        return doc
            .get("project")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    None
}

impl PinnedSource {

    /// Load or reuse the pre-built pruned [`PinnedLane`] of this lens (`None` when no `store_dir` is configured).
    fn lens_snapshot(&self, project: Option<&str>) -> Option<Option<Arc<PinnedLane>>> {
        let store_dir = self.store_dir.as_deref()?;
        let now = UtcTimestamp::now()?.as_unix_f64();
        // `scoped_roots_in_release` reads only `FLEET_ADOPTED_DIR` from the environment.
        let mut environ: BTreeMap<String, String> = BTreeMap::new();
        if let Ok(v) = std::env::var("FLEET_ADOPTED_DIR") {
            environ.insert("FLEET_ADOPTED_DIR".to_string(), v);
        }
        let roots = scoped_roots_in_release(
            store_dir,
            &environ,
            project,
            self.release_root.as_deref(),
        );
        let files = scoped_files(&roots);
        let sigs: Vec<FileSig> = files.iter().map(|f| f.sig.clone()).collect();
        let lens = (store_dir.to_path_buf(), project.map(str::to_string));
        {
            let mut held = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|h| {
                h.lens == lens && now < h.until && h.roots == roots && h.files == sigs
            }) {
                let lane = held[pos].lane.as_ref().map(Arc::clone);
                fleetd_infra::filecache::touch(&mut held, pos);
                return Some(lane);
            }
        }
        // Lock-free parse outside the mutex, reusing settled Arc<StoreEntry> across lenses and 1-file edits.
        let racy = fleetd_store::store_jit::racy_s(store_dir);
        let read = rows_of_read_shared(store_dir, &roots, &files, racy, now);
        let eligible = eligible_rows(&read.rows, project, now);
        let until = eligible
            .iter()
            .map(|e| e.valid_until.trim())
            .filter(|v| !v.is_empty())
            .filter_map(fleetd_store::time::iso_epoch)
            .filter(|t| *t > now)
            .fold(f64::INFINITY, f64::min);
        let prepared = prepare_pinned_lane(&self.entries, &eligible, self.pinned.slug_cap).map(Arc::new);
        if !read.unverified && sigs.iter().all(|sig| now - sig.changed_s() >= racy) {
            let cap = self
                .settings
                .get("inject.index_projects_max")
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 1.0).map(|f| f as u64)))
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (1..=4096).contains(n))
                .unwrap_or(PINNED_LENS_CAP);
            let mut held = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(&mut held, cap, HeldRows {
                lens,
                roots,
                files: sigs,
                until,
                lane: prepared.as_ref().map(Arc::clone),
            }, |a, b| a.lens == b.lens);
        }
        Some(prepared)
    }

    /// Warm and return the cached pruned [`PinnedLane`] for `project` (if any `always` entries exist).
    pub(crate) fn cached_lane(&self, project: Option<&str>) -> Option<Arc<PinnedLane>> {
        self.lens_snapshot(project).flatten()
    }

    #[cfg(test)]
    pub(crate) fn cached_lens_count(&self) -> usize {
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The call's pinned lane: the configured entries plus this project's fenced store rows (pre-sorted and pruned
    /// to always-on entries + transitive gate targets).
    pub(crate) fn build_pinned_lane(&self, project: Option<&str>) -> Option<PinnedLane> {
        if let Some(lane) = self.lens_snapshot(project) {
            return lane.map(|l| (*l).clone());
        }
        prepare_pinned_lane(&self.entries, &[], self.pinned.slug_cap)
    }

    pub(crate) fn rules_restore(&self, payload: &Object, laid: Option<&BTreeMap<String, Value>>) -> Result<String, String> {
        const RULES_HEAD: &str =
            "Standing rules you were injected every turn before this compaction, restored (the pinned lane, fleet store pinned):";
        const RULES_CHARS: &str = "compaction.rules_chars";
        let budget = laid
            .unwrap_or(&self.settings)
            .get(RULES_CHARS)
            .or_else(|| crate::facts::catalog_default(RULES_CHARS))
            .and_then(Value::as_i64)
            .filter(|n| *n > 0);
        let Some(budget) = budget else { return Ok(String::new()) };
        let budget = budget as usize;
        let Some(lane) = self.build_pinned_lane(self.project_of(payload).as_deref()) else {
            return Ok(String::new());
        };
        let mut pinned_cfg = self.pinned.clone();
        pinned_cfg.pinned_budget = budget;
        let admitted = pinned_admission(&lane, &[], &pinned_cfg)
            .map_err(|e| format!("not_moved:powercompact.rules_{}", e.to_string().to_lowercase()))?;
        if admitted.lines.is_empty() && admitted.dropped_ids.is_empty() {
            return Ok(String::new());
        }
        let mut out: Vec<String> = Vec::new();
        if !admitted.lines.is_empty() {
            out.push(RULES_HEAD.to_string());
            out.extend(admitted.lines);
        }
        if !admitted.dropped_ids.is_empty() {
            let shown: Vec<&str> = admitted.dropped_ids.iter().take(6).map(String::as_str).collect();
            out.push(format!(
                "Cut to keep {RULES_CHARS}={budget}: {} standing rules ({}).",
                admitted.dropped_ids.len(),
                shown.join(", ")
            ));
        }
        Ok(out.join("\n"))
    }

    /// The store rows behind the typed ids a seat's fire log names (`wanted`), keyed by the id the log used: a JIT
    /// delivery's `type:id` or a pinned one's slug-capped [`crate::pinned::typed_id`]. The always-on rows are left out:
    /// they are the rules restore's, delivered or named in its cut line. One read of the project's lens, uncached: it
    /// runs once per compaction start (crate::powercompact::practices).
    pub(crate) fn practice_entries(&self, payload: &Object, wanted: &std::collections::HashSet<String>) -> BTreeMap<String, PinnedEntry> {
        let mut out = BTreeMap::new();
        let (Some(store_dir), Some(now)) = (self.store_dir.as_deref(), UtcTimestamp::now().map(UtcTimestamp::as_unix_f64)) else {
            return out;
        };
        if wanted.is_empty() {
            return out;
        }
        let project = self.project_of(payload);
        let mut environ: BTreeMap<String, String> = BTreeMap::new();
        if let Ok(v) = std::env::var("FLEET_ADOPTED_DIR") {
            environ.insert("FLEET_ADOPTED_DIR".to_string(), v);
        }
        let roots = scoped_roots_in_release(store_dir, &environ, project.as_deref(), self.release_root.as_deref());
        let files = scoped_files(&roots);
        let racy = fleetd_store::store_jit::racy_s(store_dir);
        let read = rows_of_read_shared(store_dir, &roots, &files, racy, now);
        for e in eligible_rows(&read.rows, project.as_deref(), now).into_iter().filter(|e| e.load_class != "always") {
            let full = format!("{}:{}", e.entry_type, e.id);
            let capped = crate::pinned::typed_id_of(&e.entry_type, &e.id, self.pinned.slug_cap);
            for key in [full, capped] {
                if wanted.contains(&key) && !out.contains_key(&key) {
                    out.insert(key, pinned_entry(e));
                }
            }
        }
        out
    }
}

/// The rows a lens injects: live or provisional, unexpired, not superseded, and scoped into `project`.
fn eligible_rows<'r>(rows: &'r [Arc<StoreEntry>], project: Option<&str>, now: f64) -> Vec<&'r StoreEntry> {
    let superseded = fleetd_store::store_resolve::superseded_row_indices(rows, project, now);
    rows.iter()
        .enumerate()
        .filter(|(i, e)| {
            !superseded.contains(i)
                && matches!(e.status.as_str(), "live" | "provisional")
                && !expired(e, now)
                && project.is_none_or(|p| e.injects_into(Some(p), true))
        })
        .map(|(_, e)| Arc::as_ref(e))
        .collect()
}

fn pinned_entry(e: &StoreEntry) -> PinnedEntry {
    PinnedEntry {
        id: e.id.clone(),
        etype: e.entry_type.clone(),
        statement: e.statement.clone(),
        gloss: e.gloss.clone(),
        source: e.source().to_string(),
        confidence: e.confidence,
        status: e.status.clone(),
        load_class: e.load_class.clone(),
        stamp: if e.last_updated.is_empty() {
            e.stated_ts.clone()
        } else {
            e.last_updated.clone()
        },
        gates: gate_ids(&e.gates).into_iter().map(str::to_string).collect(),
        valid_until: Some(e.valid_until.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        extra: if e.keywords.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([("keywords".to_string(), Value::String(e.keywords.clone()))])
        },
    }
}

#[cfg(test)]
mod hot25_round4_tests {
    use super::*;
    use std::fs::{self, File};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use serde_json::{json, Map};

    use crate::facts::git::git_cmd_realpath_calls;
    use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
    use crate::host::FactHost;
    use crate::prompt_lanes::reflex_lane;
    use crate::settle::stopreads::ReadsRec;
    use crate::Event;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-hooks-hot25-r4-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn write_settled(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, contents).expect("write file");
        let past = SystemTime::now()
            .checked_sub(Duration::from_secs(15))
            .expect("past timestamp");
        let file = File::options().write(true).open(path).expect("open for mtime");
        file.set_modified(past).expect("backdate mtime");
    }

    fn thread_rchar() -> u64 {
        let io = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        io.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .expect("rchar line")
            .trim()
            .parse()
            .expect("parse rchar")
    }

    fn store_md(etype: &str, id: &str, load_class: &str, keywords: &str, gates: &str) -> String {
        format!(
            "---\nname: {etype}-{id}\nmetadata:\n  type: {etype}\n  id: {id}\n  statement: Statement for {id}\n  gloss: Gloss for {id}\n  confidence: 0.90\n  load_class: {load_class}\n  status: live\n  keywords: {keywords}\n  gates: {gates}\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\nBody for {id}\n"
        )
    }

    #[test]
    fn r4_stop_reply_data_projects_census_df_to_entry_probes_and_caches_index() {
        let dir = scratch("stop-reply-census");
        write_settled(
            &dir.join("premises/reply-a.md"),
            &store_md("prior", "reply-a", "jit", "route:arrival.reply, alpha_probe, beta_probe", ""),
        );
        write_settled(
            &dir.join("premises/reply-b.md"),
            &store_md("prior", "reply-b", "jit", "route:arrival.reply, gamma_probe", ""),
        );
        let mut df = Map::new();
        for i in 0..5000 {
            df.insert(format!("noise_word_{i:04}"), json!(i % 50 + 1));
        }
        df.insert("alpha_probe".into(), json!(42));
        df.insert("gamma_probe".into(), json!(7));
        write_settled(
            &dir.join(".state/prompt-census.json"),
            &json!({ "turns": 3835, "df": df }).to_string(),
        );

        let mut payload = Map::new();
        payload.insert("last_assistant_message".into(), json!("checking alpha_probe"));
        let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            scalars,
            payload,
            BTreeMap::new(),
            Arc::new(BTreeMap::new()),
            Arc::new(FactCaps::default()),
            None,
        );
        let mut host = CallFactHost::with_live_readers(Arc::new(ctx));
        let reply_data = host.read("stop.reply_data", &Value::Null).expect("stop.reply_data");
        assert_eq!(reply_data["census"]["turns"], json!(3835));
        let census_df = reply_data["census"]["df"].as_object().expect("census.df object");
        assert_eq!(census_df.get("alpha_probe"), Some(&json!(42)));
        assert_eq!(census_df.get("gamma_probe"), Some(&json!(7)));
        assert!(
            census_df.len() <= 20,
            "stop.reply_data must project census.df to entry probes instead of sending all {} keys across QuickJS",
            census_df.len()
        );

        // Also verify prebuilt stop-reply-index.json is stat-cached instead of re-read on every Stop.
        let mut big_entries = Vec::new();
        for i in 0..400 {
            big_entries.push(json!({
                "id": format!("idx-{i:03}"),
                "type": "prior",
                "line": format!("Prior line {i} {}", "x".repeat(160)),
                "confidence": 0.9,
                "recency": 1.0,
                "probes": [["alpha_probe", false]],
                "answers": []
            }));
        }
        let idx_doc = json!({
            "v": 2,
            "entries": big_entries,
            "df": { "alpha_probe": 1 }
        })
        .to_string();
        assert!(idx_doc.len() > 80_000);
        write_settled(&dir.join(".state/rulehost/stop-reply-index.json"), &idx_doc);

        let make_host = || {
            let mut p = Map::new();
            p.insert("last_assistant_message".into(), json!("checking alpha_probe"));
            let sc = Scalars::from_payload_with_seat(Event::Stop, &p, p.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
            CallFactHost::with_live_readers(Arc::new(LiveFactContext::new(
                dir.clone(),
                dir.clone(),
                sc,
                p,
                BTreeMap::new(),
                Arc::new(BTreeMap::new()),
                Arc::new(FactCaps::default()),
                None,
            )))
        };
        let first = make_host().read("stop.reply_data", &Value::Null).expect("warm read");
        assert_eq!(first["entries"].as_array().map(Vec::len), Some(400));
        let before = thread_rchar();
        let second = make_host().read("stop.reply_data", &Value::Null).expect("cached read");
        let read_bytes = thread_rchar().saturating_sub(before);
        assert_eq!(second["entries"].as_array().map(Vec::len), Some(400));
        assert!(
            read_bytes < 4096,
            "warm stop-reply-index.json read {read_bytes} bytes (file size {}) instead of serving from stat cache",
            idx_doc.len()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_stop_context_reads_roster_once_across_inbox_beacon_and_stop_reads() {
        let dir = scratch("stop-context-roster");
        let chat_dir = dir.join("chat");
        fs::create_dir_all(&chat_dir).expect("create chat_dir");
        let mut seats = Map::new();
        for i in 0..400 {
            seats.insert(
                format!("seat-{i:04}"),
                json!({
                    "session": format!("sess-{i:04}"),
                    "cwd": format!("/tmp/worktree-{i:04}/{}", "a".repeat(120)),
                    "status": "active"
                }),
            );
        }
        seats.insert(
            "neon-seat".into(),
            json!({ "session": "sess-neon", "cwd": "/tmp/neon", "status": "active" }),
        );
        let roster_text = Value::Object(seats).to_string();
        assert!(roster_text.len() > 60_000);
        // Leave mtime fresh (within racy_s) so unshared roster reads hit disk each time.
        fs::write(chat_dir.join(".roster.json"), &roster_text).expect("write roster");

        let mut settings = BTreeMap::new();
        settings.insert("stop_guard.reads_ledger".into(), json!(true));
        settings.insert("stop_guard.inbox_seats".into(), json!(["seat-0001=off"]));
        settings.insert("stop_guard.beacon_seats".into(), json!(["neon-seat=off"]));
        let mut environ = BTreeMap::new();
        environ.insert("FLEET_CHAT_NAME".into(), "neon-seat".into());
        environ.insert("FLEET_CHAT_DIR".into(), chat_dir.to_string_lossy().into_owned());
        environ.insert("FLEET_CHAT_ROOM".into(), "main".into());

        let mut payload = Map::new();
        payload.insert("session_id".into(), json!("sess-neon"));
        payload.insert("last_assistant_message".into(), json!("done"));
        let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let rec = ReadsRec::begin(&settings).expect("stop reads rec");
        let ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            scalars,
            payload,
            environ,
            Arc::new(settings),
            Arc::new(FactCaps::default()),
            None,
        )
        .with_stop_reads(Some(rec));

        let mut host = CallFactHost::with_live_readers(Arc::new(ctx));
        let before = thread_rchar();
        let ans = host.read("stop.context", &Value::Null).expect("stop.context");
        let read_bytes = thread_rchar().saturating_sub(before);
        assert_eq!(ans["seat"], json!("neon-seat"));
        assert_eq!(ans["inbox_enabled"], json!(true));
        assert_eq!(ans["beacon_enabled"], json!(false));
        assert!(
            read_bytes < (roster_text.len() as u64) * 2,
            "stop.context read {read_bytes} bytes for a {}-byte roster (multiple redundant roster reads)",
            roster_text.len()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_pinned_lane_prunes_corpus_to_gate_targets_and_preserves_admission() {
        let dir = scratch("pinned-prune");
        for i in 0..200 {
            write_settled(
                &dir.join(format!("premises/jit-{i:03}.md")),
                &store_md("prior", &format!("jit-{i:03}"), "jit", &format!("kw_{i}"), ""),
            );
        }
        write_settled(
            &dir.join("premises/always-a.md"),
            &store_md("prior", "always-a", "always", "alpha", "jit-042"),
        );
        write_settled(
            &dir.join("premises/always-b.md"),
            &store_md("prior", "always-b", "always", "beta", ""),
        );
        write_settled(
            &dir.join("premises/always-c.md"),
            &store_md("prior", "always-c", "always", "gamma", ""),
        );

        let cfg = PinnedConfig::default();
        let source = PinnedSource::new(
            Vec::new(),
            Some(dir.clone()),
            None,
            Arc::new(BTreeMap::new()),
            cfg.clone(),
        );
        let lane = source.build_pinned_lane(None).expect("pinned lane");
        assert_eq!(lane.always.len(), 3);
        assert!(
            lane.corpus.len() <= 10,
            "build_pinned_lane cloned {} corpus entries instead of pruning to always + gate targets",
            lane.corpus.len()
        );
        let admitted = pinned_admission(&lane, &[], &cfg).expect("pinned admission with gate");
        assert!(
            admitted.lines.iter().any(|l| l.contains("GATE of always-a:") && l.contains("jit-042")),
            "gate target jit-042 must still resolve and render: {:?}",
            admitted.lines
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_reflex_lane_caches_directory_across_prompts_and_invalidates_on_edit() {
        let dir = scratch("reflex-cache");
        for i in 0..80 {
            let body = format!(
                "---\nid: rf-{i:03}\nstatus: live\nsignal: prompt\nproject: \"*\"\npattern: kw_{i:03} | needle_{i:03}\nsteer: Follow reflex rule {i:03} {}\n---\n\nNotes.\n",
                "z".repeat(400)
            );
            write_settled(&dir.join(format!("reflexes/reflex-{i:03}.md")), &body);
        }

        let first = reflex_lane(&dir, None, "please check needle_042 now", 2000).expect("warm hit");
        assert!(first.contains("Follow reflex rule 042"));

        let before = thread_rchar();
        let second = reflex_lane(&dir, None, "please check needle_077 now", 2000).expect("cached hit");
        let read_bytes = thread_rchar().saturating_sub(before);
        assert!(second.contains("Follow reflex rule 077"));
        assert!(
            read_bytes < 4096,
            "second reflex_lane read {read_bytes} bytes across 80 files instead of serving from stat cache"
        );

        // Editing a reflex file must invalidate the cache immediately.
        let edited = "---\nid: rf-077\nstatus: live\nsignal: prompt\nproject: \"*\"\npattern: needle_077\nsteer: Updated steer 077\n---\n";
        fs::write(dir.join("reflexes/reflex-077.md"), edited).expect("update reflex");
        let third = reflex_lane(&dir, None, "please check needle_077 now", 2000).expect("post-edit hit");
        assert!(
            third.contains("Updated steer 077"),
            "edited reflex did not invalidate cache: {third}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_git_calls_skips_realpath_for_non_matching_verbs_and_resolves_once() {
        let dir = scratch("git-calls-verb-first");
        let mut cmds = Vec::new();
        for _ in 0..20 {
            cmds.push(format!("git -C {} status", dir.display()));
        }
        let non_push_cmd = cmds.join(" && ");

        let make_host = |command: String| {
            let mut payload = Map::new();
            payload.insert("tool_name".into(), json!("Bash"));
            payload.insert("tool_input".into(), json!({ "command": command }));
            payload.insert("cwd".into(), json!(dir.to_string_lossy().into_owned()));
            let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
            CallFactHost::with_live_readers(Arc::new(LiveFactContext::new(
                dir.clone(),
                dir.clone(),
                scalars,
                payload,
                BTreeMap::new(),
                Arc::new(BTreeMap::new()),
                Arc::new(FactCaps::default()),
                None,
            )))
        };

        let mut host = make_host(non_push_cmd);
        // Warm shell.parse first so only git.calls work is measured.
        let _ = host.read("shell.parse", &Value::Null).expect("shell.parse");
        let before = git_cmd_realpath_calls();
        let got = host.read("git.calls", &json!({ "verbs": ["push"] })).expect("git.calls");
        let calls = git_cmd_realpath_calls() - before;
        assert_eq!(got, json!([]));
        assert_eq!(
            calls, 0,
            "git.calls({{verbs:[\"push\"]}}) made {calls} realpath calls for 20 non-push git commands"
        );

        // Matching verb with -C resolves realpath once (not twice).
        let mut host2 = make_host(format!("git -C {} push --force origin lane", dir.display()));
        let _ = host2.read("shell.parse", &Value::Null).expect("shell.parse");
        let before2 = git_cmd_realpath_calls();
        let got2 = host2.read("git.calls", &json!({ "verbs": ["push"] })).expect("git.calls push");
        let calls2 = git_cmd_realpath_calls() - before2;
        assert_eq!(got2.as_array().map(Vec::len), Some(1));
        assert_eq!(
            calls2, 1,
            "matching `git -C <dir> push` made {calls2} realpath calls instead of 1"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_cure1_malformed_prompt_census_preserves_parent_indeterminacy() {
        use std::time::Instant;
        use crate::duty::{HooksDuty, HooksDutyConfig};
        use fleetd_infra::duty::{Call, Duty, Roster};

        struct NoRoster;
        impl Roster for NoRoster {
            fn known(&self, _: &str) -> Option<bool> { None }
        }

        const STOP_CLEAN_TS: &str = include_str!("../../../../rules/stop_clean.ts");

        let dir = scratch("cure1-malformed-census");
        let rules = dir.join("rules");
        let chat = dir.join("chat");
        fs::create_dir_all(&rules).expect("create rules");
        fs::create_dir_all(&chat).expect("create chat");
        fs::write(rules.join("stop_clean.ts"), STOP_CLEAN_TS).expect("write stop_clean.ts");
        fs::write(chat.join(".roster.json"), r#"{"seat-a":{"session":"sess-c1"}}"#)
            .expect("write roster");
        fs::write(
            dir.join("settings.json"),
            json!({ "stop_guard.inbox": false, "stop_guard.beacon": false }).to_string(),
        )
        .expect("write settings");
        write_settled(
            &dir.join("premises/reply-a.md"),
            &store_md("prior", "reply-a", "jit", "route:arrival.reply, alpha_probe", ""),
        );

        let read_reply_data = || {
            let mut payload = Map::new();
            payload.insert("last_assistant_message".into(), json!("alpha_probe"));
            let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
            let ctx = LiveFactContext::new(
                dir.clone(),
                dir.clone(),
                scalars,
                payload,
                BTreeMap::new(),
                Arc::new(BTreeMap::new()),
                Arc::new(FactCaps::default()),
                None,
            );
            let mut host = CallFactHost::with_live_readers(Arc::new(ctx));
            host.read("stop.reply_data", &Value::Null).expect("stop.reply_data")
        };

        let eval_stop_clean = |attempt: &str| {
            let mut config = crate::rulewall::chain(&dir);
            config.rules_dir = Some(rules.clone());
            config.settings.insert("stop.inbox_enabled".into(), json!(false));
            config.settings.insert("stop.beacon_enabled".into(), json!(false));
            let duty = HooksDuty::with_config(config, HooksDutyConfig::default()).expect("duty");
            let req = json!({
                "event": "Stop",
                "attempt": attempt,
                "env": { "FLEET_CHAT_NAME": "seat-a", "FLEET_CHAT_DIR": chat },
                "payload": {
                    "hook_event_name": "Stop",
                    "session_id": "sess-c1",
                    "stop_hook_active": false,
                    "last_assistant_message": "alpha_probe"
                }
            });
            duty.call(&Call {
                op: "hook.policy",
                request: req.as_object().unwrap(),
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            })
            .expect("hook.policy")
        };

        let census_path = dir.join(".state/prompt-census.json");
        let latch_path = dir.join("stopreply/sess-c1.latch");

        // (1) Missing `df` on measured turns: parent passed `{"turns": 500}` verbatim so stop_clean.ts:201
        // throws TypeError and leaves the reply indeterminate (never scores/latches).
        write_settled(&census_path, r#"{"turns":500}"#);
        let d1 = read_reply_data();
        assert_eq!(
            d1["census"],
            json!({ "turns": 500 }),
            "malformed census without df must not substitute synthetic empty df: {}",
            d1["census"]
        );
        let r1 = eval_stop_clean("c1-missing-df");
        assert_ne!(
            r1["exit"], 2,
            "stop-clean must leave missing-df census indeterminate instead of refusing/latching: {r1}"
        );
        assert!(!latch_path.exists(), "missing-df census must not latch");

        // (2) Null `df` on measured turns: parent passed `{"turns": 500, "df": null}` verbatim.
        write_settled(&census_path, r#"{"turns":500,"df":null}"#);
        let d2 = read_reply_data();
        assert_eq!(
            d2["census"],
            json!({ "turns": 500, "df": null }),
            "malformed census with df:null must pass through verbatim: {}",
            d2["census"]
        );
        let r2 = eval_stop_clean("c1-null-df");
        assert_ne!(
            r2["exit"], 2,
            "stop-clean must leave df:null census indeterminate instead of refusing/latching: {r2}"
        );
        assert!(!latch_path.exists(), "df:null census must not latch");

        // (3) Non-object `df` string: parent passed `{"turns": 500, "df": "bad"}` verbatim.
        write_settled(&census_path, r#"{"turns":500,"df":"bad"}"#);
        let d3 = read_reply_data();
        assert_eq!(
            d3["census"],
            json!({ "turns": 500, "df": "bad" }),
            "malformed census with string df must pass through verbatim: {}",
            d3["census"]
        );

        // (4) Absent, invalid JSON, and non-object JSON fall back to parent's {turns:0, df:{}}.
        let _ = fs::remove_file(&census_path);
        assert_eq!(read_reply_data()["census"], json!({ "turns": 0, "df": {} }));
        write_settled(&census_path, "{broken json");
        assert_eq!(read_reply_data()["census"], json!({ "turns": 0, "df": {} }));
        write_settled(&census_path, "[1, 2, 3]");
        assert_eq!(read_reply_data()["census"], json!({ "turns": 0, "df": {} }));

        // (5) Valid object `df` still projects to entry probes and preserves other keys.
        write_settled(
            &census_path,
            r#"{"turns":500,"df":{"alpha_probe":100,"noise_word":1},"extra":"keep"}"#,
        );
        let d5 = read_reply_data();
        assert_eq!(
            d5["census"],
            json!({ "turns": 500, "df": { "alpha_probe": 100 }, "extra": "keep" })
        );
        let r5 = eval_stop_clean("c1-common-suppressed");
        assert_ne!(r5["exit"], 2, "common lone probe (100/500 > 0.04) must be suppressed: {r5}");
        assert_eq!(r5["action"], "", "common lone probe must pass quietly: {r5}");

        // (6) Rare probe under valid census still holds as REPLY(reply-a).
        write_settled(&census_path, r#"{"turns":500,"df":{"alpha_probe":1,"noise_word":1}}"#);
        let r6 = eval_stop_clean("c1-rare-holds");
        assert_eq!(r6["exit"], 2, "rare lone probe (1/500 <= 0.04) must hold: {r6}");
        assert!(r6["stderr"].as_str().unwrap_or("").contains("REPLY(reply-a)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_cure2_stop_reply_index_never_caches_absent_or_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("cure2-reply-idx");
        write_settled(
            &dir.join("premises/reply-live.md"),
            &store_md("prior", "reply-live", "jit", "route:arrival.reply, live_probe", ""),
        );
        let idx_path = dir.join(".state/rulehost/stop-reply-index.json");
        let idx_doc = json!({
            "v": 2,
            "entries": [{
                "id": "idx-cached-only",
                "type": "prior",
                "line": "Cached index line",
                "confidence": 0.9,
                "recency": 1.0,
                "probes": [["live_probe", false]],
                "answers": []
            }],
            "df": { "live_probe": 1 }
        })
        .to_string();

        let read_entry_ids = || -> Vec<String> {
            let mut payload = Map::new();
            payload.insert("last_assistant_message".into(), json!("live_probe"));
            let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
            let ctx = LiveFactContext::new(
                dir.clone(),
                dir.clone(),
                scalars,
                payload,
                BTreeMap::new(),
                Arc::new(BTreeMap::new()),
                Arc::new(FactCaps::default()),
                None,
            );
            let mut host = CallFactHost::with_live_readers(Arc::new(ctx));
            let v = host.read("stop.reply_data", &Value::Null).expect("stop.reply_data");
            v["entries"]
                .as_array()
                .expect("entries array")
                .iter()
                .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        };

        // Part A: A settled positive must fall back when it becomes unreadable or is deleted.
        write_settled(&idx_path, &idx_doc);
        assert_eq!(read_entry_ids(), vec!["idx-cached-only".to_string()]);
        let before = fs::metadata(&idx_path).expect("stat readable index");
        // Separate the inode change timestamps even on a tick-granularity filesystem.
        std::thread::sleep(Duration::from_millis(20));
        fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let after = fs::metadata(&idx_path).expect("stat unreadable index");
        assert_eq!(FileSig::of(idx_path.clone(), &before), FileSig::of(idx_path.clone(), &after));
        let unreadable = match fs::read(&idx_path) {
            Err(err) => {
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
                Some(read_entry_ids())
            }
            Ok(_) => None, // A privileged runner may still read mode 000.
        };
        fs::set_permissions(&idx_path, before.permissions()).expect("restore index permissions");
        if let Some(ids) = unreadable {
            assert_eq!(
                ids,
                vec!["reply-live".to_string()],
                "unreadable stop-reply-index.json must fall back even after warming a positive"
            );
        }
        assert_eq!(read_entry_ids(), vec!["idx-cached-only".to_string()]);
        fs::remove_file(&idx_path).expect("remove index");
        assert_eq!(
            read_entry_ids(),
            vec!["reply-live".to_string()],
            "deleted stop-reply-index.json must fall back to live store, never serve cached index"
        );

        // Part B: Transient chmod 000 read error must NOT poison the cache for the same FileSig.
        write_settled(&idx_path, &idx_doc);
        fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        if fs::read(&idx_path).is_err() {
            assert_eq!(read_entry_ids(), vec!["reply-live".to_string()]);
            fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
            assert_eq!(
                read_entry_ids(),
                vec!["idx-cached-only".to_string()],
                "restoring read permission on same FileSig must read index instead of serving cached read-error fallback"
            );
        } else {
            fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        }

        // Part C: Concurrent create/unlink race must never poison absent signature with positive index.
        let _ = fs::remove_file(&idx_path);
        let stage = dir.join(".state/rulehost/stop-reply-index.tmp");
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_w = Arc::clone(&done);
        let idx_w = idx_path.clone();
        let stage_w = stage.clone();
        let doc_w = idx_doc.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..300 {
                let _ = fs::write(&stage_w, &doc_w);
                let _ = fs::rename(&stage_w, &idx_w);
                let _ = fs::remove_file(&idx_w);
            }
            done_w.store(true, std::sync::atomic::Ordering::Release);
        });
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            let _ = read_entry_ids();
        }
        writer.join().expect("join writer");
        let _ = fs::remove_file(&idx_path);
        assert_eq!(
            read_entry_ids(),
            vec!["reply-live".to_string()],
            "absent stop-reply-index.json after create/unlink race must NEVER hit a cached positive index"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_cure4_prompt_caches_do_not_retain_transient_read_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("cure4-read-err");
        // (1) reflex_lane cache must not poison FileSig on EACCES read error.
        let rf_path = dir.join("reflexes/reflex-001.md");
        write_settled(
            &rf_path,
            "---\nid: rf-perm\nstatus: live\nsignal: prompt\nproject: \"*\"\npattern: magic_needle\nsteer: Recovered reflex steer\n---\n",
        );
        fs::set_permissions(&rf_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        if fs::read(&rf_path).is_err() {
            assert_eq!(reflex_lane(&dir, None, "please check magic_needle", 2000), None);
            fs::set_permissions(&rf_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
            let recovered = reflex_lane(&dir, None, "please check magic_needle", 2000)
                .expect("reflex_lane must recover after transient read error on same FileSig");
            assert!(recovered.contains("Recovered reflex steer"));
        } else {
            fs::set_permissions(&rf_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        }

        // (2) cached_prompt_census in lane_stop must not poison FileSig on EACCES read error.
        write_settled(
            &dir.join("premises/reply-p.md"),
            &store_md("prior", "reply-p", "jit", "route:arrival.reply, perm_probe", ""),
        );
        let census_path = dir.join(".state/prompt-census.json");
        write_settled(&census_path, r#"{"turns":3835,"df":{"perm_probe":77}}"#);
        fs::set_permissions(&census_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        if fs::read(&census_path).is_err() {
            let read_census = || {
                let mut payload = Map::new();
                payload.insert("last_assistant_message".into(), json!("perm_probe"));
                let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
                let ctx = LiveFactContext::new(
                    dir.clone(),
                    dir.clone(),
                    scalars,
                    payload,
                    BTreeMap::new(),
                    Arc::new(BTreeMap::new()),
                    Arc::new(FactCaps::default()),
                    None,
                );
                let mut host = CallFactHost::with_live_readers(Arc::new(ctx));
                host.read("stop.reply_data", &Value::Null).expect("stop.reply_data")["census"].clone()
            };
            assert_eq!(read_census(), json!({ "turns": 0, "df": {} }));
            fs::set_permissions(&census_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
            assert_eq!(
                read_census(),
                json!({ "turns": 3835, "df": { "perm_probe": 77 } }),
                "cached_prompt_census must recover after transient read error on same FileSig"
            );
        } else {
            fs::set_permissions(&census_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r6_pinned_source_drops_non_pinned_rows_and_refreshes_incrementally() {
        // mallinfo2 counts every thread's heap, and libtest runs this binary's other tests beside this one, so what they
        // hold lands between the two reads. The reading is taken in a child run of this test alone, on one test thread,
        // where nothing else allocates (the fleetd-fab thread-births check's cure, bb_d3_hotfixes.rs).
        const ALONE: &str = "FLEETD_HOOKS_R6_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let name = "pinnedlane::hot25_round4_tests::r6_pinned_source_drops_non_pinned_rows_and_refreshes_incrementally";
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([name, "--exact", "--test-threads=1", "--nocapture"])
                .env(ALONE, "1")
                .output()
                .expect("run the retention check alone");
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success(), "the retention check, run alone, failed: {text}");
            assert!(text.contains("1 passed"), "the child run must execute the check itself, not filter it out: {text}");
            return;
        }
        let dir = scratch("r6-pinned-mem");
        let big_stmt = "s".repeat(8_192);
        for i in 0..320usize {
            let p = dir.join(format!("premises/jit-{i:03}.md"));
            write_settled(
                &p,
                &format!(
                    "---\nname: prior-jit-{i:03}\nmetadata:\n  type: prior\n  id: jit-{i:03}\n  statement: {big_stmt}\n  gloss: Gloss {i:03}\n  confidence: 0.90\n  load_class: jit\n  status: live\n  keywords: kw_{i:03}\n  gates: \"\"\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\nBody {i:03}\n"
                ),
            );
        }
        write_settled(
            &dir.join("premises/always-pin.md"),
            &store_md("prior", "always-pin", "always", "alpha", "jit-017"),
        );

        let cfg = PinnedConfig::default();
        let source = PinnedSource::new(
            Vec::new(),
            Some(dir.clone()),
            None,
            Arc::new(BTreeMap::new()),
            cfg.clone(),
        );
        // Warm the store's one-time settings-catalog parse before the window: the refactor routed the lens
        // walk's `racy_s` knob read through the settings engine, whose first read parses the shipped catalog
        // once per process. That parse is a process-lifetime cache, not rows this lens loop retains, so it
        // must not be counted as dead-row retention here.
        let _ = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
        // Warm 8 distinct project lenses over the 320 JIT + 1 always store.
        // Without the cure, HeldRows retains 8 * 321 * ~8.5 KiB ~= 22 MiB of dead non-pinned rows.
        let before_in_use = fleetd_infra::alloc::arena_stats().map(|a| a.in_use_bytes);
        for i in 0..8usize {
            let proj = format!("proj-{i}");
            let lane = source.build_pinned_lane(Some(&proj)).expect("pinned lane");
            assert_eq!(lane.always.len(), 1);
            assert!(lane.corpus.iter().any(|e| e.id == "jit-017"));
        }
        if let (Some(b), Some(a)) = (before_in_use, fleetd_infra::alloc::arena_stats().map(|a| a.in_use_bytes)) {
            let retained = a.saturating_sub(b);
            assert!(
                retained < 8_000_000,
                "PinnedSource retained {retained} bytes across 8 lenses of 320 JIT entries instead of keeping only the pruned PinnedLane"
            );
        }

        // Editing 1 file must rebuild incrementally via the shared store parse cache (< 96 KiB rchar vs ~2.7 MiB full re-read).
        let edited = dir.join("premises/always-pin.md");
        write_settled(
            &edited,
            &store_md("prior", "always-pin", "always", "alpha", "jit-019"),
        );
        let rchar_before = thread_rchar();
        let rebuilt = source.build_pinned_lane(Some("proj-0")).expect("rebuilt lane");
        let rchar_delta = thread_rchar().saturating_sub(rchar_before);
        assert!(rebuilt.corpus.iter().any(|e| e.id == "jit-019"));
        assert!(
            rchar_delta < 96_000,
            "PinnedSource 1-file edit read {rchar_delta} bytes across 320 files instead of incremental parse reuse"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_lane_excludes_superseded_and_culture_shadowed_rules() {
        let dir = scratch("pinned-supersede");
        let culture_premises = dir.join("culture/store/premises");
        fs::create_dir_all(&culture_premises).unwrap();
        let write_pin = |path: &std::path::Path, id: &str, project: &str, extra: &str| {
            let proj = if project.is_empty() { "*" } else { project };
            write_settled(
                path,
                &format!(
                    "---\nname: prior-{id}\nmetadata:\n  type: prior\n  id: {id}\n  statement: Statement for {id}\n  gloss: Gloss for {id}\n  confidence: 1.00\n  load_class: always\n  status: live\n  pin: true\n  keywords: kw_{id}\n  project: \"{proj}\"\n{extra}  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\nBody {id}\n"
                ),
            );
        };

        // 1. Read-only culture pinned rule shadowed by a global rule naming `supersedes: culture-old`.
        write_pin(&culture_premises.join("prior-culture-old.md"), "culture-old", "*", "");
        write_pin(
            &dir.join("premises/prior-culture-new.md"),
            "culture-new",
            "*",
            "  supersedes: culture-old\n",
        );

        // 2. Unresolved live->live supersedes pair and self-superseded pinned row on disk.
        write_pin(&dir.join("premises/prior-disk-old.md"), "disk-old", "*", "");
        write_pin(
            &dir.join("premises/prior-disk-new.md"),
            "disk-new",
            "*",
            "  supersedes: disk-old\n",
        );
        write_pin(
            &dir.join("premises/prior-self-sup.md"),
            "self-sup",
            "*",
            "  superseded_by: disk-new\n",
        );

        // 3. Project-scoped pinned override shadows global pinned rule only in `alpha`, not `beta`.
        write_pin(&dir.join("premises/prior-global-pin.md"), "global-pin", "*", "");
        write_pin(
            &dir.join("premises/prior-alpha-pin.md"),
            "alpha-pin",
            "alpha",
            "  supersedes: global-pin\n",
        );

        // 4. Superseded gate target must never enter pinned lane corpus.
        write_pin(
            &dir.join("premises/prior-gated-pin.md"),
            "gated-pin",
            "*",
            "  gates: gate-old\n",
        );
        write_settled(
            &dir.join("premises/prior-gate-old.md"),
            &store_md("prior", "gate-old", "jit", "gatekw", ""),
        );
        write_settled(
            &dir.join("premises/prior-gate-new.md"),
            "---\nname: prior-gate-new\nmetadata:\n  type: prior\n  id: gate-new\n  statement: Replacement gate\n  confidence: 1.00\n  load_class: jit\n  status: live\n  keywords: gatekw\n  supersedes: gate-old\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\nReplacement gate\n",
        );

        let cfg = PinnedConfig::default();
        let source = PinnedSource::new(
            Vec::new(),
            Some(dir.clone()),
            None,
            Arc::new(BTreeMap::new()),
            cfg.clone(),
        );

        let alpha = source.build_pinned_lane(Some("alpha")).expect("alpha lane");
        let alpha_ids: Vec<&str> = alpha.always.iter().map(|e| e.id.as_str()).collect();
        assert!(alpha_ids.contains(&"culture-new"), "alpha={alpha_ids:?}");
        assert!(!alpha_ids.contains(&"culture-old"), "shadowed culture rule leaked into pinned lane: {alpha_ids:?}");
        assert!(alpha_ids.contains(&"disk-new"), "alpha={alpha_ids:?}");
        assert!(!alpha_ids.contains(&"disk-old"), "superseded disk rule leaked into pinned lane: {alpha_ids:?}");
        assert!(!alpha_ids.contains(&"self-sup"), "self-superseded rule leaked into pinned lane: {alpha_ids:?}");
        assert!(alpha_ids.contains(&"alpha-pin"), "alpha={alpha_ids:?}");
        assert!(!alpha_ids.contains(&"global-pin"), "global rule shadowed by alpha-pin leaked into alpha: {alpha_ids:?}");
        assert!(
            !alpha.corpus.iter().any(|e| e.id == "gate-old"),
            "superseded gate target gate-old leaked into pinned corpus: {:?}",
            alpha.corpus.iter().map(|e| &e.id).collect::<Vec<_>>()
        );

        let beta = source.build_pinned_lane(Some("beta")).expect("beta lane");
        let beta_ids: Vec<&str> = beta.always.iter().map(|e| e.id.as_str()).collect();
        assert!(beta_ids.contains(&"global-pin"), "global-pin must stay active in beta: {beta_ids:?}");
        assert!(!beta_ids.contains(&"alpha-pin"), "alpha-pin must stay fenced out of beta: {beta_ids:?}");
        assert!(!beta_ids.contains(&"culture-old"), "shadowed culture rule leaked into beta: {beta_ids:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
