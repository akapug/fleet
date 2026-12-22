//! Who breaks glass: the caller as proved, never a name a flag gave.

use serde_json::Value;

/// A caller proved by its key.
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub name: String,
    pub principal_id: Option<String>,
}

/// `breakglass.admit`: `None` when `ctx` carries a proved identity matching `integrator` or one of
/// `owners`; otherwise the refusal reason.
pub fn admit(ctx: &CallerContext, integrator: &str, owners: &[String], what: &str) -> Option<String> {
    let name = ctx.name.trim();
    if name.is_empty() || ctx.principal_id.as_deref().is_none_or(|p| p.trim().is_empty()) {
        let who = if name.is_empty() { "an unnamed caller" } else { name };
        return Some(format!("{who} carries no proved identity; {what}"));
    }
    let integ = integrator.trim();
    if (!integ.is_empty() && name == integ) || owners.iter().any(|o| o.eq_ignore_ascii_case(name)) {
        return None;
    }
    let shown = if integ.is_empty() { "unset" } else { integ };
    Some(format!("{name} is neither the integrator (seats.integrator_seat: {shown}) nor the owner; {what}"))
}

/// What a row says of a name nobody proved (a rollback's alone: it is never refused for want of a proof).
pub const UNPROVED: &str = "none: the name is as given";

/// A proved caller and what proved it, as its row records it.
#[derive(Debug, Clone)]
pub struct Proof {
    pub caller: CallerContext,
    /// `front`, or `offline: <why no front did>`.
    pub by: String,
}

impl Proof {
    pub fn front(caller: CallerContext) -> Proof { Proof { caller, by: "front".to_owned() } }

    /// The caller row a front attests on a call; None for one with no name.
    pub fn of_call(caller: Option<&Value>) -> Option<Proof> {
        let field = |k: &str| caller?.get(k)?.as_str().filter(|v| !v.is_empty()).map(str::to_owned);
        Some(Proof::front(CallerContext { name: field("name")?, principal_id: field("principal_id") }))
    }

    /// The name a row carries: the proved one. `given` (`--actor`) may be left out, and may not name another.
    pub fn name_for(&self, given: &str) -> Result<String, String> {
        let (name, given) = (self.caller.name.trim(), given.trim());
        if given.is_empty() || given.eq_ignore_ascii_case(name) { return Ok(name.to_owned()); }
        Err(format!("--actor {given} is another's name: the key proves {name}. Run it again with --actor {name}, or with no --actor"))
    }
}
