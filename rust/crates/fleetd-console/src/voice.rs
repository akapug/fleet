//! `ChatPage::dm_with` writes his row into the lane and hands the turn to a worker of its own: no HTTP handler waits for a model.
//! The voice is an agent like the others: the quick local model speaks while it writes, a row for each sentence, which the page
//! reads out as it comes (`console_voice.js`), and has one tool, `run`, for a fleet, fab or cv command. What he wants done goes to
//! an agent by `fleet dm`, with his own words; the worker watches the room (`RoomWatch` and `WakePlane`) and tells him the answer.
//!
//! One file for each thing it does:
//! - [`one_loop`], with the page [`rules`] reads and [`settings`]: the model, its words and its commands;
//! - [`turn`], with [`line`] (straight to one agent) and [`tone`]: one turn of his;
//! - [`heard`], [`names`]: what the microphone heard, and whom a spoken name means;
//! - [`stream`], [`her_words`]: the model's words, and which of them he hears;
//! - [`outgoing`], [`room_watch`], [`answers`]: what goes to an agent, and what comes back;
//! - [`front`], [`restart`], [`after_call`]: what the console holds of it, takes up after a start, and gives the lead after a call;
//! - [`say`], [`call_sheet`], [`call_record`]: the rows she writes and what a call remembers; [`text`]: small helpers of all of them.

pub(crate) mod after_call;
pub(crate) mod answers;
pub(crate) mod call_record;
pub(crate) mod call_sheet;
pub(crate) mod front;
pub(crate) mod heard;
pub(crate) mod her_words;
pub(crate) mod his_words;
pub(crate) mod line;
pub(crate) mod names;
pub(crate) mod one_loop;
pub(crate) mod outgoing;
pub(crate) mod restart;
pub(crate) mod room_watch;
pub(crate) mod rules;
pub(crate) mod say;
pub(crate) mod settings;
pub(crate) mod stream;
pub(crate) mod text;
pub(crate) mod tone;
pub(crate) mod turn;
