//! Duty 9 (`fleetd-chat`) on the front's shared [`Duty`] seam (`fleetd_infra::duty`).
//!
//! Serves only the Duty 9 routes backed by complete native implementations; all other Duty 9
//! routes remain `not_implemented` in `ledger/routes-duty1.jsonl` until their native handlers land.

use crate::error::ChatError;
use crate::nativejoin::{roster_write, RosterAuthority, RosterWrite};
use crate::readop::{self, Reader};
use crate::roster;
use crate::rotate_flush;
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore};
use crate::wait::WakePlane;
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The Duty 9 ops answered natively by [`ChatDuty`].
/// `ledger/routes-duty1.jsonl` marks exactly these rows `"serve":"duty"`.
pub const SERVED_OPS: &[&str] = &[
    "chat.ack",
    "chat.activity",
    "chat.caught_up",
    "chat.delivered",
    "chat.disown",
    "chat.index",
    "chat.join",
    "chat.log_flush",
    "chat.meld",
    "chat.pending",
    "chat.post",
    "chat.post_prepare",
    "chat.react",
    "chat.read",
    "chat.redact",
    "chat.rename",
    "chat.restore_journal",
    "chat.rooms",
    "chat.rows",
    "chat.rung",
    "chat.search",
    "chat.seat_day",
    "chat.transport",
    "chat.verify",
    "chat.wait",
    "chat.wait_carry",
    "chat.wait_down",
    "machine.key.rotate",
    "meld.agreement",
    "meld.block",
    "meld.signer",
];

/// Duty 9 on the front's seam, serving the chat store at `chat_dir` with keys/journal under `global`.
pub struct ChatDuty {
    pub store: ChatStore,
    pub(crate) wake: Arc<WakePlane>,
    pub(crate) watch: OnceLock<crate::wake::RoomWatch>,
    pub(crate) root: PathBuf,
    pub(crate) settings: Settings,
    /// `fleet beacons`: the seat-reachability census, once the front binds duty 2's reads ([`ChatDuty::with_census`]).
    pub(crate) census: Option<crate::beaconcensus::Beacons>,
    /// `fleet chat retire-rooms`: bound by `fleetd-front` to duty 13's gc loop ([`ChatDuty::with_retire_rooms`]).
    pub(crate) retire_rooms: Option<crate::chat_verbs::RetireRoomsFn>,
    /// `fleet room`: the shared rooms and who may come to them; none while `chat.shared_rooms` is empty.
    pub(crate) shared: Option<Arc<crate::fleets::Shared>>,
    pub(crate) questions: OnceLock<crate::postop::Questions>,
    pub(crate) elsewhere: OnceLock<crate::postop::Elsewhere>,
    /// `fleet room join`, `leave`, `knows` and `forgets`: the front's, which knows the projects, the vault and the lines out.
    pub(crate) joins: Option<JoinsFn>,
    /// The room outbox's drain (crate::outbox), started by [`Duty::serving`] when `<root>/outbox.json` exists.
    outbox: OnceLock<crate::outbox::Watch>,
    pub(crate) pane: Option<Arc<dyn crate::beaconpass::PaneSide + Send + Sync>>,
    pub(crate) rows: Option<Arc<crate::whose::RowReader>>,
}

/// Answers `fleet room join` and `leave` for a call; the words begin with the verb.
pub type JoinsFn = Arc<dyn Fn(&Call<'_>, &[String]) -> CliAnswer + Send + Sync>;

/// The `cli.run` verbs duty 9 answers (`ledger/rows.jsonl` `09-chat-melds`).
pub const VERBS: &[&str] = &[
    "beacons",
    "chat claims",
    "chat council",
    "chat council-abort",
    "chat council-status",
    "chat log-flush",
    "chat machine-key",
    "chat restore-journal",
    "chat retire-rooms",
    "chat reveal",
    "chat roster",
    "chat seats",
    "chat standup",
    "chat verdict",
    "room",
];

impl Drop for ChatDuty {
    fn drop(&mut self) {
        if let Some(outbox) = self.outbox.get() {
            outbox.stop();
        }
        crate::rotate::settle();
    }
}

impl ChatDuty {
    fn build(chat_dir: &Path, root: &Path) -> Self {
        Self {
            store: ChatStore::new(chat_dir, root),
            wake: {
                let wake = Arc::new(WakePlane::new());
                let held = Arc::downgrade(&wake);
                fleetd_infra::heap::every_pass(move || held.upgrade().map(|wake| wake.sweep_idle()));
                wake
            },
            watch: OnceLock::new(),
            root: root.to_path_buf(),
            settings: Settings::new(root),
            census: None,
            retire_rooms: None,
            shared: None,
            questions: OnceLock::new(),
            elsewhere: OnceLock::new(),
            joins: None,
            outbox: OnceLock::new(),
            pane: None,
            rows: None,
        }
    }

    pub fn new(chat_dir: &Path, root: &Path) -> Self {
        Self::build(chat_dir, root)
    }

    /// Bind the task record for the post door's whose-area line ([`crate::whose`]).
    pub fn with_rows(mut self, rows: Arc<crate::whose::RowReader>) -> Self {
        self.rows = Some(rows);
        self
    }

    /// Bind the shared rooms for `fleet room` ([`crate::fleets`]).
    pub fn with_shared(mut self, shared: Option<Arc<crate::fleets::Shared>>) -> Self {
        self.shared = shared;
        self
    }

    /// Bind the front's `fleet room join` and `leave`.
    pub fn with_joins(mut self, joins: JoinsFn) -> Self {
        self.joins = Some(joins);
        self
    }

    /// The shared rooms as the console's door serves them.
    pub fn shared(&self) -> Option<Arc<crate::fleets::Shared>> {
        self.shared.clone()
    }

    /// Bind what the lines to rooms elsewhere wait for, for the post door ([`crate::postop::Questions`]).
    pub fn bind_questions(&self, questions: crate::postop::Questions) {
        let _ = self.questions.set(questions);
    }

    /// Bind the rooms of other homes that the lines joined, for the post door ([`crate::postop::Elsewhere`]).
    pub fn bind_elsewhere(&self, elsewhere: crate::postop::Elsewhere) {
        let _ = self.elsewhere.set(elsewhere);
    }

    /// Bind Duty 13's `retire-rooms` step so Duty 9 serves `fleet chat retire-rooms`.
    pub fn with_retire_rooms(mut self, f: crate::chat_verbs::RetireRoomsFn) -> Self {
        self.retire_rooms = Some(f);
        self
    }

    /// Override the directory `settings.json` is read from (the estate's `_global` directory when `root`
    /// is `<global>/fleetd-front`), updating the store, duty settings and any already-bound census together.
    pub fn with_settings_root(mut self, settings_root: &Path) -> Self {
        self.store = self.store.clone().with_settings_root(settings_root);
        self.settings = Settings::new(settings_root);
        if let Some(census) = self.census.as_mut() { census.set_settings(self.store.clone(), self.settings.clone()); }
        self
    }

    /// Both roster doors use this front's one dispatch fold. No seat or chat duty is retained by the reader.
    pub fn bind_review_view(&self, seats: &fleetd_seats::SeatsDuty, rows: Arc<crate::meld::review::ReadRows>, holds: Arc<crate::meld::review::Holds>) {
        let (store, settings) = (self.store.clone(), self.settings.clone());
        seats.bind_review_view(Arc::new(move |duty, call, args| {
            crate::chat_read::serve_review(&store, &settings, duty, call, args, rows.as_ref(), holds.as_ref())
        }));
    }

    /// Bind the road of Fleet's own lines through an agent's inbox wait (`wait/hand.rs`).
    pub fn bind_wait_door(&self, seats: &fleetd_seats::SeatsDuty) {
        let (store, wake) = (self.store.clone(), Arc::clone(&self.wake));
        seats.bind_wait_door(Arc::new(move |seat, line| wake.hand_line(&store, seat, line)));
    }

    pub fn bind_expert_chat(&self, seats: &fleetd_seats::SeatsDuty) {
        let (post_store, post_wake) = (self.store.clone(), Arc::clone(&self.wake));
        let poster: fleetd_seats::experts::ExpertAskPoster = Arc::new(move |target, asker, ask_id, text| {
            if asker.trim().is_empty() { return Err(fleetd_seats::experts::UNNAMED_CALLER.to_owned()); }
            let seed = crate::agreement::load_machine_seed(&post_store).map_err(|e| format!("the machine key does not read: {e}"))?;
            let opts = crate::post::machine_options("bones", seed.as_ref(), Some(&format!("expert-ask:{ask_id}")), None).map_err(|e| e.to_string())?;
            let (room, stored) = crate::post::dm(&post_store, target, "bones", text, &opts).map_err(|e| e.to_string())?;
            post_wake.notify_room(&room);
            Ok(fleetd_seats::experts::ExpertPosted { row_id: stored.id.unwrap_or_default(), room })
        });
        let (store, settings) = (self.store.clone(), self.settings.clone());
        let reader: fleetd_seats::experts::ExpertReplyReader = Arc::new(move |q| {
            let caller = q.caller.trim();
            if caller.is_empty() { return Err(fleetd_seats::experts::UNNAMED_CALLER.to_owned()); }
            let is_owner = caller.eq_ignore_ascii_case("owner") || crate::postop::owner_names(&settings).iter().any(|o| o.eq_ignore_ascii_case(caller));
            let auth = readop::AuthorizedSeat::for_seat(&store, caller, q.read_any_lane || is_owner);
            let target_aliases = roster::aliases_for(&store, q.target);
            let asker_aliases = (!q.asker.is_empty()).then(|| roster::aliases_for(&store, q.asker));
            let party = auth.read_any_lane || target_aliases.iter().chain(asker_aliases.iter().flatten())
                .any(|a| auth.aliases.iter().any(|c| crate::names::recipient_matches(c, a)));
            if !party { return Err(format!("ask {} is a private ask between other agents; nothing read", q.ask_id)); }
            let to_reply = |r: &crate::render::Row, fallback_id: &str| fleetd_seats::experts::ExpertReply {
                row_id: r.get("id").and_then(Value::as_str).unwrap_or(fallback_id).to_owned(),
                from: r.get("from").and_then(Value::as_str).unwrap_or("").to_owned(),
                ts: r.get("ts").and_then(Value::as_str).unwrap_or("").to_owned(),
                text: r.get("text").and_then(Value::as_str).unwrap_or("").to_owned(),
            };
            let mut lanes = vec![q.room.to_owned()];
            if !q.asker.is_empty() {
                if let Ok(r) = store.resolve_dm_target(&dm_room(q.asker)) { if !lanes.contains(&r) { lanes.push(r); } }
                for a in asker_aliases.iter().flatten() {
                    for t in &target_aliases {
                        let pair = crate::meld::standing::room_for(a, t);
                        if !lanes.contains(&pair) { lanes.push(pair); }
                    }
                }
            }
            for lane in &lanes {
                if let Some(hit) = crate::rows::read_checked_render(&store, lane).rows.iter().rev().find(|r| {
                    r.get("id").and_then(Value::as_str) != Some(q.row_id) && readop::is_dm_sender(&target_aliases, r)
                        && (r.get("reply_to").and_then(Value::as_str) == Some(q.row_id)
                            || r.get("text").and_then(Value::as_str).is_some_and(|t| (!q.ask_id.is_empty() && t.contains(q.ask_id)) || (!q.row_id.is_empty() && t.contains(q.row_id))))
                }) { return Ok(Some(to_reply(hit, ""))); }
            }
            for act in crate::pending::ack_acts(&store, q.room).0.iter().rev() {
                if act.get("ackstate").and_then(Value::as_str) != Some("done") || !readop::is_dm_sender(&target_aliases, act)
                    || !crate::render::ack_ids(act).iter().any(|id| id == q.row_id) { continue; }
                if let Some(rid) = act.get("evidence").and_then(|e| e.get("reply")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    if let Some((rroom, rrow)) = crate::locate::row_by_id_for_seat(&store, rid, caller) {
                        if readop::dm_row_party_allowed(&store, &auth.dm_lanes, Some(&auth.aliases), &rroom, &rrow, auth.read_any_lane) {
                            return Ok(Some(to_reply(&rrow, rid)));
                        }
                    }
                }
                if act.get("text").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
                    return Ok(Some(to_reply(act, q.row_id)));
                }
            }
            Ok(None)
        });
        seats.bind_expert_chat(poster, reader);
    }

    /// The same duty with `fleet beacons` served: the census over this store, duty 2's reads through `seats`, registry
    /// pids proved under `proc_root`, and this duty's own wait plane as a wake path.
    pub fn with_census(mut self, seats: Arc<dyn crate::beaconcensus::SeatSide>, proc_root: &Path) -> Self {
        let census = crate::beaconcensus::Beacons::new(self.store.clone(), self.settings.clone(), seats, proc_root)
            .with_plane(Arc::clone(&self.wake));
        self.census = Some(census);
        self
    }

    /// The same duty with the post door typing a pane seat's read into its pane at post time, through `side` and the
    /// bound census's waker (the once-per-row ledger and pane cooldown the beacon pass shares).
    pub fn with_pane(mut self, side: Arc<dyn crate::beaconpass::PaneSide + Send + Sync>) -> Self {
        self.pane = Some(side);
        self
    }

    /// One attended beacon pass fleet-wide (`fleet beacons --post` on fleetd's clock, crate::beaconpass), typing each seat
    /// with no live beacon its way back through `side`; None when this duty serves no census. Its census rows are what the
    /// pass's DEAF wake reads (crate::deafwake).
    pub fn beacon_post(&self, side: &dyn crate::beaconpass::PaneSide) -> Option<crate::beaconpass::Posted> {
        Some(self.census.as_ref()?.post(None, Some(side)))
    }

    /// Is a wake held at an agent's window ([`crate::beaconcensus::Beacons::wakes_held`])?
    pub fn wakes_held(&self) -> bool {
        self.census.as_ref().is_some_and(crate::beaconcensus::Beacons::wakes_held)
    }

    /// The held wakes, offered again through `side` ([`crate::beaconcensus::Beacons::offer_held`]).
    pub fn offer_held(&self, side: &dyn crate::beaconpass::PaneSide) -> Vec<String> {
        self.census.as_ref().map(|census| census.offer_held(side)).unwrap_or_default()
    }

    /// Row `id` of `room` waits for an answer of `seat`, and it did not come through the post door: rings as that door does.
    /// `new` when the row was written just now, `asked` when that was. A seat only its pane wakes is asked again in each new run
    /// of its program, and a few times while it does not answer.
    pub fn ring(&self, seat: &str, room: &str, id: &str, asked: f64, new: bool) {
        if new {
            self.wake.notify_room(room);
        }
        if let (Some(census), Some(side)) = (&self.census, &self.pane) {
            census.ring(side.as_ref(), seat, room, id, asked);
        }
    }

    /// Ring from now on for what a person says in this process by another way than the post door: on the console's pages, by its
    /// voice, over a line. A program's own row waits for the beacon pass, which types the newest one. Typing into a pane takes
    /// seconds, so a thread of its own does it, and nobody who sends a message waits for it.
    pub fn bind_written(self: &Arc<Self>) {
        let (told, rows) = std::sync::mpsc::channel::<(String, Map<String, Value>)>();
        let duty = Arc::downgrade(self);
        let ringing = std::thread::Builder::new().name("fleetd-chat-ring".into()).spawn(move || {
            for (room, row) in rows {
                let Some(duty) = duty.upgrade() else { return };
                duty.ring_written(&room, row);
            }
        });
        if let Err(why) = ringing {
            eprintln!("fleetd-chat: a message from the console waits for the next beacon pass: {why}");
            return;
        }
        crate::store::ring_for(&self.store.chat_dir, move |room, row| {
            let Ok(Value::Object(row)) = serde_json::to_value(row) else { return };
            let machine = row.get("from").and_then(Value::as_str).is_some_and(crate::store::is_machine);
            if !machine || crate::post::pressed_here(&row) { let _ = told.send((room.to_owned(), row)); }
        });
    }

    /// What the post door does once a row stands: a wait that is parked rings, and an agent only its pane wakes is typed its read,
    /// by the same waker and under the same rules. A record that wakes nobody stays one.
    fn ring_written(&self, room: &str, mut row: Map<String, Value>) {
        self.wake.notify_room(room);
        if crate::render::truthy(row.get("ambient")) || crate::render::truthy(row.get("react")) { return; }
        // The post door stamps whom a row calls; such a writer's row says it in its words, and a reply in whom it answers.
        if !row.contains_key("addressees") && !crate::render::truthy(row.get("dm")) {
            let (roster, failed) = roster::roster_checked_shared(&self.store);
            let answers: Vec<String> = row.get("rfrom").and_then(Value::as_str).map(str::to_owned).into_iter().collect();
            let heard = fleetd_infra::chat_lead::heard(&row).unwrap_or("");
            let calls = crate::postop::Poster::addressee_caps(&self.store, heard, &answers, &roster, failed);
            row.insert("addressees".into(), Value::Array(calls));
        }
        let settings = self.settings.snapshot();
        let me = crate::postop::Caller { name: row.get("from").and_then(Value::as_str).unwrap_or("").to_owned(), public_key_hex: String::new(), principal_id: None, project_id: None };
        crate::postop::Poster::new(&self.store, &settings, &self.wake, me)
            .with_seats(self.census.as_ref().map(|c| &**c.seats()))
            .with_pane(self.census.as_ref().zip(self.pane.as_deref()))
            .wake_notes(&row, Some(room));
    }

    /// The beacon keeper asked for one seat ([`crate::beaconcensus::Beacons::rearm_one`]); None when this duty serves no
    /// census.
    pub fn beacon_rearm_one(&self, seat: &str, side: &dyn crate::beaconpass::PaneSide) -> Option<(bool, String)> {
        Some(self.census.as_ref()?.rearm_one(seat, side))
    }

    /// Fresh held `/proc` census from the last `census.walk`, without triggering a new walk (`None` if absent/stale).
    pub fn cached_seat_census(&self, seat: &str) -> Option<Arc<fleetd_seats::census::Census>> {
        self.census.as_ref()?.seats().cached_census_for(seat)
    }

    /// Duty 2's seat side the bound census reads (the meeting-stall wake's reach check binds the same one); None when
    /// this duty serves no census.
    pub fn seat_side(&self) -> Option<Arc<dyn crate::beaconcensus::SeatSide>> {
        self.census.as_ref().map(|c| Arc::clone(c.seats()))
    }

    pub fn room_watch(&self) -> &crate::wake::RoomWatch {
        self.watch.get_or_init(|| {
            let w = crate::wake::RoomWatch::new(
                &self.store.chat_dir,
                Arc::new(crate::wake::PlaneSink(Arc::clone(&self.wake))),
            );
            if !w.start() {
                if let Some(why) = w.watch_why() {
                    eprintln!("fleetd-chat: room watch unavailable, falling back to polling: {why}");
                }
            }
            w
        })
    }

    pub fn wake(&self) -> &Arc<WakePlane> {
        &self.wake
    }

    pub(crate) fn reader<'a>(&'a self, call: &Call<'_>, seat: &'a str) -> Reader<'a> {
        Reader { store: &self.store, settings: &self.settings, seat, root: &self.root, only_reads: crate::duty_ops::caller_only_reads(call) }
    }

    pub fn store(&self) -> &ChatStore {
        &self.store
    }

    /// The store as this call sees it: whether it is the seat's own run, from its process's environment as the front read
    /// it ([`crate::delivery::OWN_CALL`]). Every op that asks `delivery::delegate_marked` asks it of this store.
    pub(crate) fn store_for(&self, call: &Call<'_>) -> ChatStore {
        let own = call.request.get("env").and_then(|e| e.get(crate::delivery::OWN_CALL)).and_then(Value::as_str);
        self.store.clone().with_own_call(own)
    }

    /// Duty 9's settings view, for the resident passes the front mounts on duty 5's clock (`flushwatch::Pass`).
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn parked(&self, seat: &str) -> bool {
        self.wake.parked(seat)
    }

    /// The rooms the seat's waits here cannot read past (`WakePlane::blind`); empty when its scans advance everywhere.
    pub fn blind(&self, seat: &str) -> Vec<String> {
        self.wake.blind(seat)
    }

    /// One pass of the reach and review-wait clocks (crate::reach), acting through `seams`; the front's beacon pass runs it.
    pub fn sweep_reach(&self, now: f64, seams: &dyn crate::deafwake::Seams) -> Result<crate::reach::Swept, String> {
        crate::reach::sweep(&self.store, &self.settings, &self.root, now, seams, &|seat| self.parked(seat))
    }

    pub fn sweep_repeat_ask(&self, now: f64) -> Result<crate::repeatask::Swept, String> {
        crate::repeatask::sweep(&self.store, &self.settings, &self.root, now)
    }

    /// Owed inbox row counts per seat from duty 9's incremental owed index (`None` per seat on read fault).
    pub fn owed_counts(&self, seats: &[String]) -> std::collections::BTreeMap<String, Option<i64>> {
        crate::pending::Pending { store: &self.store, settings: &self.settings }.owed_counts(seats)
    }

    /// The asks that wait for `seat`'s answer (`Pending::open_asks`).
    pub fn open_asks(&self, seat: &str) -> Result<Vec<crate::inbox::OpenAsk>, String> {
        crate::pending::Pending { store: &self.store, settings: &self.settings }.open_asks(seat)
    }

    /// [`crate::pending::Pending::withdraw_machine_asks`].
    pub fn withdraw_machine_asks(&self, room: &str, from: &str, to: &str, opening: &[String], note: &str) -> Result<usize, String> {
        crate::pending::Pending { store: &self.store, settings: &self.settings }.withdraw_machine_asks(room, from, to, opening, note)
    }

    /// How many addressed rows each seat owes and its oldest one's time (epoch seconds) and id, or `Err(why)` on read fault.
    pub fn comms_owed(&self, seats: &[String]) -> std::collections::BTreeMap<String, crate::inbox::CommsOwed> {
        crate::pending::Pending { store: &self.store, settings: &self.settings }.comms_owed(seats)
    }

    /// The board's beacon reader (the census's light way): each seat's beacon verdict
    /// and why, `None` per seat when its beacon did not read. The front binds this into duty 10's board `Sources`.
    pub fn beacon_reader(&self, reads: Arc<crate::beaconcensus::SeatsReads>) -> crate::beaconcensus::BeaconReader {
        crate::beaconcensus::reader(Arc::clone(&self.wake), reads, self.store.clone(), self.settings.clone())
    }
}

/// Request-level write classifier for `chat.pending` (`writes_by_request: true`).
/// Any non-empty `withdraw` or `expire_older` mutates ack state; otherwise the call is a read.
pub fn chat_pending_writes(request: &Map<String, Value>) -> bool {
    is_present_mutation(request.get("withdraw")) || is_present_mutation(request.get("expire_older"))
}

/// Request-level write classifier for `chat.post_prepare` (`writes_by_request: true`).
pub fn chat_post_prepare_writes(request: &Map<String, Value>) -> bool {
    is_present_mutation(request.get("key"))
}

fn is_present_mutation(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Bool(true)) | Some(Value::Number(_)) => true,
    }
}

impl Duty for ChatDuty {
    fn number(&self) -> u8 {
        9
    }

    /// Lends the console the shared rooms its verbs use.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn serving(&self) {
        if crate::askedbefore::enabled(self.store.settings_root()) {
            crate::askedbefore::warm(self.store.settings_root().to_path_buf());
        }
        if self.root.join(crate::outbox::SETTINGS_FILE).exists() {
            let key_of = crate::outbox::keys_in(self.store.settings_root().to_path_buf(), self.settings.foreign("seats.key_dir"));
            let (store, wake) = (self.store.clone(), Arc::clone(&self.wake));
            let tell = Arc::new(move |seat: &str, row: &Value, why: &str| crate::duty_ops::tell_not_delivered(&store, &wake, seat, row, why));
            self.outbox.get_or_init(|| crate::outbox::Watch::new(self.root.clone(), key_of, tell)).start();
        }
    }

    fn closing(&self, _deadline: std::time::Instant) {
        self.wake.close_waits();
    }

    fn stop(&self) {
        if let Some(outbox) = self.outbox.get() {
            outbox.stop();
        }
        crate::rotate::settle();
        if let Err(e) = crate::positionkeep::Keeper::new().keep(&self.store) {
            eprintln!("fleet chat: read positions not kept at the stop: {e}");
        }
        if let Err(e) = rotate_flush::repair_at_stop(&self.store) {
            eprintln!("fleet chat: could not check journal retries at the stop: {e}");
        }
        if let Err(e) = crate::rotate_flush::durable::drain() {
            eprintln!("fleet chat: journal not synced at the stop: {e}");
        }
    }

    fn ops(&self) -> &[&'static str] {
        SERVED_OPS
    }

    fn verbs(&self) -> &[&'static str] {
        VERBS
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        match op {
            WORDS_OP => Some(crate::chat_verbs::chat_words_writes as Writes),
            "chat.pending" => Some(chat_pending_writes as Writes),
            "chat.post_prepare" => Some(chat_post_prepare_writes as Writes),
            _ => None,
        }
    }

    /// A call that names a session, or confirms a ring one was offered, may settle rows for its seat: it is asked whether it is the seat's own run (`store_for`).
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        const OWN_AND_HELPER: &[&str] = &[
            crate::delivery::OWN_CALL,
            crate::delivery::HELPER_CALL,
            crate::delivery::HELPER_AGENT_ENV,
        ];
        const OWN_ONLY: &[&str] = &[crate::delivery::OWN_CALL];
        const HELPER_ONLY: &[&str] = &[
            crate::delivery::HELPER_CALL,
            crate::delivery::HELPER_AGENT_ENV,
        ];
        let wants_own = ["session", "ring"].iter().any(|k| request.contains_key(*k));
        let wants_helper = ["verb", "row"].iter().any(|k| request.contains_key(*k));
        match (wants_own, wants_helper) {
            (true, true) => OWN_AND_HELPER,
            (true, false) => OWN_ONLY,
            (false, true) => HELPER_ONLY,
            (false, false) => &[],
        }
    }

    fn wait_places(&self, call: &Call<'_>) -> usize {
        ChatDuty::wait_places(self, call)
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let led = crate::roomname::led(&self.settings, call.op, call.request);
        let call = &Call { request: led.as_ref().unwrap_or(call.request), ..*call };
        match call.op {
            WORDS_OP => Ok(self.words(call).to_value()),
            "chat.rooms" => self.op_rooms(call),
            "chat.read" => self.op_read(call),
            "chat.pending" => self.op_pending(call),
            "chat.verify" => self.op_verify(call),
            "chat.search" => self.op_search(call),
            "chat.join" => self.op_join(call),
            "chat.disown" => self.op_disown(call),
            "chat.rename" => self.op_rename(call),
            "chat.log_flush" => self.op_log_flush(call),
            "chat.restore_journal" => self.op_restore_journal(call),
            "chat.post_prepare" => self.op_post_prepare(call),
            "chat.post" => self.op_post(call),
            "chat.ack" => self.op_ack(call),
            "chat.react" => self.op_react(call),
            "chat.caught_up" => self.op_caught_up(call),
            "chat.delivered" => self.op_delivered(call),
            "chat.redact" => self.op_redact(call),
            "chat.wait" => self.op_wait(call),
            "chat.rung" => self.op_rung(call),
            "chat.wait_down" => self.op_wait_down(call),
            "chat.wait_carry" => self.op_wait_carry(call),
            "chat.rows" => self.op_rows(call),
            "chat.activity" => self.op_activity(call),
            "chat.seat_day" => self.op_seat_day(call),
            "chat.index" => self.op_index(),
            "chat.transport" => self.op_transport(call),
            "chat.meld" => self.op_meld(call),
            "meld.block" => self.op_meld_block(call),
            "meld.agreement" => self.op_meld_agreement(call),
            "meld.signer" => self.op_meld_signer(call),
            "machine.key.rotate" => self.op_machine_key_rotate(call),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }
}

impl ChatDuty {
    /// `cli.run` verbs owned by duty 9: `fleet beacons`, `fleet chat seats|roster|claims|log-flush|machine-key|restore-journal|retire-rooms|standup|council*|reveal|verdict`.
    fn words(&self, call: &Call<'_>) -> CliAnswer {
        let words = call.words();
        let seats_side = self.census.as_ref().map(|c| c.seats.as_ref());
        match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
            (Some("beacons"), _) => match &self.census {
                Some(census) => census.serve(&words[1..]),
                None => CliAnswer::refuse(2, "fleet beacons: duty 2's seat reads are not bound to this front's chat duty".to_owned()),
            },
            (Some("chat"), Some("seats" | "roster")) => {
                if fleetd_seats::SeatsDuty::requests_review(&words[2..]) {
                    return match seats_side.and_then(|side| side.review_duty()) {
                        Some(duty) => duty.review_view(call, &words[2..]),
                        None => CliAnswer::refuse(2, "fleet chat seats: review eligibility UNKNOWN: seat register unbound".into()),
                    };
                }
                crate::chat_read::serve_seats(&self.store, &self.settings, seats_side, &words[2..])
            }
            (Some("chat"), Some("log-flush")) => crate::rotate_flush::serve_log_flush(&self.store, &words[2..]),
            (Some("chat"), Some("restore-journal")) => {
                crate::bootsettle::serve_restore_journal(&self.store, &words[2..])
            }
            (Some("chat"), Some("machine-key")) => crate::chat_verbs::serve_machine_key(&self.store, &words[2..]),
            (Some("chat"), Some("claims")) => {
                let actor = call.caller_text("name").filter(|s| !s.is_empty());
                crate::chat_read::serve_claims(&self.store, seats_side, actor, &words[2..])
            }
            (Some("chat"), Some("standup")) => crate::chat_verbs::serve_standup(&words[2..]),
            (Some("chat"), Some(sub @ ("council" | "council-abort" | "council-status" | "reveal" | "verdict"))) => {
                crate::chat_verbs::serve_council(sub, &words[2..])
            }
            (Some("chat"), Some("retire-rooms")) => {
                crate::chat_verbs::serve_retire_rooms(self.retire_rooms.as_ref(), &words[2..])
            }
            (Some("room"), Some("join" | "agents" | "leave" | "knows" | "forgets" | "votes" | "rules" | "move")) => match &self.joins {
                Some(joins) => joins(call, &words[1..]),
                None => CliAnswer::refuse(1, format!("fleet {}: this server opens no line to another home", words[..2].join(" "))),
            },
            (Some("room"), _) => crate::fleets::serve(self.shared.as_deref(), &self.settings, call.caller, &words[1..]),
            _ => CliAnswer::refuse(2, format!("duty 9 claims no verb fleet {}", words.join(" "))),
        }
    }

    fn op_rooms(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let me = caller_name(call)?;
        let show_last = crate::render::truthy(call.request.get("show_last"));
        let mut out = readop::rooms_answer(&self.reader(call, &me), show_last, Some(readop::rooms_deadline(call.deadline)));
        if let Some(joined) = self.joined() {
            let (lines, notes) = crate::joined_read::rooms(joined, &self.settings, self.store.fleet_global(), &me, readop::rooms_deadline(call.deadline));
            for (key, more) in [("lines", lines), ("notes", notes)] {
                if let Some(Value::Array(all)) = out.get_mut(key) { all.extend(more.into_iter().map(Value::from)); }
            }
        }
        Ok(Value::Object(out))
    }

    /// The rooms of the homes that a line of ours joined.
    fn joined(&self) -> Option<&dyn crate::fleets::ReadHome> { self.shared.as_deref()?.joined.as_deref() }

    fn op_read(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let me = caller_name(call)?;
        let any = crate::duty_ops::caller_has_capability(call, "chat.read_any_lane");
        let store = self.store_for(call);
        // A room of this Fleet keeps its name: one with a file here, or one it shares.
        let local = |room: &str| store.room_path(room).exists() || self.shared.as_deref().is_some_and(|here| {
            use crate::fleets::ReadHome;
            here.projects().iter().any(|project| here.keeps(project, room))
        });
        if let Some(read) = self.joined().and_then(|joined| crate::joined_read::read(joined, &self.settings, &store, &me, call.request, local, call.deadline)) {
            return Ok(Value::Object(read));
        }
        readop::read_op(&Reader { store: &store, ..self.reader(call, &me) }, call.request, any).map(Value::Object)
    }

    /// The whole board's activity: every seat's 48-hour bucket grid, read incrementally from the chat store. The
    /// cache lives beside the store so a page redraws without re-scanning every file.
    fn op_activity(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let _me = caller_name(call)?;
        let cache = crate::activity::cache_path(&self.store.chat_dir);
        crate::activity::refresh(&self.store.chat_dir, &self.settings, &cache)
            .map_err(|why| Refusal::with("activity_unread", why))
    }

    /// One seat's last 24 hours: the small reader a page draws for ONE seat, from the cache [`op_activity`] wrote.
    fn op_seat_day(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let _me = caller_name(call)?;
        let seat = call.request.get("seat").and_then(Value::as_str)
            .ok_or_else(|| Refusal::new("seat_required"))?;
        let cache = crate::activity::cache_path(&self.store.chat_dir);
        let day = crate::activity::seat_last_24h(&self.store.chat_dir, &self.settings, &cache, seat)
            .map_err(|why| Refusal::with("seat_day_unread", why))?;
        serde_json::to_value(&day).map_err(|e| Refusal::with("seat_day_unread", e.to_string()))
    }

    fn op_verify(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let me = caller_name(call)?;
        let room = match call.request.get("room") {
            None | Some(Value::Null) => readop::home_room(&self.reader(call, &me), call.request.get("client"))
                .map_err(|why| Refusal::with("internal_error", format!("chat.verify: the caller's checkout does not read ({why})")))?,
            Some(Value::String(r)) if !r.is_empty() => r.clone(),
            Some(_) => return Err(Refusal::with("invalid_request", "chat.verify takes a string room")),
        };
        let any = crate::duty_ops::caller_has_capability(call, "chat.read_any_lane");
        let auth = readop::authorize_room_read(&self.reader(call, &me), &room, any)?;
        /// Default lookback window in seconds for `chat.verify`.
        const CHAT_SIGNING_WINDOW_S: f64 = 3_600.0;
        let window_s = CHAT_SIGNING_WINDOW_S;
        let now = fleetd_infra::time::UtcTimestamp::now()
            .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0);
        let since = (now > window_s).then_some(now - window_s);
        let posture = self.settings.text("chat_signing.posture");
        let unsigned_posture = posture.trim() == "unsigned";
        let t = match (unsigned_posture, since) {
            (false, _) => self.store.verify_room_with_posture(&auth.target, Some(&auth.path), since, true),
            (true, Some(_)) => self.store.verify_room_since(&auth.target, Some(&auth.path), since),
            (true, None) => self.store.verify_room(&auth.target, Some(&auth.path)),
        };
        let ring = self.store.load_keyring();
        let keyed_senders: std::collections::HashSet<String> = ring.values().map(|n| n.trim().to_lowercase()).collect();
        let note = |f: &crate::types::VerifyRowResult, what: String| format!("fleet chat [{room}] row {} ({}) {what}", f.n, f.from);
        let mut notes: Vec<String> = t.findings.iter().filter(|f| f.ksig == crate::store::STATE_BAD_SIG).map(|f| note(f, format!("BAD-SIG: {}", f.ksig_detail.as_deref().unwrap_or("?")))).collect();
        let mut unsigned_findings = 0usize;
        if !unsigned_posture {
            for f in t.findings.iter().filter(|f| f.ksig == crate::store::STATE_UNSIGNED) {
                if keyed_senders.contains(&f.from.trim().to_lowercase()) {
                    unsigned_findings += 1;
                    notes.push(note(f, "UNSIGNED: keyed sender row has no ksig".into()));
                }
            }
        }
        notes.extend(t.findings.iter().filter(|f| f.state == "MISMATCH").map(|f| {
            let stored = f.stored.clone().unwrap_or_else(|| "(no payload \u{2014} STRIPPED from a signed reply)".into());
            let reply = f.reply_to.as_ref().map(|r| format!(" \u{2014} reply_to {r}")).unwrap_or_default();
            note(f, format!("MISMATCH: signed {stored}, recomputes {}{reply}", f.payload))
        }));
        let mut lines = vec![
            format!("fleet chat [{room}] verify: {} row{} \u{2014} {} ok, {} mismatch, {} legacy (signed pre-payload), {} unsigned", t.rows, if t.rows == 1 { "" } else { "s" }, t.ok, t.mismatch, t.legacy, t.chain_unsigned),
            "  (self-consistency only \u{2014} the node cannot yet disclose a turn's payload, so a signed row's REMOTE binding stays 'turn observed', never re-verified)".into(),
            format!("fleet chat [{room}] key signatures: {} VERIFIED, {} UNSIGNED, {} BAD-SIG (each row's stored bytes under its sender's own profile key)", t.verified, t.unsigned, t.bad_sig),
        ];
        let rc = if t.mismatch > 0 || t.bad_sig > 0 || unsigned_findings > 0 { crate::RC_FINDING } else if t.fault.is_some() { crate::RC_UNKNOWN } else { crate::RC_CLEAN };
        if let Some(fault) = &t.fault {
            let head = if rc == crate::RC_UNKNOWN { "UNKNOWN \u{2014} " } else { "" };
            lines.push(format!("fleet chat [{room}] verify: {head}the room read reported {fault}, so a row it could not read is not checked"));
        }
        Ok(Value::Object(readop::answer(lines, notes, i64::from(rc))))
    }

    fn op_search(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let (me, req) = (caller_name(call)?, call.request);
        let bad = || Refusal::with("invalid_request", "chat.search expects strings for pattern, room, seat, since, until and count");
        let opt_s = |k: &str| match req.get(k) { None | Some(Value::Null) => Ok(None), Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.as_str())), _ => Err(bad()) };
        let opt_b = |k: &str| match req.get(k) { None | Some(Value::Null) => Ok(false), Some(Value::Bool(b)) => Ok(*b), _ => Err(bad()) };
        let (room, seat, since, until, count, full, literal) = (opt_s("room")?, opt_s("seat")?, opt_s("since")?, opt_s("until")?, opt_s("count")?, opt_b("full")?, opt_b("literal")?);
        let meaning = opt_b("meaning")?;
        if meaning && (!room.is_some_and(|r| r.contains(':')) || !req.contains_key("pattern")) {
            return Ok(Value::Object(readop::answer(vec![], vec!["fleet chat search: --meaning needs words and --room LINE:ROOM".into()], 2)));
        }
        // Only an omitted field means dot. Empty, null and missing literal operands are not wildcards.
        let pattern = match req.get("pattern") {
            Some(Value::String(s)) => s.as_str(),
            None if !literal => ".",
            _ => return Err(bad()),
        };
        // Only a qualified room opts into sending words outside. Bare names (including moved
        // rooms), local filters, and searches across local rooms never broadcast a query.
        if let Some((line, name)) = room.and_then(|room| room.split_once(':')) {
            if seat.is_some() || count.is_some() || literal || pattern.starts_with('-') {
                return Ok(Value::Object(readop::answer(vec![], vec!["fleet chat search: joined rooms take words, not --seat, --count or literal searches".into()], 2)));
            }
            let deadline = call.deadline.min(std::time::Instant::now() + crate::fleets::JOINED_SEARCH_LIMIT);
            return Ok(Value::Object(crate::joined_read::search(self.joined(), &self.settings, self.store.fleet_global(), &me,
                line, name, pattern, meaning, since, until, full, deadline)));
        }
        let any = crate::duty_ops::caller_has_capability(call, "chat.read_any_lane");
        let pinned: Vec<(String, PathBuf)> = readop::authorize_search_rooms(&self.reader(call, &me), room, seat, any)?
            .into_iter()
            .map(|a| (a.target, a.path))
            .collect();
        let (mut lines, mut notes, rc) = crate::search::search_answer(
            &self.store, &self.settings, pattern, room, Some(&pinned), seat, since, until, full, literal, Some(call.deadline), count,
            self.reader(call, &me).is_owner(),
        );
        if let Some(kept) = crate::look::ForLater::of(&self.store, &self.settings, &me).filter(|kept| kept.moves()) {
            let found = lines.len();
            lines.retain(|line| line.strip_prefix('[').and_then(|line| line.split_once(']')).is_none_or(|(id, _)| !kept.keeps_id(id)));
            notes.extend(kept.said(found - lines.len()));
        }
        if room.is_none() && rc == 0 {
            notes.push(format!("fleet chat search: private messages were not searched; your own: --room dm-{me}"));
        }
        Ok(Value::Object(readop::answer(lines, notes, rc)))
    }

    fn signed_roster_write(&self, call: &Call<'_>, seat: &str) -> Result<RosterWrite, Refusal> {
        let proof = RosterAuthority::Key {
            public_key: call.caller_text("public_key_hex").unwrap_or_default(),
            session: Some(call.caller_text("session_id").unwrap_or_default()),
        };
        roster_write(&self.store, seat, proof, Some(call.deadline)).map_err(refused_as_join)
    }

    fn op_join(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let started = std::time::Instant::now();
        let me = caller_name(call)?;
        if let Some(named) = opt_str(call.request, "seat")? {
            if !names_me(&self.store, &me, named.trim()) {
                return Err(join_refused("--seat disagrees with the enrolled identity; use seat rename"));
            }
        }
        let room = opt_join_str(call.request, "room", |r| !r.is_empty() && slug(r) == r, "room must be its canonical slug")?;
        let room_source = opt_join_str(call.request, "room_source", |s| matches!(s, "explicit" | "derived" | "cleared"), "room source is invalid")?;
        let cwd = opt_join_str(call.request, "cwd", |c| Path::new(c).is_absolute(), "cwd must be absolute")?;
        let runtime = match call.request.get("runtime") {
            None | Some(Value::Null) => None,
            Some(Value::Object(obj)) if obj.is_empty() => None,
            Some(rt) => match crate::nativejoin::runtime_metadata(rt) {
                Ok(parsed) => Some(parsed),
                Err(why) if why == crate::nativejoin::RUNTIME_NO_BACKEND => None,
                Err(why) => return Err(join_refused(&why)),
            },
        };
        let write = self.signed_roster_write(call, &me)?;
        let entry = roster::join_held_with(&self.store, &me, roster::JoinOpts { room, room_source, cwd, runtime }, write)
            .map_err(refused_as_join)?;
        if let Some(sid) = call.caller_text("session_id").filter(|s| !s.is_empty()) {
            if crate::nativejoin::session_veto(&self.store, sid).map_err(|e| join_refused(&e))? {
                crate::nativejoin::write_veto(&self.store, sid, false, &me).map_err(|e| join_refused(&e))?;
            }
        }
        self.wake.notify_seat_join(roster::aliases_for(&self.store, &me));
        let banner_room = entry.extra.get("home_room").and_then(Value::as_str).filter(|r| !r.is_empty())
            .or(room).unwrap_or("main").to_string();
        const JOIN_BUDGET_MS: u128 = 250;
        let spent_ms = started.elapsed().as_millis();
        let budget_ms = JOIN_BUDGET_MS;
        let notes = (spent_ms > budget_ms).then(|| {
            format!("fleet chat: note: this join took {spent_ms} ms, past chat.join_budget_ms ({budget_ms})")
        }).into_iter().collect::<Vec<_>>();
        let banner = format!(
            "[fleet chat] seat '{}' in room {} \u{2014} mentions, DMs and @all wake you between tool calls. {}",
            entry.seat, banner_room,
            if self.own_arm(&entry.seat).by_hook { fleetd_seats::seatwords::HOOK_WAITS } else { "First action: arm your beacon with `fleet chat wait`." }
        );
        let mut out = to_json(&entry)?;
        if let Some(obj) = out.as_object_mut() {
            obj.extend([("lines".into(), json!([banner])), ("notes".into(), json!(notes)), ("rc".into(), json!(0)), ("room".into(), json!(banner_room))]);
            if let Some(sid) = call.caller_text("session_id").filter(|s| !s.is_empty()) {
                obj.insert("session".into(), json!(sid));
            }
        }
        Ok(out)
    }

    fn op_disown(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let me = caller_name(call)?;
        let named = opt_str(call.request, "seat")?.map(str::trim).unwrap_or(me.as_str());
        if !names_me(&self.store, &me, named) {
            return Err(join_refused("disown may only detach this exact native seat/session"));
        }
        let write = self.signed_roster_write(call, &me)?;
        if let Some(sid) = call.caller_text("session_id").filter(|s| !s.is_empty()) {
            crate::nativejoin::write_veto(&self.store, sid, true, &me).map_err(|e| join_refused(&e))?;
        }
        to_json(&roster::disown_held(&self.store, &me, write).map_err(refused_as_join)?)
    }

    fn op_rename(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let me = caller_name(call)?;
        let new = req_str(call.request, "new")?.trim();
        if !matches!(opt_str(call.request, "key")?, Some(k) if !k.is_empty()) {
            return Err(join_refused("rename needs a stable operation key"));
        }
        if let Some(old) = opt_str(call.request, "old")? {
            if !old.trim().eq_ignore_ascii_case(&me) && new != me {
                return Err(join_refused("rename may only relabel this enrolled identity"));
            }
        }
        roster::seat_name(&self.store, new).map_err(refused_as_join)?;
        if new == me {
            return Ok(json!({"unchanged": true, "old_seat": me, "new_seat": new}));
        }
        if opt_bool(call.request, "dry_run")?.unwrap_or(false) {
            return Ok(json!({
                "dry_run": true, "old_seat": me, "new_seat": new,
                "dm_redirect_from": dm_room(&me), "dm_redirect_to": dm_room(new),
            }));
        }
        let write = self.signed_roster_write(call, &me)?;
        to_json(&roster::rename_held(&self.store, &me, new, write).map_err(refused_as_join)?)
    }

    fn op_log_flush(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let words = opt_args(call.request)?;
        if words.iter().any(|w| w.starts_with('-')) {
            let ans = rotate_flush::serve_log_flush(&self.store, &words);
            return Ok(Value::Object(readop::answer(ans.lines, ans.notes, i64::from(ans.rc))));
        }
        let date_override = words.first().filter(|w| !w.trim().is_empty()).cloned();
        let report = rotate_flush::log_flush(&self.store, date_override.as_deref(), None).map_err(map_err)?;
        let mut out = to_json(&report)?;
        // The bare verb's answer beside the report's fields: one line, and the refused rooms with their reasons.
        let ans = rotate_flush::flush_answer(&self.store, &report);
        if let Some(obj) = out.as_object_mut() {
            obj.extend(readop::answer(ans.lines, ans.notes, i64::from(ans.rc)));
        }
        Ok(out)
    }

    /// Only `--apply` writes; every other word is the read-only digest's, or refused there.
    fn op_restore_journal(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let words = opt_args(call.request)?;
        if words != ["--apply"] {
            let ans = crate::bootsettle::serve_restore_journal(&self.store, &words);
            return Ok(Value::Object(readop::answer(ans.lines, ans.notes, i64::from(ans.rc))));
        }
        to_json(&rotate_flush::restore_journal(&self.store).map_err(map_err)?)
    }
}

/// `chat.pending --seat S` for a seat other than the caller: the outbound view lists S's DM rows with their text, so
/// naming another seat reads S's private lanes and holds to the lane rule `read --dm --seat S` holds to. Returns the
/// full authorized alias set so projection and diagnostics stay aligned with the gate.
pub(crate) fn pending_seat_owed(
    duty: &ChatDuty,
    me: &str,
    seat: &str,
    call: &Call<'_>,
) -> Result<readop::AuthorizedSeat, Refusal> {
    let any = crate::duty_ops::caller_has_capability(call, "chat.read_any_lane");
    readop::authorize_pending_seat(&duty.reader(call, me), seat, any)
}

const HELD_PILOT_OPS: &[&str] = &["chat.rung", "chat.wait"];

fn not_a_held_pilot_seat() -> Refusal {
    Refusal::with("op_not_native", "a held pilot op is served only for a verified seat (a non-blank name and seat_id)")
}

pub(crate) fn caller_name(call: &Call<'_>) -> Result<String, Refusal> {
    if HELD_PILOT_OPS.contains(&call.op) {
        return call.seat().map(str::to_string).ok_or_else(not_a_held_pilot_seat);
    }
    let name = call.caller_text("name").map(str::trim).filter(|s| !s.is_empty());
    name.map(str::to_string)
        .ok_or_else(|| Refusal::with("invalid_request", "the caller's identity names no seat (no default identity)"))
}

fn join_refused(why: &str) -> Refusal {
    Refusal::with("join_refused", why)
}

fn refused_as_join(err: ChatError) -> Refusal {
    match err {
        ChatError::InvalidInput(msg) | ChatError::Conflict(msg) | ChatError::NotFound(msg) => join_refused(&msg),
        other => map_err(other),
    }
}

/// The seat an op acts as: always the caller's enrolled identity (`caller_name`).
pub(crate) fn resolve_seat(call: &Call<'_>) -> Result<String, Refusal> {
    caller_name(call)
}

/// Whether `named` is the caller `me`: its name, or one it was renamed from that no seat carries now. A session that runs
/// on through a rename still says its old name about itself.
pub(crate) fn names_me(store: &crate::ChatStore, me: &str, named: &str) -> bool {
    named.eq_ignore_ascii_case(me) || roster::former_names_here(store, me).iter().any(|old| old.eq_ignore_ascii_case(named))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, Refusal> {
    serde_json::to_value(value).map_err(|e| Refusal::with("internal_error", e.to_string()))
}

fn invalid(msg: impl Into<String>) -> Refusal {
    Refusal::with("invalid_request", msg)
}

fn opt_join_str<'a>(map: &'a Map<String, Value>, key: &str, ok: impl FnOnce(&str) -> bool, why: &str) -> Result<Option<&'a str>, Refusal> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if ok(s) => Ok(Some(s.as_str())),
        Some(_) => Err(join_refused(why)),
    }
}

fn opt_field<'a, T>(map: &'a Map<String, Value>, key: &str, what: &str, parse: impl FnOnce(&'a Value) -> Option<T>) -> Result<Option<T>, Refusal> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse(v).map(Some).ok_or_else(|| invalid(format!("field '{key}' must be {what}"))),
    }
}

pub(crate) fn req_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, Refusal> {
    opt_str(map, key)?.filter(|s| !s.trim().is_empty()).ok_or_else(|| invalid(format!("missing required string field '{key}'")))
}

pub(crate) fn opt_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Refusal> {
    opt_field(map, key, "a string", Value::as_str)
}

pub(crate) fn opt_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, Refusal> {
    opt_field(map, key, "a boolean", Value::as_bool)
}

pub(crate) fn opt_usize(map: &Map<String, Value>, key: &str) -> Result<Option<usize>, Refusal> {
    opt_field(map, key, "a non-negative integer", |v| v.as_u64().and_then(|u| usize::try_from(u).ok()))
}

pub(crate) fn opt_u64(map: &Map<String, Value>, key: &str) -> Result<Option<u64>, Refusal> {
    opt_field(map, key, "a non-negative integer", Value::as_u64)
}

fn opt_args(map: &Map<String, Value>) -> Result<Vec<String>, Refusal> {
    let Some(arr) = opt_field(map, "args", "an array", Value::as_array)? else { return Ok(Vec::new()) };
    arr.iter().map(|a| a.as_str().map(str::to_owned).ok_or_else(|| invalid("args entries must be strings"))).collect()
}

pub(crate) fn map_err(err: ChatError) -> Refusal {
    let (code, msg) = match err {
        ChatError::InvalidInput(m) | ChatError::RedirectLoop(m) | ChatError::RedirectDepth(m) => ("invalid_request", m),
        ChatError::Unauthorized(m) => ("unauthorized", m),
        ChatError::NewerFiles(m) => ("newer_rules", m),
        ChatError::NotFound(m) => ("not_found", m),
        ChatError::Conflict(m) | ChatError::KeyReused(m) => ("conflict", m),
        ChatError::UnknownStorage(m) | ChatError::FlushFault(m) => ("storage_error", m),
        ChatError::BadKey(m) | ChatError::SigningRequired(m) => ("signing_error", m),
        ChatError::EvidenceRequired(m) => ("act_evidence_required", m),
        ChatError::MeldProtocol(m) => ("meld_protocol", m),
        ChatError::Io(e) => ("io_error", e.to_string()),
        ChatError::Json(e) => ("invalid_request", e.to_string()),
    };
    Refusal::with(code, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::post::{post, PostOptions};
    use fleetd_infra::duty::Roster;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Instant;

    struct Nobody;
    impl Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let suffix = fleetd_infra::crypto::hex_encode(
                &fleetd_infra::crypto::random_bytes::<8>().unwrap(),
            );
            let dir = std::env::temp_dir().join(format!("fleetd-chat-duty-{tag}-{suffix}"));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run_call(duty: &ChatDuty, op: &str, req: Value, caller: Option<&Value>) -> Result<Value, Refusal> {
        let map = req.as_object().cloned().unwrap_or_default();
        duty.call(&Call {
            op,
            request: &map,
            caller,
            roster: &Nobody,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
        })
    }

    #[test]
    fn writes_classifier_covers_chat_pending() {
        let scratch = Scratch::new("writes");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        assert_eq!(duty.number(), 9);
        assert!(duty.writes("chat.read").is_none());
        let classify = duty.writes("chat.pending").expect("chat.pending must have writes classifier");
        assert!(!classify(json!({"seat": "alpha"}).as_object().unwrap()));
        assert!(!classify(json!({"seat": "alpha", "withdraw": null, "expire_older": ""}).as_object().unwrap()));
        assert!(classify(json!({"seat": "alpha", "withdraw": "main:abc"}).as_object().unwrap()));
        assert!(classify(json!({"seat": "alpha", "expire_older": "2026-12-03T00:00:00Z"}).as_object().unwrap()));
    }

    #[test]
    fn refuses_unauthenticated_and_missing_seat_identity() {
        let scratch = Scratch::new("auth");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        assert_eq!(
            run_call(&duty, "chat.rooms", json!({}), None).unwrap_err().reason,
            "authentication_required"
        );
        let nameless = json!({"principal_id": "p-1"});
        assert_eq!(
            run_call(&duty, "chat.disown", json!({}), Some(&nameless))
                .unwrap_err()
                .reason,
            "invalid_request"
        );
    }

    /// A held pilot (`chat.wait`) admits a verified seat only.
    #[test]
    fn a_switchs_keeper_session_arms_no_waiter_and_is_told_its_role() {
        let scratch = Scratch::new("keeper-wait");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        std::fs::create_dir_all(scratch.0.join(".state/recuts")).unwrap();
        let record = json!({"seat": "pilot-seat", "keeper_session": "sess-old", "lead_session": "sess-new", "ended": null,
                            "keeper_file": "/k/pilot-seat.md", "running": [{"id": "b1", "kind": "shell", "what": "cargo build", "task": null}]});
        std::fs::write(scratch.0.join(".state/recuts/pilot-seat.json"), record.to_string()).unwrap();
        let seated = json!({"principal_id": "p-seat", "name": "pilot-seat", "seat_id": "seat-a"});
        let err = run_call(&duty, "chat.wait", json!({"hold_ms": 0, "session": "sess-old"}), Some(&seated)).expect_err("keeper");
        assert_eq!(err.reason, "keeper_session");
        let brief = err.detail.unwrap_or_default();
        assert!(brief.contains("session sess-old") && brief.contains("sess-new") && brief.contains("cargo build"), "{brief}");
        assert!(run_call(&duty, "chat.wait", json!({"hold_ms": 0, "session": "sess-new"}), Some(&seated)).is_ok(), "the lead waits");
    }

    #[test]
    fn a_held_pilot_wait_refuses_a_nameless_or_seatless_caller() {
        let scratch = Scratch::new("pilot-seat");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        let wait = json!({"hold_ms": 0});
        for (case, caller) in [
            ("nameless", json!({"principal_id": "p-nameless", "seat_id": "seat-a"})),
            ("seatless named", json!({"principal_id": "p-named", "name": "pilot-seat"})),
            ("empty seat id", json!({"principal_id": "p-1", "name": "pilot-seat", "seat_id": ""})),
            ("blank seat id", json!({"principal_id": "p-1", "name": "pilot-seat", "seat_id": " \t"})),
            ("empty name", json!({"principal_id": "p-1", "name": "", "seat_id": "seat-a"})),
            ("blank name", json!({"principal_id": "p-1", "name": " \t", "seat_id": "seat-a"})),
        ] {
            let err = run_call(&duty, "chat.wait", wait.clone(), Some(&caller)).expect_err(case);
            assert_eq!(err.reason, "op_not_native", "{case}");
            assert!(
                err.detail.as_deref().is_some_and(|d| !d.trim().is_empty()),
                "{case}: a refusal names why: {err:?}"
            );
        }
        let seated = json!({"principal_id": "p-seat", "name": "pilot-seat", "seat_id": "seat-a"});
        assert!(
            run_call(&duty, "chat.wait", wait.clone(), Some(&seated)).is_ok(),
            "a verified seat still waits"
        );
        // The rule is the held class, not chat.wait alone: the other long polls refuse the same caller the same way.
        let seatless = json!({"principal_id": "p-named", "name": "pilot-seat"});
        let err = run_call(&duty, "chat.rung", json!({"ring": "no-such-ring"}), Some(&seatless)).expect_err("chat.rung");
        assert_eq!(err.reason, "op_not_native", "{err:?}");
    }

    /// The identity store keys a seat by a fresh id beside its name (fleetd-seats identity/store/write.rs): a caller
    /// acts as its name, and a seat_id with no name beside it is no name to act as.
    #[test]
    fn a_caller_acts_as_its_name_never_its_seat_id() {
        let scratch = Scratch::new("seat-name");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        let seated = json!({"principal_id": "p-a", "name": "seat-a", "seat_id": "4b1d9e0c2f7a4e3b"});
        let joined = run_call(&duty, "chat.join", json!({"room": "ops"}), Some(&seated)).unwrap();
        assert_eq!(joined["seat"], "seat-a");
        let nameless = json!({"principal_id": "p-b", "seat_id": "9e8d7c6b5a4f3e2d"});
        let err = run_call(&duty, "chat.join", json!({"room": "ops"}), Some(&nameless))
            .expect_err("a seat_id alone is no name to join as");
        assert_eq!(err.reason, "invalid_request", "{err:?}");
    }

    #[test]
    fn end_to_end_duty_ops_work_on_real_store() {
        let scratch = Scratch::new("e2e");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        let caller = json!({"principal_id": "p-1", "name": "alice", "seat_id": "alice"});

        let joined = run_call(&duty, "chat.join", json!({"room": "ops"}), Some(&caller)).unwrap();
        assert_eq!(joined["seat"], "alice");

        let seed = [7u8; 32];
        let pk_hex = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_public_key(&seed));
        duty.store().install_public_key("bob", &pk_hex, false).unwrap();
        let posted = post(
            duty.store(),
            "ops",
            "bob",
            "hello @alice check status",
            &PostOptions {
                sign_seed: Some(seed),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(posted.id.is_some());

        let rooms = run_call(&duty, "chat.rooms", json!({}), Some(&caller)).unwrap();
        assert_eq!(rooms["lines"], json!(["  ops  1 msg"]));

        let read_out = run_call(&duty, "chat.read", json!({"room": "ops", "since": "0"}), Some(&caller)).unwrap();
        let lines = read_out["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        let line = lines[0].as_str().unwrap();
        assert!(line.ends_with("bob: hello @alice check status"), "a verified row prints clean: {line}");

        let ver = run_call(&duty, "chat.verify", json!({"room": "ops"}), Some(&caller)).unwrap();
        assert_eq!(ver["rc"], 0, "{ver}");
        assert_eq!(ver["lines"][2], "fleet chat [ops] key signatures: 1 VERIFIED, 0 UNSIGNED, 0 BAD-SIG (each row's stored bytes under its sender's own profile key)");

        let search = run_call(&duty, "chat.search", json!({"pattern": "status"}), Some(&caller)).unwrap();
        assert_eq!(search["rc"], 0, "{search}");
        let search_lines = search["lines"].as_array().unwrap();
        assert_eq!(search_lines.len(), 1, "{search}");
        assert!(search_lines[0].as_str().unwrap().contains("hello @alice check status"), "{search}");

        let flush = run_call(&duty, "chat.log_flush", json!({}), Some(&caller)).unwrap();
        assert!(flush["rows_flushed"].as_u64().unwrap() >= 1);

        let named = |words: Value| fs::write(scratch.0.join("settings.json"), json!({"chat.room_names": words}).to_string()).unwrap();
        named(json!(["ops=works"]));
        let second = post(duty.store(), "works", "bob", "the second row", &PostOptions { sign_seed: Some(seed), ..Default::default() }).unwrap();
        assert!(!duty.store().room_path("works").exists(), "no second log under the new name");
        let read = |room: &str| run_call(&duty, "chat.read", json!({"room": room, "since": "0"}), Some(&caller)).unwrap();
        let (old, new) = (read("ops"), read("works"));
        assert_eq!((&old["lines"], old["lines"].as_array().unwrap().len()), (&new["lines"], 2), "{old} {new}");
        assert_eq!(run_call(&duty, "chat.rooms", json!({}), Some(&caller)).unwrap()["lines"], json!(["  works  2 msgs"]));
        for room in ["ops", "works"] {
            let heard = run_call(&duty, "chat.wait", json!({"room": room, "ambient": true, "hold_ms": 200}), Some(&caller)).unwrap();
            assert!(heard["rows"].to_string().contains(second.id.as_deref().unwrap()), "{room}: {heard}");
        }
        named(json!([]));
        assert_eq!((run_call(&duty, "chat.rooms", json!({}), Some(&caller)).unwrap()["lines"].clone(), read("ops")["lines"].as_array().unwrap().len()), (json!(["  ops  2 msgs"]), 2));

        let disowned = run_call(&duty, "chat.disown", json!({}), Some(&caller)).unwrap();
        assert_eq!(disowned["disowned"], true);

        let renamed = run_call(
            &duty,
            "chat.rename",
            json!({"old": "alice", "new": "alice-2", "key": "k-1", "dry_run": true}),
            Some(&caller),
        )
        .unwrap();
        assert_eq!(renamed["dry_run"], true);
    }

    #[test]
    fn joined_search_keeps_the_callers_deadline_even_when_it_exceeds_a_room_scan() {
        use crate::fleets::{Lent, ReadHome, RoomSearch, Shared};
        struct Probe(Instant);
        impl ReadHome for Probe {
            fn projects(&self) -> Vec<String> { vec![] }
            fn keeps(&self, _: &str, _: &str) -> bool { false }
            fn change(&self) -> u64 { 0 }
            fn ask(&self, _: &str, _: &fleetd_room::Caller, _: fleetd_room::Op) -> Result<fleetd_room::Reply, String> { unreachable!() }
            fn search_room(&self, query: RoomSearch<'_>) -> Result<Option<Lent>, String> {
                assert_eq!(query.until, self.0);
                Err("probe reached".into())
            }
        }
        let scratch = Scratch::new("joined-search");
        let caller = json!({"name":"alice"});
        for (meaning, ms) in [(false, 10_000), (true, 200)] {
            let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
            let deadline = Instant::now() + std::time::Duration::from_millis(ms);
            let shared = Shared::new(crate::SharedRooms::for_store(&duty.store), &scratch.0).with_joined(Arc::new(Probe(deadline)));
            let req = json!({"room":"lantern:mine", "pattern":"fruit", "meaning":meaning});
            let got = duty.with_shared(Some(Arc::new(shared))).call(&Call { op: "chat.search", request: req.as_object().unwrap(),
                caller: Some(&caller), roster: &Nobody, deadline }).unwrap();
            assert!(got.to_string().contains("probe reached"), "{got}");
        }
    }

    #[test]
    fn a_counted_search_counts_every_match_up_to_a_date() {
        let scratch = Scratch::new("search-count");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        let caller = json!({"principal_id": "p-1", "name": "alice", "seat_id": "alice"});
        run_call(&duty, "chat.join", json!({"room": "ops"}), Some(&caller)).unwrap();
        let mut rows = String::new();
        // 20:00 UTC is noon for the owner: the same day on both clocks.
        for (seat, day, n) in [("seat-a", 24, 1100), ("seat-b", 24, 3), ("seat-a", 25, 2), ("seat-a", 26, 5)] {
            for i in 0..n {
                rows += &format!("{}\n", json!({"id": format!("{seat}{day}{i:05}"), "from": seat, "room": "ops", "ts": format!("2026-12-{day}T20:00:00Z"), "text": "a widget"}));
            }
        }
        std::fs::write(scratch.0.join("chat/ops.jsonl"), rows).unwrap();
        let ask = json!({"pattern": "widget", "since": "2026-12-24T00:00:00Z", "until": "2026-12-26T12:00:00Z", "count": "seat,day"});
        let said = run_call(&duty, "chat.search", ask, Some(&caller)).unwrap();
        assert_eq!(said["lines"], json!(["seat-a 2026-12-24 1100", "seat-a 2026-12-25 2", "seat-b 2026-12-24 3", "total 1105"]), "{}", said["notes"]);
    }

    #[test]
    fn a_count_of_none_says_when_pattern_signs_were_taken_word_for_word() {
        let scratch = Scratch::new("search-count-signs");
        let duty = ChatDuty::new(&scratch.0.join("chat"), &scratch.0);
        let caller = json!({"principal_id": "p-1", "name": "alice", "seat_id": "alice"});
        run_call(&duty, "chat.join", json!({"room": "ops"}), Some(&caller)).unwrap();
        let row = json!({"id": "a00000000001", "from": "seat-a", "room": "ops", "ts": "2026-12-24T20:00:00Z", "text": "landed 0123 and a [note]"});
        std::fs::write(scratch.0.join("chat/ops.jsonl"), format!("{row}\n")).unwrap();
        let ask = |pattern: &str| {
            let said = run_call(&duty, "chat.search", json!({"pattern": pattern, "since": "2026-12-24T00:00:00Z", "count": "seat,day"}), Some(&caller)).unwrap();
            (said["lines"].clone(), said["notes"].to_string())
        };
        let (lines, notes) = ask("landed [0-9a-f]{40}");
        assert_eq!(lines, json!(["total 0"]));
        assert_eq!(notes.matches("taken word for word and not as a pattern").count(), 1, "{notes}");
        // Nothing found for plain words says no such thing, and neither do signs that were found.
        assert!(!ask("nowhere").1.contains("word for word"), "{}", ask("nowhere").1);
        let (lines, notes) = ask("a [note]");
        assert_eq!(lines, json!(["seat-a 2026-12-24 1", "total 1"]));
        assert!(!notes.contains("word for word"), "{notes}");
    }

    #[test]
    fn op_verify_honours_chat_signing_posture_and_window_s() {
        let dir = std::env::temp_dir().join(format!("g5-chat-posture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let pub_dir = dir.join("keys/public");
        std::fs::create_dir_all(&pub_dir).unwrap();
        let seed = [3u8; 32];
        let pk_hex = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_public_key(&seed));
        std::fs::write(pub_dir.join("bob.json"), json!({"name": "bob", "public_key_hex": pk_hex}).to_string()).unwrap();
        let now_iso = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        std::fs::write(
            chat_dir.join("ops.jsonl"),
            format!("{}\n", json!({"id": "u1", "from": "bob", "ts": now_iso, "text": "unsigned row"})),
        ).unwrap();

        let duty = ChatDuty::new(&chat_dir, &dir);
        let caller = json!({"principal_id": "p-bob", "name": "bob"});

        // Default posture ("signed"): keyed sender's unsigned row within window is a finding (rc != 0)
        std::fs::write(dir.join("settings.json"), json!({"chat_signing.posture": "signed"}).to_string()).unwrap();
        let signed_ver = run_call(&duty, "chat.verify", json!({"room": "ops"}), Some(&caller)).unwrap();
        assert_eq!(signed_ver["rc"], crate::RC_FINDING, "{signed_ver}");

        // Posture "unsigned": keyed sender's unsigned row is the declared state, not a finding
        std::fs::write(dir.join("settings.json"), json!({"chat_signing.posture": "unsigned"}).to_string()).unwrap();
        let unsigned_ver = run_call(&duty, "chat.verify", json!({"room": "ops"}), Some(&caller)).unwrap();
        assert_eq!(unsigned_ver["rc"], crate::RC_CLEAN, "{unsigned_ver}");

        // Unsigned row older than 3600s is outside the window even under "signed" posture
        let old_ts = (fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() - 7200.0).floor() as i64;
        let old_iso = fleetd_infra::time::UtcTimestamp::from_unix_parts(old_ts, 0).unwrap().format_utc_seconds();
        std::fs::write(
            chat_dir.join("ops.jsonl"),
            format!("{}\n", json!({"id": "u-old", "from": "bob", "ts": old_iso, "text": "old unsigned row"})),
        ).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"chat_signing.posture": "signed"}).to_string()).unwrap();
        let outside_win = run_call(&duty, "chat.verify", json!({"room": "ops"}), Some(&caller)).unwrap();
        assert_eq!(outside_win["rc"], crate::RC_CLEAN, "{outside_win}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: secret: private expert-ask DM rows and replies must never be readable by a third-party or unnamed caller.
    #[test]
    fn bind_expert_chat_posts_one_dm_row_reads_reply_and_guards_private_lanes() {
        let scratch = Scratch::new("expert-chat-e2e");
        let (global, state_root, chat_dir) = (scratch.0.join("_global"), scratch.0.join("_global/fleetd-front"), scratch.0.join("_global/fleetd-front/chat"));
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        let _ = crate::machinekey::ensure(&state_root).unwrap();
        let (seats, chat) = (fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone())), ChatDuty::new(&chat_dir, &state_root).with_settings_root(&global));
        chat.bind_expert_chat(&seats);
        let sid = "c0de1234-0000-4000-8000-000000000009";
        std::fs::write(state_root.join("seats/fleet-democc-codex.json"), json!({"seat": "fleet-democc-codex", "harness": "vendor-cli", "family": "codex", "model": "gpt-6.3-astra", "session": sid}).to_string()).unwrap();
        std::fs::write(global.join("settings.json"), json!({"chat.owner_names": ["owner-chief"]}).to_string()).unwrap();
        std::fs::write(global.join(fleetd_seats::experts::FILE), json!({(sid): {"domain": "codex-ops", "topic": "codex-ops", "state": "warm", "harness": "codex", "seat": "fleet-democc-codex"}}).to_string()).unwrap();

        let call_seats = |words: &[&str], caller: &Value| {
            let req = json!({"op": WORDS_OP, "words": words});
            seats.call(&Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(caller), roster: &Nobody, deadline: Instant::now() + std::time::Duration::from_secs(5) }).unwrap()
        };
        let parse_json = |ans: &Value| -> Value {
            let lines: Vec<&str> = ans["lines"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
            serde_json::from_str(&lines.join("\n")).unwrap()
        };
        let asker = json!({"principal_id": "p-neon", "name": "fleet-demopc", "seat_id": "fleet-demopc"});
        let asked = call_seats(&["expert", "ask", "codex-ops", "why is lane 4 stuck?", "--json"], &asker);
        assert_eq!(asked["rc"], json!(0), "{asked}");
        let doc = parse_json(&asked);
        let (ask_id, row_id) = (doc["ask_id"].as_str().unwrap().to_owned(), doc["row_id"].as_str().unwrap().to_owned());
        let target_dm = chat.store().resolve_dm_target(&dm_room("fleet-democc-codex")).unwrap();
        let dm_rows = crate::read::read_room_all(chat.store(), &target_dm).unwrap();
        assert_eq!((&doc["room"], dm_rows.len(), dm_rows[0].id.as_deref()), (&json!(target_dm), 1, Some(row_id.as_str())));
        assert!(dm_rows[0].text.as_deref().unwrap_or("").starts_with("[ACT] @fleet-democc-codex ") && dm_rows[0].text.as_deref().unwrap_or("").contains(&ask_id));

        // Third-party and unnamed callers are refused (ask, open --goal, and --status while running), posting no row.
        assert_eq!(call_seats(&["expert", "ask", "--status", &ask_id, "--json"], &json!({"principal_id": "p-other", "name": "other-seat"}) )["rc"], json!(1));
        for anon in [json!({"principal_id": "p-anon"}), json!({"principal_id": "p-blank", "name": "   "})] {
            for w in [vec!["expert", "ask", "codex-ops", "q"], vec!["expert", "open", "codex-ops", "--goal", "g", "--apply"], vec!["expert", "ask", "--status", &ask_id]] {
                let ans = call_seats(&w, &anon);
                assert_eq!((&ans["rc"], &ans["notes"]), (&json!(1), &json!(["say who asks: run it as your agent"])), "{anon} {w:?}: {ans}");
            }
        }
        assert_eq!(crate::read::read_room_all(chat.store(), &target_dm).unwrap().len(), 1);

        // Target replies via DM; asker and signed-in owner both read it, and signed-in owner can ask/open as itself.
        crate::post::dm(chat.store(), "fleet-demopc", "fleet-democc-codex", &format!("[expert-ask {ask_id}] lock held by build-9"), &crate::post::PostOptions::default()).unwrap();
        let status = call_seats(&["expert", "ask", "--status", &ask_id, "--json"], &asker);
        assert_eq!(status["rc"], json!(0), "{status}");
        let status_doc = parse_json(&status);
        assert!(status_doc["status"] == json!("done") && status_doc["answer"].as_str().unwrap_or("").contains("lock held by build-9"), "{status_doc}");
        assert_eq!(call_seats(&["expert", "ask", "--status", &ask_id], &json!({"principal_id": "p-anon"}))["notes"], json!(["say who asks: run it as your agent"]));

        // Reply posted in the pair's standing room (where `fleet chat dm` routes between paired seats) is read too, with the same caller guard.
        let asked2 = call_seats(&["expert", "ask", "codex-ops", "what about standing room?", "--json"], &asker);
        let ask_id2 = parse_json(&asked2)["ask_id"].as_str().unwrap().to_owned();
        let standing = crate::meld::standing::room_for("fleet-demopc", "fleet-democc-codex");
        crate::post::post(chat.store(), &standing, "fleet-democc-codex", &format!("[expert-ask {ask_id2}] standing room answer"), &crate::post::PostOptions::default()).unwrap();
        assert_eq!(call_seats(&["expert", "ask", "--status", &ask_id2], &json!({"principal_id": "p-other", "name": "other-seat"}))["rc"], json!(1));
        let st2 = parse_json(&call_seats(&["expert", "ask", "--status", &ask_id2, "--json"], &asker));
        assert!(st2["status"] == json!("done") && st2["answer"].as_str().unwrap_or("").contains("standing room answer"), "{st2}");

        let owner = json!({"principal_id": "p-owner", "name": "owner-chief"});
        assert_eq!(call_seats(&["expert", "ask", "--status", &ask_id, "--json"], &owner)["rc"], json!(0));
        assert_eq!(call_seats(&["expert", "ask", "codex-ops", "owner check", "--json"], &owner)["rc"], json!(0));
        assert!(crate::read::read_room_all(chat.store(), &target_dm).unwrap().last().unwrap().text.as_deref().unwrap_or("").contains("from owner-chief"));
        assert_eq!(call_seats(&["expert", "open", "codex-ops", "--goal", "owner goal", "--dry-run"], &owner)["rc"], json!(0));
    }
}