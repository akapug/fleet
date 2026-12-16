//! bin/fab-gate-mint: the process a `fab gate` job runs on a fabd node (fleetd_gates::gate_mint, gen3 fabd/gatereceipt.py).
//!
//!     fab-gate-mint mint SPEC_JSON     (cwd: the job worktree; exit 0 OK, 1 FAILED, 3 UNKNOWN, 2 refused)

fn main() {
    std::process::exit(fleetd_gates::gate_mint::main(&fleetd_infra::argv::process_args()));
}
