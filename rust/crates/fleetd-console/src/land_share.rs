//! A seat's land share: of the tickets the land door decided for it over a window, how many landed.
//!
//! The rows are the land door's ledger as [`crate::estate_readers::read_land_runs`] reads it, the reader Landed uses;
//! nothing here parses the file a second time. A ticket counts once per `(seat, lane, tip)`: landed when the door
//! answered `pushed` or `already`, not landed when it answered `red`, `conflict` or `refused`. Every other answer
//! (`withdrawn`, `superseded`, the door's own `error`, `expired`, `moved`, ...) decides nothing about the tip and
//! is not counted, and a second decided ticket for a tip already counted is a re-submission, counted apart.
//!
//! Three settings steer it (shipped_fleet.json): [`WINDOW_KEY`], [`READ_FIRST_BELOW_KEY`] and [`MIN_DECIDED_KEY`].
//! The card shows the share; `fleet seat land-rate <seat>` prints the one line scripts/land shows at `--queue`.

use crate::backing::BackingStore;
use crate::estate_readers::{read_land_runs, EstateSettings, LandRun};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Seconds of door answers a seat's share is read over (default 43200, 12 h).
pub const WINDOW_KEY: &str = "land.seat_rate.window_s";
/// The share under which the queue-time line asks a seat for another family's read first (default 0.5).
pub const READ_FIRST_BELOW_KEY: &str = "land.seat_rate.read_first_below";
/// The fewest decided tickets in the window before a share asks anything (default 3).
pub const MIN_DECIDED_KEY: &str = "land.seat_rate.min_decided";

/// One seat's decided tickets over the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandShare {
    pub landed: u64,
    pub not_landed: u64,
    /// Decided tickets for a `(seat, lane, tip)` already counted: the same tip queued again.
    pub resubmitted: u64,
}

impl LandShare {
    pub fn decided(&self) -> u64 {
        self.landed + self.not_landed
    }

    /// landed / decided, None before any ticket was decided.
    pub fn share(&self) -> Option<f64> {
        (self.decided() > 0).then(|| self.landed as f64 / self.decided() as f64)
    }
}

/// The three settings, as this estate holds them.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub window_s: u64,
    pub read_first_below: f64,
    pub min_decided: u64,
}

impl Policy {
    /// The shipped defaults: the values shipped_fleet.json carries for the three keys.
    pub const SHIPPED: Policy = Policy { window_s: 43_200, read_first_below: 0.5, min_decided: 3 };

    fn read(settings: &EstateSettings) -> Policy {
        let d = Policy::SHIPPED;
        Policy {
            window_s: settings.get(WINDOW_KEY).and_then(Value::as_u64).filter(|s| *s > 0).unwrap_or(d.window_s),
            read_first_below: settings.get(READ_FIRST_BELOW_KEY).and_then(Value::as_f64)
                .filter(|f| (0.0..=1.0).contains(f)).unwrap_or(d.read_first_below),
            min_decided: settings.get(MIN_DECIDED_KEY).and_then(Value::as_u64).unwrap_or(d.min_decided),
        }
    }

    /// The window as the card names it: `12h`, `90m`, `45s`.
    pub fn window_label(&self) -> String {
        match self.window_s {
            s if s % 3600 == 0 => format!("{}h", s / 3600),
            s if s % 60 == 0 => format!("{}m", s / 60),
            s => format!("{s}s"),
        }
    }
}

enum Verdict {
    Landed,
    NotLanded,
}

fn verdict(outcome: &str) -> Option<Verdict> {
    match outcome {
        "pushed" | "already" => Some(Verdict::Landed),
        "red" | "conflict" | "refused" => Some(Verdict::NotLanded),
        _ => None,
    }
}

/// Every seat's share over `(now - window_s, now]`, from the ledger's rows. A row with no seat names nobody and is
/// skipped; a row with no tip is keyed by its ticket, so it is never merged with another.
pub(crate) fn fold(rows: &[LandRun], now: i64, window_s: u64) -> BTreeMap<String, LandShare> {
    let since = now.saturating_sub(i64::try_from(window_s).unwrap_or(i64::MAX));
    let mut timed: Vec<(i64, &LandRun)> = rows.iter()
        .filter(|r| !r.seat.trim().is_empty())
        .filter_map(|r| r.at().filter(|at| (since + 1..=now).contains(at)).map(|at| (at, r)))
        .collect();
    // The first decided ticket for a tip is the one that counts; settle time orders them, file order breaks ties.
    timed.sort_by_key(|(at, _)| *at);
    let mut seen = BTreeSet::new();
    let mut shares: BTreeMap<String, LandShare> = BTreeMap::new();
    for (_, row) in timed {
        let Some(verdict) = verdict(&row.outcome) else { continue };
        let seat = row.seat.trim();
        let tip = if row.tip.trim().is_empty() { row.ticket.trim() } else { row.tip.trim() };
        let share = shares.entry(seat.to_owned()).or_default();
        if !seen.insert((seat, row.lane.trim(), tip)) {
            share.resubmitted += 1;
            continue;
        }
        match verdict {
            Verdict::Landed => share.landed += 1,
            Verdict::NotLanded => share.not_landed += 1,
        }
    }
    shares
}

/// The card's words: `lands 12h: 3 of 8 (38%)`, or `lands 12h: none decided`.
pub fn card_text(share: Option<&LandShare>, policy: &Policy) -> String {
    let window = policy.window_label();
    match share.filter(|s| s.decided() > 0) {
        Some(s) => format!("lands {window}: {} of {} ({}%)", s.landed, s.decided(), percent(s.landed, s.decided())),
        None => format!("lands {window}: none decided"),
    }
}

fn percent(part: u64, whole: u64) -> u64 {
    (part * 200 + whole) / (2 * whole)
}

/// Whether the queue-time line asks for another family's read: enough decided tickets and a share under the bar.
pub fn asks_read(share: Option<&LandShare>, policy: &Policy) -> bool {
    share.is_some_and(|s| s.decided() >= policy.min_decided && s.share().is_some_and(|f| f < policy.read_first_below))
}

/// The one line `fleet seat land-rate <seat>` prints for scripts/land at `--queue`: informational at or above the bar
/// or with too few decided tickets, and under it the ask. A nudge with a measure, never a block.
pub fn queue_line(seat: &str, share: Option<&LandShare>, policy: &Policy) -> String {
    let card = card_text(share, policy);
    let decided = share.map_or(0, LandShare::decided);
    if asks_read(share, policy) {
        let bar = (policy.read_first_below * 100.0).round();
        format!("{seat} {card}, under {bar}%: have another model family read this tip before it lands (a nudge, not a block; {READ_FIRST_BELOW_KEY})")
    } else if decided > 0 && decided < policy.min_decided {
        format!("{seat} {card}; fewer than {} decided, no read asked", policy.min_decided)
    } else {
        format!("{seat} {card}")
    }
}

/// Every seat's share and the policy it was read under, from this estate's ledger. A ledger the settings name but
/// that is not there yet reads as no tickets; one that does not read is its reason.
pub fn read_shares(store: &BackingStore) -> Result<(Policy, BTreeMap<String, LandShare>), String> {
    let why = |report: crate::backing::SourceReport| report.why.unwrap_or_else(|| "land ledger unread".into());
    let settings = EstateSettings::read(store).map_err(why)?;
    let policy = Policy::read(&settings);
    let rows = read_land_runs(store, &settings).map_err(why)?.map(|runs| runs.rows).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let shares = fold(&rows, i64::try_from(now).unwrap_or(i64::MAX), policy.window_s);
    Ok((policy, shares))
}

/// The seat card's `lands` field: the card's words and the counts beside them.
pub fn card_field(share: Option<&LandShare>, policy: &Policy) -> Value {
    let s = share.cloned().unwrap_or_default();
    json!({
        "text": card_text(share, policy), "landed": s.landed, "decided": s.decided(), "resubmitted": s.resubmitted,
        "window_s": policy.window_s, "read_first": asks_read(share, policy),
    })
}

/// `fleet seat land-rate <seat>`'s document: `{"state":"ok", "seat", "line", counts...}`, or `{"state":"unknown",
/// "seat", "why", "line"}` when the ledger does not read.
pub fn seat_doc(store: &BackingStore, seat: &str) -> Value {
    match read_shares(store) {
        Ok((policy, shares)) => {
            let share = shares.get(seat);
            let mut doc = card_field(share, &policy);
            doc["state"] = json!("ok");
            doc["seat"] = json!(seat);
            doc["not_landed"] = json!(share.map_or(0, |s| s.not_landed));
            doc["share"] = json!(share.and_then(LandShare::share));
            doc["read_first_below"] = json!(policy.read_first_below);
            doc["min_decided"] = json!(policy.min_decided);
            doc["line"] = json!(queue_line(seat, share, &policy));
            doc
        }
        Err(why) => json!({"state": "unknown", "seat": seat, "why": why, "line": format!("{seat} land share UNKNOWN: {why}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn run(age: i64, seat: &str, lane: &str, tip: &str, ticket: &str, outcome: &str) -> LandRun {
        let ts = fleetd_infra::time::UtcTimestamp::from_unix_parts(NOW - age, 0).unwrap().format_utc_seconds();
        serde_json::from_value(json!({"ts": ts, "seat": seat, "lane": lane, "tip": tip, "ticket": ticket, "outcome": outcome})).unwrap()
    }

    /// The reader on a synthetic ledger: mixed outcomes, the same tip queued twice, a withdrawn ticket, a row past the
    /// window, a row with no seat and another seat's tickets. Only the first decided ticket per (seat, lane, tip) counts.
    #[test]
    fn a_seat_share_counts_each_decided_tip_once() {
        let rows = vec![
            run(40_000, "seat-a", "lane/one", "t1", "k1", "red"),
            // The same tip queued again after its red: a re-submission, not a second decision.
            run(39_000, "seat-a", "lane/one", "t1", "k2", "pushed"),
            run(30_000, "seat-a", "lane/two", "t2", "k3", "pushed"),
            run(20_000, "seat-a", "lane/three", "t3", "k4", "conflict"),
            // Withdrawn decides nothing, and does not use up its tip: the later decided ticket counts.
            run(15_000, "seat-a", "lane/four", "t4", "k5", "withdrawn"),
            run(14_000, "seat-a", "lane/four", "t4", "k6", "already"),
            run(10_000, "seat-a", "lane/five", "t5", "k7", "refused"),
            run(9_000, "seat-a", "lane/six", "t6", "k8", "superseded"),
            run(8_000, "seat-a", "lane/seven", "t7", "k9", "error"),
            // Past the 12 h window, and a row naming no seat.
            run(50_000, "seat-a", "lane/old", "t0", "k0", "red"),
            run(100, "", "lane/x", "tx", "kx", "red"),
            run(100, "seat-b", "lane/b", "tb", "kb", "pushed"),
        ];
        let shares = fold(&rows, NOW, 43_200);
        let a = &shares["seat-a"];
        assert_eq!((a.landed, a.not_landed, a.resubmitted), (2, 3, 1), "{a:?}");
        assert_eq!(a.decided(), 5);
        assert_eq!(shares["seat-b"], LandShare { landed: 1, not_landed: 0, resubmitted: 0 });
        assert_eq!(shares.len(), 2, "a row with no seat names nobody: {shares:?}");
    }

    #[test]
    fn the_card_says_lands_n_of_m_with_its_percent() {
        let p = Policy::SHIPPED;
        let share = LandShare { landed: 3, not_landed: 5, resubmitted: 2 };
        assert_eq!(card_text(Some(&share), &p), "lands 12h: 3 of 8 (38%)");
        assert_eq!(card_text(None, &p), "lands 12h: none decided");
        assert_eq!(card_text(Some(&LandShare::default()), &p), "lands 12h: none decided");
        let p90 = Policy { window_s: 5400, ..Policy::SHIPPED };
        assert_eq!(card_text(Some(&share), &p90), "lands 90m: 3 of 8 (38%)");
    }

    #[test]
    fn the_queue_line_asks_for_a_read_only_under_the_bar_with_enough_decided() {
        let p = Policy::SHIPPED;
        let under = LandShare { landed: 1, not_landed: 3, resubmitted: 0 };
        let line = queue_line("seat-a", Some(&under), &p);
        assert!(line.starts_with("seat-a lands 12h: 1 of 4 (25%), under 50%: have another model family read this tip"), "{line}");
        assert!(line.contains(READ_FIRST_BELOW_KEY), "{line}");
        // At the bar is not under it.
        let at = LandShare { landed: 2, not_landed: 2, resubmitted: 0 };
        assert_eq!(queue_line("seat-a", Some(&at), &p), "seat-a lands 12h: 2 of 4 (50%)");
        let over = LandShare { landed: 7, not_landed: 1, resubmitted: 0 };
        assert_eq!(queue_line("seat-a", Some(&over), &p), "seat-a lands 12h: 7 of 8 (88%)");
        // Too few decided tickets: informational, no ask, however low the share.
        let few = LandShare { landed: 0, not_landed: 2, resubmitted: 0 };
        assert_eq!(queue_line("seat-a", Some(&few), &p), "seat-a lands 12h: 0 of 2 (0%); fewer than 3 decided, no read asked");
        assert_eq!(queue_line("seat-a", None, &p), "seat-a lands 12h: none decided");
        assert!(!asks_read(Some(&few), &p) && asks_read(Some(&under), &p));
    }
}
