//! The quota wall a transcript seat sits at (gen3 fleetd/key429.py `state_walls`, with the one refusal typing it reads:
//! fleetd/proxywatchpass.py `classify`/`refusal_wall`; fleetd/seats/wallreset.py `stated_reset` is fleetd-seats's).
//!
//! A 429 is not only a rate. A direct seat's final error can be the vendor's QUOTA WALL with a dated reset (11-27 02:12Z,
//! zai-glm54 on its node: `429 [1310][Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-12-01 09:31:59]`), and no
//! proxy canary watches a seat that calls its vendor directly, so its line read clear and it stayed dispatchable. The
//! ending the key429 pass already reads (`Rows.endings`) is typed here and a QUOTA-WALL with a dated reset is STATED on the
//! usage-stated ledger (crate::stated), so the seat's line refuses and its family's room reads it until the reset. A wall
//! whose instant cannot be proven is said, not stated.
//!
//! gen5 has no other port of the refusal typing yet: `classify` is gen3's whole table for a refusal with no trusted local
//! origin (the only way a transcript ending reaches it); the canary's local-origin unwrapping stays with its own port.

use super::SeatEnding;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(crate) const QUOTA_WALL: &str = "QUOTA-WALL";
pub(crate) const RATE_LIMITED: &str = "RATE-LIMITED";
pub(crate) const UNKNOWN: &str = "UNKNOWN";
/// The setting naming each vendor's reset zone (gen3 wallreset `VENDOR_ZONE_KEY`).
pub(crate) const VENDOR_ZONE_KEY: &str = "seats.vendor_reset_zone";
/// The providers whose vendor meter labels an account by its key's digest (gen3 vendorread `PROVIDERS[p]["label"] ==
/// "digest"`: Z.ai alone).
pub(crate) const DIGEST_LABELLED: &[&str] = &["zai"];

fn has_word(low: &str, word: &str) -> bool {
    let b = low.as_bytes();
    let mut from = 0;
    while let Some(i) = low[from..].find(word).map(|i| i + from) {
        let j = i + word.len();
        let before = i == 0 || !is_word(b[i - 1]);
        let after = j >= b.len() || !is_word(b[j]);
        if before && after {
            return true;
        }
        from = i + 1;
    }
    false
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// gen3 `QUOTA_WORDS`: a spent quota in the vendor's words (`limit exhausted` is Z.ai's 1310).
fn quota_words(low: &str) -> bool {
    if ["usage limit", "insufficient balance", "insufficient credit", "out of credits"].iter().any(|w| low.contains(w)) {
        return true;
    }
    let b = low.as_bytes();
    let mut from = 0;
    while let Some(i) = low[from..].find("quota").map(|i| i + from) {
        if i == 0 || !b[i - 1].is_ascii_lowercase() {
            return true;
        }
        from = i + 1;
    }
    ["daily", "weekly", "monthly", "7-day", "5-hour"].iter().any(|w| low.contains(&format!("{w} limit")))
        || ["reached", "exceeded", "exhausted"].iter().any(|w| low.contains(&format!("limit {w}")))
}

/// gen3 `RATE_WORDS`.
fn rate_words(low: &str) -> bool {
    ["rate limit", "per minute", "too many requests"].iter().any(|w| low.contains(w))
}

/// gen3 `AUTH_WORDS`.
fn auth_words(low: &str) -> bool {
    has_word(low, "invalid") || has_word(low, "expired") || low.contains("unauthorized") || low.contains("unauthorised") || low.contains("revoked")
}

/// An HTTP refusal -> its upstream state (gen3 proxywatchpass `classify` with no trusted local origin).
pub(crate) fn classify(code: i64, text: &str) -> &'static str {
    let low = text.to_lowercase();
    if code >= 400 && (low.contains("model not found") || low.contains("model_not_found") || low.contains("not available for your account")) {
        return "MODEL-UNAVAILABLE";
    }
    let quota = quota_words(&low) && !rate_words(&low) && !auth_words(&low);
    if code == 402 || matches!(code, 403 | 429) && quota {
        return QUOTA_WALL;
    }
    if matches!(code, 401 | 403) {
        return "AUTH-401";
    }
    if code == 429 {
        return RATE_LIMITED;
    }
    if code >= 500 && (low.contains("auth_unavailable") || low.contains("no auth available")) {
        return "AUTH-UNAVAILABLE";
    }
    if code >= 500 && ["overload", "service_unavailable_error", "servers are currently unavailable"].iter().any(|w| low.contains(w)) {
        return "UPSTREAM-OVERLOADED";
    }
    if code >= 500 && ["timeout", "timed out", "deadline"].iter().any(|w| low.contains(w)) {
        return "TIMEOUT-500";
    }
    if (400..500).contains(&code) {
        return "UPSTREAM-4XX";
    }
    if code >= 500 {
        return "UPSTREAM-5XX";
    }
    UNKNOWN
}

/// A stated reset and its reader are seats' (gen3 fleetd/seats/wallreset.py `Reset`, `stated_reset`): the zoneinfo
/// directory is this crate's `clock.zoneinfo_dir`.
pub(crate) use fleetd_seats::health::{stated_reset_in as stated_reset, StatedReset as Reset};
pub(crate) use fleetd_seats::pytext::epoch_ts;

/// (state, reset) for one refusal a seat's harness was answered with: `classify`'s state and, for a QUOTA-WALL, the reset
/// its words state (gen3 proxywatchpass `refusal_wall`). A status that is no integer types UNKNOWN.
pub(crate) fn refusal_wall(code: Option<i64>, text: &str, zone: Option<&str>, now: f64, zoneinfo: &Path) -> (&'static str, Option<Reset>) {
    let state = code.map_or(UNKNOWN, |c| classify(c, text));
    (state, (state == QUOTA_WALL).then(|| stated_reset(text, zone, now, zoneinfo)))
}

/// The usage-stated window a wall is: the one window the vendor's words name, else (none, or two: Z.ai's
/// "Weekly/Monthly") the shortest window its time to reset fits (gen3 `wall_window`).
pub(crate) fn wall_window(text: &str, at: f64, reset_at: f64) -> &'static str {
    let low = text.to_lowercase();
    let mut named = std::collections::BTreeSet::new();
    for (word, window) in [("5-hour", "5h"), ("5 hours", "5h"), ("daily", "daily"), ("weekly", "weekly"), ("7 days", "weekly"), ("monthly", "monthly")] {
        if has_word(&low, word) {
            named.insert(window);
        }
    }
    if named.len() == 1 {
        return named.into_iter().next().expect("one");
    }
    let left = reset_at - at;
    if left <= 5.0 * 3600.0 { "5h" } else if left <= 86_400.0 { "daily" } else if left <= 7.0 * 86_400.0 { "weekly" } else { "monthly" }
}

/// The account a stated wall names: `<provider>#<cred>` when its vendor meter labels by key digest, so the stated room
/// and the meter's are one account; else the seat (gen3 `wall_account`).
pub(crate) fn wall_account(provider: Option<&str>, cred: Option<&str>, seat: &str) -> String {
    match (provider, cred) {
        (Some(p), Some(c)) if !c.is_empty() && DIGEST_LABELLED.contains(&p) => format!("{p}#{c}"),
        _ => seat.to_owned(),
    }
}

/// One ending as the pass said it (gen3 `state_walls`' rows, the memo's `walls`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Said {
    pub seat: String,
    pub state: Option<String>,
    pub at: f64,
    pub resets_at: Option<f64>,
    pub stated: bool,
    pub why: Option<String>,
}

/// One row per ending: a QUOTA-WALL with a dated reset is appended to the usage-stated ledger, read at the vendor's own
/// answer; anything else is said and not stated (gen3 `state_walls`). A wall already stated is `stated` (gen3 Unchanged).
pub(crate) fn state_walls(endings: &[SeatEnding], settings: &Settings, root: &Path, now: f64) -> Vec<Said> {
    let zones = settings.words(VENDOR_ZONE_KEY);
    let zoneinfo = std::path::PathBuf::from(settings.text("clock.zoneinfo_dir"));
    let mut out = Vec::new();
    for e in endings {
        let zone = e.provider.as_deref().and_then(|p| fleetd_seats::health::vendor_zone(p, &zones));
        let mut said = Said { seat: e.seat.clone(), state: None, at: e.at, resets_at: None, stated: false, why: None };
        let text = e.text.clone().unwrap_or_default();
        let (state, reset) = refusal_wall(e.status, &text, zone.as_deref(), now, &zoneinfo);
        said.state = Some(state.to_owned());
        let Some(reset) = reset else {
            said.why = Some("not a quota wall".into());
            out.push(said);
            continue;
        };
        said.why = Some(reset.why.clone());
        let Some(at) = reset.at else {
            out.push(said);
            continue;
        };
        said.resets_at = Some(at);
        let family = e.family.clone().or_else(|| e.provider.clone()).unwrap_or_default();
        let account = wall_account(e.provider.as_deref(), e.cred.as_deref(), &e.seat);
        let window = wall_window(&text, e.at, at);
        let short: String = text.chars().take(160).collect();
        let note = format!("{} transcript: HTTP {} {short}; {}", e.seat, e.status.map_or_else(|| "None".to_owned(), |s| s.to_string()), reset.why);
        match crate::stated::state(root, settings, window, 100.0, Some(at), &family, &account, std::slice::from_ref(&e.seat), "programmatic", "key429",
                                   e.at, Some(&note)) {
            Ok(_) => said.stated = true,
            Err(why) => said.why = Some(format!("{}; the stated wall did not write: {why}", reset.why)),
        }
        out.push(said);
    }
    out
}
