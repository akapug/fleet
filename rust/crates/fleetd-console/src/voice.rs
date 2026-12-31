//! `ChatPage::dm_with` writes his row into the lane, builds a digest from what the console already holds, and hands the turn
//! to a worker of its own: no HTTP handler waits for a model. The worker streams the quick local model's plain words, a row
//! for each piece of its answer, which the page reads out as it comes (`console_voice.js`). Lines that begin with @ are
//! not read out: they look something up, ask an agent, or pass an order of his on in his own words. When an agent is asked,
//! the worker watches the room (`RoomWatch` and `WakePlane`) and tells him the answer.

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
pub(crate) mod one_loop;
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
