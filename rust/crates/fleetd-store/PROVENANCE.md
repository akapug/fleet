# Provenance — `fleetd-store` (Gen5 Duty 11)

This crate is a clean Gen5 implementation of Duty 11 (`store + settings + events/replica`),
preserving the `KEEP-WHOLE` algorithmic modules from Gen3/Gen4 with zero hand-rolled JSON or crypto.

## `KEEP-WHOLE` Imports

The source column names Git objects in the Gen3 repository. Use `git show revision:path`
there to inspect them. Both files come from `b0f0e5a84707898a87b882ee447718ba296e6ab9`.

| Gen5 File | Gen3/Gen4 Source | Notes |
|---|---|---|
| `src/store_resolve.rs` | `b0f0e5a847:rust/crates/fleetd-hooks/src/store/resolve.rs` | Keyword probe lane (`link_gates`, `Lane`, `Text`, `Census`, `capture_probes`, `retracted_matches`); adapted from `fleetd_core::json::JsonValue` to `serde_json::Value` and wired to `crate::store_model` + `crate::settings_ops`. |
| `src/store_jit.rs` | `b0f0e5a847:rust/crates/fleetd-hooks/src/store/jit.rs` | Stat-keyed JIT lane cache (`Lens`, LRU=8, `FileSig`, `RACY_S = 2.0`, `valid_until` horizon, lock-free walk/build); wired to `crate::time` and `crate::store_model`. |

## Reference Contracts

- `src/store_model.rs`: `SCAN_SUBDIRS`, `TYPE_ORDER`, `ENGLISH_GENERIC_KEYWORDS`, `HEURISTIC_EXTRA`, widest-first root merge, and flat YAML frontmatter rules derived from `b0f0e5a847:rust/crates/fleetd-hooks/src/storeindex.rs`.
- `src/settings_catalog.rs`, `src/settings_ops.rs`: 7-type catalog (`defaults.d/*.json`), 4-layer overlay, culture blocks, `--until` expiry, `changes.jsonl` ledger, and dual-gate authority checks derived from Gen3 `b0f0e5a847:fleetd/defaults.d` and the Duty 11 blueprint.
