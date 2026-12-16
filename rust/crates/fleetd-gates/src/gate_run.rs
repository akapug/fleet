//! `fab gate`, run by gen5's front (the land duty's `gate` verb, cli.run): a project's declared gate command as one fabd
//! job whose own process on the node, the release's `bin/fab-gate-mint` shipped as the job's input, mints the receipt; then
//! the receipt fetched, checked and appended to the shared ledger `<fab home>/_global/gate-receipts.jsonl` under its own lock
//! and FLCHAIN2 seal, and read back by its id. Port of gen3 `fabd/gate.py` (cmd_run, run_whole, submit, finish, check,
//! append, publish, record_job, cmd_join, cmd_import_path, cmd_reconcile), which shipped `fabd/gatereceipt.py` to the node
//! as `python3 -c` text: nothing here sends an interpreter its program as an argument, and nothing reads gen3's tree.
//!
//! What the front changes about gen3's shape, each on purpose:
//! - The work runs in the front, not in the caller's process: the caller's client asks once and asks again with the same
//!   attempt while the front runs it (the land's pattern, go/kept-client/030-gate.patch), so a client killed under a running
//!   gate loses nothing: gen3's client_lost hand-off and refollow (gate.py:913-958) have no work left to do here.
//! - The job ships the checkout's committed HEAD (`--ref HEAD --tree TREE`), never an uncommitted snapshot: a receipt binds a
//!   commit's tree, and a checkout with tracked changes is refused before anything is sent (gen3 warned and gated a snapshot
//!   no commit holds, which no land could ever use).
//! - A `shards` count (gen3's fan-out), `--join-shards` and `fab gate audits` refuse by name: no authored gate declares one
//!   (12-11: akapug-emdash, ax-sandbox-helm, dregg, example-gamma, example-project, nlhr), and the audits runner is gen3's Python. A
//!   `shards` LIST names shards whose receipts stand by their inputs (gate_shards.rs): the run asks only the owed ones,
//!   and refuses, sending nothing and reporting no green, when no shard is owed (the land judges them).
//! - The declared baseline is appended to the argv as its sha (gen3 `pin`), and reaches the node as the snapshot's own
//!   history; gen3's extra `--ref +SHA:REF` has no flag in gen5's fab client.
//!
//! `fab gate list` and `fab gate show` stay the compiled client's (gateread.go): they never reach this module.

use crate::gate::{self, ImportRefusal, ReceiptBinding, SuiteCommand, TreeState, Want};
use crate::gate_ledger;
use crate::gate_reuse;
use crate::gate_shards;
use crate::land::git;
use crate::land::lander::{over, override_doc};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{chain, open_no_follow, read_regular};
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Where the node writes the receipt, the command's output and the home profile, under the job's worktree.
pub const OUT: &str = ".fab-gate";
pub const RECEIPTS: &str = "gate-receipts.jsonl";
pub const COMMAND_OUTPUT: &str = "gate-command-output.txt";
pub const HOME_PROFILE: &str = "home-profile.json";
pub const LEGS_DIR: &str = "legs";
/// The receipt minter a release ships beside its fleetd (builder row c3e9f0f8, rust/crates/fleetd-gates/src/bin).
pub const MINTER: &str = "fab-gate-mint";
/// This host's record of the gate jobs it dispatched (for --join and reconcile).
const JOBS: &str = "gate-jobs.jsonl";
const ARTIFACT_BASE: &str = ".fab-artifacts";
const FOOTER_OK: &str = "IMPORTED and READ BACK \u{2014} gate:{id} is in the binding ledger (confirmed by fab gate show, not by the import's own rc)";
/// The job's command: the shipped minter, run with the spec as its one argument. `$FAB_INPUT_DIR` is the job's input.
pub const LAUNCH: &str = r#"m="$FAB_INPUT_DIR/fab-gate-mint"; [ -f "$m" ] || m="$FAB_INPUT_DIR/in/fab-gate-mint"; [ -f "$m" ] || { echo "fab-gate[node]: the job's input carries no fab-gate-mint" >&2; exit 97; }; exec "$m" mint "$1""#;
const SUBMIT_BOUND: Duration = Duration::from_secs(900);
const READ_BOUND: Duration = Duration::from_secs(300);
const FOLLOW_BOUND: Duration = Duration::from_secs(3 * 24 * 3600);
const GIT_BOUND: Duration = Duration::from_secs(60);

pub const USAGE: &str = "usage: fab gate [run] [--repo DIR] [--plan] [--detach] [--json] [--label L] [--host NODE] [--cores N|MIN:MAX]
                [--min-core-speed D] [--p0|--research|--priority C] [--strict WHY] [--no-supersede]
       fab gate --join JOB | --import JOB [--repo DIR]   follow (or read, finished) a gate job this host dispatched, import it
       fab gate import PATH/.fab-gate/gate-receipts.jsonl   import a fetched receipt
       fab gate reconcile [--json]                         import every finished gate job whose receipt was never imported
       fab gate list [--limit N] [--json] | show ID [--json] | compact [--json] | find|qualify --tree SHA [--head SHA]
The project's declared gate command (the authored registry's `gate` block, else the tree's gate.json) runs as one fabd job
of its committed HEAD; the node's fab-gate-mint writes the receipt, and fleetd imports it into the shared ledger.
A gate's --cores MIN:MAX is a seat's ask: fabd shrinks it toward its use between bursts. --strict WHY declares MIN a need
(never shrunk under) and makes a --host pin and a --min-core-speed floor hard; it needs no --host.";

/// gen 1 `fab gate` words with no measured call, and what serves each (gate.py CUT, CONSOLIDATED).
const CUT: [(&str, &str); 15] = [
    ("equiv", "the trunk keeper's own rerun of each red module alone (`fab ci trunk`)"),
    ("fab", "`fab gate --join JOB` and `fab gate --import JOB`, on fabd's job ids"),
    ("window", "`fleet land`, which lands a lane that is no redder than main"),
    ("retired-word", "the retired-word scanner the guard hooks run themselves (`fab work install-guard`)"),
    ("slice-timings", "nothing: fleet 0.1 runs no sliced suites"),
    ("shadow", "nothing: fleet 0.1 runs no sliced suites"),
    ("provenance", "`fab gate show ID`, which names where the receipt ran"),
    ("quarantine", "the trunk keeper, which counts a red only when its rerun alone agrees (`fab ci trunk`)"),
    ("measure", "`fab gate`, which submits the job itself"),
    ("submit", "`fab gate`, which submits the job itself"),
    ("observe", "`fab job get JOB`"),
    ("wait", "`fab gate --join JOB`"),
    ("fetch", "`fab gate --import JOB`"),
    ("kill", "`fab kill JOB`"),
    ("canary", "the trunk keeper judges main's whole suite after every land (`fab ci trunk`)"),
];
const REFUSED_FLAGS: [(&str, &str); 9] = [
    ("--sliced", "fleet 0.1 runs no sliced suites; the declared command runs whole"),
    ("--focus", "a focused selection is `fab test`; a gate runs the declared command whole"),
    ("--lane-suite", "a gate runs the declared command whole in any room"),
    ("--again", "every `fab gate` is a new run"),
    ("--supersede", "every `fab gate` is a new run"),
    ("--why", "a gate runs the declared command whole in any room"),
    ("--timings", "fleet 0.1 runs no sliced suites"),
    ("--project-audits", "fleet 0.1 runs no project audits from `fab gate`"),
    ("--box", "`--host NODE`"),
];

/// The two programs a gate needs from its release: the fab client it submits and follows with, and the minter it ships.
#[derive(Clone, Debug)]
pub struct GateTools {
    pub fab: PathBuf,
    pub minter: PathBuf,
}

impl GateTools {
    /// The running release's own: `<release>/entry-points/fab` and `<release>/bin/fab-gate-mint` beside this fleetd.
    pub fn of_release() -> Option<GateTools> {
        let exe = std::env::current_exe().ok()?;
        let bin = exe.parent()?;
        let release = bin.parent()?;
        Some(GateTools { fab: release.join("entry-points").join("fab"), minter: bin.join(MINTER) })
    }
}

/// The gate.* settings a run reads, at the fab home's host override (gen3 setting(key)); each default is the shipped one.
#[derive(Clone, Debug, PartialEq)]
pub struct GateSettings {
    pub tail_bytes: i64,
    pub grace_s: f64,
    pub heartbeat_s: i64,
    pub leg_manifests: Vec<String>,
    pub leg_bytes: i64,
    pub leg_total: i64,
    pub leg_keep: String,
    pub stall_s: i64,
    pub stall_poll_s: i64,
    pub stall_cpu_s: f64,
    pub requires: Vec<String>,
    pub lock_wait_s: i64,
    /// gate.shard_reuse: whether a declared gate's named shards stand for a tree on their own receipts (gate_shards.rs), so
    /// `fab gate` runs only the owed shards and a land stands on every shard green at its inputs.
    pub shard_reuse: bool,
    /// gate.shard_reuse_depth: how many of the head's newest commits' trees a shard's receipt is looked for in.
    pub shard_reuse_depth: i64,
}

impl Default for GateSettings {
    fn default() -> GateSettings {
        GateSettings {
            tail_bytes: 16384,
            grace_s: 30.0,
            heartbeat_s: 300,
            leg_manifests: vec!["target/gate-run-*/legs.tsv".into()],
            leg_bytes: 1_048_576,
            leg_total: 8_388_608,
            leg_keep: "failing".into(),
            stall_s: 300,
            stall_poll_s: 15,
            stall_cpu_s: 1.0,
            requires: Vec::new(),
            lock_wait_s: 60,
            // Off until another family agrees the shard law (codex rows c7be3879, 28555f56).
            shard_reuse: false,
            shard_reuse_depth: 200,
        }
    }
}

impl GateSettings {
    pub fn read(fab_home: &Path, at: f64) -> GateSettings {
        let doc = override_doc(fab_home);
        let mut s = GateSettings::default();
        let int = |key: &str, min: i64, max: i64| over(&doc, key, at).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let num = |key: &str, min: f64, max: f64| over(&doc, key, at).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= min && *n <= max);
        let words = |key: &str| {
            over(&doc, key, at).and_then(Value::as_array).filter(|a| a.iter().all(Value::is_string))
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>())
        };
        if let Some(n) = int("gate.stderr_tail_bytes", 512, 65536) { s.tail_bytes = n; }
        if let Some(n) = int("gate.cleanup_grace_s", 1, 3600) { s.grace_s = n as f64; }
        if let Some(n) = int("gate.heartbeat_s", 1, 3600) { s.heartbeat_s = n; }
        if let Some(w) = words("gate.leg_manifests") { s.leg_manifests = w; }
        if let Some(n) = int("gate.leg_log_bytes", 4096, 67_108_864) { s.leg_bytes = n; }
        if let Some(n) = int("gate.leg_logs_total_bytes", 4096, 268_435_456) { s.leg_total = n; }
        if let Some(v) = over(&doc, "gate.leg_logs_keep", at).and_then(Value::as_str).filter(|v| matches!(*v, "failing" | "all")) {
            s.leg_keep = v.to_owned();
        }
        if let Some(n) = int("gate.leg_stall_s", 0, 86400) { s.stall_s = n; }
        if let Some(n) = int("gate.leg_stall_poll_s", 1, 3600) { s.stall_poll_s = n; }
        if let Some(n) = num("gate.leg_stall_cpu_s", 0.0, 3600.0) { s.stall_cpu_s = n; }
        if let Some(w) = words("gate.requires") { s.requires = w; }
        if let Some(n) = int("gate.ledger_lock_wait_s", 1, 3600) { s.lock_wait_s = n; }
        if let Some(b) = over(&doc, "gate.shard_reuse", at).and_then(Value::as_bool) { s.shard_reuse = b; }
        if let Some(n) = int("gate.shard_reuse_depth", 0, 10_000) { s.shard_reuse_depth = n; }
        s
    }
}

/// One call's context: the homes, the caller's working directory and seat, and the release's programs.
pub struct Ctx<'a> {
    pub fleet_home: &'a Path,
    pub fab_home: &'a Path,
    pub cwd: &'a Path,
    pub seat: Option<&'a str>,
    pub tools: &'a GateTools,
}

#[derive(Default)]
struct Said {
    lines: Vec<String>,
    notes: Vec<String>,
}

impl Said {
    /// gen3 `say`: one `fab-gate: ` line on stderr.
    fn say(&mut self, line: impl AsRef<str>) {
        self.notes.push(format!("fab-gate: {}", line.as_ref()));
    }
    fn err(&mut self, line: impl Into<String>) {
        self.notes.push(line.into());
    }
    fn out(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }
    fn done(self, rc: i32) -> CliAnswer {
        CliAnswer { lines: self.lines, notes: self.notes, rc }
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `fab gate <words>` as the front answers it.
pub fn answer(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = args.get(1..).unwrap_or(&[]).to_vec();
    match sub {
        "compact" | "find" | "qualify" => gate_ledger::answer_gate(ctx.fab_home, args),
        "-h" | "--help" | "help" => CliAnswer::out(0, vec![USAGE.to_owned()]),
        "list" | "show" => CliAnswer::refuse(2, format!("fab gate {sub}: the compiled client reads the ledger itself (gateread.go); this front never serves it")),
        "run" => cmd_run(ctx, rest),
        "--join" => cmd_join(ctx, rest, true),
        "--import" => cmd_join(ctx, rest, false),
        "import" => cmd_import_path(ctx, rest),
        "reconcile" => cmd_reconcile(ctx, rest),
        "--join-shards" => CliAnswer::refuse(2, "fab gate --join-shards: no sharded gate runs in fleet 0.1 (no authored gate declares shards), so there is no shard run to join".into()),
        "audits" => CliAnswer::refuse(2, "fab gate audits: not served in fleet 0.1; the land's own selection is `fleet land check`".into()),
        word if word.is_empty() || word.starts_with('-') => cmd_run(ctx, args.to_vec()),
        word => match CUT.iter().find(|(w, _)| *w == word) {
            Some((w, serves)) => CliAnswer::refuse(2, format!("fab gate {w}: not ported (no call in the measured window); what serves it: {serves}")),
            None => CliAnswer::refuse(2, format!("fab gate: unknown word {word:?} (`fab gate --help`)")),
        },
    }
}

/// gen3 `_take`: remove and return one flag's value (or presence), never past `--`.
fn take(args: &mut Vec<String>, name: &str, valued: bool) -> Result<Option<String>, String> {
    for i in 0..args.len() {
        if args[i] == "--" {
            return Ok(None);
        }
        if args[i] == name {
            if !valued {
                args.remove(i);
                return Ok(Some(String::new()));
            }
            if i + 1 >= args.len() {
                return Err(format!("fab gate: {name} needs a value"));
            }
            let value = args.remove(i + 1);
            args.remove(i);
            return Ok(Some(value));
        }
        if valued {
            if let Some(v) = args[i].strip_prefix(&format!("{name}=")) {
                let v = v.to_owned();
                args.remove(i);
                return Ok(Some(v));
            }
        }
    }
    Ok(None)
}

fn toplevel(at: &Path) -> Option<PathBuf> {
    let ran = git::run(at, &["rev-parse", "--show-toplevel"], GIT_BOUND, &[]);
    let top = git::py_strip(&ran.out);
    (ran.ok() && !top.is_empty()).then(|| std::fs::canonicalize(top).unwrap_or_else(|_| PathBuf::from(top)))
}

fn resolve(ctx: &Ctx<'_>, repo: Option<&str>) -> PathBuf {
    match repo {
        Some(r) if Path::new(r).is_absolute() => PathBuf::from(r),
        Some(r) => ctx.cwd.join(r),
        None => ctx.cwd.to_path_buf(),
    }
}

/// The checkout's committed state: (head, tree, tracked changes). Untracked files are not the commit the job ships.
fn committed(top: &Path) -> (Option<String>, Option<String>, Vec<String>) {
    let head = git::run(top, &["rev-parse", "--verify", "HEAD^{commit}"], GIT_BOUND, &gate_reuse::PINNED_GIT);
    let tree = git::run(top, &["rev-parse", "HEAD^{tree}"], GIT_BOUND, &gate_reuse::PINNED_GIT);
    let status = git::run(top, &["status", "--porcelain", "--untracked-files=no", "--", "."], GIT_BOUND, &gate_reuse::PINNED_GIT);
    let text = |r: &git::Ran| Some(git::py_strip(&r.out).to_lowercase()).filter(|s| r.ok() && !s.is_empty());
    let changed = if status.ok() {
        git::py_strip(&status.out).lines().map(str::to_owned).collect()
    } else {
        vec![format!("git status failed: {}", status.said(200))]
    };
    (text(&head), text(&tree), changed)
}

/// The mint's spec, exactly gen3 gate.py `_submit_once`'s keys (sort_keys, compact).
pub fn mint_spec(plan: &gate::Plan, suite_command: &Value, label: Option<&str>, s: &GateSettings) -> Value {
    json!({
        "argv": plan.argv, "protocol": plan.protocol.as_str(), "suite_command": suite_command, "label": label, "out": OUT,
        "tail_bytes": s.tail_bytes, "grace_s": s.grace_s, "sweep": true, "heartbeat_s": s.heartbeat_s,
        "legs": {"manifests": s.leg_manifests, "leg_bytes": s.leg_bytes, "total_bytes": s.leg_total, "keep": s.leg_keep,
                 "stall_s": s.stall_s, "stall_poll_s": s.stall_poll_s, "stall_cpu_s": s.stall_cpu_s},
    })
}

/// The options a run carries past its plan.
#[derive(Clone, Debug, Default)]
pub struct RunOpts {
    pub label: Option<String>,
    pub host: Option<String>,
    pub strict: Option<String>,
    pub cores: Option<String>,
    pub min_core_speed: Option<String>,
    pub priority: Option<String>,
    pub no_supersede: bool,
}

/// The fab client's argv for the gate job (gen3 `_submit_once`): a BUILD of the committed head and tree, isolated home,
/// detached, the minter as the job's input and the four artifacts it writes; the job's command is `sh -c LAUNCH`.
#[allow(clippy::too_many_arguments)]
pub fn submit_argv(top: &Path, head: &str, tree: &str, plan: &gate::Plan, spec: &Value, opts: &RunOpts, s: &GateSettings, minter: &Path, supersede: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = ["build", "--repo"].map(str::to_owned).to_vec();
    a.push(top.to_string_lossy().into_owned());
    a.extend(["--ref", head, "--tree", tree, "--isolated-home", "--detach", "--json", "--quiet"].map(str::to_owned));
    if let (Some(mark), false) = (supersede, opts.no_supersede) {
        a.extend(["--supersede-key".to_owned(), mark.to_owned()]);
    }
    for name in [RECEIPTS, COMMAND_OUTPUT, HOME_PROFILE, LEGS_DIR] {
        a.extend(["--artifact".to_owned(), format!("{OUT}/{name}")]);
    }
    if let Some(cu) = plan.compiler_use {
        a.extend(["--compiler-use".to_owned(), match cu { gate::CompilerUse::None => "none", gate::CompilerUse::Rust => "rust" }.to_owned()]);
    }
    for need in &s.requires {
        a.extend(["--require".to_owned(), need.clone()]);
    }
    let cores = opts.cores.clone().or_else(|| plan.cores.clone());
    let speed = opts.min_core_speed.clone().or_else(|| plan.min_core_speed.clone());
    for (flag, v) in [("--host", &opts.host), ("--cores", &cores), ("--min-core-speed", &speed), ("--priority", &opts.priority)] {
        if let Some(v) = v {
            a.extend([flag.to_owned(), v.clone()]);
        }
    }
    // --strict WHY rides whether or not a --host goes with it: fabd holds a strict ask's pin, exclusions and speed floor
    // hard, and its least cores as a need the grant round never shrinks under (fleetd-fab grant_release::movable_least).
    if let Some(why) = &opts.strict {
        a.extend(["--strict".to_owned(), why.clone()]);
    }
    a.extend(["--input".to_owned(), minter.to_string_lossy().into_owned()]);
    let spec = fleetd_infra::pyjson::dumps_value_compact_utf8(spec, true);
    a.extend(["--".to_owned(), "sh".to_owned(), "-c".to_owned(), LAUNCH.to_owned(), "fab-gate".to_owned(), spec]);
    a
}

fn fab(ctx: &Ctx<'_>, args: &[String], dir: &Path, bound: Duration) -> (i32, String, String) {
    let mut cmd = Command::new(&ctx.tools.fab);
    cmd.args(args).current_dir(dir);
    for name in git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    let (code, out, err) = git::bounded(cmd, "the fab client", bound, None);
    (code, String::from_utf8_lossy(&out).into_owned(), err)
}

/// The fab client's last JSON object on stdout. `fab build --json` prints one line, but `fab job wait` and `fab job get` print
/// the job pretty, one key per line (12-11: every live --join of a gen5 gate job read the closing `}` alone, called a FAILED
/// job "not finished" and imported no receipt): the object read from the last line that opens one at column 0 to the end.
fn last_json(out: &str) -> Option<Map<String, Value>> {
    let lines: Vec<&str> = out.lines().collect();
    (0..lines.len()).rev().filter(|&i| lines[i].starts_with('{')).find_map(|i| {
        serde_json::from_str::<Value>(lines[i..].join("\n").trim()).ok().and_then(|v| v.as_object().cloned())
    })
}

fn cmd_run(ctx: &Ctx<'_>, mut args: Vec<String>) -> CliAnswer {
    let mut said = Said::default();
    if args.iter().any(|a| a == "--") {
        return CliAnswer::refuse(2, "fab gate: a custom `-- COMMAND` mints no bindable receipt; run it with `fab run -- COMMAND`, or declare it as the project's gate".into());
    }
    for (flag, why) in REFUSED_FLAGS {
        if args.iter().any(|a| a == flag || a.starts_with(&format!("{flag}="))) {
            return CliAnswer::refuse(2, format!("fab gate: {flag} is not taken here: {why}"));
        }
    }
    let parsed = (|| -> Result<_, String> {
        let repo = take(&mut args, "--repo", true)?;
        let mut o = RunOpts {
            label: take(&mut args, "--label", true)?,
            host: take(&mut args, "--host", true)?,
            strict: take(&mut args, "--strict", true)?,
            no_supersede: take(&mut args, "--no-supersede", false)?.is_some(),
            cores: take(&mut args, "--cores", true)?,
            min_core_speed: take(&mut args, "--min-core-speed", true)?,
            priority: None,
        };
        let p0 = take(&mut args, "--p0", false)?.is_some();
        let research = take(&mut args, "--research", false)?.is_some();
        let named = take(&mut args, "--priority", true)?;
        o.priority = if p0 { Some("p0".into()) } else if research { Some("research".into()) } else { named };
        let plan_only = take(&mut args, "--plan", false)?.is_some();
        let detach = take(&mut args, "--detach", false)?.is_some();
        let as_json = take(&mut args, "--json", false)?.is_some();
        take(&mut args, "--serial", false)?;
        take(&mut args, "--isolated-home", false)?;
        Ok((repo, o, plan_only, detach, as_json))
    })();
    let (repo, opts, plan_only, detach, as_json) = match parsed {
        Ok(p) => p,
        Err(why) => return CliAnswer::refuse(2, why),
    };
    if opts.host.as_deref() == Some("") {
        return CliAnswer::refuse(2, "fab gate: --host was given an EMPTY value; name a node or leave it out".into());
    }
    if opts.strict.as_deref() == Some("") {
        return CliAnswer::refuse(2, "fab gate: --strict was given an EMPTY value; say WHY the gate's placement and its least cores are a need".into());
    }
    // gen3 gate.py (and 89109b3238's port) refused --strict without --host: strict then only made a pin or exclusion hard.
    // Since 12-11 (e36e494589) a strict ask also keeps its least cores through the grant round, a need with no pin in it, so
    // a gate submitted --cores 10:16 --strict WHY on any node holds 10 between its legs' bursts (12-11 example-org clockdag gate
    // job_3445ef0b, a seat's 10:16 and so shrinkable to its use, held 2 of gate-host-b's cores and could not take 10 back).
    if !args.is_empty() {
        return CliAnswer::refuse(2, format!("fab gate: unknown argument(s) {} (`fab gate --help`)", args.join(" ")));
    }
    let at = resolve(ctx, repo.as_deref());
    let Some(top) = toplevel(&at) else {
        return CliAnswer::refuse(2, format!("fab-gate: '{}' is not a git repo", at.display()));
    };
    let (head, tree, changed) = committed(&top);
    let (Some(head), Some(tree)) = (head, tree) else {
        return CliAnswer::refuse(2, format!("fab-gate: {} has no readable HEAD commit", top.display()));
    };
    let state = TreeState { head: Some(head.clone()), tree: Some(tree.clone()), dirty: !changed.is_empty() };
    let declared = gate_reuse::declaration(&top, &tree, ctx.fleet_home, ctx.fab_home, &state, GIT_BOUND);
    if plan_only {
        return match declared {
            Ok((plan, _)) if as_json => {
                let doc = json!({"plan": plan_json(&plan), "mode": "serial", "mode_reason": "a declared gate command runs whole"});
                CliAnswer::out(0, vec![serde_json::to_string_pretty(&doc).unwrap_or_default()])
            }
            Ok((plan, _)) => CliAnswer::out(0, vec![format!("fab gate: {} declares {} ({} protocol, {})", top.display(), plan.argv.join(" "), plan.protocol.as_str(), source_word(&plan))]),
            Err(why) if as_json => CliAnswer { lines: vec![serde_json::to_string_pretty(&json!({"plan": null, "reason": why})).unwrap_or_default()], notes: vec![], rc: 1 },
            Err(why) => CliAnswer { lines: vec![format!("fab gate: {why}")], notes: vec![], rc: 1 },
        };
    }
    let (plan, suite_command) = match declared {
        Ok(d) => d,
        Err(why) => {
            said.say(why);
            return said.done(2);
        }
    };
    if !changed.is_empty() {
        said.say(format!(
            "REFUSED: {} has uncommitted changes to tracked files ({}); a gate runs the committed HEAD {} and its receipt binds that commit's tree: commit them first; nothing was sent",
            top.display(), changed.iter().take(5).cloned().collect::<Vec<_>>().join("; "), git::short(&head)
        ));
        return said.done(2);
    }
    if plan.shards.is_some() {
        said.say("REFUSED: this project's gate declares `shards` as a fan-out count, which `fab gate` does not run in fleet 0.1 (no authored gate declares one); declare the command whole, or name its shards as a list; nothing was sent");
        return said.done(2);
    }
    if !ctx.tools.minter.is_file() {
        said.say(format!("REFUSED: gate minter not in this release ({} is missing, bin/{MINTER}): a gate job here could mint no receipt; nothing was sent. It ships from the release after the one that first built it", ctx.tools.minter.display()));
        return said.done(2);
    }
    let s = GateSettings::read(ctx.fab_home, now());
    said.say(format!("{} declares its gate command ({}); running it as one fabd job", top.display(), plan.argv.join(" ")));
    if let (Some(sha), Some(r)) = (&plan.baseline_sha, &plan.baseline_ref) {
        said.say(format!("the declared baseline {r} is pinned at {sha}, appended to the command"));
    }
    let since = ledger_size(ctx.fab_home);
    let mut spec = mint_spec(&plan, &suite_command, opts.label.as_deref(), &s);
    if !plan.named_shards.is_empty() {
        // The declaration always travels for whole-receipt validation. Only gate.shard_reuse requests runtime keys or
        // selects the owed shards (gen3 push.tests_reuse's shape for the declared gate; gate_shards.rs).
        let mut shards = json!({"declared": gate_shards::declaration_json(&plan.named_shards)});
        if s.shard_reuse {
            shards["reuse"] = json!(true);
            let ask = gate_shards::Ask {
                top: &top,
                roots: &[head.as_str()],
                tree: &tree,
                shards: &plan.named_shards,
                suite_command: &suite_command,
                argv: &plan.argv,
                fab_home: ctx.fab_home,
                depth: s.shard_reuse_depth,
                bound: GIT_BOUND,
            };
            match gate_shards::standings(&ask) {
                Ok(standing) => {
                    // A live shard is never reused: `fab gate` always runs it (gen3 pushtests.py :1935-1938).
                    let stands = |x: &gate_shards::NamedShard| !x.live && matches!(standing.get(&x.name), Some(gate_shards::Standing::Green(_)));
                    let owed: Vec<String> = plan.named_shards.iter().filter(|x| !stands(x)).map(|x| x.name.clone()).collect();
                    let stood: Vec<String> = plan
                        .named_shards
                        .iter()
                        .filter(|x| stands(x))
                        .filter_map(|x| match standing.get(&x.name) {
                            Some(gate_shards::Standing::Green(id)) => Some(format!("{}=gate:{id}", x.name)),
                            _ => None,
                        })
                        .collect();
                    if owed.is_empty() {
                        // Never a green without a job (codex read of e28f4b9481): the gate is the land's to judge.
                        said.say(format!(
                            "REFUSED: no shard of tree {tree} is owed (each stands green at its inputs: {}); `fleet land` judges these receipts itself; nothing was sent",
                            stood.join(" ")
                        ));
                        return said.done(2);
                    }
                    if !stood.is_empty() {
                        said.say(format!("reusing the green shard receipts {}; running only the owed shards {}", stood.join(" "), owed.join(" ")));
                        shards["only"] = json!(owed);
                    }
                }
                Err(why) => said.say(format!("the shards' receipts did not read ({why}); running the whole gate")),
            }
        }
        spec[gate_shards::FIELD] = shards;
    }
    let mark = supersede_key(&top, opts.label.as_deref().or(plan.project.as_deref()).unwrap_or("gate"));
    let argv = submit_argv(&top, &head, &tree, &plan, &spec, &opts, &s, &ctx.tools.minter, mark.as_deref());
    let (code, out, err) = fab(ctx, &argv, &top, SUBMIT_BOUND);
    for line in err.lines().filter(|l| !l.trim().is_empty()) {
        said.err(line);
    }
    let Some(reply) = last_json(&out).filter(|r| r.get("job").and_then(Value::as_str).is_some()) else {
        let tail: String = out.trim().chars().rev().take(400).collect::<String>().chars().rev().collect();
        said.say(format!("REFUSED: fabd took no gate job (client exit {code}): {tail}"));
        return said.done(2);
    };
    let job = reply["job"].as_str().unwrap_or_default().to_owned();
    let project = reply.get("project").and_then(Value::as_str).unwrap_or_default().to_owned();
    let want = json!({"tip": head, "tree": tree, "suite_command": suite_command, "since": since});
    let cwd = ctx.cwd.to_string_lossy().into_owned();
    let recorded = record_job(ctx, &s, json!({"event": "gate-job", "job": job, "project": project, "ts": now(),
        "repo": top, "cwd": cwd, "binding": {}, "want": want, "seat": ctx.seat, "reconcile": true}));
    if let Err(why) = recorded {
        said.say(format!("could not record {job} in {}: {why}; `fab gate --join {job}` still works", jobs_path(ctx.fab_home).display()));
    }
    said.say(format!(
        "job {job} submitted on the node. After it finishes, `fab gate --join {job}` imports the receipt and a red run's failing leg logs to {ARTIFACT_BASE}/{job}/{OUT}/"
    ));
    if detach {
        said.out(if as_json { json!({"job": job, "project": project, "custody": "KEPT", "reconcile": true}).to_string() } else { job });
        return said.done(0);
    }
    let rc = finish(ctx, &mut said, &job, Some(&want), ctx.cwd, true, as_json);
    said.done(rc)
}

fn source_word(plan: &gate::Plan) -> &'static str {
    match plan.source {
        gate::PlanSource::Registry => "registry",
        gate::PlanSource::Repo => "repo",
    }
}

fn plan_json(plan: &gate::Plan) -> Value {
    let mut doc = json!({"argv": plan.argv, "protocol": plan.protocol.as_str(), "source": source_word(plan), "project": plan.project});
    if let (Some(r), Some(sha)) = (&plan.baseline_ref, &plan.baseline_sha) {
        doc["baseline"] = json!({"ref": r, "sha": sha});
    }
    if let Some(cu) = plan.compiler_use {
        doc["compiler_use"] = json!(match cu { gate::CompilerUse::None => "none", gate::CompilerUse::Rust => "rust" });
    }
    if let Some(c) = &plan.cores { doc["cores"] = json!(c); }
    if let Some(c) = &plan.min_core_speed { doc["min_core_speed"] = json!(c); }
    doc
}

/// One supersede key per branch and gate (gen3 `client.supersede_key(top, ["gate", label or project, "whole"])`): a newer
/// `fab gate` on the same branch cancels this branch's older queued one. None on a detached head.
fn supersede_key(top: &Path, name: &str) -> Option<String> {
    let ran = git::run(top, &["symbolic-ref", "--short", "-q", "HEAD"], GIT_BOUND, &[]);
    let branch = git::py_strip(&ran.out);
    (ran.ok() && !branch.is_empty() && branch.len() <= 200 && !branch.chars().any(char::is_control))
        .then(|| format!("gate/{name}/whole@{branch}"))
}

fn jobs_path(fab_home: &Path) -> PathBuf {
    fab_home.join("_global").join(JOBS)
}

fn ledger_size(fab_home: &Path) -> u64 {
    std::fs::metadata(gate_ledger::ledger_path(fab_home)).map(|m| m.len()).unwrap_or(0)
}

/// Append one row to a chained ledger under its own lock (`<path>.lock`, the lock every writer takes).
fn locked_append(path: &Path, line: &[u8], wait_s: i64, dedupe_id: Option<(&str, u64)>) -> Result<bool, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let deadline = Instant::now() + Duration::from_secs(wait_s.max(1) as u64);
    let _held = chain::lock(path, deadline, Duration::from_millis(50)).map_err(|e| format!("the ledger lock {}.lock could not be had ({e})", path.display()))?;
    if let Some((id, since)) = dedupe_id {
        if find_since(path, id, since)?.is_some() {
            return Ok(false);
        }
    }
    chain::append_bytes(path, &mut None, line).map_err(|e| e.to_string())?;
    Ok(true)
}

fn record_job(ctx: &Ctx<'_>, s: &GateSettings, row: Value) -> Result<(), String> {
    let mut line = serde_json::to_vec(&row).map_err(|e| e.to_string())?;
    line.push(b'\n');
    locked_append(&jobs_path(ctx.fab_home), &line, s.lock_wait_s, None).map(|_| ())
}

/// The ledger line whose row has id `id`, read from byte `since` (the ledger's size when its job was submitted; from 0 when
/// the ledger is now shorter, as after a compaction).
fn find_since(path: &Path, id: &str, since: u64) -> Result<Option<Vec<u8>>, String> {
    let mut f = match open_no_follow(path, OpenOptions::new().read(true), false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("receipt ledger unavailable: {e}")),
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = if since <= len { since } else { 0 };
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let needle = format!("\"{id}\"");
    let mut reader = BufReader::new(f);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        if !line.windows(needle.len()).any(|w| w == needle.as_bytes()) {
            continue;
        }
        if let Ok(row) = serde_json::from_slice::<Value>(&line) {
            if row.get("id").and_then(Value::as_str) == Some(id) {
                return Ok(Some(line.clone()));
            }
        }
    }
}

/// One gate job's rows in this host's gate-jobs record, folded (later keys win).
type JobRows = Vec<(String, Map<String, Value>)>;

/// gen3 `job_rows`: this host's gate-jobs record folded by job.
fn job_rows(fab_home: &Path) -> Result<JobRows, String> {
    let mut rows: JobRows = Vec::new();
    let path = jobs_path(fab_home);
    let f = match open_no_follow(&path, OpenOptions::new().read(true), false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(rows),
        Err(e) => return Err(format!("{} does not read ({e})", path.display())),
    };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(job) = row.get("job").and_then(Value::as_str).filter(|j| is_job(j)).map(str::to_owned) else { continue };
        match rows.iter_mut().find(|(j, _)| *j == job) {
            Some((_, merged)) => merged.extend(row),
            None => rows.push((job, row)),
        }
    }
    Ok(rows)
}

fn is_job(word: &str) -> bool {
    word.strip_prefix("job_").is_some_and(|h| h.len() == 24 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// gen3 `finish`: follow `job` to its end (when `follow`), fetch its artifacts beside `cwd` and import the receipt.
fn finish(ctx: &Ctx<'_>, said: &mut Said, job: &str, want: Option<&Value>, cwd: &Path, follow: bool, as_json: bool) -> i32 {
    let s = GateSettings::read(ctx.fab_home, now());
    if follow {
        let (code, out, err) = fab(ctx, &["job".into(), "wait".into(), job.into()], cwd, FOLLOW_BOUND);
        let done = last_json(&out);
        let state = done.as_ref().and_then(|d| d.get("state")).and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned();
        if done.is_none() || !terminal(done.as_ref()) {
            said.say(format!(
                "RECEIPT NOT IMPORTED \u{2014} job {job} is {state} and not finished as far as fab answered (exit {code}: {}); it keeps running on the node. `fab gate --join {job}` imports the receipt after it finishes",
                err.trim().lines().last().unwrap_or("")
            ));
            return 3;
        }
    }
    let (code, _out, err) = fab(ctx, &["job".into(), "artifacts".into(), job.into()], cwd, READ_BOUND);
    let where_ = cwd.join(ARTIFACT_BASE).join(job);
    if code != 0 || !where_.join(OUT).join(RECEIPTS).is_file() {
        said.say(format!(
            "RECEIPT UNKNOWN (NO ARTIFACT) \u{2014} job {job} brought no receipt back (fab job artifacts exit {code}: {}), so the binding ledger has NOTHING for it; its log: `fab job log {job}`; `fab gate --join {job}` fetches and imports it again",
            err.trim().lines().last().unwrap_or("")
        ));
        let _ = record_job(ctx, &s, json!({"event": "gate-import", "job": job, "ts": now(), "receipt": null, "imported": false, "reconcile": true}));
        return 1;
    }
    let since = want.and_then(|w| w.get("since")).and_then(Value::as_u64).unwrap_or(0);
    // Inside a job fabd's FAB_ID is the attempt (att_<hex>), never the job id: the profile binds this job when it names one
    // of the attempts fabd says this job ran.
    let (_, doc, _) = fab(ctx, &["job".into(), "get".into(), job.into()], cwd, READ_BOUND);
    let attempts = attempt_ids(&doc);
    let (row, state, mut rc) = import_artifacts(ctx.fab_home, &s, &where_, want, Some((job, attempts.as_slice())), since);
    if let Some(row) = &row {
        if rc == 0 && row.get("status").and_then(Value::as_str) != Some("OK") {
            rc = 1;
        }
        if as_json {
            said.out(serde_json::to_string(row).unwrap_or_default());
        }
        if row.get("status").and_then(Value::as_str) != Some("OK") {
            if let Some(tail) = row.get("stderr_tail").and_then(Value::as_str) {
                let lines: Vec<&str> = tail.trim_end_matches('\n').lines().collect();
                for line in &lines[lines.len().saturating_sub(25)..] {
                    said.err(*line);
                }
            }
        }
        said.say(evidence(row));
    }
    let imported = state.starts_with("IMPORTED");
    let _ = record_job(ctx, &s, json!({"event": "gate-import", "job": job, "ts": now(),
        "receipt": row.as_ref().and_then(|r| r.get("id")).cloned(), "imported": imported, "reconcile": !imported}));
    said.say(format!("RECEIPT {state}"));
    rc
}

/// Every attempt id (`att_` and 24 hex) a `fab job get` answer names: the FAB_ID spellings this job's own processes saw.
pub fn attempt_ids(doc: &str) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) if s.strip_prefix("att_").is_some_and(|h| h.len() == 24 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) => {
                if !out.contains(s) {
                    out.push(s.clone());
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    let text = doc.trim();
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        walk(&v, &mut out);
    } else {
        for line in text.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                walk(&v, &mut out);
            }
        }
    }
    out
}

fn terminal(done: Option<&Map<String, Value>>) -> bool {
    let Some(d) = done else { return false };
    if let Some(t) = d.get("terminal").and_then(Value::as_bool) {
        return t;
    }
    matches!(d.get("state").and_then(Value::as_str), Some("SUCCEEDED" | "FAILED" | "CANCELLED"))
}

/// gen3 `read_artifact`: the one gate row a fetched gate-receipts.jsonl holds, its id recomputed, with its exact bytes.
pub fn read_artifact(path: &Path) -> Result<(Value, Vec<u8>), String> {
    let raw = read_regular(path).map_err(|e| format!("the artifact {} does not read ({e})", path.display()))?;
    let lines: Vec<&[u8]> = raw.split(|b| *b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)).collect();
    let mut rows = Vec::new();
    for line in &lines {
        rows.push(serde_json::from_slice::<Value>(line).map_err(|_| format!("the artifact {} holds a line that is not JSON", path.display()))?);
    }
    let gates = rows.iter().filter(|r| r.get("event").and_then(Value::as_str) == Some("gate")).count();
    if gates != 1 || rows.len() != 1 {
        return Err(format!("the artifact {} holds {} rows and {gates} gate receipts; an import takes exactly one", path.display(), rows.len()));
    }
    let row = rows.remove(0);
    let id = row.get("id").and_then(Value::as_str);
    if gate_reuse::receipt_id(&row).as_deref() != id || id.is_none() {
        return Err(format!("the artifact's receipt id {} does not recompute from its content", row.get("id").map(Value::to_string).unwrap_or_else(|| "None".into())));
    }
    let mut bytes = lines[0].to_vec();
    bytes.push(b'\n');
    Ok((row, bytes))
}

fn suite_of(v: Option<&Value>) -> SuiteCommand {
    let s = |k: &str| v.and_then(|c| c.get(k)).and_then(Value::as_str).map(str::to_owned);
    SuiteCommand {
        source: s("source").unwrap_or_default(),
        argv: v.and_then(|c| c.get("argv")).and_then(Value::as_array).map(|a| a.iter().map(|w| w.as_str().map(str::to_owned).unwrap_or_else(|| w.to_string())).collect()).unwrap_or_default(),
        protocol: s("protocol").unwrap_or_default(),
        project: s("project"),
    }
}

/// gen3 `check` through gen5's `gate::import_check`, each refusal in gen3's words.
fn check(row: &Value, want: Option<&Value>, profile: &Value, job: Option<(&str, &[String])>) -> Option<String> {
    let text = |v: Option<&Value>| v.map(Value::to_string).unwrap_or_else(|| "null".into());
    let binding = ReceiptBinding {
        tree: row.get("tree").and_then(Value::as_str).unwrap_or_default().to_owned(),
        head: row.get("head").and_then(Value::as_str).unwrap_or_default().to_owned(),
        suite_command: suite_of(row.get("suite_command")),
    };
    let want_t = want.map(|w| Want {
        tree: w.get("tree").and_then(Value::as_str).unwrap_or_default().to_owned(),
        tip: w.get("tip").and_then(Value::as_str).unwrap_or_default().to_owned(),
        suite_command: suite_of(w.get("suite_command")),
    });
    let named = profile.get("job").and_then(Value::as_str).map(str::to_owned);
    let home = gate::HomeProfile {
        profile: profile.get("profile").and_then(Value::as_str).unwrap_or_default().to_owned(),
        // An attempt fabd ran for this job is this job (gen5's FAB_ID is the attempt id).
        job: match (&named, job) {
            (Some(n), Some((id, attempts))) if attempts.iter().any(|a| a == n) => Some(id.to_owned()),
            _ => named.clone(),
        },
    };
    let job = job.map(|(id, _)| id);
    match gate::import_check(&binding, want_t.as_ref(), &home, job) {
        Ok(_) => None,
        Err(ImportRefusal::NoProject) => Some(format!(
            "the receipt's declared command names no project ({}), so it could never be attributed or found again",
            text(row.get("suite_command").and_then(|c| c.get("project")))
        )),
        Err(ImportRefusal::TreeOrHead) => {
            let w = want.unwrap_or(&Value::Null);
            Some(format!("the receipt ran tree {} at {}, and this call shipped tree {} at {}", binding.tree, binding.head, text(w.get("tree")), text(w.get("tip"))))
        }
        Err(ImportRefusal::SuiteCommand) => Some(format!(
            "the receipt binds the declared command {}, and this call resolved {}",
            text(row.get("suite_command")), text(want.and_then(|w| w.get("suite_command")))
        )),
        Err(ImportRefusal::ProfileNotIsolated) => Some(format!(
            "the job's home profile is {}, not isolated-v1: a gate that did not run isolated never binds", text(profile.get("profile"))
        )),
        Err(ImportRefusal::ProfileNoJob) => Some("the job's home profile names no job".into()),
        Err(ImportRefusal::ProfileOtherJob) => Some(format!("the job's home profile names {}, which is neither {} nor an attempt fabd ran for it", named.unwrap_or_default(), job.unwrap_or_default())),
    }
}

/// gen3 `import_artifacts` + `publish`: (row, footer state, rc).
fn import_artifacts(fab_home: &Path, s: &GateSettings, where_: &Path, want: Option<&Value>, job: Option<(&str, &[String])>, since: u64) -> (Option<Value>, String, i32) {
    let (row, line) = match read_artifact(&where_.join(OUT).join(RECEIPTS)) {
        Ok(r) => r,
        Err(why) => return (None, format!("IMPORT REFUSED ({why}) \u{2014} nothing was imported"), 1),
    };
    let profile_path = where_.join(OUT).join(HOME_PROFILE);
    let profile = read_regular(&profile_path)
        .map_err(|e| e.to_string())
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).map_err(|e| e.to_string()));
    let why = match &profile {
        Err(e) => Some(format!("the job's home profile {} does not read ({e})", profile_path.display())),
        Ok(p) => check(&row, want, p, job),
    };
    if let Some(why) = why {
        return (Some(row), format!("IMPORT REFUSED ({why}) \u{2014} the artifact stands at {}; do NOT hand-append the ledger", where_.display()), 96);
    }
    if line.len() > gate::MAX_EVENT_BYTES {
        return (Some(row), format!("IMPORT FAILED (the ledger refused the write (a row over {} bytes)) \u{2014} the artifact stands at {}", gate::MAX_EVENT_BYTES, where_.display()), 1);
    }
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
    let ledger = gate_ledger::ledger_path(fab_home);
    if let Err(why) = locked_append(&ledger, &line, s.lock_wait_s, Some((&id, since))) {
        return (Some(row), format!("IMPORT FAILED ({why}) \u{2014} the artifact stands at {}", where_.display()), 1);
    }
    match find_since(&ledger, &id, since) {
        Ok(Some(found)) if found == line => (Some(row), FOOTER_OK.replace("{id}", &id), 0),
        found => {
            let err = match found { Err(e) => e, _ => "a different row".into() };
            (Some(row), format!("IMPORT SAID OK BUT THE LEDGER CANNOT PRODUCE gate:{id} ({err}) \u{2014} treat this run as UNBOUND; the artifact stands at {}", where_.display()), 1)
        }
    }
}

/// gen3 `evidence` (gen 1 `evidence_line`): the binding token first, the rest for a human.
pub fn evidence(row: &Value) -> String {
    let get = |k: &str| row.get(k);
    let ident = get("interpreter").and_then(Value::as_object);
    let host = get("host").and_then(Value::as_object);
    let interp = match ident.and_then(|i| i.get("name")).and_then(Value::as_str) {
        Some(name) => format!("{}-{}", if name == "cpython" { "CPython" } else { name }, ident.and_then(|i| i.get("language")).and_then(Value::as_str).unwrap_or("?")),
        None => "UNKNOWN".into(),
    };
    let declared = get("suite_command").and_then(Value::as_object);
    let mut counts = if declared.and_then(|d| d.get("protocol")).and_then(Value::as_str) == Some("exit") {
        let rc = get("rc").and_then(Value::as_i64).map(|r| r.to_string()).unwrap_or_else(|| "?".into());
        let argv: Vec<&str> = declared.and_then(|d| d.get("argv")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let words: String = argv.join(" ").chars().take(48).collect();
        format!("exit {rc} ({})", if words.is_empty() { "declared command".into() } else { words })
    } else {
        let mut c = format!("Ran {}", get(crate::gate_reuse::RAN_FIELD).and_then(Value::as_i64).map(|r| r.to_string()).unwrap_or_else(|| "?".into()));
        if let Some(sk) = get("skipped").and_then(Value::as_i64).filter(|n| *n > 0) {
            c += &format!(" (skipped={sk})");
        }
        c
    };
    if let Some(u) = get("unrun").and_then(Value::as_object) {
        let needs: Vec<&str> = u.get("needs").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        counts += &format!(" (UNRUN {} module(s), {} test(s) held back: no grant for {})", u.get("modules").map(Value::to_string).unwrap_or_default(), u.get("tests").map(Value::to_string).unwrap_or_default(), needs.join(","));
    }
    let room: String = Path::new(get("repo_id").and_then(Value::as_str).unwrap_or("").trim_end_matches('/'))
        .file_name().map(|n| n.to_string_lossy().chars().take(24).collect()).unwrap_or_else(|| "?".into());
    let node: String = host.and_then(|h| h.get("node")).and_then(Value::as_str).unwrap_or("").chars().take(24).collect();
    let tree: String = get("tree").and_then(Value::as_str).unwrap_or("?").chars().take(12).collect();
    let mut line = format!(
        "gate:{} | {interp} | host={} | tree={tree} | room={} | {} | {counts} {}",
        get("id").and_then(Value::as_str).unwrap_or("?"),
        if node.is_empty() { "UNKNOWN".into() } else { node },
        if room.is_empty() { "?".into() } else { room },
        if get("suite") == Some(&Value::Bool(true)) { "whole-suite" } else { "custom" },
        get("status").and_then(Value::as_str).unwrap_or("UNKNOWN"),
    );
    if get("dirty") == Some(&Value::Bool(true)) || get("dirty_after") == Some(&Value::Bool(true)) {
        line += " | DIRTY";
    }
    line
}

fn cmd_join(ctx: &Ctx<'_>, mut args: Vec<String>, follow: bool) -> CliAnswer {
    let mut said = Said::default();
    let word = if follow { "--join" } else { "--import" };
    let (repo, as_json) = match (take(&mut args, "--repo", true), take(&mut args, "--json", false)) {
        (Ok(r), Ok(j)) => (r, j.is_some()),
        (Err(e), _) | (_, Err(e)) => return CliAnswer::refuse(2, e),
    };
    if args.len() != 1 || !is_job(&args[0]) {
        return CliAnswer::refuse(2, format!("usage: fab gate {word} JOB [--repo DIR]   (JOB is the fabd job id `fab gate` printed)"));
    }
    let job = args[0].clone();
    let rows = match job_rows(ctx.fab_home) {
        Ok(r) => r,
        Err(why) => return CliAnswer::refuse(1, format!("fab gate: this host's gate-jobs record is unreadable: {why}")),
    };
    let Some((_, known)) = rows.into_iter().find(|(j, _)| *j == job) else {
        return CliAnswer::refuse(2, format!("fab gate: {job} is no gate job this host dispatched ({} has no row for it), so there is nothing to check its receipt against", jobs_path(ctx.fab_home).display()));
    };
    let dir = match repo {
        Some(r) => resolve(ctx, Some(&r)),
        None => known.get("cwd").and_then(Value::as_str).map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| ctx.cwd.to_path_buf()),
    };
    if !follow {
        let (_, out, _) = fab(ctx, &["job".into(), "get".into(), job.clone()], &dir, READ_BOUND);
        let got = last_json(&out);
        if !terminal(got.as_ref()) {
            let state = got.as_ref().and_then(|g| g.get("state")).and_then(Value::as_str).unwrap_or("UNKNOWN");
            said.err(format!("fab gate: job {job} is {state} and still running on the node, or fab did not answer; `fab gate --join {job}` imports the receipt after it finishes"));
            return said.done(3);
        }
    }
    let rc = finish(ctx, &mut said, &job, known.get("want"), &dir, follow, as_json);
    said.done(rc)
}

fn cmd_import_path(ctx: &Ctx<'_>, mut args: Vec<String>) -> CliAnswer {
    let mut said = Said::default();
    if let Err(e) = take(&mut args, "--repo", true) {
        return CliAnswer::refuse(2, e);
    }
    if args.len() != 1 {
        return CliAnswer::refuse(2, "usage: fab gate import PATH/gate-receipts.jsonl".into());
    }
    let path = resolve(ctx, Some(&args[0]));
    let parent = path.parent().unwrap_or(Path::new("/"));
    if parent.file_name().map(|n| n != OUT).unwrap_or(true) {
        return CliAnswer::refuse(2, format!("fab gate import: {} is not a gate job's artifact ({OUT}/{RECEIPTS})", args[0]));
    }
    let where_ = parent.parent().unwrap_or(Path::new("/"));
    let s = GateSettings::read(ctx.fab_home, now());
    let (_row, state, rc) = import_artifacts(ctx.fab_home, &s, where_, None, None, 0);
    said.say(format!("RECEIPT {state}"));
    said.done(rc)
}

fn cmd_reconcile(ctx: &Ctx<'_>, mut args: Vec<String>) -> CliAnswer {
    let as_json = match take(&mut args, "--json", false) {
        Ok(j) => j.is_some(),
        Err(e) => return CliAnswer::refuse(2, e),
    };
    if !args.is_empty() {
        return CliAnswer::refuse(2, "usage: fab gate reconcile [--json]".into());
    }
    let mut out = Vec::new();
    let mut rc = 0;
    let mut said = Said::default();
    let rows = match job_rows(ctx.fab_home) {
        Ok(r) => r,
        Err(why) => return CliAnswer::refuse(1, format!("fab gate reconcile: this host's gate-jobs record is unreadable: {why}")),
    };
    for (job, row) in rows {
        if row.get("imported") == Some(&Value::Bool(true)) || (row.get("event").and_then(Value::as_str) == Some("gate-import") && row.get("receipt").is_some_and(|r| !r.is_null())) {
            continue;
        }
        let dir = row.get("cwd").and_then(Value::as_str).map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| ctx.cwd.to_path_buf());
        let (_, got, _) = fab(ctx, &["job".into(), "get".into(), job.clone()], &dir, READ_BOUND);
        let got = last_json(&got);
        let state = got.as_ref().and_then(|g| g.get("state")).and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned();
        if got.is_none() {
            out.push(json!({"job": job, "state": "UNKNOWN", "why": "fab job get gave no answer"}));
            rc = 1;
            continue;
        }
        if !terminal(got.as_ref()) {
            out.push(json!({"job": job, "state": state}));
            continue;
        }
        let mut one = Said::default();
        let irc = finish(ctx, &mut one, &job, row.get("want"), &dir, false, false);
        let import = one.notes.iter().rev().find_map(|n| n.strip_prefix("fab-gate: RECEIPT ")).unwrap_or("").to_owned();
        out.push(json!({"job": job, "state": state, "import": import}));
        if irc != 0 && !import.starts_with("IMPORTED") {
            rc = 1;
        }
    }
    if as_json {
        said.out(serde_json::to_string_pretty(&out).unwrap_or_default());
    } else if out.is_empty() {
        said.out("fab gate reconcile: every gate job this host dispatched is imported");
    } else {
        for item in &out {
            let tail = item.get("import").or_else(|| item.get("why")).and_then(Value::as_str).unwrap_or("running");
            said.out(format!("{} {} {tail}", item["job"].as_str().unwrap_or("?"), item["state"].as_str().unwrap_or("?")));
        }
    }
    said.done(rc)
}
