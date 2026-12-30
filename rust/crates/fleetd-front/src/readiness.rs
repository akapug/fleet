//! Bind goal.py's landing and receipt clocks to the release the front runs.
use fleetd_infra::filecache::FileStamp;
use crate::residentpasses::Setting;
use fleetd_bones::clock::hold;
use fleetd_bones::stack_pass::layers::readiness::{Page, Reading, PROMISE};
use fleetd_gates::switch_arrivals::{carried, keep, landings, CatalogLimits, Landed};
use fleetd_infra::time::{safe_duration_secs, UtcTimestamp};
use fleetd_store::settings::off_census::{CensusReading, ReadySince};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Observe the existing lane-capacity sample, never run the planner just to
/// measure it. A family can recover only its own pages. Keep counts and opaque
/// family identifiers, never the account names in the notes.
#[derive(Clone, Default)]
pub(super) struct Sample(Arc<Mutex<Option<Arc<Snapshot>>>>);

struct Snapshot {
    at: f64,
    fresh_until: f64,
    families: Vec<Branch>,
}

#[derive(Default)]
struct Branch {
    family: String,
    measured: bool,
    fallbacks: usize,
    missed: usize,
    hits: usize,
}

impl Sample {
    pub(super) fn record(
        &self,
        at: f64,
        modes: Option<(&BTreeMap<String, fleetd_planner::modes::Mode>, f64)>,
    ) {
        let value = modes
            .filter(|(m, until)| !m.is_empty() && *until >= at)
            .map(|(modes, fresh_until)| {
                let mut families = Vec::with_capacity(modes.len());
                for (family, m) in modes {
                    let mut branch = Branch {
                        family: fleetd_infra::crypto::sha256_hex(family.as_bytes()),
                        measured: m.read_pct.is_some(),
                        ..Branch::default()
                    };
                    for note in &m.promised_notes {
                        branch.note(note, &m.events);
                    }
                    families.push(branch);
                }
                Arc::new(Snapshot {
                    at,
                    fresh_until,
                    families,
                })
            });
        *hold(&self.0) = value;
    }
}

impl Branch {
    fn note(&mut self, note: &str, events: &[(String, String)]) {
        let expected = fleetd_planner::modes::owes_promise_event(note);
        if expected || (note.contains("UNKNOWN") && note.contains("counted 0")) {
            self.fallbacks += 1;
        }
        if expected {
            if events
                .iter()
                .any(|(kind, why)| kind == "promise" && why == note)
            {
                self.hits += 1;
            } else {
                self.missed += 1;
            }
        }
    }

    fn owes_event(&self) -> bool {
        self.hits > 0 || self.missed > 0
    }

    fn observe(&self, r: &mut Reading, dates: &Landed, now: f64, bar: Option<f64>) {
        let Some(bar) = bar else {
            r.unknown.push("branch threshold unread".into());
            return;
        };
        // No opportunity is not evidence that a conditional branch failed.
        for (kind, breached, recovered) in [
            (
                "no live hit",
                self.missed > 0,
                self.hits > 0 && self.missed == 0,
            ),
            (
                "UNKNOWN counted as zero",
                // Held and earned resets still count on the board but are
                // not attributable to the registered event-producing branch.
                self.owes_event(),
                self.measured && !self.owes_event(),
            ),
        ] {
            let subject = format!("{PROMISE}: {kind} [{}]", self.family);
            if recovered {
                r.live.insert(subject);
                continue;
            }
            if !breached {
                continue;
            }
            let Some(origin) = dates
                .get(&("branch".into(), PROMISE.into()))
                .and_then(Option::as_ref)
            else {
                r.unknown.push(format!("{subject}: branch origin unread"));
                continue;
            };
            let body = format!("{subject} on the live capacity pass. Check the promise calculation and reporting branch in {}.", origin.commit);
            r.observe(
                Page {
                    subject,
                    author: origin.seat.clone(),
                    body,
                },
                &origin.commit,
                origin.at,
                now,
                bar,
            );
        }
    }
}

/// Lookup a `flip_row` task's owner seat from duty 8 so an overdue switch reaches its task owner first.
pub(super) type TaskOwner = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Normalize a candidate seat name to its live roster name, or `None` when gone/not on the roster.
pub(super) type SeatOnRoster = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub(super) struct Meter {
    global: PathBuf,
    repo: PathBuf,
    release: Option<String>,
    settings: Setting,
    planner: Sample,
    task_owner: Option<TaskOwner>,
    seat_on_roster: Option<SeatOnRoster>,
    cache: Mutex<(String, usize, Landed)>,
}

fn subject(product: &str, key: &str, word: Option<&str>) -> String {
    match word {
        Some(w) => format!("{product} {key} word {w:?}"),
        None => format!("{product} {key}"),
    }
}

impl Meter {
    pub(super) fn new(
        global: &Path,
        repo: &Path,
        release: Option<String>,
        settings: Setting,
        planner: Sample,
    ) -> Self {
        Self {
            global: global.into(),
            repo: repo.into(),
            release,
            settings,
            planner,
            task_owner: None,
            seat_on_roster: None,
            cache: Mutex::default(),
        }
    }

    pub(super) fn with_task_owner(mut self, task_owner: TaskOwner) -> Self {
        self.task_owner = Some(task_owner);
        self
    }

    pub(super) fn with_seat_on_roster(mut self, seat_on_roster: SeatOnRoster) -> Self {
        self.seat_on_roster = Some(seat_on_roster);
        self
    }

    fn resolve_overdue_owner(&self, product: &str, key: &str, flip_row: &str, dates: Option<&Landed>) -> Option<String> {
        if !flip_row.is_empty() {
            if let Some(owner) = self
                .task_owner
                .as_ref()
                .and_then(|f| f(flip_row))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                return Some(owner);
            }
        }
        if let Some(seat) = dates
            .and_then(|d| d.get(&(product.to_owned(), key.to_owned())))
            .and_then(Option::as_ref)
            .and_then(|o| o.seat.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match &self.seat_on_roster {
                Some(check) => {
                    if let Some(live) = check(seat) {
                        return Some(live);
                    }
                }
                None => return Some(seat.to_owned()),
            }
        }
        ["stack.lead_seat", "seats.integrator_seat"]
            .into_iter()
            .find_map(|k| {
                self.settings
                    .text(k)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
    }

    // The release and both catalogs are immutable for this process. Do not
    // replay history every minute, nor at each start what the last process dated
    // and no commit since changed. Retry missing evidence; never cache an error.
    fn origins(&self, census: &CensusReading, needs_branch: bool) -> Result<Landed, String> {
        let release = self.release.as_deref().ok_or("not an installed release")?;
        let trunk = "refs/remotes/origin/main".to_owned();
        const KEEPER_LAG_GIT_TIMEOUT_S: f64 = 60.0;
        let timeout = KEEPER_LAG_GIT_TIMEOUT_S;
        // A wider window can resolve a cached unknown. Batch size only changes I/O.
        let limits = catalog_limits(&self.settings)?;
        let store = self.global.join(".state").join("switch-dates.json");
        let mut dates = {
            let mut cache = hold(&self.cache);
            if cache.0 != trunk || cache.1 != limits.revisions {
                let held = carried(&store, &self.repo, release, &trunk, limits, safe_duration_secs(timeout));
                if !held.is_empty() {
                    keep(&store, release, &trunk, limits, &held);
                    *cache = (trunk.clone(), limits.revisions, held.clone());
                }
                held
            } else {
                cache.2.clone()
            }
        };
        let mut missing = Vec::new();
        for row in &census.readiness {
            if matches!(row.since, ReadySince::Unknown(_)) {
                continue;
            }
            let key = (row.product.clone(), row.key.clone());
            if !dates.contains_key(&key) {
                missing.push(key);
            }
        }
        for row in &census.overdue {
            let has_task_owner = !row.flip_row.is_empty()
                && self
                    .task_owner
                    .as_ref()
                    .and_then(|f| f(&row.flip_row))
                    .is_some_and(|s| !s.trim().is_empty());
            if has_task_owner {
                continue;
            }
            let key = (row.product.clone(), row.key.clone());
            if !dates.contains_key(&key) {
                missing.push(key);
            }
        }
        let branch = ("branch".into(), PROMISE.into());
        if needs_branch && !dates.contains_key(&branch) {
            missing.push(branch);
        }
        if !missing.is_empty() {
            missing.dedup();
            let (found, why) = landings(
                &missing,
                &self.repo,
                Some(release),
                safe_duration_secs(timeout),
                &trunk,
                limits,
            );
            if let Some(why) = why {
                return Err(why);
            }
            // A successful walk of the installed release can still have an
            // ambiguous catalog history. Keep that UNKNOWN for this release
            // rather than parsing hundreds of immutable blobs on every look.
            // Missing branch blame, unlike a completed catalog walk, can retry.
            dates.extend(
                found
                    .into_iter()
                    .filter(|((p, _), v)| p != "branch" || v.is_some()),
            );
            keep(&store, release, &trunk, limits, &dates);
            *hold(&self.cache) = (trunk, limits.revisions, dates.clone());
        }
        Ok(dates)
    }

    pub(super) fn read(&self, census: &CensusReading, now: f64) -> Reading {
        const LANECAP_SAMPLE_S: f64 = 60.0;
        let max_age = LANECAP_SAMPLE_S * 4.0;
        let sample = hold(&self.planner.0).clone();
        let window = sample
            .as_ref()
            .map(|s| s.at..=s.fresh_until.min(s.at + max_age))
            .filter(|window| window.contains(&now));
        let sample = sample.filter(|_| window.is_some());
        let mut r = Reading {
            promise_window: window,
            promise_fallbacks: sample
                .as_ref()
                .map(|s| s.families.iter().map(|b| b.fallbacks).sum()),
            ..Reading::default()
        };
        r.live.extend(
            census
                .live
                .iter()
                .map(|(p, k, w)| subject(p, k, w.as_deref())),
        );
        let dates = match self.origins(
            census,
            sample
                .as_ref()
                .is_some_and(|s| s.families.iter().any(Branch::owes_event)),
        ) {
            Ok(dates) => Ok(dates),
            Err(why) => {
                r.unknown.push(why);
                Err(())
            }
        };
        for row in &census.overdue {
            let owner = self.resolve_overdue_owner(&row.product, &row.key, &row.flip_row, dates.as_ref().ok());
            let subj = format!("overdue: {} {}", row.product, row.key);
            let body = format!(
                "{} {} is overdue ({}) and still off. Turn it on, delete it, or set a new until with a reason.",
                row.product, row.key, row.why
            );
            r.observe_overdue(
                Page {
                    subject: subj,
                    author: owner,
                    body,
                },
                &row.due,
            );
        }
        let Ok(dates) = dates else {
            return r;
        };
        let landing_bar = Some(7200.0);
        if let Some(sample) = sample {
            for family in &sample.families {
                family.observe(&mut r, &dates, now, landing_bar);
            }
        }
        let receipt_bar = Some(7200.0);
        let limits = receipt_limits(&self.settings);
        let mut receipts = BTreeMap::new();
        for row in &census.readiness {
            let name = subject(&row.product, &row.key, row.word.as_deref());
            if let ReadySince::Unknown(why) = row.since {
                r.unknown.push(format!("{name}: {why}"));
                continue;
            }
            let Some(origin) = dates
                .get(&(row.product.clone(), row.key.clone()))
                .and_then(Option::as_ref)
            else {
                r.unknown.push(format!("{name}: landing unread"));
                continue;
            };
            let (since, bar, reason) = if let ReadySince::Receipt(spec) = &row.since {
                match receipts.entry(spec).or_insert_with(|| {
                    limits
                        .clone()
                        .and_then(|l| met(spec, &self.global, &self.repo, l))
                }) {
                    Ok(Some(at)) => (*at, receipt_bar, "passing receipt"),
                    Ok(None) => {
                        r.waiting += 1;
                        continue;
                    }
                    Err(why) => {
                        r.unknown.push(format!("{name}: {why}"));
                        continue;
                    }
                }
            } else {
                (origin.at, landing_bar, "trunk arrival")
            };
            let Some(bar) = bar else {
                r.unknown.push(format!("{name}: threshold unread"));
                continue;
            };
            let body = format!("{name} is still off after {reason} at {since} (commit {}, {}). Check the rollout and record the outcome.", origin.commit, row.flip_row);
            r.observe(
                Page {
                    subject: name,
                    author: origin.seat.clone(),
                    body,
                },
                &origin.commit,
                since,
                now,
                bar,
            );
        }
        r
    }
}

// The settings fold validates integer overrides against the shipped min/max.
fn catalog_limits(_settings: &Setting) -> Result<CatalogLimits, String> {
    const CATALOG_REVISIONS: usize = 192;
    const CATALOG_BATCH: usize = 12;
    Ok(CatalogLimits {
        revisions: CATALOG_REVISIONS,
        batch: CATALOG_BATCH,
    })
}

#[derive(Clone, Copy)]
struct ReceiptLimits {
    files: usize,
    bytes: u64,
}

fn receipt_limits(_settings: &Setting) -> Result<ReceiptLimits, String> {
    const RECEIPTS_MAX: usize = 64;
    const RECEIPT_MAX_BYTES: u64 = 8_388_608;
    Ok(ReceiptLimits {
        files: RECEIPTS_MAX,
        bytes: RECEIPT_MAX_BYTES,
    })
}

// Read only catalog-selected regular files; shipped globs wildcard the final component.
fn met(
    spec: &str,
    global: &Path,
    repo: &Path,
    limits: ReceiptLimits,
) -> Result<Option<f64>, String> {
    let spec = spec
        .strip_prefix("receipt:")
        .ok_or("invalid receipt trigger")?;
    let (pattern, event) = spec
        .split_once('#')
        .map_or((spec, None), |(p, e)| (p, Some(e)));
    let (base, rel) = pattern
        .strip_prefix("{global}/")
        .map_or((repo, pattern), |p| (global, p));
    let path = Path::new(rel);
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("invalid receipt path".into());
    }
    let leaf = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("missing receipt name")?;
    let mut dir = base.to_path_buf();
    for part in path.parent().ok_or("missing directory")?.components() {
        if part.as_os_str().to_string_lossy().contains(['*', '?', '[']) {
            return Err("unsupported directory pattern".into());
        }
        dir.push(part);
        match dir.symlink_metadata() {
            Ok(m) if m.is_dir() => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Err("receipt directory unreadable".into()),
        }
    }
    let mut newest = std::collections::BTreeSet::new();
    if leaf.contains(['*', '?', '[']) {
        for entry in dir.read_dir().map_err(|_| "receipt listing unreadable")? {
            let entry = entry.map_err(|_| "receipt entry unreadable")?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') && !leaf.starts_with('.') {
                continue;
            }
            if fleetd_infra::glob::fnmatch_case(name, leaf) {
                let at = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .map_err(|_| "receipt time unreadable")?;
                newest.insert((at, entry.path()));
                if newest.len() > limits.files {
                    newest.pop_first();
                }
            }
        }
    } else {
        let path = dir.join(leaf);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("receipt unreadable".into()),
            Ok(m) => {
                newest.insert((m.modified().map_err(|_| "receipt time unreadable")?, path));
            }
        }
    }
    let mut best: Option<f64> = None;
    let mut unread = None;
    for (_, path) in newest {
        match judge(&path, event, limits.bytes) {
            Ok(Some(at)) => best = Some(best.map_or(at, |b| b.min(at))),
            Ok(None) => (),
            Err(e) => unread = Some(e),
        }
    }
    match (best, unread) {
        (None, Some(e)) => Err(e),
        _ => Ok(best),
    }
}

const RECEIPT_CACHE_CAP: usize = 128;

type ReceiptCacheKey = (PathBuf, Option<String>, u64);

struct CachedReceiptEntry {
    key: ReceiptCacheKey,
    stamp: FileStamp,
    met_at: Option<f64>,
}

static RECEIPT_CACHE: std::sync::OnceLock<Mutex<Vec<CachedReceiptEntry>>> =
    std::sync::OnceLock::new();

fn receipt_cache() -> &'static Mutex<Vec<CachedReceiptEntry>> {
    RECEIPT_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

fn judge(path: &Path, event: Option<&str>, max_bytes: u64) -> Result<Option<f64>, String> {
    let key: ReceiptCacheKey = (path.to_path_buf(), event.map(str::to_owned), max_bytes);
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.file_type().is_file() {
            let stamp = FileStamp::from_meta(&md);
            if let Ok(held) = receipt_cache().lock() {
                if let Some(hit) = held.iter().find(|e| e.key == key && e.stamp == stamp) {
                    return Ok(hit.met_at);
                }
            }
        }
    }

    let parsed = (|| -> Result<(Option<f64>, FileStamp, bool), String> {
        let (bytes, _, meta) = fleetd_infra::fs::read_no_follow_meta(path, max_bytes, false)
            .map_err(|_| "receipt unreadable")?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid receipt JSON")?;
        let verdict = doc["verdict"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or("missing verdict")?;
        if !verdict.to_ascii_lowercase().starts_with("pass") {
            return Ok((None, FileStamp::from_meta(&meta), meta.file_type().is_file()));
        }
        if let Some(ev) = event {
            let activated = match &doc["activates"] {
                Value::Array(a) => a.iter().any(|v| v.as_str() == Some(ev)),
                Value::Object(m) => m.contains_key(ev),
                Value::String(s) => s == ev,
                Value::Null => false,
                _ => return Err("invalid activates".into()),
            };
            if !activated {
                return Ok((None, FileStamp::from_meta(&meta), meta.file_type().is_file()));
            }
        }
        let at = match doc.get("met_since") {
            None | Some(Value::Null) => meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|t| t.as_secs_f64()),
            Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s.trim()).map(|t| t.as_unix_f64()),
            Some(v) => v.as_f64(),
        };
        let resolved = at
            .filter(|t| t.is_finite() && *t > 0.0)
            .ok_or_else(|| "invalid receipt timestamp".to_string())?;
        Ok((Some(resolved), FileStamp::from_meta(&meta), meta.file_type().is_file()))
    })();

    match parsed {
        Ok((met_at, stamp, is_file)) => {
            if is_file
                && std::fs::symlink_metadata(path).is_ok_and(|md| {
                    md.file_type().is_file() && FileStamp::from_meta(&md) == stamp
                })
            {
                if let Ok(mut held) = receipt_cache().lock() {
                    fleetd_infra::filecache::hold_newest(&mut held, RECEIPT_CACHE_CAP, CachedReceiptEntry { key, stamp, met_at }, |a, b| a.key == b.key);
                }
            }
            Ok(met_at)
        }
        Err(e) => {
            if let Ok(mut held) = receipt_cache().lock() {
                held.retain(|entry| entry.key != key);
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_gates::switch_arrivals::Origin;

    #[test]
    fn readiness_publication_expiry_bounds_the_planner_sample() {
        let root = std::env::temp_dir().join(format!("readiness-pace-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/even-pace.json"), r#"{"ts":99,"fresh_until":101,"pools":[{"name":"example","family":"sample","scope":"shared","state":"AHEAD","quota_known":true,"remaining_pct":96,"capacity_pct":100,"ts":99}]}"#).unwrap();
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&root)));
        let sample = Sample::default();
        let (modes, live) = fleetd_planner::reading::modes_sample_at(&root, 100.).unwrap();
        sample.record(100., live.map(|until| (&modes, until)));
        let meter = Meter::new(&root, &root, None, setting, sample);
        let census = CensusReading {
            switches: 0,
            readiness: vec![],
            live: vec![],
            off: 0,
            judged: fleetd_store::settings::off_census::Judged::BuildsFleet,
            overdue: vec![],
            engine: vec![],
            source: String::new(),
            tree: String::new(),
        };
        let reading = meter.read(&census, 100.);
        std::fs::remove_dir_all(&root).unwrap();
        let window = reading.promise_window.expect("fresh publication");
        assert!(window.contains(&101.));
        assert!(
            !window.contains(&102.),
            "a cached census must not extend fresh_until"
        );
        assert_eq!(meter.read(&census, 102.).promise_fallbacks, None);
    }

    #[test]
    fn readiness_evidence_limits_follow_settings() {
        let root = std::env::temp_dir().join(format!("readiness-limits-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let settings = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&root)));
        let read = || met("receipt:*.proof", &root, &root, receipt_limits(&settings)?);
        let defaults = receipt_limits(&settings).unwrap();
        assert_eq!((defaults.files, defaults.bytes), (64, 8 << 20));
        assert_eq!(
            catalog_limits(&settings).unwrap(),
            CatalogLimits {
                revisions: 192,
                batch: 12
            }
        );
        let old = root.join("old.proof");
        std::fs::write(&old, r#"{"verdict":"PASS","met_since":35}"#).unwrap();
        std::fs::File::open(old)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        std::fs::write(root.join("new.proof"), r#"{"verdict":"FAIL"}"#).unwrap();
        assert_eq!(read(), Ok(Some(35.)));
        assert_eq!(
            met("receipt:*.proof", &root, &root, ReceiptLimits { files: 1, bytes: 8_388_608 }),
            Ok(None)
        );
        assert_eq!(
            met("receipt:*.proof", &root, &root, ReceiptLimits { files: 64, bytes: 10 }),
            Err("receipt unreadable".into())
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readiness_receipt_requires_pass_and_exact_event() {
        let root = std::env::temp_dir().join(format!("readiness-receipts-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let settings = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&root)));
        let limits = receipt_limits(&settings).unwrap();
        let read = || met("receipt:{global}/*.json#Write", &root, &root, limits);
        assert_eq!(read(), Ok(None));
        std::fs::write(
            root.join("failed.json"),
            r#"{"verdict":"FAIL","activates":["Write"]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("other.json"),
            r#"{"verdict":"pass","activates":"PostWrite"}"#,
        )
        .unwrap();
        assert_eq!(read(), Ok(None));
        std::fs::write(root.join("bad.json"), "{").unwrap();
        assert!(read().is_err());
        std::fs::write(
            root.join("good.json"),
            r#"{"verdict":"PASS","activates":["Write"],"met_since":35}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("later.json"),
            r#"{"verdict":"PASS","activates":["Write"],"met_since":67}"#,
        )
        .unwrap();
        assert_eq!(read(), Ok(Some(35.)));
        assert!(met("receipt:{global}/../bad", &root, &root, limits).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readiness_only_counts_a_missing_event_when_the_planner_owes_one() {
        let mut branch = Branch::default();
        branch.note(
            "1 weekly reset held for sample: its size is UNKNOWN, counted 0",
            &[],
        );
        branch.note("1 earned weekly reset: its size UNKNOWN, counted 0", &[]);
        assert_eq!((branch.fallbacks, branch.missed), (2, 0));
        let mut held = Reading::default();
        branch.observe(&mut held, &Landed::new(), 201., Some(100.));
        assert!(
            held.unknown.is_empty(),
            "held resets must not ask for the promise event author's origin"
        );
        let note = "owner promise unsized: sample: 1 weekly reset promised, but its size is UNKNOWN, counted 0";
        branch.note(note, &[("promise".into(), "other".into())]);
        branch.note(note, &[("promise".into(), note.into())]);
        assert_eq!((branch.fallbacks, branch.missed, branch.hits), (4, 1, 1));
    }

    #[test]
    fn readiness_planner_no_hit_and_fallback_are_distinct_author_pages() {
        let dates = Landed::from([(
            ("branch".into(), PROMISE.into()),
            Some(Origin {
                at: 100.,
                commit: "tip".into(),
                seat: Some("author".into()),
            }),
        )]);
        let miss = Branch {
            family: "first".into(),
            measured: true,
            hits: 0,
            fallbacks: 1,
            missed: 1,
        };
        let mut r = Reading::default();
        miss.observe(&mut r, &dates, 200., Some(100.));
        assert!(r.breaches.is_empty());
        miss.observe(&mut r, &dates, 201., Some(100.));
        miss.observe(&mut r, &dates, 202., Some(100.));
        assert_eq!(r.breaches.len(), 2);
        assert!(r
            .breaches
            .values()
            .all(|p| p.author.as_deref() == Some("author")));
        let mut next = Reading::default();
        Branch {
            missed: 0,
            hits: 1,
            family: miss.family.clone(),
            ..miss
        }
        .observe(&mut next, &dates, 203., Some(100.));
        assert_eq!(next.breaches.len(), 1);
        assert!(next.live.contains("planner.promise: no live hit [first]"));
        let mut other = Reading::default();
        Branch {
            family: "second".into(),
            measured: true,
            ..Branch::default()
        }
        .observe(&mut other, &dates, 203., Some(100.));
        assert_eq!(other.live.len(), 1);
        assert!(r
            .breaches
            .values()
            .all(|p| !other.live.contains(&p.subject)));
        let mut recovered = Reading::default();
        Branch {
            family: miss.family.clone(),
            measured: true,
            ..Branch::default()
        }
        .observe(&mut recovered, &dates, 203., Some(100.));
        assert!(recovered
            .live
            .contains("planner.promise: UNKNOWN counted as zero [first]"));
        let mut unknown = Reading::default();
        miss.observe(&mut unknown, &Landed::new(), 203., Some(100.));
        assert!(
            unknown.breaches.is_empty() && unknown.live.is_empty() && !unknown.unknown.is_empty()
        );
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        let text = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn readiness_receipt_cache_avoids_rereading_unchanged_large_receipts() {
        let root = std::env::temp_dir().join(format!(
            "readiness-receipt-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let receipt = root.join("scoreboard.json");
        let pad = "x".repeat(512 * 1024);
        let body = serde_json::json!({"verdict": "PASS", "met_since": 1234, "pad": pad}).to_string();
        std::fs::write(&receipt, &body).unwrap();
        let limits = ReceiptLimits { files: 64, bytes: 8 << 20 };

        let r0 = thread_rchar();
        assert_eq!(met("receipt:{global}/scoreboard.json", &root, &root, limits), Ok(Some(1234.0)));
        let cold_rchar = thread_rchar().saturating_sub(r0);
        assert!(cold_rchar >= 500_000, "cold read must read full receipt: {cold_rchar}");

        let w0 = thread_rchar();
        for _ in 0..5 {
            assert_eq!(met("receipt:{global}/scoreboard.json", &root, &root, limits), Ok(Some(1234.0)));
        }
        let warm_rchar = thread_rchar().saturating_sub(w0);
        assert!(
            warm_rchar < 16_384,
            "5 steady-state receipt checks on unchanged 512 KiB file must hit stat cache (< 16 KiB, got {warm_rchar} B vs cold {cold_rchar} B)"
        );

        // Mutating the receipt invalidates immediately.
        std::fs::write(&receipt, r#"{"verdict":"FAIL","met_since":1234}"#).unwrap();
        assert_eq!(met("receipt:{global}/scoreboard.json", &root, &root, limits), Ok(None));

        // Corrupting the receipt fails closed (never serves stale cached PASS).
        std::fs::write(&receipt, "{").unwrap();
        assert!(met("receipt:{global}/scoreboard.json", &root, &root, limits).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overdue_switch_emits_owner_breach_and_non_overdue_does_not() {
        use fleetd_store::settings::off_census::CensusRow;
        let root = std::env::temp_dir().join(format!(
            "readiness-overdue-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"seats.integrator_seat":"fallback-lead"}"#,
        )
        .unwrap();
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&root)));
        let meter = Meter::new(&root, &root, None, setting, Sample::default()).with_task_owner(
            Arc::new(|row| (row == "task/999").then(|| "task-owner-seat".to_owned())),
        );
        let census = CensusReading {
            switches: 3,
            off: 2,
            judged: fleetd_store::settings::off_census::Judged::BuildsFleet,
            readiness: vec![],
            live: vec![("fleet".into(), "demo.live".into(), None)],
            overdue: vec![
                CensusRow {
                    product: "fleet".into(),
                    key: "demo.expired".into(),
                    why: "site since 2026-12-19 (task/999)".into(),
                    flip_row: "task/999".into(),
                    due: "2026-12-19".into(),
                },
                CensusRow {
                    product: "fleet".into(),
                    key: "demo.fallback".into(),
                    why: "deliberate since 2026-12-20 (task/888)".into(),
                    flip_row: "task/888".into(),
                    due: "2026-12-20".into(),
                },
            ],
            engine: vec![],
            source: "test".into(),
            tree: "test".into(),
        };
        let r1 = meter.read(&census, 1_798_588_800.0);
        let r2 = meter.read(&census, 1_798_589_400.0);
        assert_eq!(r1.breaches.len(), 2, "expected 2 overdue breaches: {:?}", r1.breaches);
        assert_eq!(
            r1.breaches.keys().collect::<Vec<_>>(),
            r2.breaches.keys().collect::<Vec<_>>(),
            "same overdue due date must reuse identical obligation id (no spam)"
        );
        let expired = r1.breaches.iter().find(|(_, p)| p.subject == "overdue: fleet demo.expired").unwrap();
        assert!(expired.0.starts_with("default-off-overdue/"));
        assert_eq!(expired.1.author.as_deref(), Some("task-owner-seat"));
        assert!(expired.1.body.contains("fleet demo.expired"));
        let fallback = r1.breaches.iter().find(|(_, p)| p.subject == "overdue: fleet demo.fallback").unwrap();
        assert_eq!(fallback.1.author.as_deref(), Some("fallback-lead"));
        assert!(!r1.breaches.values().any(|p| p.body.contains("demo.live")));

        // Extending `until` to a later date that later expires produces a distinct episode id.
        let mut extended = census.clone();
        extended.overdue[0].due = "2027-01-05".into();
        let r3 = meter.read(&extended, 1_799_200_000.0);
        let expired_new = r3.breaches.iter().find(|(_, p)| p.subject == "overdue: fleet demo.expired").unwrap();
        assert_ne!(expired.0, expired_new.0, "new due date must open a fresh episode");

        // Clearing overdue leaves zero overdue breaches.
        let mut clear = census;
        clear.overdue.clear();
        let r4 = meter.read(&clear, 1_798_590_000.0);
        assert!(r4.breaches.is_empty(), "non-overdue switches must emit no breach: {:?}", r4.breaches);

        let _ = std::fs::remove_dir_all(&root);
    }
}
