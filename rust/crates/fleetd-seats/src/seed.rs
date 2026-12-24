
use crate::identity::{self, FacesRead};
use serde_json::Value;
use std::path::Path;

const JOIN: &str = "\n\n";
const FRAME_SEED_SETTING: &str = "fold.frame_seed_text";
pub const FRAME_SEED_DEFAULT: &str = "Before you continue the work above: say what it is for one level up, and one other way to get that. A fresh context is the cheapest moment to question the frame you inherited.";

pub fn seed_carried(
    state_dir: &Path,
    seat: &str,
    card: &dyn Fn(&str) -> String,
    setting: &dyn Fn(&str) -> Option<String>,
    shipped: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let head = face_line(state_dir, seat).unwrap_or_default();
    let card_text = card(seat);
    let frame = setting(FRAME_SEED_SETTING)
        .or_else(|| shipped(FRAME_SEED_SETTING))
        .unwrap_or_default()
        .trim()
        .to_owned();
    let seed = [head, card_text, frame]
        .into_iter()
        .filter(|block| !block.is_empty())
        .collect::<Vec<_>>()
        .join(JOIN);
    if seed.is_empty() {
        None
    } else {
        Some(seed)
    }
}

/// Compose the fold seed for `seat` from `<global_dir>/settings.json` (falling back to
/// [`FRAME_SEED_DEFAULT`] when omitted, and adding no line when explicitly emptied).
pub fn seed_for_home(global_dir: &Path, state_dir: &Path, seat: &str, card: &dyn Fn(&str) -> String) -> Result<Option<String>, String> {
    let map = match crate::wake::read::read_regular(&global_dir.join("settings.json"))? {
        Some(b) => fleetd_infra::json::decode::<Value>(&b).map_err(|e| format!("settings.json: {e}"))?
            .as_object().cloned().ok_or_else(|| "settings.json is not a JSON object".to_owned())?,
        None => serde_json::Map::new(),
    };
    Ok(seed_carried(state_dir, seat, card,
        &|k| map.get(k).map(|v| v.as_str().unwrap_or("").to_owned()),
        &|k| (k == FRAME_SEED_SETTING).then(|| FRAME_SEED_DEFAULT.to_owned())))
}

fn face_line(state_dir: &Path, seat: &str) -> Option<String> {
    let read = identity::faces_read(&identity::path_for(state_dir));
    let FacesRead::Read(rows) = read else {
        return None;
    };
    let line = identity::faces_line(&rows, &[seat], false);
    if line.is_empty() {
        None
    } else {
        Some(line)
    }
}
