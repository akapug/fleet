//! The push-tests rung as the pre-push hook runs it (`push-tests`), and the fix-door custody grammar.

pub mod custody;

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;

/// JSON CLI entrypoint wired under `fleetd land-door push-hook push-tests`.
pub fn cli_dispatch(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
) -> Result<i32, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("usage: fleetd land-door push-hook push-tests".into());
    };
    let mut raw = String::new();
    stdin
        .read_to_string(&mut raw)
        .map_err(|e| format!("reading push-hook payload: {e}"))?;
    let req: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&raw).map_err(|e| format!("invalid push-hook json: {e}"))?
    };
    let out = match sub {
        "push-tests" => handle_push_tests(&req),
        other => return Err(format!("unknown push-hook subcommand {other:?}")),
    };
    let encoded = serde_json::to_string(&out).map_err(|e| format!("encode json: {e}"))?;
    writeln!(stdout, "{encoded}").map_err(|e| format!("write stdout: {e}"))?;
    Ok(0)
}

/// `push-tests`: the duty-4 test-selection rung, run as `fleetd land-door push-hook push-tests` by the
/// pre-push hook (pending:push-tests-hook). The caller sends git's ref-update lines as `refs`
/// (`<local ref> <local sha> <remote ref> <remote sha>` per line); the answer's `rc` is the hook's
/// exit code and `lines` are the verdict lines the hook writes to stderr.
fn handle_push_tests(req: &Value) -> Value {
    use crate::land::pushtests::{self, Push, RungSettings};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    let refs = req.get("refs").and_then(Value::as_str).unwrap_or("").to_owned();
    let root = req
        .get("root")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let trunk_ref = req
        .get("trunk_ref")
        .and_then(Value::as_str)
        .unwrap_or("refs/heads/main")
        .to_owned();
    let land = req
        .get("land")
        .and_then(Value::as_bool)
        .or_else(|| std::env::var(pushtests::LAND_ENV).ok().map(|v| v == "1"))
        .unwrap_or(false);
    let train = req
        .get("train")
        .and_then(Value::as_bool)
        .or_else(|| std::env::var(pushtests::TRAIN_ENV).ok().map(|v| v == "1"))
        .unwrap_or(false);
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let fab_home = req
        .get("fab_home")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(fleetd_infra::fabhome::fab_home);
    let mut settings = fab_home.map_or_else(RungSettings::default, |home| RungSettings::read(&home, at));
    settings.fleet_home = req.get("fleet_home").and_then(Value::as_str).map(PathBuf::from);
    settings.destination = req.get("destination").and_then(Value::as_str).filter(|d| crate::land::git::is_oid(d)).map(str::to_owned);
    settings.reuse &= settings.destination.is_some(); // older hook: no destination binding, so run everything
    let warm = if !land && settings.warm_selection && std::env::var(pushtests::WARM_ENV).map_or(true, |v| v != "0") {
        warm_line(root.as_path(), &refs, &trunk_ref, &settings)
    } else {
        String::new()
    };
    let said = pushtests::push_tests(&Push { root: root.as_path(), trunk_ref: &trunk_ref, land, train }, &refs, &settings);
    let mut lines = said.lines;
    if !warm.is_empty() {
        lines.insert(0, format!("{} {warm}", pushtests::TEST_RUNG));
    }
    json!({"rc": said.rc, "lines": lines})
}

/// Clippy's part of the warm, said beside it: the crates the push's diff touches (the land's own selection, one crate
/// dir per changed path under rust/crates/), or why nothing runs. It is a warm, not a verdict: its red reaches the
/// author through the job's log before the land's gate would say it.
fn clippy_line(root: &Path, base: &str, head: &str, settings: &crate::land::pushtests::RungSettings) -> String {
    let diff = crate::land::git::run(root, &["diff", "--name-only", "--no-renames", base, head], std::time::Duration::from_secs(60), &crate::gate_reuse::PINNED_GIT);
    if !diff.ok() {
        return " Clippy: not warmed (the diff cannot be read)".into();
    }
    let paths: Vec<&str> = diff.out.lines().filter(|l| l.starts_with("rust/")).collect();
    if paths.is_empty() {
        return " Clippy: nothing to warm (the change touches no rust path)".into();
    }
    let all_crates = paths.iter().all(|p| p.strip_prefix("rust/crates/").is_some_and(|r| r.contains('/')));
    if !all_crates {
        return " Clippy: not warmed (the change touches the workspace itself, so it would be the whole workspace)".into();
    }
    let mut dirs: Vec<&str> = paths.iter().filter_map(|p| p.strip_prefix("rust/crates/")?.split('/').next()).collect();
    // A crate dir whose Cargo.toml did not change still builds its deps; the land's clippy selection is the same one.

    dirs.sort_unstable();
    dirs.dedup();
    let mut pkgs = Vec::new();
    for dir in dirs {
        // fail-open-allow: a crate dir with no readable manifest just warms nothing; the land's own Clippy names it.
        let manifest = fleetd_infra::fs::read_regular(&root.join("rust/crates").join(dir).join("Cargo.toml"))
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
        let name = manifest.lines().skip_while(|l| l.trim() != "[package]").find_map(|l| l.trim().strip_prefix("name = \"")?.strip_suffix('"').map(str::to_owned));
        match name {
            Some(n) => pkgs.push(n),
            None => return format!(" Clippy: not warmed (rust/crates/{dir} names no package)"),
        }
    }
    let script = format!("cd rust && cargo clippy {} --all-targets --offline --locked -- -D warnings", pkgs.iter().map(|p| format!("-p {p}")).collect::<Vec<_>>().join(" "));
    let clippy = detached_test(root, head, &script, &settings.fab);
    let clippy = match clippy {
        Ok(job) => format!(" Clippy on {}: warming {job}", pkgs.join(", ")),
        Err(why) => format!(" Clippy: {why}"),
    };
    format!("{clippy}{}", rules_line(root, &diff.out, head, settings))
}

const RULE_STRIP_TEST: &str = "every_rule_strips_to_the_js_prior_ships";

/// The rule-strip leg of the warm, said like Clippy's: run only when the diff touches a rule (rules/*.ts), as one detached
/// fab job of the one test that judges them all.
fn rules_line(root: &Path, diff: &str, head: &str, settings: &crate::land::pushtests::RungSettings) -> String {
    let touched: Vec<&str> = diff.lines().filter(|l| l.strip_prefix("rules/").is_some_and(|r| r.ends_with(".ts"))).collect();
    if touched.is_empty() {
        return String::new();
    }
    let script = format!("cd rust && cargo test -p fleetd-hooks --offline --locked --test suite {RULE_STRIP_TEST}");
    match detached_test(root, head, &script, &settings.fab) {
        Ok(job) => format!("; rule-strip ({} rules changed): warming {job}", touched.len()),
        Err(why) => format!("; rule-strip: {why}"),
    }
}

/// One detached fab job of `script` on `head`, returning its id: the warm's one way to start work, shared by every leg.
fn detached_test(root: &Path, head: &str, script: &str, fab: &str) -> Result<String, String> {
    let mut cmd = std::process::Command::new(fab);
    cmd.args(["test", "--repo", &root.to_string_lossy(), "--ref", head, "--detach", "--", "bash", "-c", script]).current_dir(root);
    match cmd.output() {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            // `fab: id=job_...` is the detached answer's id line.
            text.split_whitespace().map(|w| w.rsplit('=').next().unwrap_or(w)).find(|w| w.starts_with("job_")).map(str::to_owned)
                .ok_or_else(|| "the warm job answered no id".into())
        }
        Ok(o) => Err(format!("not warmed ({})", String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("refused").trim())),
        Err(e) => Err(format!("not warmed ({e})")),
    }
}

/// The warm line a lane push's hook reads: the detached job that builds the units `base..head` selects, started before
/// the land door judges the push (its export check and gate wait on the same tree's build). Best effort: a warm that
/// cannot start says why and changes no verdict. A tip the destination does not hold yet (a new branch) has no base.
fn warm_line(root: &Path, refs: &str, trunk_ref: &str, settings: &crate::land::pushtests::RungSettings) -> String {
    let Some(update) = refs.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|w| w.len() == 4 && w[2] == trunk_ref) else {
        return String::new();
    };
    let (head, base) = (update[1], update[3]);
    if base.chars().all(|c| c == '0') || !crate::land::git::is_oid(base) || !crate::land::git::is_oid(head) {
        return "warming nothing: the destination holds no trunk to compare with".into();
    }
    match crate::land::pushtests::warm_push(root, base, head, settings) {
        Ok(job) => format!("warming {job}: the build of the selected units runs detached; `fab tail {job}` reads it (FAB_PUSH_WARM=0 turns this off).{}", clippy_line(root, base, head, settings)),
        Err(why) => format!("warming nothing: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{rules_line, RULE_STRIP_TEST};

}
