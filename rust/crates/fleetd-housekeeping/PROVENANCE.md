# Provenance — `fleetd-housekeeping`

The paths below are relative to this crate. To compare them with the Python
implementation, run `git show revision:path` in the Gen3 repository. The examples
use `b0f0e5a847` as a reference snapshot, not a claim of byte-for-byte identity.

- `src/incidents_dark.rs` implements the declared-dark record format and incident
  commands. See `b0f0e5a847:fleetd/declared_dark.py` and
  `b0f0e5a847:rust/crates/fleetd-bin/src/cli_incidents.rs`.
- `src/gc_loop.rs` owns the garbage collection loop. Its Gen3 counterpart is
  `b0f0e5a847:fleetd/gcloop.py`. The steps in `src/gc_retain.rs`, `src/gc_rooms.rs`,
  `src/gc_trash.rs`, `src/gc_packs.rs` and `src/gc_disk.rs` correspond to the
  `gcretain.py` and `gcmounts.py`, `gcrooms.py`, `gctrash.py`, `gcpacks.py` and
  `gcdisk.py` modules in the same Gen3 directory.

The earlier Rust references `healthread.rs`, `declared_dark.rs` and `timerhealth.rs`
are in `b0f0e5a847:rust/crates/fleetd-seats/src` in Gen3, not modules of this crate.
