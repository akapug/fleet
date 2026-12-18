
#![forbid(unsafe_code)]

fn main() {
    std::process::exit(fleetd_fab::daemon::run());
}
