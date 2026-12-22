
use super::ahead;
use super::conf::Conf;
use super::pass::{attribute_pass, curing_pass, incremental_pass, verdict_pass, ProcessRunner};
use super::state::{
    abandon_by_hand, load, overdue_line, parse_period_s, place, read_lines, repository_line, verdict_lines, RC_OK, RC_RED, RC_UNKNOWN, RC_USAGE, SPELLING,
};
use super::wake::{maybe_wake_attribution, request_start_via_systemctl, should_wake_attribution, WakeContext};
use fleetd_infra::pyjson::dumps_value;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use super::pass::{JobOutput, JobRunner};

const USAGE: &str = "usage: fab ci trunk [--apply | --attribute | --incremental | --verdict SHA | --abandon SHA | --curing LAND --cure-sha SHA | --curing-test TEST --cure-sha SHA] [--force] [--json] [--reds] [--overdue] [--repo DIR | --home-repo] [--state-dir DIR]";

/// Runtime context for one `ci_trunk` invocation (production or test).
pub struct TickContext<'a> {
    pub fleet_home: &'a Path,
    pub fab_home: &'a Path,
    pub release_root: Option<&'a Path>,
    pub cwd: &'a Path,
    pub unit_timeout_s: i64,
    pub attribute_period_s: f64,
    pub now: f64,
    pub seat: &'a str,
    pub runner: &'a dyn JobRunner,
}

#[derive(Default)]
struct Args {
    apply: bool,
    attribute: bool,
    incremental: bool,
    force: bool,
    as_json: bool,
    reds: bool,
    overdue: bool,
    home_repo: bool,
    curing: Option<String>,
    cure_sha: Option<String>,
    curing_test: Vec<String>,
    verdict: Option<String>,
    abandon: Option<String>,
    repo: Option<String>,
    state_dir: Option<String>,
}

fn is_hex_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_args(raw: &[String]) -> Result<Args, String> {
    let rest = match raw.first().map(String::as_str) {
        Some(SPELLING) => &raw[1..],
        _ => raw,
    };
    let mut a = Args::default();
    let mut i = 0;
    while i < rest.len() {
        let word = rest[i].as_str();
        let next_val = |idx: usize, flag: &str| -> Result<String, String> {
            rest.get(idx + 1).cloned().ok_or_else(|| format!("{SPELLING}: error: argument {flag}: expected one argument"))
        };
        match word {
            "--apply" => a.apply = true,
            "--attribute" => a.attribute = true,
            "--incremental" => a.incremental = true,
            "--force" => a.force = true,
            "--json" => a.as_json = true,
            "--reds" => a.reds = true,
            "--overdue" => a.overdue = true,
            "--home-repo" => a.home_repo = true,
            "--curing" => {
                a.curing = Some(next_val(i, word)?);
                i += 2;
                continue;
            }
            "--cure-sha" => {
                a.cure_sha = Some(next_val(i, word)?);
                i += 2;
                continue;
            }
            "--curing-test" => {
                a.curing_test.push(next_val(i, word)?);
                i += 2;
                continue;
            }
            "--verdict" => {
                a.verdict = Some(next_val(i, word)?);
                i += 2;
                continue;
            }
            "--abandon" => {
                a.abandon = Some(next_val(i, word)?);
                i += 2;
                continue;
            }
            "--repo" => {
                a.repo = Some(next_val(i, word)?);
                i += 2;
                continue;
            }
            "--state-dir" => {
                a.state_dir = Some(next_val(i, word)?);
                i += 2;
                continue;
            }
            _ => return Err(format!("{USAGE}\n{SPELLING}: error: unrecognized arguments: {word}")),
        }
        i += 1;
    }
    let has_curing = a.curing.is_some() || !a.curing_test.is_empty();
    let modes = [
        a.apply,
        a.attribute,
        a.curing.is_some(),
        !a.curing_test.is_empty(),
        a.incremental,
        a.verdict.is_some(),
        a.abandon.is_some(),
    ]
    .into_iter()
    .filter(|&b| b)
    .count();
    if (has_curing != a.cure_sha.is_some()) || modes > 1 {
        return Err(format!(
            "{USAGE}\n{SPELLING}: error: choose one of --apply, --attribute, --incremental, --verdict SHA, --abandon SHA, --curing LAND --cure-sha SHA, or --curing-test TEST --cure-sha SHA"
        ));
    }
    for (flag, val) in [("--verdict", a.verdict.as_deref()), ("--abandon", a.abandon.as_deref())] {
        if let Some(v) = val {
            if !is_hex_sha(v) {
                return Err(format!("{USAGE}\n{SPELLING}: error: {flag} takes a commit: 7 to 40 lowercase hex characters"));
            }
        }
    }
    Ok(a)
}

/// Process entrypoint wired from `fleetd tick ci_trunk`.
pub fn run_process(
    args: &[String],
    fleet_home: &Path,
    fab_home: &Path,
    unit_timeout_s: i64,
    attr_every: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let release_root = std::env::current_exe().ok().and_then(|p| p.parent()?.parent().map(Path::to_path_buf));
    let seat = std::env::var("FLEET_CHAT_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("MELD_CHAT_NAME").ok())
        .unwrap_or_default();
    let runner = ProcessRunner;
    let ctx = TickContext {
        fleet_home,
        fab_home,
        release_root: release_root.as_deref(),
        cwd: &cwd,
        unit_timeout_s,
        attribute_period_s: parse_period_s(attr_every),
        now: super::now(),
        seat: seat.trim(),
        runner: &runner,
    };
    run(args, &ctx, out, err)
}

/// Execute `fab ci trunk` with an explicit context and I/O streams.
pub fn run(args: &[String], ctx: &TickContext<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let parsed = match parse_args(args) {
        Ok(a) => a,
        Err(msg) => {
            let _ = writeln!(err, "{msg}");
            return RC_USAGE;
        }
    };
    match run_checked(&parsed, ctx, out) {
        Ok(rc) => rc,
        Err(why) => {
            let _ = writeln!(err, "{SPELLING}: UNKNOWN \u{2014} {why}");
            RC_UNKNOWN
        }
    }
}

fn run_checked(a: &Args, ctx: &TickContext<'_>, out: &mut dyn Write) -> Result<i32, String> {
    let placed = place(
        a.repo.as_deref(),
        a.home_repo,
        a.state_dir.as_deref(),
        ctx.fleet_home,
        ctx.fab_home,
        ctx.release_root,
        ctx.cwd,
    )?;
    if let Some(ref sha) = a.verdict {
        let (lines, doc, rc) = verdict_lines(&placed.state_dir, sha);
        if a.as_json {
            let _ = writeln!(out, "{}", dumps_value(&doc, None, true));
        } else {
            for line in lines {
                let _ = writeln!(out, "{line}");
            }
        }
        return Ok(rc);
    }
    if let Some(ref sha) = a.abandon {
        let (line, rc) = abandon_by_hand(&placed.state_dir, sha, (!ctx.seat.is_empty()).then_some(ctx.seat), ctx.now)?;
        let _ = writeln!(out, "{line}");
        return Ok(rc);
    }
    let is_write = a.apply || a.attribute || a.incremental || a.curing.is_some() || !a.curing_test.is_empty();
    if !is_write {
        let state = load(&placed.state_dir)?;
        if a.overdue {
            let late = overdue_line(&state, ctx.now);
            let _ = writeln!(
                out,
                "{SPELLING}: repository {}: {}",
                placed.top.display(),
                late.as_deref().unwrap_or("no judging pass past its bound")
            );
            return Ok(if late.is_some() { RC_RED } else { RC_OK });
        }
        if a.as_json {
            let judged = state.get("judged").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
            let _ = writeln!(out, "{}", dumps_value(&judged, None, true));
            return Ok(RC_OK);
        }
        let conf = Conf::read_project(ctx.fab_home, &placed.project, ctx.now).ok();
        let (lines, rc) = read_lines(
            &state,
            a.reds,
            Some(ctx.cwd),
            Some((&placed.top, &placed.state_dir)),
            conf.as_ref(),
            Some(&placed.state_dir),
            ctx.now,
        );
        // Line 1 names the checkout this answer is about, before any verdict (see `repository_line`).
        let _ = writeln!(out, "{}", repository_line(&placed.top));
        for line in lines.into_iter().chain(ahead::status(&placed.state_dir)) {
            let _ = writeln!(out, "{line}");
        }
        return Ok(rc);
    }
    let conf = Conf::read_project(ctx.fab_home, &placed.project, ctx.now)?;
    let (mut lines, state) = if a.incremental {
        incremental_pass(&placed.top, &placed.state_dir, &conf, ctx.now, true, ctx.runner)?
    } else if a.attribute {
        attribute_pass(&placed.top, &placed.project, &placed.state_dir, &conf, ctx.now, ctx.attribute_period_s, ctx.runner)?
    } else if a.curing.is_some() || !a.curing_test.is_empty() {
        curing_pass(
            &placed.top,
            &placed.state_dir,
            &conf,
            a.curing.as_deref(),
            &a.curing_test,
            a.cure_sha.as_deref().unwrap_or(""),
            ctx.seat,
            ctx.now,
        )?
    } else {
        let (mut vlines, vstate) = verdict_pass(
            &placed.top,
            &placed.project,
            &placed.state_dir,
            &conf,
            ctx.now,
            a.force,
            ctx.unit_timeout_s,
            ctx.attribute_period_s,
            ctx.runner,
        )?;
        let scheduled = std::env::var("FLEETD_SCHEDULED").ok();
        let published_current = vlines.iter().any(|l| l.starts_with("keeper: main ") && l.contains(" judged: "));
        let wake_ctx = WakeContext {
            home_repo: a.home_repo,
            explicit_state_dir: a.state_dir.is_some(),
            scheduled_unit: scheduled.as_deref(),
            published_current,
            lock_held: false,
        };
        if should_wake_attribution(&wake_ctx, &vstate) {
            if let Some(note) = maybe_wake_attribution(&wake_ctx, &vstate, |unit| {
                request_start_via_systemctl(unit, Duration::from_secs(conf.wake_timeout_s.max(1) as u64))
            }) {
                vlines.push(note);
            }
        }
        // The day's clock-ahead job rides on the pass that judged main; its fault is a line, never the pass's.
        let judged = vstate.get("judged").and_then(|j| j.get("sha")).and_then(|s| s.as_str());
        vlines.extend(
            ahead::step(&placed.top, &placed.project, &placed.state_dir, &conf, judged, ctx.now, ctx.runner)
                .unwrap_or_else(|why| vec![format!("clock-ahead: UNKNOWN: {why}")]),
        );
        (vlines, vstate)
    };
    let (summary, _rc) = read_lines(&state, false, None, None, None, Some(&placed.state_dir), ctx.now);
    lines.extend(summary);
    // Line 1 names the checkout this answer is about, before any verdict (see `repository_line`).
    let _ = writeln!(out, "{}", repository_line(&placed.top));
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
    Ok(RC_OK)
}
