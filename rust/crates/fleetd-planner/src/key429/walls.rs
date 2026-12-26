//! A 429 is not only a rate. A direct seat's final error can be the vendor's QUOTA WALL with a dated reset, and no
//! proxy canary watches a seat that calls its vendor directly, so its line read clear and it stayed dispatchable.
//! The ending the key429 pass already reads (`Rows.endings`) is typed here and a QUOTA-WALL with a dated reset is
//! STATED on the usage-stated ledger (crate::stated), so the seat's line refuses and its family's room reads it
//! until the reset. A wall whose instant cannot be proven is said, not stated.

use super::SeatEnding;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(crate) const QUOTA_WALL: &str = "QUOTA-WALL";
pub(crate) const RATE_LIMITED: &str = "RATE-LIMITED";
pub(crate) const UNKNOWN: &str = "UNKNOWN";
pub(crate) const VENDOR_ZONE_KEY: &str = "seats.vendor_reset_zone";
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

fn rate_words(low: &str) -> bool {
    ["rate limit", "per minute", "too many requests"].iter().any(|w| low.contains(w))
}

fn auth_words(low: &str) -> bool {
    has_word(low, "invalid") || has_word(low, "expired") || low.contains("unauthorized") || low.contains("unauthorised") || low.contains("revoked")
}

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

pub(crate) use fleetd_seats::health::{stated_reset_in as stated_reset, StatedReset as Reset};
use fleetd_seats::health::{reset_of_text, Reset as SeatsReset};
pub(crate) use fleetd_seats::pytext::epoch_ts;

pub(crate) fn refusal_wall(code: Option<i64>, text: &str, zone: Option<&str>, at: f64, now: f64, zoneinfo: &Path) -> (&'static str, Option<Reset>) {
    let state = code.map_or(UNKNOWN, |c| classify(c, text));
    (state, (state == QUOTA_WALL).then(|| {
        let mut reset = stated_reset(text, zone, now, zoneinfo);
        if reset.zone.is_none() {
            if let SeatsReset::Dated(end) = reset_of_text(text, at, zone) {
                if end > now { reset = Reset { at: Some(end), zone: None, why: format!("its refusal dates the wall's end {}", epoch_ts(end)) }; }
            }
        }
        reset
    }))
}

pub(crate) fn wall_window(text: &str, at: f64, reset_at: f64) -> &'static str {
    fleetd_seats::health::named_window(text).unwrap_or_else(|| {
        let left = reset_at - at;
        if left <= 5.0 * 3600.0 { "5h" } else if left <= 86_400.0 { "daily" } else if left <= 7.0 * 86_400.0 { "weekly" } else { "monthly" }
    })
}

pub(crate) fn wall_account(provider: Option<&str>, cred: Option<&str>, seat: &str) -> String {
    match (provider, cred) {
        (Some(p), Some(c)) if !c.is_empty() && DIGEST_LABELLED.contains(&p) => format!("{p}#{c}"),
        _ => seat.to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Said {
    pub seat: String,
    pub state: Option<String>,
    pub at: f64,
    pub resets_at: Option<f64>,
    pub stated: bool,
    pub why: Option<String>,
}

pub(crate) fn state_walls(endings: &[SeatEnding], settings: &Settings, root: &Path, now: f64) -> Vec<Said> {
    let zones = settings.words(VENDOR_ZONE_KEY);
    let zoneinfo = std::path::PathBuf::from(
        settings
            .spec()
            .text(&fleetd_infra::settings_spec::planner::CLOCK_ZONEINFO_DIR),
    );
    let mut out = Vec::new();
    for e in endings {
        let zone = e.provider.as_deref().and_then(|p| fleetd_seats::health::vendor_zone(p, &zones));
        let mut said = Said { seat: e.seat.clone(), state: None, at: e.at, resets_at: None, stated: false, why: None };
        let text = e.text.clone().unwrap_or_default();
        let (state, reset) = refusal_wall(e.status, &text, zone.as_deref(), e.at, now, &zoneinfo);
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
