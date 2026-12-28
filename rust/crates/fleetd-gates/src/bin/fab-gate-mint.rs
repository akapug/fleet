//! bin/fab-gate-mint: nothing mints a gate receipt. The program stays, and only says so, because a release follower that
//! is live today refuses a release that carries no program of this name.

fn main() {
    eprintln!("fab gate is gone. One whole run: fab test --docker --repo DIR -- bash scripts/gate.sh (the script your gate.json names). To land: fleet land enter.");
    std::process::exit(2);
}
