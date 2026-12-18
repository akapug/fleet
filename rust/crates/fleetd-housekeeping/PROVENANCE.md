# Provenance — `fleetd-housekeeping`

The paths below are relative to this crate. To compare them with the Python
The examples
use `b0f0e5a847` as a reference snapshot, not a claim of byte-for-byte identity.

- `src/incidents_dark.rs` implements the declared-dark record format and incident
  commands. See `b0f0e5a847:the runtime module and
  `b0f0e5a847:rust/crates/fleetd-bin/src/cli_incidents.rs`.
- `src/gc_loop.rs` owns the garbage collection loop.
  `b0f0e5a847:the runtime module. The steps in `src/gc_retain.rs`, `src/gc_rooms.rs`,
  `src/gc_trash.rs`, `src/gc_packs.rs` and `src/gc_disk.rs` correspond to the
  `gcretain.py` and `gcmounts.py`, `gcrooms.py`, `gctrash.py`, `gcpacks.py` and

The earlier Rust references `healthread.rs`, `declared_dark.rs` and `timerhealth.rs`
