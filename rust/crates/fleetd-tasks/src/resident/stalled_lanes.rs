//! One keyed request for adjudication per (Gen5 ref, tip, roster seat). A stale inventory is not an obligation.

use super::{may_nag, Tell};
use crate::settings::{count, switch};
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use fleetd_infra::stalled_lanes;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::ops::Bound::{Excluded, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TICK: &str = "timer:kernel:tick:stalled-lanes";
const LOOK: Duration = Duration::from_secs(60);

type Key = Arc<(String, String, String)>;
type FileKey = [i64; 5];

/// Current duty 2 verdicts for the named seats. An omitted seat or an error cannot receive a nag.
pub type Verdicts =
    Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<String, String>> + Send + Sync>;
/// Positive, independent holder proof for exactly (full ref, tip, seat). The snapshot seat is only a
/// routing hint; neither roster membership nor a commit trailer proves that this seat owns the tip.
pub type Attest = Arc<dyn Fn(&str, &str, &str) -> Result<bool, String> + Send + Sync>;

struct Knobs {
    idle_s: u64,
    max_age_s: u64,
    attempts: usize,
}

impl Knobs {
    /// Unlike the shared `values` (whose undecodable file is every default), a settings file that is there and does not read
    /// is an error here: no nag on a guess (neon e0f2effb P1). Only an absent file is every default.
    fn read(root: &Path) -> Result<Option<Self>, String> {
        let v = strict_values(root)?;
        if !switch(&v, "bones.stalled_lanes.enabled", false)? {
            return Ok(None);
        }
        Ok(Some(Self {
            idle_s: count(&v, "stalled_lanes.idle_hours", 6, 0, 720)? * 3600,
            max_age_s: count(&v, "stalled_lanes.max_age_s", 1800, 1, 86_400)?,
            attempts: count(&v, "bones.stalled_lanes.max_attempts_per_tick", 8, 1, 64)? as usize,
        }))
    }
}

fn strict_values(root: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let path = root.join("settings.json");
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => match fleetd_infra::json::decode::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(map)) => Ok(map),
            Ok(_) => Err(format!("{} is not a JSON object; no stalled-lane nag on a guess", path.display())),
            Err(e) => Err(format!("{} does not read ({e}); no stalled-lane nag on a guess", path.display())),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(e) => Err(format!("{} unreadable ({e}); no stalled-lane nag on a guess", path.display())),
    }
}

struct Tip {
    committed: u64,
    candidate: bool,
}

impl Tip {
    fn eligible(&self, knobs: &Knobs, now: u64) -> bool {
        self.candidate
            && self.committed > 0
            && now
                .checked_sub(self.committed)
                .is_some_and(|age| age >= knobs.idle_s)
    }
}

fn epoch(now: SystemTime) -> Result<u64, String> {
    now.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|e| e.to_string())
}

fn file_key(path: &Path) -> io::Result<Option<FileKey>> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Some(crate::fence::identity(&meta))),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

struct Indexed {
    file: FileKey,
    measured: u64,
    tips: BTreeMap<Key, Tip>,
}

impl Indexed {
    fn fresh(&self, now: u64, max_age_s: u64) -> Result<(), String> {
        let age = now
            .checked_sub(self.measured)
            .ok_or("stalled lane inventory is from the future")?;
        if age > max_age_s {
            return Err("stalled lane inventory is stale".into());
        }
        Ok(())
    }
}

struct Tick {
    settings_root: PathBuf,
    settings_path: PathBuf,
    state_root: PathBuf,
    inventory_path: PathBuf,
    verdicts: Verdicts,
    attest: Option<Attest>,
    tell: Tell,
    current: Option<Indexed>,
    // Keyed chat is the durable receipt. Locally, keep only current keys and resume past failed/deferred work.
    sent: HashSet<Key>,
    cursor: Option<Key>,
}

impl Tick {
    fn inventory(&mut self, now: u64, max_age_s: u64) -> Result<&Indexed, String> {
        let key = |path: &Path| {
            file_key(path)
                .map_err(|e| format!("stalled lane inventory unread: {e}"))?
                .ok_or_else(|| "stalled lane inventory unread: file is missing".to_owned())
        };
        let before = key(&self.inventory_path)?;
        if self
            .current
            .as_ref()
            .is_none_or(|index| index.file != before)
        {
            let snap = stalled_lanes::read(&self.state_root, now, max_age_s)?;
            let tips = snap
                .leaves
                .into_iter()
                .filter_map(|leaf| {
                    let tip = Tip {
                        committed: leaf.committer_epoch,
                        candidate: leaf.is_candidate(),
                    };
                    Some((Arc::new((leaf.ref_name, leaf.tip, leaf.seat?)), tip))
                })
                .collect::<BTreeMap<_, _>>();
            if key(&self.inventory_path)? != before {
                return Err("stalled lane inventory changed during read".into());
            }
            self.sent.retain(|k| tips.contains_key(k));
            self.current = Some(Indexed {
                file: before,
                measured: snap.measured_at_epoch,
                tips,
            });
        }
        let index = self.current.as_ref().expect("current inventory");
        index.fresh(now, max_age_s)?;
        Ok(index)
    }

    fn settings_key(&self) -> Result<Option<FileKey>, String> {
        file_key(&self.settings_path).map_err(|e| format!("stalled lane settings unread: {e}"))
    }

    fn check(
        &mut self,
        knobs: &Knobs,
        settings: Option<FileKey>,
        now: u64,
    ) -> Result<bool, String> {
        self.inventory(now, knobs.max_age_s)?;
        let Some(attest) = self.attest.clone() else {
            return Ok(false);
        };
        let index = self.current.as_ref().expect("current inventory");
        let is_pending =
            |key: &Key, tip: &Tip| tip.eligible(knobs, now) && !self.sent.contains(key);
        let candidates: Vec<_> = index
            .tips
            .iter()
            .filter(|(key, tip)| is_pending(key, tip))
            .map(|(key, _)| &key.2)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Ok(false);
        }
        let roster = (self.verdicts)(&candidates);
        let after = self.cursor.as_ref().map_or(Unbounded, Excluded);
        let pending: Vec<_> = index
            .tips
            .range::<Key, _>((after, Unbounded))
            .chain(
                self.cursor
                    .iter()
                    .flat_map(|cursor| index.tips.range::<Key, _>(..=cursor)),
            )
            .filter(|(key, tip)| is_pending(key, tip) && may_nag(roster.get(&key.2)))
            .take(knobs.attempts)
            .map(|(key, _)| Arc::clone(key))
            .collect();
        let mut sent = false;
        let mut errors = Vec::new();
        for tuple in pending {
            self.cursor = Some(Arc::clone(&tuple));
            let (r, tip, seat) = tuple.as_ref();
            match attest(r, tip, seat) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    errors.push(why);
                    continue;
                }
            }
            let roster = (self.verdicts)(std::slice::from_ref(seat));
            if !may_nag(roster.get(seat)) {
                continue;
            }
            // Check the inventory and settings after the fresh holder and verdict reads. An unchanged
            // publication costs one no-follow stat and one indexed lookup, not a full re-read per seat.
            let now = epoch(SystemTime::now())?;
            let latest = self.inventory(now, knobs.max_age_s)?;
            let now = epoch(SystemTime::now())?;
            latest.fresh(now, knobs.max_age_s)?;
            let eligible = latest
                .tips
                .get(&tuple)
                .is_some_and(|tip| tip.eligible(knobs, now));
            if self.settings_key()? != settings {
                break; // the settings watch (or next look) will pick up the new policy
            }
            if !eligible {
                continue;
            }
            // Use only the identity in both key and text. Even novel -> conflict on the same tuple is a replay.
            let digest = fleetd_infra::crypto::sha256_hex(
                &serde_json::to_vec(tuple.as_ref()).map_err(|e| e.to_string())?,
            );
            let key = format!("bones/stalled-lanes/gen5/{digest}");
            let text = format!("[ACT] @{seat} please adjudicate stalled lane {r} at {tip}: say whether to carry it, hand it back, or retire it. This notice does not authorize a land.");
            match (self.tell)(seat, &text, &key) {
                Ok(()) => {
                    self.sent.insert(tuple);
                    sent = true;
                }
                Err(why) => errors.push(why),
            }
        }
        if errors.is_empty() {
            Ok(sent)
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let settings = match self.settings_key() {
            Ok(settings) => settings,
            Err(why) => return Outcome::Failed(why),
        };
        let knobs = match Knobs::read(&self.settings_root) {
            Ok(Some(knobs)) => knobs,
            Ok(None) => return Outcome::Unchanged,
            Err(why) => return Outcome::Failed(why),
        };
        ctx.wake_in(LOOK);
        match epoch(ctx.now).and_then(|now| self.check(&knobs, settings, now)) {
            Ok(true) => Outcome::Changed,
            Ok(false) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// Mount on the front's inventory path; the kernel's own root still supplies the fleet settings.
/// Without a trusted attribution reader, the tick validates its inputs but never delivers.
pub fn mount(
    bones: &Bones,
    state_root: &Path,
    verdicts: Verdicts,
    attest: Option<Attest>,
    tell: Tell,
) -> Result<(), String> {
    let settings_root = bones.state_root().to_path_buf();
    let settings_path = settings_root.join("settings.json");
    let inventory_path = state_root.join(stalled_lanes::FILE_NAME);
    bones.mount(
        TICK,
        Mount {
            inputs: vec![
                Input::File(inventory_path.clone()),
                Input::File(settings_path.clone()),
            ],
            due_in: None,
            at_start: true,
            doc: "asks a roster seat to adjudicate a fresh, idle lane tip once".into(),
            body: Box::new(Tick {
                settings_root,
                settings_path,
                state_root: state_root.to_path_buf(),
                inventory_path,
                verdicts,
                attest,
                tell,
                current: None,
                sent: HashSet::new(),
                cursor: None,
            }),
        },
    )
}

#[cfg(test)]
mod knob_tests {
    use super::*;

    /// neon e0f2effb P1: a settings file that does not read was every default; for a nagger that is a guess.
    #[test]
    fn a_settings_file_that_does_not_read_is_an_error_and_an_absent_one_is_every_default() {
        let root = std::env::temp_dir().join(format!("stalled-knobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(matches!(Knobs::read(&root), Ok(None)), "absent: every default (off)");
        std::fs::write(root.join("settings.json"), "{\"bones.stalled_lanes.enabled\": tru").unwrap();
        assert!(Knobs::read(&root).is_err(), "a file that does not read is no default");
        std::fs::write(root.join("settings.json"), "[1]").unwrap();
        assert!(Knobs::read(&root).is_err(), "a file that is not an object is no default");
        std::fs::write(root.join("settings.json"), "{\"bones.stalled_lanes.enabled\": true}").unwrap();
        assert!(matches!(Knobs::read(&root), Ok(Some(_))), "a readable file is read");
        let _ = std::fs::remove_dir_all(&root);
    }
}
