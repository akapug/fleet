//! The one table of work kinds (`job.kinds`): what each kind of work needs from a node, one row a kind.
//!
//! fab treated every job by one rule, a core count and a CPU weight, and the exceptions grew around it, each asking
//! again whether a job was land work, a declared gate or a quiet ask. A row says it once and placement reads the
//! row.
//!
//! A kind belongs to a STEP: one gate compiles, runs plain tests, waits, times and stages, so a gate has no work of its own
//! and is the sum of its steps. `own_cores` is therefore given to a step while it runs (crate::own_cores), and a step says its
//! kind there. The other columns are what a whole job asks of its node. A job of one program (a clippy run, a card server)
//! is one step and takes that kind's row.
//!
//! A job's rows, in the order they are read:
//!   1. markers: every row matched by a class (the land marker), a gate declaration or a quiet ask. They hold together,
//!      the stricter value of each column, and nothing the submitter says sheds them;
//!   2. its own word, `fab test --work-kind WORD` (`placement.work_kind`): that row, joined to the markers' the same way;
//!   3. with neither, the first row its verb, its requirements, its program family or its priority matches;
//!   4. else the row `other`, which as shipped needs what every job did before the table.
//!
//! What a kind costs is kept beside what it asked: a finished job's `kind_use` is the core-seconds it held, used
//! and left idle, with a line a step, and `fab status --waits` sums them by kind. A row that holds cores is judged
//! by that number.

use crate::store::JobRecord;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// The table: a list of rows, read live. A row naming a shipped kind replaces only the columns it names; a new kind is read
/// before the shipped rows that are no markers.
pub const TABLE_KEY: &str = "job.kinds";
/// The hello feature of a fabd that takes `placement.work_kind` (go/client/internal/fabd leaves it out for one that does not name it).
pub const FEATURE: &str = "work-kinds/1";
/// The submitter's own word on the job record.
pub const WORD_KEY: &str = "work_kind_ask";
/// The job's kind on its record: `{kind, why, nature, needs}`. `nature` is the row its word or program chose, as read at submit.
pub const KIND_KEY: &str = "work_kind";
/// What a finished job's grant cost: `{kind, wall_s, held_core_s, used_core_s, idle_core_s, steps}`.
pub const USE_KEY: &str = "kind_use";
/// Its `start` (crate::start_use): `[age band, share of the grant used then, share used from then to the end]` each.
pub const START_KEY: &str = "start";
/// The kind of a step that measures time: scripts/cargo-test-par runs its binary one test at a time.
pub const TIMED_STEP: &str = "timed-test";
/// The kind of a job no row matches.
pub const OTHER: &str = "other";

/// How much of its grant a job is guaranteed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cores {
    /// Its least; the rest of an elastic grant is what the node has free.
    Shared,
    /// Its whole grant.
    Whole,
    /// A gate's least (placement.gate_min_cores, or its measured width: JobEngine::guaranteed_of).
    Gate,
}

/// Whether fab may stop a job and requeue it for a reserve's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stop {
    Yes,
    /// Only the train gate may, and only while the attempt is younger than PREGATE_BUMP_MAX_AGE_S (engine.rs).
    Young,
    No,
}

/// The busy cores per thread past which a node takes no job of the kind, for placement.timing_patience_s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Load { GateBar, At(f64), Both(f64) }

fn join_load(a: Option<Load>, b: Option<Load>) -> Option<Load> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(Load::GateBar), Some(Load::GateBar)) => Some(Load::GateBar),
        (Some(Load::At(x)), Some(Load::At(y))) => Some(Load::At(x.min(y))),
        (Some(Load::GateBar), Some(Load::At(x))) | (Some(Load::At(x)), Some(Load::GateBar)) => Some(Load::Both(x)),
        (Some(Load::Both(x)), Some(Load::At(y))) | (Some(Load::At(y)), Some(Load::Both(x))) => Some(Load::Both(x.min(y))),
        (Some(Load::Both(x)), Some(Load::GateBar)) | (Some(Load::GateBar), Some(Load::Both(x))) => Some(Load::Both(x)),
        (Some(Load::Both(x)), Some(Load::Both(y))) => Some(Load::Both(x.min(y))),
    }
}

fn eval_load(l: Option<Load>, gate_bar: Option<f64>) -> Option<f64> {
    match l? {
        Load::GateBar => gate_bar,
        Load::At(x) => Some(x),
        Load::Both(x) => Some(gate_bar.map_or(x, |g| g.min(x))),
    }
}

/// Where a job's temp folder goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tmp {
    /// RAM when its need fits there, else disk.
    Auto,
    Disk,
}

/// The weight class a kind's scope takes in place of its priority's (CPU_WEIGHT_CLASS_FACTOR). Never a gate's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weight { Normal, Background }

/// One row's columns, or a job's rows joined.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Needs {
    pub cores: Cores,
    /// Whole physical cores, every thread of each, one step of the kind holds while it runs.
    pub own_cores: u32,
    pub load_max: Option<Load>,
    /// `load_max` binds only a job that declared its wall or a core-speed floor.
    pub load_if_timed: bool,
    /// Additional timed-only bar kept when an unconditional bar (`load_max`) is joined with a timed-only bar.
    load_timed_max: Option<Load>,
    /// Jobs of the kind at once on one node's hot store, and the row that says so (what is counted together).
    pub per_disk_max: Option<(u32, usize)>,
    /// The least memory a job is charged that asked none, while its own kind is unmeasured and the scratch book has no run of
    /// a program it runs (compiler_use.rs programs_memory); None charges what is known alone.
    pub memory_gb: Option<u64>,
    pub stop: Stop,
    /// How long a start of the kind counts the part of its grant the node's CPU reading does not show yet, as an exponential
    /// decay's seconds (JobEngine::ramp_of); 0 counts a start the reading saw as ramped.
    pub ramp_s: u64,
    /// Whether a reserve may lend it cores (crate::reserves).
    pub borrow: bool,
    pub weight: Option<Weight>,
    /// The share of its ask a job of the kind waits to start on, and the seconds from its queueing it waits before it starts on
    /// its own least (JobEngine::start_width); 0 of either starts it on its least at once.
    pub start_share: f64,
    pub start_wait_s: u64,
    /// Where its temp folder may live (JobEngine::job_tmp_on): auto takes RAM where that fits, disk never does.
    pub tmp: Tmp,
}

impl Needs {
    pub const OTHER: Needs = Needs { cores: Cores::Shared, own_cores: 0, load_max: None, load_if_timed: false, load_timed_max: None, per_disk_max: None, memory_gb: Some(6), stop: Stop::Yes, ramp_s: 60, borrow: true, weight: None, start_share: 0.0, start_wait_s: 0, tmp: Tmp::Auto };

    /// Whether admission holds the grant past the job's least.
    pub fn held(&self) -> bool { self.cores != Cores::Shared }

    fn always_load(&self) -> Option<Load> { if self.load_if_timed { None } else { self.load_max } }
    fn timed_load(&self) -> Option<Load> { join_load(self.load_timed_max, self.load_if_timed.then_some(self.load_max).flatten()) }

    /// The load bar that binds a job, `timed` when it declared its wall or a floor; `gate_bar` is placement.gate_max_runq_per_core.
    pub fn load_bar(&self, gate_bar: Option<f64>, timed: bool) -> Option<f64> {
        let a = eval_load(self.always_load(), gate_bar);
        let t = if timed { eval_load(self.timed_load(), gate_bar) } else { None };
        match (a, t) { (Some(x), Some(y)) => Some(x.min(y)), (x, y) => x.or(y) }
    }

    /// True when the active `load_bar` came strictly from a row's numeric `load_max` rather than `gate_bar`.
    pub fn load_bar_from_kind(&self, gate_bar: Option<f64>, timed: bool) -> bool {
        let active = if timed { join_load(self.always_load(), self.timed_load()) } else { self.always_load() };
        match active {
            Some(Load::At(_)) => true,
            Some(Load::Both(x)) => gate_bar.is_none_or(|g| x < g),
            _ => false,
        }
    }

    /// Both rows' needs at once: the stricter of each column.
    fn join(self, b: Needs) -> Needs {
        let smaller = |x: Option<(u32, usize)>, y: Option<(u32, usize)>| match (x, y) { (Some(p), Some(q)) => Some(if q.0 < p.0 { q } else { p }), (p, q) => p.or(q) };
        let always = join_load(self.always_load(), b.always_load());
        let timed = join_load(self.timed_load(), b.timed_load());
        let (load_max, load_if_timed, load_timed_max) = if always.is_some() {
            (always, false, timed)
        } else {
            (timed, timed.is_some(), None)
        };
        Needs {
            // A gate that also asks a quiet node keeps a gate's least, as before the table.
            cores: if self.cores == Cores::Gate || b.cores == Cores::Gate { Cores::Gate } else if self.held() { self.cores } else { b.cores },
            own_cores: self.own_cores.max(b.own_cores),
            load_max,
            load_if_timed,
            load_timed_max,
            per_disk_max: smaller(self.per_disk_max, b.per_disk_max),
            memory_gb: self.memory_gb.max(b.memory_gb),
            stop: self.stop.max(b.stop),
            ramp_s: self.ramp_s.max(b.ramp_s),
            borrow: self.borrow && b.borrow,
            weight: match (self.weight, b.weight) {
                (Some(Weight::Normal), _) | (_, Some(Weight::Normal)) => Some(Weight::Normal),
                (x, y) => x.or(y),
            },
            start_share: self.start_share.max(b.start_share),
            start_wait_s: self.start_wait_s.max(b.start_wait_s),
            tmp: if self.tmp == Tmp::Disk { self.tmp } else { b.tmp },
        }
    }

    fn doc(&self) -> Value {
        let load_val = |l: Option<Load>| match l {
            None => Value::Null,
            Some(Load::GateBar) => json!("gate"),
            Some(Load::At(n)) => json!(n),
            Some(Load::Both(n)) => json!(["gate", n]),
        };
        json!({
            "cores": match self.cores { Cores::Shared => "shared", Cores::Whole => "whole", Cores::Gate => "gate" },
            "own_cores": self.own_cores,
            "load_max": load_val(self.load_max),
            "load_if_timed": self.load_if_timed, "per_disk_max": self.per_disk_max.map(|p| p.0), "memory_gb": self.memory_gb,
            "stop": match self.stop { Stop::Yes => "yes", Stop::Young => "young", Stop::No => "no" },
            "ramp_s": self.ramp_s, "borrow": self.borrow,
            "weight": self.weight.map(Weight::class), "start_share": self.start_share, "start_wait_s": self.start_wait_s,
            "tmp": match self.tmp { Tmp::Auto => "auto", Tmp::Disk => "disk" },
        })
    }
}

impl Weight {
    pub fn class(self) -> &'static str { match self { Weight::Normal => "normal", Weight::Background => "background" } }
}

/// How a job is known to be of a kind: any one of these.
#[derive(Debug, Clone, Default, PartialEq)]
struct Match {
    /// JobEngine::job_class_of (the land marker).
    class: Vec<String>,
    /// A gate declaration (JobEngine::declared_gate).
    gate: bool,
    /// placement.quiet.
    quiet: bool,
    verb: Vec<String>,
    /// A requirement key (`browser=chromium`: `browser`).
    requires: Vec<String>,
    /// A program it runs (crate::programs): its first words, or with one `*` the program's file name (`*-test`, `test_*`).
    family: Vec<String>,
    priority: Vec<String>,
}

impl Match {
    fn marker(&self) -> bool { !self.class.is_empty() || self.gate || self.quiet }

    fn matches(&self, s: &Signs<'_>) -> bool {
        let has = |list: &[String], word: &str| list.iter().any(|w| w == word);
        if has(&self.class, s.class) || (self.gate && s.gate) || (self.quiet && s.quiet) { return true; }
        if s.verb.is_some_and(|v| has(&self.verb, v)) { return true; }
        if s.requires.iter().any(|r| has(&self.requires, r.split('=').next().unwrap_or(r))) { return true; }
        let names = |f: &str, w: &str| match w.split_once('*') {
            Some((head, tail)) => { let file = fleetd_infra::shell::basename(f.split(' ').next().unwrap_or(f)); file.len() >= head.len() + tail.len() && file.starts_with(head) && file.ends_with(tail) }
            None => f.strip_prefix(w).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
        };
        if s.families.iter().any(|f| self.family.iter().any(|w| names(f, w))) { return true; }
        has(&self.priority, s.priority)
    }

    fn why(&self, s: &Signs<'_>) -> Option<String> {
        let has = |list: &[String], word: &str| list.iter().any(|w| w == word);
        if has(&self.class, s.class) { return Some(format!("class {}", s.class)); }
        if self.gate && s.gate { return Some("a declared gate".into()); }
        if self.quiet && s.quiet { return Some("it asked a quiet node".into()); }
        if let Some(v) = s.verb.filter(|v| has(&self.verb, v)) { return Some(format!("verb {v}")); }
        if let Some(r) = s.requires.iter().find(|r| has(&self.requires, r.split('=').next().unwrap_or(r))) { return Some(format!("requires {r}")); }
        let names = |f: &str, w: &str| match w.split_once('*') {
            Some((head, tail)) => { let file = fleetd_infra::shell::basename(f.split(' ').next().unwrap_or(f)); file.len() >= head.len() + tail.len() && file.starts_with(head) && file.ends_with(tail) }
            None => f.strip_prefix(w).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
        };
        if let Some(f) = s.families.iter().find(|f| self.family.iter().any(|w| names(f, w))) { return Some(format!("program {f}")); }
        has(&self.priority, s.priority).then(|| format!("priority {}", s.priority))
    }
}

/// What a job shows of its kind.
#[derive(Debug, Clone, Default)]
pub struct Signs<'a> {
    /// Its own word, else the nature its record kept from its submit.
    pub word: Option<&'a str>,
    pub class: &'a str,
    pub gate: bool,
    pub quiet: bool,
    pub verb: Option<&'a str>,
    pub requires: Vec<&'a str>,
    /// The family its submitter named, then every program it runs (crate::programs::Programs).
    pub families: Vec<Cow<'a, str>>,
    pub priority: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
struct Row { kind: String, by: Match, needs: Needs }

impl Row {
    /// Gate and land-class rows are set by fab's own markers alone, never claimed by a submitter's `--work-kind`.
    fn reserved(&self) -> bool { !self.by.class.is_empty() || self.by.gate || self.needs.cores == Cores::Gate }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Table { rows: Vec<Row> }

/// The shipped rows. Every job of that day (10,118, replayed) reads the same needs from these rows as from the
/// tests they replaced.
///
/// pre-gate, land-gate, gate: what these had before the table. The load bar is MEASURED (crate::gate_calm). Read by
/// the first word of its script, 4,843 of those jobs were of no kind; read by the programs it runs, 1,145 are, and
/// they used 5 % of the day's CPU time (137 of 2,635 core-hours): 291 were one probe of a second each, and the rest
/// are one-off scripts whose name says nothing (at most 40 jobs and 29 core-hours to a name). Such a caller says
/// its kind (`fab test --work-kind`). load: a script that starts burners beside a test to see it under contention.
/// MEASURED: 30 jobs used 131 core-hours, up to 15 cores on a grant of 4. Its burners need only the cores nobody
/// else wants, so it weighs least: the weight is a GUESS. suite: a whole gate or CI run started by hand, with no
/// land marker (513 jobs, 217 core-hours, p95 14 GiB). It needs what it did; its row keeps it out of `test`, whose
/// jobs are a tenth of it. start_share, start_wait_s: MEASURED on 1309 finished gates of 24 h: 20 ran under a
/// quarter of their ask, 14 of them among the 21 land gates started by hand (kind suite), and stayed that narrow to
/// their end. The other suites read their width as they start too; that they gain by the same share is a GUESS.
/// timed-test: own_cores 1, MEASURED: the same 98 runs of one thread's work in turns on a node 90 % busy took 1.03
/// s in the middle and 1.32 at the ninth decile on shared cores, 0.68 and 1.04 on a core of their own, 0.62 alone.
/// All such steps of a day ran 40 minutes, so that is what the core costs. 20 of 208 flaked tests measure wall
/// time. card, experiment, io-heavy: that day's jobs of these kinds (330, 80, 17) carry no sign fab could read, so
/// only their own word names them, and a research priority an experiment. That a card's work is never stopped for a
/// reserve, an experiment weighs least (it used 0.1 core of 6, MEASURED) and one io-heavy job runs a disk are
/// GUESSES. ramp_s: 60 for every kind, the decay every start had before the table (the previous scheduler's
/// UNSAMPLED_START_TAU_S), a GUESS by kind. A land gate loses nothing by it: what a start has not used is still in
/// its grant, which the land reserve takes back. waiting-test, counting-test: by their own word; they share cores
/// (75 and 27 of 208 flaked tests), as more cores cure neither. MEASURED p90 GiB by kind, to set where a node runs
/// short: browser 6.3, compile 6.1, test 4.5, card 4.9, experiment 8.9. other: the row of a job no other matches,
/// last.
fn shipped() -> Value {
    json!([
        { "kind": "pre-gate", "match": { "class": ["push-proof"] }, "cores": "gate", "load_max": "gate", "load_if_timed": true, "stop": "young", "start_share": 0.25, "start_wait_s": 120 },
        { "kind": "land-gate", "match": { "class": ["land", "gate-authority", "keeper"] }, "cores": "gate", "load_max": "gate", "load_if_timed": true, "stop": "no", "start_share": 0.25, "start_wait_s": 120 },
        { "kind": "gate", "match": { "gate": true }, "cores": "gate", "stop": "no", "borrow": false, "start_share": 0.25, "start_wait_s": 120 },
        { "kind": "timed-test", "match": { "quiet": true }, "cores": "whole", "own_cores": 1, "load_max": "gate", "borrow": false },
        { "kind": "card", "match": {}, "stop": "no" },
        { "kind": "browser", "match": { "requires": ["browser"], "family": ["playwright", "npx playwright"] } },
        { "kind": "io-heavy", "match": {}, "per_disk_max": 1 },
        { "kind": "waiting-test", "match": {} },
        { "kind": "counting-test", "match": {} },
        { "kind": "load", "match": { "family": ["yes", "stress", "stress-ng"] }, "weight": "background" },
        { "kind": "suite", "match": { "family": ["*ci.sh", "checks/run", "scripts/staging-gate", "scripts/test-workspace", "teeth/run"] }, "start_share": 0.25, "start_wait_s": 120 },
        { "kind": "test", "match": { "family": ["cargo test", "cargo nextest", "go test", "pytest", "python3 -m pytest", "python3 -m unittest", "npm test", "npm run test", "pnpm test",
            "pnpm run test", "vitest", "npx vitest", "pnpm vitest", "pnpm exec vitest", "scripts/cargo-test-par", "*-test", "test_*", "*_test.py", "*.test.mjs"] } },
        { "kind": "compile", "match": { "verb": ["BUILD"], "family": ["cargo build", "cargo check", "cargo clippy", "cargo doc", "rustc", "go build", "go vet", "make", "cmake", "ninja", "gradlew",
            "tsc", "npx tsc", "pnpm tsc", "pnpm exec tsc"] } },
        { "kind": "experiment", "match": { "priority": ["research"] }, "weight": "background" },
        { "kind": "other", "match": {} },
    ])
}

fn bad(why: impl std::fmt::Display) -> String {
    format!("policy.{TABLE_KEY} {why}: a list of {{kind, match, cores, own_cores, load_max, load_if_timed, per_disk_max, memory_gb, stop, ramp_s, borrow, weight, start_share, start_wait_s, tmp}}")
}

/// Lay one row's named columns over `row`.
fn lay(row: &mut Row, o: &serde_json::Map<String, Value>, at: usize) -> Result<(), String> {
    let kind = row.kind.clone();
    let no = |what: &str| bad(format!("{kind}: {what}"));
    let count = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    for (key, v) in o {
        match key.as_str() {
            "kind" => {}
            "match" => {
                let m = v.as_object().ok_or_else(|| no("match must be an object"))?;
                let mut by = Match::default();
                for (k, v) in m {
                    let words = || v.as_array().and_then(|a| a.iter().map(|w| w.as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned)).collect::<Option<Vec<_>>>())
                        .ok_or_else(|| no(&format!("match.{k} must be a list of words")));
                    let flag = || v.as_bool().ok_or_else(|| no(&format!("match.{k} must be true or false")));
                    match k.as_str() {
                        "class" => by.class = words()?, "verb" => by.verb = words()?, "requires" => by.requires = words()?,
                        "family" => by.family = words()?, "priority" => by.priority = words()?,
                        "gate" => by.gate = flag()?, "quiet" => by.quiet = flag()?,
                        _ => return Err(no(&format!("match has no sign {k} (class, gate, quiet, verb, requires, family, priority)"))),
                    }
                }
                row.by = by;
            }
            "cores" => row.needs.cores = match v.as_str() { Some("shared") => Cores::Shared, Some("whole") => Cores::Whole, Some("gate") => Cores::Gate, _ => return Err(no("cores must be shared, whole or gate")) },
            "own_cores" => row.needs.own_cores = count(v).ok_or_else(|| no("own_cores must be a count of physical cores"))?,
            "load_max" => row.needs.load_max = match v {
                Value::Null => None,
                Value::String(s) if s == "gate" => Some(Load::GateBar),
                v => Some(Load::At(v.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| no("load_max must be null, \"gate\" (placement.gate_max_runq_per_core) or busy cores per thread above 0"))?)),
            },
            "load_if_timed" => row.needs.load_if_timed = v.as_bool().ok_or_else(|| no("load_if_timed must be true or false"))?,
            "per_disk_max" => row.needs.per_disk_max = if v.is_null() { None } else { Some((count(v).filter(|n| *n > 0).ok_or_else(|| no("per_disk_max must be null or a count above 0"))?, at)) },
            "memory_gb" => row.needs.memory_gb = if v.is_null() { None } else { Some(v.as_u64().filter(|n| *n > 0 && *n <= 1 << 20).ok_or_else(|| no("memory_gb must be null or whole GiB above 0"))?) },
            "stop" => row.needs.stop = match v.as_str() { Some("yes") => Stop::Yes, Some("young") => Stop::Young, Some("no") => Stop::No, _ => return Err(no("stop must be yes, young or no")) },
            "ramp_s" => row.needs.ramp_s = v.as_u64().filter(|n| *n <= 3600).ok_or_else(|| no("ramp_s must be whole seconds from 0 (off) to 3600"))?,
            "borrow" => row.needs.borrow = v.as_bool().ok_or_else(|| no("borrow must be true or false"))?,
            "weight" => row.needs.weight = match v { Value::Null => None, v => Some(match v.as_str() { Some("normal") => Weight::Normal, Some("background") => Weight::Background, _ => return Err(no("weight must be null, normal or background")) }) },
            "start_share" => row.needs.start_share = v.as_f64().filter(|f| (0.0..=1.0).contains(f)).ok_or_else(|| no("start_share must be a number from 0 (off) to 1"))?,
            "start_wait_s" => row.needs.start_wait_s = v.as_u64().filter(|n| *n <= 86_400).ok_or_else(|| no("start_wait_s must be whole seconds from 0 (off) to 86400"))?,
            "tmp" => row.needs.tmp = match v.as_str() { Some("auto") => Tmp::Auto, Some("disk") => Tmp::Disk, _ => return Err(no("tmp must be auto or disk")) },
            _ => return Err(no(&format!("there is no column {key}"))),
        }
    }
    Ok(())
}

static SHIPPED_TABLE: LazyLock<Table> = LazyLock::new(|| Table::read(None).unwrap_or(Table { rows: Vec::new() }));

impl Table {
    /// The shipped rows alone.
    pub fn shipped() -> Table { SHIPPED_TABLE.clone() }

    /// The shipped rows with `live`'s laid over them.
    pub fn read(live: Option<&Value>) -> Result<Table, String> {
        let mut rows: Vec<Row> = Vec::new();
        let mut own: Vec<Row> = Vec::new();
        for (list, is_shipped) in [(Some(&shipped()), true), (live, false)] {
            let Some(list) = list.filter(|l| !l.is_null()) else { continue };
            let mut seen: Vec<&str> = Vec::new();
            for r in list.as_array().ok_or_else(|| bad("must be a list"))? {
                let o = r.as_object().ok_or_else(|| bad("rows must be objects"))?;
                let kind = o.get("kind").and_then(Value::as_str)
                    .filter(|k| !k.is_empty() && k.len() <= 32 && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
                    .ok_or_else(|| bad("rows need a kind: lower-case letters, digits and - (at most 32)"))?;
                if seen.contains(&kind) { return Err(bad(format!("names {kind} twice"))); }
                seen.push(kind);
                let at = rows.len() + own.len();
                if let Some(row) = rows.iter_mut().find(|r| r.kind == kind) { lay(row, o, at)?; continue; }
                let mut row = Row { kind: kind.to_owned(), by: Match::default(), needs: Needs::OTHER };
                lay(&mut row, o, at)?;
                if is_shipped { rows.push(row) } else { own.push(row) }
            }
        }
        own.append(&mut rows);
        // Two rows never share a count: the index is the row's own.
        for (at, row) in own.iter_mut().enumerate() { if let Some(p) = &mut row.needs.per_disk_max { p.1 = at; } }
        Ok(Table { rows: own })
    }

    /// The rows jobs are read by, in the order they are read, as job.kinds writes them: the shipped ones with the live value laid over.
    pub fn doc_rows(&self) -> Value {
        self.rows.iter().map(|r| {
            let mut row = r.needs.doc();
            row["kind"] = json!(r.kind);
            let mut by = serde_json::Map::new();
            for (sign, words) in [("class", &r.by.class), ("verb", &r.by.verb), ("requires", &r.by.requires), ("family", &r.by.family), ("priority", &r.by.priority)] {
                if !words.is_empty() { by.insert(sign.to_owned(), json!(words)); }
            }
            for (sign, on) in [("gate", r.by.gate), ("quiet", r.by.quiet)] { if on { by.insert(sign.to_owned(), json!(true)); } }
            row["match"] = Value::Object(by);
            row
        }).collect()
    }

    /// The physical cores a step that runs one timed test holds, whatever job it is in (crate::own_cores).
    pub fn timed_step_cores(&self) -> u32 { self.rows.iter().find(|r| r.kind == TIMED_STEP).map_or(0, |r| r.needs.own_cores) }

    /// Every kind a submitter may name (`placement.work_kind`); gate/land marker rows are reserved to fab.
    pub fn claimable(&self) -> impl Iterator<Item = &str> { self.rows.iter().filter(|r| !r.reserved()).map(|r| r.kind.as_str()) }

    /// True when `kind` names a gate/land row that only fab's own markers may assign, never a submitter.
    pub fn is_reserved(&self, kind: &str) -> bool { self.rows.iter().any(|r| r.kind == kind && r.reserved()) }

    /// True when `kind` is currently a non-reserved row in this table (used to decide whether a job's recorded nature still exists).
    pub fn has_kind(&self, kind: &str) -> bool { self.rows.iter().any(|r| r.kind == kind && !r.reserved()) }

    /// The row a word names (never a reserved gate row), or that a job with no marker and no matching word matches first.
    /// If a custom row recorded at submit was removed by `config.set` or a restart, falls back to matching the job's signs.
    fn nature<'t>(&'t self, s: &Signs<'_>, marked: bool) -> Option<(&'t Row, String)> {
        if let Some(w) = s.word {
            if let Some(r) = self.rows.iter().find(|r| r.kind == w && !r.reserved()) {
                return Some((r, "its own word".to_owned()));
            }
        }
        if marked { return None; }
        self.rows.iter().filter(|r| !r.by.marker()).find_map(|r| Some((r, r.by.why(s)?)))
    }

    /// What a job showing `s` needs (allocation-free hot path; matches `of(s).0` identically).
    pub fn needs(&self, s: &Signs<'_>) -> Needs {
        let mut acc: Option<Needs> = None;
        let mut marked = false;
        for r in &self.rows {
            if r.by.marker() && r.by.matches(s) {
                marked = true;
                acc = Some(acc.map_or(r.needs, |n| n.join(r.needs)));
            }
        }
        let nature = s.word.and_then(|w| self.rows.iter().find(|r| r.kind == w && !r.reserved()))
            .or_else(|| (!marked).then(|| self.rows.iter().find(|r| !r.by.marker() && r.by.matches(s))).flatten());
        if let Some(r) = nature {
            if !r.by.marker() || !r.by.matches(s) {
                acc = Some(acc.map_or(r.needs, |n| n.join(r.needs)));
            }
        }
        acc.unwrap_or_else(|| self.rows.iter().find(|r| r.kind == OTHER).map_or(Needs::OTHER, |r| r.needs))
    }

    /// The needs, with each row they come from and why it is the job's.
    fn of(&self, s: &Signs<'_>) -> (Needs, Vec<(&str, String)>, Option<&str>) {
        let mut rows: Vec<(&Row, String)> = self.rows.iter().filter(|r| r.by.marker()).filter_map(|r| Some((r, r.by.why(s)?))).collect();
        let nature = self.nature(s, !rows.is_empty());
        let named = nature.as_ref().map(|(r, _)| r.kind.as_str());
        if let Some((r, why)) = nature { if rows.iter().all(|(x, _)| x.kind != r.kind) { rows.push((r, why)); } }
        let needs = rows.iter().map(|(r, _)| r.needs).reduce(Needs::join).unwrap_or_else(|| self.rows.iter().find(|r| r.kind == OTHER).map_or(Needs::OTHER, |r| r.needs));
        (needs, rows.into_iter().map(|(r, why)| (r.kind.as_str(), why)).collect(), named)
    }

    /// The record a job keeps (KIND_KEY).
    pub fn doc(&self, s: &Signs<'_>) -> Value {
        let (needs, rows, nature) = self.of(s);
        let (kind, why) = if rows.is_empty() { (OTHER.to_owned(), "no row matches it".to_owned()) } else {
            (rows.iter().map(|r| r.0).collect::<Vec<_>>().join("+"), rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>().join(", "))
        };
        json!({ "kind": kind, "why": why, "nature": nature, "needs": needs.doc() })
    }
}

/// Judge the setting: None when `key` is not it.
pub fn validate(key: &str, v: &Value) -> Option<Result<(), String>> { (key == TABLE_KEY).then(|| Table::read(Some(v)).map(|_| ())) }

/// The nature a record kept, or its own word: what the live table's row is found by after the submit.
pub fn word_of(extra: &BTreeMap<String, Value>) -> Option<&str> {
    extra.get(WORD_KEY).and_then(Value::as_str).or_else(|| extra.get(KIND_KEY)?.get("nature")?.as_str())
}

/// The kind on a job's record.
pub fn kind_of(job: &JobRecord) -> &str { job.extra.get(KIND_KEY).and_then(|k| k.get("kind")).and_then(Value::as_str).unwrap_or(OTHER) }

/// "as compile (program cargo clippy)", for the note of a job a row matched.
pub fn placed_words(extra: &BTreeMap<String, Value>) -> Option<String> {
    let k = extra.get(KIND_KEY)?;
    let kind = k.get("kind")?.as_str().filter(|k| *k != OTHER)?;
    Some(format!("as {kind} ({})", k.get("why")?.as_str()?))
}

/// One kind's steps in one job, as its node counted them (crate::own_cores): how many, their wall, the CPU time of the cores
/// they held for themselves, and what they used, in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StepUse { pub kind: String, pub steps: u64, pub wall_ms: u64, pub held_ms: u64, pub used_ms: u64 }

impl StepUse {
    /// The node's word: `kind:steps:wall:held:used` joined by commas.
    pub fn parse(word: &str) -> Vec<StepUse> {
        word.split(',').filter_map(|w| {
            let f: Vec<&str> = w.split(':').collect();
            let [kind, steps, wall, held, used] = f.as_slice() else { return None };
            let n = |s: &str| s.parse::<u64>().ok();
            Some(StepUse { kind: (*kind).to_owned(), steps: n(steps)?, wall_ms: n(wall)?, held_ms: n(held)?, used_ms: n(used)? })
        }).collect()
    }
}

fn round1(s: f64) -> f64 { (s * 10.0).round() / 10.0 }

/// USE_KEY's record. `held_cores` is the mean grant over its run; a run whose CPU no meter read leaves used and idle null, never 0.
pub fn use_doc(job: &JobRecord, wall_s: f64, held_cores: f64, cpu_s: Option<f64>, steps: &[StepUse]) -> Value {
    let held = held_cores * wall_s;
    let steps: Vec<Value> = steps.iter().map(|s| {
        let ms = |n: u64| round1(n as f64 / 1000.0);
        // A step on shared cores holds none, so it leaves none idle.
        json!({ "kind": s.kind, "steps": s.steps, "wall_s": ms(s.wall_ms), "held_core_s": ms(s.held_ms), "used_core_s": ms(s.used_ms), "idle_core_s": ms(if s.held_ms == 0 { 0 } else { s.held_ms.saturating_sub(s.used_ms) }) })
    }).collect();
    json!({
        "kind": kind_of(job), "wall_s": round1(wall_s), "held_core_s": round1(held),
        "used_core_s": cpu_s.map(round1), "idle_core_s": cpu_s.map(|c| round1((held - c).max(0.0))), "steps": steps,
    })
}

/// The core-seconds of the jobs `readable` lets the caller read that ended in [since_ms, until_ms), by kind, and of their steps, by the
/// step's kind. `jobs` counts every one; `metered` those whose CPU was read, and only they are summed.
pub fn by_kind<'a>(jobs: impl Iterator<Item = &'a JobRecord>, since_ms: u64, until_ms: u64) -> Value {
    let mut out: BTreeMap<String, [f64; 5]> = BTreeMap::new();
    let mut steps: BTreeMap<String, [f64; 5]> = BTreeMap::new();
    for j in jobs.filter(|j| j.finished_ms.is_some_and(|f| f >= since_ms && f < until_ms)) {
        let Some(u) = j.extra.get(USE_KEY) else { continue };
        let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let row = out.entry(u["kind"].as_str().unwrap_or(OTHER).to_owned()).or_default();
        row[0] += 1.0;
        if u["used_core_s"].is_number() { row[1] += 1.0; for (i, k) in ["held_core_s", "used_core_s", "idle_core_s"].iter().enumerate() { row[i + 2] += num(u, k); } }
        for s in u["steps"].as_array().into_iter().flatten() {
            let row = steps.entry(s["kind"].as_str().unwrap_or(OTHER).to_owned()).or_default();
            for (i, k) in ["steps", "wall_s", "held_core_s", "used_core_s", "idle_core_s"].iter().enumerate() { row[i] += num(s, k); }
        }
    }
    let list = |m: BTreeMap<String, [f64; 5]>, names: [&str; 5]| Value::Object(m.into_iter().map(|(k, v)| (k, Value::Object(names.iter().zip(v)
        .map(|(n, x)| ((*n).to_owned(), if matches!(*n, "jobs" | "metered" | "steps") { json!(x as u64) } else { json!(round1(x)) })).collect()))).collect());
    json!({ "jobs": list(out, ["jobs", "metered", "held_core_s", "used_core_s", "idle_core_s"]), "steps": list(steps, ["steps", "wall_s", "held_core_s", "used_core_s", "idle_core_s"]) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(live: Value) -> Table { Table::read(Some(&live)).unwrap() }
    fn kind(t: &Table, s: &Signs<'_>) -> String { t.doc(s)["kind"].as_str().unwrap().to_owned() }

    #[test]
    fn a_job_no_row_matches_needs_what_every_job_did() {
        let t = Table::read(None).unwrap();
        let s = Signs { class: "bulk", families: vec!["python3".into()], verb: Some("TEST"), ..Signs::default() };
        assert_eq!((t.needs(&s), kind(&t, &s)), (Needs::OTHER, "other".to_owned()));
    }

    #[test]
    fn a_program_names_its_kind_and_a_script_with_a_burner_or_a_whole_suite_is_not_a_plain_test() {
        let t = Table::read(None).unwrap();
        let of = |names: &[&str]| { let s = Signs { class: "bulk", families: names.iter().map(|n| (*n).into()).collect(), ..Signs::default() }; (kind(&t, &s), t.needs(&s)) };
        for (names, want) in [
            (&["scripts/land-test"][..], "test"), (&["python3 -m pytest"], "test"), (&["pnpm install", "npx vitest run", "npx tsc"], "test"), (&["test_card.py"], "test"),
            (&["pnpm install", "npx tsc"], "compile"), (&["cargo clippy"], "compile"), (&["scripts/cargo-test-par", "checks/run"], "suite"), (&["scripts/ci.sh"], "suite"),
            (&["cargo test", "yes"], "load"), (&["run.sh"], "other"), (&["yesterday"], "other"), (&["scripts/land-tests-of"], "other"),
        ] { assert_eq!(of(names).0, want, "{names:?}"); }
        assert_eq!(of(&["yes"]).1.weight, Some(Weight::Background), "a burner gives way to every other job on its node");
        assert_eq!(of(&["scripts/ci.sh"]).1, Needs { start_share: 0.25, start_wait_s: 120, ..Needs::OTHER });
        assert_eq!(kind(&t, &Signs { word: Some("suite"), class: "bulk", families: vec!["run.sh".into()], ..Signs::default() }), "suite");
    }

    #[test]
    fn the_row_of_a_job_no_row_matches_is_set_like_any_other() {
        let t = table(json!([{ "kind": "other", "ramp_s": 20, "memory_gb": 3 }]));
        let s = Signs { class: "bulk", families: vec!["run.sh".into()], ..Signs::default() };
        assert_eq!((kind(&t, &s), t.needs(&s).ramp_s, t.needs(&s).memory_gb), ("other".to_owned(), 20, Some(3)));
        assert_eq!(t.needs(&Signs { class: "bulk", families: vec!["cargo test".into()], ..Signs::default() }).ramp_s, 60, "no other row's");
        let gate = table(json!([{ "kind": "pre-gate", "ramp_s": 30 }, { "kind": "compile", "ramp_s": 90 }])).needs(&Signs { word: Some("compile"), class: "push-proof", ..Signs::default() });
        assert_eq!(gate.ramp_s, 90, "joined rows take the longer ramp");
    }

    #[test]
    fn its_own_word_chooses_its_row_and_sheds_no_marker() {
        let t = Table::read(None).unwrap();
        let cargo = || vec!["cargo test".into()];
        assert_eq!(kind(&t, &Signs { class: "bulk", families: cargo(), ..Signs::default() }), "test");
        assert_eq!(kind(&t, &Signs { word: Some("compile"), class: "bulk", families: cargo(), ..Signs::default() }), "compile");
        let gate = Signs { word: Some("compile"), class: "push-proof", quiet: true, ..Signs::default() };
        let n = t.needs(&gate);
        assert_eq!(kind(&t, &gate), "pre-gate+timed-test+compile");
        assert_eq!((n.cores, n.own_cores, n.stop, n.borrow), (Cores::Gate, 1, Stop::Young, false), "the stricter of each column");
        assert_eq!(n.load_bar(Some(0.7), false), Some(0.7), "a quiet ask waits for a calm node with no wall declared");
        let plain = t.needs(&Signs { class: "push-proof", ..Signs::default() });
        assert_eq!((plain.load_bar(Some(0.7), false), plain.load_bar(Some(0.7), true), plain.load_bar(None, true)), (None, Some(0.7), None));
    }

    #[test]
    fn a_live_row_changes_only_the_columns_it_names_and_a_new_kind_is_read_first() {
        let t = table(json!([{ "kind": "timed-test", "own_cores": 2 }, { "kind": "wide", "match": { "family": ["cargo test"] }, "load_max": 0.5 }]));
        let quiet = t.needs(&Signs { class: "bulk", quiet: true, ..Signs::default() });
        assert_eq!((quiet.own_cores, quiet.cores, quiet.tmp), (2, Cores::Whole, Tmp::Auto));
        let t2 = table(json!([{ "kind": "compile", "tmp": "disk" }]));
        let gate = t2.doc(&Signs { word: Some("compile"), class: "push-proof", ..Signs::default() });
        assert_eq!(gate["needs"]["tmp"], "disk", "a joined row's disk stands: {gate}");
        let s = Signs { class: "bulk", families: vec!["cargo test".into()], ..Signs::default() };
        assert_eq!((kind(&t, &s), t.needs(&s).load_bar(Some(0.7), false)), ("wide".to_owned(), Some(0.5)));
        assert_eq!(kind(&t, &Signs { class: "bulk", families: vec!["cargo tests".into()], ..Signs::default() }), "other", "whole words only");
    }

    #[test]
    fn a_row_the_table_cannot_read_is_refused_by_name() {
        for (row, says) in [
            (json!([{ "kind": "x", "speed": 1 }]), "no column speed"), (json!([{ "kind": "x", "cores": "most" }]), "cores must be"),
            (json!([{ "kind": "x" }, { "kind": "x" }]), "names x twice"), (json!([{ "kind": "X y" }]), "need a kind"),
            (json!([{ "kind": "x", "weight": "land" }]), "weight must be"), (json!([{ "kind": "x", "tmp": "ram" }]), "tmp must be"), (json!([{ "kind": "x", "ramp_s": 1.5 }]), "ramp_s must be"), (json!([{ "kind": "x", "match": { "host": ["a"] } }]), "no sign host"),
            (json!({}), "must be a list"),
        ] {
            assert!(validate(TABLE_KEY, &row).unwrap().is_err_and(|e| e.contains(says)), "{row}: {says}");
        }
        assert!(validate("job.other", &json!(1)).is_none());
    }

    #[test]
    fn a_settings_word_is_judged_as_its_row_is() {
        use fleetd_infra::work_kinds::{row, COLUMNS};
        let doc = &Table::shipped().doc_rows()[0];
        let mut columns: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).filter(|k| *k != "kind").collect();
        let mut named: Vec<&str> = COLUMNS.iter().map(|(n, _)| *n).collect();
        columns.sort_unstable();
        named.sort_unstable();
        assert_eq!(columns, named);
        let values = [json!(null), json!(true), json!(0), json!(1), json!(-1), json!(1.5), json!(3600), json!(3601), json!(1u64 << 33), json!([]), json!({}), json!({"family": ["x"], "gate": true}),
            json!({"family": [" "]}), json!({"other": []}), json!(""), json!("shared"), json!("whole"), json!("gate"), json!("yes"), json!("young"), json!("no"), json!("normal"),
            json!("background"), json!("auto"), json!("disk"), json!("first")];
        for column in named.into_iter().chain(["speed"]) {
            for v in &values {
                let word = row(&format!("mine={}", json!({ column: v })));
                let table = Table::read(Some(&json!([{ "kind": "mine", column: v }])));
                assert_eq!(word.is_ok(), table.is_ok(), "{column} = {v}: {word:?} / {:?}", table.err());
            }
        }
    }

    #[test]
    fn a_nodes_word_for_its_steps_reads_back() {
        let got = StepUse::parse("compile:1:9000:0:30000,timed-test:2:3000:6000:1500,torn:1");
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], StepUse { kind: "timed-test".into(), steps: 2, wall_ms: 3000, held_ms: 6000, used_ms: 1500 });
        assert!(StepUse::parse("-").is_empty());
    }

    #[test]
    fn a_submitter_cannot_claim_a_gate_marker_row_and_a_missing_word_falls_back_to_signs() {
        let t = Table::read(None).unwrap();
        for reserved in ["land-gate", "pre-gate", "gate"] {
            assert!(!t.claimable().any(|k| k == reserved), "reserved marker {reserved} must not be claimable");
            let s = Signs { word: Some(reserved), class: "bulk", families: vec!["python3".into()], ..Signs::default() };
            assert_eq!(t.needs(&s), Needs::OTHER, "spoofing --work-kind {reserved} must not grant gate needs");
        }
        // A custom row removed across config.set / restart falls back to the job's real signs.
        let s = Signs { word: Some("removed-custom"), class: "bulk", families: vec!["cargo test".into()], ..Signs::default() };
        assert_eq!(kind(&t, &s), "test", "removed custom row must fall back to matching signs");
    }

    #[test]
    fn joining_a_looser_load_bar_never_loosens_the_gate_bar() {
        let t = table(json!([{ "kind": "compile", "load_max": 2.0 }]));
        let quiet_compile = t.needs(&Signs { word: Some("compile"), class: "bulk", quiet: true, ..Signs::default() });
        assert_eq!(quiet_compile.load_bar(Some(0.7), false), Some(0.7), "quiet GateBar 0.7 must beat looser At(2.0)");
        assert_eq!(quiet_compile.load_bar(Some(3.0), false), Some(2.0), "At(2.0) must still beat looser GateBar 3.0");
        let land_compile = t.needs(&Signs { word: Some("compile"), class: "land", ..Signs::default() });
        assert_eq!(land_compile.load_bar(Some(0.7), false), Some(2.0), "untimed land gate takes unconditional At(2.0)");
        assert_eq!(land_compile.load_bar(Some(0.7), true), Some(0.7), "timed land gate keeps stricter GateBar 0.7 over At(2.0)");
    }
}
