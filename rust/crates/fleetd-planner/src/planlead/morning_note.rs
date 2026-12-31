
use super::planlead::*;

/// Default owner-zone hour for the daily morning note ask when `runnext.morning_note_hour` is unset.
const DEFAULT_HOUR: u32 = 7;

/// Projects whose `chat.join_rooms` word names a non-empty `notes=ROOM`, in deterministic order.
fn notes_projects(words: &[String]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for word in words {
        let mut parts = word.split_whitespace();
        let Some((project, _)) = parts.next().and_then(|first| first.split_once('=')) else {
            continue;
        };
        if project.is_empty() {
            continue;
        }
        let has_notes = parts.any(|p| p.strip_prefix("notes=").is_some_and(|r| !r.trim_start_matches('#').is_empty()));
        if has_notes {
            out.insert(project.to_owned());
        }
    }
    out.into_iter().collect()
}

/// Operation key for a project's morning-note ask on `day` (`YYYY-MM-DD`); `fleetd-chat::morning_note` reads the same key.
fn ask_key(project: &str, day: &str) -> String {
    format!("morning-note:{project}:{day}")
}

fn ask_prompt(project: &str, day: &str) -> String {
    format!(
        "[ASK] Morning note for {project} ({day}): at most ten sentences — \
         what a person can do now that he could not yesterday, what broke and is cured, and what waits for him. \
         Plain words for a quiet room: no quotes of the owner, no paths, keys, private names, or @ mentions. \
         Send it by `fleet chat dm bones`, beginning with the words \"Morning note for {project}:\"; only that is read."
    )
}

impl Tick {
    /// Ask each project lead with `notes=ROOM` set for the day's morning note once per owner-day at or after
    /// `runnext.morning_note_hour`. Runs inside `planlead`'s existing tick (no new timer).
    pub(super) fn ask_morning_notes(&mut self, s: &Settings, at: f64) {
        let projects = notes_projects(&s.words("chat.join_rooms"));
        if projects.is_empty() {
            return;
        }
        let clock = crate::clock::Clock::new(at, Path::new(&s.text("clock.zoneinfo_dir")), &s.text("clock.zone"));
        let target_hour = s
            .number("runnext.morning_note_hour")
            .filter(|v| v.is_finite())
            .map_or(DEFAULT_HOUR, |v| v.clamp(0.0, 23.0) as u32);
        if clock.hour() < target_hour {
            return;
        }
        let today = clock.today();
        let pending: Vec<String> = projects
            .into_iter()
            .filter(|p| !self.kept.morning_notes.get(p).is_some_and(|m| m.day == today && m.asked_at.is_some()))
            .collect();
        if pending.is_empty() {
            return;
        }
        let (seats, register) = match self.rooms(s, at) {
            Ok(pair) => pair,
            Err(why) => {
                eprintln!("planlead: morning note skipped: {why}");
                return;
            }
        };
        let mut changed = false;
        for project in pending {
            let already_logged = self.kept.morning_notes.get(&project).is_some_and(|m| m.day == today && m.skipped_logged);
            let lead = match self.recipient(s, Some(&project), at) {
                Ok(lead) => lead,
                Err(why) => {
                    if !already_logged {
                        eprintln!("planlead: morning note for {project} skipped: {why}");
                        self.kept.morning_notes.insert(project, MorningNote { day: today.clone(), lead: String::new(), asked_at: None, skipped_logged: true });
                        changed = true;
                    }
                    continue;
                }
            };
            let down = seats.iter().find(|x| x.name.eq_ignore_ascii_case(&lead)).is_some_and(|x| x.live != Some(true));
            if down || held_off(&self.root, s, &register, &lead, at) {
                if !already_logged {
                    eprintln!("planlead: morning note for {project} skipped: lead {lead} is at rest or down");
                    self.kept.morning_notes.insert(project, MorningNote { day: today.clone(), lead, asked_at: None, skipped_logged: true });
                    changed = true;
                }
                continue;
            }
            let key = ask_key(&project, &today);
            let text = ask_prompt(&project, &today);
            self.last_cases.0 = self.last_cases.0.saturating_add(1);
            match self.reads.tell.as_ref().ok_or_else(|| "no delivery is bound".to_owned()).and_then(|t| t(&lead, &text, &key)) {
                Ok(()) => {
                    self.last_cases.1 = self.last_cases.1.saturating_add(1);
                    self.kept.morning_notes.insert(project, MorningNote { day: today.clone(), lead, asked_at: Some(at), skipped_logged: already_logged });
                    changed = true;
                }
                Err(why) => eprintln!("planlead: morning note ask for {project} to {lead} did not go: {why}"),
            }
        }
        if changed {
            write_state(&self.root, &self.kept);
        }
    }
}
