
use super::*;
use fleetd_chat::fleets::{self, Fleet, Shared};
use fleetd_room::wire::{self, Asked, Http, Line, Place};
use fleetd_room::{Answer, Batch, By, Caller, Op, Refusal, Reply, Signal, Sort, Via};
use std::collections::VecDeque;

/// The largest body: the 64 KB a message may have, written with every sign escaped.
const BODY_MAX: usize = 512 * 1024;
/// How often an open line asks whether whoever opened it is still let in.
const LET_IN_ASKED_EVERY: Duration = Duration::from_secs(1);

/// The lines all Fleets together may have open, and those of one key: there the newest stand, the oldest gives way.
const LINES: usize = 64;
const LINES_EACH: usize = 4;
/// When a line that found no place may come again.
const COME_AGAIN_S: u64 = 5;
/// The signals an open line can still hear.
const SIGNALS: usize = 64;

/// The open lines, beside the streams of his own pages: none takes a place, a connection or a worker of those.
#[derive(Default)]
pub(super) struct Lines {
    /// The oldest first: whose, and whether a newer one of the same took its place. One stands here until its worker is free.
    open: Mutex<Vec<(String, Arc<AtomicBool>)>>,
    /// Listener pool wake callbacks invoked after `place()` releases `open`'s lock so queued connections
    /// immediately receive workers when `lines_open()` grows.
    wakers: Mutex<Vec<(u64, Arc<dyn Fn() + Send + Sync>)>>,
    next_waker_id: std::sync::atomic::AtomicU64,
    /// How many signals there were, and the last of them.
    told: Mutex<(u64, VecDeque<Told>)>,
}

/// Somebody typed, or was here: held in memory alone, for who may hear it.
struct Told { n: u64, project: String, room: String, from: Caller, what: Signal, to: Vec<(Sort, String)> }

struct LinePlace<'a> { lines: &'a Lines, over: Arc<AtomicBool> }
impl Drop for LinePlace<'_> { fn drop(&mut self) { lock(&self.lines.open).retain(|(_, over)| !Arc::ptr_eq(over, &self.over)); } }

fn lock<T>(held: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { held.lock().unwrap_or_else(|p| p.into_inner()) }

impl Lines {
    /// None when all places of the Fleets are taken, or when too many of this one's older lines have yet to end.
    fn place(&self, who: &Who) -> Option<LinePlace<'_>> {
        let (whose, full) = match who { Who::Fleet(fleet) => (format!("{} {}", fleet.id, fleet.project), LINES), Who::Owner(session, _) => (session.clone(), usize::MAX) };
        let mut open = lock(&self.open);
        let mine: Vec<&Arc<AtomicBool>> = open.iter().filter(|(of, _)| *of == whose).map(|(_, over)| over).collect();
        if open.len() >= full || mine.len() >= 2 * LINES_EACH { return None; }
        let stand: Vec<_> = mine.into_iter().filter(|over| !over.load(Ordering::SeqCst)).collect();
        if stand.len() >= LINES_EACH { stand[0].store(true, Ordering::SeqCst); }
        let over = Arc::<AtomicBool>::default();
        open.push((whose, Arc::clone(&over)));
        Some(LinePlace { lines: self, over })
    }

    /// The same again from the same one takes the place of the one before, so nobody pushes out what others say.
    fn tell(&self, project: &str, room: &str, from: &Caller, what: Signal, to: &[(Sort, String)]) {
        let mut told = lock(&self.told);
        told.0 += 1;
        let new = Told { n: told.0, project: project.to_owned(), room: room.to_owned(), from: from.clone(), what, to: to.to_vec() };
        told.1.retain(|t| (&t.project, &t.room, t.from.sort, &t.from.id, t.what) != (&new.project, &new.room, from.sort, &from.id, what));
        if told.1.len() >= SIGNALS { told.1.pop_front(); }
        told.1.push_back(new);
    }

    /// What this line hears of the signals after number `heard`.
    fn heard(&self, open: &OpenLine, heard: &mut u64) -> String {
        let told = lock(&self.told);
        let new = told.1.iter().filter(|t| t.n > *heard && open.projects.contains(&t.project));
        let said = new.filter_map(|t| open.line.signal(&t.room, &t.from, t.what, &t.to)).collect();
        *heard = told.0;
        said
    }
}

/// Who asks, and by what it is known while its line is open.
enum Who {
    Fleet(Fleet),
    /// The token of his session, and the device it is bound to.
    Owner(String, Option<String>),
}

pub(super) struct OpenLine {
    who: Who,
    projects: Vec<String>,
    line: Line,
}

fn answer(said: wire::Http) -> Dispatch { Dispatch::Response(HttpResponse::json(said.status, said.body)) }
fn refuse(why: Refusal) -> Dispatch { answer(wire::refuse(&why)) }
/// A newer Fleet keeps the project: the refusal of its rules, with the sentence beside it.
fn refuse_newer(why: String) -> Dispatch {
    let mut said = wire::refuse(&Refusal::NewerRules);
    said.body["why"] = why.into();
    answer(said)
}
/// The sentence of `project` when this is what its refusal is about.
fn newer(shared: &Shared, project: &str, said: &Reply) -> Option<String> {
    matches!(said, Reply::Said(Answer::No(Refusal::NewerRules))).then(|| shared.home.shut(project)).flatten()
}
/// The home or the book of Fleets did not answer: nothing is known to be taken, and the same request may come again.
fn failed(why: &str) -> Dispatch {
    eprintln!("console: a shared room did not answer: {why}");
    Dispatch::Response(HttpResponse::json(503, serde_json::json!({"error": "not_taken"})))
}

impl Console {
    /// Bind the shared rooms, to the Chat page and to On You too; without them no address under `/v1/` is there.
    pub fn with_shared(mut self, shared: Option<Arc<Shared>>) -> Self {
        if let Some(shared) = &shared {
            let rooms = Arc::new(crate::chat::shared::Rooms::new(Arc::clone(shared)));
            if let Some(chat) = &self.chat { chat.bind_shared(Arc::clone(&rooms)); }
            if let Some(decisions) = &self.decisions { decisions.bind_shared(rooms); }
        }
        self.shared = shared;
        self
    }

    /// How many lines are open under `/v1/` now, with those that have yet to end.
    pub(crate) fn lines_open(&self) -> usize { lock(&self.lines.open).len() }

    /// Register a listener pool wake callback invoked whenever `lines_open()` grows.
    /// Returns a registration id to remove via [`Self::unregister_line_waker`] on listener shutdown.
    pub(crate) fn register_line_waker(&self, wake: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let id = self.lines.next_waker_id.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.lines.wakers).push((id, wake));
        id
    }

    pub(crate) fn unregister_line_waker(&self, id: u64) {
        lock(&self.lines.wakers).retain(|(entry_id, _)| *entry_id != id);
    }

    fn wake_line_pools(&self) {
        // Clone callbacks out before invoking so `lines.wakers` is never held across pool `queue.0`.
        let wakers: Vec<Arc<dyn Fn() + Send + Sync>> = lock(&self.lines.wakers).iter().map(|(_, w)| Arc::clone(w)).collect();
        for wake in wakers {
            wake();
        }
    }

    /// The answer to an address under `/v1/`; none for every other one, and for all while no room is shared.
    pub(super) fn shared_door<S: Read>(&self, request: &HttpRequest, body: &mut S, listener: ListenerKind, peer: IpAddr, device: Option<&OwnerDevice>) -> Option<Dispatch> {
        let shared = self.shared.as_deref().filter(|s| request.target.starts_with("/v1/") && !s.home.projects().is_empty())?;
        let (who, caller) = match self.who_asks(shared, request, listener, peer, device) {
            Ok(known) => known,
            Err(refused) => {
                drain_content_length(body, request, self.settings.max_request_bytes);
                return Some(refused);
            }
        };
        let mut words = String::new();
        if request.method == "POST" {
            let size = request.header("content-length").and_then(|n| n.parse::<usize>().ok()).filter(|n| *n <= BODY_MAX);
            let read = size.is_some_and(|n| Read::take(&mut *body, n as u64).read_to_string(&mut words).is_ok_and(|got| got == n));
            if !read { return Some(refuse(Refusal::Bad("the body is JSON, with its length, and at most 512 KB".into()))); }
            // The words may come slowly, and whoever brings them may be out by now.
            if !self.let_in(shared, &who) { return Some(refuse(Refusal::SignIn)); }
        }
        Some(self.shared_answer(shared, request, &words, who, &caller).unwrap_or_else(|why| failed(&why)))
    }

    /// A token is a Fleet's and never the owner's; a session is the owner's and never a Fleet's. Who brings both is neither.
    fn who_asks(&self, shared: &Shared, request: &HttpRequest, listener: ListenerKind, peer: IpAddr, device: Option<&OwnerDevice>) -> Result<(Who, Caller), Dispatch> {
        let session = cookie_value(request.header("cookie"), "fleet_owner");
        if let Some(auth) = request.header("authorization") {
            if !session.is_empty() { return Err(refuse(Refusal::Bad("a token or the owner's session, not both".into()))); }
            let token = auth.split_once(' ').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")).map_or("", |(_, token)| token.trim());
            let fleet = shared.fleet(token).map_err(|why| failed(&why))?.ok_or_else(|| refuse(Refusal::SignIn))?;
            let id = &fleet.id;
            let caller = Caller { id: id.clone(), name: id.clone(), sort: Sort::Fleet, by: By::Key, via: Via::Fleet, caller: Some(id.clone()), visit: fleet.visit.clone() };
            return Ok((Who::Fleet(fleet), caller));
        }
        let who = Who::Owner(session, device.map(|d| d.binding.clone()));
        // A window he approved reads his pages; it does not speak for him here.
        let on_hub = listener == ListenerKind::Loopback && is_loopback_peer(peer);
        let his = request.header("x-fleet-window").is_none() && (on_hub || device.is_some() || listener == ListenerKind::Lan);
        if !his || !self.let_in(shared, &who) { return Err(refuse(Refusal::SignIn)); }
        if request.method != "GET" {
            let refused = if on_hub { self.write_refusal(request, peer, Some(To::Chat)) }
                else if device.is_some_and(|d| self.device_write_no_renew(request, d, listener, Some(To::Chat))) { None }
                else { Some("Sign in on an enrolled owner device and reload.") };
            if let Some(why) = refused { return Err(Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error": why, "code": "not_the_owners_page"})))); }
        }
        let name = self.chat.as_ref().map_or_else(|| fleets::OWNER.to_owned(), |chat| chat.owner_name());
        Ok((who, if device.is_some() { fleets::owner(name) } else { fleets::owner_unproven(name) }))
    }

    /// Whether this one is still let in, just as it was. A Fleet with a new token comes again by itself.
    fn let_in(&self, shared: &Shared, who: &Who) -> bool {
        match who {
            Who::Fleet(fleet) => shared.entry(fleet).is_ok_and(|now| now.as_ref() == Some(fleet)),
            Who::Owner(session, device) => holds(self.session(session, device.as_deref()).ok().flatten().as_ref(), Some(To::Chat)),
        }
    }

    /// The end of the line of one who is let in no more: it says so, unless the book that would say it does not read.
    fn turned_away<S: Write>(shared: &Shared, who: &Who, line: &mut Line, project: &str, stream: &mut S) -> io::Result<()> {
        let gone = matches!(who, Who::Owner(..)) || matches!(who, Who::Fleet(fleet) if shared.entry(fleet) == Ok(None));
        if gone { stream.write_all(line.frames(project, &Batch::Ended).send.as_bytes())?; }
        stream.flush()
    }

    fn shared_answer(&self, shared: &Shared, request: &HttpRequest, words: &str, who: Who, caller: &Caller) -> Result<Dispatch, String> {
        if request.method == "GET" && request.target == "/v1/fleet/move" {
            let Who::Fleet(fleet) = &who else { return Ok(refuse(Refusal::NotFound)) };
            return Ok(match shared.move_poll(fleet, request.header("fleet-follow"))? {
                Some(body) => answer(Http { status: 200, body }),
                None => refuse(Refusal::NotFound),
            });
        }
        let asked = match wire::read(&request.method, &request.target, request.header("fleet-core"), words, caller) {
            Ok(asked) => asked,
            Err(why) => return Ok(refuse(why)),
        };
        let mut projects = match &who {
            Who::Fleet(fleet) => vec![fleet.project.clone()],
            Who::Owner(..) => shared.home.projects(),
        };
        let (mut answers, mut shut) = (vec![], None);
        match &asked {
            Asked::Line(place) => {
                let mut open = vec![];
                for project in projects {
                    let line = Line::open(caller.clone(), place.clone(), std::slice::from_ref(&project));
                    let said = shared.ask(&project, caller, line.op(&project))?;
                    shut = shut.or_else(|| newer(shared, &project, &said));
                    if !matches!(said, Reply::Said(Answer::Batch(Batch::Ended) | Answer::No(_))) { open.push(project); }
                    if matches!(place, Place::Room(..)) && !open.is_empty() { break; }
                }
                if open.is_empty() { return Ok(shut.map_or_else(|| refuse(Refusal::NotFound), refuse_newer)); }
                return Ok(Dispatch::Line(Box::new(OpenLine { who, line: Line::open(caller.clone(), place.clone(), &open), projects: open })));
            }
            Asked::Agents { agents, machine } => {
                let Who::Fleet(fleet) = &who else { return Ok(refuse(Refusal::NotFound)) };
                return Ok(match shared.name_agents(fleet, caller, agents, machine.as_deref())? {
                    Ok(view) => answer(Http { status: 200, body: serde_json::to_value(view).map_err(|e| e.to_string())? }),
                    Err(why) => match shared.home.shut(&fleet.project) {
                        Some(said) if why == Refusal::NewerRules => refuse_newer(said),
                        _ => refuse(why),
                    },
                });
            }
            Asked::Project { project, .. } => projects.retain(|p| p == project),
            Asked::Home | Asked::Feed { .. } | Asked::Room { .. } => {}
        }
        // What a rule keeps for a word he typed is told him; who asks for a project nobody has hears what everybody does.
        let on_his_device = matches!(asked, Asked::Project { .. }) && !projects.is_empty() && request.method == "POST" && (caller.sort, caller.by) == (Sort::Person, By::Key);
        for project in projects {
            let Some(op) = asked.op(&project) else { continue };
            let said = shared.ask(&project, caller, op)?;
            // A room is in one of the projects, and the others say what they say of a room nobody has.
            if matches!(said, Reply::Said(Answer::No(Refusal::NotFound))) { continue; }
            // So is one a newer Fleet keeps, while another project may still answer.
            if let Some(why) = newer(shared, &project, &said) {
                shut = Some(why);
                continue;
            }
            answers.push((project, said));
            if matches!(asked, Asked::Room { .. }) { break; }
        }
        if let (Asked::Room { room, op: Op::Signal { what, .. } }, Some((project, Reply::Said(Answer::Signal { to })))) = (&asked, answers.first()) {
            self.lines.tell(project, room, caller, *what, to);
        }
        if let Some(why) = shut.filter(|_| answers.is_empty()) { return Ok(refuse_newer(why)); }
        Ok(match asked {
            _ if on_his_device && answers.is_empty() => refuse(Refusal::Bad(crate::chat::shared::HIS_DEVICE.into())),
            Asked::Room { .. } | Asked::Project { .. } if answers.is_empty() => refuse(Refusal::NotFound),
            _ => {
                let when = |ms: u64| fleetd_infra::time::epoch_ts((ms / 1000) as i64);
                let mut said = wire::with_not_called(wire::reply(&asked, caller, &answers), &answers, &when);
                // A room's page here is called by the room alone.
                if matches!(asked, Asked::Home) {
                    said.body["page"] = "/chat/{room}".into();
                    // To a Fleet: with this word it believes the `only` of each room, which the rules name to it. The word is kept
                    // here: whom a joined Fleet has rung is no person this home knows, so nobody is rung for him a second time.
                    if matches!(who, Who::Fleet(_)) { said.body["reads_marks"] = serde_json::json!(["rung"]); }
                    // A Fleet's token opens one project. The rooms are read without this too.
                    let machines = match &who { Who::Fleet(fleet) => shared.machines(fleet).unwrap_or_else(|why| { eprintln!("console: no computers are shown to {}: {why}", fleet.id); vec![] }), Who::Owner(..) => vec![] };
                    if let Some(project) = said.body["projects"].get_mut(0).filter(|_| !machines.is_empty()) { project["machines"] = serde_json::json!(machines); }
                }
                answer(said)
            },
        })
    }

    /// An open line: what each of its projects has for it, then again after the home's next commit. It ends when its reader has
    /// left, is no longer let in, has given way to a newer one of its own, or after `console.stream_hold_s`, as every stream of this console; its place says where to go on.
    pub(super) fn serve_line<S: Write>(&self, stream: &mut S, mut open: OpenLine, closing: &AtomicBool, conn: crate::listen::ConnGuard) -> io::Result<()> {
        let Some(shared) = self.shared.as_deref() else { return Ok(()) };
        let mut heard = lock(&self.lines.told).0;
        let Some(place) = self.lines.place(&open.who) else {
            let mut full = HttpResponse::json(503, serde_json::json!({"error": "no_place", "retry_after_ms": COME_AGAIN_S * 1000}));
            full.extra_headers = format!("Retry-After: {COME_AGAIN_S}\r\n");
            return write_http_response(stream, full, false);
        };
        drop(conn);
        // `lines.open` lock is already released by `place()`; wake listener pools so any queued
        // connection immediately gets a worker under the expanded `max_workers()` budget.
        self.wake_line_pools();
        super::wire::stream_head(stream)?;
        let poll = Duration::from_millis(self.settings.stream_poll_ms.max(10));
        let until = Instant::now() + fleetd_infra::time::safe_duration_secs(self.settings.stream_hold_s.max(1) as f64);
        let (mut spoke, mut looked, mut seen) = (Instant::now(), Instant::now(), None);
        while Instant::now() < until && !closing.load(Ordering::SeqCst) && !place.over.load(Ordering::SeqCst) {
            // Read before the rows: what is committed meanwhile is asked for once more.
            let change = shared.home.change();
            let news = seen != Some(change);
            // A visit ends at its moment, not at the next look.
            let over = matches!(&open.who, Who::Fleet(fleet) if fleet.over());
            if news || over || looked.elapsed() >= LET_IN_ASKED_EVERY {
                looked = Instant::now();
                if !self.let_in(shared, &open.who) {
                    return Self::turned_away(shared, &open.who, &mut open.line, &open.projects[0], stream);
                }
            }
            if news {
                seen = Some(change);
                for project in &open.projects {
                    let Ok(Reply::Said(Answer::Batch(batch))) = shared.ask(project, &open.line.caller, open.line.op(project)) else {
                        // What he is let in to may have changed since he was looked at.
                        if self.let_in(shared, &open.who) { return Ok(()); }
                        return Self::turned_away(shared, &open.who, &mut open.line, project, stream);
                    };
                    let frames = open.line.frames(project, &batch);
                    if !frames.send.is_empty() {
                        stream.write_all(frames.send.as_bytes())?;
                        stream.flush()?;
                        spoke = Instant::now();
                    }
                    if frames.end { return Ok(()); }
                    if frames.more { seen = None; }
                }
                if seen.is_none() { continue; }
            }
            let said = self.lines.heard(&open, &mut heard);
            if !said.is_empty() {
                stream.write_all(said.as_bytes())?;
                stream.flush()?;
                spoke = Instant::now();
            }
            if spoke.elapsed() >= Duration::from_millis(wire::BEAT_MS) {
                stream.write_all(wire::BEAT.as_bytes())?;
                stream.flush()?;
                spoke = Instant::now();
            }
            thread::sleep(poll);
        }
        Ok(())
    }
}
