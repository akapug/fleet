
use fleetd_front::invocation::{self, Invocation};

fn main() {
    // Before any thread: an arena glibc made before the bound stays (fleetd_infra::alloc).
    fleetd_infra::alloc::bound();
    fleetd_infra::alloc::keep_to_self();
    fleetd_gates::land::stand::hand_seat_reads(fleetd_front::seat_reads);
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
        Invocation::Verb("land-door") => fleetd_gates::land::door::cli::run(&args[1..]),
        Invocation::Verb("commit-guard") => {
            let global = fleetd_gates::commitguard::nevertrack::fleet_global();
            fleetd_gates::commitguard::cli(
                &args[1..], &fleetd_release::release_follower::estate_root(&global), &global,
                fleetd_front::listen::global_dir_from_env,
            )
        }
        Invocation::Verb("tick") => fleetd_front::tick::run(&args[1..]),
        Invocation::Verb("notary") => fleetd_front::notary::cold_main(&args[1..]),
        Invocation::Verb("box-weight") => fleetd_release::boxweight::cli(&args[1..]),
        Invocation::Verb("release-manifest") => fleetd_release::release_follower::manifest_cli(&args[1..]),
        Invocation::Verb("wallfront") => fleetd_seats::wallfront::cli::run(&args[1..], Some(std::sync::Arc::new(fleetd_seats::wallfront::CallbackPager(|s: &fleetd_seats::wallfront::FrontSpec, to: &str, txt: &str, k: &str| fleetd_front::wallfront_deliver(&s.chat_dir, &s.state_root, to, txt, k))))),
        Invocation::Verb("fold-child") => fleetd_seats::foldprocess::child_main(&args[1..]),
        Invocation::Verb("fab-alarm") => fleetd_front::fab_alarm::cli(&args[1..]),
        Invocation::Verb("fab-share-check") => fleetd_front::fab_share::cli(&args[1..]),
        Invocation::Verb("twice") => fleetd_hooks::twice::cli(&args[1..]),
        Invocation::Verb("project-setup") => fleetd_front::project_setup::cli(&args[1..]),
        Invocation::Verb("project-net") => fleetd_front::project_net::cli(&args[1..]),
        Invocation::Verb("guest") => fleetd_seats::guest::cli(&args[1..]),
        Invocation::Verb("watch") => fleetd_seats::duty::watch::cli(&args[1..]),
        Invocation::Verb("desktop-wake") => fleetd_bones::desktop_wake::child_main(&args[1..]),
        Invocation::Verb("row-moves-dry") => {
            let dry = fleetd_front::tick::global_dir(&args[1..]).ok_or_else(|| "no state root".to_owned())
                .and_then(|root| fleetd_planner::planlead::dry_moves(&root, fleetd_infra::time::now_epoch(), fleetd_front::dry_fill(&root)));
            match dry {
                Ok(lines) => {
                    println!("{}", lines.join("\n"));
                    0
                }
                Err(why) => {
                    eprintln!("fleetd row-moves-dry: {why}");
                    1
                }
            }
        }
        Invocation::Verb(verb @ ("moved-in" | "blanked-book")) => {
            let done = match (verb, &args[1..]) {
                ("moved-in", []) => fleetd_front::listen::global_dir_from_env().and_then(|global| fleetd_front::listen::state_root_from_env().map(|front| (global, front)))
                    .and_then(|(global, front)| fleetd_tasks::movein::move_in(&global, &front)),
                ("moved-in", _) => Err("it takes no words".to_owned()),
                (_, [proved, copy]) => fleetd_tasks::movein::blanked_book(proved.as_ref(), copy.as_ref()),
                _ => Err("it takes two folders: the copied books, and the same with their secret values blanked".to_owned()),
            };
            match done {
                Ok(said) => {
                    println!("fleetd {verb}: {said}");
                    0
                }
                Err(why) => {
                    eprintln!("fleetd {verb}: {why}");
                    1
                }
            }
        }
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
