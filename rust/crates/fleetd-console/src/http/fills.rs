//! Off-request page fills and the held reads shared across pages.
use super::*;

impl Console {
    fn format_since_hh_mm(&self, at: SystemTime) -> String {
        let Some(ts) = UtcTimestamp::from_system_time(at) else {
            return "unknown".to_owned();
        };
        let t = ts.unix_parts().0;
        let zone = crate::render::display_zone(&self.settings);
        let minute = t.saturating_add(zone.offset_at(t)).rem_euclid(86_400) / 60;
        format!("{:02}:{:02}", minute / 60, minute % 60)
    }

    pub(super) fn read_seats_for_dots(&self) -> Result<Held, String> {
        let prev_gen = self.last_dots_gen.load(Ordering::Acquire);
        let deadline = Instant::now() + self.settings.read_timeout();
        let hung = |since: SystemTime| format!("not read, the page read hangs since {}", self.format_since_hh_mm(since));
        let read = || Held::from(read_seats_unified(
            &self.store, self.seat_walk.as_deref(), self.child_census.as_deref(), self.roster_sources.as_deref(),
        ));
        loop {
            self.cache
                .wait_inflight("seats", deadline.saturating_duration_since(Instant::now()))
                .map_err(hung)?;
            match self
                .cache
                .lookup_cold_until("seats", self.settings.seats_ttl_s, false, true, Some(deadline))
                .map_err(hung)?
            {
                ColdLookup::Fresh(held, gen)
                    if !held.facts.contains_key("kept_at") && gen != prev_gen =>
                {
                    self.last_dots_gen.store(gen, Ordering::Release);
                    return Ok(held);
                }
                ColdLookup::Fresh(_, _) => {
                    let fresh = read();
                    let gen = self.cache.put("seats".into(), fresh.clone());
                    self.last_dots_gen.store(gen, Ordering::Release);
                    return Ok(fresh);
                }
                ColdLookup::Stale { claim: Some(claim), .. } => {
                    let mut guard = FillClaimGuard::new(&self.cache, "seats", claim);
                    let fresh = read();
                    let hidden = self.cache.has_hidden("seats").then(|| hide_unsigned(&fresh));
                    let gen = self
                        .cache
                        .finish_fill_with_hidden_gen("seats".to_owned(), claim, fresh.clone(), hidden)
                        .unwrap_or(0);
                    guard.disarm();
                    if gen != 0 {
                        self.last_dots_gen.store(gen, Ordering::Release);
                    }
                    return Ok(fresh);
                }
                ColdLookup::Stale { claim: None, .. } => continue,
                ColdLookup::Lead(guard) => {
                    let fresh = read();
                    let gen = guard.commit(fresh.clone());
                    if gen != 0 {
                        self.last_dots_gen.store(gen, Ordering::Release);
                    }
                    return Ok(fresh);
                }
                ColdLookup::Miss => {
                    return Ok(read());
                }
            }
        }
    }

    pub(super) fn spawn_background_fill(&self, page: &'static Page, cache_key: String, claim: u64, arg: String, query: Map<String, Value>) {
        let (store, settings) = (self.store.clone(), self.effective_settings());
        let (chat, decisions, front_health) = (self.chat.clone(), self.decisions.clone(), self.front_health.clone());
        // Weak: a fill that held its own pool would drop it, and join its own thread, when the console goes first.
        let (cache, fills_weak) = (Arc::clone(&self.cache), Arc::downgrade(&self.fills));
        let (metrics, seat_walk, tasks, due_truth, task_health) = (Arc::clone(&self.metrics), self.seat_walk.clone(), self.tasks.clone(), self.due_truth.clone(), self.task_health.clone());
        let (child_census, roster_sources, live) = (self.child_census.clone(), self.roster_sources.clone(), self.live.clone());
        let mut guard = FillClaimGuard::new(&cache, &cache_key, claim);
        self.fills.submit(Box::new(move || {
            let seats_refill = |seats_claim: u64| {
                if let Some(pool) = fills_weak.upgrade() {
                    submit_seats_fill(
                        &pool, store.clone(), seat_walk.clone(), child_census.clone(), roster_sources.clone(),
                        Arc::clone(&cache), Arc::clone(&metrics), seats_claim,
                    );
                } else {
                    cache.cancel_fill("seats", seats_claim);
                }
            };
            let embed_refill = |key: &'static str, claim: u64, seats: Option<Held>| {
                let Some(pool) = fills_weak.upgrade() else { return cache.cancel_fill(key, claim) };
                submit_embed_fill(
                    &pool, key, store.clone(), live.clone(), seat_walk.clone(),
                    Arc::clone(&cache), Arc::clone(&metrics), seats, claim,
                );
            };
            let read_mark = fleetd_infra::proc::thread_read_mark();
            let fresh = fleetd_infra::dutyio::spent(&format!("console:fill:{}", page.key), || read_page_data(
                &store, &settings, chat.as_deref(), decisions.as_deref(),
                front_health.as_deref(), &metrics, seat_walk.as_deref(), tasks.as_ref(), due_truth.as_ref(), task_health.as_ref(),
                child_census.as_deref(), roster_sources.as_deref(), &live,
                &cache, &embed_refill, Some(&seats_refill), None,
                page, &arg, &query,
            ));
            metrics.note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
            let fresh = Held::from(fresh);
            let hidden = cache.has_hidden(&cache_key).then(|| hide_unsigned(&fresh));
            cache.finish_fill_with_hidden(cache_key, claim, fresh, hidden);
            guard.disarm();
        }));
    }

    /// A project's places, held as long as the seat read they stand on.
    fn held_chart(&self, project: &str, agents: Option<&Value>, ttl_s: f64) -> Result<Value, String> {
        let key = |project: &str| format!("team:{project}");
        let lead = match self.cache.lookup_cold(&key(project), ttl_s, false, true) {
            ColdLookup::Fresh(held, _) => return Ok(Value::Object(held.into_inner().facts)),
            ColdLookup::Stale { data, claim, .. } => {
                if let Some(claim) = claim { self.renew_charts(vec![(project.to_owned(), claim, None)]); }
                return Ok(Value::Object(data.into_inner().facts));
            }
            ColdLookup::Lead(guard) => Some(guard),
            ColdLookup::Miss => None,
        };
        let others: std::collections::BTreeSet<&str> = crate::pages_people_trace::agents_of(agents.filter(|_| lead.is_some()).and_then(Value::as_array).map_or(&[], Vec::as_slice))
            .filter_map(|agent| agent["project"].as_str()).filter(|p| !p.is_empty() && *p != project && self.cache.read_at(&key(p)).is_none()).collect();
        let asked: Vec<&str> = std::iter::once(project).chain(others).collect();
        let mut charts = crate::live::team_charts(self.live.op.as_ref(), &asked)?.into_iter();
        let own = charts.next().unwrap_or_else(|| Err("this server gives no places".to_owned()))?;
        if let Some(guard) = lead {
            guard.commit(pack_chart(own.clone()));
            let mut read = vec![(project, own.clone())];
            for (other, chart) in asked[1..].iter().copied().zip(charts) {
                let Ok(chart) = chart else { continue };
                self.cache.put(key(other), pack_chart(chart.clone()));
                read.push((other, chart));
            }
            self.renew_charts(read.into_iter().filter_map(|(project, chart)| {
                let key = key(project);
                Some((project.to_owned(), self.cache.claim_dated(&key, self.cache.read_at(&key))?, Some(chart)))
            }).collect());
        }
        Ok(own)
    }

    /// [`Self::held_chart`] with who waits on whom, which the first look at a project waits for, up to a second.
    pub(super) fn waited_chart(&self, project: &str, agents: Option<&Value>, ttl_s: f64) -> Result<Value, String> {
        let (chart, key) = (self.held_chart(project, agents, ttl_s)?, format!("team:{project}"));
        if !chart["waited"].is_null() || self.cache.wait_inflight(&key, Duration::from_secs(1)).is_err() { return Ok(chart); }
        // Of any age, so that no second read is claimed here.
        Ok(match self.cache.lookup_cold(&key, f64::MAX, false, false) { ColdLookup::Fresh(held, _) => Value::Object(held.into_inner().facts), _ => chart })
    }

    /// Each project's places anew under its claim (or as just read) and who waits on whom among them.
    fn renew_charts(&self, asked: Vec<(String, u64, Option<Value>)>) {
        let (cache, op, global) = (Arc::clone(&self.cache), self.live.op.clone(), self.store.global_dir());
        let chat_dir = waits_chat_dir(&global, self.chat.as_deref());
        let claims: Vec<(String, u64)> = asked.iter().map(|(project, claim, _)| (format!("team:{project}"), *claim)).collect();
        let submitted = self.fills.submit(Box::new(move || {
            let mut fills: Vec<_> = asked.into_iter().map(|(project, claim, read)| {
                let key = format!("team:{project}");
                (project, read, claim, FillClaimGuard::new(&cache, &key, claim), key)
            }).collect();
            for (project, read, claim, guard, key) in &mut fills {
                let chart = || {
                    let mut chart = match read.take() { Some(chart) => chart, None => crate::live::team_charts(op.as_ref(), &[project])?.pop().unwrap_or_else(|| Err(String::new()))? };
                    crate::pages_people_trace::read_waits(&mut chart, &global, &chat_dir);
                    Ok::<_, String>(chart)
                };
                match fleetd_infra::dutyio::spent("console:fill:team", chart) {
                    Ok(chart) => { cache.finish_fill(key.clone(), *claim, pack_chart(chart)); }
                    // The next draw reads it itself and says why it did not read.
                    Err(_) => cache.forget(&[key]),
                }
                guard.disarm();
            }
        }));
        if !submitted { for (key, claim) in claims { self.cache.cancel_fill(&key, claim); } }
    }

    /// Count the unread rooms anew beside whoever asked, one walk at a time.
    pub(super) fn renew_unread(&self) {
        let Some(chat) = self.chat.clone() else { return };
        {
            let mut st = self.unread_cache.lock().unwrap_or_else(|p| p.into_inner());
            if st.filling { return; }
            st.filling = true;
        }
        let (cap, walk) = (self.settings.chat_unread_cap, Walking(Arc::clone(&self.unread_cache)));
        let _ = self.fills.submit(Box::new(move || {
            fleetd_infra::dutyio::spent("console:fill:unread", || {
                chat.unread_summary(&chat.eyes(&local_owner()), cap, &walk.0);
            });
        }));
    }

    /// Returns once no walk of the unread rooms is on its way, so that the next draw carries what it counted.
    #[cfg(debug_assertions)]
    pub fn unread_settled(&self) {
        let st = self.unread_cache.lock().unwrap_or_else(|p| p.into_inner());
        let walked = Arc::clone(&st.walked);
        drop(walked.wait_timeout_while(st, std::time::Duration::from_secs(60), |st| st.filling));
    }
}

/// Frees the one walk of the unread rooms when its job ends, or is never run.
struct Walking(Arc<Mutex<UnreadCache>>);
impl Drop for Walking {
    fn drop(&mut self) {
        let mut st = self.0.lock().unwrap_or_else(|p| p.into_inner());
        st.filling = false;
        st.walked.notify_all();
    }
}

struct FillClaimGuard { cache: Arc<PageCache>, key: String, claim: u64, armed: bool }
// Move the guard into the job so a rejected submission also retires its claim.
impl FillClaimGuard {
    fn disarm(&mut self) { self.armed = false; }

    fn new(cache: &Arc<PageCache>, key: &str, claim: u64) -> Self {
        Self { cache: Arc::clone(cache), key: key.to_owned(), claim, armed: true }
    }
}
impl Drop for FillClaimGuard {
    fn drop(&mut self) { if self.armed { self.cache.cancel_fill(&self.key, self.claim); } }
}

/// Spawns the off-request refill of the `"seats"` cache key for `claim` (the claim [`held_seats`] took on a stale
/// entry): the console's fill pool through the same `spawn_background_fill` every other stale console page uses.
pub(crate) type SeatsRefill<'a> = dyn Fn(u64) + 'a;

/// The seat read the `/seats` page holds under the `"seats"` page-cache key for `console.seats_ttl_s`, shared by
/// the other pages that read seats too (`/health`, cold/SWR fills of `/progress` and `/activity`, and
/// `home_work::read_home`'s cold fill). A cold miss computes the read once and fills the key, so the next `/seats`,
/// `/health`, `/progress`, `/activity` or `/` draw inside the TTL reuses it instead of walking the seats again.
///
/// A held entry past `seats_ttl_s` is served stale and refilled off the request (stale-while-revalidate, the same
/// contract `PageCache::lookup` + `spawn_background_fill` give every other console page): the draw that lands on
/// the expiry answers from the held read at once instead of paying the synchronous 35-44 MB seat walk on its own
/// request thread. `refill` spawns that fill for the claim `lookup` returns; a caller that is itself an off-request
/// fill (no refill spawner: `None`) refreshes synchronously, and a claim already in flight (`claim` None) is
/// joined, never doubled.
pub(crate) fn held_seats(
    cache: &PageCache, settings: &ConsoleSettings,
    store: &BackingStore, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    refill: Option<&SeatsRefill<'_>>,
) -> Held {
    held_seats_tracking(cache, store, seat_walk, child_census, roster_sources, refill, None, settings.seats_ttl_s)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn held_seats_tracking(
    cache: &PageCache,
    store: &BackingStore, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    refill: Option<&SeatsRefill<'_>>, inline_cold: Option<&std::cell::Cell<bool>>,
    ttl_s: f64,
) -> Held {
    held_read(cache, "seats", cache.lookup_cold("seats", ttl_s, false, true), refill,
        inline_cold.filter(|_| ttl_s > 0.0), || read_seats_unified(store, seat_walk, child_census, roster_sources))
}

fn held_read(
    cache: &PageCache, key: &str, lookup: ColdLookup<'_>, refill: Option<impl FnOnce(u64)>,
    cold: Option<&std::cell::Cell<bool>>, read: impl FnOnce() -> PageData,
) -> Held {
    if matches!(lookup, ColdLookup::Lead(_) | ColdLookup::Miss) {
        if let Some(flag) = cold { flag.set(true); }
    }
    let lead = match lookup {
        ColdLookup::Fresh(data, _) => return data,
        ColdLookup::Stale { data, claim, .. } => {
            if let Some(spawn) = refill {
                if let Some(claim) = claim { spawn(claim); }
                return data;
            }
            let Some(claim) = claim else { return Held::from(read()) };
            cache.cancel_fill(key, claim);
            None
        }
        ColdLookup::Lead(guard) => Some(guard),
        ColdLookup::Miss => None,
    };
    let fresh = Held::from(read());
    match lead {
        Some(guard) => guard.commit(fresh.clone()),
        None => cache.put(key.to_owned(), fresh.clone()),
    };
    fresh
}

const OLD_ORCA_CACHE_KEY: &str = "health:old_orca_daemons";
const HEALTH_READINGS_CACHE_KEY: &str = "health:ops_readings";

#[allow(clippy::too_many_arguments)]
pub(super) fn submit_seats_fill(
    fills: &FillPool,
    store: BackingStore,
    seat_walk: Option<Arc<dyn crate::seat_walk::SeatWalk>>,
    child_census: Option<Arc<dyn crate::seat_walk::ChildCensus>>,
    roster_sources: Option<Arc<crate::seat_walk::RosterSources>>,
    cache: Arc<PageCache>,
    metrics: Arc<PageMetrics>,
    claim: u64,
) {
    let mut guard = FillClaimGuard::new(&cache, "seats", claim);
    fills.submit(Box::new(move || {
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let fresh = fleetd_infra::dutyio::spent("console:fill:seats", || read_seats_unified(
            &store,
            seat_walk.as_deref(),
            child_census.as_deref(),
            roster_sources.as_deref(),
        ));
        metrics.note_page_read("seats", fleetd_infra::proc::thread_read_delta(read_mark));
        let fresh = Held::from(fresh);
        let hidden = cache.has_hidden("seats").then(|| hide_unsigned(&fresh));
        cache.finish_fill_with_hidden("seats".to_owned(), claim, fresh, hidden);
        guard.disarm();
    }));
}

pub(super) type EmbedRefill<'a> = dyn Fn(&'static str, u64, Option<Held>) + 'a;

fn pack_chart(chart: Value) -> PageData {
    PageData { state: "ok".into(), sources: Vec::new(), facts: chart.as_object().cloned().unwrap_or_default() }
}

fn pack_old_orca_report(report: Option<Value>) -> PageData {
    let mut facts = Map::new();
    if let Some(r) = report {
        facts.insert("report".into(), r);
    }
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

fn pack_health_readings(host: Vec<Value>, release: Vec<Value>) -> PageData {
    let mut facts = Map::new();
    facts.insert("host_readings".into(), Value::Array(host));
    facts.insert("release_readings".into(), Value::Array(release));
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

fn read_health_ops_readings_fresh(store: &BackingStore, live: &crate::live::LiveSources, seats: Option<&PageData>) -> (Vec<Value>, Vec<Value>) {
    let src = crate::ops_readings::Sources::live(&store.global_dir());
    let now = crate::cache::now_unix_s();
    let host = crate::ops_readings::read_health_readings(&src, live.op.as_ref(), now);
    let release = crate::ops_readings::read_release_readings(&src, seats, now);
    (host, release)
}

/// One of `/health`'s held embeds filled for `claim` on the fill pool: the old-orca walk (`key == OLD_ORCA_CACHE_KEY`)
/// or the ops readings, under its own key, its own read metric, the claim retired whether the fill ran or not.
#[allow(clippy::too_many_arguments)]
pub(super) fn submit_embed_fill(
    fills: &FillPool, key: &'static str, store: BackingStore, live: crate::live::LiveSources,
    seat_walk: Option<Arc<dyn crate::seat_walk::SeatWalk>>, cache: Arc<PageCache>, metrics: Arc<PageMetrics>,
    seats: Option<Held>, claim: u64,
) {
    let mut guard = FillClaimGuard::new(&cache, key, claim);
    fills.submit(Box::new(move || {
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let fresh = if key == OLD_ORCA_CACHE_KEY {
            seat_walk.as_deref().map(|walk| pack_old_orca_report(store.read_old_orca_daemons(walk))).unwrap_or_else(|| pack_old_orca_report(None))
        } else {
            let (host, release) = fleetd_infra::dutyio::spent("console:fill:health_ops_readings", || {
                read_health_ops_readings_fresh(&store, &live, seats.as_deref())
            });
            pack_health_readings(host, release)
        };
        metrics.note_page_read(key, fleetd_infra::proc::thread_read_delta(read_mark));
        cache.finish_fill(key.to_owned(), claim, fresh);
        guard.disarm();
    }));
}

#[allow(clippy::too_many_arguments)]
fn held_embed(
    cache: &PageCache, key: &'static str, ttl_s: f64, read_now: impl FnOnce() -> PageData,
    refill: Option<&EmbedRefill<'_>>, seats: Option<Held>, cold: Option<&std::cell::Cell<bool>>,
) -> PageData {
    let lookup = if ttl_s > 0.0 { cache.lookup_cold(key, ttl_s, false, true) } else { ColdLookup::Miss };
    let spawn = refill.map(|fill| move |claim| fill(key, claim, seats));
    held_read(cache, key, lookup, spawn,
        cold.filter(|_| ttl_s > 0.0), read_now).into_inner()
}

pub(super) fn held_old_orca_daemons(
    cache: &PageCache, ttl_s: f64, store: &BackingStore, walk: &dyn crate::seat_walk::SeatWalk,
    refill: Option<&EmbedRefill<'_>>, seats: Option<Held>, cold: Option<&std::cell::Cell<bool>>,
) -> Value {
    held_embed(cache, OLD_ORCA_CACHE_KEY, ttl_s, || pack_old_orca_report(store.read_old_orca_daemons(walk)), refill, seats, cold)
        .facts.remove("report")
        .unwrap_or(Value::Null)
}

pub(super) fn held_health_readings(
    cache: &PageCache, ttl_s: f64, store: &BackingStore, live: &crate::live::LiveSources, seats: Option<&Held>,
    refill: Option<&EmbedRefill<'_>>, cold: Option<&std::cell::Cell<bool>>,
) -> (Vec<Value>, Vec<Value>) {
    let mut held = held_embed(cache, HEALTH_READINGS_CACHE_KEY, ttl_s,
        || { let (host, release) = read_health_ops_readings_fresh(store, live, seats.map(|h| &**h)); pack_health_readings(host, release) },
        refill, seats.map(|h| h.clone_held()), cold);
    let mut take = |k: &str| held.facts.remove(k).and_then(|v| v.as_array().cloned()).unwrap_or_default();
    (take("host_readings"), take("release_readings"))
}
