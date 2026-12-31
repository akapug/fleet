//! What waits for an answer of an agent here, for the post door: read from the files the lines keep, never written.

use crate::state::{State, BIGGEST};
use crate::QUESTIONS;
use fleetd_chat::{names, post, postop::Question, store::slug};
use std::path::Path;

/// The questions that stand as rows in `room` for `seat` and have no answer yet, the oldest first. None when a file does not
/// read that may hold one: nobody guesses then.
pub fn open_questions(global: &Path, room: &str, seat: &str) -> Option<Vec<Question>> {
    let files = match std::fs::read_dir(global.join(".state").join("room-line")) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let (mut open, now) = (Vec::new(), fleetd_infra::time::now_epoch() as i64);
    for file in files {
        let path = file.ok()?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let bytes = match fleetd_infra::fs::read_no_follow(&path, BIGGEST, false) {
            Ok((bytes, _)) => bytes,
            // Put aside by its line just now.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let Ok(state) = serde_json::from_slice::<State>(&bytes) else {
            // A damaged one is in doubt where it names the room, and where questions come by default: it may be cut off before that.
            if room.ends_with(QUESTIONS) || String::from_utf8_lossy(&bytes).contains(room) { return None } else { continue }
        };
        let limit = state.local_limit_s();
        open.extend(state.items.into_iter().filter(|i| slug(&i.place) == slug(room) && names::recipient_matches(&i.seat, seat) && limit.is_none_or(|limit| now - i.at < limit)).filter_map(|i| {
            let row = i.row?;
            Some((i.at, Question { his: post::home_row_id(&i.asker, &i.event).as_ref() == Some(&row), row, asker: i.asker, asked: i.asked }))
        }));
    }
    open.sort_by_key(|(at, _)| *at);
    Some(open.into_iter().map(|(_, question)| question).collect())
}
