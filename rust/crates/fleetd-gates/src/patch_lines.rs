
pub(crate) enum Row<'a> {
    /// A new-side path ("/dev/null" for a deletion); the lines after it are this file's.
    File(String),
    /// An added line: its number in the new file, and its bytes without the "+".
    Line(usize, &'a [u8]),
    /// The change to a file git shows as binary.
    Binary,
}

pub(crate) fn added(diff: &[u8]) -> Result<Vec<Row<'_>>, String> {
    let (mut at, mut left, mut named, mut out) = (0usize, 0usize, false, Vec::new());
    for raw in diff.split(|b| *b == b'\n') {
        match raw.first() {
            Some(b'+') if left > 0 => {
                out.push(Row::Line(at, &raw[1..]));
                (at, left) = (at + 1, left - 1);
            }
            Some(b' ') if left > 0 => (at, left) = (at + 1, left - 1), // context, which diff.interHunkContext can bring in
            Some(b'@') => {
                (at, left) = new_side(&String::from_utf8_lossy(raw)).filter(|_| named && left == 0).ok_or("a hunk header does not read")?;
            }
            Some(b'+') => {
                let p = raw.strip_prefix(b"+++ ").ok_or("an added line lies outside every hunk")?;
                let p = String::from_utf8_lossy(p);
                out.push(Row::File(p.strip_prefix("b/").unwrap_or(&p).to_owned()));
                named = true;
            }
            _ if raw.starts_with(b"Binary files ") || raw.starts_with(b"GIT binary patch") => out.push(Row::Binary),
            _ => {}
        }
    }
    if left > 0 { Err("the patch ends inside a hunk".to_owned()) } else { Ok(out) }
}

/// `@@ -a,b +c,d @@`: (c, d), d being 1 when it is left out.
fn new_side(header: &str) -> Option<(usize, usize)> {
    let side = header.strip_prefix("@@ -")?.split(' ').nth(1)?.strip_prefix('+')?;
    let (at, count) = side.split_once(',').unwrap_or((side, "1"));
    Some((at.parse().ok()?, count.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_that_does_not_add_up_is_an_error_never_a_shorter_list() {
        let head = "--- a/x\n+++ b/x\n";
        let rows = |t: &str| added(format!("{head}{t}").as_bytes()).map(|r| r.len());
        assert_eq!(rows("@@ -1 +1 @@ fn a\n-old\n+new\n\\ No newline at end of file\n@@ -4,2 +3,0 @@\n--- a\n-b\n"), Ok(2));
        for bad in ["@@ -1 +1,2 @@\n+one\n", "@@ -0,0 +1 @@\n+one\n+two\n", "@@ garbled @@\n+one\n"] {
            assert!(rows(bad).is_err(), "{bad}");
        }
    }
}
