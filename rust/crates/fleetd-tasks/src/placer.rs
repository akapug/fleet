
use std::collections::{BTreeMap, VecDeque};

const TAG: &str = "placer ";
const WANT_ALL: i64 = 1 << 30;
const RECENT: usize = 12;

const OF_PLACER: &[&str] = &["switched-off", "brief-withdrawn", "brief-revised", "bad-call"];
const OF_ROW: &[&str] = &["empty-demand", "row-claimed", "move-unreleased", "not-placed"];
const OF_SEAT: &[&str] = &["no-room", "stale-sensor", "unknown-occupancy"];

/// What one door act answered. `placed` is the claim record when the act wrote one.
#[derive(Clone, Debug, PartialEq)]
pub struct ActOut {
    pub ok: bool,
    pub outcome: String,
    pub refusal: String,
    pub why: String,
    pub row: String,
    pub placed: Option<Placed>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub seat: String,
    pub key: String,
    pub role: String,
    pub state: String,
    pub why: String,
    pub until: f64,
    pub at: f64,
}

#[derive(Clone, Debug)]
pub struct RowView {
    pub id: String,
    pub refs: Vec<String>,
    pub placed: Option<Placed>,
}

#[derive(Clone, Debug)]
pub struct Listed {
    pub id: String,
    pub priority: Option<String>,
    pub due: Option<f64>,
    pub listed_at: f64,
    pub tip: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Head {
    pub state: String,
    pub why: String,
}

#[derive(Clone, Debug)]
pub struct Room {
    pub ok: bool,
    pub free: i64,
    pub declared: i64,
    pub claims: Vec<String>,
    pub refusal: String,
    pub why: String,
}

pub struct ActCall<'a> {
    pub act: &'a str,
    pub id: &'a str,
    pub role: &'a str,
    pub revision: &'a str,
    pub seat: Option<&'a str>,
    pub why: &'a str,
}

/// The door the placer commits through.
pub trait Door {
    fn now(&self) -> f64;
    fn act(&mut self, call: &ActCall<'_>) -> ActOut;
    fn row(&self, id: &str) -> Option<RowView>;
    fn listed(&self, project: &str) -> Vec<Listed>;
    fn headroom(&mut self, seat: &str) -> Result<Head, String>;
    fn role_of(&self, seat: &str) -> Result<String, Unread>;
    fn room(&self, seat: &str) -> Room;
    fn claims_of(&self, seat: &str) -> Vec<String>;
    fn shape_refusal(&self, seat: &str, id: &str, refs: &[String]) -> Option<String>;
    /// None: delivered. `Some` is why it was not, unless `reused` (a keyed row already sent).
    fn deliver(&mut self, seat: &str, text: &str, key: &str) -> Option<Deliver>;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Deliver {
    Undelivered(String),
    Reused,
}

pub struct Knobs<'a> {
    pub projects: &'a [String],
    pub role: &'a str,
    pub briefs: &'a [String],
    pub window_s: f64,
    pub rows: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub key: String,
    pub kind: String,
    pub at: f64,
    pub row: String,
    pub project: String,
    pub seat: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub kind: String,
    pub row: String,
    pub project: String,
    pub seats: Vec<(String, i64)>,
    pub projects: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ran {
    pub said: String,
    pub acts: Vec<ActOut>,
    pub undelivered: Vec<String>,
}

#[derive(Default)]
pub struct Placer {
    pub runs: u64,
    recent: VecDeque<(f64, String)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Unread;

impl Placer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn role<'a>(&self, knobs: &'a Knobs<'_>) -> &'a str {
        knobs.role.trim()
    }

    /// (revision, why). A missing brief is `(None, why)`, and a sweep key spells that `None`.
    pub fn revision(&self, knobs: &Knobs<'_>) -> (Option<String>, String) {
        match crate::places::brief_revision(knobs.briefs, self.role(knobs)) {
            Ok(rev) => (Some(rev), String::new()),
            Err(why) => (None, why),
        }
    }

    pub fn sweep_key(&self, knobs: &Knobs<'_>, project: &str, seats: &[String]) -> String {
        let rev = self.revision(knobs).0.unwrap_or_else(|| "None".into());
        let word = format!("{project}={}|{}|{rev}", seats.join("+"), self.role(knobs));
        let hash = &fleetd_infra::crypto::sha256_hex(word.as_bytes())[..12];
        format!("sweep/{project}@{hash}")
    }

    pub fn due(&self, knobs: &Knobs<'_>, events: &BTreeMap<String, Event>, now: f64) -> Vec<String> {
        let (on, _) = switched_on(knobs.projects);
        if on.is_empty() {
            return Vec::new();
        }
        let seats: std::collections::BTreeSet<&str> = on.values().flatten().map(String::as_str).collect();
        let mut keys = Vec::new();
        for (key, event) in events {
            if now - event.at > knobs.window_s {
                continue;
            }
            let listed = event.kind == "listed" && on.contains_key(&event.project);
            let free = event.kind == "free" && seats.contains(event.seat.as_str());
            if listed || free || event.kind == "capacity-generation" {
                keys.push(key.clone());
            }
        }
        for (project, names) in &on {
            keys.push(self.sweep_key(knobs, project, names));
        }
        keys.retain(|key| self.event_of(key, events).is_some());
        keys
    }

    pub fn event_of(&self, key: &str, events: &BTreeMap<String, Event>) -> Option<Event> {
        if let Some(event) = events.get(key) {
            let mut event = event.clone();
            event.key = key.to_owned();
            return Some(event);
        }
        let rest = key.strip_prefix("sweep/")?;
        let project = rest.rsplit_once('@').map(|(p, _)| p).unwrap_or(rest);
        Some(Event {
            key: key.to_owned(),
            kind: "sweep".into(),
            at: 0.0,
            row: String::new(),
            project: project.to_owned(),
            seat: String::new(),
        })
    }

    pub fn header(&self, knobs: &Knobs<'_>) -> Vec<String> {
        let (on, ignored) = switched_on(knobs.projects);
        let (rev, why) = self.revision(knobs);
        let role = self.role(knobs);
        let switch = if on.is_empty() {
            "OFF (places.projects switches no project on)".to_owned()
        } else {
            format!(
                "on for {}",
                on.iter()
                    .map(|(p, seats)| {
                        let seats = seats.join("+");
                        format!("{p} ({})", if seats.is_empty() { "no seat" } else { seats.as_str() })
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        let brief = rev.unwrap_or_else(|| format!("NONE ({why})"));
        let mut lines = vec![format!(
            "  placer: {switch} as role {}, brief {brief}; {} event(s) run",
            if role.is_empty() { "NONE" } else { role },
            self.runs
        )];
        if !ignored.is_empty() {
            lines.push(format!(
                "  places.projects IGNORES {}: a word is `project=seat+seat`, the project as a row's tag reads it",
                ignored.join(", ")
            ));
        }
        for (at, said) in &self.recent {
            lines.push(format!("    {} {said}", day_hm(*at)));
        }
        lines
    }

    pub fn deterministic(&self, knobs: &Knobs<'_>, event: &Event) -> Proposal {
        let (on, _) = switched_on(knobs.projects);
        if event.kind == "listed" {
            return Proposal { row: event.row.clone(), project: event.project.clone(), ..proposal("listed") };
        }
        if event.kind == "free" {
            let projects = on
                .iter()
                .filter(|(_, names)| names.iter().any(|s| s == &event.seat))
                .map(|(p, _)| p.clone())
                .collect();
            return Proposal { seats: vec![(event.seat.clone(), 1)], projects, ..proposal("free") };
        }
        if event.kind == "capacity-generation" {
            let mut seen = std::collections::BTreeSet::new();
            let seats = on
                .values()
                .flatten()
                .filter(|seat| seen.insert(seat.as_str()))
                .map(|seat| (seat.clone(), WANT_ALL))
                .collect();
            return Proposal { seats, projects: on.keys().cloned().collect(), ..proposal("sweep") };
        }
        let names = on.get(&event.project).cloned().unwrap_or_default();
        Proposal {
            project: event.project.clone(),
            seats: names.into_iter().map(|seat| (seat, WANT_ALL)).collect(),
            projects: vec![event.project.clone()],
            ..proposal("sweep")
        }
    }

    pub fn run(&mut self, knobs: &Knobs<'_>, door: &mut impl Door, event: &Event) -> Ran {
        self.runs += 1;
        let (rev, _) = self.revision(knobs);
        let revision = rev.unwrap_or_else(|| "none".into());
        let mut ctx = Ctx {
            role: self.role(knobs).to_owned(),
            revision,
            tag: format!("{TAG}{}", event.key),
            acts: Vec::new(),
            undelivered: Vec::new(),
        };
        let proposal = self.deterministic(knobs, event);
        let said = if proposal.kind == "listed" {
            self.listed(knobs, door, &proposal.row, &proposal.project, &mut ctx)
        } else {
            let parts: Vec<String> = proposal
                .seats
                .iter()
                .map(|(seat, want)| self.fill(knobs, door, seat, *want, &proposal.projects, &mut ctx))
                .collect();
            if parts.is_empty() { "no seat to fill".into() } else { parts.join("; ") }
        };
        let said = format!("{}: {said}", event.key);
        self.recent.push_back((door.now(), said.clone()));
        if self.recent.len() > RECENT {
            self.recent.pop_front();
        }
        Ran { said, acts: ctx.acts, undelivered: ctx.undelivered }
    }

    /// Eligible worker seats with OK headroom, those with free room first (most free, then the word's order).
    pub fn order(&mut self, knobs: &Knobs<'_>, door: &mut impl Door, project: &str) -> Vec<String> {
        let (on, _) = switched_on(knobs.projects);
        let names = on.get(project).cloned().unwrap_or_default();
        let eligible: Vec<String> = names
            .into_iter()
            .filter(|seat| self.role_eligible(door, seat) && self.capacity(door, seat).state == "OK")
            .collect();
        let rooms: Vec<Room> = eligible.iter().map(|seat| door.room(seat)).collect();
        let mut free: Vec<usize> = rooms
            .iter()
            .enumerate()
            .filter(|(_, room)| room.ok && room.free > 0)
            .map(|(i, _)| i)
            .collect();
        free.sort_by(|&a, &b| rooms[b].free.cmp(&rooms[a].free).then(a.cmp(&b)));
        let mut out: Vec<String> = free.iter().map(|&i| eligible[i].clone()).collect();
        for (i, seat) in eligible.iter().enumerate() {
            if !free.contains(&i) {
                out.push(seat.clone());
            }
        }
        out
    }

    fn role_eligible(&self, door: &impl Door, seat: &str) -> bool {
        match door.role_of(seat) {
            Err(Unread) => false,
            Ok(role) => {
                let role = role.trim();
                role.is_empty() || role.eq_ignore_ascii_case("worker")
            }
        }
    }

    fn capacity(&self, door: &mut impl Door, seat: &str) -> Head {
        match door.headroom(seat) {
            Ok(head) => head,
            Err(why) => Head { state: "UNKNOWN".into(), why },
        }
    }

    fn listed(&mut self, knobs: &Knobs<'_>, door: &mut impl Door, rid: &str, project: &str, ctx: &mut Ctx) -> String {
        let rec = door.row(rid);
        let prior = mine(rec.as_ref(), &ctx.tag);
        if let Some(prior) = &prior {
            if matches!(prior.state.as_str(), "placed" | "picked") && lapsed(rec.as_ref(), door.now()) {
                return format!("{rid} lapsed unpicked on {}; this event places it no more", prior.seat);
            }
        }
        if prior.is_none() {
            let feasible = door.listed(project);
            if !feasible.iter().any(|r| r.id == rid) {
                return format!("{rid} is not feasible for automatic placement");
            }
        }
        let (on, _) = switched_on(knobs.projects);
        let names = on.get(project).cloned().unwrap_or_default();
        let seats = if let Some(prior) = &prior { vec![prior.seat.clone()] } else { self.order(knobs, door, project) };
        if seats.is_empty() {
            return if names.is_empty() {
                format!("no seat of {project} is named")
            } else {
                format!("no eligible seat of {project} has OK headroom")
            };
        }
        let mut refused = Vec::new();
        for seat in &seats {
            let got = place(door, rid, seat, ctx);
            if got.ok {
                return format!("{} {rid} on {seat}", got.outcome);
            }
            refused.push(format!("{seat} {}", got.refusal));
            if OF_PLACER.contains(&got.refusal.as_str()) || OF_ROW.contains(&got.refusal.as_str()) {
                return format!("refused {} on {seat}: {}", got.refusal, got.why);
            }
        }
        let why = format!("no seat of {project} took it: {}", refused.join(", "));
        let held = act(door, "hold", rid, ctx, None, Some(&why));
        format!(
            "{} hold of {rid} ({}){}",
            held.outcome,
            refused.join(", "),
            if held.ok { String::new() } else { format!(": hold refused {}", held.refusal) }
        )
    }

    fn fill(&mut self, knobs: &Knobs<'_>, door: &mut impl Door, seat: &str, mut want: i64, projects: &[String], ctx: &mut Ctx) -> String {
        if !self.role_eligible(door, seat) {
            return format!("{seat}: role is not worker (not a build slot)");
        }
        // The rows this event already placed on the seat: their claims are live, and a tell that did not reach
        // the seat is retried by its key below, whatever the headroom says (no new allocation is asked).
        let prior: Vec<String> = door
            .claims_of(seat)
            .into_iter()
            .filter(|rid| mine(door.row(rid).as_ref(), &ctx.tag).is_some())
            .collect();
        let head = self.capacity(door, seat);
        if head.state != "OK" {
            let mut retried = Vec::new();
            for rid in &prior {
                if let Some(word) = retell(door, rid, ctx) {
                    retried.push(format!("{word} {rid}"));
                }
            }
            let state = if head.state.is_empty() { "UNKNOWN" } else { head.state.as_str() };
            let why = if head.why.is_empty() { "no headroom" } else { head.why.as_str() };
            let word = format!("{seat}: capacity {state} ({why})");
            return if retried.is_empty() { word } else { format!("{}; {word}", retried.join(", ")) };
        }
        let room = door.room(seat);
        if !room.ok {
            let rows = self.rows_for(door, seat, projects);
            if rows.is_empty() {
                return format!("{seat}: {} ({})", room.refusal, room.why);
            }
            let got = place(door, &rows[0], seat, ctx);
            let word = if got.ok { got.outcome } else { format!("refused {}", got.refusal) };
            return format!("{seat}: {word} {}", rows[0]);
        }
        let mut placed = 0_i64;
        let mut notes = Vec::new();
        for rid in &prior {
            let got = place(door, rid, seat, ctx);
            if got.ok {
                placed += 1;
                notes.push(format!("{} {rid}", got.outcome));
            }
        }
        if placed >= want {
            return format!("{seat}: {}", notes.join(", "));
        }
        if room.free <= 0 {
            return format!("{seat}: no room ({} declared, {} open claims)", room.declared, room.claims.len());
        }
        want = want.min(placed + room.free);
        let mut tries = knobs.rows;
        for row in self.rows_for(door, seat, projects) {
            if placed >= want || tries <= 0 {
                break;
            }
            tries -= 1;
            let got = place(door, &row, seat, ctx);
            if got.ok {
                placed += 1;
                notes.push(format!("{} {row}", got.outcome));
                continue;
            }
            notes.push(format!("refused {} {row}", got.refusal));
            if OF_PLACER.contains(&got.refusal.as_str()) || OF_SEAT.contains(&got.refusal.as_str()) {
                break;
            }
        }
        format!("{seat}: {}", if notes.is_empty() { "no listed row".into() } else { notes.join(", ") })
    }

    pub fn rows_for(&self, door: &impl Door, seat: &str, projects: &[String]) -> Vec<String> {
        rank_for(seat, projects, |p| door.listed(p), |id| door.row(id), |s, id, refs| door.shape_refusal(s, id, refs))
    }
}

fn rank_for(
    seat: &str,
    projects: &[String],
    listed: impl Fn(&str) -> Vec<Listed>,
    row: impl Fn(&str) -> Option<RowView>,
    shape: impl Fn(&str, &str, &[String]) -> Option<String>,
) -> Vec<String> {
    let ranked = if projects.len() == 1 {
        listed(projects.first().map(String::as_str).unwrap_or(""))
    } else {
        rank_listed(projects.iter().flat_map(|p| listed(p)).collect())
    };
    let mut out = Vec::new();
    for r in ranked {
        let rec = row(&r.id);
        if let Some(placed) = rec.as_ref().and_then(|r| r.placed.as_ref()) {
            let held = rec.as_ref().and_then(|r| held_by(&r.refs));
            if placed.seat == seat && (matches!(placed.state.as_str(), "released" | "lapsed") || held.as_deref() == Some(seat)) {
                continue;
            }
        }
        if shape(seat, &r.id, rec.as_ref().map(|r| r.refs.as_slice()).unwrap_or(&[])).is_some() {
            continue;
        }
        out.push(r.id);
    }
    out
}

pub struct FoldRank<'a> {
    rows: BTreeMap<&'a str, &'a serde_json::Map<String, serde_json::Value>>,
    listed: BTreeMap<&'a str, Vec<Listed>>,
}

impl<'a> FoldRank<'a> {
    pub fn new(rows: &'a [serde_json::Value], now: f64) -> Self {
        use crate::record::s;
        let rows: BTreeMap<&str, &serde_json::Map<String, serde_json::Value>> =
            rows.iter().filter_map(|v| v.as_object()).map(|r| (s(r, "id"), r)).collect();
        let mut listed: BTreeMap<&str, Vec<Listed>> = BTreeMap::new();
        for (id, rec) in rows.iter().map(|(i, r)| (*i, *r)) {
            if let Some(project) = feasible(rec, &rows, now) {
                listed.entry(project).or_default().push(Listed {
                    id: id.to_owned(),
                    priority: rec.get("priority").and_then(serde_json::Value::as_str).map(str::to_owned),
                    due: crate::record::f(rec, "due"),
                    listed_at: crate::record::f(rec, "created").unwrap_or(0.0),
                    tip: rec.get("tip").and_then(serde_json::Value::as_str).map(str::to_owned),
                });
            }
        }
        let listed = listed.into_iter().map(|(p, rows)| (p, rank_listed(rows))).collect();
        Self { rows, listed }
    }

    /// The ids a rank over `rows` looks up beside them: each row's `needs` and `blocked_on`, which settle only when the
    /// fold holds them closed. A reader that copies only the open rows copies these too, or a row behind a closed one
    /// reads unsettled.
    pub fn deps(rows: &[serde_json::Value]) -> std::collections::BTreeSet<String> {
        rows.iter().filter_map(|v| v.as_object()).filter_map(deps).flatten().collect()
    }

    /// The rows next up for `seat` across `projects` (the ones a `places.projects` word switches it on for), in rank order.
    pub fn next_up(&self, seat: &str, projects: &[String]) -> Vec<String> {
        rank_for(seat, projects, |p| self.listed.get(p).cloned().unwrap_or_default(), |id| self.row(id), shape_refusal)
    }

    fn row(&self, id: &str) -> Option<RowView> {
        use crate::record::s;
        let rec = self.rows.get(id)?;
        let refs = refs_of(rec).into_iter().map(str::to_owned).collect();
        let placed = crate::verbs::obj(rec, "placed").map(|p| Placed {
            seat: s(p, "seat").to_owned(),
            key: s(p, "key").to_owned(),
            role: s(p, "role").to_owned(),
            state: s(p, "state").to_owned(),
            why: s(p, "why").to_owned(),
            until: crate::record::f(p, "until").unwrap_or(0.0),
            at: crate::record::f(p, "at").unwrap_or(0.0),
        });
        Some(RowView { id: id.to_owned(), refs, placed })
    }
}

fn shape_refusal(seat: &str, id: &str, refs: &[String]) -> Option<String> {
    shape_refusal_of(seat, id, refs, &[])
}

pub(crate) fn shape_refusal_of(seat: &str, id: &str, refs: &[String], strong_families: &[String]) -> Option<String> {
    use crate::places::{NEEDS_STRONG, READER};
    if refs.iter().any(|r| r.strip_prefix(READER) == Some(seat)) {
        return Some(format!("{seat} is {id}'s reader, so not its builder"));
    }
    if !refs.iter().any(|r| r == NEEDS_STRONG) {
        return None;
    }
    let mut strong: Vec<&str> = strong_families.iter().map(|w| w.trim()).filter(|w| !w.is_empty()).collect();
    strong.sort();
    strong.dedup();
    let named = if strong.is_empty() { "none".to_owned() } else { strong.join(", ") };
    Some(format!("{id} needs a strong seat (places.strong_families: {named}); {seat}'s family is UNKNOWN"))
}

fn feasible<'r>(
    rec: &'r serde_json::Map<String, serde_json::Value>,
    rows: &BTreeMap<&str, &serde_json::Map<String, serde_json::Value>>,
    now: f64,
) -> Option<&'r str> {
    use crate::record::s;
    use serde_json::Value;
    let refs = refs_of(rec);
    let open = |r: &serde_json::Map<String, Value>| !matches!(s(r, "state"), "done" | "abandoned");
    if !open(rec) || !refs.contains(&crate::places::LIST_REF) {
        return None;
    }
    let project = crate::verbs::tagged_project(rec)?;
    let holder = refs.iter().find_map(|r| r.strip_prefix(crate::verbs::CLAIM_REF));
    if holder.is_some() && !crate::places::door_claim(rec, holder).is_some_and(|p| crate::places::lapsed(p, now)) {
        return None;
    }
    if crate::verbs::obj(rec, "placed").is_some_and(|p| s(p, "state") == "held" && s(p, "by") != "placer") {
        return None;
    }
    if refs.iter().any(|r| matches!(r.trim(), "needs-person" | "owner-only")) {
        return None;
    }
    let criteria = rec.get("criteria").and_then(Value::as_array).is_some_and(|c| c.iter().any(|c| said(Some(c))));
    if !said(rec.get("next")) || !(criteria || said(rec.get("check")) || said(rec.get("criteria_goal"))) {
        return None;
    }
    let cleared = |b: &Value| b.as_object().is_some_and(|b| {
        let state = b.get("state").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("blocked").to_lowercase();
        matches!(state.as_str(), "clear" | "cleared" | "done" | "resolved")
    });
    if !list(rec, "operation_blockers")?.into_iter().all(cleared) {
        return None;
    }
    if !deps(rec)?.iter().all(|id| rows.get(id.as_str()).is_some_and(|t| !open(t))) {
        return None;
    }
    Some(project)
}

fn said(v: Option<&serde_json::Value>) -> bool {
    use serde_json::Value;
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(t)) => !t.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
    }
}

/// A record's list field: absent, null or falsy is empty; None when it holds something that is not a list.
fn list<'r>(rec: &'r serde_json::Map<String, serde_json::Value>, k: &str) -> Option<Vec<&'r serde_json::Value>> {
    use serde_json::Value;
    match rec.get(k) {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Array(a)) => Some(a.iter().collect()),
        Some(v) if !said(Some(v)) => Some(Vec::new()),
        Some(_) => None,
    }
}

/// The row ids a record's `needs` and `blocked_on` name (an object names its `id`; a number its text), each to be held
/// closed before it is feasible; None when either field is not a list, which blocks.
fn deps(rec: &serde_json::Map<String, serde_json::Value>) -> Option<Vec<String>> {
    let fields = [list(rec, "needs")?, list(rec, "blocked_on")?];
    Some(fields.into_iter().flatten().map(|dep| if dep.is_object() { &dep["id"] } else { dep }).filter(|dep| said(Some(dep)))
        .map(|dep| dep.as_str().map_or_else(|| dep.to_string(), str::to_owned)).collect())
}

fn refs_of(rec: &serde_json::Map<String, serde_json::Value>) -> Vec<&str> {
    rec.get("refs")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect()
}

fn proposal(kind: &str) -> Proposal {
    Proposal {
        kind: kind.into(),
        row: String::new(),
        project: String::new(),
        seats: Vec::new(),
        projects: Vec::new(),
    }
}

fn place(door: &mut impl Door, rid: &str, seat: &str, ctx: &mut Ctx) -> ActOut {
    let got = act(door, "place", rid, ctx, Some(seat), None);
    if got.ok {
        tell(door, &got, ctx);
    }
    got
}

struct Ctx {
    role: String,
    revision: String,
    tag: String,
    acts: Vec<ActOut>,
    undelivered: Vec<String>,
}

fn act(door: &mut impl Door, name: &str, rid: &str, ctx: &mut Ctx, seat: Option<&str>, why: Option<&str>) -> ActOut {
    let why = why.unwrap_or(&ctx.tag);
    let got = door.act(&ActCall {
        act: name,
        id: rid,
        role: &ctx.role,
        revision: &ctx.revision,
        seat,
        why,
    });
    ctx.acts.push(got.clone());
    got
}

/// One placement's tell: its key (stable per placement) and its words.
fn tell_words(rid: &str, placed: &Placed) -> (String, String) {
    let text = format!(
        "[ACT] @{seat} {rid} is placed on you by the placer ({key}, role {role}). Pick it up with `fab task claim {rid}` before {until}, or it lapses and holds nothing; give it back with `fab task place {rid} --release WHY`. `fleet q places --seat {seat}` is the book.",
        seat = placed.seat,
        key = placed.key,
        role = placed.role,
        until = day_hm(placed.until),
    );
    (format!("places/{}@{}", placed.key, placed.at as i64), text)
}

fn tell(door: &mut impl Door, got: &ActOut, ctx: &mut Ctx) {
    if !got.ok {
        return;
    }
    let placed = got.placed.clone().or_else(|| door.row(&got.row).and_then(|r| r.placed));
    let Some(placed) = placed else { return };
    if placed.seat.is_empty() {
        return;
    }
    let (key, text) = tell_words(&got.row, &placed);
    if let Some(Deliver::Undelivered(why)) = door.deliver(&placed.seat, &text, &key) {
        ctx.undelivered.push(format!("{} to {}: {why}", got.row, placed.seat));
    }
}

/// Deliver again one already placed row's tell, by its key, with no act and no claim. `Some` when it reached the
/// seat (a keyed row already sent answers `reused`, which is a delivery); `None` when it did not, said in `undelivered`.
fn retell(door: &mut impl Door, rid: &str, ctx: &mut Ctx) -> Option<String> {
    // The claim may have changed while capacity was being read.
    let placed = mine(door.row(rid).as_ref(), &ctx.tag)?;
    let (key, text) = tell_words(rid, &placed);
    match door.deliver(&placed.seat, &text, &key) {
        None | Some(Deliver::Reused) => Some(format!("delivered to {} on retry", placed.seat)),
        Some(Deliver::Undelivered(why)) => {
            ctx.undelivered.push(format!("{rid} to {}: {why}", placed.seat));
            None
        }
    }
}

fn mine(rec: Option<&RowView>, tag: &str) -> Option<Placed> {
    // As in places::door_claim: a forced claim can replace the holder without
    // rewriting placement history. Its old event must not tell the former seat.
    let rec = rec?;
    let placed = rec.placed.as_ref()?;
    (placed.why == tag && !placed.seat.is_empty()
        && matches!(placed.state.as_str(), "placed" | "picked")
        && held_by(&rec.refs).as_deref() == Some(placed.seat.as_str()))
        .then(|| placed.clone())
}

#[test]
fn a_forced_claim_retires_the_old_events_tell() {
    let tag = "placer sweep/project@1";
    let mut row = RowView {
        id: "r1".into(), refs: vec!["claimed:a".into()],
        placed: Some(Placed {
            seat: "a".into(), key: "k".into(), role: "worker".into(), state: "placed".into(),
            why: tag.into(), until: 200.0, at: 100.0,
        }),
    };
    assert!(mine(Some(&row), tag).is_some());
    row.refs = vec!["claimed:b".into()];
    assert!(mine(Some(&row), tag).is_none());
    row.refs.clear();
    assert!(mine(Some(&row), tag).is_none());
}

fn lapsed(rec: Option<&RowView>, now: f64) -> bool {
    let Some(rec) = rec else { return false };
    let Some(placed) = rec.placed.as_ref() else { return false };
    if !matches!(placed.state.as_str(), "placed" | "picked") {
        return false;
    }
    if held_by(&rec.refs).as_deref() != Some(placed.seat.as_str()) {
        return false;
    }
    placed.until <= now
}

fn held_by(refs: &[String]) -> Option<String> {
    refs.iter().find_map(|r| r.strip_prefix("claimed:").map(str::to_owned))
}

pub fn switched_on(words: &[String]) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
    let (mut on, mut ignored) = (BTreeMap::new(), Vec::new());
    for word in words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        match word.split_once('=') {
            Some((name, rest)) if !name.trim().is_empty() => {
                on.insert(
                    name.trim().to_owned(),
                    rest.trim().split('+').filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                );
            }
            _ => ignored.push(word.to_owned()),
        }
    }
    (on, ignored)
}

fn rank_listed(mut rows: Vec<Listed>) -> Vec<Listed> {
    let ranks = ["P0", "P1", "P2", "P3"];
    rows.sort_by(|a, b| {
        let key = |r: &Listed| {
            let pri = ranks.iter().position(|p| r.priority.as_deref() == Some(*p)).unwrap_or(ranks.len());
            (pri, r.due.is_none(), r.due.unwrap_or(0.0).to_bits(), r.listed_at.to_bits(), r.id.clone())
        };
        key(a).cmp(&key(b))
    });
    rows
}

fn day_hm(epoch: f64) -> String {
    let stamp = crate::clock::iso(epoch);
    if stamp.len() < 16 {
        return stamp;
    }
    format!("{} {}Z", &stamp[5..10], &stamp[11..16])
}

/// The book's header from the settings alone (`fleet q places`): the switch, the role and its brief, and no run count yet
/// (the live count is the mounted placer's own, in the kernel's `places` projection).
pub fn book_header(projects: &[String], role: &str, briefs: &[String], window_s: f64, rows: i64) -> Vec<String> {
    Placer::new().header(&Knobs { projects, role, briefs, window_s, rows })
}
