//! Node history: the per-box history page (fab capacity, cores claimed, jobs, memory and box load over time) served by the
//! console as /node-history, and its data as /node-history/history.json. Both are the files example-project's node-history
//! collector writes every vitals pass (history.json, and history.html copied beside it) under
//! `console.node_history_dir`; the console draws nothing of its own, so the page here and on the vitals site are one
//! page over one document. The page fetches the data from the address the `history-src` meta names, which this module
//! sets. A missing or unreadable file is a page that says UNKNOWN and why, never an empty chart.
//!
//! THE REQUEST PATH SPAWNS NOTHING: two bounded no-follow file reads.

use crate::http::HttpResponse;
use crate::render::esc;
use crate::settings::ConsoleSettings;
use fleetd_infra::fs::read_no_follow;
use std::path::{Path, PathBuf};

pub const PATH: &str = "/node-history";
pub const DATA_PATH: &str = "/node-history/history.json";
const PAGE_FILE: &str = "history.html";
const DATA_FILE: &str = "history.json";
const PAGE_CAP: u64 = 1 << 20;

/// `console.node_history_dir` with a leading ~ read from HOME.
pub fn dir(settings: &ConsoleSettings) -> PathBuf {
    let raw = settings.node_history_dir.trim();
    match (raw.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(raw),
    }
}

fn read(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    match read_no_follow(path, cap, false) {
        Ok((_, true)) => Err(format!("{}: over the {cap}-byte bound", path.display())),
        Ok((bytes, false)) => Ok(bytes),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn respond(status: u16, content_type: &str, body: Vec<u8>, head_only: bool) -> HttpResponse {
    HttpResponse { status, content_type: content_type.into(), body, extra_headers: String::new(), head_only }
}

/// The page with the data address named in its head, so its fetch reads /node-history/history.json here.
pub fn page_html(page: &str) -> String {
    let meta = format!(r#"<meta name="history-src" content="{DATA_PATH}">"#);
    match page.find("<head>") {
        Some(i) => format!("{}{meta}{}", &page[..i + 6], &page[i + 6..]),
        None => format!("{meta}{page}"),
    }
}

fn unknown_page(why: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>node history · UNKNOWN</title></head><body>\
         <h1>Node history</h1><p>UNKNOWN: {}</p><p>example-project's node-history collector writes this page and its data every vitals \
         pass; <code>console.node_history_dir</code> names where. <a href=\"/nodes\">Nodes</a></p></body></html>",
        esc(why)
    )
}

/// /node-history (the page) and /node-history/history.json (its data); None for any other path.
pub(crate) fn serve(path: &str, settings: &ConsoleSettings, head_only: bool) -> Option<HttpResponse> {
    let d = dir(settings);
    if path == PATH || path == "/node-history/" {
        let html = match read(&d.join(PAGE_FILE), PAGE_CAP) {
            Ok(b) => page_html(&String::from_utf8_lossy(&b)),
            Err(why) => unknown_page(&why),
        };
        return Some(respond(200, "text/html; charset=utf-8", html.into_bytes(), head_only));
    }
    if path == DATA_PATH {
        return Some(match read(&d.join(DATA_FILE), settings.node_history_max_bytes as u64) {
            Ok(b) => respond(200, "application/json", b, head_only),
            Err(why) => respond(503, "application/json",
                                serde_json::json!({"state": "UNKNOWN", "why": why}).to_string().into_bytes(), head_only),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(dir: &Path) -> ConsoleSettings {
        ConsoleSettings { node_history_dir: dir.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-node-history-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 12-12: the owner asked for the vitals site's node history in the console. The console serves the page and the
    /// document example-project's collector writes, the page told where its data lives here.
    #[test]
    fn serves_the_collectors_page_and_document_and_points_the_page_at_its_data_here() {
        let d = scratch("ok");
        std::fs::write(d.join("history.html"), "<!doctype html><html><head><title>t</title></head><body>x</body></html>").unwrap();
        std::fs::write(d.join("history.json"), r#"{"jobs":[["gate-host-a",1,2,4.0]]}"#).unwrap();
        let s = settings(&d);
        let page = serve("/node-history", &s, false).unwrap();
        let html = String::from_utf8(page.body).unwrap();
        assert_eq!((page.status, page.content_type.as_str()), (200, "text/html; charset=utf-8"));
        assert!(html.starts_with(r#"<!doctype html><html><head><meta name="history-src" content="/node-history/history.json"><title>"#), "{html}");
        let data = serve("/node-history/history.json", &s, false).unwrap();
        assert_eq!((data.status, data.body), (200, br#"{"jobs":[["gate-host-a",1,2,4.0]]}"#.to_vec()));
        assert!(serve("/nodes", &s, false).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_file_is_unknown_with_its_path_never_an_empty_page() {
        let d = scratch("missing");
        let s = settings(&d);
        let page = serve("/node-history", &s, false).unwrap();
        let html = String::from_utf8(page.body).unwrap();
        assert!(html.contains("UNKNOWN: ") && html.contains("history.html"), "{html}");
        let data = serve("/node-history/history.json", &s, false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data.body).unwrap();
        assert_eq!((data.status, v["state"].as_str()), (503, Some("UNKNOWN")));
        assert!(v["why"].as_str().unwrap().contains("history.json"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
