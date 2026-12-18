//! The group a page belongs to is its family of related pages. Everything experimental is one `Experimental` group, so
//! the old `Fleet` menu's experimental tail is no longer mixed in with the pages that work.

/// The nav's groups, top to bottom. A group absent from a page's `group` field is not drawn.
pub const GROUPS: &[&str] = &["Work", "Fleet", "Signals", "Config", "History", "Experimental"];

