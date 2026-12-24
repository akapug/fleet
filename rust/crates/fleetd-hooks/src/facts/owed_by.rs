
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

// The one wait for an event (rust/testsupport/wait.rs): a test waits for the refresh's own stamp, never a time
// it guesses, and never on a signal the refresh may have given before the test began to wait for it.
#[cfg(test)]
#[path = "../../../../testsupport/wait.rs"]
mod testwait;

use fleetd_chat::pending::{epoch as chat_epoch, Pending, ProjectionCache};
use fleetd_chat::store::ChatStore;
use fleetd_infra::time::ago_words;
use serde_json::Value;

/// Asks and melds that wait on one seat, each already rendered as a short clause.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OwedBy {
    pub asks: Vec<String>,
    pub melds: Vec<String>,
}

impl OwedBy {
    pub(crate) fn count(&self) -> usize {
        self.asks.len() + self.melds.len()
    }

    /// The `[fleet owed]` line, at most `max_chars` characters; None when nothing waits.
    pub(crate) fn line(&self, max_chars: usize) -> Option<String> {
        if self.count() == 0 || max_chars == 0 {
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
            part("asks you sent, unanswered (fleet chat pending)", &self.asks),
            part("melds waiting on you (fleet chat meld status)", &self.melds),
        ]
        .into_iter()
        .flatten()
        .collect();
        let line = format!(
            "[fleet owed] {} waiting on you, started or sent by you: {}. Each stays yours until you chase, reroute or close it.",
            self.count(),
            parts.join(" | ")
        );
        Some(clip(&line, max_chars))
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_string(),
    }
}

/// A setting as the call sees it now: the fleet global's `settings.json` (via the shared stat-validated
/// `live_settings_doc` cache) over the call's loaded settings.
fn setting(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str) -> Option<Value> {
    super::seat::live_settings_doc(global_dir)
        .and_then(|v| v.get(key).cloned())
        .or_else(|| settings.get(key).cloned())
}

fn int(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str, default: i64) -> i64 {
    setting(global_dir, settings, key).and_then(|v| v.as_i64()).unwrap_or(default)
}

/// A held reading older than ten times `refocus.owed_cache_s` is not shown at all: a seat that went quiet showed
/// the state of its last prompt. `refocus.owed_cache_s = 0` never holds a reading.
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

fn projection() -> &'static ProjectionCache {
    static CACHE: OnceLock<ProjectionCache> = OnceLock::new();
    CACHE.get_or_init(ProjectionCache::new)
}

/// The `[fleet state]` count: delegates to [`owed_by`] so neither a cold start nor an expired
/// reading blocks the `UserPromptSubmit` answer path when `refocus.owed_cache_s > 0`.
pub(crate) fn count_for_state(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: &str,
    now: f64,
) -> usize {
    owed_by(global_dir, chat_dir, settings, seat, now).count()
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
        let read = fleetd_infra::dutyio::fold("owed-by-refresh", || read_uncached(&g, &c, &seat_owned, now));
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

/// What waits on `seat` at `now` (epoch seconds), reused for `refocus.owed_cache_s` per seat and global dir.
///
/// When `refocus.owed_cache_s > 0` (the live default), neither a cold cache (after a front restart) nor a
/// stale entry blocks the `UserPromptSubmit` answer path on synchronous chat and meld work: a held reading is
/// served while it is younger than ten times `refocus.owed_cache_s` (empty beyond that, or on a cold miss) and a
/// refresh runs once on `"owed-by-refresh"`. Setting `refocus.owed_cache_s = 0` keeps a synchronous uncached read
/// for deterministic tests.
pub(crate) fn owed_by(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: &str,
    now: f64,
) -> OwedBy {
    let seat = seat.trim();
    if seat.is_empty() {
        return OwedBy::default();
    }
    let ttl = int(global_dir, settings, "refocus.owed_cache_s", 60).max(0) as f64;
    if ttl == 0.0 {
        return read_uncached(global_dir, chat_dir, seat, now);
    }
    let key = (global_dir.to_path_buf(), seat.to_string());
    let held = cache().lock().ok().and_then(|g| g.get(&key).cloned());
    match held {
        Some((at, reading)) if at <= now && now - at < ttl => reading,
        // A reading older than ten times the cache is not this seat's state any more. It stays away for this prompt; the
        // refresh below leaves the next one.
        Some((at, _)) if now - at > stale_reading_s(ttl) => {
            spawn_refresh(global_dir, chat_dir, seat, now);
            OwedBy::default()
        }
        Some((_, reading)) => {
            spawn_refresh(global_dir, chat_dir, seat, now);
            reading
        }
        None => {
            spawn_refresh(global_dir, chat_dir, seat, now);
            OwedBy::default()
        }
    }
}

pub(crate) fn read_uncached(
    global_dir: &Path,
    chat_dir: &Path,
    seat: &str,
    now: f64,
) -> OwedBy {
    let store = ChatStore::new(chat_dir, global_dir);
    let chat_settings = fleetd_chat::settings::Settings::new(global_dir);
    let shown = Pending { store: &store, settings: &chat_settings }.pending_cached(projection(), seat, None, Some(now));
    let asks = shown
        .items
        .iter()
        .filter(|it| it.owed)
        .map(|it| {
            let id: String = it.id.chars().take(8).collect();
            let waited = chat_epoch(it.ts.as_ref()).map(|t| format!(" {}", ago_words(now as i64 - t))).unwrap_or_default();
            format!("{id} → {}{waited}", it.to)
        })
        .collect();
    let take_after = chat_settings.int("meld.converge_entry_window_s").max(0);
    let melds = fleetd_chat::meld::owed_melds(&store, &chat_settings, seat, take_after, now as i64)
        .into_iter()
        .map(|m| format!("{} ({}, {})", m.room, m.why, ago_words(m.waited_m * 60)))
        .collect();
    OwedBy { asks, melds }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let settings = BTreeMap::from([("refocus.owed_cache_s".to_owned(), json!(60))]);
        let seat = "stale-seat";
        let key = (global.clone(), seat.to_owned());

        // What the seat's last prompt held: three asks since withdrawn upstream.
        let held = OwedBy { asks: vec!["aaaa1111 → peer-a".into(), "bbbb2222 → peer-b".into(), "cccc3333 → peer-c".into()], ..Default::default() };
        cache().lock().unwrap().insert(key.clone(), (now, held.clone()));

        // Within the cache: the held reading is shown (the case the cache exists for).
        let shown = owed_by(&global, &chat, &settings, seat, now + 30.0);
        assert_eq!(shown, held, "a reading inside the cache must be shown as held");

        // Past the cache but inside ten times it: the held reading is still given back — a seat whose prompts
        // come more than `refocus.owed_cache_s` apart would otherwise never see what it is owed.
        let band = owed_by(&global, &chat, &settings, seat, now + 61.0);
        assert_eq!(band, held, "a reading inside ten times refocus.owed_cache_s must still be shown as held: {band:?}");

        // The refresh the band call already ran has landed; hold the stale reading again and ask past ten
        // times the cache: it is not the seat's state any more and stays away for this prompt.
        let _ = testwait::seen(|| {
            cache().lock().unwrap().get(&key).filter(|(at, _)| *at >= now + 61.0).cloned()
        });
        cache().lock().unwrap().insert(key.clone(), (now, held.clone()));
        let stale = owed_by(&global, &chat, &settings, seat, now + 601.0);
        assert_eq!(stale, OwedBy::default(), "a reading older than ten times refocus.owed_cache_s must stay away, not be shown: {stale:?}");

        // The event itself: the refresh thread's own completion signal, not a time this test guessed.
        let refilled = testwait::seen(|| {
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
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"refocus.owed_cache_s": 60, "chat.owed_ask_after_s": 60})).unwrap(),
        )
        .unwrap();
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

        let settings = BTreeMap::new();
        let seat = "sender";
        let key = (global.clone(), seat.to_owned());

        // Cold read: nothing held yet, the refresh runs behind.
        assert_eq!(owed_by(&global, &chat, &settings, seat, now), OwedBy::default());
        let Some((_, held)) = testwait::seen(|| {
            cache().lock().unwrap().get(&key).filter(|(at, _)| *at >= now).cloned()
        }) else {
            panic!("the owed-by-refresh of {seat} never landed");
        };
        assert_eq!(held.asks.len(), 1, "the fresh reading holds the owed ask: {held:?}");
        assert_eq!(owed_by(&global, &chat, &settings, seat, now + 1.0).asks.len(), 1, "inside the cache the held reading is served");

        // The sender withdraws it the way `fleet chat pending --withdraw` does.
        let chat_settings = fleetd_chat::settings::Settings::new(&global);
        let (lines, notes, rc) = Pending { store: &store, settings: &chat_settings }.render_withdraw(rid, seat, None);
        assert_eq!(rc, 0, "{lines:?} {notes:?}");

        // Past the cache but inside ten times it the held reading is still given back — the accepted cost of the
        // band: this one prompt can still name the ask the seat just withdrew.
        let stale = owed_by(&global, &chat, &settings, seat, now + 61.0);
        assert_eq!(stale.asks.len(), 1, "inside ten times the cache the held reading is served as before: {stale:?}");
        assert!(stale.asks[0].starts_with("65b27eab"), "the served reading is the held one, ask id and all: {stale:?}");

        // The refresh's own completion signal: the next reading is judged clean.
        let Some((_, clean)) = testwait::seen(|| {
            cache().lock().unwrap().get(&key).filter(|(at, _)| *at >= now + 61.0).cloned()
        }) else {
            panic!("the post-withdraw owed-by-refresh of {seat} never landed");
        };
        assert!(clean.asks.is_empty(), "the refreshed reading still counts the withdrawn ask: {clean:?}");
        assert!(owed_by(&global, &chat, &settings, seat, now + 62.0).asks.is_empty(), "the line still counts a withdrawn ask");

        let _ = std::fs::remove_dir_all(&root);
    }
}
