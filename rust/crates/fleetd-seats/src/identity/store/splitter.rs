//! The SQL statement splitter: one statement per element, or `SCHEMA_UNSAFE`.
//!
//! The contract is `storage.py`'s, not a general SQL parser's: whitespace between statements is
//! trimmed off the end of the statement it follows, and a tail with nothing but whitespace is not a
//! statement. Anything left over that is not whitespace is `SCHEMA_UNSAFE`, because the schema check
//! compares the manifest a reference database builds from exactly these strings.

use super::{code, StoreError};

/// ```
/// use fleetd_seats::identity::store::splitter::split;
/// assert_eq!(split("CREATE TABLE a (x INTEGER);\n-- note\nCREATE TABLE b (y TEXT);").unwrap().len(), 2);
/// assert!(split("CREATE TABLE a (x INTEGER)").is_err());
/// ```
pub fn split(sql: &str) -> Result<Vec<String>, StoreError> {
    let bytes = sql.as_bytes();
    let (mut statements, mut start) = (Vec::new(), skip_leading(bytes, 0));
    let (mut i, mut quote, mut line_comment) = (start, None::<u8>, false);
    while i < bytes.len() {
        let b = bytes[i];
        if line_comment {
            if b == b'\n' { line_comment = false; }
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if b == q {
                if bytes.get(i + 1) == Some(&q) { i += 2; continue; }
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'-' if bytes.get(i + 1) == Some(&b'-') => { line_comment = true; i += 2; continue; }
            b';' if !inside_trigger(&bytes[start..=i]) => {
                statements.push(sql[start..=i].trim().to_owned());
                start = skip_leading(bytes, i + 1);
                i = start;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if quote.is_some() {
        return Err(StoreError::new(code::SCHEMA_UNSAFE, "the schema file ends inside a quoted string"));
    }
    if !sql[start..].trim().is_empty() {
        return Err(StoreError::new(code::SCHEMA_UNSAFE, "the schema file ends with an unterminated statement"));
    }
    Ok(statements)
}

/// The first byte at or after `from` that is not whitespace and not inside a `--` line comment.
fn skip_leading(bytes: &[u8], mut i: usize) -> usize {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
        if bytes[i..].starts_with(b"--") {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
            continue;
        }
        return i;
    }
}

/// Whether the text since the last boundary opens a trigger body (`... BEGIN`) that the `;` just seen is still inside.
fn inside_trigger(run: &[u8]) -> bool {
    let text = String::from_utf8_lossy(run);
    let mut words = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty());
    if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("CREATE")) { return false; }
    let next = words.by_ref().find(|w| !(w.eq_ignore_ascii_case("TEMP") || w.eq_ignore_ascii_case("TEMPORARY")));
    if !next.is_some_and(|w| w.eq_ignore_ascii_case("TRIGGER")) { return false; }
    words.fold(0i32, |d, w| d + i32::from(w.eq_ignore_ascii_case("BEGIN")) - i32::from(w.eq_ignore_ascii_case("END"))) > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trigger_body_with_semicolons_stays_one_statement() {
        let text = "CREATE TRIGGER t BEFORE UPDATE ON x BEGIN SELECT RAISE(ABORT, 'no'); END;\n";
        let parts = split(text).unwrap();
        assert_eq!(parts.len(), 1);
        assert!(parts[0].ends_with("END;"));
    }

    #[test]
    fn a_semicolon_inside_a_string_or_a_comment_is_not_a_boundary() {
        let text = "-- a comment; with a semicolon\nCREATE TABLE a (x TEXT DEFAULT 'a;b');\n";
        let parts = split(text).unwrap();
        assert_eq!(parts.len(), 1);
        assert!(parts[0].starts_with("CREATE TABLE"), "a leading comment must not lead a statement");
        assert!(parts[0].contains("'a;b'"));
    }

    #[test]
    fn a_doubled_quote_inside_a_string_is_the_escape() {
        let text = "INSERT INTO a VALUES ('it''s; fine');\n";
        assert_eq!(split(text).unwrap().len(), 1);
    }

    #[test]
    fn a_double_quoted_identifier_may_hold_a_semicolon() {
        let text = "CREATE TABLE \"a;b\" (x INTEGER);\n";
        let parts = split(text).unwrap();
        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("\"a;b\""));
    }

    #[test]
    fn an_unterminated_tail_is_refused() {
        let err = split("CREATE TABLE a (x INTEGER)").unwrap_err();
        assert_eq!(err.code, code::SCHEMA_UNSAFE);
    }

    #[test]
    fn an_unterminated_quote_is_refused() {
        let err = split("CREATE TABLE a (x TEXT DEFAULT 'open);\n").unwrap_err();
        assert_eq!(err.code, code::SCHEMA_UNSAFE);
    }

    #[test]
    fn a_blank_tail_is_not_a_statement() {
        assert_eq!(split("SELECT 1;\n\n  \n").unwrap(), vec!["SELECT 1;".to_owned()]);
    }
}
