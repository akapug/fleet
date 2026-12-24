//! `workgc`'s land-record fixtures, compiled into the crate only for tests — the `#[path]` include in workgc.rs gates
//! this file on `#[cfg(any(test, feature = "test-support"))]`, and fleetd-tasks' `test-support` feature is what the
//! integration tests' dev-dependency turns on (fleetd-infra's tests/support/ pattern). It writes `<folder>/landdoc.json`,
//! the [`LandDoc`] duty 5's logs answer, the shape the front's bound [`LandReader`] serves: this crate does not parse the
//! landing logs, so a test names the record it means instead of writing log lines for a reader it cannot reach.

use super::{bind_land_reader, LandDoc, LandReader};
use std::fs;
use std::path::Path;

/// The [`LandReader`] of a folder that keeps its [`LandDoc`] as JSON at `landdoc.json`: an absent
/// file reads as an empty record, while an unreadable or corrupt file fails closed (`unreadable`).
pub fn land_doc_file_reader() -> LandReader {
    std::sync::Arc::new(|folder: &Path| {
        let doc = match fs::read(folder.join("landdoc.json")) {
            Ok(bytes) => serde_json::from_slice::<LandDoc>(&bytes).unwrap_or_else(|_| LandDoc::unreadable()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LandDoc::default(),
            Err(_) => LandDoc::unreadable(),
        };
        std::sync::Arc::new(doc)
    })
}

/// Write `doc` as the folder's `landdoc.json` and bind the file reader — the fixture write the land-record tests share.
pub fn land_doc_write(folder: &Path, doc: &LandDoc) {
    fs::create_dir_all(folder).expect("the fixture folder is made");
    fs::write(folder.join("landdoc.json"), serde_json::to_string(doc).expect("the fixture doc writes"))
        .expect("the fixture doc lands");
    bind_land_reader(land_doc_file_reader());
}

/// `lands`' (branch, handed-in tip, author seat) landings as the folder's `landdoc.json` — the doc duty 5's logs answer
/// for a change asked and landed — with the file reader bound.
pub fn land_doc_fixture(folder: &Path, lands: &[(&str, &str, &str)]) {
    let mut doc = LandDoc::default();
    for (branch, tip, author) in lands {
        doc.seats.insert(branch.to_string(), author.to_string());
        doc.lanes.entry(branch.to_string()).or_default().insert(tip.to_string());
        doc.rows.insert(tip.to_string(), serde_json::json!({"project": "toy", "lane": branch, "seat": author,
            "commit": "c".repeat(40), "at": "1970-01-01T00:00:00Z"}));
    }
    land_doc_write(folder, &doc);
}
