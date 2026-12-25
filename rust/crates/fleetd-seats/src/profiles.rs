
use std::collections::BTreeMap;
use std::path::Path;

use fleetd_infra::scoped_words::{self as words, Takes, Who, ARMS, PROFILES, PROFILE_KEYS, PROFILE_OF, RUNNER_ARM, SUMMARY, WINDOWS};
use serde_json::{Map, Value};

use crate::duty::shipped_defaults;

/// The key that says whose profile is which.
pub(crate) const OF: &str = PROFILE_OF;

/// The family and the tier a seat is asked for by.
#[derive(Debug, Default)]
pub struct Named {
    pub seat: String,
    pub family: Option<String>,
    pub tier: Option<String>,
}

impl Named {
    /// From the seat's record: its family (a native Claude seat of none: `native`, `seats.native_family`) and its tier.
    pub fn of(global: &Path, seat: &str, record: &Map<String, Value>, native: Option<&str>) -> Self {
        let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let claude = crate::carryoptin::harness_of(record).as_deref() == Some(crate::recipe::CLAUDE_NATIVE);
        let family = text("family").or(native.filter(|f| claude && !f.is_empty()));
        let known: Vec<&str> = [text("cli"), family, text("provider")].into_iter().flatten().collect();
        let table = crate::tiers::load_tier_table(global);
        let tier = crate::tiers::seat_tier_from_table(&table, seat, &known).map(str::to_owned);
        Self { seat: seat.to_owned(), family: family.map(str::to_owned), tier }
    }

    pub fn who(&self) -> Who<'_> {
        Who { seat: Some(&self.seat), family: self.family.as_deref(), tier: self.tier.as_deref() }
    }
}

pub(crate) fn list(value: Option<&Value>) -> Vec<&str> {
    value.and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).collect())
}

/// Whether any profile is in use, asked before a record or the tier table is read.
pub fn used<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> bool {
    !list(get(PROFILE_OF)).is_empty() && !list(get(PROFILES)).is_empty()
}

/// `(profile, value)` for `key` from the seat's profile.
pub fn value<'a>(get: impl Fn(&str) -> Option<&'a Value>, who: Who<'_>, key: &str) -> Option<(&'a str, &'a str)> {
    words::profile(&list(get(PROFILES)), &list(get(PROFILE_OF)), who, key)
}

/// The whole-number keys the seat's profile sets, to lay over the settings its compaction reads. The window and the head
/// start are words with a seat's own word before them: [`arm`], `fleet seat window`.
pub fn over<'a>(get: impl Fn(&str) -> Option<&'a Value>, who: Who<'_>) -> Vec<(String, Value)> {
    PROFILE_KEYS.iter().filter(|(k, takes)| matches!(takes, Takes::Whole(..)) && *k != WINDOWS && !k.starts_with("gate."))
        .filter_map(|(k, _)| Some(((*k).to_owned(), Value::from(value(&get, who, k)?.1.parse::<i64>().ok()?)))).collect()
}

/// Who `seat` is to a per-seat word, read from its record.
pub fn named(settings: &BTreeMap<String, Value>, state_root: Option<&Path>, global: &Path, seat: &str) -> Named {
    let record = crate::carryoptin::record_of(state_root, global, seat).unwrap_or_default();
    Named::of(global, seat, &record, settings.get("seats.native_family").and_then(Value::as_str).or(Some("claude")))
}

/// `settings` as this seat's compaction reads them, or None when no profile changes one.
pub fn laid(settings: &BTreeMap<String, Value>, state_root: Option<&Path>, global: &Path, seat: Option<&str>) -> Option<BTreeMap<String, Value>> {
    let get = |k: &str| settings.get(k);
    let seat = seat.map(str::trim).filter(|s| !s.is_empty() && used(get))?;
    let named = named(settings, state_root, global, seat);
    let over = over(get, named.who());
    (!over.is_empty()).then(|| settings.iter().map(|(k, v)| (k.clone(), v.clone())).chain(over).collect())
}

/// What the seat's profile sets for `key`, or None when it sets nothing.
fn set_for<'a>(settings: &'a BTreeMap<String, Value>, state_root: Option<&Path>, global: &Path, seat: Option<&str>, key: &str) -> Option<&'a str> {
    let get = |k: &str| settings.get(k);
    let seat = seat.map(str::trim).filter(|s| !s.is_empty() && used(get))?;
    let named = named(settings, state_root, global, seat);
    value(get, named.who(), key).map(|(_, v)| v)
}

/// The whole number the seat's profile sets for `key`, or None when it sets none.
pub fn int(settings: &BTreeMap<String, Value>, state_root: Option<&Path>, global: &Path, seat: Option<&str>, key: &str) -> Option<i64> {
    set_for(settings, state_root, global, seat, key)?.parse().ok()
}

/// What a seat's PreCompact answer asks of the summary itself (`compaction.summary_instructions_text`), with `{session}`
/// filled: its profile's text, else `shared` (the key's value as the caller read it) unless blank, else the shipped one.
pub fn summary_instructions(settings: &BTreeMap<String, Value>, state_root: Option<&Path>, global: &Path, seat: Option<&str>, shared: Option<&str>, session: &str) -> String {
    set_for(settings, state_root, global, seat, SUMMARY)
        .or(shared.filter(|s| !s.trim().is_empty()))
        .or_else(|| shipped_defaults().get(SUMMARY).and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .replace("{session}", if session.is_empty() { "SESSION" } else { session })
}

/// The head start of a seat's precompute and who says it: its own word in `precompute.arm_fractions`, its profile's, then its
/// family's or `*`'s word there.
pub fn arm<'a>(get: impl Fn(&str) -> Option<&'a Value>, who: Who<'_>) -> Option<(f64, String)> {
    let said = list(get(ARMS));
    let own = Who { seat: who.seat, ..Who::default() };
    let own_word = |w: &&str| w.split_once('=').is_some_and(|(n, _)| n.trim() != "*");
    words::pick(said.iter().copied().filter(own_word), own, words::fraction).map(|f| (f, format!("its own word in {ARMS}")))
        .or_else(|| value(&get, who, ARMS).and_then(|(name, v)| Some((words::fraction(v)?, format!("profile {name}")))))
        .or_else(|| words::pick(said, Who { tier: None, ..who }, words::fraction).map(|f| (f, ARMS.to_owned())))
}

/// The two head starts a home is written: its seat's ([`arm`]), and that of the runners, which is the same unless the
/// profile sets [`RUNNER_ARM`]. None when no word names the seat's: Claude Code reads a row only with both in it.
pub fn arms<'a>(get: impl Fn(&str) -> Option<&'a Value>, who: Who<'_>) -> Option<(f64, f64)> {
    let (own, _) = arm(&get, who)?;
    Some((own, value(&get, who, RUNNER_ARM).and_then(|(_, v)| words::fraction(v)).unwrap_or(own)))
}

/// The seat's whole profile as one JSON object, its values as they are written: what a program outside fleet reads (the seat
/// gate). No profile: `profile` null and no values.
pub fn whole<'a>(get: impl Fn(&str) -> Option<&'a Value>, who: Who<'_>) -> Value {
    let set: Vec<(&str, &str, &str)> = PROFILE_KEYS.iter().filter_map(|(k, _)| value(&get, who, k).map(|(name, v)| (*k, name, v))).collect();
    let values: Map<String, Value> = set.iter().map(|(k, _, v)| ((*k).to_owned(), Value::from(*v))).collect();
    serde_json::json!({"seat": who.seat, "family": who.family, "tier": who.tier, "profile": set.first().map(|(_, name, _)| *name), "values": values})
}

/// The words of both settings that do nothing, each with why: `knows` answers whether a name is a seat, a family or a tier.
pub fn unheard<'a>(get: impl Fn(&str) -> Option<&'a Value>, seat: impl Fn(&str) -> bool, other: impl Fn(&str) -> bool) -> Vec<String> {
    let rows = list(get(PROFILES));
    let mut out: Vec<String> = rows.iter().filter_map(|w| words::profile_row(w).err().map(|why| format!("{PROFILES}: {w} does nothing: {why}"))).collect();
    for w in list(get(PROFILE_OF)) {
        let (name, profile) = w.split_once('=').unwrap_or((w, ""));
        let (name, profile) = (name.trim(), profile.trim());
        let known = match name.strip_prefix('@') { Some(s) => seat(s), None => name == "*" || seat(name) || other(words::tier_word(name)) };
        if !known { out.push(format!("{PROFILE_OF}: {w} does nothing: {name} is no seat, family or tier fleet knows")); }
        if !rows.iter().any(|r| words::profile_row(r).is_ok_and(|(n, _, _)| n == profile)) {
            out.push(format!("{PROFILE_OF}: {w} does nothing: {PROFILES} has no row of {profile:?}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: lost-data: every seat's memory changes its size with no word written, or takes another seat's profile
    #[test]
    fn no_word_changes_nothing_and_a_seats_own_word_wins_over_its_profile() {
        let base = |of: Value| BTreeMap::from([
            (PROFILE_OF.to_owned(), of),
            (PROFILES.to_owned(), json!(["short:compaction.carry_max_pct=27", "short:precompute.arm_fractions=0.25", "long:compaction.carry_max_pct=60", "short:compaction.carry_max_pct=99"])),
            (ARMS.to_owned(), json!(["own=0.4", "zeta=0.3"])),
            ("compaction.carry_max_pct".to_owned(), json!(40)),
        ]);
        let global = Path::new("/nonexistent");
        assert_eq!(laid(&base(json!([])), None, global, Some("one")), None);
        let mut no_rows = base(json!(["*=short"]));
        no_rows.insert(PROFILES.to_owned(), json!([]));
        assert_eq!(laid(&no_rows, None, global, Some("one")), None);

        let held = base(json!(["*=long", "tier1=short", "zeta=long", "@one=short", "two=gone"]));
        let get = |k: &str| held.get(k);
        let named = |seat: &str, family: &str, tier: &str| Named { seat: seat.into(), family: Some(family.into()), tier: Some(tier.into()) };
        let share = |n: Named| over(get, n.who());
        let pct = |n: i64| vec![("compaction.carry_max_pct".to_owned(), json!(n))];
        assert_eq!(share(named("one", "zeta", "paced")), pct(27), "the seat's");
        assert_eq!(share(named("x", "zeta", "paced")), pct(60), "the family's before the tier's");
        assert_eq!(share(named("x", "eta", "paced")), pct(27), "the tier's");
        assert_eq!(share(named("two", "eta", "scheduled")), pct(60), "a profile with no row is not written: everybody's");
        let start = |n: Named| arm(get, n.who()).map(|(f, _)| f);
        assert_eq!(start(named("own", "eta", "paced")), Some(0.4), "its own word in the key");
        assert_eq!(start(named("one", "zeta", "x")), Some(0.25), "its profile's before its family's word in the key");
        assert_eq!(start(named("x", "zeta", "x")), Some(0.3), "a profile that does not set it leaves the key's");
        assert_eq!(arms(get, named("one", "zeta", "x").who()), Some((0.25, 0.25)), "runners start as their seat does");
        let mut gate = held.clone();
        gate.insert(PROFILES.to_owned(), json!(["short:precompute.arm_fractions=0.25", "short:precompute.runner_arm_fraction=0.45", "short:gate.compact_main_tokens=12000", "short:gate.compact_facts_first=2"]));
        let get_gate = |k: &str| gate.get(k);
        assert_eq!(arms(get_gate, named("one", "zeta", "x").who()), Some((0.25, 0.45)), "a runner's own");
        let whole = whole(get_gate, named("one", "zeta", "x").who());
        assert_eq!(whole["values"], json!({"precompute.arm_fractions": "0.25", "precompute.runner_arm_fraction": "0.45", "gate.compact_main_tokens": "12000"}), "a value out of range is no word");
        assert_eq!(whole["profile"], json!("short"));
        assert_eq!(over(get_gate, named("one", "zeta", "x").who()), vec![], "the gate's values are no compaction setting of fleet's");
        let named_words = unheard(get, |s| ["one", "two", "own"].contains(&s), |n| ["zeta", "paced"].contains(&n)).join("\n");
        assert!(named_words.contains("two=gone") && named_words.contains("carry_max_pct=99") && named_words.lines().count() == 2, "{named_words}");
        let text = |t: String| words::profile_row(&format!("short:{SUMMARY}={t}")).map(|(_, _, v)| v.to_owned());
        assert_eq!(text("a=1, b: {session}".into()).as_deref(), Ok("a=1, b: {session}"), "all after the first =");
        assert!(text("é".repeat(words::TEXT_CHARS)).is_ok() && text("é".repeat(words::TEXT_CHARS + 1)).is_err() && text("  ".into()).is_err());
    }
}
