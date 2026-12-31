//! The small picture of the present for a project's home (chat.home_look, fleetd_line::look): On You, Agents, Landed, Work,
//! Nodes and Capacity in one answer, for the owner of the line's key. It leaves this computer, so it holds what a visitor without a session
//! reads there ([`crate::signed::hide`] over the pages' own rows) and less: no file, address, secret or session's id in a title.
//!
//! Nothing is read here that a page does not hold: what is past its time is read again behind it, as behind a draw.
use super::*;
use crate::home_work::{seat_bucket, work_row, TaskRows};
use crate::pages_people_trace::{agents_of, state_shown, tasks_of};
use serde_json::json;

/// Seconds back that a landing, a closed task or an answer still counts as lately, and how many of them go.
const LATELY_S: f64 = 86_400.0;
const LATELY: usize = 40;
const TITLE_CHARS: usize = 200;
/// How long the owner's list may keep a picture waiting; after it the one of before counts, as on Home.
const WAITS_FOR: Duration = Duration::from_millis(500);

impl Console {
    /// The picture, in the names fleetd_line::look sends. `tasks`: the rows under way and those closed in the last day. None:
    /// the agents or what waits for him were not read yet, for an empty list would say that there are none. Any other part that did
    /// not read is null.
    pub fn picture(&self, tasks: &TaskRows) -> Option<Value> {
        let settings = self.effective_settings();
        let (global, now) = (self.store.global_dir(), fleetd_infra::time::UtcTimestamp::now()?.as_unix_f64());
        let ms = |at: f64| json!((at * 1000.0) as i64);
        // All four are asked for at once, so that a new front has them soon.
        let (seats, nodes, landed) = (self.held_or_asked("seats"), self.held_or_asked("nodes"), self.held_or_asked("landed"));
        let (seats, age) = seats.filter(|(held, _)| held.state == "ok")?;
        let (needs, mut lately) = self.decisions.as_ref()?.pictured(&settings, now - LATELY_S, Instant::now() + WAITS_FOR).ok()?;
        let tasks: Vec<Value> = tasks().ok()?.iter().map(|row| {
            let mut shown = work_row(row);
            shown["at"] = row["closed"]["at"].clone();
            shown["seat"] = row["closed"]["by"].clone();
            shown
        }).collect();
        let (ended, active): (Vec<Value>, Vec<Value>) = tasks.into_iter().partition(|row| row["at"].is_number());
        lately.extend(ended.into_iter().map(|mut row| { row["kind"] = "closed".into(); row }));

        let mut agents: Vec<(u8, Value)> = agents_of(seats.facts.get("records")?.as_array()?).map(|r| {
            let field = |key: &str| r[key].as_str().unwrap_or("");
            // The words of the Agents page; two of them the picture has no word for, so they are said in full.
            let (at, state, word) = match seat_bucket(&global, r, now) {
                Some("working") => (0, "working", None),
                Some("listening") => (2, "waiting", None),
                Some("down") => (1, "down", None),
                Some("cut_off") => (1, "down", Some("Cut off")),
                Some("resting") => (3, "resting", None),
                Some(_) => (3, "resting", Some("Not read")),
                None => (3, "resting", Some(state_shown(field("state"), r))),
            };
            let doing = word.or_else(|| tasks_of(&active, field("seat")).first()?.0["title"].as_str());
            let since = match state {
                "working" => r["started_at"].as_f64(),
                "down" => r["down_since"].as_f64(),
                _ => None,
            }.or_else(|| Some(now - age as f64 - r["last_turn_age"].as_f64()?));
            (at, json!({"seat": field("seat"), "project": field("project"), "family": r["family"], "model": r["model"].as_str().filter(|word| *word != "unknown"), "role": r["role"], "state": state, "title": doing, "at": since}))
        }).collect();
        agents.sort_by(|a, b| (a.0, a.1["seat"].as_str()).cmp(&(b.0, b.1["seat"].as_str())));

        if let Some((landed, _)) = &landed {
            // When a landing was taken out again is said by the landing log alone; the page only says that it was.
            let out: std::collections::HashMap<String, f64> = crate::engine_lands::read(&global).unwrap_or_default().iter()
                .flat_map(|p| p.said.landed.iter().filter(|l| l.out_at_ms > 0).map(|l| (l.commit.to_string(), l.out_at_ms as f64 / 1000.0)).collect::<Vec<_>>()).collect();
            for row in landed.facts.get("rows").and_then(Value::as_array).into_iter().flatten() {
                let text = |key: &str| row[key].as_str().unwrap_or("");
                let said = |kind: &str, at: f64| json!({"kind": kind, "at": at, "seat": text("author"), "project": text("project"), "title": row["subject"]});
                lately.extend(crate::decisions::stamp_epoch(text("ts")).map(|at| said("landed", at)));
                lately.extend(out.get(text("sha")).map(|at| said("broke", *at)));
            }
        }
        lately.retain(|row| row["at"].as_f64().is_some_and(|at| (now - LATELY_S..=now + 60.0).contains(&at)));
        lately.sort_by(|a, b| b["at"].as_f64().unwrap_or(0.0).total_cmp(&a["at"].as_f64().unwrap_or(0.0)));
        lately.truncate(LATELY);

        // Under the pages' own names, so that each field is judged as it is there.
        let machines = nodes.filter(|(held, _)| held.state == "ok").map(|(held, _)| crate::nodes_page::pictured(&held, &settings, now));
        let agents: Vec<Value> = agents.into_iter().map(|(_, row)| row).collect();
        let (mut needs, owner) = (needs, self.decisions.as_ref().map_or("", |d| d.owner_name()));
        for row in needs.iter_mut().chain(&mut lately).filter(|row| row["seat"] == owner) { row["seat"] = "you".into(); }
        let mut page = PageData::ready(Vec::new(), Map::from_iter([("records".to_owned(), json!(agents)), ("entries".to_owned(), json!(needs)), ("rows".to_owned(), json!(lately)), ("nodes".to_owned(), json!(machines))]));
        crate::signed::hide(&mut page);
        let text = |row: &Value, key: &str| row[key].as_str().map(bare).unwrap_or_default();
        let time = |row: &Value| row["at"].as_f64().map_or(Value::Null, ms);
        let rows = |key: &str| page.facts.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        let count = |state: &str| agents.iter().filter(|row| row["state"] == state).count();
        Some(json!({
            "v": 1, "at": ms(now), "fleet": crate::listen::machine_short_hostname(), "console": self.hub_https_base(),
            // A choice's words are for his own signed-in page; a card that stands in a room of that home is marked so on its way
            // there (fleetd_line::look).
            "needs": rows("entries").iter().map(|r| json!({"id": r["id"], "at": time(r), "title": text(r, "title"), "asked_by": text(r, "seat"), "project": text(r, "project"), "choices": [], "here": false})).collect::<Vec<_>>(),
            "agents": rows("records").iter().map(|r| json!({"name": text(r, "seat"), "project": text(r, "project"), "state": r["state"], "doing": text(r, "title"), "since": time(r), "model": r["model"].as_str().map(bare), "lead": r["role"] == "lead"})).collect::<Vec<_>>(),
            "activity": rows("rows").iter().map(|r| json!({"at": time(r), "who": text(r, "seat"), "project": text(r, "project"), "what": r["kind"], "title": text(r, "title")})).collect::<Vec<_>>(),
            "machines": machines.as_ref().map(|_| rows("nodes").iter().map(|r| {
                let mut r = r.clone();
                for key in ["name", "role"] { r[key] = text(&r, key).into(); }
                r["read_at"] = r["read_at"].as_f64().map_or(Value::Null, ms);
                r
            }).collect::<Vec<_>>()),
            "plans": plans_shown(&crate::home_work::page_fact(&self.store, &self.cache, &settings, "quota", |doc| doc)),
            "counts": {"needs": needs.len(), "working": count("working"), "waiting": count("waiting"), "down": count("down"),
                "landed_24h": crate::estate_readers::land_summary(&self.store).ok().map(|s| s.day)},
        }))
    }

    /// What the page `key` holds and how many seconds it is old. Past its time, or not there, it is read behind this.
    fn held_or_asked(&self, key: &'static str) -> Option<(Held, u64)> {
        let claim = match self.cache.lookup(key, self.settings.page_ttl_s(key)) {
            crate::cache::CacheLookup::Fresh(..) => None,
            crate::cache::CacheLookup::Stale { claim, .. } => claim,
            crate::cache::CacheLookup::Miss => self.cache.claim_dated(key, None),
        };
        if let (Some(claim), Some(page)) = (claim, page_by_key(key)) { self.spawn_background_fill(page, key.to_owned(), claim, String::new(), Map::new()); }
        self.cache.held(key)
    }
}

/// How much of each plan is used: Capacity's own rows, one for an account and the window its number there is of. An account is
/// named by who made its plan and a number, the same in every picture. Null, all of it or a number: not read.
fn plans_shown(supply: &Value) -> Option<Vec<Value>> {
    let pools = supply["pools"].as_array()?;
    let ms = |at: &Value| at.as_f64().map(|at| (at * 1000.0) as i64);
    let mut rows: Vec<(&str, &str, &str, &Value)> = pools.iter().flat_map(|pool| {
        let family = crate::signed::family_shown(pool["family"].as_str().unwrap_or(""));
        pool["draw"].as_array().into_iter().flatten().filter_map(move |row| {
            let window = match row["reading"]["window"].as_str() { Some("7d") => "weekly_7d", Some("1d") => "daily", Some("5h") => "session_5h", _ => return None };
            Some((family, row["label"].as_str()?, window, row))
        })
    }).collect();
    rows.sort_by_key(|(family, label, window, _)| (*family, *label, *window));
    rows.dedup_by_key(|(family, label, window, _)| (*family, *label, *window));
    let mut accounts: Vec<(&str, &str)> = rows.iter().map(|(family, label, ..)| (*family, *label)).collect();
    accounts.dedup();
    let shown = |(family, label, window, row): &(&str, &str, &str, &Value)| {
        let number = accounts.iter().filter(|(f, l)| f == family && l <= label).count();
        let (vendor, harness) = if *family == "anthropic" { ("claude", "claude-code") } else { (*family, *family) };
        let (first, rest) = vendor.split_at_checked(1).unwrap_or((vendor, ""));
        json!({"name": format!("{}{rest} {number}", first.to_ascii_uppercase()), "harness": harness, "window": window,
            "used_pct": row["left_pct"].as_f64().map(|left| (100.0 - left).clamp(0.0, 100.0)), "resets_at": ms(&row["reading"]["ends_at"]), "read_at": ms(&row["reading"]["read_at"])})
    };
    (!rows.is_empty() || pools.is_empty()).then(|| rows.iter().map(shown).collect())
}

/// A title or a name as it may leave the house. A visitor's page keeps what a title says; from here a secret, a file, an
/// address and a session's id go too, whoever wrote them into it.
fn bare(said: &str) -> String {
    let said = fleetd_infra::mask::mask_text(said);
    let kept: Vec<&str> = said.split_whitespace().map(|word| if stays_home(word) { "\u{2026}" } else { word }).collect();
    let kept = kept.join(" ");
    match kept.char_indices().nth(TITLE_CHARS) { Some((cut, _)) => format!("{}\u{2026}", &kept[..cut]), None => kept }
}

fn stays_home(word: &str) -> bool {
    word.split(['(', ')', '[', ']', '{', '}', '<', '>', '"', '\'', '`', ',', ';', '=', '|']).map(|part| part.trim_end_matches([':', '.', '!', '?'])).any(|part| {
        let (slashes, last) = (part.matches(['/', '\\']).count(), part.rsplit(['/', '\\']).next().unwrap_or(""));
        // "task/12", "and/or" and a page of this console are no file.
        let file = part.starts_with('~') || slashes > 1 || slashes == 1 && (last.contains('.') || part.starts_with(['/', '\\', '.']) && !crate::registry::served_pages().any(|page| page.path == part));
        let host = part.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(part, |(host, _)| host).to_ascii_lowercase();
        let address = part.parse::<IpAddr>().is_ok() || host.parse::<IpAddr>().is_ok() || host.rsplit('.').take(2).eq(["net", "ts"]) || [".local", ".localhost", ".internal", ".lan"].iter().any(|end| host.ends_with(end));
        // A session, a commit or a digest written out: long, and nothing but hex and dashes.
        let id = part.len() >= 32 && part.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
        file || address || id
    })
}
