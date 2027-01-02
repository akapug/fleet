//! Decisions queue, owner posture, `/on-you` page, and live `ConsoleDoorBackend`.

use crate::backing::{whole_tail_lines, PageData, SourceReport};
use crate::door::{BackendOutcome, OwnerDoorBackend};
use crate::home_work::TaskRows;
use crate::http::{DomainWrite, WriteError, WriteOutcome};
use crate::pages_b2::sv as str_field;
use crate::registry::{post, DECIDE_ROUTES};
use crate::render::esc;
use crate::settings::ConsoleSettings;
use fleetd_chat::owneraway;
use fleetd_chat::owner_cards::{asker_of, FOR, back_at, filed_by_owner, options, pyrepr, sk, Book, By, Cards, OwnerLedger, Press, PEOPLE_ANSWER, Refused, Row, StoreChat, DECISIONS_LEDGER, WITHDRAWN, PAGE_BUTTON_DONE, PAGE_BUTTON_NOT_NOW, PAGE_BUTTON_SEND};
use fleetd_chat::post::Sender;
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::intent;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::ledger::Bounds;
use fleetd_infra::ownerwords::SentFrom;
use fleetd_infra::regex::{python, Regex};
use fleetd_infra::time::{days_from_civil, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// What of the cards a project's own people read and answer.
mod people;

const ASKS_LEDGER: &str = "owner-asks.jsonl";
const OWNER: &str = "owner";
const WEB: By<'static> = By::Owner("web");

/// How much of the end of the record of his words a page reads.
const OWNER_WORDS_TAIL_BYTES: usize = 4 << 20;
const OWNER_WORDS_CACHE_MAX_FILES: usize = 8;
const OWNER_WORDS_CACHE_MAX_BYTES: usize = 16 << 20;

/// The one workspace stamp ([`FileStamp`]): dev, ino, len, mtime and ctime all carried, so a rewrite
/// inside one mtime tick still moves it.
fn meta_stamp_of(meta: &fs::Metadata) -> FileStamp {
    FileStamp::from_meta(meta)
}

type HisAsksStamps = (Option<FileStamp>, Option<FileStamp>);

struct AsksCacheEntry {
    stamp: FileStamp,
    latest: Arc<BTreeMap<String, Value>>,
}

/// The held rows' share of the memory's byte count: the map's slots and its ids counted, the parsed rows' own bytes are not.
fn asks_held_bytes(latest: &BTreeMap<String, Value>) -> usize {
    std::mem::size_of::<AsksCacheEntry>()
        .saturating_add(latest.len().saturating_mul(std::mem::size_of::<(String, Value)>()))
        .saturating_add(latest.keys().map(|id| id.capacity()).sum::<usize>())
        .saturating_add(256)
}

/// The stat-keyed cache of the ledgers' last row per id, unbounded as the BTreeMap it replaces always was: a store
/// reads two ledgers.
type AsksCache = crate::byte_cache::ByteCache<PathBuf, AsksCacheEntry>;

/// File-backed Decisions + Posture service.
#[derive(Clone)]
pub struct DecisionStore {
    global_dir: PathBuf,
    chat_dir: PathBuf,
    state_root: PathBuf,
    owner_name: String,
    /// The rooms shared with other Fleets, whose agents' cards stand among his; unset while there are none.
    shared: Arc<OnceLock<Arc<crate::chat::shared::Rooms>>>,
    /// The owner's decision cards (fleetd-chat owner_cards), folded on read under one lock across this door's threads.
    cards: Arc<Mutex<Cards>>,
    /// The same ledger folded again for the readers of the open cards: Home waits on nobody who draws On You or presses
    /// there, and reads every answer that is written down.
    open_cards: Arc<Mutex<Cards>>,
    /// Stat-keyed cache of the ledgers read by their last row per id (`owner-asks.jsonl`, `his-asks.jsonl`), so Home and
    /// `/on-you` parse an unchanged file once.
    asks_cache: Arc<Mutex<AsksCache>>,
    rest_door: Option<Door<fleetd_seats::atrest::Press>>,
    seat_verb: Option<Door<crate::live::OwnerVerb>>,
    /// Tells this page's keeper of a refusal it could not say whole ([`DecisionStore::with_keeper_tell`]).
    keeper_tell: Option<Door<KeeperTell>>,
    node_verb: Option<Door<crate::live::OwnerVerb>>,
    /// The Work page's veto TAKE OUT press runs `fleet land undo <commit> <why>` through it, as his terminal does.
    land_verb: Option<Door<crate::live::OwnerVerb>>,
    ops: crate::live::Bound,
    /// His own task writes through duty 8 (`with_owner_tasks`); `ops` only reads.
    owner_tasks: crate::live::Bound,
    /// His Break glass on the release follower (`with_break_glass`).
    break_glass: crate::live::Bound,
    /// `fleet projects add`'s own code, for the Projects page's form (`with_project_add`).
    project_add: crate::live::Bound,
    /// `fleet projects account`'s own code, for the line under a first agent's offer (`with_project_account`).
    project_account: crate::live::Bound,
    room_move: crate::live::Bound,
    /// Duty 8's open task rows, bound by the front (`with_tasks`): the records `/on-you`'s owner-asks section reads for
    /// state, owner, by-when and the link of each ask, never a list typed by hand. The closure is not `Debug`, so the
    /// store's `Debug` (below) names it as bound or unbound rather than printing it.
    tasks: Option<TaskRows>,
    /// The questions agents' programs wait on in their own windows ([`DecisionStore::with_pane_questions`]).
    panes: Option<Door<PaneQuestionsRead>>,
    choose: Option<Door<PaneChoose>>,
    window: Option<Door<Arc<crate::window_view::WindowView>>>,
    press: Option<Door<PanePress>>,
    agent_pages: Option<Door<Arc<crate::http::AgentPages>>>,
    private_lists: Option<Door<PrivateLists>>,
    /// Whose members count as ours, for the Guards page.
    pub(crate) own_home: fleetd_line::OwnHome,
    /// The agents he started from the page ([`DecisionStore::pressed`]).
    started: Arc<Mutex<BTreeMap<String, Start>>>,
    home_marks: crate::cache::Kept<Marks>,
    /// Home's tile of what he asked for, how old the task rows under it were, and the file stamps it read under.
    home_asked: crate::cache::Kept<(Value, u64, HisAsksStamps)>,
    /// The open cards and the asks Home's share of On You counts.
    home_waiting: crate::cache::Kept<(Value, Result<Vec<Value>, String>)>,
}

/// Home's word for a part that no reading has ended for.
const NOT_READ_YET: &str = "not read yet";

/// A fact read `age` seconds ago says when, once that is past the `held_s` it is held anyway.
fn dated(mut fact: Value, age: u64, held_s: f64) -> Value {
    if age as f64 > held_s { fact["at"] = json!(now_s() as u64 - age); }
    fact
}

/// The open cards and the asks as one reading, or why either did not read.
fn both_read((queue, asks): (Value, Result<Vec<Value>, String>)) -> Result<(Value, Vec<Value>), String> {
    let unread = (queue.get("unavailable") == Some(&Value::Bool(true))).then(|| queue["why"].as_str().unwrap_or("unknown").to_owned());
    match (asks, unread) {
        (Ok(asks), None) => Ok((queue, asks)),
        (asks, unread) => Err([unread, asks.err()].into_iter().flatten().collect::<Vec<_>>().join("; ")),
    }
}

/// The task rows marked as his, and why the task record did not read.
type Marks = (Vec<Value>, Option<String>);

/// Seat-health's last look at the agents' windows (duty 2 `pane_questions`), or why none is current.
pub type PaneQuestionsRead = Arc<dyn Fn() -> Result<fleetd_seats::healthtick::PaneQuestions, String> + Send + Sync>;
/// Choose an option of one such question (duty 2 `choose_in_pane`): the agent, the question's id, the option's label.
pub type PaneChoose = Arc<dyn Fn(&str, &str, &str) -> Result<String, String> + Send + Sync>;
/// One line to the keeper of these pages -> the keeper's name.
pub type KeeperTell = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// The route of that press. It answers a signed-in device of his and nothing else ([`crate::http`]).
pub use post::PANE_CHOOSE;
/// Press one key, or type one line, in an agent's window (duty 2 `press_in_pane`): the agent, the mark of the screen it was
/// pressed on, and what was pressed.
pub type PanePress = Arc<dyn Fn(&str, &str, fleetd_seats::Press<'_>) -> Result<fleetd_seats::PressDone, fleetd_seats::PressRefused> + Send + Sync>;
pub use post::PANE_PRESS;

/// After this long without a sign the page says what was read instead: the start may have failed.
const STARTING_MAX: std::time::Duration = std::time::Duration::from_secs(120);
/// How long a restart he asked for is waited for: a turn may run for hours.
const PRESS_KEPT: std::time::Duration = std::time::Duration::from_secs(86_400);

/// His Resume or Relaunch press: when, in clock and in seconds since 1970, the start its record dated then, and the word
/// for it once it is done.
#[derive(Debug, Clone, Copy)]
struct Start { seen: std::time::Instant, at: f64, was: Option<f64>, done: &'static str }

/// What became of it.
#[derive(Debug, PartialEq, Eq)]
pub enum Pressed {
    /// Its new program is not up yet; `fresh` while a reading of "not running" may only mean that.
    Waiting { fresh: bool },
    /// The sentence that says it happened; `fresh` while a cached pre-live card may still be catching up.
    Done { said: String, fresh: bool },
}

/// `DecisionStore`'s `Debug`: every field but `tasks`, which is a closure and not `Debug`. The store stays `Debug` for
/// the front's diagnostics without printing the task reader itself.
impl std::fmt::Debug for DecisionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionStore")
            .field("global_dir", &self.global_dir)
            .field("chat_dir", &self.chat_dir)
            .field("state_root", &self.state_root)
            .field("owner_name", &self.owner_name)
            .field("cards", &self.cards)
            .field("rest_door", &self.rest_door)
            .field("seat_verb", &self.seat_verb)
            .field("node_verb", &self.node_verb)
            .field("land_verb", &self.land_verb)
            .field("ops", &self.ops)
            .field("owner_tasks", &self.owner_tasks)
            .field("break_glass", &self.break_glass)
            .field("project_add", &self.project_add)
            .field("project_account", &self.project_account)
            .field("room_move", &self.room_move)
            .field("panes", &self.panes)
            .field("tasks", &self.tasks.as_ref().map(|_| "bound"))
            .field("home_marks", &self.home_marks)
            .finish()
    }
}

/// The file names of the private lists that do not read now.
pub type PrivateLists = Arc<dyn Fn() -> Vec<&'static str> + Send + Sync>;

#[derive(Clone)]
struct Door<T>(T);

impl<T> std::fmt::Debug for Door<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Door")
    }
}

impl DecisionStore {
    pub fn new(global_dir: PathBuf, chat_dir: PathBuf, state_root: PathBuf) -> Self {
        let chat_settings = ChatSettings::new(&global_dir);
        let owner_names = fleetd_chat::needs_act::owner_names(&chat_settings);
        let owner_name = chat_settings.words("chat.owner_names").iter()
            .map(|s| s.trim()).find(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| ["LOGNAME", "USER", "LNAME", "USERNAME"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())))
            .unwrap_or_else(|| OWNER.to_owned());
        let fold = || {
            let mut cards = Cards::new(global_dir.join(DECISIONS_LEDGER), Bounds::default());
            cards.set_owner_names(owner_names.clone());
            cards.book.set_strict();
            Arc::new(Mutex::new(cards))
        };
        Self {
            shared: Arc::default(),
            cards: fold(),
            open_cards: fold(),
            asks_cache: Arc::new(Mutex::new(AsksCache::new(usize::MAX, usize::MAX))),
            global_dir, chat_dir, state_root, owner_name,
            rest_door: None, seat_verb: None, keeper_tell: None, node_verb: None, land_verb: None, ops: crate::live::Bound::default(), owner_tasks: crate::live::Bound::default(),
            break_glass: crate::live::Bound::default(), project_add: crate::live::Bound::default(), project_account: crate::live::Bound::default(), room_move: crate::live::Bound::default(), tasks: None, panes: None, choose: None, window: None, press: None, agent_pages: None, private_lists: None, own_home: Default::default(), started: Arc::default(), home_marks: Default::default(), home_asked: Default::default(), home_waiting: Default::default(),
        }
    }

    pub(crate) fn bind_shared(&self, rooms: Arc<crate::chat::shared::Rooms>) { crate::bound_once(&self.shared, rooms, "the shared rooms"); }

    /// Request-local HTML only. Never put messages in the held ledger, Home's
    /// counts, a notification, or the facts used by a second reader.
    pub(crate) fn add_room_questions(&self, data: &mut PageData) {
        if let Some(rooms) = self.shared.get() {
            let (rows, unread) = rooms.unanswered();
            if !rows.is_empty() { data.facts.insert("room_questions".into(), Value::Array(rows)); }
            if unread > 0 {
                data.facts.insert("room_questions_unread".into(), Value::Bool(true));
                data.facts.insert("room_questions_unread_why".into(), Value::String("a shared room did not answer".into()));
            }
        }
    }

    /// His open cards with those of the agents in shared rooms.
    fn with_shared(&self, mut queue: Value) -> Value {
        if let (Some(rooms), Some(cards)) = (self.shared.get(), queue["entries"].as_array_mut()) { cards.extend(rooms.cards()); }
        queue
    }

    /// Bind the seat domain's rest door, so a Rest press quiets a mid-turn seat as `fleet seat rest` does.
    pub fn with_rest_door(mut self, press: fleetd_seats::atrest::Press) -> Self { self.rest_door = Some(Door(press)); self }

    /// Bind the owner's seat verbs, so a press runs the verb his terminal runs.
    pub fn with_seat_verb(mut self, verb: crate::live::OwnerVerb) -> Self { self.seat_verb = Some(Door(verb)); self }

    pub(crate) fn seat_verb(&self) -> Option<&crate::live::OwnerVerb> { self.seat_verb.as_ref().map(|door| &door.0) }

    /// Bind the line to this page's keeper.
    pub fn with_keeper_tell(mut self, tell: KeeperTell) -> Self { self.keeper_tell = Some(Door(tell)); self }

    pub(crate) fn tell_keeper(&self, what: &str) -> Option<String> { self.keeper_tell.as_ref().and_then(|door| (door.0)(what).ok()) }

    /// The owner's own clock and the time now.
    fn clock(&self) -> (ConsoleSettings, Zone, i64) {
        let (stored, mut settings) = (ChatSettings::new(&self.global_dir), ConsoleSettings::default());
        settings.apply_overrides(&["clock.zone"].iter().filter_map(|k| Some(((*k).to_owned(), stored.lookup(k)?))).collect());
        let zone = owner_zone(&settings);
        (settings, zone, UtcTimestamp::now().map_or(0, |n| n.as_unix_f64() as i64))
    }

    /// `stamp` as his pages say a time.
    pub(crate) fn owner_time(&self, stamp: &str) -> String {
        let (_, zone, now) = self.clock();
        owner_when(stamp, &zone, now)
    }

    pub fn with_node_verb(mut self, verb: crate::live::OwnerVerb) -> Self { self.node_verb = Some(Door(verb)); self }

    pub(crate) fn node_verb(&self) -> Option<&crate::live::OwnerVerb> { self.node_verb.as_ref().map(|door| &door.0) }

    /// Bind the owner's land undo verb (`fleet land undo <commit> <why>`), so Work's TAKE OUT press runs
    /// the same door his terminal runs. The front binds it where it binds `seat_verb`.
    pub fn with_land_verb(mut self, verb: crate::live::OwnerVerb) -> Self { self.land_verb = Some(Door(verb)); self }

    pub(crate) fn land_verb(&self) -> Option<&crate::live::OwnerVerb> { self.land_verb.as_ref().map(|door| &door.0) }

    pub(crate) fn rest_door(&self) -> Option<&fleetd_seats::atrest::Press> { self.rest_door.as_ref().map(|door| &door.0) }

    /// Bind the front's in-process read ops so owner forms read duty 8's live task ledger.
    pub fn with_ops(mut self, ops: crate::live::LocalOp) -> Self { self.ops = crate::live::Bound(Some(ops)); self }

    pub(crate) fn ops(&self) -> Option<&crate::live::LocalOp> { self.ops.0.as_ref() }

    /// Bind his own task writes, so a press moves or comments on a task as his terminal does.
    pub fn with_owner_tasks(mut self, op: crate::live::LocalOp) -> Self { self.owner_tasks = crate::live::Bound(Some(op)); self }

    pub(crate) fn owner_tasks(&self) -> Option<&crate::live::LocalOp> { self.owner_tasks.0.as_ref() }

    /// Bind the release follower's break glass, which the door calls only for a request it proved to be his.
    pub fn with_break_glass(mut self, op: crate::live::LocalOp) -> Self { self.break_glass = crate::live::Bound(Some(op)); self }
    /// The Projects page's form runs `fleet projects add`'s own code through it.
    pub fn with_project_add(mut self, op: crate::live::LocalOp) -> Self { self.project_add = crate::live::Bound(Some(op)); self }
    pub(crate) fn project_add(&self) -> Option<&crate::live::LocalOp> { self.project_add.0.as_ref() }
    pub fn with_project_account(mut self, op: crate::live::LocalOp) -> Self { self.project_account = crate::live::Bound(Some(op)); self }
    pub(crate) fn project_account(&self) -> Option<&crate::live::LocalOp> { self.project_account.0.as_ref() }

    /// Bind only the keeper move, never a general command as the owner.
    pub fn with_room_move(mut self, op: crate::live::LocalOp) -> Self { self.room_move = crate::live::Bound(Some(op)); self }
    pub(crate) fn room_move(&self) -> Option<&crate::live::LocalOp> { self.room_move.0.as_ref() }

    pub(crate) fn break_glass(&self, op: &str, asked: Map<String, Value>) -> Result<Value, String> {
        self.break_glass.0.as_ref().map_or_else(|| Err("no release follower is bound here".to_owned()), |glass| glass(op, asked))
    }

    /// Bind duty 8's open task rows so `/on-you`'s owner-asks section reads state, owner, by-when and the link of each
    /// ask from the records (the same reader the Work page uses), never from a list typed by hand.
    pub fn with_tasks(mut self, tasks: TaskRows) -> Self { self.tasks = Some(tasks); self }
    pub fn with_pane_questions(mut self, read: PaneQuestionsRead) -> Self { self.panes = Some(Door(read)); self }
    /// Bind the press that answers one of them; unbound, each is answered in its window.
    pub fn with_pane_choose(mut self, choose: PaneChoose) -> Self { self.choose = Some(Door(choose)); self }

    /// Bind the read behind "Its window" on an agent's page (crate::window_view).
    pub fn with_pane_screen(mut self, read: crate::window_view::PaneScreen) -> Self { self.window = Some(Door(Arc::new(crate::window_view::WindowView::new(read)))); self }
    pub(crate) fn window_view(&self) -> Option<&crate::window_view::WindowView> { self.window.as_ref().map(|door| door.0.as_ref()) }
    /// Bind where an agent's web page is served from (crate::http agent_page); unbound, no page is reached.
    pub fn with_agent_pages(mut self, place: crate::http::AgentPlace) -> Self { self.agent_pages = Some(Door(Arc::new(crate::http::AgentPages::new(place)))); self }
    pub(crate) fn agent_pages(&self) -> Option<&crate::http::AgentPages> { self.agent_pages.as_ref().map(|door| door.0.as_ref()) }
    /// Bind which of the lists of private words do not read (`fleetd_gates` `ExportLists::missing`, by file name); unbound, none is said to.
    pub fn with_private_lists(mut self, missing: PrivateLists) -> Self { self.private_lists = Some(Door(missing)); self }
    pub fn with_own_home(self, own_home: fleetd_line::OwnHome) -> Self { Self { own_home, ..self } }
    pub(crate) fn private_lists_missing(&self) -> Vec<&'static str> { self.private_lists.as_ref().map(|door| (door.0)()).unwrap_or_default() }
    /// Bind the press of a key or a line into an agent's window; unbound, the route says it reaches none.
    pub fn with_pane_press(mut self, press: PanePress) -> Self { self.press = Some(Door(press)); self }

    /// Whether the last look at the agents' windows read a question in `seat`'s.
    pub(crate) fn waits_in_window(&self, seat: &str) -> bool {
        self.panes.as_ref().and_then(|read| (read.0)().ok()).is_some_and(|read| read.waiting.iter().any(|q| q.seat == seat))
    }

    /// His press on an option of a question in an agent's window.
    pub(crate) fn choose_in_pane(&self, fields: &Map<String, Value>) -> (u16, Value) {
        let of = |key: &str| fields.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
        let (Some(seat), Some(id), Some(choice)) = (of("seat"), of("id"), of("choice")) else { return (400, json!({"error": "seat, id and choice are required"})) };
        let Some(choose) = &self.choose else { return (503, json!({"error": "No agent's window is reached from here. Nothing was chosen."})) };
        match (choose.0)(seat, id, choice) { Ok(said) => (200, json!({"said": said})), Err(why) => (409, json!({"error": why})) }
    }

    /// `{seat, mark, key}` or `{seat, mark, line}`: 200 `{ok, said, mark, line?}`, else `{code, error}`.
    pub(crate) fn press_in_pane(&self, fields: &Map<String, Value>) -> (u16, Value) {
        let of = |key: &str| fields.get(key).and_then(Value::as_str);
        let press = match (of("key"), of("line")) {
            (Some(key), None) => Some(fleetd_seats::Press::Key(key)),
            (None, Some(line)) => Some(fleetd_seats::Press::Line(line)),
            _ => None,
        };
        let (Some(seat), Some(mark), Some(press)) = (of("seat").filter(|v| !v.is_empty()), of("mark"), press) else {
            return (400, json!({"code": "invalid_shape", "error": "seat, mark and one of key and line are required"}));
        };
        let Some(door) = &self.press else { return (503, json!({"code": "unbound", "error": "No agent's window is reached from here. Nothing was typed."})) };
        match (door.0)(seat, mark, press) {
            Ok(done) => {
                let mut body = json!({"ok": true, "said": done.said, "mark": done.mark});
                if let Some(line) = done.line { body["line"] = json!(line); }
                (200, body)
            }
            Err(no) => {
                let status = match no.code { "newline" | "empty" | "bad_key" => 400, "gone" => 404, _ => 409 };
                (status, json!({"code": no.code, "error": no.why}))
            }
        }
    }

    /// Note that the press he made at `at` starts `seat`, whose record dated `was`; with no `done` word, that an earlier
    /// press is no longer news.
    pub(crate) fn note_started(&self, seat: &str, at: f64, was: Option<f64>, done: Option<&'static str>) {
        let mut started = self.started.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        started.retain(|name, s| s.seen.elapsed() < PRESS_KEPT && name != seat);
        if let Some(done) = done { started.insert(seat.to_owned(), Start { seen: std::time::Instant::now(), at, was, done }); }
    }

    /// What became of his press on `seat`: done once its record dates a later start than it did and names the process
    /// that was proved for it (a start is published before the proof, with no process).
    pub(crate) fn pressed(&self, seat: &str) -> Option<Pressed> {
        let s = *self.started.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(seat)?;
        let record = crate::owner_reads::read_json_opt(&fleetd_seats::record::record_path(&self.state_root, seat), 1 << 20).ok().flatten();
        let up = record.filter(|r| r.0.get("session_pid").is_some_and(|pid| !pid.is_null())).and_then(|r| r.0.get("started_at").and_then(Value::as_f64));
        let fresh = s.seen.elapsed() < STARTING_MAX;
        Some(match up.filter(|up| s.was.is_none_or(|was| *up > was)) {
            Some(up) => Pressed::Done {
                said: format!("{seat} {}, {} s.", s.done, (up - s.at).max(0.0).round()),
                fresh: fresh || (now_s() as f64 - up).abs() < STARTING_MAX.as_secs_f64(),
            },
            None => Pressed::Waiting { fresh },
        })
    }

    pub(crate) fn global_dir(&self) -> &Path { &self.global_dir }
    pub(crate) fn chat_dir(&self) -> &Path { &self.chat_dir }
    pub(crate) fn state_root(&self) -> &Path { &self.state_root }
    /// The most one whole document (a settings file, a register) may weigh that a page or a press of this store reads.
    pub(crate) fn max_bytes(&self) -> usize { 4 << 20 }
    pub fn owner_name(&self) -> &str { &self.owner_name }
    /// The owner's clock (`clock.zone`), loaded from zoneinfo. Every owner-facing time reads through this.
    pub fn owner_zone(&self) -> Zone { self.clock().1 }
    fn cards_path(&self) -> PathBuf { self.global_dir.join(DECISIONS_LEDGER) }
    fn asks_path(&self) -> PathBuf { self.global_dir.join(ASKS_LEDGER) }

    /// The last row per id of the asks ledger, streamed line by line whatever its size (nothing shortens it),
    /// stat-keyed cached by `(dev, ino, len, mtime, ctime)` so unchanged draws read 0 bytes.
    fn read_jsonl_latest(&self, path: &Path) -> Result<Arc<BTreeMap<String, Value>>, String> {
        use std::io::BufRead;
        let (p, line_max) = (path.display(), 256 * 1024);
        let clear_cache = || {
            self.asks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(path);
        };
        let pre_stamp = match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                let stamp = meta_stamp_of(&meta);
                if stamp.settled() {
                    let guard = self.asks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(entry) = guard.peek(path) {
                        if entry.stamp == stamp {
                            return Ok(Arc::clone(&entry.latest));
                        }
                    }
                }
                Some(stamp)
            }
            Ok(_) => {
                clear_cache();
                None
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                clear_cache();
                return Ok(Arc::new(BTreeMap::new()));
            }
            Err(_) => {
                clear_cache();
                None
            }
        };
        let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                clear_cache();
                return Ok(Arc::new(BTreeMap::new()));
            }
            Err(e) => {
                clear_cache();
                return Err(format!("cannot open {p}: {e}"));
            }
        };
        if !file.metadata().map_err(|e| { clear_cache(); format!("cannot stat {p}: {e}") })?.is_file() {
            clear_cache();
            return Err(format!("{p} is not a regular file"));
        }
        let (mut rdr, mut latest, mut line, mut idx) = (io::BufReader::new(file), BTreeMap::new(), Vec::new(), 0usize);
        loop {
            line.clear();
            let n = (&mut rdr).take(line_max as u64 + 1).read_until(b'\n', &mut line)
                .map_err(|e| { clear_cache(); format!("cannot read {p}: {e}") })?;
            if n == 0 { break; }
            idx += 1;
            if line.len() > line_max {
                clear_cache();
                return Err(format!("{p} line {idx} exceeds {line_max} byte limit"));
            }
            if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
            let row: Value = serde_json::from_slice(&line).map_err(|e| {
                clear_cache();
                format!("{p} line {idx} invalid JSON: {e}")
            })?;
            let Some(obj) = row.as_object() else { continue };
            if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                latest.insert(id.to_owned(), row);
            }
        }
        let post_stamp = rdr.into_inner().metadata().ok().map(|m| meta_stamp_of(&m));
        let latest = Arc::new(latest);
        if let (Some(pre), Some(post)) = (pre_stamp, post_stamp) {
            if pre == post && post.settled() {
                let bytes = asks_held_bytes(&latest);
                self.asks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(path.to_path_buf(), AsksCacheEntry {
                    stamp: post,
                    latest: Arc::clone(&latest),
                }, bytes);
            }
        }
        Ok(latest)
    }

    /// The chat a card's DM goes through: this door's chat store.
    fn chat(&self) -> StoreChat {
        StoreChat::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global_dir)
    }

    /// [`DecisionStore::chat`] with what he typed for this press (`said`), which the page sends apart from the words its own buttons
    /// write. It is one of the press's own fields, or it is not taken. With nothing typed it is a press alone: the card and the option.
    fn chat_said(&self, payload: &Row, from: Option<&Sender>) -> StoreChat {
        let said = sk(payload, "said").trim().to_owned();
        if said.is_empty() {
            return self.chat().with_press(from, format!("{} {}", sk(payload, "id"), sk(payload, "choice")).trim());
        }
        let stands = ["context", "comment", "text", "because", "title"].iter().any(|k| sk(payload, k).trim() == said);
        self.chat().with_said(from.filter(|_| stands), &said)
    }

    /// The cards for one press or one read. A press that panicked mid-arm poisons the lock; the ledger, not this fold,
    /// is the record, and the fold catches up to it on its next read, so the door reads on.
    fn cards(&self) -> std::sync::MutexGuard<'_, Cards> { self.cards.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

    /// Every word his rulings on `key` named (`Cards::every_ruled_word`), the ledger read first.
    pub(crate) fn every_ruled_word(&self, key: &str) -> Result<std::collections::BTreeSet<String>, String> {
        let mut cards = self.cards();
        cards.book.read()?;
        Ok(cards.every_ruled_word(key))
    }

    pub fn web_queue(&self) -> Value {
        self.cards().web_queue(&self.chat())
    }

    /// Open-cards projection without `dm_present` checks on delivered cards (`waiting_cards` and `/home` tile).
    fn open_queue(&self) -> Value {
        match gone(&self.cards_path()) {
            Some(why) => json!({"unavailable": true, "why": why}),
            None => self.with_shared(self.open_cards.lock().unwrap_or_else(std::sync::PoisonError::into_inner).open_queue()),
        }
    }

    pub fn handle_post(&self, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
        self.handle_post_from(path, payload, None)
    }

    /// [`DecisionStore::handle_post`] for a press whose door knows who pressed and the device it came `from`. Every write of
    /// this store stands under the owner's name ([`Self::owner_name`]), so nobody else writes here.
    pub fn handle_post_from(&self, path: &str, payload: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        if from.is_some_and(|from| !from.is_his()) { return Some(err_json(403, crate::chat::NOT_YOURS)); }
        match path {
            post::VERDICT => Some(self.verdict_route(payload, WEB, from)),
            post::DELIVER => Some(self.deliver_route(payload)),
            post::COMMENT => Some(self.comment_route(payload, from)),
            post::FILE => Some(self.file_route(payload, from)),
            post::REVISE => Some(self.revise_request_route(payload, from)),
            post::WITHDRAW => Some(self.withdraw_route(payload, from)),
            post::DISMISS => Some(self.dismiss_route(payload, from)),
            post::POSTURE => Some(self.post_posture(payload)),
            _ => crate::owner_writes_dispatch::handle_post(self, path, payload),
        }
    }

    pub(crate) fn verdict_route(&self, payload: &Row, by: By<'_>, from: Option<&Sender>) -> (u16, Value) {
        let (rid, choice) = (field(payload, "id"), field(payload, "choice"));
        if rid.is_empty() || choice.is_empty() { return err_json(400, "id and choice are required"); }
        let rev = match parse_rev(payload.get("rev")) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let asked_there = |rooms: &Arc<crate::chat::shared::Rooms>| rooms.answer(&rid, &choice, &sk(payload, "comment"), rev.and_then(|r| u64::try_from(r).ok()), &self.owner_name, from);
        if let Some(answer) = self.shared.get().and_then(asked_there) { return answer; }
        let chat = self.chat_said(payload, from);
        let mut cards = self.cards();
        let row = match cards.decide(&rid, &choice, &sk(payload, "comment"), by, rev) {
            Err(Refused::No(why)) if why == fleetd_chat::owner_cards::WINDOW_REFUSAL => return err_json(403, why),
            Ok(row) => row,
            Err(Refused::Stale(why, now)) => return (409, json!({"error": why, "code": "stale_rev", "rev": now})),
            Err(Refused::Withdrawn(why)) => return err_code(409, why, "withdrawn"),
            Err(why) => return card_refusal(why),
        };
        let delivered = cards.deliver(&chat, &rid);
        let verdict = row.get("verdict").cloned().unwrap_or(Value::Null);
        let status = delivered.as_ref().map_or_else(|_| row.get("status"), |(d, _)| d.get("status"));
        let mut out = json!({"ok": true, "id": rid, "choice": verdict["choice"], "label": verdict["label"], "status": status,
            "delivered": delivered.is_ok()});
        // What his press wrote, said where he pressed (assets/console_decide.js).
        if let Some(set) = verdict["set"].as_str().filter(|set| !set.is_empty()) { out["said"] = json!(format!("Set: {set} Your agent is told.")); }
        if let Err(why) = delivered { out["delivery_error"] = json!(why.text()); }
        (200, out)
    }

    fn deliver_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().deliver(&self.chat(), &rid) {
            Err(why) => card_refusal(why),
            Ok((row, _)) => (200, json!({"ok": true, "id": rid, "status": row.get("status"), "delivered_ref": sk(&row, "delivered_ref")})),
        }
    }

    fn comment_route(&self, payload: &Row, from: Option<&Sender>) -> (u16, Value) {
        let (rid, text) = (field(payload, "id"), field(payload, "text"));
        if rid.is_empty() || text.is_empty() { return err_json(400, "id and text are required"); }
        match self.cards().comment(&self.chat_said(payload, from), &rid, &text, WEB) {
            Err(Refused::Withdrawn(why)) => err_code(409, why, "withdrawn"),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    fn file_route(&self, payload: &Row, from: Option<&Sender>) -> (u16, Value) {
        let to = sk(payload, "to");
        let to = to.trim().trim_start_matches('@');
        if !to.is_empty() && fleetd_chat::owner_cards::Chat::on_roster(&self.chat(), to) == Some(false) {
            return err_json(400, format!("No agent is called {to}. Nothing was sent."));
        }
        if let Some(word) = crate::owner_writes_b2::set_aside_word(&self.global_dir, &self.state_root, to) {
            return err_json(409, format!("{to} is {word}; nobody reads requests to it. Nothing was sent."));
        }
        match self.cards().file_request(&self.chat_said(payload, from), &sk(payload, "title"), &sk(payload, "context"), None, &sk(payload, "to"), WEB, Vec::new(), crate::chat::once_of(payload).unwrap_or_default()) {
            Err(why) => err_json(400, why),
            Ok((row, problem)) => answered(json!({"ok": true, "id": row.get("id"), "title": row.get("title"), "to": sk(&row, "to"), "status": row.get("status")}), problem),
        }
    }

    fn revise_request_route(&self, payload: &Row, from: Option<&Sender>) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        let rev = match parse_rev(payload.get("rev")) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let mut cards = self.cards();
        if let Err(why) = cards.book.read() { return err_json(503, format!("decision ledger unavailable: {why}")); }
        let Some(existing) = cards.book.rows.get(&rid) else {
            return err_json(400, format!("no such decision card: {rid} (fleet decide list)"));
        };
        let options = existing.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
        match cards.revise(&self.chat_said(payload, from), &rid, &sk(payload, "context"), options, &sk(payload, "title"), rev, WEB, None, &Map::new()) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => answered(json!({"ok": true, "id": rid, "rev": row.get("rev"), "status": row.get("status")}), problem),
        }
    }

    fn withdraw_route(&self, payload: &Row, from: Option<&Sender>) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().withdraw(&self.chat_said(payload, from), &rid, &sk(payload, "because"), WEB) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    /// When a card he puts off now waits for him again, and the same in his own clock: `console.not_now_hour` in the
    /// morning. Read at the press, so a changed hour needs no restart.
    fn not_now(&self) -> (i64, String) {
        let (settings, zone, now) = self.clock();
        let until = in_the_morning(&zone, settings.not_now_hour.min(23) as i64, now);
        (until, owner_when(&until.to_string(), &zone, now))
    }

    /// Done, Not now (`later`) or Send (his words as the answer, an ask only) on anything that waits for him; the seat that asked is told.
    fn dismiss_route(&self, payload: &Row, from: Option<&Sender>) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        let kind = field(payload, "kind");
        let ledger = OwnerLedger::of_kind(&kind);
        if ledger.is_none() && !kind.is_empty() { return err_json(400, "kind is decision or ask"); }
        let mut asks = Book::new(self.asks_path(), Bounds::default(), false);
        asks.set_strict();
        let (words, (until, back)) = (sk(payload, "because"), self.not_now());
        let later = payload.get("later") == Some(&Value::Bool(true));
        // Send is the dismiss button with a value: his words are the answer, not a note on a Done.
        let press = if later { Press::NotNow { until, back: &back } } else if sk(payload, "send") == "send" { Press::Answer(&words) } else { Press::Done(&words) };
        match self.cards().press(&mut asks, &self.chat_said(payload, from), ledger, &rid, press, WEB) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(Refused::Withdrawn(why)) => err_code(409, why, "withdrawn"),
            Err(Refused::Dismissed(why)) => err_code(409, why, "dismissed"),
            Err(why) => card_refusal(why),
            Ok((row, problem)) if later => answered(json!({"ok": true, "id": rid, "status": row.get("status"), "back": back}), problem),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    pub fn read_posture(&self) -> Value {
        json!({ "away": self.read_away() })
    }

    fn read_away(&self) -> Value {
        let store = fleetd_chat::store::resolve_chat_store(&self.global_dir, Some((&self.chat_dir, &self.state_root)));
        let read = fleetd_chat::whereheis::read(&store, now_s() as i64);
        let mut away = match owneraway::read(&self.chat_dir) {
            owneraway::Flag::Present => json!({"state": "present", "fp": fp_hash("present")}),
            owneraway::Flag::Unknown(why) => json!({"state": "unknown", "fp": fp_hash(&why), "why": why}),
            owneraway::Flag::Away { by, via, since } => {
                let (by, via) = (by.unwrap_or_default(), via.unwrap_or_default());
                json!({
                    "state": "away", "owner_door": owneraway::is_owner_rail(&via, &self.prompt_door_prefix()),
                    "fp": fp_hash(&format!("away|{by}|{via}")), "t": since.map(|t| t as i64), "by": by, "via": via,
                })
            }
        };
        away["where"] = json!({"place": read.place.word(), "why": read.why, "since": read.since});
        away
    }

    /// The door a typed `/away` is recorded under.
    fn prompt_door_prefix(&self) -> String {
        owneraway::PROMPT_DOOR_PREFIX.to_owned()
    }

    pub fn post_posture(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let res: Result<&'static str, String> = match trim_str(payload.get("action")) {
            "away" => self.declare_away(),
            "back" => self.lift_away(),
            _ => return self.posture_err("action must be \"away\" or \"back\""),
        };
        match res {
            Ok(said) => (200, json!({"ok": true, "said": said, "posture": self.read_posture()})),
            Err(why) => self.posture_err(not_saved(&why)),
        }
    }

    fn posture_err(&self, error: impl Into<String>) -> (u16, Value) {
        (400, json!({"error": error.into(), "code": "refused", "posture": self.read_posture()}))
    }

    fn declare_away(&self) -> Result<&'static str, String> {
        match owneraway::declare(&self.chat_dir, &self.owner_name, "web")? {
            owneraway::Declared::Published => Ok("The record now says you are away. No agent is told or woken: tell the one that should know."),
            owneraway::Declared::Standing(_) => Ok("The record already says you are away."),
        }
    }

    fn lift_away(&self) -> Result<&'static str, String> {
        Ok(if owneraway::lift(&self.chat_dir)? {
            "Welcome back."
        } else {
            "You were not marked away."
        })
    }

    /// The task rows marked as his, read now, without scanning `owner-words.jsonl` (`waiting_cards` and `/home` tile
    /// never render proven owner words; only `/on-you` does).
    fn marks(&self, settings: &ConsoleSettings) -> Marks {
        let rows = self.tasks.as_ref().map_or_else(|| Err(crate::home_work::TASKS_NOT_BOUND.to_owned()), |tasks| tasks());
        let (marked, why) = self.read_owner_asks_inner(settings, rows, false);
        let marked = match marked { Value::Array(rows) => rows, _ => Vec::new() };
        (marked, why.filter(|why| why != crate::home_work::TASKS_NOT_BOUND))
    }

    /// [`Self::marks`] as read at most `held_s` ago, or as [`crate::cache::Kept::read`] gives the one before.
    fn held_marks(&self, settings: &ConsoleSettings, held_s: f64, by: Option<std::time::Instant>) -> Option<(Marks, u64)> {
        let (me, settings) = (self.clone(), settings.clone());
        self.home_marks.read(held_s, by, move || me.marks(&settings))
    }

    /// Home's numbers of [`crate::his_asks`]; None when its file does not read.
    fn asked_of_the_record(&self, settings: &ConsoleSettings) -> Option<Value> {
        let tasks = self.tasks.as_ref().and_then(|tasks| tasks().ok()).unwrap_or_default();
        let rows = self.his_asks(settings, &tasks, list(&self.open_queue(), "requests")).ok()?;
        Some(crate::his_asks::tile(&rows))
    }

    /// The cards and the asks, without drawing a page. A ledger that does not read is an error, never a count of zero.
    fn waiting_reads(&self, project_of: &impl Fn(&str) -> Option<String>) -> Result<(Value, Vec<Value>), String> {
        both_read((self.open_queue(), self.ask_rows(project_of)))
    }

    /// The questions standing in agents' own windows, each as the page's row, and the windows that were not read; None when
    /// no reader is bound.
    fn pane_rows(&self) -> Option<Result<(Vec<Value>, Value), String>> {
        let read = self.panes.as_ref()?;
        Some((read.0)().map(|read| {
            let rows = read.waiting.into_iter().map(|q| {
                let options: Vec<Value> = q.choices.iter().filter(|c| c.offered && self.choose.is_some()).map(|c| json!({"label": c.label, "detail": c.more})).collect();
                json!({"id": q.id(), "seat": q.seat, "words": q.words, "since": q.since, "options": options})
            }).collect();
            (rows, json!(read.unread))
        }))
    }

    /// The rows of [`crate::his_asks`], or why the file did not read. `tasks` are the open task rows.
    fn his_asks(&self, settings: &ConsoleSettings, tasks: &[Value], requests: &[Value]) -> Result<Vec<Value>, String> {
        let path = self.global_dir.join(crate::his_asks::FILE);
        if !path.is_file() { return Err(format!("{} is not there", path.display())); }
        let latest = self.read_jsonl_latest(&path)?;
        let gone = fleetd_chat::owner_words_withdrawn(&self.owner_record_path())?;
        // Waiting for him as On You's cards say it: the row's marks or words, or a live stand-down on him, and not
        // while his answer to it stands.
        let says = |row: &Value| fleetd_infra::owner_wait::waits_on_owner(row, &self.owner_name, &settings.owner_wait_phrases);
        let owner_waits = |row: &Value| {
            let stood = rests_until(row, now_s()).is_some() && says(&json!({"next": str_field(&row["standdown"], "reason")}));
            let asked = fleetd_infra::owner_wait::last_asked(row);
            (stood || says(row)) && close_proposal(row).is_none()
                && fleetd_infra::owner_wait::answered(str_field(row, "id"), asked, requests.iter().filter_map(Value::as_object)).is_none()
        };
        Ok(crate::his_asks::rows(&latest, tasks, owner_waits, gone))
    }

    /// [`crate::his_asks::wishes`], or why the record of what he took back did not read.
    fn wishes(&self, settings: &ConsoleSettings) -> Result<Vec<Value>, String> {
        let gone = fleetd_chat::owner_words_withdrawn(&self.owner_record_path())?;
        let chat = fleetd_chat::store::ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global_dir);
        Ok(crate::his_asks::wishes(&chat, &fleetd_chat::needs_act::owner_names(&ChatSettings::new(&self.global_dir)), gone, |leads| {
            let leads: Vec<(&str, &str, &str)> = leads.iter().map(|lead| (*lead, "its program", "")).collect();
            crate::sensors::statuses(&leads, &self.state_root, &self.global_dir, &crate::ReadLimits::from_settings(settings))
        }))
    }

    fn his_asks_stamps(&self) -> HisAsksStamps {
        (
            FileStamp::of_file(&self.global_dir.join(crate::his_asks::FILE)),
            FileStamp::of_file(&fleetd_infra::ownerwords::withdrawn_path(&self.owner_record_path())),
        )
    }

    /// What he asked for: the record's counts when its file reads, else as On You's own list counts it. Home's tile says
    /// these. No draw somebody waits for (`by`) reads any of it: the reading is beside it, and held as long as Home is,
    /// except when `his-asks.jsonl` or `owner-words.withdrawn.jsonl` moved.
    pub(crate) fn read_asked(&self, settings: &ConsoleSettings, by: Option<std::time::Instant>) -> Value {
        let ttl = settings.page_ttl_s("home");
        let stamps = self.his_asks_stamps();
        let (me, settings) = (self.clone(), settings.clone());
        let Some(((fact, under, _), age)) = self.home_asked.read_when(
            ttl,
            |(_, _, kept)| *kept == stamps,
            by,
            move || {
                let now_stamps = me.his_asks_stamps();
                let (fact, under) = me.asked_now(&settings, ttl);
                (fact, under, now_stamps)
            },
        ) else { return json!({"state": "unknown", "why": NOT_READ_YET}) };
        if fact["state"] == "ok" { dated(fact, age + under, ttl) } else { fact }
    }

    /// [`Self::read_asked`]'s reading, and the age of the task rows under it.
    fn asked_now(&self, settings: &ConsoleSettings, ttl: f64) -> (Value, u64) {
        let unknown = |why: &str| (json!({"state": "unknown", "why": why}), 0);
        if self.global_dir.join(crate::his_asks::FILE).is_file() {
            if let Some(asked) = self.asked_of_the_record(settings) { return (asked, 0) }
        }
        if self.tasks.is_none() { return unknown(crate::home_work::TASKS_NOT_BOUND); }
        // Nobody waits here: a read of the task rows already under way is waited for, not made twice.
        let by = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let Some(((mut asks, why), age)) = self.held_marks(settings, ttl, Some(by)) else { return unknown(NOT_READ_YET) };
        if let Some(why) = why { return unknown(&why); }
        let queue = self.open_queue();
        mark_answered(&mut asks, list(&queue, "requests"));
        let (late, _) = late_and_waiting(&asks, &owner_zone(settings), now_s());
        // As On You's sentence counts them: the labelled asks, and the requests filed from that page.
        let filed = list(&queue, "requests").iter().filter(|r| str_field(r, "status") == "open").count();
        let sent = match self.wishes(settings) { Ok(wishes) => crate::his_asks::unanswered(&wishes), Err(why) => return unknown(&why) };
        (json!({"state": "ok", "late": late, "open": asks.len() + filed + sent}), age)
    }

    /// Home's share of On You: the size of its list, split as it says it, and the card it opens with.
    pub(crate) fn read_on_you_tile(&self, settings: &ConsoleSettings, by: Option<std::time::Instant>) -> Value {
        let unknown = |why: String| json!({"state": "unknown", "why": why});
        let ttl = settings.page_ttl_s("home");
        // The cards and the asks are read anew at each draw, beside it. The tile names no project, so no registry is read.
        let me = self.clone();
        let Some((read, cards_age)) = self.home_waiting.read(0.0, by, move || (me.open_queue(), me.ask_rows(&|_| None))) else { return unknown(NOT_READ_YET.to_owned()) };
        let (queue, asks) = match both_read(read) {
            Ok(read) => read,
            Err(why) => return unknown(why),
        };
        let Some(((mut owner_asks, tasks_why), age)) = self.held_marks(settings, ttl, by) else { return unknown(NOT_READ_YET.to_owned()) };
        let read = self.pane_rows();
        let panes = read.as_ref().and_then(|read| read.as_ref().ok()).map_or(&[][..], |read| read.0.as_slice());
        mark_answered(&mut owner_asks, list(&queue, "requests"));
        let waits = waiting_now(panes, list(&queue, "entries"), &asks, &owner_asks, now_s());
        let (questions, to_do) = (waits.questions.len(), waits.errands.len() + waits.tasks.len());
        if let Some(why) = tasks_why.filter(|_| questions + to_do + waits.panes.len() == 0) { return unknown(why); }
        let first = waits.questions.iter().map(|c| first_waiting(c, false)).chain(waits.errands.iter().map(|r| first_waiting(r, true)))
            .min_by(|a, b| a.0.cmp(&b.0)).map(|(_, first)| first)
            .or_else(|| waits.tasks.first().map(|r| said(task_title(r), r)))
            .unwrap_or(Value::Null);
        let mut tile = json!({"state": "ok", "decisions": questions, "asks": to_do, "vague_asks": asks_waiting(&asks).1.len(), "first": first});
        match &read {
            // The question's words stay on the page: Home is read by people who are not signed in.
            Some(Ok(_)) => {
                if let Some(q) = waits.panes.first() { tile["first"] = json!({"title": pane_title(str_field(q, "seat"))}); }
                tile["panes"] = json!(waits.panes.len());
            }
            Some(Err(_)) => tile["panes_unread"] = json!(true),
            None => {}
        }
        dated(tile, age.max(cards_age), ttl)
    }

    /// The open-card ledger as the page reads it; one that is gone, or does not read, says so.
    fn queue(&self) -> Value {
        match gone(&self.cards_path()) {
            Some(why) => json!({"unavailable": true, "why": why}),
            None => self.with_shared(self.web_queue()),
        }
    }

    /// The registered project of a seat's name. The registry is read at the first name asked, once: the seat waker asks at
    /// each look, and with no card there is no name.
    fn projects(&self) -> impl Fn(&str) -> Option<String> + '_ {
        let projects = std::cell::LazyCell::new(|| fleetd_chat::owner_cards::registered_projects(&self.global_dir).unwrap_or_default());
        move |seat| fleetd_chat::owner_cards::project_of(&projects, seat).map(str::to_owned)
    }

    /// The asks not yet reported, oldest first, each as the page's row.
    fn ask_rows(&self, project_of: &impl Fn(&str) -> Option<String>) -> Result<Vec<Value>, String> {
        let asks = gone(&self.asks_path()).map_or_else(|| self.read_jsonl_latest(&self.asks_path()), Err)?;
        let mut open: Vec<Value> = asks.values()
            .filter(|r| str_field(r, "status") != "reported")
            .map(|r| {
                let mut row = json!({
                    "id": str_field(r, "id"), "ts": str_field(r, "ts"), "ask": str_field(r, "ask"),
                    "source": str_field(r, "source"), "needs": r.get("needs").cloned().unwrap_or(Value::Null),
                    // The ask's own due, carried as the ledger wrote it (a NUMBER epoch: `fleet asks add --due`
                    // stores a whole second for a stamp, a float for `Nd`/`Nh`/`Nm`). Dropped here, the page's
                    // by-when read "no date" and the due sort keyed on nothing for every ask row.
                    "due": r.get("due").cloned().unwrap_or(Value::Null),
                    "status": str_field(r, "status"), "done_ref": r.get("done_ref").cloned().unwrap_or(Value::Null),
                });
                if let Some(at) = r.as_object().and_then(back_at) { row["back_at"] = json!(at); }
                for said in SAYS_WHAT.iter().filter(|k| !str_field(r, k).is_empty()) { row[*said] = r[*said].clone(); }
                if !str_field(r, "seat").is_empty() { row["seat"] = r["seat"].clone(); }
                // Said apart from the words, so a reader who does not get them still sees that something waits.
                if says_what(r) { row["errand"] = Value::Bool(true); }
                if let Some(project) = r.as_object().and_then(asker_of).and_then(|seat| project_of(&seat)) { row["project"] = Value::String(project); }
                row
            }).collect();
        open.sort_by_key(ts_id_key);
        Ok(open)
    }

    /// What On You says waits for him now, read without drawing it; a record that does not read is an error, never a
    /// count of zero.
    fn with_waits<T>(&self, settings: &ConsoleSettings, project_of: &impl Fn(&str) -> Option<String>, look: impl FnOnce(&Waits<'_>) -> T) -> Result<T, String> {
        let (queue, asks) = self.waiting_reads(project_of)?;
        let (mut owner_asks, tasks_why) = self.marks(settings);
        mark_answered(&mut owner_asks, list(&queue, "requests"));
        if let Some(why) = tasks_why { return Err(why); }
        let panes = self.pane_rows().transpose()?.map_or_else(Vec::new, |read| read.0);
        Ok(look(&waiting_now(&panes, list(&queue, "entries"), &asks, &owner_asks, now_s())))
    }

    /// Each card On You counts, as the project the page puts it in and the seat that asked. The pane host's waiting note
    /// counts these ([`fleetd_seats::duty::WaitingRead`]).
    pub fn waiting_cards(&self, settings: &ConsoleSettings) -> Result<Vec<fleetd_seats::duty::WaitingCard>, String> {
        let project_of = self.projects();
        let card = |seat: Option<String>| (seat.as_deref().and_then(&project_of), seat);
        let named = |seat: &str| Some(seat.to_owned()).filter(|s| !s.is_empty() && *s != self.owner_name);
        self.with_waits(settings, &project_of, |waits| {
            waits.panes.iter().map(|q| card(named(str_field(q, "seat"))))
                .chain(waits.questions.iter().map(|c| (card_project(c, &project_of), named(str_field(c, "asker")))))
                .chain(waits.errands.iter().map(|r| (r.get("project").and_then(Value::as_str).map(str::to_owned), r.as_object().and_then(asker_of))))
                .chain(waits.tasks.iter().map(|r| card(named(str_field(r, "owner")))))
                .collect()
        })
    }

    pub(crate) fn waiting_titles(&self, settings: &ConsoleSettings) -> Result<Vec<(bool, String, String)>, String> {
        self.with_waits(settings, &|_| None, |waits| {
            let at = |row: &Value, key: &str| stamp_epoch(&field_str(row, key)).unwrap_or(0.0);
            let mut titled: Vec<(f64, bool, String, String)> = waits.panes.iter().map(|q| (at(q, "since"), true, spoken_title(str_field(q, "words"), str_field(q, "seat")), field_str(q, "seat")))
                .chain(waits.questions.iter().map(|c| (at(c, "ts"), true, spoken_title(str_field(c, "title"), str_field(c, "asker")), field_str(c, "asker"))))
                .chain(waits.errands.iter().map(|r| {
                    let what = [str_field(r, "do"), str_field(r, "ask")].into_iter().find(|w| !w.is_empty()).unwrap_or_default();
                    (at(r, "ts"), false, spoken_title(what, str_field(r, "seat")), r.as_object().and_then(asker_of).unwrap_or_default())
                }))
                .chain(waits.tasks.iter().map(|r| (at(r, "since"), false, spoken_title(task_title(r), str_field(r, "owner")), field_str(r, "owner"))))
                .collect();
            titled.sort_by(|a, b| b.0.total_cmp(&a.0));
            titled.into_iter().map(|(_, question, title, seat)| (question, title, seat)).collect()
        })
    }

    /// For the picture of this Fleet at a project's home (http/picture.rs): what waits for him, in the order and with the titles a
    /// visitor reads here, and each question asked or answered since `from`. What he filed himself is his own words and in neither.
    /// The task rows are the ones Home holds, waited for until `by`.
    pub(crate) fn pictured(&self, settings: &ConsoleSettings, from: f64, by: std::time::Instant) -> Result<(Vec<Value>, Vec<Value>), String> {
        let project_of = self.projects();
        let (queue, asks) = self.waiting_reads(&project_of)?;
        let ((mut owner_asks, tasks_why), _) = self.held_marks(settings, settings.page_ttl_s("home"), Some(by)).ok_or(NOT_READ_YET)?;
        if let Some(why) = tasks_why { return Err(why); }
        mark_answered(&mut owner_asks, list(&queue, "requests"));
        let panes = self.pane_rows().transpose()?.map_or_else(Vec::new, |read| read.0);
        let waits = waiting_now(&panes, list(&queue, "entries"), &asks, &owner_asks, now_s());
        let row = |r: &Value, at: &str, title: String, seat: &str| json!({"id": str_field(r, "id"), "at": stamp_epoch(&field_str(r, at)), "title": title, "seat": seat, "project": project_of(seat)});
        let needs = waits.panes.iter().map(|q| row(q, "since", pane_title(str_field(q, "seat")), str_field(q, "seat")))
            .chain(waits.questions.iter().map(|c| {
                let mut said = row(c, "ts", str_field(c, "title").to_owned(), str_field(c, "asker"));
                said["project"] = json!(card_project(c, &project_of));
                said
            }))
            .chain(waits.errands.iter().map(|r| row(r, "ts", "Something only you can do".to_owned(), errand_from(r))))
            .chain(waits.tasks.iter().map(|r| row(r, "since", task_title(r).to_owned(), str_field(r, "owner")))).collect();
        let mut cards = self.cards();
        cards.book.read()?;
        let mut lately = Vec::new();
        for card in cards.book.rows.values().filter(|card| !filed_by_owner(card) && sk(card, "status") != WITHDRAWN) {
            let asker = sk(card, "asker");
            // As the page puts it: the project it is for, else its asker's.
            let project = Some(sk(card, FOR)).filter(|named| !named.is_empty()).or_else(|| project_of(&asker));
            let mut add = |kind: &str, at: &str, who: &str| if let Some(at) = stamp_epoch(at).filter(|at| *at >= from) {
                lately.push(json!({"kind": kind, "at": at, "title": sk(card, "title"), "seat": who, "project": project}));
            };
            add("asked", &sk(card, "ts"), &asker);
            if let Some(answer) = card.get("verdict").and_then(Value::as_object) { add("answered", &sk(answer, "ts"), cards.answered_by(answer).as_deref().unwrap_or(&self.owner_name)); }
        }
        Ok((needs, lately))
    }

    pub fn read_on_you(&self, settings: &ConsoleSettings) -> PageData {
        let mut queue = self.queue();
        let project_of = self.projects();
        // Each card says which project it is for, or whose agent asks.
        for card in queue.get_mut("entries").and_then(Value::as_array_mut).into_iter().flatten() {
            if card["shared"] == true { continue; }
            if let Some(project) = card_project(card, &project_of) { card["project"] = Value::String(project); }
        }
        let mut reports = Vec::new();
        let (decisions, decisions_why) = if queue.get("unavailable").and_then(Value::as_bool) == Some(true) {
            let why = queue.get("why").and_then(Value::as_str).unwrap_or("unknown").to_owned();
            reports.push(SourceReport::unknown("owner decision ledger", &self.cards_path(), true, &why));
            (Value::Null, Value::String(why))
        } else {
            reports.push(SourceReport::ready("owner decision ledger", &self.cards_path(), true, 0));
            (queue, Value::Null)
        };
        // One read of the task record per draw: the owner's own asks, and the owner of a task an errand names.
        let rows = self.tasks.as_ref().map_or_else(|| Err(crate::home_work::TASKS_NOT_BOUND.to_owned()), |tasks| tasks());
        let (asks, asks_why) = match self.ask_rows(&project_of) {
            Ok(mut open) => {
                reports.push(SourceReport::ready("owner ask ledger", &self.asks_path(), true, 0));
                for row in &mut open {
                    if !is_quote(str_field(row, "source")) { continue; }
                    if let Some(owner) = rows.as_ref().ok().and_then(|rows| named_task_owner(str_field(row, "ask"), rows)) { row["tell"] = json!(owner); }
                }
                (Value::Array(open), Value::Null)
            }
            Err(why) => {
                reports.push(SourceReport::unknown("owner ask ledger", &self.asks_path(), true, &why));
                (Value::Null, Value::String(why))
            }
        };
        // What he asked, from the record's own file. While it reads, the labelled rows are only what waits for him.
        let his_asks = self.his_asks(settings, rows.as_deref().unwrap_or(&[]), list(&decisions, "requests"));
        // How often he was asked: the two ledgers as read above (the asks come from the stat-keyed cache).
        let every_ask = if asks.is_null() { None } else { self.read_jsonl_latest(&self.asks_path()).ok() };
        let a_day = match (decisions.is_null(), every_ask) {
            (false, Some(asked)) => cards_a_day(self.cards().book.rows.values(), asked.values(), &self.owner_name, &owner_zone(settings), now_s()),
            _ => Value::Null,
        };
        // The owner's asks from the records: the owner's own words (owner-words.jsonl), state/owner/by-when/link (task
        // rows carrying the owner-ask label, `console.owner_ask_label`). A closed ask leaves within one refresh because
        // the record is read fresh on every read.
        let tasks_unread = rows.is_err();
        let (mut owner_asks, owner_asks_why) = self.read_owner_asks_inner(settings, rows, his_asks.is_err());
        if let Some(rows) = owner_asks.as_array_mut() { mark_answered(rows, list(&decisions, "requests")); }
        reports.push(match &owner_asks_why {
            Some(why) => SourceReport::unknown("owner asks", &self.owner_record_path(), true, why),
            None => SourceReport::ready("owner asks", &self.owner_record_path(), true, 0),
        });
        let mut answers: Vec<Value> = DECIDE_ROUTES.iter()
            .filter(|r| settings.write_routes.contains(**r))
            .filter_map(|r| r.rsplit('/').next())
            .map(|k| Value::String(k.to_owned())).collect();
        answers.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        let Value::Object(mut facts) = json!({
            "decisions": decisions, "decisions_why": decisions_why, "asks": asks, "asks_why": asks_why,
            "posture": self.read_posture(), "write": !answers.is_empty(), "answers": answers,
            // A record that did not read may hold something that waits; a fleet with no record bound holds nothing.
            "tasks_unread": owner_asks_why.as_deref().is_some_and(|why| why != crate::home_work::TASKS_NOT_BOUND),
            "owner_asks": owner_asks, "owner_asks_why": owner_asks_why, "owner_name": self.owner_name, "cards_a_day": a_day,
        }) else { unreachable!("json object") };
        match his_asks {
            Ok(mut rows) => {
                // The title of the card an ask answers, from the book read above, however long ago he answered.
                let cards = self.cards();
                for row in &mut rows {
                    if let Some(card) = cards.book.rows.get(str_field(row, "card")) { row["title"] = json!(sk(card, "title")); }
                }
                facts.insert("his_asks".into(), Value::Array(rows));
                if tasks_unread { facts.insert("tasks_unread".into(), Value::Bool(true)); }
            }
            Err(why) => {
                match self.wishes(settings) {
                    Ok(rows) => { facts.insert("wishes".into(), Value::Array(rows)); }
                    Err(why) => { facts.insert("wishes_why".into(), Value::String(why)); }
                }
                facts.insert("his_asks".into(), Value::Null);
                // No file yet is nothing yet, as on a new fleet; only a file that does not read is warned of.
                if !matches!(self.global_dir.join(crate::his_asks::FILE).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                    facts.insert("his_asks_why".into(), Value::String(why));
                }
            }
        }
        match self.pane_rows() {
            Some(Ok((mut rows, unread))) => {
                for row in &mut rows { row["project"] = json!(project_of(str_field(row, "seat"))); }
                facts.insert("panes".into(), Value::Array(rows));
                facts.insert("panes_missed".into(), unread);
            }
            Some(Err(why)) => { facts.insert("panes".into(), Value::Null); facts.insert("panes_why".into(), Value::String(why)); }
            None => {}
        }
        PageData::ready(reports, facts)
    }

    /// The owner's record path: `quote_check.record_file` resolved through the fleet global dir. Read here so the section
    /// reads the owner's words from the one record the writer and the hooks read (fleetd-infra `ownerwords::record_path`).
    fn owner_record_path(&self) -> PathBuf {
        fleetd_infra::ownerwords::record_path(&self.global_dir, None, None)
    }

    #[cfg(test)]
    fn read_owner_asks(&self, settings: &ConsoleSettings) -> (Value, Option<String>) {
        self.read_owner_asks_inner(settings, self.tasks.as_ref().expect("the test binds a task record")(), true)
    }

    /// The owner's asks from the records: each open task row carrying the owner-ask label (`console.owner_ask_label`),
    /// with the owner's own words from the owner's record (`quote_check.record_file`), and state, owner, by-when and the
    /// link to the task from the row itself. A closed row is absent from the task record, so it leaves within one
    /// refresh; the records are read fresh on every read, so nothing is held and nothing is typed by hand. Without
    /// `include_words` the owner's record is not read. Returns the
    /// array and, on a record that did not read, why.
    fn read_owner_asks_inner(&self, settings: &ConsoleSettings, rows: Result<Vec<Value>, String>, include_words: bool) -> (Value, Option<String>) {
        let rows = match rows {
            Ok(rows) => rows,
            Err(why) => return (Value::Null, Some(why)),
        };
        // Each open task row carrying the owner-ask label: its id, its own owner/state/due, and the task id its words
        // answer. A row carries `words` only when the owner's words name the task id. The label is a setting, not a name.
        let label = settings.owner_ask_label.trim();
        let mut wanted: HashMap<String, Value> = HashMap::new();
        for row in &rows {
            let labelled = (!label.is_empty()
                && row.get("labels").and_then(Value::as_array).is_some_and(|ls| {
                    ls.iter().filter_map(Value::as_str).any(|l| l == label)
                }))
                || fleetd_infra::owner_wait::marked_waits_on_owner(row);
            if !labelled { continue; }
            let id = str_field(row, "id");
            if id.is_empty() { continue; }
            wanted.insert(id.to_owned(), row.clone());
        }
        // The owner's words for those tasks, from the owner's record (only needed for `/on-you`, never for `waiting_cards`
        // or the `/home` tile). A record that does not read is UNKNOWN, never a guess.
        let words = if include_words {
            let record = self.owner_record_path();
            match read_owner_words(&record, &wanted) {
                Ok(words) => words,
                Err(why) => return (Value::Null, Some(why)),
            }
        } else {
            HashMap::new()
        };
        let mut asks: Vec<Value> = wanted.iter()
            .map(|(id, row)| {
                let w = words.get(id);
                let owner = {
                    let row_owner = str_field(row, "owner").trim();
                    if row_owner.eq_ignore_ascii_case("unowned") || row_owner == "-" { self.owner_name.to_owned() } else { row_owner.to_owned() }
                };
                // The title is the task's own: never empty (the record's rows carry no title). The words are the passage
                // the row's own text quotes of the owner, shown with the record's own `at` when found, marked when the
                // passage is older than what this page reads, and absent when the row quotes no passage.
                let words = w.map(|w| {
                    if w.found { json!({"text": w.passage.as_str(), "at": w.at.as_str(), "found": true}) }
                    else { json!({"text": w.passage.as_str(), "at": "", "found": false}) }
                });
                json!({
                    "id": id, "title": format!("{}{}", intent_prefix_dec(row, settings.work_default.trim()), str_field(row, "title")),
                    // What a card is headed by and says: the title without its stage, and the next step.
                    "subject": str_field(row, "title"), "next": str_field(row, "next"),
                    "do": str_field(row, "do"), "where": str_field(row, "where"), "takes": str_field(row, "takes"),
                    "if_not": str_field(row, "if_not"), "tried": str_field(row, "tried"),
                    "words": words.unwrap_or(Value::Null),
                    // A native record says `state`, a routed row `status`.
                    "state": match str_field(row, "state") { "" => str_field(row, "status"), state => state }, "owner": owner,
                    // `due` as the task record carries it: a NUMBER (`fab task list --json` writes 1797480000), and
                    // `str_field` reads "" from a number, so every row used to say "no date".
                    "due": field_str(row, "due"), "link": crate::owner_forms::href("task", id),
                    // Stood down to a day, and why.
                    "standdown": row["standdown"],
                    // Whose move it is, from the row's own words (fleetd_infra::owner_wait): the owner's when the row's
                    // next step, note or last clock move says he must act, and since when he was asked.
                    "waits": fleetd_infra::owner_wait::waits_on_owner(row, &self.owner_name, &settings.owner_wait_phrases),
                    "asked": fleetd_infra::owner_wait::last_asked(row), "asked_before": str_field(row, "asked_before"),
                    "since": fleetd_infra::owner_wait::asked_at(row, label).map_or(String::new(), |t| (t as i64).to_string()),
                    "close_proposal": row.get("close_proposal").filter(|p| !p.is_null()).cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        asks.sort_by_key(ts_id_key);
        (Value::Array(asks), None)
    }
}

/// One task's owner words for the section: the passage the row's own text quotes of the owner, and whether the owner's
/// record carries it. `found` is true when a record row's text CONTAINS the passage (white space folded) — his proven
/// words, shown with the record's own `at`. False when the passage is older than what the page reads — shown marked,
/// never as proven words. None when the row carries no quote — no words line at all.
struct OwnerWords {
    /// The passage quoted of the owner, taken from the row's own text.
    passage: String,
    /// The record row's own `at`, when the passage is found in the record.
    at: String,
    /// True when a record row's text contains the passage (white space folded): his proven words.
    found: bool,
}

/// The longest quoted passage ("…" or "…") in `texts`, the owner's own words a task row carries about him. None when no
/// text quotes a passage. This is the passage the section looks for in the owner's record.
fn longest_quoted(texts: &[&str]) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for t in texts {
        let mut chars = t.char_indices().peekable();
        while let Some((start, ch)) = chars.next() {
            // A straight or curly open quote: scan to its close, keep the passage inside.
            let closer: Option<char> = match ch { '"' => Some('"'), '\u{201c}' => Some('\u{201d}'), _ => None };
            let Some(closer) = closer else { continue };
            for (j, c2) in chars.by_ref() {
                if c2 == closer {
                    let passage = t[start + ch.len_utf8()..j].trim().to_owned();
                    // A passage too short to be a quote of his words (a stray quotation mark) is not one.
                    if passage.chars().count() >= 8 && best.as_ref().is_none_or(|(bl, _)| passage.chars().count() > *bl) {
                        best = Some((passage.chars().count(), passage));
                    }
                    break;
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Fold white space and case for owner-record containment searches (matching `quote_check`).
fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if !c.is_whitespace() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// One record row as the page reads it: its id, its `at` and its folded text.
type OwnerWordsRow = (String, String, String);

struct OwnerWordsCacheEntry {
    stamp: FileStamp,
    rows: Arc<[OwnerWordsRow]>,
}

type OwnerWordsCache = crate::byte_cache::ByteCache<(PathBuf, usize), OwnerWordsCacheEntry>;

static OWNER_WORDS_CACHE: OnceLock<Mutex<OwnerWordsCache>> = OnceLock::new();

fn owner_words_cache() -> &'static Mutex<OwnerWordsCache> {
    OWNER_WORDS_CACHE.get_or_init(|| {
        Mutex::new(OwnerWordsCache::new(OWNER_WORDS_CACHE_MAX_FILES, OWNER_WORDS_CACHE_MAX_BYTES))
    })
}

fn read_owner_words_rows(record: &Path, max_bytes: usize) -> Result<Arc<[OwnerWordsRow]>, String> {
    let key = (record.to_path_buf(), max_bytes);
    let pre_stamp = match fs::symlink_metadata(record) {
        Ok(meta) if meta.file_type().is_file() => {
            let stamp = meta_stamp_of(&meta);
            if stamp.settled() {
                let mut cache = owner_words_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if cache.peek(&key).is_some_and(|e| e.stamp == stamp) {
                    if let Some(entry) = cache.get(&key) {
                        return Ok(Arc::clone(&entry.rows));
                    }
                }
            }
            Some(stamp)
        }
        _ => {
            if let Some(lock) = OWNER_WORDS_CACHE.get() {
                lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
            }
            None
        }
    };
    let (raw, start) = match crate::backing::read_cached_append_tail_bytes(record, max_bytes) {
        Ok(read) => read,
        Err(e) => {
            if let Some(lock) = OWNER_WORDS_CACHE.get() {
                lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
            }
            return Err(match e {
                crate::backing::ReadError::NotFound => "the file that keeps what you typed is missing".to_owned(),
                e => format!("the file that keeps what you typed did not read: {e}"),
            });
        }
    };
    let slice: &[u8] = whole_tail_lines(&raw, start > 0);
    // The record's rows, in read order: each carries its id, its own `at` and pre-folded `text`.
    let mut rows: Vec<OwnerWordsRow> = Vec::new();
    let mut approx_bytes = record.as_os_str().len().saturating_add(std::mem::size_of::<OwnerWordsCacheEntry>());
    for line in String::from_utf8_lossy(slice).lines() {
        if line.trim().is_empty() { continue; }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        // Only what a trusted source gives to him is shown as his proven words.
        let Ok(text) = fleetd_infra::ownerwords::attributed(&row) else { continue };
        if text.trim().is_empty() { continue; }
        let folded = fold_text(&text);
        let row = Value::Object(row);
        let id = str_field(&row, "id").to_owned();
        let at = str_field(&row, "at").to_owned();
        approx_bytes = approx_bytes
            .saturating_add(std::mem::size_of::<OwnerWordsRow>())
            .saturating_add(id.capacity())
            .saturating_add(at.capacity())
            .saturating_add(folded.capacity());
        rows.push((id, at, folded));
    }
    let rows: Arc<[OwnerWordsRow]> = rows.into();
    if let Some(pre) = pre_stamp {
        if let Ok(post_meta) = fs::symlink_metadata(record) {
            let post = meta_stamp_of(&post_meta);
            if post_meta.file_type().is_file() && post == pre && post.settled() {
                owner_words_cache()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key, OwnerWordsCacheEntry { stamp: post, rows: Arc::clone(&rows) }, approx_bytes);
            }
        }
    }
    Ok(rows)
}

/// The passage a task row quotes of him, in its next step or its criteria.
fn quoted_passage(row: &Value) -> Option<String> {
    let criteria = row.get("criteria").and_then(Value::as_array).map(|a| {
        a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")
    }).unwrap_or_default();
    longest_quoted(&[str_field(row, "next"), &criteria])
}

/// The owner's words for the open asks, read from the owner's record (`quote_check.record_file`). The record is the
/// owner's own words as chat messages (the `owner_words` timer appends them; its rows carry message ids and a `text`,
/// never a task id), so a task's words are found by CONTENT, not by id: the passage the task row's own text quotes of
/// the owner (`longest_quoted`), matched against the record's pre-folded rows by containment (`fold_text`).
///
/// Reads only the TAIL of the record ([`OWNER_WORDS_TAIL_BYTES`]): a draw needs the recent words, not the whole ~7 MiB file,
/// and the tail is what a page can cite. Err is why the record did not read, so the section says UNKNOWN rather than guessing.
fn read_owner_words(record: &Path, wanted: &HashMap<String, Value>) -> Result<HashMap<String, OwnerWords>, String> {
    // No record at all is no words yet, as on a new fleet. It is missed only where a row quotes him: then it was lost.
    if matches!(record.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        && !wanted.values().any(|row| quoted_passage(row).is_some())
    {
        return Ok(HashMap::new());
    }
    let rows = read_owner_words_rows(record, OWNER_WORDS_TAIL_BYTES)?;
    // A row withdrawn as not his proves nothing. Asked beside the cached rows, whose stamp a withdrawal never moves.
    let gone = fleetd_chat::owner_words_withdrawn(record)?;
    // Each ask: the longest quoted passage of its own text, matched against the record's pre-folded rows.
    let mut out: HashMap<String, OwnerWords> = HashMap::new();
    for (id, row) in wanted {
        let Some(passage) = quoted_passage(row) else { continue };
        let needle = fold_text(&passage);
        // The record row whose text CONTAINS the passage (white space folded), latest first: his proven words, shown
        // with the record's own `at`. Not found: the passage is older than what this page reads — shown marked, never
        // as his proven words.
        let found = rows.iter().rev().find(|(id, _, folded)| folded.contains(&needle) && !gone(id));
        out.insert(id.clone(), OwnerWords {
            passage,
            at: found.map(|(_, at, _)| at.clone()).unwrap_or_default(),
            found: found.is_some(),
        });
    }
    Ok(out)
}

/// Free text for a page, escaped, with break opportunities inside long tokens only: after "/" and "_" and before
/// ".", so a long path or name wraps at its separators instead of between letters. It composes the two helpers
/// already doing this job (pages_b1::code_path for "/", pages_ops_supply::break_identities for "@"/"_"/"."), and
/// adds nothing to the text: a <wbr> is a zero-width tag, and every other character is escaped as esc does. A token
/// shorter than `LONG` is never broken, so plain words and short numbers stay untouched; `LONG` is 32 because below
/// it a token already fits any console column (the escaped form of a 25-character payload is 37 and would otherwise
/// be split).
pub fn free_text(s: &str) -> String {
    const LONG: usize = 32;
    let e = crate::render::esc(s);
    let mut out = String::with_capacity(e.len() + 8);
    for token in e.split_inclusive(' ') {
        // The token's own length, not its escaped length: a quote is one character to the reader, "&quot;" six.
        let visible = token.trim_end().replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").chars().count();
        if visible < LONG { out.push_str(token); continue; }
        let mut rest = token;
        while let Some(amp) = rest.find('&') {
            let (head, tail) = rest.split_at(amp);
            break_token(head, &mut out);
            // An entity ("&quot;") is copied whole: never a <wbr> inside one.
            let ent = tail.find(';').map_or(tail.len(), |semi| semi + 1);
            out.push_str(&tail[..ent]);
            rest = &tail[ent..];
        }
        break_token(rest, &mut out);
    }
    out
}

/// The separators a long token breaks at: after "/" and "_", before ".".
fn break_token(token: &str, out: &mut String) {
    for ch in token.chars() {
        match ch {
            '/' | '_' => { out.push(ch); out.push_str("<wbr>"); }
            '.' => { out.push_str("<wbr>"); out.push(ch); }
            _ => out.push(ch),
        }
    }
}

/// What an ask says before the page draws it as a card: the one thing to do, where, and how long it takes
/// (`fleet asks add --do --where --takes`). An ask without all three is folded with a button that asks its agent.
const SAYS_WHAT: [&str; 3] = ["do", "where", "takes"];
/// How many cards the page opens with; the rest wait in one fold.
const OPENS_WITH: usize = 3;
/// How long a sent answer stands above the cards, where the person who sent it is looking.
const JUST_SENT_S: i64 = 600;
/// How many of the owner's own asks are drawn with their words, state and date; the live hub has 126 open.
const ASKS_SHOWN: usize = 10;
/// How much of a card's story is read before "Read the rest".
const STORY_CHARS: usize = 280;

/// What an approved window says where it cannot press: Done, Send and grants are proven by his signed-in session alone.
const ON_DEVICE: &str = "<p class=\"sub\">Answer this on your phone or laptop, where you are signed in.</p>";

/// The open asks, counted as the page draws them: those that say what to do, and those that do not.
pub(crate) fn asks_waiting(asks: &[Value]) -> (Vec<&Value>, Vec<&Value>) {
    asks.iter().filter(|r| str_field(r, "status") == "open" && !put_off(r)).partition(|r| r["errand"] == true || says_what(r))
}

fn says_what(ask: &Value) -> bool { SAYS_WHAT.iter().all(|k| !str_field(ask, k).is_empty()) }

/// He pressed Not now on it, and that morning has not come.
fn put_off(row: &Value) -> bool { row["back_at"].is_i64() }

/// Not now, pressed this shortly before the morning hour, means the morning after.
const NOT_NOW_LEAST_S: i64 = 6 * 3_600;

/// The first `hour` o'clock in `zone` that is far enough ahead.
fn in_the_morning(zone: &Zone, hour: i64, now: i64) -> i64 {
    let first = now.days_in(zone) * 86_400 + hour * 3_600;
    (0..3).map(|days| first + days * 86_400).map(|local| local - zone.offset_at(local - zone.offset_at(now)))
        .find(|at| at - now >= NOT_NOW_LEAST_S).unwrap_or(now + 86_400)
}

/// One thing that waits for the person: a question with its options, something to do by hand, or an ask that does not say what.
#[derive(Clone, Copy)]
enum Waiting<'a> { Pane(&'a Value), Question(&'a Value), Errand(&'a Value), Unclear(&'a Value) }

/// How a waiting row sorts: dated before undated, due soonest first, questions before errands, then newest. The page and
/// Home's line about it use this one key.
type WaitKey = (bool, i64, bool, std::cmp::Reverse<(String, String)>);

fn wait_key(row: &Value, errand: bool) -> WaitKey {
    let due = stamp_epoch(&field_str(row, "due")).map(|e| e as i64);
    (due.is_none(), due.unwrap_or(i64::MAX), errand, std::cmp::Reverse(ts_id_key(row)))
}

/// "3 questions to answer and 1 thing to do", as On You and the voice on his line say it.
pub(crate) fn asked_and_to_do(asked: usize, to_do: usize) -> String {
    let some = |n: usize, one: &str, more: &str| match n { 0 => None, 1 => Some(format!("1 {one}")), n => Some(format!("{} {more}", crate::render::capped(n))) };
    [some(asked, "question to answer", "questions to answer"), some(to_do, "thing to do", "things to do")].into_iter().flatten().collect::<Vec<_>>().join(" and ")
}

/// A waiting row as Home names it: its sort key, what it asks and by when.
fn first_waiting(row: &Value, errand: bool) -> (WaitKey, Value) {
    (wait_key(row, errand), said(str_field(row, if errand { "do" } else { "title" }), row))
}

fn said(title: &str, row: &Value) -> Value {
    let mut said = json!({"title": title});
    if let Some(due) = row.get("due").filter(|due| !due.is_null() && *due != "") { said["due"] = due.clone(); }
    said
}

fn list<'a>(queue: &'a Value, key: &str) -> &'a [Value] { queue.get(key).and_then(Value::as_array).map_or(&[][..], Vec::as_slice) }

fn now_s() -> i64 { UtcTimestamp::now().map(|n| n.as_unix_f64()).unwrap_or(0.0) as i64 }

/// The page's tabs: what waits for him, what he waits for, asks nobody could act on, and what is over.
pub(crate) const TABS: [(&str, &str); 4] = [("now", "Now"), ("asked", "What you asked"), ("unclear", UNCLEAR), ("answered", "Answered")];

/// What the asks that do not say what to do are called: whose turn it is, so nobody reads it as his own answer.
pub(crate) const UNCLEAR: &str = "Agent's turn";

/// [`free_text`] with its web addresses clickable: an `http://` or `https://` run is drawn as an anchor that opens
/// in a new tab, everything else exactly as `free_text` draws it. The address is found in the RAW words first, so
/// an escaped `&amp;` inside its query is never mistaken for the link's end; the href carries the escaped address
/// with no `<wbr>` inside it (a break hint is not part of an address), while the visible words keep `free_text`'s
/// breaks so a long one still wraps. Which words are an address is [`fleetd_infra::text::web_links`]'s answer.
/// Only for fields [`crate::signed`] takes from a reader without a session. A title or a name stays in [`free_text`].
pub fn linked_text(s: &str) -> String {
    let mut out = String::new();
    let mut at = 0usize; // the plain text not yet drawn starts here
    let links = fleetd_infra::text::web_links(s);
    let mut drawn: Vec<_> = named(s).into_iter().filter(|(at, _)| !links.iter().any(|link| at.start < link.end && link.start < at.end)).collect();
    drawn.extend(links.into_iter().map(|link| {
        let url = &s[link.clone()];
        let html = format!("<a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">{}</a>", esc(url), free_text(url));
        (link, html)
    }));
    drawn.sort_by_key(|(span, _)| span.start);
    for (span, html) in drawn {
        out.push_str(&free_text(&s[at..span.start]));
        out.push_str(&html);
        at = span.end;
    }
    out.push_str(&free_text(&s[at..]));
    out
}

fn named(s: &str) -> Vec<(std::ops::Range<usize>, String)> {
    static NAMED: OnceLock<Option<Regex>> = OnceLock::new();
    let link = |to: &str, says: &str| format!("<a href=\"{}\">{}</a>", esc(to), free_text(says));
    let of = |word: &str| match crate::guards_page::asked_at(word) {
        _ if word.starts_with('/') => Some(link(word, "the question on Guards")),
        Some((at, title)) => Some(link(&at, title)),
        None => fleetd_store::settings::catalog::Catalog::shipped_fleet_arc().entry(word).map(|_| link(&format!("/settings?q={word}"), word)),
    };
    let found = NAMED.get_or_init(|| python(r"/guards#g-[a-z0-9-]+|\b[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)+\b").ok());
    found.iter().flat_map(|found| found.find_iter(s)).filter_map(|word| Some((word.range(), of(word.as_str())?))).collect()
}

/// Every tab one after another, for the tests whose subject is a row and not the tab it stands on.
#[cfg(test)]
fn draw_on_you(data: &PageData) -> String {
    TABS.iter().map(|(tab, _)| draw_tab(data, tab)).collect()
}

#[cfg(test)]
fn draw_tab(data: &PageData, tab: &str) -> String {
    let query = Map::from_iter([("tab".to_owned(), json!(tab))]);
    draw_on_you_with(data, &ConsoleSettings::default(), &query)
}

/// A row's title as one line to be said aloud: no row ids, "an agent" for the seat that asks, and no `@`, which
/// would read as the voice's own order.
fn spoken_title(words: &str, seat: &str) -> String {
    let bare = |word: &str| word.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_owned();
    let is_id = |word: &str| bare(word).split_once('/').is_some_and(|(kind, n)| !kind.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && kind.bytes().all(|b| b.is_ascii_lowercase()));
    let kept: Vec<&str> = words.split_whitespace().filter(|word| !is_id(word)).collect();
    // An amount is never said aloud: a number with a currency sign, or with the currency's name after it.
    let sign = |word: &str| word.trim_start_matches('(').starts_with(['$', '€', '£']) && word.contains(|c: char| c.is_ascii_digit());
    let number = |word: &str| !bare(word).is_empty() && bare(word).chars().all(|c| c.is_ascii_digit() || c == ',' || c == '.');
    let currency = |word: &str| matches!(bare(word).to_ascii_lowercase().as_str(), "dollar" | "dollars" | "usd" | "euro" | "euros" | "eur" | "pound" | "pounds" | "gbp" | "bucks");
    let mut said: Vec<String> = Vec::new();
    for (at, word) in kept.iter().enumerate() {
        if sign(word) || (number(word) && kept.get(at + 1).is_some_and(|next| currency(next))) {
            said.push("a sum of money".to_owned());
        } else if at > 0 && currency(word) && number(kept[at - 1]) {
        } else if !seat.is_empty() && bare(word) == seat {
            said.push(word.replace(seat, "an agent"));
        } else {
            said.push(word.replace('@', ""));
        }
    }
    let said = said.join(" ");
    match said.char_indices().nth(SPOKEN_TITLE_CHARS) {
        _ if said.is_empty() => "something with no title".to_owned(),
        Some((cut, _)) => format!("{}…", &said[..cut]),
        None => said,
    }
}

/// How much of one title the voice is given: its prompt is paid at every turn.
const SPOKEN_TITLE_CHARS: usize = 80;

/// The questions that need him now: open, and not put off.
fn open_questions(entries: &[Value]) -> impl Iterator<Item = &Value> {
    entries.iter().filter(|c| str_field(c, "status") == "open" && !put_off(c))
}

/// What waits for him now: the questions in agents' windows, the questions on cards, the errands, and the task rows that wait for his move. On You draws this list
/// and says its size; Home and the pane note say the size of the same one.
struct Waits<'a> {
    panes: Vec<&'a Value>,
    questions: Vec<&'a Value>,
    errands: Vec<&'a Value>,
    /// Late first, then the newest.
    tasks: Vec<&'a Value>,
    /// The task rows he has answered and nobody asked him about since: their agents' to move, not counted.
    told: Vec<&'a Value>,
}

fn waiting_now<'a>(panes: &'a [Value], entries: &'a [Value], asks: &'a [Value], owner_asks: &'a [Value], now: i64) -> Waits<'a> {
    let mut tasks: Vec<&Value> = owner_asks.iter().filter(|r| r["waits"] == true).collect();
    // Late is one instant before another: no zone file is read to order the rows.
    let late = |r: &Value| stamp_epoch(&field_str(r, "due")).is_some_and(|due| due < now as f64);
    let number = |r: &Value| str_field(r, "id").rsplit('/').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    tasks.sort_by_cached_key(|r| std::cmp::Reverse((late(r), number(r))));
    let (told, tasks) = tasks.into_iter().partition(|r| !waits_on_you(r));
    Waits { panes: panes.iter().collect(), questions: open_questions(entries).collect(), errands: asks_waiting(asks).0, tasks, told }
}

/// How many cards asked him on each of the last seven days of his clock, today first: all, by kind and the two who asked
/// most. A card is one id of either ledger, on the day it was made. Not counted: what he wrote himself, what its asker
/// took back, and an ask that does not say what to do (it stands under "Agent's turn", not before him).
fn cards_a_day<'a>(cards: impl Iterator<Item = &'a Row>, asks: impl Iterator<Item = &'a Value>, owner: &str, zone: &Zone, now: i64) -> Value {
    const HANDS: usize = 0;
    const YES: usize = 1;
    const KNOW: usize = 2;
    let today = now.days_in(zone);
    let mut days: [([usize; 3], BTreeMap<&str, usize>); 7] = Default::default();
    let mut add = |made: &str, who: &'a str, kind: usize| {
        let Some(at) = stamp_epoch(made) else { return };
        let Some((kinds, by)) = usize::try_from(today - (at as i64).days_in(zone)).ok().and_then(|ago| days.get_mut(ago)) else { return };
        kinds[kind] += 1;
        *by.entry(who).or_default() += 1;
    };
    let text = |row: &'a Row, key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
    for card in cards.filter(|card| !filed_by_owner(card) && text(card, "status") != WITHDRAWN) {
        // The card's own "what to do" makes it his hands; a choice to make makes it his yes.
        let kind = if !text(card, "do").is_empty() { HANDS } else if options(card).len() > 1 { YES } else { KNOW };
        add(text(card, "ts"), text(card, "asker"), kind);
    }
    for ask in asks.filter(|ask| says_what(ask)) {
        let from = str_field(ask, "source");
        // An ask has no status for "taken back": its closing words begin with it.
        let done = str_field(ask, "done_ref").to_ascii_lowercase();
        let his = from == OWNER || from.eq_ignore_ascii_case(owner) || is_quote(from);
        if !his && !done.starts_with("withdrawn") && !done.starts_with("replaced") { add(str_field(ask, "ts"), from, HANDS); }
    }
    days.into_iter().zip(0..).map(|((kinds, by), ago)| {
        let mut most: Vec<(&str, usize)> = by.into_iter().collect();
        most.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        json!({"day": today - ago, "all": kinds.iter().sum::<usize>(), "hands": kinds[HANDS], "yes": kinds[YES], "know": kinds[KNOW],
            "most": most.iter().take(2).map(|(who, n)| json!({"who": who, "n": n})).collect::<Vec<_>>()})
    }).collect()
}

/// The line and the seven rows under what is answered. The two attributes are the numbers for a program that reads them.
fn push_cards_a_day(out: &mut String, days: &[Value]) {
    let n = |row: &Value, key: &str| row[key].as_u64().unwrap_or(0);
    let Some(first) = days.first() else { return };
    let today = n(first, "all");
    let week = format!("{:.1}", days.iter().map(|d| n(d, "all")).sum::<u64>() as f64 / days.len() as f64);
    let week = week.trim_end_matches(".0");
    let _ = write!(out, "<p class=\"lead\" data-cards-today=\"{today}\" data-cards-week=\"{week}\">Asked of you: {today} today, {week} a day over the last seven days.</p>");
    out.push_str("<div class=\"scroll\"><table class=\"cols\"><tr><th>Day</th><th>All</th><th>Your hands</th><th>Your yes</th><th>Only to know</th><th>Asked most by</th></tr>");
    for (ago, row) in days.iter().enumerate() {
        let number = row["day"].as_i64().unwrap_or(0);
        let (_, month, day) = fleetd_infra::time::civil_from_days(number);
        let name = match ago { 0 => "Today".to_owned(), 1 => "Yesterday".to_owned(), _ => format!("{} {} {day}", weekday_abbr(number), month_abbr(month)) };
        let most: Vec<String> = row["most"].as_array().into_iter().flatten().map(|m| format!("{} {}", who(str_field(m, "who")), n(m, "n"))).collect();
        let _ = write!(out, "<tr><td class=\"nowrap\">{name}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            n(row, "all"), n(row, "hands"), n(row, "yes"), n(row, "know"), most.join(", "));
    }
    out.push_str("</table></div>");
}

/// Names on each task row the card of his answer that stands (`told`): the row waits for him no more until he is asked again.
fn mark_answered(owner_asks: &mut [Value], requests: &[Value]) {
    for task in owner_asks.iter_mut().filter(|r| r["waits"] == true) {
        let told = fleetd_infra::owner_wait::answered(str_field(task, "id"), task["asked"].as_f64(), requests.iter().filter_map(Value::as_object));
        if let Some(card) = told { task["told"] = card["id"].clone(); }
    }
}

/// What a task row is headed by. A row titled by its own id says nothing.
pub(crate) fn task_title(task: &Value) -> &str {
    let id = str_field(task, "id");
    [str_field(task, "subject"), str_field(task, "title")].into_iter().find(|t| !t.is_empty() && *t != id).unwrap_or("Something only you can do")
}

/// Whether `/on-you?card=` can name this id: a push's card, or a row behind a closed fold.
fn opens_alone(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-' | b'/'))
}

/// `/on-you`: what needs this person now (late and due soonest first, questions before errands), each as one card, with
/// everything else behind its own tab. What did not read is one quiet line that keeps its reason inside. The console's
/// settings carry the owner's clock (`clock.zone`), which is what his times read in.
pub fn draw_on_you_with(data: &PageData, settings: &ConsoleSettings, query: &Map<String, Value>) -> String {
    let facts = &data.facts;
    let now = now_s();
    let answers: Vec<&str> = if facts.get("write").and_then(Value::as_bool).unwrap_or(false) {
        facts.get("answers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
    } else { Vec::new() };
    let on = crate::look::tab_on(&TABS, query);
    let featured = query.get("card").and_then(Value::as_str).filter(|c| opens_alone(c));
    let mut body = String::new();
    if !answers.is_empty() { body.push_str("<p id=\"said\" class=\"said\" role=\"status\"></p>"); }
    let view = View { facts, answers: &answers, zone: owner_zone(settings), now, featured };
    match on {
        "asked" => view.asked(&mut body, query.get("only").and_then(Value::as_str)),
        "unclear" => view.unclear(&mut body),
        // The answers first: the count of what was asked a day stands under them.
        "answered" => { view.answered(&mut body); push_cards_a_day(&mut body, view.rows("cards_a_day")) }
        _ => view.now(&mut body),
    }
    format!("{}{}", crate::navplan::strip("on-you", "/on-you", query, true), crate::look::sheet(on, &body))
}

/// One draw of the page: its facts, what this reader may press, his clock, and the card a push
/// pointed at (`/on-you?card=`).
struct View<'a> {
    facts: &'a Map<String, Value>,
    answers: &'a [&'a str],
    zone: Zone,
    now: i64,
    featured: Option<&'a str>,
}

impl View<'_> {
    fn list(&self, key: &str) -> &[Value] {
        self.facts.get("decisions").and_then(|c| c.get(key)).and_then(Value::as_array).map_or(&[][..], Vec::as_slice)
    }

    fn rows(&self, key: &str) -> &[Value] { self.facts.get(key).and_then(Value::as_array).map_or(&[][..], Vec::as_slice) }

    fn asks(&self) -> (Vec<&Value>, Vec<&Value>) { asks_waiting(self.rows("asks")) }

    fn reads(&self, key: &str) -> bool { self.facts.get(key).is_some_and(|v| v.is_object() || v.is_array()) }

    /// The rulings sent in the last minutes, and the ones before them.
    fn sent(&self) -> (Vec<&Value>, Vec<&Value>) {
        self.list("sent").iter().partition(|r| age_s(str_field(r, "ts")).is_some_and(|s| s < JUST_SENT_S))
    }

    fn card(&self, card: &Value, out: &mut String) {
        let window = self.facts.get("window") == Some(&Value::Bool(true));
        draw_card(card, self.answers, str_of(self.facts, "owner_name"), window, &self.zone, self.now, out);
    }

    fn vague(&self, ask: &Value, out: &mut String) {
        draw_vague(ask, self.list("requests"), self.answers, CardClock { zone: &self.zone, now: self.now }, out);
    }

    fn now(&self, out: &mut String) {
        let entries: Vec<&Value> = self.list("entries").iter().collect();
        let (featured, entries): (Vec<&Value>, Vec<&Value>) = match self.featured {
            Some(id) if self.reads("decisions") => entries.into_iter().partition(|c| str_field(c, "id") == id),
            _ => (Vec::new(), entries),
        };
        let (open, stuck): (Vec<&Value>, Vec<&Value>) = entries.iter().copied().partition(|c| str_field(c, "status") == "open");
        let later: Vec<&Value> = open.into_iter().filter(|c| put_off(c)).collect();
        let mut later: Vec<Waiting<'_>> = later.into_iter().map(Waiting::Question)
            .chain(self.facts.get("asks").and_then(Value::as_array).into_iter().flatten().filter(|r| str_field(r, "status") == "open" && put_off(r))
                .map(|r| if says_what(r) || r["errand"] == true { Waiting::Errand(r) } else { Waiting::Unclear(r) })).collect();
        later.sort_by_key(|w| match w { Waiting::Pane(r) | Waiting::Question(r) | Waiting::Errand(r) | Waiting::Unclear(r) => r["back_at"].as_i64() });
        let vague = self.asks().1;
        let Waits { panes, questions: asked_now, errands, mut tasks, mut told } = waiting_now(self.rows("panes"), self.list("entries"),
            self.rows("asks"), self.rows("owner_asks"), self.now);
        let (asked, to_do) = (panes.len() + asked_now.len(), errands.len() + tasks.len());
        // The push's card already stands at the top: it is counted, and not drawn twice.
        let mut waiting: Vec<Waiting<'_>> = asked_now.into_iter().filter(|c| !featured.iter().any(|f| std::ptr::eq(*f, *c)))
            .map(Waiting::Question).chain(errands.into_iter().map(Waiting::Errand)).collect();
        waiting.sort_by_cached_key(|w| match w { Waiting::Question(r) => wait_key(r, false), Waiting::Pane(r) | Waiting::Errand(r) | Waiting::Unclear(r) => wait_key(r, true) });
        // An agent stopped in its own window does nothing until he answers, so it stands first.
        waiting.splice(0..0, panes.into_iter().map(Waiting::Pane));
        let draw = |w: &Waiting<'_>, o: &mut String| match w {
            Waiting::Pane(q) => draw_pane(q, self.facts.get("chooses") == Some(&Value::Bool(true)), &self.zone, self.now, o),
            Waiting::Question(c) => self.card(c, o),
            Waiting::Errand(r) => draw_errand(r, self.answers, &self.zone, self.now, o),
            Waiting::Unclear(r) => self.vague(r, o),
        };
        // The count names first what stands first on the page.
        let errand_first = featured.is_empty() && matches!(waiting.first(), Some(Waiting::Errand(_)));
        // The card the address names stands alone at the top: a push's, or a line of a closed fold, which leaves its fold.
        if let Some(&card) = featured.first() {
            if str_field(card, "status") != "open" { out.push_str("<p class=\"lead\">This card is closed.</p>"); }
            cards(out, |o| self.card(card, o));
        } else if let Some(id) = self.featured {
            let named = |r: &&Value| str_field(r, "id") == id;
            let row = |w: &Waiting<'_>| matches!(w, Waiting::Question(r) | Waiting::Errand(r) | Waiting::Unclear(r) if named(r));
            if let Some(at) = waiting.iter().position(row) {
                cards(out, |o| draw(&waiting.remove(at), o));
            } else if let Some(at) = later.iter().position(row) {
                cards(out, |o| draw(&later.remove(at), o));
            } else if let Some(at) = tasks.iter().position(named) {
                cards(out, |o| self.task(tasks.remove(at), o));
            } else if let Some(at) = told.iter().position(named) {
                cards(out, |o| self.task(told.remove(at), o));
            } else if self.reads("decisions") {
                self.closed_featured(id, out);
            }
        }
        let (questions, things) = (self.facts.get("decisions").is_some_and(Value::is_object), self.facts.get("asks").is_some_and(Value::is_array) && self.facts.get("tasks_unread") != Some(&Value::Bool(true)));
        let panes = self.facts.get("panes").is_none_or(Value::is_array);
        let rooms = self.facts.get("room_questions_unread") != Some(&Value::Bool(true));
        let complete = questions && things && panes && rooms;
        let unread = match (questions, things) {
            (true, true) if panes && !rooms => "Unanswered messages in rooms",
            (true, true) if !panes && rooms => "What agents ask in their own windows",
            (true, true) => "What agents ask in their own windows and unanswered messages in rooms",
            (false, true) => "Your questions",
            (true, false) => "The things only you can do",
            _ => "Your questions and the things only you can do",
        };
        let room_questions = self.rows("room_questions");
        let lead = match (asked + to_do, complete) {
            (0, true) if !room_questions.is_empty() => "You have unanswered messages in rooms.".to_owned(),
            (0, true) => "Nothing needs you right now.".to_owned(),
            (0, false) => format!("{unread} could not be read. Something may be waiting for you."),
            (1, _) => format!("One thing needs you: {}.", if asked == 1 { "a question to answer" } else { "something only you can do" }),
            (n, _) => {
                let both = asked_and_to_do(asked, to_do);
                let both = match both.split_once(" and ") { Some((asks, does)) if errand_first => format!("{does} and {asks}"), _ => both };
                format!("{} things need you: {both}.", crate::render::capped(n))
            }
        };
        for r in self.sent().0 {
            // Another's answer to the card the address names stands at the top already, with the same words.
            if r["answered_by"].is_object() && self.featured == Some(str_field(r, "id")) { continue; }
            let asker = who(str_field(r, "asker"));
            let sent = answerer(r).map_or_else(|| format!("Sent to <b>{asker}</b>"), |name| format!("<b>{name}</b> answered <b>{asker}</b>"));
            let _ = write!(out, "<p class=\"notice sent\">{sent}: {} <small>{}, {}</small></p>", his_answer(r), free_text(str_field(r, "title")), when(r));
        }
        self.answered_cards(out);
        let _ = write!(out, "<p class=\"lead\">{lead}</p>");
        if asked + to_do == 0 && complete && room_questions.is_empty() {
            out.push_str("<p class=\"sub\">When an agent needs a decision from you, or something only you can do, it shows up here.</p>");
        }
        if !complete {
            let mut parts = vec![("decisions", "your questions"), ("asks", "things only you can do")];
            if self.facts.get("tasks_unread") == Some(&Value::Bool(true)) { parts.push(("owner_asks", "tasks that wait for you")); }
            if !rooms { parts.push(("room_questions_unread", "unanswered messages in rooms")); }
            push_unread(out, self.facts, &parts);
        }
        if !panes { push_unread(out, self.facts, &[("panes", "what agents ask in their own windows")]); }
        let (first, rest) = waiting.split_at(waiting.len().min(OPENS_WITH));
        let (first_tasks, rest_tasks) = tasks.split_at(tasks.len().min(OPENS_WITH));
        if !first.is_empty() || !first_tasks.is_empty() {
            cards(out, |o| { for w in first { draw(w, o); } for r in first_tasks { self.task(r, o); } });
        }
        let line = |w: &Waiting<'_>, state: Option<String>, o: &mut String| {
            let (row, title, by) = match w {
                Waiting::Question(r) => (r, str_field(r, "title").to_owned(), str_field(r, "asker")),
                Waiting::Errand(r) => (r, match str_field(r, "do") { "" => "Something only you can do", what => what }.to_owned(), errand_from(r)),
                Waiting::Unclear(r) => (r, match str_field(r, "ask") { "" => "Sign in to read it.".to_owned(), words => crate::look_home::clipped(words, 120) }, vague_from(r)),
                Waiting::Pane(_) => return draw(w, o),
            };
            if !opens_alone(str_field(row, "id")) { return draw(w, o); }
            let state = state.or_else(|| due_words(row, &self.zone, self.now)).unwrap_or_else(|| "open".to_owned());
            push_line(o, row, &title, by, &state);
        };
        let task_line = |task: &Value, state: Option<String>, o: &mut String| {
            if !opens_alone(str_field(task, "id")) { return self.task(task, o); }
            let state = state.or_else(|| due_words(task, &self.zone, self.now)).unwrap_or_else(|| "open".to_owned());
            let row = json!({"id": task["id"], "ts": str_field(task, "since")});
            push_line(o, &row, &crate::look_home::clipped(task_title(task), 120), self.task_agent(task), &state);
        };
        fold(out, "More that waits for you", rest.len() + rest_tasks.len(), false, |o| lines(o, |o| {
            for w in rest { line(w, None, o); }
            for r in rest_tasks { task_line(r, None, o); }
        }));
        fold(out, "Unanswered in rooms", room_questions.len(), false, |o| lines(o, |o| {
            for r in room_questions {
                let _ = write!(o, "<li><a href=\"{}\">{}</a> <span class=\"sub\">{} in {}</span></li>",
                    esc(str_field(r, "href")), free_text(str_field(r, "title")), free_text(str_field(r, "by")), free_text(str_field(r, "room")));
            }
        }));
        fold(out, "You answered, and the agent has it", told.len(), false, |o| lines(o, |o| for r in &told {
            let sent = self.list("requests").iter().find(|q| q["id"] == r["told"]);
            task_line(r, Some(sent.map_or_else(|| "you answered".to_owned(), |q| format!("you answered {}", when(q)))), o);
        }));
        fold(out, "Put off until later", later.len(), false, |o| lines(o, |o| for w in &later {
            let back = match w { Waiting::Pane(r) | Waiting::Question(r) | Waiting::Errand(r) | Waiting::Unclear(r) => field_str(r, "back_at") };
            line(w, Some(format!("back {}", owner_when(&back, &self.zone, self.now))), o);
        }));
        fold(out, "Answered, but not delivered yet", stuck.len(), stuck.len() <= OPENS_WITH, |o| lines(o, |o| for c in &stuck {
            line(&Waiting::Question(c), Some("answered, not delivered".to_owned()), o);
        }));
        let missed: Vec<String> = self.facts.get("panes_missed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(who).collect();
        if let Some((last, first)) = missed.split_last() {
            let (windows, them) = if first.is_empty() { (format!("{last}'s window"), "there") } else { (format!("the windows of {} and {last}", first.join(", ")), "in them") };
            let _ = write!(out, "<p class=\"sub\">Fleet could not look into {windows} just now, so a question {them} would not show here. It looks again by itself.</p>");
        }
        if !vague.is_empty() {
            let (n, s) = (vague.len(), if vague.len() == 1 { "" } else { "s" });
            let _ = write!(out, "<p class=\"sub\"><a href=\"/on-you?tab=unclear\">{UNCLEAR}: {n} other ask{s}</a>. Nothing says yet what you should do.</p>");
        }
    }

    /// Who works on a task row: its owner, unless that is nobody or the person reading.
    fn task_agent<'t>(&self, task: &'t Value) -> &'t str {
        let agent = str_field(task, "owner");
        if agent == str_of(self.facts, "owner_name") { "" } else { agent }
    }

    /// A task row that waits for his move: what it is, who works on it, its next step, and one button that answers them.
    /// The answer goes the way of any request he files (`file`), so it is delivered and stands under You asked for.
    fn task(&self, task: &Value, out: &mut String) {
        let (id, agent) = (str_field(task, "id"), str_field(task, "owner"));
        let title = crate::look_home::clipped(task_title(task), 120);
        let nobody = self.task_agent(task).is_empty();
        let head = json!({"id": id, "due": task["due"], "waits": true, "ts": str_field(task, "since")});
        push_card_head(out, &head, &title, "Asked by", self.task_agent(task), "", CardClock { zone: &self.zone, now: self.now });
        // A row he answered that asks again says first what is new.
        let new = str_field(task, "asked_before");
        let before = fleetd_infra::owner_wait::answered(id, None, self.list("requests").iter().filter_map(Value::as_object));
        if let Some(sent) = before.filter(|_| waits_on_you(task) && !new.is_empty()) {
            let sent = Value::Object(sent.clone());
            let _ = write!(out, "<p class=\"lead\">You answered this {}. New: {}</p>", when(&sent), linked_text(new));
        }
        answers_quiet(task, out);
        push_story(out, str_field(task, "next"));
        let proposed = close_proposal(task);
        if let Some(proposal) = proposed {
            let by = str_field(proposal, "by");
            let who = if by.is_empty() { "A seat".to_owned() } else { esc(by) };
            out.push_str(&format!(
                "<p class=\"lead\">This row is met. {who} filed the close and the project lead repeats it; nothing else is asked of you.</p>"
            ));
        }
        if self.answers.is_empty() && str_field(task, "next").is_empty() && proposed.is_none() { push_sign_in(out, "to read it and answer"); }
        if let Some(sent) = self.list("requests").iter().find(|q| !waits_on_you(task) && q["id"] == task["told"]) {
            let _ = write!(out, "<p class=\"reply\"><b>You</b>, {}: {}</p>", when(sent), linked_text(str_field(sent, "context")));
        } else if self.answers.contains(&"file") && !nobody && proposed.is_none() {
            let _ = write!(out, "<details class=\"tell\"><summary>Answer</summary><label class=\"sub\">Your answer to {}<textarea data-draft name=\"tell-{}\" rows=\"2\" autocomplete=\"off\"></textarea></label><button type=\"button\" class=\"go\" data-decide=\"file\" data-to=\"{}\">Send</button></details>",
                who(agent), esc(id), esc(agent));
        } else if self.answers.contains(&"window") {
            out.push_str(ON_DEVICE);
        }
        let _ = write!(out, "<details class=\"quiet\"><summary>Details</summary><p class=\"sub\">{} <a href=\"{}\">{}</a>, {}</p></details></div>",
            free_text(str_field(task, "title")), esc(str_field(task, "link")), esc(id), esc(&ask_state(task, &self.zone, self.now)));
    }

    /// Who answered a card that its asker has by now, when, and what: "answered by mia (member of garden, this Fleet), 4:18 AM: Blue".
    fn was_answered(&self, r: &Value) -> String {
        let by = answerer(r).map_or_else(String::new, |name| format!(" by {name}"));
        let what = Some(his_answer(r)).filter(|a| !a.is_empty() || !self.facts.contains_key("hidden")).unwrap_or_else(|| crate::signed::SIGN_IN.into());
        format!("answered{by}, {}: {what}", when(r))
    }

    fn closed_featured(&self, id: &str, out: &mut String) {
        out.push_str("<p class=\"lead\">This card is closed.</p>");
        for key in ["closed", "sent"] {
            let Some(r) = self.list(key).iter().find(|c| str_field(c, "id") == id) else { continue };
            let detail = if key == "closed" {
                format!("{}, {}", status_word(r), linked_text(str_field(r, "because")))
            } else {
                self.was_answered(r)
            };
            let _ = write!(out, "<div class=\"node card\"><h3>{}</h3><p class=\"sub\">{}</p></div>",
                free_text(str_field(r, "title")), detail);
            return;
        }
        out.push_str("<p class=\"sub\">It is no longer on On You.</p>");
    }

    fn answered_cards(&self, out: &mut String) {
        // Just sent, or not delivered yet: it has its own line on this tab.
        let (just, undelivered) = (self.sent().0, self.list("entries"));
        let mut answered: Vec<&Value> = self.rows("his_asks").iter().filter(|a| {
            let card = str_field(a, "card");
            !card.is_empty() && !matches!(str_field(a, "state"), "works" | "dropped")
                && !just.iter().copied().chain(undelivered).any(|c| str_field(c, "id") == card)
        }).collect();
        answered.sort_by_cached_key(|a| std::cmp::Reverse((stamp_epoch(str_field(a, "at")).map_or(i64::MIN, |n| n as i64), str_field(a, "id").to_owned())));
        if answered.is_empty() { return; }
        let (first, rest) = answered.split_at(answered.len().min(5));
        let line = |ask: &Value, out: &mut String| {
            let age = when(&json!({"ts": ask["at"]}));
            // A card no ledger holds is named by the ask's own words, which a visitor who is not signed in never gets: he
            // sees the title and the state word, no record id and no task link.
            let title = ["title", "gist"].map(|key| str_field(ask, key)).into_iter().find(|t| !t.is_empty()).unwrap_or(crate::signed::SIGN_IN);
            let task = str_field(ask, "task");
            let link = if self.facts.contains_key("hidden") { String::new() } else {
                match task.strip_prefix("task/").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
                    Some(_) => format!(", <a href=\"{}\">{task}</a>", crate::owner_forms::href("task", task)),
                    None => String::new(),
                }
            };
            let _ = write!(out, "<li>{} <span class=\"sub\">{}{link}, {age}</span></li>", free_text(title), crate::his_asks::state_word(str_field(ask, "state")));
        };
        fold(out, "What you answered, and what came of it", first.len(), false, |o| lines(o, |o| {
            for ask in first { line(ask, o); }
        }));
        fold(out, "More you answered", rest.len(), false, |o| lines(o, |o| {
            for ask in rest { line(ask, o); }
        }));
    }

    fn asked(&self, out: &mut String, only: Option<&str>) {
        let record = self.facts.get("his_asks").and_then(Value::as_array);
        let requests: Vec<&Value> = self.list("requests").iter().filter(|r| str_field(r, "status") == "open").collect();
        let open = requests.len();
        if let Some(rows) = record {
            crate::his_asks::draw(out, rows, self.facts, only, &self.zone, self.now);
        } else {
            if self.facts.contains_key("his_asks_why") {
                out.push_str("<p class=\"sub\">The record of what you asked did not read. Below is only what an agent labelled by hand.</p>");
                push_unread(out, self.facts, &[("his_asks", "the record of what you asked")]);
            }
            if let Some(asks) = self.facts.get("owner_asks").and_then(Value::as_array) {
                let n = asks.len() + crate::his_asks::unanswered(self.rows("wishes"));
                let (late, rest) = late_and_waiting(asks, &self.zone, self.now);
                let rest = if rest == 0 { String::new() } else { format!(", {rest} waiting for a set day") };
                // The page's one sentence about what is open counts the requests filed from it too.
                let filed = match open { 1 => "1 request of yours is open, below.".to_owned(), m => format!("{m} requests of yours are open, below.") };
                let lead = match (n, open) {
                    (0, 0) => "Nothing you asked for is open.".to_owned(),
                    (0, _) => filed,
                    (_, 0) => format!("{n} open, {late} late{rest}."),
                    _ => format!("{n} open, {late} late{rest}; {filed}"),
                };
                let _ = write!(out, "<p class=\"lead\">{lead}</p>");
            }
            // A reader without a session gets their number alone, above.
            if !self.facts.contains_key("hidden") { crate::his_asks::draw_wishes(out, self.rows("wishes"), &self.zone, self.now); }
            push_owner_asks(out, self.facts, &self.zone, self.now);
        }
        let may_file = self.answers.contains(&"file");
        if may_file || open > 0 {
            // What waits is never behind a closed fold: only the empty form is.
            let title = if open == 0 { "Ask an agent for something" } else { "What you asked agents for" };
            fold_any(out, title, open, open > 0, |o| {
                if open > 0 { cards(o, |o| for r in &requests { draw_request(r, self.answers, &self.zone, self.now, o); }); }
                if may_file {
                    o.push_str(
                        "<div class=\"node card\" id=\"file-card\">\
                         <label class=\"sub\">Which agent <input id=\"file-to\" name=\"file-to\" size=\"14\" autocomplete=\"off\" placeholder=\"its name\"></label>\
                         <label class=\"sub\">What you need <input id=\"file-title\" name=\"file-title\" size=\"48\" autocomplete=\"off\" placeholder=\"in one line\"></label>\
                         <label class=\"sub\">Why, and what it is for<textarea id=\"file-context\" name=\"file-context\" rows=\"2\"></textarea></label>\
                         <button type=\"button\" data-decide=\"file\">Send the request</button></div>",
                    );
                }
            });
        }
        if record.is_none() { push_unread(out, self.facts, &[("owner_asks", "what you asked for"), ("wishes", "what you wrote to your leads")]); }
        out.push_str("<p class=\"sub\"><a class=\"lone\" href=\"/work\">Who has what, on Work</a></p>");
    }

    fn unclear(&self, out: &mut String) {
        let mut vague = self.asks().1;
        vague.sort_by_key(|r| std::cmp::Reverse(ts_id_key(r)));
        if !self.reads("asks") { return push_unread(out, self.facts, &[("asks", "things only you can do")]); }
        let lead = match vague.len() { 0 => "No agent has anything to explain.".to_owned(), 1 => "One ask does not say what you should do.".to_owned(), n => format!("{n} asks do not say what you should do.") };
        let _ = write!(out, "<p class=\"lead\">{lead}</p>");
        if vague.is_empty() { return; }
        // Only a page that carries the button may name it.
        let next = if self.answers.contains(&"file") { "Press Ask, and the agent says exactly that." } else { "The agent that wrote one can say it plainly." };
        let _ = write!(out, "<p class=\"sub\">These are not written as one thing to do, with a place and a time. {next}</p>");
        cards(out, |o| for r in &vague { self.vague(r, o); });
    }

    fn answered(&self, out: &mut String) {
        if !self.reads("asks") { push_unread(out, self.facts, &[("asks", "things only you can do")]); }
        if !self.reads("decisions") { return push_unread(out, self.facts, &[("decisions", "your questions")]); }
        let (closed, answered) = (self.list("closed"), self.list("sent"));
        let over: Vec<&Value> = self.list("requests").iter().filter(|r| str_field(r, "status") != "open").collect();
        if closed.is_empty() && answered.is_empty() && over.is_empty() { out.push_str("<p class=\"lead\">Nothing was answered or closed lately.</p>"); }
        fold(out, "Answered or closed lately", closed.len() + answered.len(), true, |o| {
            o.push_str("<ul>");
            for r in answered {
                let _ = write!(o, "<li>{} <span class=\"sub\">{}</span></li>", free_text(str_field(r, "title")), self.was_answered(r));
            }
            for c in closed {
                let _ = write!(o, "<li>{} <span class=\"sub\">{}, {}: {}</span></li>",
                    free_text(str_field(c, "title")), status_word(c), when(c), Some(linked_text(str_field(c, "because"))).filter(|b| !b.is_empty() || !self.facts.contains_key("hidden")).unwrap_or_else(|| crate::signed::SIGN_IN.into()));
            }
            o.push_str("</ul>");
        });
        fold(out, "What you asked agents for that is finished", over.len(), false, |o| cards(o, |o| for r in &over { draw_request(r, self.answers, &self.zone, self.now, o); }));
    }
}

/// A closed card's status in his words: "dismissed" is the record's.
fn status_word(card: &Value) -> String {
    match str_field(card, "status") { "dismissed" => "closed".to_owned(), other => esc(other) }
}

/// One card behind a fold, in one line: its title (a link that opens it alone at the top of the page), who asked, when,
/// and where it stands.
fn push_line(out: &mut String, item: &Value, title: &str, by: &str, state: &str) {
    let project = match str_field(item, "project") { "" => String::new(), p => format!(", for the project {}", free_text(p)) };
    let age = match when(item) { w if w.is_empty() => w, w => format!(", {w}") };
    let _ = write!(out, "<li><a href=\"/on-you?card={}\">{}</a> <span class=\"sub\">Asked by {}{age}{project}, {}</span></li>",
        esc(str_field(item, "id")), free_text(title), asker(by), esc(state));
}

fn lines(out: &mut String, body: impl FnOnce(&mut String)) {
    out.push_str("<ul>");
    body(out);
    out.push_str("</ul>");
}

fn cards(out: &mut String, body: impl FnOnce(&mut String)) {
    out.push_str("<div class=\"cards needs\">");
    body(out);
    out.push_str("</div>");
}

/// A closed fold with its count, or nothing when it would be empty. The count stands in its own tag: a refresh finds an
/// opened fold again by the words before it (console.js).
fn fold(out: &mut String, title: &str, n: usize, open: bool, body: impl FnOnce(&mut String)) {
    if n > 0 { fold_any(out, title, n, open, body); }
}

pub(crate) fn fold_any(out: &mut String, title: &str, n: usize, open: bool, body: impl FnOnce(&mut String)) {
    let count = if n > 0 { format!("<small>{n}</small>") } else { String::new() };
    let _ = write!(out, "<details class=\"fold\"{}><summary>{title} {count}</summary>", if open { " open" } else { "" });
    body(out);
    out.push_str("</details>");
}

/// Why a ledger that was written once is not there to read: its hash chain stands beside it and the ledger does not. A fleet
/// that never asked anything has neither, and there an absent ledger is an empty one.
fn gone(ledger: &Path) -> Option<String> {
    let mut chain = ledger.as_os_str().to_owned();
    chain.push(".chain");
    (!ledger.exists() && Path::new(&chain).exists()).then(|| format!("{} is gone, and its chain is still there", ledger.display()))
}

/// The parts that did not read, as one quiet line; each reason is inside, for whoever repairs it.
fn push_unread(out: &mut String, facts: &Map<String, Value>, parts: &[(&str, &str)]) {
    let unread: Vec<_> = parts.iter().filter(|(key, _)| !facts.get(*key).is_some_and(|v| v.is_object() || v.is_array())).collect();
    if unread.is_empty() { return; }
    let names: Vec<&str> = unread.iter().map(|(_, name)| *name).collect();
    let _ = write!(out, "<details class=\"quiet\"><summary>Part of this page did not load: {}</summary>", names.join(" and "));
    for (key, name) in unread {
        let why = facts.get(&format!("{key}_why")).and_then(Value::as_str).unwrap_or("the record was not read");
        let _ = write!(out, "<p class=\"sub\">{name}: {}</p>", free_text(why));
    }
    out.push_str("</details>");
}

/// What the owner asked for, from the records: the owner's own words, state, by-when and the task. A closed ask is absent
/// from the task record, so it leaves within one refresh. Nobody is named here: the reader is the owner. The ones whose
/// words the owner's record carries come first, newest first; past `ASKS_SHOWN` a row is its title and its link.
fn push_owner_asks(out: &mut String, facts: &Map<String, Value>, zone: &Zone, now: i64) {
    let mut items: Vec<&Value> = facts.get("owner_asks").and_then(Value::as_array).into_iter().flatten().collect();
    let proven = |r: &Value| r["words"]["found"] == true;
    let number = |r: &Value| str_field(r, "id").rsplit('/').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    let late = |r: &Value| by_when(r, zone, now).starts_with("late");
    // A row waiting on the owner stands first of all: it is his move, and nothing else moves it. Then what is late.
    items.sort_by_cached_key(|r| std::cmp::Reverse((waits_on_you(r), late(r), proven(r), str_field(&r["words"], "at").to_owned(), number(r))));
    // Why it waits, for the reader who is signed in.
    let rest_line = |r: &Value| match rests_until(r, now).map(|_| str_field(&r["standdown"], "reason")) {
        Some(why) if !why.is_empty() => format!("<p class=\"sub\">at rest: {}</p>", free_text(why)),
        _ => String::new(),
    };
    // What he asked for is his own words: the stage in front of a title ([probe], [scale]) is Work's, not his.
    let title = |r: &Value| free_text(intent::bare(str_field(r, "title")));
    let (shown, rest) = items.split_at(items.len().min(ASKS_SHOWN));
    fold(out, "What you asked for", items.len(), true, |o| {
        o.push_str("<div class=\"scroll\"><table class=\"cols\"><tr><th>Your words</th><th class=\"nowrap\">State</th><th class=\"nowrap\">By when</th><th class=\"nowrap\">Task</th></tr>");
        for r in shown {
            // A passage the owner's record, as far as it is read, does not carry is never shown as proven words.
            let (words, at) = (str_field(&r["words"], "text"), str_field(&r["words"], "at"));
            // His words are the headline; the time is his words' own stamp, beside them in his own clock ("Tue 5:39pm").
            let mark = match (words.is_empty(), proven(r)) {
                (true, _) => String::new(),
                (false, true) => owner_when(at, zone, now),
                (false, false) => "as noted in the task, older than what this page reads".to_owned(),
            };
            let line = |before: &str, text: &str| if text.is_empty() { String::new() } else { format!("<p class=\"sub\">{before}{text}</p>") };
            let _ = write!(o, "<tr><td>{}{}{}{}</td><td class=\"nowrap\">{}</td><td class=\"nowrap\">{}</td><td class=\"nowrap\"><a href=\"{}\">{}</a></td></tr>",
                // A row with no words of his is headed by its title, not by an empty line.
                if words.is_empty() { title(r) } else { linked_text(words) }, line("", &mark),
                if words.is_empty() { String::new() } else { line("", &title(r)) }, line("with ", &free_text(str_field(r, "owner"))) + &rest_line(r),
                esc(&ask_state(r, zone, now)), esc(&by_when(r, zone, now)), esc(str_field(r, "link")), esc(str_field(r, "id")));
        }
        o.push_str("</table></div>");
        fold(o, "The rest of what you asked for", rest.len(), false, |o| {
            o.push_str("<ul>");
            for r in rest {
                let _ = write!(o, "<li><a href=\"{}\">{}</a> <span class=\"sub\">{}, {}, {}</span></li>",
                    esc(str_field(r, "link")), title(r),
                    esc(&ask_state(r, zone, now)), esc(&by_when(r, zone, now)), esc(str_field(r, "owner")));
            }
            o.push_str("</ul>");
        });
    });
}

/// Seconds since an RFC 3339 stamp (negative: still ahead), or None when it does not read.
fn age_s(ts: &str) -> Option<i64> {
    stamp_epoch(ts).map(|then| (UtcTimestamp::now().map(|n| n.as_unix_f64()).unwrap_or(0.0) - then) as i64)
}

/// The Unix second a row's stamp reads as: a bare NUMBER (the task record's own `due`, e.g. 1797480000, and the ask's
/// `due`, e.g. 1797480000.0 for `Nh`/`Nd`/`Nm`) first, then an RFC 3339 stamp. `str_field` gives "" for a number, so a
/// row whose `due` is a number used to read "no date" on every page — the task record's `due` is a number, and 15211 of
/// the 17582 open/active rows carry one. None reads nothing.
pub(crate) fn stamp_epoch(ts: &str) -> Option<f64> {
    let ts = ts.trim();
    if ts.is_empty() { return None; }
    ts.parse::<i64>().ok().filter(|&n| UtcTimestamp::from_unix_parts(n, 0).is_some()).map(|n| n as f64)
        // A number the ledger wrote with a fraction reads too: `i64` alone gave it up, and the row then printed its own
        // digits as its by-when and stood with the rows that carry no date at all. Reject non-finite values
        // (`NaN`/`inf`/`-inf`) and out-of-range epochs so `at + zone.offset_at(at)` cannot overflow or turn `NaN`
        // into 1970.
        .or_else(|| ts.parse::<f64>().ok().filter(|n| n.is_finite() && UtcTimestamp::from_unix_parts(n.floor() as i64, 0).is_some()))
        .or_else(|| UtcTimestamp::parse_rfc3339(ts).map(UtcTimestamp::as_unix_f64))
}

/// The owner's clock: `clock.zone` (the owner's IANA zone, the same key the morning report and the intent log read),
/// loaded from zoneinfo. A name zoneinfo cannot load reads UTC, as every other reader of `clock.zone` does.
pub fn owner_zone(settings: &ConsoleSettings) -> Zone {
    Zone::load(Path::new("/usr/share/zoneinfo"), &settings.clock_zone).unwrap_or_else(|_| Zone::utc())
}

/// A stamp as the owner reads his own clock: "today 8:39pm" when it falls today, "tomorrow 8:39pm" tomorrow,
/// "yesterday 8:39pm" yesterday, "Tue 8:39pm" (the weekday's own three letters) two to six days ahead, and beyond
/// that "Jan 12, 8:39pm" — a bare weekday means "this week's Tuesday", so a date outside the owner's own week
/// carries its month and day, and a past one does too: "Wed" two days back would read as the Wednesday ahead.
/// A stamp that does not read stays as it stands, never as a guess.
pub(crate) fn owner_when(ts: &str, zone: &Zone, now: i64) -> String {
    let Some(epoch) = stamp_epoch(ts) else { return ts.to_owned() };
    let at = epoch.floor() as i64;
    let (y, m, d, hh, mi) = civil_day(at + zone.offset_at(at));
    let days = (at + zone.offset_at(at)).div_euclid(86_400);
    let today = now.days_in(zone);
    let day_word = match days - today {
        0 => "today".to_owned(),
        1 => "tomorrow".to_owned(),
        -1 => "yesterday".to_owned(),
        // Two to six days ahead still read as a weekday; the rest — past ones included — carry their month and day.
        2..=6 => weekday_abbr(days_from_civil(y, m, d)).to_owned(),
        _ => format!("{} {d},", month_abbr(m)),
    };
    let h12 = if hh % 12 == 0 { 12 } else { hh % 12 };
    let suffix = if hh < 12 { "am" } else { "pm" };
    format!("{day_word} {h12}:{mi:02}{suffix}")
}

/// The local (y, m, d, hour, minute) of a Unix second read in `zone`'s wall clock.
fn civil_day(at: i64) -> (i64, i64, i64, i64, i64) {
    let (y, m, d) = fleetd_infra::time::civil_from_days(at.div_euclid(86_400));
    let sod = at.rem_euclid(86_400);
    (y, m, d, sod / 3600, (sod % 3600) / 60)
}

/// Which local day a Unix second falls in, read in `zone`'s wall clock: days since 1970-01-01. "Today", "tomorrow" and
/// "yesterday" are days apart in the owner's own clock, not in UTC's.
trait LocalDay {
    fn days_in(self, zone: &Zone) -> i64;
}

impl LocalDay for i64 {
    fn days_in(self, zone: &Zone) -> i64 {
        (self + zone.offset_at(self)).div_euclid(86_400)
    }
}

/// The weekday's three letters for a day `days` since 1970-01-01 (1970-01-01 was Thursday).
fn weekday_abbr(days: i64) -> &'static str {
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    NAMES[(days + 4).rem_euclid(7) as usize]
}

/// The month's three letters. The same three the other two date readers in this crate name (`look::day`,
/// `look_feed::stamp`); a third spelling would make the console say two things for one month.
pub(crate) fn month_abbr(month: i64) -> &'static str {
    const NAMES: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    NAMES[(month - 1).rem_euclid(12) as usize]
}

/// A span of time as people say it: "3 minutes", "2 hours", "20 days".
fn span_words(secs: i64) -> String {
    let (n, unit) = match secs {
        s if s < 3_600 => ((s / 60).max(1), "minute"),
        s if s < 86_400 => (s / 3_600, "hour"),
        s if s < 60 * 86_400 => (s / 86_400, "day"),
        s => (s / (30 * 86_400), "month"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// A row's by-when in the owner's own clock: "today 8pm", "Thu 5pm", "in 3 days", or "late, was Thu 5pm" when it has
/// passed. The row's `due` reads as a NUMBER (the task record's own form) or as an RFC 3339 stamp; a stamp that does not
/// read stays as it stands. Nothing reads "no date" only when the row carries no due at all.
pub(crate) fn by_when(item: &Value, zone: &Zone, now: i64) -> String {
    if let Some(row) = item.as_object() {
        if let Some(wait) = fleetd_tasks::resident::offer::is_waiting(row, now as f64) {
            return wait;
        }
    }
    let due = field_str(item, "due");
    if due.trim().is_empty() { return "no date".to_owned(); }
    let Some(epoch) = stamp_epoch(&due) else { return due.to_owned() };
    let at = epoch.floor() as i64;
    let friendly = owner_when(&due, zone, now);
    if let Some(until) = rests_until(item, now).filter(|until| *until > epoch && !waits_on_you(item)) {
        return format!("waits until {}", owner_when(&until.to_string(), zone, now));
    }
    match (at < now, waits_on_you(item)) {
        (true, true) => format!("late since {friendly}"),
        (true, false) => format!("late, was {friendly}"),
        (false, _) => friendly,
    }
}

/// Of what he asked for, how many are past their date and how many wait for a set day, by the words their rows show.
fn late_and_waiting(asks: &[Value], zone: &Zone, now: i64) -> (usize, usize) {
    let said: Vec<String> = asks.iter().map(|r| by_when(r, zone, now)).collect();
    (said.iter().filter(|s| s.starts_with("late")).count(), said.iter().filter(|s| s.starts_with("waits until")).count())
}

/// The day a task's keeper stood it down to, while that day is still to come: it waits by word, so it is not late.
pub(crate) fn rests_until(row: &Value, now: i64) -> Option<f64> {
    row["standdown"]["until"].as_f64().filter(|until| *until > now as f64)
}

/// True when the ask's own words say the owner must act and he has not answered them: it is his move, not an agent's.
fn waits_on_you(ask: &Value) -> bool { ask["waits"] == true && ask["told"].is_null() && close_proposal(ask).is_none() }

fn close_proposal(ask: &Value) -> Option<&Value> { ask.get("close_proposal").filter(|p| !p.is_null()) }

/// The State cell of an ask: its task state, and for a row waiting on the owner "waiting on you since <when>" in his clock.
fn ask_state(ask: &Value, zone: &Zone, now: i64) -> String {
    if let Some(proposal) = close_proposal(ask) {
        let by = str_field(proposal, "by");
        let who = if by.is_empty() { "a seat" } else { by };
        return format!("done and waiting for the project lead to repeat the close (proposed by {who})");
    }
    if !waits_on_you(ask) { return str_field(ask, "state").to_owned(); }
    match str_field(ask, "since") {
        "" => "waiting on you".to_owned(),
        since => format!("waiting on you since {}", owner_when(since, zone, now)),
    }
}

/// When a row was written, escaped: "just now", "2 hours ago". A stamp that does not read stays as it is.
fn when(item: &Value) -> String {
    let ts = str_field(item, "ts");
    match age_s(ts) {
        None => esc(ts),
        Some(s) if s < 60 => "just now".to_owned(),
        Some(s) => format!("{} ago", span_words(s)),
    }
}

/// True for a source that is a quote's stamp, which names no agent.
fn is_quote(source: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    source.split_whitespace().skip(1).any(|word| {
        let parts: Vec<&str> = word.split('-').collect();
        matches!(parts.as_slice(), [m, d] | [_, m, d] if m.len() == 2 && digits(m) && d.len() >= 2 && digits(d.get(..2).unwrap_or("")))
    })
}

fn named_task_owner(words: &str, rows: &[Value]) -> Option<String> {
    let id = words.split(|c: char| !(c.is_ascii_alphanumeric() || c == '/')).find(|w| {
        w.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })?;
    let owner = str_field(rows.iter().find(|r| str_field(r, "id") == id)?, "owner").trim();
    (!owner.is_empty() && owner != "-" && !owner.eq_ignore_ascii_case("unowned")).then(|| owner.to_owned())
}

/// Who wrote a row, escaped: an agent's name, or words for a sender that has only a number or is a quote's stamp.
fn who(sender: &str) -> String {
    if is_quote(sender) { return "an agent".to_owned(); }
    let name = sender.split(':').next().unwrap_or("").trim();
    let numbered = name.len() == 36 && name.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if name.is_empty() || name == "cli" || numbered { "an agent".to_owned() } else { free_text(name) }
}

/// Who asks, on a card: a bare name reads as a coworker to somebody new, so it is said to be their agent.
fn asker(sender: &str) -> String {
    match who(sender) { name if name == "an agent" => name, name => format!("your agent {name}") }
}

/// The project a card stands in: the one it was filed for, else the one its asker's name belongs to.
fn card_project(card: &Value, project_of: &impl Fn(&str) -> Option<String>) -> Option<String> {
    match str_field(card, "for") { "" => project_of(str_field(card, "asker")), named => Some(named.to_owned()) }
}

/// Who answered a card, when that was not the owner. A reader who is not signed in is told that much, and no name.
fn answerer(card: &Value) -> Option<String> {
    card.get("answered_by").map(|by| match str_field(by, "who") { "" => "Somebody else".to_owned(), name => free_text(name) })
}

fn his_answer(r: &Value) -> String {
    let (label, comment) = (free_text(str_field(r, "label")), linked_text(str_field(r, "comment")));
    let answer = match (str_field(r, "choice") == fleetd_chat::owner_cards::OWN_WORDS, comment.is_empty()) {
        (true, _) => comment,
        (false, true) => label,
        (false, false) => format!("{label}. {comment}"),
    };
    // What his press on a typed grant wrote.
    match str_field(r, "set") { "" => answer, set => format!("{answer}<br>Set: {}", free_text(set)) }
}

/// A long story is cut at a paragraph or a sentence, and the rest opens in place.
fn push_story(out: &mut String, text: &str) {
    if text.trim().is_empty() { return; }
    let limit = text.char_indices().nth(STORY_CHARS).map(|(at, _)| at);
    let cut = limit.and_then(|at| {
        let head = &text[..at];
        head.rfind("\n\n").or_else(|| head.rfind('\n')).or_else(|| head.rfind(". ").map(|i| i + 1)).or_else(|| head.rfind(' ')).filter(|i| *i > 0)
    });
    let (head, rest) = text.split_at(cut.unwrap_or(text.len()));
    let _ = write!(out, "<div class=\"ctx\">{}</div>", linked_text(head));
    if !rest.trim().is_empty() {
        let _ = write!(out, "<details><summary>Read the rest</summary><div class=\"ctx\">{}</div></details>", linked_text(rest.trim()));
    }
}

/// The owner's clock for a card head: the zone every stamp reads in, and the instant to read from.
struct CardClock<'a> {
    zone: &'a Zone,
    now: i64,
}

/// A row's date as a card and a fold's line say it, or nothing when it has none.
fn due_words(item: &Value, zone: &Zone, now: i64) -> Option<String> {
    match by_when(item, zone, now) {
        d if d == "no date" => None,
        d if d.starts_with("late") => Some(d),
        d => Some(format!("by {d}")),
    }
}

/// A card's opening tag, its question, and who wrote it when. `says` is the verb line before the name.
fn push_card_head(out: &mut String, item: &Value, title: &str, says: &str, by: &str, extra: &str, clock: CardClock<'_>) {
    let rev = item.get("rev").and_then(Value::as_u64).unwrap_or(1);
    // A card filed for a project is marked so; else the project is only where its asker works.
    let project = match (str_field(item, "for"), str_field(item, "project")) {
        ("", "") => String::new(),
        ("", p) => format!(", for the project {}", free_text(p)),
        (p, _) => format!(" <span class=\"pill\">for {}</span>", free_text(p)),
    };
    let state = str_field(item, "status");
    let state = if matches!(state, "" | "open") { String::new() } else { format!("<span class=\"st\">{}</span>", esc(state)) };
    let due = match due_words(item, clock.zone, clock.now) {
        None => String::new(),
        Some(d) if d.starts_with("late") => format!("<span class=\"by late\">{}</span>", esc(&d)),
        Some(d) => format!("<span class=\"by\">{}</span>", esc(&d)),
    };
    let age = match when(item) { w if w.is_empty() => w, w => format!(", {w}") };
    let _ = write!(
        out, "<div class=\"node card\" data-id=\"{}\" data-rev=\"{rev}\" data-who=\"{}\"{extra}><h3>{}</h3><p class=\"sub\">{}{}{says} {}{}{project}</p>",
        esc(str_field(item, "id")), who(by).replace("<wbr>", ""), free_text(title), due, state, if item["shared"] == true { who(by) } else { asker(by) }, age
    );
    // Positional `{}`: id, who, title, due, state, by, age = 7. Inline names: rev, extra, says, project.
}

fn draw_card(card: &Value, answers: &[&str], owner: &str, window: bool, zone: &Zone, now: i64, out: &mut String) {
    let (id, status) = (str_field(card, "id"), str_field(card, "status"));
    let restricted = window && card.get("device_required") == Some(&Value::Bool(true));
    // A card of a shared room is answered by one of its choices, and by nothing else.
    let shared = card["shared"] == true;
    let answers = if restricted || shared && !answers.contains(&"verdict") { &[][..] } else if shared { &["verdict"][..] } else { answers };
    let open = status == "open";
    let replies = card.get("replies").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let by_him = |r: &&Value| matches!(str_field(r, "by"), OWNER) || str_field(r, "by") == owner;
    // His last comment stands as the reason when he dismisses the card after it: nobody says the same thing twice.
    let said = replies.iter().rev().find(by_him).map_or_else(String::new, |r| format!(" data-said=\"{}\"", esc(str_field(r, "text"))));
    push_card_head(out, card, str_field(card, "title"), "Asked by", str_field(card, "asker"), &said, CardClock { zone, now });
    if open {
        answers_quiet(card, out);
        push_story(out, str_field(card, "context"));
    } else if !str_field(card, "context").is_empty() {
        // He has answered it: what was asked opens on a press.
        let _ = write!(out, "<details class=\"quiet\"><summary>What was asked</summary><div class=\"ctx\">{}</div></details>", linked_text(str_field(card, "context")));
    }
    if restricted { out.push_str(ON_DEVICE); }
    for r in replies.iter().skip(replies.len().saturating_sub(2)) {
        let name = if by_him(&r) { "You".to_owned() } else { who(str_field(r, "by")) };
        let _ = write!(out, "<p class=\"reply\"><b>{name}</b>, {}: {}</p>", when(r), linked_text(str_field(r, "text")));
    }
    if card.get("revised_after_comment") == Some(&Value::Bool(true)) { out.push_str("<p class=\"sub\">Changed after your comment.</p>"); }
    if !open {
        let verdict = card.get("verdict").unwrap_or(&Value::Null);
        let _ = write!(out, "<p>{} answered: {}</p>", answerer(card).unwrap_or_else(|| "You".to_owned()), his_answer(verdict));
        if answers.contains(&"deliver") { out.push_str("<button type=\"button\" data-decide=\"deliver\">Send it again</button>"); }
        out.push_str("</div>");
        return;
    }
    // Without a session the options have no words: an empty box asks nothing.
    let mut options = card.get("options").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if options.iter().all(|o| str_field(o, "label").is_empty()) { options = &[]; }
    if options.is_empty() && answers.is_empty() && str_field(card, "context").is_empty() { push_sign_in(out, "to read it and answer"); }
    if !options.is_empty() {
        out.push_str("<ul class=\"opts\">");
        for o in options {
            let best = o.get("recommended").and_then(Value::as_bool) == Some(true);
            let words = format!("<b>{}</b>{}<small>{}</small>", free_text(str_field(o, "label")),
                if best { " <span class=\"pill ok\">Recommended</span>" } else { "" }, free_text(str_field(o, "consequence")));
            let class = if best { " class=\"best\"" } else { "" };
            let grant = draw_option_grant(o);
            let _ = if answers.contains(&"verdict") {
                write!(out, "<li{class}><button type=\"button\" data-decide=\"verdict\" data-choice=\"{}\">{words}</button>{grant}</li>", esc(str_field(o, "key")))
            } else {
                write!(out, "<li{class}><div>{words}</div>{grant}</li>")
            };
        }
        out.push_str("</ul>");
    }
    let (verdict, comment) = (answers.contains(&"verdict") && !shared, answers.contains(&"comment"));
    let mut words = String::new();
    if verdict || comment {
        let _ = write!(words, "<textarea data-draft aria-label=\"Your own words\" name=\"comment-{}\" rows=\"2\" autocomplete=\"off\"></textarea>", esc(id));
    }
    let sets: Vec<&Value> = options.iter().filter(|o| verdict && comment && o.get("authorize").is_some_and(Value::is_object)).collect();
    if !sets.is_empty() {
        words.push_str("<button type=\"button\" data-decide=\"comment\">Send my words</button>");
        if !said.is_empty() {
            words.push_str("<p class=\"sub\">Your words are sent and kept. One press more sets it:</p>");
            for o in sets { let _ = write!(words, "<button type=\"button\" data-decide=\"verdict\" data-choice=\"{}\">{}</button>", esc(str_field(o, "key")), free_text(str_field(o, "label"))); }
        }
    } else if verdict {
        let _ = write!(words, "<button type=\"button\" data-decide=\"verdict\" data-choice=\"{}\">Send as my answer</button>", fleetd_chat::owner_cards::OWN_WORDS);
    }
    if comment && !words.contains("data-decide=\"comment\"") { words.push_str("<button type=\"button\" class=\"soft\" data-decide=\"comment\">Comment, keep it open</button>"); }
    end_card(card, OwnerLedger::Decisions, answers, &words, &CardClock { zone, now }, out);
}

/// How every card that waits for him ends, whatever wrote it: it is over, or not now. The buttons hang on the card and never
/// on its kind, so a new kind drawn through here has both. Each names the ledger that holds the card: an id may stand in both.
/// Under them, the box for his own words (`words` is a decision card's). A question's stands open, because he nearly
/// always answers one in sentences; a thing to do is answered by doing it, and its box stays folded.
fn end_card(card: &Value, ledger: OwnerLedger, answers: &[&str], words: &str, clock: &CardClock<'_>, out: &mut String) {
    let dismiss = answers.contains(&"dismiss");
    let ask = ledger == OwnerLedger::Asks;
    let mut words = words.to_owned();
    if dismiss && ask && card.as_object().and_then(asker_of).is_some() {
        let _ = write!(words, "<textarea data-draft aria-label=\"Your own words\" name=\"answer-{}\" rows=\"2\" autocomplete=\"off\"></textarea><button type=\"button\" data-decide=\"dismiss\" value=\"send\" data-kind=\"{}\">{}</button>", esc(str_field(card, "id")), ledger.kind(), PAGE_BUTTON_SEND);
    }
    let back = if put_off(card) { format!("<p class=\"sub\">Back {}.</p>", owner_when(&field_str(card, "back_at"), clock.zone, clock.now)) } else { String::new() };
    if dismiss {
        // Done is the one thing to press on an errand; a question is answered by its options, and closed without an answer here.
        let (class, over) = match (ask, says_what(card)) { (true, true) => ("go", PAGE_BUTTON_DONE), (true, false) => ("soft", PAGE_BUTTON_DONE), _ => ("soft", "No answer needed") };
        // Put off already: where Not now stood, when it comes back.
        let later = if back.is_empty() { format!("<button type=\"button\" class=\"soft\" data-decide=\"later\" data-kind=\"{}\">{}</button>", ledger.kind(), PAGE_BUTTON_NOT_NOW) } else { back };
        let _ = write!(out, "<div class=\"over\"><button type=\"button\" class=\"{class}\" data-decide=\"dismiss\" data-kind=\"{}\">{over}</button>{later}</div>", ledger.kind());
    } else {
        if ask && answers.contains(&"window") { out.push_str(ON_DEVICE); }
        out.push_str(&back);
    }
    if !words.is_empty() {
        let _ = write!(out, "<details class=\"quiet words\"{}><summary>Answer in your own words</summary>{words}</details>", if ask { "" } else { " open" });
    }
    out.push_str("</div>");
}

fn answers_quiet(card: &Value, out: &mut String) {
    let (where_, takes, if_not) = (str_field(card, "where"), str_field(card, "takes"), str_field(card, "if_not"));
    let tried = str_field(card, "tried");
    if where_.is_empty() && takes.is_empty() && if_not.is_empty() && tried.is_empty() { return; }
    let _ = write!(out, "<dl class=\"say\"><dt>Where</dt><dd>{}</dd><dt>How long</dt><dd>{}</dd></dl>",
        linked_text(where_), linked_text(takes));
    if !if_not.is_empty() {
        out.push_str(&format!("<p class=\"sub quiet\">If you do nothing: {}.</p>", linked_text(if_not)));
    }
    if !tried.is_empty() {
        out.push_str(&format!("<p class=\"sub quiet\">Tried without you: {}.</p>", linked_text(tried)));
    }
}

/// Who asked for an errand.
fn errand_from(ask: &Value) -> &str {
    [str_field(ask, "seat"), str_field(ask, "tell"), str_field(ask, "source")].into_iter().find(|s| !s.is_empty()).unwrap_or("")
}

/// Who wrote an ask that does not say what to do.
fn vague_from(ask: &Value) -> &str { match str_field(ask, "seat") { "" => str_field(ask, "source"), seat => seat } }

/// The one word for it, as a link to the bar above the page, which holds the button (or says how).
const SIGN_IN_LINK: &str = r##"<a href="#sign-in">Sign in</a>"##;

fn push_sign_in(out: &mut String, what: &str) {
    let _ = write!(out, "<p class=\"sub\">{SIGN_IN_LINK} {what}.</p>");
}

/// Something only this person can do: what, where and how long first, then the story behind it.
fn draw_errand(ask: &Value, answers: &[&str], zone: &Zone, now: i64, out: &mut String) {
    let hidden = str_field(ask, "do").is_empty();
    let seat = str_field(ask, "seat");
    let from = errand_from(ask);
    push_card_head(out, ask, if hidden { "Something only you can do" } else { str_field(ask, "do") }, "Asked by", from, "", CardClock { zone, now });
    if hidden { push_sign_in(out, "to read what it is"); out.push_str("</div>"); return; }
    answers_quiet(ask, out);
    push_story(out, str_field(ask, "ask"));
    // His press tells the seat that asked; a row no seat wrote names another agent to tell.
    // A window's one line stands for the buttons alone.
    if !answers.contains(&"window") && (!answers.contains(&"dismiss") || (seat.is_empty() && is_quote(str_field(ask, "source")))) {
        let tell = match who(from) { name if name == "an agent" => "say so".to_owned(), name => format!("tell {name}") };
        let _ = write!(out, "<p class=\"sub\">When it is done, {tell} in <a href=\"/chat\">Chat</a>.</p>");
    }
    end_card(ask, OwnerLedger::Asks, answers, "", &CardClock { zone, now }, out);
}

/// What a question in `seat`'s own window is called, here and on Home.
fn pane_title(seat: &str) -> String { format!("{seat} waits for an answer in its terminal window") }

/// A question an agent's program asks in its own window: whose, what it asks, since when, and where the answer goes. It leaves
/// by itself once it is answered. `may`: this is a device of his, so the options of a plain menu are buttons.
fn draw_pane(q: &Value, may: bool, zone: &Zone, now: i64, out: &mut String) {
    let seat = str_field(q, "seat");
    let project = match str_field(q, "project") { "" => String::new(), p => format!(", for the project {}", free_text(p)) };
    let words = match q.get("words").and_then(Value::as_str) {
        None => format!("<p class=\"sub\">{SIGN_IN_LINK} to read what it asks.</p>"),
        Some("") => "<p class=\"sub\">Its words have scrolled off the window.</p>".to_owned(),
        Some(words) => format!("<div class=\"ctx\">{}</div>", free_text(words)),
    };
    let _ = write!(out, "<div class=\"node card\" data-pane=\"{}\"><h3>{}</h3><p class=\"sub\">Since {}{project}</p>{words}",
        esc(seat), free_text(&pane_title(seat)), esc(&owner_when(&field_str(q, "since"), zone, now)));
    let options: Vec<&Value> = q.get("options").and_then(Value::as_array).into_iter().flatten().filter(|o| !str_field(o, "label").is_empty()).collect();
    if may && !options.is_empty() {
        out.push_str(&crate::press::form(PANE_CHOOSE, &format!("pane-{seat}"), &json!({"seat": seat, "id": str_field(q, "id")})));
        out.push_str("<ul class=\"opts\">");
        for o in options {
            let (label, detail) = (str_field(o, "label"), str_field(o, "detail"));
            let detail = if detail.is_empty() { String::new() } else { format!("<small>{}</small>", free_text(detail)) };
            let _ = write!(out, "<li><button name=\"choice\" value=\"{}\" data-busy=\"Sending\u{2026}\">{}{detail}</button></li>", esc(label), free_text(label));
        }
        let _ = write!(out, "</ul>{}<p class=\"sub\">Or answer in the terminal window where {} runs.</p></div>", crate::press::END, who(seat));
    } else {
        let _ = write!(out, "<p>Answer in the terminal window where {} runs.</p></div>", who(seat));
    }
}

/// An ask that does not say what to do: its words, and a button that asks its agent, through the same request a person can
/// file by hand. Once asked, the row says so instead.
fn draw_vague(ask: &Value, requests: &[Value], answers: &[&str], clock: CardClock<'_>, out: &mut String) {
    let id = str_field(ask, "id");
    let from = vague_from(ask);
    let _ = write!(out, "<div class=\"node card\" data-id=\"{}\" data-who=\"{}\"><div class=\"ctx\">{}</div><p class=\"sub\">Written by {}, {}</p>",
        esc(id), who(from).replace("<wbr>", ""), match str_field(ask, "ask") { "" => format!("{SIGN_IN_LINK} to read it."), words => linked_text(words) }, asker(from), when(ask));
    let asked = requests.iter().find(|r| str_field(r, "status") == "open" && str_field(r, "context").contains(&format!("your ask {id}")));
    if let Some(r) = asked {
        let _ = write!(out, "<p class=\"sub\">You asked {} what to do, {}.</p>", who(str_field(r, "to")), when(r));
    } else if answers.contains(&"file") && who(from) == free_text(from) && from != "an agent" {
        let _ = write!(out, "<button type=\"button\" data-decide=\"ask\" data-to=\"{}\">Ask {} what to do</button>", esc(from), who(from));
    }
    end_card(ask, OwnerLedger::Asks, answers, "", &clock, out);
}

fn draw_option_grant(o: &Value) -> String {
    let Some(g) = o.get("authorize").and_then(Value::as_object) else {
        return String::new();
    };
    let kind = g.get("kind").and_then(Value::as_str).unwrap_or("settings");
    let action = g.get("action").and_then(Value::as_str).unwrap_or("");
    let key = g.get("key").and_then(Value::as_str).unwrap_or("");
    let val = match g.get("value") {
        None => String::new(),
        Some(Value::String(s)) => format!(" {s}"),
        Some(other) => format!(" {other}"),
    };
    let text = format!("authorize {kind} {action} {key}{val}");
    format!("<p class=\"sub\"><code>{}</code></p>", free_text(&text))
}

fn draw_request(req: &Value, answers: &[&str], zone: &Zone, now: i64, out: &mut String) {
    let live = str_field(req, "status") == "open";
    push_card_head(out, req, str_field(req, "title"), "You asked", str_field(req, "to"), "", CardClock { zone, now });
    push_story(out, str_field(req, "context"));
    if let Some(a) = req.get("answer").filter(|a| a.is_object()) {
        let _ = write!(out, "<p class=\"reply\"><b>{}</b>, {}: {}</p>", who(str_field(a, "by")), when(a), his_answer(a));
    }
    if live && answers.contains(&"revise") {
        let _ = write!(
            out,
            "<details><summary>Edit this request</summary><label class=\"sub\">What you need <input data-field=\"title\" name=\"title\" value=\"{}\" size=\"40\"></label><label class=\"sub\">Why, and what it is for<textarea data-field=\"context\" name=\"context\" rows=\"3\">{}</textarea></label><button type=\"button\" data-decide=\"revise\">Save the change</button></details>",
            esc(str_field(req, "title")), esc(str_field(req, "context"))  // an attribute value and a textarea's own text: no <wbr> inside either, it would be typed back into the field
        );
    }
    if live && answers.contains(&"withdraw") {
        let _ = write!(
            out,
            "<label class=\"sub\">Why you are withdrawing it<textarea data-draft name=\"why-{}\" rows=\"2\" autocomplete=\"off\" placeholder=\"Why (kept with the card)\"></textarea></label><button type=\"button\" data-decide=\"withdraw\">Withdraw it</button>",
            esc(str_field(req, "id"))
        );
    }
    out.push_str("</div>");
}

pub(crate) fn not_saved(why: &str) -> String {
    let mut chars = why.chars();
    let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
    format!("Not saved. {first}{}.", chars.as_str())
}

/// Real `OwnerDoorBackend` + `DomainWrite` wired into `fleetd-front` and `fleetd-console`.
pub struct ConsoleDoorBackend {
    decisions: Arc<DecisionStore>,
    chat: crate::chat::ChatPage,
}

impl ConsoleDoorBackend {
    pub fn new(decisions: Arc<DecisionStore>) -> Self {
        let chat = crate::chat::ChatPage::with_settings_root(
            decisions.chat_dir(),
            decisions.state_root(),
            decisions.global_dir(),
        );
        Self { decisions, chat }
    }

    /// The owner door's writes. It answers on the hub's own address, so it knows no device.
    fn handle_post(&self, path: &str, fields: &Map<String, Value>) -> Option<(u16, Value)> {
        self.chat.answer_post(path, fields, None).or_else(|| self.decisions.handle_post(path, fields))
    }
}

impl crate::chat::ChatPage {
    pub(crate) fn answer_post(&self, path: &str, fields: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        let sender = || from.cloned().unwrap_or_else(|| Sender::his(SentFrom::Hub));
        // Another person has here his messages, his own marks and what he may find; every other press is the owner's.
        if let Some(from) = from.filter(|from| !from.is_his()) { return Some(self.person_presses(path, fields, from, None).unwrap_or_else(|| err_json(403, crate::chat::NOT_YOURS))); }
        Some(match path {
            post::CHAT => self.post(fields, sender()),
            post::CHAT_OPEN => self.open(fields, sender()),
            post::CHAT_READ => self.mark_read(fields, from),
            post::CHAT_SIGNS => self.note_signs(fields, from),
            // These three handlers have always been console-only, not door fallbacks.
            post::CHAT_FIND if from.is_some() => self.find_words(fields, from),
            post::CHAT_QUIET => self.quiet(fields, Some(from?)),
            post::CHAT_TAKE_BACK => self.take_back(fields, from),
            post::CHAT_VOTE => self.vote(fields, Some(from?)),
            post::PROJECTS_RULE => self.set_rule(fields, Some(from?)),
            post::MELD_OPEN => self.open_meld(fields, from),
            post::REPLY => self.reply(fields, sender()),
            post::REACT => self.react(fields, from),
            post::DM => self.dm(fields, sender()),
            _ => return None,
        })
    }
}

impl OwnerDoorBackend for ConsoleDoorBackend {
    fn read_api(&self, path: &str, param: &str) -> Result<Value, (u16, String)> {
        match path {
            "/api/decisions" => Ok(self.decisions.web_queue()),
            "/api/owner/posture" => Ok(self.decisions.read_posture()),
            _ => match crate::owner_reads::read_api(&self.decisions, path, param) {
                Some(res) => res,
                None => Err((404, "no such page".into())),
            },
        }
    }

    fn write_api(&self, path: &str, payload: Value) -> BackendOutcome {
        let Some(fields) = payload.as_object() else {
            return BackendOutcome::Refused("the body is a JSON object".into());
        };
        let Some((status, body)) = self.handle_post(path, fields) else {
            return BackendOutcome::NotFound("no such page".into());
        };
        let err_msg = |b: &Value, fb: &str| b.get("error").and_then(Value::as_str).unwrap_or(fb).to_owned();
        match status {
            200 => BackendOutcome::Ok(body),
            409 => BackendOutcome::Conflict(body),
            400 => BackendOutcome::Refused(err_msg(&body, "refused")),
            _ => BackendOutcome::Unknown(err_msg(&body, "unknown")),
        }
    }
}

impl DomainWrite for ConsoleDoorBackend {
    fn write(&self, path: &str, payload: Value) -> Result<WriteOutcome, WriteError> {
        let Some(fields) = payload.as_object() else {
            return Err(WriteError::new(400, "the body is a JSON object", Some("invalid_shape")));
        };
        let Some((status, body)) = self.handle_post(path, fields) else {
            return Err(WriteError::new(404, "no such page", None));
        };
        Ok(WriteOutcome { status, body })
    }
}

fn intent_prefix_dec(v: &Value, work_default: &str) -> String {
    fleetd_infra::intent::prefix(v, work_default)
}
/// A field read however the record carries it: a string as itself, a NUMBER as its own digits (the task record's `due`
/// is one: 1797480000), and nothing when there is none. `str_field` gives "" for a number, which is how every row came
/// to read "no date" while 15211 of the 17582 open/active rows carry a numeric due.
pub(crate) fn field_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}
fn str_of<'a>(m: &'a Map<String, Value>, key: &str) -> &'a str { m.get(key).and_then(Value::as_str).unwrap_or("") }
fn trim_str(v: Option<&Value>) -> &str { v.and_then(Value::as_str).map(str::trim).unwrap_or("") }
fn ts_id_key(v: &Value) -> (String, String) { (str_field(v, "ts").to_owned(), str_field(v, "id").to_owned()) }

/// Python's `str(payload.get(key) or "").strip()`: a press's field.
fn field(payload: &Row, key: &str) -> String { sk(payload, key).trim().to_owned() }
fn err_json(status: u16, msg: impl Into<String>) -> (u16, Value) { (status, json!({"error": msg.into()})) }
fn err_code(status: u16, msg: impl Into<String>, code: &str) -> (u16, Value) { (status, json!({"error": msg.into(), "code": code})) }
fn same_ok(rid: &str, line: String) -> (u16, Value) { (200, json!({"ok": true, "id": rid, "said": line})) }
fn status_ok(rid: &str, row: &Row, problem: Option<String>) -> (u16, Value) {
    answered(json!({"ok": true, "id": rid, "status": row.get("status")}), problem)
}

fn req_id(payload: &Row) -> Result<String, (u16, Value)> {
    let rid = field(payload, "id");
    if rid.is_empty() { Err(err_json(400, "id is required")) } else { Ok(rid) }
}

fn card_refusal(why: Refused) -> (u16, Value) {
    err_json(if matches!(why, Refused::Unavailable(_)) { 503 } else { 400 }, why.text())
}

fn answered(mut out: Value, problem: Option<String>) -> (u16, Value) {
    if let Some(problem) = problem {
        out["warning"] = Value::String(problem);
    }
    (200, out)
}

fn parse_rev(raw: Option<&Value>) -> Result<Option<i64>, String> {
    let text = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Bool(_)) => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(other) => Some(other.to_string()),
    };
    text.filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|t| t.parse::<i64>().ok())
        .map(Some)
        .ok_or_else(|| format!("rev must be the card's revision number, not {}", pyrepr(raw)))
}


fn fp_hash(input: &str) -> String {
    let digest = sha256(&[input.as_bytes()]);
    hex_encode(&digest[..8])
}

fn voice_card_text(row: &Row, grant: Option<&Row>) -> String {
    let mut out = format!("Card {}: \"{}\"", sk(row, "id"), sk(row, "title"));
    let context = sk(row, "context");
    if !context.trim().is_empty() {
        out.push_str(&format!("\n{context}"));
    }
    let choices = options(row).iter().map(|o| format!("\"{}\" — {}", sk(o, "label"), sk(o, "consequence"))).collect::<Vec<_>>().join("; ");
    out.push_str(&format!("\nChoices: {choices}"));
    if let Some(auth) = grant.and_then(|g| g.get("authorize")).and_then(Value::as_object) {
        out.push_str(&format!("\nA plain yes sets: {}", fleetd_chat::owner_cards::grant_said(auth)));
    }
    out.push_str(&format!("\nIt is {}.", sk(row, "status")));
    out
}

/// The exact words the program speaks for the read of a card a plain yes may rule: the title and the one change a yes sets, at the revision he heard.
fn voice_card_prompt(row: &Row, grant: Option<&Row>, rev: i64) -> String {
    let head = format!("Card {}, revision {}: \"{}\"", sk(row, "id"), rev, sk(row, "title"));
    match grant.and_then(|g| g.get("authorize")).and_then(Value::as_object) {
        Some(auth) => format!("{head}. A plain yes sets {}. Say yes to rule it, or anything else to leave it.", fleetd_chat::owner_cards::grant_said(auth)),
        None => format!("{head}."),
    }
}

fn voice_card_yes(store: &DecisionStore) -> bool {
    ChatSettings::new(store.global_dir())
        .foreign("console.voice_card_yes")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// The stored card `id` and the option a plain yes on it picks ([`fleetd_chat::owner_cards::voice_grant`]), or why
/// no plain yes may rule it.
fn voice_card_grant(store: &DecisionStore, id: &str) -> Result<(Row, Row), String> {
    if !voice_card_yes(store) {
        return Err(fleetd_chat::owner_cards::VOICE_REFUSAL.to_owned());
    }
    let mut cards = store.cards();
    cards.book.read().map_err(|why| format!("decision ledger unavailable: {why}"))?;
    let Some(row) = cards.book.rows.get(id) else {
        return Err(format!("no such decision card: {id} (fleet decide list)"));
    };
    let Some(grant) = fleetd_chat::owner_cards::voice_grant(&row) else {
        return Err(fleetd_chat::owner_cards::VOICE_REFUSAL.to_owned());
    };
    Ok((row.clone(), grant))
}

impl crate::voice::front::VoiceCards for DecisionStore {
    fn read(&self, id: &str) -> Result<crate::voice::front::VoiceCard, String> {
        let mut cards = self.cards();
        cards.book.read().map_err(|why| format!("decision ledger unavailable: {why}"))?;
        let Some(row) = cards.book.rows.get(id) else {
            return Err(format!("no such decision card: {id} (fleet decide list)"));
        };
        let grant = if voice_card_yes(self) { fleetd_chat::owner_cards::voice_grant(&row) } else { None };
        let rev = fleetd_chat::owner_cards::card_rev(&row).unwrap_or(1);
        Ok(crate::voice::front::VoiceCard {
            rev,
            text: voice_card_text(&row, grant.as_ref()),
            prompt: voice_card_prompt(&row, grant.as_ref(), rev),
            yes: grant.map(|g| sk(&g, "key")),
        })
    }

    /// His plain yes on the card read at `rev`: the same ruling a press makes, through [`Self::verdict_route`] as
    /// `by voice, call <call>` — the revision he heard and the card's own kinds are checked again inside the lock.
    fn rule(&self, id: &str, rev: i64, call: &str) -> Result<String, String> {
        let choice = sk(&voice_card_grant(self, id)?.1, "key");
        let call = call.trim();
        let door = if call.is_empty() { fleetd_chat::owner_cards::VOICE_DOOR.to_owned() } else { format!("{}, call {}", fleetd_chat::owner_cards::VOICE_DOOR, call) };
        let payload = json!({"id": id, "choice": choice, "rev": rev}).as_object().cloned().unwrap_or_default();
        let (status, answer) = self.verdict_route(&payload, By::Owner(&door), None);
        if status == 200 {
            Ok("Set. The card keeps it; Settings can take it back.".to_owned())
        } else {
            Err(answer.get("error").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| "I could not set that.".to_owned()))
        }
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    #[test]
    fn what_is_due_soonest_stands_on_top() {
        let mk = |id: &str, due: Value| json!({"id": id, "title": format!("the {id} ask"), "asker": "lead", "status": "open", "due": due, "ts": "2026-12-16T00:00:00Z"});
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        // Late (two days ago), due today, due tomorrow, and one with no date at all.
        let rows = vec![
            mk("task/late", json!(now - 2 * 86_400)),
            mk("task/today", json!(now + 3 * 3600)),
            mk("task/tomorrow", json!(now + 86_400)),
            mk("task/nodue", Value::Null),
        ];
        let Value::Object(facts) = json!({"decisions": {"entries": rows}, "asks": []}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        let at = |id: &str| html.find(id).unwrap_or_else(|| panic!("{id} is not on the page: {html}"));
        let order = [at("task/late"), at("task/today"), at("task/tomorrow"), at("task/nodue")];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "late, then due soonest, then no date: {order:?} — {html}");
        // A row that is late reads "late", and stands above a row that is not.
        assert!(html.contains("late, was "), "a late row says it was late: {html}");
    }

    /// Every row of the page says how long ago it was written; none prints the raw UTC instant.
    #[test]
    fn each_row_on_the_page_says_how_long_ago_it_was_written() {
        let ts = UtcTimestamp::from_unix_parts(UtcTimestamp::now().unwrap().unix_parts().0 - 3 * 86_400 - 60, 0).unwrap().format_utc_seconds();
        let row = json!({"id": "a", "title": "t", "asker": "lead", "to": "lead", "source": "lead", "status": "open", "ts": ts});
        let Value::Object(facts) = json!({"decisions": {"entries": [row], "requests": [row], "closed": [row]}, "asks": [row]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert_eq!(html.matches("3 days ago").count(), 4, "{html}");
        assert!(!html.contains(&ts), "{html}");
    }
}

#[cfg(test)]
mod asks_due_tests {
    use super::*;
    use std::io::Write;

    /// A fresh estate whose owner-asks ledger carries these rows, read the way the front reads it.
    fn estate(asks: &[Value]) -> DecisionStore {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-onyou-ask-due-{}-{nanos}", std::process::id()));
        let global = root.join("_global");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(root.join("chat")).unwrap();
        let mut f = fs::File::create(global.join(ASKS_LEDGER)).unwrap();
        for row in asks { writeln!(f, "{row}").unwrap(); }
        DecisionStore::new(global, root.join("chat"), root)
    }

    /// An open ask written as `fleet asks add` writes it: the words, what to do, where and how long, and the `due`.
    fn ask(id: &str, due: Value) -> Value {
        json!({"id": id, "ts": "2026-12-22T00:00:00Z", "ask": "the drive stalls where it is plugged in",
            "source": "lab-helper", "status": "open", "do": "move the cable to P60", "where": "the kitchen",
            "takes": "about 10 minutes", "due": due})
    }

    // danger: login: a line filed from another person's computer is drawn as markup on the owner's page.
    #[test]
    fn words_that_look_like_markup_are_drawn_as_text() {
        let mut wish = ask("ask/wish", Value::Null);
        wish["ask"] = json!("<script>alert(1)</script> <a href=\"x\">press</a> [me](javascript:alert(1))");
        let html = draw_on_you(&estate(&[wish]).read_on_you(&ConsoleSettings::default()));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;") && html.contains("[me](javascript:alert(1))"), "{html}");
        assert!(!html.contains("<script>alert") && !html.contains("<a href=\"x\">"), "{html}");
    }

    /// Seven made days of the two ledgers: how many asked him each day, by kind and by asker.
    #[test]
    fn the_cards_of_each_day_are_counted_once() {
        let settings = ConsoleSettings { clock_zone: "UTC".into(), ..Default::default() };
        // Noon of the day `ago` days back.
        let at = |ago: i64| UtcTimestamp::from_unix_parts((now_s().div_euclid(86_400) - ago) * 86_400 + 43_200, 0).unwrap().format_utc_seconds();
        let card = |id: &str, ago: i64, asker: &str, more: Value| {
            let mut card = json!({"id": id, "ts": at(ago), "kind": "decision", "title": "t", "asker": asker, "status": "open",
                "options": [{"key": "1"}, {"key": "2"}]});
            card.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            card
        };
        let asked = |id: &str, source: &str, done: &str| {
            let mut row = ask(id, Value::Null);
            (row["ts"], row["source"], row["done_ref"]) = (json!(at(0)), json!(source), json!(done));
            row
        };
        let mut vague = asked("ask/vague", "lab", "");
        vague["do"] = json!("");
        let store = estate(&[asked("ask/errand", "lab", ""), asked("ask/mine", OWNER, ""), asked("ask/back", "lab", "withdrawn, not needed"), vague]);
        let mut cards: Vec<Value> = (0..8).map(|ago| card(&format!("day{ago}"), ago, "builder", json!({}))).collect();
        cards.extend([card("twice", 0, "builder", json!({"do": "press"})), card("twice", 0, "builder", json!({"do": "press", "status": "delivered"})),
            card("know", 0, "lab", json!({"options": [{"key": "1"}]})), card("gone", 0, "lab", json!({"status": WITHDRAWN})),
            card("his", 0, "web", json!({"filed_by": OWNER, "to": "lab"}))]);
        fs::write(store.cards_path(), cards.iter().map(|c| format!("{c}\n")).collect::<String>()).unwrap();
        let mut data = store.read_on_you(&settings);
        let days = data.facts["cards_a_day"].as_array().expect("both ledgers read").clone();
        let counts: Vec<[u64; 4]> = days.iter().map(|d| ["all", "hands", "yes", "know"].map(|k| d[k].as_u64().unwrap())).collect();
        assert_eq!(counts, [vec![[4, 2, 1, 1]], vec![[1, 0, 1, 0]; 6]].concat(), "{days:?}");
        assert_eq!(days[0]["most"], json!([{"who": "builder", "n": 2}, {"who": "lab", "n": 2}]));
        // A reader without a session gets the numbers and the names.
        crate::signed::hide(&mut data);
        let html = draw_tab(&data, "answered");
        assert!(html.contains("data-cards-today=\"4\" data-cards-week=\"1.4\"") && html.contains("builder 2, lab 2"), "{html}");
        assert!(!draw_tab(&data, "now").contains("data-cards-today"), "nothing on the first tab");
    }

    /// The ask's `due` reaches the page. `fleet asks add --due` stores it on the row as a NUMBER — a whole second for a
    /// stamp, a float for `Nd`/`Nh`/`Nm` — and the /on-you projection built a fixed row (id, ts, ask, source, needs,
    /// status, done_ref, the SAYS_WHAT fields, project) that DROPPED it, so the by-when read "no date" and the due sort
    /// keyed on nothing. RED before the cure: no ask on the page carried a date, and none stood by its due.
    #[test]
    fn an_ask_carries_its_due_onto_the_page() {
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let late = now - 2 * 86_400;
        let later = now + 86_400;
        let soon = (now + 3 * 3600) as f64;
        let store = estate(&[ask("ask/later", json!(later)), ask("ask/late", json!(late)), ask("ask/soon", json!(soon))]);
        let data = store.read_on_you(&ConsoleSettings::default());
        let rows = data.facts.get("asks").and_then(Value::as_array).expect("the ask ledger read");
        assert_eq!(rows.len(), 3, "the asks read: {}", rows.len());
        // The projection carries the due as the ledger wrote it, whole seconds and fractions alike.
        for (row, due) in [("ask/late", late), ("ask/later", later), ("ask/soon", soon as i64)] {
            let got = rows.iter().find(|r| str_field(r, "id") == row).unwrap_or_else(|| panic!("{row} is not on the page"));
            assert_eq!(got.get("due").and_then(Value::as_f64), Some(due as f64), "{row} carries its due: {got}");
        }
        let html = draw_on_you(&data);
        // The card says its own by-when, in the owner's clock, and a past due says it was late.
        let card = |id: &str| {
            let at = html.find(&format!("data-id=\"{id}\"")).unwrap_or_else(|| panic!("{id} is not on the page: {html}"));
            let end = html[at..].find("<div class=\"node card\"").unwrap_or(html.len() - at);
            &html[at..at + end]
        };
        assert!(card("ask/late").contains("late, was "), "the late ask says it was late: {}", card("ask/late"));
        let soon_card = card("ask/soon");
        assert!(soon_card.contains("am") || soon_card.contains("pm"), "a due reads as an hour: {soon_card}");
        assert!(!card("ask/later").contains("late, was "), "a future due is not late: {}", card("ask/later"));
        // What is due soonest stands first, so the sort reads the carried due too.
        let at = |id: &str| html.find(&format!("data-id=\"{id}\"")).unwrap();
        assert!(at("ask/late") < at("ask/soon") && at("ask/soon") < at("ask/later"),
            "late, then due soonest, then later: {:?} {:?} {:?}", at("ask/late"), at("ask/soon"), at("ask/later"));
    }

    /// The cards the waiting note counts are the page's: an open question and a clear ask, each with who asked; not a
    /// vague ask, nor one put off.
    #[test]
    fn the_waiting_cards_are_the_ones_the_now_tab_shows() {
        let mut vague = ask("ask/vague", Value::Null);
        vague["do"] = json!("");
        let mut later = ask("ask/later", Value::Null);
        later["put_off"] = json!({"until": UtcTimestamp::now().unwrap().as_unix_f64() as i64 + 86_400});
        let store = estate(&[ask("ask/now", Value::Null), vague, later]);
        fs::write(store.cards_path(), format!("{}\n", json!({"id": "c1", "title": "t", "asker": "demo-lead", "status": "open", "ts": "2026-12-22T00:00:00Z"}))).unwrap();
        fs::write(store.global_dir.join("registry.json"), json!({"projects": {"demo": {}}}).to_string()).unwrap();
        assert_eq!(store.waiting_cards(&ConsoleSettings::default()).unwrap(), [(Some("demo".to_owned()), Some("demo-lead".to_owned())), (None, Some("lab-helper".to_owned()))]);
        let html = draw_on_you(&store.read_on_you(&ConsoleSettings::default()));
        assert!(html.contains("2 things need you: 1 question to answer and 1 thing to do."), "{html}");
    }

    // danger: reached-people: an agent stands at a question in its window and he is never told, or he is told nothing waits.
    #[test]
    fn a_question_in_an_agents_window_stands_on_the_page_until_it_is_answered() {
        use fleetd_seats::healthtick::{PaneQuestion, PaneQuestions};
        let read = Arc::new(Mutex::new(Ok(PaneQuestions::default())));
        let bound = Arc::clone(&read);
        let store = estate(&[ask("ask/now", Value::Null)]).with_pane_questions(Arc::new(move || bound.lock().unwrap().clone()));
        fs::write(store.global_dir.join("registry.json"), json!({"projects": {"demo": {}}}).to_string()).unwrap();
        let page = |read: &DecisionStore| draw_tab(&read.read_on_you(&ConsoleSettings::default()), "now");
        let quiet = page(&store);
        assert!(quiet.contains("One thing needs you: something only you can do.") && !quiet.contains("window"), "nothing waits there, so nothing is said of it: {quiet}");

        let asks = PaneQuestion { seat: "demo-lead".into(), choices: Vec::new(), words: "Which <color>? 1:1".into(), since: UtcTimestamp::now().unwrap().as_unix_f64() };
        *read.lock().unwrap() = Ok(PaneQuestions { waiting: vec![asks], unread: vec!["demo-two".into()] });
        let html = page(&store);
        let at = |s: &str| html.find(s).unwrap_or_else(|| panic!("{s}: {html}"));
        assert!(html.contains("2 things need you: 1 question to answer and 1 thing to do."), "{html}");
        assert!(at("demo-lead waits for an answer in its terminal window") < at("move the cable"), "{html}");
        for said in ["Since today ", ", for the project demo<", "Which &lt;color&gt;? 1:1", "Answer in the terminal window where demo-lead runs.", "Fleet could not look into demo-two's window just now, so a question there would not show here. It looks again by itself."] { at(said); }
        assert_eq!(store.waiting_cards(&ConsoleSettings::default()).unwrap()[0], (Some("demo".to_owned()), Some("demo-lead".to_owned())));
        let tile = store.read_on_you_tile(&ConsoleSettings::default(), None);
        assert_eq!((&tile["panes"], &tile["first"]["title"]), (&json!(1), &json!("demo-lead waits for an answer in its terminal window")));
        let mut unsigned = store.read_on_you(&ConsoleSettings::default());
        crate::signed::hide(&mut unsigned);
        let unsigned = draw_tab(&unsigned, "now");
        assert!(unsigned.contains("demo-lead waits") && !unsigned.contains("color"), "{unsigned}");

        *read.lock().unwrap() = Ok(PaneQuestions { waiting: Vec::new(), unread: ["demo-two", "demo-three", "demo-four"].map(String::from).to_vec() });
        let several = page(&store);
        assert!(several.contains("Fleet could not look into the windows of demo-two, demo-three and demo-four just now, so a question in them would not show here."), "{several}");

        *read.lock().unwrap() = Ok(PaneQuestions::default());
        assert_eq!(page(&store), quiet, "answered, it leaves at the next read");
        *read.lock().unwrap() = Err("no look".into());
        fs::write(store.asks_path(), "").unwrap();
        let blind = page(&store);
        assert!(!blind.contains("Nothing needs you") && blind.contains("What agents ask in their own windows could not be read."), "{blind}");
        assert_eq!(store.read_on_you_tile(&ConsoleSettings::default(), None)["panes_unread"], json!(true));
        assert!(store.waiting_cards(&ConsoleSettings::default()).is_err());
    }

    #[test]
    fn an_unread_shared_room_sweep_is_not_an_empty_page() {
        let facts_with = |unread: bool| {
            let mut facts = json!({"decisions": {"entries": [], "requests": [], "closed": []}, "asks": []});
            if unread {
                facts["room_questions_unread"] = json!(true);
                facts["room_questions_unread_why"] = json!("a shared room did not answer");
            }
            facts
        };
        let Value::Object(facts) = facts_with(true) else { unreachable!() };
        let blind = draw_tab(&PageData::ready(Vec::new(), facts), "now");
        assert!(blind.contains("Unanswered messages in rooms could not be read. Something may be waiting for you."), "{blind}");
        assert!(!blind.contains("Nothing needs you right now"), "{blind}");
        assert!(blind.contains("unanswered messages in rooms: a shared room did not answer"), "{blind}");
        let Value::Object(facts) = facts_with(false) else { unreachable!() };
        let clean = draw_tab(&PageData::ready(Vec::new(), facts), "now");
        assert!(clean.contains("Nothing needs you right now."), "{clean}");
    }

    #[test]
    fn non_finite_and_out_of_range_due_strings_never_panic_or_read_as_epoch() {
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let zone = owner_zone(&ConsoleSettings::default());
        for bad in ["NaN", "nan", "inf", "infinity", "-inf", "1e999", "1e20", "-1e20"] {
            assert_eq!(stamp_epoch(bad), None, "{bad} is not a Unix epoch");
            let item = ask("ask/bad", json!(bad));
            assert_eq!(by_when(&item, &zone, now), bad, "{bad} must stay as it stands");
        }
    }
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    /// 120 characters of path in an ask at 1024 px: a long token in free text must offer breaks after "/" and "_" and
    /// before ".", inside long tokens only, and copied text must read back with no extra character. Plain words are
    /// untouched.
    #[test]
    fn a_long_path_in_an_ask_breaks_at_its_separators_and_copies_back_whole() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs_checked";
        assert!(long.chars().count() > 64, "the fixture is long: {}", long.chars().count());
        let ask = format!("please read {long} and tell me");
        let row = json!({"id": "a", "title": "t", "ask": ask, "asker": "lead", "to": "lead", "source": "lead", "status": "open", "needs": long, "ts": "2026-12-16 00:00:00 UTC"});
        let Value::Object(facts) = json!({"decisions": {"entries": [], "requests": [], "closed": []}, "asks": [row]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        // the path is broken, not left to the browser's break-word
        assert!(html.contains("srv/<wbr>node-a"), "a break after /: {html}");
        assert!(html.contains("_<wbr>checked") || html.contains("<wbr>_checked"), "a break at _: {html}");
        assert!(html.contains("<wbr>."), "a break before .: {html}");
        // plain words never get a break inside them
        assert!(html.contains("please read "), "{html}");
        assert!(!html.contains("pl<wbr>"), "{html}");
        // copied text holds no extra character: strip tags and entities, the words are all there
        let text = html.replace("<wbr>", "").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&");
        assert!(text.contains(&ask), "the ask reads back whole");
        assert!(text.contains(long), "the path reads back whole");
    }

    /// A card's context, a closed row's because, a card's option consequence and the ask's source are prose too, and
    /// each is a place a long path arrives (a seat's worktree, a lane name). Each one offers a break at its separators.
    #[test]
    fn every_free_text_field_on_the_page_breaks_a_long_path() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs";
        let open = json!({"id": "d1", "title": "t", "asker": "seat-x", "status": "open", "ts": "2026-12-16 00:00:00 UTC",
            "context": format!("the build wrote {long}"), "options": [{"key": "k1", "label": "keep it", "consequence": format!("keeps {long}")}]});
        let closed = json!({"id": "d2", "title": "t2", "status": "done", "ts": "2026-12-16 00:00:00 UTC", "because": format!("it read {long}")});
        let ask = json!({"id": "a1", "ask": "read it", "source": format!("seat-x {long}"), "status": "open", "needs": "n", "ts": "2026-12-16 00:00:00 UTC"});
        let Value::Object(facts) = json!({"decisions": {"entries": [open], "requests": [], "closed": [closed]}, "asks": [ask]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        // one break per field: context, consequence, because, source
        assert_eq!(html.matches("srv/<wbr>node-a").count(), 4, "{html}");
    }

    #[test]
    fn ask_links_keep_paired_delimiters_and_stop_at_unicode_spaces() {
        let html = linked_text("(https://example.org/wiki/Fleet_(software)). See http://[::1]\u{a0}next");
        assert!(html.contains("href=\"https://example.org/wiki/Fleet_(software)\""), "{html}");
        assert!(html.contains("</a>). See "), "{html}");
        assert!(html.contains("href=\"http://[::1]\""), "{html}");
        assert!(html.ends_with("</a>\u{a0}next"), "{html}");
    }

    /// A web address inside an ask's words is a link, not plain text: the href is the escaped address (its `&`
    /// stays `&amp;`, and no `<wbr>` is ever inside an attribute), the visible words keep `free_text`'s breaks,
    /// and sentence punctuation stays outside the link.
    #[test]
    fn a_web_address_in_an_ask_is_a_link_that_reads_back_whole() {
        let ask = "the dashboard is at https://status.example.com/u/alpha?tab=jobs&view=wide. tell me if it is down";
        let row = json!({"id": "a1", "ask": ask, "source": "lead", "status": "open", "needs": "n", "ts": "2026-12-16 00:00:00 UTC"});
        let Value::Object(facts) = json!({"decisions": {"entries": [], "requests": [], "closed": []}, "asks": [row]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("<a href=\"https://status.example.com/u/alpha?tab=jobs&amp;view=wide\" target=\"_blank\" rel=\"noreferrer\">"), "{html}");
        assert!(html.contains("</a>. tell me if it is down"), "the sentence's period stays outside the link: {html}");
        // Without a session the words are gone before the page draws, and their address with them.
        let Value::Object(unsigned) = json!({"decisions": {"entries": [], "requests": [], "closed": []}, "asks": [{"id": "a1", "ask": ask, "source": "lead", "status": "open"}]}) else { unreachable!() };
        let mut unsigned = PageData::ready(Vec::new(), unsigned);
        crate::signed::hide(&mut unsigned);
        let hidden = draw_on_you(&unsigned);
        assert!(!hidden.contains("status.example.com"), "{hidden}");
        // No break hint inside the attribute, and the words still read back whole once every tag is lifted.
        assert!(!html.contains("href=\"https://status.example.com/u/<wbr>"), "{html}");
        let mut text = String::new();
        let mut in_tag = false;
        for ch in html.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => text.push(ch),
                _ => {}
            }
        }
        let text = text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&");
        assert!(text.contains(ask), "the ask reads back whole: {text}");
        // A bare scheme and a non-http token are words, not links.
        assert_eq!(linked_text("see https:// and httpsx://y and www.example.com"), "see https:// and httpsx://y and www.example.com");
        // An address at the end of the text links with no trailing punctuation to trim.
        assert!(linked_text("open https://x.io/a_b-c").contains("<a href=\"https://x.io/a_b-c\""), "{}", linked_text("open https://x.io/a_b-c"));
    }
}

#[cfg(test)]
mod owner_asks_tests {
    use super::*;
    use std::io::Write;

    /// A made-up owner name, so a name typed into the code again shows red: the section must read the owner's name from
    /// the store's own field, never hardcode it.
    const OWNER_NAME: &str = "quinn";
    /// The label these tests set of their own, so a label literal typed into the code again shows red: the code reads
    /// `console.owner_ask_label` from the settings, never a hardcoded label.
    const TEST_LABEL: &str = "test-ask";

    // danger: lost-data: a card he answered with "do it" must stay in sight with its state until what he asked for is in his hands.
    #[test]
    fn an_answered_card_stays_on_the_first_tab_until_its_ask_is_done() {
        let st = store();
        // Each card is pressed and delivered through the door; its ledger row is then dated back.
        let press = |name: &str, minutes: i64| {
            let id = pressed(&st, &format!("the card {name}?"), "demo-lead");
            let at = dated_back(&st, &id, minutes);
            (id, at)
        };
        let ask = |(card, at): &(String, String), state: &str, task: &str| json!({"id": format!("a-{card}"), "card": card, "at": at, "gist": "his own words", "state": state, "task": task});
        let (aged, ninth, done, fresh) = (press("of two days", 49 * 60), press("that is ninth", 300), press("that is done", 240), press("just sent", 0));
        press("nobody asked on", 230);
        for i in 0..5 { press(&format!("of filler {i}"), 200 + i); }
        let gone = ("0badcafe".to_owned(), aged.1.clone());
        write_asks(&st, &[ask(&aged, "work", "task/9"), ask(&ninth, "nobody", ""), ask(&done, "works", ""), ask(&fresh, "nobody", ""), ask(&gone, "built", ""), ask(&(String::new(), aged.1.clone()), "nobody", "")]);
        let st = st.with_tasks(Arc::new(|| Ok(vec![json!({"id": "task/9", "state": "open"})])) as TaskRows);
        let mut data = st.read_on_you(&ConsoleSettings::default());
        let sent: Vec<&str> = list(&data.facts["decisions"], "sent").iter().map(|c| str_field(c, "id")).collect();
        assert!(sent.len() == 8 && !sent.contains(&aged.0.as_str()) && !sent.contains(&ninth.0.as_str()), "the trimmed list holds neither: {sent:?}");
        let now = draw_tab(&data, "now");
        assert!(now.contains("the card of two days?") && now.contains("in work, <a href=\"/work?task=task%2F9#form\">"), "past 48 h it stands, with its state and its task: {now}");
        assert!(now.contains("the card that is ninth?"), "with eight newer ones it stands: {now}");
        assert!(!now.contains("the card that is done?") && !now.contains("the card nobody asked on?"), "{now}");
        assert_eq!(now.matches("the card just sent?").count(), 1, "just sent, it stands in its own line alone: {now}");
        assert_eq!(now.matches("his own words").count(), 1, "the ask of a card no ledger holds stands by its gist, and one that names no card does not: {now}");
        assert!(draw_tab(&data, "answered").contains("the card that is done?"), "the Answered tab keeps the older lines");
        // A visitor reads the titles and the states: none of his words, no task link.
        crate::signed::hide(&mut data);
        let now = draw_tab(&data, "now");
        assert!(now.contains("the card of two days?") && now.contains(&format!("<li>{}", crate::signed::SIGN_IN)), "{now}");
        assert!(!now.contains("his own words") && !now.contains("task%2F9"), "{now}");
    }

    #[test]
    fn a_delivered_card_does_not_come_back_as_not_delivered() {
        let st = store();
        let chat = fleetd_chat::store::ChatStore::new(st.chat_dir(), st.state_root()).with_settings_root(st.global_dir());
        let room = fleetd_chat::store::dm_room;
        let press = |asker: &str| pressed(&st, &format!("the card of {asker}?"), asker);
        let empty_lane = |asker: &str| fs::write(chat.room_path(&room(asker)), "").unwrap();

        press("renamed-since");
        chat.write_dm_redirect(&room("renamed-since"), &room("its-new-name")).unwrap();

        // Six days old, its DM rolled out of the lane since, and noted on today.
        let old = press("noted-later");
        dated_back(&st, &old, 6 * 24 * 60);
        empty_lane("noted-later");
        let (code, said) = st.handle_post("/api/decisions/comment", json!({"id": old, "text": "done since"}).as_object().unwrap()).unwrap();
        assert_eq!(code, 200, "{said}");

        // The machine started again: the lane came back under the name the seat has now, and the note of its rename did not.
        press("renamed-and-restarted");
        fs::rename(chat.room_path(&room("renamed-and-restarted")), chat.room_path(&room("its-name-of-now"))).unwrap();

        // The chat itself cut its row out of a lane that grew too long.
        press("rolled-out");
        let mut small = chat.clone();
        small.room_size_cap_bytes = 20_000;
        for n in 0..40 { fleetd_chat::post::post(&chat, &room("rolled-out"), "seat-b", &format!("{n} {}", "w".repeat(1000)), &Default::default()).unwrap(); }
        fleetd_chat::rotate_flush::log_flush(&chat, None, None).unwrap();
        assert!(fleetd_chat::rotate::after_post(&small, &room("rolled-out")));
        let lane = fs::read_to_string(chat.room_path(&room("rolled-out"))).unwrap();
        assert!(!lane.contains("the card of rolled-out?"), "the note is out of the lane");

        press("never-got-it");
        empty_lane("never-got-it");

        let data = st.read_on_you(&ConsoleSettings::default());
        let now = draw_tab(&data, "now");
        let section = now.split_once("Answered, but not delivered yet").and_then(|(_, rest)| rest.split_once("</details>")).map_or("", |(inside, _)| inside);
        let stands: Vec<&str> = ["renamed-since", "noted-later", "renamed-and-restarted", "rolled-out", "never-got-it"].into_iter().filter(|a| section.contains(&format!("the card of {a}?"))).collect();
        assert_eq!(stands, ["never-got-it"], "only what did not arrive stands: {section}");
        let mut sent: Vec<&str> = list(&data.facts["decisions"], "sent").iter().map(|c| str_field(c, "title")).collect();
        sent.sort_unstable();
        assert_eq!(sent, ["the card of renamed-and-restarted?", "the card of renamed-since?", "the card of rolled-out?"], "a note does not make an old answer new");
    }

    // danger: secret: his asks and what is missing on them are read by whoever opens the page without signing in.
    #[test]
    fn a_reader_without_a_session_gets_the_counts_of_his_asks_and_none_of_their_words() {
        let st = store();
        write_asks(&st, &[json!({"id": "a1", "at": "2026-12-23T10:00:00Z", "gist": "paint the shed green", "state": "nobody", "task": "",
            "evidence": "sha 0abc seen on the shed", "missing": "brushes"})]);
        let st = st.with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
        let mut data = st.read_on_you(&ConsoleSettings::default());
        let signed_in = draw_tab(&data, "asked");
        assert!(signed_in.contains("paint the shed green") && signed_in.contains("missing: brushes"), "{signed_in}");
        crate::signed::hide(&mut data);
        // The count stands on the tab that lists them; the first tab holds only what he can act on.
        let (asked, now) = (draw_tab(&data, "asked"), draw_tab(&data, "now"));
        assert!(asked.contains("1 nobody has it") && !now.contains("nobody has it"), "{asked} {now}");
        assert!(!format!("{asked}{now}").contains("shed") && !format!("{asked}{now}").contains("brushes"), "{asked} {now}");
        assert!(!data.facts["his_asks"].to_string().contains("brushes"), "{:?}", data.facts["his_asks"]);
    }

    #[test]
    fn a_wish_to_a_lead_stands_until_it_is_answered_and_a_visitor_reads_only_that_there_is_one() {
        let st = store().with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
        let chat = fleetd_chat::store::ChatStore::new(st.chat_dir(), st.state_root()).with_settings_root(st.global_dir());
        let global = st.global_dir();
        fs::write(global.join("settings.json"), r#"{"chat.owner_names":["owner"]}"#).unwrap();
        fs::write(global.join("registry.json"), r#"{"version":1,"projects":{"shop":{"path":"/srv/shop"}}}"#).unwrap();
        fs::write(global.join("registry-authored.json"), json!({"projects": {"shop": {"path": "/srv/shop", "team": {"v": 1, "members": [{"seat": "shop-lead", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        let row = |id: &str, from: &str, min: i64, text: &str| {
            let ts = UtcTimestamp::from_unix_parts(now_s() - min * 60, 0).unwrap().format_utc_seconds();
            format!("{}\n", json!({"id": id, "ts": ts, "from": from, "origin": if from == "owner" { "web" } else { "seat" }, "text": text}))
        };
        let lane = chat.room_path(&fleetd_chat::store::dm_room("shop-lead"));
        fs::create_dir_all(lane.parent().unwrap()).unwrap();
        let asked = [row("w1", "owner", 9, "Show our opening hours on the front page"), row("w2", "owner", 8, "yes, thanks")].concat();
        fs::write(&lane, &asked).unwrap();
        let settings = ConsoleSettings::default();
        let mut data = st.read_on_you(&settings);
        let page = draw_tab(&data, "asked");
        assert!(page.contains("1 open, 0 late.") && page.contains("Show our opening hours") && page.contains("data-l>sent<") && !page.contains("yes, thanks"), "nothing says that it reached the lead: {page}");
        assert_eq!(st.read_asked(&settings, None)["open"], json!(1));
        crate::signed::hide(&mut data);
        let page = draw_tab(&data, "asked");
        assert!(page.contains("1 open, 0 late.") && !page.contains("opening hours"), "{page}");

        // Rows of others do not push it off the page, and it waits for an answer only once it reached the lead, whose own window
        // is where most answers stand.
        let others = (0..30).map(|n| row(&format!("o{n}"), "other-lead", 7, "ok")).collect::<String>();
        fs::write(&lane, asked.clone() + &others).unwrap();
        fleetd_chat::delivery::record_deliveries(&chat, &fleetd_chat::store::dm_room("shop-lead"), "shop-lead", None, &["w1".into()], "wait");
        let window = global.join("home/projects/shop/s1.jsonl");
        for dir in [window.parent().unwrap(), &st.state_root().join("seats")] { fs::create_dir_all(dir).unwrap(); }
        fs::write(st.state_root().join("seats/shop-lead.json"), json!({"seat": "shop-lead", "session": "s1", "config_home": global.join("home")}).to_string()).unwrap();
        let turn = |off: i64, text: &str| {
            let at = UtcTimestamp::from_unix_parts(now_s() + off, 0).unwrap().format_utc_seconds();
            format!("{}\n", json!({"type": "assistant", "timestamp": at, "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": text}]}}))
        };
        fs::write(&window, turn(-60, "The logo is done.")).unwrap();
        let page = draw_tab(&st.read_on_you(&settings), "asked");
        assert!(page.contains("1 open, 0 late.") && page.contains("Show our opening hours") && page.contains("no answer yet") && !page.contains("The logo"), "{page}");
        fs::write(&window, turn(-60, "The logo is done.") + &turn(60, "The hours stand on the front page.") + &turn(90, "Next: cakes.")).unwrap();
        let mut data = st.read_on_you(&settings);
        let page = draw_tab(&data, "asked");
        assert!(page.contains("Nothing you asked for is open.") && page.contains("The hours stand on the front page.") && !page.contains("cakes"), "{page}");
        crate::signed::hide(&mut data);
        assert!(!format!("{}{:?}", draw_tab(&data, "asked"), data.facts["wishes"]).contains("The hours"), "{:?}", data.facts["wishes"]);
        fs::remove_file(&window).unwrap();

        // An answer in their lane ends the waiting too; the wish stays to be read in the fold.
        fs::write(&lane, asked + &row("a1", "shop-lead", 5, "They are on the front page now.")).unwrap();
        let page = draw_tab(&st.read_on_you(&settings), "asked");
        let (open, folded) = page.split_once("Answered in the conversation").expect("the fold of answered wishes");
        assert!(open.contains("Nothing you asked for is open.") && !open.contains("opening hours") && folded.contains("Show our opening hours"), "{page}");

        // Where a reader of his record files his asks, that file is the whole list.
        fs::write(&lane, row("w1", "owner", 9, "Show our opening hours on the front page")).unwrap();
        write_asks(&st, &[json!({"id": "a1", "at": "2026-12-23T10:00:00Z", "gist": "opening hours wanted", "state": "nobody", "task": ""})]);
        assert_eq!(st.read_on_you(&settings).facts["his_asks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn an_open_task_says_where_an_ask_stands_whatever_the_file_wrote() {
        let st = store();
        let ask = |id: &str, task: &str| json!({"id": id, "at": "2026-12-23T10:00:00Z", "gist": "mend the gate", "state": "works", "task": task});
        write_asks(&st, &[ask("a1", "task/1"), ask("a2", "task/2"), ask("a3", "task/3")]);
        let tasks = vec![
            json!({"id": "task/1", "state": "open"}),
            json!({"id": "task/2", "state": "open", "labels": ["waits:owner"]}),
        ];
        let st = st.with_tasks(Arc::new(move || Ok(tasks.clone())) as TaskRows);
        let data = st.read_on_you(&ConsoleSettings::default());
        let states: Vec<&str> = data.facts["his_asks"].as_array().unwrap().iter().map(|r| str_field(r, "state")).collect();
        assert_eq!(states, ["work", "waits", "works"]);
    }

    fn write_asks(st: &DecisionStore, rows: &[Value]) {
        let path = st.global_dir().join(crate::his_asks::FILE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    }

    #[test]
    fn a_row_that_says_same_is_the_ask_it_names_and_is_drawn_only_once() {
        let st = store().with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
        let ask = |id: &str, gist: &str, same: &str| json!({"id": id, "at": "2026-12-30T10:00:00Z", "records": [id], "gist": gist, "state": "works", "task": "", "same": same});
        write_asks(&st, &[
            ask("aaaa1111aaaa", "the ledger stands clean", ""),
            ask("bbbb2222bbbb", "aaaa1111aaaa: the ledger stands clean", "aaaa1111aaaa"),
            ask("cccc3333cccc", "a different ask of his", ""),
        ]);
        let rows = st.his_asks(&ConsoleSettings::default(), &[], &[]).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| str_field(r, "id")).collect();
        assert_eq!(ids, ["aaaa1111aaaa", "cccc3333cccc"], "the page drew one ask twice or hid a twin of another ask: {rows:?}");
    }

    #[test]
    fn his_asks_honours_owner_words_withdraw_and_restore_across_warm_caches() {
        let st = store().with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
        let old = (fleetd_infra::time::now_epoch() as i64 - 7200).to_string();
        let (full_id, pfx_id) = ("1111aaaa-0000-4000-8000-000000000001", "2222bbbb-0000-4000-8000-000000000002");
        write_asks(&st, &[
            json!({"id": "a1", "at": old, "records": [full_id], "gist": "scratch fake ask", "state": "nobody", "task": "task/101"}),
            json!({"id": "a2", "at": old, "records": ["2222bbbb"], "gist": "census prefix ask", "state": "nobody", "task": "task/102"}),
            json!({"id": "a3", "at": old, "records": ["3333cccc-0000", full_id], "gist": "multi record real ask", "state": "nobody", "task": "task/103"}),
            json!({"id": "a4", "at": old, "records": ["4444dddd-0000"], "gist": "genuine owner ask", "state": "nobody", "task": "task/104"}),
        ]);
        // Advance the test clock past the 2s racy-clean window so `asks_cache` genuinely warms on the first read.
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let settings = ConsoleSettings::default();
        let asks_path = st.global_dir().join(crate::his_asks::FILE);
        let sidecar = fleetd_infra::ownerwords::withdrawn_path(&st.owner_record_path());
        let ids_of = |d: &PageData| -> Vec<String> {
            d.facts["his_asks"].as_array().unwrap().iter().map(|r| str_field(r, "id").to_owned()).collect()
        };

        // 1. Cold -> warm read: all 4 asks visible, `asks_cache` warm, `home_asked` warm (30s TTL).
        let d0 = st.read_on_you(&settings);
        assert_eq!(ids_of(&d0), ["a1", "a2", "a3", "a4"]);
        assert_eq!(st.read_asked(&settings, None)["late"], json!(4));
        assert!(st.asks_cache.lock().unwrap().peek(&asks_path).is_some(), "asks_cache must be warm before withdraw");
        assert!(draw_tab(&d0, "asked").contains("scratch fake ask") && draw_tab(&d0, "asked").contains("data-asks-late=\"4\""));

        // 2. Withdraw full_id + pfx_id without touching his-asks.jsonl: a1 & a2 vanish, a3 (partially backed) & a4 survive.
        let wd = format!("{}\n{}\n", json!({"act": "withdraw", "id": full_id}), json!({"act": "withdraw", "id": pfx_id}));
        fs::write(&sidecar, &wd).unwrap();
        let d1 = st.read_on_you(&settings);
        assert_eq!(ids_of(&d1), ["a3", "a4"]);
        let html1 = draw_tab(&d1, "asked");
        assert!(!html1.contains("scratch fake ask") && !html1.contains("census prefix ask"), "{html1}");
        assert!(html1.contains("multi record real ask") && html1.contains("genuine owner ask") && html1.contains("data-asks-late=\"2\""), "{html1}");
        assert_eq!(st.read_asked(&settings, None)["late"], json!(2), "warm home_asked tile must refresh on withdraw");

        // 3. Append restore for both: a1 & a2 reappear across warm asks_cache, warm home_asked, and incremental WITHDRAWN_CACHE.
        use std::io::Write as _;
        let mut f = OpenOptions::new().append(true).open(&sidecar).unwrap();
        writeln!(f, "{}\n{}", json!({"act": "restore", "id": full_id}), json!({"act": "restore", "id": pfx_id})).unwrap();
        drop(f);
        let d2 = st.read_on_you(&settings);
        assert_eq!(ids_of(&d2), ["a1", "a2", "a3", "a4"]);
        assert!(draw_tab(&d2, "asked").contains("scratch fake ask") && draw_tab(&d2, "asked").contains("data-asks-late=\"4\""));
        assert_eq!(st.read_asked(&settings, None)["late"], json!(4), "warm home_asked tile must refresh on restore");

        // 4. Corrupt sidecar fails closed (never serves withdrawn rows as his asks).
        fs::write(&sidecar, "{torn\n").unwrap();
        let d3 = st.read_on_you(&settings);
        assert!(d3.facts["his_asks"].is_null() && d3.facts["his_asks_why"].is_string(), "{:?}", d3.facts);
    }

    // danger: reached-people: an answered card asks the owner again
    /// Home's count of the cards is read while somebody holds them for On You or a press, and an answer written down is in it.
    #[test]
    fn home_reads_the_cards_and_their_answers_while_the_page_of_them_is_held() {
        let store = store();
        let card = store.cards().file_decision("Ship it?", "c", fleetd_chat::owner_cards::default_options(), "demo-lead", Vec::new(), None, &Map::new()).unwrap();
        let count = |store: &DecisionStore| {
            let (reader, (tx, rx)) = (store.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || tx.send(reader.read_on_you_tile(&ConsoleSettings::default(), None)["decisions"].clone()));
            crate::testwait::until("Home's count while the cards are held", || rx.try_recv().ok())
        };
        let held = store.cards();
        assert_eq!(count(&store), json!(1));
        drop(held);
        let pressed = json!({"id": sk(&card, "id"), "choice": "approve"});
        assert_eq!(store.handle_post("/api/decisions/verdict", pressed.as_object().unwrap()).unwrap().0, 200);
        let held = store.cards();
        assert_eq!(count(&store), json!(0), "answered, it is not on Home again");
        drop(held);

        // Nor on any other read of Home's (stood for by its own fold of the cards, held), also with a record of his asks
        // that is missing or broken: each tile gives its last read.
        let record = store.global_dir().join(crate::his_asks::FILE);
        for broken in [false, true] {
            if broken {
                fs::create_dir_all(record.parent().unwrap()).unwrap();
                fs::write(&record, "not a row\n").unwrap();
            }
            let fresh = DecisionStore::new(store.global_dir().to_path_buf(), store.chat_dir.clone(), store.state_root.clone())
                .with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
            let both = |store: &DecisionStore, wait: Option<u64>| {
                let by = || wait.map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
                [store.read_on_you_tile(&ConsoleSettings::default(), by()), store.read_asked(&ConsoleSettings::default(), by())]
            };
            let read = both(&fresh, None);
            assert_eq!((&read[0]["decisions"], &read[1]["open"]), (&json!(0), &json!(0)), "{read:?}");
            let held = fresh.open_cards.lock().unwrap();
            let (reader, (tx, rx)) = (fresh.clone(), std::sync::mpsc::channel());
            let began = std::time::Instant::now();
            std::thread::spawn(move || tx.send(both(&reader, Some(120))));
            assert_eq!(crate::testwait::until("Home's tiles while their read is held", || rx.try_recv().ok()), read);
            eprintln!("record broken: {broken}, both tiles drawn in {} ms with their read held", began.elapsed().as_millis());
            drop(held);
        }
    }

    #[test]
    fn an_answer_somebody_else_gave_never_stands_under_the_owners_name() {
        let st = store().with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
        let settings = ConsoleSettings::default();
        let options = || vec![json!({"key": "1", "label": "Red", "consequence": "it is painted red"}), json!({"key": "2", "label": "Blue", "consequence": "it is painted blue"})];
        let files = |title: &str| sk(&st.cards().file_decision(title, "It stands in the hall.", options(), "demo-lead", Vec::new(), None, &Map::new()).unwrap(), "id");
        // An answer from another computer as the release before this one writes it, and two as they name the person.
        let old = files("Which colour has the shelf?");
        st.cards().answer_from_afar(&old, "Red", 1, "rooms.example", "e1").unwrap();
        let by_person = |title: &str, name: &str| {
            let id = files(title);
            let mut cards = st.cards();
            cards.book.read().unwrap();
            let mut row = cards.book.rows[&id].clone();
            row.insert("verdict".into(), json!({"choice": "1", "label": "Red", "consequence": "it is painted red", "comment": "", "by": "acct-7", "door": null, "press": "e2", "ts": crate::owner_writes::now_iso(), "rev": 1,
                "person": {"id": "acct-7", "name": name, "role": "member", "by": "linked"}, "project": "lantern", "home": "rooms.example"}));
            row.insert("status".into(), json!("decided"));
            cards.book.append(&row).unwrap();
            id
        };
        let (mia, twin) = (by_person("Which colour has the lamp?", "Mia Berg"), by_person("Which colour has the door?", OWNER));
        let names = [(&old, "rooms.example", "rooms.example"), (&mia, "Mia Berg", "Mia Berg (member of lantern, rooms.example)"), (&twin, "owner of rooms.example", "owner of rooms.example (member of lantern)")];

        let by = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (_, lately) = st.pictured(&settings, 0.0, by).unwrap();
        // A card for a project is that project's in the picture, whoever filed it; one for none is its asker's.
        fs::write(st.global_dir().join("registry.json"), json!({"projects": {"lantern": {}}}).to_string()).unwrap();
        let row = st.cards().file_decision("Which colour has the hall?", "It is dark.", options(), "demo-lead", Vec::new(), None, json!({"for": "lantern"}).as_object().unwrap()).unwrap();
        let (needs, asked) = st.pictured(&settings, 0.0, std::time::Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        for (what, rows) in [("needs", &needs), ("asked", &asked)] {
            assert_eq!(rows.iter().find(|r| r["id"] == row["id"] || r["title"] == "Which colour has the hall?").unwrap()["project"], "lantern", "{what}: {rows:?}");
            assert!(rows.iter().filter(|r| r["title"] != "Which colour has the hall?").all(|r| r["project"] != "lantern"), "{what}: {rows:?}");
        }
        let mut seats: Vec<&str> = lately.iter().filter(|r| r["kind"] == "answered").map(|r| str_field(r, "seat")).collect();
        seats.sort_unstable();
        assert_eq!(seats, ["Mia Berg", "owner of rooms.example", "rooms.example"]);
        for (id, name, _) in names {
            let (code, said) = st.handle_post("/api/decisions/verdict", json!({"id": id, "choice": "2"}).as_object().unwrap()).unwrap();
            assert!(code >= 400 && said["error"] == format!("{name} answered it already: Red. That answer stands."), "{code} {said}");
        }
        let page = st.read_on_you(&settings);
        let opened = |page: &PageData, id: &str| draw_on_you_with(page, &settings, &Map::from_iter([("card".to_owned(), json!(id))]));
        for (id, _, name) in names {
            let html = opened(&page, id);
            assert!(html.contains(&format!("<p>{name} answered: Red</p>")) && !html.contains("You answered: "), "{html}");
        }
        let mut visitor = st.read_on_you(&settings);
        crate::signed::hide(&mut visitor);
        let html = opened(&visitor, &mia);
        assert!(html.contains("Somebody else answered: ") && !html.contains("Mia") && !html.contains("You answered: "), "{html}");

        // Once the asker has it, both pages of what was answered lately say who.
        for (id, ..) in names {
            let (code, said) = st.handle_post("/api/decisions/deliver", json!({"id": id}).as_object().unwrap()).unwrap();
            assert_eq!(code, 200, "{said}");
        }
        let page = st.read_on_you(&settings);
        let (now, answered) = (draw_tab(&page, "now"), draw_tab(&page, "answered"));
        assert!(!now.contains("Sent to <b>") && now.contains("<b>Mia Berg (member of lantern, rooms.example)</b> answered <b>"), "{now}");
        for (id, _, name) in names {
            assert!(answered.contains(&format!("answered by {name}, ")), "{answered}");
            // The card's own page too, where it said only when.
            let html = opened(&page, id);
            assert!(html.contains("This card is closed.") && html.contains(&format!("answered by {name}, ")) && html.contains(": Red<"), "{html}");
            assert!(!html.contains(&format!("<b>{name}</b> answered")), "{html}");
        }
        let mut visitor = st.read_on_you(&settings);
        crate::signed::hide(&mut visitor);
        let html = opened(&visitor, &mia);
        assert!(html.contains("answered by Somebody else, ") && !html.contains("Mia") && !html.contains("member of"), "{html}");

        // His own answer is said as it always was.
        pressed(&st, "Ship it?", "demo-lead");
        assert!(draw_tab(&st.read_on_you(&settings), "now").contains("Sent to <b>"));
    }

    /// A card says the project it was filed for, whoever asks; one without it says where its asker works, as before.
    #[test]
    fn a_card_for_a_project_is_marked_with_it() {
        let st = store().with_tasks(Arc::new(|| Ok(Vec::new())) as TaskRows);
        fs::write(st.global_dir().join("registry.json"), json!({"projects": {"demo": {}, "lantern": {}}}).to_string()).unwrap();
        let file = |title: &str, answers: Value| st.cards().file_decision(title, "c", fleetd_chat::owner_cards::default_options(), "demo-lead", Vec::new(), None, answers.as_object().unwrap()).unwrap();
        file("Which colour has the shelf?", json!({"for": "lantern"}));
        let html = draw_tab(&st.read_on_you(&ConsoleSettings::default()), "now");
        assert!(html.contains("<span class=\"pill\">for lantern</span>") && !html.contains("for the project"), "{html}");
        assert_eq!(st.waiting_cards(&ConsoleSettings::default()).unwrap()[0].0.as_deref(), Some("lantern"));
        file("Which side has the lamp?", json!({}));
        let html = draw_tab(&st.read_on_you(&ConsoleSettings::default()), "now");
        assert_eq!((html.matches("for the project demo").count(), html.matches("class=\"pill\">for ").count()), (1, 1), "{html}");
    }

    /// A fresh estate: `<root>/_global` as the fleet global dir, `<root>/chat`.
    fn store() -> DecisionStore {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-onyou-owner-asks-{}-{nanos}", std::process::id()));
        fs::create_dir_all(root.join("_global")).unwrap();
        fs::create_dir_all(root.join("chat")).unwrap();
        DecisionStore::new(root.join("_global"), root.join("chat"), root)
    }

    /// A card of `asker`'s, pressed yes and delivered through the door.
    fn pressed(st: &DecisionStore, title: &str, asker: &str) -> String {
        let card = st.cards().file_decision(title, "c", fleetd_chat::owner_cards::default_options(), asker, Vec::new(), None, &Map::new()).unwrap();
        let id = sk(&card, "id");
        let (code, said) = st.handle_post("/api/decisions/verdict", json!({"id": id, "choice": "approve"}).as_object().unwrap()).unwrap();
        assert_eq!((code, &said["status"]), (200, &json!("delivered")), "{said}");
        id
    }

    /// The card's ledger row, answered and delivered `minutes` ago.
    fn dated_back(st: &DecisionStore, id: &str, minutes: i64) -> String {
        let at = UtcTimestamp::from_unix_parts(now_s() - minutes * 60, 0).unwrap().format_utc_seconds();
        let mut cards = st.cards();
        cards.book.read().unwrap();
        let mut row = cards.book.rows[id].clone();
        for key in ["delivered_ts", "last_updated"] { row.insert(key.into(), json!(at)); }
        row.get_mut("verdict").unwrap()["ts"] = json!(at);
        cards.book.append(&row).unwrap();
        at
    }

    fn write_words(global: &Path, rows: &[Value]) {
        let path = global.join(".state").join("owner-words.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        for row in rows {
            writeln!(f, "{row}").unwrap();
        }
    }

    /// A task row in the real shape: `title`, `state`, `owner`, `due`, `labels`, and a `next` that may quote the owner's
    /// own words (the passage the section looks for in the owner's record). The record's rows carry message ids and a
    /// `text`, never a task id, so the words are found by the quoted passage, not by id.
    fn owner_task_with_next(id: &str, due: &str, label: &str, next: &str) -> Value {
        json!({"id": id, "kind": "task", "state": "open", "owner": "seat-x", "title": format!("the {id} ask"),
            "labels": [label], "due": due, "next": next})
    }

    /// A record row in the REAL shape: a chat message the owner typed (the `owner_words` timer appends these), carrying
    /// a message `id`, a `text`, and an `at` — never a task id, never a title.
    fn record_row(id: &str, text: &str, at: &str) -> Value {
        json!({"id": id, "session": "sess-1", "seat": "fleet-main-qwen-2", "speaker": "owner", "text": text, "at": at})
    }

    /// danger: reached-people: a new fleet's On You said what waits for him could not be read; a record that is lost or
    /// does not read must still say so.
    #[test]
    fn a_record_never_written_is_empty_and_one_missed_or_unreadable_alarms() {
        let tmp = std::env::temp_dir().join(format!("fleet-words-never-{}", std::process::id()));
        let record = tmp.join(".state").join("owner-words.jsonl");
        fs::create_dir_all(tmp.join("fleetd-front/seats/anna")).unwrap();
        let asks = |next: &str| HashMap::from([("task/1".to_owned(), owner_task_with_next("task/1", "", "", next))]);
        assert!(read_owner_words(&record, &asks("press the button")).is_ok(), "nothing was ever written");
        assert!(read_owner_words(&record, &asks(r#"he said "close the old branches tonight""#)).is_err(), "a row quotes him: the record is lost");
        fs::create_dir_all(&record).unwrap();
        assert!(read_owner_words(&record, &asks("press the button")).is_err(), "there and not readable");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The settings carry the shared owner-ask label constant from fleetd-infra.
    #[test]
    fn the_owner_ask_label_is_a_setting_not_a_literal() {
        let default = ConsoleSettings::default();
        assert_eq!(default.owner_ask_label, fleetd_infra::owner_wait::OWNER_ASK_LABEL, "the shared default label");
    }

    #[test]
    fn a_row_with_a_numeric_due_draws_a_time_not_no_date() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        // A due a day ahead, as a NUMBER: the task record's own form (1797480000, not "1797480000").
        let ahead = json!({"id": "task/23991", "due": now + 86_400});
        let when = by_when(&ahead, &zone, now);
        assert_ne!(when, "no date", "a numeric due reads a time, not \"no date\": {when}");
        assert!(when.contains("am") || when.contains("pm"), "the time reads as a friendly hour: {when}");
        // A due yesterday, as a number: late, and it says so.
        let late = json!({"id": "task/23992", "due": now - 2 * 86_400});
        let when = by_when(&late, &zone, now);
        assert!(when.starts_with("late, was "), "a past due says it was late: {when}");
        // Stood down to a day still to come it waits; once that day is over it is late again.
        let down = |until: i64| by_when(&json!({"id": "task/24029", "due": now - 2 * 86_400, "standdown": {"until": until as f64, "reason": "his week"}}), &zone, now);
        assert!(down(now + 7 * 86_400).starts_with("waits until ") && down(now - 60).starts_with("late, was "), "{} / {}", down(now + 7 * 86_400), down(now - 60));
        // An RFC 3339 stamp still reads, unchanged.
        let stamp = json!({"id": "task/23993", "due": "2026-12-20T00:00:00Z"});
        assert_ne!(by_when(&stamp, &zone, now), "no date", "an RFC 3339 due still reads a time");
        // A row with no due at all is the only one that says "no date".
        assert_eq!(by_when(&json!({"id": "task/23994"}), &zone, now), "no date");
    }

    #[test]
    fn a_card_shows_its_four_answers_and_an_old_one_still_stands() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let mut out = String::new();
        draw_errand(&json!({"id": "ask/1", "do": "Plug in the new backup disk", "where": "the kitchen", "takes": "5 minutes",
                            "if_not": "the copy fails again tonight"}), &["dismiss"], &zone, now, &mut out);
        assert!(out.contains("Plug in the new backup disk") && out.contains("Where") && out.contains("How long")
            && out.contains("If you do nothing: the copy fails again tonight."), "{out}");
        let mut old = String::new();
        draw_errand(&json!({"id": "ask/2", "do": "Say yes or no", "where": "Chat", "takes": "1 minute"}), &["dismiss"], &zone, now, &mut old);
        assert!(old.contains("Say yes or no") && !old.contains("If you do nothing"), "an old card stands without the fourth: {old}");
    }

    #[test]
    fn a_card_of_every_door_shows_the_four_and_an_old_one_still_stands() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let four = json!({"do": "Plug in the new backup disk", "where": "the kitchen", "takes": "5 minutes", "if_not": "the copy fails again tonight", "tried": "signed in to the machine and ran the test ourselves"});
        // A decision card (`fleet decide file`): the title is the sentence, the rest is drawn under it.
        let mut card = json!({"id": "dec/1", "status": "open", "title": "Plug in the new backup disk", "context": "The disk is dead.",
                              "options": [{"label": "Yes", "consequence": "the copy runs tonight"}], "do": four["do"], "where": four["where"],
                              "takes": four["takes"], "if_not": four["if_not"]});
        let mut out = String::new();
        draw_card(&card, &["verdict"], "quinn", false, &zone, now, &mut out);
        assert!(out.contains("Plug in the new backup disk") && out.contains("Where") && out.contains("the kitchen")
            && out.contains("How long") && out.contains("If you do nothing: the copy fails again tonight."), "{out}");
        card.as_object_mut().unwrap().insert("tried".into(), json!("signed in to the machine and ran the test ourselves"));
        let mut with_tried = String::new();
        draw_card(&card, &["verdict"], "quinn", false, &zone, now, &mut with_tried);
        assert!(with_tried.contains("Tried without you: signed in to the machine and ran the test ourselves."), "{with_tried}");
        // A card filed before the four: it stands, under its own title, with no fourth line.
        for key in ["do", "where", "takes", "if_not", "tried"] { card.as_object_mut().unwrap().remove(key); }
        let mut old = String::new();
        draw_card(&card, &["verdict"], "quinn", false, &zone, now, &mut old);
        assert!(old.contains("Plug in the new backup disk") && !old.contains("If you do nothing"), "an old card stands without the fourth: {old}");
        // A task row on On you: its four come through `read_owner_asks` and stand on the card.
        let rows = vec![json!({"id": "task/21850", "kind": "task", "state": "open", "owner": "lead-seat", "title": "revoke two vendor API keys",
                               "labels": ["waits:owner"], "created": 1_790_000_000_i64, "due": 1_795_000_000_i64,
                               "next": "Revoke the two keys at the vendor.", "do": four["do"], "where": four["where"],
                               "takes": four["takes"], "if_not": four["if_not"], "tried": "signed in to the machine and ran the test ourselves"})];
        let st = store().with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "{why:?}");
        for key in ["do", "where", "takes", "if_not", "tried"] {
            assert_eq!(asks.as_array().unwrap()[0][key], four[key], "the row's {key} reaches the page");
        }
        let Value::Object(facts) = json!({"owner_asks": asks, "owner_name": OWNER_NAME}) else { unreachable!() };
        let data = PageData::ready(Vec::new(), facts);
        let view = View { facts: &data.facts, answers: &[], zone, now, featured: None };
        let mut row_card = String::new();
        for row in view.rows("owner_asks") { view.task(row, &mut row_card); }
        assert!(row_card.contains("If you do nothing: the copy fails again tonight.") && row_card.contains("How long"), "{row_card}");
    }

    /// His words are the headline, and the time beside them is his own clock ("Dec 15, 5:39pm"), never the raw instant.
    #[test]
    fn his_words_are_the_headline_with_the_time_beside_them() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let stamp = "2026-12-16T01:39:41.134Z";
        let now = UtcTimestamp::parse_rfc3339("2026-12-18T12:00:00Z").unwrap().as_unix_f64() as i64;
        let rendered = owner_when(stamp, &zone, now);
        assert_eq!(rendered, "Dec 15, 5:39pm", "the words' stamp reads in the owner's clock: {rendered}");
        // The instant's own marks are gone: no zone designator, no fraction, no year, no 24-hour hour.
        assert!(!rendered.contains('Z') && !rendered.contains(".134") && !rendered.contains("2026") && !rendered.contains("01:39"),
            "no raw instant beside his words: {rendered}");
        // A stamp today reads "today", not a weekday: the owner does not do UTC math.
        let today = UtcTimestamp::parse_rfc3339("2026-12-18T20:00:00Z").unwrap().as_unix_f64() as i64;
        assert_eq!(owner_when("2026-12-18T20:00:00Z", &zone, today), "today 12:00pm");
    }

    /// An RFC 3339 stamp `days` from a given instant, at the same hour.
    fn stamp_offset(now: i64, days: i64) -> String {
        let at = now + days * 86_400;
        UtcTimestamp::from_unix_parts(at, 0).unwrap().format_utc_seconds()
    }

    /// A bare weekday reads as "this week's Tuesday", so a date outside the owner's own week carries its month and
    /// day: "Jan 8, 2:00pm" three weeks out, "Dec 10, 2:00pm" eight days back. Days 2 to 6 ahead keep the weekday.
    #[test]
    fn a_day_outside_the_week_carries_its_month_and_day() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let now = UtcTimestamp::parse_rfc3339("2026-12-18T22:00:00Z").unwrap().as_unix_f64() as i64;
        let render = |days: i64| owner_when(&stamp_offset(now, days), &zone, now);
        // Inside the owner's own week: the day's own word, or the weekday.
        assert_eq!(render(-1), "yesterday 2:00pm");
        assert_eq!(render(0), "today 2:00pm");
        assert_eq!(render(1), "tomorrow 2:00pm");
        assert_eq!(render(2), "Sun 2:00pm", "two days out still reads as a weekday");
        assert_eq!(render(6), "Thu 2:00pm", "six days out still reads as a weekday");
        // Outside it: the month and day beside the hour, so "Tue" cannot be taken for next Tuesday.
        assert_eq!(render(7), "Dec 25, 2:00pm", "a week out carries its date");
        assert_eq!(render(21), "Jan 8, 2:00pm", "three weeks out carries its date, across the year");
        assert_eq!(render(-2), "Dec 16, 2:00pm", "two days back carries its date");
        assert_eq!(render(-8), "Dec 10, 2:00pm", "a week back carries its date");
    }

    /// The section reads the records, never a list typed by hand: the task ids come from the rows carrying the
    /// owner-ask label, the owner's words are the passage the row's own `next` quotes of him, found in the owner's
    /// record (`quote_check.record_file`) by containment — his proven words, shown with the record's own `at` — and each
    /// ask carries its own title, state, owner, by-when and link. A row without the label is not one of the owner's asks.
    #[test]
    fn the_section_reads_the_owner_asks_from_the_records() {
        let st = store();
        let global = st.global_dir().to_path_buf();
        // The record is the owner's own words as chat messages (message ids, a text, an at — never a task id).
        write_words(&global, &[record_row("msg-1", "ship it, quinn", "2026-12-16T00:00:00Z")]);
        // The task's `next` quotes the passage; the record row's text contains it, so it is his proven words.
        let rows = vec![
            {
                let mut held = owner_task_with_next("task/7", "2026-12-20T00:00:00Z", TEST_LABEL, r#"he said "ship it, quinn" and meant it"#);
                held["ev"] = json!("close_proposal");
                held["by"] = json!("seat-x");
                held["close_proposal"] = json!({"by": "seat-x", "project": "proj", "at": 1.0, "reason": "cured", "hold_until": 4e9});
                held
            },
            json!({"id": "task/8", "kind": "task", "state": "open", "labels": []}),
            json!({"id": "proj/9", "status": "in_progress", "owner": "seat-y", "title": "a routed ask", "labels": [TEST_LABEL]}),
        ];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "the records read: {why:?}");
        let asks = asks.as_array().unwrap();
        assert_eq!(asks.len(), 2, "only the labelled rows are owner asks: {asks:?}");
        let ask = |id: &str| asks.iter().find(|a| str_field(a, "id") == id).unwrap();
        assert_eq!(str_field(ask("proj/9"), "state"), "in_progress", "a routed row's state is its status");
        let a = ask("task/7");
        assert_eq!(str_field(a, "id"), "task/7");
        let words = a.get("words").and_then(Value::as_object).unwrap();
        assert_eq!(words.get("text").and_then(Value::as_str).unwrap_or(""), "ship it, quinn", "the owner's words are the passage quoted in the row's own next");
        assert_eq!(words.get("found").and_then(Value::as_bool), Some(true), "the passage is found in the record: his proven words");
        assert_eq!(words.get("at").and_then(Value::as_str).unwrap_or(""), "2026-12-16T00:00:00Z", "the record's own at");
        assert_eq!(str_field(a, "title"), "[probe] the task/7 ask", "the title is the task's own with its stage in front, never empty");
        assert_eq!(str_field(a, "state"), "open", "state from the task row");
        assert_eq!(str_field(a, "owner"), "seat-x", "owner from the task row");
        assert_eq!(str_field(a, "due"), "2026-12-20T00:00:00Z", "by-when from the task row");
        assert_eq!(str_field(a, "link"), "/work?task=task%2F7#form", "the link to the task");
    }

    /// A record row withdrawn as not his read here as his proven words: this reader never asked the withdrawal sidecar.
    /// A restore gives the words back, and a sidecar that does not read leaves whose they are UNKNOWN.
    #[test]
    fn a_withdrawn_row_is_not_his_proven_words() {
        let st = store();
        let global = st.global_dir().to_path_buf();
        write_words(&global, &[record_row("msg-1", "ship it, quinn", "2026-12-16T00:00:00Z")]);
        let rows = vec![owner_task_with_next("task/7", "2026-12-20T00:00:00Z", TEST_LABEL, r#"he said "ship it, quinn""#)];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let found = || st.read_owner_asks(&settings).0[0]["words"]["found"].clone();
        let sidecar = global.join(".state/owner-words.withdrawn.jsonl");
        let (gone, back) = (json!({"act": "withdraw", "id": "msg-1"}), json!({"act": "restore", "id": "msg-1"}));
        assert_eq!(found(), json!(true));
        fs::write(&sidecar, format!("{gone}\n")).unwrap();
        assert_eq!(found(), json!(false), "a withdrawn row proves nothing");
        fs::write(&sidecar, format!("{gone}\n{back}\n")).unwrap();
        assert_eq!(found(), json!(true), "the newest act decides");
        fs::write(&sidecar, "{torn\n").unwrap();
        assert_ne!(found(), json!(true), "a sidecar that does not read proves nothing");
        // Nor does a row that says itself that he typed nothing.
        fs::remove_file(&sidecar).unwrap();
        let mut spoken = record_row("msg-22", "ship it, quinn", "2026-12-26T00:00:00Z");
        (spoken["speaker_by"], spoken["device"]) = (json!("console"), json!("phone"));
        write_words(&global, &[spoken]);
        assert_eq!(found(), json!(false), "what he said on the phone is no typed word");
    }

    /// Whose move it is: a row whose own words say the owner must act reads "waiting on you since <when>" and "late
    /// since <when>" and stands above an agent-active row, which reads neither.
    #[test]
    fn an_ask_waiting_on_the_owner_says_so_and_stands_first() {
        let mut st = store();
        st.owner_name = OWNER_NAME.into();
        write_words(st.global_dir(), &[]);
        let st = st;
        let waiting = json!({"id": "task/5", "kind": "task", "state": "active", "owner": "seat-x", "title": "the film ask",
            "labels": [TEST_LABEL], "due": 1_795_000_000_i64, "created": 1_790_000_000_i64,
            "label_update": {"added": [TEST_LABEL], "at": 1_790_100_000_i64},
            "next": "an agent step from before", "clock_move": {"because": "waits on quinn watching the film and choosing"}});
        let working = json!({"id": "task/9", "kind": "task", "state": "active", "owner": "seat-y", "title": "the bench ask",
            "labels": [TEST_LABEL], "due": 4_102_444_800_i64, "created": 1_790_200_000_i64,
            "next": "seat-y runs the bench", "note": "waits on the build"});
        let rows = vec![working, waiting];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "{why:?}");
        let Value::Object(facts) = json!({"owner_asks": asks, "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("waiting on you since"), "the owner's own move says so: {html}");
        assert!(html.contains("late since"), "and says since when it is late: {html}");
        assert_eq!(html.matches("waiting on you").count(), 2, "on its card and in the list, and an agent-active row never reads it: {html}");
        let at = |t: &str| html.find(t).unwrap_or_else(|| panic!("{t}: {html}"));
        assert!(at("task/5") < at("task/9"), "the row waiting on him stands above the agent-active one: {html}");
    }

    /// The section draws each ask's own words, state, by-when and link, and a record that did not read says UNKNOWN.
    #[test]
    fn the_drawn_section_shows_the_ask_and_an_unread_record_says_unknown() {
        let ask = json!({"id": "task/7", "title": "the task/7 ask",
            "words": {"text": "ship it, quinn", "at": "2026-12-16T00:00:00Z", "found": true},
            "state": "open", "owner": "seat-x", "due": "2026-12-20T00:00:00Z", "link": "/work#task/7"});
        let Value::Object(facts) = json!({"owner_asks": [ask], "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("What you asked for"), "{html}");
        assert!(html.contains("ship it, quinn"), "the owner's words are drawn: {html}");
        assert!(html.contains("the task/7 ask"), "the task's own title is drawn: {html}");
        assert!(html.contains("/work#task/7"), "the link is drawn: {html}");
        // A passage that says whether the record carries it: one that it does not is marked.
        for (found, marked) in [(true, false), (false, true)] {
            let ask = json!({"id": "task/7", "words": {"text": "an older \"word\"", "at": "", "found": found}});
            let Value::Object(facts) = json!({"owner_asks": [ask]}) else { unreachable!() };
            let html = draw_on_you(&PageData::ready(Vec::new(), facts));
            assert!(html.contains("an older &quot;word&quot;"), "{html}");
            assert_eq!(html.contains("older than what this page reads"), marked, "{html}");
        }
        // A passage the record does not carry: shown marked, never as proven words.
        let marked = json!({"id": "task/9", "title": "the task/9 ask",
            "words": {"text": "an older word", "at": "", "found": false},
            "state": "open", "owner": "seat-x", "due": "2026-12-20T00:00:00Z", "link": "/work#task/9"});
        let Value::Object(facts) = json!({"owner_asks": [marked], "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("an older word"), "the marked passage is drawn: {html}");
        assert!(html.contains("older than what this page reads"), "a passage the record does not carry is marked, never shown as proven words: {html}");
        // A row that quotes no passage: no words line at all.
        let no_words = json!({"id": "task/10", "title": "the task/10 ask", "words": Value::Null,
            "state": "open", "owner": "seat-x", "due": "2026-12-20T00:00:00Z", "link": "/work#task/10"});
        let Value::Object(facts) = json!({"owner_asks": [no_words], "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(!html.contains("as noted in the task"), "a row with no quote draws no words line: {html}");
        // Many: ten with their words, the proven ones first and newest first, and one fold with the number of the rest.
        let many: Vec<Value> = (1..=126).map(|n| json!({"id": format!("task/{n}"), "title": format!("ask number {n}."), "link": format!("/work#task/{n}"),
            "state": "open", "owner": "seat-x", "due": "", "words": match n {
                3 | 50 => json!({"text": format!("proven {n}"), "at": format!("2026-12-{:02}T00:00:00Z", if n == 3 { 16 } else { 10 }), "found": true}),
                60 => json!({"text": "unproven", "at": "", "found": false}),
                _ => Value::Null,
            }})).collect();
        let Value::Object(facts) = json!({"owner_asks": many}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        let at = |t: &str| html.find(t).unwrap_or_else(|| panic!("{t}: {html}"));
        assert!(at("proven 3") < at("proven 50") && at("proven 50") < at("ask number 126."), "{html}");
        // The State cell carries its own class so it never breaks inside a word ("activ e"); the count is the ten
        // shown, each with its own nowrap cell.
        assert_eq!(html.matches(r#"<td class="nowrap">open</td>"#).count(), 10, "{html}");
        assert!(html.contains("What you asked for <small>126</small>") && html.contains("The rest of what you asked for <small>116</small>"), "{html}");
        assert!(at("The rest of what") < at("ask number 60.") && html.contains("ask number 1."), "{html}");
        let rest = &html[html.find("The rest of what you asked for").unwrap()..];
        assert!(rest.contains("open"), "a folded row carries its state: {rest}");
        assert!(rest.contains("no date") || rest.contains("am") || rest.contains("pm"), "a folded row carries its date: {rest}");
        assert!(!rest.starts_with(" open>") && !rest.starts_with("> open"), "the fold is closed by default: {rest:.60}");
        // A record that did not read: owner_asks is null, owner_asks_why carries the reason.
        let Value::Object(facts) = json!({"owner_asks": Value::Null, "owner_asks_why": "the record did not read"}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("did not load"), "an unread record says so: {html}");
        assert!(html.contains("the record did not read"), "{html}");
    }

    /// A record larger than the read bound still draws the ask. The owner's record grows daily (the live one is past
    /// the 4 MiB bound), so a whole-record read blows the bound and the section shows UNKNOWN — the fault the owner hit.
    /// The cure reads the TAIL, so a record past the bound still draws the ask the page needs. This writes a record LARGER
    /// than the tail (4 MiB) with the wanted record row at the END: it must draw, not error. The wanted row's text
    /// CONTAINS the passage the task's own `next` quotes, so it is his proven words.
    #[test]
    fn a_record_larger_than_the_bound_still_draws_the_ask() {
        let st = store();
        let global = st.global_dir().to_path_buf();
        let settings = ConsoleSettings {
            owner_ask_label: TEST_LABEL.into(),
            ..Default::default()
        };
        // The wanted record row at the END — the tail the cure reads. Its text contains the passage the task quotes.
        let wanted = record_row("msg-7", "ship it, quinn", "2026-12-16T00:00:00Z");
        // Fill past the tail (4 MiB), then the wanted row last.
        let path = global.join(".state").join("owner-words.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        let filler = record_row("msg-filler", &"x".repeat(900), "2026-12-16T00:00:00Z");
        let filler_line = format!("{filler}\n");
        let mut written = 0usize;
        while written < 5 * 1024 * 1024 {
            writeln!(f, "{filler}").unwrap();
            written += filler_line.len();
        }
        writeln!(f, "{wanted}").unwrap();
        drop(f);
        let rows = vec![owner_task_with_next("task/7", "2026-12-20T00:00:00Z", TEST_LABEL, r#"he said "ship it, quinn""#)];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "a record past the bound still draws the ask, it does not error: {why:?}");
        let asks = asks.as_array().unwrap();
        assert_eq!(asks.len(), 1, "the wanted ask is drawn, the filler is not: {asks:?}");
        assert_eq!(str_field(&asks[0], "id"), "task/7");
        let words = asks[0].get("words").and_then(Value::as_object).unwrap();
        assert_eq!(words.get("text").and_then(Value::as_str).unwrap_or(""), "ship it, quinn");
        assert_eq!(words.get("found").and_then(Value::as_bool), Some(true), "the passage is found in the tail: his proven words");
    }

    #[test]
    fn a_row_marked_waits_owner_stands_on_on_you_without_owner_ask_label() {
        let mut st = store();
        st.owner_name = OWNER_NAME.into();
        write_words(st.global_dir(), &[]);
        let st = st;
        let rows = vec![
            json!({
                "id": "task/21850", "kind": "task", "state": "open", "owner": "lead-seat",
                "title": "revoke two vendor API keys", "labels": ["post-0.1", "waits:owner"],
                "due": 1_795_000_000_i64, "created": 1_790_000_000_i64,
                "label_update": {"added": ["waits:owner"], "at": 1_790_500_000_i64},
                "next": "one owner card: revoke the two keys at vendor"
            }),
            json!({
                "id": "task/9999", "kind": "task", "state": "open", "owner": "lead-seat",
                "title": "ordinary agent row", "labels": ["post-0.1"], "due": 4_102_444_800_i64,
            }),
        ];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "{why:?}");
        let arr = asks.as_array().unwrap();
        assert_eq!(arr.len(), 1, "only the waits:owner row appears on On you: {arr:?}");
        assert_eq!(str_field(&arr[0], "id"), "task/21850");
        assert_eq!(arr[0]["waits"], json!(true), "waits:owner marks the row as waiting on the owner: {arr:?}");
        assert_eq!(str_field(&arr[0], "since"), "1790500000", "since uses when waits:owner was added: {arr:?}");

        let Value::Object(facts) = json!({"owner_asks": asks, "owner_name": OWNER_NAME}) else { unreachable!() };
        let data = PageData::ready(Vec::new(), facts);
        let now_html = draw_tab(&data, "now");
        assert!(now_html.contains("task/21850") && now_html.contains("revoke two vendor API keys"), "waits:owner row stands on On you Now tab: {now_html}");
        assert!(now_html.contains("<div class=\"node card\" data-id=\"task/21850\"") && now_html.contains("One thing needs you: something only you can do."), "as a card, and counted: {now_html}");
        assert!(!now_html.contains("ordinary agent row"), "ordinary row must stay off On you: {now_html}");
        let asked_html = draw_tab(&data, "asked");
        assert!(asked_html.contains("task/21850") && asked_html.contains("waiting on you since"), "waits:owner row also stands on You asked for: {asked_html}");
    }

    // danger: reached-people: seat-wake calls waiting_cards every 30 s; scanning owner-words.jsonl there burns ~400 ms/call on the bones-clock thread.
    #[cfg(target_os = "linux")]
    #[test]
    fn waiting_cards_skips_owner_words_scan_and_reads_zero_warm_bytes() {
        let mut st = store();
        st.owner_name = OWNER_NAME.into();
        let global = st.global_dir().to_path_buf();
        let ow_path = global.join(".state").join("owner-words.jsonl");
        fs::create_dir_all(ow_path.parent().unwrap()).unwrap();
        {
            let mut f = fs::File::create(&ow_path).unwrap();
            let pad = "w".repeat(700);
            for i in 0..1600u32 {
                writeln!(f, "{}", record_row(&format!("msg-{i:04}"), &format!("chatter {i} {pad}"), "2026-12-20T00:00:00Z")).unwrap();
            }
            writeln!(f, "{}", record_row("msg-final", "ship the cache fix now", "2026-12-20T00:01:00Z")).unwrap();
        }
        let ow_len = fs::metadata(&ow_path).unwrap().len();
        assert!(ow_len > 1_000_000, "fixture too small: {ow_len}");

        let rows: Vec<Value> = (0..25u32)
            .map(|i| {
                json!({
                    "id": format!("task/{}", 20_000 + i),
                    "kind": "task",
                    "state": "open",
                    "owner": "demo-lead",
                    "title": format!("owner ask {i}"),
                    "labels": [TEST_LABEL, "waits:owner"],
                    "due": 1_795_000_000_i64,
                    "next": format!(r#"waits on {OWNER_NAME}: he said "ship the cache fix now" (#{i})"#),
                })
            })
            .collect();
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        // Even on the very first call against an unwarmed 1.2 MiB owner-words.jsonl, waiting_cards must
        // read 0 bytes of owner-words.jsonl and never scan it across subsequent appends.
        let mark = fleetd_infra::proc::thread_read_mark();
        let first = st.waiting_cards(&settings).expect("cold waiting_cards");
        assert_eq!(first.len(), 25);
        for i in 0..5u32 {
            let mut f = fs::OpenOptions::new().append(true).open(&ow_path).unwrap();
            writeln!(f, "{}", record_row(&format!("msg-grow-{i}"), "another owner message", "2026-12-20T00:02:00Z")).unwrap();
            drop(f);
            let got = st.waiting_cards(&settings).expect("warm waiting_cards");
            assert_eq!(got.len(), 25);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            warm_rchar < 32 * 1024,
            "6 waiting_cards calls over unwarmed {ow_len}-byte owner-words.jsonl read {warm_rchar} B (must be < 32 KiB)"
        );

        // Full /on-you read_owner_asks still reads owner-words.jsonl and finds the proven words.
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "read_owner_asks failed: {why:?}");
        assert_eq!(asks.as_array().unwrap().len(), 25);
        assert_eq!(asks.as_array().unwrap()[0]["words"]["found"], json!(true));
    }

    #[test]
    fn pressed_done_freshness_covers_recent_and_queued_starts_and_expires() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-pressed-done-{}-{nanos}", std::process::id()));
        let store = DecisionStore::new(root.join("_global"), root.join("chat"), root.clone());
        let rec_path = fleetd_seats::record::record_path(&root, "seat-a");
        fs::create_dir_all(rec_path.parent().unwrap()).unwrap();
        let now = now_s() as f64;

        store.note_started("seat-a", now - 20.0, Some(now - 500.0), Some("started"));
        assert_eq!(store.pressed("seat-a"), Some(Pressed::Waiting { fresh: true }));

        fs::write(&rec_path, json!({"session_pid": 4242, "started_at": now - 2.0}).to_string()).unwrap();
        assert_eq!(store.pressed("seat-a"), Some(Pressed::Done { said: "seat-a started, 18 s.".into(), fresh: true }));

        // Queued restart after a long turn (> STARTING_MAX): s.seen is old, but started_at is recent -> still fresh.
        let old = std::time::Instant::now().checked_sub(STARTING_MAX + std::time::Duration::from_secs(60)).unwrap();
        store.started.lock().unwrap().insert("seat-a".into(), Start { seen: old, at: now - 600.0, was: Some(now - 900.0), done: "restarted" });
        assert_eq!(store.pressed("seat-a"), Some(Pressed::Done { said: "seat-a restarted, 598 s.".into(), fresh: true }));

        // Past STARTING_MAX since both press and started_at -> stale so pre-live cards stop polling.
        fs::write(&rec_path, json!({"session_pid": 4242, "started_at": now - 200.0}).to_string()).unwrap();
        assert_eq!(store.pressed("seat-a"), Some(Pressed::Done { said: "seat-a restarted, 400 s.".into(), fresh: false }));
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod voice_card_tests {
    use super::*;
    use crate::voice::front::VoiceCards;

    fn estate() -> (DecisionStore, String) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-voice-card-{}-{nanos}", std::process::id()));
        fs::create_dir_all(root.join("_global")).unwrap();
        fs::create_dir_all(root.join("chat")).unwrap();
        let store = DecisionStore::new(root.join("_global"), root.join("chat"), root);
        let options = vec![
            json!({"key": "1", "label": "Yes, do it", "consequence": "it is done", "authorize": {"kind": "settings", "action": "revert", "key": "chat.room_move"}}),
            json!({"key": "2", "label": "Leave it", "consequence": "nothing happens"}),
        ];
        let card = store.cards().file_decision("Move the shed route?", "The shed floods when it rains.", options, "demo-lead", Vec::new(), None, &Map::new()).unwrap();
        (store, sk(&card, "id"))
    }

    /// `console.voice_card_yes` as the owner's own page writes it.
    fn switch(store: &DecisionStore, on: bool) {
        fs::write(store.global_dir().join("settings.json"), json!({"console.voice_card_yes": on}).to_string()).unwrap();
    }

    #[test]
    fn the_switch_decides_whether_a_read_says_or_arms_a_yes() {
        let (store, id) = estate();
        // Off — the shipped state: no settings file names the switch.
        let read = VoiceCards::read(&store, &id).unwrap();
        assert!(!read.text.contains("A plain yes sets"), "off, the read says nothing of a yes: {}", read.text);
        assert!(read.yes.is_none(), "off, the yes picks nothing: {:?}", read.yes);
        assert!(!read.prompt.contains("Say yes"), "off, no prompt asks for one: {}", read.prompt);
        assert_eq!(VoiceCards::rule(&store, &id, read.rev, "call-1").unwrap_err(), fleetd_chat::owner_cards::VOICE_REFUSAL, "off, a yes is refused");
        {
            let mut cards = store.cards();
            cards.book.read().unwrap();
            assert!(cards.book.rows[&id].get("verdict").is_none_or(Value::is_null), "off, the refused yes wrote no verdict");
        }

        // On — the owner's own page sets it, and the read is the card whole with the one change a yes sets.
        switch(&store, true);
        let read = VoiceCards::read(&store, &id).unwrap();
        assert!(read.text.contains("A plain yes sets") && read.text.contains("chat.room_move"), "on, the read names the one change: {}", read.text);
        assert_eq!(read.yes.as_deref(), Some("1"), "on, the yes picks the granting option");
        assert!(read.prompt.contains("Say yes to rule it"), "on, the prompt arms his yes: {}", read.prompt);
    }
}
