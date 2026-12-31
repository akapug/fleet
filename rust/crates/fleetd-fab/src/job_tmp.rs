//! Where a job's temp files live: a RAM tmpfs of its own size on TMPDIR wherever that fits, the job's scratch on the node's
//! hot store where it does not. Decided per job as it places (`choose`), stamped on the job (`JobTmp::stamp`), and read back
//! from that stamp by dispatch (FAB_JOB_TMPFS_MB), by the job's memory limits and by the next placement on the node.
//!
//! One size for every job was wrong both ways: 5 % of the node's RAM let a job that asked 60 GB of scratch fill 6
//! GB and die of ENOSPC, and every job on disk made each small synced write of a test wait for the disk, over 100
//! ms on a busy node, so tests that time their writes failed on nodes whose hot store is a disk.
//!
//! The pages of a RAM tmp are charged to the job's own cgroup, whose limits are raised by its size (`node_runner::memory_props`).
//! A RAM tmp is a comfort and a job's own memory a need: a job is admitted on its own memory alone, and its tmp gets what is
//! left of the memory read free on the node past the floor, that job's need and what the running jobs and their RAM tmps may
//! still take (`NodeRunnerClaims::tmp_room_bytes`), a job that has run a while counting there by the memory it has shown
//! (`Shown`), NODE_PCT of the node at most. If a node's jobs and tmps all fill together, the compute slice's MemoryMax holds them
//! (`node_runner` MEM_HOLD_SH), which counts tmpfs pages. A RAM tmp that filled is named in the job's log by the node's
//! runner; the job runs once more with its tmp on disk (`mark_filled`), as do its kind's next runs (FULL_HOLD_S).

use crate::cache_ram::CacheRam;
use crate::claim_pool::TmpRoom;
use crate::store::JobRecord;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// job.tmp_ram_max_gb: the most RAM one job's tmp may take. 0 puts every job's tmp on disk. A job that asks for more scratch than this
/// may take up to an eighth of the node's RAM (`Rules::most_mb`), where so much is free.
pub const MAX_GB: &str = "job.tmp_ram_max_gb";
pub const DEFAULT_MAX_GB: u64 = 16;
/// job.tmp_ram_node_pct: the share of a node's RAM that may be left to the RAM tmps of all its live jobs together (`JobTmp::hold_mb`). 0 puts every tmp on disk.
pub const NODE_PCT: &str = "job.tmp_ram_node_pct";
pub const DEFAULT_NODE_PCT: u64 = 25;
/// job.tmp_ram_full_hold_s: how long a kind that filled a RAM tmp gets its tmp on disk before RAM is tried again.
pub const FULL_HOLD_S: &str = "job.tmp_ram_full_hold_s";
pub const DEFAULT_FULL_HOLD_S: u64 = 7 * 24 * 3600;
/// How many seconds a job runs before it counts, for the room left for the next RAM tmps, by the memory it has shown
/// (`Shown`) and no more by all it may take.
pub const SHOWN_S: u64 = 180;
/// What such a job counts, in percent of the most it was read to hold: one in ten later held 1.9 times that.
pub const SHOWN_PCT: u64 = 200;
/// What a younger job counts, in percent of the most the finished runs of its kind held, once MEASURED_RUNS were measured.
pub const KIND_PCT: u64 = 125;

const STAMP: &str = "job_tmp";
const FILLED: &str = "job_tmp_full";
const MIB: u64 = 1 << 20;

/// Why `value` is no value of `key`; None for a key that is none of these.
pub fn validate(key: &str, value: &Value) -> Option<Result<(), String>> {
    let words = match key {
        MAX_GB => "a whole number of GiB (0: every job's tmp on disk)",
        NODE_PCT => "a whole percent from 0 to 100",
        FULL_HOLD_S => "a whole number of seconds",
        _ => return None,
    };
    Some(value.as_u64().filter(|&n| key != NODE_PCT || n <= 100).map(|_| ()).ok_or_else(|| format!("policy.{key} must be {words}")))
}

/// The settings one placement round reads. `min_mb`: the least RAM tmp a job of unknown need gets (placement.job_tmp_min_mb).
#[derive(Debug, Clone, Copy)]
pub struct Rules { pub max_mb: u64, pub node_pct: u64, pub min_mb: u64, pub headroom_pct: u64 }

impl Rules {
    pub fn read<'a>(get: impl Fn(&str) -> Option<&'a Value>, min_mb: u64, headroom_pct: u64) -> Self {
        let n = |key: &str, default: u64| get(key).and_then(Value::as_u64).unwrap_or(default);
        Self { max_mb: n(MAX_GB, DEFAULT_MAX_GB).saturating_mul(1024), node_pct: n(NODE_PCT, DEFAULT_NODE_PCT).min(100), min_mb, headroom_pct }
    }
}

impl Rules {
    /// The most for a job that asks over `max_mb`.
    pub fn most_mb(&self, ram_bytes: u64) -> u64 { if self.max_mb == 0 { 0 } else { self.max_mb.max(ram_bytes / MIB / 8) } }
}

/// The jobs of a node that ran long enough to show what memory they take (`SHOWN_S`), each with its kind's measured
/// peak (0: none): one counts `pct` of the most it was read to hold, no less than that peak and no more than its
/// claim. File cache is in neither. Of 113 jobs read past 3 minutes one in ten later held over 1.9 times what it
/// had.
///
/// `kinds`: each younger job of a measured kind with what that kind's runs held and KIND_PCT, and no more than its
/// claim.
#[derive(Debug, Clone, Default)]
pub struct Shown { pub pct: u64, pub peaks: BTreeMap<String, u64>, pub kinds: BTreeMap<String, u64> }

/// What a kind's finished runs say of its tmp (`ScratchBook::tmp_learned`): the most its RAM tmps held, the size of one
/// it filled within the hold, and `measured_bytes`, the most MEASURED_RUNS or more were read to need, on disk or in RAM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Learned { pub peak_bytes: Option<u64>, pub filled_mb: Option<u64>, pub measured_bytes: Option<u64> }

/// The finished runs that must have been measured before their figure stands in place of an ask no RAM tmp holds: a tmp
/// that fills ends its job, which for a job of hours costs hours.
pub const MEASURED_RUNS: usize = 3;
/// A job of a kind that runs longer than this takes RAM only when its measured need is at most half of the most.
const LONG_WALL_S: u64 = 3600;

/// One finished run's tmp as its book sample keeps it. `size_bytes` 0: its tmp was on disk, in its room, and `peak_bytes`
/// is the most that whole room was read to hold while it ran (a RAM tmp is a mount of the job's own, outside the room).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmpUse { pub peak_bytes: u64, pub size_bytes: u64, pub full: bool, pub at_ms: u64 }

/// The job's side: the scratch its caller stated (0: none), the memory it is granted, its kind's readings, and what keeps
/// any RAM tmp from being mounted for it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ask { pub stated_bytes: u64, pub grant_bytes: u64, pub learned: Learned, pub never: Option<&'static str>, pub run_s: u64 }

/// The node's side: the per-job size it declares (capabilities.tmp_tmpfs_mb), its RAM (0: unread), what its live jobs' RAM
/// tmps hold between them, and the memory left for this one (None: unread or unbounded).
#[derive(Debug, Clone, Copy, Default)]
pub struct Room { pub declared_mb: Option<u64>, pub ram_bytes: u64, pub held_mb: u64, pub free: Option<TmpRoom>, pub limit_bytes: Option<u64> }

/// Where one job's tmp lives: `ram_mb` 0 is its scratch on disk; `why` says what decided it. `hold_mb`: what of it the next
/// RAM tmps on the node leave for it, its kind's measured need, or for a kind nothing measured UNSEEN_HOLD_MB, or the scratch it stated when that is more.
/// `cache`: its project's folder in this node's memory (crate::cache_ram), beside the tmp.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobTmp { pub ram_mb: u64, pub hold_mb: u64, pub why: String, pub cache: Option<CacheRam>, pub pnpm: Option<&'static str> }

impl JobTmp {
    fn disk(why: String) -> Self { Self { why, ..Self::default() } }

    /// A test install used 2.24 GB and the suite peaked at 3.12 GB. Old samples counted
    /// neither when the packages were on disk. Reserve within the grant, never grow it.
    pub(crate) fn test_packages(&mut self, floor: u64, measured: bool) {
        self.pnpm = Some(if measured && self.ram_mb >= floor {
            self.hold_mb = self.hold_mb.max(floor);
            "ram"
        } else { "disk" });
    }

    /// Written as `attempt` of `job` is placed; the next placement writes its own over it.
    pub fn stamp(&self, job: &mut JobRecord, attempt: &str) {
        let mut doc = json!({ "attempt": attempt, "ram_mb": self.ram_mb, "hold_mb": self.hold_mb, "why": self.why, "cache": self.cache });
        if let Some(place) = self.pnpm { doc["pnpm"] = json!(place); }
        job.extra.insert(STAMP.to_owned(), doc);
    }

    /// The stamp `attempt` of `job` was placed with; None for one an fabd without these stamps placed.
    pub fn of(job: &JobRecord, attempt: Option<&str>) -> Option<Self> {
        let doc = job.extra.get(STAMP)?;
        attempt.filter(|a| doc.get("attempt").and_then(Value::as_str) == Some(a))?;
        let ram_mb = doc.get("ram_mb")?.as_u64()?;
        Some(Self { ram_mb, hold_mb: doc.get("hold_mb").and_then(Value::as_u64).unwrap_or(ram_mb), why: doc.get("why").and_then(Value::as_str).unwrap_or_default().to_owned(),
            pnpm: ["ram", "disk"].into_iter().find(|&p| doc.get("pnpm").and_then(Value::as_str) == Some(p)),
            cache: doc.get("cache").and_then(|c| CacheRam::deserialize(c).ok()) })
    }
}

/// Record that `attempt` of `job` filled its RAM tmp: from here every attempt of it gets its tmp on disk (`filled`).
pub fn mark_filled(job: &mut JobRecord, attempt: &str, tmp: TmpUse) {
    job.extra.insert(FILLED.to_owned(), json!({ "attempt": attempt, "tmp": tmp }));
}

/// The attempt of this job that filled its RAM tmp, and what it held.
pub fn filled(extra: &BTreeMap<String, Value>) -> Option<(&str, TmpUse)> {
    let doc = extra.get(FILLED)?;
    Some((doc.get("attempt")?.as_str()?, TmpUse::deserialize(doc.get("tmp")?).ok()?))
}

/// What the next tmps leave for one whose kind was never measured and that stated no scratch.
const UNSEEN_HOLD_MB: u64 = 2_048;

/// The job's tmp on this node: RAM of its memory grant's size (never under its known need or `min_mb`, never over `max_mb`;
/// the node's declared size where it declares one), less when the node has only less to give, and disk when what is left
/// does not hold the need.
pub fn choose(rules: &Rules, ask: &Ask, room: &Room) -> JobTmp {
    if let Some(why) = ask.never { return JobTmp::disk(why.to_owned()); }
    if rules.max_mb == 0 { return JobTmp::disk(format!("{MAX_GB} is 0")); }
    if rules.node_pct == 0 { return JobTmp::disk(format!("{NODE_PCT} is 0")); }
    if room.declared_mb == Some(0) { return JobTmp::disk("the node declares no RAM tmp (capabilities.tmp_tmpfs_mb 0)".to_owned()); }
    if let Some(mb) = ask.learned.filled_mb { return JobTmp::disk(format!("its kind filled a RAM tmp of {mb} MB within {FULL_HOLD_S}")); }
    let (most, most_words) = match room.declared_mb {
        Some(mb) => (mb, "capabilities.tmp_tmpfs_mb"),
        None => (rules.max_mb, MAX_GB),
    };
    let raised = |p: u64| p.saturating_add(p / 100 * rules.headroom_pct);
    // An ask no RAM tmp holds gives way to what finished runs of the kind were measured to need, where that fits.
    let fits = if ask.run_s > LONG_WALL_S { most / 2 } else { most };
    let measured = ask.learned.measured_bytes.filter(|_| ask.stated_bytes.div_ceil(MIB) > most).map(raised).filter(|n| n.div_ceil(MIB) <= fits);
    let (most, most_words) = if room.declared_mb.is_none() && measured.is_none() && ask.stated_bytes.div_ceil(MIB) > most { (rules.most_mb(room.ram_bytes), "an eighth of the node's, or more by job.tmp_ram_max_gb") } else { (most, most_words) };
    let stated = if measured.is_some() { 0 } else { ask.stated_bytes };
    let seen = measured.or_else(|| ask.learned.peak_bytes.map(raised));
    let learned = seen.unwrap_or(0);
    let need_mb = stated.max(learned).div_ceil(MIB);
    let ram = |mb: u64, why: String| JobTmp { ram_mb: mb, hold_mb: seen.map_or(UNSEEN_HOLD_MB.max(stated.div_ceil(MIB)), |b| b.div_ceil(MIB).max(128)).min(mb), why, cache: None, pnpm: None };
    let need_words = if stated >= learned { "the scratch it asked" } else { "its kind's measured tmp with headroom" };
    if need_mb > most { return JobTmp::disk(format!("{need_mb} MB ({need_words}) is over the {most} MB a RAM tmp may be ({most_words})")); }
    // A need read in place of the ask gets the most, so a run larger than those measured has air.
    let want = match room.declared_mb { Some(mb) => mb, None if measured.is_some() => most, None => (ask.grant_bytes / MIB).max(rules.min_mb).max(need_mb).min(most) };
    // Sized for 4 GiB where there is room; taken with what nearly all hold where there is less.
    let least = need_mb.max(UNSEEN_HOLD_MB.min(rules.min_mb).min(want)).max(1);
    if room.ram_bytes == 0 {
        // Only a node that says itself what each job gets is taken at its word unread.
        return match room.declared_mb {
            Some(mb) => ram(mb, "the node's declared size".to_owned()),
            None => JobTmp::disk("the node's RAM is unread".to_owned()),
        };
    }
    let free_words = room.free.map_or_else(String::new, |r| format!("left of the {} MB it has available, past {} MB its running jobs and tmps may still take, this job's need and the floor", r.available / MIB, r.growing / MIB));
    let bounds = [
        (Some((room.ram_bytes / MIB * rules.node_pct / 100).saturating_sub(room.held_mb)), "left under job.tmp_ram_node_pct beside the RAM tmps of its live jobs"),
        (room.free.map(|r| r.bytes / MIB), free_words.as_str()),
        (room.limit_bytes.map(|b| b.saturating_sub(ask.grant_bytes) / MIB), "of the job's own memory limit past its grant"),
    ];
    let (left, left_words) = bounds.into_iter().filter_map(|(mb, w)| mb.map(|mb| (mb, w))).min_by_key(|b| b.0).unwrap_or((want, ""));
    if left < least { return JobTmp::disk(format!("the node has {left} MB {left_words}, under the {least} MB this job's tmp takes at least")); }
    if left < want { return ram(left, format!("the {left} MB {left_words}")); }
    ram(want, if room.declared_mb.is_some() { "the node's declared size" } else if measured.is_some() { "the most, its kind's finished runs measured under what it asked" } else { "sized from its memory grant" }.to_owned())
}

/// Why a job whose RAM tmp filled failed, for its reason.
pub fn full_reason(use_: &crate::node_runner::TmpReading, host: &str) -> String {
    format!("infra:ram_tmp_full: its RAM tmp on {host} (TMPDIR, {} MB) filled; its kind's next runs get their tmp on disk ({FULL_HOLD_S})", use_.size_bytes / MIB)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const RULES: Rules = Rules { max_mb: 16_384, node_pct: 25, min_mb: 4_096, headroom_pct: 25 };

    fn at(ask: Ask, room: Room) -> JobTmp { choose(&RULES, &ask, &room) }
    fn left(gib: u64) -> Option<TmpRoom> { Some(TmpRoom { bytes: gib * GIB, ..TmpRoom::default() }) }
    fn roomy() -> Room { Room { ram_bytes: 128 * GIB, free: left(100), ..Room::default() } }

    #[test]
    fn the_size_is_the_grants_between_the_least_and_the_most() {
        for (grant, mb) in [(0, 4_096), (GIB, 4_096), (8 * GIB, 8_192), (40 * GIB, 16_384)] {
            assert_eq!(at(Ask { grant_bytes: grant, ..Ask::default() }, roomy()).ram_mb, mb, "{grant}");
        }
        // A known need raises it, and past the most it is disk.
        let learned = |gib: u64| Ask { learned: Learned { peak_bytes: Some(gib * GIB), ..Learned::default() }, ..Ask::default() };
        assert_eq!(at(learned(8), roomy()).ram_mb, 10_240);
        // The next tmps leave a measured kind what it was measured to hold, and an unmeasured one what nearly all hold.
        let one = at(Ask { grant_bytes: 8 * GIB, ..learned(1) }, roomy());
        assert_eq!((one.ram_mb, one.hold_mb), (8_192, 1_280));
        assert_eq!(at(Ask::default(), roomy()).hold_mb, 2_048);
        assert_eq!(at(Ask { stated_bytes: 6 * GIB, ..Ask::default() }, roomy()).hold_mb, 6_144, "what it said it writes is kept for it");
        let big = at(learned(14), roomy());
        assert!(big.ram_mb == 0 && big.why.contains("measured tmp"), "{big:?}");
    }

    #[test]
    fn a_node_with_less_to_give_gives_less_and_under_the_need_none() {
        let ask = Ask { grant_bytes: 12 * GIB, ..Ask::default() };
        // 25 % of 128 GiB less 24 GiB held: 8 GiB left of the 12 wanted.
        assert_eq!(at(ask, Room { held_mb: 24 * 1024, ..roomy() }).ram_mb, 8_192);
        assert_eq!(at(ask, Room { held_mb: 31 * 1024, ..roomy() }).ram_mb, 0);
        // Free memory past the claims.
        assert_eq!(at(ask, Room { free: left(6), held_mb: 4_096, ..roomy() }).ram_mb, 6_144);
        assert_eq!([3, 1].map(|gib| at(ask, Room { free: left(gib), ..roomy() }).ram_mb), [3_072, 0], "no less than what nearly all tmps hold");
        // Its own limit holds the grant and the tmp.
        assert_eq!(at(ask, Room { limit_bytes: Some(13 * GIB), ..roomy() }).ram_mb, 0);
        assert_eq!(at(Ask { stated_bytes: 9 * GIB, ..ask }, Room { held_mb: 24 * 1024, ..roomy() }).ram_mb, 0, "a stated 9 GiB is never cut to 8");
    }

    #[test]
    fn a_declared_size_an_unread_node_and_a_filled_kind() {
        let declared = Room { declared_mb: Some(8_192), ..Room::default() };
        assert_eq!(at(Ask::default(), declared).ram_mb, 8_192);
        assert_eq!(at(Ask::default(), Room { declared_mb: Some(0), ..roomy() }).ram_mb, 0);
        assert_eq!(at(Ask::default(), Room::default()).ram_mb, 0, "RAM nobody read is given to no one");
        let filled = Ask { learned: Learned { filled_mb: Some(4_096), ..Learned::default() }, ..Ask::default() };
        assert!(at(filled, roomy()).why.contains(FULL_HOLD_S));
    }
}
