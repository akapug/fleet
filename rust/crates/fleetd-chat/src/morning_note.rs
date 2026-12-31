
use crate::ownerclock::OwnerClock;
use crate::post::{self, PostOptions};
use crate::read::read_room_all;
use crate::store::{dm_room, ChatStore};
use fleetd_infra::time::parse_ts_epoch;

const ASK_SENDER: &str = "bones";

/// A lead's reply to today's morning-note ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub row_id: String,
    pub text: String,
    pub at: i64,
}

/// What `lead` sent to the asker since today's ask for `project`: its newest DM that begins with `Morning note for
/// PROJECT:`, the words the ask names (`fleetd-planner` planlead/morning_note.rs), so no other DM of it ever goes out.
/// Returns `None` if no ask row stands for today or if `lead` has not answered it.
pub fn read_today(store: &ChatStore, project: &str, lead: &str, now: i64) -> Option<Answer> {
    let day = OwnerClock::of(&store.settings()).day(now);
    let key = format!("morning-note:{project}:{day}");
    let ask = post::keyed_row(store, &dm_room(lead), ASK_SENDER, &key).ok()??;
    let asked = parse_ts_epoch(&ask.ts)?;
    let begins = format!("morning note for {}:", project.to_lowercase());
    read_room_all(store, &dm_room(ASK_SENDER)).ok()?.into_iter().rev().find_map(|row| {
        let at = parse_ts_epoch(&row.ts).filter(|at| *at >= asked)?;
        if row.redacted.is_some() || !row.from.eq_ignore_ascii_case(lead) {
            return None;
        }
        let said = row.text.as_deref()?.trim_start();
        let head = said.get(..begins.len()).filter(|head| head.eq_ignore_ascii_case(&begins))?;
        let text = said[head.len()..].trim().to_owned();
        let row_id = row.id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| row.ts.clone());
        (!text.is_empty()).then_some(Answer { row_id, text, at: at.floor() as i64 })
    })
}

/// Tell `lead` once in its DM why its morning-note reply `row_id` was kept back, by `kind` alone
/// (never echoing the held words). Keyed per `(project, day, row_id)` so it never repeats.
pub fn tell_held(store: &ChatStore, project: &str, lead: &str, day: &str, row_id: &str, kind: &str) {
    let room = dm_room(lead);
    let key = format!("morning-note-held:{project}:{day}:{row_id}");
    if post::keyed_row(store, &room, ASK_SENDER, &key).ok().flatten().is_some() {
        return;
    }
    let text = format!(
        "Morning note for {project} ({day}) was kept back: {kind}. Send it again without that, in the same form."
    );
    let opts = PostOptions { row_key: Some(key), ..PostOptions::default() };
    if let Err(why) = post::post(store, &room, ASK_SENDER, &text, &opts) {
        eprintln!("fleetd morning note: could not tell {lead} why {project}'s note was held: {why}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_lead_sent_the_asker_and_tells_held_once_without_echo() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-morning-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"clock.zone":"UTC"}"#).unwrap();
        let store = ChatStore::new(&chat, &dir).with_settings_root(&dir);
        let room = dm_room("lantern-lead");
        let now = 1_798_700_700;
        post::post(
            &store,
            &room,
            ASK_SENDER,
            "[ASK] Morning note",
            &PostOptions {
                row_key: Some("morning-note:lantern:2026-12-31".into()),
                ts_override: Some("2026-12-31T07:05:00Z".into()),
                ..PostOptions::default()
            },
        )
        .unwrap();
        let sent = |from: &str, at: &str, text: &str| {
            post::dm(&store, ASK_SENDER, from, text, &PostOptions { ts_override: Some(at.into()), ..PostOptions::default() }).unwrap().1
        };
        sent("lantern-lead", "2026-12-30T07:10:00Z", "Morning note for lantern: yesterday's.");
        sent("lantern-lead", "2026-12-31T07:06:00Z", "A word for you alone.");
        sent("lantern-lead", "2026-12-31T07:07:00Z", "Morning note for harbor: another project's.");
        sent("harbor-lead", "2026-12-31T07:08:00Z", "Morning note for lantern: not its lead's.");
        assert_eq!(read_today(&store, "lantern", "lantern-lead", now), None, "nothing of these is today's note");
        let reply = sent("lantern-lead", "2026-12-31T07:10:00Z", "Morning note for Lantern: Night builds are green. Fixed the stale cache.");
        let ans = read_today(&store, "lantern", "lantern-lead", now).expect("the note must read");
        assert_eq!(ans.row_id, reply.id.unwrap());
        assert_eq!(ans.text, "Night builds are green. Fixed the stale cache.");
        assert_eq!(ans.at, 1_798_701_000);

        tell_held(&store, "lantern", "lantern-lead", "2026-12-31", &ans.row_id, "a quotation");
        tell_held(&store, "lantern", "lantern-lead", "2026-12-31", &ans.row_id, "a quotation");
        let rows = read_room_all(&store, &room).unwrap();
        let held_rows: Vec<_> = rows.iter().filter(|r| r.text.as_deref().is_some_and(|t| t.contains("kept back: a quotation"))).collect();
        assert_eq!(held_rows.len(), 1, "held notice must be posted once");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
