//! `fabd-scoreboard-follow`: the release follower's post-flip scoreboard trigger and its detached worker (gen3
//! `python3 -m fabd.scoreboardfollow`, `fabd/scoreboardfollow.py` `main`).

#![forbid(unsafe_code)]

fn main() {
    let args = fleetd_infra::argv::process_args();
    std::process::exit(fleetd_fab::scoreboard_follow::main_with_args(&args));
}
