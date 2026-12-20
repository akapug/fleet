//! Follow attempts, not main moves. A red then a push contributes to both cohorts,
//! under different tickets. A retry cannot become first as the window slides.
#[cfg(test)]
mod tests;

use super::{is_oid, pushed_row, PushedRow};
use crate::land::ports::TaskDoor;
use fleetd_infra::time::UtcTimestamp as Stamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

type Key = (Stamp, usize); // file order breaks ties on the driver's second clock

#[derive(Default)]
pub(super) struct Driver {
    pushes: BTreeMap<Key, PushedRow>,
    runs: BTreeMap<Key, Attempt>,
    first: HashMap<String, Key>,
    first_push: HashMap<String, Key>,
    malformed: usize,
}

#[derive(Clone)]
pub(super) struct Attempt {
    at: Stamp,
    tip: String,
    seat: String,
    ticket: String,
    first: bool,
    red: bool,
    pushed: bool,
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().filter(|s| !s.trim().is_empty()).unwrap_or_default()
}

// A placeholder is absent evidence, not an identity we can compare or match.
fn identity<'a>(row: &'a Value, key: &str) -> &'a str {
    let value = text(row, key);
    if value.trim().eq_ignore_ascii_case("unknown") {
        ""
    } else {
        value
    }
}

fn floor(oldest: f64) -> Key {
    (
        Stamp::from_unix_parts(oldest.floor() as i64, 0).unwrap_or_else(|| Stamp::from_unix_parts(0, 0).unwrap()),
        0,
    )
}

impl Driver {
    pub(super) fn append(&mut self, line: &str) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            self.malformed += 1;
            return;
        };
        let tip = text(&row, "tip");
        let outcome = text(&row, "outcome");
        let Some(at) = Stamp::parse_rfc3339(text(&row, "ts")).filter(|_| is_oid(tip) && !outcome.is_empty()) else {
            self.malformed += 1;
            return;
        };
        let key = (at, self.runs.len());
        let remember = |index: &mut HashMap<String, Key>| {
            let first = index.entry(tip.to_owned()).or_insert(key);
            *first = (*first).min(key);
        };
        remember(&mut self.first);
        let pushed = outcome == "pushed";
        if pushed {
            remember(&mut self.first_push);
            if let Some(push) = pushed_row(&row, at.as_unix_f64(), tip) {
                self.pushes.insert(key, push);
            }
        }
        self.runs.insert(
            key,
            Attempt {
                at,
                tip: tip.into(),
                seat: identity(&row, "seat").into(),
                ticket: identity(&row, "ticket").into(),
                first: false,
                red: outcome == "red",
                pushed,
            },
        );
    }

    pub(super) fn pushed(&self, oldest: f64) -> Vec<PushedRow> {
        self.pushes
            .range(floor(oldest)..)
            .filter(|(_, p)| p.at >= oldest)
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub(super) fn attempts(&self, oldest: f64) -> (Vec<Attempt>, usize) {
        let rows = self
            .runs
            .range(floor(oldest)..)
            .filter_map(|(key, a)| {
                let first = self.first[&a.tip] == *key;
                let pushed = a.pushed && self.first_push[&a.tip] == *key;
                (first || pushed).then(|| Attempt { first, ..a.clone() })
            })
            .collect();
        (rows, self.malformed)
    }
}

#[derive(Default)]
struct Read {
    earliest: Option<Stamp>,
    unknown: bool,
}

impl Read {
    fn observe(&mut self, r: &Value, a: &Attempt, root: &Path) {
        let ticket = identity(r, "land_ticket");
        let repo = Path::new(text(r, "repo_root"));
        let sender = identity(r, "sender");
        let reader = identity(r, "recipient");
        // Older dispatches could stamp a seat's own name as its family. Treat
        // that as unknown before comparing families, without consulting today's roster.
        let family = |key, seat: &str| {
            let value = identity(r, key).trim();
            if value.eq_ignore_ascii_case(seat.trim()) {
                ""
            } else {
                value
            }
        };
        let author = family("author_family", sender);
        let reviewer = family("reviewer_family", reader);
        let reviewed = identity(r, "reviewed_tip");
        // Same standing rules as dispatchread's weekly cut. A stale, withdrawn or
        // same-family answer is not a read. Missing provenance is not a negative.
        if r["kind"] != "review"
            || !matches!(text(r, "status"), "verdict" | "closed")
            || matches!(text(r, "close_reason"), "withdrawn" | "stranded" | "abandon" | "retire")
            || !text(r, "superseded_by").is_empty()
            || r["cancelled_after_read"] == true
            || r["retracted"] == true
            || (!ticket.is_empty() && ticket != a.ticket)
            || (repo.is_absolute() && repo != root)
            || (!sender.is_empty() && sender != a.seat)
            || (!reader.is_empty() && reader == sender)
            || (!author.is_empty() && author.eq_ignore_ascii_case(reviewer))
            || (!reviewed.is_empty() && reviewed != a.tip)
        {
            return;
        }
        let sent = Stamp::parse_rfc3339(text(r, "ts"));
        let verdict = Stamp::parse_rfc3339(text(r, "verdict_ts"));
        if ticket.is_empty()
            || !repo.is_absolute()
            || text(r, "verdict_sender") != reader
            || [sender, reader, author, reviewer, reviewed].contains(&"")
            || !matches!(text(r, "polarity"), "fix" | "concur" | "approve")
            || sent.is_none()
            || verdict < sent
        {
            self.unknown = true;
        } else {
            self.earliest = self.earliest.into_iter().chain(verdict).min();
        }
    }
}

pub(super) struct Evidence {
    rows: Vec<(Attempt, Read)>,
    fault: Option<String>,
    malformed: usize,
}

impl Evidence {
    pub(super) fn join((attempts, malformed): (Vec<Attempt>, usize), root: &Path, door: Option<&dyn TaskDoor>) -> Self {
        let tips: HashSet<_> = attempts.iter().map(|a| a.tip.as_str()).collect();
        let reviews = match door {
            _ if tips.is_empty() => Ok(Vec::new()),
            Some(door) => door.land_reviews(&tips),
            None => Err("no review task door".to_owned()),
        };
        let mut by_tip: HashMap<&str, Vec<&Value>> = HashMap::new();
        if let Ok(rows) = &reviews {
            for row in rows {
                by_tip.entry(text(row, "tip")).or_default().push(row);
            }
        }
        let rows = attempts
            .into_iter()
            .map(|a| {
                let mut read = Read {
                    unknown: reviews.is_err() || a.ticket.is_empty() || a.seat.is_empty(),
                    earliest: None,
                };
                if !read.unknown {
                    for r in by_tip.get(a.tip.as_str()).into_iter().flatten() {
                        read.observe(r, &a, root);
                    }
                }
                (a, read)
            })
            .collect();
        Self {
            rows,
            fault: reviews.err(),
            malformed,
        }
    }

    pub(super) fn summary(&self, start: f64, end: f64, deadline: i64) -> Value {
        let (mut covered, mut pending, mut missing, mut unknown) = (0usize, 0usize, 0usize, 0usize);
        let mut groups = [[0, 0]; 3];
        let mut attempted = 0usize;
        for (a, read) in &self.rows {
            let at = a.at.as_unix_f64();
            if !(start..end).contains(&at) {
                continue;
            }
            if a.first {
                attempted += 1;
                let group = if read.earliest.is_some_and(|v| v < a.at) {
                    0
                } else if read.unknown {
                    2
                } else {
                    1
                };
                groups[group][0] += 1;
                if a.red {
                    groups[group][1] += 1;
                }
            }
            if a.pushed {
                let due = at + deadline as f64;
                if read.earliest.is_some_and(|v| v.as_unix_f64() <= due.min(end)) {
                    covered += 1;
                } else if read.unknown {
                    unknown += 1;
                } else if end < due {
                    pending += 1;
                } else {
                    missing += 1;
                }
            }
        }
        let cohort = |[tips, red]: [usize; 2]| json!({"tips": tips, "red": red});
        json!({"deadline_s": deadline, "dispatch_error": self.fault, "unplaced_driver_rows": self.malformed,
            "pushed": {"tips": covered + pending + missing + unknown, "read_by_deadline": covered,
                       "pending": pending, "missing": missing, "unknown": unknown},
            "first_attempt": {"tips": attempted, "read_before": cohort(groups[0]),
                              "not_read_before": cohort(groups[1]), "unknown": cohort(groups[2])}})
    }
}
