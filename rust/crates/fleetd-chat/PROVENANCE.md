# Chat & Melds Provenance (`fleetd-chat`)

Gen5 Duty 9 (`rust/crates/fleetd-chat`) is a clean, duty-organized rewrite of Fleet's
chat and meld subsystem, preserving every observable capability and byte-exact signed
wire contract from Gen3 ground truth:

- **Gen3 ground-truth commit:** `033c21640687fd1c6fbacf7c580b8edca928b428` (`akapug/fleet-gen3` `origin/main`)
- **Design blueprint:** `gen5-blueprint-duty09-chat.md` (budget: 12k-18k norm prod lines; Slice 1 vertical core <= 6,000 norm prod lines)

## Pure / Ported Modules & Reference Lineage

The middle column refers to the Gen3 repository, not files in this checkout.
Read a `revision:path` there with `git show revision:path`. Unless otherwise
noted, the revision is `033c21640687` (the commit above). The right column
lists the corresponding files in this crate.

| Module / Concept | Gen3 Source Reference | Gen5 Duty Home |
|---|---|---|
| `meeting`, `meldblock`, `converge`, `meldstanding`, `positionkeep` | `fleetd/meld*.py`, `rust/crates/fleetd-chat/src/{meeting,meldblock,converge,meldstanding,positionkeep}.rs` | `src/meld/` |
| `budget`, `outbound`, `emoji`, `dryrun`, `tokens`, `words` | `fleetd/chatread/{budget,emoji,classify,tags}.py`, `rust/crates/fleetd-chat/src/{budget,outbound,emoji,dryrun}.rs` | `src/meld/`, `src/types.rs`, `src/emoji.rs`, `src/outboundguard.rs` |
| `redact` (`_dsan`, redaction ledger) | `fleetd/chatread/{redact,redactrow}.py`, `033c21640687:rust/crates/fleetd-chat/src/redact.rs` | `src/redact.rs`, `src/store.rs`, `src/post.rs` |
| `sshsig` (SSHSIG verification contract) | `033c21640687:fleetd/machinekey.py`, `033c21640687:rust/crates/fleetd-chat/src/sshsig.rs` | `src/agreement.rs` |
| `sig` / `signing` (`arc-chat-row/1\n`, canonical JSON, keyring, `machine-keys.json`, 67 `SUBSYSTEMS`, `verify` RC 0/1/3) | `fleetd/chatread/{sig,signing,machine}.py`, `033c21640687:fleetd/machinekey.py` | `src/store.rs` |
| `paths` / `.dm-redirect` (hop cap 16 + cycle guard) | `033c21640687:fleetd/chatread/paths.py` | `src/store.rs`, `src/roster.rs` |
| `ack` (`[ACT]` evidence, `ask-close`, `break_glass`) | `033c21640687:fleetd/chatread/ack.py` | `src/ackop.rs`, `src/ackbreakglass.rs`, `src/pending.rs` |
| `roomoutbox` (a node's kept commits and blocks drained to its rooms' one writer under the seat's own key, `seatclient.call`'s proof through `fleetd_seats::identity::SeatKey`) | `5a8172ade7:fleetd/roomoutbox.py`, `5a8172ade7:fleetd/seatclient.py` | `src/outbox.rs` |
| `logflush` / `restorejournal` / `WindowRetention` (`\x1e journal-frame 2`, `blake2b8`, `.chat-flush.json`, `.restored-this-boot`) | `fleetd/chatread/{logflush,restorejournal}.py` | `src/rotate_flush.rs` |

## Dependencies & Constraints

- `#![forbid(unsafe_code)]` across the entire crate.
- All JSON serialization/deserialization uses `serde` / `serde_json` and `fleetd_infra::json`.
- All Ed25519 signing/verification, SHA-256, SHA-512, and BLAKE3 use `fleetd_infra::crypto` (dependency versions pinned in `rust/Cargo.lock`).
- `src/search.rs` streams room rows under row, hit, time and byte limits. Searching does not advance read cursors.
