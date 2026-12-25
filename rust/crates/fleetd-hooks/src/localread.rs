//! The readers' side of `inject.local_readers_only` (fleetd_infra::localread): a seat it names is read by a local model or by
//! none. What cannot be told, a seat, its family or where a route ends, counts against the send.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fleetd_infra::localread::{names, route_seat, shown_local, KEY, SERVED_KEY};
use serde_json::{Map, Value};

use crate::aftlog::AftlogJudge;

/// The rule as one Stop reads it.
#[derive(Clone, Debug, Default)]
pub struct LocalRead {
    kept: Vec<String>,
    served: Vec<String>,
    /// The seat records' folder.
    seats: PathBuf,
}

impl LocalRead {
    pub fn read(settings: &BTreeMap<String, Value>, front_root: &Path) -> Self {
        let words = |key: &str| -> Vec<String> {
            settings.get(key).or_else(|| crate::facts::catalog_default(key)).and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
        };
        Self { kept: words(KEY), served: words(SERVED_KEY), seats: front_root.join("seats") }
    }

    /// Whether any seat or family is named.
    pub fn on(&self) -> bool { !self.kept.is_empty() }

    fn record(&self, seat: &str) -> Option<Map<String, Value>> {
        if !fleetd_seats::record::valid_name(seat) { return None; }
        serde_json::from_slice(&fleetd_infra::fs::read_regular(&self.seats.join(format!("{seat}.json"))).ok()?).ok()
    }

    /// Whether `seat`'s words go to a local reader only. A seat nobody can name is, and so is one with no record while the
    /// list holds a word that is no seat's name: it may be that family's.
    pub fn keeps(&self, seat: Option<&str>) -> bool {
        if self.kept.is_empty() { return false; }
        let Some(seat) = seat.filter(|s| !s.is_empty()) else { return true };
        if names(&self.kept, seat) { return true; }
        match self.record(seat) {
            Some(record) => record.get("family").and_then(Value::as_str).is_some_and(|f| names(&self.kept, f)),
            None => self.kept.iter().any(|w| self.record(w).is_none()),
        }
    }

    pub fn shown_local(&self, route: &str) -> bool {
        shown_local(route, &self.served, route_seat(route).and_then(|s| self.record(s)).as_ref())
    }

    /// `judge` for `seat`'s words: a route not shown local is answered with why it was skipped, and never asked.
    pub fn judge(self, seat: Option<&str>, judge: AftlogJudge) -> AftlogJudge {
        if !self.keeps(seat) { return judge; }
        Arc::new(move |route: &str, prompt: &str| {
            if self.shown_local(route) { judge(route, prompt) } else { Err(format!("skipped, not shown to be a local model ({KEY})")) }
        })
    }

    fn session_seats(&self, rows: &[(Option<String>, Option<String>, String)]) -> HashMap<String, String> {
        let mut of: HashMap<String, String> = HashMap::new();
        for entry in std::fs::read_dir(&self.seats).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(seat) = name.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
            let Some(record) = self.record(seat) else { continue };
            for session in ["session", "session_prev"].iter().filter_map(|k| record.get(*k).and_then(Value::as_str)) {
                of.insert(session.to_owned(), seat.to_owned());
            }
        }
        for (seat, session, _) in rows {
            if let (Some(seat), Some(session)) = (seat, session) { of.entry(session.clone()).or_insert_with(|| seat.clone()); }
        }
        of
    }

    /// The texts of `rows` (the seat, the session and the words of each message of the owner's) typed into a kept seat. A row
    /// that names no seat is its session's, as the seat records or another row of that session name it.
    pub fn kept_texts(&self, rows: &[(Option<String>, Option<String>, String)]) -> BTreeSet<String> {
        let of = self.session_seats(rows);
        let mut known: HashMap<Option<&String>, bool> = HashMap::new();
        rows.iter().filter(|(seat, session, _)| {
            let seat = seat.as_ref().or_else(|| session.as_ref().and_then(|s| of.get(s)));
            *known.entry(seat).or_insert_with(|| self.keeps(seat.map(String::as_str)))
        }).map(|(_, _, words)| words.clone()).collect()
    }

    /// The texts of `rows` typed into a seat or family named in `list`. Unlike [`Self::kept_texts`], a row whose seat cannot
    /// be determined is not matched (returns false), so an opt-in skip list never drops unrelated messages.
    pub fn matches_listed(&self, list: &[String], rows: &[(Option<String>, Option<String>, String)]) -> BTreeSet<String> {
        if list.is_empty() { return BTreeSet::new(); }
        let of = self.session_seats(rows);
        let mut known: HashMap<Option<&String>, bool> = HashMap::new();
        rows.iter().filter(|(seat, session, _)| {
            let seat = seat.as_ref().or_else(|| session.as_ref().and_then(|s| of.get(s)));
            *known.entry(seat).or_insert_with(|| {
                let Some(s) = seat.map(String::as_str).filter(|s| !s.is_empty()) else { return false };
                if names(list, s) { return true; }
                self.record(s).and_then(|r| r.get("family").and_then(Value::as_str).map(|f| names(list, f))).unwrap_or(false)
            })
        }).map(|(_, _, words)| words.clone()).collect()
    }
}
