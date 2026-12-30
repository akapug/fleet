//! Each body lives in the crate of the duty that produces it (ledger/duty5.jsonl `producer_duty`); this table names
//! every ported pass directly (`body: Body`).

use fleetd_infra::breakglass::Proof;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_infra::time::now_epoch as now_f64;

pub type Body = fn(&[String], &mut dyn Write, &mut dyn Write) -> i32;

/// One pass a unit timer runs.
pub struct Tick {
    /// The word after `tick`.
    pub name: &'static str,
    pub timers: &'static [&'static str],
    /// The ported body.
    pub body: Body,
}

pub const TICKS: &[Tick] = &[
    Tick { name: "burndown", timers: &["burndown"], body: burndown },
    Tick { name: "calibrate", timers: &["calibrate"], body: calibrate },
    Tick { name: "corpus", timers: &["corpus"], body: corpus },
    Tick { name: "console_follow", timers: &["console_follow"], body: console_follow },
    Tick { name: "fabd_node", timers: &["fabd_node"], body: fabd_node },
    Tick { name: "offpeak", timers: &["offpeak"], body: offpeak },
    Tick { name: "owner_words", timers: &["owner_words"], body: owner_words },
    Tick { name: "registry_publish", timers: &["registry_publish"], body: registry_publish },
    Tick { name: "release", timers: &["release_proofs", "release_daily", "release_gc"], body: release },
    Tick { name: "scoreboard", timers: &["scoreboard"], body: scoreboard },
    Tick { name: "seat_keys", timers: &["seat_keys"], body: seat_keys },
    Tick { name: "stale", timers: &["stale"], body: stale },
    Tick { name: "testsize", timers: &["testsize"], body: testsize },
    Tick { name: "tmp_quota", timers: &["tmp_quota"], body: tmp_quota },
    Tick { name: "tuning", timers: &["tuning"], body: tuning },
    Tick { name: "upstream_watch", timers: &["upstream_watch"], body: upstream_watch },
    Tick { name: "vitals", timers: &["vitals_collect"], body: vitals },
];

const USAGE: &str = "usage: fleetd tick NAME [ARGS...]: one pass of a unit timer, in this process";

/// `fleetd tick ...` with the process's streams.
pub fn run(args: &[String]) -> i32 {
    run_with_io(args, &mut std::io::stdout().lock(), &mut std::io::stderr().lock())
}

/// `fleetd tick ...` with explicit streams.
pub fn run_with_io(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some((name, rest)) = args.split_first() else {
        let _ = writeln!(err, "{USAGE}");
        let _ = writeln!(err, "  passes: {}", TICKS.iter().map(|t| t.name).collect::<Vec<_>>().join(", "));
        return 2;
    };
    let Some(tick) = TICKS.iter().find(|t| t.name == name.as_str()) else {
        let _ = writeln!(err, "fleetd tick: no pass named {name:?}\n{USAGE}");
        let _ = writeln!(err, "  passes: {}", TICKS.iter().map(|t| t.name).collect::<Vec<_>>().join(", "));
        return 2;
    };
    run_pass(tick, rest, out, err)
}

/// One pass, once `run_with_io` has found it in the table: invokes its ported body directly.
pub fn run_pass(tick: &Tick, rest: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    (tick.body)(rest, out, err)
}

pub fn fleet_home() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("FLEET_HOME").or_else(|| var("MELD_HOME")).or_else(|| var("HOME").map(|h| h.join(".fleet")))
}

pub fn global_dir(args: &[String]) -> Option<PathBuf> {
    if let Some(at) = args.iter().position(|a| a == "--state-root") {
        return args.get(at + 1).filter(|v| !v.is_empty()).map(PathBuf::from);
    }
    fleet_home().map(|h| h.join("_global"))
}

fn answer(a: &fleetd_infra::duty::CliAnswer, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    for line in &a.lines {
        let _ = writeln!(out, "{line}");
    }
    for note in &a.notes {
        let _ = writeln!(err, "{note}");
    }
    a.rc
}

fn fabd_node(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_fab::fabd_node::tick_main(args, out, err)
}

// A cold check holds both trees and their verdict caches. Keep one such heap per front,
// only for the duration of the check. Use the running image even across a release swap.
const CHECK_WORKER: &str = "--export-check-worker";
static CHECK_SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn check_slice_config(global: &Path) -> (String, fleetd_infra::child::CheckSlicePolicy) {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let product = Product::fleet(global, None, Catalog::shipped_fleet_arc());
    let get = |key: &str| {
        product
            .lookup(key, None)
            .and_then(|(v, _)| serde_json::from_str::<Value>(&fleetd_infra::pyjson::dumps(&v)).ok())
            .unwrap_or(Value::Null)
    };
    let slice = fleetd_infra::settings_read::off_if_unread(
        get("fleetd.check_slice").as_str().map(str::to_owned),
    )
    .trim()
    .to_string();
    let policy = fleetd_infra::child::CheckSlicePolicy::from_options(None, None, None, None);
    (slice, policy)
}

pub(crate) fn export_check(global: &Path, args: &[String], left: Duration) -> Value {
    let exe = match fleetd_seats::duty::running_image() {
        Ok(p) => p,
        Err(_) => {
            let report = json!({"ok":false, "unmeasured":"export check could not locate executable"});
            return fleetd_infra::duty::CliAnswer::out(2, vec![report.to_string()]).to_value();
        }
    };
    let (slice, policy) = check_slice_config(global);
    let mut argv: Vec<std::ffi::OsString> = vec!["tick".into(), "release".into(), CHECK_WORKER.into()];
    argv.extend(args.iter().map(std::ffi::OsString::from));
    let env = [(std::ffi::OsString::from("FLEETD_STATE_ROOT"), global.as_os_str().to_os_string())];
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    run_check_inner(exe.as_os_str(), &argv, &cwd, &env, &slice, policy, left, true)
}

#[cfg(test)]
fn run_check(program: &std::ffi::OsStr, args: &[std::ffi::OsString], left: Duration) -> Value {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    run_check_inner(program, args, &cwd, &[], "", fleetd_infra::child::CheckSlicePolicy::default(), left, false)
}

#[allow(clippy::too_many_arguments)]
fn run_check_inner(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
    cwd: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    slice: &str,
    policy: fleetd_infra::child::CheckSlicePolicy,
    left: Duration,
    self_exec: bool,
) -> Value {
    let unmeasured = |why: &str| {
        let report = json!({"ok":false, "unmeasured":why});
        fleetd_infra::duty::CliAnswer::out(2, vec![report.to_string()]).to_value()
    };
    let Ok(_slot) = CHECK_SLOT.try_lock() else { return unmeasured("export check busy"); };
    // Leave time to reap the worker and send the refusal before the handler deadline.
    let budget = left.mul_f64(0.95);
    if budget.is_zero() { return unmeasured("export check timed out"); }
    let cap = crate::settings::MAX_WIRE_FRAME_BYTES as usize;
    // The first worker hashes its running image. Keep only that digest, not its tree or
    // verdicts. This relay dies with the front, including on a release handover.
    static IMAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let input = IMAGE.get().filter(|_| self_exec).map(String::as_bytes);
    let opts = fleetd_infra::child::CheckSliceOpts {
        slice,
        label: "tick-release-export-check",
        cwd,
        env: fleetd_infra::child::IsolatedEnv::InheritWith(env),
        stdin: input,
        timeout: budget,
        cap: cap + 1,
        policy,
    };
    let Ok(child) = fleetd_infra::child::capped_in_slice(program, args, &opts) else {
        return unmeasured("export check could not start");
    };
    if !child.finished() { return unmeasured("export check timed out"); }
    if !child.ok() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        let why = match child.status {
            Some(s) => match s.code() {
                Some(code) => format!("export check worker failed (exit {code})"),
                None => {
                    #[cfg(unix)]
                    let sig = s.signal();
                    #[cfg(not(unix))]
                    let sig: Option<i32> = None;
                    match sig {
                        Some(n) => format!("export check worker failed (signal {n})"),
                        None => "export check worker failed (unknown status)".to_owned(),
                    }
                }
            },
            None => "export check worker failed (no status)".to_owned(),
        };
        return unmeasured(&why);
    }
    if child.out.len() > cap {
        return unmeasured("export check worker output exceeded frame limit");
    }
    match serde_json::from_slice::<Value>(&child.out) {
        Ok(mut v) if v["rc"].is_i64() && v["lines"].is_array() && v["notes"].is_array() => {
            if let Some(Value::String(image)) = v.as_object_mut().and_then(|o| o.remove("worker_image")) {
                if self_exec && image.len() == 64 && fleetd_infra::crypto::hex_decode_lower(&image).is_some() {
                    let _ = IMAGE.get_or_init(|| image);
                }
            }
            v
        },
        _ => unmeasured("export check worker returned no complete answer"),
    }
}

fn release(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let worker = args.first().is_some_and(|arg| arg == CHECK_WORKER);
    let (args, root) = if worker {
        if !fleetd_release::duty::is_export_check(&args[1..]) { return 2; }
        fleetd_release::export::inherit_checked_image(|words| matches!(
            crate::invocation::parse(words, crate::listen::state_root_from_env),
            crate::invocation::Invocation::Serve(_)
        ));
        (&args[1..], crate::listen::global_dir_from_env().ok())
    } else {
        (args, global_dir(args))
    };
    let Some(global) = root else {
        let _ = writeln!(err, "fab release: no fleet home: set FLEET_HOME");
        return 2;
    };
    let Some(now) = fleetd_release::now_epoch_secs() else {
        let _ = writeln!(err, "fab release: the wall clock reads no UTC instant");
        return 1;
    };
    if args.first().map(String::as_str) == Some("follow")
        && (args.get(1).is_some_and(|a| a == "lag") || is_row_verb(args) || args.iter().any(|a| a == "--break-glass" || a == "--take-back")
            || args.windows(2).any(|w| w[0] == "--channel" && fleetd_release::argv::is_channel_word(&w[1], &fleetd_release::release_follower::channel(&global))))
    {
        return run_release_follower(&global, args, now, out, err);
    }
    let mut settings = fleetd_release::ReleaseSettings::with_estate_root(
        fleetd_release::duty::estate_root_for_global(&global),
    );
    settings.door.fleet_settings_path = global.join("settings.json").display().to_string();
    settings.global_root = Some(global.clone());
    // Only a pass's own unit starts the proofs a release is owed: one served by the front or typed by hand starts none.
    settings.launch = fleetd_release::proofs::Launch::of_unit(args, fleetd_release::release_follow_watch::self_unit().as_deref());
    let mut words = vec!["release".to_string()];
    words.extend(args.iter().cloned());
    use fleetd_release::argv::ParsedReleaseCommand as Cmd;
    let parsed = fleetd_release::argv::parse_release_argv(args);
    let (glass, back) = (matches!(parsed, Ok(Cmd::FollowBreakGlass(_))), matches!(parsed, Ok(Cmd::FollowHandRollback { .. } | Cmd::DoorHandRollback { .. })));
    let proof = (glass || back).then(|| proved_offline(&global.join("fleetd-front"), key_file().as_deref())
        .map(|caller| Proof { caller, by: "offline: read from the identity store, no front asked".to_owned() }));
    match &proof {
        Some(Err(why)) if glass => { let _ = writeln!(err, "{}", unproved_break_glass(&global, args, why)); return 1; }
        Some(Err(why)) => { let _ = writeln!(err, "fab release: the rollback's name is recorded as given, not proved: {why}"); }
        _ => {}
    }
    let proof = proof.and_then(Result::ok);
    let reply = fleetd_release::duty::serve_release_argv_as(&settings, &words, now, proof.as_ref());
    if worker {
        // The child exit witnesses complete delivery, not a green scan. Preserve the exact
        // CLI answer (including nonzero status and multiline notes) for the signed caller.
        let mut answer = reply.to_value();
        if let Some(image) = fleetd_release::export::checked_image() {
            answer["worker_image"] = json!(image);
            let Ok(bytes) = serde_json::to_vec(&answer) else { return 1 };
            if bytes.len() <= crate::settings::MAX_WIRE_FRAME_BYTES as usize {
                return i32::from(out.write_all(&bytes).is_err());
            }
            // Never turn a complete near-limit answer into a refusal for an optional hint.
        }
        return i32::from(serde_json::to_writer(out, &reply.to_value()).is_err());
    }
    let mut rc = answer(&reply, out, err);
    if args == ["proofs"] {
        tell_proofs(&global, now, err);
    }
    // The daily proxy-usage ledger trim moved out of the front's resident gc loop into this timer (`fleet-release-gc`
    // runs `tick release door gc --scheduled` every hour): it keeps the lock only for the rows appended since its first
    // read and carries its own `proxy-usage-trim` step in `gcloop-rs.json`, reported by `fleet gc --status`.
    let is_door_gc = args.first().map(String::as_str) == Some("door") && args.get(1).map(String::as_str) == Some("gc");
    if is_door_gc && args.iter().all(|a| !matches!(a.as_str(), "--channel" | "--expected-front" | "--reason" | "--target")) {
        let dry = args.iter().any(|a| a == "--dry-run");
        let explicit_apply = args.iter().any(|a| a == "--apply");
        let scheduled = args.iter().any(|a| a == "--scheduled");
        let auto = setting(&global, "door.gc_auto_apply") == serde_json::Value::Bool(true);
        // A refused door gc (corrupt settings, usage) reports only: never trim on a pass that could not read its settings.
        let apply = rc == 0 && !dry && (explicit_apply || !scheduled || auto);
        let state_root = crate::listen::state_root_from_env().unwrap_or_else(|_| global.join(crate::listen::DEFAULT_ROOT_DIR));
        let now_f = now as f64;
        let got = fleetd_housekeeping::gc_retain::trim_proxy_usage_tick(&global, &state_root, now_f, apply);
        for line in &got.lines {
            let _ = writeln!(out, "{line}");
        }
        if got.error.is_some() && rc == 0 {
            rc = 1;
        }
    }
    rc
}

const CURRENT_FOLLOW_USAGE: &str = "usage: fleetd tick release follow [run [--timer] | install | status | units [--dry-run] | seat-config [--state-root DIR] | flip-units [--state-root DIR]] --channel current\n       fleetd tick release follow lag --channel current --timer\n       fleetd tick release follow --take-back SHA --actor NAME --reason TEXT\n       fleetd tick release follow not-without BAD [--cure SHA] | needs CURE | drop-row SHA, each with --actor NAME --reason TEXT, the first two [--ttl SECS]; a not-without for the release being switched takes it back and says so: --take-back BAD";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FollowSubcmd {
    Run,
    /// Ask for the live release under its watch to be taken back.
    TakeBack,
    /// A row of what may not go live: say one, or take one away.
    Rows,
    Install,
    Status,
    Lag,
    /// Render the follower's and the route timers' units from the release `live` names, with no flip.
    Units { dry_run: bool },
    /// Converge every seat's home with this release's own code and culture (a green flip's last step, run by the follower
    /// as a child of the release it selected).
    SeatConfig,
    /// Render the follower's units with this release's own code (a green flip's step, run by the follower as a child of
    /// the release it selected).
    FlipUnits,
}

fn is_row_verb(args: &[String]) -> bool { args.get(1).is_some_and(|a| matches!(a.as_str(), "not-without" | "needs" | "drop-row")) }

/// `follow not-without BAD [--cure SHA] [--take-back BAD]`, `follow needs CURE` and `follow drop-row SHA`: the outer error is a wrong word, the inner one a refusal.
fn follow_rows(global: &Path, s: &fleetd_release::release_follower::ReleaseFollowerSettings, host: &mut dyn fleetd_release::release_follower::Host, args: &[String], now: u64) -> Result<Result<String, String>, String> {
    use fleetd_release::release_follow_rows::{drop_row, record, takes_back, Ask};
    let (verb, mut ask, mut sha, mut meant) = (args[1].as_str(), Ask::default(), None, "");
    let mut cut: Option<(u64, u64)> = None;
    let mut words = args[2..].iter().map(String::as_str);
    while let Some(word) = words.next() {
        let mut value = || words.next().filter(|v| !v.starts_with("--")).ok_or_else(|| format!("{word} needs a value"));
        match word {
            "--channel" => { let named = value()?; if !fleetd_release::argv::is_channel_word(named, &s.channel) { return Err(format!("expected --channel {}, got {named}", s.channel)); } }
            "--actor" => ask.actor = value()?,
            "--reason" => ask.reason = value()?,
            "--cure" if verb == "not-without" => ask.cure = Some(value()?),
            "--take-back" if verb == "not-without" => meant = value()?,
            // A wish over the most a row may ask for is CUT to it and the answer says so, never refused: the ceiling
            // belongs to the row itself (TTL_BOUNDS_S), the same shape as `fab work claim --ttl` (work.rs ttl_capped).
            "--ttl" if verb != "drop-row" => { let v = value()?; let (want, most) = (v.parse::<u64>().map_err(|_| format!("--ttl takes seconds, not {v}"))?, *fleetd_release::release_follow_rows::TTL_BOUNDS_S.end()); if want > most { cut = Some((want, most)); ask.ttl_s = Some(most); } else { ask.ttl_s = Some(want); } }
            _ if !word.starts_with("--") && sha.is_none() => sha = Some(word),
            _ => return Err(format!("unknown word for {verb}: {word}")),
        }
    }
    let sha = sha.ok_or_else(|| format!("{verb} names one commit"))?;
    if let Some(why) = fleetd_release::follow::typed_owner(global, ask.actor) { return Ok(Err(why)); }
    if verb == "not-without" {
        if let Some((trial, said)) = takes_back(s, host, sha, ask.cure, now).filter(|(trial, _)| meant.len() < 7 || !trial.starts_with(&meant.to_ascii_lowercase())) {
            return Ok(Err(format!("{said}. If that is meant, give the same command again with --take-back {trial:.12}")));
        }
    }
    let said = match verb {
        "drop-row" => drop_row(s, sha, ask.actor, ask.reason, now),
        "needs" => record(s, host, &Ask { cure: Some(sha), ..ask }, now),
        _ => record(s, host, &Ask { bad: Some(sha), ..ask }, now),
    };
    match said {
        Ok(line) => Ok(Ok(match cut {
            Some((want, most)) => format!("{line} (NOTE --ttl {want} s is over the {most} s most a row may ask for, so it is cut to {most} s and the row ends then)"),
            None => line,
        })),
        Err(why) => Err(why),
    }
}

fn parse_follow_words(args: &[String], channel: &str) -> Result<FollowSubcmd, String> {
    let ours = |word: &str| fleetd_release::argv::is_channel_word(word, channel);
    if is_row_verb(args) { return Ok(FollowSubcmd::Rows); }
    let rest = args.get(1..).unwrap_or(&[]);
    let mut positional: Vec<&str> = Vec::new();
    let mut saw_timer = false;
    let mut saw_breakglass = false;
    let mut saw_breakglass_word = false;
    let mut saw_take_back = false;
    let mut saw_ttl = false;
    let mut saw_dry_run = false;
    let mut saw_state_root = false;
    let mut saw_json = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--channel" => match rest.get(i + 1).map(String::as_str) {
                Some(word) if ours(word) => i += 2,
                other => return Err(format!("expected --channel {channel}, got {}", other.unwrap_or("<missing>"))),
            },
            "--timer" => {
                saw_timer = true;
                i += 1;
            }
            "--dry-run" => {
                saw_dry_run = true;
                i += 1;
            }
            // The estate the caller names (`global_dir` reads it), never the one this process's environment does.
            "--state-root" => {
                saw_state_root = true;
                i += 2;
            }
            // main's --break-glass SHA --actor NAME --reason TEXT [--ttl SECS]: validated by parse_release_argv in the run arm.
            // --take-back SHA --actor NAME --reason TEXT: read by the same arm's own words.
            "--now" => {
                saw_ttl = true;
                saw_breakglass_word = true;
                i += 1;
            }
            "--json" => {
                saw_json = true;
                i += 1;
            }
            flag @ ("--break-glass" | "--take-back" | "--actor" | "--reason" | "--ttl") => {
                saw_breakglass |= flag == "--break-glass";
                saw_take_back |= flag == "--take-back";
                saw_ttl |= flag == "--ttl";
                saw_breakglass_word = true;
                i += 2;
            }
            other => {
                positional.push(other);
                i += 1;
            }
        }
    }
    if saw_json && positional.as_slice() != ["status"] {
        let what = if positional.is_empty() { "this call".to_string() } else { positional.join(" ") };
        return Err(format!(
            "{what} --json: {what} answers one line and prints nothing as data. Read the follower's whole record as JSON with \u{60}fab release follow status --json\u{60}"
        ));
    }
    if saw_take_back {
        if saw_breakglass || saw_timer || saw_dry_run || saw_ttl || !positional.is_empty() { return Err("--take-back SHA goes with --actor NAME and --reason TEXT alone".to_owned()); }
        return Ok(FollowSubcmd::TakeBack);
    }
    if saw_breakglass_word && !saw_breakglass {
        return Err("--actor and --reason go with --break-glass SHA or --take-back SHA, --ttl with --break-glass".to_owned());
    }
    if saw_dry_run && positional.as_slice() != ["units"] {
        return Err("--dry-run goes with units".to_owned());
    }
    if saw_state_root && !matches!(positional.as_slice(), ["seat-config"] | ["flip-units"]) {
        return Err("--state-root goes with seat-config or flip-units".to_owned());
    }
    match positional.as_slice() {
        ["units"] if !saw_timer && !saw_breakglass_word => Ok(FollowSubcmd::Units { dry_run: saw_dry_run }),
        ["units"] => Err("units takes no --timer or --break-glass".to_owned()),
        ["seat-config"] if !saw_timer && !saw_breakglass_word => Ok(FollowSubcmd::SeatConfig),
        ["seat-config"] => Err("seat-config takes no --timer or --break-glass".to_owned()),
        ["flip-units"] if !saw_timer && !saw_breakglass_word => Ok(FollowSubcmd::FlipUnits),
        ["flip-units"] => Err("flip-units takes no --timer or --break-glass".to_owned()),
        ["lag"] if matches!(args, [follow, lag, flag, word, timer] if follow == "follow" && lag == "lag" && flag == "--channel" && ours(word) && timer == "--timer") => Ok(FollowSubcmd::Lag),
        ["lag"] => Err(format!("lag requires exactly --channel {channel} --timer")),
        [] | ["run"] if saw_timer || saw_breakglass => Ok(FollowSubcmd::Run),
        [] | ["run"] => Err(format!("the pass runs in its unit, whose journal is the record of what went live: systemctl --user start {}.service", fleetd_release::release_follower::unit_base(channel))),
        ["install"] if !saw_timer && !saw_breakglass => Ok(FollowSubcmd::Install),
        ["status"] if !saw_timer && !saw_breakglass_word => Ok(FollowSubcmd::Status),
        ["status"] => Err("status takes no --timer or --break-glass".to_owned()),
        ["install"] if saw_breakglass => Err("install does not accept --break-glass".to_owned()),
        ["install"] => Err("install does not accept --timer".to_owned()),
        _ => Err(format!("unknown subcommand or argument: {}", positional.join(" "))),
    }
}

fn install_release_follower(
    s: &fleetd_release::release_follower::ReleaseFollowerSettings,
    release: &Path,
    host: &mut dyn fleetd_release::release_follower::Host,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    // Bound under follow.lock before anything is written or enabled: the exact serving tree of the configured estate,
    // the release the front runs, certified for seats (release_follower::install).
    match fleetd_release::release_follower::install(s, host, release) {
        Ok(line) => {
            let _ = writeln!(out, "fab release follow: {line}");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "fab release follow install: {e}");
            1
        }
    }
}

/// The follower's settings (`release.follow.*`), for its two timers, its verbs and the console's Break glass press.
pub(crate) fn follower_settings(global: &Path, now: u64) -> fleetd_release::release_follower::ReleaseFollowerSettings {
    follower_settings_in(global, fab_home(), now)
}

/// [follower_settings] under the fab home a composed front was given.
pub(crate) fn follower_settings_in(global: &Path, fab: Option<PathBuf>, now: u64) -> fleetd_release::release_follower::ReleaseFollowerSettings {
    use fleetd_release::release_follower;
    let num = |k: &str, d: u64| setting(global, k).as_u64().unwrap_or(d);
    let text = |k: &str, d: &str| setting(global, k).as_str().unwrap_or(d).to_string();
    let unit_dir = expand("~/.config/systemd/user", global);
    let repo = expand(&text("release.follow.repo", ""), global);
    let mut lag = release_follower::lag_page(fab.clone().as_deref(), global);
    // The land service's own answer to who leads this land. Both settings that name a seat ship empty, so a page that read
    // them alone reached nobody on an install that set neither.
    let lead = global.parent().zip(fab.clone()).and_then(|(fleet, fab)| fleetd_gates::land::lead::land_lead(fleet, &fab, &repo, now as f64));
    let project_room = global.parent().zip(fab.clone())
        .and_then(|(fleet, fab)| fleetd_gates::land::lead::room_of(fleet, &fab, &repo).ok())
        .unwrap_or_default();
    let page_seat = lead.map_or_else(|| lag.seat.clone(), |(seat, _)| seat);
    if lag.seat.is_empty() { lag.seat = page_seat.clone(); }
    // The seat that holds the release takes both pages while it can answer.
    let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let chat = crate::settings::Settings::load(global).map(|s| root.join(s.chat_dir)).unwrap_or_else(|_| root.join("chat"));
    let duties = fleetd_bones::holder::Duties::new(global, crate::away(global, &chat), crate::keeper(global));
    let ask = |lead: String| duties.ask("layer:live", || Some(lead)).map_or_else(Default::default, |a| (a.seat, a.why.unwrap_or_default()));
    let (page_seat, _) = ask(page_seat);
    (lag.seat, lag.why) = ask(std::mem::take(&mut lag.seat));
    let folder = global.join(fleetd_land::lands::FOLDER);
    let land_settings = fleetd_land::lands::settings_of(&folder, &fleetd_gates::land::shared::project_identity(&repo)).unwrap_or(folder);
    release_follower::ReleaseFollowerSettings {
        enabled: setting(global, "release.follow.enabled").as_bool().unwrap_or(true)
            && fleetd_infra::parts::watch_releases(setting(global, fleetd_infra::parts::RELEASE).as_str()),
        estate_root: release_follower::estate_root(global),
        repo,
        front_unit: text("release.follow.front_unit", ""),
        channel: release_follower::channel(global),
        scratch: expand(&text("release.follow.scratch", "{global}/.state/release-follow-current"), global),
        unit_dir,
        route_unit_global: Some(global.to_path_buf()),
        min_behind: 1,
        quiet_s: num("release.follow.quiet_s", 1100),
        min_interval_s: 600,
        flip_at_behind: 50,
        quiet_start: String::new(),
        quiet_end: String::new(),
        canary_s: 300,
        land_settings,
        breakglass_ttl_s: 7200,
        client_root: expand("~/.local/state/current-land/prior-client", global),
        hub_bin_dir: expand("~/.local/bin", global),
        hub_bin_names: ["fleet", "lab", "fab"].map(str::to_owned).to_vec(),
        hook_sock: expand(&text("release.follow.hook_sock", "{global}/fleetd-front/run/fleetd-seat.sock"), global),
        front_state_root: global.join("fleetd-front"),
        watch: fleetd_release::release_follow_watch::WatchSettings {
            window_s: 1500,
            whole_every_s: 21_600,
            revert: setting(global, "release.follow.watch_revert").as_bool().unwrap_or(true),
            cores_max: 0.8,
            sustain_s: 600,
            warm_s: 420,
            cost: fleetd_release::release_follow_watch::CostBars {
                x: 1.5,
                min_calls: fleetd_release::release_follow_watch::CostBars::MIN_CALLS,
                min_cores: setting(global, "release.follow.watch_cost_min_cores").as_f64().unwrap_or(0.05),
                ceiling: 4.0,
            },
            baseline_s: 60,
            unanswered_ticks: 2,
            look_board: (setting(global, "sensors.enabled") != false).then(|| fleetd_bones::sensors::board_path(global)),
            board_age_s: 180,
            board_page_s: 300,
            callers: Some(crate::recorder::Paths::for_front(global, global).folder.join(fleetd_release::release_follow_callers::TABLE)),
            unit_cores_max: 0.8,
            unit_sustain_s: 300,
            unit_warm_s: 420,
            unit_crashes: 1,
            answer_samples: 3,
            answer_sample_s: 60,
            answer_min_calls: 100,
            answer_x: 2.0,
            answer_points: 5.0,
            answer_unanswered_per_min: 3.0,
            health: fleetd_release::release_follow_watch::HealthBars::default(),
            notice_room: text("release.follow.notice_room", "release"),
            own_unit: fleetd_release::release_follow_watch::self_unit(),
            unit_map: Some(global.join(fleetd_release::units::UnitsSettings::DEFAULT_IDENTITY_STORE_FILE)),
        },
        prebuild_during_watch: setting(global, "release.follow.prebuild_during_watch").as_bool().unwrap_or(true),
        listed_reach_s: 0,
        stop_reds: 5,
        stop_new_reds: 1,
        stop_reds_heads: 40,
        build_min_cores: release_follower::BUILD_MIN_CORES_DEFAULT,
        build_strict: release_follower::BUILD_STRICT_DEFAULT.to_owned(),
        build_priority: text("release.follow.build_priority", release_follower::BUILD_PRIORITY_DEFAULT),
        build_avoid_hosts: String::new(),
        build_min_core_speed: release_follower::build_min_core_speed(fab.clone().as_deref(), global),
        lag,
        hook_homes: Some(global.to_path_buf()),
        page_seat,
        project_room,
        cost_cleanroom: true,
        hold_rehearsal_s: 7200,
        outputs: fleetd_release::release_follow_outputs::OutputsSettings {
            keep: fleetd_release::release_follow_outputs::OutputsSettings::DEFAULT_KEEP as usize,
            per_tick: usize::try_from(num("release.follow.drop_outputs_per_tick", 0)).unwrap_or(0),
        },
        release_proof_per_day: 100,
        ready_every_s: num("release.follow.ready_every_s", 0),
        fab_home: fab.clone(),
    }
}

fn run_release_follower(global: &Path, args: &[String], now: u64, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use fleetd_release::release_follower;
    let subcmd = match parse_follow_words(args, &release_follower::channel(global)) {
        Ok(cmd) => cmd,
        Err(why) => {
            let _ = writeln!(err, "fab release follow: {why}\n{CURRENT_FOLLOW_USAGE}");
            return 2;
        }
    };
    let s = follower_settings(global, now);
    let lag_page = |to: &str, text: &str, key: &str| release_lag_page(global, &s.front_state_root, to, text, key);
    let room_post = |room: &str, text: &str, key: &str| release_room_post(global, &s.front_state_root, room, text, key);
    let host = |timeout_s| TickHost { real: release_follower::RealHost { timeout_s, lag_page: &lag_page }, room_post: &room_post };
    match subcmd {
        FollowSubcmd::Lag => match release_follower::run_lag_tick(&s, &mut host(120), now) {
            Ok(line) => {
                let _ = writeln!(out, "fab release follow lag: {line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow lag: {e}");
                1
            }
        },
        FollowSubcmd::Units { dry_run } => match release_follower::rerender_units(&s, &mut host(120), now, dry_run) {
            Ok(line) => {
                let _ = writeln!(out, "fab release follow units: {line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow units: {e}");
                1
            }
        },
        FollowSubcmd::SeatConfig => match seat_config(&s, global) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow seat-config: {e}");
                1
            }
        },
        FollowSubcmd::FlipUnits => match flip_units(&s, &mut host(120), now) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow flip-units: {e}");
                1
            }
        },
        // What the follower last did and its release-lag reading (release_follower::status), as JSON.
        FollowSubcmd::Status => match release_follower::status(&s, now) {
            Ok(doc) => {
                let _ = writeln!(out, "{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow status: {e}");
                1
            }
        },
        FollowSubcmd::Install => {
            let release = match std::env::current_exe().map(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf)) {
                Ok(Some(r)) => r,
                Ok(None) | Err(_) => {
                    let _ = writeln!(err, "fab release follow install: this binary is not in a release's bin/");
                    return 1;
                }
            };
            install_release_follower(&s, &release, &mut host(120), out, err)
        }
        FollowSubcmd::Rows => match follow_rows(global, &s, &mut host(120), args, now) {
            Ok(Ok(line)) => { let _ = writeln!(out, "fab release follow: {line}"); 0 }
            Ok(Err(why)) => { let _ = writeln!(err, "fab release follow: nothing recorded: {why}"); 1 }
            Err(why) => { let _ = writeln!(err, "fab release follow: {why}\n{CURRENT_FOLLOW_USAGE}"); 2 }
        },
        FollowSubcmd::TakeBack => {
            let word = |flag: &str| args.windows(2).find(|w| w[0] == flag).map_or("", |w| w[1].as_str());
            let said = crate::break_glass::take_back(global, &s, &mut host(60), [word("--take-back"), word("--actor"), word("--reason")], now);
            match said {
                Ok((started, line)) => { let _ = writeln!(out, "fab release follow: {line}"); i32::from(!started) }
                Err(why) => { let _ = writeln!(err, "fab release follow: nothing recorded: {why}"); 1 }
            }
        }
        FollowSubcmd::Run => {
            // An ask by name is the verb's: a row for the follower, whose own unit deploys it, never this process.
            if args.iter().any(|a| a == "--break-glass") {
                return match fleetd_release::argv::parse_release_argv_for(args, &s.channel) {
                    Ok(cmd) => {
                        let said = crate::break_glass::words(global, &cmd, None, now);
                        for line in &said.lines { let _ = writeln!(out, "{line}"); }
                        for note in &said.notes { let _ = writeln!(err, "{note}"); }
                        said.rc
                    }
                    Err(e) => { let _ = writeln!(err, "fab release follow: {e}"); 2 }
                };
            }
            follow_pass(&s, &mut host(5400), now, out, err)
        }
    }
}

/// The pass that may put a release live, in the follower's own unit alone: `--timer` is only a word, and a pass run with it by
/// hand deployed with nothing of it in the unit's journal, the record of what was live.
fn follow_pass(s: &fleetd_release::release_follower::ReleaseFollowerSettings, host: &mut dyn fleetd_release::release_follower::Host, now: u64, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let unit = format!("{}.service", fleetd_release::release_follower::unit_base(&s.channel));
    if s.watch.own_unit.as_deref() != Some(unit.as_str()) {
        let here = s.watch.own_unit.as_deref().unwrap_or("no unit");
        let _ = writeln!(err, "fab release follow: this process is in {here}, and the pass runs in its unit, whose journal is the record of what went live: systemctl --user start {unit}. Nothing was looked at. To ask for one release by name: fab release follow --break-glass SHA --actor NAME --reason TEXT");
        return 2;
    }
    if let Err(e) = std::fs::create_dir_all(&s.scratch) {
        let _ = writeln!(err, "fab release follow: {}: {e}", s.scratch.display());
        return 1;
    }
    match fleetd_release::release_follower::run_tick(s, host, now) {
        Ok(line) => {
            let _ = writeln!(out, "fab release follow: {line}");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "fab release follow: {e}");
            1
        }
    }
}

/// Who runs this verb, as the front proves it: the live release's client asks `session.whoami` with the key this process
/// was given (FLEETD_KEY_FILE). Err: the front answered nobody, and what was said.
pub(crate) fn proved_by_front(s: &fleetd_release::release_follower::ReleaseFollowerSettings, host: &mut dyn fleetd_release::release_follower::Host) -> Result<Proof, String> {
    use fleetd_release::release_follower::{CLIENT_REL, LIVE_LINK};
    let client = s.estate_root.join(LIVE_LINK).join(CLIENT_REL);
    let argv = [client.display().to_string(), "session-whoami".to_owned(), "--sock".to_owned(), s.hook_sock.display().to_string()];
    let (rc, said) = host.run(&argv, &s.estate_root);
    said.lines().filter(|_| rc == 0)
        .find_map(|l| Proof::of_call(serde_json::from_str::<serde_json::Value>(l).ok().as_ref()).filter(|p| p.caller.principal_id.is_some()))
        .ok_or_else(|| {
            let line: String = said.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no answer").chars().take(200).collect();
            format!("the front proved nobody ({line})")
        })
}

/// The key this process was given, as every client of the front reads it.
pub(crate) fn key_file() -> Option<PathBuf> { std::env::var_os("FLEETD_KEY_FILE").filter(|v| !v.is_empty()).map(PathBuf::from) }

pub(crate) fn proved_offline(state_root: &Path, key_file: Option<&Path>) -> Result<fleetd_infra::breakglass::CallerContext, String> {
    use fleetd_seats::identity::{check_private, proof_message, store::shared::live_key_ro, SeatKey};
    let path = key_file.ok_or("no key to prove offline: FLEETD_KEY_FILE names none")?;
    check_private(path, "the key file").map_err(|e| e.to_string())?;
    let key = SeatKey::load(path).map_err(|e| e.to_string())?;
    let nonce = fleetd_infra::crypto::random_bytes::<16>().map_err(|e| format!("no challenge: {e}"))?;
    let asked = proof_message("offline", &fleetd_infra::crypto::hex_encode(&nonce), key.public_hex());
    if !SeatKey::verify(key.public_hex(), &key.sign(&asked), &asked) {
        return Err("the key file's two halves are not one key".to_owned());
    }
    let row = live_key_ro(state_root, key.public_hex()).map_err(|e| format!("the identity store did not read: {}", e.text()))?
        .ok_or("the key is enrolled to nobody, or was revoked")?;
    Ok(fleetd_infra::breakglass::CallerContext { name: row.label.unwrap_or_default(), principal_id: row.principal_id, seated: row.seat_id.is_some(),
        public_key_hex: Some(key.public_hex().to_owned()) })
}

/// The refusal of a break glass nobody is proved for, with the command the owner runs by hand. It leaves the key for him to
/// fill in: every seat runs as his user, so a line that named his key file would admit whoever pasted it, as him.
fn unproved_break_glass(global: &Path, args: &[String], why: &str) -> String {
    use fleetd_seats::recipe::{join, quote};
    let owner = setting(global, "chat.owner_names").as_array().and_then(|a| a.first()?.as_str().map(str::to_owned)).unwrap_or_else(|| "OWNER".to_owned());
    let words: Vec<String> = args.iter().enumerate()
        .map(|(i, a)| if i > 0 && args[i - 1] == "--actor" { owner.clone() } else { a.clone() }).collect();
    let path = |p: PathBuf| quote(&p.display().to_string());
    format!("fab release follow --break-glass: refused - no proved identity: {why}; nothing was recorded. Only the integrator's seat or the owner may; a seat that is neither asks one of them and stops here. The owner runs it by hand, with his own key:\n  FLEETD_KEY_FILE=OWNER_KEY_FILE FLEET_HOME={} {} tick release {}",
        path(global.parent().unwrap_or(global).to_path_buf()),
        path(fleetd_release::release_follower::estate_root(global).join("live/bin/fleetd")), join(&words))
}

/// Every leg of the seat-config pass, in one line that names what it refused, from the release this binary is installed in.
/// The harness keys go last, after the writes to the same files. The follower that runs this holds follow.lock and has
/// moved `live` already, so it takes no lock, and a release `live` does not name is refused: run by hand, an older binary
/// would put its own culture into every home.
fn seat_config(s: &fleetd_release::release_follower::ReleaseFollowerSettings, global: &Path) -> Result<String, String> {
    let own = crate::phase::own_release_root().ok_or("this binary is not in a release's bin/; nothing rendered")?;
    let link = s.estate_root.join(fleetd_release::release_follower::LIVE_LINK);
    let live = std::fs::canonicalize(&link).map_err(|e| format!("{}: {e}; nothing rendered", link.display()))?;
    if live != own {
        return Err(format!("{} names {}, not this binary's release {}; nothing rendered", link.display(), live.display(), own.display()));
    }
    let begun = std::time::Instant::now();
    let homes = fleetd_seats::duty::converge_seat_config(global, &s.front_state_root, Some(&own));
    let keys = fleetd_seats::duty::converge_harness_keys(global, &s.front_state_root);
    // The running seats' own checkouts last, inside what is left of the time the follower gives this pass.
    let settings = crate::settings::Settings::load(global).map_err(|e| e.to_string())?;
    let limit = fleetd_release::release_follower::render_timeout_s(global);
    let tell = crate::landtell::bones(&s.front_state_root.join(settings.chat_dir), &s.front_state_root);
    let desks = fleetd_seats::duty::converge_desks(global, &s.front_state_root, &own.file_name().unwrap_or_default().to_string_lossy(), std::time::Duration::from_secs(limit).saturating_sub(begun.elapsed()), &tell);
    Ok(format!("{homes}; harness keys: {keys}; desks: {desks}"))
}

/// The flip's unit render, from the release this binary is installed in: only the release `live` names renders, so run
/// by hand an older binary cannot write its own units over the serving release's (a rollback's put-back release renders
/// its own, which is correct). The follower that spawned this holds follow.lock and takes no lock here.
fn flip_units(s: &fleetd_release::release_follower::ReleaseFollowerSettings, host: &mut dyn fleetd_release::release_follower::Host, now: u64) -> Result<String, String> {
    let own = crate::phase::own_release_root().ok_or("this binary is not in a release's bin/; nothing rendered")?;
    let link = s.estate_root.join(fleetd_release::release_follower::LIVE_LINK);
    let live = std::fs::canonicalize(&link).map_err(|e| format!("{}: {e}; nothing rendered", link.display()))?;
    if live != own {
        return Err(format!("{} names {}, not this binary's release {}; nothing rendered", link.display(), live.display(), own.display()));
    }
    fleetd_release::release_follower::flip_units(s, host, &own, &own, now)
}

/// Match the serving front's chat store, not the standalone ticks' global directory.
fn release_lag_page(global: &Path, root: &Path, to: &str, text: &str, key: &str) -> Result<(), String> {
    let settings = crate::settings::Settings::load(global).map_err(|e| e.to_string())?;
    crate::landtell::release_page(&root.join(settings.chat_dir), root, to, text, key)
}

fn release_room_post(global: &Path, root: &Path, room: &str, text: &str, key: &str) -> Result<(), String> {
    let settings = crate::settings::Settings::load(global).map_err(|e| e.to_string())?;
    crate::landtell::bones_room(&root.join(settings.chat_dir), root)(room, text, key)
}

/// The rows the release proofs owe the project's room (fleetd_release::proof_rows), posted as the follower posts its own.
/// One the room did not take is said, and the next pass posts it: its key lets it in once.
fn tell_proofs(global: &Path, now: u64, err: &mut dyn Write) {
    let s = follower_settings(global, now);
    let room = [&s.project_room, &s.watch.notice_room].into_iter().map(|r| r.trim()).find(|r| !r.is_empty()).unwrap_or("release");
    for row in fleetd_release::proof_rows::owed(global, &s.repo, now) {
        if let Err(why) = release_room_post(global, &s.front_state_root, room, &row.text, &row.key) {
            let _ = writeln!(err, "fab release proofs: the row for {room} did not post: {why}");
        }
    }
}

struct TickHost<'a> {
    real: fleetd_release::release_follower::RealHost<'a>,
    room_post: &'a dyn Fn(&str, &str, &str) -> Result<(), String>,
}

impl fleetd_release::release_follower::Host for TickHost<'_> {
    fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.real.run(argv, cwd) }
    fn run_fenced(&mut self, argv: &[String], cwd: &Path, lock: &fleetd_infra::fs::InheritedLock) -> (i32, String) { self.real.run_fenced(argv, cwd, lock) }
    fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &fleetd_infra::fs::InheritedLock, limit_s: u64) -> (i32, String) { self.real.run_fenced_within(argv, cwd, lock, limit_s) }
    fn sleep(&mut self, secs: u64) { self.real.sleep(secs); }
    fn page_lag(&mut self, recipient: &str, text: &str, key: &str) -> Result<(), String> { self.real.page_lag(recipient, text, key) }
    fn post_room(&mut self, room: &str, text: &str, key: &str) -> Result<(), String> { (self.room_post)(room, text, key) }
    fn front_stats(&mut self, sock: &Path) -> Result<Value, String> { self.real.front_stats(sock) }
    fn load_ratio(&mut self) -> Option<f64> { self.real.load_ratio() }
    fn schedule_wake(&mut self, delay_s: u64, unit: &str) -> Result<bool, String> { self.real.schedule_wake(delay_s, unit) }
    fn wake_when_built(&mut self, channel: &str, job: &str) -> Result<bool, String> { self.real.wake_when_built(channel, job) }
    fleetd_release::front_process!(real);
}

/// One machine row posted through the ONE canonical chat-store reader (`fleetd_chat::store::resolve_chat_store`):
/// resolves `<global>/fleetd-front/<fleetd.chat_dir>` when the front's state root exists (else `<global>/<fleetd.chat_dir>`),
/// signed by the machine key there when it has one. -> the row's id.
pub fn post_machine_row(global: &std::path::Path, room: &str, sender: &str, text: &str, key: Option<&str>) -> Result<Option<String>, String> {
    let store = fleetd_chat::store::resolve_chat_store(global, None);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    fleetd_chat::post::machine_row(&store, room, sender, text, seed.as_ref(), key)
        .map(|row| row.id)
        .map_err(|e| e.to_string())
}

fn offpeak(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_planner::offpeak::tick(args, out, err)
}

fn upstream_watch(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (rc, said, notes) = fleetd_housekeeping::upstream_watch::tick_main(
        args,
        fleet_home().map(|h| h.join("_global")),
        crate::listen::DEFAULT_ROOT_DIR,
        now,
        |global, room, text, key| post_machine_row(global, room, fleetd_housekeeping::upstream_watch::SENDER, text, Some(key)),
    );
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    rc
}

/// A JSON setting's string list (a catalog key holding an array of strings), empty for any other shape.
fn texts(v: Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn corpus(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let settings = |global: &std::path::Path| fleetd_seats::corpus::Settings {
        compare_buffer_bytes: 1 << 20,
        dedup_prefix: setting(global, "corpus.dedup_prefix").as_bool().unwrap_or(true),
        claude_cleanup_days: setting(global, "corpus.claude_cleanup_days").as_i64().unwrap_or(36500),
        claude_cleanup_named: setting_override(global, "corpus.claude_cleanup_days").is_some(),
        claude_config_globs: texts(setting(global, "corpus.claude_config_globs")),
        work_tmp: setting(global, "ram.work_tmp").as_str().filter(|t| !t.is_empty()).map(str::to_string),
    };
    let environ = |k: &str| std::env::var(k).ok();
    let rc = fleetd_seats::corpus::main(args, &environ, fleet_home(), &settings, None, now_f64(), out, err);
    // The nightly pass also checks the day's compactions, unit identities, keyed chat posts, and
    // owner-words completeness; what they find never changes the backup's own answer.
    if rc != 2 && !args.iter().any(|a| matches!(a.as_str(), "--dry" | "-h" | "--help")) {
        if let Some(global) = global_dir(args) {
            compaction_check(&global, now_f64(), out, err);
            unit_identity_check(&global, now_f64(), out, err);
            chat_key_audit(&global, now_f64(), out, err);
            owner_words_audit(&global, now_f64(), out, err);
        }
    }
    rc
}

fn compaction_check(global: &Path, now: f64, out: &mut dyn Write, err: &mut dyn Write) {
    use fleetd_hooks::powercompact::check;
    let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let fold = |key: &str| Some(setting(global, key)).filter(|v| !v.is_null());
    let tasks = || {
        let st = fleetd_tasks::settings::Settings::load(global).ok()?;
        let rows = fleetd_tasks::Tasks::open(global).union_rows(&st).ok()?;
        Some(rows.rows.values().map(|row| serde_json::Value::Object((**row).clone())).collect())
    };
    let Some(mut doc) = check::run(&root, global, &check::Knobs::of(&|key| setting(global, key)), &tasks, now) else { return };
    // Saved before anything is sent: a pass that dies while paging owes the pages, never the reading.
    let mut saved = check::save(&root, &doc);
    let _ = write!(out, "{}", check::report(&doc));
    let owed = doc["owed"].as_array().cloned().unwrap_or_default();
    if saved.is_ok() && !owed.is_empty() {
        let chat = crate::settings::Settings::load(global).ok().map(|s| root.join(s.chat_dir));
        let away = crate::away(global, chat.as_deref().unwrap_or(&root));
        let mut kept = Vec::new();
        for page in check::pages(&owed) {
            let seat = page.seat.as_str();
            let lead = || {
                let record = fleetd_seats::record::record_read(&root, seat).ok().flatten().unwrap_or_default();
                fleetd_seats::lead::candidates(global, chat.as_deref(), &record, &fold, now).into_iter().find(|lead| !lead.eq_ignore_ascii_case(seat))
            };
            let asked = match &page.class {
                None => fleetd_bones::holder::choose("its own compaction", Some(seat), &away, lead),
                Some(_) => fleetd_bones::holder::Duties::new(global, away.clone(), crate::keeper(global)).ask("layer:memory", lead),
            };
            let lines = page.lines().join("\n");
            let (key, body) = match &page.class {
                None => (
                    format!("compaction-check/{seat}/{}", page.fold),
                    format!("The daily compaction check: {seat} may owe the owner an answer or has a measured best wrong. Read each compaction below in its transcript and put it right.\n{lines}"),
                ),
                Some(class) => (
                    format!("compaction-check/{class}/{}", page.fold),
                    format!("The daily compaction check, class {class}: compactions may have lost something the owner or the work needs, at each agent below. Cure the class.\n{lines}"),
                ),
            };
            let sent = asked.ok_or_else(|| "no owner and no lead is named for it".to_owned()).and_then(|asked| release_lag_page(global, &root, &asked.seat, &fleetd_release::releaselag::render_page(&key, &asked.seat, &asked.say(&body)), &key));
            if let Err(why) = sent {
                let _ = writeln!(err, "compaction check: the page {key} did not send, kept for the next pass: {why}");
                kept.extend(page.owed);
            }
        }
        doc["owed"] = serde_json::Value::Array(kept);
        saved = check::save(&root, &doc);
    }
    if let Err(why) = saved {
        let _ = writeln!(err, "compaction check: its record did not write: {why}");
    }
}

fn unit_identity_check(global: &Path, now: f64, out: &mut dyn Write, err: &mut dyn Write) {
    let rows = match crate::unit_identity::daily(global) {
        Ok(rows) => rows,
        Err(why) => {
            let _ = writeln!(err, "unit identity check: the census did not run ({why})");
            return;
        }
    };
    unit_identity_apply(global, now, &rows, &crate::unit_identity::refused_calls, out, err);
}

fn unit_identity_cursor_key(row: &crate::unit_identity::DailyRow) -> String {
    if row.posts_in == row.unit {
        row.unit.clone()
    } else {
        format!("{}\t{}", row.unit, row.posts_in)
    }
}

const UNIT_IDENTITY_MAX_LINES: usize = 40;

/// {unit: refused calls} of the units asked about, or why they were not counted.
type RefusedCalls<'a> = &'a dyn Fn(&[&str]) -> Result<std::collections::BTreeMap<String, u64>, String>;

// writes: fleet's own
fn unit_identity_apply(
    global: &Path,
    now: f64,
    rows: &[crate::unit_identity::DailyRow],
    refused: RefusedCalls<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let cursor = global.join("unit-identity-named.json");
    if rows.is_empty() {
        let _ = std::fs::write(&cursor, serde_json::json!({"named": {}}).to_string());
        let _ = writeln!(out, "unit identity check: every posting unit proves a bound key.");
        return;
    }
    // Dedup: a unit named once is not named again until its fingerprint moves. Read the cursor (accepting both the
    // documented `{"named": {key: fp}}` shape and legacy flat `{key: fp}`), post ONE row for all newly-named units
    // (at most 40 lines inline, then "and N more, all in unit-identity-named.json"), and write back `{"named": kept}`
    // so the next pass names only what changed. Non-batch rows key by `unit`; batch rows with `posts_in != unit` key
    // by `unit\tposts_in` so multi-ExecStart units keep every target's fingerprint.
    // fail-open-allow: a missing or malformed cursor means nothing named yet; the pass posts every row.
    let named: serde_json::Map<String, Value> = std::fs::read_to_string(&cursor)
        .ok()
        .and_then(|b| serde_json::from_str::<Value>(&b).ok())
        .and_then(|doc| match doc {
            Value::Object(mut map) => match map.remove("named") {
                Some(Value::Object(inner)) => Some(inner),
                _ => Some(map),
            },
            _ => None,
        })
        .unwrap_or_default();
    let mut kept = serde_json::Map::<String, Value>::new();
    let mut check: Vec<(&crate::unit_identity::DailyRow, String, bool)> = Vec::new();
    for row in rows {
        let cursor_key = unit_identity_cursor_key(row);
        let prev = named
            .get(&cursor_key)
            .or_else(|| (row.posts_in != row.unit).then(|| named.get(&row.unit)).flatten())
            .and_then(Value::as_str);
        if prev == Some(row.fingerprint.as_str()) {
            kept.insert(cursor_key, Value::String(row.fingerprint.clone()));
            continue;
        }
        let noted = prev.is_some_and(|p| p.strip_prefix("note:") == Some(row.fingerprint.as_str()));
        kept.insert(cursor_key.clone(), Value::String(format!("note:{}", row.fingerprint)));
        check.push((row, cursor_key, noted));
    }
    let mut posted = 0usize;
    if !check.is_empty() {
        let asked: Vec<&str> = check.iter().map(|(row, _, _)| row.posts_in.as_str()).collect();
        let counted = refused(&asked);
        let calls = |row: &crate::unit_identity::DailyRow| {
            counted.as_ref().ok().map(|c| c.get(&row.posts_in).copied().unwrap_or(0))
        };
        // A unit already recorded as a silent note only wakes if a call has since been refused.
        let due: Vec<(&crate::unit_identity::DailyRow, String)> = check
            .into_iter()
            .filter(|(row, _, noted)| !*noted || calls(row) > Some(0))
            .map(|(row, ck, _)| (row, ck))
            .collect();
        let ring = !due.is_empty() && (counted.is_err() || due.iter().any(|(row, _)| calls(row) > Some(0)));
        if ring {
            // The units that need a key stand first, so the cap never drops one.
            let mut listed: Vec<&crate::unit_identity::DailyRow> = due.iter().map(|(row, _)| *row).collect();
            listed.sort_by_key(|row| std::cmp::Reverse(calls(row)));
            let days = crate::unit_identity::REFUSED_DAYS;
            let need = match &counted {
                Ok(_) => format!(
                    "{} had a call refused in the last {days} days and need a key",
                    listed.iter().filter(|row| calls(row) > Some(0)).count()
                ),
                Err(why) => format!("their refused calls were not counted ({why}), so which need a key is unknown"),
            };
            let mut lines = Vec::with_capacity(due.len().min(UNIT_IDENTITY_MAX_LINES) + 2);
            lines.push(format!(
                "The daily unit-identity check: {} unit(s) post with no bound key; {need}. A new key is a login and waits for the owner's own word: nobody enrols on this row.",
                due.len()
            ));
            for row in listed.iter().take(UNIT_IDENTITY_MAX_LINES) {
                lines.push(match calls(row) {
                    Some(0) => format!("- {}: a note, no key asked: no refused call in {days} days; {}", row.unit, row.why),
                    Some(n) => format!("- {}: {n} refused call(s) in {days} days: {} — after the owner's word: {}", row.unit, row.why, row.enrol),
                    None => format!("- {}: {}", row.unit, row.why),
                });
            }
            if due.len() > UNIT_IDENTITY_MAX_LINES {
                lines.push(format!(
                    "and {} more, all in unit-identity-named.json",
                    due.len() - UNIT_IDENTITY_MAX_LINES
                ));
            }
            let text = lines.join("\n");
            let digest = due
                .iter()
                .map(|(row, ck)| format!("{ck}={}", row.fingerprint))
                .collect::<Vec<_>>()
                .join(",");
            let key = format!("unit-identity-check/{}/{digest}", now as u64);
            match unit_identity_tell(global, &text, &key) {
                Ok(()) => {
                    posted = due.len();
                    for (row, ck) in &due {
                        if calls(row) != Some(0) {
                            kept.insert(ck.clone(), Value::String(row.fingerprint.clone()));
                        }
                    }
                }
                Err(why) => {
                    let _ = writeln!(
                        err,
                        "unit identity check: the row for {} unit(s) did not send, kept for the next pass: {why}",
                        due.len()
                    );
                    for (_, cursor_key) in &due {
                        kept.remove(cursor_key);
                    }
                }
            }
        }
    }
    // Write the cursor so the next pass names only what changed; when the row did not send, none of its units is kept.
    let _ = std::fs::write(&cursor, serde_json::json!({"named": kept}).to_string());
    let _ = writeln!(out, "unit identity check: named {posted} unit(s) with no bound key.");
}

/// One keyed machine row naming a unit with no bound key. A unit belongs to no project, so its row goes to
/// `seats.integrator_seat`'s DM lane — the catch-all an incident no project lead owns reaches — or, when the estate
/// names none, to `alerts`. -> the post's answer.
fn unit_identity_tell(global: &Path, text: &str, key: &str) -> Result<(), String> {
    let seat = setting(global, "seats.integrator_seat").as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let (room, text) = match seat {
        Some(seat) => (fleetd_chat::store::dm_room(&seat), fleetd_chat::store::address_dm_text(&seat, text)),
        None => ("alerts".to_owned(), text.to_owned()),
    };
    post_machine_row(global, &room, "unit-identity", &text, Some(key)).map(|_| ())
}

fn chat_key_audit(global: &Path, now: f64, out: &mut dyn Write, err: &mut dyn Write) {
    let store = fleetd_chat::store::resolve_chat_store(global, None);
    match fleetd_chat::keyaudit::run_and_save(&store, now, fleetd_chat::keyaudit::DEFAULT_WINDOW_S) {
        Ok(rep) => {
            let _ = writeln!(out, "chat key audit: {}", rep.line);
        }
        Err(e) => {
            let _ = writeln!(err, "chat key audit: failed ({e})");
        }
    }
}

const OWNER_WORDS_AUDIT_EVERY_S: f64 = 72_000.0;
const OWNER_WORDS_AUDIT_DAYS: f64 = 2.0;
const OWNER_WORDS_AUDIT_STAMP_REL: &str = ".state/owner-words.audit.json";
const OWNER_WORDS_AUDIT_MAX_LINES: usize = 40;

// writes: fleet's own
fn owner_words_audit(global: &Path, now: f64, out: &mut dyn Write, err: &mut dyn Write) {
    let stamp = global.join(OWNER_WORDS_AUDIT_STAMP_REL);
    // fail-open-allow: a missing or corrupt stamp means no check recorded yet; run this pass.
    let last_at = std::fs::read_to_string(&stamp)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.get("at").and_then(Value::as_f64));
    if last_at.is_some_and(|at| at <= now && now - at < OWNER_WORDS_AUDIT_EVERY_S) {
        return;
    }

    let report = fleetd_hooks::ownerbackfill::audit(global, now, OWNER_WORDS_AUDIT_DAYS, None);
    if report.not_measured.is_some() {
        return;
    }
    let _ = writeln!(out, "{}", report.summary_line());

    if !report.is_clean() {
        let mut lines = Vec::new();
        lines.push(format!(
            "The daily owner-words audit (last {} days): {} typed in transcripts, {} recorded, {} missing, {} unknown, {} incomplete.",
            OWNER_WORDS_AUDIT_DAYS as u64,
            report.typed,
            report.recorded,
            report.missing.len(),
            report.unknown.len(),
            report.incomplete.len(),
        ));
        let mut shown = 0usize;
        for item in &report.missing {
            if shown >= OWNER_WORDS_AUDIT_MAX_LINES {
                break;
            }
            lines.push(format!("- missing id={} at={} session={} offset={}", item.id, item.at, item.session, item.offset));
            shown += 1;
        }
        if report.missing.len() > shown {
            lines.push(format!("and {} more missing", report.missing.len() - shown));
        }
        let mut shown_unknown = 0usize;
        let rem_unknown = OWNER_WORDS_AUDIT_MAX_LINES.saturating_sub(shown);
        for item in &report.unknown {
            if shown_unknown >= rem_unknown {
                break;
            }
            lines.push(format!(
                "- unknown id={} at={} session={} offset={} via={} to={}",
                item.id, item.at, item.session, item.offset, item.via, item.to
            ));
            shown_unknown += 1;
        }
        if report.unknown.len() > shown_unknown {
            lines.push(format!("and {} more unknown", report.unknown.len() - shown_unknown));
        }
        let mut shown_inc = 0usize;
        let rem_inc = OWNER_WORDS_AUDIT_MAX_LINES.saturating_sub(shown + shown_unknown);
        for note in &report.incomplete {
            if shown_inc >= rem_inc {
                break;
            }
            lines.push(format!("- incomplete: {note}"));
            shown_inc += 1;
        }
        if report.incomplete.len() > shown_inc {
            lines.push(format!("and {} more incomplete", report.incomplete.len() - shown_inc));
        }
        let text = lines.join("\n");
        let day = (now.max(0.0) as u64) / 86_400;
        let key = format!(
            "owner-words-audit/{day}/{}/{}/{}",
            report.missing.len(),
            report.unknown.len(),
            report.incomplete.len(),
        );
        if let Err(why) = owner_words_audit_tell(global, &text, &key) {
            let _ = writeln!(err, "owner words audit: the notice did not send, kept for the next pass: {why}");
            return;
        }
    }

    let doc = serde_json::json!({
        "v": 1,
        "at": now,
        "window_days": OWNER_WORDS_AUDIT_DAYS,
        "typed": report.typed,
        "recorded": report.recorded,
        "missing": report.missing.len(),
        "unknown": report.unknown.len(),
        "incomplete": report.incomplete.len(),
    });
    let written = stamp
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or(Ok(()), fleetd_infra::fs::create_private_dirs)
        .map_err(fleetd_infra::fs::ReplaceError::NotPublished)
        .and_then(|()| {
            fleetd_infra::fs::replace_atomic(
                &stamp,
                format!("{doc}\n").as_bytes(),
                fleetd_infra::fs::ReplaceOptions { mode: 0o644 },
            )
        });
    if let Err(why) = written {
        let _ = writeln!(err, "owner words audit: the stamp {} did not write: {why}", stamp.display());
    }
}

/// One keyed machine row for the daily owner-words audit: goes to `seats.integrator_seat`'s DM lane,
/// or `alerts` when the estate names none. Never carries prompt body text.
fn owner_words_audit_tell(global: &Path, text: &str, key: &str) -> Result<(), String> {
    let seat = setting(global, "seats.integrator_seat").as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let (room, text) = match seat {
        Some(seat) => (fleetd_chat::store::dm_room(&seat), fleetd_chat::store::address_dm_text(&seat, text)),
        None => ("alerts".to_owned(), text.to_owned()),
    };
    post_machine_row(global, &room, "bones", &text, Some(key)).map(|_| ())
}

/// `ownerwords.py backfill ...` (duty 6, fleetd_hooks::ownerbackfill): the pass the `owner_words` timer runs.
fn owner_words(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // The clock bounds which transcripts the pass reads (`backfill_days`). A clock that does not read is refused, never
    // read as 0.0 (= 1970, which would sweep every transcript on the estate as if all of them were recent).
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => {
            let _ = writeln!(err, "ownerwords backfill: the clock does not read ({e}); refusing to sweep a window it cannot measure");
            return 3;
        }
    };
    let (rc, said, notes) = fleetd_hooks::ownerbackfill::tick_main(args, global_dir(args), now);
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    rc
}

pub fn setting(global: &std::path::Path, key: &str) -> serde_json::Value {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    Product::fleet(global, None, Catalog::shipped_fleet_arc())
        .lookup(key, None)
        .and_then(|(v, _)| serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).ok())
        .unwrap_or(serde_json::Value::Null)
}

pub use fleetd_infra::fabhome::fab_home;
pub use fleetd_release::release_follower::expand;

const BURNDOWN_USAGE: &str = "usage: burndowntick [-h] [--state-root STATE_ROOT] [--file FILE] [--days DAYS] [--json] {run,show}";

fn burndown(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut verb, mut root, mut file, mut days, mut as_json) = (None::<String>, global_dir(&[]), None::<String>, 7usize, false);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let value = |i: usize| args.get(i + 1).cloned();
        match a {
            "--state-root" | "--file" | "--days" => {
                let Some(v) = value(i) else {
                    let _ = writeln!(err, "{BURNDOWN_USAGE}\nburndowntick: error: argument {a}: expected one argument");
                    return 2;
                };
                match a {
                    "--state-root" => root = Some(PathBuf::from(v)),
                    "--file" => file = Some(v),
                    _ => match v.parse() {
                        Ok(n) => days = n,
                        Err(_) => {
                            let _ = writeln!(err, "{BURNDOWN_USAGE}\nburndowntick: error: argument --days: invalid int value: '{v}'");
                            return 2;
                        }
                    },
                }
                i += 2;
                continue;
            }
            "--json" => as_json = true,
            "run" | "show" if verb.is_none() => verb = Some(a.to_string()),
            _ => {
                let _ = writeln!(err, "{BURNDOWN_USAGE}\nburndowntick: error: unrecognized arguments: {a}");
                return 2;
            }
        }
        i += 1;
    }
    let Some(verb) = verb else {
        let _ = writeln!(err, "{BURNDOWN_USAGE}\nburndowntick: error: the following arguments are required: verb");
        return 2;
    };
    let Some(global) = root else {
        let _ = writeln!(err, "burndowntick: no fleet home: set FLEET_HOME or pass --state-root");
        return 2;
    };
    let zone = fleetd_infra::time::Zone::local();
    let path = match file {
        Some(f) => PathBuf::from(f),
        None => expand("{global}/.state/burndown/days.jsonl", &global),
    };
    if verb == "show" {
        let w = fleetd_tasks::burndown::week(&path, days);
        let said = if as_json { fleetd_infra::pyjson::dumps_value(&w, Some(2), true) } else { fleetd_tasks::burndown::render_week(&zone, &w) };
        let _ = writeln!(out, "{said}");
        return 0;
    }
    let projects: Vec<String> = setting(&global, "burndown.projects")
        .as_array()
        .map(|a| a.iter().map(|p| p.as_str().map(str::to_string).unwrap_or_else(|| p.to_string())).collect())
        .unwrap_or_default();
    if projects.is_empty() {
        let _ = writeln!(out, "burndown: setting burndown.projects names no project; nothing written");
        return 3;
    }
    let fab = {
        let mut scoped = std::collections::BTreeMap::new();
        fleetd_infra::scoped_env::apply(&global, &mut scoped);
        scoped.remove("FAB_HOME").map(PathBuf::from).or_else(fab_home)
    };
    let Some(fab) = fab else {
        let _ = writeln!(err, "burndowntick: no fab home: set FAB_HOME");
        return 2;
    };
    let now = now_f64();
    let (rc, said, row) = fleetd_tasks::burndown::tick_in(&path, &projects, &fab, &global, now, &zone);
    match row {
        Some(row) if as_json => {
            let _ = writeln!(out, "{}", fleetd_infra::pyjson::dumps_value(&serde_json::Value::Object(row), Some(2), true));
        }
        _ => {
            let _ = writeln!(out, "{said}");
        }
    }
    rc
}

fn stale(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use fleetd_tasks::stale::TICK_USAGE;
    if args.first().map(String::as_str) != Some("run") {
        let _ = writeln!(err, "{TICK_USAGE}");
        return 2;
    }
    let mut words: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let mut state_root: Option<Option<String>> = None;
    if let Some(at) = words.iter().position(|w| *w == "--state-root") {
        state_root = Some(words.get(at + 1).map(|v| v.to_string()));
        let end = (at + 2).min(words.len());
        words.drain(at..end);
    }
    let bad = words.iter().find(|w| !matches!(**w, "--dry-run" | "--quiet" | "--json"));
    if bad.is_some() || matches!(&state_root, Some(None)) || matches!(&state_root, Some(Some(v)) if v.is_empty()) {
        let word = bad.map(|b| format!("{b:?}").replace('"', "'")).unwrap_or_else(|| "'--state-root'".into());
        let _ = writeln!(err, "staletick: unknown flag {word}\n{TICK_USAGE}");
        return 2;
    }
    let root = match state_root.flatten() {
        Some(r) => Some(PathBuf::from(r)),
        None => std::env::var_os("FLEET_STATE_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| fleet_home().map(|h| h.join("_global"))),
    };
    let Some(root) = root else {
        let _ = writeln!(err, "staletick: no fleet home: set FLEET_HOME or pass --state-root");
        return 2;
    };
    if !root.is_dir() {
        let _ = writeln!(err, "staletick: state root {} does not exist", root.display());
        return 2;
    }
    let st = match fleetd_tasks::settings::Settings::load(&root) {
        Ok(st) => st,
        Err(why) => {
            let _ = writeln!(err, "staletick: the settings did not read: {why}");
            return 1;
        }
    };
    if !st.stale_sweep {
        let _ = writeln!(out, "staletick: stale.sweep is off; nothing swept");
        return 0;
    }
    let tasks = std::sync::Arc::new(fleetd_tasks::Tasks::open(&root));
    let (rows, unavailable) = match fleetd_tasks::stale::read_fold(&st, &tasks) {
        Ok(rows) => (rows, Vec::new()),
        Err(why) => (Default::default(), vec![why]),
    };
    let has = |f: &str| words.contains(&f);
    let (rc, said, notes) = fleetd_tasks::stale::tick(&root, &st, &rows, &unavailable, has("--dry-run"), has("--quiet"), has("--json"));
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    // An unread record is said once, above, and ends no ask.
    if !unavailable.is_empty() {
        return rc;
    }
    match fleetd_tasks::stale::end_asks(&root, &tasks, has("--dry-run")) {
        Ok(ended) => {
            if !ended.is_empty() && !has("--json") {
                let verb = if has("--dry-run") { "would be withdrawn" } else { "withdrawn" };
                let _ = writeln!(out, "staletick: {} ask(s) {verb}, every task they name ended after them", ended.len());
            }
            rc
        }
        Err(why) => {
            let _ = writeln!(err, "staletick: the asks of ended tasks did not settle: {why}");
            1
        }
    }
}

/// A person waits on one seat's run, so what it refuses ends with what is owed and who makes it, in the refusal's one line.
fn seat_keys(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let asked = match parse_seat_keys_args(args) {
        Ok(asked) => asked,
        Err(why) => {
            let _ = writeln!(
                err,
                "usage: fleetd tick seat_keys --enrol-missing [--dry-run | --apply]\n\
                 \x20      fleetd tick seat_keys --seat NAME --enrol-only [--public-half FILE] [--dry-run | --apply]\n\
                 fleetd tick seat_keys: error: {why}"
            );
            return 2;
        }
    };
    let Some(global) = global_dir(&[]) else {
        let _ = writeln!(err, "fleetd tick seat_keys: no fleet home: set FLEET_HOME");
        return 2;
    };
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let root = var("FLEET_ARTIFACT_ROOT").unwrap_or_else(|| global.join("artifacts/fleet"));
    let fab_global = fab_home().map(|h| h.join("_global")).unwrap_or_else(|| global.clone());
    match seat_keys_pass(&global, &fab_global, &std::fs::canonicalize(&root).unwrap_or(root), &asked, out, err) {
        Ok(()) => 0,
        Err(why) => {
            let owed = match &asked.mode {
                SeatKeysMode::One { seat, half: None } if asked.apply && seat.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) => {
                    let word = fleetd_seats::duty::fleetd_word();
                    format!("; {seat}'s own key is owed: the seat_keys timer tries for it again on its next pass, or run `{word} tick seat_keys --seat {seat} --enrol-only --apply`")
                }
                _ => String::new(),
            };
            let _ = writeln!(err, "REFUSED: {why}{owed}");
            1
        }
    }
}

fn current_live_estate(root: &Path) -> Option<PathBuf> {
    let link = fleetd_release::release_follower::LIVE_LINK;
    [root.join("runtime"), root.to_path_buf()]
        .into_iter()
        .find(|dir| std::fs::symlink_metadata(dir.join(link)).is_ok())
}

fn no_release_estate(estate: &Path) -> String {
    format!("the selected front is not a release on this estate: {} holds no selected release. The pass asks the front on its socket with the administrator key its state root holds, and needs no release estate; a home without one enrols a seat with `fleetc identity-add --name <seat> --public-key <hex> --role <role>`, and `fleet identity reconcile` repairs a missing grant", estate.display())
}

fn seat_keys_pass(global: &Path, fab_global: &Path, root: &Path, asked: &SeatKeysAsk, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), String> {
    use fleetd_release::door::{verify_artifact, Channel, DoorSettings};
    let door = DoorSettings::default();
    let current = current_live_estate(root);
    let releases = current.as_deref().unwrap_or(root).join(&door.releases_dir);
    let read = |key: &str| setting(global, key);
    let spec = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
    let entry: Value = spec.entry(fleetd_seats::keycheck::READY_SETTING)
        .and_then(|e| serde_json::from_str(&fleetd_infra::pyjson::dumps(e)).ok()).unwrap_or_default();
    let bound = |k: &str| entry[k].as_f64().unwrap_or(0.0);
    let ready_bounds = (bound("min"), bound("max"));
    let _lock = match asked.apply {
        true => {
            std::fs::create_dir_all(&releases).map_err(|e| format!("{}: {e}", releases.display()))?;
            let now = std::time::Instant::now();
            let lock = |until| fleetd_infra::fs::LockGuard::dir_until(&releases, until, Duration::from_millis(door.lock_poll_ms));
            let mut held = lock(now);
            if held.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut) {
                // A person waits on one seat's run, and a release follow may hold the lock for minutes: say what it waits for, and
                // for a key the timer's pass makes too, wait no longer than the pass waits on its front.
                let ready = fleetd_seats::keycheck::READY_SETTING;
                let budget = match &asked.mode {
                    SeatKeysMode::One { half: None, .. } => Some(fleetd_seats::keycheck::budget_seconds(&read(ready), ready_bounds)?),
                    _ => None,
                };
                let seconds = budget.unwrap_or(door.lock_timeout_ms as f64 / 1000.0);
                if matches!(asked.mode, SeatKeysMode::One { .. }) {
                    let _ = writeln!(err, "fleetd tick seat_keys: waiting for the estate lock on {}, which a release change or another key check holds, for {seconds} s at most", releases.display());
                }
                held = lock(now + fleetd_infra::time::safe_duration_secs(seconds));
                if budget.is_some() && held.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut) {
                    return Err(format!("a release change or another key check held the estate lock on {} for all of the {seconds} s ({ready}) this waits", releases.display()));
                }
            }
            Some(held.map_err(|e| format!("the estate lock on {}: {e}", releases.display()))?)
        }
        false => None,
    };
    let release = if let Some(runtime_root) = current {
        let canon_releases = std::fs::canonicalize(&releases).unwrap_or_else(|_| releases.clone());
        let front = std::fs::canonicalize(runtime_root.join(fleetd_release::release_follower::LIVE_LINK)).ok();
        let Some(sha) = front.as_ref().and_then(|f| {
            let sha = f.file_name()?.to_str()?;
            let valid = sha.len() == 40
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && *f == canon_releases.join(sha)
                && f.join("bin").join("fleetd").is_file();
            valid.then(|| sha.to_owned())
        }) else {
            return Err(no_release_estate(&releases));
        };
        sha
    } else {
        let front = std::fs::canonicalize(Channel::Prod.front_link(root, &door)).ok();
        let Some(front) = front.filter(|f| f.file_name().is_some_and(|sha| *f == releases.join(sha))) else {
            return Err(no_release_estate(root));
        };
        verify_artifact(&front, None, &door).map_err(|e| format!("release {} does not verify: {e}", front.display()))?;
        front.file_name().map(|sha| sha.to_string_lossy().into_owned()).unwrap_or_default()
    };
    let state = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let [run, sock] = crate::listen::SOCKET_REL;
    let max = 16 << 20;
    let node = |seat: &str| fleetd_seats::keycheck::recorded_node(global, &state, &read, Path::new("/proc"), seat);
    let role = |seat: &str| fleetd_seats::keycheck::recorded_role_rights(global, &state, seat);
    let mut front = FrontSocket(state.join(run).join(sock), max);
    let mut check = fleetd_seats::keycheck::Check {
        front: &mut front,
        admin_key: state.join(crate::keys::ADMIN_KEY_FILE),
        global_dir: global.to_path_buf(),
        fab_global: fab_global.to_path_buf(),
        setting: &read,
        node: &node,
        role: &role,
        ready_bounds,
        sock: Some(state.join(run).join(sock)),
        release,
        apply: asked.apply,
        now: fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0),
    };
    match &asked.mode {
        SeatKeysMode::EnrolMissing => check.run(out),
        SeatKeysMode::One { seat, half: None } => check.run_one(seat, out),
        SeatKeysMode::One { seat, half: Some(half) } => check.run_public_half(seat, half, out),
    }
}

struct FrontSocket(PathBuf, usize);

impl fleetd_seats::keycheck::Front for FrontSocket {
    fn call(&mut self, key: &Path, mut request: Value, timeout: Duration) -> Result<Value, String> {
        let key = fleetd_seats::identity::SeatKey::load(key).map_err(|e| e.to_string())?;
        // The front binds its socket through `fleetd_infra::accept::bind` (via_dir), so a state root deep enough that
        // the socket path passes `sun_path` (a fab job's HOME, e.g.) is listed there but not dialable by a bare
        // `UnixStream::connect`: that returned `AF_UNIX path too long`, which keycheck reported as "the front's
        // canonical seat catalog did not answer". Dial the same way the listener was made.
        let mut s = fleetd_infra::accept::via_dir(&self.0, |p| std::os::unix::net::UnixStream::connect(p))
            .map_err(|e| format!("{}: {e}", self.0.display()))?;
        let max = self.1;
        s.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        // A client's read: the front closes once it has answered, so the server's own read_frame (which ends a call
        // whose caller sent more or left) is not this side's.
        let mut ask = |body: &Value| -> Result<Value, String> {
            use std::io::Read;
            crate::wire::write_frame(&mut s, body.to_string().as_bytes(), timeout).map_err(|e| e.to_string())?;
            let mut head = [0u8; 4];
            s.read_exact(&mut head).map_err(|e| e.to_string())?;
            let size = u32::from_be_bytes(head) as usize;
            if size > max {
                return Err(format!("an answer of {size} bytes passes the {max}-byte frame bound"));
            }
            let mut answer = vec![0u8; size];
            s.read_exact(&mut answer).map_err(|e| e.to_string())?;
            fleetd_infra::json::decode(&answer).map_err(|e| e.to_string())
        };
        let ack = ask(&json!({"op": "hello", "proto": crate::server::PROTO, "client": "fleetd-tick"}))?;
        if ack["ok"] != json!(true) {
            return Err(format!("hello refused: {ack}"));
        }
        request["auth"] = key.auth(ack["domain_id"].as_str().unwrap_or(""), ack["challenge"].as_str().unwrap_or(""));
        ask(&request)
    }
}

/// What a `seat_keys` call asks: which seats, and whether it writes (`--apply`) or only says what it would do.
struct SeatKeysAsk {
    mode: SeatKeysMode,
    apply: bool,
}

enum SeatKeysMode {
    /// Every seat in the catalog.
    EnrolMissing,
    /// One seat by name: its own key here, or the public half of a key that lives on another machine.
    One { seat: String, half: Option<PathBuf> },
}

fn parse_seat_keys_args(args: &[String]) -> Result<SeatKeysAsk, String> {
    let mut enrol_missing = false;
    let mut enrol_only = false;
    let mut apply = false;
    let mut dry_run = false;
    let mut seat: Option<String> = None;
    let mut public_half: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(v) = a.strip_prefix("--seat=") {
            if v.is_empty() {
                return Err("argument --seat: expected one argument".into());
            }
            if seat.replace(v.to_owned()).is_some() {
                return Err("--seat given twice".into());
            }
            i += 1;
            continue;
        }
        if let Some(v) = a.strip_prefix("--public-half=") {
            if v.is_empty() {
                return Err("argument --public-half: expected one argument".into());
            }
            if public_half.replace(PathBuf::from(v)).is_some() {
                return Err("--public-half given twice".into());
            }
            i += 1;
            continue;
        }
        match a {
            "--enrol-missing" => enrol_missing = true,
            "--enrol-only" => enrol_only = true,
            "--apply" => apply = true,
            "--dry-run" => dry_run = true,
            "--seat" => {
                let Some(v) = args.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-')) else {
                    return Err("argument --seat: expected one argument".into());
                };
                if seat.replace(v.clone()).is_some() {
                    return Err("--seat given twice".into());
                }
                i += 2;
                continue;
            }
            "--public-half" => {
                let Some(v) = args.get(i + 1).filter(|v| !v.is_empty()) else {
                    return Err("argument --public-half: expected one argument".into());
                };
                if public_half.replace(PathBuf::from(v)).is_some() {
                    return Err("--public-half given twice".into());
                }
                i += 2;
                continue;
            }
            other => {
                return Err(format!(
                    "{other} is not this pass's: only --enrol-missing and --seat NAME --enrol-only [--public-half FILE] are ported"
                ));
            }
        }
        i += 1;
    }
    if apply && dry_run {
        return Err("--dry-run and --apply disagree".into());
    }
    if enrol_missing {
        if seat.is_some() || enrol_only || public_half.is_some() {
            return Err("--enrol-missing walks the whole catalog at the selected front and takes no other option but --apply/--dry-run".into());
        }
        return Ok(SeatKeysAsk { mode: SeatKeysMode::EnrolMissing, apply });
    }
    if public_half.is_some() && !enrol_only {
        return Err("--public-half goes with --enrol-only".into());
    }
    let Some(seat) = seat else {
        return Err("--seat is required".into());
    };
    if !enrol_only {
        return Err("only --enrol-missing and --seat NAME --enrol-only [--public-half FILE] are ported".into());
    }
    Ok(SeatKeysAsk { mode: SeatKeysMode::One { seat, half: public_half }, apply })
}

fn registry_publish(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (rc, said, notes) = fleetd_store::registry_publish::tick_main(args, fleet_home().map(|h| h.join("_global")), fab_home());
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    rc
}

/// The verdicts on main as the score board reads them: of the measured checkout (`measured_repo`), and after them one row
/// of every other project that lands (`land.next.on`), by its name: what its newest verdict counts red, or why it did not
/// read, so that none drops out of the reds by silence.
pub(crate) fn main_verdicts(global: &Path) -> Result<Vec<serde_json::Value>, String> {
    let home = global.parent().unwrap_or(global);
    let repo = fleetd_gates::escalation::measured_repo(home, crate::phase::own_release_root().as_deref())
        .ok_or("no checkout is measured: land.meter.repo names none, and no release names its home repository")?;
    let mut rows = crate::phase::main_read(global, &repo)?.verdicts;
    let own = fleetd_land::lands::log_of(&global.join("land"), &fleetd_infra::routeread::project_identity(&repo));
    for name in setting(global, "land.next.on").as_array().into_iter().flatten().filter_map(Value::as_str) {
        let log = global.join("land").join(format!("{name}.jsonl"));
        if own.as_deref() == Some(log.as_path()) {
            continue;
        }
        let newest = crate::phase::log_read(&log).and_then(|read| {
            let at = |v: &Value| v["at"].as_f64().unwrap_or(0.0);
            read.verdicts.into_iter().max_by(|a, b| at(a).total_cmp(&at(b))).ok_or_else(|| "no test has answered there yet".to_owned())
        });
        rows.push(match newest {
            Ok(v) => json!({"project": name, "at": v["at"], "red": v["red"]}),
            Err(why) => json!({"project": name, "unread": why}),
        });
    }
    Ok(rows)
}

/// Where the records of what a landed change costs are: fabd's state and the folder of the landing logs.
fn cost_sources(global: &Path, fab_home: &Path) -> fleetd_actuators::work_cost::Sources {
    let fabd_state = fleetd_gates::land::shared::fabd_state_root(fab_home).unwrap_or_else(|| {
        let root = setting(global, "fabd_node.root");
        PathBuf::from(fleetd_fab::fabd_node::expand_fleet_path(root.as_str().unwrap_or("{global}/fabd"), global)).join("state")
    });
    fleetd_actuators::work_cost::Sources { fabd_state, record_key: crate::fab_share::record_spec_key(), logs: global.join("land") }
}

/// The score board's task rows, for its timer and for `fab score`: the routed union and the native record laid together (`Tasks::task_rows`).
pub(crate) fn score_rows(tasks: &fleetd_tasks::Tasks, root: &Path) -> Result<fleetd_actuators::score::TaskRows, String> {
    let st = fleetd_tasks::settings::Settings::load(root).map_err(|e| format!("the task settings did not read: {e}"))?;
    let rows = tasks.task_rows(&st).map_err(|e| format!("the task fold did not read: {e}"))?;
    let read = |row: &fleetd_tasks::record::Row| {
        fleetd_actuators::score::ROW_FIELDS.iter().filter_map(|&k| Some((k.to_owned(), row.get(k)?.clone()))).collect()
    };
    Ok(rows.iter().map(|(id, row)| (id.clone(), read(row))).collect())
}

/// The longest the score board's timer waits on fleetd's answer before it reads the ledgers itself.
const SCORE_ASK: Duration = Duration::from_secs(60);

/// One `fab score refresh --json` asked of the fleetd that serves `global`, as the administrator: its exit code,
/// the snapshot it published and its notes. fleetd holds the task rows, so nothing is folded twice. Err says why
/// there is no reading of fleetd's.
fn score_asked(global: &Path) -> Result<(i32, Value, Vec<String>), String> {
    use fleetd_seats::keycheck::Front;
    let state = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let [run, sock] = crate::listen::SOCKET_REL;
    let max = 16 << 20;
    let asked = json!({"op": "cli.run", "words": ["score", "refresh", "--json"]});
    let reply = FrontSocket(state.join(run).join(sock), max).call(&state.join(crate::keys::ADMIN_KEY_FILE), asked, SCORE_ASK)?;
    if reply["ok"] != json!(true) {
        return Err(format!("it refused: {}", reply["error"].as_str().unwrap_or("no reason given")));
    }
    let data = &reply["data"];
    let notes: Vec<String> = data["notes"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let rc = data["rc"].as_i64().and_then(|rc| i32::try_from(rc).ok()).filter(|rc| [0, fleetd_actuators::score::NO_READING_RC].contains(rc));
    let doc = data["lines"][0].as_str().and_then(|line| serde_json::from_str(line).ok());
    match (rc, doc) {
        (Some(rc), Some(doc)) => Ok((rc, doc, notes)),
        _ => Err(format!("it published nothing: {}", notes.join("; "))),
    }
}

fn scoreboard(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use fleetd_actuators::score;
    if args.first().map(String::as_str) != Some("run") {
        let _ = writeln!(err, "{}", score::TICK_USAGE);
        return 2;
    }
    let rest = &args[1..];
    let as_json = rest.iter().any(|a| a == "--json");
    let state_root = match rest.iter().position(|a| a == "--state-root") {
        Some(at) => match rest.get(at + 1) {
            Some(dir) => PathBuf::from(dir),
            None => {
                let _ = writeln!(err, "scoretick: --state-root needs a directory");
                return 2;
            }
        },
        None => match fleet_home() {
            Some(home) => home.join("_global"),
            None => {
                let _ = writeln!(err, "scoretick: no fleet home: set FLEET_HOME or pass --state-root");
                return 2;
            }
        },
    };
    let state_root = std::path::absolute(&state_root).unwrap_or(state_root);
    let mut publish = |err: &mut dyn Write, doc: &Value, notes: &[String], from: &str| {
        for note in notes {
            let _ = writeln!(err, "{note}");
        }
        if as_json {
            let _ = writeln!(out, "{}", fleetd_infra::pyjson::dumps_value(doc, Some(1), true));
        } else {
            let n = doc["metrics"].as_object().map_or(0, |m| m.len());
            let at = doc["refreshed_at"].as_f64().unwrap_or(0.0);
            let _ = writeln!(out, "fab score refresh: {n} metric(s) at {}, {from}", fleetd_infra::pyjson::float_repr(at));
        }
    };
    let global_dir = state_root.parent().map(|p| p.join("_global")).unwrap_or_else(|| state_root.clone());
    // `tasks.fab_home` is the task settings' own key, in no catalog.
    let own_home = fleetd_tasks::settings::Settings::load(&state_root).map(|st| st.union_fab_home.clone()).unwrap_or_default();
    let fab_home = fleetd_tasks::commitproof::fab_home_for(&state_root, &own_home);
    let settings = fleetd_store::settings::SettingsDuty::with_homes(&state_root, Some(&fab_home));
    let setting = |key: &str| settings.fold().get("fab")?.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v));
    let read_tasks = || score_rows(&fleetd_tasks::Tasks::open(&state_root), &state_root);
    let verdicts = || main_verdicts(&state_root);
    // The fleet's own working copy: the checkout whose main is measured, the way `main_verdicts` reads it. The register
    // names the project it serves by its current word, so a metric's project follows a rename through it.
    let own_root = fleetd_gates::escalation::measured_repo(
        state_root.parent().unwrap_or(state_root.as_path()),
        crate::phase::own_release_root().as_deref(),
    );
    let binds = score::Binds {
        state_root: state_root.clone(),
        global_dir,
        own_root,
        read_tasks: Some(&read_tasks),
        verdicts: Some(&verdicts),
        cost: Some(cost_sources(&state_root, &fab_home)),
    };
    let unasked = match score_asked(&state_root) {
        Ok((rc, doc, notes)) => {
            return match score::publish_costs(&binds, doc, &setting, now_f64()) {
                Ok(doc) => {
                    publish(err, &doc, &notes, "asked of fleetd");
                    rc
                }
                Err(why) => {
                    let _ = writeln!(err, "scoretick: the costs did not publish: {why}");
                    1
                }
            };
        }
        Err(why) => format!("scoretick: fleetd gave no reading ({why}); the ledgers are read from disk"),
    };
    let now = now_f64();
    let (doc, errors) = match score::refresh(&binds, &setting, now) {
        Ok(done) => done,
        Err(why) => {
            let _ = writeln!(err, "{unasked}\nscoretick: the snapshot did not publish: {why}");
            return 1;
        }
    };
    let notes: Vec<String> = std::iter::once(unasked).chain(errors.iter().map(|e| format!("fab score: {e}"))).collect();
    publish(err, &doc, &notes, "read from disk");
    if score::blind(&doc) { score::NO_READING_RC } else { 0 }
}


fn tuning(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_actuators::tuning::tick_main(args, fab_home(), out, err)
}

fn setting_override(global: &Path, key: &str) -> Option<Value> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let (v, src) = Product::fleet(global, None, Catalog::shipped_fleet_arc()).lookup(key, None)?;
    if src.starts_with("default") {
        return None;
    }
    serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).ok()
}

fn console_follow_walk(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut port, mut out_dir, mut release, mut check_links) = (0u16, None::<PathBuf>, String::new(), true);
    let (mut use_browser, mut browser_build, mut widths) = (false, None::<String>, Vec::<u32>::new());
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--port" => match it.next().and_then(|v| v.parse::<u16>().ok()).filter(|&p| p > 0) {
                Some(p) => port = p,
                None => { let _ = writeln!(err, "console_follow walk: --port requires a positive u16"); return 2; }
            },
            "--out" => match it.next().filter(|v| !v.is_empty()) {
                Some(v) => out_dir = Some(PathBuf::from(v)),
                None => { let _ = writeln!(err, "console_follow walk: --out requires a directory"); return 2; }
            },
            "--release-sha" => match it.next().filter(|v| !v.is_empty()) {
                Some(v) => release = v.clone(),
                None => { let _ = writeln!(err, "console_follow walk: --release-sha requires a sha"); return 2; }
            },
            "--no-links" => check_links = false,
            "--browser" => use_browser = true,
            "--browser-build" => match it.next().filter(|v| !v.is_empty()) {
                Some(v) => browser_build = Some(v.clone()),
                None => { let _ = writeln!(err, "console_follow walk: --browser-build requires a build name"); return 2; }
            },
            "--widths" => match it.next().filter(|v| !v.is_empty()) {
                Some(v) => {
                    for part in v.split(',') {
                        match part.trim().parse::<u32>().ok().filter(|&w| w > 0) {
                            Some(w) => widths.push(w),
                            None => { let _ = writeln!(err, "console_follow walk: invalid width {part:?}"); return 2; }
                        }
                    }
                }
                None => { let _ = writeln!(err, "console_follow walk: --widths requires a comma-separated list"); return 2; }
            },
            other => { let _ = writeln!(err, "console_follow walk: unknown flag {other:?}"); return 2; }
        }
    }
    let Some(out_dir) = out_dir.filter(|_| port > 0 && !release.is_empty()) else {
        let _ = writeln!(err, "usage: fleetd tick console_follow walk --port PORT --out DIR --release-sha SHA [--no-links] [--browser] [--browser-build BUILD] [--widths CSV]");
        return 2;
    };
    let browser_opts = use_browser.then_some(fleetd_console::console_follow::BrowserWalkOpts { browser_build, widths });
    match fleetd_console::console_follow::walk_local_with_browser(port, &release, &out_dir, check_links, browser_opts.as_ref()) {
        Ok(doc) => {
            let n = doc["findings"].as_array().map_or(0, Vec::len);
            let _ = writeln!(out, "console_follow walk: {} ({n} findings) -> {}", &release[..release.floor_char_boundary(12)], out_dir.join("walk.json").display());
            0
        }
        Err(why) => { let _ = writeln!(err, "console_follow walk: {why}"); 1 }
    }
}

/// `fleetd tick console_follow serve --port PORT --root DIR`: serve the console's pages alone on loopback, for the
/// staged width walk (`scripts/console-width-gate`). No front and no duties compose:
/// the pages render their empty-estate states, which is the markup the browser-overflow rule grades. `--port 0`
/// binds an ephemeral port and the bound address is printed on stdout for the caller to read.
fn console_follow_serve(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut port, mut root, mut no_walk) = (0u16, None::<PathBuf>, false);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--port" => match it.next().and_then(|v| v.parse::<u16>().ok()) {
                Some(p) => port = p,
                None => { let _ = writeln!(err, "console_follow serve: --port requires a u16"); return 2; }
            },
            "--root" => match it.next().filter(|v| !v.is_empty()) {
                Some(v) => root = Some(PathBuf::from(v)),
                None => { let _ = writeln!(err, "console_follow serve: --root requires a directory"); return 2; }
            },
            "--no-walk" => no_walk = true,
            other => { let _ = writeln!(err, "console_follow serve: unknown flag {other:?}"); return 2; }
        }
    }
    let Some(root) = root else {
        let _ = writeln!(err, "usage: fleetd tick console_follow serve --port PORT --root DIR");
        return 2;
    };
    if let Err(e) = std::fs::create_dir_all(&root) {
        let _ = writeln!(err, "console_follow serve: create {}: {e}", root.display());
        return 1;
    }
    // Name it `_global`, the estate's own shape (~/.fleet/_global): the console's user_home()/user_cache_fleet()
    // readers only resolve under that name, so a seeded staging estate reaches /drives & friends.
    let global = root.join("_global");
    let chat_dir = root.join("chat");
    let _ = std::fs::create_dir_all(&global);
    let _ = std::fs::create_dir_all(&chat_dir);
    // The console's estate reads resolve through its global root: point it at the same dir the decisions
    // store reads, so a seeded staging estate (files under <root>/_global) reaches the pages.
    let console_global = global.clone();
    let decisions = std::sync::Arc::new(fleetd_console::DecisionStore::new(global, chat_dir.clone(), root.clone()));
    let backend = std::sync::Arc::new(fleetd_console::ConsoleDoorBackend::new(std::sync::Arc::clone(&decisions)));
    let door_settings = fleetd_console::OwnerDoorSettings { state_root: root.clone(), ..Default::default() };
    let door = match fleetd_console::OwnerDoor::new_unpublished(door_settings, backend.clone()) {
        Ok(d) => std::sync::Arc::new(d),
        Err(e) => { let _ = writeln!(err, "console_follow serve: owner door: {e}"); return 1; }
    };
    // Bind before constructing the Console: admission (host_allowed) compares the request's Host port with
    // settings.port, so an ephemeral --port 0 must be resolved to the bound port first or every page 403s.
    let mut settings = fleetd_console::ConsoleSettings { port, ..Default::default() };
    if let Ok(raw) = fleetd_infra::fs::read_head(&console_global.join("settings.json"), 1 << 20) {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(&raw) {
            settings.apply_overrides(&map);
            settings.bind_host = "127.0.0.1".into();
            settings.port = port;
        }
    }
    let has_tailnet = !settings.tailnet_bind.is_empty() && !settings.tailnet_peers.is_empty();
    let listener = match std::net::TcpListener::bind((settings.bind_host.as_str(), settings.port)) {
        Ok(l) => l,
        Err(e) => { let _ = writeln!(err, "console_follow serve: bind {}:{}: {e}", settings.bind_host, settings.port); return 1; }
    };
    let addr = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => { let _ = writeln!(err, "console_follow serve: local_addr: {e}"); return 1; }
    };
    settings.port = addr.port();
    let notary = std::sync::Arc::new(crate::notary::NotaryDuty::new(&console_global, &root));
    let notary_for_entry = std::sync::Arc::clone(&notary);
    struct StagedWalk(PathBuf);
    impl fleetd_console::seat_walk::SeatWalk for StagedWalk {
        fn global_dir(&self) -> Option<&Path> { Some(&self.0) }
        fn states(&self, records: &[(String, serde_json::Map<String, serde_json::Value>)]) -> Vec<(String, String)> {
            records.iter().map(|(_, m)| (
                m.get("state").and_then(serde_json::Value::as_str).unwrap_or("Working").to_owned(),
                m.get("reason").and_then(serde_json::Value::as_str).unwrap_or("staged").to_owned(),
            )).collect()
        }
        fn walk(&self, records: &[(String, serde_json::Map<String, serde_json::Value>)]) -> fleetd_console::seat_walk::WalkResult {
            fleetd_console::seat_walk::WalkResult { states: self.states(records), panes: Some(Ok(records.len() as u64)), ..Default::default() }
        }
    }
    struct EmptySeatSettings;
    impl fleetd_seats::host::Settings for EmptySeatSettings {
        fn get(&self, key: &str) -> Result<serde_json::Value, String> {
            Err(format!("setting {key} does not resolve"))
        }
    }
    let chat_page = std::sync::Arc::new(fleetd_console::ChatPage::with_settings_root(&chat_dir, &root, &console_global));
    let roster_sources = std::sync::Arc::new(fleetd_console::seat_walk::RosterSources {
        global_dir: console_global.clone(),
        chat_dir,
        settings: std::sync::Arc::new(EmptySeatSettings),
        seat_health: Some(std::sync::Arc::new(|| Ok(serde_json::Map::new()))),
    });
    let console = match fleetd_console::Console::try_new(root.clone(), settings, Some("staged-tok".into()), door, backend) {
        Ok(c) => {
            let mut c = c
                .with_chat(chat_page)
                .with_decisions(decisions)
                .with_global_root(console_global.clone())
                .with_signing_seats(std::sync::Arc::new(move || notary.signing_seats_doc()))
                .with_signing_entry(std::sync::Arc::new(move |seat, seq| notary_for_entry.signing_entry_doc(seat, seq)));
            if !no_walk {
                c = c
                    .with_seat_walk(std::sync::Arc::new(StagedWalk(console_global)))
                    .with_roster_sources(roster_sources);
            }
            if has_tailnet {
                c = c.with_owner_device_lookup(std::sync::Arc::new(|_| None));
            }
            std::sync::Arc::new(c)
        }
        Err(e) => { let _ = writeln!(err, "console_follow serve: console init: {e}"); return 1; }
    };
    let handle = match fleetd_console::start_console_http(listener, console, fleetd_console::ListenerKind::Loopback) {
        Ok(h) => h,
        Err(e) => { let _ = writeln!(err, "console_follow serve: http start: {e}"); return 1; }
    };
    let _ = writeln!(out, "console_follow serve: http://{addr}/");
    let _ = out.flush();
    let _serve = handle; // dropping it stops the listener; hold it for the process's life
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn console_follow(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use fleetd_console::console_follow as d12;
    use fleetd_fab::console_follow as cf;
    if args.first().map(String::as_str) == Some("walk") {
        return console_follow_walk(&args[1..], out, err);
    }
    if args.first().map(String::as_str) == Some("serve") {
        return console_follow_serve(&args[1..], out, err);
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if !matches!(words.as_slice(), [] | ["status"] | ["run"] | ["run", "--timer"]) {
        let _ = writeln!(err, "{}", cf::USAGE);
        return 2;
    }
    let Some(global) = global_dir(&[]) else {
        let _ = writeln!(err, "fab console follow: UNKNOWN \u{2014} no fleet home: set FLEET_HOME");
        return 3;
    };
    let estate = std::env::var_os("FLEET_ARTIFACT_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| global.join("artifacts").join("fleet"));
    let def = cf::ConsoleFollowConfig::default();
    let cfg = cf::ConsoleFollowConfig {
        enabled: setting(&global, "consolefollow.enabled").as_bool().unwrap_or(def.enabled),
        python: setting_override(&global, "consolefollow.python").and_then(|v| v.as_str().map(str::to_string)).unwrap_or(def.python),
        browser_require: def.browser_require,
        timeout_s: def.timeout_s,
        walks: def.walks,
        settle_s: def.settle_s,
    };
    let str_opt = |k: &str| setting(&global, k).as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let site = cf::SiteSettings {
        console_pass_file: str_opt(cf::RECEIPT_KEY),
        console_port: setting(&global, cf::CONSOLE_PORT_KEY).as_u64().and_then(|n| u16::try_from(n).ok()).filter(|&p| p > 0),
        candidate: str_opt(cf::CANDIDATE_KEY),
        receipts_dir: setting(&global, cf::RECEIPTS_DIR_KEY).as_str().map(str::to_string),
    };
    let mut widths: Vec<String> = fleetd_infra::CONSOLE_WALK_WIDTHS.iter().map(|s| (*s).to_string()).collect();
    widths.sort();
    let surface: Vec<String> = vec!["rust/crates/fleetd-console/src/**".to_string()];
    let mut host = ConsoleFollowRunner { widths, surface };
    let tree = d12::live_release_dir(&estate)
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent()?.parent().map(Path::to_path_buf)))
        .unwrap_or_else(|| estate.clone());
    cf::cmd_follow(args, &estate, &global, &tree, &cfg, &site, &mut host, out, err)
}

struct ConsoleFollowRunner {
    widths: Vec<String>,
    surface: Vec<String>,
}

impl fleetd_fab::console_follow::ConsoleFollowHost for ConsoleFollowRunner {
    fn live_release(&self, estate: &Path) -> Option<String> { fleetd_console::console_follow::live_release(estate) }
    fn home_repo(&self, estate: &Path, live: &str) -> Option<String> { fleetd_console::console_follow::home_repo(estate, live) }
    fn node_browsers(&self) -> Option<Vec<Vec<String>>> { fleetd_console::console_follow::node_browsers() }
    fn console_surface_changed(&self, repo: &str, old_release: &str, new_release: &str) -> Result<bool, String> {
        fleetd_console::console_follow::console_surface_changed(repo, old_release, new_release)
    }
    fn walk_widths(&self) -> Vec<String> { self.widths.clone() }
    fn fleetd_bin(&self, estate: &Path, live: &str) -> Option<PathBuf> {
        fleetd_console::console_follow::live_fleetd_bin(estate, live)
    }
    fn run_walk(&mut self, argv: &[String], log: &Path, artifact_dir: &Path, work: &Path, timeout_s: u64) -> Option<i32> {
        let owned: Vec<String>;
        // The walk is this front's own word: its running image, even after a rebuild or a release replaced its file.
        let effective = match argv.first().map(String::as_str).filter(|&p| p == "fleetd").and_then(|_| fleetd_seats::duty::running_image().ok()) {
            Some(exe) => {
                owned = std::iter::once(exe.to_string_lossy().into_owned()).chain(argv[1..].iter().cloned()).collect();
                owned.as_slice()
            }
            None => argv,
        };
        fleetd_console::console_follow::run_walk(effective, log, artifact_dir, work, timeout_s)
    }
    fn write_receipt(&mut self, tree: &Path, path: &Path, doc: &Value, candidate: &str, store_dir: Option<&Path>, repo: &str) -> Result<(), String> {
        use fleetd_bones::land_passes::receipts as gr;
        fleetd_console::console_follow::write_gate_receipt(tree, path, doc, candidate, store_dir, |sdir, rdoc| {
            let method_sha = gr::method_digest(&json!({"widths": self.widths, "surface": self.surface}));
            let cmd_val = json!(["fleetd", "tick", "console_follow", "walk"]);
            let digests = gr::hash_repo_inputs(repo, candidate, &self.surface);
            let opts = gr::ReceiptWriteOpts {
                producer: fleetd_fab::console_follow::WALKER, written_at: None, method_sha256: Some(&method_sha),
                runner: digests.as_ref().map(|_| "fleetd.console_follow"), command: digests.as_ref().map(|_| &cmd_val), input_digests: digests.as_ref(),
            };
            gr::write_receipt(sdir, candidate, "console-pass", rdoc, &opts).map(|_| ())
        })
    }
}

fn calibrate(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_hooks::calibrate::tick_main(
        args,
        fleet_home().map(|h| h.join("_global")),
        out,
        err,
        |global, room, text| post_machine_row(global, room, "calibrate", text, None).map(|_| ()),
    )
}

fn strip_state_root(args: &[String]) -> Result<(Option<PathBuf>, Vec<&str>), String> {
    let (mut root, mut rest, mut i) = (None, Vec::with_capacity(args.len()), 0);
    while i < args.len() {
        if args[i] == "--state-root" {
            let Some(dir) = args.get(i + 1).filter(|v| !v.is_empty()) else {
                return Err("--state-root needs a directory".into());
            };
            root = Some(PathBuf::from(dir));
            i += 2;
            continue;
        }
        rest.push(args[i].as_str());
        i += 1;
    }
    Ok((root, rest))
}

fn write_cmd(res: &fleetd_housekeeping::CommandOutput, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if !res.stdout.is_empty() {
        let _ = writeln!(out, "{}", res.stdout.trim_end_matches('\n'));
    }
    if !res.stderr.is_empty() {
        let _ = writeln!(err, "{}", res.stderr.trim_end_matches('\n'));
    }
    res.rc
}

/// `fleet tmp-quota run|check` (duty 13, fleetd_housekeeping::tmp_quota::serve_tmp_quota).
fn tmp_quota(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (state_root, words) = match strip_state_root(args) {
        Ok(v) => v,
        Err(why) => {
            let _ = writeln!(err, "tmp-quota: {why}");
            return 2;
        }
    };
    let Some(global) = state_root.or_else(|| global_dir(&[])) else {
        let _ = writeln!(err, "tmp-quota: no fleet home: set FLEET_HOME or pass --state-root");
        return 2;
    };
    let settings = fleetd_housekeeping::settings::Settings::load(&global);
    let conf = fleetd_housekeeping::tmp_quota::TmpQuotaConfig::from_settings(&settings).with_test_env(&global);
    let front_root = crate::listen::state_root_from_env().unwrap_or_else(|_| global.join(crate::listen::DEFAULT_ROOT_DIR));
    crate::bind_web_leg(&front_root, &global);
    let pager = |text: &str| fleetd_actuators::notify_cli::owner_push(&global, text, "tmp quota", "storm", "tmp-quota", None);
    let res = fleetd_housekeeping::tmp_quota::serve_tmp_quota(&words, &conf, &global, fleetd_housekeeping::unix_now_f64(), &pager);
    write_cmd(&res, out, err)
}

/// `fleet vitals collect [--dry] [--json]` (duty 13, fleetd_housekeeping::vitals::serve_cli).
fn vitals(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (state_root, words) = match strip_state_root(args) {
        Ok(v) => v,
        Err(why) => {
            let _ = writeln!(err, "vitals: {why}");
            return 2;
        }
    };
    let Some(global) = state_root.or_else(|| global_dir(&[])) else {
        let _ = writeln!(err, "vitals: no fleet home: set FLEET_HOME or pass --state-root");
        return 2;
    };
    let settings = fleetd_housekeeping::settings::Settings::load(&global);
    let vs = fleetd_housekeeping::vitals::VitalsSettings::from_settings(&settings);
    let front_state = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let fleet_home = global.parent().unwrap_or(&global);
    let fab = fleetd_infra::fabhome::beside(fleet_home);
    let res = fleetd_housekeeping::vitals::serve_cli(
        &vs,
        &front_state,
        &fab,
        &words,
        fleetd_housekeeping::unix_now_s(),
        |host| fleetd_housekeeping::vitals::probe_box(&vs, host),
    );
    write_cmd(&res, out, err)
}

/// `fleetd tick testsize run [--state-root DIR] [--dry-run]`: one pass of the two test keepers. The first measures what
/// each finished day added to fleet's own tests and, after a day over zero, puts the list of what grew on one open row for its reader. The
/// second reads what every project's test commands cost on Fab ([`crate::testtime`]): one row at a time per project, for its
/// lead. `--dry-run` says what the second would open, and opens nothing.
fn testsize(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let dry = args.iter().any(|a| a == "--dry-run");
    let mut rc = 0;
    if !dry {
        match testsize_pass(args) {
            Ok(line) => {
                let _ = writeln!(out, "testsize: {line}");
            }
            Err(why) => {
                let _ = writeln!(err, "testsize: {why}");
                rc = 1;
            }
        }
    }
    match testtime_pass(args, dry) {
        Ok(lines) => {
            for line in lines {
                let _ = writeln!(out, "testtime: {line}");
            }
        }
        Err(why) => {
            let _ = writeln!(err, "testtime: {why}");
            rc = 1;
        }
    }
    rc
}

fn testtime_pass(args: &[String], dry: bool) -> Result<Vec<String>, String> {
    let global = strip_state_root(args)?.0.or_else(|| global_dir(&[])).ok_or("no fleet home: set FLEET_HOME or pass --state-root")?;
    // `tasks.fab_home` is the task settings' own key, in no catalog.
    let own_home = fleetd_tasks::settings::Settings::load(&global).map(|st| st.union_fab_home.clone()).unwrap_or_default();
    let fab_home = fleetd_tasks::commitproof::fab_home_for(&global, &own_home);
    let fabd = cost_sources(&global, &fab_home).fabd_state.join("fabd.sqlite3");
    let row_open = |id: &str| -> Result<bool, String> {
        Ok(!matches!(fleetd_tasks::Tasks::open(&global).state_of(id)?.as_deref(), Some("done" | "abandoned")))
    };
    let mut file = |filing: &fleetd_gates::land::ports::Filing, path: Option<&str>| {
        let mut words = crate::landtasks::report_args(filing);
        if let Some(path) = path {
            // Before the `--` that begins the title.
            let at = words.iter().rposition(|w| w == "--").unwrap_or(words.len());
            words.splice(at..at, ["--ref".to_owned(), path.to_owned()]);
        }
        report_at_front(&global, words)
    };
    crate::testtime::pass(&global, &fab_home, &fabd, now_f64() as i64, dry, crate::testtime::Doors { row_open: &row_open, file: &mut file })
}

/// The running front opens a keeper's row, over its own socket: it holds the store of identities, and a second opening of it
/// is refused.
fn file_at_front(global: &Path, filing: &fleetd_gates::land::ports::Filing) -> Result<String, String> {
    report_at_front(global, crate::landtasks::report_args(filing))
}

/// One `task report` of these words, asked of the running front.
fn report_at_front(global: &Path, words: Vec<String>) -> Result<String, String> {
    use fleetd_seats::keycheck::Front;
    let root = crate::listen::state_root_from_env().unwrap_or_else(|_| global.join(crate::listen::DEFAULT_ROOT_DIR));
    let [run, sock] = crate::listen::SOCKET_REL;
    let mut front = FrontSocket(root.join(run).join(sock), 16 << 20);
    let asked = json!({"op": "task.report", "args": words, "cwd": global.to_string_lossy(), "whole": true});
    let reply = front.call(&root.join(crate::keys::ADMIN_KEY_FILE), asked, Duration::from_secs(60))?;
    if reply["ok"] != json!(true) {
        return Err(reply["error"].as_str().map_or_else(|| reply.to_string(), str::to_owned));
    }
    crate::landtasks::row_in(&crate::landtasks::said(&reply["data"])?)
}

/// A test day begins at midnight in America/Los_Angeles, summer time aside.
fn testsize_day(now: i64) -> i64 {
    (now - 8 * 3600).div_euclid(86_400) * 86_400 + 8 * 3600
}
/// A day whose tests grew by less than this wants no reading.
const TESTSIZE_DAY_LEAST: f64 = 8192.0;

/// The reading list of a day whose tests grew over all crates: (test file or file with test modules, bytes), most first.
fn testsize_reading(report: &Value) -> Vec<(String, f64)> {
    let units = || report["units"].as_array().into_iter().flatten();
    let mut out = Vec::new();
    if units().filter_map(|u| u["day_bytes"].as_f64()).sum::<f64>() < TESTSIZE_DAY_LEAST {
        return out;
    }
    for unit in units() {
        let files = unit["grew"].as_array().into_iter().flatten();
        out.extend(files.filter_map(|f| Some((f["file"].as_str()?.to_owned(), f["delta_bytes"].as_f64()?))));
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

/// Who reads the list: the project's own fab setting `tests.reader`, else the fleet's fab home's; else its lead.
fn testsize_named_reader(fab_home: &Path, project: &str) -> Option<String> {
    [project, "_global"].iter().find_map(|folder| {
        let raw = fleetd_infra::fs::read_regular(&fab_home.join(folder).join("settings.json")).ok()?;
        let said = serde_json::from_slice::<Value>(&raw).ok()?;
        said["tests.reader"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
    })
}

// writes: fleet's own
fn testsize_pass(args: &[String]) -> Result<String, String> {
    let global = strip_state_root(args)?.0.or_else(|| global_dir(&[])).ok_or("no fleet home: set FLEET_HOME or pass --state-root")?;
    let now = now_f64() as i64;
    // The day that ended last: it is read once, whole.
    let day = testsize_day(now) - 86_400;
    let date = fleetd_infra::time::epoch_ts(day)[..10].to_owned();
    let book = global.join("testsize-rows.json");
    let read = |path: &Path| -> Result<Value, String> {
        let raw = fleetd_infra::fs::read_regular(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))
    };
    if book.exists() && read(&book)?["day"] == day {
        return Ok(format!("{date} is read"));
    }
    let done = || {
        let text = serde_json::to_vec(&json!({"day": day})).map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(&book, &text, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", book.display()))
    };
    // The measured repo: land.meter.repo when named, else the release this binary runs from's home repository.
    let home = global.parent().unwrap_or(&global);
    let tree = crate::phase::own_release_root();
    let repo = fleetd_gates::escalation::measured_repo(home, tree.as_deref())
        .ok_or("no checkout is measured: land.meter.repo names none, and no release names its home repository")?;
    // The release this front runs from: `<release>/bin/checks` measures, by `<release>/checks/settings.json`.
    let release = tree.clone()
        .or_else(|| fleetd_seats::duty::running_image().ok().and_then(|exe| Some(exe.parent()?.parent()?.to_path_buf())))
        .filter(|root| root.join("bin").join("checks").is_file())
        .ok_or("no checks binary beside the running front")?;
    let (state, report) = (global.join("testsize-hand.json"), global.join("testsize-report.json"));
    let mut cmd = std::process::Command::new(release.join("bin").join("checks"));
    cmd.arg("testsize-hand").arg("-root").arg(&repo).arg("-settings").arg(release.join("checks").join("settings.json"));
    cmd.arg("-state").arg(&state).arg("-report").arg(&report).arg("-since").arg(fleetd_infra::time::epoch_ts(day));
    let got = cmd.output().map_err(|e| format!("the measuring hand did not start: {e}"))?;
    if !got.status.success() {
        return Err(format!("the measuring hand: {}", String::from_utf8_lossy(&got.stderr).trim()));
    }
    let files = testsize_reading(&read(&report)?);
    if files.is_empty() {
        done()?;
        return Ok(format!("tests did not grow enough since {date} to be read"));
    }
    let lead = fleetd_gates::escalation::lead(home, &fleetd_infra::fabhome::beside(home), tree.as_deref()).ok_or("no lead to read the tests")?;
    // `tasks.fab_home` is the task settings' own key, in no catalog.
    let own_home = fleetd_tasks::settings::Settings::load(&global).map(|st| st.union_fab_home.clone()).unwrap_or_default();
    let fab_home = fleetd_tasks::commitproof::fab_home_for(&global, &own_home);
    // Fleet's own tests are measured; fab knows that project as fleet-dev.
    let reader = testsize_named_reader(&fab_home, "fleet-dev").unwrap_or_else(|| lead.clone());
    let mut list: String = files.iter().take(60).map(|(f, b)| format!("\n  +{b:.0} bytes  {f}")).collect();
    if files.len() > 60 {
        list.push_str(&format!("\n  and {} smaller ones, in testsize-report.json", files.len() - 60));
    }
    // One cause a project: while its row is open, a later day is counted onto it and its list joins the row.
    let mut filing = fleetd_gates::land::ports::Filing {
        cause: "testsize-reading".to_owned(),
        event_id: format!("testsize-reading/{day}"),
        title: "which new tests guard the same danger as another, and which guard nothing?".into(),
        act: "read the new tests in the files listed and answer the two questions".into(),
        note: format!("Tests grew since {date}. Which of the tests added then guard the same danger as another (make them rows of one table), and which guard nothing? No number to reach. A test guards something when a fault it catches would hurt: money, a login, a secret, lost data, a refusal, a revert, a release, or one that reached people. Name each test and what else proves the same (path:line). Files that grew, most first:{list}"),
        priority: "P2".into(),
        project: "fleet".to_owned(),
        owner: reader,
        due: "24h".into(),
    };
    let id = match file_at_front(&global, &filing) {
        Err(why) if filing.owner != lead => {
            filing.note = format!("{} It was meant for {}: {why}.", filing.note, filing.owner);
            filing.owner = lead;
            file_at_front(&global, &filing)
        }
        done => done,
    }
    .map_err(|why| format!("the reading row was not filed: {why}"))?;
    done()?;
    Ok(format!("{id} holds {date}: {} files to read", files.len()))
}

#[cfg(test)]
mod tests {
    use super::{install_release_follower, run_release_follower, FollowSubcmd, TICKS};
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn parse_follow_default(args: &[String]) -> Result<FollowSubcmd, String> { super::parse_follow_words(args, fleetd_release::release_follower::CHANNEL_DEFAULT) }

    static CHECK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn export_check_worker_never_uses_a_partial_or_late_verdict() {
        let _serial = CHECK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::ffi::{OsStr, OsString};
        use std::time::Duration;
        let run = |script: &str| {
            let args = [OsString::from("-c"), OsString::from(script)];
            super::run_check(OsStr::new("sh"), &args, Duration::from_millis(250))
        };
        let refused = |reply: serde_json::Value, why: &str| {
            assert_eq!(reply["rc"], 2, "{reply}");
            let v: serde_json::Value = serde_json::from_str(reply["lines"][0].as_str().unwrap()).unwrap();
            assert_eq!(v["ok"], false);
            assert!(v["unmeasured"].as_str().unwrap().contains(why), "{v}");
        };
        let ok = r#"printf '%s' '{"rc":0,"lines":["checked"],"notes":[]}'"#;
        let occupied = super::CHECK_SLOT.lock().unwrap();
        refused(run(ok), "busy");
        drop(occupied);
        refused(run(&format!("{ok}; exec sleep 3")), "timed out");
        refused(run(&format!("{ok}; kill -KILL $$")), "failed");
        refused(run("printf '{'"), "complete answer");
        assert_eq!(run(ok)["lines"][0], "checked");
    }

    #[test]
    fn export_check_worker_reports_status_and_oversize_without_leaking_stderr() {
        let _serial = CHECK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::ffi::{OsStr, OsString};
        use std::time::Duration;
        let run = |script: &str| {
            let args = [OsString::from("-c"), OsString::from(script)];
            super::run_check(OsStr::new("sh"), &args, Duration::from_secs(5))
        };
        let marker = "SYNTHETIC-PRIVATE-STDERR-MARKER-NEVER-ECHO";
        let nonzero = run(&format!("printf '%s\\n' '{marker}' >&2; exit 2"));
        assert_eq!(nonzero["rc"], 2, "{nonzero}");
        let v: serde_json::Value = serde_json::from_str(nonzero["lines"][0].as_str().unwrap()).unwrap();
        let why = v["unmeasured"].as_str().unwrap();
        assert!(why.contains("exit 2"), "expected exit code in unmeasured: {why}");
        assert!(!nonzero.to_string().contains(marker), "raw stderr leaked into reply: {nonzero}");

        let killed = run(&format!("printf '%s\\n' '{marker}' >&2; kill -KILL $$"));
        let vk: serde_json::Value = serde_json::from_str(killed["lines"][0].as_str().unwrap()).unwrap();
        assert!(vk["unmeasured"].as_str().unwrap().contains("signal 9"), "{vk}");
        assert!(!killed.to_string().contains(marker), "raw stderr leaked into signal reply: {killed}");

        let over = crate::settings::MAX_WIRE_FRAME_BYTES as usize + 64;
        let oversize = run(&format!("head -c {over} /dev/zero | tr '\\0' 'x'"));
        let vo: serde_json::Value = serde_json::from_str(oversize["lines"][0].as_str().unwrap()).unwrap();
        assert!(vo["unmeasured"].as_str().unwrap().contains("exceeded frame limit"), "{vo}");
    }

    #[test]
    fn export_check_worker_only_accepts_parsed_checks() {
        let check = |args: &[&str]| fleetd_release::duty::is_export_check(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(check(&["export", "HEAD", "--check"]));
        assert!(check(&["export", "HEAD", "--check", "--all-tracked", "--names-file", "fixture"]));
        assert!(check(&["export", "HEAD", "--check", "--to", "target"]));
        assert!(!check(&["export", "HEAD", "--to", "target"]));
        assert!(!check(&["export", "HEAD", "--dry-run", "--check"]));
        assert!(!check(&["export", "HEAD", "--check", "--unknown"]));
        assert!(!check(&["export", "follow", "run"]));
    }

    static CURRENT_TEST_N: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "fleetd-tick-{tag}-{}-{}",
            std::process::id(),
            CURRENT_TEST_N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).expect("temp dir");
        d
    }

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    struct RecordingHost {
        calls: Vec<Vec<String>>,
    }

    impl fleetd_release::release_follower::Host for RecordingHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            self.calls.push(argv.to_vec());
            if argv.iter().any(|a| a == "hook-certify") {
                let deny = argv.last().is_some_and(|e| e.contains("find /"));
                return (
                    0,
                    if deny {
                        "{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\"}}".to_owned()
                    } else {
                        String::new()
                    },
                );
            }
            (0, String::new())
        }
        fn sleep(&mut self, _secs: u64) {}
        fleetd_release::front_process!(none);
    }

    /// The table names each pass at most once: `run_with_io` resolves a name with `.find()` (first match wins), so a duplicate row silently shadows its twin.
    #[test]
    fn the_tick_table_names_each_pass_at_most_once() {
        let mut rows_per_name: BTreeMap<&str, usize> = BTreeMap::new();
        for t in TICKS {
            *rows_per_name.entry(t.name).or_insert(0) += 1;
        }
        let dup: Vec<(&str, usize)> = rows_per_name.iter().filter(|(_, &n)| n > 1).map(|(k, &n)| (*k, n)).collect();
        assert!(
            dup.is_empty(),
            "TICKS names a pass more than once ({dup:?}); run_with_io's .find() takes the first row, so a stale None \
             beside a live Some answers not_implemented for a pass the tree holds"
        );
    }

    // danger: false-green: a pass by hand puts a release live, and the unit's journal, which the public release reads as the record
    // of what was live, still names the one before.
    #[test]
    fn only_the_followers_own_unit_runs_the_pass_that_deploys() {
        let own = format!("{}.service", fleetd_release::release_follower::unit_base(fleetd_release::release_follower::CHANNEL_DEFAULT));
        for (unit, runs) in [(None, false), (Some(own.replace("follow", "lag")), false), (Some(own.clone()), true)] {
            let global = temp_dir("follow-unit").join("_global");
            fs::create_dir_all(&global).unwrap();
            let mut s = super::follower_settings(&global, 1_700_000_000);
            s.enabled = false;
            s.watch.own_unit = unit.clone();
            let page = |_: &str, _: &str, _: &str| Err::<(), String>("no page here".into());
            let mut host = fleetd_release::release_follower::RealHost { timeout_s: 1, lag_page: &page };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = super::follow_pass(&s, &mut host, 1_700_000_000, &mut out, &mut err);
            let said = String::from_utf8_lossy(&err);
            assert_eq!(s.scratch.exists(), runs, "{unit:?}: {said}");
            assert_eq!((rc == 2, said.contains(&format!("systemctl --user start {own}"))), (!runs, !runs), "{unit:?}: {said}");
        }
    }

    #[test]
    fn release_follow_current_refuses_unknown_subcommands_and_flags() {
        for by_hand in [&["follow", "--channel", "current"][..], &["follow", "run", "--channel", "current"]] {
            assert!(parse_follow_default(&words(by_hand)).unwrap_err().contains("runs in its unit"), "{by_hand:?}");
        }
        assert_eq!(
            parse_follow_default(&words(&["follow", "run", "--channel", "current", "--timer"])),
            Ok(FollowSubcmd::Run)
        );
        assert_eq!(
            parse_follow_default(&words(&["follow", "--channel", "current", "run", "--timer"])),
            Ok(FollowSubcmd::Run)
        );
        assert_eq!(
            parse_follow_default(&words(&["follow", "install", "--channel", "current"])),
            Ok(FollowSubcmd::Install)
        );
        assert_eq!(
            parse_follow_default(&words(&["follow", "--channel", "current", "install"])),
            Ok(FollowSubcmd::Install)
        );

        assert_eq!(
            parse_follow_default(&words(&["follow", "seat-config", "--channel", "current", "--state-root", "/estate"])),
            Ok(FollowSubcmd::SeatConfig)
        );
        assert!(parse_follow_default(&words(&["follow", "seat-config", "--channel", "current", "--timer"])).is_err());
        assert_eq!(
            parse_follow_default(&words(&["follow", "flip-units", "--channel", "current", "--state-root", "/estate"])),
            Ok(FollowSubcmd::FlipUnits)
        );
        assert!(parse_follow_default(&words(&["follow", "flip-units", "--channel", "current", "--timer"])).is_err());
        assert!(parse_follow_default(&words(&["follow", "run", "--channel", "current", "--state-root", "/estate"])).is_err());

        let ch = fleetd_release::release_follower::CHANNEL_DEFAULT;
        let with = |word: &[&str]| {
            let mut v = words(word);
            v.extend(words(&["--channel", ch, "--json"]));
            v
        };
        assert_eq!(parse_follow_default(&with(&["follow", "status"])), Ok(FollowSubcmd::Status));
        for bad in [with(&["follow", "lag"]), with(&["follow", "units"]), with(&["follow"])] {
            let said = parse_follow_default(&bad).unwrap_err();
            assert!(said.contains("`fab release follow status --json`"), "{bad:?}: {said}");
        }

        // main's --break-glass (merged with this parser): its words parse as Run; parse_release_argv validates them there.
        assert_eq!(
            parse_follow_default(&words(&["follow", "--channel", "current", "--break-glass", "abc", "--actor", "a", "--reason", "r"])),
            Ok(FollowSubcmd::Run)
        );
        assert!(parse_follow_default(&words(&["follow", "install", "--channel", "current", "--break-glass", "abc"])).is_err());
        assert!(parse_follow_default(&words(&["follow", "--channel", "current", "--actor", "a"])).is_err());

        let t = temp_dir("current-subcmd");
        let global = t.join("_global");
        fs::create_dir_all(&global).expect("global dir");
        for bad in [
            words(&["follow", "--help", "--channel", "current"]),
            words(&["follow", "install", "--channel", "current", "--timer"]),
            words(&["follow", "run", "--dry-run", "--channel", "current"]),
            words(&["follow", "status", "--channel", "current", "--timer"]),
            words(&["follow", "status", "extra", "--channel", "current"]),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let rc = run_release_follower(&global, &bad, 1_700_000_000, &mut out, &mut err);
            assert_eq!(rc, 2, "must refuse {bad:?}, stderr={}", String::from_utf8_lossy(&err));
            assert!(out.is_empty(), "refused {bad:?} must write nothing to stdout");
            let stderr = String::from_utf8_lossy(&err);
            assert!(stderr.contains("usage:"), "refused {bad:?} must show usage, got {stderr}");
            assert!(
                !global.join(".state/release-follow-current").exists(),
                "refused {bad:?} must not create scratch dir"
            );
        }
        assert!(follow_status(&global).get("release_lag").is_some());
        let _ = fs::remove_dir_all(&t);
    }

    /// An estate for the row verbs over a real repository: main's newest commit is live. -> (its root, the fleet global, the settings, live)
    fn row_estate(name: &str) -> (std::path::PathBuf, std::path::PathBuf, fleetd_release::release_follower::ReleaseFollowerSettings, String) {
        let root = temp_dir(name);
        let global = root.join("_global");
        fs::create_dir_all(&global).unwrap();
        let repo = root.join("main");
        fs::create_dir_all(&repo).unwrap();
        let git_ = |ws: &[&str]| assert!(std::process::Command::new("git").args(ws).current_dir(&repo).status().unwrap().success());
        git_(&["init", "-q", "."]);
        git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "live"]);
        let live = String::from_utf8_lossy(&std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&repo).output().unwrap().stdout).trim().to_owned();
        git_(&["update-ref", "refs/remotes/origin/main", &live]);
        let mut s = super::follower_settings(&global, 1_700_000_000);
        s.unit_dir = global.join("systemd/user");
        (s.repo, s.hook_homes, s.enabled) = (repo.clone(), Some(global.clone()), false);
        std::fs::write(global.join("settings.json"), "{\"release.watch\": \"none\"}").unwrap();
        fs::create_dir_all(&s.estate_root).unwrap();
        let drop_in = s.unit_dir.join(format!("{}.d", s.front_unit)).join("30-front.conf");
        fs::create_dir_all(drop_in.parent().unwrap()).unwrap();
        fs::write(&drop_in, format!("[Service]\nExecStart=\nExecStart={}/releases/{}/bin/fleetd\n", s.estate_root.display(), live)).unwrap();
        (root, global, s, live)
    }

    /// danger: release: a sound release is undone by a word whose writer did not know that it does that.
    #[test]
    fn a_row_for_the_release_being_switched_is_written_only_when_its_taking_back_is_said() {
        const NOW: u64 = 1_700_000_000;
        let (root, global, s, live) = row_estate("row-trial");
        let git_ = |ws: &[&str]| { let out = std::process::Command::new("git").args(ws).current_dir(&s.repo).output().unwrap(); assert!(out.status.success(), "{out:?}"); String::from_utf8_lossy(&out.stdout).trim().to_owned() };
        let commit = |what: &str| { git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", what]); git_(&["rev-parse", "HEAD"]) };
        let (under, asked, other) = (commit("under it"), commit("asked for by name"), commit("another"));
        git_(&["update-ref", "refs/remotes/origin/main", &other]);
        let intent = serde_json::json!({"ts": NOW - 200, "phase": "intent", "sha": asked, "actor": "an-asker", "reason": "the one switch", "ttl_secs": 7200, "expires_at": NOW + 7000});
        fs::write(fleetd_release::release_follower::breakglass_ledger(&s), format!("{intent}\n")).unwrap();
        let page = |_: &str, _: &str, _: &str| Err::<(), String>("no page here".into());
        let mut host = fleetd_release::release_follower::RealHost { timeout_s: 30, lag_page: &page };
        let mut row = |sha: &str, more: &[&str]| {
            let argv = words(&[&["follow", "not-without", sha, "--actor", "a-seat", "--reason", "nothing newer goes live"][..], more].concat());
            let said = super::follow_rows(&global, &s, &mut host, &argv, NOW).unwrap();
            let stands: Vec<_> = fleetd_release::release_follow_rows::standing(&s).unwrap().into_iter().filter_map(|r| r.bad).collect();
            for bad in &stands { fs::remove_file(s.estate_root.join(format!("not-without/{bad}.json"))).unwrap(); }
            (said, stands)
        };
        let zone = fleetd_infra::time::Zone::local();
        // Asked for and not switched to yet, then on trial.
        for since in [NOW - 200, NOW - 100] {
            if since == NOW - 100 {
                let trial = serde_json::json!({"from": live, "to": asked, "at": since, "prior_drop_in": [], "prior_drop_in_mode": 420, "prior_image": "", "before": {"pid": 1, "start_ticks": 1, "boot_id": "b", "restarts": 0}, "phase": "prepared"});
                fs::write(s.estate_root.join("follow-activation.json"), trial.to_string()).unwrap();
            }
            let says = format!("THIS TAKES BACK {}, which is being switched since {} {}, asked by an-asker", &asked[..12], zone.clock_12h(since as i64), zone.abbr_at(since as i64));
            // The release goes back for a commit that it brings, as for itself.
            for (bad, more) in [(&asked, &[][..]), (&asked, &["--take-back", &other]), (&under, &[]), (&under, &["--cure", &other])] {
                let (said, stands) = row(bad, more);
                assert!(stands.is_empty() && said.as_ref().is_err_and(|why| why.contains(&says) && why.contains(&format!("--take-back {}", &asked[..12]))), "{said:?} {stands:?}");
            }
            for bad in [&asked, &under] { assert_eq!(row(&bad[..12], &["--take-back", &asked[..12].to_uppercase()]).1, std::slice::from_ref(bad), "said, and written"); }
            assert_eq!(row(&under, &["--cure", &asked]).1, std::slice::from_ref(&under), "the release holds the cure and stays");
            assert_eq!(row(&other, &[]).1, std::slice::from_ref(&other), "a row for any other commit needs no second word");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// The product's own arm: `fleetd tick release follow not-without BAD --ttl SECS`, measured through the flag itself.
    #[test]
    fn a_ttl_wish_over_the_most_a_row_may_ask_for_is_cut_and_says_so() {
        let (root, global, s, live) = row_estate("ttl-cut");
        let page = |_: &str, _: &str, _: &str| Err::<(), String>("no page here".into());
        let mut host = fleetd_release::release_follower::RealHost { timeout_s: 30, lag_page: &page };
        let most = 259_200;
        let argv = words(&["follow", "not-without", &live, "--actor", "a-seat", "--reason", "it holds back", "--ttl", &format!("{}", most + 1)]);
        let said = super::follow_rows(&global, &s, &mut host, &argv, 1_700_000_000).unwrap().expect("recorded");
        assert!(said.contains(&format!("cut to {most} s")), "the cut must be said, got {said}");
        let rows = fleetd_release::release_follow_rows::standing(&s).unwrap();
        assert_eq!(rows.len(), 1, "one row must stand, got {rows:?}");
        assert_eq!(rows[0].until, 1_700_000_000 + most, "the row must end at the most, not at the wish");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn release_follow_current_lag_reaches_the_joined_inbox_once_without_a_seat() {
        use fleetd_chat::{deliverable, pending, store::{dm_room, ChatStore}};
        let global = temp_dir("lag-inbox");
        let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
        let chat = root.join(crate::settings::Settings::load(&global).unwrap().chat_dir);
        fs::create_dir_all(&chat).unwrap();
        let store = ChatStore::new(&chat, &root);
        let seat = "fixture-lead";
        let room = dm_room(seat);
        let key = "release-lag/abcdef123456-1234";
        let text = fleetd_release::releaselag::render_page(key, seat, "31 commits behind");
        use fleetd_release::release_follower::{Host, RealHost};
        let lag_page = |to: &str, text: &str, key: &str| super::release_lag_page(&global, &root, to, text, key);
        let mut host = RealHost { timeout_s: 120, lag_page: &lag_page };
        let mut send = |body: &str| host.page_lag(seat, body, key);
        let roster = chat.join(".roster.json");
        for bad in ["not json", "{}", r#"{"another":{}}"#, r#"{"fixture-lead":{},"Fixture-Lead":{}}"#] {
            fs::write(&roster, bad).unwrap();
            assert!(send(&text).unwrap_err().contains("recipient UNKNOWN"));
        }
        fs::write(&roster, r#"{"fixture-lead":{}}"#).unwrap();
        assert!(send("plain speech").is_err());
        assert!(send(&fleetd_release::releaselag::render_page(key, "another", "stale")).is_err());
        assert!(!store.room_path(&room).exists());
        send(&text).unwrap();
        send(&text).unwrap();
        assert!(send(&fleetd_release::releaselag::render_page(key, seat, "changed")).is_err());
        let rows = fleetd_chat::read::read_room_all(&store, &room).unwrap();
        assert_eq!(rows.len(), 1);
        let doc = serde_json::to_value(&rows[0]).unwrap();
        let row = doc.as_object().unwrap();
        assert!(deliverable::deliverable(&store.settings(), row, seat, &room, &Default::default(), false, true), "not a beacon wake: {doc}");
        assert!(pending::is_ask(row, &[seat.into()]), "not an obligation: {doc}");
        assert_eq!(row["dm"], seat);
        assert_eq!(row["text"], text);
        assert!(!pending::is_ask(row, &["another".into()]));
        let _ = fs::remove_dir_all(global);
    }

    /// `status` reads the follower's record and runs no tick: it writes nothing.
    fn follow_status(global: &Path) -> serde_json::Value {
        let mut last = serde_json::Value::Null;
        for status in [words(&["follow", "status", "--channel", "current"]), words(&["follow", "--channel", "current", "status"])] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = run_release_follower(global, &status, 1_700_000_000, &mut out, &mut err);
            assert_eq!(rc, 0, "status {status:?}: {}", String::from_utf8_lossy(&err));
            let doc: serde_json::Value = serde_json::from_slice(&out).expect("status prints JSON");
            assert_eq!(doc["channel"], "current");
            assert!(doc.get("release_lag").is_some() && doc.get("lag_settings").is_some(), "{doc}");
            assert!(!global.join(".state/release-follow-current").exists(), "status must not create the scratch dir");
            last = doc;
        }
        last
    }

    /// Both settings that name a seat ship empty: the follower's pages go to the lead the land service resolves from the
    /// project's roster, and the inbox takes one. An estate with no lead says on /health that a page reached nobody.
    #[test]
    fn the_followers_pages_go_to_the_rosters_lead_when_no_setting_names_one() {
        let t = temp_dir("follow-page-seat");
        let (global, repo) = (t.join("_global"), t.join("repo"));
        let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
        let put = |path: &Path, doc: serde_json::Value| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, doc.to_string()).unwrap();
        };
        fs::create_dir_all(&repo).unwrap();
        put(&global.join("settings.json"), serde_json::json!({"release.follow.repo": repo}));
        put(&global.join("registry.json"), serde_json::json!({"projects": {"product": {"path": repo}}}));
        let roster = root.join("chat/.roster.json");
        let seats = |doc: serde_json::Value| {
            put(&roster, doc);
            let doc = follow_status(&global);
            (doc["page_seat"].as_str().unwrap().to_owned(), doc["lag_settings"]["seat"].as_str().unwrap().to_owned())
        };
        assert_eq!(seats(serde_json::json!({"worker": {"project": "product", "role": "builder"}})), (String::new(), String::new()), "no lead is invented");
        let both = "roster-lead".to_owned();
        assert_eq!(seats(serde_json::json!({"roster-lead": {"project": "product", "role": "lead"}})), (both.clone(), both.clone()));
        // The seat that holds the release takes both while it is on the roster and not at rest; then the lead does.
        put(&global.join("settings.json"), serde_json::json!({"release.follow.repo": repo, "incidents.board_owners": ["layer:release=holder"]}));
        let lead_row = serde_json::json!({"project": "product", "role": "lead"});
        assert_eq!(seats(serde_json::json!({"roster-lead": lead_row, "holder": {}})), ("holder".to_owned(), "holder".to_owned()));
        assert_eq!(seats(serde_json::json!({"roster-lead": lead_row})), (both.clone(), both.clone()));
        assert!(follow_status(&global)["lag_settings"]["why"].as_str().unwrap().contains("holds layer:live is gone"));
        let key = "release-not-judged/abcdef123456";
        super::release_lag_page(&global, &root, &both, &fleetd_release::releaselag::render_page(key, &both, "no canary judged it"), key).expect("the lead's inbox takes the page");

        use fleetd_console::health::FrontHealth;
        let meter = crate::meter::Meter::default();
        meter.bind_attempts(std::sync::Weak::new(), global.clone());
        assert!(meter.faults().is_empty(), "{:?}", meter.faults());
        put(&fleetd_release::release_follower::estate_root(&global).join("follow-state.json"),
            serde_json::json!({"owed_pages": {"release-not-judged/abc": {"body": "b", "since": 1, "why": "no active lead"}}}));
        assert_eq!(meter.faults(), vec!["release page release-not-judged/abc reached nobody: no active lead".to_owned()]);
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn release_follow_current_lag_only_dispatches_the_exact_timer_argv() {
        let args = words(&["follow", "lag", "--channel", "current", "--timer"]);
        assert_eq!(parse_follow_default(&args), Ok(FollowSubcmd::Lag));
        for bad in [
            words(&["follow", "lag", "--timer"]),
            words(&["follow", "lag", "--channel", "prior", "--timer"]),
            words(&["follow", "lag", "--channel", "current"]),
            words(&["follow", "lag", "--timer", "--channel", "current"]),
            words(&["follow", "lag", "--channel", "current", "--timer", "--timer"]),
            words(&["follow", "lag", "--channel", "current", "--channel", "current", "--timer"]),
            words(&["follow", "lag", "--channel", "current", "--timer", "--break-glass", "abc"]),
            words(&["follow", "lag", "--channel", "current", "--timer", "run"]),
            words(&["follow", "lag", "install", "--channel", "current"]),
        ] {
            assert!(parse_follow_default(&bad).is_err(), "must refuse {bad:?}");
        }

        let global = temp_dir("current-lag");
        let estate = fleetd_release::release_follower::estate_root(&global);
        assert!(estate.starts_with(&global));
        fs::create_dir_all(&estate).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_release_follower(&global, &args, 1_700_000_000, &mut out, &mut err), 1);
        assert!(String::from_utf8_lossy(&err).contains("the release follower has left no record of a tick"), "{}", String::from_utf8_lossy(&err));
        assert!(out.is_empty());
        err.clear();
        fs::write(estate.join("follow-state.json"), "not json").unwrap();
        assert_eq!(run_release_follower(&global, &args, 1_700_000_300, &mut out, &mut err), 1);
        assert!(String::from_utf8_lossy(&err).contains("parse"));
        assert!(out.is_empty());
        assert!(!global.join(".state/release-follow-current").exists());
        assert!(!estate.join("follow.lock").exists());
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn release_follow_current_install_enforces_guard_estate_and_40_hex_sha() {
        let t = temp_dir("current-install");
        let prior = t.join("estate");
        let current = prior.join("runtime");
        let units = t.join("units");
        let sha = "1e61765747e6a6f0baecb4119ae67ea6a3516974";
        fs::create_dir_all(prior.join("releases/priorsha")).expect("prior");
        std::os::unix::fs::symlink("releases/priorsha", prior.join("current")).expect("current");
        std::os::unix::fs::symlink("releases/priorsha", prior.join("front")).expect("front");
        let valid_release = current.join("releases").join(sha);
        fs::create_dir_all(valid_release.join("bin")).expect("current bin");
        fs::create_dir_all(valid_release.join("entry-points")).expect("entry-points");
        for bin in ["bin/fleetc", "bin/fabclient", "bin/fabc-client"] {
            fs::write(valid_release.join(bin), b"elf").expect("write bin");
            fs::set_permissions(valid_release.join(bin), fs::Permissions::from_mode(0o755)).expect("chmod bin");
        }
        fs::write(valid_release.join("routes-client.json"), b"{}").expect("routes-client");
        for name in ["fleet", "lab", "fab"] {
            std::os::unix::fs::symlink("../bin/fleetc", valid_release.join("entry-points").join(name)).expect("entry");
        }
        fs::create_dir_all(units.join("fleet-fleetd-current.service.d")).expect("units");
        fs::write(
            units.join("fleet-fleetd-current.service.d/30-front.conf"),
            format!("[Service]\nExecStart=\nExecStart=/usr/bin/env -u FLEET_RULES_DIR {}/bin/fleetd\n", valid_release.display()),
        )
        .expect("drop-in");
        let base_settings = fleetd_release::release_follower::ReleaseFollowerSettings {
            enabled: true,
            estate_root: current.clone(),
            repo: t.join("repo"),
            front_unit: "fleet-fleetd-current.service".into(),
            channel: fleetd_release::release_follower::CHANNEL_DEFAULT.into(),
            unit_dir: units.clone(),
            route_unit_global: None,
            scratch: t.join("scratch"),
            min_behind: 1,
            quiet_s: 1100,
            min_interval_s: 1800,
            flip_at_behind: 50,
            quiet_start: String::new(),
            quiet_end: String::new(),
            canary_s: 300,
            land_settings: t.join("land/fleet.json"),
            breakglass_ttl_s: 7200,
            client_root: t.join("clients"),
            hub_bin_dir: t.join("bin"),
            hub_bin_names: vec!["fleet".into(), "lab".into(), "fab".into()],
            hook_sock: t.join("front.sock"),
            front_state_root: t.join("front-state"),
            watch: fleetd_release::release_follow_watch::WatchSettings::off(),
            prebuild_during_watch: true,
            listed_reach_s: 0, stop_reds: 0, stop_new_reds: 0, stop_reds_heads: 0,
            build_min_cores: fleetd_release::release_follower::BUILD_MIN_CORES_DEFAULT,
            build_strict: fleetd_release::release_follower::BUILD_STRICT_DEFAULT.to_owned(),
            build_priority: fleetd_release::release_follower::BUILD_PRIORITY_DEFAULT.to_owned(),
            build_avoid_hosts: String::new(),
            build_min_core_speed: fleetd_release::release_follower::BUILD_MIN_CORE_SPEED_DEFAULT,
            lag: fleetd_release::release_follower::LagPage::default(),
            hook_homes: None,
            page_seat: String::new(),
            project_room: String::new(),
            cost_cleanroom: false,
            hold_rehearsal_s: 0,
            ready_every_s: 0,
            outputs: fleetd_release::release_follow_outputs::OutputsSettings::off(),
            release_proof_per_day: 0,
            fab_home: None,
        };

        let mut prior_settings = base_settings.clone();
        prior_settings.estate_root = prior.clone();
        let mut host = RecordingHost { calls: Vec::new() };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = install_release_follower(&prior_settings, &valid_release, &mut host, &mut out, &mut err);
        assert_eq!(rc, 1, "prior estate must be refused");
        assert!(String::from_utf8_lossy(&err).contains("legacy release estate"));
        assert!(host.calls.is_empty(), "refused install must not call systemctl");
        assert!(!units.join("fleet-release-follow.service").exists());
        assert!(fs::symlink_metadata(prior.join("live")).is_err());

        // 2. Non-40-hex release dir is refused before writing units, calling systemctl, or pointing live.
        for bad_rel in [
            t.join("target"),
            current.join("releases/1e61765747e6a6f0baecb4119ae67ea6a351697"),
            current.join("releases/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
        ] {
            let mut host = RecordingHost { calls: Vec::new() };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = install_release_follower(&base_settings, &bad_rel, &mut host, &mut out, &mut err);
            assert_eq!(rc, 1, "non-40-hex {} must be refused", bad_rel.display());
            assert!(String::from_utf8_lossy(&err).contains("names no release"));
            assert!(host.calls.is_empty(), "refused install must not call systemctl");
            assert!(!units.join("fleet-release-follow.service").exists());
            assert!(fs::symlink_metadata(current.join("live")).is_err());
        }

        let mut host = RecordingHost { calls: Vec::new() };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = install_release_follower(&base_settings, &valid_release, &mut host, &mut out, &mut err);
        assert_eq!(rc, 0, "valid install failed: {}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8_lossy(&out).contains(&format!("live -> {}", &sha[..12])));
        let sysctl: Vec<_> = host
            .calls
            .iter()
            .filter(|c| c.first().map(String::as_str) == Some("systemctl"))
            .collect();
        assert_eq!(sysctl.len(), 3, "expected daemon-reload, enable --now of the timers and enable of the services: {:?}", host.calls);
        assert!(units.join("fleet-release-follow.service").exists());
        assert!(units.join("fleet-release-follow.timer").exists());
        assert_eq!(fs::read_link(current.join("live")).expect("live link"), PathBuf::from(format!("releases/{sha}")));
        let _ = fs::remove_dir_all(&t);
    }

    /// A day over zero is now one reading list of what grew; a day under zero is none.
    #[test]
    fn a_day_of_test_growth_is_a_reading_list_and_a_day_under_zero_none() {
        let day = |b: i64| serde_json::json!({"units": [
            {"unit": "a", "day_bytes": 30000, "grew": [{"file": "a/t.rs", "delta_bytes": 9000}]},
            {"unit": "b", "day_bytes": b, "grew": [{"file": "b/t.rs", "delta_bytes": 20000}]},
        ]});
        let files: Vec<String> = super::testsize_reading(&day(100)).into_iter().map(|f| f.0).collect();
        assert_eq!(files, ["b/t.rs", "a/t.rs"]);
        assert!(super::testsize_reading(&day(-40000)).is_empty());
    }
}

#[cfg(test)]
#[path = "../../../testsupport/gone_binary.rs"]
mod gone_binary;

#[cfg(test)]
mod running_image_tests {
    use super::gone_binary;

    /// A console walk named `fleetd` starts from the front's running image when the front's binary is gone from its path
    /// (job_b65cf9b341a3d52fcc67c71f's relink): here the image is this test binary, and `--list` exits 0.
    #[test]
    fn a_console_walk_starts_from_the_running_image_when_its_binary_is_gone() {
        use fleetd_fab::console_follow::ConsoleFollowHost;
        let test = concat!(module_path!(), "::a_console_walk_starts_from_the_running_image_when_its_binary_is_gone");
        gone_binary::in_a_process_whose_binary_is_gone(test, || {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("walk-gone-{}-{stamp}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("walk.log");
            let mut host = super::ConsoleFollowRunner { widths: Vec::new(), surface: Vec::new() };
            let code = host.run_walk(&["fleetd".to_owned(), "--list".to_owned()], &log, &dir, &dir, 60);
            let said = std::fs::read_to_string(&log).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(code, Some(0), "the running image did not start: {said}");
        });
    }

    #[test]
    fn post_machine_row_writes_to_live_front_chat_store_not_global_chat() {
        let global = std::env::temp_dir().join(format!(
            "tick-chat-root-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let live_chat = global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat");
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&live_chat).unwrap();

        let id = super::post_machine_row(&global, "alerts", "superfan", "split-root ping", Some("k-split-1"))
            .expect("post_machine_row succeeds");
        assert!(id.is_some(), "expected row id");

        let live_store = fleetd_chat::store::resolve_chat_store(&global, None);
        assert_eq!(live_store.chat_dir, live_chat, "canonical reader must resolve live front chat dir");
        let rows = fleetd_chat::read::read_room_all(&live_store, "alerts").unwrap_or_default();
        let stale_exists = global.join("chat").join("alerts.jsonl").exists();
        let _ = std::fs::remove_dir_all(&global);

        assert!(!stale_exists, "post_machine_row must never write into stale <global>/chat/alerts.jsonl");
        assert_eq!(rows.len(), 1, "row must land in live <global>/fleetd-front/chat/alerts.jsonl: {rows:?}");
        assert_eq!(rows[0].text.as_deref(), Some("split-root ping"));
    }

    /// danger: reached-people: without it the daily unit-identity row can silently stop reaching the integrator's DM
    /// lane or the alerts room again (unregistered sender, dead project-lead walk, wrong store root) and no unit with
    /// an unbound key is ever named to a reader.
    /// The daily unit-identity check's row must reach a reader: a unit belongs to no project, so the row goes to
    /// `seats.integrator_seat`'s DM lane (addressed, so deliverable() hands it over), or `alerts` when the
    /// estate names none — never to a project-lead walk that always answers "no lead reads for it".
    #[test]
    fn unit_identity_tell_reaches_the_integrators_dm_or_the_alerts_room() {
        let mk = |tag: &str| {
            let global = std::env::temp_dir().join(format!(
                "tick-unit-identity-{tag}-{}-{}",
                std::process::id(),
                fleetd_infra::time::unix_now_ns().unwrap_or(0)
            ));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
            global
        };

        // With an integrator seat named, the row lands addressed in that seat's DM lane.
        let global = mk("dm");
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demolc"}).to_string(),
        )
        .unwrap();
        super::unit_identity_tell(&global, "unit x.service posts with no bound key", "unit-identity-check/x.service/1")
            .expect("the tell posts");
        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        let room = fleetd_chat::store::dm_room("fleet-demolc");
        let dm = fleetd_chat::read::read_room_all(&store, &room).unwrap_or_default();
        assert_eq!(dm.len(), 1, "one row in the integrator's DM lane: {dm:?}");
        let text = dm[0].text.as_deref().unwrap_or_default();
        assert!(text.starts_with("@fleet-demolc "), "DM machine row must be addressed to the seat: {text:?}");
        assert!(text.contains("x.service posts with no bound key"), "{text:?}");
        let alerts = fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default();
        assert!(alerts.is_empty(), "no row may leak into alerts while an integrator is named: {alerts:?}");
        let _ = std::fs::remove_dir_all(&global);

        // With none named, the row lands in the alerts room instead of being dropped.
        let global = mk("alerts");
        super::unit_identity_tell(&global, "unit y.service posts with no bound key", "unit-identity-check/y.service/2")
            .expect("the tell posts without an integrator");
        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        let alerts = fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default();
        assert_eq!(alerts.len(), 1, "one row in the alerts room: {alerts:?}");
        assert!(alerts[0].text.as_deref().unwrap_or_default().contains("y.service posts with no bound key"));
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn unit_identity_check_names_planted_unit_once_without_repo_or_python() {
        let tmp = std::env::temp_dir().join(format!(
            "tick-unit-identity-planted-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let global = tmp.join("fleet/_global");
        let unit_dir = tmp.join("units");
        let wants = unit_dir.join("timers.target.wants");
        std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
        std::fs::create_dir_all(&wants).unwrap();

        // Deliberately NO release.follow.repo in settings.json: the release binary must not need a git checkout or python3.
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demolc"}).to_string(),
        )
        .unwrap();

        let script = tmp.join("planted.sh");
        std::fs::write(&script, "#!/bin/sh\nfleet chat post --room alerts -- 'hello'\n").unwrap();
        let gate_script = tmp.join("gate.sh");
        std::fs::write(&gate_script, "#!/bin/sh\nfab task list\n").unwrap();
        // Planted enabled template instance under timers.target.wants (not returned by list-unit-files).
        std::fs::write(wants.join("planted-gate@seat1.service"), "").unwrap();

        let mode = std::cell::Cell::new(1u8);
        let run = |words: &[&str]| -> Result<String, String> {
            match words.first().copied() {
                Some("list-unit-files") => Ok("planted-nightly.service enabled\n".to_owned()),
                Some("show") => {
                    let mut out = String::new();
                    for &arg in &words[1..] {
                        match arg {
                            "planted-nightly.service" => {
                                out.push_str("Id=planted-nightly.service\n");
                                out.push_str(&format!(
                                    "ExecStart={{ path=/bin/sh ; argv[]=/bin/sh {} ; ignore_errors=no }}\n",
                                    script.display()
                                ));
                                if mode.get() == 2 {
                                    out.push_str("Environment=FLEET_CHAT_NAME=planted-bot\n");
                                } else {
                                    out.push_str("Environment=\n");
                                }
                                out.push_str("Triggers=\n\n");
                            }
                            "planted-gate@seat1.service" => {
                                out.push_str("Id=planted-gate@seat1.service\n");
                                out.push_str(&format!(
                                    "ExecStart={{ path=/bin/sh ; argv[]=/bin/sh {} ; ignore_errors=no }}\n",
                                    gate_script.display()
                                ));
                                out.push_str("Environment=\nTriggers=\n\n");
                            }
                            _ => {}
                        }
                    }
                    Ok(out)
                }
                other => Err(format!("unexpected systemctl call: {other:?}")),
            }
        };

        // One planted unit had calls refused, the other only ever posted what was taken.
        let refused = |units: &[&str]| -> Result<std::collections::BTreeMap<String, u64>, String> {
            assert!(!units.is_empty(), "nothing is counted when nothing is due");
            Ok([("planted-nightly.service".to_owned(), 3)].into())
        };

        let run_pass = |now: f64| -> (String, String) {
            let rows = crate::unit_identity::daily_with(&global, &run, Some(&unit_dir)).unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            super::unit_identity_apply(&global, now, &rows, &refused, &mut out, &mut err);
            (
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        };

        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        let dm = fleetd_chat::store::dm_room("fleet-demolc");

        // Pass 1: names both planted-nightly.service and planted-gate@seat1.service together in ONE row, never auto-enrols.
        let (out1, err1) = run_pass(1_798_156_800.0);
        assert!(err1.is_empty(), "pass 1 must not fail: out={out1:?} stderr={err1:?}");
        let rows1 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
        assert_eq!(rows1.len(), 1, "expected 1 combined row on pass 1, got {rows1:?}");
        let text1 = rows1[0].text.as_deref().unwrap_or_default();
        eprintln!(
            "task/24571 posted row: id={} room={} from={} text={:?}",
            rows1[0].id.as_deref().unwrap_or_default(),
            dm,
            rows1[0].from,
            text1
        );
        assert!(
            text1.lines().any(|l| l.contains("planted-nightly.service")
                && l.contains("no bound key")
                && l.contains("fleet unit enrol planted-nightly.service --name planted-nightly.service --apply")),
            "missing planted-nightly line (unit + why + enrol): {text1:?}"
        );
        assert!(
            text1.lines().any(|l| l.starts_with("- planted-nightly.service: 3 refused call(s) in 7 days:")),
            "a unit with refused calls says how many: {text1:?}"
        );
        assert!(
            text1.lines().any(|l| l.starts_with("- planted-gate@seat1.service: a note, no key asked: no refused call in 7 days;")
                && !l.contains("fleet unit enrol")),
            "a unit with none is a note with no command: {text1:?}"
        );
        assert!(text1.contains("1 had a call refused") && text1.contains("waits for the owner's own word"), "{text1:?}");
        assert!(
            !global.join("unit-identities.json").exists(),
            "daily pass must never enrol by itself"
        );
        let cursor1: serde_json::Value =
            serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
        assert!(cursor1["named"]["planted-nightly.service"].is_string(), "cursor1={cursor1}");
        assert!(cursor1["named"]["planted-gate@seat1.service"].is_string(), "cursor1={cursor1}");

        // Pass 2: unchanged units must NOT be named again.
        let (_, err2) = run_pass(1_798_156_860.0);
        assert!(err2.is_empty(), "pass 2 stderr={err2:?}");
        let rows2 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
        assert_eq!(rows2.len(), 1, "unchanged units must not be named again: {rows2:?}");

        // Pass 3: planted-nightly.service changes its declared chat name -> fingerprint moves -> named once more (and only it).
        mode.set(2);
        let (_, err3) = run_pass(1_798_156_920.0);
        assert!(err3.is_empty(), "pass 3 stderr={err3:?}");
        let rows3 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
        assert_eq!(rows3.len(), 2, "changed unit must be named again: {rows3:?}");
        let latest = rows3[1].text.as_deref().unwrap_or_default();
        assert!(
            latest.contains("fleet unit enrol planted-nightly.service --name planted-bot --apply"),
            "changed unit row must carry updated enrol command: {latest:?}"
        );
        assert!(
            !latest.contains("planted-gate@seat1.service"),
            "unchanged unit must not reappear in changed-only row: {latest:?}"
        );

        // Pass 4: enrolling both units clears the cursor and posts nothing new.
        let key1 = tmp.join("k1.key");
        let key2 = tmp.join("k2.key");
        std::fs::write(&key1, "k1").unwrap();
        std::fs::write(&key2, "k2").unwrap();
        std::fs::write(
            global.join("unit-identities.json"),
            serde_json::json!({
                "units": {
                    "planted-nightly.service": {"name": "planted-bot", "key": key1.display().to_string()},
                    "planted-gate@seat1.service": {"name": "planted-gate@seat1.service", "key": key2.display().to_string()},
                }
            })
            .to_string(),
        )
        .unwrap();
        let (_, err4) = run_pass(1_798_156_980.0);
        assert!(err4.is_empty(), "pass 4 stderr={err4:?}");
        let rows4 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
        assert_eq!(rows4.len(), 2, "enrolled units must post no new rows: {rows4:?}");
        let cursor4: serde_json::Value =
            serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
        assert_eq!(cursor4["named"], serde_json::json!({}), "cursor must clear when all units pass: {cursor4}");

        // Pass 5: when the one row fails to send, NONE of its units is kept as named.
        let fail_global = tmp.join("fail/_global");
        std::fs::create_dir_all(fail_global.join(crate::listen::DEFAULT_ROOT_DIR)).unwrap();
        // Blocking chat dir with a regular file forces post_machine_row to fail.
        std::fs::write(fail_global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat"), "not-a-dir").unwrap();
        std::fs::write(
            fail_global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demolc"}).to_string(),
        )
        .unwrap();
        let two_rows: Vec<crate::unit_identity::DailyRow> = [("fail-a.service", "fp-a"), ("fail-b.service", "fp-b")]
            .into_iter()
            .map(|(u, fp)| crate::unit_identity::DailyRow {
                unit: u.into(),
                posts_in: u.into(),
                why: format!("posts in {u}, which has no bound key"),
                fingerprint: fp.into(),
                enrol: format!("fleet unit enrol {u} --name {u} --apply"),
            })
            .collect();
        let all_refused = |units: &[&str]| -> Result<std::collections::BTreeMap<String, u64>, String> {
            Ok(units.iter().map(|u| ((*u).to_owned(), 1u64)).collect())
        };
        let (mut fout, mut ferr) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&fail_global, 1_798_157_040.0, &two_rows, &all_refused, &mut fout, &mut ferr);
        assert!(
            !ferr.is_empty(),
            "failed send must report an error on stderr: out={}",
            String::from_utf8_lossy(&fout)
        );
        let fail_cursor: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fail_global.join("unit-identity-named.json")).unwrap()).unwrap();
        assert_eq!(
            fail_cursor["named"],
            serde_json::json!({}),
            "failed send must keep NONE of its units as named: {fail_cursor}"
        );

        // Pass 6: >40 units -> ONE row with at most 40 unit lines and "and N more, all in unit-identity-named.json".
        let cap_global = tmp.join("cap/_global");
        std::fs::create_dir_all(cap_global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
        std::fs::write(
            cap_global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demolc"}).to_string(),
        )
        .unwrap();
        let many_rows: Vec<crate::unit_identity::DailyRow> = (0..43)
            .map(|i| {
                let u = format!("u{i:02}.service");
                crate::unit_identity::DailyRow {
                    unit: u.clone(),
                    posts_in: u.clone(),
                    why: format!("posts in {u}, which has no bound key"),
                    fingerprint: format!("fp-{i:02}"),
                    enrol: format!("fleet unit enrol {u} --name {u} --apply"),
                }
            })
            .collect();
        let (mut cout, mut cerr) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&cap_global, 1_798_157_100.0, &many_rows, &all_refused, &mut cout, &mut cerr);
        assert!(cerr.is_empty(), "cap pass stderr={}", String::from_utf8_lossy(&cerr));
        let cap_store = fleetd_chat::store::resolve_chat_store(&cap_global, None);
        let cap_dm = fleetd_chat::read::read_room_all(&cap_store, &dm).unwrap_or_default();
        assert_eq!(cap_dm.len(), 1, "43 units must still send ONE row: {cap_dm:?}");
        let cap_text = cap_dm[0].text.as_deref().unwrap_or_default();
        let unit_line_count = cap_text.lines().filter(|l| l.starts_with("- ")).count();
        assert_eq!(unit_line_count, 40, "inline list must cap at 40 lines: {cap_text:?}");
        assert!(cap_text.contains("u00.service") && cap_text.contains("u39.service"), "{cap_text:?}");
        assert!(!cap_text.contains("u40.service"), "41st unit must be omitted inline: {cap_text:?}");
        assert!(
            cap_text.contains("and 3 more, all in unit-identity-named.json"),
            "missing overflow tail: {cap_text:?}"
        );
        let cap_cursor: serde_json::Value =
            serde_json::from_slice(&std::fs::read(cap_global.join("unit-identity-named.json")).unwrap()).unwrap();
        assert_eq!(
            cap_cursor["named"].as_object().map(serde_json::Map::len),
            Some(43),
            "all 43 units must be recorded in unit-identity-named.json: {cap_cursor}"
        );
        let (mut cout2, mut cerr2) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&cap_global, 1_798_157_160.0, &many_rows, &all_refused, &mut cout2, &mut cerr2);
        assert!(cerr2.is_empty(), "cap pass 2 stderr={}", String::from_utf8_lossy(&cerr2));
        assert_eq!(
            fleetd_chat::read::read_room_all(&cap_store, &dm).unwrap_or_default().len(),
            1,
            "re-running unchanged 43 units must post no second row"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// danger: reached-people: keying unit-identity-named.json by outer `unit` alone overwrites earlier rows when
    /// one unit has multiple ExecStart batch targets, re-posting alerts to the integrator DM every day forever.
    #[test]
    fn unit_identity_multi_exec_start_batch_units_do_not_repost_daily() {
        let tmp = std::env::temp_dir().join(format!(
            "tick-unit-identity-multi-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let global = tmp.join("fleet/_global");
        let unit_dir = tmp.join("units");
        std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
        std::fs::create_dir_all(&unit_dir).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demolc"}).to_string(),
        )
        .unwrap();
        let script_a = tmp.join("a.sh");
        let script_b = tmp.join("b.sh");
        std::fs::write(&script_a, "#!/bin/sh\nfleet chat post --room alerts -- a\n").unwrap();
        std::fs::write(&script_b, "#!/bin/sh\nfleet chat post --room alerts -- b\n").unwrap();
        let run = |words: &[&str]| -> Result<String, String> {
            match words.first().copied() {
                Some("list-unit-files") => Ok("multi.service enabled\n".to_owned()),
                Some("show") => Ok(format!(
                    "Id=multi.service\n\
                     ExecStart={{ path=/usr/local/bin/hub-batch-run ; argv[]=/usr/local/bin/hub-batch-run --unit=batch-a -- /bin/sh {} ; ignore_errors=no }}\n\
                     ExecStart={{ path=/usr/local/bin/hub-batch-run ; argv[]=/usr/local/bin/hub-batch-run --unit=batch-b -- /bin/sh {} ; ignore_errors=no }}\n\
                     Environment=\nTriggers=\n\n",
                    script_a.display(),
                    script_b.display()
                )),
                other => Err(format!("unexpected systemctl call: {other:?}")),
            }
        };

        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        let dm = fleetd_chat::store::dm_room("fleet-demolc");

        let all_refused = |units: &[&str]| -> Result<std::collections::BTreeMap<String, u64>, String> {
            Ok(units.iter().map(|u| ((*u).to_owned(), 1u64)).collect())
        };
        let rows1 = crate::unit_identity::daily_with(&global, &run, Some(&unit_dir)).unwrap();
        assert_eq!(rows1.len(), 2, "expected 2 batch rows for multi.service: {rows1:?}");
        let (mut out1, mut err1) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&global, 1_798_156_800.0, &rows1, &all_refused, &mut out1, &mut err1);
        assert!(err1.is_empty(), "day 1 err={}", String::from_utf8_lossy(&err1));
        assert_eq!(fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().len(), 1);

        // Day 2 with identical rows must post 0 new DMs and keep both (unit, posts_in) entries in the cursor.
        let rows2 = crate::unit_identity::daily_with(&global, &run, Some(&unit_dir)).unwrap();
        let (mut out2, mut err2) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&global, 1_798_243_200.0, &rows2, &all_refused, &mut out2, &mut err2);
        assert!(err2.is_empty(), "day 2 err={}", String::from_utf8_lossy(&err2));
        let dm_rows2 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
        assert_eq!(
            dm_rows2.len(),
            1,
            "unchanged multi-ExecStart batch unit must not re-post on day 2: {dm_rows2:?}"
        );
        let cursor: serde_json::Value =
            serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
        let map = cursor["named"].as_object().expect("named cursor map");
        assert_eq!(map.len(), 2, "cursor must retain both batch targets: {cursor}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unit_identity_note_with_zero_refused_stays_silent_and_rings_when_refused() {
        let tmp = std::env::temp_dir().join(format!(
            "tick-unit-identity-silent-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let global = tmp.join("fleet/_global");
        std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demolc"}).to_string(),
        )
        .unwrap();
        let rows = vec![crate::unit_identity::DailyRow {
            unit: "landed-a-card.service".into(),
            posts_in: "landed-a-card.service".into(),
            why: "posts in landed-a-card.service, which has no bound key".into(),
            fingerprint: "fp-card-1".into(),
            enrol: "fleet unit enrol landed-a-card.service --name landed-a-card.service --apply".into(),
        }];
        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        let dm = fleetd_chat::store::dm_room("fleet-demolc");

        // Day 1: 0 refused calls -> stay silent (no DM), record in unit-identity-named.json.
        let (mut out1, mut err1) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&global, 1_798_156_800.0, &rows, &|_| Ok(Default::default()), &mut out1, &mut err1);
        assert!(err1.is_empty(), "day 1 err={}", String::from_utf8_lossy(&err1));
        assert!(
            fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().is_empty(),
            "zero refused calls must not wake the integrator by DM"
        );
        let cursor1: serde_json::Value =
            serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
        assert!(cursor1["named"]["landed-a-card.service"].is_string(), "cursor1={cursor1}");

        // Day 2: still 0 refused calls -> still silent.
        let (mut out2, mut err2) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&global, 1_798_243_200.0, &rows, &|_| Ok(Default::default()), &mut out2, &mut err2);
        assert!(err2.is_empty(), "day 2 err={}", String::from_utf8_lossy(&err2));
        assert!(fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().is_empty());

        // Day 3: same unit file (same fingerprint) now has 2 refused calls -> must ring DM once.
        let (mut out3, mut err3) = (Vec::new(), Vec::new());
        super::unit_identity_apply(
            &global,
            1_798_329_600.0,
            &rows,
            &|_| Ok([("landed-a-card.service".to_owned(), 2)].into()),
            &mut out3,
            &mut err3,
        );
        assert!(err3.is_empty(), "day 3 err={}", String::from_utf8_lossy(&err3));
        let dm3 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
        assert_eq!(dm3.len(), 1, "unit transitioning 0 -> 2 refused calls must ring DM: {dm3:?}");
        let text3 = dm3[0].text.as_deref().unwrap_or_default();
        assert!(text3.contains("landed-a-card.service: 2 refused call(s)"), "{text3:?}");

        // Day 4: already rung for fp-card-1 -> stays silent.
        let (mut out4, mut err4) = (Vec::new(), Vec::new());
        super::unit_identity_apply(
            &global,
            1_798_416_000.0,
            &rows,
            &|_| Ok([("landed-a-card.service".to_owned(), 2)].into()),
            &mut out4,
            &mut err4,
        );
        assert!(err4.is_empty(), "day 4 err={}", String::from_utf8_lossy(&err4));
        assert_eq!(fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().len(), 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn corpus_help_skips_compaction_check_and_writes_no_state() {
        for flag in ["--help", "-h"] {
            let global = std::env::temp_dir().join(format!(
                "tick-corpus-help-{}-{}-{}",
                flag.trim_start_matches('-'),
                std::process::id(),
                fleetd_infra::time::unix_now_ns().unwrap_or(0)
            ));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(&global).unwrap();
            let global_str = global.display().to_string();
            let argv: Vec<String> = ["backup", "--state-root", global_str.as_str(), flag]
                .into_iter()
                .map(str::to_owned)
                .collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = super::corpus(&argv, &mut out, &mut err);
            let stdout = String::from_utf8_lossy(&out).into_owned();
            let stderr = String::from_utf8_lossy(&err).into_owned();
            let front_exists = global.join(crate::listen::DEFAULT_ROOT_DIR).exists();
            let _ = std::fs::remove_dir_all(&global);
            assert_eq!(rc, 0, "{flag} must exit 0: out={stdout:?} err={stderr:?}");
            assert!(!stdout.trim().is_empty(), "{flag} must print usage");
            assert!(
                !front_exists,
                "{flag} must skip compaction_check and write nothing under fleetd-front (out={stdout:?})"
            );
        }
    }

    /// danger: lost-data: nightly corpus tick must persist the daily keyed-post audit so lost posts surface on /health
    #[test]
    fn chat_key_audit_writes_state_file_and_reads_zero_for_live_keyed_post() {
        let global = std::env::temp_dir().join(format!(
            "tick-chat-key-audit-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&global);
        let state_root = global.join(crate::listen::DEFAULT_ROOT_DIR);
        let live_chat = state_root.join("chat");
        std::fs::create_dir_all(&live_chat).unwrap();
        let now = 1_798_156_800.0;
        let row = serde_json::json!({"id": "ab0000000001", "ts": "2026-12-24T23:00:00Z", "from": "alice", "text": "present"});
        std::fs::write(live_chat.join("ops.jsonl"), format!("{row}\n")).unwrap();
        let key_dir = state_root.join("chat-post-keys");
        std::fs::create_dir_all(&key_dir).unwrap();
        std::fs::write(
            key_dir.join("owner-ab0000000001.json"),
            serde_json::to_vec(&serde_json::json!({
                "v": 1,
                "key_hash": "a".repeat(64),
                "request_hash": "b".repeat(64),
                "prepared": {"room": "ops", "row": row, "sign_hex": ""},
                "committed": {"room": "ops", "row": row},
            }))
            .unwrap(),
        )
        .unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        super::chat_key_audit(&global, now, &mut out, &mut err);
        let stdout = String::from_utf8_lossy(&out);
        let stderr = String::from_utf8_lossy(&err);
        assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
        assert!(stdout.contains("0 new keyed posts missing"), "stdout={stdout}");
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(state_root.join(fleetd_chat::keyaudit::STATE_REL)).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["missing_recent"], 0, "{saved}");
        assert_eq!(saved["checked_recent"], 1, "{saved}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn owner_words_audit_retries_after_send_failure_and_falls_back_to_alerts() {
        let tmp = std::env::temp_dir().join(format!(
            "tick-ow-audit-retry-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let home = tmp.join("u");
        let global = home.join(".fleet/_global");
        let state_root = global.join(crate::listen::DEFAULT_ROOT_DIR);
        std::fs::create_dir_all(&state_root).unwrap();
        // Blocking chat dir with a regular file forces post_machine_row to fail.
        let chat_blocker = state_root.join("chat");
        std::fs::write(&chat_blocker, "not a dir").unwrap();
        let claude_home = home.join(".claude");
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"door.hook_homes": [claude_home.to_string_lossy()]}).to_string(),
        )
        .unwrap();

        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let at_iso = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 30, 0)
            .unwrap()
            .format_utc_seconds();
        let secret = "synthetic-retry-secret-must-not-leak";
        let transcript = claude_home.join("projects/-p/sess-retry.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "user", "isSidechain": false, "sessionId": "sess-retry", "promptId": "p-retry",
                    "uuid": "ow-retry-1", "timestamp": at_iso, "origin": {"kind": "human"},
                    "promptSource": "typed", "turnOrigin": "human",
                    "message": {"role": "user", "content": secret},
                })
            ),
        )
        .unwrap();

        // Pass 1: send fails -> stamp must NOT be written.
        let (mut out1, mut err1) = (Vec::new(), Vec::new());
        super::owner_words_audit(&global, now, &mut out1, &mut err1);
        let stderr1 = String::from_utf8_lossy(&err1);
        assert!(stderr1.contains("did not send, kept for the next pass"), "stderr1={stderr1}");
        assert!(!global.join(super::OWNER_WORDS_AUDIT_STAMP_REL).exists(), "failed send must not stamp");

        // Unblock chat dir: pass 2 on the same day retries, lands in `alerts`, stamps, and leaks zero body text.
        std::fs::remove_file(&chat_blocker).unwrap();
        std::fs::create_dir_all(&chat_blocker).unwrap();
        let (mut out2, mut err2) = (Vec::new(), Vec::new());
        super::owner_words_audit(&global, now + 60.0, &mut out2, &mut err2);
        assert!(err2.is_empty(), "stderr2={}", String::from_utf8_lossy(&err2));
        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        let alerts = fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default();
        assert_eq!(alerts.len(), 1, "expected 1 alert row: {alerts:?}");
        let body = alerts[0].text.as_deref().unwrap_or_default();
        assert!(body.contains("1 missing") && body.contains("ow-retry-1") && body.contains(&at_iso), "body={body}");
        assert!(!body.contains(secret), "body leaked prompt text: {body}");
        assert!(global.join(super::OWNER_WORDS_AUDIT_STAMP_REL).exists(), "successful send must stamp");

        // Pass 3 one hour later: stamped -> skipped, no second alert.
        let (mut out3, mut err3) = (Vec::new(), Vec::new());
        super::owner_words_audit(&global, now + 3600.0, &mut out3, &mut err3);
        assert!(out3.is_empty() && err3.is_empty(), "same-day pass must be skipped");
        assert_eq!(fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default().len(), 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn follower_settings_reads_prebuild_during_watch_rollback() {
        let tmp = std::env::temp_dir().join(format!("tick-prebuild-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(super::follower_settings(&tmp, 1_800_000_000).prebuild_during_watch, "shipped default is true");
        std::fs::write(tmp.join("settings.json"), r#"{"release.follow.prebuild_during_watch": false}"#).unwrap();
        assert!(!super::follower_settings(&tmp, 1_800_000_000).prebuild_during_watch, "canonical rollback false");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn follower_settings_reads_watch_cost_min_cores_override() {
        let tmp = std::env::temp_dir().join(format!("tick-watch-min-cores-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        assert_eq!(super::follower_settings(&tmp, 1_800_000_000).watch.cost.min_cores, 0.05);
        std::fs::write(tmp.join("settings.json"), r#"{"release.follow.watch_cost_min_cores": 0.25}"#).unwrap();
        assert_eq!(super::follower_settings(&tmp, 1_800_000_000).watch.cost.min_cores, 0.25);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
