
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OwedCounts {
    /// INBOUND rows you owe an answer to in `fleet chat pending` (excludes OUTBOUND asks others owe you).
    pub chat_pending: usize,
    /// Melds whose move is yours in `fleet chat meld status`.
    pub melds: usize,
}

impl OwedCounts {
    pub(crate) fn total(self) -> usize {
        self.chat_pending + self.melds
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OwedBy {
    /// INBOUND rows the seat owes an answer to (`fleet chat pending`).
    pub owed_rows: Vec<String>,
    /// OUTBOUND asks the seat sent that stand unanswered (recipient owes ME; never counted in `counts()`).
    pub asks: Vec<String>,
    /// Melds waiting on the seat (`fleet chat meld status`).
    pub melds: Vec<String>,
    /// An arm that did not read. Never folded into `count()`; shown as `NOT READ` instead.
    pub faults: Vec<String>,
}

impl OwedBy {
    pub(crate) fn counts(&self) -> OwedCounts {
        OwedCounts { chat_pending: self.owed_rows.len(), melds: self.melds.len() }
    }

    /// Counts excluding specific `(id8, room)` rows already delivered whole at this prompt.
    pub(crate) fn counts_excluding(&self, said: &BTreeSet<(String, String)>) -> OwedCounts {
        let matched = if said.is_empty() {
            0
        } else {
            self.owed_rows
                .iter()
                .filter(|row| {
                    let id8 = row.split_whitespace().next().unwrap_or_default();
                    said.iter().any(|(id, room)| id == id8 && row.ends_with(&format!(" ({room})")))
                })
                .count()
        };
        OwedCounts { chat_pending: self.owed_rows.len().saturating_sub(matched), melds: self.melds.len() }
    }

    pub(crate) fn count(&self) -> usize {
        self.counts().total()
    }

    /// The `[fleet owed]` line, at most `max_chars` characters; None when nothing waits, no ask stands unanswered, and no read failed.
    pub(crate) fn line(&self, max_chars: usize) -> Option<String> {
        let total = self.count();
        if (total == 0 && self.asks.is_empty() && self.faults.is_empty()) || max_chars == 0 {
            return None;
        }
        let part = |what: &str, items: &[String]| -> Option<String> {
            (!items.is_empty()).then(|| {
                let shown: Vec<&str> = items.iter().take(3).map(String::as_str).collect();
                let more = if items.len() > 3 { format!(" (+{} more)", items.len() - 3) } else { String::new() };
                format!("{} {what}: {}{more}", items.len(), shown.join("; "))
            })
        };
        let parts: Vec<String> = [
            part("rows you owe an answer to (fleet chat pending, INBOUND)", &self.owed_rows),
            part("melds waiting on you (fleet chat meld status)", &self.melds),
            part("asks you sent, unanswered (fleet chat pending, OUTBOUND)", &self.asks),
            (!self.faults.is_empty()).then(|| format!("NOT READ {}", self.faults.join("; "))),
        ]
        .into_iter()
        .flatten()
        .collect();
        let line = if total == 0 {
            format!("[fleet owed] {}", parts.join(" | "))
        } else {
            format!(
                "[fleet owed] {total} waiting on you: {}. Each stays yours until you answer, chase, reroute or close it.",
                parts.join(" | ")
            )
        };
        Some(clip(&line, max_chars))
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_string(),
    }
}

/// Shipped cache TTL (seconds) for owed-by readings per seat and global dir.
pub(crate) const OWED_CACHE_S: f64 = 60.0;

/// A held reading older than ten times the cache TTL is not shown at all: a seat that went quiet showed the state
/// of its last prompt. A TTL of `0.0` never holds a reading.
const STALE_READING_FACTORS: f64 = 10.0;

fn stale_reading_s(ttl: f64) -> f64 {
    ttl * STALE_READING_FACTORS
}

/// One seat's reading under its global dir, with the epoch second it was read.
type OwedCache = Mutex<HashMap<(PathBuf, String), (f64, OwedBy)>>;

fn cache() -> &'static OwedCache {
    static CACHE: OnceLock<OwedCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The `[fleet state]` per-command counts: delegates to [`owed_by_with_ttl`] so neither a cold start nor an expired
/// reading blocks the `UserPromptSubmit` answer path when the cache TTL is positive.
pub(crate) fn counts_for_state(
    global_dir: &Path,
    chat_dir: &Path,
    seat: &str,
    now: f64,
    said: &BTreeSet<(String, String)>,
    ttl_override: Option<f64>,
    tasks: Option<Arc<fleetd_tasks::Tasks>>,
) -> OwedCounts {
    owed_by_with_ttl(global_dir, chat_dir, seat, now, ttl_override, tasks).counts_excluding(said)
}

/// The seats whose reading a refresh thread is taking now, so a burst of prompts starts one.
fn refreshing() -> &'static Mutex<std::collections::HashSet<(PathBuf, String)>> {
    static BUSY: OnceLock<Mutex<std::collections::HashSet<(PathBuf, String)>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn spawn_refresh(
    global_dir: &Path,
    chat_dir: &Path,
    seat: &str,
    now: f64,
    tasks: Option<Arc<fleetd_tasks::Tasks>>,
) {
    let key = (global_dir.to_path_buf(), seat.to_string());
    let first = refreshing().lock().map(|mut g| g.insert(key.clone())).unwrap_or(false);
    if !first {
        return;
    }
    let (g, c, seat_owned) = (
        global_dir.to_path_buf(),
        chat_dir.to_path_buf(),
        seat.to_string(),
    );
    let spawned = std::thread::Builder::new().name("owed-by-refresh".into()).spawn(move || {
        let read = fleetd_infra::dutyio::fold("owed-by-refresh", || read_uncached(&g, &c, &seat_owned, now, tasks));
        if let Ok(mut held) = cache().lock() {
            if held.len() >= 64 {
                held.clear();
            }
            held.insert((g.clone(), seat_owned.clone()), (now, read));
        }
        if let Ok(mut busy) = refreshing().lock() {
            busy.remove(&(g, seat_owned));
        }
    });
    if spawned.is_err() {
        if let Ok(mut busy) = refreshing().lock() {
            busy.remove(&key);
        }
    }
}

/// What waits on `seat` at `now` (epoch seconds), reused for [`OWED_CACHE_S`] per seat and global dir.
///
/// With the live 60 s TTL, neither a cold cache (after a front restart) nor a stale entry blocks the
/// `UserPromptSubmit` answer path on synchronous chat and meld work: a held reading is served while it is younger
/// than ten times [`OWED_CACHE_S`] (empty beyond that, or on a cold miss) and a refresh runs once on
/// `"owed-by-refresh"`. Passing `ttl_override = Some(0.0)` keeps a synchronous uncached read for deterministic
/// in-process tests.
pub(crate) fn owed_by_with_ttl(
    global_dir: &Path,
    chat_dir: &Path,
    seat: &str,
    now: f64,
    ttl_override: Option<f64>,
    tasks: Option<Arc<fleetd_tasks::Tasks>>,
) -> OwedBy {
    let seat = seat.trim();
    if seat.is_empty() {
        return OwedBy::default();
    }
    let ttl = ttl_override.unwrap_or(OWED_CACHE_S);
    if ttl <= 0.0 {
        return read_uncached(global_dir, chat_dir, seat, now, tasks);
    }
    let key = (global_dir.to_path_buf(), seat.to_string());
    let held = cache().lock().ok().and_then(|g| g.get(&key).cloned());
    let paid_off = |mut reading: OwedBy| {
        if reading.count() > 0 {
            let seats = [seat.to_string()];
            if let Some(now_read) = fleetd_tasks::waits::for_seats(global_dir, chat_dir, &seats, now).remove(seat).filter(|r| r.faults.is_empty()) {
                (reading.owed_rows, reading.melds) = chat_waits(&now_read);
            }
        }
        reading
    };
    match held {
        Some((at, reading)) if at <= now && now - at < ttl => paid_off(reading),
        // A reading older than ten times the cache is not this seat's state any more. It stays away for this prompt; the
        // refresh below leaves the next one.
        Some((at, _)) if now - at > stale_reading_s(ttl) => {
            spawn_refresh(global_dir, chat_dir, seat, now, tasks);
            OwedBy::default()
        }
        Some((_, reading)) => {
            spawn_refresh(global_dir, chat_dir, seat, now, tasks);
            paid_off(reading)
        }
        None => {
            spawn_refresh(global_dir, chat_dir, seat, now, tasks);
            OwedBy::default()
        }
    }
}

/// The rows and the melds that wait on the seat, as words.
fn chat_waits(reading: &fleetd_tasks::waits::Reading) -> (Vec<String>, Vec<String>) {
    let of = |kind| reading.waits.iter().filter(|w| w.kind == kind).map(|w| w.what.clone()).collect();
    (of(fleetd_tasks::waits::Kind::Row), of(fleetd_tasks::waits::Kind::Meld))
}

pub(crate) fn read_uncached(
    global_dir: &Path,
    chat_dir: &Path,
    seat: &str,
    now: f64,
    tasks: Option<Arc<fleetd_tasks::Tasks>>,
) -> OwedBy {
    let reading = fleetd_tasks::waits::on_seat(global_dir, chat_dir, seat, now, tasks.as_deref());
    let (owed_rows, melds) = chat_waits(&reading);
    OwedBy {
        owed_rows,
        asks: reading.outbound_asks.into_iter().map(|w| w.what).collect(),
        melds,
        faults: reading.faults,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_chat::pending::Pending;
    use fleetd_chat::store::ChatStore;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// A temp estate for an `owed_by` test: `(root, global, chat)` with `chat` created under `global`.
    fn estate(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = global.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        (root, global, chat)
    }

    #[test]
    fn a_reading_older_than_ten_times_the_cache_stays_away_once() {
        let (root, global, chat) = estate("g5-owed-stale");
        let now = 1_797_300_000.0;
        let seat = "stale-seat";
        let key = (global.clone(), seat.to_owned());

        // What the seat's last prompt held: three asks since withdrawn upstream.
        let held = OwedBy { asks: vec!["aaaa1111 → peer-a".into(), "bbbb2222 → peer-b".into(), "cccc3333 → peer-c".into()], ..Default::default() };
        cache().lock().unwrap().insert(key.clone(), (now, held.clone()));

        // Within the cache: the held reading is shown (the case the cache exists for).
        let shown = owed_by_with_ttl(&global, &chat, seat, now + 30.0, None, None);
        assert_eq!(shown, held, "a reading inside the cache must be shown as held");

        // Past the cache but inside ten times it: the held reading is still given back — a seat whose prompts
        // come more than `OWED_CACHE_S` apart would otherwise never see what it is owed.
        let band = owed_by_with_ttl(&global, &chat, seat, now + 61.0, None, None);
        assert_eq!(band, held, "a reading inside ten times OWED_CACHE_S must still be shown as held: {band:?}");

        // The refresh the band call already ran has landed; hold the stale reading again and ask past ten
        // times the cache: it is not the seat's state any more and stays away for this prompt.
        let _ = crate::testwait::seen(|| {
            cache().lock().unwrap().get(&key).filter(|(at, _)| *at >= now + 61.0).cloned()
        });
        cache().lock().unwrap().insert(key.clone(), (now, held.clone()));
        let stale = owed_by_with_ttl(&global, &chat, seat, now + 601.0, None, None);
        assert_eq!(stale, OwedBy::default(), "a reading older than ten times OWED_CACHE_S must stay away, not be shown: {stale:?}");

        // The event itself: the refresh thread's own completion signal, not a time this test guessed.
        let refilled = crate::testwait::seen(|| {
            cache()
                .lock()
                .unwrap()
                .get(&key)
                .filter(|(at, _)| *at >= now + 601.0)
                .cloned()
        });
        let Some((at, _)) = refilled else {
            panic!("the owed-by-refresh refill of {seat} never arrived (stale at {now} + 601)");
        };
        assert!(at >= now + 601.0, "the refill must be stamped now, not the stale time: {at}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// seats-expert ACT: `fleet chat pending --withdraw` left the list clean while the `[fleet owed]` line went on naming the asks.
    #[test]
    fn a_withdrawn_ask_leaves_the_reading_the_refresh_leaves() {
        let (root, global, chat) = estate("g5-owed-withdraw");
        std::fs::write(global.join("settings.json"), b"{}").unwrap();
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        std::fs::write(
            chat.join(".roster.json"),
            serde_json::to_vec(&json!({"sender": {}, "recipient-seat": {}})).unwrap(),
        )
        .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let rid = "65b27eab0001";
        let row = json!({
            "id": rid,
            "from": "sender",
            "text": "@recipient-seat [ACT] first question",
            "ts": fleetd_chat::store::format_unix_ts((now - 7200.0) as u64),
        });
        let room_path = store.room_path("room");
        std::fs::write(&room_path, format!("{}\n", serde_json::to_string(&row).unwrap())).unwrap();

        let seat = "sender";
        let key = (global.clone(), seat.to_owned());

        // Cold read: nothing held yet, the refresh runs behind.
        assert_eq!(owed_by_with_ttl(&global, &chat, seat, now, None, None), OwedBy::default());
        let Some((_, held)) = crate::testwait::seen(|| {
            cache().lock().unwrap().get(&key).filter(|(at, _)| *at >= now).cloned()
        }) else {
            panic!("the owed-by-refresh of {seat} never landed");
        };
        assert_eq!(held.asks.len(), 1, "the fresh reading holds the owed ask: {held:?}");
        assert_eq!(owed_by_with_ttl(&global, &chat, seat, now + 1.0, None, None).asks.len(), 1, "inside the cache the held reading is served");

        // A debt the held reading names is asked again before it is said: acked since, it is not.
        cache().lock().unwrap().entry(key.clone()).and_modify(|(_, r)| r.owed_rows = vec!["paid since".to_owned()]);
        assert!(owed_by_with_ttl(&global, &chat, seat, now + 2.0, None, None).owed_rows.is_empty(), "the line says a debt pending no longer lists");

        // The sender withdraws it the way `fleet chat pending --withdraw` does.
        let chat_settings = fleetd_chat::settings::Settings::new(&global);
        let (lines, notes, rc) = Pending { store: &store, settings: &chat_settings }.render_withdraw(rid, seat, None);
        assert_eq!(rc, 0, "{lines:?} {notes:?}");

        // Past the cache but inside ten times it the held reading is still given back — the accepted cost of the
        // band: this one prompt can still name the ask the seat just withdrew.
        let stale = owed_by_with_ttl(&global, &chat, seat, now + 61.0, None, None);
        assert_eq!(stale.asks.len(), 1, "inside ten times the cache the held reading is served as before: {stale:?}");
        assert!(stale.asks[0].starts_with("65b27eab"), "the served reading is the held one, ask id and all: {stale:?}");

        // The refresh's own completion signal: the next reading is judged clean.
        let Some((_, clean)) = crate::testwait::seen(|| {
            cache().lock().unwrap().get(&key).filter(|(at, _)| *at >= now + 61.0).cloned()
        }) else {
            panic!("the post-withdraw owed-by-refresh of {seat} never landed");
        };
        assert!(clean.asks.is_empty(), "the refreshed reading still counts the withdrawn ask: {clean:?}");
        assert!(owed_by_with_ttl(&global, &chat, seat, now + 62.0, None, None).asks.is_empty(), "the line still counts a withdrawn ask");

        let _ = std::fs::remove_dir_all(&root);
    }
}
