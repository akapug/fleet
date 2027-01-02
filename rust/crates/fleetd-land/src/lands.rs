//! What landed, as the logs of all projects say it: the branch, the commit its author handed in, the one on main, who and
//! when. The room cleaner, the blame, the release follower and the readings of a seat ask here.

use crate::desk::{branch_of, seat_of};
use crate::kinds::{ChangeId, Danger, Fault, Names, Oid};
use crate::log::{Entry, Event, Tail};
use crate::project::Kept;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Below the global folder, where the logs lie (desk::DIR is the same from the fleet home).
pub const FOLDER: &str = "land";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Land {
    pub change: ChangeId,
    /// As the author named it, a later round of it too.
    pub branch: String,
    /// The seat.
    pub author: String,
    /// What was handed in, and when. None: it was pushed past the landing system.
    pub asked: Option<(Oid, u64)>,
    /// What main moved to, from where, and when.
    pub commit: Oid,
    pub parent: Oid,
    pub at_ms: u64,
    /// The commit that took it out of main again.
    pub out: Option<Oid>,
    /// When it was taken out; 0 while it stands.
    #[serde(default)]
    pub out_at_ms: u64,
    /// So long it was held for its author's reader (`Landed::reader_ms`); 0 when it was not.
    #[serde(default, skip_serializing_if = "crate::kinds::none_of_it")]
    pub reader_ms: u64,
    /// Dangers touched by this landing (from `Landed::touched.dangers`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dangers: BTreeSet<Danger>,
    /// By danger: the path or `FILE:LINE` that raised it (from `Landed::touched.danger_where`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub danger_where: BTreeMap<Danger, String>,
    /// True when this landing entered under `dangers_mode = "flag"` unread by another family.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// Up to 8 touched paths (for a plain one-sentence summary on the console Work veto list).
    #[serde(default, skip_serializing_if = "crate::kinds::Names::is_none")]
    pub paths: Names,
    /// Author's model family as known at ask time (for attributing later other-family reads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_family: Option<String>,
    /// Seats of another family that have cleanly read this landing since it entered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_by: Vec<String>,
    /// When enough readers of another family had cleanly read this landing (no finding).
    /// None while unread, short of two families (when `author_family` is unknown), or after any other-family finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_read_at_ms: Option<u64>,
    /// Seats of another family that reported a finding (`Event::ReadAfter` with `fix` or non-empty `why`,
    /// or `fleet land read SHA --no WHY` recorded as `words::No`) on this landing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finding_by: Vec<String>,
    /// The findings their finders took back (`fleet land read SHA --retract WHY`, a `words::Retract`): seat and reason, oldest first, at most one per seat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retracted: Vec<Retracted>,
    /// Who named the commit that cures the last finding, and that commit. None while that finding waits for its cure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cured: Option<(String, Oid)>,
    /// The same, named by the author's own side — his seat or his family — whose read never counts as another family's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cured_by_author: Option<(String, Oid)>,
    /// Clean other-family `(seat, family)` readers kept to evaluate `readers::enough` when `author_family` is unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    clean_readers: Vec<(String, String)>,
}

impl Land {
    /// Whether `seat`'s finding still stands: it is in `finding_by` and was not taken back
    /// ([`Self::retracted`]).
    pub fn finding_stands(&self, seat: &str) -> bool {
        self.finding_by.iter().any(|f| f.eq_ignore_ascii_case(seat))
            && !self.retracted.iter().any(|r| r.by.eq_ignore_ascii_case(seat))
    }

    /// Whether any finding of another family still stands on this landing.
    pub fn has_open_finding(&self) -> bool {
        self.finding_by.iter().any(|f| self.finding_stands(f))
    }
}

/// A change that was sent back to its author.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Back {
    pub branch: String,
    pub author: String,
    /// What was handed in.
    pub tip: Option<Oid>,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retracted {
    pub by: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeenRead {
    by: String,
    family: String,
    at_ms: u64,
    #[serde(default)]
    finding: bool,
    #[serde(default)]
    fix: Option<Oid>,
    /// A retract's reason (`words::Retract`): this row marks a finding taken back, not a read of it.
    #[serde(default)]
    retract: Option<String>,
}

/// Follows one log.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Lands {
    tail: Tail,
    /// Oldest first; a commit that takes a change out is no landing of its own.
    pub landed: Vec<Arc<Land>>,
    /// Oldest first.
    pub back: Vec<Back>,
    open: BTreeMap<String, (ChangeId, Oid, u64)>,
    /// By branch: the commit refused only until another family reads it.
    #[serde(default)]
    held: BTreeMap<String, Oid>,
    #[serde(default)]
    families: BTreeMap<ChangeId, String>,
    #[serde(default)]
    reads: BTreeMap<Oid, Vec<SeenRead>>,
}

impl Lands {
    /// Whether the log says more than at the last look.
    pub fn read(&mut self, log: &Path) -> Result<bool, Fault> {
        let (anew, rows) = self.tail.rows(log)?;
        if anew {
            *self = Self { tail: std::mem::take(&mut self.tail), ..Self::default() };
        }
        let more = anew || !rows.is_empty();
        self.add(rows);
        // Rooms are cleaned by what stands here.
        self.tail.strange().map_or(Ok(more), |said| Err(Fault(format!("{}: {said}", log.display()))))
    }

    /// The rows of a log that somebody else follows.
    pub fn add(&mut self, rows: Vec<Entry>) {
        rows.into_iter().for_each(|row| self.take(row));
    }

    pub(crate) fn take(&mut self, row: Entry) {
        let (at_ms, event) = (row.at_ms, row.event.clone());
        let asked = event.answers().and_then(|id| self.answered(id));
        // Asked again or answered, it waits for no reader any more; a refusal below may say that it does.
        if let Some(id) = event.answers().or(if let Event::Asked(c) = &event { Some(&c.id) } else { None }) {
            self.held.remove(branch_of(id));
        }
        match event {
            Event::Asked(c) if c.through.is_none() => {
                self.families.insert(c.id.clone(), c.author_family);
                self.open.insert(branch_of(&c.id).to_owned(), (c.id, c.tip, c.asked_at_ms));
            }
            Event::Refused { change, author, why, .. } => {
                let tip = asked.map(|(tip, _)| tip);
                if let (crate::kinds::Refusal::ReadFirst(_), Some(tip)) = (&why, &tip) {
                    self.held.insert(branch_of(&change).to_owned(), tip.clone());
                }
                self.back.push(Back { branch: branch_of(&change).to_owned(), author: seat_of(&author).to_owned(), tip, at_ms });
            }
            Event::Landed(l) if l.undoes.is_none() => {
                let branch = branch_of(&l.change).to_owned();
                let author = seat_of(&l.author).to_owned();
                let author_family = self.families.remove(&l.change);
                let paths = l.touched.paths.iter().take(8).cloned().collect();
                let mut seen_reads: Vec<SeenRead> = Vec::new();
                for oid in [Some(&l.place.commit), asked.as_ref().map(|(t, _)| t)].into_iter().flatten() {
                    if let Some(seen) = self.reads.get(oid) {
                        seen_reads.extend(seen.iter().cloned());
                    }
                }
                seen_reads.sort_by_key(|r| r.at_ms);
                let mut land = Land {
                    change: l.change,
                    branch,
                    author,
                    asked,
                    commit: l.place.commit,
                    parent: l.place.parent,
                    at_ms,
                    out: None,
                    out_at_ms: 0,
                    reader_ms: l.reader_ms,
                    dangers: l.touched.dangers,
                    danger_where: l.touched.danger_where,
                    unread: l.unread,
                    paths,
                    author_family,
                    read_by: Vec::new(),
                    clean_read_at_ms: None,
                    finding_by: Vec::new(),
                    retracted: Vec::new(),
                    cured: None,
                    cured_by_author: None,
                    clean_readers: Vec::new(),
                };
                for r in &seen_reads {
                    Self::apply_read(&mut land, r);
                }
                self.landed.push(Arc::new(land));
            }
            Event::Read { tip, by, family, .. } => {
                let who = seat_of(&by).to_owned();
                self.record_read(&tip, SeenRead { by: who, family, at_ms, finding: false, fix: None, retract: None });
            }
            Event::ReadAfter { change, commits, by, family, fix, why } => {
                let who = seat_of(&by).to_owned();
                let finding = fix.is_some() || !why.trim().is_empty();
                let read = SeenRead { by: who, family, at_ms, finding, fix, retract: None };
                self.record_read(&change, read.clone());
                for c in commits {
                    self.record_read(&c, read.clone());
                }
            }
            Event::Beat { did, .. } => {
                if let Some(no) = crate::words::no(&did) {
                    let who = seat_of(&no.by).to_owned();
                    self.record_read(&no.tip, SeenRead { by: who, family: no.family, at_ms, finding: true, fix: None, retract: None });
                } else if let Some(r) = crate::words::retract(&did) {
                    // The finding's own row stays; this marks it taken back on every commit of the change.
                    let who = seat_of(&r.by).to_owned();
                    let read = SeenRead { by: who, family: r.family, at_ms, finding: false, fix: None, retract: Some(r.why) };
                    self.record_read(&r.tip, read.clone());
                    for c in &r.commits {
                        self.record_read(c, read.clone());
                    }
                }
            }
            Event::TakenOut { change, commit, .. } => {
                if let Some(l) = self.landed.iter_mut().rev().find(|l| l.change == change) {
                    let l = Arc::make_mut(l);
                    l.out = Some(commit);
                    l.out_at_ms = at_ms;
                }
            }
            _ => {}
        }
    }

    fn apply_read(land: &mut Land, read: &SeenRead) {
        let SeenRead { by: who, family, at_ms, finding, fix, retract } = read;
        if let Some(why) = retract {
            Self::apply_retract(land, who, family, *at_ms, why);
            return;
        }
        let af = land.author_family.as_deref().unwrap_or(crate::readers::UNKNOWN);
        if !crate::readers::counts(who, family, &land.author, af) {
            if *finding && !crate::readers::is_unknown(family) {
                land.cured_by_author = fix.clone().map(|commit| (who.clone(), commit));
            }
            return;
        }
        if *finding {
            land.cured = fix.clone().map(|commit| (who.clone(), commit));
            land.cured_by_author = None;
            if !land.finding_by.iter().any(|r| r == who) {
                land.finding_by.push(who.to_owned());
            }
            // A newer finding of theirs stands again over the retract that took the last one back.
            land.retracted.retain(|r| !r.by.eq_ignore_ascii_case(who));
            land.clean_read_at_ms = None;
            return;
        }
        Self::count_clean(land, who, family, *at_ms);
    }

    /// Counts `who`'s clean read of `family` toward `land`'s readers: `read_by` and `clean_readers`
    /// grow, and `clean_read_at_ms` is set once enough other families have read it clean and no
    /// finding still stands — the same bar a retract's clean read meets.
    fn count_clean(land: &mut Land, who: &str, family: &str, at_ms: u64) {
        if !land.read_by.iter().any(|r| r == who) {
            land.read_by.push(who.to_owned());
        }
        if !land.clean_readers.iter().any(|(r, f)| r == who && f == family) {
            land.clean_readers.push((who.to_owned(), family.to_owned()));
        }
        let af = land.author_family.as_deref().unwrap_or(crate::readers::UNKNOWN);
        if !land.has_open_finding()
            && land.clean_read_at_ms.is_none()
            && crate::readers::enough(&land.author, af, &land.clean_readers)
        {
            land.clean_read_at_ms = Some(at_ms);
        }
    }

    fn apply_retract(land: &mut Land, who: &str, family: &str, at_ms: u64, why: &str) {
        if !land.finding_by.iter().any(|f| f.eq_ignore_ascii_case(who)) {
            return;
        }
        land.retracted.retain(|r| !r.by.eq_ignore_ascii_case(who));
        land.retracted.push(Retracted { by: who.to_owned(), why: why.to_owned() });
        // The cure it named goes with it: another seat's finding waits for its own.
        land.cured.take_if(|(by, _)| by.eq_ignore_ascii_case(who));
        let af = land.author_family.as_deref().unwrap_or(crate::readers::UNKNOWN);
        if crate::readers::counts(who, family, &land.author, af) {
            Self::count_clean(land, who, family, at_ms);
        }
    }

    fn record_read(&mut self, oid: &Oid, read: SeenRead) {
        let mut matched = false;
        for l in &mut self.landed {
            if l.commit == *oid || l.asked.as_ref().is_some_and(|(t, _)| *t == *oid) {
                matched = true;
                Self::apply_read(Arc::make_mut(l), &read);
            }
        }
        if !matched {
            if self.reads.len() >= 1024 {
                if let Some(first) = self.reads.keys().next().cloned() {
                    self.reads.remove(&first);
                }
            }
            self.reads.entry(oid.clone()).or_default().push(read);
        }
    }

    fn answered(&mut self, id: &ChangeId) -> Option<(Oid, u64)> {
        let branch = branch_of(id);
        self.open.get(branch).filter(|(open, ..)| open == id)?;
        self.open.remove(branch).map(|(_, tip, at)| (tip, at))
    }

    /// The commits that were handed in and have no answer.
    pub fn open(&self) -> impl Iterator<Item = &Oid> {
        self.open.values().map(|(_, tip, _)| tip)
    }

    /// The commits that wait for their reader.
    pub fn held(&self) -> impl Iterator<Item = &Oid> {
        self.held.values()
    }

    /// The branches that were handed in and have no answer, with what was handed in and since when.
    pub fn waits(&self) -> impl Iterator<Item = (&str, &Oid, u64)> {
        self.open.iter().map(|(branch, (_, tip, at))| (branch.as_str(), tip, *at))
    }
}

/// Follows every log of a folder, by the name of its project.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Every(BTreeMap<String, Lands>);

/// Where a folder's followed state snapshots: a sibling of the folder named without `.json`/`.jsonl`, so neither the folder's own log scan nor the settings-file scan beside it ever meets it.
pub fn snapshot_path(folder: &Path) -> PathBuf {
    match folder.file_name().and_then(|n| n.to_str()) {
        Some(name) => folder.with_file_name(format!("{name}.every-state")),
        None => folder.with_extension("every-state"),
    }
}

impl Every {
    /// Writes the followed state whole, temp file then rename: a reader that finds it resumes where
    /// this one stopped; one that finds none, or one that does not read, starts cold as before.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(())
    }

    /// The snapshot `save` wrote at `path`, or `None` when there is none or it does not read.
    pub fn load(path: &Path) -> Option<Self> {
        // fail-open-allow: a snapshot is a cache; none or a torn one reads the folder cold, as before.
        let text = std::fs::read_to_string(path).ok()?; // fail-open-allow: no snapshot is no state
        serde_json::from_str(&text).ok() // fail-open-allow: a torn snapshot is no state
    }

    /// Whether any log says more than at the last look. All are read before a fault is said. No folder is no log.
    /// A project with settings (`NAME.json`) and no log (`NAME.jsonl`) has lost its log and faults.
    pub fn read(&mut self, folder: &Path) -> Result<bool, Fault> {
        let mut faults = Vec::new();
        let mut now = BTreeMap::new();
        let mut settings = BTreeSet::new();
        let mut more = false;
        let listed = match std::fs::read_dir(folder) {
            Ok(listed) => listed.collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        };
        for entry in listed.map_err(|e| Fault(format!("{}: {e}", folder.display())))? {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if let Some(name) = file_name.strip_suffix(".jsonl") {
                // NAME.jsonl is a log; what others keep there has a word more (NAME.unread.jsonl).
                if name.is_empty() || name.contains('.') {
                    continue;
                }
                let mut lands = self.0.remove(name).unwrap_or_default();
                match lands.read(&path) {
                    Ok(new) => more |= new,
                    Err(Fault(why)) => faults.push(why),
                }
                now.insert(name.to_owned(), lands);
            } else if let Some(name) = file_name.strip_suffix(".json") {
                // NAME.json is a project's settings; what others keep there has a word more (NAME.beats.json).
                if !name.is_empty() && !name.contains('.') {
                    settings.insert(name.to_owned());
                }
            }
        }
        for name in settings {
            if !now.contains_key(&name) {
                faults.push(format!(
                    "{}: landing log missing ({name}.json is present)",
                    folder.join(format!("{name}.jsonl")).display()
                ));
            }
        }
        more |= !self.0.is_empty();
        self.0 = now;
        if faults.is_empty() { Ok(more) } else { Err(Fault(faults.join("; "))) }
    }

    /// Every landing with its project, a project's oldest first.
    pub fn landed(&self) -> impl Iterator<Item = (&str, &Land)> {
        self.0.iter().flat_map(|(name, lands)| lands.landed.iter().map(move |l| (name.as_str(), &**l)))
    }

    pub fn open(&self) -> impl Iterator<Item = &Oid> {
        self.0.values().flat_map(Lands::open)
    }

    pub fn held(&self) -> impl Iterator<Item = &Oid> {
        self.0.values().flat_map(Lands::held)
    }

    /// The projects and what each log says.
    pub fn logs(&self) -> impl Iterator<Item = (&str, &Lands)> {
        self.0.iter().map(|(name, lands)| (name.as_str(), lands))
    }
}

/// How often a shared folder tailer writes back its [`snapshot_path`]. The file is read only when a tailer is
/// opened, and a restart reads what the logs gained since, so it is written whole no more often than this.
const SHARED_SNAPSHOT_EVERY: Duration = Duration::from_secs(600);

struct SharedState {
    folder: Option<PathBuf>,
    every: Every,
    generation: u64,
    saved: Option<Instant>,
}

pub struct SharedEvery {
    state: Mutex<SharedState>,
}

impl SharedEvery {
    /// Open a shared tailer pre-seeded from `folder`'s snapshot (if present).
    pub fn open(folder: &Path) -> Arc<Self> {
        let every = Every::load(&snapshot_path(folder)).unwrap_or_default();
        Arc::new(Self {
            state: Mutex::new(SharedState {
                folder: Some(folder.to_path_buf()),
                every,
                generation: 0,
                saved: None,
            }),
        })
    }

    /// Refresh `folder` once under the mutex, invoke `f` with the up-to-date [`Every`], monotonic
    /// content generation, and any [`Fault`] reported by [`Every::read`], and snapshot on change.
    pub fn read_with_fault<T>(&self, folder: &Path, f: impl FnOnce(&Every, u64, Option<Fault>) -> T) -> T {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.folder.as_deref() != Some(folder) {
            st.every = Every::load(&snapshot_path(folder)).unwrap_or_default();
            st.folder = Some(folder.to_path_buf());
            st.generation = st.generation.wrapping_add(1);
            st.saved = None;
        }
        match st.every.read(folder) {
            Ok(more) => {
                if more {
                    st.generation = st.generation.wrapping_add(1);
                }
                let out = f(&st.every, st.generation, None);
                let due = st.saved.is_none_or(|at| at.elapsed() >= SHARED_SNAPSHOT_EVERY);
                let should_save = more || (st.saved.is_none() && st.every.logs().next().is_some());
                if should_save && due {
                    let _ = st.every.save(&snapshot_path(folder));
                    st.saved = Some(Instant::now());
                }
                out
            }
            // A faulted read has still consumed the rows of the logs that did read, and the next one
            // may say "no more": what a reader built before is void.
            Err(fault) => {
                st.generation = st.generation.wrapping_add(1);
                f(&st.every, st.generation, Some(fault))
            }
        }
    }

    /// Refresh `folder` once under the mutex; returns `Err(fault)` if [`Every::read`] faulted.
    pub fn read_with<T>(&self, folder: &Path, f: impl FnOnce(&Every, u64) -> T) -> Result<T, Fault> {
        self.read_with_fault(folder, |every, generation, fault| match fault {
            Some(err) => Err(err),
            None => Ok(f(every, generation)),
        })
    }

    /// Count standing (not taken out) landings in `project`'s landing log strictly after `since_ms`.
    /// Touches only `<folder>/<project>.jsonl` incrementally from the shared tailer cursor (1 stat and
    /// 0 bytes read when unchanged or absent; never scans other logs or writes the folder snapshot).
    pub fn landed_since(&self, folder: &Path, project: &str, since_ms: u64) -> usize {
        if project.is_empty() || project.contains(['/', '\\', '\0', '.']) {
            return 0;
        }
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.folder.as_deref() != Some(folder) {
            st.every = Every::load(&snapshot_path(folder)).unwrap_or_default();
            st.folder = Some(folder.to_path_buf());
            st.generation = st.generation.wrapping_add(1);
            st.saved = None;
        }
        let path = folder.join(format!("{project}.jsonl"));
        if let Some(lands) = st.every.0.get_mut(project) {
            if let Ok(true) = lands.read(&path) {
                st.generation = st.generation.wrapping_add(1);
            }
        } else if path.is_file() {
            let mut lands = Lands::default();
            if lands.read(&path).is_ok() {
                st.generation = st.generation.wrapping_add(1);
                st.every.0.insert(project.to_owned(), lands);
            }
        } else {
            return 0;
        }
        st.every
            .0
            .get(project)
            .map_or(0, |lands| lands.landed.iter().filter(|l| l.out.is_none() && l.at_ms > since_ms).count())
    }
}

/// The settings file of the landing that pushes to `url`, among those that lie beside the logs of a folder. None: nothing
/// lands there.
pub fn settings_of(folder: &Path, url: &str) -> Option<PathBuf> {
    kept_of(folder, url).map(|(path, _)| path)
}

/// Its log.
pub fn log_of(folder: &Path, url: &str) -> Option<PathBuf> {
    kept_of(folder, url).map(|(_, kept)| kept.log)
}

fn kept_of(folder: &Path, url: &str) -> Option<(PathBuf, Kept)> {
    // The owner and the name, whatever way the address is written.
    let name = |url: &str| -> Vec<String> {
        fleetd_infra::routeread::normalize_remote(url).rsplit(['/', ':']).take(2).map(str::to_owned).collect()
    };
    let want = name(url);
    let of = std::fs::read_dir(folder).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")); // fail-open-allow: no folder is no landing
    of.filter_map(|p| Kept::read(&p).ok().map(|kept| (p, kept))).find(|(_, kept)| name(&kept.project.url) == want)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// One asked+landed pair as the land door writes it, `seq` numbering the two rows.
    fn pair(seq: u64, at: u64, id: &str, tip: &str, merge: &str) -> String {
        let asked = json!({"id": id, "project": "toy", "author": "s", "author_family": "x",
            "tip": tip, "base": "c".repeat(40), "asked_at_ms": at});
        let landed = json!({"change": id, "author": "s",
            "place": {"commit": merge, "tree": "d".repeat(40), "parent": "c".repeat(40)},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": at, "waited": []});
        format!("{}\n{}\n",
            json!({"seq": seq, "at_ms": at, "event": {"asked": asked}}),
            json!({"seq": seq + 1, "at_ms": at, "event": {"landed": landed}}))
    }

    /// A folder holding one landed change, followed and snapshotted: (dir, snap, log).
    fn snapshotted(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("lands-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("toy.jsonl");
        fs::write(&log, pair(1, 1, "lane/a", &"a".repeat(40), &"e".repeat(40))).unwrap();
        let mut every = Every::default();
        every.read(&dir).unwrap();
        let snap = snapshot_path(&dir);
        every.save(&snap).unwrap();
        (dir, snap, log)
    }

    /// danger: lost-data: a LandDoc that doubles or drops a landing collects a room whose work never landed; without this a snapshot resume ships green.
    #[test]
    fn a_snapshot_resumes_at_its_cursor_and_a_bad_one_reads_cold() {
        let (dir, snap, log) = snapshotted("resume");
        let at_save = fs::metadata(&log).unwrap().len();

        // What the log gains while the reader is down: one more landing, one ask still open.
        let mut text = fs::read_to_string(&log).unwrap();
        text.push_str(&pair(3, 2, "lane/b", &"b".repeat(40), &"f".repeat(40)));
        let waiting = json!({"id": "lane/c", "project": "toy", "author": "s", "author_family": "x",
            "tip": "1".repeat(40), "base": "c".repeat(40), "asked_at_ms": 3});
        text.push_str(&format!("{}\n", json!({"seq": 5, "at_ms": 3, "event": {"asked": waiting}})));
        fs::write(&log, text).unwrap();
        let at_end = fs::metadata(&log).unwrap().len();

        // The restarted reader resumes at the saved cursor and answers what a cold read answers.
        let mut resumed = Every::load(&snap).expect("the snapshot reads");
        assert_eq!(resumed.0["toy"].tail.read_to(), at_save, "the cursor resumes where the save stopped");
        resumed.read(&dir).unwrap();
        assert_eq!(resumed.0["toy"].tail.read_to(), at_end);
        let mut cold = Every::default();
        cold.read(&dir).unwrap();
        let landings = |e: &Every| e.landed().map(|(p, l)| (p.to_string(), l.clone())).collect::<Vec<_>>();
        assert_eq!(landings(&resumed), landings(&cold), "the delta alone must rebuild the same landings");
        assert_eq!(resumed.landed().count(), 2, "no landing is read twice");
        assert_eq!(resumed.open().map(ToString::to_string).collect::<Vec<_>>(), vec!["1".repeat(40)]);

        resumed.read(&dir).unwrap();
        assert_eq!(resumed.0["toy"].tail.read_to(), at_end, "no new bytes, no new read");

        // No snapshot and a torn one are no state; a log replaced under it (a compaction's rename)
        // voids the cursor and re-reads whole, once.
        let (dir2, snap2, log2) = snapshotted("cold");
        assert!(Every::load(&dir2.join("none")).is_none(), "no snapshot is no state");
        fs::write(&snap2, "{not json").unwrap();
        assert!(Every::load(&snap2).is_none(), "a torn snapshot is no state");
        let mut every = Every::default();
        every.read(&dir2).unwrap();
        every.save(&snap2).unwrap();
        let newer = dir2.join("toy.jsonl.new");
        fs::write(&newer, format!("{}{}", pair(1, 1, "lane/a", &"a".repeat(40), &"e".repeat(40)),
            pair(3, 2, "lane/b", &"b".repeat(40), &"f".repeat(40)))).unwrap();
        fs::rename(&newer, &log2).unwrap();
        let mut resumed = Every::load(&snap2).unwrap();
        resumed.read(&dir2).unwrap();
        assert_eq!(resumed.landed().count(), 2, "a replaced log re-reads whole, once");
        let _ = fs::remove_file(&snap);
        let _ = fs::remove_file(&snap2);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    fn oid(c: char) -> Oid {
        Oid::try_from(c.to_string().repeat(40)).unwrap()
    }

    fn land_rows(id: &str, author_fam: &str, tip: &Oid, merge: &Oid, at: u64) -> Vec<Entry> {
        let asked = json!({"id": id, "project": "toy", "author": "alice", "author_family": author_fam,
            "tip": tip.as_str(), "base": "0".repeat(39) + "1", "asked_at_ms": at});
        let landed = json!({"change": id, "author": "alice",
            "place": {"commit": merge.as_str(), "tree": "d".repeat(40), "parent": "0".repeat(39) + "1"},
            "touched": {"paths": ["checks/a.go"], "parts": [], "dangers": ["guard"]},
            "chosen": [], "asked_at_ms": at, "waited": [], "unread": true});
        vec![
            serde_json::from_value(json!({"seq": 1, "at_ms": at, "event": {"asked": asked}})).unwrap(),
            serde_json::from_value(json!({"seq": 2, "at_ms": at + 10, "event": {"landed": landed}})).unwrap(),
        ]
    }

    /// danger: lost-data: clean_read_at_ms must ignore same-family reads, clear on any finding,
    /// require two families when author_family is unknown, and preserve pre-landing reads.
    #[test]
    fn clean_reads_findings_and_family_rules_track_clean_read_at_ms() {
        let mut lands = Lands::default();
        // 1. Same-family read does not set clean_read_at_ms; cross-family read does.
        let (t1, m1) = (oid('1'), oid('a'));
        lands.add(land_rows("lane/one", "claude", &t1, &m1, 1_000));
        lands.take(Entry::new(3, 2_000, Event::Read { tip: m1.clone(), by: "bob".into(), family: "anthropic".into() , said: None , why: None}));
        assert!(lands.landed[0].clean_read_at_ms.is_none());
        assert!(lands.landed[0].read_by.is_empty());
        lands.take(Entry::new(4, 3_000, Event::Read { tip: m1.clone(), by: "codex".into(), family: "gpt".into() , said: None , why: None}));
        assert_eq!(lands.landed[0].clean_read_at_ms, Some(3_000));
        assert_eq!(lands.landed[0].read_by, vec!["codex"]);

        // 2. A later finding clears clean_read_at_ms, and a subsequent clean read cannot restore it.
        lands.take(Entry::new(5, 4_000, Event::ReadAfter {
            change: m1.clone(), commits: vec![m1.clone()], by: "gem".into(), family: "gemini".into(),
            fix: Some(oid('f')), why: "bug".into(),
        }));
        assert_eq!(lands.landed[0].clean_read_at_ms, None);
        assert_eq!(lands.landed[0].finding_by, vec!["gem"]);
        lands.take(Entry::new(6, 5_000, Event::Read { tip: m1, by: "other".into(), family: "deepseek".into() , said: None , why: None}));
        assert_eq!(lands.landed[0].clean_read_at_ms, None);

        // 3. Unknown author_family requires two distinct known families before clean_read_at_ms is set.
        let (t2, m2) = (oid('2'), oid('b'));
        lands.add(land_rows("lane/unknown-fam", "unknown", &t2, &m2, 10_000));
        lands.take(Entry::new(7, 11_000, Event::Read { tip: m2.clone(), by: "r1".into(), family: "codex".into() , said: None , why: None}));
        assert_eq!(lands.landed[1].clean_read_at_ms, None, "one reader is not enough for unknown author family");
        lands.take(Entry::new(8, 12_000, Event::Read { tip: m2.clone(), by: "r2".into(), family: "openai".into() , said: None , why: None}));
        assert_eq!(lands.landed[1].clean_read_at_ms, None, "two names of one family are not two families");
        lands.take(Entry::new(9, 13_000, Event::Read { tip: m2, by: "r3".into(), family: "gemini".into() , said: None , why: None}));
        assert_eq!(lands.landed[1].clean_read_at_ms, Some(13_000), "second distinct family completes clean read");

        // 4. Pre-landing read on the asked tip carries onto the Land when Landed arrives.
        let (t3, m3) = (oid('3'), oid('c'));
        lands.take(Entry::new(10, 19_500, Event::Read { tip: t3.clone(), by: "codex".into(), family: "gpt".into() , said: None , why: None}));
        lands.add(land_rows("lane/pre-read", "claude", &t3, &m3, 20_000));
        assert_eq!(lands.landed[2].clean_read_at_ms, Some(19_500));
        assert_eq!(lands.landed[2].read_by, vec!["codex"]);
    }

    /// danger: lost-data: a cross-family `fleet land read SHA --no WHY` (written as `Event::Beat`
    /// carrying `words::say_no`) must count as a finding on the lane tip, on the landed merge commit,
    /// and pre-landing, clearing `clean_read_at_ms` and blocking later clean reads from restoring it.
    #[test]
    fn read_no_beat_counts_as_finding_on_tip_landed_commit_and_pre_landing() {
        let mut lands = Lands::default();
        let no_beat = |seq: u64, at: u64, tip: &Oid, by: &str, family: &str, why: &str| {
            let no = crate::words::No { tip: tip.clone(), by: by.into(), family: family.into(), why: why.into(), hand: None };
            Entry::new(seq, at, Event::Beat { tally: None, part: "enter".into(), round: 0, did: crate::words::say_no(&no), ended: None })
        };

        // 1. Clean read then `--no` on the lane tip -> clears clean_read_at_ms, records finding_by;
        //    later clean read by a third family cannot restore clean_read_at_ms.
        let (t1, m1) = (oid('1'), oid('a'));
        lands.add(land_rows("lane/clean-then-no-tip", "claude", &t1, &m1, 1_000));
        lands.take(Entry::new(3, 2_000, Event::Read { tip: t1.clone(), by: "codex".into(), family: "gpt".into() , said: None , why: None}));
        assert_eq!(lands.landed[0].clean_read_at_ms, Some(2_000));
        lands.take(no_beat(4, 3_000, &t1, "gem", "gemini", "breaks invariant"));
        assert_eq!(lands.landed[0].clean_read_at_ms, None, "--no on lane tip must clear clean_read_at_ms");
        assert_eq!(lands.landed[0].finding_by, vec!["gem"]);
        lands.take(Entry::new(5, 4_000, Event::Read { tip: m1, by: "deep".into(), family: "deepseek".into() , said: None , why: None}));
        assert_eq!(lands.landed[0].clean_read_at_ms, None, "later clean read must not restore clean_read_at_ms");

        // 2. `--no` on the landed merge commit FIRST, then clean read -> stays a finding.
        let (t2, m2) = (oid('2'), oid('b'));
        lands.add(land_rows("lane/no-merge-then-clean", "claude", &t2, &m2, 10_000));
        lands.take(no_beat(6, 11_000, &m2, "gem", "gemini", "bad merge"));
        assert_eq!(lands.landed[1].finding_by, vec!["gem"]);
        assert_eq!(lands.landed[1].clean_read_at_ms, None);
        lands.take(Entry::new(7, 12_000, Event::Read { tip: m2, by: "codex".into(), family: "gpt".into() , said: None , why: None}));
        assert_eq!(lands.landed[1].clean_read_at_ms, None);
        assert_eq!(lands.landed[1].finding_by, vec!["gem"]);

        // 3. Pre-landing `--no` on lane tip carries onto Land when Landed arrives.
        let (t3, m3) = (oid('3'), oid('c'));
        lands.take(no_beat(8, 19_500, &t3, "gem", "gemini", "pre-land issue"));
        lands.add(land_rows("lane/pre-no", "claude", &t3, &m3, 20_000));
        assert_eq!(lands.landed[2].finding_by, vec!["gem"]);
        assert_eq!(lands.landed[2].clean_read_at_ms, None);

        // 4. Same-family `--no` is ignored and does not block clean_read_at_ms.
        let (t4, m4) = (oid('4'), oid('d'));
        lands.add(land_rows("lane/same-fam-no", "claude", &t4, &m4, 30_000));
        lands.take(no_beat(9, 31_000, &t4, "bob", "anthropic", "same family"));
        assert!(lands.landed[3].finding_by.is_empty());
        lands.take(Entry::new(10, 32_000, Event::Read { tip: m4, by: "codex".into(), family: "gpt".into() , said: None , why: None}));
        assert_eq!(lands.landed[3].clean_read_at_ms, Some(32_000));
    }

    #[test]
    fn a_same_family_fix_is_the_authors_cure_and_never_settles() {
        let mut lands = Lands::default();
        let (t1, m1) = (oid('1'), oid('a'));
        lands.add(land_rows("lane/author-cure", "claude", &t1, &m1, 1_000));
        let after = |seq: u64, at: u64, on: &Oid, by: &str, family: &str, fix: Option<Oid>| Entry::new(seq, at, Event::ReadAfter {
            change: on.clone(), commits: vec![on.clone()], by: by.into(), family: family.into(),
            fix, why: "bug".into(),
        });
        // The author's own family names the cure: kept as cured_by_author; nothing else moves.
        lands.take(after(3, 2_000, &m1, "bob", "anthropic", Some(oid('f'))));
        let l = &lands.landed[0];
        assert_eq!(l.cured_by_author, Some(("bob".to_owned(), oid('f'))));
        assert!(l.cured.is_none() && l.finding_by.is_empty() && l.read_by.is_empty());
        assert_eq!(l.clean_read_at_ms, None);
        // A reader whose family nobody knows names one too: it is no cure of the author's side.
        lands.take(after(4, 3_000, &m1, "mystery", "unknown", Some(oid('e'))));
        assert_eq!(lands.landed[0].cured_by_author, Some(("bob".to_owned(), oid('f'))));
        // Another family's finding names its own cure: that is `cured`, settling as before.
        lands.take(after(5, 4_000, &m1, "gem", "gemini", Some(oid('9'))));
        let l = &lands.landed[0];
        assert_eq!(l.cured, Some(("gem".to_owned(), oid('9'))));
        assert_eq!(l.finding_by, vec!["gem"]);
        // The author's side withdrawing its cure (a finding with no fix) clears only its own mark.
        lands.take(after(6, 5_000, &m1, "bob", "anthropic", None));
        assert!(lands.landed[0].cured_by_author.is_none());
        assert_eq!(lands.landed[0].cured, Some(("gem".to_owned(), oid('9'))));
        // A cure named before the next finding says nothing of that one.
        lands.take(after(61, 6_000, &m1, "bob", "anthropic", Some(oid('f'))));
        lands.take(after(62, 7_000, &m1, "gem", "gemini", None));
        assert_eq!((&lands.landed[0].cured, &lands.landed[0].cured_by_author), (&None, &None));

        // The same read before the landing carries onto it the same way.
        let (t2, m2) = (oid('2'), oid('b'));
        lands.take(after(7, 19_500, &t2, "bob", "anthropic", Some(oid('7'))));
        lands.add(land_rows("lane/pre-author-cure", "claude", &t2, &m2, 20_000));
        let l = &lands.landed[1];
        assert_eq!(l.cured_by_author, Some(("bob".to_owned(), oid('7'))));
        assert!(l.cured.is_none() && l.finding_by.is_empty());
    }

    #[test]
    fn a_retracted_finding_leaves_the_open_set_and_its_line_stays() {
        let mut lands = Lands::default();
        let retract_beat = |seq: u64, at: u64, tip: &Oid, commits: Vec<Oid>, by: &str, family: &str, why: &str| {
            let r = crate::words::Retract { tip: tip.clone(), commits, by: by.into(), family: family.into(), why: why.into() };
            Entry::new(seq, at, Event::Beat { tally: None, part: "enter".into(), round: 0, did: crate::words::say_retract(&r), ended: None })
        };
        let finding = |seq: u64, at: u64, on: &Oid, by: &str, family: &str, why: &str| Entry::new(seq, at, Event::ReadAfter {
            change: on.clone(), commits: vec![on.clone()], by: by.into(), family: family.into(),
            fix: None, why: why.into(),
        });

        // 1. A finding on the landed commit, taken back by its finder: the mark is kept, the seat's
        //    line stays in finding_by, and the retract is its clean read — clean_read_at_ms is set.
        let (t1, m1) = (oid('1'), oid('a'));
        lands.add(land_rows("lane/retract-one", "claude", &t1, &m1, 1_000));
        lands.take(finding(3, 2_000, &m1, "gem", "gemini", "false alarm"));
        assert_eq!(lands.landed[0].finding_by, vec!["gem"]);
        assert_eq!(lands.landed[0].clean_read_at_ms, None);
        lands.take(retract_beat(4, 3_000, &m1, vec![], "gem", "gemini", "looked again: nothing there"));
        let l = &lands.landed[0];
        assert_eq!(l.finding_by, vec!["gem"], "the finding's line stays");
        assert_eq!(l.retracted, vec![Retracted { by: "gem".into(), why: "looked again: nothing there".into() }]);
        assert!(!l.has_open_finding());
        assert_eq!(l.clean_read_at_ms, Some(3_000), "the retract is the finder's clean read");
        assert_eq!(l.read_by, vec!["gem"]);

        // 2. A retract by a seat that posted no finding marks nothing and reads nothing.
        let (t2, m2) = (oid('2'), oid('b'));
        lands.add(land_rows("lane/retract-stranger", "claude", &t2, &m2, 10_000));
        lands.take(retract_beat(5, 11_000, &m2, vec![], "gem", "gemini", "not mine to take back"));
        assert!(lands.landed[1].retracted.is_empty() && lands.landed[1].finding_by.is_empty());
        assert_eq!(lands.landed[1].clean_read_at_ms, None, "a retract of nothing is no read");

        // 3. Two finders: one takes back, the other's finding still stands and holds the read.
        let (t3, m3) = (oid('3'), oid('c'));
        lands.add(land_rows("lane/retract-one-of-two", "claude", &t3, &m3, 20_000));
        lands.take(finding(6, 21_000, &m3, "gem", "gemini", "one"));
        lands.take(finding(7, 22_000, &m3, "deep", "deepseek", "two"));
        lands.take(Entry::new(71, 22_500, Event::ReadAfter { change: m3.clone(), commits: vec![], by: "gem".into(), family: "gemini".into(), fix: Some(oid('9')), why: "cured".into() }));
        lands.take(retract_beat(8, 23_000, &m3, vec![], "gem", "gemini", "mine was wrong"));
        let l = &lands.landed[2];
        assert_eq!(l.cured, None, "the cure gem named goes with its word");
        assert!(l.has_open_finding(), "deep's finding still stands");
        assert_eq!(l.clean_read_at_ms, None);
        assert!(l.finding_stands("deep") && !l.finding_stands("gem"));

        // 4. A newer finding of the same seat stands again over its retract.
        lands.take(finding(9, 24_000, &m3, "gem", "gemini", "found it again"));
        let l = &lands.landed[2];
        assert!(l.retracted.is_empty(), "the newer finding stands over the mark");
        assert!(l.has_open_finding());

        // 5. Pre-landing: a finding and its retract on the asked tip carry onto the Land.
        let (t4, m4) = (oid('4'), oid('d'));
        lands.take(finding(10, 29_500, &t4, "gem", "gemini", "pre-land"));
        lands.take(retract_beat(11, 29_700, &t4, vec![], "gem", "gemini", "withdrew"));
        lands.add(land_rows("lane/pre-retract", "claude", &t4, &m4, 30_000));
        let l = &lands.landed[3];
        assert_eq!(l.finding_by, vec!["gem"]);
        assert_eq!(l.retracted.len(), 1);
        assert!(!l.has_open_finding());
        assert_eq!(l.clean_read_at_ms, Some(29_700));
    }

    #[test]
    fn a_commit_held_for_its_reader_is_kept_until_the_next_ask() {
        let (tip, merge) = (oid('7'), oid('8'));
        let rows = land_rows("lane/held", "claude", &tip, &merge, 1_000);
        let Event::Asked(c) = rows[0].event.clone() else { panic!("the first row is the ask") };
        let no = |why| Entry::new(2, 2_000, Event::Refused { change: c.id.clone(), author: "ann".into(), why, legs: vec![] });
        let first = || no(crate::kinds::Refusal::ReadFirst(BTreeSet::from([Danger::Asked])));
        let mut lands = Lands::default();
        lands.add(vec![rows[0].clone()]);
        lands.take(first());
        assert_eq!((lands.open().count(), lands.held().collect::<Vec<_>>()), (0, vec![&tip]));
        lands.take(rows[0].clone());
        assert_eq!(lands.held().count(), 0, "asked again it is open");
        lands.take(first());
        rows.into_iter().skip(1).for_each(|row| lands.take(row));
        assert_eq!(lands.held().count(), 0, "it is on main");
        // What the front of program 22 has kept knows no held commits.
        let mut old = serde_json::to_value(&lands).unwrap();
        old.as_object_mut().unwrap().remove("held").expect("a field of its own");
        assert_eq!(serde_json::from_value::<Lands>(old).unwrap().held().count(), 0);
    }
}
