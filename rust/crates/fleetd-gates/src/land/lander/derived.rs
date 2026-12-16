//! A conflict in a file the DESTINATION declares append-only is joined, not handed back to a seat (gen3 land/derivedmerge.py,
//! c2ec3b06262b and fe2c4d8964d7, itself gen5 scripts/land's append_merge and merge_jsonl; 732d3d932f60's project read).
//!
//! The destination's `.gitattributes` declares the files, read at the destination's commit (`git check-attr --source`),
//! never the lane's, so a lane cannot declare its own conflict away:
//!   * `land-append`: both sides hold the base's exact bytes as a prefix and end in a newline (pure appends of whole lines):
//!     base + main's suffix + the lane's suffix. An edit or a delete on either side stays a conflict.
//!   * `merge=jsonl-keyed jsonl-key=FIELD`: one JSON row a line, each named by its FIELD (a non-empty string, once a side).
//!     A row changed on one side takes that side's bytes, one deleted on one side and untouched on the other stays
//!     deleted, base order is kept, then main's new rows, then the lane's. A key changed differently on both sides is a
//!     conflict naming the file and the key.
//!
//! FAIL CLOSED, SCOPED TO THE DESTINATION: the join runs only for a repository whose registered projects set
//! `land.append_join` true (`<fab home>/<project>/settings.json`, PROJECT scope; a host value never opts a repository in).
//! Every conflicted path must be declared and resolve; one undeclared path, a missing side or a clash leaves the merge a
//! conflict. Nothing here touches a worktree, index or ref: the resolved tree is built in a scratch index, and the caller
//! writes `files` into its own merge.
//!
//! Also carries gen3 ac626bbea937's `land.main_first` (trunk-first merge commits) and `land.regen_cmd` (regeneration of
//! `.gitattributes`-marked `land-regen` files inside the merge using pinned `land.gate_tools_sha` tools, with exit 17
//! refusing the land).

use super::super::door::merge::{MergeOutcome, MergePolicy, MergeRule, Sides};
use super::super::git::{self, is_oid};
use super::{realpath, Lander};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// gen3 derivedmerge.py KEY: the per-project switch.
pub const KEY: &str = "land.append_join";
/// gen3 lander.py MAIN_FIRST_KEY: per-project trunk-first merge shape.
pub const MAIN_FIRST_KEY: &str = "land.main_first";
/// gen3 derivedmerge.py KEY_REGEN / KEY_REGEN_INPUT / REGEN_REFUSED.
pub const REGEN_KEY: &str = "land.regen_cmd";
pub const REGEN_INPUT_KEY: &str = "land.regen_input";
pub const REGEN_REFUSED: i32 = 17;
/// gen3 derivedmerge.py APPEND_ATTR, MERGE_ATTR, KEYED_DRIVER, KEY_ATTR, REGEN_ATTR, PIN_ATTR.
const APPEND_ATTR: &str = "land-append";
const MERGE_ATTR: &str = "merge";
const KEYED_DRIVER: &str = "jsonl-keyed";
const KEY_ATTR: &str = "jsonl-key";
const REGEN_ATTR: &str = "land-regen";
const PIN_ATTR: &str = "land-regen-pin";

/// Per-project regeneration policy (gen3 derivedmerge.py `regen_policy`).
#[derive(Clone, Debug)]
pub struct RegenPolicy {
    pub command: String,
    pub input: Option<String>,
    pub tools: Vec<String>,
    pub tools_sha: String,
    pub budget_s: u64,
    pub project: String,
}

/// Outcome of one regeneration job run (gen3 derivedmerge.py `_fab_regen`).
#[derive(Clone, Debug)]
pub struct RegenRun {
    pub rc: Option<i32>,
    pub job: Option<String>,
    pub files: Option<BTreeMap<String, Vec<u8>>>,
    pub detail: String,
}

/// Injectable regeneration job runner (default runs `fab test --cancel-on-exit --cores 1:4 ...`).
pub type RegenRunner = Arc<dyn Fn(&Path, &str, &RegenPolicy, &[String]) -> RegenRun + Send + Sync>;

pub(super) enum RegenOutcome {
    Ok(Option<String>),
    Refuse(String),
    Unknown(String),
}

/// gen3 derivedmerge.py's states: only Ok authorizes anything.
#[derive(Debug)]
pub enum Joined {
    /// The resolved merge tree, the detail said on compose, and each joined file's bytes (None: the merge was clean).
    Ok { detail: String, tree: String, files: Option<Vec<(String, Vec<u8>)>> },
    /// A declared file both sides changed in a way the rule does not join, named.
    Refuse(String),
    /// A read this could not complete.
    Unknown(String),
    /// A conflicted path the destination does not declare: the caller refuses in its own words, with this said beside.
    NotMine(String),
    /// Not opted in: the caller refuses in its own words, as before.
    Off,
}

/// A clash the rule does not join (gen3 derivedmerge.Conflict).
struct Conflict(String);

struct DoorResolved {
    data: Vec<u8>,
}

fn ends_whole(data: &[u8]) -> bool {
    data.is_empty() || data.ends_with(b"\n")
}

/// gen3 append_join: base + main's suffix + the lane's suffix, when both sides only appended whole lines to `base`.
fn append_join(base: &[u8], main: &[u8], lane: &[u8]) -> Result<Vec<u8>, Conflict> {
    if !(ends_whole(base) && ends_whole(main) && ends_whole(lane)) {
        return Err(Conflict("a side does not end in a newline, so its appends are not whole lines".into()));
    }
    if !(main.starts_with(base) && lane.starts_with(base)) {
        return Err(Conflict("it was edited, not only appended to, on both sides".into()));
    }
    Ok([base, &main[base.len()..], &lane[base.len()..]].concat())
}

fn quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}"))
}

/// gen3 _rows: [(key, line)] of one side's rows in order; a blank line is skipped.
fn rows<'a>(data: &'a [u8], key: &str, side: &str) -> Result<Vec<(String, &'a [u8])>, Conflict> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for line in data.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let row: Value = serde_json::from_slice(line).map_err(|_| Conflict(format!("a row on the {side} side does not read as JSON")))?;
        let value = row.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
        let Some(value) = value else {
            return Err(Conflict(format!("a row on the {side} side has no string {}", quoted(key))));
        };
        if !seen.insert(value.to_owned()) {
            return Err(Conflict(format!("key {} held twice on the {side} side", quoted(value))));
        }
        out.push((value.to_owned(), line));
    }
    Ok(out)
}

/// gen3 keyed_join: the rows merged row by row on `key`: base order, then main's new rows, then the lane's.
fn keyed_join(base: &[u8], main: &[u8], lane: &[u8], key: &str) -> Result<Vec<u8>, Conflict> {
    let (o, a, b) = (rows(base, key, "base")?, rows(main, key, "main")?, rows(lane, key, "lane")?);
    let (om, am, bm): (BTreeMap<_, _>, BTreeMap<_, _>, BTreeMap<_, _>) =
        (o.iter().cloned().collect(), a.iter().cloned().collect(), b.iter().cloned().collect());
    let (mut clashes, mut out): (Vec<String>, Vec<&[u8]>) = (Vec::new(), Vec::new());
    let mut emit = |k: &String| {
        let (ino, ina, inb) = (om.get(k), am.get(k), bm.get(k));
        if let Some(o) = ino {
            if ina == Some(o) {
                out.extend(inb); // main left it: the lane decides (an edit or a delete)
                return;
            }
            if inb == Some(o) {
                out.extend(ina); // the lane left it: main decides
                return;
            }
            if ina == inb {
                out.extend(ina); // both made the same change, or both deleted it
                return;
            }
            clashes.push(k.clone());
            return;
        }
        match (ina, inb) {
            (Some(x), Some(y)) if x == y => out.push(x),
            (Some(_), Some(_)) => clashes.push(k.clone()),
            (x, y) => out.extend(x.or(y)),
        }
    };
    for (k, _) in &o {
        emit(k);
    }
    for (k, _) in &a {
        if !om.contains_key(k) {
            emit(k);
        }
    }
    for (k, _) in &b {
        if !om.contains_key(k) && !am.contains_key(k) {
            emit(k);
        }
    }
    if !clashes.is_empty() {
        return Err(Conflict(format!("key {} changed on both sides", clashes.iter().map(|k| quoted(k)).collect::<Vec<_>>().join(", "))));
    }
    Ok(out.iter().flat_map(|line| line.iter().copied().chain(*b"\n")).collect())
}

/// The join a destination declares for one path (gen3 rule_of + door/merge unification).
enum Rule {
    Keyed(String),
    Append,
    Regen(Option<String>),
    DoorPolicy,
}

fn set_value(v: Option<&String>) -> bool {
    v.is_some_and(|v| !matches!(v.as_str(), "unspecified" | "unset" | "set" | ""))
}

fn is_door_structured(rule: &MergeRule) -> bool {
    !matches!(
        rule,
        MergeRule::AppendOnly | MergeRule::KeyedJsonl { .. } | MergeRule::ManifestGen3Pin { .. }
    )
}

fn merge_opted_out(attrs: &BTreeMap<String, String>) -> bool {
    matches!(attrs.get(MERGE_ATTR).map(String::as_str), Some("unset" | "binary"))
}

fn rule_of(path: &str, attrs: &BTreeMap<String, String>, regen: bool, door: &MergePolicy) -> Option<Rule> {
    if merge_opted_out(attrs) {
        return None;
    }
    if regen && attrs.get(REGEN_ATTR).map(String::as_str) == Some("set") {
        let pin = attrs.get(PIN_ATTR).filter(|v| set_value(Some(v))).cloned();
        return Some(Rule::Regen(pin));
    }
    if attrs.get(MERGE_ATTR).map(String::as_str) == Some(KEYED_DRIVER) && set_value(attrs.get(KEY_ATTR)) {
        return Some(Rule::Keyed(attrs[KEY_ATTR].clone()));
    }
    if attrs.get(APPEND_ATTR).map(String::as_str) == Some("set") {
        return Some(Rule::Append);
    }
    // Only apply implicit door/merge structural rules when destination left `merge` unspecified or default (`set`),
    // never overriding destination `-merge`, `binary`, or a custom `merge=<driver>`.
    if matches!(attrs.get(MERGE_ATTR).map(String::as_str), Some("unspecified" | "set")) {
        return door.rule_for(path).is_some_and(is_door_structured).then_some(Rule::DoorPolicy);
    }
    None
}

fn utf8_side<'a>(side: &str, data: &'a [u8]) -> Result<&'a str, Conflict> {
    std::str::from_utf8(data).map_err(|_| Conflict(format!("{side} side is not valid UTF-8")))
}

fn pin_value(data: &[u8], key: &str) -> String {
    let needle = format!("\"{key}\":");
    for line in String::from_utf8_lossy(data).lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix(&needle) {
            let rest = rest.trim_start();
            if let Some(after_q) = rest.strip_prefix('"') {
                if let Some(end) = after_q.find('"') {
                    return after_q[..end].to_owned();
                }
            }
        }
    }
    String::new()
}

/// Stand-in for a conflicted `land-regen` file until `regenerate` rewrites it (gen3 derivedmerge.py `placeholder`).
fn placeholder(base: &[u8], main: &[u8], lane: &[u8], pin: Option<&str>) -> Result<Vec<u8>, Conflict> {
    if let Some(pin) = pin {
        let (b, o, t) = (pin_value(base, pin), pin_value(main, pin), pin_value(lane, pin));
        if t != b && t != o {
            if o != b {
                return Err(Conflict(format!("both sides moved {pin} ({o}, {t})")));
            }
            return Ok(lane.to_vec());
        }
    }
    Ok(main.to_vec())
}

/// Generalized per-project setting reader (gen3 `landtrunk.projects_of`): returns `{project: value}` for every
/// registered project matching `where_`'s repository whose settings file sets `key`.
pub(super) fn projects_of_any(
    fleet_home: &Path,
    fab_home: &Path,
    where_: &Path,
    key: &str,
    common: &mut dyn FnMut(&Path) -> Option<PathBuf>,
) -> Result<BTreeMap<String, Value>, String> {
    let registry = read_doc(&fleet_home.join("_global").join("registry.json"))?;
    let projects = registry.get("projects").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut want: Option<BTreeSet<PathBuf>> = None;
    let mut out = BTreeMap::new();
    for (name, rec) in &projects {
        let Some(path) = rec.get("path").and_then(Value::as_str) else { continue };
        if name.contains(std::path::MAIN_SEPARATOR) {
            continue;
        }
        let doc = read_doc(&fab_home.join(name).join("settings.json"))?;
        let Some(value) = doc.get(key) else { continue };
        let want = want.get_or_insert_with(|| {
            let mut w = BTreeSet::from([realpath(where_)]);
            w.extend(common(where_));
            w
        });
        if common(Path::new(path)).is_some_and(|c| want.contains(&c)) {
            out.insert(name.clone(), value.clone());
        }
    }
    Ok(out)
}

/// gen3 landtrunk.projects_of for boolean keys (`land.append_join`).
pub fn projects_of(
    fleet_home: &Path,
    fab_home: &Path,
    where_: &Path,
    key: &str,
    common: &mut dyn FnMut(&Path) -> Option<PathBuf>,
) -> Result<BTreeMap<String, Value>, String> {
    let all = projects_of_any(fleet_home, fab_home, where_, key, common)?;
    Ok(all.into_iter().filter(|(_, v)| v.is_boolean()).collect())
}

/// A JSON object file, {} when absent; Err when it does not read as one.
fn read_doc(path: &Path) -> Result<serde_json::Map<String, Value>, String> {
    // A registry or settings file that does not read turns the join off, and the conflict is refused as git's (gen3
    // derivedmerge.enabled reads these files raw the same way).
    // fail-open-allow: fails closed, not open: an unreadable file joins nothing.
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(format!("{} is not a JSON object", path.display())),
        },
    }
}

impl Lander {
    /// gen3 _common_dir: the repository a path belongs to, by its git common dir, else None.
    fn common_dir(&self, path: &Path) -> Option<PathBuf> {
        let ran = git::run(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"], self.settings().git_timeout, &[]);
        let dir = git::py_strip(&ran.out);
        (ran.ok() && !dir.is_empty()).then(|| realpath(Path::new(dir)))
    }

    /// gen3 derivedmerge.enabled: on only when some project of this repository sets the key and every one that names it
    /// says true; a registry or settings file that does not read is off (fail closed: the conflict is refused as git's).
    fn append_join_on(&self, where_: &Path) -> bool {
        match projects_of(&self.fleet_home, &self.fab_home, where_, KEY, &mut |p| self.common_dir(p)) {
            Ok(named) => !named.is_empty() && named.values().all(|v| v == &Value::Bool(true)),
            Err(_) => false,
        }
    }

    fn blob(&self, where_: &Path, oid: &str) -> Result<Vec<u8>, String> {
        let (code, out, err) = git::run_bytes(where_, &["cat-file", "blob", oid], self.settings().git_timeout, &[], None);
        if code == 0 {
            Ok(out)
        } else {
            Err(format!("git cat-file: {}", git::py_strip(&err)))
        }
    }

    fn git_ok(&self, where_: &Path, args: &[&str], env: &[(&str, &str)], input: Option<&[u8]>) -> Result<String, String> {
        let ran = git::run_input(where_, args, self.settings().git_timeout, env, input);
        if ran.ok() {
            Ok(git::py_strip(&ran.out).to_owned())
        } else {
            Err(format!("git {}: {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "), ran.said(self.settings().said_chars)))
        }
    }

    /// The budget admissions under `dir` on the merge base, main and the lane, each side rendered as JSONL (one file's
    /// JSON compacted a line, in path order): the companion record the door composes checks/budgets.json against. An
    /// admission file in conflict is no companion (one file an id: only the same id added twice can conflict).
    fn companion_admissions_jsonl(
        &self,
        where_: &Path,
        main: &str,
        lane: &str,
        stages: &BTreeMap<String, BTreeMap<u8, (String, String)>>,
        dir: &str,
    ) -> Result<(String, String, String), String> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        if let Some(p) = stages.keys().find(|p| p.starts_with(&prefix)) {
            return Err(format!("admission {p} is in conflict"));
        }
        let mb = self.git_ok(where_, &["merge-base", main, lane], &[], None)?;
        let render = |rev: &str| -> Result<String, String> {
            let names = self.git_ok(where_, &["ls-tree", "-r", "--name-only", rev, "--", &prefix], &[], None)?;
            let mut out = String::new();
            for name in names.lines().filter(|n| !n.is_empty()) {
                let raw = self.blob(where_, &format!("{rev}:{name}"))?;
                let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("{name} at {rev} is not JSON: {e}"))?;
                out.push_str(&v.to_string());
                out.push('\n');
            }
            Ok(out)
        };
        Ok((render(&mb)?, render(main)?, render(lane)?))
    }

    fn resolve_door_policy(
        &self,
        where_: &Path,
        revs: (&str, &str),
        stages: &BTreeMap<String, BTreeMap<u8, (String, String)>>,
        door: &MergePolicy,
        path: &str,
        raw: (&[u8], &[u8], &[u8]),
    ) -> Result<DoorResolved, Conflict> {
        let (bs, os, ts) = (utf8_side("base", raw.0)?, utf8_side("ours", raw.1)?, utf8_side("theirs", raw.2)?);
        let companion: Option<(String, (String, String, String))> = match door.rule_for(path) {
            Some(MergeRule::DutyBudgets { admissions_path }) => {
                let sides = self
                    .companion_admissions_jsonl(where_, revs.0, revs.1, stages, admissions_path)
                    .map_err(|e| Conflict(format!("companion {admissions_path}: {e}")))?;
                Some((admissions_path.clone(), sides))
            }
            _ => None,
        };
        let outcome = door.merge_in_tree(path, |q| {
            if q == path {
                return Some(Sides { base: bs, ours: os, theirs: ts });
            }
            companion.as_ref().and_then(|(cp, (cb, co, ct))| {
                (q == cp.as_str()).then_some(Sides { base: cb.as_str(), ours: co.as_str(), theirs: ct.as_str() })
            })
        });
        let data = match outcome {
            MergeOutcome::Merged(out) => out.into_bytes(),
            MergeOutcome::Refused(why) => return Err(Conflict(why)),
            MergeOutcome::Pinned(_) => return Err(Conflict("door merge returned pin-only outcome".into())),
        };
        // The admissions are files of their own, which the merge already joined: no companion is written back.
        Ok(DoorResolved { data })
    }

    /// gen3 derivedmerge.join: the merge of `main` (the destination side) and `lane` with every conflict in a declared file
    /// joined.
    pub(super) fn derived_join(&self, where_: &Path, main: &str, lane: &str) -> Joined {
        if !self.append_join_on(where_) {
            return Joined::Off;
        }
        let (m12, l12) = (git::short(main), git::short(lane));
        let ran = git::run(where_, &["merge-tree", "--write-tree", "-z", main, lane], self.settings().git_timeout, &[]);
        if ran.code != 0 && ran.code != 1 {
            return Joined::Unknown(format!("the merge of {m12} and {l12} cannot be computed: {}", ran.said(self.settings().said_chars)));
        }
        let mut parts = ran.out.split('\0');
        let tree = parts.next().unwrap_or("").trim().to_owned();
        if !git::is_oid(&tree) {
            return Joined::Unknown(format!("the merge of {m12} and {l12} gave no tree"));
        }
        // {path: {stage: (mode, blob)}} from the stage entries, up to the first part that is not one.
        let mut stages: BTreeMap<String, BTreeMap<u8, (String, String)>> = BTreeMap::new();
        for part in parts {
            let Some((head, path)) = part.split_once('\t') else { break };
            let words: Vec<&str> = head.split(' ').collect();
            match words.as_slice() {
                [mode, oid, stage] if mode.len() == 6 && git::is_oid(oid) && matches!(*stage, "1" | "2" | "3") => {
                    stages.entry(path.to_owned()).or_default().insert(stage.as_bytes()[0] - b'0', ((*mode).to_owned(), (*oid).to_owned()));
                }
                _ => break,
            }
        }
        if stages.is_empty() {
            return Joined::Ok { detail: format!("the merge of {m12} and {l12} is clean; nothing to join"), tree, files: None };
        }
        let paths: Vec<&str> = stages.keys().map(String::as_str).collect();
        let mut args = vec!["check-attr", "--source", main, "-z", APPEND_ATTR, MERGE_ATTR, KEY_ATTR, REGEN_ATTR, PIN_ATTR, "--"];
        args.extend(paths.iter().copied());
        let checked = git::run(where_, &args, self.settings().git_timeout, &[]);
        if !checked.ok() {
            return Joined::Unknown(format!(
                "the destination's .gitattributes cannot be read: git check-attr: {}",
                checked.said(self.settings().said_chars)
            ));
        }
        let words: Vec<&str> = checked.out.split('\0').collect();
        let Some((last, body)) = words.split_last() else {
            return Joined::Unknown("the destination's .gitattributes returned empty check-attr output".into());
        };
        let (triples, rem) = body.as_chunks::<3>();
        if !last.is_empty() || !rem.is_empty() {
            return Joined::Unknown("the destination's .gitattributes returned malformed check-attr output".into());
        }
        let mut attrs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for [path, attr, value] in triples {
            attrs.entry((*path).to_owned()).or_default().insert((*attr).to_owned(), (*value).to_owned());
        }
        for p in &paths {
            if !attrs.get(*p).is_some_and(|m| m.contains_key(MERGE_ATTR)) {
                return Joined::Unknown(format!(
                    "the destination's .gitattributes did not report {MERGE_ATTR} for {p}"
                ));
            }
        }
        let regen_on = self.regen_policy(where_).ok().flatten().is_some();
        let door = MergePolicy::default_gen5();
        let none = BTreeMap::new();
        let rules: BTreeMap<&str, Option<Rule>> =
            paths.iter().map(|p| (*p, rule_of(p, attrs.get(*p).unwrap_or(&none), regen_on, &door))).collect();
        let opted_out: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|p| merge_opted_out(attrs.get(*p).unwrap_or(&none)))
            .collect();
        if !opted_out.is_empty() {
            return Joined::NotMine(format!(
                "the merge conflicts in {}, which {m12}'s .gitattributes opts out of merging (-merge)",
                opted_out.join(", ")
            ));
        }
        let loose: Vec<&str> = paths.iter().copied().filter(|p| rules[p].is_none()).collect();
        if !loose.is_empty() {
            return Joined::NotMine(format!("the merge conflicts in {}, which {m12}'s .gitattributes does not declare append-only", loose.join(", ")));
        }
        let mut resolved_files: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
        for p in &paths {
            let sides = &stages[*p];
            let (Some(s1), Some(s2), Some(s3)) = (sides.get(&1), sides.get(&2), sides.get(&3)) else {
                let seen: Vec<String> = sides.keys().map(u8::to_string).collect();
                return Joined::Refuse(format!(
                    "{p}: one side deleted it or both added it (stages {}), and only appends to a shared base are joined",
                    seen.join(",")
                ));
            };
            let (base, ours, theirs) = match (self.blob(where_, &s1.1), self.blob(where_, &s2.1), self.blob(where_, &s3.1)) {
                (Ok(a), Ok(b), Ok(c)) => (a, b, c),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return Joined::Unknown(format!("a side of {p} cannot be read: {e}")),
            };
            let Some(rule) = rules.get(*p).and_then(Option::as_ref) else {
                return Joined::Unknown(format!("no join rule computed for {p}"));
            };
            let (data, how) = match rule {
                Rule::Keyed(field) => (keyed_join(&base, &ours, &theirs, field), format!("rows keyed by {field}")),
                Rule::Append => (append_join(&base, &ours, &theirs), APPEND_ATTR.to_owned()),
                Rule::Regen(pin) => (placeholder(&base, &ours, &theirs, pin.as_deref()), REGEN_ATTR.to_owned()),
                Rule::DoorPolicy => match self.resolve_door_policy(where_, (main, lane), &stages, &door, p, (&base, &ours, &theirs)) {
                    Ok(DoorResolved { data }) => (Ok(data), "door/merge".to_owned()),
                    Err(e) => (Err(e), "door/merge".to_owned()),
                },
            };
            let data = match data {
                Ok(d) => d,
                Err(Conflict(why)) => return Joined::Refuse(format!("{p} ({how}): {why}")),
            };
            resolved_files.insert((*p).to_owned(), (s2.0.clone(), data));
        }
        let (mut entries, mut files) = (Vec::with_capacity(resolved_files.len()), Vec::with_capacity(resolved_files.len()));
        for (p, (mode, data)) in resolved_files {
            let blob = match self.git_ok(where_, &["hash-object", "-w", "--stdin"], &[], Some(&data)) {
                Ok(b) => b,
                Err(e) => return Joined::Unknown(format!("the joined {p} cannot be written: {e}")),
            };
            entries.push(format!("{mode} {blob}\t{p}\0"));
            files.push((p, data));
        }
        let resolved = match self.with_files(where_, &tree, &entries.concat()) {
            Ok(t) => t,
            Err(e) => return Joined::Unknown(format!("the joined tree cannot be written: {e}")),
        };
        Joined::Ok {
            detail: format!("joined {}: main's appends, then the lane's ({KEY}, .gitattributes of {m12})", paths.join(", ")),
            tree: resolved,
            files: Some(files),
        }
    }

    /// gen3 _with_files: `tree` with each index-info entry written in, built in a scratch index.
    fn with_files(&self, where_: &Path, tree: &str, info: &str) -> Result<String, String> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let scratch = std::env::temp_dir().join(format!("fleet-append-join-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
        let index = scratch.join("index");
        let index = index.to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", index.as_str())];
        let made = self
            .git_ok(where_, &["read-tree", tree], &env, None)
            .and_then(|_| self.git_ok(where_, &["update-index", "-z", "--index-info"], &env, Some(info.as_bytes())))
            .and_then(|_| self.git_ok(where_, &["write-tree"], &env, None));
        let _ = std::fs::remove_dir_all(&scratch);
        made
    }

    /// gen3 derivedmerge.write: each resolved file written into the worktree merge at `where_`, and staged.
    pub(super) fn write_joined(&self, where_: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
        for (path, data) in files {
            let full = where_.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{path}: {e}"))?;
            }
            std::fs::write(&full, data).map_err(|e| format!("{path}: {e}"))?;
        }
        let mut args = vec!["add", "--"];
        args.extend(files.iter().map(|(p, _)| p.as_str()));
        self.git_ok(where_, &args, &[], None).map(|_| ())
    }

    fn one_project_setting(&self, where_: &Path, key: &str) -> Result<(BTreeMap<String, Value>, Option<Value>), String> {
        let named = projects_of_any(&self.fleet_home, &self.fab_home, where_, key, &mut |p| self.common_dir(p))?;
        let distinct: BTreeSet<String> = named.values().map(|v| serde_json::to_string(v).unwrap_or_default()).collect();
        if distinct.len() > 1 {
            let detail: Vec<String> = named.iter().map(|(k, v)| format!("{k} says {v}")).collect();
            return Err(format!("{key} disagrees across the projects of this repository: {}", detail.join(", ")));
        }
        let first = named.values().next().cloned();
        Ok((named, first))
    }

    /// gen3 lander.py `main_first`: true when registered project(s) of `where_` set `land.main_first` true.
    pub(super) fn main_first(&self, where_: &Path) -> Result<bool, String> {
        let (_, val) = self.one_project_setting(where_, MAIN_FIRST_KEY)?;
        Ok(val == Some(Value::Bool(true)))
    }

    /// gen3 lander.py `_parents`: commit parents of `rev`.
    pub(super) fn commit_parents(&self, where_: &Path, rev: &str) -> Result<Vec<String>, String> {
        let out = self.git_ok(where_, &["rev-list", "--parents", "-n", "1", rev], &[], None)?;
        Ok(out.split_whitespace().skip(1).map(str::to_owned).collect())
    }

    /// gen3 lander.py `_put_main_first`: rewrite HEAD so parent 1 is `trunk` and parent 2 is the lane side, preserving
    /// HEAD's tree, message, author and committer.
    pub(super) fn put_main_first(
        &self,
        where_: &Path,
        trunk: &str,
        lane_side: Option<&str>,
        message: Option<&str>,
        ident_env: &[(&str, &str)],
    ) -> Result<String, String> {
        let head = self.git_ok(where_, &["rev-parse", "HEAD"], &[], None)?;
        let tree = self.git_ok(where_, &["rev-parse", &format!("{head}^{{tree}}")], &[], None)?;
        let (lane, msg, owned_env): (String, String, Vec<(&str, String)>) = if let Some(lane_s) = lane_side {
            (
                lane_s.to_owned(),
                message.unwrap_or("Merge lane into trunk").to_owned(),
                ident_env.iter().map(|(k, v)| (*k, (*v).to_owned())).collect(),
            )
        } else {
            let parents = self.commit_parents(where_, &head)?;
            if parents.first().map(String::as_str) == Some(trunk) {
                return Ok(head);
            }
            if parents.len() != 2 || parents[1] != trunk {
                return Err(format!(
                    "the merge {} has parents {}, not the lane and then {}; it cannot be made main-first",
                    git::short(&head),
                    parents.iter().map(|p| git::short(p)).collect::<Vec<_>>().join(" "),
                    git::short(trunk)
                ));
            }
            let meta = self.git_ok(
                where_,
                &["log", "-1", "--format=%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd", "--date=raw", &head],
                &[],
                None,
            )?;
            let fields: Vec<&str> = meta.split('\0').collect();
            let keys = [
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_AUTHOR_DATE",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
                "GIT_COMMITTER_DATE",
            ];
            let env_vec: Vec<(&str, String)> = keys
                .into_iter()
                .zip(fields)
                .map(|(k, v)| (k, v.to_owned()))
                .collect();
            let raw_msg = git::run(where_, &["log", "-1", "--format=%B", &head], self.settings().git_timeout, &[]);
            (parents[0].clone(), raw_msg.out, env_vec)
        };
        let env_refs: Vec<(&str, &str)> = owned_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let new_sha = self.git_ok(
            where_,
            &["commit-tree", &tree, "-p", trunk, "-p", &lane, "-F", "-"],
            &env_refs,
            Some(msg.as_bytes()),
        )?;
        if !is_oid(&new_sha) {
            return Err(format!("writing the main-first merge failed: {new_sha}"));
        }
        self.git_ok(
            where_,
            &["update-ref", "-m", &format!("fleet land: main-first merge onto {}", git::short(trunk)), "HEAD", &new_sha, &head],
            &[],
            None,
        )?;
        Ok(new_sha)
    }

    /// gen3 derivedmerge.py `regen_policy`: read per-project `land.regen_cmd` and gate tools pin.
    pub(super) fn regen_policy(&self, where_: &Path) -> Result<Option<RegenPolicy>, String> {
        let (named, cmd_val) = self.one_project_setting(where_, REGEN_KEY)?;
        let command = cmd_val.and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
        let command = command.trim().to_owned();
        if command.is_empty() {
            return Ok(None);
        }
        let (_, input_val) = self.one_project_setting(where_, REGEN_INPUT_KEY)?;
        let input = input_val
            .and_then(|v| v.as_str().map(|s| s.trim().to_owned()))
            .filter(|s| !s.is_empty());
        let (_, gate_cmd) = self.one_project_setting(where_, "land.gate_cmd")?;
        if gate_cmd.and_then(|v| v.as_str().map(|s| !s.trim().is_empty())) != Some(true) {
            return Err(format!("{REGEN_KEY} is set and no land.gate_cmd: the regeneration would have no trusted tools pin"));
        }
        let (_, tools_val) = self.one_project_setting(where_, "land.gate_trusted_paths")?;
        let tools: Vec<String> = tools_val
            .and_then(|v| v.as_array().cloned())
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        if tools.is_empty() {
            return Err(format!("{REGEN_KEY} is set and no land.gate_trusted_paths"));
        }
        let (_, sha_val) = self.one_project_setting(where_, "land.gate_tools_sha")?;
        let tools_sha = sha_val.and_then(|v| v.as_str().map(|s| s.trim().to_owned())).unwrap_or_default();
        if !is_oid(&tools_sha) {
            return Err(format!("{REGEN_KEY} is set with invalid land.gate_tools_sha"));
        }
        let (_, budget_val) = self.one_project_setting(where_, "land.gate_budget_s")?;
        let budget_s = budget_val.and_then(|v| v.as_u64()).unwrap_or(600);
        let project = named.keys().cloned().collect::<Vec<_>>().join(",");
        Ok(Some(RegenPolicy { command, input, tools, tools_sha, budget_s, project }))
    }

    fn regen_paths(&self, where_: &Path, source: &str) -> Result<Vec<String>, String> {
        let names = git::run(where_, &["ls-tree", "-r", "-z", "--name-only", source], self.settings().git_timeout, &[]);
        if !names.ok() {
            return Err(format!("git ls-tree {source}: {}", names.said(self.settings().said_chars)));
        }
        if names.out.is_empty() {
            return Ok(Vec::new());
        }
        let checked = git::run_input(
            where_,
            &["check-attr", "--source", source, "-z", "--stdin", REGEN_ATTR],
            self.settings().git_timeout,
            &[],
            Some(names.out.as_bytes()),
        );
        if !checked.ok() {
            return Err(format!("git check-attr {REGEN_ATTR}: {}", checked.said(self.settings().said_chars)));
        }
        let words: Vec<&str> = checked.out.split('\0').collect();
        let mut set = BTreeSet::new();
        for w in words.chunks(3).filter(|w| w.len() == 3) {
            if w[2] == "set" {
                set.insert(w[0].to_owned());
            }
        }
        Ok(set.into_iter().collect())
    }

    fn regen_owed(&self, where_: &Path, first: &str, second: &str, paths: &[String]) -> Result<bool, String> {
        if paths.is_empty() {
            return Ok(false);
        }
        let mb = self.git_ok(where_, &["merge-base", first, second], &[], None)?;
        for side in [first, second] {
            let mut args = vec!["diff", "--name-only", &mb, side, "--"];
            args.extend(paths.iter().map(String::as_str));
            let changed = self.git_ok(where_, &args, &[], None)?;
            if changed.trim().is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Overlay `trusted_paths` from `tools_sha` onto `merged_tree` in a scratch index, returning a temporary commit.
    fn gated_commit(&self, where_: &Path, tools_sha: &str, merged: &str, merged_tree: &str, trusted_paths: &[String]) -> Result<String, String> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let scratch = std::env::temp_dir().join(format!("fleet-regen-gate-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
        let index = scratch.join("index").to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", index.as_str())];
        let built = (|| -> Result<String, String> {
            self.git_ok(where_, &["read-tree", merged_tree], &env, None)?;
            // Remove any existing entries under trusted_paths from merged_tree first
            let mut ls_old = vec!["ls-tree", "-r", "-z", "--name-only", merged_tree, "--"];
            ls_old.extend(trusted_paths.iter().map(String::as_str));
            let old = git::run(where_, &ls_old, self.settings().git_timeout, &[]);
            if old.ok() && !old.out.is_empty() {
                let mut rm_args = vec!["update-index", "--force-remove", "--"];
                let old_paths: Vec<&str> = old.out.split('\0').filter(|p| !p.is_empty()).collect();
                if !old_paths.is_empty() {
                    rm_args.extend(old_paths);
                    self.git_ok(where_, &rm_args, &env, None)?;
                }
            }
            // Add entries under trusted_paths from tools_sha
            let mut ls_pin = vec!["ls-tree", "-r", "-z", tools_sha, "--"];
            ls_pin.extend(trusted_paths.iter().map(String::as_str));
            let pin = git::run(where_, &ls_pin, self.settings().git_timeout, &[]);
            if !pin.ok() {
                return Err(format!("git ls-tree {tools_sha}: {}", pin.said(self.settings().said_chars)));
            }
            let mut info = String::new();
            for entry in pin.out.split('\0').filter(|e| !e.is_empty()) {
                let Some((meta, path)) = entry.split_once('\t') else { continue };
                let parts: Vec<&str> = meta.split_whitespace().collect();
                if parts.len() == 3 && parts[1] == "blob" {
                    info.push_str(&format!("{} {}\t{path}\0", parts[0], parts[2]));
                }
            }
            if !info.is_empty() {
                self.git_ok(where_, &["update-index", "-z", "--index-info"], &env, Some(info.as_bytes()))?;
            }
            let gated_tree = self.git_ok(where_, &["write-tree"], &env, None)?;
            let ident = [
                ("GIT_AUTHOR_NAME", "fleet land"),
                ("GIT_AUTHOR_EMAIL", "land@example.invalid"),
                ("GIT_COMMITTER_NAME", "fleet land"),
                ("GIT_COMMITTER_EMAIL", "land@example.invalid"),
                ("GIT_AUTHOR_DATE", "@0 +0000"),
                ("GIT_COMMITTER_DATE", "@0 +0000"),
            ];
            self.git_ok(
                where_,
                &["commit-tree", &gated_tree, "-p", merged, "-m", "land: pinned tools for regeneration"],
                &ident,
                None,
            )
        })();
        let _ = std::fs::remove_dir_all(&scratch);
        built
    }

    pub(super) fn default_fab_regen(where_: &Path, commit: &str, policy: &RegenPolicy, paths: &[String]) -> RegenRun {
        Self::default_fab_regen_with_exe("fab", where_, commit, policy, paths)
    }

    fn default_fab_regen_with_exe(fab_exe: &str, where_: &Path, commit: &str, policy: &RegenPolicy, paths: &[String]) -> RegenRun {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let scratch = std::env::temp_dir().join(format!("fleet-land-regen-{}-{nanos}", std::process::id()));
        if let Err(e) = std::fs::create_dir_all(&scratch) {
            return RegenRun { rc: None, job: None, files: None, detail: format!("scratch dir: {e}") };
        }
        let mut cmd = std::process::Command::new(fab_exe);
        cmd.args(["test", "--cancel-on-exit", "--cores", "1:4", "--repo", &where_.to_string_lossy(), "--ref", commit]);
        if let Some(input) = &policy.input {
            cmd.args(["--input", input]);
        }
        for p in paths {
            cmd.args(["--artifact", p]);
        }
        cmd.args(["--", "bash", "-c", &policy.command]).current_dir(&scratch);
        const REGEN_FAB_MAX_BYTES: usize = 16 << 20;
        let budget = std::time::Duration::from_secs(policy.budget_s.max(1));
        let out = fleetd_infra::child::capped(&mut cmd, None, budget, REGEN_FAB_MAX_BYTES);
        let res = match out {
            Err(e) => RegenRun { rc: None, job: None, files: None, detail: format!("the regeneration job did not run: {e}") },
            Ok(ran) if !ran.finished() => RegenRun {
                rc: None,
                job: None,
                files: None,
                detail: format!("the regeneration job timed out after {}s", budget.as_secs()),
            },
            Ok(ran) => {
                let said = format!("{}{}", ran.out_text(), ran.err_text());
                let rc = ran.code();
                if rc != Some(0) {
                    RegenRun { rc, job: None, files: None, detail: said.chars().rev().take(2000).collect::<String>().chars().rev().collect() }
                } else {
                    let arts = scratch.join(".fab-artifacts");
                    let dirs: Vec<PathBuf> = std::fs::read_dir(&arts)
                        .ok()
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path())
                        .collect();
                    if dirs.len() != 1 {
                        RegenRun { rc: None, job: None, files: None, detail: format!("the regeneration returned {} artifact folders, not one", dirs.len()) }
                    } else {
                        let mut files = BTreeMap::new();
                        let mut missing = None;
                        for p in paths {
                            match fleetd_infra::fs::read_regular(&dirs[0].join(p)) {
                                Ok(bytes) => {
                                    files.insert(p.clone(), bytes);
                                }
                                Err(e) => {
                                    missing = Some(format!("the regeneration did not return {p}: {e}"));
                                    break;
                                }
                            }
                        }
                        if let Some(err) = missing {
                            RegenRun { rc: None, job: None, files: None, detail: err }
                        } else {
                            RegenRun { rc: Some(0), job: None, files: Some(files), detail: String::new() }
                        }
                    }
                }
            }
        };
        let _ = std::fs::remove_dir_all(&scratch);
        res
    }

    /// gen3 derivedmerge.py `regenerate`: regenerate `land-regen` files over the merge in progress when both sides changed one.
    pub(super) fn regenerate(&self, where_: &Path, main: &str, other: &str) -> RegenOutcome {
        let policy = match self.regen_policy(where_) {
            Ok(Some(p)) => p,
            Ok(None) => return RegenOutcome::Ok(None),
            Err(e) => return RegenOutcome::Unknown(e),
        };
        let paths = match self.regen_paths(where_, main) {
            Ok(p) => p,
            Err(e) => return RegenOutcome::Unknown(format!("the merge to regenerate over cannot be read: {e}")),
        };
        match self.regen_owed(where_, "HEAD", other, &paths) {
            Ok(false) => return RegenOutcome::Ok(None),
            Ok(true) => {}
            Err(e) => return RegenOutcome::Unknown(format!("the merge to regenerate over cannot be read: {e}")),
        }
        let tree = match self.git_ok(where_, &["write-tree"], &[], None) {
            Ok(t) => t,
            Err(e) => return RegenOutcome::Unknown(format!("the merge to regenerate over cannot be read: {e}")),
        };
        let head = match self.git_ok(where_, &["rev-parse", "HEAD"], &[], None) {
            Ok(h) => h,
            Err(e) => return RegenOutcome::Unknown(format!("the merge to regenerate over cannot be read: {e}")),
        };
        let ident = [
            ("GIT_AUTHOR_NAME", "fleet land"),
            ("GIT_AUTHOR_EMAIL", "land@example.invalid"),
            ("GIT_COMMITTER_NAME", "fleet land"),
            ("GIT_COMMITTER_EMAIL", "land@example.invalid"),
            ("GIT_AUTHOR_DATE", "@0 +0000"),
            ("GIT_COMMITTER_DATE", "@0 +0000"),
        ];
        let merged = match self.git_ok(
            where_,
            &["commit-tree", &tree, "-p", &head, "-p", other, "-m", "land: the merge a regeneration reads"],
            &ident,
            None,
        ) {
            Ok(c) => c,
            Err(e) => return RegenOutcome::Unknown(format!("the merge to regenerate over cannot be read: {e}")),
        };
        let gated = match self.gated_commit(where_, &policy.tools_sha, &merged, &tree, &policy.tools) {
            Ok(g) => g,
            Err(e) => {
                return RegenOutcome::Unknown(format!(
                    "the trusted tools of {} could not be laid over the merge: {e}",
                    git::short(&policy.tools_sha)
                ));
            }
        };
        let run = (self.regen_runner)(where_, &gated, &policy, &paths);
        let job = run.job.as_deref().unwrap_or("none");
        if run.rc == Some(REGEN_REFUSED) {
            return RegenOutcome::Refuse(format!(
                "the regeneration over the merge refused it (exit {REGEN_REFUSED}, job {job}): {}",
                run.detail
            ));
        }
        let Some(files) = run.files.filter(|_| run.rc == Some(0)) else {
            return RegenOutcome::Unknown(format!(
                "the regeneration over the merge gave no verdict (exit {:?}, job {job}): {}",
                run.rc, run.detail
            ));
        };
        let ordered: Vec<(String, Vec<u8>)> = files.into_iter().collect();
        if let Err(e) = self.write_joined(where_, &ordered) {
            return RegenOutcome::Unknown(format!("the regenerated files could not be staged: {e}"));
        }
        let names: Vec<&str> = ordered.iter().map(|(p, _)| p.as_str()).collect();
        RegenOutcome::Ok(Some(format!(
            "regenerated {} over the merge (job {job}, {REGEN_KEY} of project {}, tools of {})",
            names.join(", "),
            policy.project,
            git::short(&policy.tools_sha)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{append_join, keyed_join, projects_of};
    use std::path::{Path, PathBuf};

    #[test]
    fn appends_join_base_then_main_then_lane_and_an_edit_does_not() {
        assert_eq!(append_join(b"a\n", b"a\nm\n", b"a\nl\n").ok().unwrap(), b"a\nm\nl\n");
        assert!(append_join(b"a\n", b"b\nm\n", b"a\nl\n").is_err());
        assert!(append_join(b"a\n", b"a\nm", b"a\nl\n").is_err());
    }

    #[test]
    fn keyed_rows_keep_base_order_then_mains_then_the_lanes_and_a_delete_holds() {
        let base = b"{\"id\":\"a\"}\n{\"id\":\"b\"}\n";
        let main = b"{\"id\":\"a\"}\n{\"id\":\"b\"}\n{\"id\":\"m\"}\n";
        let lane = b"{\"id\":\"b\",\"v\":1}\n{\"id\":\"l\"}\n";
        let got = keyed_join(base, main, lane, "id").ok().unwrap();
        assert_eq!(got, b"{\"id\":\"b\",\"v\":1}\n{\"id\":\"m\"}\n{\"id\":\"l\"}\n");
        let clash = keyed_join(b"{\"id\":\"a\"}\n", b"{\"id\":\"a\",\"v\":1}\n", b"{\"id\":\"a\",\"v\":2}\n", "id");
        assert_eq!(clash.err().map(|c| c.0).as_deref(), Some("key \"a\" changed on both sides"));
    }

    /// gen3 732d3d932f60: a project whose settings do not name the key never asks for the asker's repository or its own.
    #[test]
    fn a_project_read_asks_no_repository_until_a_project_names_the_key() {
        let root = std::env::temp_dir().join(format!("derived-projects-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fleet/_global")).unwrap();
        std::fs::create_dir_all(root.join("fab/p")).unwrap();
        std::fs::write(root.join("fleet/_global/registry.json"), r#"{"projects": {"p": {"path": "/nowhere"}}}"#).unwrap();
        std::fs::write(root.join("fab/p/settings.json"), r#"{"land.other": 1}"#).unwrap();
        let mut asked = 0;
        let mut common = |_: &Path| -> Option<PathBuf> {
            asked += 1;
            None
        };
        let got = projects_of(&root.join("fleet"), &root.join("fab"), Path::new("/nowhere"), "land.append_join", &mut common).unwrap();
        assert!(got.is_empty());
        assert_eq!(asked, 0, "a repository was read for a key no project names");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup_join_repo(tag: &str, base_files: &[(&str, &str)], main_files: &[(&str, &str)], lane_files: &[(&str, &str)]) -> (PathBuf, super::Lander, String, String) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("derived-door-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (fleet, fab, repo) = (root.join("fleet"), root.join("fab"), root.join("repo"));
        std::fs::create_dir_all(fleet.join("_global")).unwrap();
        std::fs::create_dir_all(fab.join("p")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        let write_all = |files: &[(&str, &str)]| {
            for (rel, body) in files {
                let p = repo.join(rel);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(&p, body).unwrap();
            }
            run_git(&repo, &["add", "-A"]);
        };
        write_all(base_files);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["checkout", "-q", "-b", "lane"]);
        write_all(lane_files);
        run_git(&repo, &["commit", "-q", "-m", "lane"]);
        let lane_sha = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["checkout", "-q", "main"]);
        write_all(main_files);
        run_git(&repo, &["commit", "-q", "-m", "main"]);
        let main_sha = run_git(&repo, &["rev-parse", "HEAD"]);
        assert_ne!(base_sha, main_sha);
        std::fs::write(
            fleet.join("_global/registry.json"),
            serde_json::json!({"projects": {"p": {"path": repo.to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        std::fs::write(fab.join("p/settings.json"), r#"{"land.append_join": true}"#).unwrap();
        (root, super::Lander::new(&fleet, &fab), main_sha, lane_sha)
    }

    #[test]
    fn shipped_fleet_json_resolves_disjoint_keys_and_refuses_same_key_conflict() {
        let p = "rust/crates/fleetd-store/src/settings/shipped_fleet.json";
        let base = r#"{"schema":1,"keys":{"a":{"default":1}}}"#;
        let main = r#"{"schema":1,"keys":{"a":{"default":1},"b":{"default":2}}}"#;
        let lane = r#"{"schema":1,"keys":{"a":{"default":1},"c":{"default":3}}}"#;
        let (root, lander, main_sha, lane_sha) = setup_join_repo("catalog-ok", &[(p, base)], &[(p, main)], &[(p, lane)]);
        match lander.derived_join(&root.join("repo"), &main_sha, &lane_sha) {
            super::Joined::Ok { files: Some(files), .. } => {
                assert_eq!(files.len(), 1);
                let doc: serde_json::Value = serde_json::from_slice(&files[0].1).unwrap();
                assert_eq!(doc["keys"]["a"]["default"], 1);
                assert_eq!(doc["keys"]["b"]["default"], 2);
                assert_eq!(doc["keys"]["c"]["default"], 3);
            }
            other => panic!("expected Joined::Ok for disjoint shipped_fleet.json keys, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);

        let lane_clash = r#"{"schema":1,"keys":{"a":{"default":9}}}"#;
        let main_clash = r#"{"schema":1,"keys":{"a":{"default":8}}}"#;
        let (root2, lander2, m2, l2) = setup_join_repo("catalog-clash", &[(p, base)], &[(p, main_clash)], &[(p, lane_clash)]);
        match lander2.derived_join(&root2.join("repo"), &m2, &l2) {
            super::Joined::Refuse(why) => assert!(why.contains("a"), "refusal must name conflicting key: {why}"),
            other => panic!("expected Joined::Refuse on same-key conflict, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn suite_rs_resolves_disjoint_entries_and_refuses_conflicting_mod() {
        let p = "rust/crates/fleetd-gates/tests/suite.rs";
        let base = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n";
        let main = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n#[path = \"b.rs\"]\nmod b;\n";
        let lane = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n#[path = \"c.rs\"]\nmod c;\n";
        let (root, lander, main_sha, lane_sha) = setup_join_repo("suite-ok", &[(p, base)], &[(p, main)], &[(p, lane)]);
        match lander.derived_join(&root.join("repo"), &main_sha, &lane_sha) {
            super::Joined::Ok { files: Some(files), .. } => {
                let text = String::from_utf8(files[0].1.clone()).unwrap();
                assert!(text.contains("#[path = \"b.rs\"]\nmod b;\n"), "missing main entry: {text}");
                assert!(text.contains("#[path = \"c.rs\"]\nmod c;\n"), "missing lane entry: {text}");
            }
            other => panic!("expected Joined::Ok for disjoint suite.rs entries, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);

        let lane_clash = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n#[path = \"b2.rs\"]\nmod b;\n";
        let (root2, lander2, m2, l2) = setup_join_repo("suite-clash", &[(p, base)], &[(p, main)], &[(p, lane_clash)]);
        match lander2.derived_join(&root2.join("repo"), &m2, &l2) {
            super::Joined::Refuse(why) => assert!(why.contains("b"), "refusal must name conflicting mod: {why}"),
            other => panic!("expected Joined::Refuse on conflicting suite mod, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root2);
    }


    fn budget_admission(id: &str, delta: i64, base: &str) -> String {
        let admission = serde_json::json!({
            "id": id, "crate": "fleetd-gates", "delta": delta, "base": base, "date": "12-11", "why": "a raise for the test"
        });
        format!("{admission}\n")
    }

    fn adm_path(id: &str) -> String {
        format!("checks/admissions/budget/{id}.json")
    }

    #[test]
    fn budgets_json_resolves_via_door_merge_with_admissions_companion() {
        let bp = "checks/budgets.json";
        let base_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 100\n    }\n  ]\n}\n";
        let main_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 110\n    }\n  ]\n}\n";
        let lane_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 120\n    }\n  ]\n}\n";
        let (mp, lp) = (adm_path("raise-main"), adm_path("raise-lane"));
        let (main_a, lane_a) = (budget_admission("raise-main", 10, "aaaaaaa"), budget_admission("raise-lane", 20, "bbbbbbb"));
        let (root, lander, m, l) = setup_join_repo(
            "budgets-ok",
            &[(bp, base_b)],
            &[(bp, main_b), (mp.as_str(), main_a.as_str())],
            &[(bp, lane_b), (lp.as_str(), lane_a.as_str())],
        );
        match lander.derived_join(&root.join("repo"), &m, &l) {
            super::Joined::Ok { files: Some(files), .. } => {
                let got_b = files.iter().find(|(k, _)| k == bp).expect("budgets.json joined");
                let doc: serde_json::Value = serde_json::from_slice(&got_b.1).unwrap();
                assert_eq!(doc["duties"][0]["budget"], 130);
            }
            other => panic!("expected Joined::Ok for backed budgets.json raises, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);

        let (root2, lander2, m2, l2) = setup_join_repo(
            "budgets-unbacked",
            &[(bp, base_b)],
            &[(bp, main_b), (mp.as_str(), main_a.as_str())],
            &[(bp, lane_b)],
        );
        match lander2.derived_join(&root2.join("repo"), &m2, &l2) {
            super::Joined::Refuse(why) => assert!(why.contains("duty_budgets"), "expected duty_budgets refusal: {why}"),
            other => panic!("expected Joined::Refuse on unbacked budget raise, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn destination_minus_merge_opts_out_of_door_and_derived_joins() {
        let p = "rust/crates/fleetd-store/src/settings/shipped_fleet.json";
        let base = r#"{"schema":1,"keys":{"a":{"default":1}}}"#;
        let main = r#"{"schema":1,"keys":{"a":{"default":1},"b":{"default":2}}}"#;
        let lane = r#"{"schema":1,"keys":{"a":{"default":1},"c":{"default":3}}}"#;
        let attrs = format!("{p} -merge\n");
        let (root, lander, m, l) = setup_join_repo(
            "optout-minus-merge",
            &[(".gitattributes", &attrs), (p, base)],
            &[(p, main)],
            &[(p, lane)],
        );
        match lander.derived_join(&root.join("repo"), &m, &l) {
            super::Joined::NotMine(_) => {}
            other => panic!("destination -merge must opt shipped_fleet.json out of derived_join, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);

        let sp = "rust/crates/fleetd-gates/tests/suite.rs";
        let s_base = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n";
        let s_main = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n#[path = \"b.rs\"]\nmod b;\n";
        let s_lane = "mod common;\n\n#[path = \"a.rs\"]\nmod a;\n#[path = \"c.rs\"]\nmod c;\n";
        let s_attrs = format!("{sp} merge=binary\n");
        let (root2, lander2, m2, l2) = setup_join_repo(
            "optout-merge-binary",
            &[(".gitattributes", &s_attrs), (sp, s_base)],
            &[(sp, s_main)],
            &[(sp, s_lane)],
        );
        match lander2.derived_join(&root2.join("repo"), &m2, &l2) {
            super::Joined::NotMine(_) => {}
            other => panic!("destination merge=binary must opt suite.rs out of derived_join, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root2);

        let bp = "checks/budgets.json";
        let base_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 100\n    }\n  ]\n}\n";
        let main_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 110\n    }\n  ]\n}\n";
        let lane_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 120\n    }\n  ]\n}\n";
        let (mp, lp) = (adm_path("raise-main"), adm_path("raise-lane"));
        let (main_a, lane_a) = (budget_admission("raise-main", 10, "aaaaaaa"), budget_admission("raise-lane", 20, "bbbbbbb"));
        let b_attrs = "checks/budgets.json -merge\n";
        let (root3, lander3, m3, l3) = setup_join_repo(
            "optout-budgets",
            &[(".gitattributes", b_attrs), (bp, base_b)],
            &[(bp, main_b), (mp.as_str(), main_a.as_str())],
            &[(bp, lane_b), (lp.as_str(), lane_a.as_str())],
        );
        match lander3.derived_join(&root3.join("repo"), &m3, &l3) {
            super::Joined::NotMine(_) => {}
            other => panic!("destination -merge must opt checks/budgets.json out of derived_join, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root3);
    }

    #[test]
    fn budgets_json_admissions_on_both_sides_count_once_and_stay_files() {
        let bp = "checks/budgets.json";
        let base_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 100\n    }\n  ]\n}\n";
        let main_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 115\n    }\n  ]\n}\n";
        let lane_b = "{\n  \"duties\": [\n    {\n      \"duty\": 4,\n      \"crate\": \"fleetd-gates\",\n      \"budget\": 130\n    }\n  ]\n}\n";
        let (sp, mp, lp) = (adm_path("raise-shared"), adm_path("raise-main"), adm_path("raise-lane"));
        let shared = budget_admission("raise-shared", 10, "aaaaaaa");
        let (main_a, lane_a) = (budget_admission("raise-main", 5, "ccccccc"), budget_admission("raise-lane", 20, "bbbbbbb"));
        let (root, lander, m, l) = setup_join_repo(
            "budgets-shared-admission",
            &[(bp, base_b)],
            &[(bp, main_b), (sp.as_str(), shared.as_str()), (mp.as_str(), main_a.as_str())],
            &[(bp, lane_b), (sp.as_str(), shared.as_str()), (lp.as_str(), lane_a.as_str())],
        );
        let repo = root.join("repo");
        match lander.derived_join(&repo, &m, &l) {
            super::Joined::Ok { tree, files: Some(files), .. } => {
                let got_b = files.iter().find(|(k, _)| k == bp).expect("budgets.json joined");
                let doc: serde_json::Value = serde_json::from_slice(&got_b.1).unwrap();
                assert_eq!(doc["duties"][0]["budget"], 135, "the shared admission counts once: 115 + 20");
                assert!(files.iter().all(|(k, _)| k == bp), "only budgets.json is joined; the admissions merged as files");
                for (p, want) in [(sp.as_str(), shared.as_str()), (mp.as_str(), main_a.as_str()), (lp.as_str(), lane_a.as_str())] {
                    let got = run_git(&repo, &["cat-file", "blob", &format!("{tree}:{p}")]);
                    assert_eq!(format!("{got}\n"), *want, "the merged tree holds {p} as written");
                }
            }
            other => panic!("expected Joined::Ok for budgets + admissions on both sides, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_fab_regen_enforces_budget_and_kills_grandchild() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("derived-regen-wave2-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("fab.pid");
        let stub = dir.join("fake-fab");
        std::fs::write(
            &stub,
            format!("#!/bin/sh\nsleep 60 & echo $! > {}\nwait\n", pid_file.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();
        let stub_str = stub.to_string_lossy().into_owned();

        let policy = super::RegenPolicy {
            command: "true".into(),
            input: None,
            tools: vec!["a".into()],
            tools_sha: "a".repeat(40),
            budget_s: 1,
            project: "p".into(),
        };
        let where_c = dir.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(super::Lander::default_fab_regen_with_exe(
                &stub_str,
                &where_c,
                "derived-regen-wave2-sentinel",
                &policy,
                &["a.txt".to_owned()],
            ));
        });
        let res = rx.recv_timeout(Duration::from_secs(2));
        let run = match res {
            Ok(r) => r,
            Err(_) => {
                if let Ok(t) = std::fs::read_to_string(&pid_file) {
                    if let Ok(p) = t.trim().parse::<i32>() {
                        let _ = std::process::Command::new("kill").args(["-9", &p.to_string()]).status();
                    }
                }
                let _ = std::fs::remove_dir_all(&dir);
                panic!("Lander::default_fab_regen hung >2s past budget_s=1");
            }
        };
        let until = Instant::now() + Duration::from_secs(1);
        let mut pid = None;
        while Instant::now() < until {
            if let Some(p) = std::fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<i32>().ok()) {
                pid = Some(p);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = pid.expect("fab stub grandchild pid recorded");
        let until = Instant::now() + Duration::from_secs(1);
        let mut dead = false;
        while Instant::now() < until {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !dead {
            let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(run.rc, None, "timed-out regen must give no verdict: {run:?}");
        assert!(dead, "timed-out fab regen grandchild {pid} must be killed");
    }
}
