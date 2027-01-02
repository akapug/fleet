//! The small picture of the present that a line's home may show to the owner of its key (chat.home_look): what waits for him,
//! who works on what, what was done lately, how the machines are and how much of each plan is left. The console makes it (fleetd-console http/picture.rs),
//! as a visitor of it reads those pages; here it is only decided whether it goes, and when.
//!
//! Each home has a thread of its own, so a slow answer keeps no question waiting, and a Fleet without the word has none. When the
//! word or the line goes, the thread has one thing left to do: an empty picture in the place of the one that stands there
//! ([`gone`]), again and again until the home took it. That one stands is written down ([`Stands`]), so a restart forgets it not.

use crate::{Home, OwnHome, writes_as, opened, standing_cards, Curl, Ground, Join, SELF};
use fleetd_chat::store::ChatStore;
use fleetd_infra::outside::{site_allows, SitePart, OWNER_WRITES_THERE};
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The picture as it is now. None: something it stands on was not read yet, and a picture without it would be wrong.
pub type Picture = Arc<dyn Fn() -> Option<Value> + Send + Sync>;

const DOOR: &str = "/v1/fleet/look";
/// What the home takes at most, in bytes.
const MOST: usize = 128 << 10;
/// Seconds: between two looks at the present; after which it goes unchanged too; while nobody looks there (under the 3
/// minutes after which a home calls one old); and while the home has no such door.
const SOONEST: u64 = 15;
const LATEST: u64 = 60;
const UNSEEN: u64 = 150;
const NO_DOOR: u64 = 3600;
/// Nobody has looked there for this long, in milliseconds: then it goes every [`UNSEEN`] seconds.
const LOOKED: i64 = 600_000;
/// A home forgets by itself what is this old, in milliseconds, so then nothing is owed to it any more.
const FORGETS: i64 = 86_400_000;
/// What moves by itself all the time; a picture that differs in nothing else is no change.
const RESTLESS: [&str; 6] = ["at", "since", "read_at", "busy", "mem_used_gb", "jobs"];

/// When the next picture is due, what went last, and the time that the newest picture bears that may stand there.
pub(crate) struct Pace {
    next: u64,
    sent: Option<(u64, Value)>,
    most: usize,
    stands: Option<i64>,
}

impl Default for Pace {
    fn default() -> Pace {
        Pace { next: 0, sent: None, most: MOST, stands: None }
    }
}

/// The picture of nothing: no name, no title, no number. A home keeps only the newest, so this one ends the one before, and it
/// wants a word for whose it is.
fn gone(at: i64) -> String {
    json!({"v": 1, "at": at, "fleet": "taken back", "console": null, "needs": [], "agents": [], "activity": [], "machines": [], "plans": [], "counts": {}}).to_string()
}

impl Pace {
    /// One look at the clock: `now` in seconds that never go back, `wall` in milliseconds as the home counts them. Without
    /// `may` no picture is made; it is asked again right before one leaves. `post` hears whether it is
    /// the empty one, and `keep` writes down what may stand there.
    pub(crate) fn beat(&mut self, now: u64, wall: i64, may: &dyn Fn() -> bool, picture: &dyn Fn() -> Option<Value>, post: &dyn Fn(&str, bool) -> (u16, Option<Value>), keep: &dyn Fn(Option<i64>)) {
        if now < self.next { return; }
        self.next = now + SOONEST;
        if !may() { return self.take_back(now, wall, post, keep); }
        let Some(look) = picture() else { return };
        let seen = steady(look.clone());
        if self.sent.as_ref().is_some_and(|(at, sent)| now + SOONEST <= at + LATEST && *sent == seen) { return; }
        let at = look["at"].as_i64().unwrap_or(wall);
        let Some(body) = fit(look, self.most) else { return };
        // Said No while it was made: what stood before goes at the next beat.
        if !may() { return self.next = now; }
        // Before it leaves, for an answer that is lost on its way says nothing of whether it stands there.
        let before = self.stands.replace(at);
        keep(self.stands);
        let (status, said) = post(&body, false);
        if (400..500).contains(&status) {
            self.stands = before;
            keep(before);
        }
        self.sent = matches!(status, 200 | 204).then_some((now, seen));
        self.next = now + match status {
            200 if said.is_some_and(|said| said.get("looked_at").is_some_and(|at| at.as_i64().unwrap_or(0) < wall - LOOKED)) => UNSEEN,
            200 | 204 => SOONEST,
            404 => NO_DOOR,
            // Its door is narrower than was said: half as much, and that for as long as this thread runs.
            413 => { self.most = body.len() / 2; LATEST }
            _ => LATEST,
        };
    }

    /// Nothing may stand there now: the empty picture goes until the home took one, or has forgotten by itself.
    fn take_back(&mut self, now: u64, wall: i64, post: &dyn Fn(&str, bool) -> (u16, Option<Value>), keep: &dyn Fn(Option<i64>)) {
        self.sent = None;
        let Some(at) = self.stands else { return };
        // A home takes none that is older than what it has, and a clock may have been set back.
        let status = if wall - at < FORGETS { post(&gone(wall.max(at + 1)), true).0 } else { 204 };
        if matches!(status, 200 | 204) {
            self.stands = None;
            return keep(None);
        }
        self.next = now + if status == 404 { NO_DOOR } else { LATEST };
    }
}

fn steady(mut look: Value) -> Value {
    match &mut look {
        Value::Object(o) => {
            o.retain(|key, _| !RESTLESS.contains(&key.as_str()));
            o.values_mut().for_each(|v| *v = steady(v.take()));
        }
        Value::Array(a) => a.iter_mut().for_each(|v| *v = steady(v.take())),
        _ => {}
    }
    look
}

/// The picture in at most `most` bytes: the longest list loses its end, for each begins with what matters most. The counts
/// stay whole, so the page can say that there are more.
fn fit(mut look: Value, most: usize) -> Option<String> {
    loop {
        let body = look.to_string();
        if body.len() <= most { return Some(body); }
        let list = look.as_object_mut()?.values_mut().filter_map(Value::as_array_mut).max_by_key(|list| list.len()).filter(|list| !list.is_empty())?;
        list.truncate(list.len() * 4 / 5);
    }
}

/// The same picture, in which each card that stands in a room of this home with its choices says where, so that he sees it once.
fn placed(mut look: Value, global: &std::path::Path, join: &Join) -> Option<Value> {
    let stands = standing_cards(global, join);
    for need in look.get_mut("needs").and_then(Value::as_array_mut).into_iter().flatten() {
        let Some(at) = need["id"].as_str().and_then(|id| stands.get(id)).filter(|at| !at.link) else { continue };
        (need["here"], need["room_id"], need["card_id"], need["revision"]) = (true.into(), at.room.as_str().into(), at.card.as_str().into(), at.revision.into());
    }
    Some(look)
}

/// That a picture may stand at the home of a line, and the time it bears; one file beside the state of the line.
#[derive(Serialize, Deserialize)]
struct Stands {
    url: String,
    at: i64,
}

fn stands_path(global: &Path, join: &Join) -> PathBuf { global.join(".state/room-line").join(format!("{}.look.json", join.name)) }

/// What stands at the address of this very line: one of another home is not its own to take back.
fn stands(global: &Path, join: &Join) -> Option<i64> {
    let (bytes, _) = read_no_follow(&stands_path(global, join), 4096, false).ok()?;
    serde_json::from_slice::<Stands>(&bytes).ok().filter(|kept| kept.url == join.url).map(|kept| kept.at)
}

fn keep_stands(global: &Path, join: &Join, at: Option<i64>) {
    let path = stands_path(global, join);
    let done = match at {
        Some(at) => create_private_dirs(&global.join(".state/room-line")).map_err(|e| e.to_string())
            .and_then(|()| replace_atomic(&path, json!({"url": join.url, "at": at}).to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())),
        None if stands(global, join).is_some() => std::fs::remove_file(&path).map_err(|e| e.to_string()),
        None => Ok(()),
    };
    if let Err(why) = done { eprintln!("fleetd home look {}: what stands there was not written down: {why}", join.name); }
}

/// What a thread is to do: go on; take back what stands there and end; end as it is, for another one has its home, or all ends.
const ON: u8 = 0;
const TAKE_BACK: u8 = 1;
const END: u8 = 2;

/// The homes that get the picture now, by the words that asked for each, and those where one is still to be taken back.
pub struct Looks {
    ground: Ground,
    picture: Picture,
    running: BTreeMap<String, Arc<AtomicU8>>,
}

impl Looks {
    pub fn new(ground: Ground, picture: Picture) -> Looks {
        Looks { ground, picture, running: BTreeMap::new() }
    }

    /// `lines` is chat.join_rooms and `homes` is [`crate::LOOK_KEY`]: a line that a word of the second names by project and address has a
    /// thread. Whether its key opens that very project there is asked before each picture. One whose word or line went takes its
    /// picture back, also one that a run before this left standing. -> whether something changed.
    pub fn set(&mut self, lines: &[String], homes: &[String]) -> bool {
        // Start the watcher even before the first roster arrives. It never makes a picture until
        // the exact maker and project are proved, and checks again under the publication lock.
        let grants = fleetd_chat::settings::Settings::new(&self.ground.global).words(OWNER_WRITES_THERE);
        let named = |join: &Join| join.url != SELF && (homes.iter().filter_map(|home| Join::apart(home)).any(|(project, url, _)| (project, url) == (&*join.project, &*join.url))
            || !self.ground.own_home.is(join) && grants.iter().any(|g| g.ends_with(" four") && g.split_once(" person=").is_some_and(|(site, _)| site == join.url)));
        let read: Vec<(&String, Join)> = lines.iter().filter_map(|line| Some((line, Join::read(line).ok()?))).collect();
        let mut changed = false;
        self.running.retain(|line, does| {
            // Its thread holds the other one.
            if Arc::strong_count(does) == 1 { return false; }
            let (wanted, now) = (read.iter().any(|(known, join)| *known == line && named(join)), does.load(Ordering::Relaxed));
            // Yes again while it still takes back: a new one goes on, which has the state of now.
            if wanted && now != ON { does.store(END, Ordering::Relaxed); return false; }
            if !wanted && now == ON { does.store(TAKE_BACK, Ordering::Relaxed); changed = true; }
            true
        });
        for (line, join) in read {
            let does = if named(&join) { ON } else if join.url != SELF && stands(&self.ground.global, &join).is_some() { TAKE_BACK } else { continue };
            if self.running.contains_key(line) { continue; }
            let (does, ground, picture) = (Arc::new(AtomicU8::new(does)), self.ground.clone(), Arc::clone(&self.picture));
            let seen = Arc::clone(&does);
            let run = move || fleetd_infra::dutyio::fold("fleetd-home-look", || stay(&join, &ground, &picture, &seen));
            match std::thread::Builder::new().name("fleetd-home-look".into()).spawn(run) {
                Ok(_) => { self.running.insert(line.clone(), does); changed = true; }
                Err(e) => eprintln!("fleetd home look: no thread: {e}"),
            }
        }
        changed
    }
}

impl Drop for Looks {
    fn drop(&mut self) {
        for does in self.running.values() { does.store(END, Ordering::Relaxed); }
    }
}

/// Whether he lets it go there: as the setting is written now, for the project the line's key opens there now. A word for another
/// one there stands for nothing.
fn named_now(store: &ChatStore, global: &Path, join: &Join, own: &OwnHome, key: Option<&str>) -> bool {
    let Ok(said) = store.settings().try_snapshot() else { return false };
    shown_to(global, join, own, key, &|k| crate::site_words(&said, k))
}

/// A combined approval belongs to the proved maker of the current key, not the previous
/// occupant of the line's name. The final check includes the key actually used for publication.
pub fn shown_to(global: &Path, join: &Join, own: &OwnHome, key: Option<&str>, setting: &dyn Fn(&str) -> Option<Value>) -> bool {
    let Some((id, _)) = opened(global, join) else { return false };
    let proof = (!own.is(join)).then(|| writes_as(global, join)).flatten().map(|(word, _)| word).filter(|word| {
        key.is_none_or(|key| (Curl { url: join.url.clone(), key: key.to_owned() }).key_mark().is_some_and(|mark| word.ends_with(&format!(" key={mark}"))))
    });
    site_allows(SitePart::Look, &join.pair(&id), proof.as_deref(), setting)
}

fn missing_path(global: &Path, join: &Join) -> PathBuf { global.join(".state/room-line").join(format!("{}.look-missing", join.name)) }

pub fn look_missing(global: &Path, join: &Join) -> bool {
    read_no_follow(&missing_path(global, join), 4096, false).is_ok_and(|(bytes, _)| bytes == join.url.as_bytes())
}

/// The thread of one home, for as long as `does` says, or until nothing of us stands there any more.
fn stay(join: &Join, ground: &Ground, picture: &Picture, does: &AtomicU8) {
    let store = ChatStore::new(&ground.chat_dir, &ground.state_root).with_settings_root(&ground.global);
    let may = || does.load(Ordering::Relaxed) == ON && named_now(&store, &ground.global, join, &ground.own_home, None);
    // A withdrawal can outlive permission to post pictures. Keep the key used for this home;
    // on restart only recover it if the line still opens here under the publication lock.
    let withdrawal_key = || ground.permitted_key(join, &|| opened(&ground.global, join).is_some());
    let held = RefCell::new(withdrawal_key());
    let post = |body: &str, empty: bool| {
        let key = if empty {
            held.borrow().clone().or_else(withdrawal_key)
        } else {
            let Some(key) = ground.permitted_key(join, &may) else { return (0, None) };
            if !named_now(&store, &ground.global, join, &ground.own_home, Some(&key)) { return (0, None); }
            *held.borrow_mut() = Some(key.clone());
            Some(key)
        };
        let Some(key) = key else { return (0, None) };
        let result = Curl { url: join.url.clone(), key }.call_for(30, DOOR, Some(body));
        if result.0 == 404 {
            let _ = replace_atomic(&missing_path(&ground.global, join), join.url.as_bytes(), ReplaceOptions { mode: 0o600 });
        } else if matches!(result.0, 200 | 204) && look_missing(&ground.global, join) {
            let _ = std::fs::remove_file(missing_path(&ground.global, join));
        }
        result
    };
    let keep = |at: Option<i64>| keep_stands(&ground.global, join, at);
    let (began, mut pace) = (Instant::now(), Pace { stands: stands(&ground.global, join), ..Pace::default() });
    let mut last = ON;
    loop {
        let now = does.load(Ordering::Relaxed);
        if now == END || (now == TAKE_BACK && pace.stands.is_none()) { return; }
        if std::mem::replace(&mut last, now) != now { pace.next = 0; }
        let wall = (fleetd_infra::time::now_epoch() * 1000.0) as i64;
        // A fault of ours in one picture must not end them all.
        let beat = std::panic::AssertUnwindSafe(|| pace.beat(began.elapsed().as_secs(), wall, &may, &|| placed(picture()?, &ground.global, join), &post, &keep));
        if std::panic::catch_unwind(beat).is_err() { eprintln!("fleetd home look {}: a picture broke off; the next one is made anew", join.name); }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LOOK_KEY;
    use serde_json::json;
    use std::cell::RefCell;

    // danger: secret: the names and titles of this computer go to a site he did not name, or to another project of the one he did.
    #[test]
    fn nothing_goes_while_the_word_is_missing_or_names_another_project() {
        let global = std::env::temp_dir().join(format!("fleet-home-look-{}", std::process::id()));
        std::fs::create_dir_all(global.join(".state/room-line")).unwrap();
        let line = "kite-club=https://rooms.example.org callers=everyone";
        let join = Join::read(line).unwrap();
        let store = ChatStore::new(&global.join("chat"), &global).with_settings_root(&global);
        let opens = |home: &str, id: &str| std::fs::write(global.join(".state/room-line/kite-club.json"), json!({"home": home, "opens": [id, "Kites"]}).to_string()).unwrap();
        // What went and how often a picture was made, once the setting reads as `said`.
        let goes = |said: &str| {
            std::fs::write(global.join("settings.json"), said).unwrap();
            let (sent, made) = (RefCell::new(Vec::new()), RefCell::new(0));
            let mut pace = Pace::default();
            for now in 0..40 {
                pace.beat(now, 0, &|| named_now(&store, &global, &join, &OwnHome::default(), None), &|| { *made.borrow_mut() += 1; Some(json!({"v": 1})) }, &|body, _| { sent.borrow_mut().push(body.to_owned()); (204, None) }, &|_| ());
            }
            (sent.into_inner().len(), made.into_inner())
        };
        let word = |id: &str| json!({LOOK_KEY: [join.pair(id)], "chat.members_may_ask": [join.pair("proj:kites/club")]}).to_string();
        opens("https://rooms.example.org", "proj:kites/club");
        assert_eq!(goes(&word("proj:kites/club")), (1, 3), "his word sends it, or this test proves nothing");
        for (what, said) in [("no word", json!({"chat.members_may_ask": [join.pair("proj:kites/club")]}).to_string()), ("another project there", word("proj:kites/other")), ("no id", word("")),
            ("no list", json!({LOOK_KEY: join.pair("proj:kites/club")}).to_string()), ("unreadable", "{".to_owned())] {
            assert_eq!(goes(&said), (0, 0), "{what}");
        }
        opens("https://elsewhere.example.org", "proj:kites/club");
        assert_eq!(goes(&word("proj:kites/club")), (0, 0), "the line has not reached this address");
        opens("https://rooms.example.org", "proj:kites/new");
        assert_eq!(goes(&word("proj:kites/club")), (0, 0), "its key opens another project there now");
        let site = "https://rooms.example.org person=Mia four";
        let combined = json!({OWNER_WRITES_THERE:[site]}).to_string();
        assert_eq!(goes(&combined), (0, 0), "no maker");
        std::fs::write(global.join(".state/room-line/kite-club.json"), json!({"home":join.url,"opens":["X","Kites"],"made_by":["Mia","0123456789abcdef"]}).to_string()).unwrap();
        assert_eq!(goes(&combined), (1, 3));
        assert_eq!(goes(&json!({OWNER_WRITES_THERE:[site],LOOK_KEY:"unreadable"}).to_string()), (0, 0));
        assert!(!named_now(&store, &global, &join, &OwnHome::default(), Some("rotated")));
        assert_eq!(goes(&json!({OWNER_WRITES_THERE:[site],LOOK_KEY:[format!("!no!{}",join.pair("X"))]}).to_string()), (0, 0));
        assert_eq!(goes(&json!({OWNER_WRITES_THERE:["https://rooms.example.org person=Mia"]}).to_string()), (0, 0));
        // Taken out while the picture was being made.
        let (asked, sent) = (RefCell::new(0), RefCell::new(0));
        Pace::default().beat(0, 0, &|| { *asked.borrow_mut() += 1; *asked.borrow() == 1 }, &|| Some(json!({"v": 1})), &|_, _| { *sent.borrow_mut() += 1; (204, None) }, &|_| ());
        assert_eq!((asked.into_inner(), sent.into_inner()), (2, 0));
        let _ = std::fs::remove_dir_all(global);
    }

    // danger: secret: he says No, the home does not answer just then, and the names of this computer stand there on.
    #[test]
    fn after_no_the_empty_one_goes_until_the_home_took_it_and_then_nothing() {
        let (yes, up) = (RefCell::new(true), RefCell::new(true));
        let (sent, kept) = (RefCell::new(Vec::new()), RefCell::new(None));
        let mut pace = Pace::default();
        let mut run = |from: u64, to: u64, wall: i64| for now in from..to {
            pace.beat(now, wall, &|| *yes.borrow(), &|| Some(json!({"v": 1, "at": 5_000, "fleet": "mill", "agents": [{"name": "kim"}]})),
                &|body, empty| { sent.borrow_mut().push((now, empty, body.to_owned())); (if *up.borrow() { 204 } else { 503 }, None) }, &|at| *kept.borrow_mut() = at);
        };
        run(0, 10, 6_000);
        assert_eq!((sent.take().len(), *kept.borrow()), (1, Some(5_000)), "one stands there, and that is written down");
        *yes.borrow_mut() = false;
        *up.borrow_mut() = false;
        // The clock was set back since, and a home takes none older than what it has.
        run(10, 100, 1_000);
        *up.borrow_mut() = true;
        run(100, 1_000, 1_000);
        let took = sent.take();
        assert_eq!(took.iter().map(|(now, empty, _)| (*now, *empty)).collect::<Vec<_>>(), [(15, true), (75, true), (135, true)], "again until it took it, and nothing after that");
        for (_, _, body) in &took {
            assert_eq!(serde_json::from_str::<Value>(body).unwrap(), json!({"v": 1, "at": 5_001, "fleet": "taken back", "console": null, "needs": [], "agents": [], "activity": [], "machines": [], "plans": [], "counts": {}}));
        }
        assert_eq!(*kept.borrow(), None);
        // After a day it has forgotten by itself.
        let mut old = Pace { stands: Some(5_000), ..Pace::default() };
        old.beat(0, 5_000 + FORGETS, &|| false, &|| None, &|_, _| panic!("nothing is owed any more"), &|at| assert_eq!(at, None));
        assert_eq!(old.stands, None);
    }
}
