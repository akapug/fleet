//! Markdown parsing for the map index's journal and doc folds: a doc's title, and the best section a query's terms
//! land in.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Instant;

use super::{has_all, read_bounded, wcount, SectionBest, MAX_FILE_READ_BYTES};

// ---------------------------------------------------------------- Markdown Parsing

fn match_heading(line: &str) -> Option<&str> {
    let b = line.as_bytes();
    let mut hashes = 0usize;
    while hashes < b.len() && hashes < 6 && b[hashes] == b'#' {
        hashes += 1;
    }
    if hashes == 0 || hashes >= b.len() {
        return None;
    }
    let rest = &line[hashes..];
    let first = rest.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    Some(rest.trim())
}

pub fn md_title(path: &Path) -> (usize, String) {
    let Ok(f) = File::open(path) else {
        return (1, String::new());
    };
    let reader = BufReader::new(f);
    let mut first: Option<(usize, String)> = None;
    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        if line_no > 40 {
            break;
        }
        let Ok(line) = line_res else {
            break;
        };
        if let Some(head) = match_heading(&line) {
            return (line_no, head.to_string());
        }
        let t = line.trim();
        let head_prefix: String = t.chars().take(20).collect();
        if first.is_none() && !t.is_empty() && t != "---" && !head_prefix.contains(':') {
            first = Some((line_no, t.to_string()));
        }
    }
    first.unwrap_or((1, String::new()))
}

pub(super) struct BestSection {
    pub(super) line: usize,
    pub(super) head: String,
    pub(super) text: String,
    pub(super) whole: bool,
    pub(super) occ: usize,
}

pub(super) fn best_section(path: &Path, terms: &[String], until: Instant) -> Result<BestSection, &'static str> {
    if Instant::now() > until {
        return Err("timeout");
    }
    let raw = read_bounded(path, MAX_FILE_READ_BYTES).map_err(|_| "io")?;
    if Instant::now() > until {
        return Err("timeout");
    }
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let lows: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    if Instant::now() > until {
        return Err("timeout");
    }
    let joined_all = lows.join("\n");
    if !has_all(&joined_all, terms) {
        return Ok(BestSection {
            line: 1,
            head: String::new(),
            text: String::new(),
            whole: false,
            occ: 0,
        });
    }
    // Split into sections at headings.
    let mut secs: Vec<(usize, String, Vec<usize>)> = Vec::new();
    let mut cur: (usize, String, Vec<usize>) = (1, String::new(), Vec::new());
    for (i, line) in lines.iter().enumerate() {
        let line_no = i + 1;
        if line_no % 4096 == 0 && Instant::now() > until {
            return Err("timeout");
        }
        if let Some(h) = match_heading(line) {
            secs.push(cur);
            cur = (line_no, h.to_string(), Vec::new());
        }
        cur.2.push(line_no);
    }
    secs.push(cur);

    let mut best: Option<SectionBest> = None;
    for (idx, (start, head, body)) in secs.into_iter().enumerate() {
        if idx % 16 == 0 && Instant::now() > until {
            return Err("timeout");
        }
        let sec_low = body
            .iter()
            .filter_map(|&ln| lows.get(ln.saturating_sub(1)).map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let n_all = has_all(&sec_low, terms);
        let occ: usize = terms.iter().map(|t| wcount(&sec_low, t, false)).sum();
        if occ > 0 {
            let key = (n_all, occ);
            let replace = match &best {
                None => true,
                Some((bk, _, _, _)) => key > *bk,
            };
            if replace {
                best = Some((key, start, head, body));
            }
        }
    }

    let Some(((whole, occ), start, head, body)) = best else {
        return Ok(BestSection {
            line: 1,
            head: String::new(),
            text: String::new(),
            whole: false,
            occ: 0,
        });
    };
    let top_ln = body
        .iter()
        .copied()
        .max_by_key(|&ln| {
            let l = lows.get(ln.saturating_sub(1)).map(String::as_str).unwrap_or("");
            terms.iter().map(|t| wcount(l, t, true)).sum::<usize>()
        })
        .unwrap_or(start);
    let top_text = lines
        .get(top_ln.saturating_sub(1))
        .copied()
        .unwrap_or("")
        .to_string();
    Ok(BestSection {
        line: start,
        head,
        text: top_text,
        whole,
        occ,
    })
}
