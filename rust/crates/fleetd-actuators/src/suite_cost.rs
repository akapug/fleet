//! What each test suite costs a run, in CPU seconds with its compiling in it, held at the lowest it has been. This is the
//! one guard against tests growing fat: lines and test counts see only half of it, and wall time sees the node's day.
//!
//! A suite is a named part of the land gates (gate-costs.jsonl), or for another project the green jobs whose
//! command holds the words `scoreboard.cost.suites` gives for it. The same work takes 1 CPU second on the fastest
//! node and up to 4 on the slowest, so every number here, and the land door's (work_cost.rs), is counted at one
//! node's speed: [`Speeds`] reads from the last week's gates how many times its CPU each other node takes for each
//! suite.
//!
//! The lower number holds by itself. A suite past the room for noise ([`ROOM`]) is said once, and
//! nothing is stopped. A commit that raises a suite on purpose carries one line,
//! `Test-Cost: SUITE: WORD: what is lost without it`, WORD one of [`DANGERS`], and the raised number is the one that holds.
//! Seconds are what is held, never how many tests there are: many small tests cost next to nothing, a few big ones most.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const DAY: f64 = 86400.0;
/// A run that used less is no run of the suite: the gate found nothing of it to do.
const RUN_MIN_S: f64 = 20.0;
/// A suite that uses less than this at one speed is not judged: its noise is most of it.
const SUITE_MIN_S: f64 = 60.0;
/// The dangers a dearer suite may name, the words of a test's own `// danger: WORD: WHAT` line.
const DANGERS: [&str; 10] = ["money", "login", "secret", "lost-data", "refusal", "revert", "release", "reached-people", "false-green", "stuck"];
/// The fewest words that say what is lost without the test.
const WHAT_MIN_WORDS: usize = 3;
/// The last runs a suite's number is the median of, and the fewest it is said for.
const LAST_RUNS: usize = 20;
const RUNS_MIN: usize = 10;
/// The fewest runs of a suite on a node that its speed is read from.
const NODE_RUNS_MIN: usize = 3;
/// How many times its least CPU a suite may use before it counts as dearer: two runs of the same work differ by a tenth.
const ROOM: f64 = 1.15;
/// The readings in a row over the room before it is said.
const HOLD_READINGS: u64 = 2;

/// One green run of a suite.
#[derive(Clone, Debug)]
pub struct Run {
    pub suite: String,
    pub node: String,
    pub at: f64,
    /// As the node used it; [`Speeds::even`] counts it at one speed.
    pub cpu_s: f64,
}

/// A `Test-Cost: SUITE: WORD: WHAT` line of a commit on main; `why` is WORD: WHAT.
#[derive(Clone, Debug)]
pub struct Reason {
    pub sha: String,
    pub suite: String,
    pub why: String,
}

/// The reasons in `git log --format=%x01%H%n%B`.
pub fn reasons(log: &str) -> Vec<Reason> {
    log.split('\u{1}').filter_map(|commit| commit.split_once('\n')).flat_map(|(sha, body)| {
        body.lines().filter_map(|l| l.strip_prefix("Test-Cost:")?.split_once(": ")).map(|(suite, why)| (suite.trim(), why.trim()))
            .filter(|(suite, why)| !suite.is_empty() && why.split_once(": ").is_some_and(|(word, what)| DANGERS.contains(&word) && what.split_whitespace().count() >= WHAT_MIN_WORDS))
            .map(|(suite, why)| Reason { sha: sha.trim().to_owned(), suite: suite.to_owned(), why: why.to_owned() }).collect::<Vec<_>>()
    }).collect()
}

pub(crate) fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    (n > 0).then(|| (v[(n - 1) / 2] + v[n / 2]) / 2.0)
}

/// How many times the CPU of one node, the unit, each other takes for the same work.
#[derive(Clone, Debug, Default)]
pub struct Speeds {
    unit: String,
    nodes: BTreeMap<String, f64>,
    suites: BTreeMap<(String, String), f64>,
}

impl Speeds {
    /// Read from green runs of the same suites on every node: the median of each suite on each, against the unit's. The unit
    /// stays the one `old` had while the runs still hold it; it is the fastest at first. When it must change, the new speeds
    /// are scaled to the old ones, so a limit made with those still means the same.
    pub fn read(runs: &[Run], old: &Value) -> Speeds {
        let mut used: BTreeMap<(&str, &str), Vec<f64>> = BTreeMap::new();
        for r in runs.iter().filter(|r| r.cpu_s >= RUN_MIN_S) {
            used.entry((&r.suite, &r.node)).or_default().push(r.cpu_s);
        }
        let mid: BTreeMap<(&str, &str), f64> = used.into_iter().filter(|(_, v)| v.len() >= NODE_RUNS_MIN).filter_map(|(k, v)| Some((k, median(v)?))).collect();
        let against = |unit: &str| -> Speeds {
            let suites: BTreeMap<(String, String), f64> = mid.iter().filter_map(|((s, n), v)| Some((((*s).to_owned(), (*n).to_owned()), v / mid.get(&(*s, unit))?))).collect();
            let mut by: BTreeMap<String, Vec<f64>> = BTreeMap::new();
            for ((_, n), v) in &suites {
                by.entry(n.clone()).or_default().push(*v);
            }
            Speeds { unit: unit.to_owned(), nodes: by.into_iter().filter_map(|(n, v)| Some((n, median(v)?))).collect(), suites }
        };
        let was: BTreeMap<String, f64> = old["nodes"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect();
        let names: BTreeSet<&str> = mid.keys().map(|(_, n)| *n).collect();
        if let Some(unit) = old["unit"].as_str().filter(|u| names.contains(u)) {
            return against(unit);
        }
        // Against any one node the fastest is the one that takes the least; the most compared node is that one.
        let Some(any) = names.iter().max_by_key(|n| mid.keys().filter(|(_, m)| m == *n).count()) else {
            return Speeds { unit: old["unit"].as_str().unwrap_or_default().to_owned(), nodes: was, suites: BTreeMap::new() };
        };
        let fastest = against(any).nodes.into_iter().min_by(|a, b| a.1.total_cmp(&b.1)).map_or_else(|| (*any).to_owned(), |(n, _)| n);
        let mut now = against(&fastest);
        if let Some(scale) = median(now.nodes.iter().filter_map(|(n, v)| Some(was.get(n)? / v)).collect()) {
            now.nodes.values_mut().chain(now.suites.values_mut()).for_each(|v| *v *= scale);
        }
        now
    }

    /// The CPU the unit would have taken for what `node` took `cpu` for. None: no gate has yet shown this node's speed.
    pub fn even(&self, suite: &str, node: &str, cpu: f64) -> Option<f64> {
        self.suites.get(&(suite.to_owned(), node.to_owned())).or_else(|| self.nodes.get(node)).map(|times| cpu / times)
    }

    pub fn to_json(&self) -> Value {
        json!({"unit": self.unit, "nodes": self.nodes})
    }
}

/// The pass stamps every observed row with its own time. Older rows are history,
/// not another observation, even when an old snapshot still says `dearer`.
fn observed(row: &Value, at: Option<f64>) -> bool {
    at.is_some() && row["at"].as_f64() == at
}

pub(crate) fn retire_missing(suites: &mut Value, at: Option<f64>) {
    for (_, row) in suites.as_object_mut().into_iter().flatten() {
        if row.is_object() && !observed(row, at) {
            row["last_s"] = Value::Null;
            row["times"] = Value::Null;
            row["runs"] = Value::Null;
            row["readings"] = json!(0);
            row["evidenced"] = Value::Null;
            row["status"] = json!("not observed");
        }
    }
}

/// Every suite after this reading, and the warnings owed. `old` is what this returned last; `runs` are the last day's.
pub fn pass(old: &Value, runs: &[Run], speeds: &Speeds, reasons: &[Reason], now: f64) -> (Value, Vec<Value>) {
    let mut by: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
    for r in runs.iter().filter(|r| r.cpu_s >= RUN_MIN_S) {
        if let Some(even) = speeds.even(&r.suite, &r.node, r.cpu_s) {
            by.entry(&r.suite).or_default().push((r.at, even));
        }
    }
    let mut out = old.as_object().cloned().unwrap_or_default();
    let mut warnings = Vec::new();
    for (suite, mut runs) in by {
        runs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let was = out.get(suite).cloned().unwrap_or(Value::Null);
        let of = |runs: &[(f64, f64)]| if runs.len() < RUNS_MIN { None } else { median(runs.iter().map(|r| r.1).collect()) };
        let is = of(&runs[runs.len().saturating_sub(LAST_RUNS)..]);
        let (mut lowest, mut set_at, mut raised) = (was["lowest_s"].as_f64(), was["set_at"].as_f64().unwrap_or(now), was["raised"].clone());
        // Once a day and over all its runs, so that no lucky hour becomes the number.
        if lowest.is_none() || now - set_at >= DAY {
            if let Some(day) = of(&runs).filter(|day| lowest.is_none_or(|low| *day < low)) {
                (lowest, set_at) = (Some(day), now);
            }
        }
        let mut spent: Vec<Value> = was["spent"].as_array().cloned().unwrap_or_default();
        let dearer = |lowest: Option<f64>| is.zip(lowest).map(|(is, low)| is / low).filter(|times| *times > ROOM);
        if let (Some(times), Some(reason)) = (dearer(lowest), reasons.iter().find(|r| r.suite == suite && !spent.contains(&json!(r.sha)))) {
            spent.push(json!(reason.sha));
            raised = json!({"sha": reason.sha, "why": reason.why, "times": times, "at": now});
            (lowest, set_at) = (is, now);
        }
        let small = is.is_some_and(|is| is < SUITE_MIN_S);
        let over = dearer(lowest).filter(|_| !small);
        // A poll is not evidence: a reading counts only on a run newer than the newest one the last reading counted, so
        // the same jobs read again an hour later do not confirm a rise themselves, and a page already sent stands.
        // A row from before this holds no such time and counts its reading as before; back within the room, the streak
        // starts over and so does the evidence with it.
        let newest = runs.iter().map(|r| r.0).max_by(f64::total_cmp);
        let newer = match (was["evidenced"].as_f64(), newest) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(was), Some(run)) => run > was,
        };
        let readings = over.as_ref().map_or(0, |_| was["readings"].as_u64().unwrap_or(0) + u64::from(newer));
        let evidenced = over.as_ref().map(|_| newest);
        if let Some(times) = over.filter(|_| readings >= HOLD_READINGS) {
            warnings.push(json!({"key": format!("suite:{suite}"), "seat": Value::Null, "text": format!(
                "the suite {suite} now uses {times:.2} times the least CPU it has used (compiling included, every node at one speed; {ROOM} is the room for noise). \
                 A change that landed since made it dearer. If a danger needs it, its commit says so in one line, Test-Cost: {suite}: WORD: WHAT IS LOST WITHOUT IT, and the new number holds; else make its dearest tests cheap again (many small ones cost next to nothing). WORD is one of {}. \
                 Nothing is stopped by this. See it: fab score", DANGERS.join(", "))}));
        }
        out.insert(suite.to_owned(), json!({"last_s": is.map(f64::round), "lowest_s": lowest.map(f64::round), "times": is.zip(lowest).map(|(is, low)| is / low), "runs": runs.len(), "set_at": set_at,
            "raised": raised, "spent": spent, "readings": readings, "evidenced": evidenced, "at": now, "status": if over.is_some() { "dearer" } else if is.is_none() { "too few runs" } else if small { "too small to judge" } else { "within" }}));
    }
    let mut suites = Value::Object(out);
    retire_missing(&mut suites, Some(now));
    (suites, warnings)
}

/// How many test programs cargo links for each crate, read from the tree with no build: its unit tests, each of its
/// binaries' and each file of its tests/ that is a program, as cargo finds them (`cargo metadata`'s targets with
/// `test` true). `manifests` is `git grep` over the crates' Cargo.toml for the lines of [`MANIFEST_LINES`], `files`
/// is `git ls-tree` as [`TREE_FORMAT`]. Beside each count what the crate's test code has room for: a big program
/// split builds less for each single test.
pub fn programs_of(manifests: &str, files: &str) -> BTreeMap<String, (u64, u64)> {
    let mut bytes: BTreeMap<&str, u64> = BTreeMap::new();
    let files: Vec<(&str, &str)> = files.lines().filter_map(|f| {
        let (size, path) = f.split_once(' ')?;
        let (of, file) = path.strip_prefix("rust/crates/")?.split_once('/')?;
        if file.starts_with("tests/") && file.ends_with(".rs") {
            *bytes.entry(of).or_default() += size.parse::<u64>().unwrap_or(0);
        }
        Some((of, file))
    }).collect();
    let mut crates: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (path, line) in manifests.lines().filter_map(|l| l.split_once("/Cargo.toml:")) {
        if let Some((_, name)) = path.rsplit_once('/') {
            crates.entry(name).or_default().push(line.trim());
        }
    }
    crates.into_iter().map(|(name, lines)| {
        let own: BTreeSet<&str> = files.iter().filter(|(of, _)| *of == name).map(|(_, f)| *f).collect();
        // The keys of the manifest, a section to each entry; an array section (`[[test]]`) is one entry each time.
        let mut sections: Vec<(&str, BTreeMap<&str, &str>)> = Vec::new();
        for line in lines {
            if line.starts_with('[') {
                sections.push((line.split_once(']').map_or(line, |(head, _)| head).trim_start_matches('['), BTreeMap::new()));
            } else if let (Some((key, value)), Some((_, keys))) = (line.split_once('='), sections.last_mut()) {
                keys.insert(key.trim(), value.trim().trim_start_matches('"').split(['"', ' ', '#']).next().unwrap_or(""));
            }
        }
        let package = |key: &str| sections.iter().find(|(s, _)| *s == "package").and_then(|(_, keys)| keys.get(key).copied());
        // Every program by its source file, and whether cargo tests it: first those cargo finds by itself, then those named.
        let mut found: BTreeMap<String, bool> = BTreeMap::new();
        if package("autolib") != Some("false") && own.contains("src/lib.rs") {
            found.insert("src/lib.rs".into(), true);
        }
        if package("autobins") != Some("false") && own.contains("src/main.rs") {
            found.insert("src/main.rs".into(), true);
        }
        for (auto, dir) in [("autobins", "src/bin/"), ("autotests", "tests/")] {
            if package(auto) != Some("false") {
                found.extend(own.iter().filter(|f| f.strip_prefix(dir).is_some_and(|f| f.strip_suffix("/main.rs").or(f.strip_suffix(".rs")).is_some_and(|n| !n.contains('/')))).map(|f| ((*f).to_owned(), true)));
            }
        }
        for (section, keys) in &sections {
            let dir = match *section { "lib" => "src/lib.rs", "bin" => "src/bin/", "test" => "tests/", _ => continue };
            let named = keys.get("name").copied().unwrap_or_default();
            let path = keys.get("path").map(|p| (*p).to_owned()).unwrap_or_else(|| match *section {
                "lib" => dir.to_owned(),
                "bin" if Some(named) == package("name") && own.contains("src/main.rs") => "src/main.rs".to_owned(),
                _ => Some(format!("{dir}{named}/main.rs")).filter(|p| own.contains(p.as_str())).unwrap_or_else(|| format!("{dir}{named}.rs")),
            });
            found.insert(path, keys.get("test") != Some(&"false"));
        }
        let room = 1 + bytes.get(name).copied().unwrap_or(0).div_ceil(PROGRAM_BYTES);
        (name.to_owned(), (found.values().filter(|tested| **tested).count() as u64, room))
    }).collect()
}

/// The test code one program may well hold, about 10,000 lines.
const PROGRAM_BYTES: u64 = 500_000;

/// How [`programs_of`] reads the tree.
pub const TREE_FORMAT: &str = "--format=%(objectsize) %(path)";

/// The manifest lines [`programs_of`] needs: every section's head and the keys that say what is a program.
pub const MANIFEST_LINES: &str = r"^[[:space:]]*(\[|(name|path|test|autolib|autobins|autotests)[[:space:]]*=)";

/// Every crate's test programs after this reading, and the warnings owed. Each program links its whole crate and is built
/// again in every cut, so the count may fall and rises only as far as the crate's test code has room for ([`PROGRAM_BYTES`]). Past that the
/// least a crate has had holds; a commit that needs one more says so, `Test-Cost: programs/CRATE: WORD: WHAT`. It is never the number of tests.
pub fn programs(old: &Value, is: &BTreeMap<String, (u64, u64)>, reasons: &[Reason], now: f64) -> (Value, Vec<Value>) {
    let (mut out, mut warnings) = (serde_json::Map::new(), Vec::new());
    for (name, &(is, room)) in is {
        let was = &old[name];
        let key = format!("programs/{name}");
        let mut spent: Vec<Value> = was["spent"].as_array().cloned().unwrap_or_default();
        let (mut lowest, mut raised) = (was["lowest"].as_u64().map_or(is, |low| low.min(is)), was["raised"].clone());
        if let Some(reason) = reasons.iter().find(|r| is > lowest && r.suite == key && !spent.contains(&json!(r.sha))) {
            spent.push(json!(reason.sha));
            raised = json!({"sha": reason.sha, "why": reason.why, "from": lowest, "at": now});
            lowest = is;
        }
        if is > lowest.max(room) {
            warnings.push(json!({"key": format!("suite:{key}"), "seat": Value::Null, "text": format!(
                "{name} now has {is} test programs, {lowest} at its fewest, and test code for {room} (one for about 10,000 lines). Each links the whole crate and is built again in every cut. Put the new test file into one of the crate's suites (as many tests as it needs); \
                 if it must be a program of its own, its commit says so in one line, Test-Cost: {key}: WORD: WHAT IS LOST WITHOUT IT, WORD one of {}. Nothing is stopped by this. See it: fab score", DANGERS.join(", "))}));
        }
        out.insert(name.clone(), json!({"is": is, "lowest": lowest, "room": room, "raised": raised, "spent": spent}));
    }
    (Value::Object(out), warnings)
}

/// The test programs as `fab score` prints them: the total, the crates with the most, and those over their fewest.
pub fn program_line(doc: &Value) -> Option<String> {
    let mut crates: Vec<(&String, u64, u64)> = doc.as_object()?.iter().map(|(k, v)| (k, v["is"].as_u64().unwrap_or(0), v["lowest"].as_u64().max(v["room"].as_u64()).unwrap_or(0))).collect();
    crates.sort_by_key(|(_, is, low)| (is <= low, std::cmp::Reverse(*is)));
    let words = |(name, is, low): &(&String, u64, u64)| if is > low { format!("{name} {is}, OVER the {low} it has room for") } else { format!("{name} {is}") };
    (!crates.is_empty()).then(|| format!("  test programs cargo links (a crate's own unit tests and each binary's count too): {}; {}", crates.iter().map(|c| c.1).sum::<u64>(), crates.iter().take(6).map(words).collect::<Vec<_>>().join(", ")))
}

/// The suites as `fab score` prints them, the dearest first.
pub fn lines(doc: &Value, at: f64) -> Vec<String> {
    let mut suites: Vec<(&String, &Value)> = doc.as_object().into_iter().flatten().filter(|(_, row)| observed(row, Some(at))).collect();
    suites.sort_by(|a, b| b.1["last_s"].as_f64().unwrap_or(0.0).total_cmp(&a.1["last_s"].as_f64().unwrap_or(0.0)));
    if suites.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["  test suites, CPU seconds a run with compiling, every node at one speed (warns only):".to_owned()];
    for (name, s) in suites {
        let times = s["times"].as_f64().map_or_else(|| "UNKNOWN".to_owned(), |t| format!("x{t:.2} its lowest"));
        // A suite with no median of its own (under RUNS_MIN runs, or one retired) says UNKNOWN, never 0 s: a zero here
        // reads as a suite that costs nothing, and the run count and the status beside it are what is true.
        let seconds = s["last_s"].as_f64().map_or_else(|| "UNKNOWN".to_owned(), |v| format!("{} s", v.round()));
        let raised = s["raised"]["why"].as_str().map_or_else(String::new, |why| format!("; raised by {}: {why}", s["raised"]["sha"].as_str().unwrap_or("?").get(..10).unwrap_or("?")));
        out.push(format!("      {name}: {seconds}, {times}, {} runs: {}{raised}", s["runs"], s["status"].as_str().unwrap_or("unknown")));
    }
    out.push("      not in fab's record: the CPU of each test (so no list of the dearest), servers started, git repositories built, bytes written".to_owned());
    out
}


#[test]
fn brief17137_a_missing_median_is_not_zero_cpu() {
    let mut rs = Vec::new();
    for (name, n) in [("toy/few", 9), ("toy/enough", 10)] {
        rs.extend((0..n).map(|i| Run { suite:name.into(), node:"unit".into(), at:f64::from(i), cpu_s:120.0 }));
    }
    let (doc, pages) = pass(&Value::Null, &rs, &Speeds::read(&rs, &Value::Null), &[], 20.0);
    assert!(pages.is_empty() && doc["toy/few"]["last_s"].is_null());
    let text = lines(&doc, 20.0).join("\n");
    assert!(text.contains("toy/enough: 120 s"), "{text}");
    let few = text.lines().find(|s| s.contains("toy/few:")).unwrap();
    assert!(few.contains("9 runs") && few.contains("too few runs") && !few.contains(": 0 s"), "{few}");
}
