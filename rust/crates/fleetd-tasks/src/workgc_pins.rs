//! One repository so held 44,979 of them in 60,000 refs, and git reads every ref on each fetch and push. This pass
//! takes a pin whose commit is still named by the trunk or by another pin.
//!
//! WHAT MUST HOLD FOR EACH. The commit is an ancestor of the trunk's tip, or of (or the same as) the commit of a pin that
//! stays. One `git rev-list` over every pin proves it; the deletion is one transaction that also verifies the trunk and
//! each pin it relies on at the commit they were read at, under git's own locks, so a holder that moved or went in between
//! fails the whole of it and nothing goes. A branch or a remote's branch is no holder: those go by themselves. Trees,
//! blobs, symbolic refs and every ref outside the namespace (`refs/rescue/trash` above all) are not looked at. The list of
//! what goes, commit and name, is on disk before the first ref does, each pass under a name of its own.
//!
//! IT ONLY SAYS UNTIL A HOST SAYS FROM WHEN. `work.gc_pins_since` (an ISO time) is the switch: empty, or a time still to
//! come, and an applying pass names its count as a dry run does and takes nothing.

use super::{is_oid, storage_problem, GcGit};
use crate::settings::Settings;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// Most pins one pass takes: one transaction, half a second of git's ref locks for these many in a store of 45,000.
const PER_PASS: usize = 5_000;

#[derive(Default)]
pub(super) struct Pins {
    pub lines: Vec<String>,
    pub retired: usize,
    pub failed: Option<String>,
}

/// A pin that may go, `(ref, commit)`, and the pin that holds its commit; None when the trunk does.
type Going = ((String, String), Option<(String, String)>);

pub(super) fn retire(state_root: &Path, root: &Path, common: Option<&Path>, trunk: Option<&str>, settings: &Settings, gc: &GcGit, apply: bool) -> Pins {
    let mut out = Pins::default();
    let (Some(common), Some(trunk)) = (common, trunk.and_then(crate::vcs::trunk_ref_full)) else { return out };
    let from = settings.gc_pins_since.as_str();
    let since = crate::clock::parse_stamp(from);
    if since.is_none() && !from.is_empty() {
        let why = format!("work.gc_pins_since wants an ISO time, not {from:?}");
        out.lines.push(format!("fab work gc: the pins stay: {why}"));
        out.failed = Some(why);
        return out;
    }
    let open = since.is_some_and(|at| at <= crate::clock::now());
    let done = plan(root, common, &trunk, settings, gc).and_then(|(tip, all, going)| {
        if going.is_empty() { return Ok(None); }
        let now = going.len().min(PER_PASS);
        let said = format!("{} of {all} pinned commit(s) are held by {trunk} or by another pin", going.len());
        if !apply || !open {
            let shut = match from { _ if open => String::new(), "" => ", once work.gc_pins_since is set".into(), at => format!(", from {at} on") };
            return Ok(Some((format!("{said}: {now} pin(s) would go{shut}"), 0)));
        }
        let list = take(state_root, root, common, (&trunk, &tip), settings, gc, &going[..now])?;
        Ok(Some((format!("{said}: {now} pin(s) went, listed in {}", list.display()), now)))
    });
    match done {
        Ok(None) => {}
        Ok(Some((line, n))) => { out.lines.push(format!("fab work gc: {line}")); out.retired = n; }
        Err(why) => { out.lines.push(format!("fab work gc: the pins stay: {why}")); out.failed = Some(why); }
    }
    out
}

/// The trunk's tip, how many commits are pinned, and the pins that may go: the trunk's first, then the other pins'.
fn plan(root: &Path, common: &Path, trunk: &str, settings: &Settings, gc: &GcGit) -> Result<(String, usize, Vec<Going>), String> {
    let space = settings.retire.rescue_namespace.trim_end_matches('/');
    if !space.starts_with("refs/rescue/") { return Err("work.gc_rescue_namespace must remain below refs/rescue/".into()); }
    let read = |args: &[&str], stdin: Option<&[u8]>, what: &str| {
        let ran = gc.call(root, args, stdin);
        if ran.ok() && ran.err.is_empty() { Ok(ran.out) } else { Err(format!("{what} did not read ({})", ran.err)) }
    };
    if !any_pin(common, space) { return Ok((String::new(), 0, Vec::new())); }
    let pins: BTreeMap<String, String> = read(&["for-each-ref", "--format=%(objecttype) %(objectname) %(refname) %(symref)", &format!("{space}/")], None, "the pins")?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            // Only the shape retire writes: <namespace>/<room>/<the commit's own id>.
            (f.len() == 4 && f[0] == "commit" && f[3].is_empty() && is_oid(f[1]) && f[2].rsplit('/').next() == Some(f[1]))
                .then(|| (f[2].to_owned(), f[1].to_owned()))
        })
        .collect();
    if pins.is_empty() { return Ok((String::new(), 0, Vec::new())); }
    if let Some(problem) = storage_problem(root, Some(common), gc) { return Err(problem); }
    let tip = read(&["rev-parse", "--verify", &format!("{trunk}^{{commit}}")], None, "the trunk")?.trim().to_owned();
    if !is_oid(&tip) { return Err("the trunk did not read".into()); }
    let asked: BTreeSet<&str> = pins.values().map(String::as_str).collect();
    let stdin = asked.iter().fold(String::new(), |s, o| s + o + "\n");
    // Children before parents, so by a commit's own line every pinned child has named what holds it.
    let walk = read(&["rev-list", "--topo-order", "--parents", "--stdin", "--not", &tip], Some(stdin.as_bytes()), "the pinned commits")?;
    let mut under: HashMap<&str, &str> = HashMap::new();
    let mut off: BTreeSet<&str> = BTreeSet::new();
    for line in walk.lines() {
        let mut ids = line.split(' ');
        let Some(commit) = ids.next() else { continue };
        off.insert(commit);
        // Every commit listed is reached from a pinned one, and one no listed commit names as its parent is pinned itself.
        let holder = under.get(commit).copied().unwrap_or(commit);
        for parent in ids { under.entry(parent).or_insert(holder); }
    }
    let mut stays: HashMap<&str, &str> = HashMap::new();
    for (name, oid) in &pins {
        if off.contains(oid.as_str()) && !under.contains_key(oid.as_str()) { stays.entry(oid).or_insert(name); }
    }
    let (mut landed, mut covered) = (Vec::new(), Vec::new());
    for (name, oid) in &pins {
        let pin = (name.clone(), oid.clone());
        if !off.contains(oid.as_str()) { landed.push((pin, None)); continue; }
        let holder = under.get(oid.as_str()).copied().unwrap_or(oid);
        let by = *stays.get(holder).ok_or_else(|| format!("{name} has no holder; git's answer does not add up"))?;
        if by != name { covered.push((pin, Some((by.to_owned(), holder.to_owned())))); }
    }
    landed.append(&mut covered);
    Ok((tip, pins.len(), landed))
}

/// Whether the store holds a ref in the namespace, from its own files: a repository with none starts no git for it. Only a
/// file that is not there says none; one that does not read says yes, and git is asked.
fn any_pin(common: &Path, space: &str) -> bool {
    let absent = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let loose = match std::fs::read_dir(common.join(space)) {
        Ok(mut names) => names.next().is_some(),
        Err(e) => !absent(&e),
    };
    // fail-open-allow: only an absent file answers no; one that does not read answers yes, and git reads the refs itself
    loose || match std::fs::read(common.join("packed-refs")) {
        Ok(packed) => String::from_utf8_lossy(&packed).contains(&format!(" {space}/")),
        Err(e) => !absent(&e),
    }
}

/// The deletion: the list on disk, then one transaction. Answers where the list is.
fn take(state_root: &Path, root: &Path, common: &Path, trunk: (&str, &str), settings: &Settings, gc: &GcGit, going: &[Going]) -> Result<std::path::PathBuf, String> {
    let holders: BTreeSet<(&str, &str)> = going.iter().filter_map(|(_, by)| by.as_ref()).map(|(n, o)| (n.as_str(), o.as_str())).chain([trunk]).collect();
    let mut tx = String::from("start\n");
    for (name, oid) in holders { tx.push_str(&format!("option no-deref\nverify {name} {oid}\n")); }
    let mut list = format!("# pins taken from {}; one comes back with: git update-ref REF COMMIT\n", common.display());
    for ((name, oid), by) in going {
        tx.push_str(&format!("option no-deref\ndelete {name} {oid}\n"));
        list.push_str(&format!("{oid} {name} held by {}\n", by.as_ref().map_or(trunk.1, |(n, _)| n)));
    }
    tx.push_str("prepare\ncommit\n");
    let at = crate::retire::intent_dir(&crate::retire::Cx::new(settings, state_root), common)
        .join(format!("pins-gone-{}-{}.txt", crate::clock::iso(crate::clock::now()), &fleetd_infra::crypto::sha256_hex(tx.as_bytes())[..12]));
    let unlisted = |e: &dyn std::fmt::Display| format!("the list of what goes could not be written ({e})");
    std::fs::create_dir_all(at.parent().unwrap_or(state_root)).map_err(|e| unlisted(&e))?;
    // The name is this pass's alone, or nothing goes: an earlier list is the only way back for its pins.
    // fail-open-allow: no read; a name that is taken or cannot be made is the refusal below, and no pin goes
    std::fs::OpenOptions::new().write(true).create_new(true).open(&at).map_err(|e| unlisted(&e))?;
    fleetd_infra::fs::replace_atomic(&at, list.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| unlisted(&e))?;
    let ran = gc.call(root, &["update-ref", "--stdin"], Some(tx.as_bytes()));
    if ran.ok() { return Ok(at); }
    let _ = std::fs::remove_file(&at);
    Err(format!("the deletion did not commit, so nothing went ({})", ran.err))
}
