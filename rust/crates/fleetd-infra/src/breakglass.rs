//! Who breaks glass: the caller as proved, never a name a flag gave.

use serde_json::Value;
use std::path::Path;

/// A caller proved by its key.
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub name: String,
    pub principal_id: Option<String>,
    /// The key is an agent seat's. The owner's own key, which the front enrolled for him, sits in no seat.
    pub seated: bool,
    /// The proved key's public half, when the proof path carries it: the front's caller row and the offline
    /// key check both know it; a `session.whoami` answer echoes it (fleetd-front duty.rs). It is what tells
    /// the owner's own login from any other seatless identity carrying his name.
    pub public_key_hex: Option<String>,
}

/// What `Proof::by` says when the console's owner door attested the press (fleetd-front break_glass.rs): the
/// signed-in page is the owner's login proved by his enrolled device, not by a key file.
pub const SIGNED_IN_PAGE: &str = "the signed-in page";

/// The administrator's public key at `<state_root>/admin-key.json` — the owner's own key (fleetd-front
/// keys.rs `ADMIN_KEY_FILE`; the seats duty reads the same file for `identity.scope.*`, and its comment
/// calls it "the owner's own key"). None when the file is absent or does not read: the owner branch then
/// admits nobody, never a guess.
pub fn admin_public_key(state_root: &Path) -> Option<String> {
    let body = crate::fs::read_regular(&state_root.join("admin-key.json")).ok()?;
    let doc: Value = crate::json::decode(&body).ok()?;
    doc.get("public_key_hex")?.as_str().filter(|k| !k.is_empty()).map(str::to_owned)
}

/// The administrator's public key for an estate whose fleet global dir is `global`: the front's state root is `<global>/fleetd-front` on the routed default and `global` itself when the front was pointed at it (`FLEETD_STATE_ROOT`).
pub fn estate_admin_public_key(global: &Path) -> Option<String> {
    admin_public_key(&global.join("fleetd-front")).or_else(|| admin_public_key(global))
}

/// `breakglass.admit`: `None` when `ctx` carries a proved identity matching `integrator` or, from no seat, the administrator's own key (`admin_key`, the public half of `admin-key.json`); otherwise the refusal reason.
pub fn admit(ctx: &CallerContext, integrator: &str, admin_key: &str, what: &str) -> Option<String> {
    let name = ctx.name.trim();
    if name.is_empty() || ctx.principal_id.as_deref().is_none_or(|p| p.trim().is_empty()) {
        let who = if name.is_empty() { "an unnamed caller" } else { name };
        return Some(format!("{who} carries no proved identity; {what}"));
    }
    let integ = integrator.trim();
    let admin = admin_key.trim();
    let owner = !ctx.seated && !admin.is_empty() && ctx.public_key_hex.as_deref() == Some(admin);
    if (!integ.is_empty() && name == integ) || owner {
        return None;
    }
    let shown = if integ.is_empty() { "unset" } else { integ };
    let name = if ctx.seated { format!("the seat {name}") } else { name.to_owned() };
    Some(format!("{name} is neither the integrator (seats.integrator_seat: {shown}) nor the owner; {what}"))
}

/// What a row says of a name nobody proved (a rollback's alone: it is never refused for want of a proof).
pub const UNPROVED: &str = "none: the name is as given";

/// A proved caller and what proved it, as its row records it.
#[derive(Debug, Clone)]
pub struct Proof {
    pub caller: CallerContext,
    /// `front`, `the signed-in page`, or `offline: <why no front did>`.
    pub by: String,
}

impl Proof {
    pub fn front(caller: CallerContext) -> Proof { Proof { caller, by: "front".to_owned() } }

    /// The caller row a front attests on a call (`seat_id`), or its `session.whoami` answer (`seat`); None for one with no name.
    pub fn of_call(caller: Option<&Value>) -> Option<Proof> {
        let field = |k: &str| caller?.get(k)?.as_str().filter(|v| !v.is_empty()).map(str::to_owned);
        Some(Proof::front(CallerContext { name: field("name")?, principal_id: field("principal_id"),
            seated: field("seat_id").or_else(|| field("seat")).is_some(), public_key_hex: field("public_key_hex") }))
    }

    /// The name a row carries: the proved one. `given` (`--actor`) may be left out, and may not name another.
    pub fn name_for(&self, given: &str) -> Result<String, String> {
        let (name, given) = (self.caller.name.trim(), given.trim());
        if given.is_empty() || given.eq_ignore_ascii_case(name) { return Ok(name.to_owned()); }
        Err(format!("--actor {given} is another's name: the key proves {name}. Run it again with --actor {name}, or with no --actor"))
    }
}
