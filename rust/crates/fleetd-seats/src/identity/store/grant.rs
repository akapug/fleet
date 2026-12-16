//! `identity.grant`: explicit opt-in capabilities (`tool_secrets.use`/`put`) or administrator-only
//! `settings.scoped_set` for an active enrolled seat, never enrollment or role reconciliation
//! (gen3 `fleetd/seatauth.py:881-960`, `rust/crates/fleetd-identity/src/ops.rs:563-700`). Administrator-only
//! `autoswitch.run` (gen5-first) may also go to a seatless unit identity, and `"revoke": true` takes it back.

use serde_json::{Map, Value};
use std::collections::BTreeSet;

use crate::identity::{valid_label, AUTOSWITCH_RUN, AUTOSWITCH_UNIT, OPT_IN, SCOPED_SET, SECRET_GRANT};

use super::add::is_lower_hex64;
use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model::{self, Limits};
use super::open::Opened;
use super::write::{self, Context, Receipt};
use super::StoreError;

pub const NAMESPACE: &str = "fleetd.identity.grant/1";
pub const VERB: &str = "identity.add";
const ALREADY_GRANTED: &str = "UNCHANGED_GRANT";

#[derive(Debug, Clone, PartialEq)]
pub enum Granted {
    Committed(Box<Receipt>),
    Unchanged(String),
}

/// Composed seams for `settings.scoped_set`: the estate administrator's public key and the target
/// seat's eligible authored projects. Absent/empty fails closed with `AUTH_DENIED`. `autoswitch_unit` is the
/// autoswitch unit's key as the trusted unit map names it ([`autoswitch_unit`]), or why it does not read.
#[derive(Debug, Clone)]
pub struct GrantSeams {
    pub admin_public: Option<String>,
    pub eligible_projects: BTreeSet<String>,
    pub autoswitch_unit: Result<String, String>,
}

impl Default for GrantSeams {
    fn default() -> Self {
        GrantSeams { admin_public: None, eligible_projects: BTreeSet::new(), autoswitch_unit: Err("no unit map is bound".into()) }
    }
}

/// The trusted unit map (`<global>/unit-identities.json`, fleetd-release units.rs `DEFAULT_IDENTITY_STORE_FILE`): the public
/// key of [`AUTOSWITCH_UNIT`]'s own key file, read from that file's `public_key_hex` alone (its seed is never read out).
/// A missing map, entry or key file, an entry naming another unit, a key file outside `<global>/keys/` or a key that is
/// not 64 lowercase hex is `Err`, never a guess.
pub fn autoswitch_unit(global: &std::path::Path) -> Result<String, String> {
    let read = |p: &std::path::Path| -> Result<Value, String> {
        let bytes = fleetd_infra::fs::read_regular(p).map_err(|e| format!("{} does not read ({e})", p.display()))?;
        fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| format!("{} is not JSON ({e})", p.display()))
    };
    let map = read(&global.join("unit-identities.json"))?;
    let entry = map["units"].get(AUTOSWITCH_UNIT).ok_or_else(|| format!("the unit map names no {AUTOSWITCH_UNIT}"))?;
    if entry["name"].as_str() != Some(AUTOSWITCH_UNIT) {
        return Err(format!("the unit map's {AUTOSWITCH_UNIT} entry names another unit"));
    }
    let key = entry["key"].as_str().map(std::path::PathBuf::from).ok_or_else(|| format!("the unit map's {AUTOSWITCH_UNIT} entry names no key file"))?;
    if key.parent() != Some(global.join("keys").as_path()) {
        return Err(format!("{AUTOSWITCH_UNIT}'s key file {} is not in {}", key.display(), global.join("keys").display()));
    }
    let public = read(&key)?["public_key_hex"].as_str().map(str::to_owned).unwrap_or_default();
    if !is_lower_hex64(&public) {
        return Err(format!("{AUTOSWITCH_UNIT}'s key file names no 64-hex public key"));
    }
    Ok(public)
}

struct GrantRequest {
    name: String,
    public_key: String,
    wanted: Vec<String>,
    scoped: bool,
    scope_project: Option<String>,
    key: String,
    /// `["autoswitch.run"]` alone: administrator-only, to the autoswitch unit's key alone.
    admin_only: bool,
    /// The target's principal, which an administrator-only grant names exactly.
    principal: Option<String>,
    /// Take the administrator-only grant back (only with `admin_only`).
    revoke: bool,
}

fn valid_project_name(p: &str) -> bool {
    !p.is_empty()
        && p != "."
        && p != ".."
        && !p.contains("..")
        && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The request's `name` (a plain label) and `public_key` (the enrolled seat's, 64 lowercase hex), else the refusal.
pub(super) fn named_key(request: &Map<String, Value>) -> Result<(&str, &str), StoreError> {
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_label(name) {
        return Err(StoreError::new(code::INVALID_NAME, "name must be a plain label"));
    }
    let public_key = request.get("public_key").and_then(Value::as_str).unwrap_or("");
    if !is_lower_hex64(public_key) {
        return Err(StoreError::new(code::INVALID_KEY, "public_key is 64 lowercase hex: the enrolled seat's public key"));
    }
    Ok((name, public_key))
}

/// One fresh `grant:<id>` row per capability, for `principal` in `project`/`repo`.
pub(super) fn insert_grants(tx: &mut dyn Tx, principal: &str, project: &str, repo: &Option<String>, caps: &[String]) -> Result<(), StoreError> {
    for capability in caps {
        tx.execute(
            "INSERT INTO grants VALUES (?,?,?,?,?,0)",
            &[
                Sql::Text(format!("grant:{}", model::fresh_id()?)),
                Sql::Text(principal.to_owned()),
                Sql::Text(project.to_owned()),
                repo.clone().map(Sql::Text).unwrap_or(Sql::Null),
                Sql::Text(capability.clone()),
            ],
        )?;
    }
    Ok(())
}

fn validate_request(request: &Map<String, Value>) -> Result<GrantRequest, StoreError> {
    let (name, public_key) = named_key(request)?;
    let wanted_arr = request.get("capabilities").and_then(Value::as_array);
    let wanted_strs: Option<Vec<String>> = wanted_arr.and_then(|arr| {
        arr.iter().map(|v| v.as_str().map(str::to_owned)).collect()
    });
    let Some(mut wanted) = wanted_strs else {
        return Err(StoreError::new(
            code::INVALID_CAPABILITIES,
            "capabilities must name explicit tool_secrets.use/put grants or settings.scoped_set alone",
        ));
    };
    let scoped = wanted.len() == 1 && wanted[0] == SCOPED_SET;
    let admin_only = wanted.len() == 1 && wanted[0] == AUTOSWITCH_RUN;
    let revoke = match request.get("revoke") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) if admin_only => true,
        Some(_) => return Err(StoreError::new(code::INVALID_CAPABILITIES, "revoke is true only for autoswitch.run alone")),
    };
    let all_opt_in = !wanted.is_empty() && wanted.iter().all(|c| OPT_IN.contains(&c.as_str()));
    if !scoped && !admin_only && !all_opt_in {
        return Err(StoreError::new(
            code::INVALID_CAPABILITIES,
            "capabilities must name explicit tool_secrets.use/put grants or settings.scoped_set alone",
        ));
    }
    let scope_project = if scoped {
        match request.get("project").and_then(Value::as_str) {
            Some(p) if valid_project_name(p) => Some(p.to_owned()),
            _ => {
                return Err(StoreError::new(
                    code::INVALID_PROJECT,
                    "settings.scoped_set requires an authored project name",
                ));
            }
        }
    } else if request.contains_key("project") {
        return Err(StoreError::new(
            code::INVALID_PROJECT,
            "tool secret opt-ins use only the authenticated identity's project/repository",
        ));
    } else {
        None
    };
    let key = match request.get("key") {
        Some(Value::String(k)) if !k.is_empty() => k.clone(),
        _ => return Err(StoreError::new(code::INVALID_KEY, "key names this grant, including retries")),
    };
    wanted.sort();
    wanted.dedup();
    let principal = request.get("principal").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned);
    if admin_only && principal.is_none() {
        return Err(StoreError::new(code::INVALID_NAME, "autoswitch.run names its target's principal exactly"));
    }
    Ok(GrantRequest { name: name.to_owned(), public_key: public_key.to_owned(), wanted, scoped, scope_project, key, admin_only, principal, revoke })
}

pub fn grant<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    seams: &GrantSeams,
    limits: &Limits,
) -> Result<Granted, StoreError> {
    let ask = validate_request(request)?;
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let mut payload = Map::new();
    payload.insert("name".into(), Value::String(ask.name.clone()));
    payload.insert("public_key".into(), Value::String(ask.public_key.clone()));
    payload.insert("capabilities".into(), Value::Array(ask.wanted.iter().cloned().map(Value::String).collect()));
    if let Some(sp) = &ask.scope_project {
        payload.insert("project".into(), Value::String(sp.clone()));
    }
    if let Some(principal) = ask.principal.as_ref().filter(|_| ask.admin_only) {
        payload.insert("principal".into(), Value::String(principal.clone()));
    }
    if ask.revoke {
        payload.insert("revoke".into(), Value::Bool(true));
    }

    let plan = std::cell::RefCell::new((String::new(), Vec::<String>::new()));
    // gen3 binds the administrator by the PROVED key (`context["public_key_hex"] != admin_public` refuses), never by a
    // principal/session that merely holds the admin key row beside another key or none.
    let admin_proved = |tx: &mut dyn Tx| -> bool {
        caller.seat_id.is_none()
            && seams.admin_public.as_deref().is_some_and(|ap| {
                caller.public_key_hex.as_deref() == Some(ap)
                    && tx.query_one(
                    "SELECT 1 FROM identity_keys WHERE principal_id=? AND session_id=? AND public_key_hex=? AND revoked=0",
                    &[Sql::Text(caller.principal_id.clone()), Sql::Text(caller.session_id.clone()), Sql::Text(ap.to_owned())],
                )
                .ok()
                .flatten()
                .is_some()
            })
    };
    let mut validate = |tx: &mut dyn Tx| -> Result<(), StoreError> {
        if ask.admin_only {
            if !admin_proved(tx) {
                return Err(StoreError::new(
                    code::AUTH_DENIED,
                    "autoswitch.run is granted and revoked only by the estate administrator's own authenticated session",
                ));
            }
            if ask.name != AUTOSWITCH_UNIT {
                return Err(StoreError::new(code::AUTH_DENIED, format!("autoswitch.run is managed only for {AUTOSWITCH_UNIT}")));
            }
            // Current map custody is needed to bestow authority; removing authority from an exact stored grant
            // must still work after the unit map changes or cannot be read. The stored key, principal and scope
            // remain exact for both directions, and the capability-specific update cannot touch other grants.
            if !ask.revoke {
                match &seams.autoswitch_unit {
                    Ok(public) if *public == ask.public_key => {}
                    Ok(_) => return Err(StoreError::new(code::AUTH_DENIED,
                        format!("autoswitch.run goes only to {AUTOSWITCH_UNIT} under the key its unit map names"))),
                    Err(why) => return Err(StoreError::new(code::AUTH_DENIED, format!("autoswitch.run: {why}"))),
                }
            }
        } else if ask.scoped {
            write::authorize(tx, caller, "settings.set")?;
            if !admin_proved(tx) {
                return Err(StoreError::new(
                    code::AUTH_DENIED,
                    "settings.scoped_set grants require the estate administrator's own authenticated session",
                ));
            }
            if !ask.scope_project.as_deref().is_some_and(|p| seams.eligible_projects.contains(p)) {
                return Err(StoreError::new(
                    code::AUTH_DENIED,
                    "the target is not an enabled authored member/lead of the requested project",
                ));
            }
        } else {
            write::authorize(tx, caller, SECRET_GRANT)?;
        }
        let target = tx.query_one(
            "SELECT principal_id,session_id,seat_id FROM identity_keys WHERE public_key_hex=? AND label=? AND project_id=? AND repo_id IS ? AND revoked=0",
            &[
                Sql::Text(ask.public_key.clone()),
                Sql::Text(ask.name.clone()),
                Sql::Text(project.clone()),
                repo.clone().map(Sql::Text).unwrap_or(Sql::Null),
            ],
        )?;
        let Some(target) = target else {
            return Err(StoreError::new(code::AUTH_DENIED, "grant needs an active enrolled seat in the caller's project/repository"));
        };
        let principal = target.first().and_then(Sql::as_text).unwrap_or("").to_owned();
        let session = target.get(1).and_then(Sql::as_text).unwrap_or("");
        if ask.admin_only && (ask.principal.as_deref() != Some(principal.as_str()) || target.get(2).and_then(Sql::as_text).is_some()) {
            return Err(StoreError::new(
                code::AUTH_DENIED,
                format!("autoswitch.run goes only to the seatless {AUTOSWITCH_UNIT} key of the named principal in the caller's project/repository"),
            ));
        }
        // A seatless key (a unit identity, `units.grants`) takes only the administrator-only grant, on its active session.
        let active = match (target.get(2).and_then(Sql::as_text), ask.admin_only, ask.revoke) {
            (None, true, true) => None,
            (Some(seat), _, _) => tx.query_one(
                "SELECT 1 FROM sessions s JOIN seat_incarnations i ON i.project_id=s.project_id AND i.incarnation_id=s.incarnation_id AND i.principal_id=s.principal_id WHERE s.project_id=? AND s.session_id=? AND s.principal_id=? AND i.seat_id=? AND s.state='ACTIVE' AND i.state='ACTIVE'",
                &[Sql::Text(project.clone()), Sql::Text(session.to_owned()), Sql::Text(principal.clone()), Sql::Text(seat.to_owned())],
            )?,
            (None, true, false) => tx.query_one(
                "SELECT 1 FROM sessions WHERE project_id=? AND session_id=? AND principal_id=? AND state='ACTIVE'",
                &[Sql::Text(project.clone()), Sql::Text(session.to_owned()), Sql::Text(principal.clone())],
            )?,
            (None, false, _) => {
                return Err(StoreError::new(code::AUTH_DENIED, "grant needs an active enrolled seat in the caller's project/repository"));
            }
        };
        if !ask.revoke && active.is_none() {
            return Err(StoreError::new(code::AUTH_DENIED, "the target seat's current session/incarnation is not active"));
        }
        let rows = tx.query_all(
            "SELECT capability,revoked FROM grants WHERE principal_id=? AND project_id=? AND repo_id IS ?",
            &[Sql::Text(principal.clone()), Sql::Text(project.clone()), repo.clone().map(Sql::Text).unwrap_or(Sql::Null)],
        )?;
        let mut held = BTreeSet::new();
        for row in rows {
            let cap = row.first().and_then(Sql::as_text).unwrap_or("");
            let rev = row.get(1).and_then(Sql::as_int).unwrap_or(0) != 0;
            if rev && !ask.revoke && ask.wanted.iter().any(|w| w == cap) {
                return Err(StoreError::new(code::AUTH_DENIED, "an opt-in grant was explicitly revoked; grant never restores it"));
            }
            if !rev {
                held.insert(cap.to_owned());
            }
        }
        // A grant adds what is not held; a revoke takes back what is.
        let missing: Vec<String> = ask.wanted.iter().filter(|c| held.contains(*c) == ask.revoke).cloned().collect();
        *plan.borrow_mut() = (principal, missing);
        Ok(())
    };
    let mut mutate = |tx: &mut dyn Tx| -> Result<Value, StoreError> {
        let (principal, missing) = plan.borrow().clone();
        if missing.is_empty() {
            return Err(StoreError::bare(ALREADY_GRANTED));
        }
        if ask.revoke {
            for cap in &missing {
                tx.execute(
                    "UPDATE grants SET revoked=1 WHERE principal_id=? AND project_id=? AND repo_id IS ? AND capability=? AND revoked=0",
                    &[Sql::Text(principal.clone()), Sql::Text(project.clone()), repo.clone().map(Sql::Text).unwrap_or(Sql::Null), Sql::Text(cap.clone())],
                )?;
            }
            return Ok(serde_json::json!({ "name": ask.name, "revoked": missing }));
        }
        insert_grants(tx, &principal, &project, &repo, &missing)?;
        Ok(serde_json::json!({ "name": ask.name, "added": missing }))
    };
    match write::apply_operation(store, caller, NAMESPACE, &ask.key, VERB, &payload, limits, Some(&mut validate), &mut mutate) {
        Ok(receipt) => Ok(Granted::Committed(Box::new(receipt))),
        Err(err) if err.code == ALREADY_GRANTED && ask.revoke => Ok(Granted::Unchanged(format!(
            "identity {}: holds none of those capabilities, so nothing was revoked",
            ask.name
        ))),
        Err(err) if err.code == ALREADY_GRANTED => Ok(Granted::Unchanged(format!(
            "identity {}: already holds those explicit opt-in capabilities",
            ask.name
        ))),
        Err(err) => Err(err),
    }
}
