//! Paused work (gen3 fleetd/bones/pausedwork.py, duty 8's by ledger/rows.jsonl): the open rows a dry family holds, and the
//! claims whose work never left a sandbox. Gen3 has no verb of its own for it: its answers reach a lead as the lane-capacity
//! tick's [ACT] rows (fleetd/bones/lanecap.py:509-600) and through the Stop guard (fleetd/hooks/rungs/stop_clean.py:54-72).
//! Gen5 serves the same answers as the book `fleet q paused-work` (ledger/duty8.jsonl `invocation:q:fleet q paused-work`), the one
//! read every one of those consumers takes; the page itself is the tick's (duty 5) and its delivery chat's (duty 9).
//!
//! Each answer is gen3's: a seat whose family did not read is left out with its why, never guessed dry; a row whose claim
//! clock or lane tip did not read is UNKNOWN, never flagged. A seat's family is the seat register's and the lane-capacity
//! sample's (duty 2), a family's dry mode the capacity table's (duty 10); neither is read by duty 8 in gen5, so every
//! holder's family is unread and said so, and the idle seats a text offers are "none read".

use crate::owner::py;
use crate::record::{owner_of, s, status, Record, Row};
use crate::settings::Settings;
use crate::verbs::CLAIM_REF;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where the family of a seat and the dry mode of a family are read, which duty 8 does not read in gen5.
pub const FAMILY_UNREAD: &str = "seat families and family dry-mode status are not wired into this command in fleet 0.1 yet, so no holder is called dry and no idle seat is offered";

/// gen3 pausedwork REMOTE: the namespace a pushed lane tip lives under.
const REMOTE: &str = "refs/remotes/origin/";

/// One holding seat whose family is dry (gen3 dry_holders' value).
pub struct Holder {
    pub seat: String,
    pub family: String,
    pub mode: String,
    pub why: String,
    pub rows: Vec<String>,
    /// The holder's rows that stand down on a proven block whose clock has not come round (gen3 3e207e913c `holds`):
    /// left out of `rows`, said once in [`held_text`].
    pub holds: Vec<Hold>,
}

/// A row held out of paused work on a proven block (gen3 pausedwork `proven_hold`'s answer): its id, the block's why and
/// the instant its own clock next asks for it (None: the block has no clock and holds while it stands).
pub struct Hold {
    pub id: String,
    pub why: String,
    pub until: Option<f64>,
}

/// gen3 pausedwork.held_until (3e207e913c): the instant a row's own clock next asks for it, or None when it carries none:
/// `due` when set, else `touched + recheck_s` (the clock `fleet step --due/--recheck` keeps on the native record). A
/// legacy row's `touched` is a lease record, not an instant, so it answers None.
pub fn held_until(row: &Row) -> Option<f64> {
    let instant = |k: &str| row.get(k).filter(|v| v.is_number()).and_then(Value::as_f64);
    instant("due").or_else(|| Some(instant("touched")? + instant("recheck_s")?))
}

/// gen3 pausedwork.proven_hold (3e207e913c): (why, until) while an open row stands down on a PROVEN block and its own
/// clock has not come round, else None. The block is the one per-row reader's (`crate::actuator::row_block`, gen3
/// rowreason.row_block: a typed operation blocker with a why, the row's `BLOCKED (proven):` act, or a `BLOCKED:`
/// comment); a block it cannot prove (unknown), or one that did not read, holds nothing. Past `until` the row is paused
/// work again until its holder re-dates the block. THE CLASS: the paused-work [ACT] said "record a proven block with its
/// reason" and nothing read one, so rows whose act read `BLOCKED (proven): ... Recheck at the reset` were re-raised
/// hourly and offered to idle seats that declined them by hand (12-06, eight hl rows).
pub fn proven_hold(row: &Row, now: f64) -> Option<(String, Option<f64>)> {
    let (why, unknown) = crate::actuator::row_block(&Value::Object(row.clone())).ok()??;
    if unknown {
        return None;
    }
    let until = held_until(row);
    if until.is_some_and(|u| now >= u) {
        return None;
    }
    Some((why, until))
}

/// gen3 pausedwork.held_text (3e207e913c): the one [status] line naming a holder's rows left out on a proven block.
pub fn held_text(seat: &str, holds: &[Hold]) -> String {
    let named = holds
        .iter()
        .take(8)
        .map(|h| {
            let when = h.until.map_or_else(
                || "none set".to_owned(),
                |u| format!("{}Z", &fleetd_infra::time::epoch_ts_f64(u)[..16]),
            );
            format!("{}: {}, recheck {when}", h.id, h.why.chars().take(160).collect::<String>())
        })
        .collect::<Vec<_>>()
        .join("; ");
    let more = if holds.len() > 8 { format!(" (+{} more)", holds.len() - 8) } else { String::new() };
    format!(
        "[status] held: {named}{more}. These rows of {seat} stand down on a proven block, so the paused-work row and the walled-seat offer leave them out until their clock comes round; said once per row and clock."
    )
}

/// gen3 pausedwork.holder_of (e6cc6844f12b): who holds an open row — the `claimed:` mark's seat first, else its owner.
pub(crate) fn holder_of(row: &Row) -> String {
    if let Some(refs) = row.get("refs").and_then(Value::as_array) {
        for r in refs {
            let text = py(Some(r));
            if let Some(rest) = text.strip_prefix(CLAIM_REF) {
                let seat = rest.trim();
                if !seat.is_empty() {
                    return seat.to_owned();
                }
            }
        }
    }
    owner_of(row).to_owned()
}

/// A claimed row with no pushed lane tip past the bound (gen3 stalled_claims' item).
pub struct Stalled {
    pub id: String,
    pub seat: String,
    pub claimed_at: f64,
    pub why: String,
}

/// gen3 open_owned (e6cc6844f12b): every open row with its holder (`holder_of`: claimant first, else owner), oldest first.
pub fn open_owned(rec: &Record) -> Vec<(&Row, String)> {
    rec.items(false)
        .into_iter()
        .filter(|r| matches!(status(r), "open" | "in_progress"))
        .filter_map(|r| {
            let holder = holder_of(r);
            (!holder.is_empty()).then_some((r, holder))
        })
        .collect()
}

/// One owner read per id across the routed task union and native record (gen3 e6cc6844f12b `queue_pull.read_tasks` +
/// `pausedwork.open_owned`): a live native record replaces its union row, native-only rows are included, and each open
/// row is grouped under `holder_of` (claimant first, else owner), oldest first.
pub(crate) fn merged_open_owned(rec: &Record, union: Option<&crate::union::Rows>) -> Vec<(Row, String)> {
    let Some(u) = union else {
        return open_owned(rec)
            .into_iter()
            .map(|(r, h)| (r.clone(), h))
            .collect();
    };
    let mut merged: BTreeMap<String, Row> = BTreeMap::new();
    let native_map: std::collections::HashMap<&str, &Row> =
        rec.records().map(|r| (s(r, "id"), r)).collect();
    for (id, row) in crate::union::current(u, &native_map) {
        merged.insert(id, (*row).clone());
    }
    for row in rec.records() {
        let id = s(row, "id");
        if !merged.contains_key(id) {
            merged.insert(id.to_owned(), crate::union::task_row(row));
        }
    }
    let mut rows: Vec<Row> = merged
        .into_values()
        .filter(|r| matches!(s(r, "status"), "open" | "in_progress"))
        .collect();
    rows.sort_by(|a, b| {
        let (ca, cb) = (
            a.get("created").and_then(Value::as_f64).unwrap_or(0.0),
            b.get("created").and_then(Value::as_f64).unwrap_or(0.0),
        );
        ca.total_cmp(&cb).then_with(|| s(a, "id").cmp(s(b, "id")))
    });
    rows.into_iter()
        .filter_map(|r| {
            let holder = holder_of(&r);
            (!holder.is_empty()).then_some((r, holder))
        })
        .collect()
}

/// gen3 dry_holders: open rows whose holder's family is dry, grouped by seat, plus every seat whose family did not read.
/// With `now`, a row standing down on a proven block whose clock has not come round ([`proven_hold`]) is not paused
/// work: it goes to the holder's `holds` instead of `rows` (gen3 3e207e913c).
pub fn dry_holders(
    open: &[(&Row, String)],
    family_of: impl Fn(&str) -> Option<String>,
    dry_of: impl Fn(&str) -> (bool, String, String),
    now: Option<f64>,
) -> (BTreeMap<String, Holder>, Vec<String>) {
    let (mut held, mut unread) = (BTreeMap::<String, Holder>::new(), Vec::new());
    let (mut families, mut modes) = (BTreeMap::new(), BTreeMap::new());
    for (row, seat) in open {
        let key = seat.to_lowercase();
        if !held.contains_key(&key) {
            let family = families
                .entry(seat.clone())
                .or_insert_with(|| family_of(seat))
                .clone();
            let Some(family) = family.filter(|f| !f.is_empty()) else {
                unread.push(format!("{seat}: no family read"));
                continue;
            };
            let (dry, mode, why) = modes
                .entry(family.clone())
                .or_insert_with(|| dry_of(&family))
                .clone();
            if !dry {
                continue;
            }
            let holder = Holder { seat: seat.clone(), family, mode, why, rows: Vec::new(), holds: Vec::new() };
            held.insert(key.clone(), holder);
        }
        let Some(h) = held.get_mut(&key) else { continue };
        let id = s(row, "id").to_owned();
        match now.and_then(|n| proven_hold(row, n)) {
            Some((why, until)) => h.holds.push(Hold { id, why, until }),
            None => h.rows.push(id),
        }
    }
    (held, unread)
}

/// gen3 stalled_claims: (claimed rows with no pushed lane tip `after_s` past the claim; the whys of rows whose claim clock or
/// lane tip did not read). The claim clock is the record's (Record::claimed_at), else the row's own `at`.
pub fn stalled_claims(
    rec: &Record,
    open: &[(&Row, String)],
    now: f64,
    after_s: f64,
    tips: &Tips,
) -> (Vec<Stalled>, Vec<String>) {
    let (mut out, mut unread) = (Vec::new(), Vec::new());
    for (row, owner) in open {
        let id = s(row, "id");
        let refs = row.get("refs").and_then(Value::as_array);
        let Some(mark) = refs.and_then(|r| {
            r.iter()
                .map(|v| py(Some(v)))
                .find(|v| v.starts_with(CLAIM_REF))
        }) else {
            continue;
        };
        let seat = Some(mark[CLAIM_REF.len()..].to_owned())
            .filter(|x| !x.is_empty())
            .unwrap_or(owner.clone());
        let Some(at) = rec
            .claimed_at(id)
            .or_else(|| row.get("at").and_then(Value::as_f64))
        else {
            unread.push(format!("{id}: claim clock unread"));
            continue;
        };
        if now - at < after_s {
            continue;
        }
        match tips.tip_of(id) {
            (Some(_), _) => {}
            (None, Some(why)) => unread.push(format!("{id}: {why}")),
            (None, None) => out.push(Stalled {
                id: id.to_owned(),
                seat,
                claimed_at: at,
                why: format!(
                    "claimed {} min ago with no pushed lane tip",
                    ((now - at) / 60.0).floor() as i64
                ),
            }),
        }
    }
    (out, unread)
}

/// gen3 paused_text: the [ACT] line a dry holder's lead reads.
pub fn paused_text(
    h: &Holder,
    idle: &[(String, String, i64)],
    stalled: &[Stalled],
    repeat_min: u64,
) -> String {
    let seats = idle
        .iter()
        .take(8)
        .map(|(seat, _, lanes)| format!("{seat} {lanes} idle"))
        .collect::<Vec<_>>()
        .join("; ");
    let rows = h
        .rows
        .iter()
        .take(8)
        .map(|rid| match stalled.iter().find(|s| &s.id == rid) {
            Some(s) => format!("{rid} ({})", s.why),
            None => rid.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[ACT] paused work: {} holds {} open row{} in a dry family ({} {}: {}). Rows: {rows}. Idle seats of a family that can take them: {}. Move the row to one of them, or record a proven block with its reason. Re-raised every {repeat_min} min while unmoved.",
        h.seat,
        h.rows.len(),
        if h.rows.len() != 1 { "s" } else { "" },
        h.family,
        h.mode,
        if h.why.is_empty() { "no room to take work" } else { &h.why },
        if seats.is_empty() { "none read" } else { &seats }
    )
}

/// gen3 paused_claim_text: the [ACT] line for a seat's claims whose work never left its sandbox.
pub fn paused_claim_text(
    seat: &str,
    stalled: &[&Stalled],
    idle: &[(String, String, i64)],
) -> String {
    let seats = idle
        .iter()
        .take(8)
        .map(|(s, _, lanes)| format!("{s} {lanes} idle"))
        .collect::<Vec<_>>()
        .join("; ");
    let rows = stalled
        .iter()
        .take(8)
        .map(|s| format!("{} ({})", s.id, s.why))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "[ACT] unpushed claim: {seat} holds {} claimed row{} with no pushed lane tip, so the work is stuck in one sandbox and cannot be handed off: {rows}. Push the lane branch (lane/<row>) so another seat can pick it up; idle seats that could take it: {}.",
        stalled.len(),
        if stalled.len() != 1 { "s" } else { "" },
        if seats.is_empty() { "none read" } else { &seats }
    )
}

/// gen3 lane_tip_reader over the registered projects' checkouts: each checkout's {task: pushed lane tip}, read from its
/// own files (config, refs, packed-refs), no process.
pub struct Tips {
    roots: Vec<PathBuf>,
    indexes: Vec<BTreeMap<String, String>>,
    commons_read: bool,
}

impl Tips {
    /// The registered projects' checkout paths (gen3 bones/live.py _project_roots: `<global>/registry.json` projects whose path
    /// is a directory; a registry that will not read is no checkout, never a guess), each checkout indexed once.
    pub fn of_registry(root: &Path) -> Tips {
        let roots = std::fs::read(root.join("registry.json"))
            .ok()
            .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|doc| doc.get("projects").and_then(Value::as_object).cloned())
            .map(|projects| {
                projects
                    .values()
                    .filter_map(|p| p.get("path").and_then(Value::as_str))
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        Tips::of_roots(roots)
    }

    pub fn of_roots(roots: Vec<PathBuf>) -> Tips {
        let mut commons: Vec<PathBuf> = Vec::new();
        for root in &roots {
            if let Some(common) = common_of_checkout(root) {
                if !commons.contains(&common) {
                    commons.push(common);
                }
            }
        }
        Tips {
            commons_read: !commons.is_empty(),
            indexes: commons.iter().map(|c| tip_index(c)).collect(),
            roots,
        }
    }

    /// (the pushed lane tip of the row's lane, or None; why when no checkout read).
    pub fn tip_of(&self, rid: &str) -> (Option<String>, Option<String>) {
        if let Some(tip) = self.indexes.iter().find_map(|i| i.get(rid)) {
            return (Some(tip.clone()), None);
        }
        if !self.commons_read {
            let whys: Vec<String> = self
                .roots
                .iter()
                .filter(|r| common_of_checkout(r).is_none())
                .map(|r| format!("{}: no git checkout", r.display()))
                .collect();
            let whys = if whys.is_empty() {
                "no project path".to_owned()
            } else {
                whys.join("; ")
            };
            return (None, Some(format!("no checkout read ({whys})")));
        }
        (None, None)
    }
}

fn is_safe_rel_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', '\0'])
        && Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn read_bounded_no_follow(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    // fail-open-allow: best-effort git metadata probe (.git/commondir/packed-refs/loose ref/config); absent or unreadable file returns None for fallback
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = Vec::new();
    file.take(cap).read_to_end(&mut out).ok()?;
    Some(out)
}

/// gen3 laneledger.common_of_checkout: the common git dir at or above `path` (a linked worktree's or a main checkout's).
fn common_of_checkout(path: &Path) -> Option<PathBuf> {
    let mut here = path.to_path_buf();
    for _ in 0..8 {
        let dot = here.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot) {
            if meta.is_file() {
                let bytes = read_bounded_no_follow(&dot, 4096)?;
                let text = String::from_utf8(bytes).ok()?;
                let got = text.trim().strip_prefix("gitdir:")?.trim().to_owned();
                let gitdir = if got.starts_with('/') {
                    PathBuf::from(got)
                } else {
                    here.join(got)
                };
                let common_bytes = read_bounded_no_follow(&gitdir.join("commondir"), 4096).unwrap_or_default();
                let common = String::from_utf8_lossy(&common_bytes);
                let common = common.trim();
                return Some(if common.is_empty() {
                    gitdir
                } else if common.starts_with('/') {
                    PathBuf::from(common)
                } else {
                    gitdir.join(common)
                });
            }
            if meta.is_dir() {
                return Some(dot);
            }
        }
        here = here.parent()?.to_path_buf();
    }
    None
}

/// gen3 laneledger.packed_refs: {ref: sha}, the first line naming a ref winning.
fn packed_refs(common: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let bytes = read_bounded_no_follow(&common.join("packed-refs"), 16 << 20).unwrap_or_default();
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Some((sha, name)) = line.split_once(' ') {
            if sha_like(sha) {
                out.entry(name.trim().to_owned())
                    .or_insert_with(|| sha.to_owned());
            }
        }
    }
    out
}

fn sha_like(s: &str) -> bool {
    (40..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// gen3 laneledger.ref_sha: a ref's sha from its loose file, else packed-refs.
fn ref_sha(common: &Path, packed: &BTreeMap<String, String>, name: &str) -> Option<String> {
    let loose = is_safe_rel_ref(name)
        .then(|| read_bounded_no_follow(&common.join(name), 128))
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned());
    match loose {
        Some(sha) if sha_like(&sha) => Some(sha),
        _ => packed.get(name).cloned(),
    }
}

/// gen3 _tip_index: {task id: pushed lane tip} for one checkout. A row's lanes are the checkout's `branch.lane/<name>.fabTask`
/// (or helmTask) bindings, else the local lane branches whose name cites the row (tasktrunk.literal_task); the first with a
/// pushed tip (`refs/remotes/origin/lane/<name>`) wins.
fn tip_index(common: &Path) -> BTreeMap<String, String> {
    let packed = packed_refs(common);
    let mut bound: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (lane, task) in lane_bindings(common) {
        bound.entry(task).or_default().push(lane);
    }
    // gen3 branch_refs_ro names each local lane branch `lane/<name>` and the index then asks for `origin/lane/` + that name:
    // a literal-name lane's pushed tip is looked for at `refs/remotes/origin/lane/lane/<name>`, as gen3 does.
    let mut literal: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut branches: Vec<String> = std::fs::read_dir(common.join("refs/heads/lane"))
        .map(|d| {
            d.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    branches.retain(|n| ref_sha(common, &packed, &format!("refs/heads/lane/{n}")).is_some());
    for name in packed
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/lane/"))
    {
        if !branches.iter().any(|b| b == name) {
            branches.push(name.to_owned());
        }
    }
    for name in branches {
        let branch = format!("lane/{name}");
        if let Some(task) = literal_task(&format!("lane/{branch}")) {
            literal.entry(task).or_default().push(branch);
        }
    }
    let mut out = BTreeMap::new();
    let tasks: std::collections::BTreeSet<&String> = bound.keys().chain(literal.keys()).collect();
    for task in tasks {
        let names = bound
            .get(task)
            .or_else(|| literal.get(task))
            .cloned()
            .unwrap_or_default();
        if let Some(sha) = names
            .iter()
            .find_map(|n| ref_sha(common, &packed, &format!("{REMOTE}lane/{n}")))
        {
            out.insert(task.clone(), sha);
        }
    }
    out
}

/// gen3 _lane_bindings: {lane name: task id} from the checkout's own config, each `[branch "lane/<name>"]` section's
/// `fabTask` (or `helmTask`) value, the first one kept.
pub(crate) fn lane_bindings(common: &Path) -> Vec<(String, String)> {
    let text = read_bounded_no_follow(&common.join("config"), 1 << 20).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let (mut out, mut lane): (Vec<(String, String)>, Option<String>) = (Vec::new(), None);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(head) = line.strip_prefix('[') {
            let head = head.trim_end_matches(']').trim();
            lane = head
                .strip_prefix("branch")
                .filter(|r| r.starts_with(char::is_whitespace))
                .map(str::trim)
                .and_then(|r| r.strip_prefix('"')?.strip_suffix('"'))
                .and_then(|r| {
                    let lower = r.to_ascii_lowercase();
                    lower.starts_with("lane/").then(|| r[5..].to_owned())
                })
                .filter(|n| !n.is_empty());
            continue;
        }
        let (Some(name), Some((key, value))) = (&lane, line.split_once('=')) else {
            continue;
        };
        if matches!(
            key.trim().to_ascii_lowercase().as_str(),
            "fabtask" | "helmtask"
        ) && !out.iter().any(|(l, _)| l == name)
        {
            out.push((name.clone(), value.trim().to_owned()));
        }
    }
    out
}

/// gen3 tasktrunk.literal_task: the one task a lane's name cites, as `task/N` or by LEADING (its last segment) with its only
/// 5-6 digit number; two different cited tasks cite none.
fn literal_task(lane: &str) -> Option<String> {
    let mut cited: Vec<String> = Vec::new();
    for (i, _) in lane.match_indices("task/") {
        let digits: String = lane[i + 5..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n) = digits.parse::<u64>() {
            let t = format!("task/{n}");
            if !cited.contains(&t) {
                cited.push(t);
            }
        }
    }
    let last = lane.rsplit('/').next().unwrap_or(lane);
    let lead: String = last.chars().take_while(char::is_ascii_digit).collect();
    let after = last[lead.len()..].chars().next();
    let numbers = digit_runs(last)
        .into_iter()
        .filter(|r| (5..=6).contains(&r.len()))
        .collect::<std::collections::BTreeSet<_>>();
    if (5..=6).contains(&lead.len()) && matches!(after, None | Some('-')) && numbers.len() == 1 {
        let t = format!("task/{}", lead.parse::<u64>().ok()?);
        if !cited.contains(&t) {
            cited.push(t);
        }
    }
    (cited.len() == 1).then(|| cited.remove(0))
}

fn digit_runs(s: &str) -> Vec<&str> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|r| !r.is_empty())
        .collect()
}

/// `fleet q paused-work`: the dry holders' and the unpushed claims' [ACT] lines as the lane-capacity tick would page them,
/// then every UNKNOWN with its why.
pub fn book(rec: &Record, st: &Settings, root: &Path, now: f64) -> Vec<String> {
    book_with_union(rec, None, st, root, now)
}

/// `book` over the merged union + native view (gen3 e6cc6844f12b one owner read per id).
pub(crate) fn book_with_union(
    rec: &Record,
    union: Option<&crate::union::Rows>,
    st: &Settings,
    root: &Path,
    now: f64,
) -> Vec<String> {
    let owned = merged_open_owned(rec, union);
    let open: Vec<(&Row, String)> = owned.iter().map(|(r, h)| (r, h.clone())).collect();
    let (holders, family_unread) =
        dry_holders(&open, |_| None, |_| (false, String::new(), String::new()), Some(now));
    let tips = Tips::of_registry(root);
    let (stalled, tip_unread) =
        stalled_claims(rec, &open, now, st.lanecap_claim_tip_after_s as f64, &tips);
    let mut by_seat: BTreeMap<String, Vec<&Stalled>> = BTreeMap::new();
    for item in &stalled {
        by_seat
            .entry(item.seat.to_lowercase())
            .or_default()
            .push(item);
    }
    let mut out = vec![format!(
        "paused work: {} dry holder(s), {} unpushed claim(s) on {} seat(s) past bones.lanecap.claim_tip_after_s {}s, {} UNKNOWN",
        holders.len(),
        stalled.len(),
        by_seat.len(),
        st.lanecap_claim_tip_after_s,
        family_unread.len() + tip_unread.len()
    )];
    for h in holders.values() {
        if !h.holds.is_empty() {
            out.push(format!("  {}", held_text(&h.seat, &h.holds)));
        }
        if h.rows.is_empty() {
            continue; // every row it holds stands down on a proven block: nothing to move
        }
        out.push(format!(
            "  {}",
            paused_text(h, &[], &stalled, st.lanecap_alert_repeat_s / 60)
        ));
    }
    for items in by_seat.values() {
        out.push(format!(
            "  {}",
            paused_claim_text(&items[0].seat, items, &[])
        ));
    }
    if !family_unread.is_empty() {
        out.push(format!("  dry holders UNKNOWN: {FAMILY_UNREAD}"));
        out.extend(family_unread.iter().map(|w| format!("    {w}")));
    }
    out.extend(tip_unread.iter().map(|w| format!("  UNKNOWN {w}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_name_cites_one_task_or_none() {
        assert_eq!(
            literal_task("lane/lane/12023-preview-retire").as_deref(),
            Some("task/12023")
        );
        assert_eq!(
            literal_task("lane/lane/12023").as_deref(),
            Some("task/12023")
        );
        assert_eq!(literal_task("lane/lane/12023-and-12024"), None);
        assert_eq!(literal_task("lane/lane/2026-11-13-fix"), None);
        assert_eq!(
            literal_task("lane/lane/fix-task/77").as_deref(),
            Some("task/77")
        );
    }

    #[test]
    fn live_native_record_owner_wins_in_paused_work_sweep() {
        let dir = std::env::temp_dir().join(format!("g5-paused-native-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&serde_json::json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        // Union still has stale walled-seat owner for hl/25.
        let union_row = serde_json::json!({
            "id": "hl/25", "status": "open", "title": "moved task",
            "owner": "walled-seat", "created": 1.0
        });
        std::fs::write(global.join("tasks.jsonl"), format!("{union_row}\n")).unwrap();
        // Native clock record has live hl/25 moved to claude-seat.
        let native_row = serde_json::json!({
            "id": "hl/25", "kind": "task", "state": "open", "title": "moved task",
            "owner": "claude-seat", "next": "finish", "due": 1_800_000_000.0,
            "created": 1.0, "rev": 2, "ev": "handoff", "by": "walled-seat", "at": 200.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{native_row}\n")).unwrap();

        let st = Settings::load(&dir).unwrap();
        let rec = Record::open(&dir, st.clone()).unwrap();
        let paths = crate::union::Paths::of(&st).unwrap();
        let mut reader = crate::union::Union::default();
        let union_rows = reader.read(&paths, st.ledger).unwrap();
        let owned = merged_open_owned(&rec, Some(&union_rows));
        let open: Vec<(&Row, String)> = owned.iter().map(|(r, h)| (r, h.clone())).collect();
        let (dry, _) = dry_holders(
            &open,
            |seat| Some(if seat == "walled-seat" { "codex" } else { "claude" }.into()),
            |fam| (fam == "codex", if fam == "codex" { "WALLED" } else { "OK" }.into(), String::new()),
            None,
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].1, "claude-seat", "live native record owner must win over stale union owner");
        assert!(!dry.contains_key("walled-seat"), "walled union owner must NOT be paged once live native record moved");
    }

    #[test]
    fn claimed_row_is_claimants_not_owners_paused_work() {
        let dir = std::env::temp_dir().join(format!("g5-paused-claimant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "id": "demo/101", "kind": "task", "state": "open", "title": "claimed row",
            "owner": "walled-seat", "refs": ["claimed:claude-seat"],
            "next": "do it", "due": 1_800_000_000.0, "created": 1.0, "rev": 1, "ev": "add", "by": "walled-seat", "at": 100.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let st = Settings::load(&dir).unwrap();
        let rec = Record::open(&dir, st).unwrap();
        let open = open_owned(&rec);
        let (dry, _) = dry_holders(
            &open,
            |seat| Some(if seat == "walled-seat" { "codex" } else { "claude" }.into()),
            |fam| (fam == "codex", if fam == "codex" { "WALLED" } else { "OK" }.into(), String::new()),
            None,
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].1, "claude-seat", "claimed row must group under claimant, not walled owner");
        assert!(!dry.contains_key("walled-seat"), "walled owner must not be paged for a row another seat claimed");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn paused_ref_sha_rejects_path_traversal() {
        let pid = std::process::id();
        let outer = std::env::temp_dir().join(format!("g5-paused-w2-trav-{pid}"));
        let _ = std::fs::remove_dir_all(&outer);
        let common = outer.join("repo/.git");
        std::fs::create_dir_all(common.join("refs/remotes/origin/lane")).unwrap();
        std::fs::write(outer.join("secret"), format!("{}\n", "a".repeat(40))).unwrap();
        let got = ref_sha(&common, &BTreeMap::new(), "refs/remotes/origin/lane/../../../../../../secret");
        let _ = std::fs::remove_dir_all(&outer);
        assert_eq!(got, None, "ref_sha must reject .. traversal outside common dir");
    }

    #[test]
    fn paused_lane_bindings_rejects_fifo_without_hanging() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-paused-w2-fifo-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("config");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let dir_bg = dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(lane_bindings(&dir_bg));
        });
        let got = rx.recv_timeout(Duration::from_secs(1));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        let rows = got.expect("lane_bindings must not hang on a FIFO config");
        assert!(rows.is_empty());
    }
}
