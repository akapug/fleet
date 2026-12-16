//! fleetd, the gen5 server: the binary root every crate is reached from (checks/ "reach"). docs/duty1-front.md.
//! `fleetd notary ...` runs `fleet notary` as its own process instead (the audit a resident call does not run).

use fleetd_front::invocation::{self, Invocation};

fn main() {
    // Before any thread: an arena glibc made before the bound stays (fleetd_infra::alloc).
    fleetd_infra::alloc::bound();
    let args = fleetd_infra::argv::process_args();
    // The command line is read whole against one table before anything opens: help, the version and every word the table
    // does not hold answer here, never by starting a front (fleetd_front::invocation).
    let code = match invocation::parse(&args, fleetd_front::listen::state_root_from_env) {
        Invocation::Help => {
            print!("{}", invocation::USAGE);
            0
        }
        Invocation::Version => {
            println!("fleetd {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Invocation::Refuse(why) => {
            eprint!("fleetd: {why}\n{}", invocation::USAGE);
            2
        }
        Invocation::Verb("land-door") => {
            // `land-door receipts` is the producer-side discovery arm (scripts/land asks it before it writes a
            // ticket's builder_gate): it reads fab's own job records through fleetd_front::landfab, which only
            // fleetd-front links (fleetd-gates has no fleetd-fab dep and must not gain a cycle), so it is
            // dispatched here beside the door verb rather than inside the door CLI.
            if args.get(1).is_some_and(|sub| sub == "receipts") {
                let mut tree = None;
                let mut base = None;
                let mut rest = args[2..].iter();
                let mut bad = None;
                while let Some(flag) = rest.next() {
                    match (flag.as_str(), rest.next()) {
                        ("--tree", Some(v)) if tree.is_none() => tree = Some(v.clone()),
                        ("--base", Some(v)) if base.is_none() => base = Some(v.clone()),
                        ("--tree", _) | ("--base", _) => bad = Some(format!("{flag} takes a value")),
                        (other, _) => bad = Some(format!("unknown flag {other:?}")),
                    }
                }
                match (tree, base, bad) {
                    (Some(tree), Some(base), None) => {
                        let fab_home = fleetd_infra::fabhome::fab_home().unwrap_or_default();
                        fleetd_front::landfab::receipts_cmd(&fab_home, &tree, &base)
                    }
                    (_, _, Some(why)) => {
                        eprintln!("fleetd: land-door receipts: {why}");
                        2
                    }
                    _ => {
                        eprintln!("fleetd: usage: fleetd land-door receipts --tree <merge-tree-sha> --base <main-sha>");
                        2
                    }
                }
            } else {
                fleetd_gates::land::door::cli::run(&args[1..])
            }
        }
        Invocation::Verb("commit-guard") => {
            let global = fleetd_gates::commitguard::nevertrack::fleet_global();
            fleetd_gates::commitguard::cli(
                &args[1..], &fleetd_release::gen5follow::estate_root(&global), &global,
                fleetd_front::listen::global_dir_from_env,
            )
        }
        Invocation::Verb("tick") => fleetd_front::tick::run(&args[1..]),
        Invocation::Verb("notary") => fleetd_front::notary::cold_main(&args[1..]),
        Invocation::Verb("box-weight") => fleetd_release::boxweight::cli(&args[1..]),
        Invocation::Verb("brief-budget") => fleetd_front::brief::cli(&args[1..]),
        Invocation::Verb("wallfront") => fleetd_seats::wallfront::cli::run(&args[1..], Some(std::sync::Arc::new(fleetd_seats::wallfront::CallbackPager(|s: &fleetd_seats::wallfront::FrontSpec, to: &str, txt: &str, k: &str| fleetd_front::wallfront_deliver(&s.chat_dir, &s.state_root, to, txt, k))))),
        Invocation::Verb("fold-child") => fleetd_seats::foldprocess::child_main(&args[1..]),
        Invocation::Verb("fab-eval") => fleetd_front::fab_eval::cli(&args[1..]),
        Invocation::Verb("fab-alarm") => fleetd_front::fab_alarm::cli(&args[1..]),
        Invocation::Verb("fab-share-check") => fleetd_front::fab_share::cli(&args[1..]),
        Invocation::Verb("interview") => fleetd_actuators::interview::cli(&args[1..]),
        Invocation::Verb("desktop-wake") => fleetd_bones::desktop_wake::child_main(&args[1..]),
        Invocation::Verb("export") => {
            fleetd_release::export::approve::cli(&args[1..], fleetd_front::tick::global_dir(&[]).as_deref())
        }
        Invocation::Verb(other) => {
            eprintln!("fleetd: the verb {other:?} is in the table but has no arm");
            2
        }
        Invocation::Serve(estate_home) => fleetd_front::run_estate(estate_home.as_deref()),
    };
    std::process::exit(code);
}
