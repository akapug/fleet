//! `fleetd tick NAME [ARGS...]`: the program every unit timer of the timer table runs (gen3 routes.json `timers`, whose
//! rows name an argv setting the door renders into each unit's ExecStart). Gen3 ran a Python file per timer
//! (`{python} -I {release}/fleetd/burndowntick.py run ...`, or a client verb its route table sent to one: `fab ci trunk` to
//! land/keeper.py, `fab release ...` to fabd/releaseverb.py); gen5 has no Python (PLAN.md gate (c), the no-Python witness),
//! so each of those rows names this one binary instead: `{release}/bin/fleetd tick NAME` and the gen3 file's own words
//! after its name. NAME is the pass, ARGS are the words gen3's file took, and the pass runs in this process, outside the
//! front, as gen3's file did.
//!
//! Each body lives in the crate of the duty that produces it (ledger/duty5.jsonl `producer_duty`); this table names
//! every ported pass directly (`body: Body`).

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A tick's body: its gen3 file's words after the file name, its output and its error stream; the exit code.
pub type Body = fn(&[String], &mut dyn Write, &mut dyn Write) -> i32;

/// One pass a unit timer runs.
pub struct Tick {
    /// The word after `tick`.
    pub name: &'static str,
    /// The duty whose crate holds the body (ledger/duty5.jsonl `producer_duty` of its timer row).
    pub duty: u8,
    /// The gen3 program the timer ran, by its path in a gen3 release.
    pub gen3: &'static str,
    /// The timer table rows (gen3 routes.json `timers`) whose argv setting names this pass.
    pub timers: &'static [&'static str],
    /// The ported body.
    pub body: Body,
}

/// Every pass the timer table runs that gen3 ran in Python, by the timer rows that name it.
pub const TICKS: &[Tick] = &[
    Tick { name: "burndown", duty: 8, gen3: "fleetd/burndowntick.py", timers: &["burndown"], body: burndown },
    Tick { name: "calibrate", duty: 6, gen3: "fleetd/calibrate.py", timers: &["calibrate"], body: calibrate },
    Tick { name: "ci_trunk", duty: 4, gen3: "land/keeper.py", timers: &["ci_trunk", "ci_trunk_attribution", "ci_trunk_incremental"], body: ci_trunk },
    Tick { name: "corpus", duty: 2, gen3: "fleetd/corpus.py", timers: &["corpus"], body: corpus },
    Tick { name: "console_follow", duty: 12, gen3: "fabd/consolefollow.py", timers: &["console_follow"], body: console_follow },
    Tick { name: "fabd_node", duty: 3, gen3: "scripts/fabd_node.py", timers: &["fabd_node"], body: fabd_node },
    Tick { name: "offpeak", duty: 10, gen3: "fleetd/offpeakverb.py", timers: &["offpeak"], body: offpeak },
    Tick { name: "owner_words", duty: 6, gen3: "fleetd/hooks/ownerwords.py", timers: &["owner_words"], body: owner_words },
    Tick { name: "registry_publish", duty: 11, gen3: "fleetd/registrytick.py", timers: &["registry_publish"], body: registry_publish },
    Tick { name: "release", duty: 7, gen3: "fabd/releaseverb.py", timers: &["export_follow", "release_follow", "release_gc"], body: release },
    Tick { name: "scoreboard", duty: 14, gen3: "fleetd/scoretick.py", timers: &["scoreboard"], body: scoreboard },
    Tick { name: "seat_keys", duty: 2, gen3: "scripts/move_seat.py", timers: &["seat_keys"], body: seat_keys },
    Tick { name: "stale", duty: 8, gen3: "fleetd/staletick.py", timers: &["stale"], body: stale },
    Tick { name: "superfan", duty: 14, gen3: "fleetd/superfan.py", timers: &["superfan"], body: superfan },
    Tick { name: "tmp_quota", duty: 13, gen3: "fleetd/tmpquota.py", timers: &["tmp_quota"], body: tmp_quota },
    Tick { name: "tuning", duty: 14, gen3: "fleetd/tuning.py", timers: &["tuning"], body: tuning },
    Tick { name: "upstream_watch", duty: 13, gen3: "fleetd/upstreamtick.py", timers: &["upstream_watch"], body: upstream_watch },
    Tick { name: "vitals", duty: 13, gen3: "fleetd/vitals.py", timers: &["vitals_collect"], body: vitals },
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

/// The fleet home a unit's process names, as gen3 fleetd/fleethome.py `resolve` reads it: FLEET_HOME, else MELD_HOME, else
/// `~/.fleet`. None when none of them is set.
pub fn fleet_home() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("FLEET_HOME").or_else(|| var("MELD_HOME")).or_else(|| var("HOME").map(|h| h.join(".fleet")))
}

/// The pass's estate (`<fleet home>/_global`): `--state-root DIR` when the words name one (gen3's ticks), else the fleet
/// home's.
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

/// `scripts/fabd_node.py follow|hotfix|digest|rows|policy|disk|prune ...` (duty 3, fleetd_fab::fabd_node).
fn fabd_node(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_fab::fabd_node::tick_main(args, out, err)
}

/// `land/keeper.py` (`fab ci trunk`, duty 4): judging (`--apply`), attribution (`--attribute`), incremental
/// (`--incremental`), and read/operator modes, in this process.
fn ci_trunk(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some(fleet) = fleet_home() else {
        let _ = writeln!(err, "fab ci trunk: UNKNOWN \u{2014} no fleet home: set FLEET_HOME");
        return 3;
    };
    let Some(fab) = fab_home() else {
        let _ = writeln!(err, "fab ci trunk: UNKNOWN \u{2014} no fab home: set FAB_HOME");
        return 3;
    };
    let global = fleet.join("_global");
    let unit_timeout_s = setting(&global, "keeper_lag.timeout_s").as_i64().unwrap_or(32400);
    let attr_every = setting(&global, "keeper_lag.attribute_every").as_str().unwrap_or("300s").to_string();
    fleetd_gates::keeper::cli::run_process(args, &fleet, &fab, unit_timeout_s, &attr_every, out, err)
}

// A cold check holds both trees and their verdict caches. Keep one such heap per front,
// only for the duration of the check. Use the running image even across a release swap.
const CHECK_WORKER: &str = "--export-check-worker";
static CHECK_SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn export_check(global: &Path, args: &[String], left: Duration) -> Value {
    let mut cmd = std::process::Command::new("/proc/self/exe");
    cmd.args(["tick", "release", CHECK_WORKER]).args(args).env("FLEETD_STATE_ROOT", global);
    run_check(&mut cmd, left)
}

fn run_check(cmd: &mut std::process::Command, left: Duration) -> Value {
    let unmeasured = |why: &str| {
        let report = json!({"ok":false, "unmeasured":why});
        fleetd_infra::duty::CliAnswer::out(2, vec![report.to_string()]).to_value()
    };
    let Ok(_slot) = CHECK_SLOT.try_lock() else { return unmeasured("export check busy"); };
    // Leave time to reap the worker and send the refusal before the handler deadline.
    let budget = left.mul_f64(0.95);
    if budget.is_zero() { return unmeasured("export check timed out"); }
    let cap = crate::settings::MAX_WIRE_FRAME_BYTES as usize;
    // Name this child in the children table (meta 2:10am: the /proc/self/exe worker gets its own name). The argv[0]
    // is /proc/self/exe for every self-exec; the label is the fixed worker name, not raw arguments.
    fleetd_infra::child::set_pending_subcommand("tick-release-export-check".to_string());
    // The first worker hashes its running image. Keep only that digest, not its tree or
    // verdicts. This relay dies with the front, including on a release handover.
    static IMAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let self_exec = cmd.get_program() == "/proc/self/exe";
    let input = IMAGE.get().filter(|_| self_exec).map(String::as_bytes);
    let Ok(child) = fleetd_infra::child::capped(cmd, input, budget, cap + 1) else {
        return unmeasured("export check could not start");
    };
    if !child.finished() { return unmeasured("export check timed out"); }
    if !child.ok() || child.out.len() > cap { return unmeasured("export check worker failed"); }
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

/// `fab release ...` (gen3 fabd/releaseverb.py, reached through the release's fabc): duty 7's own grammar, the same the
/// front serves on cli.run, here in the unit's process: `follow run --timer`, `export follow run --timer`, `door gc
/// --scheduled`.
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
        && (args.get(1).is_some_and(|a| a == "lag") || args.windows(2).any(|w| w[0] == "--channel" && w[1] == "gen5"))
    {
        return release_follow_gen5(&global, args, now, out, err);
    }
    let mut settings = fleetd_release::ReleaseSettings::with_estate_root(
        fleetd_release::duty::estate_root_for_global(&global),
    );
    settings.door.fleet_settings_path = global.join("settings.json").display().to_string();
    settings.global_root = Some(global.clone());
    let mut words = vec!["release".to_string()];
    words.extend(args.iter().cloned());
    let reply = fleetd_release::duty::serve_release_argv(&settings, &words, now);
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

const GEN5_FOLLOW_USAGE: &str = "usage: fleetd tick release follow [run [--timer] | install | status | units [--dry-run] | seat-config [--state-root DIR] | flip-units [--state-root DIR]] --channel gen5\n       fleetd tick release follow lag --channel gen5 --timer";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gen5FollowSubcmd {
    Run,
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

fn parse_gen5_follow_args(args: &[String]) -> Result<Gen5FollowSubcmd, String> {
    let rest = args.get(1..).unwrap_or(&[]);
    let mut positional: Vec<&str> = Vec::new();
    let mut saw_timer = false;
    let mut saw_breakglass = false;
    let mut saw_breakglass_word = false;
    let mut saw_dry_run = false;
    let mut saw_state_root = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--channel" => match rest.get(i + 1).map(String::as_str) {
                Some("gen5") => i += 2,
                other => return Err(format!("expected --channel gen5, got {}", other.unwrap_or("<missing>"))),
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
            flag @ ("--break-glass" | "--actor" | "--reason" | "--ttl") => {
                saw_breakglass |= flag == "--break-glass";
                saw_breakglass_word = true;
                i += 2;
            }
            other => {
                positional.push(other);
                i += 1;
            }
        }
    }
    if saw_breakglass_word && !saw_breakglass {
        return Err("--actor, --reason and --ttl go with --break-glass SHA".to_owned());
    }
    if saw_dry_run && positional.as_slice() != ["units"] {
        return Err("--dry-run goes with units".to_owned());
    }
    if saw_state_root && !matches!(positional.as_slice(), ["seat-config"] | ["flip-units"]) {
        return Err("--state-root goes with seat-config or flip-units".to_owned());
    }
    match positional.as_slice() {
        ["units"] if !saw_timer && !saw_breakglass_word => Ok(Gen5FollowSubcmd::Units { dry_run: saw_dry_run }),
        ["units"] => Err("units takes no --timer or --break-glass".to_owned()),
        ["seat-config"] if !saw_timer && !saw_breakglass_word => Ok(Gen5FollowSubcmd::SeatConfig),
        ["seat-config"] => Err("seat-config takes no --timer or --break-glass".to_owned()),
        ["flip-units"] if !saw_timer && !saw_breakglass_word => Ok(Gen5FollowSubcmd::FlipUnits),
        ["flip-units"] => Err("flip-units takes no --timer or --break-glass".to_owned()),
        ["lag"] if args == ["follow", "lag", "--channel", "gen5", "--timer"] => Ok(Gen5FollowSubcmd::Lag),
        ["lag"] => Err("lag requires exactly --channel gen5 --timer".to_owned()),
        [] | ["run"] => Ok(Gen5FollowSubcmd::Run),
        ["install"] if !saw_timer && !saw_breakglass => Ok(Gen5FollowSubcmd::Install),
        ["status"] if !saw_timer && !saw_breakglass_word => Ok(Gen5FollowSubcmd::Status),
        ["status"] => Err("status takes no --timer or --break-glass".to_owned()),
        ["install"] if saw_breakglass => Err("install does not accept --break-glass".to_owned()),
        ["install"] => Err("install does not accept --timer".to_owned()),
        _ => Err(format!("unknown subcommand or argument: {}", positional.join(" "))),
    }
}

fn install_gen5_follow(
    s: &fleetd_release::gen5follow::Gen5FollowSettings,
    release: &Path,
    host: &mut dyn fleetd_release::gen5follow::Host,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    // Bound under follow.lock before anything is written or enabled: the exact serving tree of the configured estate,
    // the release the front runs, certified for seats (gen5follow::install).
    match fleetd_release::gen5follow::install(s, host, release) {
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

/// The gen5 follower and its independent lag timer share the same catalog (`release.gen5_follow.*`).
fn release_follow_gen5(global: &Path, args: &[String], now: u64, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use fleetd_release::gen5follow;
    let subcmd = match parse_gen5_follow_args(args) {
        Ok(cmd) => cmd,
        Err(why) => {
            let _ = writeln!(err, "fab release follow: {why}\n{GEN5_FOLLOW_USAGE}");
            return 2;
        }
    };
    let num = |k: &str, d: u64| setting(global, k).as_u64().unwrap_or(d);
    let text = |k: &str, d: &str| setting(global, k).as_str().unwrap_or(d).to_string();
    let unit_dir = expand("~/.config/systemd/user", global);
    let s = gen5follow::Gen5FollowSettings {
        enabled: setting(global, "release.gen5_follow.enabled").as_bool().unwrap_or(true),
        estate_root: gen5follow::estate_root(global),
        repo: expand(&text("release.gen5_follow.repo", ""), global),
        front_unit: text("release.gen5_follow.front_unit", "fleet-fleetd-gen5.service"),
        scratch: expand(&text("release.gen5_follow.scratch", "{global}/.state/release-follow-gen5"), global),
        unit_dir,
        route_unit_global: setting(global, gen5follow::ROUTE_UNITS_KEY).as_bool().filter(|on| *on)
            .map(|_| global.to_path_buf()),
        min_behind: num("release.gen5_follow.min_behind", 1),
        quiet_s: num("release.gen5_follow.quiet_s", 1100),
        min_interval_s: num("release.gen5_follow.min_interval_s", 900),
        flip_at_behind: num("release.gen5_follow.flip_at_behind", 50),
        canary_s: num("release.gen5_follow.canary_s", 300),
        land_runs: expand(&text("release.gen5_follow.land_runs", "~/.local/state/gen5-land/land_runs.jsonl"), global),
        now_priorities: setting(global, "release.gen5_follow.now_priorities")
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_else(|| vec!["p0".to_owned()]),
        breakglass_ttl_s: num("release.gen5_follow.breakglass_ttl_s", 7200),
        client_root: expand(&text("release.gen5_follow.client_root", "~/.local/state/gen5-land/gen3-client"), global),
        hub_bin_dir: expand(&text("release.gen5_follow.hub_bin_dir", "~/.local/bin"), global),
        hub_bin_names: setting(global, "release.gen5_follow.hub_bin_names")
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_else(|| ["fleet", "lab", "fab"].map(str::to_owned).to_vec()),
        hook_sock: expand(&text("release.gen5_follow.hook_sock", "{global}/fleetd-front/run/fleetd-seat.sock"), global),
        front_state_root: global.join("fleetd-front"),
        watch: fleetd_release::gen5watch::WatchSettings {
            window_s: num("release.gen5_follow.watch_s", 1200),
            revert: setting(global, "release.gen5_follow.watch_revert").as_bool().unwrap_or(true),
            cores_max: setting(global, "release.gen5_follow.watch_cores_max").as_f64().unwrap_or(0.8),
            sustain_s: num("release.gen5_follow.watch_sustain_s", 300),
            warm_s: num("release.gen5_follow.watch_warm_s", 420),
            call_rate_x: setting(global, "release.gen5_follow.watch_call_rate_x").as_f64().unwrap_or(1.5),
            baseline_s: num("release.gen5_follow.watch_baseline_s", 60),
            unanswered_ticks: u32::try_from(num("release.gen5_follow.watch_unanswered_ticks", 2)).unwrap_or(u32::MAX),
            unit_cores_max: setting(global, "release.gen5_follow.unit_cores_max").as_f64().unwrap_or(0.8),
            unit_sustain_s: num("release.gen5_follow.unit_sustain_s", 300),
            unit_warm_s: num("release.gen5_follow.unit_warm_s", 420),
            answer_samples: u32::try_from(num("release.gen5_follow.answer_samples", 3)).unwrap_or(3),
            answer_sample_s: num("release.gen5_follow.answer_sample_s", 60),
            answer_min_calls: num("release.gen5_follow.answer_min_calls", 100),
            answer_x: setting(global, "release.gen5_follow.answer_handback_x").as_f64().unwrap_or(2.0),
            answer_points: setting(global, "release.gen5_follow.answer_handback_points").as_f64().unwrap_or(5.0),
            answer_unanswered_per_min: setting(global, "release.gen5_follow.answer_unanswered_per_min").as_f64().unwrap_or(3.0),
            notice_room: text("release.gen5_follow.notice_room", "release"),
        },
        prebuild_during_watch: setting(global, "release.gen5_follow.prebuild_during_watch").as_bool().unwrap_or(true),
        build_min_cores: num("release.gen5_follow.build_min_cores", gen5follow::BUILD_MIN_CORES_DEFAULT),
        build_strict: text("release.gen5_follow.build_strict", gen5follow::BUILD_STRICT_DEFAULT),
        build_priority: text("release.gen5_follow.build_priority", gen5follow::BUILD_PRIORITY_DEFAULT),
        build_min_core_speed: gen5follow::build_min_core_speed(fab_home().as_deref(), global),
        lag: gen5follow::lag_page(fab_home().as_deref(), global),
        hook_homes: Some(global.to_path_buf()),
        land_repin: fleetd_release::gen5land::LandRepinSettings {
            enabled: setting(global, "release.gen5_follow.land_repin").as_bool().unwrap_or(true),
            timeout_s: num("release.gen5_follow.land_repin_timeout_s", fleetd_release::gen5land::LandRepinSettings::DEFAULT_TIMEOUT_S),
            retries: u32::try_from(num("release.gen5_follow.land_repin_retries", fleetd_release::gen5land::LandRepinSettings::DEFAULT_RETRIES)).unwrap_or(u32::MAX),
            readback_s: num("release.gen5_follow.land_repin_readback_s", fleetd_release::gen5land::LandRepinSettings::DEFAULT_READBACK_S),
            page_seat: Some(text("land.red_cap.lead", "")).filter(|lead| !lead.trim().is_empty())
                .unwrap_or_else(|| gen5follow::lag_page(fab_home().as_deref(), global).seat),
        },
    };
    let lag_page = |to: &str, text: &str, key: &str| release_lag_page(global, &s.front_state_root, to, text, key);
    let host = |timeout_s| gen5follow::RealHost { timeout_s, lag_page: &lag_page };
    match subcmd {
        Gen5FollowSubcmd::Lag => match gen5follow::run_lag_tick(&s, &mut host(120), now) {
            Ok(line) => {
                let _ = writeln!(out, "fab release follow lag: {line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow lag: {e}");
                1
            }
        },
        Gen5FollowSubcmd::Units { dry_run } => match gen5follow::rerender_units(&s, &mut host(120), now, dry_run) {
            Ok(line) => {
                let _ = writeln!(out, "fab release follow units: {line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow units: {e}");
                1
            }
        },
        Gen5FollowSubcmd::SeatConfig => match seat_config(&s, global) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow seat-config: {e}");
                1
            }
        },
        Gen5FollowSubcmd::FlipUnits => match flip_units(&s, &mut host(120), now) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow flip-units: {e}");
                1
            }
        },
        // What the follower last did and its release-lag reading (gen5follow::status), as JSON.
        Gen5FollowSubcmd::Status => match gen5follow::status(&s) {
            Ok(doc) => {
                let _ = writeln!(out, "{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                0
            }
            Err(e) => {
                let _ = writeln!(err, "fab release follow status: {e}");
                1
            }
        },
        Gen5FollowSubcmd::Install => {
            let release = match std::env::current_exe().map(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf)) {
                Ok(Some(r)) => r,
                Ok(None) | Err(_) => {
                    let _ = writeln!(err, "fab release follow install: this binary is not in a release's bin/");
                    return 1;
                }
            };
            install_gen5_follow(&s, &release, &mut host(120), out, err)
        }
        Gen5FollowSubcmd::Run => {
            // `--break-glass SHA --actor NAME --reason TEXT [--ttl SECS]`: record the intent (follow's grammar, its ledger row
            // shape), then run a tick at once; a tick that holds follow.lock leaves it to the next, which deploys it past both waits.
            let mut breakglass = None;
            if args.iter().any(|a| a == "--break-glass") {
                let words: Vec<String> = args.iter().enumerate()
                    .filter(|(i, a)| !(*a == "--channel" || (*i > 0 && args[i - 1] == "--channel")))
                    .map(|(_, a)| a.clone()).collect();
                let req = match fleetd_release::argv::parse_release_argv(&words) {
                    Ok(fleetd_release::argv::ParsedReleaseCommand::FollowBreakGlass(req)) => req,
                    Ok(_) => { let _ = writeln!(err, "fab release follow --channel gen5: --break-glass SHA --actor NAME --reason TEXT [--ttl SECS]"); return 2; }
                    Err(e) => { let _ = writeln!(err, "fab release follow --channel gen5: {e}"); return 2; }
                };
                match gen5follow::record_break_glass(&s, &req, now) {
                    Ok(i) => breakglass = Some(format!("break-glass intent for {} recorded by {} (owed until {}); ", &i.sha[..12], i.actor, i.expires_at)),
                    Err(e) => { let _ = writeln!(err, "fab release follow --break-glass: {e}"); return 1; }
                }
            }
            let breakglass = breakglass.unwrap_or_default();
            if let Err(e) = std::fs::create_dir_all(&s.scratch) {
                let _ = writeln!(err, "fab release follow: {}: {e}", s.scratch.display());
                return 1;
            }
            match gen5follow::run_tick(&s, &mut host(5400), now) {
                Ok(line) => {
                    let _ = writeln!(out, "fab release follow: {breakglass}{line}");
                    0
                }
                Err(e) => {
                    let _ = writeln!(err, "fab release follow: {breakglass}{e}");
                    1
                }
            }
        }
    }
}

/// Every leg of the seat-config pass, in one line that names what it refused, from the release this binary is installed in.
/// The harness keys go last, after the writes to the same files. The follower that runs this holds follow.lock and has
/// moved `live` already, so it takes no lock, and a release `live` does not name is refused: run by hand, an older binary
/// would put its own culture into every home.
fn seat_config(s: &fleetd_release::gen5follow::Gen5FollowSettings, global: &Path) -> Result<String, String> {
    let own = crate::phase::own_release_root().ok_or("this binary is not in a release's bin/; nothing rendered")?;
    let link = s.estate_root.join(fleetd_release::gen5follow::LIVE_LINK);
    let live = std::fs::canonicalize(&link).map_err(|e| format!("{}: {e}; nothing rendered", link.display()))?;
    if live != own {
        return Err(format!("{} names {}, not this binary's release {}; nothing rendered", link.display(), live.display(), own.display()));
    }
    let homes = fleetd_seats::duty::converge_seat_config(global, &s.front_state_root, Some(&own));
    Ok(format!("{homes}; harness keys: {}", fleetd_seats::duty::converge_harness_keys(global, &s.front_state_root)))
}

/// The flip's unit render, from the release this binary is installed in: only the release `live` names renders, so run
/// by hand an older binary cannot write its own units over the serving release's (a rollback's put-back release renders
/// its own, which is correct). The follower that spawned this holds follow.lock and takes no lock here.
fn flip_units(s: &fleetd_release::gen5follow::Gen5FollowSettings, host: &mut dyn fleetd_release::gen5follow::Host, now: u64) -> Result<String, String> {
    let own = crate::phase::own_release_root().ok_or("this binary is not in a release's bin/; nothing rendered")?;
    let link = s.estate_root.join(fleetd_release::gen5follow::LIVE_LINK);
    let live = std::fs::canonicalize(&link).map_err(|e| format!("{}: {e}; nothing rendered", link.display()))?;
    if live != own {
        return Err(format!("{} names {}, not this binary's release {}; nothing rendered", link.display(), live.display(), own.display()));
    }
    fleetd_release::gen5follow::flip_units(s, host, &own, &own, now)
}

/// Match the serving front's chat store, not the standalone ticks' global directory.
fn release_lag_page(global: &Path, root: &Path, to: &str, text: &str, key: &str) -> Result<(), String> {
    let settings = crate::settings::Settings::load(global).map_err(|e| e.to_string())?;
    crate::landtell::release_page(&root.join(settings.chat_dir), root, to, text, key)
}

/// One machine row as gen3's standalone ticks post it (upstreamtick/staletick `bind_standalone`: chathome.bind of
/// `chathome.resolve(global)` over the global dir): the store is `<global>/<fleetd.chat_dir>` and its keys are the global
/// dir's, signed by the machine key there when it has one. -> the row's id.
pub fn post_machine_row(global: &std::path::Path, room: &str, sender: &str, text: &str, key: Option<&str>) -> Result<Option<String>, String> {
    let settings = crate::settings::Settings::load(global).map_err(|e| e.to_string())?;
    fleetd_housekeeping::post_machine(&global.join(&settings.chat_dir), global, room, sender, text, key)
}

/// `fleetd/offpeakverb.py --apply --state-root DIR` (duty 10): one pass over every gated seat proxy config.
fn offpeak(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_planner::offpeak::tick(args, out, err)
}

/// `fleetd/upstreamtick.py run --state-root DIR --scheduled` (duty 13): the changelog watch's pass, posted as the resident
/// posts it.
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

/// The wall clock as a fractional Unix second (gen3's `time.time()`), for a pass that names a dated dir or a ts row.
fn now_f64() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// A JSON setting's string list (a catalog key holding an array of strings), empty for any other shape.
fn texts(v: Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// `fleetd/corpus.py backup --state-root DIR` (duty 2): the transcript corpus's nightly backup (fleetd_seats::corpus).
fn corpus(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let settings = |global: &std::path::Path| fleetd_seats::corpus::Settings {
        compare_buffer_bytes: setting(global, "corpus.compare_buffer_bytes").as_u64().unwrap_or(1 << 20) as usize,
        dedup_prefix: setting(global, "corpus.dedup_prefix").as_bool().unwrap_or(true),
        claude_cleanup_days: setting(global, "corpus.claude_cleanup_days").as_i64().unwrap_or(36500),
        claude_config_globs: texts(setting(global, "corpus.claude_config_globs")),
        work_tmp: setting(global, "ram.work_tmp").as_str().filter(|t| !t.is_empty()).map(str::to_string),
    };
    let environ = |k: &str| std::env::var(k).ok();
    fleetd_seats::corpus::main(args, &environ, fleet_home(), &settings, None, now_f64(), out, err)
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

/// One fleet setting as the resident reads it: `<global>/settings.json` over the shipped catalog (duty 11's settings
/// product, gen3 hooks settings.bind over defaults.json). Null for a key the catalog does not have.
pub fn setting(global: &std::path::Path, key: &str) -> serde_json::Value {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    Product::fleet(global, None, Catalog::shipped_fleet())
        .lookup(key, None)
        .and_then(|(v, _)| serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// gen3 `expand` (burndowntick, the setting's path): `{global}` the global dir, `{fleet}` its parent, `~` the home.
pub fn expand(raw: &str, global: &std::path::Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    }
}

pub use fleetd_infra::fabhome::fab_home;

const BURNDOWN_USAGE: &str = "usage: burndowntick [-h] [--state-root STATE_ROOT] [--file FILE] [--days DAYS] [--json] {run,show}";

/// `fleetd/burndowntick.py run|show [--state-root DIR] [--file PATH] [--days N] [--json]` (duty 8, fleetd_tasks::burndown).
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
        None => expand(setting(&global, "burndown.file").as_str().unwrap_or("{global}/.state/burndown/days.jsonl"), &global),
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
    let pinned = setting(&global, "burndown.fab_home").as_str().unwrap_or("").to_string();
    let fab = if pinned.is_empty() { fab_home() } else { Some(expand(&pinned, &global)) };
    let Some(fab) = fab else {
        let _ = writeln!(err, "burndowntick: no fab home: set FAB_HOME");
        return 2;
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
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

/// `fleetd/staletick.py run [--state-root DIR] [--dry-run] [--quiet] [--json]` (duty 8, fleetd_tasks::stale::tick): the
/// stale sweep over `stale.projects`' own ledgers in `stale.fab_home`, outside fleetd.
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
    let projects: Vec<String> = setting(&root, "stale.projects")
        .as_array()
        .map(|a| a.iter().map(|p| p.as_str().map(str::to_string).unwrap_or_else(|| p.to_string())).collect())
        .unwrap_or_else(|| vec!["fleet".into()]);
    let pinned = setting(&root, "stale.fab_home").as_str().unwrap_or("").to_string();
    let Some(fab) = (if pinned.is_empty() { fab_home() } else { Some(PathBuf::from(pinned)) }) else {
        let _ = writeln!(err, "staletick: no fab home: set FAB_HOME");
        return 2;
    };
    let (rows, unavailable) = fleetd_tasks::stale::read_ledgers_in(&projects, &fab, &root);
    let has = |f: &str| words.contains(&f);
    let (rc, said, notes) = fleetd_tasks::stale::tick(&root, &st, &rows, &unavailable, has("--dry-run"), has("--quiet"), has("--json"));
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    rc
}

/// `scripts/move_seat.py --enrol-missing [--dry-run | --apply]` (duty 2, fleetd_seats::keycheck), the seat-key check the timer
/// runs, and `--seat NAME --enrol-only [--public-half FILE]`, the same for one seat: the kept client runs it as `fleet seat add`
/// records a seat (go/kept-client/570-seat_key_at_add.patch), and `--public-half` enrols a key that lives on another machine.
/// This binds gen3's estate half (move_seat.py `main`, `enrol_missing`, `enrol_only`, `select_front`): the artifact root
/// (`FLEET_ARTIFACT_ROOT`, else `~/.fleet/_global/artifacts/fleet`, deploy.py `_default_root`), its estate lock under
/// `--apply`, and the selected front, which must be a release on that estate that verifies. The front is asked on its
/// socket with the administrator key its state root holds (listen::SOCKET_REL, keys::ADMIN_KEY_FILE): a gen5 release
/// carries no routes.json `services.fleetd` row to name them, so they are the protocol's own names. Gen3's other modes
/// (a seat's move, a hold, `--write-public-half`) are not ported here.
///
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

/// The gen5 estate root under `root` (`<root>/gen5` or `<root>` itself) when it holds a `live` link.
fn gen5_live_estate(root: &Path) -> Option<PathBuf> {
    let link = fleetd_release::gen5follow::LIVE_LINK;
    [root.join("gen5"), root.to_path_buf()]
        .into_iter()
        .find(|dir| std::fs::symlink_metadata(dir.join(link)).is_ok())
}

fn seat_keys_pass(global: &Path, fab_global: &Path, root: &Path, asked: &SeatKeysAsk, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), String> {
    use fleetd_release::door::{verify_artifact, Channel, DoorSettings};
    let door = DoorSettings::default();
    let gen5 = gen5_live_estate(root);
    let releases = gen5.as_deref().unwrap_or(root).join(&door.releases_dir);
    let read = |key: &str| setting(global, key);
    let spec = fleetd_store::settings::catalog::Catalog::shipped_fleet();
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
    let release = if let Some(gen5_root) = gen5 {
        let canon_releases = std::fs::canonicalize(&releases).unwrap_or(releases);
        let front = std::fs::canonicalize(gen5_root.join(fleetd_release::gen5follow::LIVE_LINK)).ok();
        let Some(sha) = front.as_ref().and_then(|f| {
            let sha = f.file_name()?.to_str()?;
            let valid = sha.len() == 40
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && *f == canon_releases.join(sha)
                && f.join("bin").join("fleetd").is_file();
            valid.then(|| sha.to_owned())
        }) else {
            return Err("the selected front is not a release on this estate".into());
        };
        sha
    } else {
        let front = std::fs::canonicalize(Channel::Prod.front_link(root, &door)).ok();
        let Some(front) = front.filter(|f| f.file_name().is_some_and(|sha| *f == releases.join(sha))) else {
            return Err("the selected front is not a release on this estate".into());
        };
        verify_artifact(&front, None, &door).map_err(|e| format!("release {} does not verify: {e}", front.display()))?;
        front.file_name().map(|sha| sha.to_string_lossy().into_owned()).unwrap_or_default()
    };
    let state = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let [run, sock] = crate::listen::SOCKET_REL;
    let max = setting(global, "fleetd.max_frame_bytes").as_u64().unwrap_or(16 << 20) as usize;
    let node = |seat: &str| fleetd_seats::keycheck::recorded_node(global, &state, &read, Path::new("/proc"), seat);
    let mut front = FrontSocket(state.join(run).join(sock), max);
    let mut check = fleetd_seats::keycheck::Check {
        front: &mut front,
        admin_key: state.join(crate::keys::ADMIN_KEY_FILE),
        global_dir: global.to_path_buf(),
        fab_global: fab_global.to_path_buf(),
        setting: &read,
        node: &node,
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

/// The front's socket as gen3 seatclient.call dials it: hello, then the request proved by the key file, one answer.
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
                return Err(format!("an answer of {size} bytes passes fleetd.max_frame_bytes"));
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

/// `fleetd/registrytick.py run [--state-root DIR] [--json]` (duty 11, fleetd_store::registry_publish::tick_main).
fn registry_publish(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (rc, said, notes) = fleetd_store::registry_publish::tick_main(args, fleet_home().map(|h| h.join("_global")), fab_home());
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    rc
}

/// gen3 `Meter._load` over `<root>/.state/land-meter.json`: a state that does not read, or is not version 1,
/// is a blank one (no verdict folded). Shared by `tick::scoreboard` and the resident `Score` duty.
pub(crate) fn read_land_meter_verdicts(root: &Path) -> Vec<serde_json::Value> {
    fleetd_infra::fs::read_regular(&root.join(".state").join("land-meter.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .filter(|d| d.get("v").and_then(serde_json::Value::as_i64) == Some(1))
        .and_then(|d| d.get("verdicts").and_then(serde_json::Value::as_array).cloned())
        .unwrap_or_default()
}

/// `fleetd/scoretick.py run [--state-root DIR] [--json]` (duty 14, fleetd_actuators::score): one refresh of the score board
/// outside the resident, its sources bound from disk as gen3's bind_sources binds them: the task fold (here the routed union
/// the resident reads, duty 8's), the keeper verdicts gen3's land meter keeps in `<state root>/.state/land-meter.json`, and git.
/// The fab settings are the shipped catalog's (gen3 home_for's fab lookup). Exit NO_READING_RC (3) when every metric read
/// UNKNOWN, 1 when the snapshot did not publish.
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
    let global_dir = state_root.parent().map(|p| p.join("_global")).unwrap_or_else(|| state_root.clone());
    let fab = fleetd_store::settings::catalog::Catalog::shipped_fab();
    let setting = |key: &str| fab.default_of(key).and_then(|v| serde_json::from_str(&fleetd_infra::pyjson::dumps(v)).ok());
    let read_tasks = || -> Result<score::TaskRows, String> {
        let st = fleetd_tasks::settings::Settings::load(&state_root).map_err(|e| format!("the task settings did not read: {e}"))?;
        let rows = fleetd_tasks::Tasks::open(&state_root).union_rows(&st).map_err(|e| format!("the task fold did not read: {e}"))?;
        Ok(rows.rows.iter().map(|(id, row)| (id.clone(), (**row).clone())).collect())
    };
    // gen3 Meter._load: a state that does not read, or is not version 1, is a blank one: no verdict folded.
    let verdicts = || read_land_meter_verdicts(&state_root);
    let binds = score::Binds {
        state_root: state_root.clone(),
        global_dir,
        read_tasks: Some(&read_tasks),
        verdicts: Some(&verdicts),
        board_read: None,
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let (doc, errors) = match score::refresh(&binds, &setting, now) {
        Ok(done) => done,
        Err(why) => {
            let _ = writeln!(err, "scoretick: the snapshot did not publish: {why}");
            return 1;
        }
    };
    for error in &errors {
        let _ = writeln!(err, "fab score: {error}");
    }
    if as_json {
        let _ = writeln!(out, "{}", fleetd_infra::pyjson::dumps_value(&doc, Some(1), true));
    } else {
        let n = doc["metrics"].as_object().map_or(0, |m| m.len());
        let _ = writeln!(out, "fab score refresh: {n} metric(s) at {}", fleetd_infra::pyjson::float_repr(now));
    }
    if score::blind(&doc) { score::NO_READING_RC } else { 0 }
}


/// `fleetd/tuning.py run --state-root DIR [--json] [--dry]` (duty 14, fleetd_actuators::tuning::tick_main).
fn tuning(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    fleetd_actuators::tuning::tick_main(args, fab_home(), out, err)
}

/// `fleetd/superfan.py run|status|selftest|stats|outcome ...` (duty 14, fleetd_actuators::superfan::tick_main).
fn superfan(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let (rc, said, notes) = fleetd_actuators::superfan::tick_main(
        args,
        fleet_home().map(|h| h.join("_global")),
        fab_home(),
        crate::phase::own_land_watch(),
        crate::listen::DEFAULT_ROOT_DIR,
        now,
        |global, room, text| {
            post_machine_row(global, room, fleetd_actuators::superfan::SENDER, text, None).map(|_| ())
        },
    );
    let _ = out.write_all(said.as_bytes());
    let _ = err.write_all(notes.as_bytes());
    rc
}

fn setting_override(global: &Path, key: &str) -> Option<Value> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let (v, src) = Product::fleet(global, None, Catalog::shipped_fleet()).lookup(key, None)?;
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
/// staged width walk (`scripts/console-width-gate`, the land gate's console leg). No front and no duties compose:
/// the pages render their empty-estate states, which is the markup the browser-overflow rule grades. `--port 0`
/// binds an ephemeral port and the bound address is printed on stdout for the caller to read.
fn console_follow_serve(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut port, mut root) = (0u16, None::<PathBuf>);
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
    let decisions = std::sync::Arc::new(fleetd_console::DecisionStore::new(global, chat_dir, root.clone()));
    let backend = std::sync::Arc::new(fleetd_console::ConsoleDoorBackend::new(decisions));
    let door_settings = fleetd_console::OwnerDoorSettings { state_root: root.clone(), ..Default::default() };
    let door = match fleetd_console::OwnerDoor::new_unpublished(door_settings, backend.clone()) {
        Ok(d) => std::sync::Arc::new(d),
        Err(e) => { let _ = writeln!(err, "console_follow serve: owner door: {e}"); return 1; }
    };
    // Bind before constructing the Console: admission (host_allowed) compares the request's Host port with
    // settings.port, so an ephemeral --port 0 must be resolved to the bound port first or every page 403s.
    let mut settings = fleetd_console::ConsoleSettings { port, ..Default::default() };
    let listener = match std::net::TcpListener::bind((settings.bind_host.as_str(), settings.port)) {
        Ok(l) => l,
        Err(e) => { let _ = writeln!(err, "console_follow serve: bind {}:{}: {e}", settings.bind_host, settings.port); return 1; }
    };
    let addr = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => { let _ = writeln!(err, "console_follow serve: local_addr: {e}"); return 1; }
    };
    settings.port = addr.port();
    let console = match fleetd_console::Console::try_new(root.clone(), settings, None, door, backend) {
        Ok(c) => std::sync::Arc::new(c.with_global_root(console_global)),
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

/// `fabd/consolefollow.py [status] | run [--timer] | walk ...` (duty 12 `fleetd_console::console_follow` +
/// `fleetd_fab::console_follow` + `fleetd_bones::land_passes::receipts`), executing zero Python.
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
        browser_require: setting(&global, "consolefollow.browser_require").as_str().unwrap_or(&def.browser_require).to_string(),
        timeout_s: setting(&global, "consolefollow.timeout_s").as_u64().unwrap_or(def.timeout_s),
        walks: setting(&global, "consolefollow.walks").as_u64().unwrap_or(def.walks),
        settle_s: setting(&global, "consolefollow.settle_s").as_u64().unwrap_or(def.settle_s),
    };
    let str_opt = |k: &str| setting(&global, k).as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let site = cf::SiteSettings {
        console_pass_file: str_opt(cf::RECEIPT_KEY),
        console_port: setting(&global, cf::CONSOLE_PORT_KEY).as_u64().and_then(|n| u16::try_from(n).ok()).filter(|&p| p > 0),
        candidate: str_opt(cf::CANDIDATE_KEY),
        receipts_dir: setting(&global, cf::RECEIPTS_DIR_KEY).as_str().map(str::to_string),
    };
    let str_list = |v: Value, fb: &[&str]| -> Vec<String> {
        v.as_array()
            .map(|a| a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect())
            .unwrap_or_else(|| fb.iter().map(|s| (*s).to_string()).collect())
    };
    let mut widths = str_list(setting(&global, cf::WIDTHS_KEY), &["1440", "1024", "390"]);
    widths.sort();
    let surface = str_list(
        setting_override(&global, cf::SURFACE_KEY).unwrap_or(Value::Null),
        &["rust/crates/fleetd-console/src/**"],
    );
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
        let effective = match argv.first().map(String::as_str).filter(|&p| p == "fleetd").and_then(|_| std::env::current_exe().ok()) {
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
            gr::write_receipt(sdir, candidate, "console-pass", rdoc, &opts)?;
            let pass = rdoc.get("agent").is_some_and(|a| {
                a.get("majors_open").and_then(Value::as_u64) == Some(0) && a.get("date").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            });
            if let (Some(digests), true) = (digests.as_ref(), pass) {
                gr::write_equivalence_record(sdir, &gr::EquivWriteSpec {
                    candidate_sha: candidate, schema: "console-pass", runner: "fleetd.console_follow", command: &cmd_val,
                    method_sha256: &method_sha, input_digests: digests, original_envelope_sha256: None, verdict: "PASS", written_at: None,
                })?;
            }
            Ok(())
        })
    }
}

/// `fleetd/calibrate.py {scan,propose,run,undo,fires,relabel} ...` (duty 6, fleetd_hooks::calibrate::tick_main).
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
    let conf = fleetd_housekeeping::tmp_quota::TmpQuotaConfig::from_settings(&settings);
    let pager = |text: &str| fleetd_actuators::notify_cli::owner_push(&global, text, "tmp quota", "storm", "tmp-quota", None);
    let res = fleetd_housekeeping::tmp_quota::serve_tmp_quota(&words, &conf, &global, fleetd_housekeeping::unix_now_f64(), &pager);
    write_cmd(&res, out, err)
}

/// `fleet vitals collect [--dry] [--json] [--install-timer]` (duty 13, fleetd_housekeeping::vitals::serve_cli).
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
        |a| fleetd_housekeeping::vitals::systemctl(a, vs.probe_timeout_s),
    );
    write_cmd(&res, out, err)
}

#[cfg(test)]
mod tests {
    use super::{install_gen5_follow, parse_gen5_follow_args, release_follow_gen5, Gen5FollowSubcmd, TICKS};
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn export_check_worker_never_uses_a_partial_or_late_verdict() {
        use std::process::Command;
        use std::time::Duration;
        let run = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            super::run_check(&mut cmd, Duration::from_millis(250))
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

    static GEN5_TEST_N: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "fleetd-tick-{tag}-{}-{}",
            std::process::id(),
            GEN5_TEST_N.fetch_add(1, Ordering::Relaxed)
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

    impl fleetd_release::gen5follow::Host for RecordingHost {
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
    }

    /// The table names each pass at most once: `run_with_io` resolves a name with `.find()` (first match wins), so a
    /// duplicate row silently shadows its twin. A both-sides 3-way merge on `TICKS` (one row per line) unions the two
    /// sides cleanly and leaves two rows for a name — a stale `body: None` beside the live `body: Some` — with no git
    /// conflict, and every set-based property (`BTreeSet` of names) still reads correct because a set drops the
    /// duplicate key. This is the assertion that sees such a table: it counts ROWS per name, never a set of names.
    /// The failure mode it guards: on 2026-12-06 lane/gen5-dutybatch-n7-1206 @ 8f9191152 held 20 rows over 16 distinct
    /// names (`corpus`, `console_follow`, `superfan`, `tuning` each twice), and the stale `None` answered
    /// `not_implemented` for four passes whose bodies the same tree held.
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

    /// P1-4 (`51addff98`): `release_follow_gen5` refuses unknown subcommands/flags (e.g. `status`,
    /// `--help`, `run --dry-run`) with exit 2 and usage instead of falling through into `run_tick`.
    #[test]
    fn release_follow_gen5_refuses_unknown_subcommands_and_flags() {
        assert_eq!(parse_gen5_follow_args(&words(&["follow", "--channel", "gen5"])), Ok(Gen5FollowSubcmd::Run));
        assert_eq!(parse_gen5_follow_args(&words(&["follow", "run", "--channel", "gen5"])), Ok(Gen5FollowSubcmd::Run));
        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "run", "--channel", "gen5", "--timer"])),
            Ok(Gen5FollowSubcmd::Run)
        );
        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "--channel", "gen5", "run", "--timer"])),
            Ok(Gen5FollowSubcmd::Run)
        );
        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "install", "--channel", "gen5"])),
            Ok(Gen5FollowSubcmd::Install)
        );
        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "--channel", "gen5", "install"])),
            Ok(Gen5FollowSubcmd::Install)
        );

        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "seat-config", "--channel", "gen5", "--state-root", "/estate"])),
            Ok(Gen5FollowSubcmd::SeatConfig)
        );
        assert!(parse_gen5_follow_args(&words(&["follow", "seat-config", "--channel", "gen5", "--timer"])).is_err());
        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "flip-units", "--channel", "gen5", "--state-root", "/estate"])),
            Ok(Gen5FollowSubcmd::FlipUnits)
        );
        assert!(parse_gen5_follow_args(&words(&["follow", "flip-units", "--channel", "gen5", "--timer"])).is_err());
        assert!(parse_gen5_follow_args(&words(&["follow", "run", "--channel", "gen5", "--state-root", "/estate"])).is_err());

        // main's --break-glass (merged with this parser): its words parse as Run; parse_release_argv validates them there.
        assert_eq!(
            parse_gen5_follow_args(&words(&["follow", "--channel", "gen5", "--break-glass", "abc", "--actor", "a", "--reason", "r"])),
            Ok(Gen5FollowSubcmd::Run)
        );
        assert!(parse_gen5_follow_args(&words(&["follow", "install", "--channel", "gen5", "--break-glass", "abc"])).is_err());
        assert!(parse_gen5_follow_args(&words(&["follow", "--channel", "gen5", "--actor", "a"])).is_err());

        let t = temp_dir("gen5-subcmd");
        let global = t.join("_global");
        fs::create_dir_all(&global).expect("global dir");
        for bad in [
            words(&["follow", "--help", "--channel", "gen5"]),
            words(&["follow", "install", "--channel", "gen5", "--timer"]),
            words(&["follow", "run", "--dry-run", "--channel", "gen5"]),
            words(&["follow", "status", "--channel", "gen5", "--timer"]),
            words(&["follow", "status", "extra", "--channel", "gen5"]),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let rc = release_follow_gen5(&global, &bad, 1_700_000_000, &mut out, &mut err);
            assert_eq!(rc, 2, "must refuse {bad:?}, stderr={}", String::from_utf8_lossy(&err));
            assert!(out.is_empty(), "refused {bad:?} must write nothing to stdout");
            let stderr = String::from_utf8_lossy(&err);
            assert!(stderr.contains("usage:"), "refused {bad:?} must show usage, got {stderr}");
            assert!(
                !global.join(".state/release-follow-gen5").exists(),
                "refused {bad:?} must not create scratch dir"
            );
        }
        // `status` (12-12, the release-lag reading) reads the follower's record and runs no tick: it writes nothing.
        for status in [words(&["follow", "status", "--channel", "gen5"]), words(&["follow", "--channel", "gen5", "status"])] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = release_follow_gen5(&global, &status, 1_700_000_000, &mut out, &mut err);
            assert_eq!(rc, 0, "status {status:?}: {}", String::from_utf8_lossy(&err));
            let doc: serde_json::Value = serde_json::from_slice(&out).expect("status prints JSON");
            assert_eq!(doc["channel"], "gen5");
            assert!(doc.get("release_lag").is_some() && doc.get("lag_settings").is_some(), "{doc}");
            assert!(!global.join(".state/release-follow-gen5").exists(), "status must not create the scratch dir");
        }
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn release_follow_gen5_lag_reaches_the_joined_inbox_once_without_a_seat() {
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
        use fleetd_release::gen5follow::{Host, RealHost};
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

    #[test]
    fn release_follow_gen5_lag_only_dispatches_the_exact_timer_argv() {
        let args = words(&["follow", "lag", "--channel", "gen5", "--timer"]);
        assert_eq!(parse_gen5_follow_args(&args), Ok(Gen5FollowSubcmd::Lag));
        for bad in [
            words(&["follow", "lag", "--timer"]),
            words(&["follow", "lag", "--channel", "gen3", "--timer"]),
            words(&["follow", "lag", "--channel", "gen5"]),
            words(&["follow", "lag", "--timer", "--channel", "gen5"]),
            words(&["follow", "lag", "--channel", "gen5", "--timer", "--timer"]),
            words(&["follow", "lag", "--channel", "gen5", "--channel", "gen5", "--timer"]),
            words(&["follow", "lag", "--channel", "gen5", "--timer", "--break-glass", "abc"]),
            words(&["follow", "lag", "--channel", "gen5", "--timer", "run"]),
            words(&["follow", "lag", "install", "--channel", "gen5"]),
        ] {
            assert!(parse_gen5_follow_args(&bad).is_err(), "must refuse {bad:?}");
        }

        let global = temp_dir("gen5-lag");
        let estate = fleetd_release::gen5follow::estate_root(&global);
        assert!(estate.starts_with(&global));
        fs::create_dir_all(&estate).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(release_follow_gen5(&global, &args, 1_700_000_000, &mut out, &mut err), 0);
        assert_eq!(out.as_slice(), b"fab release follow lag: no build wait\n");
        assert!(err.is_empty());
        out.clear();
        fs::write(estate.join("follow-state.json"), "not json").unwrap();
        assert_eq!(release_follow_gen5(&global, &args, 1_700_000_300, &mut out, &mut err), 1);
        assert!(String::from_utf8_lossy(&err).contains("parse"));
        assert!(out.is_empty());
        assert!(!global.join(".state/release-follow-gen5").exists());
        assert!(!estate.join("follow.lock").exists());
        let _ = fs::remove_dir_all(&global);
    }

    /// P1-4 (`51addff98`): `install` enforces `guard_estate()` and requires a valid 40-hex release
    /// SHA before writing units, calling systemctl, or calling `point_live()`.
    #[test]
    fn release_follow_gen5_install_enforces_guard_estate_and_40_hex_sha() {
        let t = temp_dir("gen5-install");
        let gen3 = t.join("estate");
        let gen5 = gen3.join("gen5");
        let units = t.join("units");
        let sha = "1e61765747e6a6f0baecb4119ae67ea6a3516974";
        fs::create_dir_all(gen3.join("releases/gen3sha")).expect("gen3");
        std::os::unix::fs::symlink("releases/gen3sha", gen3.join("current")).expect("current");
        std::os::unix::fs::symlink("releases/gen3sha", gen3.join("front")).expect("front");
        let valid_release = gen5.join("releases").join(sha);
        fs::create_dir_all(valid_release.join("bin")).expect("gen5 bin");
        fs::create_dir_all(valid_release.join("entry-points")).expect("entry-points");
        for bin in ["bin/fleetc", "bin/fabclient", "bin/fabc-client"] {
            fs::write(valid_release.join(bin), b"elf").expect("write bin");
            fs::set_permissions(valid_release.join(bin), fs::Permissions::from_mode(0o755)).expect("chmod bin");
        }
        fs::write(valid_release.join("routes-client.json"), b"{}").expect("routes-client");
        for name in ["fleet", "lab", "fab"] {
            std::os::unix::fs::symlink("../bin/fleetc", valid_release.join("entry-points").join(name)).expect("entry");
        }
        fs::create_dir_all(units.join("fleet-fleetd-gen5.service.d")).expect("units");
        fs::write(
            units.join("fleet-fleetd-gen5.service.d/30-front.conf"),
            format!("[Service]\nExecStart=\nExecStart=/usr/bin/env -u FLEET_RULES_DIR {}/bin/fleetd\n", valid_release.display()),
        )
        .expect("drop-in");
        let base_settings = fleetd_release::gen5follow::Gen5FollowSettings {
            enabled: true,
            estate_root: gen5.clone(),
            repo: t.join("repo"),
            front_unit: "fleet-fleetd-gen5.service".into(),
            unit_dir: units.clone(),
            route_unit_global: None,
            scratch: t.join("scratch"),
            min_behind: 1,
            quiet_s: 1100,
            min_interval_s: 1800,
            flip_at_behind: 50,
            canary_s: 300,
            land_runs: t.join("land_runs.jsonl"),
            now_priorities: vec!["p0".into()],
            breakglass_ttl_s: 7200,
            client_root: t.join("clients"),
            hub_bin_dir: t.join("bin"),
            hub_bin_names: vec!["fleet".into(), "lab".into(), "fab".into()],
            hook_sock: t.join("front.sock"),
            front_state_root: t.join("front-state"),
            watch: fleetd_release::gen5watch::WatchSettings::off(),
            prebuild_during_watch: true,
            build_min_cores: fleetd_release::gen5follow::BUILD_MIN_CORES_DEFAULT,
            build_strict: fleetd_release::gen5follow::BUILD_STRICT_DEFAULT.to_owned(),
            build_priority: fleetd_release::gen5follow::BUILD_PRIORITY_DEFAULT.to_owned(),
            build_min_core_speed: fleetd_release::gen5follow::BUILD_MIN_CORE_SPEED_DEFAULT,
            lag: fleetd_release::gen5follow::LagPage::default(),
            hook_homes: None,
            land_repin: fleetd_release::gen5land::LandRepinSettings::off(),
        };

        // 1. gen3 estate root is refused before writing units, calling systemctl, or pointing live.
        let mut gen3_settings = base_settings.clone();
        gen3_settings.estate_root = gen3.clone();
        let mut host = RecordingHost { calls: Vec::new() };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = install_gen5_follow(&gen3_settings, &valid_release, &mut host, &mut out, &mut err);
        assert_eq!(rc, 1, "gen3 estate must be refused");
        assert!(String::from_utf8_lossy(&err).contains("legacy release estate"));
        assert!(host.calls.is_empty(), "refused install must not call systemctl");
        assert!(!units.join("fleet-gen5-release-follow.service").exists());
        assert!(fs::symlink_metadata(gen3.join("live")).is_err());

        // 2. Non-40-hex release dir is refused before writing units, calling systemctl, or pointing live.
        for bad_rel in [
            t.join("target"),
            gen5.join("releases/1e61765747e6a6f0baecb4119ae67ea6a351697"),
            gen5.join("releases/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
        ] {
            let mut host = RecordingHost { calls: Vec::new() };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = install_gen5_follow(&base_settings, &bad_rel, &mut host, &mut out, &mut err);
            assert_eq!(rc, 1, "non-40-hex {} must be refused", bad_rel.display());
            assert!(String::from_utf8_lossy(&err).contains("names no release"));
            assert!(host.calls.is_empty(), "refused install must not call systemctl");
            assert!(!units.join("fleet-gen5-release-follow.service").exists());
            assert!(fs::symlink_metadata(gen5.join("live")).is_err());
        }

        // 3. Valid gen5 estate + 40-hex release installs units, enables timer, and points live.
        let mut host = RecordingHost { calls: Vec::new() };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = install_gen5_follow(&base_settings, &valid_release, &mut host, &mut out, &mut err);
        assert_eq!(rc, 0, "valid install failed: {}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8_lossy(&out).contains(&format!("live -> {}", &sha[..12])));
        let sysctl: Vec<_> = host
            .calls
            .iter()
            .filter(|c| c.first().map(String::as_str) == Some("systemctl"))
            .collect();
        assert_eq!(sysctl.len(), 2, "expected daemon-reload and enable --now: {:?}", host.calls);
        assert!(units.join("fleet-gen5-release-follow.service").exists());
        assert!(units.join("fleet-gen5-release-follow.timer").exists());
        assert_eq!(fs::read_link(gen5.join("live")).expect("live link"), PathBuf::from(format!("releases/{sha}")));
        let _ = fs::remove_dir_all(&t);
    }
}
