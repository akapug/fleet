# Infrastructure provenance

`220698f95919447fa6e69379eb564ba2d7afd8b9`, where the core and infrastructure tests
and the offline locked workspace check passed in Fab job `job_04b6ed1bfde89de1beea1c23`.
No legacy JSON, signed-payload codec, or daemon crate is imported with them.

`fs::json_cas` composes the existing `LockGuard`, `replace_atomic`, and the
Duty 6 strict JSON decoder.
`land/effectcell/delivery.py` (`Record.lock`, `read_json`, `Record.save`), uses
one sibling flock per record, a 16 MiB read ceiling, and durable replacement.
stable lock; it does not initialize or recover them. Effect IDs and binding,
start/finish and receipt policy, evidence at the destination, and retention
stay with the future adapter. A visible
but unsynced rewrite is not a landing outcome or permission to repeat an effect.

The Rust workspace uses the registry packages in `rust/vendor`. The copied
packages' archive checksums were matched against the dependency closure of
`fleetd-infra` in that source snapshot.
those packages it actually uses. All compilation and tests run on Fab nodes.
