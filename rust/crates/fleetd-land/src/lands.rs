//! What landed, as the logs of all projects say it: the branch, the commit its author handed in, the one on main, who and
//! when. The room cleaner, the blame, the release follower and the readings of a seat ask here.

use crate::desk::{branch_of, seat_of};
use crate::kinds::{ChangeId, Fault, Oid};
use crate::log::{Entry, Event, Tail};
use crate::project::Kept;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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

/// Follows one log.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Lands {
    tail: Tail,
    /// Oldest first; a commit that takes a change out is no landing of its own.
    pub landed: Vec<Land>,
    /// Oldest first.
    pub back: Vec<Back>,
    open: BTreeMap<String, (ChangeId, Oid, u64)>,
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
        match event {
            Event::Asked(c) if c.through.is_none() => drop(self.open.insert(branch_of(&c.id).to_owned(), (c.id, c.tip, c.asked_at_ms))),
            Event::Refused { change, author, .. } => {
                let tip = asked.map(|(tip, _)| tip);
                self.back.push(Back { branch: branch_of(&change).to_owned(), author: seat_of(&author).to_owned(), tip, at_ms });
            }
            Event::Landed(l) if l.undoes.is_none() => {
                let branch = branch_of(&l.change).to_owned();
                self.landed.push(Land { change: l.change, branch, author: seat_of(&l.author).to_owned(), asked, commit: l.place.commit, parent: l.place.parent, at_ms, out: None });
            }
            Event::TakenOut { change, commit, .. } => {
                if let Some(l) = self.landed.iter_mut().rev().find(|l| l.change == change) {
                    l.out = Some(commit);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (self.landed.capacity() * std::mem::size_of::<Land>()
            + self.back.capacity() * std::mem::size_of::<Back>()
            + self.open.len() * std::mem::size_of::<(String, (ChangeId, Oid, u64))>()) as u64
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

    /// The branches that were handed in and have no answer, and since when.
    pub fn waits(&self) -> impl Iterator<Item = (&str, u64)> {
        self.open.iter().map(|(branch, (_, _, at))| (branch.as_str(), *at))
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
        self.0.iter().flat_map(|(name, lands)| lands.landed.iter().map(move |l| (name.as_str(), l)))
    }

    pub fn open(&self) -> impl Iterator<Item = &Oid> {
        self.0.values().flat_map(Lands::open)
    }

    /// The projects and what each log says.
    pub fn logs(&self) -> impl Iterator<Item = (&str, &Lands)> {
        self.0.iter().map(|(name, lands)| (name.as_str(), lands))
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
        let url = url.trim().trim_end_matches('/').to_lowercase();
        url.strip_suffix(".git").unwrap_or(&url).rsplit(['/', ':']).take(2).map(str::to_owned).collect()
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
}
