
use crate::line::Line;
use crate::state::{Disk, State};
use crate::wire::Home;
use crate::{Join, SELF};
use fleetd_chat::fleets::LOCAL_FLEET_ID;
use fleetd_infra::crypto;
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// What the old home signed, as far as it is read here.
#[derive(Deserialize)]
struct Word {
    phase: String,
    old_project: String,
    old_address: String,
    new_address: String,
    new_project: String,
    follower: String,
    ids: BTreeMap<String, String>,
    owner_is: Option<String>,
}

/// LINE.moving.json: the switch that is on its way.
#[derive(Serialize, Deserialize)]
pub(crate) struct Moving {
    /// The address the line had.
    pub(crate) old: String,
    said: Value,
    /// The key for the new home is in the vault.
    kept: bool,
    /// Until when the new home let us in, in milliseconds; 0: it did not say.
    until: u64,
}

impl Moving {
    pub(crate) fn leaves(&self, join: &Join) -> bool {
        self.old == join.url && self.word().is_some_and(|word| word.new_address.trim_end_matches('/') != join.url)
    }

    fn word(&self) -> Option<Word> {
        serde_json::from_value(self.said["word"].clone()).ok()
    }

    /// Whether the state of `home` is that of a line at `url` which this switch had written already.
    pub(crate) fn explains(&self, url: &str, home: &str) -> bool {
        self.old == url && self.word().is_some_and(|w| w.new_address.trim_end_matches('/') == home)
    }
}

impl Disk {
    fn moving_path(&self) -> std::path::PathBuf {
        self.said_dir().with_extension("moving.json")
    }

    pub(crate) fn moving(&self) -> Option<Moving> {
        read_moving(&self.moving_path())
    }

    fn keep_moving(&self, moving: &Moving) -> Result<(), String> {
        let bytes = serde_json::to_vec(moving).map_err(|e| e.to_string())?;
        replace_atomic(&self.moving_path(), &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the move was not written down: {e}"))
    }

    fn moved_all(&self) -> Result<(), String> {
        std::fs::remove_file(self.moving_path()).map_err(|e| format!("the move stays written down: {e}"))
    }
}

fn read_moving(path: &std::path::Path) -> Option<Moving> {
    let (bytes, _) = read_no_follow(path, crate::state::BIGGEST, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn publishing(global: &std::path::Path, join: &Join, home: &str) -> bool {
    let path = global.join(".state/room-line").join(format!("{}.moving.json", join.name));
    read_moving(&path).is_some_and(|moving| moving.explains(&join.url, home))
}

/// Where the line stood before it followed, and what the old home's ids are at the new one: for words written down for the old.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Before {
    pub from: String,
    pub ids: BTreeMap<String, String>,
    pub was_self: bool,
}

impl Before {
    fn was_self(&self) -> bool { self.was_self || self.from == SELF }
}

/// The destination's durable state stands. The front must also have its settings word before it stops SELF.
pub fn replaces_self(global: &std::path::Path, join: &Join) -> bool {
    join.url != SELF && crate::state::written(global, &join.name).is_some_and(|state| {
        state.home == join.url && state.came.is_some_and(|came| came.was_self())
    })
}

/// The ids of the old home as the new one has them.
struct Ids<'a>(&'a BTreeMap<String, String>);

impl Ids<'_> {
    fn one(&self, id: &mut String) {
        if let Some(new) = self.0.get(id.as_str()) { id.clone_from(new); }
    }

    fn some(&self, id: &mut Option<String>) {
        if let Some(id) = id { self.one(id); }
    }

    /// `w-MESSAGE-AGENT`, or what has no such form.
    fn work(&self, work: &mut String) {
        let known = work.strip_prefix("w-").and_then(|rest| {
            self.0.iter().find_map(|(old, new)| Some((rest.strip_suffix(old.as_str())?.strip_suffix('-')?.to_owned(), new)))
        });
        match known {
            Some((mut message, agent)) => {
                self.one(&mut message);
                *work = fleetd_room::work_id(&message, agent);
            }
            None => self.one(work),
        }
    }
}

impl State {
    /// Everything that names something of the old home gets the new home's name for it. A post that is owed keeps its
    /// `request_id`, for the home finds a repeat by it, and loses its mark, for [`Line::save`] to sign it anew.
    fn follow(&mut self, old_project: &str, new_project: &str, ids: &BTreeMap<String, String>) {
        let ids = Ids(ids);
        let project = |p: &mut String| if p == old_project { *p = new_project.to_owned() };
        let item = |item: &mut crate::state::Item| {
            // Its row was written under the old names, and is found under them.
            if item.keyed.is_empty() { item.keyed = format!("{}/{}", item.project, item.work); }
            project(&mut item.project);
            ids.work(&mut item.work);
            for id in [&mut item.event, &mut item.room, &mut item.agent, &mut item.by, &mut item.answers, &mut item.root] { ids.one(id); }
        };
        self.items.iter_mut().for_each(&item);
        self.answered.iter_mut().for_each(|a| item(&mut a.item));
        for owed in &mut self.owed {
            project(&mut owed.project);
            ids.one(&mut owed.room);
            ids.one(&mut owed.agent);
            ids.work(&mut owed.work);
            let said = &mut owed.post.said;
            if let Some(work) = &mut said.work_id { ids.work(work); }
            for id in [&mut said.reply_to, &mut said.card_id, &mut said.agent_id, &mut said.target] { ids.some(id); }
            said.mentions.iter_mut().flatten().for_each(|id| ids.one(id));
            owed.post.mark = None;
            if let Some(from) = &mut owed.from { ids.one(&mut from.event); }
        }
        self.done.iter_mut().chain(self.asked.iter_mut()).for_each(|work| ids.work(work));
        self.left_out.iter_mut().for_each(|id| ids.one(id));
        self.stood.iter_mut().chain(self.gone.iter_mut()).for_each(|row| ids.one(&mut row.event));
        self.rooms = std::mem::take(&mut self.rooms).into_iter().map(|(mut id, name)| { ids.one(&mut id); (id, name) }).collect();
        if let Some((id, _)) = &mut self.opens { new_project.clone_into(id); }
        self.cards.follow(&|id| ids.one(id), &|work| ids.work(work));
        ids.some(&mut self.note.id);
        ids.some(&mut self.morning.id);
        // Known again with the first look at the new home.
        (self.calls, self.closed) = Default::default();
        (self.after, self.shut, self.took_list) = (None, false, false);
        self.stay = Default::default();
    }
}

impl<H: Home> Line<'_, H> {
    /// An ordinary line looks hourly. A failed open or a moved post gets a look promptly, then at most every 30 s.
    pub(crate) fn ask_moved(&mut self, now: i64, recovering: bool) -> Result<(), String> {
        if self.keep.is_none() || self.rejoin.is_none() || self.gone {
            return Ok(());
        }
        if self.move_asked.is_some_and(|(at, was_recovering)| {
            (now == at) || now.saturating_sub(at) < if !recovering { 3600 } else if was_recovering { 30 } else { 0 }
        }) {
            return Ok(());
        }
        // Only a previously opened project can follow. The roster look also fills in `me`
        // for older lines, even when the home has stopped listing the project.
        if self.state.opens.as_ref().is_none_or(|(id, _)| id.is_empty()) { return Ok(()); }
        self.move_asked = Some((now, recovering));
        // A follower must also be able to sign its rejoin request. Without a machine
        // identity it cannot follow or post a signed recovery notice.
        let Some(seed) = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())? else { return Ok(()) };
        let keys: Vec<String> = if self.join.url == SELF {
            vec![crypto::hex_encode(&crypto::ed25519_public_key(&seed))]
        } else {
            self.known().into_iter().filter(|k| k.fleet == LOCAL_FLEET_ID).map(|k| k.key).collect()
        };
        if keys.is_empty() {
            if recovering {
                let text = format!("Line {} cannot check for a move without its home's trusted identity. `fleet room knows {}` shows the key to compare with its owner and say yes to.", self.join.name, self.join.project);
                self.tell_once(&format!("room-line-move-nokey/{}", self.join.name), &text)?;
            }
            return Ok(());
        }
        if self.state.me.is_empty() {
            if recovering {
                self.tell_once(&format!("room-line-move-noidentity/{}", self.join.name), &format!("Line {} cannot check for a move because this Fleet cannot prove who it is there: join it anew.", self.join.name))?;
            }
            return Ok(());
        }
        let (200, Some(said)) = self.home.moved() else { return Ok(()) };
        let Some(word) = self.believed(&said, &keys)? else { return Ok(()) };
        // Later again where the new home has no key for us yet.
        let Some((key, until)) = self.new_key(&word)? else { return Ok(()) };
        let moving = Moving { old: self.join.url.clone(), said, kept: false, until };
        self.disk.keep_moving(&moving)?;
        self.switch(moving, Some(key), now)
    }

    /// A switch that was killed on its way goes on. -> whether the line has left this home.
    pub(crate) fn resume(&mut self, now: i64) -> Result<bool, String> {
        let Some(moving) = self.disk.moving() else { return Ok(self.gone) };
        let new = moving.word().map(|w| w.new_address.trim_end_matches('/').to_owned());
        // A person gave the line another address in between: his word stands.
        if self.join.url != moving.old && Some(&self.join.url) != new.as_ref() {
            self.disk.moved_all()?;
            return Ok(false);
        }
        self.switch(moving, None, now)?;
        Ok(self.gone)
    }

    /// Bind the word to the trusted home and the project and follower we already know.
    fn believed(&mut self, said: &Value, keys: &[String]) -> Result<Option<Word>, String> {
        let Ok(word) = serde_json::from_value::<Word>(said["word"].clone()) else { return Ok(None) };
        let old = self.join.url.as_str();
        // One address and nothing behind it that the word of the line would take for a part of its own.
        let near = !word.new_address.contains(|c: char| c.is_whitespace() || c.is_control()) && Join::read(&format!("{}={}", self.join.project, word.new_address)).is_ok_and(|to| to.url != SELF && to.url != old);
        // SELF is bound to our machine key and old project, not the console's changeable listen address.
        let ours = old == SELF || word.old_address.trim_end_matches('/') == old;
        if said["v"] != 1 || word.phase != "moved" || word.follower.is_empty()
            || word.old_project.is_empty() || word.new_project.is_empty() || !near
        {
            return Ok(None);
        }
        let signed = fleetd_infra::json::encode_compact_sorted(&said["word"]).map_err(|e| e.to_string())?;
        let signed = [b"fleet-room-move/1\n".as_slice(), signed.as_bytes()].concat();
        let sig: Option<[u8; 64]> = said["sig"].as_str().and_then(crypto::hex_decode_lower).and_then(|s| s.try_into().ok());
        let holds = sig.is_some_and(|sig| keys.iter().any(|key| crypto::hex_decode_lower(&key.to_lowercase()).and_then(|k| <[u8; 32]>::try_from(k).ok()).is_some_and(|key| crypto::ed25519_verify(&key, &signed, &sig))));
        if !holds { return Ok(None); }
        if word.follower != self.state.me || self.state.opens.as_ref().is_none_or(|(id, _)| *id != word.old_project) {
            return Ok(None);
        }
        if !ours {
            self.tell_once(&format!("room-line-move-address/{}", self.join.name), &format!("The room of line {} has moved, but its signed old address differs from the address you joined. Nothing was moved. Check with its owner and join it anew.", self.join.name))?;
            return Ok(None);
        }
        Ok(Some(word))
    }

    /// A key of our own at the new home, and until when; none while it gives none.
    fn new_key(&self, word: &Word) -> Result<Option<(String, u64)>, String> {
        let Some(seed) = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())? else { return Ok(None) };
        let (200, Some(got)) = self.home.follow_key(word.new_address.trim_end_matches('/'), &word.new_project, &seed) else { return Ok(None) };
        if got["project"].as_str() != Some(word.new_project.as_str()) { return Ok(None); }
        let key = got["key"].as_str().filter(|key| key.len() >= 8 && key.bytes().all(|b| b.is_ascii_graphic()));
        Ok(key.map(|key| (key.to_owned(), got["until"].as_u64().unwrap_or(0))))
    }

    /// The steps after the word is written down: the vault, the state in one write, the word of the setting, and the end.
    fn switch(&mut self, mut moving: Moving, mut key: Option<String>, now: i64) -> Result<(), String> {
        let (Some(word), Some(keep), Some(rejoin)) = (moving.word(), self.keep.clone(), self.rejoin.clone()) else { return Ok(()) };
        let new = word.new_address.trim_end_matches('/').to_owned();
        if self.join.url == new && !moving.kept {
            return Err("the replacement line stands before its key was kept".into());
        }
        if self.state.home != new {
            if !moving.kept && key.is_none() {
                let Some((again, until)) = self.new_key(&word)? else { return Err("the new home gives no key yet".into()) };
                (key, moving.until) = (Some(again), until);
            }
            // Share the join/leave hold with side senders. The journal fences them even after a kill
            // between vault replacement and state publication. Rejoin takes this hold itself later.
            let _publication = LockGuard::try_exclusive(&self.store.settings_root().join("room-join.lock"))
                .map_err(|e| format!("the line cannot publish its move: {e}"))?;
            if !moving.kept {
                keep(&format!("room-line-{}", self.join.name), key.as_deref().unwrap_or_default())?;
                moving.kept = true;
                self.disk.keep_moving(&moving)?;
            }
            let mut state = self.state.clone();
            state.follow(&word.old_project, &word.new_project, &word.ids);
            let was_self = state.home == SELF || state.came.as_ref().is_some_and(Before::was_self);
            state.came = Some(Before { from: state.home.clone(), ids: word.ids.clone(), was_self });
            state.home = new.clone();
            state.me.clear();
            let before = std::mem::replace(&mut self.state, state);
            if let Err(why) = self.save(now) {
                self.state = before;
                return Err(why);
            }
        }
        // Only the old worker is finished. If the setting already changed when it died, the new worker cleans up and serves.
        self.gone = self.join.url != new;
        let old = Join { url: moving.old, ..self.join.clone() };
        // Only the caller list uses the person who pressed Allow. Historical authors (including
        // the old owner) and queued posts retain the ordinary ids translation above.
        let mut callers = word.ids;
        callers.remove(fleetd_chat::fleets::OWNER);
        if let Some(id) = word.owner_is { callers.insert(fleetd_chat::fleets::OWNER.into(), id); }
        rejoin(&old, &new, &callers)?;
        let mut text = if old.url == SELF {
            let room = self.state.opens.as_ref().map_or(old.project.as_str(), |(_, name)| name);
            format!("Your room {room} is on {new} now.")
        } else {
            let mut text = format!("Line {} followed its room to {new}.", old.name);
            if moving.until != 0 {
                let until = fleetd_infra::time::epoch_ts((moving.until / 1000) as i64);
                text.push_str(&format!(" You are in there until {until}, sign in to stay."));
            }
            text
        };
        let allowed = if self.gone { old.follow_callers(&callers) } else { self.join.callers.clone() };
        if allowed == crate::Callers::Named(Vec::new()) {
            text.push_str(&format!(" Nobody can call its agents until the owner adds their new caller id to `callers=` on line {}.", old.name));
        }
        self.tell_once(&format!("room-line-moved/{}/{new}", old.name), &text)?;
        self.disk.moved_all()
    }

    /// One row of this Fleet in the line's room, said once under `once`.
    fn tell_once(&self, once: &str, text: &str) -> Result<(), String> {
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())?;
        fleetd_chat::post::machine_row(&self.store, &self.join.room, fleetd_chat::post::RELAY, text, seed.as_ref(), Some(once)).map(|_| ()).map_err(|e| e.to_string())
    }
}
