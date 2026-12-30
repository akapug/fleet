//! `ChatPage::dm_with` writes his row into the lane, builds a digest from what the console already holds, and hands the turn
//! to a worker of its own: no HTTP handler waits for a model. The worker streams the quick local model's plain words, a row
//! for each piece of its answer, which the page reads out as it comes (`console_voice.js`). Lines that begin with @ are
//! not read out: they look something up, ask an agent, or pass an order of his on in his own words. When an agent is asked,
//! the worker watches the room (`RoomWatch` and `WakePlane`) and tells him the answer.
//!
//! One file for each thing it does:
//! - [`settings`], [`briefing`], [`rules`], [`prompt`]: what the model is told;
//! - [`front`], [`restart`], [`after_call`]: what the console holds of it, takes up after a start, and gives the lead after a call;
//! - [`heard`], [`his_words`], [`names`]: what the microphone heard and what the owner means by it;
//! - [`turn`], with [`line`] (straight to one agent), [`told_by_code`] (no model is asked) and [`tone`]: one turn of his;
//! - [`stream`], [`parser`], [`her_words`]: the model's words, and which of them he hears;
//! - [`look_rounds`], [`lookups`], [`asked_time`], [`projects`], [`landed`], [`find`]: what is looked up for him;
//! - [`outgoing`], [`room_watch`], [`answers`]: orders and asks going out, and what comes back;
//! - [`say`], [`call_sheet`], [`call_record`]: the rows she writes and what a call remembers; [`text`]: small helpers of all of them.

pub(crate) mod after_call;
pub(crate) mod answers;
pub(crate) mod asked_time;
pub(crate) mod briefing;
pub(crate) mod call_record;
pub(crate) mod call_sheet;
pub(crate) mod find;
pub(crate) mod front;
pub(crate) mod heard;
pub(crate) mod her_words;
pub(crate) mod his_words;
pub(crate) mod landed;
pub(crate) mod line;
pub(crate) mod look_rounds;
pub(crate) mod lookups;
pub(crate) mod names;
pub(crate) mod outgoing;
pub(crate) mod parser;
pub(crate) mod projects;
pub(crate) mod prompt;
pub(crate) mod restart;
pub(crate) mod room_watch;
pub(crate) mod rules;
pub(crate) mod say;
pub(crate) mod settings;
pub(crate) mod stream;
pub(crate) mod text;
pub(crate) mod told_by_code;
pub(crate) mod tone;
pub(crate) mod turn;
