//! Whose is it?

use crate::lead;
use fleetd_infra::child::QUIET_GIT;
use fleetd_infra::filecache::{hold_newest, read_bounded};
use fleetd_infra::heap::{register, Reading};
use fleetd_infra::revlist_cache::{gitdirs_no_spawn, resolve_ref_sha_no_spawn};
use fleetd_infra::seat_name::valid_name;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const RECORD_MAX_BYTES: u64 = 1 << 20;
/// Where a crate named without its folder is looked for; the spawn door's own setting.
const CRATE_DIRS: &str = "spawn_door.lastgood.crate_dirs";
/// The last builders read out of a repository's history: the newest `HOLDER_WINDOW` commits, bounded so a
/// pathological repository never swells the read.
const HOLDER_WINDOW: usize = 5000;
/// Words too common to name a keeper: in `fleet expert who` and in chat a match of these alone names nobody.
pub const WEAK_WORDS: &[&str] = &[
    "agent", "agents", "again", "against", "behind", "call", "capacity", "change", "chat", "check",
    "checks", "console", "door", "files", "fleet", "given", "goes", "land", "landing", "line", "list",
    "live", "main", "new", "now", "old", "one", "page", "row", "rows", "run", "say", "seat", "seats",
    "stands", "system", "test", "tests", "time", "whole", "words", "work",
];
/// The whole holder read, past which the lookup answers no holder (the path still names its lead).
const HOLDER_TIMEOUT: Duration = Duration::from_secs(3);
/// The trailer output cap: one line per commit of one word, so `HOLDER_WINDOW` never reaches it.
const HOLDER_OUT_CAP: usize = 1 << 20;
/// How many repositories' holder readings are kept, evicting the least read.
const HOLDER_CACHE_CAP: usize = 64;
/// Words that name no realm: a job description is full of them, and so is a question.
const FILLER: [&str; 26] = ["the", "and", "what", "which", "who", "whose", "how", "many", "when", "where", "wherever", "its", "their", "this",
    "that", "for", "with", "from", "into", "out", "over", "are", "has", "does", "every", "nobody"];

/// What one seat's record claims.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Claim {
    pub seat: String,
    pub paths: Vec<String>,
    /// The words that name something, kept for a lookup; the chart shows the area's own words, never these.
    pub words: BTreeSet<String>,
    /// The programs the area names after `programs:`.
    pub programs: BTreeSet<String>,
    /// The checkout the seat's own record stands in (`worktree` of the record), which a relative `paths` beginning is
    /// read in. None where the record names no checkout: then its beginnings are read against the repository asked about.
    repo: Option<PathBuf>,
}

/// Whose a path, a program or a subject is.
#[derive(Debug, Clone, PartialEq)]
pub enum Keeper {
    One { seat: String, why: String },
    /// A fault in the claims, to be settled; the lead answers until then.
    Two { seats: Vec<String> },
    Nobody,
}

pub fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))).map(|w| w.trim_matches(['.', '-']))
        .filter(|w| w.chars().count() > 2 && !FILLER.contains(w)).map(str::to_owned).collect()
}

fn words_of(text: &str) -> BTreeSet<String> {
    words(text).into_iter().collect()
}

/// The last word of the question that names something: it names the thing asked, so at a tie it decides whose it is.
fn last_word(text: &str) -> Option<String> {
    words(text).pop()
}

/// A program as rows and units name it: `node-rest.service` posts as `node-rest`.
fn program_name(name: &str) -> String {
    let name = name.trim().to_lowercase();
    name.strip_suffix(".service").or_else(|| name.strip_suffix(".timer")).unwrap_or(&name).to_owned()
}

/// The checkout `path` stands in: the nearest folder above it with a `.git`, whatever git's own config says of it.
fn top_of(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()?.ancestors().find(|dir| dir.join(".git").exists()).map(Path::to_path_buf)
}

/// The repository `path` belongs to: git's own common dir's parent, so a worktree names the checkout it was cut from.
/// None where the folder is no checkout, which a record's `worktree` may be once its folder has gone.
fn repo_of(path: &Path) -> Option<PathBuf> {
    gitdirs_no_spawn(path)?.1.parent().map(Path::to_path_buf)
}

/// One repository's holder reading: `(repo, HEAD, who the last builders were)`, kept per HEAD so a lookup that changes
/// nothing reads no git again.
#[derive(Clone, Debug)]
struct HolderRead {
    repo: PathBuf,
    head: String,
    keeper: Keeper,
}
impl fleetd_infra::heap::HeapSize for HolderRead {
    /// The keeper's own heap (a few seat names in a `Two`) is not counted: it is small beside the repo and head.
    fn heap_bytes(&self) -> usize {
        self.repo.heap_bytes() + self.head.heap_bytes()
    }
}

static HOLDER_CACHE: OnceLock<Mutex<Vec<HolderRead>>> = OnceLock::new();

fn holder_cache() -> &'static Mutex<Vec<HolderRead>> {
    HOLDER_CACHE.get_or_init(|| {
        register(|| {
            let r = Reading::new("seats.realms.holders", "realms.rs:HOLDER_CACHE", "settled per-HEAD holder cache")
                .bound(HOLDER_CACHE_CAP);
            let Some(held) = HOLDER_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, v| {
                let bytes: u64 = v.iter().map(|e| u64::try_from(fleetd_infra::heap::HeapSize::heap_bytes(e)).unwrap_or(0)).sum();
                r.entries(v.len()).bytes(bytes)
            })])
        });
        Mutex::new(Vec::new())
    })
}

/// The seat the last builders of `top`'s history name: the `Fleet-Seat` trailer of the newest `HOLDER_WINDOW` commits, counted among the seats whose record names them expert or lead ([`expert_or_lead`]), the most-built of those answering (a tie says TWO, never settled here).
fn holder_of(global: &Path, top: &Path, state_root: &Path) -> Option<Keeper> {
    let head = resolve_ref_sha_no_spawn(top, "HEAD")?;
    let repo = repo_of(top)?;
    let mut cache = holder_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = cache.iter().position(|r| r.repo == repo && r.head == head) {
        let hit = cache.remove(pos);
        cache.push(hit.clone());
        return Some(hit.keeper);
    }
    drop(cache);
    let keeper = read_holders(global, top, &head, state_root)?;
    let mut cache = holder_cache().lock().unwrap_or_else(|e| e.into_inner());
    hold_newest(&mut cache, HOLDER_CACHE_CAP, HolderRead { repo, head, keeper: keeper.clone() }, |old, new| old.repo == new.repo && old.head == new.head);
    Some(keeper)
}

/// Whether `seat` is an expert or leads its project: the one holder a repository's history may answer.
fn expert_or_lead(global: &Path, state_root: &Path, seat: &str) -> bool {
    let record: Map<String, Value> = match read_bounded(&state_root.join(format!("seats/{seat}.json")), RECORD_MAX_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => return true,
    };
    match record.get("role").and_then(Value::as_str) {
        Some(role) if role.trim().eq_ignore_ascii_case("expert") => true,
        Some(role) if role.trim().eq_ignore_ascii_case("lead") => crate::duty::leads(global, seat, &record),
        Some(_) => false,
        None => true,
    }
}

/// The trailer reading itself: `git log` over the newest `HOLDER_WINDOW` commits of `head`, one word per commit, counted
/// per seat name. A seat that is not a seat name is no builder, never a sentence; a builder whose record names it
/// neither expert nor lead counts for no holder ([`expert_or_lead`]).
fn read_holders(global: &Path, top: &Path, head: &str, state_root: &Path) -> Option<Keeper> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(QUIET_GIT)
        .arg("-C").arg(top)
        .arg("log").arg("--no-merges").arg(format!("-n{HOLDER_WINDOW}"))
        .arg("--format=%(trailers:key=Fleet-Seat,valueonly,separator=,)").arg(head)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    let done = fleetd_infra::child::capped(&mut cmd, None, HOLDER_TIMEOUT, HOLDER_OUT_CAP).ok()?;
    if !done.finished() || !done.ok() { return None; }
    let mut counts: Vec<(String, usize)> = Vec::new();
    for seat in done.out_text().lines().flat_map(|line| line.split(',')).map(str::trim).filter(|s| valid_name(s) && expert_or_lead(global, state_root, s)) {
        match counts.iter().position(|(name, _)| name == seat) {
            Some(i) => counts[i].1 += 1,
            None => counts.push((seat.to_owned(), 1)),
        }
    }
    if counts.is_empty() { return Some(Keeper::Nobody); }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let most = counts[0].1;
    let top_seats: Vec<&str> = counts.iter().filter(|(_, n)| *n == most).map(|(s, _)| s.as_str()).collect();
    if top_seats.len() > 1 {
        return Some(Keeper::Two { seats: top_seats.iter().map(|s| (*s).to_owned()).collect() });
    }
    Some(Keeper::One { seat: top_seats[0].to_owned(), why: format!("built {most} of the last {HOLDER_WINDOW} commits, the most of any expert or lead") })
}

impl Claim {
    pub fn of(seat: &str, area: &str) -> Claim {
        let (left, right) = area.split_once('|').unwrap_or(("", area));
        let (said, programs) = right.split_once("programs:").unwrap_or((right, ""));
        let (slashed, said): (Vec<&str>, Vec<&str>) = said.split_whitespace().partition(|w| w.contains('/'));
        let names = |text: &str| text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';')).filter(|w| !w.is_empty()).map(program_name).collect();
        Claim {
            seat: seat.to_owned(),
            paths: left.split_whitespace().chain(slashed).map(|p| p.trim_end_matches([',', '*']).to_owned()).filter(|p| !p.is_empty()).collect(),
            words: words_of(&said.join(" ")),
            programs: names(programs),
            repo: None,
        }
    }

    /// Name the checkout the seat stands in, as its own record's `worktree` does. A relative beginning of its area is
    /// then read against that checkout, and never against a repository it does not stand in. The folder is taken to the
    /// repository it belongs to, so a worktree names the checkout it was cut from and a spelled-appear folder still
    /// names the one it holds.
    fn standing_in(mut self, worktree: Option<&str>) -> Self {
        self.repo = worktree.filter(|w| !w.trim().is_empty()).and_then(|w| repo_of(Path::new(w)));
        self
    }

    /// How much of `path` this realm claims, None when it lies outside; of two claims the longer holds the path.
    pub fn covers(&self, path: &str) -> Option<usize> {
        self.reach(path).map(str::len)
    }

    /// How much of `rel` this realm claims, read where the realm is read from. A realm whose record names its own
    /// checkout holds its relative beginnings against THAT checkout, so the two meet only in the one repository and
    /// then on its own absolute shape. Where either names no repository the beginnings are read as they are written,
    /// which is what an ask that lies in no repository has.
    pub fn reach_in(&self, top: Option<&Path>, rel: &str) -> Option<String> {
        let mine = self.repo.as_deref();
        let same = match (mine, top) {
            (Some(mine), Some(top)) => repo_of(top).is_some_and(|theirs| theirs == *mine),
            _ => false,
        };
        let asked = if same {
            mine.map_or_else(|| rel.to_owned(), |m| m.join(rel).to_string_lossy().into_owned())
        } else {
            rel.to_owned()
        };
        let absolute = top.map(|t| repo_of(t).unwrap_or_else(|| t.to_path_buf()).join(rel).to_string_lossy().into_owned());
        let holds = |p: &str| asked == p.trim_end_matches('/') || asked.strip_prefix(p).is_some_and(|rest| p.contains('/') || rest.starts_with('/'));
        self.paths.iter().map(String::as_str)
            .map(|p| match (same, mine) { (true, Some(mine)) if !p.starts_with('/') => mine.join(p).to_string_lossy().into_owned(), _ => p.to_owned() })
            .filter(|p| holds(p) || absolute.as_deref().is_some_and(|a| a == p.trim_end_matches('/') || a.strip_prefix(p).is_some_and(|rest| p.contains('/') || rest.starts_with('/'))))
            .max_by_key(|p| p.len())
    }

    /// The longest claimed beginning of `path`. A bare folder name (`go`) is that folder, never `gone.txt`.
    fn reach(&self, path: &str) -> Option<&str> {
        self.paths.iter().map(String::as_str)
            .filter(|p| path == p.trim_end_matches('/') || path.strip_prefix(p).is_some_and(|rest| p.contains('/') || rest.starts_with('/')))
            .max_by_key(|p| p.len())
    }

    /// How many of `asked` this claim holds: a path beginning it reaches, or one of its words.
    pub fn holds_word(&self, asked: &BTreeSet<String>) -> usize {
        self.words.iter().filter(|w| asked.contains(*w)).count()
    }

    /// Whether these claims are about the repository at `top`. A record that names its own checkout is about that one
    /// and no other, every beginning it holds having been written against it; one that names none is about the
    /// repository more than half of whose paths stand in it. A claim without paths (a service on the machine) is about
    /// every one.
    fn is_about(&self, top: &Path) -> bool {
        if let Some(mine) = &self.repo {
            // A record that stands in one checkout but claims an absolute folder of another is about that folder's repository
            // too.
            if repo_of(top).is_some_and(|theirs| theirs == *mine) { return true; }
            let theirs = repo_of(top);
            return self.paths.iter().any(|p| p.starts_with('/') && theirs.as_ref().is_some_and(|t| repo_of(Path::new(p)).is_some_and(|r| r == *t)));
        }
        let stands = |p: &&String| {
            let at = top.join(p.as_str());
            at.exists() || at.parent().zip(at.file_name()).is_some_and(|(dir, begins)| {
                std::fs::read_dir(dir).is_ok_and(|names| names.flatten().any(|n| n.file_name().to_string_lossy().starts_with(&*begins.to_string_lossy())))
            })
        };
        self.paths.is_empty() || self.paths.iter().filter(stands).count() * 2 > self.paths.len()
    }
}

/// The seats with the most of what was asked; more than one is said, never settled here. `last` is the question's
/// last word, which names the thing asked: when the top is tied and exactly one of them holds that word, that one
/// is it. Both holding it, or neither, leaves the tie to the lead.
fn best<'c, W>(found: impl Iterator<Item = (usize, &'c Claim, W)>, last: Option<&str>, why: impl Fn(W) -> String) -> Keeper {
    let mut top: Vec<(usize, &Claim, W)> = Vec::new();
    for hit in found.filter(|(n, ..)| *n > 0) {
        if top.first().is_some_and(|(n, ..)| *n > hit.0) { continue; }
        top.retain(|(n, ..)| *n == hit.0);
        top.push(hit);
    }
    if top.len() > 1 && last.is_some_and(|word| top.iter().filter(|(_, c, _)| c.words.contains(word)).count() == 1) {
        top.retain(|(_, c, _)| c.words.contains(last.unwrap()));
    }
    match top.len() {
        0 => Keeper::Nobody,
        1 => top.pop().map_or(Keeper::Nobody, |(_, c, w)| Keeper::One { seat: c.seat.clone(), why: why(w) }),
        _ => Keeper::Two { seats: top.iter().map(|(_, c, _)| c.seat.clone()).collect() },
    }
}

/// Who hears an alarm about `asks` (a program or a path) instead of the lead its sender names: the keeper of the first
/// that has one who can answer now. None: the sender's lead. `root` is the checkout the alarm is about, where that may be
/// another project's, which none of ours keeps.
pub fn keeper_of(global: &Path, root: Option<&Path>, asks: &[&str]) -> Option<String> {
    if root.is_some_and(|r| top_of(r).is_none()) {
        return None;
    }
    let state_root = global.join("fleetd-front");
    let realms = Realms { global, state_root: &state_root, chat_dir: Some(&state_root.join("chat")), setting: &|_| None, now: fleetd_infra::time::now_epoch() };
    realms.kept(asks.iter().copied(), root).ok().map(|(seat, _)| seat)
}

/// The path of the file this stands in, as the claims name it: an alarm about what its own code does asks with it.
#[macro_export]
macro_rules! here {
    () => { concat!("rust/", file!()) };
}

/// Where the claims are read, and from where one asks.
pub struct Realms<'a> {
    pub global: &'a Path,
    /// Its `seats/` holds the records.
    pub state_root: &'a Path,
    pub chat_dir: Option<&'a Path>,
    pub setting: &'a dyn Fn(&str) -> Option<Value>,
    pub now: f64,
}

impl Realms<'_> {
    /// Every claim that stands. A record that does not read claims nothing: a lookup is advice, and no reason to fail its caller.
    pub fn claims(&self) -> Vec<Claim> {
        let register = crate::duty::register_at(self.global, self.state_root);
        register.own_names().unwrap_or_default().into_iter().filter_map(|seat| {
            let bytes = read_bounded(&register.own_path(&seat), RECORD_MAX_BYTES).ok()?;
            // Most records claim nothing, and a parse is the dear part.
            let text = std::str::from_utf8(&bytes).ok().filter(|t| t.contains("\"area\""))?;
            let record: Map<String, Value> = serde_json::from_str(text).ok()?;
            let area = crate::keycheck::area_word(&record)?;
            let archived = crate::record::archive_read(self.global, &seat).ok().flatten().is_some_and(|a| !crate::record::archive_over(&a));
            (!archived).then(|| Claim::of(&seat, area).standing_in(record.get("worktree").and_then(Value::as_str)))
        }).collect()
    }

    /// The repository and the path in it that `ask` names, asked from `cwd`; None: it is words. With no repository known
    /// (a row in a room) a path is what holds a slash.
    fn path_of(&self, ask: &str, cwd: Option<&Path>) -> Option<(Option<PathBuf>, String)> {
        let ask = ask.trim();
        if ask.is_empty() || ask.contains(char::is_whitespace) || ask.contains("://") { return None; }
        let ask = ask.split(':').next().unwrap_or(ask).trim_end_matches('/').trim_start_matches("./");
        if ask.starts_with('/') {
            let stands = Path::new(ask).ancestors().find(|p| p.exists())?;
            let top = top_of(stands)?;
            let full = std::fs::canonicalize(stands).ok()?.join(Path::new(ask).strip_prefix(stands).ok()?);
            let rel = full.strip_prefix(&top).ok()?.to_string_lossy().trim_end_matches('/').to_owned();
            return Some((Some(top), rel));
        }
        let top = cwd.and_then(top_of);
        let named = top.as_ref().and_then(|top| {
            let here = cwd.and_then(|c| std::fs::canonicalize(c).ok()).and_then(|c| Some(c.strip_prefix(top).ok()?.to_string_lossy().into_owned()));
            let dirs = (self.setting)(CRATE_DIRS).and_then(|v| v.as_array().cloned()).unwrap_or_default();
            [String::new()].into_iter().chain(here).chain(dirs.iter().filter_map(Value::as_str).map(str::to_owned))
                .map(|dir| if dir.is_empty() { ask.to_owned() } else { format!("{}/{ask}", dir.trim_end_matches('/')) })
                .find(|rel| top.join(rel).exists())
        });
        match named {
            Some(rel) => Some((top, rel)),
            None => ask.contains('/').then(|| (top, ask.to_owned())),
        }
    }

    /// Whose `ask` is, among `claims`: a path by the longest beginning claimed; else the program of that name; else the seat
    /// whose words it holds most of, and at a tie in words the one holding the question's last word, which names the thing.
    /// URLs (`://`) name no realm and never fall through to prose words.
    pub fn keeper(&self, claims: &[Claim], ask: &str, cwd: Option<&Path>) -> Keeper {
        self.keeper_for(claims, ask, cwd, true)
    }

    /// Strict alarm lookup over explicit `paths` and `programs:` only (never fuzzy prose `words_of`), so automated alarms
    /// (`told`, `keeper_of`) are not hijacked by an incidental word in another seat's area text.
    pub fn alarm_keeper(&self, claims: &[Claim], ask: &str, cwd: Option<&Path>) -> Keeper {
        self.keeper_for(claims, ask, cwd, false)
    }

    pub fn keeps_area(&self, seat: &str, area: &str) -> bool {
        let seat = seat.trim();
        let area = area.trim();
        if seat.is_empty()
            || area.is_empty()
            || area.contains('/')
            || area.contains("..")
            || area.contains("://")
            || area.chars().any(char::is_whitespace)
        {
            return false;
        }
        let claims = self.claims();
        let crate_path = format!("rust/crates/fleetd-{area}");
        match self.alarm_keeper(&claims, &crate_path, None) {
            Keeper::One { seat: keeper, .. } => return keeper.eq_ignore_ascii_case(seat),
            Keeper::Two { .. } => return false,
            Keeper::Nobody => {}
        }
        matches!(self.keeper(&claims, area, None), Keeper::One { seat: keeper, .. } if keeper.eq_ignore_ascii_case(seat))
    }

    fn keeper_for(&self, claims: &[Claim], ask: &str, cwd: Option<&Path>, words: bool) -> Keeper {
        if ask.contains("://") {
            return Keeper::Nobody;
        }
        if let Some((top, path)) = self.path_of(ask, cwd) {
            // Outside a known repository only a claim deeper than a top folder says whose: every project has a `docs`.
            let found = best(claims.iter().filter(|c| top.as_ref().is_none_or(|t| c.is_about(t)))
                .filter_map(|c| c.reach_in(top.as_deref(), &path).filter(|p| top.is_some() || p.contains('/')).map(|p| (p.len(), c, p))),
                None, |p| format!("claims {p}"));
            if found == Keeper::Nobody {
                if let Some(top) = &top {
                    if let Some(mut held) = holder_of(self.global, top, self.state_root) {
                        if let Keeper::One { why, .. } = &mut held {
                            if !top.join(&path).exists() { why.push_str("; no such path here"); }
                        }
                        return held;
                    }
                }
            }
            return found;
        }
        let program = program_name(ask);
        let named = best(claims.iter().map(|c| (usize::from(c.programs.contains(&program)), c, ())), None, |()| format!("claims the program {program}"));
        if named != Keeper::Nobody || !words { return named; }
        let (asked, top, last) = (words_of(ask), cwd.and_then(top_of), last_word(ask));
        best(claims.iter().filter(|c| top.as_ref().is_none_or(|t| c.is_about(t))).map(|c| {
            let hits: Vec<&str> = asked.intersection(&c.words).map(String::as_str).collect();
            (hits.len(), c, hits)
        }), last.as_deref(), |hits| format!("its words: {}", hits.join(", ")))
    }

    /// The lead a question nobody keeps goes to: of the project `room` names (a room, or a project's own key).
    pub fn lead(&self, room: Option<&str>) -> Option<String> {
        lead::lead_for(self.global, self.chat_dir, &Map::from_iter([("room".to_owned(), json!(room.unwrap_or_default()))]), self.setting, self.now)
    }

    /// The registered project whose checkout, or a worktree of it, holds `cwd`. Where two projects are registered at
    /// one checkout the one whose recorded path IS it wins, then the one that canonicalizes to it: a folder that is a
    /// symlink or spelled apart from the project it holds must name that project, not a shelf entry of its own name.
    pub fn project_at(&self, cwd: &Path) -> Option<String> {
        let common = gitdirs_no_spawn(cwd)?.1;
        let main = common.parent()?;
        let said = |p: &Value| p.get("path").and_then(Value::as_str).unwrap_or_default().to_owned();
        crate::team::registered(self.global).ok()?.iter()
            .filter(|(_, p)| std::fs::canonicalize(said(p)).is_ok_and(|real| real == main))
            .min_by_key(|(_, p)| Path::new(&said(p)) != main).map(|(key, _)| key.clone())
    }

    /// The lead `project` authors itself, through its rest or rename stand-in; None when it authors none, or none reads.
    /// The paging order's `seats.integrator_seat` is never a stand-in for another project's lead: it is a seat of
    /// whichever project named it, and a lead of the wrong project is worse than no lead, because an alarm sent to it
    /// looks taken.
    fn own_lead(&self, project: &str) -> Option<String> {
        let lead = crate::standin::lead_now(self.global, project, self.now).ok().flatten()?;
        (!lead.is_empty()).then(|| lead::reached(self.global, self.chat_dir, &lead, self.now)).flatten()
    }

    /// Whose a question nobody keeps goes to: the lead of the project the ask LIES IN, never the lead of the folder it
    /// was asked from. An ask that lies in a repository no project is registered at, or whose project authors no lead,
    /// answers None: only an ask that names no repository at all is the asker's own by default, and then the paging
    /// order stands.
    fn lead_of(&self, lies: Option<&Path>, cwd: Option<&Path>, project: Option<&str>) -> Option<String> {
        match lies {
            Some(top) => self.project_at(top).and_then(|p| self.own_lead(&p)),
            None => self.lead(cwd.and_then(|c| self.project_at(c)).as_deref().or(project)),
        }
    }

    /// The keeper of the first of `asks` that has ONE and can answer now (or whoever stands in for it), and why it is; else
    /// why nobody is.
    pub(crate) fn kept<'q>(&self, asks: impl IntoIterator<Item = &'q str>, cwd: Option<&Path>) -> Result<(String, String), String> {
        let (claims, mut why) = (self.claims(), "nobody claims it".to_owned());
        for ask in asks {
            match self.alarm_keeper(&claims, ask, cwd) {
                Keeper::One { seat, why: claimed } => match lead::reached(self.global, self.chat_dir, &seat, self.now) {
                    Some(live) => return Ok((live, format!("realm of {seat}, which {claimed}"))),
                    None => why = format!("its keeper {seat} is away"),
                },
                Keeper::Two { seats } => why = format!("TWO claim it: {}", seats.join(", ")),
                Keeper::Nobody => {}
            }
        }
        Err(why)
    }

    /// Who is told of something a program found, and why: the keeper of the first of `asks` that has one, else the lead of
    /// `room`'s project. None only where no lead reads either.
    pub fn told<'q>(&self, asks: impl IntoIterator<Item = &'q str>, room: Option<&str>) -> (Option<String>, String) {
        self.kept(asks, None).map_or_else(|why| (self.lead(room), format!("{why}; the project's lead until that is settled")), |(seat, why)| (Some(seat), why))
    }

    /// The whole answer to one ask, for a verb: `said` is its line. `state` reads how a seat stands now, as `fleet seat list`
    /// says it.
    pub fn answer(&self, claims: &[Claim], ask: &str, cwd: Option<&Path>, project: Option<&str>, state: &dyn Fn(&str) -> Option<String>) -> Value {
        // A question asked here names nobody by a common word; an alarm's own lookup still may ("agents", "seats").
        let claims: Vec<Claim> = claims.iter().cloned().map(|mut c| { c.words.retain(|w| !WEAK_WORDS.contains(&w.as_str())); c }).collect();
        let found = self.keeper(&claims, ask, cwd);
        let with = |seat: &str| state(seat).map_or_else(|| seat.to_owned(), |s| format!("{seat} [{s}]"));
        let lies = self.path_of(ask, cwd).and_then(|(top, _)| top);
        let lead = || self.lead_of(lies.as_deref(), cwd, project);
        let (seats, why, lead, said) = match found {
            Keeper::One { seat, why } => { let said = format!("realm of {} ({why})", with(&seat)); (vec![seat], why, None, said) }
            Keeper::Two { seats } => {
                let (who, lead) = (seats.iter().map(|s| with(s)).collect::<Vec<_>>().join(", "), lead());
                (seats, "two claim it".to_owned(), lead.clone(), format!("TWO claim it: {who}; to be settled by the project's lead {}", lead.as_deref().unwrap_or("(none reads)")))
            }
            Keeper::Nobody => {
                let lead = lead();
                let said = format!("nobody claims it; the project's lead {} until somebody does", lead.as_deref().map_or_else(|| "(none reads)".to_owned(), with));
                (Vec::new(), "nobody claims it".to_owned(), lead, said)
            }
        };
        json!({"ask": ask, "keeper": if seats.len() == 1 { json!(seats[0]) } else { Value::Null }, "why": why, "claimed_by": seats, "lead": lead, "said": said})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(PathBuf);
    impl Drop for Home {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// Two repositories with the same `docs`, and records that claim parts of the first.
    fn home(tag: &str, areas: &[(&str, &str)]) -> Home {
        let home = Home(std::env::temp_dir().join(format!("fleetd-seats-realms-{tag}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&home.0);
        for dir in ["state/seats", "chat", "app/.git", "app/docs", "app/crates/app-land/src", "app/crates/app-page/src", "other/.git", "other/docs"] {
            std::fs::create_dir_all(home.0.join(dir)).unwrap();
        }
                for file in ["app/README.md", "app/crates/app-page/src/voice_front.rs", "app/crates/app-page/src/chat.rs"] { std::fs::write(home.0.join(file), "").unwrap(); }
        for (seat, area) in areas {
            std::fs::write(home.0.join(format!("state/seats/{seat}.json")), json!({"v": 2, "seat": seat, "area": area}).to_string()).unwrap();
        }
        home
    }

    fn setting(key: &str) -> Option<Value> {
        match key { "seats.integrator_seat" => Some(json!("lead")), CRATE_DIRS => Some(json!(["crates"])), _ => None }
    }

    const AREAS: [(&str, &str); 5] = [
        ("pager", "crates/app-page | the console, every page; programs: page-doctor node-rest"),
        ("voice", "crates/app-page/src/voice_ | what the voice says and hears"),
        ("lander", "crates/app-land docs crates/app-gates | a change to main, out again"),
        ("models", "local models, their engines"),
        ("worker", ""),
    ];

    // danger: reached-people: a question or an alarm goes to an agent that does not keep the thing
    #[test]
    fn a_question_goes_to_the_one_who_claims_it() {
        let home = home("who", &AREAS);
        let state_root = home.0.join("state");
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let mut claims = realms.claims();
        let (app, other) = (home.0.join("app"), home.0.join("other"));
        let who = |claims: &[Claim], ask: &str, cwd: &Path| match realms.keeper(claims, ask, Some(cwd)) {
            Keeper::One { seat, .. } => seat,
            Keeper::Two { seats } => format!("TWO {}", seats.join(" ")),
            Keeper::Nobody => "nobody".into(),
        };
        let absolute = app.join("crates/app-land/src/gone.rs").display().to_string();
        for (ask, keeper) in [
            ("crates/app-page/src/voice_front.rs", "voice"), ("app-page/src/voice_front.rs:12", "voice"), ("crates/app-page/src/chat.rs", "pager"),
            ("app-land", "lander"), (absolute.as_str(), "lander"), ("README.md", "nobody"), ("docs", "lander"), ("docsy/x", "nobody"),
            ("node-rest", "pager"), ("what the page of the console is", "pager"), ("which engines", "models"), ("what is the", "nobody"),
        ] {
            assert_eq!(who(&claims, ask, &app), keeper, "{ask}");
        }
        // Another project's docs, page and paths are not theirs; a program and a service on the machine are the same everywhere.
        for (ask, keeper) in [("docs", "nobody"), ("docs/x.md", "nobody"), ("console page", "nobody"), ("node-rest.service", "pager"), ("engines", "models")] {
            assert_eq!(who(&claims, ask, &other), keeper, "{ask} asked in another project");
        }
        claims.push(Claim::of("second", "crates/app-land | the same again"));
        assert_eq!(who(&claims, "crates/app-land/src", &app), "TWO lander second", "two claims are said, never settled by order");
        let said = |ask: &str| realms.answer(&claims, ask, Some(&app), None, &|_| None)["said"].as_str().unwrap().to_owned();
        // A path that lies in a repository no project is registered at names no lead: the asker's own paging order would
        // be another project's seat, and an alarm sent to it looks taken. A path that lies in a repository no project is
        // registered at names no lead: the asker's own paging order is another project's seat, and an alarm sent to it
        // looks taken.
        assert_eq!(said("README.md"), "nobody claims it; the project's lead (none reads) until somebody does");
        assert_eq!(said("app-page"), "realm of pager (claims crates/app-page)");
        let tool = other.join("bin/elsewhere-tool");
        std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
        std::fs::write(&tool, "").unwrap();
        std::fs::create_dir_all(other.join("crates/elsewhere-thing/src")).unwrap();
        std::fs::write(other.join("crates/elsewhere-thing/src/x.rs"), "").unwrap();
        claims.push(Claim::of("elsewhere", &format!("crates/elsewhere-thing {}", tool.display())).standing_in(other.to_str()));
        let there = other.join("crates/elsewhere-thing/src/x.rs").display().to_string();
        assert_eq!(who(&claims, there.as_str(), &app), "elsewhere", "an absolute path of the checkout the record stands in");
        assert_eq!(who(&claims, "crates/elsewhere-thing/src/x.rs", &other), "elsewhere", "and the same path asked from inside it");
        assert_eq!(who(&claims, &tool.display().to_string(), &app), "elsewhere", "its absolute beginning");
        claims.push(Claim::of("apart", "crates/elsewhere-thing").standing_in(app.to_str()));
        assert_eq!(who(&claims, there.as_str(), &app), "elsewhere", "a record standing in another checkout claims nothing of this one");
        let cv_like = home.0.join("cv-like");
        std::fs::create_dir_all(cv_like.join("crates/cv-core")).unwrap();
        std::fs::create_dir_all(cv_like.join(".git")).unwrap();
        std::fs::write(cv_like.join("crates/cv-core/x.rs"), "").unwrap();
        std::fs::create_dir_all(app.join(".git")).unwrap();
        claims.push(Claim::of("cv-expert", &format!("{}", cv_like.display())).standing_in(app.to_str()));
        let cv_ask = cv_like.join("crates/cv-core/x.rs").display().to_string();
        assert_eq!(who(&claims, cv_ask.as_str(), &app), "cv-expert", "an absolute folder of another repository answers for that repository");
    }

    /// Three checkouts and the registry over them: `held` is the project a path lies in and authors a lead; `spelled`
    /// stands at the SAME checkout through a symlink, spelled apart, and authors no team; `asked-from` is the folder the
    /// question comes from, and authors the lead that must never be named for another project's path.
    fn registered_home(tag: &str) -> (Home, PathBuf) {
        let home = home(tag, &AREAS);
        let (global, held, spelled, asked) = (home.0.clone(), home.0.join("app"), home.0.join("alias/app"), home.0.join("other"));
        std::fs::create_dir_all(home.0.join("alias")).unwrap();
        std::os::unix::fs::symlink(&held, &spelled).unwrap();
        let entry = |path: &Path, lead: Option<&str>| json!({"path": path.display().to_string(), "team": lead.map(|seat| json!({"v": 1, "members": [{"seat": seat, "family": "anthropic", "role": "lead"}]}))});
        let projects = json!({"aa-spelled": entry(&spelled, None), "zz-held": entry(&held, Some("held-lead")), "asked-from": entry(&asked, Some("asked-lead"))});
        std::fs::write(global.join("registry.json"), json!({"projects": projects}).to_string()).unwrap();
        std::fs::write(global.join("registry-authored.json"), json!({"projects": projects}).to_string()).unwrap();
        (home, asked)
    }

    // danger: reached-people: a lead of the wrong project is worse than none, because an alarm sent to it looks taken
    #[test]
    fn a_path_names_the_lead_of_the_project_it_lies_in() {
        let (home, asked) = registered_home("lie-in");
        let state_root = home.0.join("state");
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let claims = realms.claims();
        let lead_of = |ask: &str, cwd: &Path| realms.answer(&claims, ask, Some(cwd), Some("asked-from"), &|_| None)["lead"].clone();
        let foreign = home.0.join("app/README.md").display().to_string();
        // (1) An absolute path of another repository, asked from fleet's folder: the lead of the project the path lies in.
        assert_eq!(lead_of(&foreign, &asked), json!("held-lead"), "asked from {asked:?} about {foreign}");
        // (2) Asked inside the folder spelled apart from the project it holds: that project's lead, never the paging
        // order's integrator (another project's seat), which is what naming the shelf entry of the same spelling gave.
        assert_eq!(lead_of("README.md", &home.0.join("alias/app")), json!("held-lead"), "asked through the symlink");
        // The ask's own folder still answers for an ask that names no repository at all.
        assert_eq!(lead_of("what the console says", &asked), json!("asked-lead"), "words lie nowhere");
    }

    // danger: stuck: an alarm nobody keeps is told to nobody
    #[test]
    fn an_alarm_always_has_somebody() {
        let home = home("told", &AREAS);
        let state_root = home.0.join("state");
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let told = |asks: &[&str]| realms.told(asks.iter().copied(), Some("app")).0;
        assert_eq!(told(&["node-rest.service"]).as_deref(), Some("pager"), "the keeper of the program that speaks");
        assert_eq!(told(&["job-x", "https://a/b", "crates/app-land/src/x.rs"]).as_deref(), Some("lander"), "then of a path the row names");
        assert_eq!(told(&["job-x", "docs/x.md"]).as_deref(), Some("lead"), "nobody keeps it");
        assert!(realms.kept(["crates/app-land/x.rs"], Some(&home.0.join("other"))).is_err(), "another project's landing is not ours");
        assert!(crate::here!().ends_with("rust/crates/fleetd-seats/src/realms.rs") && crate::here!().starts_with("rust/"), "{}", crate::here!());
        let mut claim: Value = json!({"v": 2, "seat": "second", "area": "x | programs: node-rest"});
        std::fs::write(state_root.join("seats/second.json"), claim.to_string()).unwrap();
        assert_eq!(told(&["node-rest"]).as_deref(), Some("lead"), "two claim it");
        claim["area"] = Value::Null;
        std::fs::write(state_root.join("seats/second.json"), claim.to_string()).unwrap();
        crate::record::archive_mark(&home.0, "pager", "put away", "test", "lead", 0.0).unwrap();
        assert_eq!(told(&["node-rest"]).as_deref(), Some("lead"), "its keeper is put away");
    }

    // danger: stuck: a gone keeper, a URL in a row, or an incidental prose word sends an alarm to nobody or the wrong seat
    #[test]
    fn alarms_skip_gone_keepers_urls_and_prose_word_hijacks() {
        let home = home("alarm-guards", &AREAS);
        let (state_root, chat) = (home.0.join("state"), home.0.join("chat"));
        // Roster lists lander and lead as live; pager and models are GONE (absent without rest/archive).
        std::fs::write(chat.join(".roster.json"), json!({"lander": {}, "lead": {}}).to_string()).unwrap();
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: Some(&chat), setting: &setting, now: 0.0 };
        let told = |asks: &[&str]| realms.told(asks.iter().copied(), Some("app")).0;

        // Bug #1: gone keeper (not in live roster) must not be reached; alarm falls back to project lead.
        assert_eq!(lead::reached(&home.0, Some(&chat), "pager", 0.0), None, "a seat absent from live roster is gone");
        assert_eq!(told(&["node-rest"]).as_deref(), Some("lead"), "gone keeper must fall back to project lead");
        // The same for a sender that falls back to its own lead: what keeper_of answers from.
        let kept = |ask: &str| realms.kept([ask], None).ok().map(|(seat, _)| seat);
        assert_eq!((kept("node-rest"), kept("crates/app-page/src/chat.rs"), kept("crates/app-land/src/x.rs").as_deref()), (None, None, Some("lander")));

        // Now bring pager and models into live roster to test Bug #2 independently of gone-ness.
        std::fs::write(chat.join(".roster.json"), json!({"lander": {}, "lead": {}, "pager": {}, "models": {}}).to_string()).unwrap();
        // Bug #2a: URL in a row must never fall through path_of into words_of and hijack a later real path.
        assert_eq!(
            told(&["job-x", "https://console.example/page", "crates/app-land/src/x.rs"]).as_deref(),
            Some("lander"),
            "URL words must not hijack alarm from real path"
        );
        // Bug #2b: unclaimed program name matching prose area words must not hijack automated alarms.
        assert_eq!(
            told(&["engines"]).as_deref(),
            Some("lead"),
            "prose words must not hijack unclaimed program alarm"
        );
        assert_eq!((kept("engines"), kept("https://console.example/crates/app-land/x"), kept("node-rest").as_deref()), (None, None, Some("pager")));
        let claims = realms.claims();
        assert_eq!(realms.alarm_keeper(&claims, "engines", None), Keeper::Nobody);
        assert_eq!(realms.keeper(&claims, "https://console.example/page", None), Keeper::Nobody);
        assert!(matches!(realms.keeper(&claims, "which engines", Some(&home.0.join("app"))), Keeper::One { seat, .. } if seat == "models"));
    }

    // danger: reached-people: an alarm scoped to another project's bare or missing checkout must fail closed, not route to fleet's keeper.
    #[test]
    fn keeper_of_with_unresolvable_root_fails_closed() {
        let home = home("root-fail-closed", &AREAS);
        let front_seats = home.0.join("fleetd-front/seats");
        let front_chat = home.0.join("fleetd-front/chat");
        std::fs::create_dir_all(&front_seats).unwrap();
        std::fs::create_dir_all(&front_chat).unwrap();
        std::fs::write(
            front_seats.join("lander.json"),
            json!({"v": 2, "seat": "lander", "area": "crates/app-land | land"}).to_string(),
        )
        .unwrap();
        std::fs::write(front_chat.join(".roster.json"), json!({"lander": {}}).to_string()).unwrap();

        let bare_other = home.0.join("bare-other");
        std::fs::create_dir_all(&bare_other).unwrap();
        let missing_other = home.0.join("missing-other");

        assert_eq!(keeper_of(&home.0, Some(&home.0.join("app")), &["crates/app-land/x.rs"]).as_deref(), Some("lander"));
        assert_eq!(keeper_of(&home.0, Some(&home.0.join("other")), &["crates/app-land/x.rs"]), None);
        assert_eq!(keeper_of(&home.0, Some(&bare_other), &["crates/app-land/x.rs"]), None);
        assert_eq!(keeper_of(&home.0, Some(&missing_other), &["crates/app-land/x.rs"]), None);
    }

    // danger: reached-people: a common word alone ("fleet") sent `expert who` to a seat that keeps something else
    #[test]
    fn a_common_word_alone_names_no_keeper() {
        let home = home("weak", &[]);
        let state_root = home.0.join("state");
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let claims = [Claim::of("orca-expert", "fleet orca"), Claim::of("seats-expert", "creds wake")];
        let who = |ask: &str| realms.answer(&claims, ask, None, None, &|_| None)["keeper"].clone();
        assert_eq!(who("the fleet command"), Value::Null);
        assert_eq!(who("fleet creds"), "seats-expert");
    }

    // danger: reached-people: at a tie in words the question goes to the seat holding its last word, which names the
    // thing; when both hold it the tie stands.
    #[test]
    fn a_tie_in_words_goes_to_the_seat_holding_the_last_word() {
        const LIVE: &[(&str, &str)] = &[
            ("fleet-demotb-claude", "rust/crates/fleetd-console | the console, every page, chat and melds, the voice call and its page, notify; programs: ask-close voice-front"),
            ("democd-claude", "local models, their engines and gates, training, speech engines: hearing, speaking, and their server; programs: gpu-seat-watch vllm-canary"),
        ];
        let who = |realms: &Realms, claims: &[Claim], ask: &str| match realms.keeper(claims, ask, None) {
            Keeper::One { seat, .. } => seat,
            Keeper::Two { mut seats } => { seats.sort(); format!("TIE {}", seats.join("+")) }
            Keeper::Nobody => "nobody".to_owned(),
        };
        let live_home = home("last-word", LIVE);
        let state_root = live_home.0.join("state");
        let realms = Realms { global: &live_home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let claims = realms.claims();
        assert_eq!(claims.len(), 2, "the two live records must be read");
        for (ask, seat) in [("voice models", "democd-claude"), ("voice", "fleet-demotb-claude"), ("voice call", "fleet-demotb-claude"),
            ("voice page", "fleet-demotb-claude"), ("speech engine", "democd-claude")] {
            assert_eq!(who(&realms, &claims, ask), seat, "{ask}");
        }

        // The negative: two seats holding the same words, so the last word alone decides which way the tie falls.
        let tied = home("last-word-tie", &[("first", "voice models"), ("second", "models speech")]);
        let state_root = tied.0.join("state");
        let realms = Realms { global: &tied.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let claims = realms.claims();
        assert_eq!(who(&realms, &claims, "voice models speech"), "second", "the last word names it");
        assert_eq!(who(&realms, &claims, "speech voice models"), "TIE first+second", "both hold the last word");
    }

    // danger: refusal: keeps_area gates settings.scoped_set area writes and must fail closed on ties, archived keepers, and non-keepers.
    #[test]
    fn keeps_area_resolves_unique_keeper_and_fails_closed_on_tie_or_archive() {
        let h = home(
            "keeps-area",
            &[
                ("fleet-demotb-claude", "rust/crates/fleetd-console rust/crates/fleetd-actuators/src/notify | the console, notify"),
                ("fleet-demojc", "rust/crates/fleetd-hooks | hook facts"),
                ("no-area-seat", ""),
            ],
        );
        let state_root = h.0.join("state");
        let realms = Realms { global: &h.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        assert!(realms.keeps_area("fleet-demotb-claude", "console"));
        assert!(realms.keeps_area("FLEET-DEMOTB-CLAUDE", "console"));
        assert!(realms.keeps_area("fleet-demotb-claude", "notify"));
        assert!(realms.keeps_area("fleet-demojc", "hooks"));
        assert!(!realms.keeps_area("fleet-demojc", "console"));
        assert!(!realms.keeps_area("no-area-seat", "console"));
        assert!(!realms.keeps_area("fleet-demotb-claude", "hooks"));
        assert!(!realms.keeps_area("fleet-demotb-claude", "../console"));
        assert!(!realms.keeps_area("", "console"));

        // Tie on the same crate path fails closed for BOTH claimants.
        let tied = home(
            "keeps-area-tie",
            &[
                ("seat-a", "rust/crates/fleetd-console | console"),
                ("seat-b", "rust/crates/fleetd-console | console"),
            ],
        );
        let tied_realms = Realms { global: &tied.0, state_root: &tied.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        assert!(!tied_realms.keeps_area("seat-a", "console"));
        assert!(!tied_realms.keeps_area("seat-b", "console"));

        // Archived keeper fails closed.
        let arch = home("keeps-area-arch", &[("fleet-demotb-claude", "rust/crates/fleetd-console | console")]);
        let arch_path = crate::record::archive_path(&arch.0, "fleet-demotb-claude");
        std::fs::create_dir_all(arch_path.parent().unwrap()).unwrap();
        std::fs::write(
            &arch_path,
            json!({"v": 1, "seat": "fleet-demotb-claude", "by": "admin", "because": "retired", "at": 1}).to_string(),
        )
        .unwrap();
        let arch_realms = Realms { global: &arch.0, state_root: &arch.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        assert!(!arch_realms.keeps_area("fleet-demotb-claude", "console"));
    }

    /// One commit in `repo`, stamped with `seat`'s `Fleet-Seat` trailer, over a file named `name`.
    fn commit(repo: &Path, name: &str, seat: Option<&str>) {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(repo)
            .args(["-c", "user.name=tester", "-c", "user.email=tester@invalid"])
            .args(["commit", "--allow-empty", "-q", "-m", name]);
        if let Some(s) = seat { cmd.arg("-m").arg(format!("Fleet-Seat: {s}")); }
        let status = cmd
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .unwrap();
        assert!(status.success(), "git commit {name} failed");
    }

    /// A real repository of `commits` `(name, seat)` pairs: the holder fallback reads it with git, so the fixture is a
    /// real checkout, not the empty `.git` folders the claims fixture makes.
    fn built_home(tag: &str, commits: &[(&str, Option<&str>)]) -> (Home, PathBuf) {
        let home = home(tag, &[]);
        let repo = home.0.join("app");
        std::fs::remove_dir_all(repo.join(".git")).unwrap();
        let status = std::process::Command::new("git").arg("init").arg("-q").arg(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_TERMINAL_PROMPT", "0")
            .status().unwrap();
        assert!(status.success(), "git init failed");
        for (name, seat) in commits { commit(&repo, name, *seat); }
        (home, repo)
    }

    // danger: reached-people: a path no record claims is answered from the repository's last builders, never nobody
    #[test]
    fn a_path_no_record_claims_names_the_repositorys_last_builders() {
        // (1) The majority builder of the history answers, and the minority does not.
        let (home, repo) = built_home("holders", &[("a", Some("majority-seat")), ("b", Some("majority-seat")), ("c", Some("minority-seat")), ("d", Some("majority-seat"))]);
        let state_root = home.0.join("state");
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let claims = realms.claims();
        let ask = repo.join("a").display().to_string();
        assert_eq!(realms.keeper(&claims, &ask, Some(&repo)), Keeper::One { seat: "majority-seat".into(), why: "built 3 of the last 5000 commits, the most of any expert or lead; no such path here".into() }, "{ask}");
        // (2) A tie says TWO, never settled here: the experts' meld settles it.
        let (tied, _) = built_home("holders-tie", &[("a", Some("seat-a")), ("b", Some("seat-b"))]);
        let tied_realms = Realms { global: &tied.0, state_root: &tied.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        let ask = tied.0.join("app/a").display().to_string();
        assert_eq!(tied_realms.keeper(&tied_realms.claims(), &ask, Some(&tied.0.join("app"))), Keeper::Two { seats: vec!["seat-a".into(), "seat-b".into()] }, "{ask}");
        // (3) A history that names no seat answers nobody, and the path still names its lead: no false holder.
        let (bare, _) = built_home("holders-bare", &[("a", None), ("b", None)]);
        let bare_realms = Realms { global: &bare.0, state_root: &bare.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        let ask = bare.0.join("app/a").display().to_string();
        assert_eq!(bare_realms.keeper(&bare_realms.claims(), &ask, Some(&bare.0.join("app"))), Keeper::Nobody, "{ask}");
        // (4) A path a record DOES claim answers from the record, never from the history's builders.
        let (claimed, repo) = built_home("holders-claimed", &[("a", Some("builder-seat")), ("b", Some("builder-seat"))]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/main.rs"), "").unwrap();
        std::fs::write(claimed.0.join("state/seats/claimer.json"), json!({"v": 2, "seat": "claimer", "area": "src | the source"}).to_string()).unwrap();
        let claimed_realms = Realms { global: &claimed.0, state_root: &claimed.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        let ask = repo.join("src/main.rs").display().to_string();
        assert_eq!(claimed_realms.keeper(&claimed_realms.claims(), &ask, Some(&repo)), Keeper::One { seat: "claimer".into(), why: "claims src".into() }, "{ask}");
        let (roled, repo) = built_home("holders-roled", &[("a", Some("busy-worker")), ("b", Some("busy-worker")), ("c", Some("busy-worker")), ("d", Some("the-expert"))]);
        std::fs::write(roled.0.join("state/seats/busy-worker.json"), json!({"v": 2, "seat": "busy-worker", "role": "worker"}).to_string()).unwrap();
        std::fs::write(roled.0.join("state/seats/the-expert.json"), json!({"v": 2, "seat": "the-expert", "role": "expert"}).to_string()).unwrap();
        let roled_realms = Realms { global: &roled.0, state_root: &roled.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        let ask = repo.join("a").display().to_string();
        assert_eq!(roled_realms.keeper(&roled_realms.claims(), &ask, Some(&repo)), Keeper::One { seat: "the-expert".into(), why: "built 1 of the last 5000 commits, the most of any expert or lead; no such path here".into() }, "{ask}");
        // (6) A worker built all of it and no expert or lead built any: nobody answers, and the path still names its
        // lead — the filter excluded, it did not read no trailer.
        let (allworker, repo) = built_home("holders-allworker", &[("a", Some("busy-worker")), ("b", Some("busy-worker"))]);
        std::fs::write(allworker.0.join("state/seats/busy-worker.json"), json!({"v": 2, "seat": "busy-worker", "role": "worker"}).to_string()).unwrap();
        let allworker_realms = Realms { global: &allworker.0, state_root: &allworker.0.join("state"), chat_dir: None, setting: &setting, now: 0.0 };
        let ask = repo.join("a").display().to_string();
        assert_eq!(allworker_realms.keeper(&allworker_realms.claims(), &ask, Some(&repo)), Keeper::Nobody, "{ask}");
    }

    /// A linked worktree of `repo`: a folder whose `.git` is a pointer file to `repo/.git/worktrees/<name>`, whose
    /// `commondir` reads `../..` so the worktree names the checkout it was cut from (git's own layout).
    fn worktree_of(repo: &Path, name: &str) -> PathBuf {
        let wt = repo.parent().unwrap().join(format!("{repo_name}-wt-{name}", repo_name = repo.file_name().unwrap().to_string_lossy()));
        std::fs::remove_dir_all(&wt).ok();
        std::fs::create_dir_all(repo.join(".git/worktrees").join(name)).unwrap();
        std::fs::write(repo.join(".git/worktrees").join(name).join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", repo.join(".git/worktrees").join(name).display())).unwrap();
        wt
    }

    #[test]
    fn a_relative_claim_answers_from_a_worktree_of_the_same_repository() {
        let home = home("wt-claim", &[]);
        let repo = home.0.join("app");
        let wt = worktree_of(&repo, "seat");
        std::fs::create_dir_all(repo.join("rust/crates/app-page/src")).unwrap();
        std::fs::write(repo.join("rust/crates/app-page/src/voice_front.rs"), "").unwrap();
        std::fs::create_dir_all(wt.join("rust/crates/app-page/src")).unwrap();
        std::fs::write(wt.join("rust/crates/app-page/src/voice_front.rs"), "").unwrap();
        // The record stands in the worktree and claims a relative beginning of the repository.
        std::fs::write(home.0.join("state/seats/keeper.json"), json!({"v": 2, "seat": "keeper", "area": "rust/crates/app-page | the page", "worktree": wt.display().to_string()}).to_string()).unwrap();
        let state_root = home.0.join("state");
        let realms = Realms { global: &home.0, state_root: &state_root, chat_dir: None, setting: &setting, now: 0.0 };
        let mut claims = realms.claims();
        assert_eq!(claims.len(), 1, "the record must be read");
        let ask = "rust/crates/app-page/src/voice_front.rs";
        // From the worktree folder: the claim answers, never the holder fallback.
        assert_eq!(realms.keeper(&claims, ask, Some(&wt)), Keeper::One { seat: "keeper".into(), why: format!("claims {}", repo.join("rust/crates/app-page").display()) }, "asked from the worktree");
        // From the repository itself: the same claim answers (the case that already worked).
        assert_eq!(realms.keeper(&claims, ask, Some(&repo)), Keeper::One { seat: "keeper".into(), why: format!("claims {}", repo.join("rust/crates/app-page").display()) }, "asked from the repository");
        let elsewhere = home.0.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("go/kept-client")).unwrap();
        std::fs::create_dir_all(wt.join("go/kept-client")).unwrap();
        std::fs::write(wt.join("go/kept-client/main.go"), "").unwrap();
        claims.push(Claim::of("keeper-elsewhere", &repo.join("go/kept-client").display().to_string()).standing_in(elsewhere.to_str()));
        let ask = "go/kept-client/main.go";
        assert_eq!(realms.keeper(&claims, ask, Some(&wt)), Keeper::One { seat: "keeper-elsewhere".into(), why: format!("claims {}", repo.join("go/kept-client").display()) }, "relative ask from a worktree, absolute claim of another checkout");
    }
}
