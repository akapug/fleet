//! One module job runs every selected unit on the pushed commit, each fenced by PUSH-BEGIN and PUSH-END lines the script
//! alone writes (a unit's own `PUSH-` lines are escaped). One answer job runs each red unit alone on the tip, up to
//! push.tests_reruns times, then, still red, alone on main's tip in a clone of the job's own checkout: both answers run
//! after the module job ended, one unit at a time, so they meet one load (fleet/702).

use super::judge::{Answers, Receipt};
use super::piecefork::{self, PieceKind, PlannedPiece};
use super::select::{target_of, Unit, AUDIT};
use super::super::git;
use super::super::lander::{rung_queued, rung_running};
use super::super::rung::{declare_rung_env, rung_expect, PlannedRungPart, RungMemoRow, RungPart, SplitStats};
use super::{RungSettings, REPLACED_PREFIX};
use fleetd_infra::child::capped;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SECONDS_MEMO: &str = "fleet-push-seconds.json";
const OUTLIER_X: f64 = 2.0;
const OUTLIER_FLOOR_S: f64 = 10.0;
const TREE_RUNNER: [&str; 2] = ["scripts/test-workspace", "--only"];

/// The job's script.
pub const SCRIPT: &str = r#"set -u
mode=$1; base=$2; tries=$3; threads=$4; held0=$5; k=$6; shift 6; run=("${@:1:$k}"); shift "$k"
here=$PWD; dir=$(mktemp -d)
rust_threads() {
  local held=${FAB_JOBS:-$held0} want=$threads
  case "$held" in ""|0*|*[!0-9]*) held=$held0;; esac
  case "$want" in ""|*[!0-9]*) return 0;; esac
  if [ "$want" -eq 0 ] || [ "$want" -gt "$held" ]; then want=$held; fi
  export RUST_TEST_THREADS=$want NEXTEST_TEST_THREADS=$want
}
part() {
  local side=$1 t=$2 name=$3 where=$4 s rc; shift 4; s=$(date +%s)
  echo "PUSH-BEGIN $side $t $name"
  (cd "$where" && "$@") 2>&1 | sed -u 's/^PUSH-/ PUSH-/'; rc=${PIPESTATUS[0]}
  echo "PUSH-END $rc $(( $(date +%s) - s )) $side $t $name"
  return "$rc"
}
one() {
  rust_threads
  local name=${4%%=*} args=${4#*=}
  if [ "$name" = checks ]; then part "$1" "$2" "$name" "$3" bash "$args" --base "$base"
  else part "$1" "$2" "$name" "$3" "${run[@]}" "$args"; fi
}
if [ "$mode" = each ]; then for u; do one tip 0 "$here" "$u"; done; exit 0; fi
caused=0; stop=${FAB_PUSH_ANSWER_STOP:-0}
for u; do
  t=0; red=1
  while [ "$t" -lt "$tries" ]; do t=$((t + 1)); if one tip "$t" "$here" "$u"; then red=0; break; fi; done
  [ "$red" = 1 ] || continue
  if [ ! -e "$dir/base.tried" ]; then : >"$dir/base.tried"
    git clone -q --shared --no-checkout "$here" "$dir/base" >/dev/null 2>&1 &&
      git -C "$dir/base" checkout -q --detach "$base" >/dev/null 2>&1 && : >"$dir/base.ok"
  fi
  if [ -e "$dir/base.ok" ]; then
    if one base 1 "$dir/base" "$u"; then
      caused=$((caused + 1))
      if [ "$stop" -gt 0 ] && [ "$caused" -ge "$stop" ]; then break; fi
    fi
  else echo "PUSH-NOBASE ${u%%=*} main's tip $base could not be checked out in the job"; fi
done
exit 0"#;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// One fenced run of one unit: which side and try, its exit, seconds and output.
#[derive(Clone, Debug)]
pub struct Part {
    pub side: String,
    pub attempt: u32,
    pub unit: String,
    pub rc: Option<i32>,
    pub seconds: u64,
    pub text: String,
}

impl Part {
    pub fn receipt(&self) -> Receipt {
        let target = target_of(&self.unit);
        let mut r = Receipt { executed: self.rc.is_some(), ..Receipt::default() };
        let mut stdout_test: Option<String> = None;
        for line in self.text.lines() {
            let line = line.trim_end();
            if let Some(rest) = line.strip_prefix("---- ").and_then(|l| l.strip_suffix(" stdout ----")) {
                stdout_test = Some(format!("{}::{}", target, rest.trim()));
                continue;
            }
            if line == "failures:" || line.starts_with("test result: ") {
                stdout_test = None;
            }
            if let Some(rest) = line.strip_prefix("FAIL-ITEM ") {
                if let Some((name, item)) = rest.split_once(':') {
                    let item = item.trim();
                    if !name.trim().is_empty() && !item.is_empty() {
                        r.items
                            .entry(format!("{}::{}", target, name.trim()))
                            .or_default()
                            .push(item.to_owned());
                    }
                }
                continue;
            }
            if let Some(name) = line.strip_prefix("test ").and_then(|l| l.strip_suffix(" ... FAILED")) {
                r.failed.insert(format!("{}::{name}", target));
            } else if let Some(rest) = line.strip_prefix("test result: ") {
                let count = |word: &str| -> usize {
                    rest.split(';').find_map(|f| f.trim().trim_start_matches("ok.").trim_start_matches("FAILED.").trim().strip_suffix(word)).and_then(|n| n.trim().parse().ok()).unwrap_or(0)
                };
                r.passed += count(" passed");
                r.skipped += count(" ignored");
            } else if self.unit == AUDIT {
                if let Some(rest) = line.strip_prefix("FAIL ") {
                    if let Some((check, detail)) = rest.split_once(':') {
                        let key = format!("{AUDIT}::{}", check.trim());
                        r.failed.insert(key.clone());
                        let item = detail.trim();
                        if !item.is_empty() {
                            r.items.entry(key).or_default().push(item.to_owned());
                        }
                    } else {
                        r.failed.insert(format!("{AUDIT}::{}", rest.trim()));
                    }
                }
            } else if let Some(test_id) = stdout_test.as_deref() {
                let trimmed = line.trim();
                if !trimmed.is_empty() && !trimmed.starts_with("note: run with `RUST_BACKTRACE") {
                    r.items.entry(test_id.to_owned()).or_default().push(trimmed.to_owned());
                }
            }
        }
        if self.unit == AUDIT && self.rc == Some(0) {
            r.passed += 1;
        }
        if self.rc.is_some_and(|c| c != 0) && r.failed.is_empty() {
            r.failed.insert(self.unit.clone());
        }
        r
    }
}

/// One job's answer: its exit (None when its wall ended it or it did not run) and every fenced part, with its whole output.
pub struct Ran {
    pub rc: Option<i32>,
    pub parts: Vec<Part>,
    pub out: String,
    pub nobase: BTreeMap<String, String>,
    /// The fab jobs that ran the parts, as the client's RUNNING lines name them.
    pub jobs: Vec<String>,
}

impl Ran {
    pub fn started(&self) -> bool {
        self.out.lines().any(|l| l.starts_with("PUSH-BEGIN "))
    }

    pub fn text(&self) -> &str {
        &self.out
    }

    pub fn answers(&self) -> Answers {
        let mut out: Answers = Answers::default();
        for p in &self.parts {
            let a = out.entry(p.unit.clone()).or_default();
            if p.side == "tip" {
                a.tip.push((p.attempt, p.receipt()));
            } else if p.side == "base" {
                a.base = Some(p.receipt());
            }
        }
        for (unit, why) in &self.nobase {
            out.entry(unit.clone()).or_default().nobase = Some(why.clone());
        }
        out
    }
}

/// The fenced parts of a job's output: a PUSH-BEGIN with no PUSH-END (a job its wall cut) has no exit.
fn parts(out: &str) -> (Vec<Part>, BTreeMap<String, String>) {
    let (mut done, mut open, mut nobase): (Vec<Part>, Option<Part>, BTreeMap<String, String>) = (Vec::new(), None, BTreeMap::new());
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("PUSH-BEGIN ") {
            let w: Vec<&str> = rest.splitn(3, ' ').collect();
            if w.len() == 3 {
                done.extend(open.take());
                open = Some(Part { side: w[0].into(), attempt: w[1].parse().unwrap_or(0), unit: w[2].into(), rc: None, seconds: 0, text: String::new() });
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("PUSH-END ") {
            let w: Vec<&str> = rest.splitn(5, ' ').collect();
            if let (Some(mut p), 5) = (open.take(), w.len()) {
                // Only this unit's own matching fence can earn reusable execution evidence.
                if w[2] == p.side && w[3].parse::<u32>() == Ok(p.attempt) && w[4] == p.unit {
                    p.rc = w[0].parse().ok();
                    p.seconds = w[1].parse().unwrap_or(0);
                }
                done.push(p);
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("PUSH-NOBASE ") {
            if let Some((unit, why)) = rest.split_once(' ') {
                nobase.insert(unit.to_owned(), why.to_owned());
            }
            continue;
        }
        if let Some(p) = open.as_mut() {
            p.text.push_str(line);
            p.text.push('\n');
        }
    }
    done.extend(open);
    (done, nobase)
}

/// The runner's words for one unit (push.tests_runner, else the tree's own).
fn runner(s: &RungSettings) -> Vec<String> {
    if s.runner.is_empty() {
        TREE_RUNNER.iter().map(|w| (*w).to_owned()).collect()
    } else {
        s.runner.clone()
    }
}

/// The words a job of `mode` over `units` runs, asking `cores` (word CORES_WORD): what `run_with_env` submits and what
/// `prove_green` holds a stored job's record to.
fn job_words(mode: &str, base: &str, units: &[&Unit], cores: u32, s: &RungSettings) -> Vec<String> {
    let words = runner(s);
    let mut argv: Vec<String> = ["bash", "-c", SCRIPT, "_", mode, base, &s.reruns.to_string(), &s.rust_test_threads.to_string(), &cores.to_string(), &words.len().to_string()].map(str::to_owned).to_vec();
    argv.extend(words);
    argv.extend(units.iter().map(|u| unit_word(u)));
    argv
}

const CORES_WORD: usize = 8;

fn unit_word(u: &Unit) -> String {
    format!("{}={}", u.name, if u.audit { u.path.clone() } else { u.args.clone().unwrap_or_default() })
}

const PROOF_LOG_BYTES: usize = 64 * 1024 * 1024;

/// Whether fab itself proves that `jobs` (a stored verdict's job ids, a space between two) ran every one of `units` green
/// on `tree` against `base`: each job is a TEST that SUCCEEDED on that tree under this rung's own words, with no input,
/// options, folder or env of its own, and its log holds every unit it was given, whole and green. Err says what is not
/// proved; a fab that gives no answer proves nothing.
pub(super) fn prove_green(root: &Path, base: &str, tree: &str, jobs: &str, units: &[&Unit], s: &RungSettings) -> Result<(), String> {
    let ask = |args: &[&str]| -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(&s.fab);
        cmd.args(args).current_dir(root);
        for name in git::SELECTION_ENV {
            cmd.env_remove(name);
        }
        match capped(&mut cmd, None, Duration::from_secs(s.tests_submit_timeout_s), PROOF_LOG_BYTES) {
            Ok(got) if got.ok() && !got.out.is_empty() => Ok(got.out),
            _ => Err(format!("fab {} gave no answer", args[..3].join(" "))),
        }
    };
    let mut owed: BTreeSet<String> = units.iter().map(|u| unit_word(u)).collect();
    let mut passed = 0;
    for id in jobs.split_whitespace() {
        if !id.starts_with("job_") {
            return Err(format!("it names no fab job ({id})"));
        }
        let doc: Value = fleetd_infra::json::decode(&ask(&["job", "get", id, "--json"])?).map_err(|_| format!("fab job get {id} did not read as a job"))?;
        if doc["state"] != "SUCCEEDED" || doc["exit_code"] != 0 {
            return Err(format!("job {id} is {} (exit {}), not SUCCEEDED", doc["state"], doc["exit_code"]));
        }
        if doc["kind"] != "TEST" {
            return Err(format!("job {id} has kind {}, not TEST", doc["kind"]));
        }
        if doc["tree"] != tree {
            return Err(format!("job {id} ran tree {}, not {tree}", doc["tree"]));
        }
        if let Some(own) = ["input", "test_options", "workdir"].into_iter().find(|k| !doc[*k].is_null()) {
            return Err(format!("job {id} carried {own}"));
        }
        if !doc["env"].is_null() && doc["env"].as_object().is_none_or(|env| !env.is_empty()) {
            return Err(format!("job {id} carried env"));
        }
        let argv: Vec<String> = serde_json::from_value(doc["argv"].clone()).unwrap_or_default();
        let mut words = job_words("each", base, &[], 0, s);
        if let Some(cores) = argv.get(CORES_WORD) {
            words[CORES_WORD].clone_from(cores);
        }
        let Some(ran) = argv.strip_prefix(words.as_slice()).filter(|ran| !ran.is_empty()) else {
            return Err(format!("job {id} did not run this rung's words on {base}"));
        };
        let log = ask(&["job", "log", id, "--offset", "0"])?;
        let (parts, _) = parts(&String::from_utf8_lossy(&log));
        if parts.len() != ran.len() {
            return Err(format!("job {id}'s log holds {} of its {} modules", parts.len(), ran.len()));
        }
        for (word, part) in ran.iter().zip(&parts) {
            let r = part.receipt();
            if part.side != "tip" || word.split_once('=').map(|(name, _)| name) != Some(part.unit.as_str()) || !r.executed || !r.reds().is_empty() {
                return Err(format!("job {id}'s log does not show {} whole and green", part.unit));
            }
            passed += r.passed;
            owed.remove(word);
        }
    }
    if let Some(unit) = owed.first() {
        return Err(format!("no job it names ran {unit}"));
    }
    if passed == 0 { Err("its jobs ran no test".to_owned()) } else { Ok(()) }
}

/// The command that runs `unit` alone, as a REPRODUCE line names it.
pub fn command_of(unit: &Unit, base: &str, s: &RungSettings) -> Vec<String> {
    match &unit.args {
        None => vec!["bash".into(), unit.path.clone(), "--base".into(), base.into()],
        Some(args) => runner(s).into_iter().chain([format!("'{args}'")]).collect(),
    }
}

pub fn speed_words(floor: f64) -> String {
    let mut text = format!("{floor:.3}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    root: &Path,
    head: &str,
    tree: &str,
    base: &str,
    mode: &str,
    units: &[&Unit],
    cores: u32,
    s: &RungSettings,
    floor: Option<f64>,
    wall: Duration,
    relay: &mut dyn FnMut(&str),
) -> Ran {
    let quiet_node = units.iter().any(|u| u.quiet);
    run_with_env(root, head, tree, base, mode, units, cores, s, floor, wall, None, quiet_node, relay)
}

/// `run`'s first half in THIS process: the same argv, the same settings, but the job started detached
/// (`fab test --detach`) and its id returned at once, so a hook can warm the tree's build while the push's own
/// work goes on. The warm carries none of the job's verdict: only `run` reads one.
#[allow(clippy::too_many_arguments)]
pub fn warm_detached(
    root: &Path,
    head: &str,
    tree: &str,
    base: &str,
    units: &[&Unit],
    cores: u32,
    s: &RungSettings,
    floor: Option<f64>,
) -> Result<String, String> {
    let words = runner(s);
    let span = format!("{}:{cores}", s.cores_min.min(cores));
    let nonce = fleetd_infra::crypto::random_bytes::<12>().map_err(|e| format!("no nonce: {e}"))?;
    let key = format!("{}{}", s.key_prefix, fleetd_infra::crypto::hex_encode(&nonce));
    let repo = root.to_string_lossy();
    let cores_max = cores.to_string();
    let mut argv: Vec<String> = ["test", "--repo", repo.as_ref(), "--ref", head, "--tree", tree, "--cores", &span, "--cores-max", &cores_max, "--detach", "--isolated-home", "--key", &key].into_iter().map(str::to_owned).collect();
    if let Some(floor) = floor.filter(|f| f.is_finite() && *f >= 0.001) {
        argv.extend(["--min-core-speed".to_owned(), speed_words(floor)]);
    }
    argv.extend(["--", "bash", "-c", SCRIPT, "_", "each", base, "0", &s.rust_test_threads.to_string(), &cores.to_string(), &words.len().to_string()].map(str::to_owned));
    argv.extend(words);
    argv.extend(units.iter().map(|u| unit_word(u)));
    let mut cmd = Command::new(&s.fab);
    cmd.args(&argv).current_dir(root);
    for name in git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    let got = capped(&mut cmd, None, Duration::from_secs(s.tests_submit_timeout_s), 64 * 1024).map_err(|e| format!("{}: {e}", s.fab))?;
    let text = String::from_utf8_lossy(&got.out);
    if !got.finished() || got.code() != Some(0) {
        return Err(format!("the warm job was refused: {}", text.lines().last().unwrap_or("no answer").trim()));
    }
    // `fab: id=job_...` is the detached answer's id line.
    text.split_whitespace().map(|w| w.rsplit('=').next().unwrap_or(w)).find(|w| w.starts_with("job_")).map(str::to_owned)
        .ok_or_else(|| format!("the warm job answered no id: {}", text.trim()))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_with_env(
    root: &Path,
    head: &str,
    tree: &str,
    base: &str,
    mode: &str,
    units: &[&Unit],
    cores: u32,
    s: &RungSettings,
    floor: Option<f64>,
    wall: Duration,
    extra_env: Option<&BTreeMap<String, String>>,
    quiet_node: bool,
    relay: &mut dyn FnMut(&str),
) -> Ran {
    let span = format!("{}:{cores}", s.cores_min.min(cores));
    let nonce = fleetd_infra::crypto::random_bytes::<12>().unwrap_or_else(|_| {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        n.to_le_bytes()[..12].try_into().unwrap_or([0; 12])
    });
    let key = format!("{}{}", s.key_prefix, fleetd_infra::crypto::hex_encode(&nonce));
    let mut argv: Vec<String> = ["test", "--repo"].iter().map(|w| (*w).to_owned()).collect();
    argv.push(root.to_string_lossy().into_owned());
    argv.extend(["--ref", head, "--tree", tree, "--cores", &span, "--cores-max", &cores.to_string(), "--isolated-home", "--cancel-on-exit", "--key", &key].map(str::to_owned));
    if let Some(prio) = s.run_priority.as_deref().filter(|p| !p.is_empty()) {
        argv.extend(["--priority".to_owned(), prio.to_owned()]);
    }
    if let Some(blocks) = s.run_serves_blocks.as_deref().filter(|b| !b.is_empty()) {
        argv.extend(["--serves".to_owned(), format!("blocks={blocks}")]);
    }
    if let Some(input) = &s.input {
        argv.extend(["--input".to_owned(), input.clone()]);
    }
    if quiet_node {
        argv.push(QUIET_NODE_FLAG.to_owned());
    }
    if let Some(floor) = floor.filter(|f| f.is_finite() && *f >= 0.001) {
        argv.extend(["--min-core-speed".to_owned(), speed_words(floor)]);
    }
    argv.push("--".to_owned());
    argv.extend(job_words(mode, base, units, cores, s));
    let mut cmd = Command::new(&s.fab);
    cmd.args(&argv).current_dir(root);
    for name in git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    if mode == "answer" {
        cmd.env("FAB_PUSH_ANSWER_STOP", s.answer_caused_stop.to_string());
        cmd.env("FAB_PUSH_WIDEN", if s.refusal_widen_active { "1" } else { "0" });
    }
    if let Some(env_map) = extra_env {
        for key in ["FAB_EXPECT_S", "FAB_REPLACE_X", "FAB_EXCLUDE_HOSTS", "FAB_AVOID_HOSTS"] {
            if !env_map.contains_key(key) {
                cmd.env_remove(key);
            }
        }
        cmd.envs(env_map);
    }
    let progress = (mode == "each" && s.progress_s > 0).then(|| Progress::new(units, Duration::from_secs(s.progress_s)));
    let hold = hold_deadline(s);
    let unplaced = UnplacedProbe { fab: &s.fab, root, interval_s: s.tests_unplaced_s };
    let (code, mut out, expired) = watched(cmd, wall, hold, progress, &unplaced, relay, Duration::from_millis(s.tests_poll_ms));
    if expired {
        out.push_str(&format!("the push-tests job ran past its bound of {} s and was stopped\n", wall.as_secs()));
    }
    let rc = (!expired).then_some(code);
    let (parts, nobase) = parts(&out);
    let jobs = out.lines().take_while(|l| !l.starts_with("PUSH-BEGIN ")).filter(|l| rung_running(l))
        .find_map(|l| l.strip_prefix("fab: job ")?.split_once(':')).map(|(id, _)| id.to_owned()).into_iter().collect();
    Ran { rc, parts, out, nobase, jobs }
}

/// Collect units that participate in splitting: any memo entry carrying a `"split"` key (object for a split module,
/// null for a subtest whose own split has not been measured yet).
pub(super) fn split_units_from_memo(memo: &Map<String, Value>) -> BTreeSet<String> {
    memo.iter()
        .filter(|(_, v)| v.as_object().is_some_and(|o| o.contains_key("split")))
        .map(|(k, _)| k.clone())
        .collect()
}

/// Convert the persisted seconds memo JSON map into typed `RungMemoRow`s (preserving optional split stats).
pub(super) fn parse_memo_rows(memo: &Map<String, Value>) -> BTreeMap<String, RungMemoRow> {
    let mut out = BTreeMap::new();
    for (name, v) in memo {
        let Some(obj) = v.as_object() else { continue };
        let done = obj.get("done").and_then(Value::as_bool).unwrap_or(true);
        let s = if done { secs(obj.get("s")).filter(|v| *v > 0.0) } else { None };
        let at = obj.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let split = obj.get("split").and_then(Value::as_object).map(|m| SplitStats {
            pieces: m.get("pieces").and_then(Value::as_u64).unwrap_or(1) as usize,
            longest: m.get("longest").and_then(Value::as_f64).unwrap_or(0.0),
            total: m.get("total").and_then(Value::as_f64).unwrap_or(0.0),
        });
        out.insert(name.clone(), RungMemoRow { s, at, split });
    }
    out
}

/// Parse `fab capacity --json` (both live `nodes` array keyed by `host` and map shapes) into a host-keyed load map.
pub(super) fn parse_capacity_load(raw: &[u8]) -> Option<Map<String, Value>> {
    let doc: Value = fleetd_infra::json::decode(raw).ok()?;
    if let Some(arr) = doc.get("nodes").and_then(Value::as_array) {
        let mut out = Map::new();
        for row in arr {
            let Some(obj) = row.as_object() else { continue };
            if obj.get("excluded").and_then(Value::as_bool) == Some(true)
                || obj.get("held").and_then(Value::as_bool) == Some(true)
                || obj.get("state").and_then(Value::as_str).is_some_and(|st| st != "UP")
            {
                continue;
            }
            let Some(host) = obj
                .get("host")
                .or_else(|| obj.get("node"))
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str)
                .filter(|h| !h.is_empty())
            else {
                continue;
            };
            out.insert(host.to_owned(), Value::Object(obj.clone()));
        }
        return Some(out);
    }
    doc.get("nodes").and_then(Value::as_object).or_else(|| doc.as_object()).cloned()
}

const QUIET_NODE_FLAG: &str = "--quiet-node";
/// Maximum slots materialized per host from untrusted `fab capacity --json` input.
const MAX_SLOTS_PER_HOST: usize = 4096;

fn free_slots(load: &Map<String, Value>, per: i64, speeds: &BTreeMap<String, f64>) -> Vec<(String, f64)> {
    let per = per.max(1) as f64;
    let mut out = Vec::new();
    for (host, row) in load {
        let Some(row) = row.as_object() else { continue };
        let catalog = row.get("core_speed").and_then(Value::as_f64).filter(|s| s.is_finite() && *s > 0.0).unwrap_or(0.0);
        let speed = speeds.get(host).copied().filter(|s| s.is_finite() && *s != 0.0).unwrap_or(catalog);
        let free = row.get("free_cores").and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(0.0);
        let count = (free / per).floor().clamp(0.0, MAX_SLOTS_PER_HOST as f64) as usize;
        for _ in 0..count {
            out.push((host.clone(), speed));
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

pub(super) fn fab_free_slots(fab: &str, root: &Path, cores: u32, timeout: Duration) -> (Vec<(String, f64)>, BTreeMap<String, f64>) {
    let mut cmd = Command::new(fab);
    cmd.args(["capacity", "--json"]).current_dir(root);
    let Ok(got) = capped(&mut cmd, None, timeout, 2 * 1024 * 1024) else {
        return (Vec::new(), BTreeMap::new());
    };
    if !got.finished() || got.code() != Some(0) {
        return (Vec::new(), BTreeMap::new());
    }
    let Some(load) = parse_capacity_load(&got.out) else {
        return (Vec::new(), BTreeMap::new());
    };
    let mut speeds = BTreeMap::new();
    for (host, row) in &load {
        if let Some(sp) = row
            .get("speed")
            .or_else(|| row.get("core_speed"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            speeds.insert(host.clone(), sp);
        }
    }
    let slots: Vec<(String, f64)> = free_slots(&load, cores.max(1) as i64, &speeds)
        .into_iter()
        .filter(|(_, sp)| sp.is_finite() && *sp > 0.0)
        .collect();
    (slots, speeds)
}

fn part_env(
    part: &RungPart,
    split: &BTreeSet<String>,
    memo: &BTreeMap<String, RungMemoRow>,
    cores: u32,
    s: &RungSettings,
    now: f64,
) -> BTreeMap<String, String> {
    let mut base = BTreeMap::new();
    for name in ["FAB_EXCLUDE_HOSTS", "FAB_AVOID_HOSTS"] {
        if let Some(raw) = std::env::var(name).ok().filter(|raw| !raw.trim().is_empty()) {
            base.insert(name.to_owned(), raw);
        }
    }
    let expect = rung_expect(&part.modules, split, memo, s.memo_age_s as f64, cores, now);
    declare_rung_env(&base, &s.exclude_hosts, &part.avoid, expect, s.replace_x)
}

pub(super) fn answer_job_cores(asked: &[&Unit], s: &RungSettings, wide_env: Option<&str>) -> u32 {
    let mut wide = piecefork::parse_wide_env(wide_env);
    wide.extend(s.wide_units.iter().cloned());
    let pieces: Vec<PlannedPiece> = asked
        .iter()
        .map(|u| PlannedPiece {
            kind: if u.quiet { PieceKind::Quiet } else { PieceKind::Piece },
            name: u.name.clone(),
        })
        .collect();
    let keeps = piecefork::keeps_quiet_cores(&pieces, &wide);
    let reds: BTreeSet<String> = asked.iter().map(|u| u.name.clone()).collect();
    piecefork::answer_cores(&reds, s.cores, &keeps)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_parts(
    root: &Path,
    head: &str,
    tree: &str,
    base: &str,
    order: &[&Unit],
    planned_parts: &[PlannedRungPart],
    split: &BTreeSet<String>,
    memo: &BTreeMap<String, RungMemoRow>,
    default_cores: u32,
    s: &RungSettings,
    floor: Option<f64>,
    wall: Duration,
    now: f64,
    relay: &mut dyn FnMut(&str),
) -> Ran {
    let by_name: BTreeMap<&str, &Unit> = order.iter().map(|u| (u.name.as_str(), *u)).collect();
    if planned_parts.len() <= 1 {
        let env = planned_parts
            .first()
            .map(|p| part_env(&p.part, split, memo, p.cores, s, now));
        let (units, cores, quiet_node) = match planned_parts.first() {
            Some(p) => (
                p.part
                    .modules
                    .iter()
                    .filter_map(|m| by_name.get(m.as_str()).copied())
                    .collect(),
                p.cores,
                p.quiet,
            ),
            None => (order.to_vec(), default_cores, false),
        };
        return run_with_env(
            root,
            head,
            tree,
            base,
            "each",
            &units,
            cores,
            s,
            floor,
            wall,
            env.as_ref(),
            quiet_node,
            relay,
        );
    }
    let plans: Vec<_> = planned_parts
        .iter()
        .filter_map(|p| {
            let units: Vec<&Unit> = p
                .part
                .modules
                .iter()
                .filter_map(|m| by_name.get(m.as_str()).copied())
                .collect();
            (!units.is_empty()).then(|| {
                (
                    units,
                    part_env(&p.part, split, memo, p.cores, s, now),
                    p.cores,
                    p.quiet,
                )
            })
        })
        .collect();
    let results: Vec<(Ran, Vec<String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = plans
            .iter()
            .map(|(units, env, part_cores, quiet_node)| {
                let part_cores = *part_cores;
                let quiet_node = *quiet_node;
                scope.spawn(move || {
                    let mut relayed = Vec::new();
                    let mut local_relay = |line: &str| relayed.push(line.to_owned());
                    let ran = run_with_env(
                        root,
                        head,
                        tree,
                        base,
                        "each",
                        units,
                        part_cores,
                        s,
                        floor,
                        wall,
                        Some(env),
                        quiet_node,
                        &mut local_relay,
                    );
                    (ran, relayed)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| match h.join() {
                Ok(pair) => pair,
                Err(_) => (
                    Ran { rc: Some(-1), parts: Vec::new(), out: "rung part worker panicked\n".to_owned(), nobase: BTreeMap::new(), jobs: Vec::new() },
                    Vec::new(),
                ),
            })
            .collect()
    });
    let mut rc = Some(0);
    let mut all_parts = Vec::new();
    let mut out = String::new();
    let mut nobase = BTreeMap::new();
    let mut jobs = Vec::new();
    for (ran, relayed) in results {
        for line in relayed {
            relay(&line);
        }
        match (rc, ran.rc) {
            (None, _) | (_, None) => rc = None,
            (Some(0), Some(c)) => rc = Some(c),
            _ => {}
        }
        all_parts.extend(ran.parts);
        out.push_str(&ran.out);
        nobase.extend(ran.nobase);
        jobs.extend(ran.jobs);
    }
    Ran { rc, parts: all_parts, out, nobase, jobs }
}

fn hold_deadline(s: &RungSettings) -> Option<Instant> {
    let stamped = s.hold_end_ns?;
    let now = fleetd_infra::time::monotonic_s().ok()?;
    let left = stamped as f64 / 1e9 - now - 2.0 * s.cancel_wait_s as f64;
    Some(Instant::now() + fleetd_infra::time::safe_duration_secs(left.max(0.0)))
}

#[derive(Default)]
struct Clocks {
    submitted: Option<Instant>,
    running_at: Option<Instant>,
    restarted_at: Option<Instant>,
    replaced: bool,
}

impl Clocks {
    fn deadline(&self, wall: Duration, hold: Option<Instant>) -> Instant {
        let from = self.restarted_at.or(self.running_at).or(self.submitted).unwrap_or_else(Instant::now);
        let deadline = from + wall;
        match hold {
            Some(hold) if self.restarted_at.is_some() || self.replaced => deadline.min(hold),
            _ => deadline,
        }
    }

    fn see(&mut self, line: &str, relay: &mut dyn FnMut(&str)) {
        if rung_queued(line) {
            if self.running_at.is_some() && !self.replaced {
                self.replaced = true;
                relay(&format!("{REPLACED_PREFIX} {line}"));
            }
        } else if rung_running(line) {
            if self.running_at.is_none() {
                self.running_at = Some(Instant::now());
                relay(line);
            } else if self.replaced {
                self.replaced = false;
                self.restarted_at = Some(Instant::now());
                relay(line);
            }
        }
    }
}

struct Progress<'a> {
    pending: BTreeSet<&'a str>,
    total: usize,
    interval: Duration,
    last: Option<Instant>,
    reported: usize,
}

impl<'a> Progress<'a> {
    fn new(units: &[&'a Unit], interval: Duration) -> Self {
        let pending: BTreeSet<_> = units.iter().map(|u| u.name.as_str()).collect();
        Self { total: pending.len(), pending, interval, last: None, reported: 0 }
    }

    fn see(&mut self, line: &str, relay: &mut dyn FnMut(&str)) {
        let Some(end) = line.strip_prefix("PUSH-END ") else { return };
        let mut words = end.split_ascii_whitespace();
        if words.next().and_then(|w| w.parse::<i32>().ok()).is_none()
            || words.next().and_then(|w| w.parse::<u64>().ok()).is_none() {
            return;
        }
        let name = match (words.next(), words.next(), words.next(), words.next()) {
            (Some("tip"), Some("0"), Some(name), None) | (Some(name), None, None, None) => name,
            _ => return,
        };
        if self.pending.remove(name) && (self.pending.is_empty() || self.last.is_none_or(|at| at.elapsed() >= self.interval)) {
            self.report(relay);
        }
    }

    fn report(&mut self, relay: &mut dyn FnMut(&str)) {
        let done = self.total - self.pending.len();
        if done != self.reported {
            relay(&format!("{} PROGRESS modules {done}/{} done", super::TEST_RUNG, self.total));
            self.reported = done;
            self.last = Some(Instant::now());
        }
    }
}

struct UnplacedProbe<'a> {
    fab: &'a str,
    root: &'a Path,
    interval_s: u64,
}

fn extract_client_job_id(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("fab: job ") {
        let token = rest
            .split(|c: char| c == ':' || c.is_ascii_whitespace())
            .next()
            .unwrap_or("")
            .trim();
        if !token.is_empty() {
            return Some(token.to_owned());
        }
    }
    for word in trimmed.split_whitespace() {
        if let Some(id) = word.strip_prefix("id=") {
            if id.starts_with("job_") {
                return Some(id.to_owned());
            }
        }
    }
    None
}

const UNPLACED_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const UNPLACED_PROBE_MAX_BYTES: usize = 64 * 1024;

fn probe_unplaced_state(probe: &UnplacedProbe<'_>, job_id: &str) -> Option<(String, String)> {
    let mut cmd = Command::new(probe.fab);
    cmd.args(["job", "get", job_id, "--json"]).current_dir(probe.root);
    let Ok(got) = capped(&mut cmd, None, UNPLACED_PROBE_TIMEOUT, UNPLACED_PROBE_MAX_BYTES) else {
        return None;
    };
    if !got.finished() || got.code() != Some(0) {
        return None;
    }
    if let Ok(doc) = fleetd_infra::json::decode::<Value>(&got.out) {
        if let Some(state) = doc.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let reason = doc
                .get("reason")
                .or_else(|| doc.get("why"))
                .or_else(|| doc.get("hold"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .to_owned();
            return Some((state.to_ascii_uppercase(), reason));
        }
    }
    let text = String::from_utf8_lossy(&got.out);
    for state in ["UNKNOWN", "QUEUED", "ACCEPTED", "DISPATCHED", "RUNNING", "SUCCEEDED", "FAILED", "CANCELLED"] {
        if text.contains(state) {
            return Some((state.to_owned(), text.lines().next().unwrap_or("").trim().to_owned()));
        }
    }
    None
}

fn watched(
    mut cmd: Command,
    wall: Duration,
    hold: Option<Instant>,
    mut progress: Option<Progress<'_>>,
    unplaced: &UnplacedProbe<'_>,
    relay: &mut dyn FnMut(&str),
    poll: Duration,
) -> (i32, String, bool) {
    let failed = |why: String| (-1, why, false);
    let (reader, writer) = match std::io::pipe() {
        Ok(pair) => pair,
        Err(e) => return failed(format!("the push-tests job did not run: {e}")),
    };
    let second = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => return failed(format!("the push-tests job did not run: {e}")),
    };
    cmd.stdin(Stdio::null()).stdout(writer).stderr(second).process_group(0);
    let spawned = cmd.spawn();
    // The command holds this process's copies of the pipe's write end: drop them, so the stream ends when the job's do.
    drop(cmd);
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return failed(format!("the push-tests job did not run: {e}")),
    };
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut stream = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match stream.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    if tx.send(line.strip_suffix('\n').unwrap_or(&line).to_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let submitted = Instant::now();
    let mut clocks = Clocks { submitted: Some(submitted), ..Clocks::default() };
    let mut next_unplaced = (unplaced.interval_s > 0).then(|| submitted + Duration::from_secs(unplaced.interval_s));
    let mut job_id: Option<String> = None;
    let mut lost_unplaced = false;
    let mut lines = String::new();
    let mut expired = loop {
        let now_i = Instant::now();
        let deadline = clocks.deadline(wall, hold);
        let left = deadline.saturating_duration_since(now_i);
        if left.is_zero() {
            break true;
        }
        let wait = if clocks.running_at.is_none() {
            if let Some(probe_at) = next_unplaced {
                left.min(probe_at.saturating_duration_since(now_i))
            } else {
                left
            }
        } else {
            left
        };
        match rx.recv_timeout(wait) {
            Ok(line) => {
                if job_id.is_none() {
                    job_id = extract_client_job_id(&line);
                }
                clocks.see(&line, relay);
                if let Some(p) = &mut progress {
                    p.see(&line, relay);
                }
                lines.push_str(&line);
                lines.push('\n');
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let tick_now = Instant::now();
                if tick_now >= clocks.deadline(wall, hold) {
                    break true;
                }
                if clocks.running_at.is_none() && unplaced.interval_s > 0 {
                    next_unplaced = Some(tick_now + Duration::from_secs(unplaced.interval_s));
                    if let Some(jid) = job_id.as_deref() {
                        if let Some((state, reason)) = probe_unplaced_state(unplaced, jid) {
                            let detail = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
                            let msg = format!("PUSH-UNPLACED {jid}: {state}{detail}");
                            relay(&msg);
                            if state == "UNKNOWN" {
                                lines.push_str(&msg);
                                lines.push_str(" — job lost before RUNNING\n");
                                lost_unplaced = true;
                                break false;
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break false,
        }
    };
    let mut code = -1;
    if lost_unplaced {
        let _ = fleetd_infra::isolation::kill_process_group(child.id());
        let _ = child.wait();
    } else if !expired {
        // The stream ended; the job itself must exit within the clock that is running.
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    code = status.code().unwrap_or(-1);
                    break;
                }
                Ok(None) if Instant::now() < clocks.deadline(wall, hold) => std::thread::sleep(poll),
                _ => {
                    expired = true;
                    break;
                }
            }
        }
    }
    if expired {
        let _ = fleetd_infra::isolation::kill_process_group(child.id());
        let _ = child.wait();
    }
    // Flush a throttled count even if the job stopped short of the selection.
    if let Some(mut p) = progress {
        p.report(relay);
    }
    (code, lines, expired)
}

pub fn memo_path(root: &Path, bound: Duration) -> Option<PathBuf> {
    let ran = git::run(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], bound, &[]);
    let dir = git::py_strip(&ran.out);
    (ran.ok() && !dir.is_empty()).then(|| Path::new(dir).join(SECONDS_MEMO))
}

pub fn read_seconds(path: &Path, cap: usize) -> Map<String, Value> {
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(path, cap as u64, false) else { return Map::new() };
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

pub fn measured(parts: &[Part]) -> Map<String, Value> {
    parts
        .iter()
        .filter(|p| p.side == "tip" && p.attempt == 0 && p.rc.is_some() && p.receipt().reds().is_empty())
        .map(|p| (p.unit.clone(), json!({"s": p.seconds, "done": true})))
        .collect()
}

fn secs(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|s| s.is_finite() && *s >= 0.0)
}

fn steady(old: Option<&Value>, new: Value) -> Value {
    let prior = old.filter(|o| o.get("done").and_then(Value::as_bool) == Some(true)).and_then(|o| secs(o.get("s")));
    let (Some(prior), Some(s)) = (prior, secs(new.get("s"))) else { return new };
    let old = old.and_then(Value::as_object).cloned().unwrap_or_default();
    if s <= OUTLIER_X * prior + OUTLIER_FLOOR_S || old.get("outlier").is_some_and(Value::is_object) {
        return new;
    }
    let mut kept = old;
    kept.insert("outlier".into(), json!({"s": new["s"], "at": new["at"]}));
    Value::Object(kept)
}

pub fn keep_seconds(path: &Path, seen: &Map<String, Value>, max_age: u64, cap: usize, now: f64) {
    let mut memo: Map<String, Value> = read_seconds(path, cap)
        .into_iter()
        .filter(|(_, v)| v.is_object() && now - v.get("at").and_then(Value::as_f64).unwrap_or(0.0) <= max_age as f64)
        .collect();
    for (unit, v) in seen {
        let mut row = v.clone();
        row["at"] = json!(now.round() as i64);
        let kept = steady(memo.get(unit), row);
        memo.insert(unit.clone(), kept);
    }
    while !memo.is_empty() && serde_json::to_vec(&memo).map_or(0, |b| b.len()) > cap {
        let mut by_age: Vec<(String, f64)> = memo.iter().map(|(k, v)| (k.clone(), v.get("at").and_then(Value::as_f64).unwrap_or(0.0))).collect();
        by_age.sort_by(|a, b| a.1.total_cmp(&b.1));
        for (k, _) in by_age.into_iter().take((memo.len() / 10).max(1)) {
            memo.remove(&k);
        }
    }
    if let Ok(bytes) = serde_json::to_vec(&memo) {
        let _ = fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

pub fn launch_order<'a>(units: &'a [Unit], memo: &Map<String, Value>) -> Vec<&'a Unit> {
    let mut out: Vec<&Unit> = units.iter().collect();
    let seen = |u: &Unit| secs(memo.get(&u.name).and_then(|v| v.get("s"))).unwrap_or(-1.0);
    out.sort_by(|a, b| {
        let tier = |u: &Unit| if u.audit { 0 } else if u.mandatory { 1 } else { 2 };
        tier(a).cmp(&tier(b)).then(seen(b).total_cmp(&seen(a))).then(a.name.cmp(&b.name))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::parts;

    #[test]
    fn a_part_is_fenced_and_a_cut_part_has_no_exit() {
        let (got, nobase) = parts("PUSH-BEGIN tip 0 x::lib\ntest a ... FAILED\nPUSH-END 101 3 tip 0 x::lib\nPUSH-NOBASE y::t main's tip gone\nPUSH-BEGIN tip 0 z::t\nhalf\n");
        assert_eq!((got.len(), got[0].rc, got[1].rc, got[0].seconds), (2, Some(101), None, 3));
        assert!(got[0].receipt().failed.contains("x::lib::a"));
        assert_eq!(nobase.get("y::t").map(String::as_str), Some("main's tip gone"));
    }

    #[test]
    fn read_seconds_rejects_symlinks_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!("push-seconds-nofol-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.json");
        std::fs::write(&target, r#"{"a":{"s":5,"done":true,"at":1}}"#).unwrap();
        assert_eq!(super::read_seconds(&target, 4096).len(), 1);
        assert!(super::read_seconds(&target, 8).is_empty());
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::read_seconds(&link, 4096).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
