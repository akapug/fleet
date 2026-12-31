use super::modes::*;
pub(super) const LAND_MARGIN_PCT: &[&str] = &["codex=5"];
pub(super) const BUILTIN: [&str; 4] = ["WALLED", "UNKNOWN", "EMPTY", "RESERVED"];
/// Vendor plan constant setting (`<family>=<N>[:basis=<slug>]`).
pub const PLAN_KEY: &str = "subagent_cap.family_plan_lanes";

/// (N, basis) of `family`'s vendor plan constant (`<family>=<N>[:basis=<slug>]`), or None.
pub fn plan_lanes(family: &str, s: &Settings) -> Option<(u64, String)> {
    for word in s.words(PLAN_KEY) {
        let Some((fam, rest)) = word.split_once('=') else { continue };
        let mut parts = rest.split(':');
        let head = parts.next().unwrap_or("");
        let Ok(n) = head.parse::<u64>() else { continue };
        if fam != family || !head.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let basis = parts.find_map(|c| c.strip_prefix("basis=")).filter(|b| !b.is_empty());
        return Some((n, format!("{n} in {PLAN_KEY}{}", basis.map_or_else(String::new, |b| format!(" ({b})")))));
    }
    None
}

/// One `capacity.mode_table` row: `NAME:when=COND|COND:pace=breakeven|until|zero:share=X:reserve=N:quiet:says=TEXT`.
#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub when: Vec<String>,
    pub pace: String,
    pub share: f64,
    pub reserve: Option<f64>,
    pub quiet: bool,
    pub says: Option<String>,
    /// The model tier the family's lead seats run in this mode (`lead_model=MODEL`), said on the mode's line.
    pub lead_model: Option<String>,
}

/// Shipped burn mode table; formerly `capacity.mode_table`.
pub(super) const MODE_TABLE_DEFAULT: &[&str] = &[
    "burn:when=override:pace=until:says=spend the pool to empty by the override's end, reserve included",
    "runahead:when=override:reserve=0:share=1.5:lead_model=fable:says=spend reset-backed surplus that would expire, above even pace, leads on the premium tier, until the override ends or its catch-up is recorded met (family=auto)",
    "expiring:when=resets_expire_unspent>=10:reserve=0:share=1.5:says=spend held weekly resets that would lapse unspent at this pace: each member's week before its reset expires, the owner pressing each reset once its member's week reads full",
    "coast:when=lands_near_zero<=5:reserve=0:lead_model=opus:says=even pace to the reset, leads back on the base tier",
    "sip:when=dry_before_reset|at_reserve|floor<=10|overspend:share=0.8:says=rebuild room: run under break-even",
    "middle:when=always:quiet:says=spend to the reserve by the reset",
];

pub fn table(_s: &Settings) -> Vec<Row> {
    parse_table(MODE_TABLE_DEFAULT.iter().copied())
}

pub(crate) fn parse_table<'a>(words: impl IntoIterator<Item = &'a str>) -> Vec<Row> {
    words
        .into_iter()
        .filter_map(|word| {
            let (name, rest) = word.split_once(':').unwrap_or((word, ""));
            let name = name.trim().to_lowercase();
            let (head, says) = rest.split_once("says=").unwrap_or((rest, ""));
            if name.is_empty() || name == "auto" || BUILTIN.contains(&name.to_uppercase().as_str()) {
                return None;
            }
            let mut row = Row { name: name.to_uppercase(), when: vec![], pace: "breakeven".into(), share: 1.0, reserve: None,
                                quiet: false, says: Some(says.trim().to_owned()).filter(|s| !s.is_empty()), lead_model: None };
            for field in head.split(':').map(str::trim).filter(|f| !f.is_empty()) {
                match field.split_once('=') {
                    Some(("when", v)) => row.when = v.split('|').map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned).collect(),
                    Some(("pace", v)) if ["breakeven", "until", "zero"].contains(&v) => row.pace = v.into(),
                    Some(("share", v)) => row.share = v.trim().parse().ok()?,
                    Some(("reserve", v)) => row.reserve = Some(v.trim().parse().ok()?),
                    Some(("lead_model", v)) if !v.trim().is_empty() => row.lead_model = Some(v.trim().to_owned()),
                    None if field == "quiet" => row.quiet = true,
                    _ => return None,
                }
            }
            (!row.when.is_empty()).then_some(row)
        })
        .collect()
}

pub(crate) fn row_of<'a>(rows: &'a [Row], mode: &str) -> Option<&'a Row> {
    rows.iter().find(|r| r.name == mode.to_uppercase())
}

pub fn family_word(word: &str, s: &Settings) -> String {
    s.words("capacity.provider_families")
        .iter()
        .filter_map(|w| w.split_once('=').map(|(p, f)| (p.trim(), f.trim())))
        .rfind(|(p, f)| *p == word && !p.is_empty() && !f.is_empty())
        .map_or_else(|| word.to_owned(), |(_, f)| f.to_owned())
}

pub fn hard_reserve(family: &str, s: &Settings) -> Option<f64> {
    family_pct("capacity.hard_reserve", family, s)
}

pub fn land_margin(family: &str, s: &Settings) -> Option<f64> {
    let want = family_word(family, s);
    LAND_MARGIN_PCT.iter().find_map(|w| {
        let (head, v) = w.split_once('=')?;
        (family_word(head.trim(), s) == want).then(|| v.trim().parse::<f64>().ok()).flatten().filter(|p| (0.0..=100.0).contains(p))
    })
}

/// The first `family=PCT` word of `key` naming `family` (through `capacity.provider_families`) whose percent reads in 0..=100.
pub(super) fn family_pct(key: &str, family: &str, s: &Settings) -> Option<f64> {
    let want = family_word(family, s);
    s.words(key).iter().find_map(|w| {
        let (head, v) = w.split_once('=')?;
        (family_word(head.trim(), s) == want).then(|| v.trim().parse::<f64>().ok()).flatten().filter(|p| (0.0..=100.0).contains(p))
    })
}
