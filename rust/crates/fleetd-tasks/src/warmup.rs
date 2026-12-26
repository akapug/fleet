//! What the task union's start and saves say.

/// What one saver did: the bytes it wrote, or the word for why it wrote none ("unchanged", "not folded").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
    Bytes(usize),
    Word(String),
}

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

pub fn resume_line(resumed: &Result<usize, String>, age: &str, took_s: f64, ledgers: usize, read: u64, proved: u64, events: u64) -> String {
    let how = match resumed {
        Ok(n) if *n > 0 => format!("resumed {n} ledgers from a checkpoint {age} old"),
        Ok(n) => format!("folded whole ({n}; checkpoint {age})"),
        Err(why) => format!("folded whole ({why}; checkpoint {age})"),
    };
    format!("fleetd: task fold: {how} in {took_s:.2} s; {ledgers} ledgers read {read} B ({proved} B of it proving resumed prefixes), {events} events parsed")
}

/// One line for a start: what it took up where it stood instead of reading whole, and the seconds that spared.
pub(crate) fn stood_line(members: (u64, usize), members_s: f64, record: &Result<f64, String>, took_s: f64) -> String {
    let (whole_s, native) = match record {
        Ok(s) => (members_s + s, "the task record".to_owned()),
        Err(why) => (members_s, format!("the task record read whole ({why})")),
    };
    let spared = (whole_s - took_s).max(0.0);
    format!("fleetd: task start: {} of {} ledgers and {native} from where they stood, in {took_s:.2} s; read whole they took {whole_s:.2} s: {spared:.2} s saved", members.0, members.1)
}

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
