//! `identity.add` (`seatauth.py:685-751`), the enrolment duty 2's handler serves.
//!
//! The request validation is gen3's, in gen3's order, and each refusal is gen3's word: `kind` is `seat` or `human`
//! (`invalid_kind`); `name` is a label (`invalid_name`); `public_key` is 64 lowercase hex naming an on-curve,
//! non-small-order Ed25519 key (`invalid_key`); `role` may only be declared for a seat, and only a catalog role
//! (`invalid_role`); an omitted capability list (left out, never an explicit null, which refuses `invalid_capabilities`)
//! takes the estate's fresh-enrolment policy, and one that cannot be proved
//! refuses `INVALID_CONFIGURATION` (never enrols with none); a caller may only give capabilities it holds
//! (`capability_not_held`), except an opt-in secret, which needs `tool_secrets.grant`.
//!
//! WHO MAY ADD WHOM. The operation's own authorization is the store's: the caller must hold `identity.add`, live, in its
//! project and repository (`write::authorize` inside the transaction). A seat enrolled with no capability list records
//! the `seat` role (`enrolled_role`, `:700`), and recording a role is delegation: the caller must hold every capability
//! of that role, checked in the same transaction (`validate`, `:721-726`), and `tool_secrets.grant` for a secret opt-in.
//!
//! A retry with the same key and payload returns the first receipt; an add that asks for exactly what already holds
//! (that key, that name, that role, those grants) writes nothing and answers `unchanged` (`:731-738`). Anything else on
//! a key the store names is `KEY_TAKEN`; a label a live key in the project reads is `NAME_TAKEN` (`_enrol`).
//!
//! The scoped-settings opt-in (`settings.scoped_set`) is `identity.grant`'s, not this verb's.

use serde_json::{Map, Value};

use crate::identity::{role_capabilities, valid_label, CAPABILITIES, OPT_IN, SCOPED_SET, SECRET_GRANT};

use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model::{self, Limits};
use super::open::Opened;
use super::write::{self, Context, Enrolment, Receipt};
use super::StoreError;

/// gen3's ctx namespace for an enrolment (`seatauth.NAMESPACE`).
pub const NAMESPACE: &str = "fleetd.identity/1";
/// The verb an enrolment records, and the capability its caller must hold.
pub const VERB: &str = "identity.add";

/// A validated `identity.add` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    /// `seat` or `human`.
    pub kind: String,
    /// The label.
    pub name: String,
    /// The 64-lowercase-hex public key.
    pub public_key: String,
    /// The exact grants to enrol with.
    pub capabilities: Vec<String>,
    /// The idempotency key; `add:<uuid>` when the caller named none.
    pub key: String,
    /// The declared role, seat-only.
    pub role: Option<String>,
    /// The role the enrolment records: the declared one, or `seat` for a seat enrolled with no capability list
    /// (`enrolled_role`, `seatauth.py:700`).
    pub enrolled_role: Option<String>,
}

/// The answer of an `identity.add`: a committed receipt, or the no-op `Unchanged` line.
#[derive(Debug, Clone, PartialEq)]
pub enum Added {
    /// The receipt of the operation that enrolled (or a replay of it).
    Committed(Box<Receipt>),
    /// The identity already holds exactly what was asked for; nothing was written.
    Unchanged(String),
}

impl Added {
    /// The handler's answer data (`seatauth.py:746-751`): the enrolment's ids, or `{name, unchanged}`.
    pub fn data(self, name: &str) -> Value {
        match self {
            Added::Committed(receipt) => receipt.result,
            Added::Unchanged(line) => serde_json::json!({"name": name, "unchanged": line}),
        }
    }
}

/// Validate an `add` request against the caller (`build.add`, `seatauth.py:686-718`) and the estate's fresh-enrolment
/// policy (`default_grants`: `None` when the policy could not prove one, and an omitted list then refuses
/// `INVALID_CONFIGURATION` exactly as gen3's `default_now` does).
pub fn validate_add(
    request: &Map<String, Value>,
    caller: &Context,
    default_grants: Option<&[String]>,
) -> Result<AddRequest, StoreError> {
    let refuse = |code, detail: &str| Err(StoreError::new(code, detail.to_owned()));
    let kind = request.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind != "seat" && kind != "human" {
        return refuse(code::INVALID_KIND, "kind is seat or human");
    }
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_label(name) {
        return refuse(code::INVALID_NAME, "name must be a plain label");
    }
    let public_key = request.get("public_key").and_then(Value::as_str).unwrap_or("");
    if !is_lower_hex64(public_key) {
        return refuse(code::INVALID_KEY, "public_key is 64 lowercase hex: the seat's public_key_hex");
    }
    let raw: [u8; 32] = fleetd_infra::crypto::hex_decode_lower(public_key)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| StoreError::new(code::INVALID_KEY, "public_key is not hex"))?;
    if !fleetd_infra::crypto::valid_public_key(&raw) {
        return refuse(code::INVALID_KEY, "public_key must encode an on-curve, non-small-order Ed25519 key");
    }
    let role = match request.get("role") {
        None | Some(Value::Null) => None,
        Some(Value::String(role)) if kind == "seat" && role_capabilities(role).is_ok() => Some(role.clone()),
        Some(_) => return refuse(code::INVALID_ROLE, "only a seat may declare a catalog role"),
    };
    // An explicit null is not an omission. gen3 read both as None (seatauth.py:814), so a client whose list went missing
    // (12-14: `fleet unit enrol` sent a Go nil slice as null) enrolled a unit with every seat default grant. Only a request
    // that leaves the field out takes the fresh-enrolment policy; no in-tree caller sends null (ledger/divergences.jsonl
    // identity-add-explicit-null-capabilities-refused).
    if matches!(request.get("capabilities"), Some(Value::Null)) {
        return refuse(
            code::INVALID_CAPABILITIES,
            "capabilities is a non-empty list, or left out for seats.default_grants; an explicit null enrols nothing",
        );
    }
    let omitted = request.get("capabilities").is_none();
    let enrolled_role = role.clone().or_else(|| (kind == "seat" && omitted).then(|| "seat".to_owned()));
    let wanted: Vec<String> = if omitted {
        let Some(policy) = default_grants else {
            return refuse(code::INVALID_CONFIGURATION, "seats.default_grants is invalid; no capabilities were enrolled");
        };
        if policy.is_empty() {
            return refuse(code::INVALID_CAPABILITY_POLICY, "seats.default_grants is invalid; no capabilities were enrolled");
        }
        let mut sorted = policy.to_vec();
        sorted.sort();
        sorted
    } else {
        match request.get("capabilities").and_then(Value::as_array) {
            Some(items) if !items.is_empty() && items.iter().all(Value::is_string) => {
                items.iter().filter_map(Value::as_str).map(str::to_owned).collect()
            }
            _ => return refuse(code::INVALID_CAPABILITIES, "capabilities is a non-empty list"),
        }
    };
    if wanted.iter().any(|cap| cap == crate::identity::AUTOSWITCH_RUN) {
        return refuse(
            code::INVALID_CAPABILITIES,
            "autoswitch.run is never enrolled: the administrator grants it to the autoswitch unit through identity.grant",
        );
    }
    if wanted.iter().any(|cap| cap == SCOPED_SET) {
        return refuse(
            code::INVALID_CAPABILITIES,
            "settings.scoped_set is granted through identity.grant, not identity.add",
        );
    }
    if wanted
        .iter()
        .any(|cap| !CAPABILITIES.contains(&cap.as_str()) && !OPT_IN.contains(&cap.as_str()))
    {
        return refuse(
            code::INVALID_CAPABILITIES,
            "capabilities must name known catalog or opt-in capabilities",
        );
    }
    // A caller may only give what it holds; an opt-in secret needs SECRET_GRANT instead (`:714-718`).
    let held: std::collections::BTreeSet<&str> = caller.capabilities.iter().map(String::as_str).collect();
    let opt_in_ok = held.contains(SECRET_GRANT);
    let mut beyond: Vec<&str> = wanted
        .iter()
        .map(String::as_str)
        .filter(|cap| !held.contains(cap) && !(opt_in_ok && OPT_IN.contains(cap)))
        .collect();
    beyond.sort_unstable();
    if let Some(first) = beyond.first() {
        return Err(StoreError::new(
            code::CAPABILITY_NOT_HELD,
            format!("the caller does not hold {first}, so it cannot give it"),
        ));
    }
    // gen3 replaces a key that is not a non-empty string with a fresh one (`:687-688`).
    let key = match request.get("key") {
        Some(Value::String(named)) if !named.is_empty() => named.clone(),
        _ => format!("add:{}", model::fresh_id()?),
    };
    Ok(AddRequest {
        kind: kind.to_owned(),
        name: name.to_owned(),
        public_key: public_key.to_owned(),
        capabilities: wanted,
        key,
        role,
        enrolled_role,
    })
}

/// Run `identity.add`: validate, then one transaction (`seatauth.py:720-751`).
pub fn add<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    default_grants: Option<&[String]>,
    limits: &Limits,
) -> Result<Added, StoreError> {
    let add = validate_add(request, caller, default_grants)?;
    let enrolment = Enrolment {
        kind: &add.kind,
        name: &add.name,
        public_key: &add.public_key,
        wanted: &add.capabilities,
        role: add.enrolled_role.as_deref(),
    };
    let mut sorted = add.capabilities.clone();
    sorted.sort();
    sorted.dedup();
    let secret_opt_in = sorted.iter().any(|cap| OPT_IN.contains(&cap.as_str()));
    let delegated: Vec<String> = sorted.iter().filter(|cap| !OPT_IN.contains(&cap.as_str())).cloned().collect();
    let mut payload = Map::new();
    payload.insert("kind".to_owned(), Value::String(add.kind.clone()));
    payload.insert("name".to_owned(), Value::String(add.name.clone()));
    payload.insert("public_key".to_owned(), Value::String(add.public_key.clone()));
    payload.insert("capabilities".to_owned(), Value::Array(sorted.into_iter().map(Value::String).collect()));
    if let Some(role) = &add.role {
        payload.insert("role".to_owned(), Value::String(role.clone()));
    }
    // Recording future role authority and delegating explicit grants must both be authorized against live DB rows (`:721-726`).
    let required: Vec<&str> = add.enrolled_role.as_deref().and_then(|r| role_capabilities(r).ok()).unwrap_or_default();
    let mut validate = |tx: &mut dyn Tx| -> Result<(), StoreError> {
        for capability in &required {
            write::authorize(tx, caller, capability)?;
        }
        for capability in &delegated {
            if !required.contains(&capability.as_str()) {
                write::authorize(tx, caller, capability)?;
            }
        }
        if secret_opt_in {
            write::authorize(tx, caller, SECRET_GRANT)?;
        }
        Ok(())
    };
    let mut mutate = |tx: &mut dyn Tx| -> Result<Value, StoreError> {
        if already_holds(tx, caller, &add)? {
            return Err(StoreError::bare(code::UNCHANGED));
        }
        write::enrol(tx, caller, &enrolment)
    };
    let validation: Option<write::Validation<'_>> =
        if !required.is_empty() || !delegated.is_empty() || secret_opt_in { Some(&mut validate) } else { None };
    match write::apply_operation(store, caller, NAMESPACE, &add.key, VERB, &payload, limits, validation, &mut mutate) {
        Ok(receipt) => Ok(Added::Committed(Box::new(receipt))),
        Err(err) if err.code == code::UNCHANGED => Ok(Added::Unchanged(format!(
            "identity {}: already enrolled with that key and those capabilities: nothing was written and nobody was told",
            add.name
        ))),
        Err(err) => Err(err),
    }
}

/// Whether this exact identity already holds (`seatauth.py:731-736`): same key, same live label, same declared role
/// (or none asked), and exactly the grants asked for.
fn already_holds(tx: &mut dyn Tx, caller: &Context, add: &AddRequest) -> Result<bool, StoreError> {
    let project = Sql::Text(caller.project_id.clone());
    let held = tx.query_one(
        "SELECT label, revoked, principal_id FROM identity_keys WHERE public_key_hex=? AND project_id=?",
        &[Sql::Text(add.public_key.clone()), project.clone()],
    )?;
    let Some(held) = held else { return Ok(false) };
    let label = held.first().and_then(Sql::as_text).unwrap_or("");
    let revoked = held.get(1).and_then(Sql::as_int).unwrap_or(1);
    let principal = Sql::Text(held.get(2).and_then(Sql::as_text).unwrap_or("").to_owned());
    if revoked != 0 || label != add.name {
        return Ok(false);
    }
    if let Some(role) = &add.role {
        let recorded = tx.query_one(
            "SELECT role FROM identity_roles WHERE project_id=? AND principal_id=?",
            &[project.clone(), principal.clone()],
        )?;
        if recorded.as_ref().and_then(|row| row.first()).and_then(Sql::as_text) != Some(role.as_str()) {
            return Ok(false);
        }
    }
    let grants = tx.query_all(
        "SELECT capability FROM grants WHERE principal_id=? AND project_id=? AND revoked=0",
        &[principal, project],
    )?;
    let have: std::collections::BTreeSet<&str> = grants.iter().filter_map(|row| row.first().and_then(Sql::as_text)).collect();
    let want: std::collections::BTreeSet<&str> = add.capabilities.iter().map(String::as_str).collect();
    Ok(have == want)
}

/// 64 lowercase hex characters (`HEX64`, `seatauth.py:59`). Shared with [`super::reconcile`] and [`super::bootstrap`].
pub(super) fn is_lower_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
