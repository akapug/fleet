//! The capacity model: who may run how many lanes, and from what.

use fleetd_infra::filecache::FileStamp;
use crate::board::LiveReader;
use crate::clock::Clock;
use crate::settings::Settings;
use crate::words::{self, Budget, CapWord, State};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use fleetd_infra::json::truthy;

/// A limit: a count of lanes, none, or a reading that did not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Limit {
    Lanes(u64),
    Uncapped,
    Unknown,
}

impl Limit {
    fn of(n: i64) -> Limit {
        if n < 0 {
            Limit::Uncapped
        } else {
            Limit::Lanes(n as u64)
        }
    }

    pub fn json(&self) -> Value {
        match self {
            Limit::Lanes(n) => json!(n),
            _ => Value::Null,
        }
    }
}

/// A rendered cap: the limit and what said it (for `Unknown`, why it did not read). Every surface says one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cap {
    pub limit: Limit,
    pub source: String,
}

/// What supersedes the split for a worded seat. Only an unbounded word owns the expiry.
pub(crate) enum PlanOverride<'a> {
    Word(u64, Option<&'a str>),
    Roof(crate::doorb::EffectiveCap),
}

impl Cap {
    pub fn lanes(&self) -> Option<u64> {
        match self.limit {
            Limit::Lanes(n) => Some(n),
            _ => None,
        }
    }

    /// `cap 4`, `uncapped` or `cap UNKNOWN`: how every surface says the number.
    pub fn said(&self) -> String {
        match self.limit {
            Limit::Lanes(n) => format!("cap {n}"),
            Limit::Uncapped => "uncapped".into(),
            Limit::Unknown => "cap UNKNOWN".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raised {
    pub kind: &'static str,
    pub text: String,
}

impl Raised {
    fn os(text: String) -> Raised {
        Raised { kind: "OSError", text }
    }

    pub fn json(&self) -> Value {
        json!({"raised": self.kind, "text": self.text})
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Door {
    pub cap: Limit,
    pub source: String,
    pub binds: Option<String>,
    /// `{qualified, qualification: {basis, why, ...}, one_ceiling, family_word?, share_bound?, ceiling_word?,
    /// ceiling_until?, ...}`.
    pub evidence: Value,
    pub limit: Result<Cap, Raised>,
}

impl Door {
    /// Whether the qualification read (a declared plan here); an unmeasured one is no reading.
    pub fn measured(&self) -> bool {
        self.evidence["qualification"]["basis"] != "unmeasured"
    }

    /// The rendering every surface shares.
    pub fn cap(&self) -> Cap {
        Cap {
            limit: self.cap.clone(),
            source: self.source.clone(),
        }
    }
}

/// A hard ceiling that lowers an answer.
struct Bound {
    lanes: u64,
    said: String,
    /// The instant it ends, epoch seconds: [`Bound::said_in`] writes its UTC stamp and the owner's-zone saying.
    until_at: Option<f64>,
    /// The seat's own pace set it (a pace cut or a pace rest): the plan working, which the spawn rule pages nobody about.
    paced: bool,
}

impl Bound {
    fn said_in(&self, evidence: &mut Value, clock: &Clock) {
        evidence["ceiling_word"] = json!(self.said);
        evidence["ceiling_until"] = json!(self.until_at.map(crate::clock::utc_stamp));
        evidence["ceiling_until_said"] = json!(self.until_at.map(|t| clock.day_said(t)));
        evidence["ceiling_paced"] = json!(self.paced);
    }
}

const UNMEASURED: &str = "pool measurement UNKNOWN; no fallback: an unread meter is never room";

/// When each `subagent_cap.by_family` word was written, and by whom why, from the settings ledger beside the overrides
/// (`settings::LEDGER`, read whole and then only what is appended: crate::reading `fold_appended`). A ledger that does not
/// read leaves every word's age unread, said nowhere: the words still stand as written.
fn word_history(root: &Path) -> words::WordHistory {
    static CACHE: OnceLock<Mutex<Vec<crate::reading::LineCursor<words::WordHistory>>>> = OnceLock::new();
    let path = root.join(crate::settings::LEDGER);
    crate::reading::fold_appended(CACHE.get_or_init(Default::default), &path, WORDS_KEY, &mut |hist, _, line| {
        if let Ok(row) = fleetd_infra::json::decode::<Value>(line) {
            words::fold_history(hist, &row, WORDS_KEY);
        }
    }).ok().flatten().map(|(h, _)| h).unwrap_or_default()
}

fn cap_clock(s: &Settings, now: f64) -> Clock {
    Clock::new(now, Path::new(&s.text("clock.zoneinfo_dir")), &s.text("clock.zone"))
}

/// Whether one number typed for the whole login of `family` stands ([`Budget::is_login`]), for width's one-memo read.
pub(crate) fn login_budget_stands(s: &Settings, family: Option<&str>, now: f64) -> bool {
    let typed = s.words(LANES_KEY);
    family.is_some_and(|f| typed.iter().any(|w| w.split_once('=').is_some_and(|(name, _)| name == f)))
        && words::budgets(&typed, &cap_clock(s, now)).get(family.unwrap_or_default()).is_some_and(Budget::is_login)
}

/// Width reads one memo, not the whole spawn census. Resolve only that seat's words with the
/// same expiry and ledger precedence as `Inputs::own_word`; family defaults are not exceptions.
pub(crate) fn seat_word_stands(root: &Path, s: &Settings, seat: &str, now: f64) -> bool {
    let mut candidates = s.words(WORDS_KEY);
    candidates.retain(|w| w.split_once('=').is_some_and(|(name, _)| name == seat));
    if candidates.is_empty() {
        return false;
    }
    let clock = cap_clock(s, now);
    let words = if candidates.len() == 1 {
        words::cap_words(&candidates, &clock)
    } else {
        words::cap_words_aged(&candidates, &clock, &word_history(root))
    };
    words.get(seat).and_then(CapWord::standing).is_some()
}

/// The key a family budget share is declared under.
pub(crate) const LANES_KEY: &str = "subagent_cap.family_lanes";
pub(crate) const WORDS_KEY: &str = "subagent_cap.by_family";
pub const CEILING_KEY: &str = "subagent_cap.ceiling";
/// Whether the spawn door bounds a seat by the measured ceiling the board publishes for it ([`Inputs::spawn_limit`]).
pub const MEASURED_BINDS_KEY: &str = "capacity.measured_ceiling_binds";

/// `activity_of` over many seats: `{seat: its verdict}` (`proxy429::SeatActivity`).
pub type Activity = Arc<dyn Fn(&[String], f64) -> crate::proxy429::SeatActivity + Send + Sync>;

/// Activity reader over the seats duty 2's process census proved gone this round (`Room::gone`), plus `proxy429` for
/// every other seat.
pub fn gone_activity(
    gone: std::collections::BTreeSet<String>,
    proxy: crate::proxy429::ProxyReader,
) -> Activity {
    Arc::new(move |seats: &[String], now: f64| {
        let live: Vec<String> = seats.iter().filter(|s| !gone.contains(*s)).cloned().collect();
        let mut read: crate::proxy429::SeatActivity =
            if live.is_empty() { crate::proxy429::SeatActivity::new() } else { proxy(&live, now) };
        seats.iter().map(|seat| {
            if gone.contains(seat) {
                (seat.clone(), (Some(false), "no live process".to_owned()))
            } else {
                (seat.clone(), read.remove(seat).unwrap_or_else(|| {
                    (None, "the proxy reader returned no row for this seat".to_owned())
                }))
            }
        }).collect()
    })
}

/// One typed family budget as the door enforces it (`subagent_cap.family_lanes`).
#[derive(Clone, Debug)]
pub struct Fam {
    pub family: String,
    pub state: State,
    pub override_by: Option<String>,
    pub basis: Option<String>,
    pub budget: Option<u64>,
    pub weights: Vec<(String, u64)>,
    /// Seats read idle (weight 0 until they spend).
    pub idle: BTreeMap<String, String>,
    pub shares: BTreeMap<String, u64>,
    /// One number for the login ([`Budget::is_login`]): nobody has a fixed share of it.
    pub login: bool,
}

impl Fam {
    /// The budget word over its members (the split's weights, then the family's own seats, less the register's gone).
    pub fn new(b: &Budget, members: Vec<(String, u64)>) -> Fam {
        let live = b.state == State::Active && b.budget.is_some() && b.why.is_none();
        let mut fam = Fam {
            family: b.family.clone(), state: b.state, override_by: b.override_by.clone(), basis: b.basis.clone(),
            budget: b.budget, weights: if live { members } else { b.weights.clone() },
            idle: BTreeMap::new(), shares: BTreeMap::new(), login: b.is_login(),
        };
        if live && !fam.login {
            fam.shares = words::split(b.budget.unwrap_or(0), &fam.spending()).into_iter().collect();
        }
        fam
    }

    /// Each split seat's weight, 0 for a seat read idle.
    pub fn spending(&self) -> Vec<(String, u64)> {
        self.weights.iter().map(|(s, w)| (s.clone(), if self.idle.contains_key(s) { 0 } else { *w })).collect()
    }

    /// Weighted seats `read` says idle, kept only when at least one weighted seat reads active.
    pub(crate) fn read_idle(&mut self, read: &BTreeMap<String, (Option<bool>, String)>) {
        let weighted = || self.weights.iter().filter(|(_, w)| *w > 0).filter_map(|(s, _)| read.get(s).map(|r| (s, r)));
        self.idle = if weighted().any(|(_, r)| r.0 == Some(true)) {
            weighted().filter(|(_, r)| r.0 == Some(false)).map(|(s, r)| (s.clone(), r.1.clone())).collect()
        } else {
            BTreeMap::new()
        };
        if let Some(n) = self.budget.filter(|_| self.state == State::Active && !self.login) {
            self.shares = words::split(n, &self.spending()).into_iter().collect();
        }
    }

    /// Which seats the share was divided among, and the idle ones with why.
    pub fn among(&self) -> String {
        let on: Vec<String> = self.spending().into_iter().filter(|(_, w)| *w > 0).map(|(s, _)| s).collect();
        let mut said = format!("among {}", if on.is_empty() { "no seat".to_owned() } else { on.join(", ") });
        if !self.idle.is_empty() {
            let idle: Vec<String> = self.idle.iter().map(|(s, why)| format!("{s} ({why})")).collect();
            said += &format!("; idle, 0 until it spends: {}", idle.join(", "));
        }
        said
    }
}

/// A seat's share of its family's budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub lanes: u64,
    pub family: String,
    pub source: String,
    /// `override=<who>` on the active family budget, when present.
    pub override_by: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapShare {
    pub source: String,
    pub override_by: Option<String>,
    pub binds: bool,
}

#[derive(Clone, Debug)]
pub struct Seat {
    pub name: String,
    pub family: Result<String, String>,
    pub project: Option<String>,
    /// `retired` or `archived` when the record says so.
    pub gone: Option<&'static str>,
    /// The record as it read (the role and model fields are read from it), None when it did not read.
    pub record: Option<Value>,
}

impl Seat {
    pub fn unrecorded(name: &str) -> Seat {
        Seat { name: name.to_owned(), family: Err(format!("family UNKNOWN for {name}: the register holds no record for it")),
               project: None, gone: None, record: None }
    }
}

/// Everything one answer reads, read once.
pub struct Inputs {
    pub clock: Clock,
    pub settings: Result<Settings, String>,
    pub words: BTreeMap<String, CapWord>,
    /// The hard ceilings over a seat's width ([`CEILING_KEY`]), parsed like a word.
    pub ceilings: BTreeMap<String, CapWord>,
    pub budgets: BTreeMap<String, Budget>,
    /// The register's seats, or why it did not read.
    pub register: Result<BTreeMap<String, Seat>, String>,
    /// family -> its catalog card's max_subagents, or why the catalog did not read.
    pub catalog: Result<BTreeMap<String, Option<i64>>, String>,
    /// Each named seat's liveness word from duty 2's own verdict (the front's composition binds it): the spawn reading's
    /// rows carry it, so the spawn guard sees which other-family seat with room is really live. None is a front that
    /// bound no reader, and each row says so.
    pub verdicts: Option<LiveReader>,
    /// Which split seats spend now ([`Activity`]); None reads every seat unread.
    pub activity: Option<Activity>,
    running: BTreeMap<String, Option<u64>>,
    /// When each of those counts was taken: a helper started after it is not in it yet ([`Self::login_room`]).
    counted_at: BTreeMap<String, f64>,
    /// The seats the round's process census proved gone, told by whoever took that census.
    pub(crate) gone: std::sync::OnceLock<std::collections::BTreeSet<String>>,
    /// The API-credit accounts (`capacity.api_credit_budgets`): a seat whose key is gated answers 0 lanes at every door.
    pub credit: crate::apicredit::Credit,
    /// Measured Antigravity pool room from the agy account meter (`agymeter::room`, distinct logins summed once):
    /// answers antigravity's lane cap in `authorized()` when no explicit word, share or catalog card overrides it.
    pub agy_room: Option<crate::agymeter::RoomReading>,
    /// Each seat's measured ceiling as the estate-wide board last published it (seat-facts.json `lanes_ceiling`, with its
    /// source), fresh within that file's own max_age_s: what the spawn door bounds a seat by ([`Self::spawn_limit`]).
    pub measured: BTreeMap<String, (u64, String)>,
    /// Last published `lanes_ceiling` from `seat-facts.json` even when past `max_age_s` (Door B Item 4 fallback).
    pub(crate) last_measured: BTreeMap<String, (u64, String)>,
    /// Per-seat wordless account share (`planner_would_give` / `parked_would`) from fresh `seat-facts.json`.
    pub(crate) measured_without_word: BTreeMap<String, u64>,
    /// Per-seat explicit unread ceiling reason (`ceiling_why`) when `lanes_ceiling` is null in fresh `seat-facts.json`.
    pub(crate) measured_why: BTreeMap<String, String>,
    /// The projects' own accounts about to lose their week, from the published pools ([`crate::facts::own_losses`]).
    pub(crate) own_losses: Vec<crate::facts::OwnLoss>,
    /// Why a seat's pool reading is not to be trusted, read each round while Door B acts for any pool.
    pub pool_unsure: BTreeMap<String, String>,
    /// Seats whose `lanes_ceiling == 0` is due to being parked/resting on an admitting pool (not a 0-lane pool).
    pub(crate) measured_parked: std::collections::BTreeSet<String>,
    /// The lane cuts the main-seat pace made and that stand now: seat -> (lanes, until). A pace-owned limit, composed with the
    /// hard ceilings (`ceiling_under`) so it bounds a seat's own word at every door, and left out wherever the ceilings are
    /// (`cap_before_ceilings`), so the pace judges from the authorization and never from its own last cut.
    /// A pre-wall drain (crate::autoswitch::drain) stands here as a cut to 0 lanes, its third word saying which it is.
    pub pace_cuts: BTreeMap<String, (u64, f64, &'static str)>,
    pub(crate) pace_unread: Option<String>,
    pub(crate) root: PathBuf,
    shares: BTreeMap<String, Share>,
}

/// Round-scoped records read once by [`Inputs::load_with_shared`] and reused by [`crate::reading::Room::load_with_shared`],
/// avoiding duplicate reads of `even-pace.json`, `agy-usage.json`, and the seat register within the same resident round.
pub(crate) struct SharedRoundReads {
    pub(crate) memos: Result<Vec<crate::reading::Memo>, (&'static str, String)>,
    pub(crate) published_pools: Result<Vec<crate::pools::Pool>, String>,
    pub(crate) publication_fresh_until: Result<f64, String>,
    pub(crate) agy_doc: Result<Option<Value>, String>,
    pub(crate) raw_register: Option<BTreeMap<String, Seat>>,
}

impl Inputs {
    pub fn load(root: &Path, now: f64) -> Inputs {
        Self::load_with_shared(root, now).0
    }

    pub(crate) fn load_with_shared(root: &Path, now: f64) -> (Inputs, Option<SharedRoundReads>) {
        let (mut inputs, shared, credit) = Self::load_core(root, now, true);
        if let Some(credit) = credit {
            inputs = inputs.with_credit(credit);
        }
        inputs.finish_deferred(now, false);
        (inputs, shared)
    }

    /// Lean input load for `modetell::Pass`: loads only what `reading::judge` and `record` read
    /// (`settings`, `even-pace`, `agy-usage`, `register`, `memos`, `budgets`), deferring `seat-catalog`,
    /// `apicredit` (`proxy-usage` fold), `word_history` (`settings-changes.jsonl`), `seat-facts.json`,
    /// `autoswitch.json`, and `compute_shares` until [`Self::finish_for_modetell`] is called on an actual
    /// mode-edge delivery to a worded seat.
    pub(crate) fn load_for_modetell(root: &Path, now: f64) -> (Inputs, Option<SharedRoundReads>) {
        let (inputs, shared, _) = Self::load_core(root, now, false);
        (inputs, shared)
    }

    /// Complete the deferred fields skipped by [`Self::load_for_modetell`] so [`Self::width_over_plan`] /
    /// [`Self::door`] answer identically to [`Self::load_with_shared`].
    pub(crate) fn finish_for_modetell(&mut self, now: f64) {
        self.finish_deferred(now, true);
    }

    fn load_core(root: &Path, now: f64, eager: bool) -> (Inputs, Option<SharedRoundReads>, Option<crate::apicredit::Credit>) {
        let settings = Settings::load(root);
        let mut shared = None;
        let mut running = BTreeMap::new();
        let mut counted_at = BTreeMap::new();
        let mut own_losses = Vec::new();
        let (clock, register, catalog, pool_words, agy_room, credit) = match &settings {
            Ok(s) => {
                let bound = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
                let max_age = crate::vendorread::MAX_AGE_S;
                let reader = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, now));
                let (published, publication_fresh_until) = match crate::pools::read_publication(&s.path(root, "planner.pace_record"), now, bound, max_age, Some(&reader)) {
                    Ok((pools, until)) => (Ok(pools), until),
                    Err(why) => (Err(why.clone()), Err(why)),
                };
                let pool_words = pool_name_words(s, published.as_deref().unwrap_or_default());
                own_losses = crate::facts::own_losses(published.as_deref().unwrap_or_default(), s, now);
                let agy_doc = crate::agymeter::load(root, s);
                let agy_room = agy_doc
                    .as_ref()
                    .ok()
                    .and_then(|opt| opt.as_ref())
                    .and_then(|doc| crate::agymeter::room_from_doc(doc, s, now));
                let register = read_register_with_front(root, s);
                let raw_register = register.as_ref().ok().cloned();
                // One snapshot for the board and the door. A bad file makes only its own count unread.
                let fresh_s = s.number("stopguard.slots_memo_s").unwrap_or(300.0);
                let memos = crate::reading::read_memos(&s.path(root, "planner.slots_dir"), s, |name, memo| {
                    if memo.is_some_and(|m| now - m.at > fleetd_bones::lanecap_sample::GONE_AFTER_S) { return; }
                    let count = memo.filter(|m| now - m.at <= fresh_s).and_then(|m| m.running).and_then(|n| u64::try_from(n).ok());
                    if let Some(m) = memo { counted_at.insert(name.to_lowercase(), m.at); }
                    running.insert(name.to_lowercase(), count);
                });
                shared = Some(SharedRoundReads {
                    memos,
                    published_pools: published,
                    publication_fresh_until,
                    agy_doc,
                    raw_register,
                });
                let credit = eager.then(|| crate::apicredit::Credit::load_with_register(root, s, now, register.as_ref().ok()));
                let catalog = if eager {
                    read_catalog(&s.path(root, "planner.catalog_file"))
                } else {
                    Ok(BTreeMap::new())
                };
                (cap_clock(s, now), register, catalog, pool_words, agy_room, credit)
            }
            Err(why) => {
                let why = format!("settings unread ({why})");
                (Clock::utc(now), Err(why.clone()), Err(why), Vec::new(), None, None)
            }
        };
        let mut inputs = Inputs::new(clock, settings, register, catalog).with_agy_room(agy_room);
        inputs.root = root.to_path_buf();
        inputs.running = running;
        inputs.counted_at = counted_at;
        inputs.own_losses = own_losses;
        if let (Ok(seats), Ok(s)) = (&mut inputs.register, &inputs.settings) {
            sanitize_register(seats, s, &pool_words);
        }
        (inputs, shared, credit)
    }

    fn finish_deferred(&mut self, now: f64, load_credit_and_catalog: bool) {
        let root = self.root.clone();
        if let Ok(s) = &self.settings {
            if load_credit_and_catalog {
                self.catalog = read_catalog(&s.path(&root, "planner.catalog_file"));
                self.credit = crate::apicredit::Credit::load(&root, s, now);
            }
            // Each width word with its write (the settings ledger): of two words of one name the newer stands, and the door and
            // the board say each binding word's age and because, so a stale word reads as stale.
            self.words = words::cap_words_aged(&s.words(WORDS_KEY), &self.clock, &word_history(&root));
        }
        self.shares = self.compute_shares();
        self.measured = crate::usagefold::published_ceilings(&root, now);
        self.last_measured = crate::usagefold::last_published_ceilings(&root);
        let details = crate::usagefold::published_measured_details(&root, now);
        self.measured_without_word = details.without_word;
        self.measured_why = details.why;
        self.measured_parked = details.parked_on_admitting;
        // An unread cut leaves the authorization standing, but the board must say why.
        if let Ok(s) = &self.settings {
            match crate::autoswitch::lane_cuts_with(&root, s, now) {
                Ok(cuts) => self.pace_cuts = cuts,
                Err(why) => self.pace_unread = Some(why),
            }
        }
    }

    pub fn new(
        clock: Clock,
        settings: Result<Settings, String>,
        mut register: Result<BTreeMap<String, Seat>, String>,
        catalog: Result<BTreeMap<String, Option<i64>>, String>,
    ) -> Inputs {
        if let (Ok(seats), Ok(s)) = (&mut register, &settings) {
            check_recorded_families(seats, s);
        }
        // No settings read, no word and no budget: each answer that needs one says the settings did not read.
        let (words, ceilings, budgets) = match &settings {
            Ok(s) => (words::cap_words(&s.words(WORDS_KEY), &clock), words::ceilings(&s.words(CEILING_KEY), &clock),
                      words::budgets(&s.words(LANES_KEY), &clock)),
            Err(_) => (BTreeMap::new(), BTreeMap::new(), BTreeMap::new()),
        };
        let mut inputs = Inputs {
            clock,
            settings,
            words,
            ceilings,
            budgets,
            register,
            catalog,
            verdicts: None,
            activity: None,
            running: BTreeMap::new(),
            counted_at: BTreeMap::new(),
            gone: Default::default(),
            credit: crate::apicredit::Credit::default(),
            agy_room: None,
            measured: BTreeMap::new(),
            last_measured: BTreeMap::new(),
            measured_without_word: BTreeMap::new(),
            measured_why: BTreeMap::new(),
            own_losses: Vec::new(),
            pool_unsure: BTreeMap::new(),
            measured_parked: std::collections::BTreeSet::new(),
            pace_cuts: BTreeMap::new(),
            pace_unread: None,
            root: PathBuf::new(),
            shares: BTreeMap::new(),
        };
        inputs.shares = inputs.compute_shares();
        inputs
    }

    /// These inputs with duty 2's verdict reader bound (the front's composition): the spawn reading's rows ask it each
    /// seat's liveness once per look.
    pub fn with_verdicts(mut self, verdicts: LiveReader) -> Inputs {
        self.verdicts = Some(verdicts);
        self
    }

    /// The seats whose helper count did not read: the board asks the process census which of them are gone.
    pub(crate) fn uncounted(&self) -> impl Iterator<Item = String> + '_ {
        let unread = |name: &str| self.running.get(&name.to_lowercase()) == Some(&None);
        self.register.iter().flatten().filter(move |(name, _)| unread(name)).map(|(name, _)| name.clone())
    }

    /// The places the siblings of `word` already hold: every seat the register gives to that word's family or pool, other
    /// than `seat` itself. `(holders, sum, unread)`; a seat whose count does not read is named, and `unread` says so.
    fn word_holders(&self, word: &str, seat: &str) -> (Vec<String>, u64, bool) {
        let (mut holders, mut sum, mut unread) = (Vec::new(), 0u64, false);
        let Ok(register) = &self.register else { return (holders, sum, unread) };
        for (name, sibling) in register {
            if name == seat || sibling.gone.is_some() || sibling.family.as_deref() != Ok(word) {
                continue;
            }
            match self.running.get(&name.to_lowercase()) {
                Some(Some(n)) if *n > 0 => {
                    holders.push(format!("{name}={n}"));
                    sum = sum.saturating_add(*n);
                }
                // A seat proved gone runs no helper, whatever its last memo says.
                Some(None) if !self.gone.get().is_some_and(|g| g.contains(name)) => {
                    holders.push(format!("{name} unread"));
                    unread = true;
                }
                _ => {}
            }
        }
        (holders, sum, unread)
    }

    /// The API-credit accounts `credit` read (`Inputs::load` reads them from the ledger).
    pub fn with_credit(mut self, credit: crate::apicredit::Credit) -> Inputs {
        self.credit = credit;
        self
    }

    /// These inputs with measured Antigravity pool room (`agymeter::room`, distinct logins summed once).
    pub fn with_agy_room(mut self, agy_room: Option<crate::agymeter::RoomReading>) -> Inputs {
        self.agy_room = agy_room;
        self
    }

    /// The API-credit gate's reason when `seat`'s key (its own, else its family's) may start no row (crate::apicredit).
    pub fn credit_gate(&self, seat: &str) -> Option<String> {
        self.credit.gate(seat, self.seat_family(seat).ok().as_deref())
    }

    pub fn ask_gate(&self, seat: &str) -> Option<String> {
        ask_gate_of(&self.credit, seat, self.seat_family(seat).ok().as_deref())
    }

    /// These inputs with `activity` read: a budget concentrates on the split seats spending it.
    pub fn with_activity(mut self, activity: Activity) -> Inputs {
        self.activity = Some(activity);
        self.shares = self.compute_shares();
        self
    }

    /// The instant the next standing word, ceiling or budget ends (its `valid_until`), or None: what a held answer must be
    /// recomputed at, since nothing else moves then.
    pub fn next_expiry(&self) -> Option<f64> {
        let words = self.words.values().chain(self.ceilings.values()).filter_map(|w| w.ends);
        let budgets = self.budgets.values().filter_map(|b| self.clock.day_end(b.valid_until.as_deref()?));
        let cuts = self.pace_cuts.values().map(|(_, until, _)| *until);
        words
            .chain(budgets)
            .chain(cuts)
            .filter(|end| *end > self.clock.now)
            .min_by(f64::total_cmp)
    }

    /// These inputs as they stand at `when`: the same settings, register and readings, with every word, ceiling, budget and
    /// pace cut judged ended or standing at that instant. What a word's end leaves a seat (capexpiry.rs).
    pub(crate) fn at(&self, when: f64) -> Inputs {
        let mut clock = self.clock.clone();
        clock.now = when;
        let words = self.words.iter().filter_map(|(n, w)| Some((n.clone(), words::cap_word(&w.word, &clock)?))).collect();
        let typed = |w: Vec<&String>| w.into_iter().cloned().collect::<Vec<_>>();
        let ceilings = words::ceilings(&typed(self.ceilings.values().map(|w| &w.word).collect()), &clock);
        let budgets = words::budgets(&typed(self.budgets.values().map(|b| &b.word).collect()), &clock);
        let mut then = Inputs {
            settings: self.settings.clone(),
            words,
            ceilings,
            budgets,
            register: self.register.clone(),
            catalog: self.catalog.clone(),
            verdicts: None,
            activity: self.activity.clone(),
            running: self.running.clone(),
            counted_at: self.counted_at.clone(),
            gone: self.gone.clone(),
            credit: self.credit.clone(),
            agy_room: self.agy_room.clone(),
            measured: self.measured.clone(),
            last_measured: self.last_measured.clone(),
            measured_without_word: self.measured_without_word.clone(),
            measured_why: self.measured_why.clone(),
            own_losses: self.own_losses.clone(),
            pool_unsure: self.pool_unsure.clone(),
            measured_parked: self.measured_parked.clone(),
            pace_cuts: self.pace_cuts.iter().filter(|(_, (_, until, ..))| *until > when).map(|(s, c)| (s.clone(), *c)).collect(),
            pace_unread: self.pace_unread.clone(),
            root: self.root.clone(),
            shares: BTreeMap::new(),
            clock,
        };
        then.shares = then.compute_shares();
        then
    }

    /// Each active budget's members (its split, then every register seat of its family at weight 1, less the seats the
    /// register proves gone), shared by largest remainder.
    fn compute_shares(&self) -> BTreeMap<String, Share> {
        let mut out = BTreeMap::new();
        for (_, f) in self.fams() {
            let (Some(n), State::Active) = (f.budget, f.state) else {
                continue;
            };
            let mut how = match (&f.override_by, &f.basis) {
                (Some(who), _) => format!("override by {who}"),
                (None, Some(basis)) => format!("basis {basis}"),
                (None, None) => "the typed word".into(),
            };
            if !f.idle.is_empty() {
                how += &format!("; {}", f.among());
            }
            for (seat, lanes) in f.shares.clone() {
                out.entry(seat).or_insert(Share {
                    lanes,
                    family: f.family.clone(),
                    source: format!("family {} share {lanes} of {n} lanes ({how})", f.family),
                    override_by: f.override_by.clone(),
                });
            }
        }
        out
    }

    /// Every standing typed budget as the door enforces it.
    pub fn fams(&self) -> BTreeMap<String, Fam> {
        let mut out: BTreeMap<String, Fam> = self.budgets.iter().map(|(family, b)| (family.clone(), Fam::new(b, self.members(b)))).collect();
        let live = |f: &Fam| f.state == State::Active && f.budget.is_some();
        if let Some(read) = &self.activity {
            let mut seats: Vec<String> = out.values().filter(|f| live(f)).flat_map(|f| f.weights.iter().filter(|(_, w)| *w > 0).map(|(s, _)| s.clone())).collect();
            seats.sort();
            seats.dedup();
            if !seats.is_empty() {
                let got = read(&seats, self.clock.now);
                out.values_mut().filter(|f| live(f)).for_each(|f| f.read_idle(&got));
            }
        }
        out
    }

    /// A budget's weighted members, in the order the split names them, then the family's own seats.
    pub fn members(&self, b: &Budget) -> Vec<(String, u64)> {
        let mut weights = b.weights.clone();
        if let Ok(register) = &self.register {
            for (name, seat) in register {
                let own = seat.family.as_deref().is_ok_and(|f| f == b.family);
                if own && !weights.iter().any(|(s, _)| s == name) {
                    weights.push((name.clone(), 1));
                }
            }
            weights.retain(|(s, _)| register.get(s).is_some_and(|seat| seat.gone.is_none()));
        }
        weights
    }

    pub fn share(&self, seat: &str) -> Option<&Share> {
        self.shares.get(seat)
    }

    pub fn cap_share(&self, seat: &str, door: &Door) -> Option<CapShare> {
        let sh = self.share(seat)?;
        let binds = door.binds.is_some();
        if !binds && door.cap != Limit::Lanes(sh.lanes) {
            return None;
        }
        Some(CapShare {
            source: sh.source.clone(),
            override_by: sh.override_by.clone(),
            binds,
        })
    }

    pub fn family_of(&self, seat: &str) -> Result<String, Raised> {
        self.seat_family(seat)
    }

    fn seat_family(&self, seat: &str) -> Result<String, Raised> {
        let unknown = |text: String| Raised {
            kind: "FamilyUnknown",
            text,
        };
        match &self.register {
            Err(why) => Err(unknown(format!(
                "family UNKNOWN for {seat}: the seat register did not read ({why})"
            ))),
            Ok(r) => match r.get(seat).map(|s| &s.family) {
                Some(Ok(f)) => Ok(f.clone()),
                Some(Err(why)) if why.contains("did not read") || why.contains("family_names_") || why.contains("family_says_") => {
                    Err(unknown(why.clone()))
                }
                _ => Err(unknown(format!(
                    "family UNKNOWN for {seat}: no verified runtime or canonical seat record; no name inference"
                ))),
            },
        }
    }

    pub(crate) fn own_word(&self, seat: &str) -> Option<i64> {
        self.words.get(seat).and_then(CapWord::standing)
    }

    fn ceiling(&self, seat: &str, family: Option<&str>) -> Option<(u64, String)> {
        self.ceiling_word(seat, family).map(|(c, w)| (c, format!("family word {}={c}", w.name)))
    }

    /// [`Self::ceiling`]'s word itself, with its write.
    fn ceiling_word(&self, seat: &str, family: Option<&str>) -> Option<(u64, &CapWord)> {
        let budget = self.share(seat).map(|s| s.family.as_str());
        [family, budget]
            .into_iter()
            .flatten()
            .filter(|n| *n != seat && *n != "pool")
            .filter_map(|n| self.words.get(n))
            .filter_map(|w| w.standing().filter(|c| *c >= 0).map(|c| (c as u64, w)))
            .min_by_key(|(c, _)| *c)
    }

    fn ceiling_under(&self, seat: &str, family: Option<&str>, cap: &Limit) -> Option<Bound> {
        let words = std::iter::once(seat)
            .chain(family)
            .filter_map(|name| self.ceilings.get(name))
            .filter_map(|w| w.standing().filter(|n| *n >= 0).map(|n| (n as u64, w)))
            .map(|(n, w)| Bound { lanes: n, said: format!("ceiling {}={n}", w.name), until_at: w.ends, paced: false });
        // The main-seat pace's lane cut is the pace's own limit, never an ambient measured one: it bounds the own word too.
        let cut = self.pace_cuts.get(seat).filter(|(_, until, _)| *until > self.clock.now)
            .map(|(n, until, what)| Bound { lanes: *n, said: format!("{what} {seat}={n}"), until_at: Some(*until), paced: *what != "pre-wall drain" });
        words.chain(cut).min_by_key(|b| b.lanes).filter(|b| cap.lanes_over(b.lanes))
    }

    pub fn limit(&self, seat: &str) -> Result<Cap, Raised> {
        self.bounded_limit(seat).map(|(cap, _)| cap)
    }

    /// The measured ceiling that bounds `seat` at the SPAWN door, when it is under `cap`: (lanes, how a source names it).
    fn measured_under(&self, seat: &str, cap: &Limit) -> Option<(u64, String)> {
        let on = self.settings.as_ref().is_ok_and(|s| s.get(MEASURED_BINDS_KEY) != Value::Bool(false));
        if !on || self.own_word(seat).is_some() || self.login_budget(seat).is_some() {
            return None;
        }
        let unread = self.measured_why.get(seat).is_some_and(|why| why.starts_with("pool ceiling UNKNOWN"));
        let (lanes, said) = if let Some((lanes, from)) = self.measured.get(seat) {
            (*lanes, format!("measured ceiling {lanes} (from {from})"))
        } else if let Some(own) = self.own_loss(seat).filter(|_| unread) {
            let lanes = crate::facts::OWN_LOSS_LANES;
            (lanes, format!("own account {} would lose {:.0} % at its refill, so no earlier count holds it: at most {lanes}",
                            own.pool, own.lost_pct))
        } else if let Some((lanes, from)) = self.last_measured.get(seat) {
            // An idle pool reads again only once somebody works on it, so an old 0 leaves one place.
            let lanes = if unread { (*lanes).max(1) } else { *lanes };
            (lanes, format!("last published ceiling {lanes} (from {from})"))
        } else if unread {
            let peak = crate::doorb::yesterday_peak_by_seat(&self.root, self.clock.now).remove(seat);
            let lanes = peak.unwrap_or(0).max(1);
            (lanes, format!("unread pool, so yesterday's peak, at least 1: {lanes}"))
        } else {
            return None;
        };
        cap.lanes_over(lanes).then_some((lanes, said))
    }

    /// The account of `seat`'s own project that it spends and that is about to lose its week.
    fn own_loss(&self, seat: &str) -> Option<&crate::facts::OwnLoss> {
        let s = self.settings.as_ref().ok()?;
        let entry = self.register.as_ref().ok()?.get(seat)?;
        let family = crate::modes::family_word(entry.family.as_deref().ok()?, s);
        let project = entry.project.as_deref()?;
        self.own_losses.iter().find(|l| l.family == family && l.project == project)
    }

    /// Build B's [`crate::doorb::DoorInput`] with caller-supplied rival history (zero extra disk reads when `Room` is held).
    pub fn door_b_input_with_rival<'a>(
        &'a self,
        seat: &'a str,
        taken: i64,
        prior_size: Option<u64>,
        wall_hits: u64,
        card_room: Option<crate::doorb::CardRoom>,
        now: f64,
    ) -> crate::doorb::DoorInput<'a> {
        let family = self
            .register
            .as_ref()
            .ok()
            .and_then(|r| r.get(seat))
            .and_then(|s| s.family.as_deref().ok())
            .unwrap_or("");
        let model = self
            .register
            .as_ref()
            .ok()
            .and_then(|r| r.get(seat))
            .and_then(|s| s.record.as_ref())
            .and_then(|rec| rec.get("model").and_then(Value::as_str));
        let hand_word = self.own_word(seat).and_then(|n| u64::try_from(n).ok());
        let measured_plan = self.measured.get(seat).map(|(lanes, _)| *lanes);
        let last_published_plan = self.last_measured.get(seat).map(|(lanes, _)| *lanes);
        let measured_without_word = self.measured_without_word.get(seat).copied();
        let measured_why = self.measured_why.get(seat).map(String::as_str);
        let parked_on_admitting_pool = self.measured_parked.contains(seat);
        let family_word = self
            .words
            .get(family)
            .and_then(CapWord::standing)
            .and_then(|n| u64::try_from(n).ok());
        crate::doorb::DoorInput {
            mode: self.door_mode(seat),
            seat,
            family,
            model,
            hand_word,
            measured_plan,
            last_published_plan,
            measured_without_word,
            measured_why,
            parked_on_admitting_pool,
            family_word,
            taken,
            prior_size,
            wall_hits,
            unsure: self.pool_unsure.get(seat).cloned(),
            card_room,
            walls: None,
            now,
        }
    }

    /// Door B's mode in the pool `seat` spends; a family that did not read is no pool, so it never acts there.
    pub fn door_mode(&self, seat: &str) -> crate::doorb::Mode {
        use crate::doorb::Mode;
        let Ok(s) = self.settings.as_ref() else { return Mode::Off };
        let entry = self.register.as_ref().ok().and_then(|r| r.get(seat));
        match entry.and_then(|e| Some((e.family.as_deref().ok()?, e.project.as_deref()))) {
            Some((family, project)) => Mode::of_seat(family, project, s),
            None if Mode::from_settings(s) == Mode::Off => Mode::Off,
            None => Mode::Shadow,
        }
    }

    /// Build B's [`crate::doorb::DoorInput`] for `seat` reading real 24h peak from `lane-capacity.jsonl` and real walls.
    /// Never fabricates `prior_size` from `hand_word` or `family_word`: absent history yields `None` (rival = unknown).
    pub fn door_b_input<'a>(
        &'a self,
        seat: &'a str,
        taken: i64,
        card_room: Option<crate::doorb::CardRoom>,
        now: f64,
    ) -> crate::doorb::DoorInput<'a> {
        let prior_size = (!self.root.as_os_str().is_empty())
            .then(|| crate::doorb::yesterday_peak_by_seat(&self.root, now).remove(seat))
            .flatten();
        let wall_hits = if self.root.as_os_str().is_empty() {
            0
        } else {
            crate::doorb::seat_wall_hits_24h(&self.root, seat, None, now)
        };
        self.door_b_input_with_rival(seat, taken, prior_size, wall_hits, card_room, now)
    }

    /// B's own number for `seat` at the native door, or why it has none. Neither prior size nor walls are read for it.
    fn door_b_own(&self, seat: &str) -> Result<crate::doorb::EffectiveCap, String> {
        let input = self.door_b_input_with_rival(seat, 0, None, 0, None, self.clock.now);
        crate::doorb::resolve_effective_cap(&input, self.settings.as_ref().map_err(Clone::clone)?)
    }

    /// [`Self::limit`] as the spawn rule judges it: bounded by the seat's published measured ceiling ([`Self::measured_under`]),
    /// and last by B's own number in a pool where `capacity.door_b.mode` is on.
    pub fn spawn_limit(&self, seat: &str) -> Result<Cap, Raised> {
        self.spawn_limit_bound(seat).map(|(cap, _)| cap)
    }

    /// Lane-fill door cap: built on [`Self::spawn_limit`] (NEVER `Self::limit`), so it never falls back to the family word.
    pub fn door_b_limit(&self, seat: &str) -> Result<Cap, Raised> {
        self.spawn_limit(seat)
    }

    /// [`Self::spawn_limit`] and whether the measured ceiling is what bounds it: the guard's number (`subagent_cap.limit`)
    /// and the spawn line's (crate::reading) are this one answer, and the line names the bound when there is one.
    pub fn spawn_limit_bound(&self, seat: &str) -> Result<(Cap, bool), Raised> {
        let (cap, bound) = self.today_bound(seat)?;
        Ok(match self.binding_door_b(seat, &cap.limit) {
            Some(own) => (Cap { limit: Limit::Lanes(own.lanes), source: format!("door_b {} caps {}", own.source, cap.source) }, true),
            None => (cap, bound),
        })
    }

    /// The active spawn bound, without shadow history reads or any admission action.
    fn binding_door_b(&self, seat: &str, limit: &Limit) -> Option<crate::doorb::EffectiveCap> {
        if self.door_mode(seat) != crate::doorb::Mode::On {
            return None;
        }
        let own = self.door_b_own(seat);
        crate::doorb::binds(&own, limit).cloned()
    }

    /// The seat's limit without Door B, whatever its mode: what B's own number is held against.
    pub fn limit_today(&self, seat: &str) -> Result<Cap, Raised> {
        self.today_bound(seat).map(|(cap, _)| cap)
    }

    fn today_bound(&self, seat: &str) -> Result<(Cap, bool), Raised> {
        let cap = self.limit(seat)?;
        Ok(match self.measured_under(seat, &cap.limit) {
            Some((lanes, said)) => {
                (Cap { limit: Limit::Lanes(lanes), source: format!("{said} caps {}; levers: capacity.mode_words, pace.main_burst", cap.source) }, true)
            }
            None => (cap, false),
        })
    }

    /// [`Self::door`] as the spawn rule judges it, bounded the same way as [`Self::spawn_limit`].
    pub fn spawn_door(&self, seat: &str) -> Result<Door, Raised> {
        let mut door = self.door(seat)?;
        if let Some((lanes, said)) = self.measured_under(seat, &door.cap) {
            door.cap = Limit::Lanes(lanes);
            door.evidence["measured_ceiling"] = json!({"lanes": lanes, "said": said});
            // A SIP mode's lanes are the pace too; a walled, empty or reserved pool's are not.
            door.evidence["ceiling_paced"] = json!(self.measured.get(seat).is_some_and(|(_, from)| crate::ceilings::is_pace_source(from)));
            door.source = format!("{said} caps {}", door.source);
        }
        let (mode, own) = match self.door_mode(seat) {
            crate::doorb::Mode::Off => return Ok(door),
            mode => (mode, self.door_b_own(seat)),
        };
        let (lanes, source) = match (crate::doorb::binds(&own, &door.cap), &own) {
            (Some(own), _) => (Limit::Lanes(own.lanes), own.source.clone()),
            (None, Ok(own)) => (door.cap.clone(), format!("today's limit; B's own is {}: {}", own.lanes, own.source)),
            (None, Err(why)) => (door.cap.clone(), format!("today's limit; {why}")),
        };
        let ours = json!({"lanes": lanes.json(), "source": source});
        if mode == crate::doorb::Mode::On {
            if lanes != door.cap {
                door.source = format!("door_b {source} caps {}", door.source);
                door.cap = lanes;
            }
            door.evidence["door_b"] = ours;
        } else if let Ok(s) = &self.settings {
            use crate::doorb::DoorVerdict::{Admit, Refuse, Unknown};
            let input = self.door_b_input(seat, 0, None, self.clock.now);
            let (measured, why) = match crate::doorb::evaluate_measured(&input, s) {
                Admit { effective, reason } | Refuse { effective, reason, .. } => (effective, reason),
                Unknown { reason } => (None, reason),
            };
            let (rival, from) = crate::doorb::resolve_rival_cap(&input, s)
                .map_or((None, "no lane-capacity.jsonl history in last 24h".to_owned()), |r| (Some(r.lanes), r.source));
            let said = |n: Option<u64>| n.map_or("unknown".to_owned(), |n| n.to_string());
            door.evidence["door_b_shadow"] = json!({
                "line": format!("door_b shadow {seat}: ours={} ({source}) | measured={} ({why}) | rival={} ({from})",
                    said(lanes.json().as_u64()), said(measured), said(rival)),
                "ours": ours,
                "measured": {"lanes": measured, "source": why},
                "rival": {"lanes": rival, "source": from},
            });
        }
        Ok(door)
    }

    fn bounded_limit(&self, seat: &str) -> Result<(Cap, Option<Bound>), Raised> {
        self.limit_under(seat, true)
    }

    /// [`Self::bounded_limit`], the hard ceilings applied only when `ceilings` says so.
    fn limit_under(&self, seat: &str, ceilings: bool) -> Result<(Cap, Option<Bound>), Raised> {
        let cap = self.authorized(seat)?;
        if let Some(why) = self.credit_gate(seat) {
            return Ok((Cap { limit: Limit::Lanes(0), source: format!("{why}; it caps {}", cap.source) }, None));
        }
        let bound = if ceilings { self.ceiling_under(seat, self.seat_family(seat).ok().as_deref(), &cap.limit) } else { None };
        Ok(match bound {
            Some(b) => (Cap { limit: Limit::Lanes(b.lanes), source: format!("{} caps {}", b.said, cap.source) }, Some(b)),
            None => (cap, None),
        })
    }

    fn shared_word(&self, seat: &str, name: &str, n: i64, source: String) -> Cap {
        let (holders, held, unread) = self.word_holders(name, seat);
        let mut left = (n.max(0) as u64).saturating_sub(held);
        // A sibling that did not read may hold any of what is left: this seat then keeps what it runs, never more, and
        // is never stopped at 0 by a count nobody read.
        if unread {
            left = left.min(self.running.get(&seat.to_lowercase()).copied().flatten().unwrap_or(0).max(1));
        }
        // An uncapped word (-1) stays uncapped: it says nothing about a count, so there is no sum to take from.
        let limit = if n < 0 { Limit::of(n) } else { Limit::Lanes(left) };
        Cap {
            limit,
            source: if holders.is_empty() {
                source
            } else {
                format!("{source}; its agents hold {held} of it: {}", holders.join(", "))
            },
        }
    }

    /// What the helpers of one pool's `seats` may reach, for the status line: the family word the door shares over them
    /// (`login_number`), else the planner's `lanes`, and never less than one seat's own word; a project's own pool takes
    /// its seats' words together. Where none of those stands, `awake`: the widths in force of the pool's awake seats
    /// added up, as their helpers are all counted.
    pub(crate) fn pool_limit(&self, seats: &[&str], own_pool: bool, lanes: Option<i64>, awake: i64) -> i64 {
        let words = seats.iter().filter_map(|seat| self.own_word(seat)).filter(|n| *n >= 0);
        let stated = if own_pool {
            words.reduce(|a, b| a + b).or(lanes).filter(|n| *n > 0)
        } else {
            let family = seats.iter().find_map(|seat| self.login_number(seat)).map(|(n, _)| n).filter(|n| *n >= 0);
            family.or(lanes).filter(|n| *n > 0).map(|n| words.max().map_or(n, |word| word.max(n)))
        };
        stated.unwrap_or(awake)
    }

    /// The one number typed for `seat`'s whole login ([`Budget::is_login`]), which stands over the plan's own count.
    pub(crate) fn login_budget(&self, seat: &str) -> Option<&Budget> {
        self.budgets.get(self.register.as_ref().ok()?.get(seat)?.family.as_deref().ok()?).filter(|b| b.is_login())
    }

    /// The number that bounds the SUM of `seat`'s login, where one is what its own limit comes from: the login's budget
    /// (a lower family word still stops it), else its family word.
    fn login_number(&self, seat: &str) -> Option<(i64, String)> {
        if self.own_word(seat).is_some() {
            return None;
        }
        let family = self.seat_family(seat).ok()?;
        let word = self.words.get(&family).and_then(CapWord::standing);
        if let Some(b) = self.login_budget(seat) {
            let n = i64::try_from(b.budget?).ok()?;
            if let Some(w) = word.filter(|w| (0..n).contains(w)) {
                return Some((w, format!("family word {family}={w} under the login's {n}")));
            }
            return Some((n, format!("login {family}={n} (override by {})", b.override_by.as_deref().unwrap_or("?"))));
        }
        let before = self.share(seat).is_some()
            || self.words.get("pool").and_then(CapWord::standing).is_some()
            || !matches!(self.catalog.as_ref().ok()?.get(&family), None | Some(None));
        word.filter(|_| !before).map(|n| (n, format!("family word {family}=")))
    }

    /// What the spawn door needs to hold a login's agents to their one number when they ask at the same moment: `spare`,
    /// the places the number leaves over `seat`'s own limit, and when each sibling was last counted. A sibling's start
    /// the door's book holds from after that is in no count yet. Null where no such number stands.
    pub fn login_room(&self, seat: &str) -> Value {
        let said = || {
            let (n, source) = self.login_number(seat).filter(|(n, _)| *n >= 0)?;
            let family = self.seat_family(seat).ok()?;
            let (Limit::Lanes(left), Limit::Lanes(limit)) = (self.shared_word(seat, &family, n, source).limit, self.spawn_limit(seat).ok()?.limit) else { return None };
            let siblings: Map<String, Value> = self.register.as_ref().ok()?.iter()
                .filter(|(name, s)| *name != seat && s.gone.is_none() && s.family.as_deref() == Ok(family.as_str()))
                .map(|(name, _)| (name.clone(), json!(self.counted_at.get(&name.to_lowercase()))))
                .collect();
            Some(json!({"spare": left.saturating_sub(limit), "siblings": siblings}))
        };
        said().unwrap_or(Value::Null)
    }

    fn authorized(&self, seat: &str) -> Result<Cap, Raised> {
        let s = self
            .settings
            .as_ref()
            .map_err(|why| Raised::os(format!("the settings did not read: {why}")))?;
        if let Some(own) = self.own_word(seat) {
            return Ok(Cap { limit: Limit::of(own), source: format!("seat word {seat}=") });
        }
        let family = self.seat_family(seat);
        if let (Ok(family), Some(_), Some((n, source))) = (&family, self.login_budget(seat), self.login_number(seat)) {
            return Ok(self.shared_word(seat, family, n, source));
        }
        if let Some(sh) = self.share(seat) {
            return Ok(
                match self.ceiling(seat, family.as_deref().ok()) {
                    Some((c, said)) if c < sh.lanes => Cap {
                        limit: Limit::Lanes(c),
                        source: format!("{said} caps {}", sh.source),
                    },
                    _ => Cap {
                        limit: Limit::Lanes(sh.lanes),
                        source: sh.source.clone(),
                    },
                },
            );
        }
        let family = family?;
        let word = |name: &str, source: String| {
            self.words
                .get(name)
                .and_then(CapWord::standing)
                .map(|c| Cap {
                    limit: Limit::of(c),
                    source,
                })
        };
        // `pool` is reserved, not a family name. Its word still precedes the catalog.
        if let Some(cap) = word("pool", "pool word pool=".into()) {
            return Ok(cap);
        }
        let catalog = self
            .catalog
            .as_ref()
            .map_err(|why| Raised::os(format!("family catalog UNKNOWN: {why}")))?;
        if let Some(Some(n)) = catalog.get(&family) {
            return Ok(Cap {
                limit: Limit::of(*n),
                source: format!("family {family}'s catalog card"),
            });
        }
        if let Some((n, source)) = self.login_number(seat) {
            return Ok(self.shared_word(seat, &family, n, source));
        }
        let pairs: Vec<(String, String)> = s
            .words("capacity.provider_families")
            .iter()
            .filter_map(|w| w.split_once('=').map(|(p, f)| (p.to_owned(), f.to_owned())))
            .collect();
        let provider = pairs
            .iter()
            .find(|(_, f)| *f == family)
            .map_or(family.as_str(), |(p, _)| p.as_str());
        let mapped = pairs
            .iter()
            .find(|(p, _)| *p == family)
            .map(|(_, f)| f.as_str());
        if let Some(cap) = word(provider, format!("provider word {provider}=")) {
            return Ok(cap);
        }
        if let Some(m) = mapped.filter(|m| *m != family && *m != provider) {
            if let Some(cap) = word(m, format!("provider word {m}=")) {
                return Ok(cap);
            }
        }
        if crate::modes::family_word(&family, s) == "antigravity" {
            if let Some(room) = &self.agy_room {
                return Ok(Cap {
                    limit: Limit::Lanes(room.lanes),
                    source: room.why.clone(),
                });
            }
        }
        // A local card's share for an agent with no word, as the last board measured it (crate::localmeter).
        if let Some((n, at)) = crate::localmeter::card_share(&self.root, seat) {
            return Ok(Cap { limit: Limit::of(n), source: format!("local card share {n}, from the card's reading of {at}") });
        }
        let width = s.get("subagent_cap.default").as_u64().unwrap_or(ONE_LANE);
        let class = if width <= 1 {
            "1-lane class".to_owned()
        } else {
            format!("{width} lanes")
        };
        Ok(Cap {
            limit: Limit::Lanes(width),
            source: format!("no budget: {class} (subagent_cap.default={width})"),
        })
    }

    pub fn word_width(&self, s: &Settings, n: i64) -> Option<u64> {
        if n < 0 {
            s.get("subagent_cap.declared_uncapped_width").as_u64()
        } else {
            Some(n as u64)
        }
    }

    fn declared(&self, s: &Settings, seat: &str, family: Option<&str>) -> Option<(u64, Value)> {
        let plan = |count: u64, pool: &str, source: String, why: &str| {
            json!({"basis": "plan", "count": count, "seat": seat, "family": family, "pool_id": format!("setting:{pool}"),
                   "source": source, "why": why, "notes_checked": true, "until": null})
        };
        match self.own_word(seat) {
            None => self.share(seat).map(|sh| {
                let q = plan(
                    sh.lanes,
                    LANES_KEY,
                    format!("setting {LANES_KEY}: {}", sh.source),
                    "the seat's share of its family's fleet-wide lane budget",
                );
                (sh.lanes, q)
            }),
            Some(n) => {
                let n = self.word_width(s, n)?;
                let q = plan(
                    n,
                    WORDS_KEY,
                    format!("setting {WORDS_KEY} word {seat}="),
                    "the seat's declared width in settings",
                );
                Some((n, q))
            }
        }
    }

    pub fn door(&self, seat: &str) -> Result<Door, Raised> {
        self.gated_door(seat, true)
    }

    /// `seat`'s own word where it is the width the door admits at (no family word, ceiling, share or gate under it) and
    /// is not `plan`, the count its family's mode row states: the count and the day the word ends. A reader that says the
    /// plan's number to `seat` says this beside it, or the seat takes the plan's for its own.
    pub(crate) fn width_over_plan(&self, seat: &str, plan: Option<i64>) -> Option<(u64, Option<&str>)> {
        match self.word_over_plan(seat, plan)? {
            PlanOverride::Word(n, until) => Some((n, until)),
            PlanOverride::Roof(_) => None,
        }
    }

    /// A seat word bypasses the measured split, not an active spawn roof. Keep its source for the board;
    /// the seat word's expiry does not describe a tighter roof.
    pub(crate) fn word_over_plan(&self, seat: &str, plan: Option<i64>) -> Option<PlanOverride<'_>> {
        let planned = plan?;
        let word = self.words.get(seat)?;
        let n = self.word_width(self.settings.as_ref().ok()?, word.standing()?)?;
        let limit = self.door(seat).ok()?.cap;
        if limit != Limit::Lanes(n) { return None; }
        if let Some(roof) = self.binding_door_b(seat, &limit) {
            return Some(PlanOverride::Roof(roof));
        }
        (u64::try_from(planned) != Ok(n)).then_some(PlanOverride::Word(n, word.valid_until.as_deref()))
    }

    /// The door's cap with no hard ceiling applied: the width a probe rule that steps a seat down steps from, so the
    /// ceiling it wrote last pass never lowers the base of the next (one step, never a ratchet).
    pub(crate) fn cap_before_ceilings(&self, seat: &str) -> Result<Limit, Raised> {
        self.gated_door(seat, false).map(|door| door.cap)
    }

    fn gated_door(&self, seat: &str, ceilings: bool) -> Result<Door, Raised> {
        let mut door = self.width_door(seat, ceilings)?;
        if let Some(why) = self.credit_gate(seat) {
            if !door.source.contains(&why) {
                door.source = format!("{why}; it caps {}", door.source);
            }
            door.cap = Limit::Lanes(0);
            door.binds = None;
            door.evidence["api_credit"] = json!(why);
        }
        Ok(door)
    }

    fn width_door(&self, seat: &str, ceilings: bool) -> Result<Door, Raised> {
        let s = self
            .settings
            .as_ref()
            .map_err(|why| Raised::os(format!("the settings did not read: {why}")))?;
        let family = match self.seat_family(seat) {
            Ok(f) => Some(f),
            Err(_) if self.own_word(seat).is_some() => None,
            Err(raised) => return Err(raised),
        };
        let one_ceiling = s.get("capacity.one_ceiling") == Value::Bool(true);
        let share = self.share(seat).filter(|_| one_ceiling);
        let (limit, limit_bound) = match self.limit_under(seat, ceilings) {
            Ok((cap, bound)) => (Ok(cap), bound),
            Err(raised) => (Err(raised), None),
        };
        let Some((count, q)) = self.declared(s, seat, family.as_deref()) else {
            let q = json!({"basis": "unmeasured", "source": null, "why": UNMEASURED});
            let (cap, source, binds) = match &limit {
                Ok(a) => {
                    let (cap, said, binds) = bind_share(a.limit.clone(), a.source.clone(), share);
                    (cap, format!("limit_of: {said}; qualification unmeasured: {UNMEASURED}"), binds)
                }
                Err(raised) => (Limit::Unknown, raised.text.clone(), None),
            };
            let mut evidence = json!({"qualified": null, "qualification": q, "one_ceiling": one_ceiling});
            if let (None, Some((_, said))) = (self.own_word(seat), self.ceiling(seat, family.as_deref())) {
                evidence["family_word"] = json!(said);
            }
            // The authorization already stands under the hard ceiling: the evidence names it unless the share is lower still.
            if let (Some(b), None) = (&limit_bound, &binds) {
                b.said_in(&mut evidence, &self.clock);
            }
            return Ok(Door {
                cap,
                source,
                binds,
                evidence,
                limit,
            });
        };
        let width = count;
        let (mut cap, _, binds) = bind_share(Limit::Lanes(width), String::new(), share);
        let mut evidence = json!({"qualified": count, "qualification": q.clone(), "cap": null, "one_ceiling": one_ceiling,
            "width_evidence": {"width": width, "state": "UNKNOWN", "why": "no seat proxy-log width follower in fleet 0.1 yet"}});
        let now = self.clock.now;
        let own = self.words.get(seat).filter(|w| w.standing().is_some());
        let mut said: Vec<String> = own.and_then(|w| w.said_aged(now)).into_iter().collect();
        let mut source = format!("qualified {count} (plan: {})", q["why"].as_str().unwrap_or_default());
        // A family word caps the width unless the seat's own word stands, and even then when the family word is the NEWER
        // write: the owner's later word on the family supersedes an older seat word he never removed (an overburn 12 left
        // standing under a 2 he set after it).
        let worded = match (own, self.ceiling_word(seat, family.as_deref())) {
            (None, Some((c, w))) if cap.lanes_over(c) => Some((c, format!("family word {}={c}", w.name), w.said_aged(now))),
            (Some(o), Some((c, w))) if cap.lanes_over(c) && o.set_at.zip(w.set_at).is_some_and(|(a, b)| b > a) => {
                Some((c, format!("family word {}={c}, newer than seat word {}={}", w.name, o.name, o.cap.unwrap_or_default()), w.said_aged(now)))
            }
            _ => None,
        };
        if let Some((_, _, Some(w))) = &worded {
            said.push(w.clone());
        }
        let worded = worded.map(|(c, s, _)| (c, s));
        if !said.is_empty() {
            evidence["qualification"]["words"] = json!(said);
        }
        if let Some((c, said)) = &worded {
            cap = Limit::Lanes(*c);
            evidence["family_word"] = json!(said);
            source.push_str(&format!("; {said} caps it"));
        }
        let binds = binds.filter(|_| worded.is_none());
        if let Some(b) = &binds {
            evidence["share_bound"] = json!(b);
            source.push_str(&format!("; {b} caps it"));
        }
        let bound = if ceilings { self.ceiling_under(seat, family.as_deref(), &cap) } else { None };
        if let Some(b) = &bound {
            cap = Limit::Lanes(b.lanes);
            b.said_in(&mut evidence, &self.clock);
            source.push_str(&format!("; {} caps it", b.said));
        }
        Ok(Door {
            cap,
            source,
            binds,
            evidence,
            limit,
        })
    }

    /// The door rendered as one cap: what the board's column and `capacity set`'s last line say.
    pub fn resolve(&self, seat: &str) -> Cap {
        match self.door(seat) {
            Ok(door) => door.cap(),
            Err(raised) => Cap {
                limit: Limit::Unknown,
                source: raised.text,
            },
        }
    }

    /// The register's seats to show: all, or only the ones not gone.
    pub fn seats(&self, all: bool) -> Vec<&Seat> {
        match &self.register {
            Ok(r) => r.values().filter(|s| all || s.gone.is_none()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

impl Limit {
    /// Whether this limit is above `c` lanes (an uncapped limit is above every count).
    pub(crate) fn lanes_over(&self, c: u64) -> bool {
        match self {
            Limit::Lanes(n) => *n > c,
            Limit::Uncapped => true,
            Limit::Unknown => false,
        }
    }
}

const ONE_LANE: u64 = 1;

fn bind_share(limit: Limit, source: String, share: Option<&Share>) -> (Limit, String, Option<String>) {
    match share {
        Some(sh) if limit.lanes_over(sh.lanes) => (
            Limit::Lanes(sh.lanes),
            format!("{} caps {source}", sh.source),
            Some(sh.source.clone()),
        ),
        _ => (limit, source, None),
    }
}

pub const MIN_ASK_CREDIT: f64 = 5.;

/// The arm the ask gate last said no under, per seat ("gate": [`crate::apicredit::Credit::gate`] spoke; "thin": under [`MIN_ASK_CREDIT`] prepaid left).
static ASK_GATE_SAID: OnceLock<Mutex<BTreeMap<String, &'static str>>> = OnceLock::new();

fn ask_gate_said() -> &'static Mutex<BTreeMap<String, &'static str>> {
    ASK_GATE_SAID.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Whether the ask gate's no for `seat` under `arm` is said now: once per arm, again when the arm
/// changed or the seat was let go ([`ask_gate_of`] forgets it then). A lock that will not read says
/// rather than silences: the skip must stay observable.
fn ask_gate_say(seat: &str, arm: &'static str) -> bool {
    let Ok(mut said) = ask_gate_said().lock() else { return true };
    if said.get(seat) == Some(&arm) {
        return false;
    }
    said.insert(seat.to_owned(), arm);
    true
}

/// The seat is let go (no key names it, or it reads room again): a later shut is said again.
fn ask_gate_unsay(seat: &str) {
    if let Ok(mut said) = ask_gate_said().lock() {
        said.remove(seat);
    }
}

/// [`Inputs::ask_gate`]'s check over a [`crate::apicredit::Credit`] already read and the seat's family — for a reader that loaded the credit itself and holds no `Inputs` (the landing door's seat pick, `fleetd-front`'s `seat_reads`).
pub fn ask_gate_of(credit: &crate::apicredit::Credit, seat: &str, family: Option<&str>) -> Option<String> {
    let (arm, why) = match credit.gate(seat, family) {
        Some(why) => ("gate", why),
        None => match credit.remaining(seat, family) {
            Some(left) if left < MIN_ASK_CREDIT => {
                ("thin", format!("api credit {seat}: {left:.2} dollars of its prepaid credit left"))
            }
            _ => {
                ask_gate_unsay(seat);
                return None;
            }
        },
    };
    if ask_gate_say(seat, arm) {
        eprintln!("ask-gate: {seat} may not be asked now: {why}");
    }
    Some(why)
}

/// The register the capacity reading uses ([`register_dir`]).
pub fn read_register_with_front(root: &Path, s: &Settings) -> Result<BTreeMap<String, Seat>, String> {
    read_register(&register_dir(root, s), s)
}

/// The one folder the records are in: duty 2's (`planner.front_seats_dir`) where it stands under `root` (a fleet
/// global), else `planner.seats_dir` (`root` is duty 2's own state root). Never both: a record left at
/// `<fleet global>/seats` is no seat. `planner.seats_dir` stays the seats' own folders' root either way.
pub(crate) fn register_dir(root: &Path, s: &Settings) -> PathBuf {
    fleetd_bones::panehost::register_dir(root, &s.text("planner.front_seats_dir"), &s.text("planner.seats_dir"))
}

const REGISTER_CACHE_CAP: usize = 1024;


type RegisterFileCache = HashMap<PathBuf, (FileStamp, Arc<Value>)>;

static REGISTER_FILE_CACHE: OnceLock<Mutex<RegisterFileCache>> = OnceLock::new();

fn register_file_cache() -> &'static Mutex<RegisterFileCache> {
    REGISTER_FILE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One seat's register record as the register reads it, from [`register_dir`] through the same stat-checked cache, so
/// a warm caller pays a stat, not a read. None when the folder holds none, or it will not read.
pub(crate) fn register_record(root: &Path, s: &Settings, seat: &str) -> Option<Arc<Value>> {
    if !words::is_name(seat) {
        return None;
    }
    let now_s = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let path = register_dir(root, s).join(format!("{seat}.json"));
    std::fs::symlink_metadata(&path).ok()?;
    read_register_doc_cached(&path, now_s).ok()
}

fn read_register_doc_cached(path: &Path, now_s: f64) -> Result<Arc<Value>, String> {
    let before = fleetd_infra::filecache::settled_file_at(path, now_s);
    if let Some((stamp, true)) = before {
        if let Ok(cache) = register_file_cache().lock() {
            if let Some((cached_stamp, doc)) = cache.get(path) {
                if *cached_stamp == stamp {
                    return Ok(Arc::clone(doc));
                }
            }
        }
    }
    let doc = fleetd_infra::fs::read_regular(path)
        .map_err(|e| e.to_string())
        .and_then(|b| fleetd_infra::json::decode::<Value>(&b).map_err(|e| e.to_string()));
    match doc {
        Ok(val) => {
            let doc = Arc::new(val);
            if let Ok(mut cache) = register_file_cache().lock() {
                if let Some((stamp, true)) = before {
                    if fleetd_infra::filecache::settled_file_at(path, now_s).is_some_and(|(after, settled)| settled && after == stamp) {
                        if cache.len() >= REGISTER_CACHE_CAP && !cache.contains_key(path) {
                            cache.clear();
                        }
                        cache.insert(path.to_path_buf(), (stamp, Arc::clone(&doc)));
                    } else {
                        cache.remove(path);
                    }
                } else {
                    cache.remove(path);
                }
            }
            Ok(doc)
        }
        Err(err) => {
            if let Ok(mut cache) = register_file_cache().lock() {
                cache.remove(path);
            }
            Err(err)
        }
    }
}

/// The register: each `<seat>.json` record's family and project. A record that does not read leaves that seat's family
/// UNKNOWN; a directory that does not read is the whole register's.
/// One folder of the two the register is in: a reader of the fleet's seats wants `read_register_with_front`.
/// Uses a bounded (1024-entry) stat-validated per-file cache with a 2 s racy-write settle guard so unchanged seat JSON
/// files are not re-read on every 10 s planner round.
pub(crate) fn read_register(dir: &Path, s: &Settings) -> Result<BTreeMap<String, Seat>, String> {
    let now_s = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    read_register_at(dir, s, now_s)
}

fn read_register_at(dir: &Path, s: &Settings, now_s: f64) -> Result<BTreeMap<String, Seat>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut cache) = register_file_cache().lock() {
                cache.retain(|p, _| p.parent() != Some(dir));
            }
            return Ok(BTreeMap::new());
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let native = (
        s.text("seats.native_harness"),
        s.text("seats.native_family"),
    );
    let mut seen_paths = HashSet::new();
    let mut out = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".json"))
            .filter(|n| words::is_name(n))
        else {
            continue;
        };
        seen_paths.insert(path.clone());
        let doc = read_register_doc_cached(&path, now_s);
        let seat = match doc {
            Err(why) => Seat {
                name: name.to_owned(),
                family: Err(format!(
                    "family UNKNOWN for {name}: its record did not read ({why})"
                )),
                project: None,
                gone: None,
                record: None,
            },
            Ok(rec_arc) => {
                let rec = (*rec_arc).clone();
                let text = |k: &str| rec.get(k).and_then(Value::as_str).map(str::to_owned);
                let family = text("family")
                    .filter(|f| words::is_name(f))
                    .or_else(|| {
                        (text("harness") == Some(native.0.clone())).then(|| native.1.clone())
                    })
                    .or_else(|| cli_family(&rec, s))
                    .ok_or_else(|| {
                        format!("family UNKNOWN for {name}: its record names no family")
                    });
                let gone = if rec.get("retired").is_some_and(truthy) {
                    Some("retired")
                } else if rec.get("archived").is_some_and(truthy) {
                    Some("archived")
                } else {
                    None
                };
                Seat {
                    name: name.to_owned(),
                    family,
                    project: text("project"),
                    gone,
                    record: Some(rec),
                }
            }
        };
        out.insert(name.to_owned(), seat);
    }
    if let Ok(mut cache) = register_file_cache().lock() {
        cache.retain(|p, _| p.parent() != Some(dir) || seen_paths.contains(p));
    }
    Ok(out)
}

fn agy_record_family(rec: &Map<String, Value>) -> bool {
    let text = |key: &str| rec.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let provider = text("provider");
    let harness = text("harness");
    let cli = text("cli");
    if provider.eq_ignore_ascii_case("antigravity") || harness.eq_ignore_ascii_case("agy") || cli.eq_ignore_ascii_case("agy") {
        return true;
    }
    if !harness.eq_ignore_ascii_case(fleetd_seats::recipe::VENDOR_CLI) {
        return false;
    }
    if rec.get(fleetd_seats::recipe::AGY_LAUNCH).is_some_and(truthy) {
        return true;
    }
    if !cli.is_empty() || !provider.is_empty() {
        return false;
    }
    text("agent_cmd").split_whitespace().next().is_some_and(|head| head.rsplit('/').next() == Some("agy"))
        || text("model").to_ascii_lowercase().starts_with("gemini-")
}

/// Only a record with no family can use launch facts. For other vendor CLIs use the recipe row whose CLI
/// matches the record's (e.g. Grok), through `capacity.provider_families`; never infer from the seat name.
fn cli_family(rec: &Value, s: &Settings) -> Option<String> {
    let rec = rec.as_object()?;
    if rec.get("error").is_some_and(truthy) || rec.get("family").is_some_and(truthy) {
        return None;
    }
    if agy_record_family(rec) {
        return Some("antigravity".into());
    }
    let cli = rec.get("cli").and_then(Value::as_str).filter(|c| !c.is_empty())?;
    if rec.get("harness").and_then(Value::as_str) != Some(fleetd_seats::recipe::VENDOR_CLI) {
        return None;
    }
    let row = fleetd_seats::recipe::program_row(rec).filter(|row| row.cli == Some(cli))?;
    Some(crate::modes::family_word(row.name, s)).filter(|f| words::is_name(f))
}

fn known_family_word(s: &Settings, word: &str) -> bool {
    s.words("capacity.provider_families").iter().any(|w| {
        w.split_once('=').is_some_and(|(prov, fam)| {
            prov.trim().eq_ignore_ascii_case(word) || fam.trim().eq_ignore_ascii_case(word)
        })
    })
}

fn pool_name_words(s: &Settings, pools: &[crate::pools::Pool]) -> Vec<String> {
    let mut out: Vec<String> = pools
        .iter()
        .map(|p| p.name.trim().to_ascii_lowercase())
        .chain(
            s.words("capacity.pool_accounts")
                .into_iter()
                .filter_map(|w| w.split_once('=').map(|(p, _)| p.trim().to_ascii_lowercase())),
        )
        .filter(|w| !w.is_empty() && !known_family_word(s, w))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Without a live pool snapshot, use the same configured pool and peer checks as Inputs::new.
pub(crate) fn check_recorded_families(seats: &mut BTreeMap<String, Seat>, s: &Settings) {
    sanitize_register(seats, s, &pool_name_words(s, &[]));
}

fn sanitize_register(seats: &mut BTreeMap<String, Seat>, s: &Settings, pool_words: &[String]) {
    let peers: Vec<String> = seats.keys().map(|k| k.to_ascii_lowercase()).collect();
    let native_harness = s.text("seats.native_harness");
    for (name, seat) in seats.iter_mut() {
        let native = seat
            .record
            .as_ref()
            .and_then(|r| r.get("harness"))
            .and_then(Value::as_str)
            == Some(native_harness.as_str());
        if native {
            continue;
        }
        // Only the record's own family field can be mislabelled: a family read from its `cli` row (`cli_family`) is
        // the harness table's word, never a seat's, a pool's or a peer's spelling.
        let raw = seat
            .record
            .as_ref()
            .and_then(|r| r.get("family"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_owned);
        let Some(f) = raw else { continue };
        let lower = f.to_ascii_lowercase();
        let refused = if f.eq_ignore_ascii_case(name) {
            Some(format!("family UNKNOWN for {name}: family_names_the_seat: {f:?} is this seat's own name, so it is not a family"))
        } else if pool_words.iter().any(|p| p == &lower) {
            Some(format!("family UNKNOWN for {name}: family_names_a_pool: {f:?} is a pool's name, so it is not a family"))
        } else if f.eq_ignore_ascii_case("UNKNOWN") {
            Some(format!("family UNKNOWN for {name}: family_says_UNKNOWN: the record's family field carries the word, not a family"))
        } else if peers.iter().any(|p| p == &lower && !p.eq_ignore_ascii_case(name)) && !known_family_word(s, &f) {
            Some(format!("family UNKNOWN for {name}: family_names_a_peer: {f:?} names another seat, not a family"))
        } else {
            None
        };
        if let Some(why) = refused {
            seat.family = Err(why);
        }
    }
}


pub fn read_catalog(path: &Path) -> Result<BTreeMap<String, Option<i64>>, String> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, 4 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("unreadable seat-catalog.json ({e})"))?;
    let families = match doc.get("families") {
        None => return Ok(BTreeMap::new()),
        Some(Value::Object(f)) => f,
        Some(_) => return Err("families is not an object".into()),
    };
    let mut out = BTreeMap::new();
    for (family, card) in families {
        let cap = match card.get("max_subagents") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_i64()
                    .filter(|n| *n >= 0)
                    .ok_or_else(|| format!("invalid max_subagents for {family}"))?,
            ),
        };
        out.insert(family.clone(), cap);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str, family: &str) -> (String, Seat) {
        (
            name.into(),
            Seat {
                name: name.into(),
                family: Ok(family.into()),
                project: None,
                gone: None,
                record: None,
            },
        )
    }

    fn inputs(settings: Value, seats: Vec<(String, Seat)>) -> Inputs {
        let s = Settings::from_doc(settings.as_object().unwrap().clone());
        // 1970-01-03: a word that stood through 1970-01-01 has ended.
        Inputs::new(
            Clock::utc(2.0 * 86400.0),
            Ok(s),
            Ok(seats.into_iter().collect()),
            Ok(BTreeMap::new()),
        )
    }

    fn lanes(n: u64, source: &str) -> Cap {
        Cap {
            limit: Limit::Lanes(n),
            source: source.into(),
        }
    }

    #[test]
    fn the_authorization_answers_in_precedence_order_and_words() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=8", "flash=2", "anthropic=5", "kimi=0", "pool=-1:valid_until=1970-01-01"],
                   "subagent_cap.family_lanes": ["flash=8:split=b/1+c/1"]}),
            vec![
                seat("a", "flash"),
                seat("b", "flash"),
                seat("c", "flash"),
                seat("d", "claude"),
                seat("e", "zai"),
                seat("k", "kimi"),
            ],
        );
        assert_eq!(i.limit("a"), Ok(lanes(8, "seat word a=")));
        // b and c share flash's 8 with a (a by family): 3, 3, 2; the family word 2 caps the share.
        let b = i.limit("b").unwrap();
        assert_eq!(b.limit, Limit::Lanes(2), "{b:?}");
        assert!(b.source.starts_with("family word flash=2 caps family flash share"), "{b:?}");
        assert_eq!(i.limit("d"), Ok(lanes(5, "provider word anthropic=")));
        assert_eq!(i.limit("k"), Ok(lanes(0, "family word kimi=")));
        let e = i.limit("e").unwrap();
        assert_eq!(
            e,
            lanes(1, "no budget: 1-lane class (subagent_cap.default=1)")
        );
        let x = i.limit("x").unwrap_err();
        assert_eq!(x.kind, "FamilyUnknown", "no record, no share: never the default");
        assert_eq!(
            x.text,
            "family UNKNOWN for x: no verified runtime or canonical seat record; no name inference"
        );
    }


    #[test]
    fn a_family_word_bounds_the_sum_of_its_agents_and_not_each_one() {
        let counted = |mut i: Inputs, holders: &[(&str, u64)]| -> Inputs {
            i.running = holders.iter().map(|(s, n)| ((*s).to_owned(), Some(*n))).collect();
            i
        };
        let two = || vec![seat("neon", "gemini-agy"), seat("mediateor", "gemini-agy")];
        let worded = |holders: &[(&str, u64)]| {
            counted(inputs(json!({"subagent_cap.by_family": ["gemini-agy=6"]}), two()), holders)
        };
        // One agent holds five and the other one: the word of 6 is spent, so each is left the rest of the sum.
        let i = worded(&[("neon", 5), ("mediateor", 1)]);
        assert_eq!(i.limit("neon").unwrap(), lanes(5, "family word gemini-agy=; its agents hold 1 of it: mediateor=1"));
        assert_eq!(i.limit("mediateor").unwrap().limit, Limit::Lanes(1), "{:?}", i.limit("mediateor"));
        // The account's 6 is spent on one agent: the seventh place is refused, and the refusal names who holds them.
        let full = worded(&[("neon", 0), ("mediateor", 6)]);
        let refused = full.limit("neon").unwrap();
        assert_eq!(refused.limit, Limit::Lanes(0), "{refused:?}");
        assert!(refused.source.contains("mediateor=6"), "{}", refused.source);
        // One goes idle and the other gets its place.
        let idle = worded(&[("neon", 0), ("mediateor", 0)]);
        assert_eq!(idle.limit("neon").unwrap().limit, Limit::Lanes(6), "an idle agent holds no place");
        let sibling = two()[1].0.clone();
        let sibling = sibling.as_str();
        // One number typed for the login (`override=`, no split) does the same and the plan's own count of 2 does not cut it;
        // the family word alone stays under the plan, and a family word of 0 still stops the login.
        let planned = |settings: Value, holders: &[(&str, u64)]| {
            let mut i = counted(inputs(settings, two()), holders);
            i.measured = ["neon", sibling].map(|s| (s.to_owned(), (2, "mode antigravity COAST".to_owned()))).into();
            i
        };
        let login = json!({"subagent_cap.family_lanes": ["gemini-agy=6:override=owner"]});
        let six = |holders: &[(&str, u64)]| planned(login.clone(), holders);
        assert_eq!(six(&[]).spawn_limit("neon").unwrap().limit, Limit::Lanes(6));
        assert_eq!(six(&[(sibling, 4)]).spawn_door("neon").unwrap().cap, Limit::Lanes(2));
        assert_eq!(six(&[(sibling, 4)]).login_room("neon"), json!({"spare": 0, "siblings": {sibling: null}}));
        let under_plan = planned(json!({"subagent_cap.by_family": ["gemini-agy=6"]}), &[]);
        assert_eq!(under_plan.spawn_limit("neon").unwrap().limit, Limit::Lanes(2), "a family word stays under the plan");
        assert_eq!(under_plan.login_room("neon")["spare"], json!(4));
        let stopped = json!({"subagent_cap.family_lanes": ["gemini-agy=6:override=owner"], "subagent_cap.by_family": ["gemini-agy=0"]});
        assert_eq!(planned(stopped, &[]).spawn_limit("neon").unwrap().limit, Limit::Lanes(0));
        // MUST NOT CHANGE: a family without a word, and an agent's own word.
        let own_word = counted(inputs(json!({"subagent_cap.by_family": ["neon=4"]}), two()), &[("neon", 5)]);
        assert_eq!(own_word.limit("neon").unwrap().limit, Limit::Lanes(4), "an agent's own word is its own");
        let wordless = json!({"subagent_cap.by_family": []});
        assert_eq!(
            counted(inputs(wordless.clone(), two()), &[("neon", 5)]).limit("neon"),
            inputs(wordless, two()).limit("neon"),
            "a family without a word is unchanged"
        );
    }

    #[test]
    fn the_spawn_door_bounds_a_seat_by_its_published_measured_ceiling() {
        let sip = "mode claude SIP: 12 lanes for 6 seats";
        let mut i = inputs(json!({"subagent_cap.by_family": ["claude=48", "o=5"]}), vec![seat("h", "claude"), seat("o", "claude"), seat("w", "claude")]);
        i.measured = BTreeMap::from([("h".to_owned(), (2, sip.to_owned())), ("o".to_owned(), (2, sip.to_owned())), ("w".to_owned(), (60, sip.to_owned()))]);
        assert_eq!(i.limit("h").unwrap().limit, Limit::Lanes(48), "the board's authorization stays unbound");
        let pools = [i.pool_limit(&["o", "h"], false, Some(12), 9), i.pool_limit(&["o"], true, Some(12), 9), i.pool_limit(&["o"], false, None, 32)];
        assert_eq!(pools, [48, 5, 32], "the family word; a project pool's seats' words; with neither word nor lanes the awake widths, not the widest seat's word");
        let h = i.spawn_limit("h").unwrap();
        assert_eq!(h.limit, Limit::Lanes(2), "{h:?}");
        assert!(h.source.starts_with("measured ceiling 2 (from mode claude SIP: 12 lanes for 6 seats) caps family word claude="), "{h:?}");
        assert_eq!(i.spawn_door("h").unwrap().cap, Limit::Lanes(2));
        assert_eq!(i.door("h").unwrap().cap, Limit::Lanes(48), "the board's door is the ceiling's input, never bound by it");
        assert_eq!(i.spawn_limit("o").unwrap().limit, Limit::Lanes(5), "the seat's own word is the owner-exception form");
        assert_eq!(i.spawn_limit("w").unwrap().limit, Limit::Lanes(48), "a ceiling over the cap changes nothing");
        let mut off = inputs(json!({"subagent_cap.by_family": ["claude=48"], "capacity.measured_ceiling_binds": false}), vec![seat("h", "claude")]);
        off.measured = i.measured.clone();
        assert_eq!(off.spawn_limit("h").unwrap().limit, Limit::Lanes(48), "off, the door judges the authorization alone");
    }

    #[test]
    fn a_pool_that_does_not_read_holds_its_last_ceiling_or_yesterdays_peak_never_the_family_word() {
        use crate::usagefold::{last_published_ceilings, publish_seat_facts, published_ceilings, published_measured_details};
        let root = std::env::temp_dir().join(format!("g5-cap-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let now = 2.0 * 86400.0;
        let publish = |ceiling: Option<i64>, at: f64| {
            let row = json!({"seat": "g", "family": "claude", "cap": 16, "effective_cap": ceiling,
                "effective_cap_evidence": ceiling.map(|_| json!({"source": "mode claude@g MIDDLE: 2 lanes"})),
                "effective_why": ceiling.is_none().then_some("pool ceiling UNKNOWN: mode claude@g MIDDLE: its pace per lane is unmeasured")});
            publish_seat_facts(&root, &json!({"projects": {"p": {"seats": [row]}}}), at, &Settings::from_doc(Default::default()), &|_| None, None);
        };
        let read = || {
            let mut i = inputs(json!({"subagent_cap.by_family": ["claude=16"]}), vec![seat("g", "claude")]);
            i.root = root.clone();
            i.measured = published_ceilings(&root, now);
            i.last_measured = last_published_ceilings(&root);
            i.measured_why = published_measured_details(&root, now).why;
            i.spawn_limit("g").unwrap()
        };
        publish(Some(2), now - 120.0);
        publish(None, now - 60.0);
        publish(None, now);
        let held = read();
        assert_eq!(held.limit, Limit::Lanes(2), "the last published ceiling holds: {held:?}");
        publish(Some(0), now - 30.0);
        publish(None, now);
        let from_zero = read();
        assert_eq!(from_zero.limit, Limit::Lanes(1), "an old 0 never shuts an idle pool for good: {from_zero:?}");
        std::fs::remove_file(root.join(".state/rulehost/seat-facts.json")).unwrap();
        publish(None, now);
        let line = json!({"at": now - 3600.0, "seats": [["g", "p", "claude", 3, 17, "turn 1 + 2 subagents"]]});
        std::fs::write(root.join(".state/lane-capacity.jsonl"), format!("{line}\n")).unwrap();
        let peak = read();
        assert_eq!(peak.limit, Limit::Lanes(2), "with no ceiling ever, yesterday's peak: {peak:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_declared_width_is_the_count_and_a_zero_permits_no_child_and_an_undeclared_seat_is_unmeasured() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=1", "b=3", "z=0"]}),
            vec![seat("a", "flash"), seat("b", "flash"), seat("c", "claude"), seat("z", "flash")],
        );
        let a = i.door("a").unwrap();
        assert_eq!(a.cap, Limit::Lanes(1), "one helper is exactly what a word of 1 says");
        assert_eq!(a.source, "qualified 1 (plan: the seat's declared width in settings)");
        let z = i.door("z").unwrap();
        assert_eq!(z.cap, Limit::Lanes(0), "0 admits none");
        let b = i.door("b").unwrap();
        assert_eq!((b.cap.clone(), b.measured()), (Limit::Lanes(3), true));
        let c = i.door("c").unwrap();
        assert!(!c.measured());
        assert_eq!(
            c.source,
            "limit_of: no budget: 1-lane class (subagent_cap.default=1); qualification unmeasured: \
pool measurement UNKNOWN; no fallback: an unread meter is never room"
        );
    }

    /// The main-seat pace's lane cut binds the spawn door of a seat with its own word (the one place an ambient measured ceiling never reaches), the board's authorization read without ceilings stays unbound so the pace never judges its own last cut, the cut ends at its own until, and every other bound keeps its meaning.
    #[test]
    fn a_pace_cut_binds_the_spawn_door_over_an_own_word_and_ends_at_its_until() {
        let (now, until) = (2.0 * 86400.0, 2.0 * 86400.0 + 7200.0);
        let sip = "mode gemini SIP: 1 lane for 1 seat";
        let mut i = inputs(json!({"subagent_cap.by_family": ["a=10", "z=10", "c=10"]}), vec![seat("a", "flash"), seat("z", "flash"), seat("c", "flash")]);
        i.measured = BTreeMap::from([("a".to_owned(), (1, sip.to_owned())), ("c".to_owned(), (1, sip.to_owned()))]);
        // Control: an ordinary own word of 10 with no pace cut still ignores an ambient measured ceiling of 1.
        assert_eq!(i.spawn_limit("c").unwrap().limit, Limit::Lanes(10));
        i.pace_cuts = BTreeMap::from([("a".to_owned(), (6, until, "pace cut")), ("z".to_owned(), (6, until, "pace cut"))]);
        for read in [i.spawn_limit("a").unwrap().limit, i.spawn_door("a").unwrap().cap, i.door("a").unwrap().cap, i.limit("a").unwrap().limit] {
            assert_eq!(read, Limit::Lanes(6));
        }
        assert!(i.spawn_limit("a").unwrap().source.contains("pace cut a=6"), "{:?}", i.spawn_limit("a"));
        assert_eq!(i.cap_before_ceilings("a").unwrap(), Limit::Lanes(10), "the pace judges from the authorization, never its own cut");
        assert_eq!(i.next_expiry(), Some(until));
        // A hard cap lower than the cut stays; a cap of zero stays zero; a lapsed cut leaves the word and the hard cap alone.
        let hard = |cap: &str, cut: Option<f64>| {
            let mut h = inputs(json!({"subagent_cap.by_family": ["a=10"], "subagent_cap.ceiling": [format!("a={cap}")]}), vec![seat("a", "flash")]);
            h.pace_cuts = cut.map(|u| BTreeMap::from([("a".to_owned(), (6, u, "pace cut"))])).unwrap_or_default();
            h.spawn_limit("a").unwrap().limit
        };
        assert_eq!(hard("2", Some(until)), Limit::Lanes(2));
        assert_eq!(hard("0", Some(until)), Limit::Lanes(0));
        assert_eq!(hard("2", Some(now - 1.0)), Limit::Lanes(2), "the hard cap survives the pace lift");
        assert_eq!(hard("8", Some(until)), Limit::Lanes(6));
        let paced = |cap: u64, what: &'static str, hard: Option<u64>| {
            let ceilings: Vec<String> = hard.iter().map(|c| format!("a={c}")).collect();
            let mut h = inputs(json!({"subagent_cap.by_family": ["a=10"], "subagent_cap.ceiling": ceilings}), vec![seat("a", "flash")]);
            h.pace_cuts = BTreeMap::from([("a".to_owned(), (cap, until, what))]);
            h.spawn_door("a").unwrap().evidence["ceiling_paced"].clone()
        };
        assert_eq!(paced(0, "pace rest, answers only", None), json!(true));
        assert_eq!(paced(0, "pre-wall drain", None), json!(false));
        assert_eq!(paced(0, "pace rest, answers only", Some(0)), json!(false), "a hard cap of 0 is not the pace's");
        for (mode, is_pace) in [("SIP", true), ("WALLED", false), ("EMPTY", false), ("RESERVED", false)] {
            let mut h = inputs(json!({"subagent_cap.by_family": ["claude=48"]}), vec![seat("m", "claude")]);
            h.measured = BTreeMap::from([("m".to_owned(), (0, format!("mode claude {mode}: 0 lanes for 1 live seat")))]);
            assert_eq!(h.spawn_door("m").unwrap().evidence["ceiling_paced"], json!(is_pace), "{mode}");
        }
        i.clock = Clock::utc(until + 1.0);
        assert_eq!(i.spawn_limit("a").unwrap().limit, Limit::Lanes(10), "after the window the seat reads its word again");
        assert_eq!(i.next_expiry(), None);
    }

    #[test]
    fn a_hard_ceiling_bounds_a_seat_own_word_and_the_word_counts_again_without_it() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=3"], "subagent_cap.ceiling": ["a=0:valid_until=2026-12-20"]}),
            vec![seat("a", "flash")],
        );
        assert_eq!(i.words.get("a").and_then(|w| w.standing()), Some(3), "the person's word is untouched");
        let a = i.door("a").unwrap();
        assert_eq!(a.cap, Limit::Lanes(0), "{a:?}");
        assert!(a.source.ends_with("; ceiling a=0 caps it"), "{a:?}");
        assert_eq!(a.evidence["ceiling_word"], json!("ceiling a=0"));
        // The probe removed its ceiling: the same word answers again.
        let i = inputs(json!({"subagent_cap.by_family": ["a=3"]}), vec![seat("a", "flash")]);
        assert_eq!(i.door("a").unwrap().cap, Limit::Lanes(3));
    }

    #[test]
    fn a_bound_until_is_said_in_the_owners_zone() {
        let until = 2.0 * 86400.0 + 7200.0;
        let mut i = inputs(json!({"subagent_cap.by_family": ["a=10"]}), vec![seat("a", "flash")]);
        i.pace_cuts = BTreeMap::from([("a".to_owned(), (0, until, "pace rest, answers only"))]);
        let a = i.spawn_door("a").unwrap();
        assert_eq!(a.evidence["ceiling_until"], json!(crate::clock::utc_stamp(until)));
        assert_eq!(a.evidence["ceiling_until_said"], json!(i.clock.day_said(until)));
        // A hard ceiling word's end reads the same way.
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=3"], "subagent_cap.ceiling": ["a=0:valid_until=2026-12-20"]}),
            vec![seat("a", "flash")],
        );
        let said = i.door("a").unwrap().evidence["ceiling_until_said"].as_str().unwrap_or_default().to_owned();
        assert!(said.ends_with("UTC") && said.contains("2026"), "{said}");
    }

    #[test]
    fn the_door_and_the_limit_fact_answer_alike_under_a_ceiling() {
        let i = inputs(
            json!({"subagent_cap.default": 4, "subagent_cap.by_family": ["w=6"],
                   "subagent_cap.ceiling": ["a=0:valid_until=2026-12-20", "flash=2:valid_until=2026-12-20", "w=1:valid_until=2026-12-20"]}),
            vec![seat("a", "flash"), seat("b", "flash"), seat("c", "kimi"), seat("w", "kimi")],
        );
        for (name, lanes) in [("a", 0), ("b", 2), ("c", 4), ("w", 1)] {
            let door = i.door(name).unwrap();
            let fact = crate::facts::fact(&i, "subagent_cap.limit", name).unwrap();
            assert_eq!((&door.cap, &fact["limit"]), (&Limit::Lanes(lanes), &json!(lanes)), "{name}: {fact} {door:?}");
            assert_eq!(door.measured(), name == "w");
        }
        assert!(i.limit("a").unwrap().source.contains("ceiling a=0"), "{:?}", i.limit("a"));
        assert_eq!(i.door("a").unwrap().evidence["ceiling_word"], json!("ceiling a=0"));
    }

    #[test]
    fn the_one_ceiling_bounds_every_answer_and_names_the_share() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=8", "b=-1"], "capacity.one_ceiling": true,
                   "subagent_cap.declared_uncapped_width": 6,
                   "subagent_cap.family_lanes": ["flash=8:split=a/1+b/1"]}),
            vec![seat("a", "flash"), seat("b", "flash"), seat("c", "flash")],
        );
        let a = i.door("a").unwrap();
        assert_eq!(a.cap, Limit::Lanes(3), "{a:?}");
        assert_eq!(a.binds.as_deref(), Some("family flash share 3 of 8 lanes (the typed word)"));
        assert!(a.source.ends_with("; family flash share 3 of 8 lanes (the typed word) caps it"), "{a:?}");
        // -1 declares subagent_cap.declared_uncapped_width (6), which the share then bounds.
        assert_eq!(i.door("b").unwrap().cap, Limit::Lanes(3));
        let off = inputs(json!({"subagent_cap.by_family": ["b=-1"]}), vec![seat("b", "flash")]);
        assert_eq!(off.door("b").unwrap().cap, Limit::Lanes(12));
        // c's share is declared (plan), so it is its own width and nothing binds.
        let c = i.door("c").unwrap();
        assert_eq!((c.cap.clone(), c.binds.clone()), (Limit::Lanes(2), None));
    }

    #[test]
    fn a_standing_family_word_caps_a_share_but_not_the_seats_own_word() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=6", "flash=1"],
                   "subagent_cap.family_lanes": ["flash=8:split=a/1+b/1"]}),
            vec![seat("a", "flash"), seat("b", "flash")],
        );
        assert_eq!(i.door("a").unwrap().cap, Limit::Lanes(6), "the seat's own word outranks its family");
        let b = i.door("b").unwrap();
        assert_eq!(b.cap, Limit::Lanes(1));
        assert_eq!(b.evidence["family_word"], "family word flash=1");
        assert!(b.source.ends_with("; family word flash=1 caps it"), "{b:?}");
    }

    #[test]
    fn the_next_expiry_is_the_soonest_standing_day_end() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=2:valid_until=1970-01-05", "b=2:valid_until=1970-01-04", "c=1:valid_until=1970-01-01"],
                   "subagent_cap.family_lanes": ["flash=8:valid_until=1970-01-06"]}),
            vec![seat("a", "flash")],
        );
        assert_eq!(i.next_expiry(), Some(4.0 * 86400.0), "1970-01-04 ends at the next UTC midnight");
    }

    #[test]
    fn register_and_catalog_reads_refuse_symlinks_and_preserve_not_found() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("g5-cap-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(read_catalog(&dir.join("absent.json")).unwrap().is_empty());
        let real_cat = dir.join("real-cat.json");
        std::fs::write(&real_cat, r#"{"families":{"claude":{"max_subagents":4}}}"#).unwrap();
        let link_cat = dir.join("seat-catalog.json");
        symlink(&real_cat, &link_cat).unwrap();
        assert!(
            read_catalog(&link_cat).is_err(),
            "read_catalog must refuse symlink"
        );

        let reg_dir = dir.join("seats");
        std::fs::create_dir_all(&reg_dir).unwrap();
        let real_seat = dir.join("real-seat.json");
        std::fs::write(&real_seat, r#"{"family":"claude"}"#).unwrap();
        symlink(&real_seat, reg_dir.join("alpha.json")).unwrap();
        let s = Settings::from_doc(Map::new());
        let seats = read_register(&reg_dir, &s).unwrap();
        assert!(
            seats["alpha"].family.is_err(),
            "read_register must mark symlinked seat record family UNKNOWN"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_register_with_front_skips_duplicate_read_when_same_dir() {
        let dir = std::env::temp_dir().join(format!("fleet-cap-samedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let seats_dir = dir.join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        for i in 0..30 {
            let doc = serde_json::json!({"family": "claude", "pad": "p".repeat(1500)});
            std::fs::write(seats_dir.join(format!("seat-{i:02}.json")), serde_json::to_vec(&doc).unwrap()).unwrap();
        }
        let mut doc = Map::new();
        doc.insert("planner.seats_dir".into(), serde_json::json!("seats"));
        doc.insert("planner.front_seats_dir".into(), serde_json::json!("seats"));
        let s = Settings::from_doc(doc);

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        let b0 = rchar();
        let got = read_register_with_front(&dir, &s).unwrap();
        let delta = rchar().saturating_sub(b0);
        assert_eq!(got.len(), 30);
        // 30 * ~1.5 KiB = ~45 KiB single read; a duplicate second pass would read ~90 KiB.
        assert!(delta < 65_000, "same-dir front read {delta} B (expected single pass < 65 KiB)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_register_stat_cache_hits_when_settled_rereads_on_racy_or_change_and_drops_deleted() {
        let dir = std::env::temp_dir().join(format!("g5-cap-regcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let seats_dir = dir.join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        let pad = "p".repeat(4_000);
        for i in 0..16 {
            let doc = serde_json::json!({"family": "claude", "project": "proj-1", "pad": pad});
            std::fs::write(seats_dir.join(format!("seat-{i:02}.json")), serde_json::to_vec(&doc).unwrap()).unwrap();
        }
        let s = Settings::from_doc(Map::new());
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        // Inside the 2 s racy window, files are NOT cached.
        let racy_now = now + 0.5;
        let _ = read_register_at(&seats_dir, &s, racy_now).unwrap();
        let b0 = rchar();
        let _ = read_register_at(&seats_dir, &s, racy_now).unwrap();
        let racy_delta = rchar().saturating_sub(b0);
        assert!(racy_delta >= 50_000, "racy window must re-read files from disk (got {racy_delta} B)");

        // Once settled (now + 10 s), first pass populates cache and repeated passes read ~0 bytes.
        let settled_now = now + 10.0;
        let first = read_register_at(&seats_dir, &s, settled_now).unwrap();
        assert_eq!(first.len(), 16);
        let b1 = rchar();
        let second = read_register_at(&seats_dir, &s, settled_now).unwrap();
        let cached_delta = rchar().saturating_sub(b1);
        assert_eq!(second.len(), 16);
        assert!(cached_delta < 8_000, "settled repeat pass should hit stat cache (got {cached_delta} B)");

        // Modifying a seat file re-reads it immediately even under settled_now.
        let updated = serde_json::json!({"family": "flash", "project": "proj-2", "pad": "q".repeat(4_100)});
        std::fs::write(seats_dir.join("seat-00.json"), serde_json::to_vec(&updated).unwrap()).unwrap();
        let after_mod = read_register_at(&seats_dir, &s, settled_now).unwrap();
        assert_eq!(after_mod["seat-00"].family.as_deref(), Ok("flash"));
        assert_eq!(after_mod["seat-00"].project.as_deref(), Some("proj-2"));

        // Deleting a seat file removes it from both the result and the cache.
        let gone_path = seats_dir.join("seat-15.json");
        std::fs::remove_file(&gone_path).unwrap();
        let after_del = read_register_at(&seats_dir, &s, settled_now).unwrap();
        assert_eq!(after_del.len(), 15);
        assert!(!after_del.contains_key("seat-15"));
        assert!(!register_file_cache().lock().unwrap().contains_key(&gone_path));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ask_gate_says_its_no_once_per_arm_and_again_after_release() {
        assert!(ask_gate_say("ask-say-seat", "thin"));
        assert!(!ask_gate_say("ask-say-seat", "thin"), "the same no is not said twice");
        assert!(ask_gate_say("ask-say-seat", "gate"), "another arm is another no");
        assert!(!ask_gate_say("ask-say-seat", "gate"));
        ask_gate_unsay("ask-say-seat");
        assert!(ask_gate_say("ask-say-seat", "thin"), "let go and shut again is said again");
    }
}

#[cfg(test)]
mod live_register_tests {
    use super::*;

    #[test]
    fn a_fleet_global_reads_the_live_register_and_no_frozen_record() {
        let global = std::env::temp_dir().join(format!("frozen-records-planner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let (live, old) = (global.join("fleetd-front/seats"), global.join("seats"));
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(live.join("livealone.json"), r#"{"seat":"livealone","family":"alpha"}"#).unwrap();
        std::fs::write(old.join("frozenalone.json"), r#"{"seat":"frozenalone","family":"alpha","session":"other"}"#).unwrap();
        std::fs::write(old.join("instance-ports.json"), "{}").unwrap();
        let s = Settings::load(&global).unwrap();
        let board = read_register_with_front(&global, &s).unwrap();
        assert_eq!(board.keys().collect::<Vec<_>>(), ["livealone"]);
        assert!(register_record(&global, &s, "frozenalone").is_none());
        let _ = std::fs::remove_dir_all(&global);
    }
}
