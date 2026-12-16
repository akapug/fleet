//! `identity.bind`: a native join's durable first-bind evidence in the canonical operation log (`seatauth.bind_identity`,
//! gen3 `seatauth.py:448-458` at a8e73dcfbc), not a registry. The receipt marks this principal native even if a roster
//! projection is lost: the store's own read (`Opened::identities`, `storage.py:855-858`) answers `native_joined` from
//! it, and consumers then refuse a missing projection instead of falling back.
//!
//! An identity already native writes nothing. Otherwise one operation under `fleetd.native-bind/1`, key `first`, verb
//! `identity.bind`, empty payload, whose result names the seat; it writes no table of its own (the writer's log is the
//! record), under the same authorization as every identity verb (the seat's role grants `identity.bind`).

use serde_json::{json, Map};

use super::code;
use super::driver::{Driver, Sql};
use super::model::Limits;
use super::open::Opened;
use super::write::{self, Context};
use super::StoreError;

/// gen3's namespace, key and verb for the first native bind.
pub const NAMESPACE: &str = "fleetd.native-bind/1";
pub const KEY: &str = "first";
pub const VERB: &str = "identity.bind";

/// `seatauth.bind_identity(store, context)`: nothing when `native_joined`, else the one operation.
pub fn bind<D: Driver>(store: &mut Opened<D>, context: &Context, native_joined: bool, limits: &Limits) -> Result<(), StoreError> {
    if native_joined {
        return Ok(());
    }
    let seat = context
        .seat_id
        .clone()
        .ok_or_else(|| StoreError::new(code::INVALID_INPUT, "identity.bind needs the caller's seat"))?;
    let mut mutate = |_tx: &mut dyn super::driver::Tx| Ok(json!({"seat_id": seat}));
    write::apply_operation(store, context, NAMESPACE, KEY, VERB, &Map::new(), limits, None, &mut mutate).map(|_| ())
}

/// The bind for the identity enrolled under `public_key_hex` in `store` (the front's own opening, `shared::at`), as its own
/// context (the store's `identities()` row: its principal, project, repo, session, seat, incarnation and team, with the
/// `identity.bind` its role grants). -> whether this call wrote it (false: already native). A key the store does not
/// hold is `AUTH_DENIED`.
pub fn bind_native<D: Driver>(store: &mut Opened<D>, public_key_hex: &str, limits: &Limits) -> Result<bool, StoreError> {
    let row = store
        .identities()?
        .into_iter()
        .find(|r| r.first().and_then(Sql::as_text).is_some_and(|k| k.eq_ignore_ascii_case(public_key_hex)))
        .ok_or_else(|| StoreError::new(code::AUTH_DENIED, "no identity is enrolled under the joining key"))?;
    let text = |i: usize| row.get(i).and_then(Sql::as_text).map(str::to_owned);
    // identities() columns (`open.rs`): key(0), label(1), project(2), repo(3), principal(4), session(5), seat(6),
    // incarnation(7), team(8), native_joined(9).
    let native = row.get(9).and_then(Sql::as_int).is_some_and(|n| n != 0);
    let context = Context {
        principal_id: text(4).unwrap_or_default(),
        project_id: text(2).unwrap_or_default(),
        repo_id: text(3),
        session_id: text(5).unwrap_or_default(),
        capabilities: vec![VERB.to_owned()],
        seat_id: text(6),
        incarnation_id: text(7),
        team_id: text(8),
        name: text(1),
        public_key_hex: text(0),
    };
    bind(store, &context, native, limits)?;
    Ok(!native)
}
