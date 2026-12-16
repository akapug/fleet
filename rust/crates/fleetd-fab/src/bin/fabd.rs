//! `fabd`, the Gen5 Duty 3 daemon binary serving `FabService` on `fabd.sock`.

#![forbid(unsafe_code)]

fn main() {
    std::process::exit(fleetd_fab::daemon::run());
}
