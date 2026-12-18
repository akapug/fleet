//! Diff-hunk line remapping for read-time citation annotations.
//!
//! The line/span remap algebra is adapted from sig-v2 `sig-state/src/narrow.rs`, dual-licensed under MIT OR
//! Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).

use fleetd_infra::regex::Regex;
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffHunkWire {
    pub(crate) old_start: u32,
    pub(crate) old_lines: u32,
    pub(crate) new_start: u32,
    pub(crate) new_lines: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemappedLineWire {
    pub(crate) line: u32,
    pub(crate) delta: i32,
    pub(crate) status: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemappedSpanWire {
    pub(crate) line_start: u32,
    pub(crate) line_end: u32,
    pub(crate) delta: i32,
    pub(crate) status: &'static str,
}

fn hunk_header() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").expect("valid hunk regex"))
}

/// Parse unified-diff hunk headers. Missing counts are git's one-line count; `,0` is a pure insertion/deletion edge.
pub(crate) fn parse_hunk_headers(diff: &str) -> Vec<DiffHunkWire> {
    let mut out = Vec::new();
    for line in diff.lines() {
        let Some(c) = hunk_header().captures(line) else { continue };
        let number = |i: usize, default: u32| c.get(i).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(default);
        out.push(DiffHunkWire {
            old_start: number(1, 0),
            old_lines: number(2, 1),
            new_start: number(3, 0),
            new_lines: number(4, 1),
        });
    }
    out
}

fn line_delta(mapped: i64, original: i64) -> i32 {
    (mapped - original).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

pub(crate) fn remap_line_through_hunks(line: u32, hunks: &[DiffHunkWire]) -> RemappedLineWire {
    let orig = i64::from(line);
    let make = |val: i64, status: &'static str| -> RemappedLineWire {
        let mapped = val.clamp(1, i64::from(u32::MAX));
        RemappedLineWire { line: mapped as u32, delta: line_delta(mapped, orig), status }
    };
    let mut delta: i64 = 0;
    for h in hunks {
        let (old_start, old_lines) = (i64::from(h.old_start), i64::from(h.old_lines));
        let (new_start, new_lines) = (i64::from(h.new_start), i64::from(h.new_lines));
        if old_lines == 0 {
            if old_start >= orig {
                break;
            }
            delta += new_lines;
        } else if orig < old_start {
            break;
        } else if orig - old_start >= old_lines {
            delta += new_lines - old_lines;
        } else if new_lines == 0 {
            return make(new_start, "deleted");
        } else {
            return make(new_start + (orig - old_start).min(new_lines - 1), "modified");
        }
    }
    make(orig + delta, if delta == 0 { "exact" } else { "shifted" })
}

#[allow(dead_code)]
pub(crate) fn remap_span_through_hunks(start: u32, end: u32, hunks: &[DiffHunkWire]) -> RemappedSpanWire {
    let first = remap_line_through_hunks(start, hunks);
    let mut line_start = i64::from(first.line);
    let mut line_end = i64::from(remap_line_through_hunks(end, hunks).line);
    let mut status = first.status;
    let (s64, e64) = (i64::from(start), i64::from(end));
    for h in hunks {
        let (old_start, old_lines) = (i64::from(h.old_start), i64::from(h.old_lines));
        let (new_start, new_lines) = (i64::from(h.new_start), i64::from(h.new_lines));
        if old_start > e64 {
            break;
        }
        if old_lines == 0 {
            if new_lines > 0 && s64 <= old_start && old_start < e64 {
                status = "modified";
            }
            continue;
        }
        let old_end = (old_start + old_lines - 1).min(i64::from(u32::MAX));
        if old_end < s64 {
            continue;
        }
        if new_lines == 0 && old_start <= s64 {
            if old_end >= e64 {
                let ls = line_start.clamp(1, i64::from(u32::MAX)) as u32;
                return RemappedSpanWire { line_start: ls, line_end: ls, delta: first.delta, status: "deleted" };
            }
            line_start = (new_start + 1).min(i64::from(u32::MAX));
        }
        if s64 < e64 && new_lines > 0 && e64 == old_end {
            line_end = (new_start + new_lines - 1).min(i64::from(u32::MAX));
        }
        status = "modified";
    }
    let ls = line_start.clamp(1, i64::from(u32::MAX)) as u32;
    let le = line_end.max(line_start).clamp(1, i64::from(u32::MAX)) as u32;
    RemappedSpanWire { line_start: ls, line_end: le, delta: line_delta(i64::from(ls), s64), status }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(old_start: u32, old_lines: u32, new_start: u32, new_lines: u32) -> DiffHunkWire {
        DiffHunkWire { old_start, old_lines, new_start, new_lines }
    }

    #[test]
    fn insertion_before_a_line_shifts_it() {
        let got = remap_line_through_hunks(4, &[h(1, 0, 2, 2)]);
        assert_eq!((got.line, got.delta, got.status), (6, 2, "shifted"));
    }

    #[test]
    fn untouched_and_insertion_after_a_line_are_exact() {
        for got in [remap_line_through_hunks(3, &[]), remap_line_through_hunks(1, &[h(1, 0, 2, 2)])] {
            assert_eq!(got.status, "exact");
            assert_eq!(got.delta, 0);
        }
    }

    #[test]
    fn a_line_inside_a_changed_hunk_is_modified() {
        let got = remap_line_through_hunks(5, &[h(4, 3, 4, 5)]);
        assert_eq!((got.line, got.delta, got.status), (5, 0, "modified"));
    }

    #[test]
    fn a_line_inside_a_deleted_hunk_is_deleted() {
        let got = remap_line_through_hunks(5, &[h(4, 3, 4, 0)]);
        assert_eq!((got.line, got.status), (4, "deleted"));
    }

    #[test]
    fn unified_diff_headers_parse_with_git_count_defaults() {
        let got = parse_hunk_headers("diff --git a/a b/a\n@@ -4,3 +4,0 @@ x\n@@ -10 +12,2 @@ x\n");
        assert_eq!(got, vec![h(4, 3, 4, 0), h(10, 1, 12, 2)]);
    }
}
