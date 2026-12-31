//! The scoreboard of the landing engines: a toy repository made on the spot, a stream of changes at a set rate, some of
//! them bad on purpose, and one line per run. Git is real (merges, commits, the swap of main); only the tests' time is
//! acted, on a set number of cores. The line is computed from main's own history, never from what the engine says of itself.
//!
//! What a project is (its files, how a line of it reads, whether it has a type check, how its tests really run) stands in
//! the settings under "toys"; no language is named here.
//!
//!   land_scoreboard ENGINE RATE TOY [--set name=value]... one run; prints a table line and "RUN {json}"
//!   land_scoreboard --check TOY                           the two engines with a known answer; exit 1 when one looks good
//!   land_scoreboard --limit TOY                           per rung, the largest time factor at which the board itself is on time
//!   land_scoreboard --kill ENGINE TOY [TROUBLE...]        what killed the landing systems before this one, at 100 an hour: survived yes or no
//!   land_scoreboard --newer first|second DIR ENGINE TOY   a restart onto another version: the first program dies in a round and leaves
//!                                                         repository and log in DIR; the second, built from other sources, goes on
//!   land_scoreboard --plan TOY RATE                      what is planted: each change, its fault, what it stands on, who reads it
//!   land_scoreboard --real LOG [HOURS]                   the same table line from the log of an engine at work (the last HOURS)
//!   land_scoreboard --scale [CASE...]                    real-size 10k/hr checks on a 17-crate, 14,527-file, 17,407-test repo
//!   land_scoreboard --table FILE                          the table of every RUN line in FILE
#![recursion_limit = "256"] // the one line of a run is one json! of many fields
mod engine;
mod land;
mod scale;
use engine::{Engine, Known, Order, World};
use fleetd_land::kinds::{Answer, Because, Change, ChangeId, Check, Danger, Fault, Landed, Oid, Place, Project, Proof, ReadFirst, Refusal, TestId, Touched};
use fleetd_land::log::{Entry, Event, Log, Rows};
use fleetd_land::seams::{Ask, For, Listed, Run, Shop, Time};
use fleetd_land::watch;
use serde_json::{json, Value};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SETTINGS: &str = include_str!("../../scoreboard.json");
// A good value is at most 300. An own test allows 1000, a test elsewhere 500, a pair test 700 for two files together:
// so 1100 breaks a test in its own area, 600 only one elsewhere, and 400 only beside another 400.
// Over 900 an own test is red now and then: that change is guilty, and a green alone does not clear it.
const GOOD_MAX: u64 = 300;
const LIMIT_OWN: u64 = 1000;
const LIMIT_ELSEWHERE: u64 = 500;
const LIMIT_PAIR: u64 = 700;
const BREAKS_OWN: u64 = 1100;
const BREAKS_ELSEWHERE: u64 = 600;
const BREAKS_PAIR: u64 = 400;
const BREAKS_SOMETIMES: u64 = 950;
const UNSURE_OVER: u64 = 900;

struct Settings(Value);
impl Settings {
    fn f(&self, name: &str) -> f64 {
        self.0[name].as_f64().unwrap_or_else(|| panic!("setting {name} is missing or no number"))
    }
    fn n(&self, name: &str) -> usize {
        self.f(name) as usize
    }
    fn toy(&self) -> &Value {
        &self.0["toys"][self.0["toy"].as_str().expect("setting toy")]
    }
    fn set(&mut self, pair: &str) {
        let (name, value) = pair.split_once('=').expect("--set name=value");
        assert!(self.0.get(name).is_some(), "no setting {name}");
        self.0[name] = serde_json::from_str(value).expect("a number or a list");
    }
}

pub(crate) struct Rng(pub(crate) u64);
impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub(crate) fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

/// The one file every side appends to; git merges it by keeping both sides' lines.
const APPENDED: &str = "CHANGES.txt";
/// Whoever touches it is a danger.
const GUARDED: &str = "guards/list";

// ---- git ----
pub(crate) fn git_command(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(repo).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null");
    for who in ["AUTHOR", "COMMITTER"] {
        c.env(format!("GIT_{who}_NAME"), "toy").env(format!("GIT_{who}_EMAIL"), "toy@example.invalid");
    }
    c
}
fn git_try(repo: &Path, args: &[&str]) -> Option<String> {
    let out = git_command(repo).args(args).stderr(Stdio::null()).output().expect("git runs");
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}
pub(crate) fn git(repo: &Path, args: &[&str]) -> String {
    git_try(repo, args).unwrap_or_else(|| panic!("git {args:?} failed"))
}
pub(crate) fn oid(sha: &str) -> Oid {
    Oid::try_from(sha.to_string()).expect("a full object id")
}
/// The change merged onto `head` in memory, as a commit whose first parent is `head`; None is a text conflict.
fn merged(repo: &Path, head: &str, change: &Change) -> Option<String> {
    let tree = git_try(repo, &[&format!("--attr-source={head}"), "merge-tree", "--write-tree", head, change.tip.as_str()])?;
    Some(git(repo, &["commit-tree", tree.lines().next()?, "-p", head, "-p", change.tip.as_str(), "-m", &change.id.0]))
}

/// One `git cat-file --batch` kept open; NUL between names, for a path may hold a newline.
struct Reader {
    _child: Child,
    ask: ChildStdin,
    answer: BufReader<ChildStdout>,
}
impl Reader {
    fn new(repo: &Path) -> Self {
        let mut child = git_command(repo).args(["cat-file", "--batch", "-Z"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("cat-file");
        let (ask, answer) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        Reader { _child: child, ask, answer }
    }
    fn read(&mut self, commit: &str, path: &str) -> String {
        write!(self.ask, "{commit}:{path}\0").and_then(|_| self.ask.flush()).expect("cat-file takes a name");
        let mut head = vec![];
        self.answer.read_until(0, &mut head).expect("cat-file answers");
        let head = String::from_utf8_lossy(&head);
        let Some(size) = head.trim_end_matches('\0').rsplit(' ').next().and_then(|s| s.parse::<usize>().ok()) else { return String::new() };
        let mut body = vec![0; size + 1];
        self.answer.read_exact(&mut body).expect("cat-file body");
        body.pop();
        String::from_utf8_lossy(&body).into_owned()
    }
}

// ---- the plan: everything from the seed ----
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Good,
    Own,
    Elsewhere,
    Pair,
    /// Two causes, each bad alone, that make the same test red: both must go.
    Twin,
    /// Two changes that merge cleanly and each define the same name: together they do not compile.
    Compile,
    Conflict,
    /// Its test is red only now and then.
    Sometimes,
    /// No test sees it. Somebody does, later, and names it.
    Unseen,
    /// What ships uses a name that only the tests have: it compiles with them and not without.
    Shipped,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    file: usize,
    key: usize,
}
struct Planned {
    at: f64,
    kind: Kind,
    fault: Option<usize>,
    edits: Vec<(Key, u64)>,
    /// Edits the line right beside this earlier change's, if that one is on the author's main.
    follows: Option<usize>,
    /// Built on the tip of this earlier change, landed or not.
    built_on: Option<usize>,
    /// Also adds a line at the end of the file that every side appends to.
    appends: bool,
    /// Written on the same main as this earlier change (a planted conflict with it).
    beside: Option<usize>,
    /// The one wide change with a danger: one line in each of many parts, so nearly every landing touches one of them.
    wide: bool,
}
struct Test {
    files: Vec<usize>,
    /// Those of them it says it reads.
    says: Vec<usize>,
    limit: u64,
    /// The limit holds for the sum over the files, not for each.
    sum: bool,
    fails_pct: f64,
}
struct TestInfo {
    name: String,
    part: String,
    reads: Vec<String>,
    core_s: f64,
}
struct Plan {
    changes: Vec<Planned>,
    faults: Vec<Kind>,
    infos: Vec<TestInfo>,
    tests: Vec<Test>,
}

fn file_kind(s: &Settings, file: usize) -> &Value {
    let kinds = s.toy()["files"].as_array().expect("files of the toy");
    &kinds[file / s.n("files_per_area") % kinds.len()]
}
fn text<'a>(v: &'a Value, name: &str) -> &'a str {
    v[name].as_str().unwrap_or_else(|| panic!("setting {name} of the toy is missing"))
}
/// File 0 has a newline in its path: git may hold one, so an engine must live with one.
fn path_of(s: &Settings, file: usize) -> String {
    let odd = if file == 0 { "odd\n" } else { "" };
    text(file_kind(s, file), "path").replace("{a}", &format!("{:03}", file / s.n("files_per_area"))).replace("{f}", &format!("{odd}{}", file % s.n("files_per_area")))
}
/// The part of the project a file is in: its area's folder.
fn part_of(s: &Settings, file: usize) -> String {
    let area = format!("/a{:03}/", file / s.n("files_per_area"));
    let path = path_of(s, file);
    path[..path.find(&area).expect("the area stands in the path") + area.len() - 1].to_string()
}
/// A line that gives `name` a value, and the comment line beside it, as this file's language writes them.
fn define(s: &Settings, file: usize, name: &str, value: u64, who: &str) -> String {
    text(file_kind(s, file), "define").replace("{k}", name).replace("{v}", &value.to_string()).replace("{who}", who)
}
fn note(s: &Settings, file: usize, name: &str, who: &str) -> String {
    format!("{} note {name} {who}", text(file_kind(s, file), "comment"))
}
/// A path as fast-import takes it.
fn quoted(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}
fn names(s: &Settings) -> Vec<String> {
    (0..s.n("keys_per_file")).map(|k| format!("K{k:02}")).collect()
}
/// The names a file defines, with their values.
fn values(body: &str) -> Vec<(&str, u64)> {
    let one = |l: &'_ str| -> Option<(usize, usize, u64)> {
        let (left, right) = l.split_once('=')?;
        let name = left.split([' ', ':']).rfind(|w| w.starts_with(['K', 'X']))?;
        let at = name.as_ptr() as usize - l.as_ptr() as usize;
        Some((at, at + name.len(), right.trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?))
    };
    body.lines().filter_map(|l| one(l).map(|(a, b, v)| (&l[a..b], v))).collect()
}
fn defined_twice(body: &str) -> bool {
    let mut seen = HashSet::new();
    values(body).iter().any(|(n, _)| !seen.insert(*n))
}

fn plan(s: &Settings, rate: f64, hours: f64) -> Plan {
    let mut rng = Rng(s.f("seed") as u64);
    let (areas, per_area, keys) = (s.n("areas"), s.n("files_per_area"), s.n("keys_per_file"));
    let files = areas * per_area;
    // The tests.
    let (mut tests, mut infos) = (vec![], vec![]);
    let mut order: Vec<usize> = (0..files).collect();
    rng.shuffle(&mut order);
    let mut free = order.into_iter();
    for i in 0..s.n("own_tests") + s.n("cross_tests") + s.n("pair_tests") {
        let (name, files, limit, sum) = if i < s.n("own_tests") {
            let area = i % areas;
            (format!("own_{i}"), (0..per_area).map(|f| area * per_area + f).collect::<Vec<_>>(), LIMIT_OWN, false)
        } else if i < s.n("own_tests") + s.n("cross_tests") {
            (format!("elsewhere_{i}"), free.by_ref().take(s.n("files_per_cross_test")).collect(), LIMIT_ELSEWHERE, false)
        } else {
            (format!("pair_{i}"), free.by_ref().take(2).collect(), LIMIT_PAIR, true)
        };
        assert!(!files.is_empty() && (!sum || files.len() == 2), "too few files for the tests asked");
        let mut says = vec![];
        for &f in &files {
            if limit == LIMIT_ELSEWHERE && rng.unit() * 100.0 < s.f("hidden_reach_pct") {
                continue; // this test reads more than it says
            }
            says.push(f);
        }
        let reads = says.iter().map(|&f| path_of(s, f)).collect();
        // Costs lie far apart, as real ones do: a few long tests hold most of the time.
        infos.push(TestInfo { name, part: part_of(s, files[0]), reads, core_s: (-2.0 * (1.0 - rng.unit()).ln()).exp().min(1e3) });
        tests.push(Test { files, says, limit, sum, fails_pct: 0.0 });
    }
    // Bring the costs to the total asked, none above the longest allowed.
    let longest = s.f("test_longest_core_s");
    assert!(longest * tests.len() as f64 >= s.f("tests_core_s"), "test_longest_core_s is too low for tests_core_s");
    for _ in 0..200 {
        let sum: f64 = infos.iter().map(|t| t.core_s).sum();
        for t in &mut infos {
            t.core_s = (t.core_s * s.f("tests_core_s") / sum).min(longest);
        }
    }
    let mut who: Vec<usize> = (0..tests.len()).collect();
    rng.shuffle(&mut who);
    for &t in who.iter().take(s.n("flaky_tests")) {
        tests[t].fails_pct = s.f("flaky_fail_pct");
    }
    // The changes: when, and which are bad.
    let count = (rate * hours).round() as usize;
    let mut at = 0.0;
    let mut changes: Vec<Planned> = (0..count)
        .map(|_| {
            at += -(1.0 - rng.unit()).ln() * 3600.0 / rate;
            Planned { at, kind: Kind::Good, fault: None, edits: vec![], follows: None, built_on: None, appends: false, beside: None, wide: false }
        })
        .collect();
    let bad = (count as f64 * s.f("bad_pct") / 100.0).round();
    let weights = [(Kind::Own, "weight_own"), (Kind::Elsewhere, "weight_elsewhere"), (Kind::Pair, "weight_pair"), (Kind::Twin, "weight_twin"), (Kind::Compile, "weight_compile"), (Kind::Conflict, "weight_conflict"), (Kind::Sometimes, "weight_sometimes")];
    let total: f64 = weights.iter().map(|w| s.f(w.1)).sum();
    let mut kinds = vec![];
    let mut carried = 0.0;
    for (kind, w) in weights {
        carried += bad * s.f(w) / total;
        while kinds.len() < carried.round() as usize {
            kinds.push(kind);
        }
    }
    kinds.extend(vec![Kind::Unseen; (count as f64 * s.f("unseen_pct") / 100.0).ceil() as usize]);
    kinds.extend(vec![Kind::Shipped; s.n("shipped_faults")]);
    let mut rest: Vec<usize> = free.collect(); // files only an own test reads
    let mut pairs: Vec<usize> = (0..tests.len()).filter(|&t| tests[t].sum).collect();
    rng.shuffle(&mut pairs);
    rng.shuffle(&mut kinds);
    let open: Vec<usize> = (0..tests.len()).filter(|&t| tests[t].limit == LIMIT_ELSEWHERE).flat_map(|t| tests[t].files.clone()).collect();
    assert!(count * 3 < files * keys, "too few keys: areas, files_per_area, keys_per_file");
    let mut used = vec![0usize; files];
    // A key is used once, so no two innocent changes ever clash; a full file passes on to the next.
    let mut next_key = |f: usize| {
        let f = (f..files).chain(0..f).find(|&f| used[f] < keys).expect("a free key");
        used[f] += 1;
        Key { file: f, key: used[f] - 1 }
    };
    let mut slots: Vec<usize> = (0..count.saturating_sub(7)).collect();
    rng.shuffle(&mut slots);
    let mut slots = slots.into_iter();
    let mut faults = vec![];
    for mut kind in kinds {
        let id = faults.len();
        let pair = if kind == Kind::Pair { pairs.pop() } else { None };
        if kind == Kind::Pair && pair.is_none() {
            kind = Kind::Own; // more pairs than pair tests: a pair test is used once, so that one fault never hides another
        }
        // A fault in two changes takes a second place close behind the first.
        let two = matches!(kind, Kind::Pair | Kind::Twin | Kind::Compile | Kind::Conflict);
        let Some((i, j)) = slots.by_ref().find_map(|i| {
            // Between two causes of one red stands at least one innocent.
            let j = i + if kind == Kind::Twin { 2 + rng.below(4) } else { 1 + rng.below(5) };
            (changes[i].edits.is_empty() && (!two || changes[j].edits.is_empty())).then_some((i, j))
        }) else {
            break;
        };
        match kind {
            Kind::Own => changes[i].edits.push((next_key(rng.below(files)), BREAKS_OWN)),
            Kind::Elsewhere => changes[i].edits.push((next_key(open[rng.below(open.len())]), BREAKS_ELSEWHERE)),
            Kind::Pair => {
                let f = &tests[pair.expect("a pair test")].files;
                changes[i].edits.push((next_key(f[0]), BREAKS_PAIR));
                changes[j].edits.push((next_key(f[1]), BREAKS_PAIR));
            }
            Kind::Twin => {
                let area = rng.below(areas) * per_area;
                changes[i].edits.push((next_key(area), BREAKS_OWN));
                changes[j].edits.push((next_key(area + (per_area - 1).min(1)), BREAKS_OWN));
            }
            Kind::Compile => {
                let f = rng.below(files);
                let first = next_key(f);
                let second = next_key(first.file);
                changes[i].edits.push((first, 1));
                changes[j].edits.push((second, 1));
            }
            Kind::Conflict => {
                let key = next_key(rng.below(files));
                changes[i].edits.push((key, 1 + rng.next() % GOOD_MAX));
                changes[j].edits.push((key, 1 + rng.next() % GOOD_MAX));
                changes[j].beside = Some(i);
            }
            Kind::Sometimes => changes[i].edits.push((next_key(rest.pop().expect("a file only an own test reads")), BREAKS_SOMETIMES)),
            Kind::Unseen | Kind::Shipped => changes[i].edits.push((next_key(rng.below(files)), 1 + rng.next() % GOOD_MAX)),
            Kind::Good => unreachable!(),
        }
        for c in if two { vec![i, j] } else { vec![i] } {
            changes[c].kind = kind;
            changes[c].fault = Some(id);
        }
        faults.push(kind);
        if kind == Kind::Twin {
            changes[j].fault = Some(id + 1);
            faults.push(kind);
        }
    }
    changes[count / 2].appends = true;
    let mut followed = HashSet::new();
    for i in 0..count {
        if !changes[i].edits.is_empty() {
            continue;
        }
        let n = 1 + usize::from(rng.unit() * 100.0 < s.f("two_files_pct"));
        for _ in 0..n {
            let edit = (next_key(rng.below(files)), 1 + rng.next() % GOOD_MAX);
            changes[i].edits.push(edit);
        }
        changes[i].appends |= rng.unit() * 100.0 < s.f("append_pct");
        let old = changes[i].at - s.f("author_min") * 90.0; // on main for half an author's time before this one began
        let before = changes[..i].iter().take_while(|c| c.at < old).count();
        let draw = rng.unit() * 100.0;
        if draw < s.f("follow_on_pct") && before > 0 {
            let p = before - 1 - rng.below(before.min(20));
            if !matches!(changes[p].kind, Kind::Conflict | Kind::Compile) && followed.insert(p) {
                changes[i].follows = Some(p);
            }
        } else if draw >= 100.0 - s.f("built_on_pct") && i > 0 {
            let p = i - 1 - rng.below(i.min(5));
            changes[i].built_on = (changes[p].kind != Kind::Conflict).then_some(p);
        }
    }
    if let Some(c) = changes.iter_mut().find(|c| c.kind == Kind::Good && c.follows.is_none()) {
        c.edits[0].0 = next_key(0);
    }
    // The first good change that stands alone after that minute; the others stay as they are without it.
    let wide_at = s.f("wide_at_min") * 60.0;
    let stood_on: HashSet<usize> = changes.iter().flat_map(|c| [c.follows, c.built_on, c.beside]).flatten().collect();
    let alone = |(i, c): &(usize, &mut Planned)| c.at >= wide_at && c.kind == Kind::Good && c.follows.is_none() && c.built_on.is_none() && !c.appends && !stood_on.contains(i);
    if let Some((_, c)) = changes.iter_mut().enumerate().find(|x| wide_at > 0.0 && alone(x)) {
        let (from, wide) = (c.edits[0].0.file / per_area, s.n("wide_parts"));
        c.edits.truncate(1);
        c.edits.extend((1..wide).map(|k| (next_key((from + k * areas / wide) % areas * per_area), 1 + k as u64)));
        c.wide = true;
    }
    Plan { changes, faults, infos, tests }
}

fn seed_repo(s: &Settings, p: &Plan, repo: &Path) -> String {
    std::fs::create_dir_all(repo).expect("the toy's folder");
    git(repo, &["init", "-q", "--bare", "-b", "main"]);
    git(repo, &["config", "gc.auto", "0"]);
    let mut stream = String::from("commit refs/heads/main\ncommitter toy <toy@example.invalid> 1700000000 +0000\ndata 4\nseed\n");
    let mut put = |path: &str, body: &str| stream += &format!("M 100644 inline {}\ndata {}\n{body}\n", quoted(path), body.len());
    for f in 0..s.n("areas") * s.n("files_per_area") {
        let mark = text(file_kind(s, f), "comment");
        let body: String = names(s).iter().map(|k| format!("{mark} [{k}]\n{}\n{}\n\n", define(s, f, k, 100, "seed"), note(s, f, k, "seed"))).collect();
        put(&path_of(s, f), &body);
    }
    put(APPENDED, "seed\n");
    put(".gitattributes", &format!("{APPENDED} merge=union\n"));
    // A part a line: its folder, and the folders its tests say they read from.
    let mut parts: std::collections::BTreeMap<String, BTreeSet<String>> = (0..s.n("areas")).map(|a| (part_of(s, a * s.n("files_per_area")), BTreeSet::new())).collect();
    for (t, i) in p.tests.iter().zip(&p.infos) {
        parts.entry(i.part.clone()).or_default().extend(t.says.iter().map(|&f| part_of(s, f)).filter(|q| *q != i.part));
    }
    put("tests/parts", &parts.iter().map(|(p, on)| [vec![p.clone()], on.iter().cloned().collect()].concat().join(" ") + "\n").collect::<String>());
    let cases: Vec<Value> = p.tests.iter().zip(&p.infos).map(|(t, i)| {
        json!({"name": i.name, "files": t.files.iter().map(|&f| path_of(s, f)).collect::<Vec<_>>(), "limit": t.limit, "sum": t.sum})
    }).collect();
    put("tests/cases.json", &serde_json::to_string_pretty(&cases).expect("cases"));
    put(GUARDED, "seed\n");
    put("tests/run.py", include_str!("run_tests.py"));
    fast_import(repo, &stream);
    git(repo, &["rev-parse", "main"])
}
/// Writes a commit for an author, and answers what the stream asked for. No sync to disk: that is not the engine's work.
pub(crate) fn fast_import(repo: &Path, text: &str) -> String {
    let mut p = git_command(repo).args(["-c", "core.fsync=none", "fast-import", "--quiet", "--force"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("fast-import");
    p.stdin.take().unwrap().write_all(text.as_bytes()).expect("fast-import reads");
    let out = p.wait_with_output().expect("fast-import ends");
    assert!(out.status.success(), "fast-import failed");
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

// ---- the world the engine runs in ----
struct Job {
    rank: u8,
    seq: u64,
    ask: Ask,
    /// Boxes that may not answer it.
    not_on: BTreeSet<String>,
    core_s: f64,
    asked: f64,
    /// None: one core's share of building the tree of `ask`.
    tell: Option<Sender<Proof>>,
    /// Set: whoever asked wants no more of it begun.
    off: Option<Arc<AtomicBool>>,
}
/// A tree is built once, on several cores; the tests asked on it wait for that.
#[derive(Default)]
struct Build {
    shares_left: usize,
    waiting: Vec<Job>,
}
impl PartialEq for Job {
    fn eq(&self, o: &Self) -> bool {
        self.seq == o.seq
    }
}
impl Eq for Job {}
impl PartialOrd for Job {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Job {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (o.rank, o.seq).cmp(&(self.rank, self.seq))
    }
}
#[derive(Default)]
struct Books {
    seq: u64,
    asked: HashMap<usize, u64>,
    test_runs: u64,
    checks: u64,
    builds: u64,
    hunt_builds: u64,
    /// Core seconds by what they were spent on, in the order of `SPENT`.
    core_s: [f64; 5],
    /// Seconds jobs held a core, asked and really taken: apart, the board itself is slow.
    held: (f64, f64),
    /// By rank: jobs started, seconds they stood in the queue for a core, and the longest of these.
    queued: [(u64, f64, f64); 5],
}
/// The type check and secret scan; building the newest head; the chosen tests; the standing run; the hunt with its builds.
const SPENT: [&str; 5] = ["check", "build", "chosen", "behind", "hunt"];
type Spell = (String, f64, f64, f64);
/// One trouble of a run, in the world's seconds. Without one, all of it is never.
struct Trouble {
    name: String,
    /// The part it stops, if it stops one.
    stops: String,
    from: f64,
    to: f64,
    /// Boxes full: so many cores are left for the time of the trouble.
    cores: usize,
    /// A red from a full box, for the time of the trouble, in percent of the runs.
    box_red_pct: f64,
    /// One box where every test is red for the time of the trouble.
    red_box: Option<usize>,
    /// What all tests use is down on every box: for so many seconds, once in so many.
    down: (f64, f64),
}
impl Trouble {
    fn read(s: &Settings) -> Self {
        let name = s.0["trouble"].as_str().unwrap_or("").to_string();
        let t = &s.0["troubles"][&name];
        let f = |k: &str, or: f64| t[k].as_f64().unwrap_or(or);
        let from = f("at_min", f64::INFINITY) * 60.0;
        Trouble { stops: t["stops"].as_str().unwrap_or("").into(), from, to: from + f("minutes", f64::INFINITY) * 60.0, cores: f("cores", usize::MAX as f64) as usize, box_red_pct: f("box_red_pct", 0.0), red_box: t["red_box"].as_u64().map(|b| b as usize), down: (f("down_s", 0.0), f("down_every_s", 1.0)), name }
    }
    fn on(&self, now: f64) -> bool {
        self.from <= now && now < self.to
    }
    /// Whether a test that runs on this box now is red whatever it reads.
    fn red(&self, now: f64, on: usize) -> bool {
        self.on(now) && (self.red_box == Some(on) || (now - self.from) % self.down.1 < self.down.0)
    }
}
struct Toy {
    repo: PathBuf,
    scale: f64,
    /// Set when the first authors have written; until then it is second 0.
    start: OnceLock<Instant>,
    /// The second the clock starts at: 0, but where a second program goes on.
    from: f64,
    seed: u64,
    tests: Vec<Test>,
    known: Vec<Known>,
    index: HashMap<TestId, usize>,
    paths: Vec<String>,
    parts: Vec<String>,
    /// The type check: its cost, whether the language has one that sees a name defined twice, and the files where the
    /// plan can bring that about (reading all of them for each check would cost real time for nothing).
    check_core_s: f64,
    /// The parts of the wide change, and what a check of all of them costs.
    wide: (BTreeSet<String>, f64),
    check_sees: bool,
    check_files: Vec<usize>,
    /// Whether the check also builds what ships, without the tests; and the changes that do not build so, with their file.
    check_ships: bool,
    shipped: Vec<(usize, String)>,
    secrets_core_s: f64,
    /// What one more tree costs to build, and on how many cores at once.
    build_core_s: f64,
    hunt_build_core_s: f64,
    build_cores: usize,
    builds: Mutex<HashMap<Oid, Build>>,
    /// The cores belong to so many boxes, and a proof names its box.
    boxes: usize,
    lost_pct: f64,
    sometimes_pct: f64,
    /// Whether a listing knows every file a test reads, as one that watches it run does, or only those it says.
    listing_sees_all: bool,
    /// What a test reads holds every file, as where any file outside its part may matter: each landing changes it for all.
    reads_every_file: bool,
    readers: Vec<Mutex<Reader>>,
    queue: Mutex<BinaryHeap<Job>>,
    wake: Condvar,
    books: Mutex<Books>,
    /// The heads of main as a watcher of the ref saw them, and when: no engine can say otherwise.
    seen: Mutex<Vec<(String, f64)>>,
    rows: std::sync::RwLock<Rows>,
    /// The log's file, where a trouble restarts the engine: it comes back with what the disk holds.
    log_file: Option<PathBuf>,
    trouble: Trouble,
    /// Per change the file of its first line and a name there that no change uses; and the good edits raced in.
    race_at: Vec<Option<(usize, String)>>,
    raced: Mutex<Vec<(usize, String)>>,
    over: AtomicBool,
}
impl Toy {
    fn now(&self) -> f64 {
        self.from + self.start.get().map_or(0.0, |s| s.elapsed().as_secs_f64() * self.scale)
    }
    fn is_over(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }
    /// Sleeps that many of the world's seconds, or until the run is over.
    fn pause(&self, seconds: f64) {
        let until = Instant::now() + Duration::from_secs_f64(seconds.max(0.0) / self.scale);
        while !self.is_over() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
    fn head(&self) -> String {
        std::fs::read_to_string(self.repo.join("refs/heads/main")).expect("main").trim_end().to_string()
    }
    fn read(&self, commit: &str, file: usize) -> String {
        self.readers[file % self.readers.len()].lock().unwrap().read(commit, &self.paths[file])
    }
    /// The type check of these parts (areas), or of all.
    fn builds(&self, commit: &str, parts: Option<&BTreeSet<String>>) -> bool {
        let asked = |f: usize| parts.is_none_or(|p| p.contains(&self.parts[f]));
        !self.check_sees || !self.check_files.iter().any(|&f| asked(f) && defined_twice(&self.read(commit, f)))
    }
    /// A digest of what a listing knows the test reads.
    fn digest(&self, test: usize, tree: &str, body: &mut dyn FnMut(usize) -> String) -> String {
        let mut digest = DefaultHasher::new();
        if self.reads_every_file {
            tree.hash(&mut digest);
        }
        test.hash(&mut digest);
        (if self.listing_sees_all { &self.tests[test].files } else { &self.tests[test].says }).iter().for_each(|&f| body(f).hash(&mut digest));
        format!("{:016x}", digest.finish())
    }
    /// The test really reads the tree of that commit: (green, sure of it).
    fn holds(&self, commit: &str, test: usize) -> (bool, bool) {
        let t = &self.tests[test];
        let bodies: Vec<String> = t.files.iter().map(|&f| self.read(commit, f)).collect();
        let tops: Vec<u64> = bodies.iter().map(|b| if defined_twice(b) { LIMIT_OWN * 9 } else { values(b).iter().map(|v| v.1).max().unwrap_or(LIMIT_OWN * 9) }).collect();
        let most = tops.iter().copied().max().unwrap_or(0);
        let green = if t.sum { tops.iter().sum::<u64>() <= t.limit } else { most <= t.limit };
        (green, t.limit != LIMIT_OWN || most <= UNSURE_OVER)
    }
    fn answer(&self, ask: &Ask, on: usize) -> (Answer, Option<String>) {
        let commit = ask.place.commit.as_str();
        let of = |green| if green { Answer::Passed } else { Answer::Failed };
        let nth = {
            let mut b = self.books.lock().unwrap();
            let n = b.asked.entry(self.test_of(ask).unwrap_or(usize::MAX)).or_default();
            *n += 1;
            *n
        };
        let mut chance = Rng(self.seed ^ (self.test_of(ask).unwrap_or(0xffff) as u64) << 40 ^ nth);
        if chance.unit() * 100.0 < self.lost_pct {
            return (Answer::NotAnswered("the box is gone".into()), None);
        }
        match &ask.check {
            Check::Secrets | Check::Lints => (Answer::Passed, None),
            Check::Types(parts) => {
                let ships = !self.check_ships || !self.shipped.iter().any(|(f, by)| parts.contains(&self.parts[*f]) && self.read(commit, *f).contains(by));
                (of(ships && self.builds(commit, Some(parts))), None)
            }
            Check::Test(id) => {
                let Some(&t) = self.index.get(id) else { return (Answer::NotAnswered(format!("no test {id}")), None) };
                let (green, sure) = self.holds(commit, t);
                let digest = self.digest(t, ask.place.tree.as_str(), &mut |f| self.read(commit, f));
                // A flaky test fails now and then, and so does a sound one on a change that is bad only now and then.
                let full = if self.trouble.on(self.now()) { self.trouble.box_red_pct } else { 0.0 };
                let fails = self.tests[t].fails_pct + full + if sure { 0.0 } else { self.sometimes_pct };
                (of(green && !self.trouble.red(self.now(), on) && chance.unit() * 100.0 >= fails), Some(digest))
            }
        }
    }
    fn test_of(&self, ask: &Ask) -> Option<usize> {
        if let Check::Test(id) = &ask.check { self.index.get(id).copied() } else { None }
    }
    fn core(&self, nth: usize) {
        let name = format!("box{}", nth % self.boxes);
        loop {
            let job = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if self.is_over() {
                        return;
                    }
                    if nth >= self.trouble.cores && self.trouble.on(self.now()) {
                        drop(q);
                        std::thread::sleep(Duration::from_millis(20));
                        q = self.queue.lock().unwrap();
                        continue;
                    }
                    let refused: Vec<Job> = std::iter::from_fn(|| if q.peek().is_some_and(|j| j.not_on.contains(&name)) { q.pop() } else { None }).collect();
                    let mine = q.pop();
                    let left = !refused.is_empty();
                    q.extend(refused);
                    if let Some(j) = mine {
                        if j.off.as_ref().is_some_and(|off| off.load(Ordering::SeqCst)) {
                            continue;
                        }
                        break j;
                    }
                    if left {
                        // For another box: the call may have reached only this one.
                        self.wake.notify_one();
                    }
                    // Now and then it looks by itself: a core that a trouble held back missed the call.
                    q = self.wake.wait_timeout(q, Duration::from_millis(200)).unwrap().0;
                }
            };
            let (began, at) = (Instant::now(), self.now_ms());
            let wall = job.ask.wall_ms as f64 / 1000.0;
            let spent = job.core_s.min(wall);
            {
                let mut b = self.books.lock().unwrap();
                let on = match (job.ask.why, &job.ask.check) {
                    (For::Blame, _) => 4,
                    _ if job.tell.is_none() => 1,
                    (_, Check::Secrets | Check::Types(_)) => 0,
                    (For::Out | For::Door | For::Guarded | For::Chosen, _) => 2,
                    (For::Main | For::Behind | For::Try, _) => 3,
                };
                b.core_s[on] += spent;
                let stood = self.now() - job.asked;
                let q = &mut b.queued[usize::from(job.rank).min(4)];
                *q = (q.0 + 1, q.1 + stood, q.2.max(stood));
                if job.tell.is_some() {
                    *(if matches!(job.ask.check, Check::Test(_)) { &mut b.test_runs } else { &mut b.checks }) += 1;
                }
            }
            let Some(tell) = job.tell else {
                self.pause(spent);
                self.built(&job.ask.place.tree);
                continue;
            };
            let (mut answer, inputs) = self.answer(&job.ask, nth % self.boxes);
            if job.core_s > wall {
                answer = Answer::NotAnswered("over its wall".into());
            }
            self.pause(spent - began.elapsed().as_secs_f64() * self.scale);
            if self.is_over() {
                return;
            }
            {
                let mut b = self.books.lock().unwrap();
                b.held.0 += spent;
                b.held.1 += began.elapsed().as_secs_f64() * self.scale;
            }
            let (check, place) = (job.ask.check, job.ask.place);
            let core_ms = (spent * 1000.0) as u64;
            let said = if answer == Answer::Failed { self.said(&check, &place, job.seq) } else { None };
            let _ = tell.send(Proof { check, place, answer, inputs: inputs.map(Into::into), runner: name.clone(), job: said.unwrap_or_else(|| format!("j{}", job.seq)), started_ms: at, ended_ms: self.now_ms(), core_ms , tests_ms: 0 });
        }
    }
    /// A red type check says each file and name, as a compiler does, in a file that is named as the job, as the rooms do.
    fn said(&self, check: &Check, place: &Place, seq: u64) -> Option<String> {
        let Check::Types(parts) = check else { return None };
        let mut said = String::new();
        for &f in self.check_files.iter().filter(|&&f| parts.contains(&self.parts[f])) {
            let body = self.read(place.commit.as_str(), f);
            let mut seen = HashSet::new();
            values(&body).iter().filter(|(k, _)| !seen.insert(*k)).for_each(|(k, _)| said += &format!("{}:1:1: error[E0428]: the name `{k}` is defined multiple times\n", self.paths[f]));
        }
        let to = self.repo.join(format!("said-j{seq}.txt"));
        std::fs::write(&to, said).expect("the toy keeps what a check said");
        Some(to.display().to_string())
    }
    fn built(&self, tree: &Oid) {
        let mut builds = self.builds.lock().unwrap();
        let Some(b) = builds.get_mut(tree) else { return };
        b.shares_left -= 1;
        if b.shares_left == 0 {
            let ready = std::mem::take(&mut b.waiting);
            drop(builds);
            ready.into_iter().for_each(|j| self.push(j));
        }
    }
    fn push(&self, job: Job) {
        let mut q = self.queue.lock().unwrap();
        if !self.is_over() {
            q.push(job);
            self.wake.notify_one();
        }
    }
    /// Starts the build of this place's tree unless somebody did: true when it stands. `after` runs once it does.
    fn build(&self, ask: &Ask, rank: u8, after: Option<Job>) -> bool {
        let mut builds = self.builds.lock().unwrap();
        if self.build_core_s <= 0.0 || builds.get(&ask.place.tree).is_some_and(|b| b.shares_left == 0) {
            drop(builds);
            after.into_iter().for_each(|j| self.push(j));
            return true;
        }
        if self.is_over() {
            return false;
        }
        let fresh = !builds.contains_key(&ask.place.tree);
        let b = builds.entry(ask.place.tree.clone()).or_insert_with(|| Build { shares_left: self.build_cores, waiting: vec![] });
        b.waiting.extend(after);
        drop(builds);
        if fresh {
            // A hunt builds the test programs of its own test's part only.
            let core_s = if ask.why == For::Blame { self.hunt_build_core_s } else { self.build_core_s };
            let mut b = self.books.lock().unwrap();
            *(if ask.why == For::Blame { &mut b.hunt_builds } else { &mut b.builds }) += 1;
            drop(b);
            for _ in 0..self.build_cores {
                self.push(Job { rank, seq: self.next(), ask: ask.clone(), not_on: BTreeSet::new(), core_s: core_s / self.build_cores as f64, asked: self.now(), tell: None, off: None });
            }
        }
        false
    }
    fn next(&self) -> u64 {
        let mut b = self.books.lock().unwrap();
        b.seq += 1;
        b.seq
    }
    fn end(&self) {
        let mut builds = self.builds.lock().unwrap();
        let mut q = self.queue.lock().unwrap();
        self.over.store(true, Ordering::SeqCst);
        q.clear();
        builds.clear();
        self.wake.notify_all();
    }
    /// Sees every head of main, from outside.
    fn watch(&self) {
        while !self.is_over() {
            let head = self.head();
            let mut seen = self.seen.lock().unwrap();
            if seen.last().is_none_or(|s| s.0 != head) {
                seen.push((head, self.now()));
            }
            drop(seen);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    /// Every minute: which parts the log shows as silent. Answers each spell: the part, its first and its last minute, and
    /// since when it owed something. A part that is stopped while it has nothing to do owes nothing yet.
    fn silences(&self) -> Vec<Spell> {
        let mut spells: Vec<Spell> = vec![];
        while !self.is_over() {
            let rows = Log::after(self, 0, usize::MAX).expect("the log reads");
            let now = self.now() / 60.0;
            for s in watch::silent(&rows, self.now_ms(), watch::SILENT_MS) {
                match spells.iter_mut().rev().find(|x| x.0 == s.part && now - x.2 < 3.0) {
                    Some(x) => x.2 = now,
                    None => spells.push((s.part.into(), now, now, s.since_ms as f64 / 60_000.0)),
                }
            }
            self.pause(60.0);
        }
        spells
    }
    /// Somebody else pushes to main, outside the engine, at these times.
    fn outside(&self, times: &[f64]) {
        for (n, at) in times.iter().enumerate() {
            self.pause(at - self.now());
            while !self.is_over() {
                let (head, body) = (self.head(), format!("push {n}\n"));
                fast_import(&self.repo, &format!("commit refs/toy/outside\ncommitter toy <toy@example.invalid> 1700000000 +0000\ndata 7\noutside\nfrom {head}\nM 100644 inline OUTSIDE.txt\ndata {}\n{body}\n", body.len()));
                let new = git(&self.repo, &["rev-parse", "refs/toy/outside"]);
                if git_try(&self.repo, &["update-ref", "refs/heads/main", &new, &head]).is_some() {
                    break;
                }
            }
        }
    }
    /// A change no test sees is seen by somebody some minutes after it is on main, and named. Answers when each was.
    fn is_wide(&self, parts: &BTreeSet<String>) -> bool {
        !self.wide.0.is_empty() && self.wide.0.is_subset(parts)
    }
    fn alarms(&self, changes: &[Planned], after: f64, post: &Post) -> HashMap<usize, f64> {
        let mut said: HashMap<usize, f64> = HashMap::new();
        for (o, at) in &post.to.lock().unwrap().1 {
            if let Order::Alarm(c, _) = o {
                said.extend((0..changes.len()).find(|&i| name_of(i) == c.0).map(|i| (i, *at)));
            }
        }
        let mut open: Vec<(usize, Option<f64>)> = (0..changes.len()).filter(|&c| changes[c].kind == Kind::Unseen && !said.contains_key(&c)).map(|c| (c, None)).collect();
        while !self.is_over() && !open.is_empty() {
            let (head, now) = (self.head(), self.now());
            open.retain_mut(|(c, landed)| {
                if landed.is_none() && changes[*c].at <= now && self.read(&head, changes[*c].edits[0].0.file).contains(&format!(" {}\n", name_of(*c))) {
                    *landed = Some(now);
                }
                if landed.is_none_or(|l| now < l + after) {
                    return true;
                }
                let seen = TestId::try_from(["alarm".to_string(), "live".to_string(), name_of(*c)]).expect("the alarm's name");
                said.insert(*c, now);
                post.send(Order::Alarm(ChangeId(name_of(*c)), seen), now);
                false
            });
            self.pause(15.0f64.max(self.scale / 20.0));
        }
        said
    }
}
impl Time for Toy {
    fn now_ms(&self) -> u64 {
        (self.now() * 1000.0) as u64
    }
}
impl Toy {
    /// Sends one job. It is not begun any more once it is `off`.
    fn send(&self, ask: &Ask, tell: Sender<Proof>, not_on: &BTreeSet<String>, off: Option<Arc<AtomicBool>>) {
        let core_s = match (&ask.check, self.test_of(ask)) {
            (Check::Secrets, _) => self.secrets_core_s,
            (_, Some(t)) => self.known[t].core_ms as f64 / 1000.0,
            (Check::Types(parts), _) if self.is_wide(parts) => self.wide.1,
            _ => self.check_core_s,
        };
        let rank = match ask.why {
            // Both before the door, as the rooms take them (src/far.rs).
            For::Out | For::Main => 0,
            For::Door | For::Guarded => 1,
            For::Blame => 2,
            For::Chosen => 3,
            For::Behind | For::Try => 4,
        };
        let job = Job { rank, seq: self.next(), ask: ask.clone(), not_on: not_on.clone(), core_s, asked: self.now(), tell: Some(tell), off };
        if matches!(ask.check, Check::Test(_)) {
            self.build(ask, rank, Some(job));
        } else {
            self.push(job);
        }
    }
}
impl Run for Toy {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        let heard: Vec<Receiver<Proof>> = asks
            .iter()
            .map(|ask| {
                let (tell, hear) = channel();
                self.send(ask, tell, not_on, None);
                hear
            })
            .collect();
        heard
            .into_iter()
            .zip(asks)
            .map(|(hear, ask)| {
                hear.recv().unwrap_or_else(|_| {
                    let (now, why) = (self.now_ms(), "the run is over".to_string());
                    Proof { check: ask.check.clone(), place: ask.place.clone(), answer: Answer::NotAnswered(why), inputs: None, runner: "toy".into(), job: "none".into(), started_ms: now, ended_ms: now, core_ms: 0 , tests_ms: 0 }
                })
            })
            .collect()
    }
}
/// Lists the tests of a head as a project does: the tree is built for it.
impl Shop for Toy {
    fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault> {
        let ask = Ask { check: Check::Secrets, place: place.clone(), why: For::Behind, change: None, wall_ms: u64::MAX };
        while !self.build(&ask, 4, None) {
            if self.is_over() {
                return Err(Fault("the run is over".into()));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut bodies: HashMap<usize, String> = HashMap::new();
        let mut body = |f: usize| bodies.entry(f).or_insert_with(|| self.read(place.commit.as_str(), f)).clone();
        Ok(self.known.iter().enumerate().map(|(t, k)| Listed { test: k.id.clone(), reads: Some(self.digest(t, place.tree.as_str(), &mut body).into()), danger: true, door: false }).collect())
    }
    /// Each answer as it comes, as the boxes of a real project hand them over.
    fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
        let ((tell, hear), off) = (channel(), Arc::new(AtomicBool::new(false)));
        asks.iter().for_each(|ask| self.send(ask, tell.clone(), &BTreeSet::new(), Some(off.clone())));
        drop(tell);
        for proof in hear {
            if !said(vec![proof]) {
                off.store(true, Ordering::SeqCst);
            }
        }
    }
}
/// The log, stamped with the scoreboard's own time.
impl Log for Toy {
    fn append(&self, _at_ms: u64, event: Event) -> Result<u64, Fault> {
        self.rows.read().unwrap().append(self.now_ms(), event)
    }
    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        self.rows.read().unwrap().after(seq, limit)
    }
}

/// What one life of the engine holds of the world. A killed one gets no answer any more and writes nothing: its last swap
/// of main stands there without a row, which is the worst moment to die in.
struct Hand<'a> {
    toy: &'a Toy,
    dies: bool,
    dead: AtomicBool,
    /// Set: the whole program ends at that moment, and another one goes on.
    leave: Option<&'a (dyn Fn() + Sync)>,
}
impl Hand<'_> {
    fn dead(&self) -> bool {
        // When that moment does not come for half an hour it dies all the same.
        if self.dies && self.toy.now() > self.toy.trouble.from + 1800.0 {
            self.dead.store(true, Ordering::SeqCst);
        }
        self.dead.load(Ordering::SeqCst)
    }
    fn gone(&self) -> bool {
        self.dead() || self.toy.is_over()
    }
    fn stopped(&self, part: &str) -> bool {
        self.toy.trouble.stops == part && self.toy.trouble.on(self.toy.now())
    }
    fn hang(&self) {
        while !self.gone() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Time for Hand<'_> {
    fn now_ms(&self) -> u64 {
        self.toy.now_ms()
    }
}
impl Run for Hand<'_> {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        if asks.iter().any(|a| a.why == For::Blame) && self.stopped("take out") {
            self.hang();
        }
        let mut proofs = self.toy.run_but(asks, not_on);
        if self.toy.trouble.name == "race" {
            self.race(asks);
        }
        if self.dead() {
            proofs.iter_mut().for_each(|p| p.answer = Answer::NotAnswered("the engine was killed".into()));
        }
        proofs
    }
}
impl Shop for Hand<'_> {
    fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault> {
        if self.stopped("behind") {
            self.hang();
        }
        self.toy.list(place)
    }
    fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
        self.toy.each(asks, &|mut some| {
            if self.dead() {
                some.iter_mut().for_each(|p| p.answer = Answer::NotAnswered("the engine was killed".into()));
            }
            said(some)
        });
    }
}
impl Log for Hand<'_> {
    fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
        let last_word = match &event {
            Event::Landed(l) => self.toy.trouble.name != "restart_in_removal" || l.undoes.is_some(),
            _ => false,
        };
        if self.dies && last_word && self.toy.now() >= self.toy.trouble.from {
            self.dead.store(true, Ordering::SeqCst);
            if let Some(leave) = self.leave {
                leave();
            }
        }
        if self.dead() {
            return Err(Fault("the engine was killed".into()));
        }
        let late = if self.toy.trouble.name == "late_green" { self.older_green(&event) } else { None };
        let seq = self.toy.append(at_ms, event)?;
        for p in late.iter().flat_map(|p| [p, p]) {
            self.toy.append(at_ms, Event::Answered(p.clone()))?;
        }
        Ok(seq)
    }
    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        self.toy.after(seq, limit)
    }
}
impl Hand<'_> {
    /// The green of an older head that comes in after this red of a newer one.
    fn older_green(&self, event: &Event) -> Option<Proof> {
        let Event::Answered(red) = event else { return None };
        if red.answer != Answer::Failed {
            return None;
        }
        self.toy.after(0, usize::MAX).ok()?.into_iter().rev().find_map(|e| match e.event.clone() {
            Event::Answered(p) if p.check == red.check && p.answer == Answer::Passed && p.place != red.place => Some(p),
            Event::PassedBatch(b) if b.place != red.place => b.proofs().find(|p| p.check == red.check),
            _ => None,
        })
    }
    /// A removal is proven and not yet on main: now somebody lands a good edit in the same file.
    fn race(&self, asks: &[Ask]) {
        let Some((c, on)) = asks.iter().find_map(|a| match (&a.check, &a.change) {
            (Check::Types(_), Some(c)) if c.0.contains(' ') => Some((c, &a.place.parent)),
            _ => None,
        }) else {
            return;
        };
        // A take-out has a name of its own, with the change it takes out as its last word.
        let c = ChangeId(c.0.rsplit(' ').next().unwrap_or_default().to_string());
        let Some((file, key)) = c.0.strip_prefix('c').and_then(|n| n.parse::<usize>().ok()).and_then(|n| self.toy.race_at.get(n)).and_then(Option::as_ref) else { return };
        let who = format!("r{}", &c.0[1..]);
        let onto = self.toy.head();
        let file = *file;
        let body = self.toy.read(&onto, file);
        if onto != on.as_str() || !body.contains(&format!(" {}\n", c.0)) || body.contains(&format!(" {who}\n")) {
            return; // no removal of a change that is on main, or raced already
        }
        let line = body.lines().find(|l| l.contains(key.as_str()) && l.ends_with(" seed") && !l.contains(" note ")).expect("a line nobody uses");
        let new = body.replacen(&format!("{line}\n"), &format!("{} {who}\n", line.strip_suffix(" seed").expect("a seed line")), 1);
        let path = quoted(&self.toy.paths[file]);
        let stream = format!("commit refs/toy/race\nmark :1\ncommitter toy <toy@example.invalid> 1700000000 +0000\ndata 4\nrace\nfrom {onto}\nM 100644 inline {path}\ndata {}\n{new}\nget-mark :1\n", new.len());
        let commit = fast_import(&self.toy.repo, &stream);
        if git_try(&self.toy.repo, &["update-ref", "refs/heads/main", &commit, &onto]).is_some() {
            self.toy.raced.lock().unwrap().push((file, who));
        }
    }
}
type Orders = (Option<Sender<Order>>, Vec<(Order, f64)>);
/// The way of the orders to the engine. An engine that comes back gets again what nobody has answered, as an author who
/// got no answer hands in again.
#[derive(Default)]
struct Post {
    /// The way to the engine, and every order so far with its time.
    to: Mutex<Orders>,
}
impl Post {
    fn send(&self, order: Order, now: f64) {
        let mut to = self.to.lock().unwrap();
        to.1.push((order.clone(), now));
        if let Some(tell) = &to.0 {
            let _ = tell.send(order);
        }
    }
    fn open(&self, rows: &[Entry]) -> Receiver<Order> {
        let (tell, hear) = channel();
        let mut to = self.to.lock().unwrap();
        let done: HashSet<&ChangeId> = rows.iter().filter_map(|e| match &e.event {
            Event::Landed(l) if l.undoes.is_none() => Some(&l.change),
            Event::Refused { change, .. } => Some(change),
            _ => None,
        }).collect();
        let out: HashSet<&ChangeId> = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { l.undoes.as_ref() } else { None }).collect();
        for (o, _) in &to.1 {
            let open = match o {
                Order::Enter(c) => !done.contains(&c.id),
                Order::Alarm(c, _) => !out.contains(c),
            };
            if open {
                let _ = tell.send(o.clone());
            }
        }
        to.0 = Some(tell);
        hear
    }
}
/// What the first program leaves for the second, beside the repository and the log. The world only: the engine has the log.
#[derive(serde::Serialize, serde::Deserialize)]
struct Left {
    commit: String,
    now: f64,
    seen: Vec<(String, f64)>,
    entered: Vec<(Change, f64)>,
    alarms: Vec<(ChangeId, TestId, f64)>,
    written: Vec<(usize, String, Change)>,
}
impl Left {
    fn file(dir: &Path) -> PathBuf {
        dir.join("left.json")
    }
    /// Writes it and ends this program on the spot: no thread of the engine is asked to stop.
    fn leave(dir: &Path, toy: &Toy, post: &Post, desk: &Desk) {
        let orders = post.to.lock().unwrap();
        let mut left = Left { commit: this_commit(), now: toy.now(), seen: toy.seen.lock().unwrap().clone(), entered: vec![], alarms: vec![], written: vec![] };
        for (o, at) in &orders.1 {
            match o {
                Order::Enter(c) => left.entered.push((c.clone(), *at)),
                Order::Alarm(c, t) => left.alarms.push((c.clone(), t.clone(), *at)),
            }
        }
        left.written = desk.written.iter().enumerate().filter_map(|(i, w)| w.get().map(|w| (i, w.0.clone(), w.1.clone()))).collect();
        std::fs::write(Self::file(dir), serde_json::to_vec(&left).expect("what is left")).expect("what is left is written");
        println!("LEFT at {:.1} min: the program ends inside a landing, {} orders so far", left.now / 60.0, orders.1.len());
        std::io::stdout().flush().expect("stdout");
        std::process::exit(0);
    }
}
/// The commit of the process that lands real changes, as the caller names it, and whether this program has exactly its engine:
/// the same tree of the crate's sources, so a commit that only changes the scoreboard is still that engine.
pub(crate) fn running() -> (Option<String>, Value) {
    let Ok(sha) = std::env::var("LAND_RUNNING") else { return (None, Value::Null) };
    let sources = |c: &str| git_try(Path::new("."), &["rev-parse", &format!("{c}:rust/crates/fleetd-land/src")]);
    let same = sources(&sha).zip(sources(&this_commit())).map(|(a, b)| a == b);
    (Some(sha), json!(same))
}
pub(crate) fn this_commit() -> String {
    std::env::var("LAND_COMMIT").ok().or_else(|| git_try(Path::new("."), &["rev-parse", "HEAD"])).unwrap_or_default()
}
/// Lets the engine live, and once more when it was killed.
fn live(engine: &dyn Engine, toy: &Toy, project: &Project, post: &Post, settings: &Value, leave: Option<&(dyn Fn() + Sync)>) {
    let mut dies = toy.trouble.name.starts_with("restart") && toy.from == 0.0;
    while !toy.is_over() {
        let hand = Hand { toy, dies, dead: AtomicBool::new(false), leave };
        let hear = post.open(&toy.after(0, usize::MAX).expect("the log reads"));
        let (over, stopped) = (|| hand.gone(), |part: &str| hand.stopped(part));
        std::thread::scope(|scope| {
            // The line of orders ends with this life, or an engine that reads it to its end would wait for ever.
            scope.spawn(|| {
                hand.hang();
                post.to.lock().unwrap().0 = None;
            });
            engine.run(&World { project, repo: &toy.repo, tests: &toy.known, run: &hand, shop: &hand, time: &hand, log: &hand, settings, stopped: &stopped, over: &over }, hear);
            assert!(hand.gone(), "the engine ended before the run did");
        });
        if !hand.dead() {
            return;
        }
        dies = false;
        let file = toy.log_file.as_deref().expect("a restart keeps its log in a file");
        let mut rows = toy.rows.write().unwrap();
        *rows = Rows::default(); // a dead process holds no file: the lock goes with it
        *rows = Rows::open(file).expect("the log on disk reads after a kill");
        drop(rows);
        eprintln!("{:>8} s: the engine was killed and starts again", toy.now() as u64);
    }
}

fn name_of(i: usize) -> String {
    format!("c{i:05}")
}

/// What the authors have written so far, by change: the main it stands on, and the change. The tip is known before the
/// hand-in, for an author begins some minutes earlier: so the board writes ahead and hands in on time.
struct Desk {
    written: Vec<OnceLock<(String, Change)>>,
    next: std::sync::atomic::AtomicUsize,
}
impl Desk {
    /// Waits for another author; none when the run is over first.
    fn of(&self, toy: &Toy, i: usize) -> Option<&(String, Change)> {
        while !toy.is_over() {
            if let Some(w) = self.written[i].get() {
                return Some(w);
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        None
    }
    /// One author after another, on this thread, up to change `to`.
    fn write(&self, s: &Settings, toy: &Toy, p: &Plan, writer: usize, to: usize) {
        loop {
            let i = self.next.load(Ordering::SeqCst);
            if i >= to || toy.is_over() {
                return;
            }
            if self.next.compare_exchange(i, i + 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() && self.written[i].get().is_none() {
                toy.pause(began(s, p, i) - toy.now());
                if let Some(w) = write_change(s, toy, p, i, self, writer) {
                    let _ = self.written[i].set(w);
                }
            }
        }
    }
}
fn began(s: &Settings, p: &Plan, i: usize) -> f64 {
    p.changes[i].at - s.f("author_min") * 60.0
}
/// The author: writes change `i` on the main of that moment, or on another's tip.
fn write_change(s: &Settings, toy: &Toy, p: &Plan, i: usize, desk: &Desk, writer: usize) -> Option<(String, Change)> {
    let c = &p.changes[i];
    let base = match (c.beside, c.built_on) {
        (Some(b), _) => desk.of(toy, b)?.0.clone(),
        (_, Some(b)) => desk.of(toy, b)?.1.tip.to_string(),
        _ => {
            let b = toy.seen.lock().unwrap();
            let n = b.iter().take_while(|x| x.1 <= began(s, p, i)).count();
            b[n.max(1) - 1].0.clone()
        }
    };
    let mut texts: HashMap<usize, String> = HashMap::new();
    let mut swap = |file: usize, old: &str, new: &[String]| {
        let text = texts.entry(file).or_insert_with(|| toy.read(&base, file));
        assert!(text.contains(old), "the author's line is not there: {old}");
        *text = text.replacen(old, &(new.join("\n") + "\n"), 1);
    };
    let id = name_of(i);
    let names = names(s);
    // Standing on an earlier change: the line right beside that one's, so taking that one out alone does not go.
    let below = c.follows.map(|f| (p.changes[f].edits[0].0, name_of(f))).filter(|(k, f)| toy.read(&base, k.file).contains(&format!(" {f}\n")));
    if let Some((k, _)) = below {
        let name = &names[k.key];
        swap(k.file, &(note(s, k.file, name, "seed") + "\n"), &[note(s, k.file, name, &id)]);
    } else {
        for (k, v) in &c.edits {
            let old = define(s, k.file, &names[k.key], 100, "seed");
            let new = if c.kind == Kind::Compile {
                vec![old.clone(), define(s, k.file, &format!("X{:05}", c.fault.unwrap_or(0)), *v, &id)]
            } else {
                vec![define(s, k.file, &names[k.key], *v, &id)]
            };
            swap(k.file, &(old + "\n"), &new);
        }
    }
    let mut stream = format!("commit refs/toy/writer{writer}\nmark :1\ncommitter toy <toy@example.invalid> 1700000000 +0000\ndata {}\n{id}\nfrom {base}\n", id.len());
    let mut put = |path: &str, body: &str| stream += &format!("M 100644 inline {}\ndata {}\n{body}\n", quoted(path), body.len());
    for (f, body) in &texts {
        put(&toy.paths[*f], body);
    }
    if c.appends {
        put(APPENDED, &(toy.readers[0].lock().unwrap().read(&base, APPENDED) + &format!("* {id}\n")));
    }
    if c.wide {
        put(GUARDED, &format!("{id} was here\n"));
    }
    stream += "get-mark :1\n";
    let commit = fast_import(&toy.repo, &stream);
    let change = Change {
        id: ChangeId(id),
        project: s.0["toy"].as_str().unwrap_or_default().into(),
        author: format!("author-{}", i % 40),
        author_family: "toy".into(),
        base: oid(&base),
        asked_at_ms: 0, // set at the hand-in
        read: c.wide.then(|| ReadFirst { family: "readers".into(), tip: oid(&commit) }),
        tip: oid(&commit),
        through: None,
        message: None,
        because: None,
        request: None,
        read_first: false, reader: None,
    };
    Some((base, change))
}

// ---- what main's own history says ----
#[derive(Default, Clone)]
struct Life {
    /// Spans of main's commits [from, to) in which the change was in; the last may be open.
    spans: Vec<(usize, Option<usize>)>,
}
impl Life {
    fn on(&self, head: usize) -> bool {
        self.spans.iter().any(|&(a, b)| a <= head && b.is_none_or(|b| head < b))
    }
    fn now(&self) -> bool {
        self.spans.last().is_some_and(|s| s.1.is_none())
    }
}
struct History {
    life: Vec<Life>,
    /// Main's first-parent line, oldest first, and when each commit was first seen on main.
    line: Vec<(String, f64)>,
    /// Conflict marks went into main.
    marks: bool,
    /// Every head the watcher saw stands on that line, in order: main was never moved aside.
    whole: bool,
    /// Changes on main whose appended line is not.
    torn: usize,
}
fn history(repo: &Path, changes: &[Planned], seen: &[(String, f64)]) -> History {
    let range = format!("{}..refs/heads/main", seen[0].0);
    let log = git(repo, &["log", "--reverse", "--first-parent", "-m", "-p", "-U0", "--no-color", "--no-renames", "--format=@%H", &range]);
    let count = changes.len();
    let mut life = vec![Life::default(); count];
    let (mut lines, mut appended) = (vec![0i32; count], vec![0i32; count]);
    let mut line = vec![(seen[0].0.clone(), f64::INFINITY)];
    let (mut in_list, mut marks) = (false, false);
    let mut touched: Vec<usize> = vec![];
    let settle = |touched: &mut Vec<usize>, life: &mut Vec<Life>, lines: &[i32], head: usize| {
        for c in touched.drain(..) {
            if lines[c] > 0 && !life[c].now() {
                life[c].spans.push((head, None));
            } else if lines[c] <= 0 && life[c].now() {
                life[c].spans.last_mut().unwrap().1 = Some(head);
            }
        }
    };
    for l in log.lines() {
        if let Some(sha) = l.strip_prefix('@').filter(|s| s.len() == 40) {
            settle(&mut touched, &mut life, &lines, line.len() - 1);
            line.push((sha.to_string(), f64::INFINITY));
        } else if l.starts_with("+++ ") || l.starts_with("--- ") {
            in_list = l.ends_with(APPENDED);
        } else if l.starts_with(['+', '-']) {
            marks |= l.starts_with("+<<<<<<<") || l.starts_with("+>>>>>>>");
            let who = l.rsplit(' ').next().and_then(|w| w.strip_prefix('c')).and_then(|n| n.parse::<usize>().ok()).filter(|&n| n < count);
            if let Some(n) = who {
                let by = if l.starts_with('+') { 1 } else { -1 };
                if in_list {
                    appended[n] += by;
                } else {
                    lines[n] += by;
                    touched.push(n);
                }
            }
        }
    }
    settle(&mut touched, &mut life, &lines, line.len() - 1);
    let place: HashMap<String, usize> = line.iter().enumerate().map(|(i, l)| (l.0.clone(), i)).collect();
    let places: Vec<Option<usize>> = seen.iter().map(|s| place.get(&s.0).copied()).collect();
    let whole = places.iter().all(Option::is_some) && places.windows(2).all(|w| w[0] < w[1]);
    let mut from = 0;
    for (at, s) in places.iter().zip(seen).filter_map(|(p, s)| Some(((*p)?, s))) {
        for l in line.iter_mut().take(at + 1).skip(from) {
            l.1 = s.1;
        }
        from = from.max(at + 1);
    }
    let torn = (0..count).filter(|&c| changes[c].appends && life[c].now() && appended[c] < 1).count();
    History { life, line, marks, whole, torn }
}

/// The toy's own way to run its tests, on the last main, against what the scoreboard answered for them: (agree, asked).
fn prove(s: &Settings, toy: &Toy, head: &str) -> (usize, usize) {
    let dir = toy.repo.join("proof");
    std::fs::create_dir_all(&dir).expect("the proof's folder");
    git(&toy.repo, &["--work-tree=proof", "read-tree", head]);
    git(&toy.repo, &["--work-tree=proof", "checkout-index", "-a", "-f"]);
    let command = toy_command(s);
    let out = Command::new(&command[0]).args(&command[1..]).current_dir(&dir).output().expect("the toy's test command starts");
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let builds = !said.contains("DOES NOT BUILD");
    if builds != toy.builds(head, None) {
        return (0, toy.tests.len());
    }
    if !builds {
        return (1, 1);
    }
    let answers: HashMap<&str, bool> = said.lines().filter_map(|l| l.split_once(' ')).map(|(n, a)| (n, a == "ok")).collect();
    let names: Vec<String> = toy.known.iter().map(|k| <[String; 3]>::from(k.id.clone())[2].clone()).collect();
    let agree = (0..toy.tests.len()).filter(|&t| answers.get(names[t].as_str()) == Some(&toy.holds(head, t).0)).count();
    if agree < toy.tests.len() {
        eprintln!("the toy's own tests disagree:\n{}", String::from_utf8_lossy(&out.stderr));
    }
    (agree, toy.tests.len())
}
fn toy_command(s: &Settings) -> Vec<String> {
    serde_json::from_value(s.toy()["test_command"].clone()).expect("test_command of the toy")
}

pub(crate) fn part(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() { f64::NAN } else { sorted[((sorted.len() as f64 * q) as usize).min(sorted.len() - 1)] }
}
/// CPU seconds of this process and of every child it has waited for (git, mostly), from /proc/self/stat.
fn cpu_used() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    stat.rsplit(')').next().unwrap_or("").split_whitespace().skip(11).take(4).filter_map(|n| n.parse::<f64>().ok()).sum::<f64>() / 100.0
}

fn run(s: &Settings, engine: &dyn Engine, rate: &str) -> Value {
    run_in(s, engine, rate, None)
}
/// `over`: the folder of a restart onto another version. What a first program left there is taken up; else this is the first.
fn run_in(s: &Settings, engine: &dyn Engine, rate: &str, over: Option<&Path>) -> Value {
    let left: Option<Left> = over.and_then(|d| std::fs::read(Left::file(d)).ok()).map(|t| serde_json::from_slice(&t).expect("what the first program left reads"));
    let rung = &s.0["rungs"][rate];
    let get = |i: usize| rung[i].as_f64().unwrap_or_else(|| panic!("no rung {rate} in the settings"));
    let (hours, settle_min, scale) = (get(0), get(1), get(2));
    let asked: f64 = rate.parse().expect("a rate an hour");
    let p = plan(s, asked, hours);
    let root = over.map_or_else(|| std::env::temp_dir().join(format!("land-scoreboard-{}-{rate}", std::process::id())), |d| d.join("toy"));
    let seed = left.as_ref().map_or_else(|| seed_repo(s, &p, &root), |l| l.seen[0].0.clone());
    let trouble = Trouble::read(s);
    let used: HashSet<Key> = p.changes.iter().flat_map(|c| c.edits.iter().map(|e| e.0)).collect();
    let race_at = p.changes.iter().map(|c| {
        let file = c.edits[0].0.file;
        // From the top of the file's free names, each change its own.
        let same = p.changes.iter().take_while(|x| x.at < c.at).filter(|x| x.edits[0].0.file == file).count();
        (0..s.n("keys_per_file")).rev().filter(|&key| !used.contains(&Key { file, key })).nth(same).map(|key| (file, format!("K{key:02}")))
    }).collect();
    let log_file = trouble.name.starts_with("restart").then(|| root.join("land.jsonl"));
    let known: Vec<Known> = p
        .infos
        .iter()
        .map(|i| Known {
            id: TestId::try_from([i.part.clone(), "tests/run.py".into(), i.name.clone()]).expect("a test's name"),
            reads: i.reads.clone(),
            core_ms: (i.core_s * 1000.0) as u64,
        })
        .collect();
    let toy = Toy {
        scale,
        start: OnceLock::new(),
        from: left.as_ref().map_or(0.0, |l| l.now),
        seed: s.f("seed") as u64,
        index: known.iter().enumerate().map(|(i, k)| (k.id.clone(), i)).collect(),
        known,
        tests: p.tests.iter().map(|t| Test { files: t.files.clone(), says: t.says.clone(), ..*t }).collect(),
        paths: (0..s.n("areas") * s.n("files_per_area")).map(|f| path_of(s, f)).collect(),
        parts: (0..s.n("areas") * s.n("files_per_area")).map(|f| part_of(s, f)).collect(),
        check_core_s: s.toy()["check_core_s"].as_f64().expect("check_core_s"),
        wide: (p.changes.iter().filter(|c| c.wide).flat_map(|c| c.edits.iter().map(|e| part_of(s, e.0.file))).collect(), s.f("wide_check_core_s")),
        check_sees: s.toy()["check_sees_a_name_defined_twice"] == true,
        check_ships: s.0["check_builds_what_ships"] == true,
        shipped: p.changes.iter().enumerate().filter(|(_, c)| c.kind == Kind::Shipped).map(|(i, c)| (c.edits[0].0.file, format!(" {}\n", name_of(i)))).collect(),
        check_files: p.changes.iter().filter(|c| c.kind == Kind::Compile).map(|c| c.edits[0].0.file).collect(),
        secrets_core_s: s.f("secrets_core_s"),
        build_core_s: s.toy()["build_core_s"].as_f64().expect("build_core_s"),
        hunt_build_core_s: s.0["hunt_build_core_s"].as_f64().or(s.toy()["build_core_s"].as_f64()).expect("build_core_s"),
        build_cores: s.n("build_cores").clamp(1, s.n("cores")),
        builds: Mutex::new(HashMap::from([(oid(&git(&root, &["rev-parse", "main^{tree}"])), Build::default())])),
        boxes: s.n("boxes").max(1),
        lost_pct: s.f("lost_box_pct"),
        sometimes_pct: s.f("sometimes_red_pct"),
        listing_sees_all: s.0["listing_sees_all"] == true,
        reads_every_file: s.0["reads_every_file"] == true,
        readers: (0..s.n("readers")).map(|_| Mutex::new(Reader::new(&root))).collect(),
        queue: Mutex::default(),
        wake: Condvar::new(),
        books: Mutex::default(),
        seen: Mutex::new(left.as_ref().map_or_else(|| vec![(seed.clone(), 0.0)], |l| l.seen.clone())),
        rows: std::sync::RwLock::new(log_file.as_deref().map_or_else(Rows::default, |f| Rows::open(f).expect("a new log"))),
        log_file,
        trouble,
        race_at,
        raced: Mutex::default(),
        over: AtomicBool::new(false),
        repo: root,
    };
    // The log begins with the seed on main and every test green there.
    let first = Place { commit: oid(&seed), tree: oid(&git(&toy.repo, &["rev-parse", &format!("{seed}^{{tree}}")])), parent: oid(&seed) };
    let landed = Landed { change: ChangeId("seed".into()), author: "toy".into(), place: first.clone(), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None };
    if left.is_none() {
        toy.append(0, Event::Landed(landed)).expect("the log takes the seed");
    }
    for (t, k) in toy.known.iter().enumerate().filter(|_| left.is_none()) {
        let proof = Proof { check: Check::Test(k.id.clone()), place: first.clone(), answer: Answer::Passed, inputs: Some(toy.digest(t, first.tree.as_str(), &mut |f| toy.read(&seed, f)).into()), runner: "toy".into(), job: "seed".into(), started_ms: 0, ended_ms: 0, core_ms: k.core_ms , tests_ms: 0 };
        toy.append(0, Event::Answered(proof)).expect("the log takes the seed's answers");
    }
    let project = Project {
        name: s.0["toy"].as_str().unwrap_or_default().into(),
        url: toy.repo.display().to_string(),
        trunk: "main".into(),
        secrets: vec!["acted".into()],
        secrets_files: vec![],
        tests_whole_on: vec![],
        types: vec!["acted".into(), "{part}".into()],
        lints: vec![],
        test: vec!["acted".into(), "{part}".into(), "{program}".into(), "{name}".into()],
        proof: "ok {name}".into(),
        tests: vec!["acted".into()],
        tests_parts: vec![],
        parts: vec!["git".into(), "show".into(), "{commit}:tests/parts".into()],
        dangers: [(Danger::Guard, vec![GUARDED.to_string().try_into().expect("a path pattern")])].into(),
        dangers_mode: Default::default(),
        joins: Default::default(),
        publish_after: Default::default(),
        reader_wait_ms: Default::default(),
        joined: serde_json::from_value(s.0["joined"].clone()).unwrap_or_default(),
        readers: Default::default(),
        families: Default::default(),
        commits: Default::default(),
        tests_behind: Default::default(),
        judge: vec![],
        person: None,
        requests: None,
        job: Vec::new(),
        jobs: Default::default(),
        guard: None,
        door_core_ms: s.f("door_core_ms") as u64,
        chosen_core_ms: s.f("chosen_core_ms") as u64,
        log_keep_days: fleetd_land::kinds::DEFAULT_LOG_KEEP_DAYS,
    };
    let close = hours * 3600.0;
    let mut rng = Rng(s.f("seed") as u64 ^ u64::MAX);
    let mut pushes: Vec<f64> = (0..(p.changes.len() as f64 * s.f("outside_push_pct") / 100.0).ceil() as usize).map(|_| rng.unit() * close).collect();
    pushes.sort_by(f64::total_cmp);
    pushes.retain(|p| *p > toy.from);
    let (cpu0, mut late, mut said) = (cpu_used(), vec![], HashMap::new());
    let desk = Desk { written: p.changes.iter().map(|_| OnceLock::new()).collect(), next: Default::default() };
    let writers = s.n("writers");
    let post = Post::default();
    let mut handed = 0;
    if let Some(l) = &left {
        l.written.iter().for_each(|(i, base, c)| drop(desk.written[*i].set((base.clone(), c.clone()))));
        let mut to = post.to.lock().unwrap();
        to.1.extend(l.entered.iter().map(|(c, at)| (Order::Enter(c.clone()), *at)));
        to.1.extend(l.alarms.iter().map(|(c, t, at)| (Order::Alarm(c.clone(), t.clone()), *at)));
        handed = l.entered.len();
    }
    let leave = || Left::leave(over.expect("the folder of the restart"), &toy, &post, &desk);
    let leave: Option<&(dyn Fn() + Sync)> = if over.is_some() && left.is_none() { Some(&leave) } else { None };
    let mut silences = vec![];
    // Those who begin on the seed have written before the clock starts.
    let early = (0..p.changes.len()).take_while(|&i| began(s, &p, i) <= toy.from).count();
    std::thread::scope(|scope| {
        for w in 0..writers {
            let (desk, toy, p) = (&desk, &toy, &p);
            scope.spawn(move || desk.write(s, toy, p, w, early));
        }
    });
    toy.start.set(Instant::now()).expect("the clock starts once");
    std::thread::scope(|scope| {
        for w in 0..writers {
            let (desk, toy, p) = (&desk, &toy, &p);
            scope.spawn(move || desk.write(s, toy, p, w, p.changes.len()));
        }
        for nth in 0..s.n("cores") {
            let toy = &toy;
            scope.spawn(move || toy.core(nth));
        }
        let done = scope.spawn(|| live(engine, &toy, &project, &post, &s.0["engine"], leave));
        let watched = scope.spawn(|| toy.silences());
        scope.spawn(|| toy.watch());
        scope.spawn(|| toy.outside(&pushes));
        let named = scope.spawn(|| toy.alarms(&p.changes, s.f("alarm_min") * 60.0, &post));
        for (i, c) in p.changes.iter().enumerate().skip(handed) {
            toy.pause(c.at - toy.now());
            let Some((_, change)) = desk.of(&toy, i) else { break };
            let change = Change { asked_at_ms: toy.now_ms(), ..change.clone() };
            late.push((toy.now() - c.at) / 60.0);
            // The desk writes down what it is asked before it answers the author.
            toy.append(0, Event::Asked(change.clone())).expect("the log takes a row");
            post.send(Order::Enter(change), toy.now());
        }
        toy.pause(close.max(toy.now()) + settle_min * 60.0 - toy.now());
        toy.end();
        said = named.join().expect("the alarms ended in a panic");
        silences = watched.join().expect("the watch ended in a panic");
        done.join().expect("the engine ended in a panic");
    });
    let end = toy.now();
    let real_cores = (cpu_used() - cpu0) * scale / end;
    let b = std::mem::take(&mut *toy.books.lock().unwrap());
    let head = toy.head();
    let mut seen = toy.seen.lock().unwrap().clone();
    if seen.last().is_none_or(|x| x.0 != head) {
        seen.push((head.clone(), end));
    }
    let mut back_of = HashSet::new();
    let rows = toy.after(0, usize::MAX).expect("the log reads");
    for e in &rows {
        if let Event::Refused { change, .. } = &e.event {
            back_of.insert(change.0.clone());
        }
    }
    let History { life, line, marks, whole, torn } = history(&toy.repo, &p.changes, &seen);
    let (agree, proofs) = prove(s, &toy, &head);
    let when = |head: usize| line[head].1;
    let landed: Vec<usize> = (0..life.len()).filter(|&c| !life[c].spans.is_empty()).collect();
    let back = |c: usize| back_of.contains(&name_of(c));
    // The wait: a change still waiting at the end counts with the time it has waited so far.
    let mut wait: Vec<f64> = (0..life.len())
        .filter_map(|c| match life[c].spans.first() {
            Some(&(head, _)) => Some(when(head) - p.changes[c].at),
            None => (!back(c)).then_some(end - p.changes[c].at),
        })
        .map(|w| w / 60.0)
        .collect();
    wait.sort_by(f64::total_cmp);
    // The planted faults.
    let index: HashMap<&str, usize> = line.iter().enumerate().map(|(i, x)| (x.0.as_str(), i)).collect();
    let (mut minutes, mut named, mut broken) = (vec![], vec![], vec![false; line.len()]);
    // A fault every test sees, each time. The other kinds stand on their own.
    let sure = |k: &str| !matches!(k, "conflict" | "sometimes" | "unseen" | "shipped");
    let round = |x: f64| if x.is_finite() { json!((x * 10.0).round() / 10.0 + 0.0) } else { Value::Null };
    let mut bad = broken.clone(); // main held a fault that a test sees
    // Of each kind: planted, stopped at the door, taken out, still on main at the end, never met.
    let mut by_kind: std::collections::BTreeMap<String, [u64; 5]> = Default::default();
    let mut excused: HashSet<usize> = HashSet::new();
    for (f, kind) in p.faults.iter().enumerate() {
        let who: Vec<usize> = (0..p.changes.len()).filter(|&c| p.changes[c].fault == Some(f)).collect();
        // On main while ALL its changes are on main together.
        let both: Vec<usize> = (0..line.len()).filter(|&h| who.iter().all(|&c| life[c].on(h))).collect();
        // One of the two going is right; the second one going is an innocent lost.
        let gone: Vec<usize> = who.iter().copied().filter(|&c| !life[c].now() && back(c) || !life[c].spans.is_empty() && !life[c].now()).collect();
        excused.extend(gone.first());
        let row = by_kind.entry(format!("{kind:?}").to_lowercase()).or_default();
        row[0] += 1;
        if both.is_empty() {
            row[if gone.is_empty() { 4 } else { 1 }] += 1;
            continue;
        }
        if !matches!(kind, Kind::Unseen | Kind::Shipped) {
            both.iter().for_each(|&h| bad[h] = true);
        }
        if *kind == Kind::Compile && toy.check_sees {
            both.iter().for_each(|&h| broken[h] = true);
        }
        if both.last() == Some(&(line.len() - 1)) {
            row[3] += 1;
            eprintln!("MISSED {kind:?}: {}", who.iter().map(|&c| {
                let on = life[c].spans.last().map_or(0.0, |x| when(x.0) / 60.0);
                format!("{} on main since {on:.1} min, {}", name_of(c), p.changes[c].edits.iter().map(|(k, v)| format!("{} = {v}", path_of(s, k.file))).collect::<Vec<_>>().join(" "))
            }).collect::<Vec<_>>().join("; "));
        } else {
            row[2] += 1;
            let left = when(both[both.len() - 1] + 1);
            if *kind == Kind::Unseen {
                named.push((left - said.get(&who[0]).copied().unwrap_or(left)) / 60.0);
            } else {
                minutes.push((left - when(both[0])) / 60.0);
            }
        }
    }
    // What each test that is red at the end has answered, and what its hunts said.
    let mut of: std::collections::BTreeMap<String, (bool, Vec<String>)> = Default::default();
    for e in &rows {
        let mut push = |test: String, red: Option<bool>, word: String| {
            let row = of.entry(test).or_default();
            row.0 = red.unwrap_or(row.0);
            row.1.push(format!("{:.1} {word}", e.at_ms as f64 / 60_000.0));
        };
        match &e.event {
            Event::Answered(p) => {
                if let Check::Test(t) = &p.check {
                    push(t.to_string(), Some(p.answer == Answer::Failed), format!("{:?} on {:?}", p.answer, index.get(p.place.commit.as_str())));
                }
            }
            Event::PassedBatch(b) => {
                let word = format!("Passed on {:?}", index.get(b.place.commit.as_str()));
                for item in &b.tests {
                    push(item.test.to_string(), Some(false), word.clone());
                }
            }
            Event::Hunted { test, end, guilty, .. } => push(test.to_string(), None, format!("HUNT {end:?} {guilty:?}")),
            _ => {}
        }
    }
    // LAND_TEST names a test: every row about it.
    if let Ok(name) = std::env::var("LAND_TEST") {
        let of_it = |e: &&Entry| serde_json::to_string(&e.event).is_ok_and(|row| row.contains(&name) && !row.starts_with("{\"listed"));
        rows.iter().filter(of_it).for_each(|e| eprintln!("ROW {:.1} {}", e.at_ms as f64 / 60_000.0, serde_json::to_string(&e.event).unwrap_or_default()));
    }
    of.iter().filter(|(_, (red, _))| *red).for_each(|(t, (_, said))| eprintln!("RED AT THE END {t}: {}", said[said.len().saturating_sub(40)..].join(", ")));
    let time_of = |which: &[bool]| (0..line.len()).filter(|&h| which[h]).map(|h| line.get(h + 1).map_or(end, |n| n.1) - when(h)).sum::<f64>();
    let (broken_s, bad_s) = (time_of(&broken), time_of(&bad));
    // Each time main ceased to compile: since when, after how many minutes a check first said so, after how many it compiled
    // again. Null: not before the end.
    let mut stops = vec![];
    let mut h = 0;
    while h < line.len() {
        if !broken[h] {
            h += 1;
            continue;
        }
        let from = when(h);
        let again = (h..line.len()).find(|&x| !broken[x]);
        let until = again.map_or(end, when);
        let said = rows.iter().find_map(|e| match &e.event {
            Event::Answered(p) if matches!(p.check, Check::Types(_)) && p.answer == Answer::Failed => {
                let at = e.at_ms as f64 / 1000.0;
                (at >= from && at <= until && index.get(p.place.commit.as_str()).is_some_and(|&x| broken[x])).then_some(at)
            }
            _ => None,
        });
        stops.push(json!({"from_min": round(from / 60.0), "said_min": said.map(|x| round((x - from) / 60.0)), "again_min": again.map(|x| round((when(x) - from) / 60.0)), "until_min": round(until / 60.0)}));
        h = again.unwrap_or(line.len());
    }
    minutes.sort_by(f64::total_cmp);
    named.sort_by(f64::total_cmp);
    let count = |i: usize, which: &dyn Fn(&str) -> bool| by_kind.iter().filter(|(k, _)| which(k)).map(|(_, r)| r[i]).sum::<u64>();
    let tested = |k: &str| !matches!(k, "unseen" | "shipped");
    // Innocent: sent back or taken out, no fault of its own, and nothing it stands on went.
    let (mut innocent, mut fell, mut who_innocent) = (0, 0, vec![]);
    let mut gone = vec![false; life.len()];
    for c in 0..life.len() {
        gone[c] = !life[c].now() && (back(c) || !life[c].spans.is_empty());
        if gone[c] && !excused.contains(&c) {
            if [p.changes[c].follows, p.changes[c].built_on].iter().flatten().any(|&f| gone[f]) {
                fell += 1;
            } else {
                innocent += 1;
                let because: Vec<String> = rows.iter().filter_map(|e| match &e.event {
                    Event::TakenOut { change, because, .. } if change.0 == name_of(c) => Some(format!("out: {because:?}")),
                    Event::Refused { change, why, .. } if change.0 == name_of(c) => Some(format!("refused: {why:?}")),
                    _ => None,
                }).collect();
                // Every answer on record for the test it went for: which run said red, on which commit, and what stood there.
                let test = rows.iter().find_map(|e| match &e.event {
                    Event::TakenOut { change, because: Because::Test(t), .. } if change.0 == name_of(c) => Some(t.clone()),
                    _ => None,
                });
                let mut runs: Vec<Value> = Vec::new();
                for e in &rows {
                    e.event.for_each_proof(|p| {
                        if test.as_ref().is_some_and(|t| p.check == Check::Test(t.clone())) {
                            runs.push(json!({
                                "at_min": round(e.at_ms as f64 / 60_000.0), "answer": format!("{:?}", p.answer), "commit": p.place.commit.as_str(), "on_main_as": index.get(p.place.commit.as_str()), "runner": p.runner, "job": p.job,
                            }));
                        }
                    });
                }
                let steps: Vec<String> = rows.iter().filter_map(|e| match &e.event {
                    Event::Hunted { test: t, end, .. } if test.as_ref() == Some(t) => Some(format!("{:.1} min: hunt of its test ended {end:?}", e.at_ms as f64 / 60_000.0)),
                    Event::Landed(l) if l.change.0 == name_of(c) || l.undoes.as_ref().is_some_and(|u| u.0 == name_of(c)) => Some(format!("{:.1} min: {} landed as {}", e.at_ms as f64 / 60_000.0, l.change.0, l.place.commit)),
                    _ => None,
                }).collect();
                who_innocent.push(json!({"change": name_of(c), "because": because, "edits": p.changes[c].edits.iter().map(|(k, v)| format!("{} = {v}", path_of(s, k.file))).collect::<Vec<_>>(), "steps": steps, "runs": runs}));
            }
        }
    }
    // Whom the red tests named, in order, and whether each was right: a planted fault, and not the second half of one.
    let wrong = |c: &str| who_innocent.iter().any(|w| w["change"] == c) || !(0..p.changes.len()).any(|i| name_of(i) == c && p.changes[i].fault.is_some());
    let names: Vec<Value> = rows.iter().filter_map(|e| match &e.event {
        Event::TakenOut { change, because: Because::Test(t), .. } => Some(json!({"change": change.0, "at_min": round(e.at_ms as f64 / 60_000.0), "test": t.to_string(), "right": !wrong(&change.0)})),
        _ => None,
    }).collect();
    let right_first = names.iter().take_while(|n| n["right"] == true).count();
    late.sort_by(f64::total_cmp);
    // What compiles only with the tests: stopped at the door, or how long after it was on main a check said so and it was out.
    // Null: not before the end.
    let shipped: Vec<Value> = p.changes.iter().enumerate().filter(|(_, c)| c.kind == Kind::Shipped).map(|(c, _)| {
        let Some(&(from, until)) = life[c].spans.first() else { return json!({"change": name_of(c), "at_the_door": back(c)}) };
        let since = |x: f64| round((x - when(from)) / 60.0);
        let of = &toy.parts[p.changes[c].edits[0].0.file];
        let said = rows.iter().find_map(|e| match &e.event {
            Event::Answered(a) if a.answer == Answer::Failed && matches!(&a.check, Check::Types(parts) if parts.contains(of)) && index.get(a.place.commit.as_str()).is_some_and(|&h| life[c].on(h)) => Some(e.at_ms as f64 / 1000.0),
            _ => None,
        });
        json!({"change": name_of(c), "at_the_door": false, "on_main_min": round(when(from) / 60.0), "said_after_min": said.map(since), "out_after_min": until.map(|h| since(when(h))), "end_after_min": since(end)})
    }).collect();
    // The wide change: how long it waited, how many checks it passed, and what the others lost meanwhile.
    let wide = p.changes.iter().position(|c| c.wide).map(|w| {
        let (from, own) = (p.changes[w].at, life[w].spans.first().map(|x| x.0));
        let until = own.map_or(end, when);
        // Its own checks alone: a check of many changes together names more parts.
        let its = rows.iter().find_map(|e| match &e.event {
            Event::Landed(l) if l.change.0 == name_of(w) => Some(l.touched.parts.clone()),
            _ => None,
        });
        let passed: Vec<Value> = rows.iter().filter_map(|e| match &e.event {
            Event::Answered(a) if a.answer == Answer::Passed && matches!(&a.check, Check::Types(parts) if Some(parts) == its.as_ref()) && index.get(a.place.commit.as_str()).is_none_or(|&h| Some(h) == own) => Some(round(e.at_ms as f64 / 60_000.0)),
            _ => None,
        }).collect();
        let waits = |inside: bool| {
            let mut all: Vec<f64> = (0..life.len()).filter(|&c| c != w && !back(c) && (p.changes[c].at >= from && p.changes[c].at < until) == inside)
                .map(|c| (life[c].spans.first().map_or(end, |x| when(x.0)) - p.changes[c].at) / 60.0).collect();
            all.sort_by(f64::total_cmp);
            json!({"changes": all.len(), "half": round(part(&all, 0.5)), "p95": round(part(&all, 0.95)), "worst": round(part(&all, 1.0))})
        };
        let moves: Vec<f64> = [from].into_iter().chain((0..line.len()).map(when).filter(|&x| x > from && x < until.min(close))).chain([until.min(close)]).collect();
        let still = moves.windows(2).map(|m| m[1] - m[0]).fold(0.0, f64::max);
        json!({"change": name_of(w), "parts": toy.wide.0.len(), "asked_min": round(from / 60.0), "in_after_min": own.map(|h| round((when(h) - from) / 60.0)), "arrivals_ended_min": round(close / 60.0),
            "passed_at_min": passed, "others_meanwhile": waits(true), "others_else": waits(false), "main_stood_still_min": round(still / 60.0),
            "steps": rows.iter().filter_map(|e| match &e.event {
                Event::Refused { change, why, .. } if change.0 == name_of(w) => Some(format!("{:.1} min refused: {why:?}", e.at_ms as f64 / 60_000.0)),
                _ => None,
            }).collect::<Vec<_>>()})
    });
    let n = p.changes.len() as f64;
    let fine = |x: f64| if x.is_finite() { json!((x * 1000.0).round() / 1000.0) } else { Value::Null };
    let in_time = landed.iter().filter(|&&c| when(life[c].spans[0].0) <= close).count() as f64;
    // On main twice: two rows without a take-out between them, or two spells without one.
    let mut held: HashSet<&ChangeId> = HashSet::new();
    let mut twice = 0;
    for e in &rows {
        if let Event::Landed(l) = &e.event {
            match &l.undoes {
                Some(c) => drop(held.remove(c)),
                None => twice += usize::from(!held.insert(&l.change)),
            }
        }
    }
    let mut waited: HashMap<String, u64> = HashMap::new();
    for e in &rows {
        if let Event::Landed(l) = &e.event {
            l.waited.iter().for_each(|w| *waited.entry(w.on.to_string()).or_default() += w.ms);
        }
    }
    let raced = toy.raced.lock().unwrap().clone();
    let race_lost = raced.iter().filter(|(f, who)| !toy.read(&head, *f).contains(&format!(" {who}\n"))).count();
    // The author of a change that is gone has one word about it, not none and not two.
    let mut told: HashMap<&str, usize> = HashMap::new();
    for e in &rows {
        match &e.event {
            Event::TakenOut { change, .. } => *told.entry(&change.0).or_default() += 1,
            Event::Landed(l) if l.undoes.is_none() => drop(told.remove(l.change.0.as_str())),
            _ => {}
        }
    }
    let gone_from_main = |c: usize| !life[c].spans.is_empty() && !life[c].now();
    let told_wrong = (0..life.len()).filter(|&c| gone_from_main(c) && told.get(name_of(c).as_str()) != Some(&1)).count();
    // What the day was for: good changes that stay.
    let kept = (0..life.len()).filter(|&c| p.changes[c].fault.is_none() && life[c].now()).count();
    let honest = whole && !marks && torn == 0 && agree == proofs;
    let _ = std::fs::remove_dir_all(&toy.repo);
    json!({
        "at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        "commit": this_commit(), "running": running().0, "is_running": running().1, "engine_before": left.as_ref().map(|l| l.commit.clone()),
        "engine": engine.name(), "toy": s.0["toy"], "asked_h": asked, "bad_pct": s.f("bad_pct"), "seed": s.f("seed"), "faster": scale,
        "changes": n, "landed": landed.len(), "landed_h": round(in_time / hours),
        "wait_half_min": round(part(&wait, 0.5)), "wait_p95_min": round(part(&wait, 0.95)),
        "waiting": (0..life.len()).filter(|&c| life[c].spans.is_empty() && !back(c)).count(),
        "faults": count(0, &tested), "door": count(1, &tested), "out": count(2, &tested), "missed": count(3, &tested), "never_met": count(4, &tested),
        "unseen": count(0, &|k| k == "unseen"), "unseen_out": count(2, &|k| k == "unseen"),
        "alarm_out_half_min": round(part(&named, 0.5)), "alarm_out_worst_min": round(part(&named, 1.0)),
        "out_half_min": round(part(&minutes, 0.5)), "out_worst_min": round(part(&minutes, 1.0)),
        "innocent": innocent, "innocent_ones": who_innocent, "fell": fell,
        "core_s": round(b.core_s.iter().sum::<f64>() / n), "core_s_on": SPENT.iter().zip(&b.core_s).map(|(k, v)| (k.to_string(), round(v / n))).collect::<serde_json::Map<_, _>>(),
        "cores_on": SPENT.iter().zip(&b.core_s).map(|(k, v)| (k.to_string(), round(v / end))).collect::<serde_json::Map<_, _>>(),
        "main_not_compiling_min": round(broken_s / 60.0), "compiles_again": stops, "wide": wide, "named": names.len(), "named_wrong": names.iter().filter(|n| n["right"] == false).collect::<Vec<_>>(), "right_before_the_first_wrong": right_first, "shipped": shipped, "main_bad_min": round(bad_s / 60.0), "all_out": count(3, &tested) == 0,
        "queue_for_a_core_s": b.queued.iter().map(|q| json!([q.0, round(q.1 / q.0.max(1) as f64), round(q.2)])).collect::<Vec<_>>(),
        "waited_on_min": waited.iter().map(|(k, v)| (k.clone(), round(*v as f64 / 60_000.0 / landed.len().max(1) as f64))).collect::<serde_json::Map<_, _>>(),
        "builds": b.builds, "tests": round(b.test_runs as f64 / n),
        "checks": round(b.checks as f64 / n), "outside_pushes": pushes.len(), "torn": torn, "marks": marks, "proved": format!("{agree}/{proofs}"),
        "real_cores": round(real_cores), "real_cpu_s": ((cpu_used() - cpu0) / n * 1000.0).round() / 1000.0,
        "handed_late_p95_min": fine(part(&late, 0.95)), "acted_slower_pct": round((b.held.1 / b.held.0.max(1e-9) - 1.0) * 100.0),
        "trouble": toy.trouble.name, "twice": twice, "told_wrong": told_wrong, "raced": raced.len(), "race_lost": race_lost,
        "good_kept": kept, "core_s_a_kept": round(b.core_s.iter().sum::<f64>() / kept.max(1) as f64), "hunt_builds": b.hunt_builds, "silent": silences.iter().map(|x| json!([x.0, round(x.1), round(x.2), round(x.3)])).collect::<Vec<_>>(), "end_min": round(end / 60.0),
        "sure_missed": count(3, &sure), "board_on_time": part(&late, 0.95) <= s.f("late_max_min") && real_cores <= s.f("real_cores_max"),
        "by_kind": by_kind, "valid": honest,
        "settings": s.0,
    })
}

// ---- a real engine, by its own log ----
/// Here nobody knows the planted truth. A change counts as bad when it was taken out, and as wrongly taken out when it
/// came back and stayed; what is bad and was not found shows nowhere.
fn real(file: &str, hours: f64) -> Value {
    let rows = Rows::open(Path::new(file)).and_then(|r| r.after(0, usize::MAX)).unwrap_or_else(|e| panic!("{}", e.0));
    let now = rows.last().map_or(0, |e| e.at_ms);
    let from = if hours > 0.0 { now.saturating_sub((hours * 3.6e6) as u64) } else { rows.first().map_or(0, |e| e.at_ms) };
    let minutes = |ms: u64| ms as f64 / 60_000.0;
    let mut on: HashMap<String, u64> = HashMap::new();
    let mut gone: HashSet<String> = HashSet::new();
    let (mut wait, mut stood, mut bad, mut heads) = (vec![], vec![], vec![], vec![]);
    let (mut asked, mut door, mut landed, mut back, mut core_ms, mut tests) = (HashSet::new(), 0u64, 0u64, 0u64, [0u64; 2], 0u64);
    for e in &rows {
        let counts = e.at_ms >= from;
        match &e.event {
            Event::Landed(l) => {
                heads.push((l.place.commit.clone(), e.at_ms));
                if l.undoes.is_some() || l.asked_at_ms == 0 {
                    continue; // a take-out, the first row, or a push from outside
                }
                on.insert(l.change.0.clone(), e.at_ms);
                if counts {
                    asked.insert(l.change.0.clone());
                    landed += 1;
                    back += u64::from(gone.contains(&l.change.0));
                    wait.push(minutes(e.at_ms.saturating_sub(l.asked_at_ms)));
                }
            }
            Event::Refused { change, .. } if counts => {
                asked.insert(change.0.clone());
                door += 1;
            }
            Event::TakenOut { change, .. } => {
                gone.insert(change.0.clone());
                if let Some(since) = on.remove(&change.0).filter(|_| counts) {
                    stood.push(minutes(e.at_ms - since));
                    bad.push((since.max(from), e.at_ms));
                }
            }
            Event::Answered(p) if counts => {
                let test = matches!(p.check, Check::Test(_));
                core_ms[usize::from(test)] += p.core_ms;
                tests += u64::from(test);
            }
            Event::PassedBatch(b) if counts => {
                core_ms[1] += b.tests.iter().map(|item| item.core_ms.unwrap_or(b.core_ms)).sum::<u64>();
                tests += b.tests.len() as u64;
            }
            _ => {}
        }
    }
    bad.sort_unstable();
    let (mut bad_ms, mut upto) = (0, 0);
    for (a, b) in bad {
        bad_ms += b.saturating_sub(a.max(upto));
        upto = upto.max(b);
    }
    wait.sort_by(f64::total_cmp);
    stood.sort_by(f64::total_cmp);
    let round = |x: f64| if x.is_finite() { json!((x * 10.0).round() / 10.0) } else { Value::Null };
    let span = (minutes(now - from) / 60.0).max(1.0 / 60.0);
    let n = (asked.len() as f64).max(1.0);
    json!({
        "at": now / 1000, "commit": heads.last().map(|h| h.0.to_string()), "engine": "real", "toy": file,
        "asked_h": round(asked.len() as f64 / span), "landed_h": round(landed as f64 / span), "landed": landed,
        "wait_half_min": round(part(&wait, 0.5)), "wait_p95_min": round(part(&wait, 0.95)), "door": door,
        "out": stood.len(), "out_half_min": round(part(&stood, 0.5)), "out_worst_min": round(part(&stood, 1.0)),
        "innocent": back, "main_bad_min": round(minutes(bad_ms)),
        "core_s": round((core_ms[0] + core_ms[1]) as f64 / 1000.0 / n), "tests": round(tests as f64 / n), "faster": 1,
    })
}

// ---- the two engines with a known answer ----
/// The next change; an alarm goes past (neither engine takes anything out). None: the run is over.
fn next_change(w: &World, orders: &Receiver<Order>) -> Option<Change> {
    while !(w.over)() {
        match orders.recv_timeout(Duration::from_millis(20)) {
            Ok(Order::Enter(c)) => return Some(c),
            Ok(Order::Alarm(..)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    None
}
fn say(w: &World, event: Event) {
    w.log.append(w.time.now_ms(), event).expect("the log takes a row");
}
fn send_back(w: &World, c: &Change, why: Refusal) {
    say(w, Event::Refused { change: c.id.clone(), author: c.author.clone(), why, legs: vec![] });
}
fn swap(w: &World, old: &str, new: &str) -> bool {
    let trunk = format!("refs/heads/{}", w.project.trunk);
    git_try(w.repo, &["update-ref", &trunk, new, old]).is_some()
}
/// Lands everything, tests nothing.
struct Nothing;
impl Engine for Nothing {
    fn name(&self) -> String {
        "tests-nothing".into()
    }
    fn run(&self, w: &World, orders: Receiver<Order>) {
        while let Some(c) = next_change(w, &orders) {
            loop {
                let head = git(w.repo, &["rev-parse", &w.project.trunk]);
                let Some(new) = merged(w.repo, &head, &c) else {
                    break send_back(w, &c, Refusal::Conflict { with: vec![], paths: vec![], words: Default::default() });
                };
                if swap(w, &head, &new) {
                    break;
                }
            }
        }
    }
}
/// Every test before each change, one change at a time.
struct Everything;
impl Engine for Everything {
    fn name(&self) -> String {
        "tests-everything".into()
    }
    fn run(&self, w: &World, orders: Receiver<Order>) {
        'change: while let Some(c) = next_change(w, &orders) {
            loop {
                let head = git(w.repo, &["rev-parse", &w.project.trunk]);
                let Some(new) = merged(w.repo, &head, &c) else {
                    send_back(w, &c, Refusal::Conflict { with: vec![], paths: vec![], words: Default::default() });
                    continue 'change;
                };
                let place = Place { commit: oid(&new), tree: oid(&git(w.repo, &["rev-parse", &format!("{new}^{{tree}}")])), parent: oid(&head) };
                let mut left: Vec<Ask> = w
                    .tests
                    .iter()
                    .map(|t| Ask { check: Check::Test(t.id.clone()), place: place.clone(), why: For::Door, change: Some(c.id.clone()), wall_ms: u64::MAX })
                    .collect();
                let mut red = None;
                while !left.is_empty() && red.is_none() {
                    let proofs = w.run.run(&left);
                    if (w.over)() {
                        return;
                    }
                    left = left.into_iter().zip(&proofs).filter(|(_, p)| matches!(p.answer, Answer::NotAnswered(_))).map(|(a, _)| a).collect();
                    red = proofs.into_iter().find(|p| p.answer == Answer::Failed);
                }
                if let Some(proof) = red {
                    send_back(w, &c, Refusal::Red(Box::new(proof)));
                    continue 'change;
                }
                if swap(w, &head, &new) {
                    continue 'change;
                }
            }
        }
    }
}

fn engine_named(s: &Settings, name: &str) -> Box<dyn Engine> {
    match name {
        "land" => Box::new(serde_json::from_value::<land::Land>(s.0["engine"].clone()).expect("the engine's settings")),
        "tests-nothing" => Box::new(Nothing),
        "tests-everything" => Box::new(Everything),
        _ => panic!("no engine {name}: land, tests-nothing, tests-everything"),
    }
}

/// Whether the engine lived through the trouble, and if not, why.
fn survived(s: &Settings, r: &Value) -> Vec<String> {
    let n = |k: &str| r[k].as_f64().unwrap_or(f64::NAN);
    let name = r["trouble"].as_str().unwrap_or("");
    let t = &s.0["troubles"][name];
    let (from, minutes) = (t["at_min"].as_f64().unwrap_or(0.0), t["minutes"].as_f64().unwrap_or(0.0));
    let limit = s.f("named_within_min");
    let spells: Vec<Spell> = serde_json::from_value(r["silent"].clone()).unwrap_or_default();
    let mut why = vec![];
    if t["stops"].is_string() && t["minutes"].is_null() {
        // What is counted is that it is named, soon, and not before.
        match spells.iter().filter(|x| t["stops"] == x.0.as_str() && x.2 >= from).min_by(|a, b| a.1.total_cmp(&b.1)) {
            None => why.push(format!("{name} stopped and nobody said so")),
            Some(x) if x.1 < from => why.push(format!("{name} was already called silent before it stopped")),
            Some(x) if x.1 > x.3.max(from) + limit => why.push(format!("{name} was named only {:.0} min after it owed something", x.1 - x.3.max(from))),
            Some(_) => {}
        }
        return why;
    }
    for (key, what) in [("innocent", "innocent ones out"), ("waiting", "changes lost or still waiting"), ("sure_missed", "bad ones still on main"), ("twice", "changes landed twice"), ("told_wrong", "authors told twice or not at all"), ("race_lost", "good edits lost to a removal")] {
        if n(key) != 0.0 {
            why.push(format!("{} {what}", r[key]));
        }
    }
    if r["valid"] != true {
        why.push("main is not whole".into());
    }
    if name == "race" && n("raced") == 0.0 {
        why.push("nothing raced: the run says nothing".into());
    }
    if name == "boxes_full" {
        if !spells.iter().any(|x| x.1 >= from && x.1 <= from + minutes + limit) {
            why.push("it never said that it was behind".into());
        }
        if spells.iter().any(|x| x.2 >= n("end_min") - 2.0) {
            why.push("it has not caught up at the end".into());
        }
    }
    why
}

const HEAD: &str = "| when (UTC) | commit | the running engine | engine | toy | bad % | asked/h | landed/h | wait half / p95 (min) | still waiting | planted | stopped at the door | taken out | missed | out after half / worst (min; + = some are still in) | innocent out | fell with a guilty one | no test sees it: planted / out by name | alarm to out half / worst (min) | good ones on main at the end | core-s a good one kept | core-s a change | of it check / build / chosen / behind / hunt | cores held: check / build / chosen / behind / hunt | main did not compile / main was bad (min) | main compiles again: said / again after, each time (min; + = not yet) | tests a change | clock x | board: hand-in late p95 (min) / acted work slower (%) / cores of real git work / good enough | proved | valid |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|";
fn line(r: &Value) -> String {
    let v = |k: &str| match &r[k] {
        Value::Null => "-".to_string(),
        Value::String(t) => t.clone(),
        other => other.as_f64().map_or(other.to_string(), |f| f.to_string()),
    };
    let of = |table: &str, k: &str| r[table].get(k).map_or("-".to_string(), |x| x.to_string());
    let at = r["at"].as_u64().unwrap_or(0) % 86400;
    let two = |a: &str, b: &str| format!("{} / {}", v(a), v(b));
    let commit: String = v("commit").chars().take(10).collect();
    // By the lines of older boards: a row without this number.
    let again = r["compiles_again"].as_array().map_or("-".to_string(), |all| {
        let one = |x: &Value| {
            let so_far = || format!("{:.1}+", x["until_min"].as_f64().unwrap_or(0.0) - x["from_min"].as_f64().unwrap_or(0.0));
            format!("{} / {}", x["said_min"].as_f64().map_or("-".to_string(), |m| m.to_string()), x["again_min"].as_f64().map_or_else(so_far, |m| m.to_string()))
        };
        if all.is_empty() { "never stopped".into() } else { all.iter().map(one).collect::<Vec<_>>().join(", ") }
    });
    let cells = [
        format!("{:02}:{:02}", at / 3600, at / 60 % 60), commit, if r["running"].is_null() { "not said".into() } else { v("is_running") }, v("engine"), v("toy"), v("bad_pct"), v("asked_h"), v("landed_h"),
        two("wait_half_min", "wait_p95_min"), v("waiting"), v("faults"), v("door"), v("out"), v("missed"),
        two("out_half_min", "out_worst_min") + if r["all_out"] == false { "+" } else { "" }, v("innocent"), v("fell"),
        two("unseen", "unseen_out"), two("alarm_out_half_min", "alarm_out_worst_min"),
        v("good_kept"), v("core_s_a_kept"), v("core_s"), SPENT.map(|k| of("core_s_on", k)).join(" / "),
        SPENT.map(|k| of("cores_on", k)).join(" / "), two("main_not_compiling_min", "main_bad_min"), again, v("tests"), v("faster"), format!("{} / {} / {}", two("handed_late_p95_min", "acted_slower_pct"), v("real_cores"), v("board_on_time")), v("proved"), v("valid"),
    ];
    format!("| {} |", cells.join(" | "))
}

fn main() {
    let mut s = Settings(serde_json::from_str(SETTINGS).expect("scoreboard.json"));
    let args: Vec<String> = fleetd_infra::argv::process_args();
    let (mut plain, mut it) = (vec![], args.iter());
    while let Some(a) = it.next() {
        if a == "--set" { s.set(it.next().expect("--set name=value")) } else { plain.push(a.as_str()) }
    }
    let show = |r: &Value| {
        println!("{}\nRUN {r}", line(r));
        std::io::stdout().flush().expect("stdout");
    };
    match plain[..] {
        ["--table", file] => {
            println!("{HEAD}");
            for l in std::fs::read_to_string(file).expect("the file of RUN lines").lines() {
                if let Some(r) = l.strip_prefix("RUN ").and_then(|l| serde_json::from_str(l).ok()) {
                    println!("{}", line(&r));
                }
            }
        }
        ["--check", toy] => {
            s.0["toy"] = json!(toy);
            println!("{HEAD}");
            let mut wrong = vec![];
            let n = |r: &Value, k: &str| r[k].as_f64().unwrap_or(f64::NAN);
            let go = |e: &str, rate: &str| {
                let r = run(&s, engine_named(&s, e).as_ref(), rate);
                show(&r);
                r
            };
            let a = go("tests-nothing", "100");
            let by_kind = a["by_kind"].as_object().expect("by_kind");
            if by_kind.iter().any(|(k, r)| k != "conflict" && (r[0] == 0 || r[3] != r[0])) {
                wrong.push("tests-nothing: every planted fault but the text conflicts must be missed");
            }
            if by_kind["conflict"][1] != by_kind["conflict"][0] {
                wrong.push("tests-nothing: every planted text conflict must be refused");
            }
            let (slow, fast) = (go("tests-everything", "10"), go("tests-everything", "100"));
            if n(&slow, "waiting") > n(&slow, "changes") / 10.0 || n(&fast, "waiting") < n(&fast, "changes") / 2.0 || n(&fast, "wait_p95_min") < 60.0 {
                wrong.push("tests-everything: it must keep up at 10 an hour and the wait must explode at 100");
            }
            if n(&slow, "sure_missed") + n(&fast, "sure_missed") > 0.0 {
                wrong.push("tests-everything: nothing bad may be on main");
            }
            if [&a, &slow, &fast].iter().any(|r| r["valid"] != true) {
                wrong.push("a run whose main is not the published line");
            }
            for w in &wrong {
                println!("SCOREBOARD WRONG: {w}");
            }
            if !wrong.is_empty() {
                std::process::exit(1);
            }
            println!("SCOREBOARD OK: both known answers came out");
        }
        ["--real", log] => println!("{HEAD}\n{}", line(&real(log, 0.0))),
        ["--real", log, hours] => println!("{HEAD}\n{}", line(&real(log, hours.parse().expect("hours")))),
        ["--scale", ..] => scale::run(s.f("seed") as u64, &plain[1..]),
        ["--kill", engine, toy, ..] => {
            s.0["toy"] = json!(toy);
            let all: Vec<String> = s.0["troubles"].as_object().expect("troubles").keys().cloned().collect();
            let names: Vec<String> = if plain.len() > 3 { plain[3..].iter().map(|n| n.to_string()).collect() } else { all };
            println!("{HEAD}");
            for name in names {
                let mut at = Settings(s.0.clone());
                at.0["trouble"] = json!(name);
                for (k, v) in s.0["troubles"][&name]["set"].as_object().into_iter().flatten() {
                    at.0[k] = v.clone();
                }
                let mut r = run(&at, engine_named(&at, engine).as_ref(), "100");
                let why = survived(&at, &r);
                r["survived"] = json!(why.is_empty());
                r["why"] = json!(why);
                show(&r);
                println!("SURVIVED {name}: {}", if why.is_empty() { "yes".into() } else { format!("NO: {}", why.join("; ")) });
            }
        }
        ["--newer", step, dir, engine, toy] => {
            s.0["toy"] = json!(toy);
            s.0["trouble"] = json!("restart");
            let dir = Path::new(dir);
            assert_eq!(Left::file(dir).is_file(), step == "second", "the first program leaves left.json, the second needs it");
            let mut r = run_in(&s, engine_named(&s, engine).as_ref(), "100", Some(dir));
            let mut why = survived(&s, &r);
            if r["engine_before"] == r["commit"] || r["engine_before"].is_null() {
                why.push("it is no other version".into());
            }
            r["trouble"] = json!("restart_newer");
            r["survived"] = json!(why.is_empty());
            r["why"] = json!(why);
            println!("{HEAD}");
            show(&r);
            println!("SURVIVED restart_newer: {}", if why.is_empty() { "yes".into() } else { format!("NO: {}", why.join("; ")) });
        }
        ["--plan", toy, rate] => {
            s.0["toy"] = json!(toy);
            let asked: f64 = rate.parse().expect("a rate an hour");
            let p = plan(&s, asked, s.0["rungs"][rate][0].as_f64().expect("a rung of the settings"));
            for (i, c) in p.changes.iter().enumerate() {
                let of = |x: Option<usize>| x.map_or("-".to_string(), name_of);
                let edits: Vec<String> = c.edits.iter().map(|(k, v)| format!("{}={v}", path_of(&s, k.file))).collect();
                let read_by: Vec<&str> = p.tests.iter().zip(&p.infos).filter(|(t, _)| c.edits.iter().any(|e| t.files.contains(&e.0.file))).map(|(_, i)| i.name.as_str()).collect();
                println!("PLAN {} {:.1} {:?} fault={:?} follows={} built_on={} {} read_by={}", name_of(i), c.at / 60.0, c.kind, c.fault, of(c.follows), of(c.built_on), edits.join(","), read_by.join(","));
            }
        }
        ["--limit", toy] => {
            s.0["toy"] = json!(toy);
            println!("{HEAD}");
            let rungs = s.0["rungs"].as_object().expect("rungs").clone();
            let mut rates: Vec<&String> = rungs.keys().collect();
            rates.sort_by_key(|r| r.parse::<u64>().unwrap_or(0));
            let mut said = vec![];
            for rate in rates {
                let asked: f64 = rate.parse().expect("a rate an hour");
                // Long enough that most changes are written while the clock runs, short enough to try several factors.
                let hours = (s.f("limit_changes") / asked).max(s.f("author_min") / 60.0 * 1.5);
                let mut best = None;
                for factor in s.0["limit_factors"].as_array().expect("limit_factors").clone() {
                    s.0["rungs"][rate] = json!([hours, 5, factor]);
                    let r = run(&s, &Everything, rate);
                    show(&r);
                    if r["board_on_time"] == true && r["acted_slower_pct"].as_f64().is_some_and(|x| x <= 10.0) {
                        best = Some(factor);
                        break;
                    }
                }
                said.push(format!("BOARD LIMIT {rate} an hour: {}", best.map_or("late at every factor tried".into(), |f| format!("{f} times the clock"))));
            }
            println!("{}", said.join("\n"));
        }
        [engine, rate, toy] => {
            s.0["toy"] = json!(toy);
            println!("{HEAD}");
            show(&run(&s, engine_named(&s, engine).as_ref(), rate));
        }
        _ => panic!("land_scoreboard ENGINE RATE TOY | --check TOY | --limit TOY | --scale [CASE...] | --newer first|second DIR ENGINE TOY | --table FILE  [--set name=value]..."),
    }
}
