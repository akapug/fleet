//! Does this row reach this seat, in this room? gen3 `fleetd/chatread/deliverable.py`: the beacon-scope law.
//!
//! The one answer every delivery surface asks (`delivery::reaching`, the hook's event, the stop's pending view, a meld read's
//! shown-again pass), so none can call a row owed that another calls delivered. The tiers run in gen3's order; the comments on
//! each arm name the measured incident it encodes.

use crate::address::broadcast;
use crate::names::names_match;
use crate::needs_act::{self, owner_rail, RING};
use crate::render::{py_str, truthy, Row};
use crate::settings::Settings;
use crate::store::{dm_room, is_machine, slug};

/// A pair's standing room is a conversation: every row one of the pair posts there is addressed to the other (11-08).
pub const PAIR_ROOM: &str = "chat.pair_room_addressed";
/// A meld's "still working" turn: the `[HOLD]` marker `say --marker HOLD` appends, or the `HOLDING:` line it says.
fn holding(body: &str) -> bool {
    let trimmed = body.trim_end();
    trimmed.ends_with("[HOLD]") || trimmed.starts_with("HOLDING:")
}

/// `_ROOM_ADDRESS` (`(?:@[A-Za-z0-9._/-]+\s+)*\[STANDING\]\s*`): the address `meld say` writes ahead of a standing row, the
/// room's, not the poster's. `[STANDING]`, the room's own name, stands where a second `[STANDING]` could not.
fn room_address(text: &str) -> usize {
    let t: Vec<char> = text.chars().collect();
    let take_mention = |i: usize| -> Option<usize> {
        if t.get(i) != Some(&'@') {
            return None;
        }
        let mut j = i + 1;
        while j < t.len() && (t[j].is_ascii_alphanumeric() || matches!(t[j], '.' | '_' | '/' | '-'))
        {
            j += 1;
        }
        if j == i + 1 {
            return None;
        }
        let mut k = j;
        while k < t.len() && crate::address::py_space(t[k]) {
            k += 1;
        }
        (k > j).then_some(k)
    };
    let mut i = 0;
    if let Some(next) = take_mention(i) {
        i = next;
        while let Some(next) = take_mention(i) {
            i = next;
        }
    }
    let rest: String = t[i..].iter().collect();
    let Some(tail) = rest.strip_prefix("[STANDING]") else {
        return 0;
    };
    let lead: String = tail
        .chars()
        .take_while(|c| crate::address::py_space(*c))
        .collect();
    i + "[STANDING]".len() + lead.len()
}

/// The seat's name plus its live rename aliases (`seats_address.seat_names`).
pub fn seat_names(seat: &str, scope: &Scope) -> Vec<String> {
    let mut out = vec![seat.to_string()];
    out.extend(scope.aliases.iter().filter(|a| !a.is_empty()).cloned());
    out
}

/// `seats_address.seat_scope`: the seat's beacon tuning and roster admission, one roster read.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub home: Option<String>,
    pub mute: Vec<String>,
    pub tracked: bool,
    pub aliases: Vec<String>,
    /// The Orca door's foreign-pane narrowing: this room replaces the roster's home, and `main` is no @all room here.
    pub project_only: bool,
}

/// `meldstanding.is_standing_room`: is `room` a pair's standing room?
pub fn is_standing_room(room: &str) -> bool {
    let Some(rest) = room.strip_prefix("meld-0-standing-") else {
        return false;
    };
    (1..=44).contains(&rest.chars().count())
        && rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `meldstanding.room_for(a, b)`: the standing room of the pair `{a, b}`, in either order.
pub fn room_for(a: &str, b: &str) -> String {
    let mut raw = [a.to_string(), b.to_string()];
    raw.sort_by_key(|s| (s.to_lowercase(), s.clone()));
    let parts: Vec<String> = raw
        .iter()
        .map(|s| {
            let cleaned: String = s
                .to_lowercase()
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let trimmed = cleaned.trim_matches('-').to_string();
            if trimmed.is_empty() {
                "seat".into()
            } else {
                trimmed
            }
        })
        .collect();
    let name = std::format!("meld-0-standing-{}", parts.join("-"));
    let clean = parts
        .iter()
        .zip(raw.iter())
        .all(|(p, r)| p == &r.to_lowercase());
    if !clean || name.chars().count() > 60 {
        let joined = raw.join("\n");
        let digest = crate::store::blake2b_hex(joined.as_bytes(), 4);
        let head: String = parts[0].chars().take(14).collect();
        let tail: String = parts[1].chars().take(14).collect();
        return std::format!(
            "meld-0-standing-{}-{}-{digest}",
            head.trim_matches('-'),
            tail.trim_matches('-')
        );
    }
    name
}

/// `pair_row`: is `room` this seat's standing room with the row's poster, so the row is addressed to the seat @ or not?
pub fn pair_row(settings: &Settings, m: &Row, room: &str, names: &[String]) -> bool {
    let frm = py_str(m.get("from").unwrap_or(&serde_json::Value::Null));
    if frm.is_empty()
        || !is_standing_room(room)
        || names_match(&frm, names.iter())
        || !settings.flag(PAIR_ROOM)
    {
        return false;
    }
    names
        .iter()
        .any(|n| !n.is_empty() && room == room_for(n, &frm))
}

/// `hold_row`: a meld HOLD turn and nothing more urgent.
pub fn hold_row(settings: &Settings, m: &Row, names: &[String]) -> bool {
    if !needs_act::known_names(names) {
        return false;
    }
    let frm = py_str(m.get("from").unwrap_or(&serde_json::Value::Null));
    if frm.trim().is_empty() {
        return false;
    }
    let Some(text) = m.get("text").and_then(|v| v.as_str()) else {
        return false;
    };
    let body = &text[room_address(text)..];
    if let Some(sealed) = needs_act::sealed_form(settings, m, names) {
        return m.get("meld_marker").and_then(|v| v.as_str()) == Some("HOLD")
            && !owner_rail(m, settings)
            && sealed != RING;
    }
    if m.get("meld_marker").and_then(|v| v.as_str()) != Some("HOLD") && !holding(body) {
        return false;
    }
    if owner_rail(m, settings)
        || crate::address::declared_act(body)
        || needs_act::mentions_any(body, names)
    {
        return false;
    }
    if body.contains('?') {
        return false; // a typed question is an ask, whatever marker the row carries (the 11-08 guard)
    }
    !needs_act::urgent_over_fyi(settings, m)
}

/// `pair_fyi`: does a pair row tell this seat something and ask nothing, so its beacon hears it in the room's batch?
pub fn pair_fyi(settings: &Settings, m: &Row, names: &[String]) -> bool {
    if !needs_act::known_names(names) {
        return false;
    }
    let frm = py_str(m.get("from").unwrap_or(&serde_json::Value::Null));
    if frm.trim().is_empty() {
        return false;
    }
    if let Some(caps) = m.get("addressees").filter(|v| !v.is_null()) {
        let ok = caps.as_array().is_some_and(|list| {
            list.iter().all(|a| {
                a.as_object().is_some_and(|a| {
                    !truthy(a.get("error"))
                        && a.get("membership").and_then(|v| v.as_str()) == Some("JOINED")
                        && a.get("canonical")
                            .and_then(|v| v.as_str())
                            .is_some_and(|c| !c.trim().is_empty())
                })
            })
        });
        if !ok {
            return false;
        }
    }
    if owner_rail(m, settings) || truthy(m.get("dm")) || truthy(m.get("react")) {
        return false;
    }
    if let Some(sealed) = needs_act::sealed_form(settings, m, names) {
        return sealed != RING;
    }
    if crate::address::declared_act(m.get("text").and_then(|v| v.as_str()).unwrap_or_default())
        || m.get("rfrom")
            .is_some_and(|v| names_match(&py_str(v), names.iter()))
    {
        return false;
    }
    let Some(text) = m
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|t| !t.trim().is_empty())
    else {
        return false;
    };
    let body = &text[room_address(text)..];
    if m.get("meld_marker").and_then(|v| v.as_str()) == Some("YIELD")
        || body.trim_end().ends_with("[YIELD]")
        || needs_act::mentions_any(body, names)
    {
        return false;
    }
    if !needs_act::needs_act(settings, m, names) {
        return true;
    }
    if needs_act::own_fyi_declaration(m) {
        return false; // an urgent/unknown typed FYI cannot borrow the HOLD exception
    }
    if needs_act::urgent(settings, m) || needs_act::asks(settings, body) {
        return false;
    }
    holding(body) || needs_act::report_lead(settings, body).is_some()
}

/// `deliverable`: does this row reach `seat` at a tool boundary, given the ROOM it sits in?
///
/// `ambient` is the boundary/pending default (true); the idle beacon passes false, which drops the whole home-room tier.
/// `beacon` is the idle beacon's own pass, which consults the wake mute and the addressee stamp.
pub fn deliverable(
    settings: &Settings,
    m: &Row,
    seat: &str,
    room: &str,
    scope: &Scope,
    ambient: bool,
    beacon: bool,
) -> bool {
    if truthy(m.get("restored")) {
        // A journal-restored row is HISTORY, never a wake: it would mint a fresh obligation, pierce mute as a mention and wake an
        // armed beacon (measured twice 2026-08-03).
        return false;
    }
    if truthy(m.get("ambient")) || truthy(m.get("ack")) {
        return false; // machine state the sender pulls, never a wake
    }
    if truthy(m.get("rapid")) {
        return false; // a rapid meld's line: its parties read it through their wait
    }
    if room.starts_with("meld-blind-") {
        return false; // a converge meld's blind room is never delivered
    }
    let frm = py_str(m.get("from").unwrap_or(&serde_json::Value::Null));
    let names = seat_names(seat, scope);
    if truthy(m.get("react")) {
        // A reaction is a direct address of the TARGET row's author; the toggle-off tombstone wakes nobody.
        return !truthy(m.get("un"))
            && !names_match(&frm, names.iter())
            && m.get("tfrom")
                .is_some_and(|v| names_match(&py_str(v), names.iter()));
    }
    let Some(text) = m.get("text").filter(|v| truthy(Some(v))) else {
        return false;
    };
    let text = text.as_str().unwrap_or_default();
    if parent_addressed(m, &names) {
        return true; // independent parent echo, even parent -> child
    }
    if names_match(&frm, names.iter()) {
        return false; // own-post suppression casefolds like every seat-identity match here
    }
    if let Some(dm) = m.get("dm").filter(|v| truthy(Some(v))) {
        // Private routing precedes BOTH outcomes of the sealed form: RING may not widen a DM, LEAVE may not drop carried
        // rename history in the recipient's own lane.
        let exact = names_match(&py_str(dm), names.iter());
        return exact || (!seat.is_empty() && room == dm_room(seat));
    }
    match needs_act::sealed_form(settings, m, &names) {
        Some(needs_act::LEAVE) => return false,
        Some(needs_act::RING) => return true,
        _ => {}
    }
    if needs_act::mentions_any(text, &names) {
        return true;
    }
    let rfrom = py_str(m.get("rfrom").unwrap_or(&serde_json::Value::Null));
    if !rfrom.is_empty() && names_match(&rfrom, names.iter()) {
        // A REPLY to this seat's row is a direct address of its author (owner 2026-07-22: "I'm tired of typing agent names").
        return true;
    }
    if beacon && scope.mute.iter().any(|m| m == &slug(room)) {
        return false;
    }
    if pair_row(settings, m, room, &names) {
        return true; // the pair's room: addressed to the other of the pair
    }
    let home = scope.home.as_deref();
    if ambient
        && home.is_some_and(|h| room == h)
        && !is_machine(&frm)
        && !(beacon && needs_act::addressed_elsewhere(settings, m, &names))
    {
        // The home-room full-surface tier is AMBIENT-scope only; the idle beacon drops it (owner 2026-07-29: "i dont think they
        // shold wake on every post in #fleet chat"). A SUBSYSTEM's plain row is pulled, never pushed.
        return true;
    }
    if home != Some(room)
        && broadcast(
            text,
            settings.flag("wake.broadcast_lead_only"),
            owner_rail(m, settings),
        )
    {
        if scope.project_only {
            // A project_only seat still gets an @all that needs its ACT while wake.broadcast_act_crosses_projects holds.
            let act =
                !needs_act::own_fyi_declaration(m) && needs_act::needs_act(settings, m, &names);
            if !(settings.flag("wake.broadcast_act_crosses_projects") && act) {
                return false;
            }
        }
        if room != "main" && !settings.flag("wake.broadcast_any_room") {
            return false;
        }
    }
    // @all broadcasts still wake in {home, main} and, while wake.broadcast_any_room holds, in every room. Owner-rail posts do
    // NOT auto-wake (owner steer 2026-07-21).
    broadcast(
        text,
        settings.flag("wake.broadcast_lead_only"),
        owner_rail(m, settings),
    )
}

/// `address.addressed(row, address)`: exact child mentions only, including parent-to-child posts.
pub fn addressed(row: &Row, address: &str) -> bool {
    let text = row.get("text").and_then(|v| v.as_str()).unwrap_or("");
    !["dm", "react", "ack", "ambient", "restored"]
        .iter()
        .any(|k| truthy(row.get(*k)))
        && crate::address::mentions(&crate::address::strip_code_spans(text), address)
}

/// `address.seat_scope`: the seat's beacon tuning and roster admission from one roster read at `now` (epoch secs). The
/// rapid wait calls this with the pass's clock; [`crate::delivery::seat_scope`] is the same read for callers with no clock.
pub fn seat_scope(store: &crate::store::ChatStore, seat: &str, now: i64) -> Scope {
    if seat.is_empty() {
        return Scope::default();
    }
    let rows = crate::roster::load_roster_shared(store);
    let row = crate::roster::seat_row(seat, &rows).cloned().unwrap_or_default();
    let home = row
        .get("home_room")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mute: Vec<String> = row
        .get("mute")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(crate::store::slug)
                .collect()
        })
        .unwrap_or_default();
    let tracked = ["joined", "session", "sessions"]
        .iter()
        .any(|k| row.get(*k).is_some_and(|v| truthy(Some(v))));
    Scope {
        home,
        mute,
        tracked,
        aliases: crate::roster::alias_names(seat, &rows, now),
        project_only: false,
    }
}

/// `address.parent_addressed`: a public child address is independently owed to its canonical parent.
pub fn parent_addressed(m: &Row, names: &[String]) -> bool {
    let Some(text) = m.get("text").and_then(|v| v.as_str()) else {
        return false;
    };
    if truthy(m.get("dm"))
        || truthy(m.get("react"))
        || truthy(m.get("ack"))
        || truthy(m.get("ambient"))
        || truthy(m.get("restored"))
    {
        return false;
    }
    let clean = crate::address::strip_code_spans(text);
    crate::address::addressee_tokens(&clean)
        .iter()
        .any(|token| {
            let address = token.trim_end_matches('.');
            match crate::address::split(address) {
                Some((parent, _)) => names
                    .iter()
                    .any(|n| n.to_lowercase() == parent.to_lowercase()),
                None => false,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::seat_key;
    use serde_json::json;
    use std::path::Path;

    fn settings() -> Settings {
        Settings::new(Path::new("/nonexistent-store-for-tests"))
    }

    fn row(v: serde_json::Value) -> Row {
        v.as_object().cloned().unwrap()
    }

    fn scope(home: &str) -> Scope {
        Scope {
            home: Some(home.into()),
            ..Scope::default()
        }
    }

    #[test]
    fn an_at_mention_reaches_any_room_before_mute() {
        let s = settings();
        let mut sc = scope("fleet");
        sc.mute = vec!["noisy".into()];
        let m = row(json!({"from": "seat-a", "text": "@seat-b look"}));
        assert!(
            deliverable(&s, &m, "seat-b", "noisy", &sc, false, true),
            "a direct address is never noise"
        );
    }

    #[test]
    fn a_foreign_room_plain_row_never_reaches_but_its_broadcast_does() {
        let s = settings();
        let sc = scope("fleet");
        let plain = row(json!({"from": "seat-a", "text": "status is green"}));
        assert!(!deliverable(
            &s,
            &plain,
            "seat-b",
            "other-room",
            &sc,
            true,
            false
        ));
        let all = row(json!({"from": "seat-a", "text": "@all heads up"}));
        assert!(deliverable(
            &s,
            &all,
            "seat-b",
            "other-room",
            &sc,
            false,
            true
        ));
    }

    #[test]
    fn the_home_room_tier_is_ambient_only() {
        let s = settings();
        let sc = scope("fleet");
        let m = row(json!({"from": "seat-a", "text": "status is green"}));
        assert!(
            deliverable(&s, &m, "seat-b", "fleet", &sc, true, false),
            "a busy seat reads its team channel"
        );
        assert!(
            !deliverable(&s, &m, "seat-b", "fleet", &sc, false, true),
            "the idle beacon does not"
        );
    }

    #[test]
    fn a_dm_reaches_its_exact_recipient_or_its_own_lane() {
        let s = settings();
        let sc = scope("fleet");
        let to_b = row(json!({"from": "seat-a", "text": "hi", "dm": "seat-b"}));
        assert!(deliverable(&s, &to_b, "seat-b", "other", &sc, false, false));
        assert!(!deliverable(
            &s, &to_b, "seat-c", "other", &sc, false, false
        ));
        // Only a `{dm}` row reaches its own lane: a plain row there is foreign-room chatter (gen3 run 2026-12-03:
        // `deliverable({"from":"seat-a","text":"hi"}, "seat-b", dm_room("seat-b"))` is False; the dm-tagged one is True).
        let plain = row(json!({"from": "seat-a", "text": "hi"}));
        let lane = dm_room("seat-b");
        assert!(!deliverable(&s, &plain, "seat-b", &lane, &sc, false, false));
        let tagged = row(json!({"from": "seat-a", "text": "hi", "dm": "seat-a"}));
        assert!(
            deliverable(&s, &tagged, "seat-b", &lane, &sc, false, false),
            "the lane is routing truth for a dm row"
        );
    }

    #[test]
    fn the_pair_room_name_is_the_pairs_in_either_order() {
        assert_eq!(room_for("seat-b", "seat-a"), room_for("seat-a", "seat-b"));
        assert!(is_standing_room(&room_for("seat-a", "seat-b")));
        let s = settings();
        let room = room_for("seat-a", "seat-b");
        let m = row(json!({"from": "seat-a", "text": "plain note"}));
        assert!(
            deliverable(&s, &m, "seat-b", &room, &scope("fleet"), false, true),
            "the pair's room is a conversation"
        );
    }

    #[test]
    fn a_child_address_is_owed_to_its_parent() {
        assert!(parent_addressed(
            &row(json!({"from": "seat-a", "text": "@seat-b/child go"})),
            &["seat-b".into()]
        ));
        assert!(!parent_addressed(
            &row(json!({"from": "seat-a", "text": "@seat-b/child go", "dm": "seat-b"})),
            &["seat-b".into()]
        ));
        let _ = seat_key("seat-b");
    }
}
