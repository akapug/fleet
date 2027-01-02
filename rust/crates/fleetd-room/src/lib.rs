//! The rules of shared rooms, kept apart from every place they run in. The unit that decides is one PROJECT.
//!
//! [`CallContext::decide`] is one pure call: what the project holds ([`Snapshot`]) and what is asked ([`Request`]) go in,
//! a [`Decision`] comes out as plain data. No file, clock, thread, random or network. A home (the program that holds the
//! rows) does this:
//! 1. it loads the project, its head and its floor, and calls it;
//! 2. on [`Decision::Load`] it loads exactly that into the same snapshot and calls again;
//! 3. a [`Commit`] it writes whole or not at all, and only if head and revision are still those the snapshot said; else
//!    it starts again at 1;
//! 4. it gives the [`Answer`], then asks every open line of the project what it gets now ([`Op::Pull`]).
//!
//! The rows are the truth: [`fold`] over them, from the first one on, gives the [`Project`] again.
//! [`wire`] is the only file that reads or writes the JSON other programs see.

pub mod people;
mod rules;
mod types;
pub mod wire;

pub use rules::carry::{back, split, CarriedBy, Move, Moved, Moving, PART_MESSAGES};
pub use rules::edit::take_gone_words;
pub use rules::names::{call_word, called, calls, has_unlisted_call, leave_to_people, shown, word_key};
pub use rules::owed::owed;
pub use rules::breaks_a_line;
pub use rules::tell::Tell;
pub use rules::words::SearchWords;
pub use rules::{fold, fold_message, work_id};
pub use types::*;
