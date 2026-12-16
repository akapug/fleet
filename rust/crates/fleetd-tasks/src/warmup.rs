//! What the task union's start and saves say (gen3 hotfix 5775741eaab3, 12-03: the task union's checkpoint stood 15
//! days while every start wrote nothing and said nothing). The fold and its one checkpoint are main's
//! [`crate::union::Union::read_kept`] (`<tasks root>/.state/folds/task-union-<12 hex>.ckpt`, never gen3's
//! `tasks-<hex>.ckpt`, which a gen3 rollback would read as its own); this module words what they did as gen3 does:
//! one `fleetd: task fold:` line telling a resumed fold from a whole one (fleetd/workread_live.py `resume_line`), one
//! `fleetd: warm-up saves:` line naming what the first round of saves did (fleetd/foldcheckpoint.py `saves_line`), and
//! one `fleetd: warm-up save <name> failed:` line each time a saver's failure changes (`Warmup._save`'s latch).

/// What one saver did: the bytes it wrote, or the word for why it wrote none ("unchanged", "not folded").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
    Bytes(usize),
    Word(String),
}

/// gen3 workread_live.py `_span`: a duration as a page says it, under two minutes as `85.0s`, then `12m`, `3.0h`.
pub fn span(seconds: f64) -> String {
    let s = seconds.max(0.0);
    if s < 120.0 {
        format!("{s:.1}s")
    } else if s < 7200.0 {
        format!("{}m", (s / 60.0) as u64)
    } else {
        format!("{:.1}h", s / 3600.0)
    }
}

/// gen3 foldcheckpoint.saves_line: what each saver of a round did, in the order they first saved, then each saver that
/// failed and holds no save: `head: tasks unchanged, dispatch 38069270 B, wake FAILED OSError: ...`; `none` for none.
pub fn saves_line(head: &str, saved: &[(String, Saved)], failed: &[(String, String)]) -> String {
    let mut parts: Vec<String> = saved
        .iter()
        .map(|(name, got)| match got {
            Saved::Bytes(n) => format!("{name} {n} B"),
            Saved::Word(w) => format!("{name} {w}"),
        })
        .collect();
    parts.extend(
        failed.iter().filter(|(name, _)| !saved.iter().any(|(s, _)| s == name)).map(|(name, why)| format!("{name} FAILED {why}")),
    );
    format!("{head}: {}", if parts.is_empty() { "none".to_owned() } else { parts.join(", ") })
}

/// gen3 workread_live.py `resume_line`: `resumed N ledgers from a checkpoint D old` or `folded whole (why; checkpoint
/// D|absent)`, then the seconds, the ledgers, the bytes their reads took, the resumed prefixes those reads proved and the
/// events parsed.
pub fn resume_line(resumed: &Result<usize, String>, age: &str, took_s: f64, ledgers: usize, read: u64, proved: u64, events: u64) -> String {
    let how = match resumed {
        Ok(n) if *n > 0 => format!("resumed {n} ledgers from a checkpoint {age} old"),
        Ok(n) => format!("folded whole ({n}; checkpoint {age})"),
        Err(why) => format!("folded whole ({why}; checkpoint {age})"),
    };
    format!("fleetd: task fold: {how} in {took_s:.2} s; {ledgers} ledgers read {read} B ({proved} B of it proving resumed prefixes), {events} events parsed")
}

/// gen3 `Warmup._save`'s memory: each saver's last save and its last failure, in first-seen order (the Python dicts'), so
/// a save failing on every cadence is said once, a failure that changes is said again, and the first round is one line.
#[derive(Debug, Default)]
pub struct SaveLatch {
    saved: Vec<(String, Saved)>,
    failed: Vec<(String, String)>,
    round_said: bool,
}

impl SaveLatch {
    /// One saver's answer; Some is the line to say now (its failure, said only when it changed).
    pub fn record(&mut self, name: &str, got: Result<Saved, String>) -> Option<String> {
        match got {
            Ok(saved) => {
                put(&mut self.saved, name, saved);
                self.failed.retain(|(n, _)| n != name);
                None
            }
            Err(why) => {
                let changed = self.failed.iter().find(|(n, _)| n == name).map(|(_, w)| w) != Some(&why);
                let line = changed.then(|| format!("fleetd: warm-up save {name} failed: {why}"));
                put(&mut self.failed, name, why);
                self.saved.retain(|(n, _)| n != name);
                line
            }
        }
    }

    /// A round of saves is over; Some once, after the first: the line naming what each saver did.
    pub fn round_done(&mut self) -> Option<String> {
        (!std::mem::replace(&mut self.round_said, true)).then(|| saves_line("fleetd: warm-up saves", &self.saved, &self.failed))
    }
}

fn put<T>(list: &mut Vec<(String, T)>, name: &str, value: T) {
    match list.iter_mut().find(|(n, _)| n == name) {
        Some(slot) => slot.1 = value,
        None => list.push((name.to_owned(), value)),
    }
}
