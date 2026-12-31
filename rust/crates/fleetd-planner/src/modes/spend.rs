use super::modes::*;

pub struct Spender<'a> {
    pub name: &'a str,
    pub family: Option<&'a str>,
    pub project: Option<&'a str>,
    pub running: Option<i64>,
    pub refused: Option<&'a str>,
}

#[derive(Clone, Debug, Default)]
pub struct RosterSeat {
    pub name: String,
    pub family: Option<String>,
    pub project: Option<String>,
    pub parked: bool,
    pub down: bool,
    pub gone: bool,
    pub antigravity_group: Option<String>,
    pub account: Option<String>,
    /// The model the seat's record runs (`model`, else `upstream_model`): which meter of a model-split account it draws
    /// ([`meter_draws`]).
    pub model: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spends_parts(seat_family: Option<&str>, seat_project: Option<&str>, family: &str, members: &[String],
                project: Option<&str>, not_projects: &[String], s: &Settings, possible: bool) -> bool {
    if let Some(f) = seat_family.filter(|f| !f.is_empty()) {
        let mine = family_word(f, s);
        if !std::iter::once(family).chain(members.iter().map(String::as_str)).any(|m| family_word(m, s) == mine) {
            return false;
        }
    } else if !possible {
        return false;
    }
    let seat_project = seat_project.filter(|p| !p.is_empty());
    if possible && seat_project.is_none() {
        return true;
    }
    match project {
        Some(p) => seat_project == Some(p),
        None => !seat_project.is_some_and(|p| not_projects.iter().any(|n| n == p)),
    }
}

pub(super) fn spends(seat: &Spender, family: &str, members: &[String], project: Option<&str>, not_projects: &[String], s: &Settings) -> bool {
    spends_parts(seat.family, seat.project, family, members, project, not_projects, s, false)
}

pub(super) static EVALUATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    pub(super) static THREAD_EVALUATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}


/// How many times this thread has evaluated the burn modes.
pub fn thread_evaluations() -> u64 {
    THREAD_EVALUATIONS.with(std::cell::Cell::get)
}

pub(crate) fn pool_accounts(s: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for word in s.words("capacity.pool_accounts") {
        if let Some((name, account)) = word.rsplit_once('=') {
            let (name, account) = (name.trim(), account.trim());
            if !name.is_empty() && !account.is_empty() {
                out.insert(name.to_owned(), account.to_owned());
            }
        }
    }
    out
}

pub(super) fn pool_account<'a>(pool: &'a Pool, accounts: &'a BTreeMap<String, String>) -> Option<&'a str> {
    pool.room.get("account").and_then(Value::as_str).filter(|a| !a.is_empty()).or_else(|| accounts.get(&pool.name).map(String::as_str))
}

pub(crate) fn draws(seat: &RosterSeat, pool: &Pool, accounts: &BTreeMap<String, String>) -> Option<bool> {
    let named = pool.room.get("drawn_by").and_then(Value::as_array).filter(|a| !a.is_empty());
    if named.is_some_and(|a| a.iter().any(|v| v.as_str() == Some(seat.name.as_str()))) {
        return Some(true);
    }
    if let Some(told) = meter_draws(seat, pool) {
        return Some(told);
    }
    if named.is_some() {
        return Some(false);
    }
    if let (Some(group), Some(bucket)) = (
        seat.antigravity_group.as_deref().filter(|g| !g.is_empty()),
        pool.room.get("quota_group").and_then(Value::as_str).filter(|b| !b.is_empty()),
    ) {
        if !group.eq_ignore_ascii_case(bucket) {
            return Some(false);
        }
    }
    // The room's own account (an agy account pool, crate::agymeter), else the one capacity.pool_accounts names.
    let account = pool_account(pool, accounts)?;
    let seat_acct = seat.account.as_deref().filter(|a| !a.is_empty())?;
    Some(seat_acct == account || pool.members.iter().any(|m| m == seat_acct))
}

/// The meter a seat draws on an account split by model (one Devin account, two meters): a pool that names its
/// `meter` (the meter catalog's pool word, `free` or `paid`) and the free words in force (`meter_models`, from
/// `evenpace.devin_free_families`) is the free meter for a seat whose family or model is one of those words, and
/// the paid meter for any other seat of the family whose model is read. None when the pool names no meter, the
/// seat's record names no family, or its model is unread and its family is no free word: the reader's own
/// `drawn_by` decides then. The seat's record names the model it runs, so a seat under a name the reader's
/// credential directories do not carry still lands on the meter it spends.
pub(super) fn meter_draws(seat: &RosterSeat, pool: &Pool) -> Option<bool> {
    let meter = pool.room.get("meter").and_then(Value::as_str)?;
    let words = pool.room.get("meter_models").and_then(Value::as_array)?;
    seat.family.as_deref().filter(|f| !f.trim().is_empty())?;
    let model = seat.model.as_deref().filter(|m| !m.trim().is_empty());
    let free = words.iter().filter_map(Value::as_str)
        .any(|w| seat.family.as_deref() == Some(w.trim()) || crate::moneyread::free_model_is(model, w));
    if !free && model.is_none() {
        return None;
    }
    Some(free == (meter == FREE_METER))
}
