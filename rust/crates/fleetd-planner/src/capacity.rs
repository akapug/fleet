//! The capacity model: who may run how many lanes, and from what.
//!
//! ONE resolver (`Inputs::door`, gen3 fleetd/hooks/rungs/subagent_cap.py `door_cap` over `qualification_limit_and_source`)
//! answers the cap the spawn door judges a seat at and the bracket its refusal names. Every surface renders it: the door's
//! facts (`facts`, read by the kept TS rule subagent_cap.ts through the resident's held table), `fleet capacity board`'s cap
//! column and `fleet capacity set`'s last line. Gen3 had three readers of one number, and on 12-03 they said 8, "8
//! authorized" and 4 in one minute; here they are one function.
//!
//! The door, in gen3's order:
//! 1. family custody must read unless the seat's own word stands; otherwise FamilyUnknown means an unread cap;
//! 2. a declared qualification (the seat's own word, else its family share; gen3 `declared_width`) is the width: 0 or 1
//!    permits no child; `capacity.one_ceiling` bounds it by a proved share; a standing family word caps it unless the
//!    seat's own word stands;
//! 3. an undeclared seat is unmeasured and judged at its authorization (`Inputs::limit`, gen3 `limit_and_source`): its
//!    share capped by a family word, the pool word, its family's catalog card, the family word, the provider words, else
//!    subagent_cap.default; bounded the same way by a proved share.
//!
//! A layer that cannot read makes the answer a `Raised` with gen3's exception name and text: never a number, and never
//! the next layer's number in its place.
//!
//! A seat's own word stands over its family share, except in priority mode: a non-top split seat's priority share caps it
//! (gen3 familylanes `priority_cap`, subagent_cap `limit_and_source` and `declared_width`).
//!
//! Owed here (named in docs/duty10-planner.md): the S5 measured width, a measured pool qualification, gen3's share source
//! words (familylanes `share_of`), and walls lowering a limit.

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
    /// A gen3 count: -1 (or any negative) is uncapped, as `_word_cap` reads -1.
    fn of(n: i64) -> Limit {
        if n < 0 {
            Limit::Uncapped
        } else {
            Limit::Lanes(n as u64)
        }
    }

    /// The count as gen3's facts carry it: a number, or null for uncapped or unread.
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

/// What a reader raised where gen3's raises: the exception's name (FamilyUnknown for no family custody, OSError for a file
/// that did not read) and its text. The door's facts carry it as `{raised, text}`, which the kept TS rule says as an
/// unread cap (a note, never a refusal).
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

/// The door's answer for one seat (gen3 subagent_cap.py `qualification_limit_and_source` with `door_cap`): the cap it
/// judges at, the bracket its refusal names, the binding share's source when the share is what binds, and the evidence the
/// kept TS rule reads (`subagent_cap.qualification`).
#[derive(Clone, Debug, PartialEq)]
pub struct Door {
    pub cap: Limit,
    pub source: String,
    pub binds: Option<String>,
    /// `{qualified, qualification: {basis, why, ...}, one_ceiling, family_word?, share_bound?, ceiling_word?,
    /// ceiling_until?, ...}`.
    pub evidence: Value,
    /// The authorization (gen3 `limit_and_source`) an unmeasured seat is judged at, as the `subagent_cap.limit` fact.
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
    until: Option<String>,
}

impl Bound {
    /// The door's evidence names it and when it ends, which the spawn rule's refusal repeats.
    fn said_in(&self, evidence: &mut Value) {
        evidence["ceiling_word"] = json!(self.said);
        evidence["ceiling_until"] = json!(self.until);
    }
}

/// What gen3's qualification says of a seat no declaration and no measured pool covers (capacity.qualified over gen3's
/// `unknown` pool answer). Gen5 has no pool measurement yet (the pace module), so every undeclared seat reads it.
const UNMEASURED: &str = "pool measurement UNKNOWN; no fallback: an unread meter is never room";

/// The key a family budget share is declared under (gen3 familylanes.KEY).
const LANES_KEY: &str = "subagent_cap.family_lanes";
const WORDS_KEY: &str = "subagent_cap.by_family";
/// The probe's hard ceiling over a seat's width (task/13679): `seat=N` or `family=N` words the capacity probe writes
/// while its 5-hour rule holds (`premise=capacity-rule-<name>`), each ending by itself at the reset it was judged by
/// (`valid_until` an instant, words.rs `ceilings`) and removed sooner when the reading clears or does not read. Unlike a family word in
/// [`WORDS_KEY`], a ceiling applies even over a seat's own word: the door takes the smaller, and the person's word is
/// never edited, so it counts again by itself when the ceiling goes.
pub const CEILING_KEY: &str = "subagent_cap.ceiling";

/// A seat's share of its family's budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub lanes: u64,
    pub family: String,
    pub source: String,
    /// `override=<who>` on the active family budget, when present (gen3 familylanes `override_of`).
    pub override_by: Option<String>,
    /// A non-top split seat's share in priority mode, which caps its own word (gen3 familylanes `priority_cap`): its source.
    pub priority: Option<String>,
}

/// The family budget share that IS the door's cap (gen3 capboard `_cap_share`): its source, its `override=` and whether
/// it bound the seat's own word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapShare {
    pub source: String,
    pub override_by: Option<String>,
    pub binds: bool,
}

/// One seat as the register records it (gen3 `<fleet global>/seats/<seat>.json`; duty 2 owns it, this is its read).
#[derive(Clone, Debug)]
pub struct Seat {
    pub name: String,
    pub family: Result<String, String>,
    pub project: Option<String>,
    /// `retired` or `archived` when the record says so.
    pub gone: Option<&'static str>,
    /// The record as it read (the plan-pace key and model fields are read from it), None when it did not read.
    pub record: Option<Value>,
}

impl Seat {
    /// A seat the register holds no record for (gen3 capboard.roster_seats reads `{}`): its family is UNKNOWN.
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
    /// The family-lanes derivation's record (familylanes.rs, gen3 family-lanes-derived.json); {} is the typed words alone.
    pub derived: Map<String, Value>,
    /// Which split seats spend now (familylanes.rs `Activity`); None reads every seat unread.
    pub activity: Option<crate::familylanes::Activity>,
    /// The API-credit accounts (`capacity.api_credit_budgets`): a seat whose key is gated answers 0 lanes at every door.
    pub credit: crate::apicredit::Credit,
    /// Measured Antigravity pool room from the agy account meter (`agymeter::room`, distinct logins summed once):
    /// answers antigravity's lane cap in `authorized()` when no explicit word, share or catalog card overrides it.
    pub agy_room: Option<crate::agymeter::RoomReading>,
    shares: BTreeMap<String, Share>,
}

/// Round-scoped records read once by [`Inputs::load_with_shared`] and reused by [`crate::reading::Room::load_with_shared`],
/// avoiding duplicate reads of `even-pace.json` and `agy-usage.json` within the same resident round.
pub(crate) struct SharedRoundReads {
    pub(crate) published_pools: Result<Vec<crate::pools::Pool>, String>,
    pub(crate) publication_stale: Option<String>,
    pub(crate) agy_doc: Result<Option<Value>, String>,
}

impl Inputs {
    pub fn load(root: &Path, now: f64) -> Inputs {
        Self::load_with_shared(root, now).0
    }

    pub(crate) fn load_with_shared(root: &Path, now: f64) -> (Inputs, Option<SharedRoundReads>) {
        let settings = Settings::load(root);
        // Settings that do not read leave every record this answer would find through them unread, naming why: the
        // register and the catalog live where the settings say, so a read under the defaults would be a guess (gen3 reads
        // an unreadable settings.json as no overrides, fleetd/hooks/settings.py:57-65; docs/divergences-pending.md
        // capacity:unread-record-is-unknown).
        let mut shared = None;
        let (clock, register, catalog, pool_words, agy_room) = match &settings {
            Ok(s) => {
                let bound = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
                let max_age = s.number("vendorread.max_age_s").unwrap_or(2400.0);
                let reader = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, now));
                let (published, publication_stale) = match crate::pools::read_publication(&s.path(root, "planner.pace_record"), now, bound, max_age, Some(&reader)) {
                    Ok((pools, stale)) => (Ok(pools), stale),
                    Err(why) => (Err(why), None),
                };
                let pool_words = pool_name_words(s, published.as_deref().unwrap_or_default());
                let agy_doc = crate::agymeter::load(root, s);
                let agy_room = agy_doc
                    .as_ref()
                    .ok()
                    .and_then(|opt| opt.as_ref())
                    .and_then(|doc| crate::agymeter::room_from_doc(doc, s, now));
                shared = Some(SharedRoundReads { published_pools: published, publication_stale, agy_doc });
                (
                    Clock::new(now, Path::new(&s.text("clock.zoneinfo_dir")), &s.text("clock.zone")),
                    read_register_with_gen5(root, s),
                    read_catalog(&s.path(root, "planner.catalog_file")),
                    pool_words,
                    agy_room,
                )
            }
            Err(why) => {
                let why = format!("settings unread ({why})");
                (Clock::utc(now), Err(why.clone()), Err(why), Vec::new(), None)
            }
        };
        let credit = settings.as_ref().map_or_else(|_| crate::apicredit::Credit::default(), |s| crate::apicredit::Credit::load(root, s, now));
        let mut inputs = Inputs::new(clock, settings, register, catalog).with_credit(credit).with_agy_room(agy_room);
        sanitize_register(&mut inputs.register, &inputs.settings, &pool_words);
        // Off, the typed words stand at this shared reader too (gen3 derivation_on: a stored record never keeps enforcing).
        if inputs.settings.as_ref().is_ok_and(crate::familylanes::derivation_on) {
            inputs.derived = crate::familylanes::derived_record(root);
        }
        inputs.shares = inputs.compute_shares();
        (inputs, shared)
    }

    pub fn new(
        clock: Clock,
        settings: Result<Settings, String>,
        mut register: Result<BTreeMap<String, Seat>, String>,
        catalog: Result<BTreeMap<String, Option<i64>>, String>,
    ) -> Inputs {
        let pool_words = settings.as_ref().map_or_else(|_| Vec::new(), |s| pool_name_words(s, &[]));
        sanitize_register(&mut register, &settings, &pool_words);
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
            derived: Map::new(),
            activity: None,
            credit: crate::apicredit::Credit::default(),
            agy_room: None,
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

    /// These inputs with the API-credit accounts `credit` read (`Inputs::load` reads them from the ledger).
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

    /// These inputs with `activity` read: a budget concentrates on the split seats spending it (gen3 familylanes `_idle`).
    pub fn with_activity(mut self, activity: crate::familylanes::Activity) -> Inputs {
        self.activity = Some(activity);
        self.shares = self.compute_shares();
        self
    }

    /// The instant the next standing word, ceiling or budget ends (its `valid_until`), or None: what a held answer must be
    /// recomputed at, since nothing else moves then.
    pub fn next_expiry(&self) -> Option<f64> {
        let words = self.words.values().chain(self.ceilings.values()).filter_map(|w| w.ends);
        let budgets = self.budgets.values().filter_map(|b| self.clock.day_end(b.valid_until.as_deref()?));
        words
            .chain(budgets)
            .filter(|end| *end > self.clock.now)
            .min_by(f64::total_cmp)
    }

    /// Each active budget's members (its split, then every register seat of its family at weight 1, less the seats the
    /// register proves gone), shared by largest remainder (gen3 familylanes `_budgets`).
    fn compute_shares(&self) -> BTreeMap<String, Share> {
        let mut out = BTreeMap::new();
        for (_, f) in self.fams() {
            let (Some(n), State::Active) = (f.budget, f.state) else {
                continue;
            };
            let b = &f;
            let entry = f.derived.clone().unwrap_or_default();
            let said = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("None").to_owned();
            let mut how = match (&f.override_by, f.source, &f.basis) {
                (Some(who), _, _) => format!("override by {who}"),
                (None, "derived", _) => format!("derived {}", said("basis")),
                (None, "plan", _) => format!("plan constant {}", said("basis")),
                (None, "kept", _) => format!("kept: its pool reads UNKNOWN ({})", said("why")),
                (None, _, Some(basis)) => format!("basis {basis}"),
                (None, _, None) => "the typed word".into(),
            };
            if f.priority.mode == "priority" {
                how += &format!("; PRIORITY ({}): the lanes go to {} for {}", f.priority.why,
                                f.priority.seat.as_deref().unwrap_or("None"), f.priority.row.as_deref().unwrap_or("None"));
            }
            if !f.idle.is_empty() {
                how += &format!("; {}", f.among());
            }
            let pr = &f.priority;
            for (seat, lanes) in f.shares.clone() {
                let capped = (pr.mode == "priority" && pr.seat.as_deref() != Some(seat.as_str())).then(|| format!(
                    "family budget {}={n} PRIORITY share ({}; the lanes go to {} for {}) {}", b.family, pr.why,
                    pr.seat.as_deref().unwrap_or("None"), pr.row.as_deref().unwrap_or("None"), f.among()));
                out.entry(seat).or_insert(Share {
                    lanes,
                    family: b.family.clone(),
                    source: format!("family {} share {lanes} of {n} lanes ({how})", b.family),
                    override_by: b.override_by.clone(),
                    priority: capped,
                });
            }
        }
        out
    }

    /// Every standing budget as the door enforces it (familylanes.rs: the derivation applied, who gets the lanes).
    pub fn fams(&self) -> BTreeMap<String, crate::familylanes::Fam> {
        crate::familylanes::fams(self, &self.derived)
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

    /// The family share that IS the door's cap for `seat` (gen3 capboard `_cap_share`): None when no share names the
    /// seat or the door enforces something else.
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

    /// The seat's family custody (gen3 subagent_cap `_family`): its record's family, or FamilyUnknown with gen3's words.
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

    /// The seat's own standing word's count (gen3 `_word_cap`), or None.
    fn own_word(&self, seat: &str) -> Option<i64> {
        self.words.get(seat).and_then(CapWord::standing)
    }

    /// gen3 familylanes `priority_cap` over the seat's own word `own`: (lanes, source) when a non-top seat's priority share
    /// is below the word (or the word is uncapped), else None.
    fn priority_cap(&self, seat: &str, own: i64) -> Option<(u64, String)> {
        let sh = self.share(seat)?;
        let said = sh.priority.as_ref().filter(|_| own < 0 || (sh.lanes as i64) < own)?;
        Some((sh.lanes, format!("{said} caps seat word {seat}={own}")))
    }

    /// The lowest standing word over the seat's family and the budget whose split names it (gen3 subagent_cap
    /// `family_ceiling` over capwords.family_ceiling): an expired word caps nothing, -1 no ceiling, the seat's own word and
    /// the pool word are not a family's.
    fn ceiling(&self, seat: &str, family: Option<&str>) -> Option<(u64, String)> {
        let budget = self.share(seat).map(|s| s.family.as_str());
        [family, budget]
            .into_iter()
            .flatten()
            .filter(|n| *n != seat && *n != "pool")
            .filter_map(|n| self.words.get(n))
            .filter_map(|w| w.standing().filter(|c| *c >= 0).map(|c| (c as u64, w)))
            .min_by_key(|(c, _)| *c)
            .map(|(c, w)| (c, format!("family word {}={c}", w.name)))
    }

    /// The lowest standing hard ceiling over `seat` or its family (task/13679, [`CEILING_KEY`]), when it is under `cap`: its
    /// count, how a source names it, and when it ends. A ceiling is the probe's, not a person's width: it bounds the standing
    /// word and never rewrites it, so the person's count answers again by itself the moment the ceiling ends.
    fn ceiling_under(&self, seat: &str, family: Option<&str>, cap: &Limit) -> Option<Bound> {
        std::iter::once(seat)
            .chain(family)
            .filter_map(|name| self.ceilings.get(name))
            .filter_map(|w| w.standing().filter(|n| *n >= 0).map(|n| (n as u64, w)))
            .min_by_key(|(n, _)| *n)
            .filter(|(n, _)| cap.lanes_over(*n))
            .map(|(n, w)| Bound { lanes: n, said: format!("ceiling {}={n}", w.name), until: w.ends.map(crate::clock::utc_stamp) })
    }

    /// The authorization (gen3 subagent_cap `limit_and_source`): the seat's own word, else its family share capped by a
    /// standing family word, else (custody must read) the pool word, its family's catalog card, the family word, the
    /// provider words, and the default lane cap. Sources are gen3's words (`seat word <seat>=`, ...). A hard ceiling bounds
    /// it here, for every reader of it: the spawn rule judges an unmeasured seat at this answer, not at the door's.
    pub fn limit(&self, seat: &str) -> Result<Cap, Raised> {
        self.bounded_limit(seat).map(|(cap, _)| cap)
    }

    fn bounded_limit(&self, seat: &str) -> Result<(Cap, Option<Bound>), Raised> {
        let cap = self.authorized(seat)?;
        if let Some(why) = self.credit_gate(seat) {
            return Ok((Cap { limit: Limit::Lanes(0), source: format!("{why}; it caps {}", cap.source) }, None));
        }
        let bound = self.ceiling_under(seat, self.seat_family(seat).ok().as_deref(), &cap.limit);
        Ok(match bound {
            Some(b) => (Cap { limit: Limit::Lanes(b.lanes), source: format!("{} caps {}", b.said, cap.source) }, Some(b)),
            None => (cap, None),
        })
    }

    fn authorized(&self, seat: &str) -> Result<Cap, Raised> {
        let s = self
            .settings
            .as_ref()
            .map_err(|why| Raised::os(format!("the settings did not read: {why}")))?;
        if let Some(own) = self.own_word(seat) {
            return Ok(match self.priority_cap(seat, own) {
                Some((lanes, source)) => Cap { limit: Limit::Lanes(lanes), source },
                None => Cap { limit: Limit::of(own), source: format!("seat word {seat}=") },
            });
        }
        let family = self.seat_family(seat);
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
        if let Some(cap) = word(&family, format!("family word {family}=")) {
            return Ok(cap);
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

    /// The width a seat's own by_family word stands for at the spawn door (gen3 subagent_cap `declared_width`): a plain
    /// count is itself, and -1 (uncapped) declares `subagent_cap.declared_uncapped_width` when no pool meter reads (gen5
    /// has none). THE one reading of an uncapped word: the door's qualification and `capacity set`'s answer both call it,
    /// so the verb never says "uncapped" where the door admits at a width (task/13666). None when the declared width
    /// setting does not read as a count.
    pub fn word_width(&self, s: &Settings, n: i64) -> Option<u64> {
        if n < 0 {
            s.get("subagent_cap.declared_uncapped_width").as_u64()
        } else {
            Some(n as u64)
        }
    }

    /// The seat's declared plan qualification (gen3 subagent_cap `declared_width`): its own word, else its family share,
    /// as gen3's qualification dict; None when neither declares it. -1 declares subagent_cap.declared_uncapped_width.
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
            Some(n) if self.priority_cap(seat, n).is_some() => self.priority_cap(seat, n).map(|(lanes, said)| {
                let q = plan(lanes, LANES_KEY, format!("setting {LANES_KEY}: {said}"), "a pace-tight family's priority share caps the seat's own word");
                (lanes, q)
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

    /// THE resolver: the door's answer for `seat` (gen3 `door_cap` over `qualification_limit_and_source`). A declared
    /// qualification of 0 or 1 permits no child; above that the width is the count (no S5 proxy evidence in gen5 yet).
    /// With `capacity.one_ceiling` on, a proved share bounds the width; a standing family word caps it unless the seat's own
    /// word stands. An undeclared seat is unmeasured and judged at its authorization (`limit`), bounded the same way.
    /// A seat whose API-credit key is gated (crate::apicredit) answers 0 lanes whatever its width, the reason in its source
    /// and its evidence's `api_credit`.
    pub fn door(&self, seat: &str) -> Result<Door, Raised> {
        let mut door = self.width_door(seat)?;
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

    fn width_door(&self, seat: &str) -> Result<Door, Raised> {
        let s = self
            .settings
            .as_ref()
            .map_err(|why| Raised::os(format!("the settings did not read: {why}")))?;
        // The seat's own word is keyed by its name, so reading it needs no family custody (gen3 subagent_cap
        // `limit_and_source` reads it first; gen3 cli_capacity_board.rs `door_cap_bound` takes the family as optional).
        // A proxy seat's register family is its own name, which the record-family refusal rightly rejects
        // (`family_names_the_seat`), so the door must not hang the owner's word for it on that custody (12-14: both
        // OpenCode Go proxy seats on the hub, worded 6 and 0, read "cap unread"). Every other layer still requires custody.
        let family = match self.seat_family(seat) {
            Ok(f) => Some(f),
            Err(_) if self.own_word(seat).is_some() => None,
            Err(raised) => return Err(raised),
        };
        let one_ceiling = s.get("capacity.one_ceiling") == Value::Bool(true);
        let share = self.share(seat).filter(|_| one_ceiling);
        let (limit, limit_bound) = match self.bounded_limit(seat) {
            Ok((cap, bound)) => (Ok(cap), bound),
            Err(raised) => (Err(raised), None),
        };
        let Some((count, q)) = self.declared(s, seat, family.as_deref()) else {
            let q = json!({"basis": "unmeasured", "source": null, "why": UNMEASURED});
            // An authorization that did not read leaves the door UNKNOWN with its reason (gen3 `door_cap` raises it); the
            // qualification itself still read as unmeasured, which is what the fact says.
            let (cap, source, binds) = match &limit {
                Ok(a) => {
                    let (cap, said, binds) = bind_share(a.limit.clone(), a.source.clone(), share);
                    (cap, format!("limit_of: {said}; qualification unmeasured: {UNMEASURED}"), binds)
                }
                Err(raised) => (Limit::Unknown, raised.text.clone(), None),
            };
            let mut evidence = json!({"qualified": null, "qualification": q, "one_ceiling": one_ceiling});
            // Gen3's unmeasured evidence names a standing family word over an unread width (`_worded`: an unread width
            // takes the word), unless the seat's own word stands.
            if let (None, Some((_, said))) = (self.own_word(seat), self.ceiling(seat, family.as_deref())) {
                evidence["family_word"] = json!(said);
            }
            // The authorization already stands under the hard ceiling: the evidence names it unless the share is lower still.
            if let (Some(b), None) = (&limit_bound, &binds) {
                b.said_in(&mut evidence);
            }
            return Ok(Door {
                cap,
                source,
                binds,
                evidence,
                limit,
            });
        };
        let width = if count <= 1 { 0 } else { count };
        let (mut cap, _, binds) = bind_share(Limit::Lanes(width), String::new(), share);
        let mut evidence = json!({"qualified": count, "qualification": q.clone(), "cap": null, "one_ceiling": one_ceiling,
            "width_evidence": {"width": width, "state": "UNKNOWN", "why": "no seat proxy-log width follower in fleet 0.1 yet"}});
        let mut source = format!("qualified {count} (plan: {})", q["why"].as_str().unwrap_or_default());
        let worded = match (self.own_word(seat), self.ceiling(seat, family.as_deref())) {
            (None, Some((c, said))) if cap.lanes_over(c) => Some((c, said)),
            _ => None,
        };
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
        // A hard ceiling bounds every answer, the seat's own word included (task/13679).
        let bound = self.ceiling_under(seat, family.as_deref(), &cap);
        if let Some(b) = &bound {
            cap = Limit::Lanes(b.lanes);
            b.said_in(&mut evidence);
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
    fn lanes_over(&self, c: u64) -> bool {
        match self {
            Limit::Lanes(n) => *n > c,
            Limit::Uncapped => true,
            Limit::Unknown => false,
        }
    }
}

/// An unreadable `subagent_cap.default` reads one lane (gen3 subagent_cap.ONE_LANE, owner 11-27 16:41Z: "the default lane
/// cap is 1").
const ONE_LANE: u64 = 1;

/// The one ceiling (gen3 subagent_cap `bind_share` over `bounded`): nothing above a proved share, and an uncapped limit
/// takes it. -> (limit, source, binds): when the share is what lowered it, a source naming it and the share's own source.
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

/// The register the capacity reading uses: gen3's `planner.seats_dir` with duty 2's gen5 records
/// (`planner.gen5_seats_dir`) read over it, so a seat gen5 alone records is on the board and a seat in both reads its gen5
/// record. An absent gen5 dir adds nothing; an unreadable one is the whole register's error, as the gen3 dir's is.
pub fn read_register_with_gen5(root: &Path, s: &Settings) -> Result<BTreeMap<String, Seat>, String> {
    let mut out = BTreeMap::new();
    for dir in register_dirs(root, s).iter().rev() {
        out.extend(read_register(dir, s)?);
    }
    Ok(out)
}

/// The folders the register is in, the one whose record of a seat wins first (gen3 fleetd/seats `record_dirs`): duty 2's
/// (`planner.gen5_seats_dir`), then gen3's (`planner.seats_dir`); one folder once.
pub(crate) fn register_dirs(root: &Path, s: &Settings) -> Vec<PathBuf> {
    let base = s.path(root, "planner.seats_dir");
    let gen5 = Some(s.text("planner.gen5_seats_dir")).filter(|d| !d.is_empty()).map(|d| root.join(d)).filter(|d| !same_dir(&base, d));
    gen5.into_iter().chain([base]).collect()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.is_dir() && mb.is_dir() && ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    false
}

const REGISTER_CACHE_CAP: usize = 1024;
const REGISTER_RACY_S: f64 = 2.0;

#[derive(Clone, Copy, PartialEq, Eq)]
struct RegisterFileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mode: u32,
    mtime_ns: i128,
    ctime_ns: i128,
}

type RegisterFileCache = HashMap<PathBuf, (RegisterFileStamp, Arc<Value>)>;

static REGISTER_FILE_CACHE: OnceLock<Mutex<RegisterFileCache>> = OnceLock::new();

fn register_file_cache() -> &'static Mutex<RegisterFileCache> {
    REGISTER_FILE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_file_stat(path: &Path, now_s: f64) -> Option<(RegisterFileStamp, bool)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        if !m.is_file() {
            return None;
        }
        let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
        let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
        let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
            .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
        let settled = now_s - changed >= REGISTER_RACY_S;
        Some((
            RegisterFileStamp { dev: m.dev(), ino: m.ino(), len: m.len(), mode: m.mode(), mtime_ns, ctime_ns },
            settled,
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, now_s);
        None
    }
}

fn read_register_doc_cached(path: &Path, now_s: f64) -> Result<Arc<Value>, String> {
    let before = register_file_stat(path, now_s);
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
                    if register_file_stat(path, now_s).is_some_and(|(after, settled)| settled && after == stamp) {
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
/// One folder of the two the register is in: a reader of the fleet's seats wants `read_register_with_gen5`.
/// Uses a bounded (1024-entry) stat-validated per-file cache with a 2 s racy-write settle guard so unchanged seat JSON
/// files are not re-read on every 10 s planner round.
pub(crate) fn read_register(dir: &Path, s: &Settings) -> Result<BTreeMap<String, Seat>, String> {
    let now_s = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    read_register_at(dir, s, now_s)
}

fn read_register_at(dir: &Path, s: &Settings, now_s: f64) -> Result<BTreeMap<String, Seat>, String> {
    // An absent register holds no seat (gen3 seatwho.seat_record of a missing file is None): every seat reads "no record".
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

/// Gen3 subagent_cap `_agy_record_family`: the recipe names the program `agy`, not the capacity family
/// `antigravity`. Only a vendor record with neither CLI nor provider can fall back to its command or model.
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
    let row = fleetd_seats::recipe::family_of(rec).filter(|row| row.cli == Some(cli))?;
    Some(crate::modes::family_word(row.name, s)).filter(|f| words::is_name(f))
}

fn known_family_word(s: &Settings, word: &str) -> bool {
    s.words("capacity.provider_families").iter().any(|w| {
        w.split_once('=').is_some_and(|(prov, fam)| {
            prov.trim().eq_ignore_ascii_case(word) || fam.trim().eq_ignore_ascii_case(word)
        })
    })
}

/// Rendered pool names only, never a word known as a provider or family (gen3 cli_capacity_board.rs `pool_name_words`).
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

/// Refuse mislabelled recorded family fields (seat's own name, rendered pool name, literal UNKNOWN, or unproven peer seat)
/// while keeping canonical families and native-harness fallback intact (gen3 a1c077090c63 / b6113468d7).
fn sanitize_register(
    register: &mut Result<BTreeMap<String, Seat>, String>,
    settings: &Result<Settings, String>,
    pool_words: &[String],
) {
    let (Ok(seats), Ok(s)) = (register.as_mut(), settings.as_ref()) else { return };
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


/// The seat catalog's per-family `max_subagents` (gen3 `<fleet global>/seat-catalog.json` `families`). An absent catalog
/// names no card; one that does not read, or a card that is not a count of 0 or more, is UNKNOWN (gen3 `_card_cap`).
pub fn read_catalog(path: &Path) -> Result<BTreeMap<String, Option<i64>>, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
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

    // Expected sources are gen3's words: blackbox/10-planner-capacity-creds/door/expected.json (gen3 1315f4a6, fab
    // job_73ec85417979ac7b959ab4ee) for the seat word, family word and default; fleetd/hooks/rungs/subagent_cap.py:221-259
    // for the provider word.
    #[test]
    fn the_authorization_answers_in_gen3s_order_and_words() {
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
    fn a_declared_width_of_one_permits_no_child_and_an_undeclared_seat_is_unmeasured() {
        let i = inputs(
            json!({"subagent_cap.by_family": ["a=1", "b=3"]}),
            vec![seat("a", "flash"), seat("b", "flash"), seat("c", "claude")],
        );
        let a = i.door("a").unwrap();
        assert_eq!(a.cap, Limit::Lanes(0), "gen3: qualified 0/1 permits no child");
        assert_eq!(a.source, "qualified 1 (plan: the seat's declared width in settings)");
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

    /// task/13679: a hard ceiling takes the smaller of itself and the seat's own word, and never edits the word:
    /// with the ceiling gone the person's count answers again. RED BEFORE (8c34ebad23): no ceiling list existed.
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

    /// 12-15, task/13679: the spawn rule judges an unmeasured seat at the `subagent_cap.limit` fact and the board prints the
    /// door, so a ceiling bounds both, and every other reader of `limit` (slot memos, the dispatch budget).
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
        // Unbounded, -1 declares the shipped default width (gen3 defaults.d/subagent-cap.json: 12).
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
    fn read_register_with_gen5_skips_duplicate_read_when_same_dir() {
        let dir = std::env::temp_dir().join(format!("g5-cap-samedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let seats_dir = dir.join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        for i in 0..30 {
            let doc = serde_json::json!({"family": "claude", "pad": "p".repeat(1500)});
            std::fs::write(seats_dir.join(format!("seat-{i:02}.json")), serde_json::to_vec(&doc).unwrap()).unwrap();
        }
        let mut doc = Map::new();
        doc.insert("planner.seats_dir".into(), serde_json::json!("seats"));
        doc.insert("planner.gen5_seats_dir".into(), serde_json::json!("seats"));
        let s = Settings::from_doc(doc);

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        let b0 = rchar();
        let got = read_register_with_gen5(&dir, &s).unwrap();
        let delta = rchar().saturating_sub(b0);
        assert_eq!(got.len(), 30);
        // 30 * ~1.5 KiB = ~45 KiB single read; a duplicate second pass would read ~90 KiB.
        assert!(delta < 65_000, "same-dir gen5 read {delta} B (expected single pass < 65 KiB)");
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
}
