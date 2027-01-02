//! The page data: how a page's read is built, kept for the next front and seeded
//! from the last one's kept reads, and the readers bound to the console's own pages.
use super::*;

impl Console {
    /// A page's data: live Chat, Health, Home, Work, Seats, Team, Roster, and bound resident readers, every other page from backing reads.
    pub(super) fn read_data(&self, page: &Page, arg: &str, query: &Map<String, Value>) -> PageData {
        self.read_data_tracking(page, arg, query, None)
    }

    pub(super) fn read_data_tracking(
        &self, page: &Page, arg: &str, query: &Map<String, Value>, inline_cold: Option<&std::cell::Cell<bool>>,
    ) -> PageData {
        // A stale held seat read is refilled off the request on the fill pool, as the "seats" page's own stale draw
        // is (`spawn_background_fill` for page "seats", key "seats").
        let refill = |claim: u64| {
            if let Some(seats) = crate::registry::page_by_key("seats") {
                self.spawn_background_fill(seats, "seats".to_owned(), claim, String::new(), Map::new());
            } else {
                self.cache.cancel_fill("seats", claim);
            }
        };
        let embed_refill = |key: &'static str, claim: u64, seats: Option<Held>| {
            submit_embed_fill(
                &self.fills, key, self.store.clone(), self.live.clone(), self.seat_walk.clone(),
                Arc::clone(&self.cache), Arc::clone(&self.metrics), seats, claim,
            );
        };
        let settings = self.effective_settings();
        read_page_data(
            &self.store, &settings,
            self.chat.as_deref(), self.decisions.as_deref(),
            self.front_health.as_deref(), &self.metrics,
            self.seat_walk.as_deref(), self.tasks.as_ref(), self.due_truth.as_ref(), self.task_health.as_ref(),
            self.child_census.as_deref(), self.roster_sources.as_deref(), &self.live,
            &self.cache, &embed_refill, Some(&refill), inline_cold,
            page, arg, query,
        )
    }

    pub fn board(&self, name: &str) -> Result<Value, String> {
        if name == "opens" {
            let now = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
            return crate::page_opens::read(&self.page_opens_path(), now, &crate::render::display_zone(&self.settings));
        }
        let page = match name {
            "health" => crate::registry::page_by_key(name).ok_or("the health page is not in the registry")?,
            _ => return Err(format!("no board is named {name}; it is health or opens")),
        };
        let held = self.cache.get(page.key, self.settings.effective_ttl_s(page.key, false)).map(|(data, _)| data);
        let mut data = held.unwrap_or_else(|| {
            let read = Held::from(self.read_data(page, "", &Map::new()));
            if self.settings.page_ttl_s(page.key) > 0.0 { self.cache.put(page.key.to_owned(), read.clone()); }
            read
        });
        data.facts.remove("status");
        serde_json::from_slice(&render_json_envelope(page, &data)).map_err(|e| format!("its JSON did not encode: {e}"))
    }

    /// What the voice reads of this console, for `ChatPage::bind_voice_lookups`.
    pub fn voice_lookups(&self) -> crate::VoiceLookups {
        let cache = Arc::clone(&self.cache);
        crate::VoiceLookups {
            agents: Some(Arc::new(move || cache.held("seats").map(|(held, age_s)| (crate::pages_people_trace::seen(&held), age_s)))),
            cards: self.decisions.clone().map(|cards| cards as Arc<dyn crate::voice::front::VoiceCards>),
            ..Default::default()
        }
    }

    /// The page's own read the dots pass may look at instead of building one of its own, or `None` where there
    /// is none to look at.
    ///
    /// A read of the last front's is no answer however fresh: `warm_on_start` seeds the page from the kept read
    /// and then fills this front's own, and the seed is told apart by `kept_at`, which only the kept page
    /// carries. So is a read older than two of the pass's own looks: the signs never stand frozen past that,
    /// whoever is watching. Where nothing of this front's stands, the pass builds: a page never read is not a
    /// page nobody watches, and the first look is what warms it.
    fn dots_reuse(&self) -> Option<Held> {
        let opened = self
            .metrics
            .page_open_age_s("seats")
            .is_none_or(|age| age > self.settings.seats_ttl_s * DRAWN_WITHIN_MULTIPLIER);
        if !opened {
            return None;
        }
        let age = self.cache.held("seats")?.1;
        let too_old = age as f64 > fleetd_seats::seatdots::LOOK_S * DOTS_READ_MAX_LOOKS;
        if too_old {
            return None;
        }
        let (held, gen) = match self.cache.lookup("seats", f64::MAX) {
            CacheLookup::Fresh(held, gen) => (held, gen),
            CacheLookup::Stale { data, generation, .. } => (data, generation),
            CacheLookup::Miss => return None,
        };
        // The same two gates read_seats_for_dots asks of a read it serves (http/fills.rs): never a last
        // front's kept page, and never the read this pass served last time (its own pre-remedy read).
        if held.facts.contains_key("kept_at") || gen == self.last_dots_gen.load(Ordering::Acquire) {
            return None;
        }
        self.last_dots_gen.store(gen, Ordering::Release);
        Some(held)
    }

    /// Every seat's signs as the Agents page draws them, for the dots pass (`fleetd_seats::seatdots`):
    /// the SAME whole read ([`read_seats_unified`]) that `/seats` and [`Self::seat_check`] read.
    ///
    /// Waits for any in-flight warm/SWR `"seats"` fill (such as [`Self::warm_on_start`] right after
    /// startup) instead of competing with it, and reuses a fresh live cached read newer than the last
    /// generation this watcher saw (never a prior front's `kept_at` snapshot, and never re-serving
    /// its own pre-remedy read on an immediate post-remedy re-check).
    pub fn seat_dots(&self) -> Result<Vec<fleetd_seats::seatdots::SeatDots>, String> {
        if let Some(held) = self.dots_reuse() {
            return crate::seat_card::dots_of(&held);
        }
        let data = self.read_seats_for_dots()?;
        crate::seat_card::dots_of(&data)
    }

    pub fn seat_check(&self, seat: &str) -> serde_json::Value {
        let Some(page) = page_by_key("seats") else {
            return serde_json::json!({"state": "unknown", "why": "the seats page is not registered"});
        };
        let mut data = self.read_data(page, "", &Map::new());
        crate::signed::hide_said(&mut data);
        if seat.is_empty() {
            if data.state != "ok" {
                let why = data.sources.iter().find_map(|s| s.why.clone()).unwrap_or_else(|| "not read".to_owned());
                let state = if data.state.is_empty() { "unread".to_owned() } else { data.state.clone() };
                return serde_json::json!({"state": state, "why": why});
            }
            let seats: Vec<serde_json::Value> = data
                .facts
                .get("records")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("seat").and_then(Value::as_str))
                .map(|name| crate::roster::seat_check_doc(&data, name))
                .collect();
            return serde_json::json!({"state": "ok", "seats": seats});
        }
        crate::roster::seat_check_doc(&data, seat)
    }

    /// `fleet seat land-rate <seat>`'s reader: the seat's land share over the window, from the ledger Landed reads
    /// ([`crate::land_share::seat_doc`]), the same share the seat card draws. Bound into duty 2 by the front, as
    /// [`Self::seat_check`] is.
    pub fn seat_land_share(&self, seat: &str) -> serde_json::Value {
        crate::land_share::seat_doc(&self.store, seat)
    }

    /// Pre-warm the shared seat-records cache off-request when `console.warm_on_start` is enabled
    /// and a seat walk is bound, so the first `/team` or `/seats` request answers warm.
    pub fn warm_on_start(&self) {
        if !self.settings.warm_on_start {
            return;
        }
        // The first read of the landing log takes minutes on a long one, and a new front comes with every version: it
        // starts with the front, not with the first page somebody opens.
        let global = self.store.global_dir();
        let _ = self.fills.submit(Box::new(move || { let _ = crate::engine_lands::read(&global); }));
        // The first draw has its number.
        self.renew_unread();
        let _ = self.board_cache.beside(self.live.op.as_ref(), self.settings.effective_ttl_s("seats", false));
        // /landed waits on the watch over the landing logs, a minute or more after a start: nobody waits for it.
        self.seed_landed();
        self.seed_home();
        if self.seat_walk.is_none() || self.settings.seats_ttl_s <= 0.0 {
            return;
        }
        if self.cache.get("seats", self.settings.seats_ttl_s).is_some() {
            return;
        }
        let (store, settings, seat_walk, cache) = (self.store.clone(), self.settings.clone(), self.seat_walk.clone(), Arc::clone(&self.cache));
        let (child_census, roster_sources) = (self.child_census.clone(), self.roster_sources.clone());
        // Every page that draws the agents answers from the last front's read, dated as read then, while this one reads.
        if let Some((last, at)) = kept_page(&store, KEPT_SEATS, KEPT_SEATS_MAX_AGE_S) {
            cache.put("seats".into(), last);
            if let Some(claim) = cache.claim_dated("seats", UtcTimestamp::from_unix_parts(at as i64, 0)) {
                submit_seats_fill(&self.fills, store, seat_walk, child_census, roster_sources, cache, Arc::clone(&self.metrics), claim);
            }
            return;
        }
        let _ = self.fills.submit(Box::new(move || {
            let _ = held_seats(&cache, &settings, &store, seat_walk.as_deref(), child_census.as_deref(), roster_sources.as_deref(), None);
        }));
    }

    /// A new front's first Home is the last front's, dated as read then, with this release's own facts; the tiles that
    /// can wait for the person are still read on the draw (home_work::fresh_tiles). The read behind it replaces it.
    fn seed_home(&self) {
        let Some(page) = page_by_key("home") else { return };
        if self.settings.effective_ttl_s(page.key, false) <= 0.0 { return; }
        let Some((mut data, at)) = kept_page(&self.store, KEPT_HOME, KEPT_SEATS_MAX_AGE_S) else { return };
        crate::home_work::own_facts(&self.store, &mut data.facts);
        if let Some(claim) = self.cache.seed(page.key, data, UtcTimestamp::from_unix_parts(at as i64, 0)) {
            self.spawn_background_fill(page, page.key.to_owned(), claim, String::new(), Map::new());
        }
    }

    /// Where nothing of /landed is held, hold the last whole read of it (the last front's kept file, or this
    /// release's own held read) and read it anew behind the page. With neither, nothing is held and the draw reads for itself.
    pub(super) fn seed_landed(&self) {
        let Some(page) = page_by_key("landed") else { return };
        if self.settings.page_ttl_s(page.key) <= 0.0 || !self.cache.needs_seed(page.key) { return; }
        let (data, at) = match kept_page(&self.store, KEPT_LANDED, KEPT_LANDED_MAX_AGE_S) {
            Some((data, at)) => (data, Some(UtcTimestamp::from_unix_parts(at as i64, 0))),
            None => match self.cache.get(page.key, self.settings.page_ttl_s(page.key)) {
                Some((data, _)) => (data.into_inner(), None),
                None => return,
            },
        };
        let at = at.flatten();
        if let Some(claim) = self.cache.seed(page.key, data, at) {
            self.spawn_background_fill(page, page.key.to_owned(), claim, String::new(), Map::new());
        }
    }
}

/// Project `seats.facts["records"]` down to the fields [`crate::health_page`]
/// and `/health?format=json` consumers read (`seat`, `state`, `status`, `reason`, `notary`, `claims`).
/// Keeps `/health` HTML identical and preserves each seat's live state reason while dropping ~750 KB
/// of per-seat `traits`/`dots`/`launch_env`/`processes`/`mood` from `/health?format=json`.
pub(crate) fn project_health_ops_records(records: &Value) -> Value {
    let Some(arr) = records.as_array() else {
        return records.clone();
    };
    let slim: Vec<Value> = arr
        .iter()
        .map(|row| {
            let Some(obj) = row.as_object() else {
                return row.clone();
            };
            let mut out = Map::new();
            for k in ["seat", "state", "status", "reason", "notary", "claims"] {
                if let Some(v) = obj.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
            Value::Object(out)
        })
        .collect();
    Value::Array(slim)
}

/// fleetd's health as /health and Home both say it: the front's gauges, the seats still on an old Orca daemon,
/// and the daily keyed-post durability audit.
#[allow(clippy::too_many_arguments)]
fn read_front_health(
    store: &BackingStore, settings: &ConsoleSettings, gauges: Option<&dyn FrontHealth>, metrics: &PageMetrics,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>, cache: &PageCache, refill: Option<&EmbedRefill<'_>>,
    held_ttl_s: f64, seats: Option<Held>, cold: Option<&std::cell::Cell<bool>>,
) -> PageData {
    let mut page = crate::health::read(gauges, metrics, settings);
    let report = seat_walk.map(|walk| held_old_orca_daemons(cache, held_ttl_s, store, walk, refill, seats, cold));
    if let Some(report) = report.filter(|r| !r.is_null()) {
        crate::health::attach_old_orca_daemons(&mut page, report);
    }
    let key_audit = crate::health::read_chat_key_audit(store.root(), crate::cache::now_unix_s());
    crate::health::attach_chat_key_audit(&mut page, key_audit);
    page
}

pub(super) fn chat_data((status, data): (u16, Value)) -> PageData {
    let mut facts = data.as_object().cloned().unwrap_or_default();
    facts.insert("status".into(), Value::from(status));
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_page_data(
    store: &BackingStore, settings: &ConsoleSettings,
    chat: Option<&ChatPage>, decisions: Option<&DecisionStore>, front_health: Option<&dyn FrontHealth>,
    metrics: &PageMetrics, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    tasks: Option<&crate::home_work::TaskRows>,
    due_truth: Option<&crate::home_work::TaskRows>,
    task_health: Option<&crate::home_work::TaskHealth>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    live: &crate::live::LiveSources, cache: &PageCache, embed_refill: &EmbedRefill<'_>, refill: Option<&SeatsRefill<'_>>,
    inline_cold: Option<&std::cell::Cell<bool>>,
    page: &Page, arg: &str, query: &Map<String, Value>,
) -> PageData {
    match page.key {
        "activity" => {
            let mut data = crate::activity_page::read(chat, &store.global_path(""), store.root());
            let (held, fresh) = match cache.lookup("seats", settings.seats_ttl_s) {
                // A last front's kept read is put in the cache at the start under a new fill time: "kept_at" says it is old.
                crate::cache::CacheLookup::Fresh(held, _) => { let fresh = !held.facts.contains_key("kept_at"); (Some(held), fresh) }
                crate::cache::CacheLookup::Stale { data, claim, .. } => {
                    if let Some(claim) = claim {
                        match refill { Some(spawn) => spawn(claim), None => cache.cancel_fill("seats", claim) }
                    }
                    (Some(data), false)
                }
                crate::cache::CacheLookup::Miss => (None, false),
            };
            let seats = held.or_else(|| (seat_walk.is_none() && store.root().join("seats").is_dir())
                .then(|| held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill)));
            if let Some(seats) = seats {
                crate::activity_page::overlay_live_seats(&mut data, &seats, fresh);
                if let Some(at) = seats.facts.get("kept_at") { data.facts.insert("kept_at".into(), at.clone()); }
            }
            data
        }
        "home" => {
            let front = read_front_health(store, settings, front_health, metrics, seat_walk, cache, None, settings.seats_ttl_s, None, None);
            let data = crate::home_work::read_home(
                store, settings, chat, decisions, seat_walk, child_census, roster_sources, tasks, task_health, live, cache, refill, front,
            );
            keep_page(store, KEPT_HOME, data.clone());
            data
        }
        "rainbow-compact" => crate::estate_readers::read_compact(store, settings, live.op.as_ref()),
        "guards" => crate::estate_readers::read_guards(store, decisions, live.op.as_ref(), Some((&cache.census, settings.refresh_s as f64))),
        "choices" => crate::choices_page::read(decisions, query),
        "work" => {
            let mut data = crate::live::read("work", live, settings, query)
                .unwrap_or_else(|| crate::home_work::read_work(tasks, settings));
            let global = decisions.map(|d| d.global_dir().to_path_buf()).unwrap_or_else(|| store.global_dir());
            data.facts.insert("veto".into(), crate::veto::read_list(&global));
            if let Some(th) = task_health {
                data.facts.insert("task_health".into(), crate::work_page::health_fact(th));
            }
            data
        }
        "burndown" => {
            let mut data = store.read_page(page, query);
            if let Some(th) = task_health {
                data.facts.insert("task_health".into(), crate::work_page::health_fact(th));
            }
            data
        }
        "capacity" => match crate::registry::served_page("quota") {
            Some(quota) => {
                let mut data = crate::live::capacity_supply(store.read_page(quota, &Map::new()));
                // Only where it lists no account does the page ask what its agents use instead.
                if crate::home_work::no_account(&data.facts["supply"]) {
                    let seats = held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill);
                    data.facts.insert("own_servers".into(), crate::home_work::own_servers(&seats).into());
                }
                data
            }
            None => store.read_page(page, query),
        },
        "configs" => {
            let mut data = store.read_page(page, query);
            if data.state == "ok" { data.facts.insert("precompute".into(), crate::estate_readers::read_quota_precompute(store)); }
            data
        }
        "due-truth" => crate::due_truth::read(due_truth, settings),
        "projects" => crate::projects::read(store, settings, tasks, task_health, live, page, query),
        "signing" => crate::live::signing(store.read_signing_with_query(query), live),
        "chat" => match chat {
            Some(chat) => chat_data(chat.read(arg, query, settings)),
            None => store.read_page(page, query),
        },
        "on-you" => match decisions {
            Some(d) => d.read_on_you(settings),
            None => store.read_page(page, query),
        },
        "health" => {
            let held_ttl_s = settings.effective_ttl_s("seats", true);
            let seats_have = seat_walk.is_some() || store.root().join("seats").is_dir();
            let seats = seats_have.then(|| held_seats_tracking(cache, store, seat_walk, child_census, roster_sources, refill, inline_cold, held_ttl_s));
            let seats_held = seats.as_ref().map(Held::clone_held);
            let (host_readings, release_readings) = held_health_readings(cache, held_ttl_s, store, live, seats_held.as_ref(), Some(&embed_refill), inline_cold);
            let seat_data = seats.map(Held::into_inner).unwrap_or_else(|| PageData::ready(Vec::new(), Map::new()));
            let mut page = read_front_health(store, settings, front_health, metrics, seat_walk, cache, Some(&embed_refill), held_ttl_s, seats_held, inline_cold);
            if seats_have {
                crate::health_page::attach_ops(store, &mut page, &seat_data);
                if let Some(at) = seat_data.facts.get("kept_at") { page.facts.insert("kept_at".into(), at.clone()); }
            }
            page.facts.insert("host_readings".into(), Value::Array(host_readings));
            page.facts.insert("release_readings".into(), Value::Array(release_readings));
            page
        }
        // The landing systems answer one question here and one nowhere else: what landed, and how main took it.
        // (`live::read("landed", ..)` was asked here and never answered: live.rs has no "landed" arm.)
        "landed" => {
            let mut data = store.read_page(page, query);
            let src = crate::ops_readings::Sources::live(&store.global_dir());
            let listed = data.facts.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            let (readings, answered) = crate::ops_readings::read_land_readings(&src, live.op.as_ref(), crate::cache::now_unix_s(), listed);
            data.facts.insert("land_readings".into(), Value::Array(readings));
            data.facts.insert("flow".into(), crate::land_flow::read(&store.global_dir(), crate::cache::now_unix_s() as i64));
            // A read the landing systems did not answer gives way to the last whole one, which says when it was read.
            if answered && data.state == "ok" && !data.sources.iter().any(|s| s.why.as_deref() == Some(crate::engine_lands::STILL_READING)) {
                keep_page(store, KEPT_LANDED, data.clone());
                return data;
            }
            kept_page(store, KEPT_LANDED, KEPT_LANDED_MAX_AGE_S).map_or(data, |(kept, _)| kept)
        }
        "roster" | "seats" | "team" => read_seats_unified(store, seat_walk, child_census, roster_sources),
        _ if matches!(page.source, crate::registry::SourceKind::SeatRecords | crate::registry::SourceKind::RosterRecords) => {
            read_seats_unified(store, seat_walk, child_census, roster_sources)
        }
        key => crate::live::read(key, live, settings, query).unwrap_or_else(|| store.read_page(page, query)),
    }
}

pub fn read_seats_unified(
    store: &BackingStore,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>,
    roster_sources: Option<&crate::seat_walk::RosterSources>,
) -> PageData {
    let began = std::time::Instant::now();
    let read_from = fleetd_infra::proc::thread_read_bytes();
    let mut laps: Vec<String> = Vec::new();
    let mut lap = |part: &'static str| {
        let read = read_from.zip(fleetd_infra::proc::thread_read_bytes()).map_or(String::new(), |(from, to)| format!(" {:.1} MiB", to.saturating_sub(from) as f64 / 1_048_576.0));
        laps.push(format!("{part} {:.1} s{read}", began.elapsed().as_secs_f64()));
    };
    // A new front takes the rule readings of unchanged transcripts from the last one's kept read,
    // once per kept-file stamp (never re-reading the same file on every refill when there are no rules).
    if roster_sources.is_some() && !crate::roster::rules_held() {
        let kept_path = store.global_path(KEPT_SEATS);
        let stamp = fleetd_infra::filecache::FileStamp::of_file(&kept_path);
        if let Some(st) = stamp {
            if !kept_rules_seen(&kept_path, st) {
                if let Some(kept) = read_kept(store, KEPT_SEATS).as_ref().and_then(|data| data.facts.get("rules_read")) {
                    crate::roster::hold_kept_rules(kept);
                }
                remember_kept_rules(kept_path, st);
            }
        }
    }
    let _ = store.held_signing_seats();
    let (mut data, census) = store.read_seats_with_walk(seat_walk);
    lap("records and walk");
    if let Some(rs) = roster_sources {
        crate::roster::enrich_roster(&mut data, store.root(), rs, census.as_ref(), child_census);
    } else {
        crate::roster::enrich_team(&mut data, census.as_ref(), child_census, None, None);
    }
    lap("roster");
    let signing_seats = store.held_signing_seats();
    lap("signing seats");
    let store_global = store.global_dir();
    let old_s = roster_sources.and_then(|r| r.settings.number("mood.old_s").ok());
    crate::roster::enrich_mood(&mut data, store.root(), &store_global, old_s);
    lap("mood");
    store.enrich_said(&mut data, None, false);
    lap("said");
    let readiness_global = roster_sources
        .map(|r| r.global_dir.as_path())
        .or_else(|| seat_walk.and_then(|w| w.global_dir()))
        .unwrap_or(store_global.as_path());
    crate::roster::enrich_team_roles(&mut data, readiness_global);
    crate::seats_readiness::enrich_readiness(
        &mut data,
        readiness_global,
        roster_sources.map(|r| &*r.settings as &dyn fleetd_seats::host::Settings),
    );
    lap("readiness");
    if !data.facts.contains_key("notary") {
        if let Some(seats_doc) = signing_seats {
            if seats_doc.get("state").and_then(Value::as_str) == Some("ok") {
                let lines: Vec<Value> = seats_doc
                    .get("rows")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|row| {
                        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("");
                        let rc = row.get("rc").and_then(Value::as_i64);
                        let line = crate::backing::notary_summary_line(row);
                        serde_json::json!({"seat": seat, "rc": rc, "line": line})
                    })
                    .collect();
                if !lines.is_empty() {
                    data.facts.insert("notary".into(), serde_json::json!({"lines": lines}));
                }
            } else {
                let why = seats_doc
                    .get("why")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("seat notary unread");
                data.facts.insert("notary".into(), serde_json::json!({"why": why}));
            }
        } else if store.signing_seats_bound() {
            // Bound but nothing held yet: the last kept answer stands until the new one lands. With none kept
            // at all (first start, or Fleet down past the kept page's age) the page says "not read", never
            // "none kept", which is a fact about the records.
            let notary = kept_page(store, KEPT_SEATS, KEPT_SEATS_MAX_AGE_S)
                .and_then(|(kept, _)| kept.facts.get("notary").cloned())
                .unwrap_or_else(|| serde_json::json!({"why": "not read yet"}));
            data.facts.insert("notary".into(), notary);
        }
    }
    lap("notary");
    // A slow read says where its time went and what it read: the seconds gone and the bytes read when each part ended.
    if began.elapsed().as_secs_f64() > 5.0 { eprintln!("console: the agents were read slowly, what was gone at the end of each part: {}", laps.join(", ")); }
    if seat_walk.is_some() && data.state == "ok" {
        let mut kept = data.clone();
        kept.facts.insert("rules_read".into(), crate::roster::rules_kept());
        keep_page(store, KEPT_SEATS, kept);
        let kept_path = store.global_path(KEPT_SEATS);
        if let Some(st) = fleetd_infra::filecache::FileStamp::of_file(&kept_path) {
            remember_kept_rules(kept_path, st);
        }
    }
    data
}

/// Where the last read of a slow page is kept for the next front, and how old it may be to be shown.
const KEPT_SEATS: &str = ".state/console-seats-last.json";
const KEPT_SEATS_MAX_AGE_S: f64 = 3600.0;
const KEPT_HOME: &str = ".state/console-home-last.json";
const KEPT_LANDED: &str = ".state/console-landed-last.json";
const KEPT_LANDED_MAX_AGE_S: f64 = 86_400.0;
const KEPT_MAX_BYTES: usize = 8 << 20;
const KEPT_RULES_SEEN_MAX: usize = 64;

static KEPT_RULES_SEEN: std::sync::OnceLock<std::sync::Mutex<Vec<(std::path::PathBuf, fleetd_infra::filecache::FileStamp)>>> =
    std::sync::OnceLock::new();

fn kept_rules_seen_store() -> &'static std::sync::Mutex<Vec<(std::path::PathBuf, fleetd_infra::filecache::FileStamp)>> {
    KEPT_RULES_SEEN.get_or_init(|| {
        std::sync::Mutex::new(Vec::new())
    })
}

fn kept_rules_seen(path: &std::path::Path, stamp: fleetd_infra::filecache::FileStamp) -> bool {
    kept_rules_seen_store().lock().is_ok_and(|g| g.iter().any(|(p, s)| p == path && *s == stamp))
}

fn remember_kept_rules(path: std::path::PathBuf, stamp: fleetd_infra::filecache::FileStamp) {
    if let Ok(mut g) = kept_rules_seen_store().lock() {
        fleetd_infra::filecache::hold_newest(&mut g, KEPT_RULES_SEEN_MAX, (path, stamp), |a, b| a.0 == b.0);
    }
}

/// Keep what was just read, the agents' words in it, for his eyes only. A file that cannot be written costs the next front
/// its quick first answers and nothing else.
fn keep_page(store: &BackingStore, file: &str, mut kept: PageData) {
    // Once in ten minutes is enough for the next front, which says how old it is; an open page reads far oftener, and the
    // agents' page is 2 MB: kept every minute it wrote near 2 GB to the hub's disk in a day.
    let path = store.global_path(file);
    if std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() < 600)) { return; }
    // A read laid over the last front's agents keeps their older date.
    kept.facts.entry("kept_at").or_insert_with(|| Value::from(crate::cache::now_unix_s()));
    let Ok(bytes) = serde_json::to_vec(&kept) else { return };
    if bytes.len() > KEPT_MAX_BYTES {
        eprintln!("console: {file} was not kept: {} bytes", bytes.len());
    } else if let Err(why) = crate::owner_writes::write_atomic_raw(&path, &bytes, 0o600) {
        eprintln!("console: {file} was not kept: {why}");
    }
}

/// A kept file whole, at any age.
fn read_kept(store: &BackingStore, file: &str) -> Option<PageData> {
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(&store.global_path(file), KEPT_MAX_BYTES as u64, false).ok()?;
    serde_json::from_slice(&bytes).ok().filter(|_| !cut)
}

/// The last front's read, marked "kept_at"; none where the file is absent, too big, unreadable or too old.
/// It is for drawing: an act on an agent's state reads the state itself.
fn kept_page(store: &BackingStore, file: &str, max_age_s: f64) -> Option<(PageData, f64)> {
    let mut data = read_kept(store, file)?;
    data.facts.remove("rules_read");
    let at = data.facts.get("kept_at")?.as_f64().filter(|at| (0.0..=max_age_s).contains(&(crate::cache::now_unix_s() - at)))?;
    Some((data, at))
}

/// Strip words from a held page read for an unsigned viewer.
/// Shares the original `Arc<PageData>` when nothing changed so no extra memory is held.
pub(super) fn hide_unsigned(held: &Held) -> (Held, bool) {
    let mut copy = PageData::clone(held);
    if crate::signed::hide(&mut copy) { (Held::from(copy), true) } else { (held.clone(), false) }
}

/// What a page's read is asked with.
pub(super) fn held_query<'a>(page: &Page, query: &'a Map<String, Value>) -> std::borrow::Cow<'a, Map<String, Value>> {
    // /landed is drawn from one read: its words pick rows out of it, and are no read of their own.
    if page.key == "landed" { return std::borrow::Cow::Owned(Map::new()); }
    std::borrow::Cow::Borrowed(query)
}
