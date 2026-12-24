//! One value per seat, family, tier or everybody from the words of one setting: the reader of every knob a seat or a family
//! may set for itself (`powercompact.optin_default_bytes`, `precompute.arm_fractions`, `compaction.profile_of`), and the
//! rows of `compaction.profiles`.

/// Who asks. A name fleet does not know is None, and no word is then for it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Who<'a> {
    pub seat: Option<&'a str>,
    pub family: Option<&'a str>,
    /// The seat's tier on the token board (`paced`, `scheduled`, `always-on`, ...; fleetd_seats::tiers).
    pub tier: Option<&'a str>,
}

/// The value the `<who>=<value>` words give a seat: its own word (`@<seat>=`, or `<seat>=`), else its family's, else its
/// tier's, else `*`'s. A word whose value `read` does not take counts as not written, and the later of two words for one
/// name wins. `@` tells a seat from a family of the same name.
pub fn pick<'a, T>(words: impl IntoIterator<Item = &'a str>, who: Who<'_>, read: impl Fn(&'a str) -> Option<T>) -> Option<T> {
    let is = |name: Option<&str>, word: &str| name.is_some_and(|n| !n.is_empty() && n == word);
    let mut best: Option<(u8, T)> = None;
    for word in words {
        let Some((name, value)) = word.split_once('=') else { continue };
        let name = name.trim();
        let rank = match name.strip_prefix('@') {
            Some(name) if is(who.seat, name) => 5,
            Some(_) => continue,
            None if is(who.seat, name) => 4,
            None if is(who.family, name) => 3,
            None if is(who.tier, tier_word(name)) => 2,
            None if name == "*" => 1,
            None => continue,
        };
        if best.as_ref().is_some_and(|(held, _)| *held > rank) { continue; }
        if let Some(value) = read(value.trim()) { best = Some((rank, value)); }
    }
    best.map(|(_, value)| value)
}

/// The token board's tiers by number, as the owner counts them.
pub const TIERS: [(&str, &str); 3] = [("tier1", "paced"), ("tier2", "scheduled"), ("tier3", "always-on")];

/// `tier1`, `tier2` or `tier3` as the token board spells it; any other word as it is.
pub fn tier_word(name: &str) -> &str {
    TIERS.iter().find(|(number, _)| *number == name).map_or(name, |(_, word)| word)
}

/// A local engine as a word names it, `<model>@http://<host:port>[/v1]`: the model it is asked by, and its address.
pub fn engine(text: &str) -> Option<(&str, &str)> {
    let (model, url) = text.split_once('@')?;
    let host = url.strip_prefix("http://")?;
    (!model.is_empty() && !host.is_empty() && !host.starts_with('/')).then_some((model, url.trim_end_matches('/')))
}

/// A share of a whole, above 0 and below 1.
pub fn fraction(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|f| *f > 0.0 && *f < 1.0)
}

pub const PROFILES: &str = "compaction.profiles";
pub const PROFILE_OF: &str = "compaction.profile_of";
pub const WINDOWS: &str = "compaction.seat_windows";
pub const ARMS: &str = "precompute.arm_fractions";

/// The working tail counts in its first 2,048 tokens (fleetd-hooks powercompact/fallback.rs, 8,192 bytes). At least
/// one day, one percent and 4,000 bytes of carry always stay: no profile takes the owner's words out of a
/// compaction.
pub const PROFILE_KEYS: [(&str, Option<(i64, i64)>); 8] = [
    (WINDOWS, Some((100_000, 2_000_000))),
    (ARMS, None),
    ("compaction.carry_max_pct", Some((1, 80))),
    ("compaction.carry_days", Some((1, 31))),
    ("compaction.powercompact_inline_max_bytes", Some((4_000, 262_144))),
    ("compaction.powercompact_tail_tokens", Some((0, 2_048))),
    ("compaction.rules_chars", Some((0, 4_000))),
    ("compaction.practices_chars", Some((0, 4_000))),
];

/// One `compaction.profiles` word, `<name>:<key>=<value>`, or why it is none.
pub fn profile_row(word: &str) -> Result<(&str, &str, &str), String> {
    let (name, rest) = word.split_once(':').filter(|(n, _)| !n.trim().is_empty()).ok_or("the word names no profile")?;
    let (key, value) = rest.split_once('=').ok_or("the word gives no value")?;
    let (key, value) = (key.trim(), value.trim());
    let Some((_, range)) = PROFILE_KEYS.iter().find(|(k, _)| *k == key) else {
        return Err(format!("a profile sets only what moves something at a Claude Code seat, not {key:?}: {}", PROFILE_KEYS.map(|(k, _)| k).join(", ")));
    };
    let ok = match range {
        Some((lo, hi)) => value.parse::<i64>().is_ok_and(|n| (*lo..=*hi).contains(&n)),
        None => fraction(value).is_some(),
    };
    match range {
        _ if ok => Ok((name.trim(), key, value)),
        Some((lo, hi)) => Err(format!("{key} takes a whole number from {lo} to {hi}, not {value:?}")),
        None => Err(format!("{key} takes a number above 0 and below 1, not {value:?}")),
    }
}

/// The value `who`'s profile gives `key`, with the profile's name. A `compaction.profile_of` word naming a profile that has no
/// row counts as not written.
pub fn profile<'a>(rows: &[&'a str], of: &[&'a str], who: Who<'_>, key: &str) -> Option<(&'a str, &'a str)> {
    let rows: Vec<(&str, &str, &str)> = rows.iter().filter_map(|w| profile_row(w).ok()).collect();
    let name = pick(of.iter().copied(), who, |name| rows.iter().any(|(n, _, _)| *n == name).then_some(name))?;
    rows.iter().rev().find(|(n, k, _)| *n == name && *k == key).map(|(n, _, value)| (*n, *value))
}
