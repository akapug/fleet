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

/// The default `subagent_cap.waiting_ceiling_x` factor when no word names a seat or family.
pub const DEFAULT_WAITING_CEILING_X: f64 = 2.0;

/// A waiting-helper ceiling factor (`subagent_cap.waiting_ceiling_x`): a finite number from 1 to 16.
pub fn waiting_ceiling_x(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|f| f.is_finite() && (1.0..=16.0).contains(f))
}

pub const PROFILES: &str = "compaction.profiles";
pub const PROFILE_OF: &str = "compaction.profile_of";
pub const WINDOWS: &str = "compaction.seat_windows";
pub const ARMS: &str = "precompute.arm_fractions";
/// The head start of the sessions fleet starts for one row (Claude Code's `sdk` row), when it is not their seat's own.
pub const RUNNER_ARM: &str = "precompute.runner_arm_fraction";
pub const SUMMARY: &str = "compaction.summary_instructions_text";

/// The longest text a profile gives a key, in characters (the shared setting states no bound of its own).
pub const TEXT_CHARS: usize = 4_000;

/// The value a profile key takes.
#[derive(Debug, Clone, Copy)]
pub enum Takes {
    /// A whole number between the two, both included.
    Whole(i64, i64),
    /// A [`fraction`].
    Fraction,
    /// A text that is not empty, of at most this many characters.
    Text(usize),
}

/// The working tail counts in its first 2,048 tokens (fleetd-hooks powercompact/fallback.rs, 8,192 bytes). At least
/// one day, one percent and 4,000 bytes of carry always stay: no profile takes the owner's words out of a
/// compaction. The `gate.` names are those of the gate a local model's seat stands behind (its program reads them
/// from `fleet settings explain compaction.profiles --seat S`): no fleet code reads one, and only a seat behind
/// that gate has them.
pub const PROFILE_KEYS: [(&str, Takes); 19] = [
    (WINDOWS, Takes::Whole(100_000, 2_000_000)),
    (ARMS, Takes::Fraction),
    ("compaction.carry_max_pct", Takes::Whole(1, 80)),
    ("compaction.carry_days", Takes::Whole(1, 31)),
    ("compaction.powercompact_inline_max_bytes", Takes::Whole(4_000, 262_144)),
    ("compaction.powercompact_tail_tokens", Takes::Whole(0, 2_048)),
    ("compaction.rules_chars", Takes::Whole(0, 8_000)),
    ("compaction.practices_chars", Takes::Whole(0, 4_000)),
    ("compaction.helper_lead_chars", Takes::Whole(500, 60_000)),
    ("compaction.helper_brief_chars", Takes::Whole(500, 60_000)),
    (SUMMARY, Takes::Text(TEXT_CHARS)),
    (RUNNER_ARM, Takes::Fraction),
    ("gate.compact_main_tokens", Takes::Whole(3_000, 32_000)),
    ("gate.compact_helper_tokens", Takes::Whole(3_000, 32_000)),
    ("gate.compact_runner_tokens", Takes::Whole(3_000, 32_000)),
    ("gate.compact_helper_lead_chars", Takes::Whole(0, 20_000)),
    ("gate.compact_facts_first", Takes::Whole(0, 1)),
    ("gate.tool_result_max_tokens", Takes::Whole(512, 32_768)),
    ("gate.system_msg_max_tokens", Takes::Whole(512, 32_768)),
];

/// One `compaction.profiles` word, `<name>:<key>=<value>`, or why it is none. The value is all that follows the first
/// `=`, so a text holds its own commas, colons and equals signs.
pub fn profile_row(word: &str) -> Result<(&str, &str, &str), String> {
    let (name, rest) = word.split_once(':').filter(|(n, _)| !n.trim().is_empty()).ok_or("the word names no profile")?;
    let (key, value) = rest.split_once('=').ok_or("the word gives no value")?;
    let (key, value) = (key.trim(), value.trim());
    let Some((_, takes)) = PROFILE_KEYS.iter().find(|(k, _)| *k == key) else {
        return Err(format!("a profile sets only what moves something at a Claude Code seat, not {key:?}: {}", PROFILE_KEYS.map(|(k, _)| k).join(", ")));
    };
    let refused = match *takes {
        Takes::Whole(lo, hi) => (!value.parse::<i64>().is_ok_and(|n| (lo..=hi).contains(&n)))
            .then(|| format!("{key} takes a whole number from {lo} to {hi}, not {value:?}")),
        Takes::Fraction => fraction(value).is_none().then(|| format!("{key} takes a number above 0 and below 1, not {value:?}")),
        Takes::Text(max) => (value.is_empty() || value.chars().count() > max)
            .then(|| format!("{key} takes a text of 1 to {max} characters, not one of {}", value.chars().count())),
    };
    refused.map_or(Ok((name.trim(), key, value)), Err)
}

/// The value `who`'s profile gives `key`, with the profile's name. A `compaction.profile_of` word naming a profile that has no
/// row counts as not written.
pub fn profile<'a>(rows: &[&'a str], of: &[&'a str], who: Who<'_>, key: &str) -> Option<(&'a str, &'a str)> {
    let rows: Vec<(&str, &str, &str)> = rows.iter().filter_map(|w| profile_row(w).ok()).collect();
    let name = pick(of.iter().copied(), who, |name| rows.iter().any(|(n, _, _)| *n == name).then_some(name))?;
    rows.iter().rev().find(|(n, k, _)| *n == name && *k == key).map(|(n, _, value)| (*n, *value))
}
