//! What one keeper part asks fab for (gen3 land/keeper.py job_argv and the pricing it reads): the `fab test` words of a
//! part at the judged sha, its body (keeper/body.py and the JSON it reads), and how the pass packs its suite into parts
//! (judge_once's plan) and reads a part's answer back as host evidence. The words are gen3's client argv, word for word:
//! the kept Go client is the contract (DECISIONS 12-03 1:52am PT), and a request's key digests them (`request_key`).

use super::conf::{Conf, PRIORITY_KEEP};
use super::parts::{lpt, pack, parts_for, tier_exclusion, tier_slots, Fabric, Slot, Speeds, Walls};
use super::tree::TreeRead;
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::pyjson::{dumps_value, float_repr};
use serde_json::{json, Map, Value};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

/// gen3 land/keeper.py FAB: the client on PATH a keeper job is submitted through (a job goes where any seat's would).
pub const FAB: &str = "fab";
/// gen3 land/keeper.py STRICT_EXCLUDE: the `--strict` reason of a confirm's hard exclusions.
pub const STRICT_EXCLUDE: &str = "trunk keeper: a raw red is confirmed on another node";
/// gen3 job_argv's `--strict` reason for a base run pinned to its raw host.
pub const STRICT_HOST: &str = "the base failure must be observed on the raw host";
/// gen3 land/pushhook/pushtests.py QUIET_NODE_FLAG: a part holding a FLEET_TEST_QUIET module asks a quiet node.
pub const QUIET_NODE_FLAG: &str = "--quiet-node";
/// gen3 land/runner.py GUARDED and PLAIN: the runners that take test ids, so a part may name the tests it runs.
pub const GUARDED: [&str; 2] = ["-m", "tests"];
pub const PLAIN: [&str; 2] = ["-m", "unittest"];
/// gen3 land/keeper.py REREAD_TAG and QUIET_TAG: the plan tags of a pass's second reading and its quiet rerun.
pub const REREAD_TAG: &str = "judge-reread";
pub const QUIET_TAG: &str = "judge-quiet";
/// gen3's fabd serves NAMES (the one spelling owner of submit metadata): the `--serves NAME=VALUE` words, in the order a
/// command line reads best.
const SERVES: [&str; 5] = ["seat", "session", "lane", "pass", "sha"];
/// gen3 land/keeper.py UNHASHED_FLAGS and UNHASHED_ENV: words a request's digest leaves out.
const UNHASHED_FLAGS: [&str; 3] = ["--key", "--repo", "--serves"];
const UNHASHED_ENV: [&str; 3] = ["FAB_EXPECT_S=", "FAB_REPLACE_X=", "FAB_EXPECT_SPEEDS="];
/// The job body: gen3 land/keeper_run.py, which gen3 ships as the job's command text so it runs in any tree the keeper
/// judges with the stdlib only; gen5 ships it the same way.
pub const BODY: &str = include_str!("body.py");

/// gen3 measured_wall: a wall the census measured (finite and positive).
pub fn measured_wall(wall: Option<f64>) -> bool {
    wall.is_some_and(|w| w > 0.0 && w.is_finite())
}

/// gen3 land/pushhook/pushtests.py expected_wall: its longest module, or its work over its slots when longer, an
/// unmeasured module priced at the measured ones' mean; None when none is measured.
pub fn expected_wall(longest: f64, total: f64, measured: usize, unmeasured: usize, parallel: i64) -> Option<f64> {
    if measured == 0 || !longest.is_finite() || longest <= 0.0 || !total.is_finite() || total < 0.0 {
        return None;
    }
    let total = total + unmeasured as f64 * total / measured as f64;
    let wall = longest.max(total / parallel.max(1) as f64);
    wall.is_finite().then_some(wall)
}

/// gen3 expected_part_wall: a part's expected wall from the walls, its modules run `parallel` at once. A FLEET_TEST_QUIET
/// module runs after the batch, one at a time; a module run as pieces (`split`) keeps its pieces' serial sum in the walls
/// but spans that sum over min(`parallel`, its pieces): the CORES census `units` of its last run, `parallel` unknown
/// (gen3 bad3f257c01a: priced at its serial sum, a part of one split module expected 470 s and ran 120 s on the 1.0
/// node, and every node's keeper speed read 2-4x its real one).
pub fn expected_part_wall(
    modules: &[String],
    walls: &Walls,
    parallel: i64,
    quiet: &BTreeSet<String>,
    split: &BTreeSet<String>,
    census: Option<&Map<String, Value>>,
) -> Option<f64> {
    let seen: Vec<f64> = modules.iter().filter_map(|m| walls.get(m).copied()).filter(|w| measured_wall(Some(*w))).collect();
    if !quiet.is_empty() && !seen.is_empty() {
        let mean = seen.iter().sum::<f64>() / seen.len() as f64;
        let priced: Walls =
            modules.iter().map(|m| (m.clone(), walls.get(m).copied().filter(|w| measured_wall(Some(*w))).unwrap_or(mean))).collect();
        let serial: f64 = modules.iter().filter(|m| quiet.contains(*m)).map(|m| priced[m]).sum();
        let rest: Vec<String> = modules.iter().filter(|m| !quiet.contains(*m)).cloned().collect();
        let concurrent = expected_part_wall(&rest, &priced, parallel, &BTreeSet::new(), split, census);
        return Some(serial + concurrent.unwrap_or(0.0));
    }
    let width = parallel.max(1);
    let span = |module: &String| {
        let wall = walls[module];
        if !split.contains(module) {
            return wall;
        }
        let units = census.and_then(|c| c.get(module)).and_then(|row| row.get("units")).and_then(Value::as_i64).filter(|u| *u >= 1);
        wall / width.min(units.unwrap_or(width)) as f64
    };
    let longest = modules.iter().filter(|m| measured_wall(walls.get(*m).copied())).map(span).fold(0.0, f64::max);
    expected_wall(longest, seen.iter().sum(), seen.len(), modules.len() - seen.len(), parallel)
}

/// gen3 width_asked: `width`, raised to `cores_min` (a least above the width runs that many at once); 0 never happens
/// here, since every pass's conf carries the width.
pub fn width_asked(conf: &Conf) -> i64 {
    if conf.width == 0 {
        0
    } else {
        conf.width.max(conf.cores_min)
    }
}

/// gen3 parallel_asked: how many of a job's `n` modules run at once: 1 alone, the width when it splits a module, else
/// min(width, n).
pub fn parallel_asked(conf: &Conf, n: usize, alone: bool, split: bool) -> i64 {
    if alone {
        return 1;
    }
    let n_i64 = i64::try_from(n).unwrap_or(i64::MAX);
    match width_asked(conf) {
        0 => conf.cores,
        w if split => w,
        w => w.min(n_i64),
    }
}

/// gen3 split_of with the push rung's shard_names: each of `modules` the walls saw take longer than
/// `module_wall_budget_s` in one process (none another module of the job lies under), and each deeper name the walls
/// call that slow under one of them. Empty alone, with no budget, or with no walls.
pub fn split_of(modules: &[String], walls: Option<&Walls>, conf: &Conf, alone: bool) -> BTreeSet<String> {
    let budget = conf.module_wall_budget_s;
    let Some(walls) = walls.filter(|w| !w.is_empty() && !alone && budget > 0.0) else {
        return BTreeSet::new();
    };
    let slow: BTreeSet<&String> = walls.iter().filter(|(_, w)| **w > budget).map(|(m, _)| m).collect();
    let picked: BTreeSet<&String> = modules
        .iter()
        .filter(|m| slow.contains(m) && !modules.iter().any(|o| o.starts_with(&format!("{m}."))))
        .collect();
    let mut out: BTreeSet<String> = picked.iter().map(|m| (*m).clone()).collect();
    out.extend(slow.iter().filter(|m| picked.iter().any(|p| m.starts_with(&format!("{p}.")))).map(|m| (*m).clone()));
    out
}

/// gen3 cores_asked: a job alone asks `confirm_cores`; otherwise the width its pieces can use.
pub fn cores_asked(conf: &Conf, n: usize, alone: bool, split: bool) -> i64 {
    if alone {
        return conf.confirm_cores;
    }
    let n_i64 = i64::try_from(n).unwrap_or(i64::MAX);
    match width_asked(conf) {
        0 => conf.cores.min(n_i64.saturating_mul(conf.confirm_cores)).max(1),
        w if split => w.max(1),
        w => w.min(n_i64).max(1),
    }
}

/// gen3 census_rate: a CORES row's measured rate, or None.
pub fn census_rate(row: Option<&Value>) -> Option<f64> {
    row.and_then(|r| r.get("rate")).filter(|r| !r.is_boolean()).and_then(Value::as_f64).filter(|r| *r >= 0.0)
}

/// gen3 use_ask: the cores a part's modules were measured to keep busy, weighted by their walls, times the processes it
/// runs at once, times `cores_headroom`, rounded up; None (the width ask stands) while any module is unmeasured.
pub fn use_ask(
    conf: &Conf,
    modules: &[String],
    walls: Option<&Walls>,
    census: Option<&Map<String, Value>>,
    parallel: i64,
    quiet: &BTreeSet<String>,
) -> Option<i64> {
    let headroom = conf.cores_headroom;
    let (Some(walls), Some(census)) = (walls, census) else { return None };
    if headroom == 0.0 || modules.is_empty() {
        return None;
    }
    if !modules.iter().all(|m| measured_wall(walls.get(m).copied()) && census_rate(census.get(m)).is_some()) {
        return None;
    }
    let seconds: f64 = modules.iter().map(|m| walls[m]).sum();
    let rate = modules.iter().map(|m| census_rate(census.get(m)).unwrap_or(0.0) * walls[m]).sum::<f64>() / seconds;
    let units: f64 = modules
        .iter()
        .filter(|m| !quiet.contains(*m))
        .map(|m| census[m].get("units").and_then(Value::as_f64).filter(|u| *u != 0.0).unwrap_or(1.0))
        .sum();
    let at_once = (parallel.max(1) as f64).min(units).max(1.0);
    let raw = ((rate * at_once * headroom) * 1e6).round() / 1e6;
    Some((raw.ceil() as i64).max(1))
}

/// gen3 cores_words: `fab test --cores`'s word, `MIN:MAX` when the job runs modules side by side with a least.
pub fn cores_words(conf: &Conf, n: usize, alone: bool, split: bool, keep_floor: bool, need: Option<i64>) -> String {
    let mut most = cores_asked(conf, n, alone, split);
    let floor = conf.cores_min;
    if keep_floor && !alone {
        most = most.max(floor);
    }
    if let (Some(need), false) = (need, alone) {
        most = most.min(need);
    }
    let least = if alone {
        0
    } else {
        floor.min(most).min(if keep_floor || !split { most } else { cores_asked(conf, n, alone, false) })
    };
    if least > 1 {
        format!("{least}:{most}")
    } else {
        most.to_string()
    }
}

/// gen3 heavy_modules: measured modules that can exceed `heavy_alone_s` at the slowest speed the pass read.
pub fn heavy_modules(modules: &[String], walls: Option<&Walls>, conf: &Conf, speeds: Option<&Speeds>) -> BTreeSet<String> {
    let mut limit = conf.heavy_alone_s;
    let Some(walls) = walls.filter(|w| !w.is_empty() && limit != 0.0) else { return BTreeSet::new() };
    if conf.walls_by_core_speed {
        let tier = if conf.part_min_core_speed != 0.0 { conf.part_min_core_speed } else { 1.0 };
        let slowest = speeds.into_iter().flat_map(|s| s.values()).copied().filter(|s| *s > 0.0 && s.is_finite()).fold(None, |m: Option<f64>, s| {
            Some(m.map_or(s, |m| m.min(s)))
        });
        limit *= slowest.unwrap_or(tier);
    }
    modules.iter().filter(|m| walls.get(*m).is_some_and(|w| limit < *w && w.is_finite())).cloned().collect()
}

/// gen3 pushtests.quiet_words: `--quiet-node` when any of `modules` is (or lies under) a FLEET_TEST_QUIET module.
pub fn quiet_words(modules: &[String], quiet: &BTreeSet<String>) -> Vec<String> {
    let hit = modules.iter().any(|name| quiet.iter().any(|q| name == q || name.starts_with(&format!("{q}."))));
    if hit {
        vec![QUIET_NODE_FLAG.to_owned()]
    } else {
        Vec::new()
    }
}

/// gen3's fabd serves words: the `--serves NAME=VALUE` pairs, in SERVES order.
pub fn serves_words(serves: &BTreeMap<&str, String>) -> Vec<String> {
    SERVES
        .iter()
        .filter_map(|name| serves.get(name).filter(|v| !v.is_empty()).map(|v| ["--serves".to_owned(), format!("{name}={v}")]))
        .flatten()
        .collect()
}

/// Python's `"%g" % x`: six significant digits, trailing zeros dropped, an exponent below 1e-4 or from 1e6.
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return if x.is_nan() { "nan".into() } else if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let exp = x.abs().log10().floor() as i32;
    let sci = format!("{:.5e}", x);
    let (mantissa, e) = sci.split_once('e').unwrap_or((&sci, "0"));
    let e: i32 = e.parse().unwrap_or(exp);
    if !(-4..6).contains(&e) {
        let m = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let decimals = (5 - e).max(0) as usize;
    let s = format!("{:.*}", decimals, x);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// Python's round(x) for the expected-wall word: half to even.
fn round_even(x: f64) -> i64 {
    let r = x.round();
    if (x - x.trunc()).abs() == 0.5 && (r as i64) % 2 != 0 {
        (r - x.signum()) as i64
    } else {
        r as i64
    }
}

/// One keeper part's ask (gen3 job_argv's arguments).
#[derive(Clone, Debug, Default)]
pub struct Ask<'a> {
    /// `--require KIND=VALUE` needs its modules declare.
    pub needs: &'a [String],
    /// The checkout the client submits from (`--repo`) and the sha it judges (`--ref`).
    pub top: &'a str,
    pub sha: &'a str,
    pub modules: &'a [String],
    /// The key the job is sent under; empty for a draft whose key is its request's digest (`request_key`).
    pub key: &'a str,
    /// Test ids whose presence in the tree the body reports.
    pub exists: &'a [String],
    pub host: Option<&'a str>,
    pub exclude: &'a [String],
    /// A job running its modules alone (a confirm, a probe, a flake's base).
    pub alone: bool,
    /// {module: test ids} a runner that takes ids runs by name.
    pub tests: Option<&'a BTreeMap<String, Vec<String>>>,
    /// Base revision to read alongside this part's revision on the same grant.
    pub pair: Option<&'a str>,
    pub strict: Option<bool>,
    /// The pass's recorded caller exclusions; None reads the environment's now (`env_exclusions`).
    pub caller_exclusions: Option<&'a [String]>,
    /// gen3 exclusions_now: FAB_EXCLUDE_HOSTS as this process holds it.
    pub env_exclusions: &'a [String],
    pub confirm_watchdog: bool,
    /// The CORES census ({module: {rate, units}}) the pass recorded.
    pub census: Option<&'a Map<String, Value>>,
    /// The pass's tag and sha, named on the job (`--serves`).
    pub serves: BTreeMap<&'a str, String>,
    pub walls: Option<&'a Walls>,
    /// {node: keeper speed} each node is read at (FAB_EXPECT_SPEEDS).
    pub speeds: Option<&'a Speeds>,
}

/// gen3 job_argv: the `fab test` words of one part. A read of the tree that fails is Unread (Err), never a guessed request.
///
/// The modules whose run builds Rust (`tree.rust_reaching`) are read only where the answer changes the request (gen3
/// be925ca7f8d0: a proof's tree may hold no git to read): a split module among them is named `rust` in the body, whose
/// runner builds one of its pieces first, alone on the whole grant (79424e529161); a part holding one keeps the width ask
/// and declares no re-place multiple, since its walls hold none of the build and a move restarts it cold (79424e529161);
/// and a job running alone leases a warm target and asks the width (9ef096218ecd).
pub fn request(ask: &Ask<'_>, conf: &Conf, tree: &dyn TreeRead) -> Result<Vec<String>, String> {
    let modules = ask.modules;
    let runner = tree.runner(&conf.module_runner);
    let split = split_of(modules, ask.walls, conf, ask.alone);
    let reach: OnceCell<Result<BTreeSet<String>, String>> = OnceCell::new();
    let reaching = || -> Result<&BTreeSet<String>, String> { reach.get_or_init(|| tree.rust_reaching(modules)).as_ref().map_err(Clone::clone) };
    let parallel = parallel_asked(conf, modules.len(), ask.alone, !split.is_empty());
    let mut doc = Map::new();
    doc.insert("runner".into(), json!(runner));
    doc.insert("timeout_s".into(), json!(conf.module_timeout_s));
    doc.insert("parallel".into(), json!(parallel));
    doc.insert("modules".into(), json!(modules));
    if let Some(base) = ask.pair {
        if !crate::land::git::is_oid(base) || !ask.alone || ask.host.is_none() || ask.strict != Some(true) {
            return Err("keeper: a paired control needs a base commit and strict, alone placement".into());
        }
        doc.insert("pair".into(), json!(base));
    }
    doc.insert("exists".into(), json!(ask.exists));
    if conf.prebuild_timeout_s != 0 {
        doc.insert("prebuild_timeout_s".into(), json!(conf.prebuild_timeout_s));
    }
    if !split.is_empty() {
        doc.insert("split".into(), json!(split));
        let reach = reaching()?;
        let rust: Vec<&String> = split.iter().filter(|m| reach.contains(*m)).collect();
        if !rust.is_empty() {
            doc.insert("rust".into(), json!(rust));
        }
    }
    let takes_ids = runner.iter().map(String::as_str).eq(GUARDED) || runner.iter().map(String::as_str).eq(PLAIN);
    let named: BTreeMap<&String, &Vec<String>> = if takes_ids {
        modules.iter().filter_map(|m| ask.tests.and_then(|t| t.get(m)).filter(|ids| !ids.is_empty()).map(|ids| (m, ids))).collect()
    } else {
        BTreeMap::new()
    };
    if !named.is_empty() {
        doc.insert("tests".into(), json!(named));
    }
    if !ask.confirm_watchdog {
        doc.insert("confirm_watchdog".into(), json!(false));
    }
    let builds_alone = ask.alone && conf.rust_lease && !reaching()?.is_empty();
    let leased = conf.rust_lease && !tree.rust_building(modules)?.is_empty();
    let compiler: Vec<String> = if builds_alone || leased { vec!["--compiler-use".into(), "rust".into()] } else { Vec::new() };
    let dedicated = ask.host.is_none() && !ask.alone && modules.len() == 1 && !heavy_modules(modules, ask.walls, conf, ask.speeds).is_empty();
    let quiet = tree.quiet(modules)?;
    let want = if ask.host.is_some() || ask.alone || conf.cores_headroom == 0.0 || !reaching()?.is_empty() {
        None
    } else {
        use_ask(conf, modules, ask.walls, ask.census, parallel, &quiet)
    };
    let mut cores = cores_words(conf, modules.len(), ask.alone, !split.is_empty(), dedicated, want);
    let most = |c: &str| c.rsplit(':').next().and_then(|n| n.parse::<i64>().ok()).unwrap_or(0);
    if builds_alone {
        cores = most(&cores).max(width_asked(conf)).to_string();
    }
    if want.is_some() {
        doc.insert("cores".into(), json!(most(&cores)));
    }
    let body = dumps_value(&Value::Object(doc), None, false);
    let mut asks: Vec<String> = ask.needs.iter().flat_map(|n| ["--require".to_owned(), n.clone()]).collect();
    asks.extend(quiet_words(modules, &quiet));
    let affinity: Vec<String> = ask.host.map(|h| vec!["--host".to_owned(), h.to_owned()]).unwrap_or_default();
    let execution: Vec<String> = if conf.part_wall_s != 0 && conf.queue_allowance_s != 0 {
        vec!["--wall-min".into(), float_repr(conf.part_wall_s as f64 / 60.0)]
    } else {
        Vec::new()
    };
    let priority: Vec<String> =
        if conf.priority == PRIORITY_KEEP { Vec::new() } else { vec!["--priority".into(), conf.priority.clone()] };
    let scratch: Vec<String> = if conf.scratch_gb > 0.0 && compiler.is_empty() && reaching()?.is_empty() {
        vec!["--scratch-gb".into(), fmt_g(conf.scratch_gb)]
    } else {
        Vec::new()
    };
    let mut argv: Vec<String> = [FAB, "test", "--repo", ask.top, "--ref", ask.sha, "--isolated-home", "--key", ask.key, "--json", "--cores"]
        .iter()
        .map(|w| (*w).to_owned())
        .collect();
    argv.push(cores);
    argv.extend(execution);
    argv.extend(asks);
    argv.extend(compiler);
    argv.extend(scratch);
    argv.extend(affinity);
    argv.extend(priority);
    argv.extend(serves_words(&ask.serves));
    argv.extend(["--".to_owned(), conf.body_interpreter.clone(), "-c".to_owned(), BODY.to_owned(), body]);
    if ask.host.is_some() && ask.strict == Some(true) {
        argv.splice(2..2, ["--strict".to_owned(), STRICT_HOST.to_owned()]);
    }
    if !ask.exclude.is_empty() || ask.caller_exclusions.is_some() {
        let ambient = ask.caller_exclusions.unwrap_or(ask.env_exclusions);
        let excluded: BTreeSet<&String> = ask.exclude.iter().chain(ambient).collect();
        let hard = !excluded.is_empty()
            && !(ask.host.is_some() && ask.strict == Some(true))
            && ask.strict.unwrap_or(ask.alone);
        let mut head = vec!["env".to_owned(), format!("FAB_EXCLUDE_HOSTS={}", excluded.iter().map(|h| h.as_str()).collect::<Vec<_>>().join(","))];
        head.extend(argv.drain(..2));
        if hard {
            head.extend(["--strict".to_owned(), STRICT_EXCLUDE.to_owned()]);
        }
        head.append(&mut argv);
        argv = head;
    }
    let expect = if ask.host.is_some() || ask.alone {
        None
    } else {
        ask.walls.and_then(|w| expected_part_wall(modules, w, parallel, &quiet, &split, ask.census))
    };
    if let Some(expect) = expect.filter(|e| *e != 0.0 && conf.part_replace_x > 0.0) {
        let measured = modules.iter().all(|m| measured_wall(ask.walls.and_then(|w| w.get(m).copied())));
        let replace = if measured && reaching()?.is_empty() { conf.part_replace_x } else { 0.0 };
        let mut words = vec![format!("FAB_EXPECT_S={}", round_even(expect).max(1)), format!("FAB_REPLACE_X={}", fmt_g(replace))];
        let named: Vec<String> = ask
            .speeds
            .into_iter()
            .flatten()
            .filter(|(_, s)| **s > 0.0 && s.is_finite())
            .map(|(node, s)| format!("{node}={}", fmt_g(*s)))
            .collect();
        if !named.is_empty() {
            words.push(format!("FAB_EXPECT_SPEEDS={}", named.join(",")));
        }
        argv = if argv.first().map(String::as_str) == Some("env") {
            let mut out = vec!["env".to_owned()];
            out.extend(words);
            out.extend(argv.into_iter().skip(1));
            out
        } else {
            let mut out = vec!["env".to_owned()];
            out.extend(words);
            out.extend(argv);
            out
        };
    }
    Ok(argv)
}

/// gen3 request_words: the words fabd hashes, every word but the unhashed flags (with their values), the unhashed
/// environment, `env` and the client, up to `--`, then the whole command.
pub fn request_words(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let word = argv[i].as_str();
        if word == "--" {
            out.extend(argv[i..].iter().cloned());
            return out;
        }
        if UNHASHED_FLAGS.contains(&word) {
            i += 2;
            continue;
        }
        if !(word == "env" || word == FAB || UNHASHED_ENV.iter().any(|p| word.starts_with(p))) {
            out.push(word.to_owned());
        }
        i += 1;
    }
    out
}

fn digest(text: &str, chars: usize) -> String {
    hex_encode(&sha256(&[text.as_bytes()]))[..chars].to_owned()
}

/// gen3 job_key: a part's place in its pass's plan, `keeper-TAG-SHA12-NEEDS-DIGEST`.
pub fn job_key(tag: &str, sha: &str, needs: &[String], modules: &[String], exists: &[String], placement: &Value) -> String {
    let words = if needs.is_empty() { "plain".to_owned() } else { needs.iter().map(|n| n.replace('=', "-")).collect::<Vec<_>>().join("-") };
    let mut sorted: Vec<&String> = exists.iter().collect();
    sorted.sort();
    let body = dumps_value(&json!(["host-evidence-v1", modules, sorted, placement]), None, true);
    let sha12 = &sha[..sha.char_indices().nth(12).map_or(sha.len(), |(i, _)| i)];
    format!("keeper-{tag}-{sha12}-{words}-{}", digest(&body, 16))
}

/// gen3 request_key: the plan key and a digest of the whole request.
pub fn request_key(base: &str, argv: &[String]) -> String {
    format!("{base}-{}", digest(&dumps_value(&json!(["request-v1", request_words(argv)]), None, false), 12))
}

/// gen3 judge_once's second request for a part whose job ended without a reading: the same words under a key of their own
/// (fabd answers a repeated key with the job it already has), its ordinal named from the second on. The key grows from
/// the part's recorded one, so a resumed pass finds its own retry. `off` is a node the job died on: it joins the hard
/// exclusions. None for a part pinned to a host: gen3 never moves one.
pub(crate) fn retry_argv(argv: &[String], word: &str, n: i64, off: Option<&str>) -> Option<Vec<String>> {
    let mut argv = argv.to_vec();
    let end = argv.iter().position(|w| w == "--").unwrap_or(argv.len());
    if argv[..end].iter().any(|w| w == "--host") { return None; }
    let key = argv[..end].iter().position(|w| w == "--key")? + 1;
    let ordinal = if n > 1 { n.to_string() } else { String::new() };
    argv[key] = format!("{}-{word}{ordinal}", argv[key]);
    if let Some(node) = off {
        const VAR: &str = "FAB_EXCLUDE_HOSTS=";
        if !argv[..end].iter().any(|w| w == "--strict") {
            let verb = argv[..end].iter().position(|w| w == "test")? + 1;
            argv.splice(verb..verb, ["--strict".to_owned(), STRICT_EXCLUDE.to_owned()]);
        }
        if argv[0] != "env" { argv.insert(0, "env".to_owned()); }
        match argv.iter_mut().take_while(|w| *w != FAB).find(|w| w.starts_with(VAR)) {
            Some(held) => {
                let mut nodes: BTreeSet<&str> = held[VAR.len()..].split(',').filter(|h| !h.is_empty()).collect();
                nodes.insert(node);
                *held = format!("{VAR}{}", nodes.into_iter().collect::<Vec<_>>().join(","));
            }
            None => argv.insert(1, format!("{VAR}{node}")),
        }
    }
    Some(argv)
}

/// gen3 land/keeper.py CustodyBroken: a pending pass's recorded plan is no longer the request's plan.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CustodyBroken;

impl std::fmt::Display for CustodyBroken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pending pass request custody has an incomplete plan; no new job permitted")
    }
}

impl std::error::Error for CustodyBroken {}

/// gen3 land/keeper.py recorded_keys: a pending pass resumes its recorded keys word for word — a recorded key is
/// the plan key itself or its digest form `<plan key>-<digest>` (gen3's `key != base and key.rsplit("-", 1)[0] != base`).
/// A record of other jobs' plans (or of another count) is refused CustodyBroken and leaves the pass, as gen3's
/// `del custody["plans"][tag]`; gen3 re-plans through kept_parts on a mismatch, gen5 keeps no kept_parts, so it refuses.
/// No record: the pass plans fresh.
pub(crate) fn recorded_keys(
    plans: &mut BTreeMap<String, Vec<String>>,
    tag: &str,
    bases: &[String],
) -> Result<Option<Vec<String>>, CustodyBroken> {
    let keys = match plans.get(tag) {
        None => return Ok(None),
        Some(keys) => keys,
    };
    let resumes = keys.len() == bases.len()
        && keys.iter().zip(bases).all(|(key, base)| {
            key == base || key.rsplit_once('-').is_some_and(|(prefix, _)| prefix == base)
        });
    if resumes {
        return Ok(Some(keys.clone()));
    }
    plans.remove(tag);
    Err(CustodyBroken)
}

/// gen3 selectable: the red ids of `module` a runner can name one by one, or None (the whole module runs).
pub fn selectable(module: &str, ids: &[String]) -> Option<Vec<String>> {
    let ids: BTreeSet<&String> = ids.iter().collect();
    if ids.is_empty() {
        return None;
    }
    let ident = |p: &str| {
        let mut cs = p.chars();
        cs.next().is_some_and(|c| c == '_' || c.is_alphabetic()) && cs.all(|c| c == '_' || c.is_alphanumeric())
    };
    for test in &ids {
        if !test.starts_with(&format!("{module}.")) || !test.split('.').all(ident) {
            return None;
        }
    }
    Some(ids.into_iter().cloned().collect())
}

/// One planned part: (needs, pinned host, excluded hosts, its name in the plan); gen3 judge_once's plan key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Part {
    pub needs: Vec<String>,
    pub host: String,
    pub excluded: Vec<String>,
    pub one: String,
}

/// gen3 judge_once's plan: the parts `groups` packs into, sorted, with each part's tier exclusions and the modules no
/// host was named for.
#[derive(Clone, Debug, Default)]
pub struct Planned {
    pub parts: Vec<(Part, Vec<String>)>,
    pub tiers: BTreeMap<Part, BTreeSet<String>>,
    pub missing: Vec<String>,
}

/// What a pass hands its plan (gen3 judge_once's keyword arguments).
#[derive(Clone, Debug, Default)]
pub struct PassAsk<'a> {
    pub top: &'a str,
    pub sha: &'a str,
    pub tag: &'a str,
    pub exists: &'a [String],
    pub hosts: Option<&'a BTreeMap<String, String>>,
    /// {module: hosts its own reading may not come from} (a confirm's raw host, a retry's overrun node).
    pub exclude: BTreeMap<String, Vec<String>>,
    pub alone: bool,
    pub tests: Option<&'a BTreeMap<String, Vec<String>>>,
    /// Base revision to read alongside this part's revision on the same grant.
    pub pair: Option<&'a str>,
    pub walls: Option<&'a Walls>,
    pub caller_exclusions: Option<&'a [String]>,
    pub env_exclusions: &'a [String],
    pub confirm_watchdog: bool,
    pub census: Option<&'a Map<String, Value>>,
    pub strict: Option<bool>,
    /// The pass's recorded read of the free slots (`part_slots`).
    pub slots: Option<&'a Fabric>,
}

impl PassAsk<'_> {
    fn ambient(&self) -> BTreeSet<String> {
        self.caller_exclusions.unwrap_or(self.env_exclusions).iter().cloned().collect()
    }
}

/// gen3 judge_once plan(): each need group cut into shares (a heavy module alone, the Rust-leasing modules, the quiet
/// modules, the rest), each share's parts sized for the slots they are expected to take and kept to their tier.
pub fn plan(groups: &[(Vec<String>, Vec<String>)], pass: &PassAsk<'_>, conf: &Conf, tree: &dyn TreeRead) -> Result<Planned, String> {
    let ambient = pass.ambient();
    let quiet_slots: Option<Vec<(String, f64)>> =
        pass.slots.and_then(|s| s.quiet_slots.as_ref()).map(|q| q.iter().filter(|s| !ambient.contains(&s.0)).cloned().collect());
    let mut out = Planned::default();
    let mut planned: BTreeMap<Part, Vec<String>> = BTreeMap::new();
    let mut shares: Vec<(Vec<String>, String, Vec<String>, i64)> = Vec::new();
    for (needs, mods) in groups {
        if let (Some(walls), None, false) = (pass.walls, pass.hosts, pass.alone) {
            let rust = if conf.rust_lease { tree.rust_building(mods)? } else { BTreeSet::new() };
            let quiet = if conf.quiet_part { tree.quiet(mods)? } else { BTreeSet::new() };
            let solo = heavy_modules(mods, Some(walls), conf, pass.slots.map(|s| &s.speeds));
            for (i, module) in solo.iter().enumerate() {
                let prefix = if quiet.contains(module) { "quiet-" } else { "" };
                shares.push((needs.clone(), format!("{prefix}heavy-{i}-"), vec![module.clone()], 1));
            }
            let mods: Vec<String> = mods.iter().filter(|m| !solo.contains(*m)).cloned().collect();
            for (kind, share) in [
                ("", mods.iter().filter(|m| !rust.contains(*m) && !quiet.contains(*m)).cloned().collect::<Vec<_>>()),
                ("rust-", mods.iter().filter(|m| rust.contains(*m) && !quiet.contains(*m)).cloned().collect()),
                ("quiet-", mods.iter().filter(|m| quiet.contains(*m)).cloned().collect()),
            ] {
                if !share.is_empty() {
                    let count = match (&quiet_slots, kind) {
                        (Some(q), "quiet-") => q.len().max(1) as i64,
                        _ => parts_for(&share, walls, conf),
                    };
                    shares.push((needs.clone(), kind.to_owned(), share, count));
                }
            }
            continue;
        }
        for module in mods {
            let host = match pass.hosts {
                Some(hosts) => match hosts.get(module).filter(|h| !h.is_empty()) {
                    Some(h) => h.clone(),
                    None => {
                        out.missing.push(module.clone());
                        continue;
                    }
                },
                None => String::new(),
            };
            let excluded: BTreeSet<String> = pass.exclude.get(module).into_iter().flatten().cloned().chain(ambient.iter().cloned()).collect();
            let one = if pass.alone { module.clone() } else { String::new() };
            planned.entry(Part { needs: needs.clone(), host, excluded: excluded.into_iter().collect(), one }).or_default().push(module.clone());
        }
    }
    let walls = pass.walls.cloned().unwrap_or_default();
    let fabric = pass.slots.filter(|s| !s.slots.is_empty());
    let tiered_in: Vec<(&[String], i64)> =
        shares.iter().filter(|(_, k, _, _)| !k.starts_with("quiet-")).map(|(_, _, s, n)| (s.as_slice(), *n)).collect();
    let mut tiered = tier_slots(&tiered_in, &walls, fabric).into_iter();
    for (needs, kind, share, n) in &shares {
        let placed: Option<Vec<Slot>> = if kind.starts_with("quiet-") { None } else { tiered.next().flatten() };
        let quiet_sizing: Option<Vec<Slot>> =
            quiet_slots.as_ref().filter(|q| kind == "quiet-" && !q.is_empty()).map(|q| q.iter().map(|(h, s)| (Some(h.clone()), *s)).collect());
        let sizing = quiet_sizing.or_else(|| placed.clone()).filter(|s| !s.is_empty());
        let bins = match &sizing {
            Some(slots) => lpt(share, &walls, &slots.iter().map(|s| s.1).collect::<Vec<_>>(), None),
            None => pack(share, &walls, *n),
        };
        let sized: Vec<(Option<Slot>, Vec<String>)> = bins
            .into_iter()
            .enumerate()
            .filter(|(_, mine)| !mine.is_empty())
            .map(|(i, mine)| (placed.as_ref().and_then(|p| p.get(i).cloned()), mine))
            .collect();
        let count = sized.len();
        for (part, (slot, mine)) in sized.into_iter().enumerate() {
            let own: BTreeSet<String> = mine.iter().flat_map(|m| pass.exclude.get(m).into_iter().flatten()).cloned().chain(ambient.iter().cloned()).collect();
            let tier: BTreeSet<String> = tier_exclusion(pass.slots, slot.as_ref()).into_iter().filter(|h| !own.contains(h)).collect();
            let one = if !kind.is_empty() || count > 1 { format!("{kind}part-{part}") } else { String::new() };
            let key = Part { needs: needs.clone(), host: String::new(), excluded: own.union(&tier).cloned().collect(), one };
            if !tier.is_empty() {
                out.tiers.insert(key.clone(), tier);
            }
            planned.insert(key, mine);
        }
    }
    out.parts = planned.into_iter().collect();
    Ok(out)
}

/// One part as sent: its plan entry, its modules, its key and its words.
#[derive(Clone, Debug)]
pub struct PartRequest {
    pub part: Part,
    pub modules: Vec<String>,
    pub key: String,
    pub argv: Vec<String>,
}

fn build_part_requests(
    groups: &[(Vec<String>, Vec<String>)],
    pass: &PassAsk<'_>,
    conf: &Conf,
    tree: &dyn TreeRead,
) -> Result<Vec<(String, PartRequest)>, String> {
    let planned = plan(groups, pass, conf, tree)?;
    let named: BTreeMap<String, Vec<String>> = groups
        .iter()
        .flat_map(|(_, mods)| mods)
        .filter_map(|m| selectable(m, pass.tests.and_then(|t| t.get(m)).map(Vec::as_slice).unwrap_or(&[])).map(|ids| (m.clone(), ids)))
        .collect();
    let mut out = Vec::new();
    for (part, mods) in planned.parts {
        let mine: BTreeMap<&String, &Vec<String>> = mods.iter().filter_map(|m| named.get(m).map(|ids| (m, ids))).collect();
        let placement = if mine.is_empty() {
            json!([part.host, part.excluded, pass.alone])
        } else {
            json!([part.host, part.excluded, pass.alone, mine])
        };
        let base = job_key(pass.tag, pass.sha, &part.needs, &mods, pass.exists, &placement);
        let mut serves = BTreeMap::new();
        serves.insert("pass", pass.tag.to_owned());
        serves.insert("sha", pass.sha.to_owned());
        let ask = Ask {
            needs: &part.needs,
            top: pass.top,
            sha: pass.sha,
            modules: &mods,
            key: "",
            exists: pass.exists,
            host: Some(part.host.as_str()).filter(|h| !h.is_empty()),
            exclude: &part.excluded,
            alone: pass.alone,
            tests: Some(&named),
            pair: pass.pair,
            strict: pass.strict,
            caller_exclusions: pass.caller_exclusions,
            env_exclusions: pass.env_exclusions,
            confirm_watchdog: pass.confirm_watchdog,
            census: pass.census,
            serves,
            walls: pass.walls,
            speeds: pass.slots.map(|s| &s.speeds),
        };
        let mut argv = request(&ask, conf, tree)?;
        let key = request_key(&base, &argv);
        if let Some(i) = argv.iter().position(|w| w == "--key") {
            argv[i + 1] = key.clone();
        }
        out.push((base, PartRequest { part, modules: mods, key, argv }));
    }
    Ok(out)
}

/// gen3 judge_once's requests with pending-pass key custody: resumes `plans[pass.tag]` word for word
/// (bare plan key or `<plan key>-<digest>`) via [`recorded_keys`], records fresh keys when none is
/// stored, and refuses [`CustodyBroken`] (removing the broken tag) on a plan mismatch.
pub(crate) fn part_requests_with_custody(
    groups: &[(Vec<String>, Vec<String>)],
    pass: &PassAsk<'_>,
    conf: &Conf,
    tree: &dyn TreeRead,
    plans: Option<&mut BTreeMap<String, Vec<String>>>,
) -> Result<Vec<PartRequest>, String> {
    let mut pairs = build_part_requests(groups, pass, conf, tree)?;
    if let Some(plans) = plans {
        let bases: Vec<String> = pairs.iter().map(|(base, _)| base.clone()).collect();
        match recorded_keys(plans, pass.tag, &bases).map_err(|e| e.to_string())? {
            Some(keys) => {
                for ((_, req), recorded_key) in pairs.iter_mut().zip(keys) {
                    req.key = recorded_key.clone();
                    if let Some(i) = req.argv.iter().position(|w| w == "--key") {
                        req.argv[i + 1] = recorded_key;
                    }
                }
            }
            None => {
                let fresh: Vec<String> = pairs.iter().map(|(_, req)| req.key.clone()).collect();
                plans.insert(pass.tag.to_owned(), fresh);
            }
        }
    }
    Ok(pairs.into_iter().map(|(_, req)| req).collect())
}

/// gen3 judge_once's requests (a fresh plan, no custody): each planned part's `job_argv` under its `request_key`.
pub fn part_requests(groups: &[(Vec<String>, Vec<String>)], pass: &PassAsk<'_>, conf: &Conf, tree: &dyn TreeRead) -> Result<Vec<PartRequest>, String> {
    part_requests_with_custody(groups, pass, conf, tree, None)
}

/// gen3 judge_once's host evidence: why a part's reading does not count, or None when it does. A reading binds to the
/// hosts a part may not run on, its modules' own exclusions and the caller's; a tier's exclusion only sized the part and
/// is no evidence (gen3 94450cd21541: a 147-module part sized for the slow tier ran on a 0.55 node past its patience,
/// read all 147 green, and each was read unread as a host mismatch).
/// `part` is the plan's entry, whose `excluded` also holds its tier's nodes; only `exclude` (each module's own) and
/// `ambient` (the caller's) bind the reading.
pub fn host_evidence(
    node: Option<&str>,
    part: &Part,
    mods: &[String],
    exclude: &BTreeMap<String, Vec<String>>,
    ambient: &BTreeSet<String>,
) -> Option<String> {
    let host = part.host.as_str();
    let hard: BTreeSet<&String> = mods.iter().flat_map(|m| exclude.get(m).into_iter().flatten()).chain(ambient).collect();
    let node = node.filter(|n| !n.is_empty());
    let mismatch = match node {
        None => true,
        Some(n) => (!host.is_empty() && n != host) || hard.iter().any(|h| h.as_str() == n),
    };
    mismatch.then(|| {
        let hard: Vec<&str> = hard.iter().map(|h| h.as_str()).collect();
        format!(
            "host evidence mismatch: requested {} excluding {}; observed {}",
            if host.is_empty() { "any" } else { host },
            if hard.is_empty() { "none".to_owned() } else { hard.join(",") },
            node.unwrap_or("unknown")
        )
    })
}

/// gen3 reread_unread's choice: the unread modules whose job natively ended having run (`ran_unread`), less every module
/// of a placement fabd refused, as their need groups hold them; None when nothing is to be read again.
pub fn reread_groups(
    groups: &[(Vec<String>, Vec<String>)],
    unread: &[String],
    ran_unread: &[String],
    refused: &[String],
) -> Option<Vec<(Vec<String>, Vec<String>)>> {
    let retry: BTreeSet<&String> = unread.iter().filter(|m| ran_unread.contains(m) && !refused.contains(m)).collect();
    if retry.is_empty() {
        return None;
    }
    Some(
        groups
            .iter()
            .map(|(needs, mods)| (needs.clone(), mods.iter().filter(|m| retry.contains(m)).cloned().collect::<Vec<_>>()))
            .filter(|(_, mods)| !mods.is_empty())
            .collect(),
    )
}

/// gen3 reread_unread's requests: the second reading packed into parts as the first wave is, with the pass's own walls
/// and slots, so each part declares its expected wall, its tier and the speeds fabd moves it by (gen3 94450cd21541: 147
/// modules re-read as one 4-core job with no expected wall took a 0.35 node 1460 s, the pass's last 25 min).
pub fn reread_requests(
    groups: &[(Vec<String>, Vec<String>)],
    unread: &[String],
    ran_unread: &[String],
    refused: &[String],
    pass: &PassAsk<'_>,
    conf: &Conf,
    tree: &dyn TreeRead,
) -> Result<Vec<PartRequest>, String> {
    let Some(mine) = reread_groups(groups, unread, ran_unread, refused) else { return Ok(Vec::new()) };
    let again = PassAsk { tag: REREAD_TAG, ..pass.clone() };
    part_requests(&mine, &again, conf, tree)
}

/// gen3 part_sample: one completed part's throughput sample {node, expect_s, wall_s, at}, or None: a part that declared
/// an expected wall (no quiet node, no host pin, no confirm) whose body reported its run wall on a named node. `expect_s`
/// is priced again from the pass's walls and census, as the part was declared (gen3 bad3f257c01a), never read back.
pub fn part_sample(argv: &[String], result: &Value, node: Option<&str>, walls: &Walls, at: f64, census: Option<&Map<String, Value>>) -> Option<Value> {
    let head = &argv[..argv.iter().position(|w| w == "--").unwrap_or(0)];
    if head.iter().any(|w| w == QUIET_NODE_FLAG) || !head.iter().any(|w| w.starts_with("FAB_EXPECT_S=")) {
        return None;
    }
    let body: Value = argv.last().and_then(|b| serde_json::from_str(b).ok())?;
    let wall = result.get("run_wall").filter(|w| !w.is_boolean()).and_then(Value::as_f64).filter(|w| *w > 0.0)?;
    let parallel = result.get("parallel").and_then(Value::as_i64).filter(|p| *p >= 1)?;
    let node = node.filter(|n| !n.is_empty())?;
    let modules: Vec<String> = body.get("modules")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect();
    let split: BTreeSet<String> =
        body.get("split").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let expect = expected_part_wall(&modules, walls, parallel, &BTreeSet::new(), &split, census)?;
    let r = |x: f64, d: i32| (x * 10f64.powi(d)).round() / 10f64.powi(d);
    Some(json!({"node": node, "expect_s": r(expect, 2), "wall_s": r(wall, 2), "at": r(at, 1)}))
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn job_key_non_ascii_sha_does_not_panic() {
        let key = job_key("tag", "aaaaaaaaaaaé", &[], &[], &[], &Value::Null);
        assert!(key.starts_with("keeper-tag-"));
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn cores_asked_saturates_on_confirm_cores_overflow() {
        let conf = Conf {
            width: 0,
            cores: 8,
            confirm_cores: i64::MAX,
            ..Conf::default()
        };
        assert_eq!(cores_asked(&conf, 2, false, false), 8);
    }

    #[test]
    fn expected_wall_rejects_non_finite_and_overflow_inputs() {
        assert_eq!(expected_wall(f64::NAN, 10.0, 1, 0, 2), None);
        assert_eq!(expected_wall(f64::INFINITY, 10.0, 1, 0, 2), None);
        assert_eq!(expected_wall(10.0, 1e308, 1, 10, 1), None);
    }
}

#[cfg(test)]
mod teeth {
    //! `recorded_keys` teeth: gen3 hotfix 3e9ac36f688b (land/keeper.py recorded_keys — a pending pass resumes its
    //! recorded keys word for word; a plan for other jobs refuses CustodyBroken). Folded in from
    //! `tests/gen3_hotfix_3e9ac36f688b.rs` when `recorded_keys` went crate-internal for the reach law; the assertions
    //! and the gen3 pins are unchanged.

    use super::{part_requests, recorded_keys, Conf, CustodyBroken, GUARDED, PassAsk, TreeRead};
    use std::collections::{BTreeMap, BTreeSet};

    const SHA: &str = "4eb323f0e9d2aaaabbbbccccddddeeeeffff0000";

    /// A tree whose reads are empty, as the integration tooth's stub: no Rust reach, no quiet, the guarded runner.
    #[derive(Default)]
    struct Tree;

    impl TreeRead for Tree {
        fn runner(&self, configured: &[String]) -> Vec<String> {
            if configured.is_empty() { GUARDED.iter().map(|w| (*w).to_owned()).collect() } else { configured.to_vec() }
        }
        fn quiet(&self, _modules: &[String]) -> Result<BTreeSet<String>, String> {
            Ok(BTreeSet::new())
        }
        fn rust_building(&self, modules: &[String]) -> Result<BTreeSet<String>, String> {
            let _ = modules;
            Ok(BTreeSet::new())
        }
        fn rust_reaching(&self, modules: &[String]) -> Result<BTreeSet<String>, String> {
            let _ = modules;
            Ok(BTreeSet::new())
        }
    }

    fn names(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| (*x).to_owned()).collect()
    }

    fn groups_of(mods: &[&str]) -> Vec<(Vec<String>, Vec<String>)> {
        vec![(Vec::new(), names(mods))]
    }

    fn pass<'a>(tag: &'a str) -> PassAsk<'a> {
        PassAsk { top: "/repo", sha: SHA, tag, alone: false, confirm_watchdog: true, caller_exclusions: Some(&[]), ..PassAsk::default() }
    }

    /// One planned part's (key, argv) for `groups` under `pass`/`conf` — the request as sent.
    fn request_of(groups: &[(Vec<String>, Vec<String>)], ask: &PassAsk<'_>, conf: &Conf) -> (String, Vec<String>) {
        let reqs = part_requests(groups, ask, conf, &Tree).expect("a request");
        assert_eq!(reqs.len(), 1, "one part: {reqs:?}");
        (reqs[0].key.clone(), reqs[0].argv.clone())
    }

    /// gen3 test_trunk_keeper_b.py's recorded_keys: a pending pass resumes its recorded keys word for word — the bare
    /// plan key or the digest-form key its request made — while a plan recorded for other jobs refuses CustodyBroken
    /// and leaves no record behind. gen3 re-plans through kept_parts on a mismatch; gen5's keeper keeps no kept_parts,
    /// so a mismatch refuses instead of re-planning (the case's third arm).
    #[test]
    fn a_pending_pass_resumes_its_recorded_keys_and_a_plan_for_other_jobs_refuses() {
        let conf = Conf::default();
        let ask = pass("probe");
        let (key, _argv) = request_of(&groups_of(&["tests.test_a"]), &ask, &conf);
        // The request key is the plan key plus its digest: both forms are what a pending pass records.
        let (plan, tail) = key.rsplit_once('-').expect("the request key digests");
        assert_eq!(tail.len(), 12, "the digest tail is 12 hex: {key}");
        let other_key = request_of(&groups_of(&["tests.test_b"]), &ask, &conf).0;
        let other_plan = other_key.rsplit_once('-').expect("another plan digests").0.to_owned();
        assert_ne!(other_plan, plan, "another module is another plan");

        // No record: the pass plans fresh.
        let mut plans: BTreeMap<String, Vec<String>> = BTreeMap::new();
        assert_eq!(recorded_keys(&mut plans, "probe", &[plan.to_owned()]).expect("nothing recorded"), None, "no record is a fresh plan");

        // The bare plan key resumes.
        plans.insert("probe".to_owned(), vec![plan.to_owned()]);
        assert_eq!(recorded_keys(&mut plans, "probe", &[plan.to_owned()]).expect("resume"), Some(vec![plan.to_owned()]), "a bare plan key resumes");

        // The digest-form key resumes, word for word.
        plans.insert("probe".to_owned(), vec![key.clone()]);
        assert_eq!(recorded_keys(&mut plans, "probe", &[plan.to_owned()]).expect("resume"), Some(vec![key.clone()]), "a digest-form key resumes");

        // A plan for other jobs refuses CustodyBroken, and the refused record leaves the pass.
        plans.insert("probe".to_owned(), vec![other_key.clone()]);
        let err = recorded_keys(&mut plans, "probe", &[plan.to_owned()]).expect_err("another module's plan refuses");
        assert_eq!(err, CustodyBroken);
        assert!(!plans.contains_key("probe"), "a refused record leaves the pass");

        // A record the bases do not count — two keys where one job was planned — refuses too.
        plans.insert("probe".to_owned(), vec![plan.to_owned(), key.clone()]);
        let err = recorded_keys(&mut plans, "probe", &[plan.to_owned()]).expect_err("a length mismatch refuses");
        assert_eq!(err, CustodyBroken);
        assert!(!plans.contains_key("probe"), "a refused record leaves the pass");
    }
}
