//! The settings the voice reads, afresh for each turn.

use super::tone::Tone;
use fleetd_chat::settings::Settings as ChatSettings;
#[cfg(test)]
use serde_json::{json, Map, Value};

/// Virtual DM seat name for the fast voice front lane.
const DEFAULT_FRONT_SEAT: &str = "voice-front";
/// What the Calls page says while no model is named.
pub(crate) const NO_MODEL: &str = "Calls need a model that answers: set console.voice_front_url.";
/// Default model name sent to the fast front OpenAI-compatible endpoint (`console.voice_front_model`).
const DEFAULT_FRONT_MODEL: &str = "qwenlocal";
/// Default ordinary chat room for forwarded deep asks (`console.voice_front_room`).
pub(super) const DEFAULT_FRONT_ROOM: &str = "main";
/// Default fast-model HTTP timeout in seconds (`console.voice_front_timeout_s`).
const DEFAULT_TIMEOUT_S: f64 = 4.0;
const MIN_TIMEOUT_S: f64 = 0.2;
const MAX_TIMEOUT_S: f64 = 15.0;
/// Default follow-up wait budget in seconds.
const DEFAULT_WAIT_S: f64 = 600.0;

/// Runtime snapshot of the voice-front settings read from `settings.json`.
#[derive(Clone, Debug)]
pub(crate) struct FrontConfig {
    pub url: String,
    pub model: String,
    pub seat: String,
    pub room: String,
    pub lead: String,
    pub timeout_s: f64,
    pub wait_s: f64,
    /// What commands and agents call the man she speaks to.
    pub his_names: Vec<String>,
    /// `console.voice_card_yes`: whether a plain yes he speaks on a bound phone call rules the card just read aloud.
    pub card_yes: bool,
    /// Default starting tone before the owner changes it by word (persisted in `<state>/voice-calls/tone`).
    pub tone: Tone,
}

/// The settings with which a test of another module gives the voice a model at `url` that answers in one piece.
#[cfg(test)]
pub(crate) fn asks_at(url: &str) -> Map<String, Value> {
    [("console.voice_front_url", url), ("console.voice_front_room", "main")].into_iter().map(|(k, v)| (k.to_owned(), json!(v))).collect()
}

pub(super) fn no_longer_heeded(settings: &ChatSettings) -> Vec<&'static str> {
    let set = |key: &str| settings.foreign(key).is_some_and(|v| v.as_str().is_some_and(|path| !path.is_empty()) || v.as_bool() == Some(true));
    ["console.voice_one_loop", "console.voice_front_loop_md", "land.late.node_seat"].into_iter().filter(|key| set(key)).collect()
}

impl FrontConfig {
    /// Read the voice-front configuration from `settings` (one pass, all catalog bounds clamped).
    pub(crate) fn read(settings: &ChatSettings) -> Self {
        let text = |k: &str, default: &str| -> String {
            settings
                .foreign(k)
                .and_then(|v| v.as_str().map(str::to_owned))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default.to_owned())
        };
        let opt_text = |k: &str| -> String {
            settings
                .foreign(k)
                .and_then(|v| v.as_str().map(str::to_owned))
                .map(|s| s.trim().to_owned())
                .unwrap_or_default()
        };
        let num = |k: &str, default: f64, min: f64, max: f64| -> f64 {
            settings
                .foreign(k)
                .and_then(|v| v.as_f64().filter(|n| n.is_finite()))
                .unwrap_or(default)
                .clamp(min, max)
        };

        Self {
            url: opt_text("console.voice_front_url"),
            model: text("console.voice_front_model", DEFAULT_FRONT_MODEL),
            seat: DEFAULT_FRONT_SEAT.to_owned(),
            room: text("console.voice_front_room", DEFAULT_FRONT_ROOM),
            lead: opt_text("console.voice_front_lead"),
            timeout_s: num("console.voice_front_timeout_s", DEFAULT_TIMEOUT_S, MIN_TIMEOUT_S, MAX_TIMEOUT_S),
            wait_s: DEFAULT_WAIT_S,
            his_names: settings.foreign("chat.owner_names").into_iter().flat_map(|v| v.as_array().cloned().unwrap_or_default()).filter_map(|n| n.as_str().map(|n| n.trim().to_owned())).filter(|n| !n.is_empty()).collect(),
            card_yes: settings.foreign("console.voice_card_yes").and_then(|v| v.as_bool()).unwrap_or(false),
            tone: Tone::default(),
        }
    }

    /// True when an upstream model URL is configured so the voice-front DM lane is active.
    pub(crate) fn enabled(&self) -> bool {
        !self.url.is_empty()
    }
}
