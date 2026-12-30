//! The follower's unit render and install: the service and timer units, the route timer fragments, and the green flip's unit hand-off.

use super::{front_live_sha, guard_estate, lag_unit_base, lock_held, pending_activation, require_route_scheduler_guard, short, tell_missing, unit_base, Host, ReleaseFollowerSettings};
use super::settings::LIVE_LINK;
use super::host::{argv, command_result, fenced, TICK_S};
use fleetd_infra::fs::InheritedLock;
use std::path::Path;

/// Render the follower's own units and, when `route_unit_global` is set, the route timer
/// fragments from `rel`, then reload the manager once for both — in this process: [`rerender_units`] on the release
/// `live` already names, or a green flip whose settings name no fleet global. A flip with one hands the render to the
/// release it selected instead ([`flip_units`]); the line keeps the route writer's per-fragment observations.
pub(super) fn publish_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, rel: &Path, cwd: &Path, now: u64) -> Result<String, String> {
    let (summary, installed) = unit_pass(s, host, rel, now)?;
    fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd).map_err(|e| format!("follower-unit reload still pending: {e}{summary}"))?;
    let first_runs = crate::route_unit_install::first_run_new_timers(s, host, rel, &installed, cwd);
    Ok(format!("{summary}{first_runs}"))
}

/// The render half of [`publish_units`] and [`flip_units`]: the follower's own units, the route timer fragments and the
/// resident units from `rel`, with the route writer's per-fragment observations. No command runs here, so the release
/// flipped to and the follower that spawned it render the same files. The lead is told once of the timers that release
/// ships and nobody installed.
fn unit_pass(s: &ReleaseFollowerSettings, host: &mut dyn Host, rel: &Path, now: u64) -> Result<(String, Vec<String>), String> {
    write_units(s, rel)?;
    let (route_units, installed) = match &s.route_unit_global {
        None => ("; route timer fragments: off".to_owned(), Vec::new()),
        Some(global) => match crate::route_unit_install::refresh(s, rel, global, now, true) {
            Ok((line, missing, installed)) => (line + &tell_missing(s, host, &missing), installed),
            Err(e) => (format!("; route timer fragments not refreshed: {e}"), Vec::new()),
        },
    };
    let resident_units = crate::route_unit_install::refresh_resident_units(s, rel, true)
        .unwrap_or_else(|e| format!("; resident units not refreshed: {e}"));
    let stale_note = rel
        .file_name()
        .and_then(|n| n.to_str())
        .map(|live| crate::route_unit_install::stale_daemons_note(Path::new("/proc"), &s.estate_root, live))
        .unwrap_or_default();
    Ok((format!("{route_units}{resident_units}{stale_note}"), installed))
}

pub fn flip_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, rel: &Path, cwd: &Path, now: u64) -> Result<String, String> {
    let (summary, installed) = unit_pass(s, host, rel, now)?;
    let words = ["systemctl", "--user", "daemon-reload"];
    command_result(&words, host.run(&argv(&words), cwd))
        .map_err(|e| format!("follower-unit reload still pending: {e}{summary}"))?;
    let first_runs = crate::route_unit_install::first_run_new_timers(s, host, rel, &installed, cwd);
    Ok(format!("{summary}{first_runs}"))
}

pub fn rerender_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64, dry_run: bool) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let lock = match InheritedLock::try_exclusive(&s.estate_root.join("follow.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Err(format!("{}; nothing rendered", lock_held(&e))),
        Err(e) => return Err(format!("follow.lock: {e}; nothing rendered")),
    };
    if pending_activation(s)?.is_some() {
        return Err("a pending activation must recover before units are rendered".to_owned());
    }
    let live = front_live_sha(s)?;
    let link = s.estate_root.join(LIVE_LINK);
    let linked = std::fs::read_link(&link).map_err(|e| format!("{}: {e}; nothing rendered", link.display()))?;
    if linked != Path::new("releases").join(&live) {
        return Err(format!("{} names {}, not the front's release {}; nothing rendered", link.display(), linked.display(), short(&live)));
    }
    let rel = s.estate_root.join("releases").join(&live);
    require_route_scheduler_guard(s, host, &rel).map_err(|e| format!("{e}; nothing rendered"))?;
    if dry_run {
        let route = match &s.route_unit_global {
            None => "; route timer fragments: off".to_owned(),
            Some(global) => crate::route_unit_install::refresh(s, &rel, global, now, false).map(|(line, _, _)| line)
                .unwrap_or_else(|e| format!("; route timer fragments not planned: {e}")),
        };
        let resident = crate::route_unit_install::refresh_resident_units(s, &rel, false)
            .unwrap_or_else(|e| format!("; resident units not planned: {e}"));
        let stale = crate::route_unit_install::stale_daemons_note(Path::new("/proc"), &s.estate_root, &live);
        return Ok(format!("dry run, nothing written: units from {}{route}{resident}{stale}", short(&live)));
    }
    let route = publish_units(s, host, &lock, &rel, &s.estate_root, now)?;
    Ok(format!("units rendered from {}{route}", short(&live)))
}

/// The follower's service and timer for a caller without a fleet global directory.
pub fn render_units(release_dir: &Path, channel: &str) -> (String, String) {
    tick_units(release_dir, channel, "run", 7200)
}

/// The names the follower and lag units also answer to:
/// `Alias=` in the unit's [Install], made a link by `systemctl enable`, which starts nothing. The file keeps its old
/// name, so every reader of the old name is unchanged. Down path: drop the Alias lines, daemon-reload, `reenable` the
/// timers and `disable` the services; that removes the alias links and leaves the timers active.
pub const UNIT_ALIAS: &str = "fleet-release-follow";
const LAG_UNIT_ALIAS: &str = "fleet-release-lag";

fn tick_units(release_dir: &Path, channel: &str, verb: &str, timeout: u64) -> (String, String) {
    let rel = release_dir.display();
    let (base, alias) = if verb == "lag" { (lag_unit_base(channel), LAG_UNIT_ALIAS) } else { (unit_base(channel), UNIT_ALIAS) };
    let service = format!("[Unit]\nDescription={base} for {rel}\n\n[Service]\nType=oneshot\nWorkingDirectory={rel}\nEnvironment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin\nNice=19\nIOSchedulingClass=idle\nCPUQuota=50%\nSlice=fleet.slice\nMemoryMax=2G\nMemorySwapMax=0\nTimeoutStartSec={timeout}\nExecStart={rel}/bin/fleetd tick release follow {verb} --channel {channel} --timer\n\n[Install]\nAlias={alias}.service\n");
    let timer = format!("[Unit]\nDescription={base} every {TICK_S}s\n\n[Timer]\nOnBootSec=15min\nRandomizedDelaySec=0\nOnUnitActiveSec={TICK_S}s\nUnit={base}.service\n\n[Install]\nWantedBy=timers.target\nAlias={alias}.timer\n");
    (service, timer)
}

// writes: ~/.config/systemd/user; shipped release.follow.enabled
pub(super) fn write_units(s: &ReleaseFollowerSettings, rel: &Path) -> Result<(), String> {
    // Only the follower gets the build/deploy budget; lag must still page during a long build.
    let follow = render_units(rel, &s.channel);
    for (base, (service, timer)) in [(unit_base(&s.channel), follow), (lag_unit_base(&s.channel), tick_units(rel, &s.channel, "lag", TICK_S))] {
        for (name, body) in [(format!("{base}.service"), service), (format!("{base}.timer"), timer)] {
            fleetd_infra::fs::replace_atomic(&s.unit_dir.join(&name), body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{name}: {e}"))?;
        }
    }
    Ok(())
}
