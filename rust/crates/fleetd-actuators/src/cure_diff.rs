//! Shared unified-diff hunk parser for the cure modules (`cure_rules`, `cure_edits`, `cure_beside`, `fire_cure`).

/// One unified-diff hunk: old/new paths, old/new line ranges, and body lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffHunk<'a> {
    /// Target path (`+++ b/PATH`, falling back to `diff --git a/X b/Y` then `--- a/PATH`). Empty for a deleted file.
    pub path: &'a str,
    /// Source path (`--- a/PATH`, falling back to `diff --git a/X b/Y` then `+++ b/PATH`).
    pub old_path: &'a str,
    pub old_from: usize,
    pub old_len: usize,
    pub new_from: usize,
    pub new_len: usize,
    pub lines: Vec<&'a str>,
}

fn parse_range(raw: &str) -> Option<(usize, usize)> {
    let trimmed = raw.trim_start_matches(['-', '+']);
    let (from, many) = trimmed.split_once(',').unwrap_or((trimmed, "1"));
    Some((from.parse().ok()?, many.parse().ok()?))
}

/// Parse every unified-diff hunk in `patch` once.
///
/// Tracks the remaining old/new line counts of the active hunk so body lines beginning with
/// `--- a/` or `+++ b/` (e.g. a deleted `-- a/...` line) are kept inside the hunk rather than
/// mistaken for file headers, while `diff --git ` and `@@ ...` (a model's may carry no numbers) still start the next file/hunk
/// cleanly even on hand- or model-written diffs whose line counts drift.
pub(crate) fn parse_hunks(patch: &str) -> Vec<DiffHunk<'_>> {
    let mut out: Vec<DiffHunk<'_>> = Vec::new();
    // new_path: none while no `+++` line named it, empty for `+++ /dev/null`.
    let (mut old_path, mut new_path, mut git_path) = ("", None::<&str>, "");
    let (mut in_hunk, mut left_old, mut left_new) = (false, 0usize, 0usize);

    for line in patch.lines() {
        if let Some(both) = line.strip_prefix("diff --git a/") {
            git_path = both.split_once(" b/").map_or("", |(_, b)| b.trim_end());
            (old_path, new_path, in_hunk, left_old, left_new) = ("", None, false, 0, 0);
            continue;
        }
        if line.starts_with("diff --git ") {
            (old_path, new_path, git_path, in_hunk, left_old, left_new) = ("", None, "", false, 0, 0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            let mut parts = rest.split(' ');
            let (old_from, old_len) = parts.next().and_then(parse_range).unwrap_or((1, 0));
            let (new_from, new_len) = parts
                .next()
                .filter(|s| s.starts_with('+'))
                .and_then(parse_range)
                .unwrap_or((old_from, old_len));
            let resolved_new = new_path.unwrap_or(if git_path.is_empty() { old_path } else { git_path });
            let resolved_old = if !old_path.is_empty() {
                old_path
            } else if !git_path.is_empty() {
                git_path
            } else {
                new_path.unwrap_or("")
            };
            out.push(DiffHunk {
                path: resolved_new,
                old_path: resolved_old,
                old_from,
                old_len,
                new_from,
                new_len,
                lines: Vec::new(),
            });
            (in_hunk, left_old, left_new) = (true, old_len, new_len);
            continue;
        }
        if in_hunk && (left_old > 0 || left_new > 0) {
            if let Some(hunk) = out.last_mut() {
                hunk.lines.push(line);
            }
            match line.as_bytes().first() {
                Some(b'-') => left_old = left_old.saturating_sub(1),
                Some(b'+') => left_new = left_new.saturating_sub(1),
                Some(b'\\') => {}
                _ => {
                    left_old = left_old.saturating_sub(1);
                    left_new = left_new.saturating_sub(1);
                }
            }
            continue;
        }
        if line == "--- /dev/null" {
            (old_path, in_hunk) = ("", false);
        } else if let Some(p) = line.strip_prefix("--- a/") {
            (old_path, in_hunk) = (p.trim_end(), false);
        } else if line == "+++ /dev/null" {
            (new_path, in_hunk) = (Some(""), false);
        } else if let Some(p) = line.strip_prefix("+++ b/") {
            (new_path, in_hunk) = (Some(p.trim_end()), false);
        } else if in_hunk && matches!(line.as_bytes().first(), Some(b' ' | b'+' | b'-' | b'\\')) {
            // Preserve trailing lines of a model-generated hunk whose declared count was short.
            if let Some(hunk) = out.last_mut() {
                hunk.lines.push(line);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paths_ranges_and_deleted_header_like_lines_inside_hunk() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,2 +10,2 @@ fn foo()
--- a/not_a_header
+++ b/still_body
 context
diff --git a/src/b.rs b/src/b.rs
--- /dev/null
+++ b/src/b.rs
@@ -0,0 +1,2 @@
+line1
+line2
";
        let hunks = parse_hunks(diff);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].path, "src/a.rs");
        assert_eq!(hunks[0].old_path, "src/a.rs");
        assert_eq!((hunks[0].old_from, hunks[0].old_len, hunks[0].new_from, hunks[0].new_len), (10, 2, 10, 2));
        assert_eq!(hunks[0].lines, vec!["--- a/not_a_header", "+++ b/still_body", " context"]);
        assert_eq!(hunks[1].path, "src/b.rs");
        assert_eq!((hunks[1].new_from, hunks[1].new_len), (1, 2));
        assert_eq!(hunks[1].lines, vec!["+line1", "+line2"]);
    }
}
