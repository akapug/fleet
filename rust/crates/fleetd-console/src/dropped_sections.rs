//! THE REQUEST PATH SPAWNS NOTHING: the list is static (the retired page is retired; its sections do not move), drawn
//! from this module's own table. The page is a served page in no menu row (crate::registry::UNLISTED, the
//! crate::due_truth precedent), so the console's own shell — doctype, menu, sheet — draws around it exactly as it
//! does for every sibling; it is not a PAGES row, and the board links to it from its own body.

use crate::backing::{PageData, SourceReport};
use crate::registry::{Page, SourceKind};
use crate::render::esc;
use serde_json::{json, Map, Value};
use std::path::Path;

/// The route of the dropped-sections list. Served only while the board's host file names its sources (the same
/// condition crate::console_board answers under, crate::http `Console::serves`); not a PAGES row.
pub const PATH: &str = "/dropped";

/// The page's row: /dropped and its JSON, answered beside the board it documents. Like crate::due_truth::PAGE it is
/// in no menu row — the board's own body carries the link (crate::activity_page).
pub static PAGE: Page = Page {
    key: "dropped",
    path: PATH,
    title: "Dropped sections",
    state: "experimental",
    cli: "this page with ?format=json",
    reader: "dropped_sections.read",
    source: SourceKind::Dropped,
    supports_stream: false,
    parts: &[],
};

/// One section the retired page carried and the console has no home for: its heading, and the reason it is not wired.
struct Dropped {
    heading: &'static str,
    why: &'static str,
}

/// The sections with no console home, in the order the retired page drew them.
const DROPPED: &[Dropped] = &[
    Dropped {
        heading: "Flow — one row per duty, 0–14",
        why: "the duty-flow table (one row per duty, what each duty holds) is drawn by no console page: the board's rows are the estate's readings, not the duty flow. Not wired.",
    },
    Dropped {
        heading: "Seats — drag a seat onto a duty or a ticket",
        why: "the drag-to-assign board (drag a seat onto a duty or a ticket) is the retired page's own interaction; the console's /seats page lists seats and their records, but carries no drag-assign surface. Not wired.",
    },
    Dropped {
        heading: "Assignments — this session",
        why: "the session's drag state (which seat was dragged onto what this session) lives in the retired page's script; the console holds no session assign state. Not wired.",
    },
    Dropped {
        heading: "Instrument — archive parity",
        why: "the archive-parity block (the carry pin, the vendor pin and the tail sweep against the old estate's archive repository) existed only to prove the carry across the move; that repository is dead now and the console reads no parity. Not wired.",
    },
    Dropped {
        heading: "Live strip — the prior-fronts and Python-answers cells",
        why: "two cells inside the ported Live strip compared the estate against the retired generation's Python front (how many prior front units answered, and which unanswered hook rows carried the old client's answered-by label); with no Python front left to compare, the console's live rows carry the native door's own counts only. Not wired.",
    },
    Dropped {
        heading: "Staging",
        why: "the resident staging fleet is retired 12-23: nothing renews its receipt, so the console draws no staging row. The page bench runs with the tests behind main.",
    },
    Dropped {
        heading: "Resident on the hub — the last tick of the resident follower",
        why: "the resident follower is retired estate-wide 12-23: nothing writes its tick table, so the console draws no resident row.",
    },
];

/// The page's PageData: the list is this module's own table, so the read is the table itself, offered under
/// `sections` for `?format=json`. One ready report keeps the page "ok": a static list reads nothing that can fail.
/// The reason rides as `caption`, a name crate::signed keeps for a line of the product itself — under `why` the
/// closed hide rule would strip it for a reader without a session and the page would claim words it never hid.
pub fn read() -> PageData {
    let sections: Vec<Value> = DROPPED
        .iter()
        .map(|d| json!({"heading": d.heading, "caption": d.why}))
        .collect();
    let mut facts = Map::new();
    facts.insert("sections".into(), Value::Array(sections));
    PageData::ready(
        vec![SourceReport::ready("dropped sections", Path::new("<static>"), true, 0)],
        facts,
    )
}

/// The page's body: the list, one row per dropped section, each with its reason. Named so a tooth can assert it
/// carries every heading. The shell (crate::render) draws the doctype, the menu and the sheet around it, as it does
/// for every served page.
pub fn draw() -> String {
    let mut rows = String::new();
    for d in DROPPED {
        rows.push_str(&format!(
            "<tr><th>{}</th><td>{}</td></tr>",
            esc(d.heading),
            esc(d.why)
        ));
    }
    format!(
        "<h1>Dropped sections</h1>\
         <p>Sections the retired page carried that the console has no home for. Each is named here with its reason, so \
         nothing vanishes silently. <a href=\"/progress\">Activity</a></p>\
         <table>{rows}</table>"
    )
}
