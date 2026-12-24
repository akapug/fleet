//! bin/fleet-land: the new landing system of one project, started by hand (fleetd_gates::land::stand).

fn main() {
    // Before a thread starts: each busy one keeps an arena of its own at its high water, and this program runs one a change and a hunt.
    fleetd_infra::alloc::bound();
    std::process::exit(fleetd_gates::land::stand::cli(&fleetd_infra::argv::process_args()));
}
