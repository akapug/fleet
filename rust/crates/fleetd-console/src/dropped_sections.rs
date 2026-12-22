//! THE REQUEST PATH SPAWNS NOTHING: the list is static (the retired page is retired; its sections do not move), drawn
//! from this module's own table. The page is a standalone route (crate::node_history's precedent), not a PAGES row,
//! and the progress board links to it from its own body.

use crate::http::HttpResponse;
use crate::render::esc;

/// The route of the dropped-sections list. Served beside the board; not a PAGES row.
pub const PATH: &str = "/dropped";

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
];

/// The page's HTML: the list, one row per dropped section, each with its reason. Named so the board can link it and a
/// tooth can assert it answers and carries every heading.
pub fn html() -> String {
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
         nothing vanishes silently. <a href=\"/progress\">Progress board</a></p>\
         <table>{rows}</table>"
    )
}

/// `/dropped` (the page); None for any other path. The route answers only beside the board (crate::http dispatches it
/// while the board's host file names its sources), so a console with no board answers 404 here too.
pub(crate) fn serve(path: &str, head_only: bool) -> Option<HttpResponse> {
    if path == PATH || path == "/dropped/" {
        return Some(HttpResponse {
            status: 200,
            content_type: "text/html; charset=utf-8".into(),
            body: html().into_bytes(),
            extra_headers: String::new(),
            head_only,
        });
    }
    None
}