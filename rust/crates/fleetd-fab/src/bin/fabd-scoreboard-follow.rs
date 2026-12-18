
#![forbid(unsafe_code)]

fn main() {
    let args = fleetd_infra::argv::process_args();
    std::process::exit(fleetd_fab::scoreboard_follow::main_with_args(&args));
}
