//! A pane's tail read again only when the pane wrote (12-07). A pane read is one host CLI call (Orca's `terminal read`:
//! 1.0 s measured on the hub, a whole AppImage start), and the seat-health Tick, the vendor wall watch and the trust-dialog
//! check of every seat state read (duty.rs facts_of_with_proc) asked one of every seat on every look: the Tick ran 82-92 s of each 60 s look on the bones clock, 78 seats naming an Orca pane of which 29
//! existed and 8 had written in the last minute. The host's pane list carries each pane's last output (Orca's
//! `lastOutputAt`), which is the pane's cursor: a pane whose last output has not moved since its tail was read shows
//! that same tail, so it is answered from what was read. One list serves every read for `seats.pane_list_max_age_s`.
//!
//! A pane the list does not hold, or holds dead, is answered without a call (its seat's pane does not read). A host that
//! names no last output, or a list that does not read, reads the pane as before. `fresh` reads the pane whatever its
//! cursor says: the seat-health pane sensor's one confirming look before it pages.
//!
//! A pane the list read and names no last output for is read as a look ([`PaneHost::tail_held`]): Orca answers it from the process's
//! screen cache when a screen younger than `seats.pane_tail_ttl_s` is held (12-08, the orca read storm). A pane that wrote
//! is read now, and that read is the one the cache then holds for the process's other looks.

use crate::host::{Pane, PaneHost};
use std::collections::BTreeMap;

/// Two list stamps within this many seconds are one last output (the list's ages are re-based on the reader's clock).
const SAME_OUTPUT_S: f64 = 0.05;

#[derive(Debug, Default)]
struct Kept {
    stamp: f64,
    lines: usize,
    text: String,
}

/// Each host's listed panes and when its list was read, and the tails read since, keyed by (host, handle). Kept per
/// host: one shared slot made every read of a seat on another host (2 tmux seats on a second host among ~110 Orca ones on 12-07)
/// relist and forget every Orca tail, so the next pass read each Orca pane again.
#[derive(Debug, Default)]
pub struct PaneTails {
    /// Per host: when its list was read (the caller's clock, for its age), the wall clock just after it returned (what its
    /// panes' ages are re-based on), and the panes.
    listed: BTreeMap<String, (f64, f64, Vec<Pane>)>,
    /// Per host: when its list last failed (the caller's clock) and why. A failed list answers for the same
    /// `max_age_s` a list that read does, so a refused host costs one call per window, not one per seat and read in the
    /// window (fleet-codex 9893896b, 12-14: batch 16's idle-assigned sweep saw 2 failed host lists where 1 was due).
    failed: BTreeMap<String, (f64, String)>,
    kept: BTreeMap<(String, String), Kept>,
    /// Host tail calls made, and tails answered from what was read (for the reader's own account).
    pub reads: u64,
    pub kept_answers: u64,
}

fn last_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.split('\n').collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

impl PaneTails {
    /// The host's panes, listed at most once every `max_age_s` (0 lists on every call). A list that failed answers its
    /// failure for the same window.
    pub fn list(&mut self, name: &str, host: &dyn PaneHost, now: f64, max_age_s: f64) -> Result<Vec<Pane>, String> {
        if let Some((at, _, panes)) = self.listed.get(name) {
            if now - at < max_age_s && now >= *at {
                return Ok(panes.clone());
            }
        }
        if let Some((at, why)) = self.failed.get(name) {
            if now - at < max_age_s && now >= *at {
                return Err(why.clone());
            }
        }
        let panes = match host.list(None) {
            Ok(panes) => {
                self.failed.remove(name);
                panes
            }
            Err(e) => {
                let why = e.to_string();
                self.listed.remove(name);
                self.failed.insert(name.to_owned(), (now, why.clone()));
                return Err(why);
            }
        };
        // A host states each pane's last output as an age read on its own clock as its list returns (Orca: after a ~1 s CLI
        // call), so the age is re-based on the wall clock read now, never on the caller's `now` from before the call: that
        // made a quiet pane's stamp move by each call's jitter, past SAME_OUTPUT_S, and its tail was read again.
        let base = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(now, |d| d.as_secs_f64());
        let handles: std::collections::BTreeSet<&str> = panes.iter().map(|p| p.handle.as_str()).collect();
        self.kept.retain(|(h, handle), _| h != name || handles.contains(handle.as_str()));
        self.listed.insert(name.to_owned(), (now, base, panes.clone()));
        Ok(panes)
    }

    /// `handle`'s last `lines` lines on host `name`: read from the host only when the pane wrote since its tail was read
    /// (or `fresh`, or the host names no last output).
    #[allow(clippy::too_many_arguments)]
    pub fn tail(&mut self, name: &str, host: &dyn PaneHost, handle: &str, lines: usize, now: f64, max_age_s: f64, fresh: bool) -> Result<String, String> {
        let row = match self.list(name, host, now, max_age_s) {
            Ok(panes) => match panes.into_iter().find(|p| p.handle == handle) {
                Some(p) if p.alive => Some(p),
                Some(_) => return Err(format!("its pane {handle} is not live on {name}")),
                None => return Err(format!("its pane {handle} is not open on {name}")),
            },
            // A list that does not read leaves the pane to its own read, as before this cache.
            Err(_) => None,
        };
        let listed_at = self.listed.get(name).map_or(now, |(_, base, _)| *base);
        let key = (name.to_owned(), handle.to_owned());
        let stamp = row.as_ref().and_then(|p| p.last_output_s).map(|age| listed_at - age);
        if let (Some(stamp), false) = (stamp, fresh) {
            if let Some(k) = self.kept.get(&key).filter(|k| (k.stamp - stamp).abs() < SAME_OUTPUT_S && k.lines >= lines) {
                self.kept_answers += 1;
                return Ok(last_lines(&k.text, lines));
            }
        }
        // One read serves every reader of this pane: it takes the most lines any reader kept (the trust-dialog check reads
        // 200, the seat-health pane sensor seats.pane_tail_lines), so a pane that wrote costs one host call, not one a reader.
        let want = self.kept.get(&key).map_or(lines, |k| k.lines.max(lines));
        self.reads += 1;
        // A pane whose last output the list names is read now: it wrote since its kept tail, and a screen the host holds
        // from before that output is not the pane after it (kept under the output, it would answer for as long as the
        // pane then stayed quiet). The read now is held for the process's other readers. Only a pane the list read and
        // names no output for is a plain look (PaneHost::tail_held: Orca's screen cache, seats.pane_tail_ttl_s): a list
        // that did not read says nothing of the pane, and a held screen from before a write would answer the trust-dialog
        // fact and the seat-health sensor for as long as the list failed.
        let held = !fresh && stamp.is_none() && row.is_some();
        let text = if held { host.tail_held(handle, want) } else { host.tail(handle, want) }
            .map_err(|e| e.to_string())?;
        match stamp {
            Some(stamp) => {
                self.kept.insert(key, Kept { stamp, lines: want, text: text.clone() });
            }
            None => {
                self.kept.remove(&key);
            }
        }
        Ok(if want == lines { text } else { last_lines(&text, lines) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{HostError, Start};
    use std::cell::Cell;

    struct ToggleHost {
        fail: Cell<bool>,
        calls: Cell<u32>,
    }

    impl ToggleHost {
        fn new() -> Self {
            Self { fail: Cell::new(false), calls: Cell::new(0) }
        }
    }

    impl PaneHost for ToggleHost {
        fn name(&self) -> &str { "tmux" }
        fn present(&self) -> bool { true }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            self.calls.set(self.calls.get() + 1);
            if self.fail.get() {
                return Err(HostError::Unreadable("socket refused".into()));
            }
            Ok(vec![Pane { handle: "pane_1".into(), alive: true, ..Pane::default() }])
        }
        fn start(&self, _start: &Start) -> Result<String, HostError> { Err(HostError::Unreadable("unused".into())) }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn send(&self, _handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> { Ok(()) }
        fn stop(&self, _handle: &str) -> Result<(), HostError> { Ok(()) }
    }

    #[test]
    fn failed_forced_refresh_evicts_prior_listed_cache() {
        let host = ToggleHost::new();
        let mut tails = PaneTails::default();

        let ok = tails.list("tmux", &host, 100.0, 5.0).unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(host.calls.get(), 1);

        host.fail.set(true);
        let err = tails.list("tmux", &host, 101.0, 0.0).unwrap_err();
        assert!(err.contains("socket refused"), "{err}");
        assert_eq!(host.calls.get(), 2);

        let cached = tails.list("tmux", &host, 102.0, 5.0).unwrap_err();
        assert_eq!(cached, err, "cached failure must win over stale Ok list from t=100.0");
        assert_eq!(host.calls.get(), 2);
    }

    #[test]
    fn failed_list_evicts_prior_listed_cache_under_bumped_max_age() {
        let host = ToggleHost::new();
        let mut tails = PaneTails::default();

        let ok = tails.list("tmux", &host, 100.0, 5.0).unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(host.calls.get(), 1);

        host.fail.set(true);
        let err = tails.list("tmux", &host, 106.0, 5.0).unwrap_err();
        assert!(err.contains("socket refused"), "{err}");
        assert_eq!(host.calls.get(), 2);

        let cached = tails.list("tmux", &host, 107.0, 10.0).unwrap_err();
        assert_eq!(cached, err, "bumped max_age_s must see cached failure from t=106.0, not stale Ok from t=100.0");
        assert_eq!(host.calls.get(), 2);
    }
}
