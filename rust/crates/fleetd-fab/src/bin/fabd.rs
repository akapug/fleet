
#![forbid(unsafe_code)]

fn main() {
    // Before any thread: glibc gives each busy thread its own arena and keeps each arena's high water, and one made
    // before the bound stays.
    fleetd_infra::alloc::bound();
    std::process::exit(fleetd_fab::daemon::run());
}
