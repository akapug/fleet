//! Agreed but not landed: a lane tip a second seat has agreed to, with no land ticket, stands as owed to its author, and
//! after more hours to the author's lead. A leg of the auto-queue tick ([`super::autoqueue`]), on its worker thread.
//!
//! Nothing said so. The autolander reads meld records only and drops a tip for good once any ticket has answered
//! it; most agreements are said in plain rooms and make no record; and the count of abandoned lanes on the board
//! came from a cache nothing writes any more.
//!
//! So this leg reads every agreement (`Binds.agreed`: records and plain rows) against main, the open tickets and the
//! tickets' answers. THE CLOCK starts at the agreement, or at the last answer a ticket gave the tip: a red one is owed
//! again. Each rung is one keyed ask per (tip, clock start). It queues nothing.
//!
//!   author  `land.agreed_owed.after_h` hours after the clock starts (0 is off)
//!   lead    `land.agreed_owed.lead_after_h` hours after it, and never before the author has had the hours between
//!
//! DISCHARGED by a ticket, by landing (as it is, or in another form: `land.agreed_owed.landed_pct`), or when no branch stands on the tip any more (a newer push, or a deleted branch).
//! `<global>/.state/autoqueue/owed.json` holds what stands now; the release board reads its count.

use super::Tell;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const AFTER_H: &str = "land.agreed_owed.after_h";
pub const LEAD_AFTER_H: &str = "land.agreed_owed.lead_after_h";
pub const WINDOW_D: &str = "land.agreed_owed.window_d";
pub const LOOK_S: &str = "land.agreed_owed.look_s";
pub const PER_LOOK: &str = "land.agreed_owed.per_look";
pub const LANDED_PCT: &str = "land.agreed_owed.landed_pct";

/// One agreed tip that is on some branch, not on main, and in no open ticket.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgreedTip {
    pub tip: String,
    pub lane: String,
    /// The seat its commits name; None when they name none, and then only the lead is asked.
    pub author: Option<String>,
    pub lead: Option<String>,
    /// The seats that agreed, the author not among them.
    pub by: Vec<String>,
    /// When the clock started: the first agreement, or the last answer a ticket gave this tip.
    pub since: f64,
    /// That answer's outcome word (red, conflict, withdrawn), when there was one.
    pub answered: Option<String>,
}

/// The agreed tips with no ticket, from agreements at or after the given time, leaving out a tip that is on main in another
/// form (at least the given percent of its added lines); Err is UNKNOWN and nothing is owed on it.
pub type Agreed = Arc<dyn Fn(f64, f64) -> Result<Vec<AgreedTip>, String> + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub after_s: f64,
    pub lead_after_s: f64,
    pub window_s: f64,
    pub look_s: f64,
    pub per_look: usize,
    pub landed_pct: f64,
}

impl Knobs {
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<Value>) -> Knobs {
        let num = |k: &str, d: f64| get(k).and_then(|v| v.as_f64()).filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(d);
        let after_s = num(AFTER_H, 4.0) * 3600.0;
        let landed_pct = get(LANDED_PCT)
            .and_then(|v| v.as_f64())
            .filter(|x| x.is_finite() && (1.0..=100.0).contains(x))
            .unwrap_or(60.0);
        Knobs {
            after_s,
            lead_after_s: (num(LEAD_AFTER_H, 12.0) * 3600.0).max(after_s),
            window_s: num(WINDOW_D, 14.0) * 86_400.0,
            look_s: num(LOOK_S, 900.0),
            per_look: num(PER_LOOK, 5.0) as usize,
            landed_pct,
        }
    }
}

pub struct Leg {
    agreed: Agreed,
    tell: Tell,
    path: PathBuf,
    last: Mutex<Option<f64>>,
}

fn hours(s: f64) -> String {
    format!("{}", (s / 360.0).round() / 10.0)
}

impl Leg {
    pub fn new(global: &Path, agreed: Agreed, tell: Tell) -> Leg {
        Leg { agreed, tell, path: global.join(".state").join("autoqueue").join("owed.json"), last: Mutex::new(None) }
    }

    /// Whether a look is due at `now`. The first call only starts the clock, so a restart reads no rooms while it boots.
    pub fn due(&self, k: &Knobs, now: f64) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if k.after_s <= 0.0 {
            return false;
        }
        match *last {
            Some(at) if now - at < k.look_s => false,
            Some(_) => { *last = Some(now); true }
            None => { *last = Some(now); false }
        }
    }

    /// One look: ask for each rung that is due and was not asked, oldest first, at most `per_look`, and write what stands.
    pub fn look(&self, k: &Knobs, now: f64) -> Result<usize, String> {
        if k.after_s <= 0.0 {
            return Ok(0);
        }
        let mut tips = (self.agreed)(now - k.window_s, k.landed_pct)?;
        tips.retain(|t| now - t.since >= k.after_s);
        tips.sort_by(|a, b| a.since.total_cmp(&b.since).then_with(|| a.tip.cmp(&b.tip)));
        let before: Map<String, Value> = fleetd_infra::fs::read_regular(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok())
            .and_then(|d| d.get("told").and_then(Value::as_object).cloned())
            .unwrap_or_default();
        let keep_after = now - k.window_s - k.lead_after_s;
        let mut told: Map<String, Value> = before
            .iter()
            .filter(|(_, v)| v.as_f64().is_some_and(|at| at >= keep_after))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let (mut rows, mut failed, mut sent) = (Vec::new(), Vec::new(), 0usize);
        for t in &tips {
            // Unanswered tips use a stable clock label ("agreed") so window sliding or another reviewer's timestamp
            // shifting `first` never mints a second ask key; ticket answers key on the answer timestamp.
            let clock = if t.answered.is_some() { (t.since as i64).to_string() } else { "agreed".to_owned() };
            let id = format!("agreed-owed:{}:{clock}", t.tip);
            let (author_key, lead_key) = (format!("{id}:author"), format!("{id}:lead"));
            for key in [&author_key, &lead_key] {
                if let Some(at) = before.get(key) {
                    told.insert(key.clone(), at.clone());
                }
            }
            let asked = told.get(&author_key).and_then(Value::as_f64);
            let (to, key) = match (&t.author, asked) {
                (Some(author), None) => (Some(author), author_key),
                (Some(_), Some(at)) if now - at >= k.lead_after_s - k.after_s => (t.lead.as_ref(), lead_key),
                (None, _) if now - t.since >= k.lead_after_s => (t.lead.as_ref(), lead_key),
                _ => (None, lead_key),
            };
            if let Some(to) = to.filter(|_| !told.contains_key(&key) && sent < k.per_look) {
                sent += 1;
                match (self.tell)(to, &super::page(to, "a land ticket, or the branch gone", &say(t, k, key.ends_with(":lead")), &key), &key) {
                    Ok(()) => { told.insert(key.clone(), json!(now)); }
                    // Written before a restart, with other words: it was delivered.
                    Err(why) if why.starts_with(fleetd_bones::bnw::REUSED) => { told.insert(key.clone(), json!(now)); }
                    Err(why) => failed.push(format!("{to}: {why}")),
                }
            }
            rows.push(json!({"tip": t.tip, "lane": t.lane, "author": t.author, "lead": t.lead, "by": t.by, "since": t.since,
                "age_h": ((now - t.since) / 360.0).round() / 10.0, "answered": t.answered}));
        }
        let doc = json!({"at": now, "after_h": k.after_s / 3600.0, "owed": rows, "told": told});
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        fleetd_infra::fs::replace_atomic(&self.path, doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        if failed.is_empty() { Ok(sent) } else { Err(format!("agreed-owed: {}", failed.join("; "))) }
    }
}

fn say(t: &AgreedTip, k: &Knobs, to_lead: bool) -> String {
    let short: String = t.tip.chars().take(12).collect();
    let answered = t.answered.as_ref().map_or(String::new(), |w| format!(" Its last ticket came back {w}."));
    let whose = match (&t.author, to_lead) {
        (_, false) => "your".to_owned(),
        (Some(author), true) => format!("{author}'s"),
        (None, true) => "a".to_owned(),
    };
    let after = if to_lead { k.lead_after_s } else { k.after_s };
    format!(
        "[fleet] agreed, not landed: {whose} lane {} at {short} was agreed by {} and has had no land ticket for {} hours.{answered} \
         Queue it (scripts/land --queue {}), push a newer tip, or delete the branch if nobody wants it.",
        t.lane, t.by.join(", "), hours(after), t.tip)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Said = Arc<Mutex<Vec<(String, String, String)>>>;

    fn leg(name: &str, tips: Arc<Mutex<Vec<AgreedTip>>>) -> (Leg, Said, PathBuf) {
        let dir = std::env::temp_dir().join(format!("agreed-owed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let said = Said::default();
        let log = Arc::clone(&said);
        let tell: Tell = Arc::new(move |to: &str, text: &str, key: &str| {
            log.lock().unwrap().push((to.into(), text.into(), key.into()));
            Ok(())
        });
        (Leg::new(&dir, Arc::new(move |_, _| Ok(tips.lock().unwrap().clone())), tell), said, dir)
    }

    fn tip(c: char, since: f64) -> AgreedTip {
        AgreedTip {
            tip: c.to_string().repeat(40), lane: format!("lane/{c}"), author: Some("seat-a".into()), lead: Some("seat-l".into()),
            by: vec!["seat-b".into()], since, answered: None,
        }
    }

    const H: f64 = 3600.0;

    #[test]
    fn an_agreed_tip_is_owed_to_its_author_once_then_to_the_lead_once_and_a_ticket_discharges_it() {
        let tips = Arc::new(Mutex::new(vec![tip('a', 0.0)]));
        let (l, said, dir) = leg("rungs", Arc::clone(&tips));
        let k = Knobs::from_lookup(&|_| None);
        assert_eq!(l.look(&k, 3.9 * H), Ok(0), "inside the author's hours");
        assert_eq!(l.look(&k, 4.0 * H), Ok(1));
        assert_eq!(l.look(&k, 11.9 * H), Ok(0), "the author is asked once");
        assert_eq!(l.look(&k, 12.0 * H), Ok(1));
        assert_eq!(l.look(&k, 40.0 * H), Ok(0), "the lead is asked once");
        let to: Vec<String> = said.lock().unwrap().iter().map(|s| s.0.clone()).collect();
        assert_eq!(to, ["seat-a", "seat-l"]);
        let stands: Value = serde_json::from_slice(&std::fs::read(dir.join(".state/autoqueue/owed.json")).unwrap()).unwrap();
        assert_eq!(stands["owed"][0]["age_h"], json!(40.0), "it stands until it is discharged: {stands}");
        // The ticket came back red: a new clock, so the author is asked again.
        tips.lock().unwrap()[0] = AgreedTip { since: 41.0 * H, answered: Some("red".into()), ..tip('a', 0.0) };
        assert_eq!(l.look(&k, 45.0 * H), Ok(1));
        assert!(said.lock().unwrap()[2].1.contains("came back red"), "{:?}", said.lock().unwrap()[2]);
        tips.lock().unwrap().clear();
        assert_eq!(l.look(&k, 60.0 * H), Ok(0));
        let stands: Value = serde_json::from_slice(&std::fs::read(dir.join(".state/autoqueue/owed.json")).unwrap()).unwrap();
        assert_eq!(stands["owed"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_backlog_asks_authors_first_and_a_few_a_look() {
        let old = Arc::new(Mutex::new(vec![tip('a', 0.0), tip('b', H), tip('c', 2.0 * H)]));
        let (l, said, dir) = leg("backlog", old);
        let k = Knobs { per_look: 2, ..Knobs::from_lookup(&|_| None) };
        assert_eq!(l.look(&k, 200.0 * H), Ok(2));
        assert_eq!(l.look(&k, 200.5 * H), Ok(1));
        assert!(said.lock().unwrap().iter().all(|s| s.0 == "seat-a"), "no lead before its author had the hours between");
        assert_eq!(l.look(&k, 208.0 * H), Ok(2), "then the leads");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_hours_is_off_and_the_first_look_waits_one_interval() {
        let (l, _, dir) = leg("due", Arc::default());
        let on = Knobs::from_lookup(&|_| None);
        let off = Knobs::from_lookup(&|k| (k == AFTER_H).then(|| json!(0)));
        assert!(!l.due(&off, 0.0) && !l.due(&off, 9e9));
        assert!(!l.due(&on, 100.0) && !l.due(&on, 999.0) && l.due(&on, 1000.0) && !l.due(&on, 1001.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shipped_defaults_are_the_ones_this_leg_falls_back_to() {
        let fab = fleetd_store::settings::catalog::Catalog::shipped_fab();
        let shipped = Knobs::from_lookup(&|k| fab.default_of(k).map(fleetd_store::settings::val::to_serde));
        for key in [AFTER_H, LEAD_AFTER_H, WINDOW_D, LOOK_S, PER_LOOK, LANDED_PCT] {
            assert!(fab.entry(key).is_some(), "{key} ships in the fab catalog");
        }
        assert_eq!(shipped, Knobs::from_lookup(&|_| None));
    }

    #[test]
    fn shifting_first_agreement_time_never_asks_twice_and_invalid_knobs_stay_safe() {
        let tips = Arc::new(Mutex::new(vec![tip('a', 0.0)]));
        let (l, said, dir) = leg("no-double-ask", Arc::clone(&tips));
        let k = Knobs::from_lookup(&|_| None);
        // Author asked at 4h, lead at 12h.
        assert_eq!(l.look(&k, 4.0 * H), Ok(1));
        assert_eq!(l.look(&k, 12.0 * H), Ok(1));
        assert_eq!(said.lock().unwrap().len(), 2);

        // Window slides past the first agreement so `since` shifts to a second reviewer's timestamp (no ticket answer).
        // Must NOT ask author or lead a second time!
        tips.lock().unwrap()[0] = AgreedTip { since: 24.0 * H, answered: None, ..tip('a', 0.0) };
        assert_eq!(l.look(&k, 40.0 * H), Ok(0), "shifting unanswered since must not re-ask");
        assert_eq!(said.lock().unwrap().len(), 2);

        // Temporarily raising after_h hides the tip for one look, then restoring it must NOT re-ask.
        let high = Knobs { after_s: 100.0 * H, ..k.clone() };
        assert_eq!(l.look(&high, 41.0 * H), Ok(0));
        assert_eq!(l.look(&k, 42.0 * H), Ok(0), "temporary filter must not forget told keys");
        assert_eq!(said.lock().unwrap().len(), 2);

        // Direct look() with after_h = 0 is cleanly disabled.
        let off = Knobs::from_lookup(&|key| (key == AFTER_H).then(|| json!(0)));
        assert_eq!(l.look(&off, 50.0 * H), Ok(0));

        // landed_pct = 0 violates min: 1 and must fall back to 60.0 (never 0.0, which suppresses every tip).
        let zero_pct = Knobs::from_lookup(&|key| (key == LANDED_PCT).then(|| json!(0)));
        assert_eq!(zero_pct.landed_pct, 60.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
