//! Extracts commands spawned by Python `-c` / heredoc bodies in a [`Read`] via imported `os` / `subprocess`
//! APIs, feeding literal argv / shell strings through [`read_within`] with the exact same `cwd`,
//! `cwd_unsettled`, `cwds`, `origin`, `host` and `HOME` environment rules as Python's `shellread.py`.
//!
//! Fail-closed contract: any Python body that uses syntax this scanner cannot decode to Python's exact AST answer
//! (non-ASCII NFKC identifiers, `\N{...}` Unicode name escapes, non-UTF-8 byte literals, unbalanced brackets/quotes,
//! or mixed str/bytes concatenation) defers. [`script_spawns_scored`] reports the deferring `parsed.scripts`
//! indices so the caller's own parser can decide just those bodies.

// FLEET_TEST_QUIET = decoding a 120 KiB Python body is held to 500 ms
use super::model::join;
use super::{normpath, read_with_config, Assigns, Command, OverCap, Read, ShellReadConfig, Word};
use std::collections::{BTreeMap, HashMap};

/// `shellread::read_within`: [`read_with_config`] under the same depth and byte bounds.
fn read_within(
    text: &str,
    cwd: Option<&str>,
    environ: &BTreeMap<String, String>,
    max_depth: usize,
    max_bytes: usize,
) -> Result<Read, OverCap> {
    read_with_config(
        text,
        cwd,
        environ,
        ShellReadConfig {
            max_depth,
            max_bytes,
            ..ShellReadConfig::default()
        },
    )
}

/// Sentinel returned when a Python body requires Python's own `ast.parse` for exact parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Defer;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Str(String),
    Bytes(Vec<u8>),
    /// An f-string or t-string (always dynamic as an expression; inner `{...}` expressions are scanned separately).
    FString,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Dot,
    Eq,
    DoubleStar,
    Semi,
    Newline,
    Other,
}

/// Tokenize Python source into flat tokens (at statement level) plus any token streams extracted from `{...}` inside
/// f-strings/t-strings. Returns `Err(Defer)` on any construct that could diverge from Python's lexer/AST.
fn tokenize(src: &str) -> Result<(Vec<Tok>, Vec<Vec<Tok>>), Defer> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut toks = Vec::new();
    let mut fexprs = Vec::new();
    let mut stack: Vec<u8> = Vec::new();

    while i < n {
        let b = bytes[i];
        // Horizontal whitespace.
        if b == b' ' || b == b'\t' || b == b'\x0c' {
            i += 1;
            continue;
        }
        // Line continuation.
        if b == b'\\' {
            if i + 1 < n && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < n && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            return Err(Defer);
        }
        // Comment: skip to end of line (non-ASCII in comments is harmless).
        if b == b'#' {
            while i < n && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        // Newlines: significant only at bracket depth 0.
        if b == b'\n' || b == b'\r' {
            if b == b'\r' && i + 1 < n && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            if stack.is_empty() {
                toks.push(Tok::Newline);
            }
            continue;
        }
        // Non-ASCII outside strings/comments: could be a Python NFKC identifier (e.g. fullwidth `ｏｓ`).
        if b >= 0x80 {
            return Err(Defer);
        }
        // Unprefixed string literal.
        if b == b'\'' || b == b'"' {
            let (tok, next) = lex_string(src, i, false, false, false, &mut fexprs)?;
            toks.push(tok);
            i = next;
            continue;
        }
        // Identifier or prefixed string literal.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            // If immediately followed by non-ASCII, this identifier has non-ASCII chars -> NFKC defer.
            if i < n && bytes[i] >= 0x80 {
                return Err(Defer);
            }
            let word = &src[start..i];
            if i < n && (bytes[i] == b'\'' || bytes[i] == b'"') {
                if let Some((is_raw, is_bytes, is_fmt)) = parse_str_prefix(word) {
                    let (tok, next) = lex_string(src, i, is_raw, is_bytes, is_fmt, &mut fexprs)?;
                    toks.push(tok);
                    i = next;
                    continue;
                }
                // Unknown prefix before a quote is a SyntaxError in Python.
                return Err(Defer);
            }
            toks.push(Tok::Ident(word.to_string()));
            continue;
        }
        // Number literal.
        if b.is_ascii_digit() {
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                i += 1;
            }
            if i < n && bytes[i] >= 0x80 {
                return Err(Defer);
            }
            toks.push(Tok::Other);
            continue;
        }
        // Punctuation and operators.
        match b {
            b'(' => {
                stack.push(b')');
                toks.push(Tok::LParen);
                i += 1;
            }
            b'[' => {
                stack.push(b']');
                toks.push(Tok::LBracket);
                i += 1;
            }
            b'{' => {
                stack.push(b'}');
                toks.push(Tok::LBrace);
                i += 1;
            }
            b')' | b']' | b'}' => {
                if stack.pop() != Some(b) {
                    return Err(Defer);
                }
                toks.push(match b {
                    b')' => Tok::RParen,
                    b']' => Tok::RBracket,
                    _ => Tok::RBrace,
                });
                i += 1;
            }
            b',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            b'.' => {
                toks.push(Tok::Dot);
                i += 1;
            }
            b';' => {
                toks.push(Tok::Semi);
                i += 1;
            }
            b'=' => {
                if i + 1 < n && bytes[i + 1] == b'=' {
                    toks.push(Tok::Other);
                    i += 2;
                } else {
                    toks.push(Tok::Eq);
                    i += 1;
                }
            }
            b':' | b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'@' => {
                // Consume multi-char operators (`==`, `!=`, `:=`, `+=`, `**`, `//`, `<=`, `>=`, `->`, `**=`, `//=`)
                // so `:=` or `!=` or `+=` never leaves a stray `Tok::Eq`.
                if i + 2 < n && matches!(&bytes[i..i + 3], b"**=" | b"//=" | b"<<=" | b">>=") {
                    i += 3;
                    toks.push(Tok::Other);
                } else if b == b'*' && i + 1 < n && bytes[i + 1] == b'*' {
                    i += 2;
                    toks.push(Tok::DoubleStar);
                } else if i + 1 < n
                    && (bytes[i + 1] == b'='
                        || (b == b'/' && bytes[i + 1] == b'/')
                        || (b == b'<' && bytes[i + 1] == b'<')
                        || (b == b'>' && bytes[i + 1] == b'>')
                        || (b == b'-' && bytes[i + 1] == b'>'))
                {
                    i += 2;
                    toks.push(Tok::Other);
                } else {
                    i += 1;
                    toks.push(Tok::Other);
                }
            }
            b'~' => {
                toks.push(Tok::Other);
                i += 1;
            }
            _ => return Err(Defer),
        }
    }
    if !stack.is_empty() {
        return Err(Defer);
    }
    Ok((toks, fexprs))
}

/// Returns `(is_raw, is_bytes, is_fmt_or_template)` for a Python string prefix, or `None` if invalid.
fn parse_str_prefix(word: &str) -> Option<(bool, bool, bool)> {
    match word.to_ascii_lowercase().as_str() {
        "r" => Some((true, false, false)),
        "u" => Some((false, false, false)),
        "b" => Some((false, true, false)),
        "rb" | "br" => Some((true, true, false)),
        "f" | "t" => Some((false, false, true)),
        "rf" | "fr" | "rt" | "tr" => Some((true, false, true)),
        _ => None,
    }
}

fn hex_val(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u32),
        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
        _ => None,
    }
}

fn lex_string(
    src: &str,
    start: usize,
    is_raw: bool,
    is_bytes: bool,
    is_fmt: bool,
    fexprs: &mut Vec<Vec<Tok>>,
) -> Result<(Tok, usize), Defer> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let quote = bytes[start];
    let triple = start + 2 < n && bytes[start + 1] == quote && bytes[start + 2] == quote;
    let delim_len = if triple { 3 } else { 1 };
    let mut i = start + delim_len;

    if is_fmt {
        return lex_fstring(src, i, quote, triple, is_raw, fexprs);
    }

    let mut out_str = String::new();
    let mut out_bytes = Vec::new();
    let body_start = i;

    while i < n {
        let b = bytes[i];
        if !triple && (b == b'\n' || b == b'\r') {
            return Err(Defer);
        }
        if b == quote && (!triple || (i + 2 < n && bytes[i + 1] == quote && bytes[i + 2] == quote)) {
            let end = i + delim_len;
            if is_raw {
                let raw_body = &src[body_start..i];
                if is_bytes {
                    if !raw_body.is_ascii() {
                        return Err(Defer);
                    }
                    return Ok((Tok::Bytes(raw_body.as_bytes().to_vec()), end));
                }
                return Ok((Tok::Str(raw_body.to_string()), end));
            }
            return Ok((
                if is_bytes { Tok::Bytes(out_bytes) } else { Tok::Str(out_str) },
                end,
            ));
        }
        if b == b'\\' {
            if i + 1 >= n {
                return Err(Defer);
            }
            if is_raw {
                // In raw strings, `\` escapes the next character for quote-closing purposes and keeps both chars.
                let nxt = src[i + 1..].chars().next().ok_or(Defer)?;
                i += 1 + nxt.len_utf8();
                continue;
            }
            let esc = bytes[i + 1];
            i += 2;
            match esc {
                b'\n' => continue,
                b'\r' => {
                    if i < n && bytes[i] == b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'\\' => push_byte(&mut out_str, &mut out_bytes, is_bytes, b'\\'),
                b'\'' => push_byte(&mut out_str, &mut out_bytes, is_bytes, b'\''),
                b'"' => push_byte(&mut out_str, &mut out_bytes, is_bytes, b'"'),
                b'a' => push_byte(&mut out_str, &mut out_bytes, is_bytes, 0x07),
                b'b' => push_byte(&mut out_str, &mut out_bytes, is_bytes, 0x08),
                b'f' => push_byte(&mut out_str, &mut out_bytes, is_bytes, 0x0c),
                b'n' => push_byte(&mut out_str, &mut out_bytes, is_bytes, b'\n'),
                b'r' => push_byte(&mut out_str, &mut out_bytes, is_bytes, b'\r'),
                b't' => push_byte(&mut out_str, &mut out_bytes, is_bytes, b'\t'),
                b'v' => push_byte(&mut out_str, &mut out_bytes, is_bytes, 0x0b),
                b'0'..=b'7' => {
                    let mut val = (esc - b'0') as u32;
                    for _ in 0..2 {
                        if i < n && matches!(bytes[i], b'0'..=b'7') {
                            val = val * 8 + (bytes[i] - b'0') as u32;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    if is_bytes {
                        out_bytes.push((val & 0xff) as u8);
                    } else {
                        out_str.push(char::from_u32(val).ok_or(Defer)?);
                    }
                }
                b'x' => {
                    if i + 2 > n {
                        return Err(Defer);
                    }
                    let hi = hex_val(bytes[i]).ok_or(Defer)?;
                    let lo = hex_val(bytes[i + 1]).ok_or(Defer)?;
                    i += 2;
                    let val = (hi << 4) | lo;
                    if is_bytes {
                        out_bytes.push(val as u8);
                    } else {
                        out_str.push(char::from_u32(val).ok_or(Defer)?);
                    }
                }
                b'u' if !is_bytes => {
                    if i + 4 > n {
                        return Err(Defer);
                    }
                    let mut val = 0u32;
                    for k in 0..4 {
                        val = (val << 4) | hex_val(bytes[i + k]).ok_or(Defer)?;
                    }
                    i += 4;
                    out_str.push(char::from_u32(val).ok_or(Defer)?);
                }
                b'U' if !is_bytes => {
                    if i + 8 > n {
                        return Err(Defer);
                    }
                    let mut val = 0u32;
                    for k in 0..8 {
                        val = (val << 4) | hex_val(bytes[i + k]).ok_or(Defer)?;
                    }
                    i += 8;
                    out_str.push(char::from_u32(val).ok_or(Defer)?);
                }
                b'N' if !is_bytes => {
                    // Named Unicode escape `\N{...}`: defer to Python's unicodedata table.
                    return Err(Defer);
                }
                _ => {
                    if is_bytes {
                        if esc >= 0x80 {
                            return Err(Defer);
                        }
                        out_bytes.push(b'\\');
                        out_bytes.push(esc);
                    } else {
                        // Back up one byte to decode the full UTF-8 char after `\`.
                        let ch = src[i - 1..].chars().next().ok_or(Defer)?;
                        i = (i - 1) + ch.len_utf8();
                        out_str.push('\\');
                        out_str.push(ch);
                    }
                }
            }
            continue;
        }
        if is_bytes {
            if b >= 0x80 {
                // Non-ASCII literal byte in `b"..."` is a SyntaxError in Python.
                return Err(Defer);
            }
            if !is_raw {
                out_bytes.push(b);
            }
            i += 1;
        } else {
            let ch = src[i..].chars().next().ok_or(Defer)?;
            if !is_raw {
                out_str.push(ch);
            }
            i += ch.len_utf8();
        }
    }
    Err(Defer)
}

fn push_byte(out_str: &mut String, out_bytes: &mut Vec<u8>, is_bytes: bool, b: u8) {
    if is_bytes {
        out_bytes.push(b);
    } else {
        out_str.push(b as char);
    }
}

/// Lex an f-string / t-string, collecting any `{expr}` inner token streams into `fexprs` so embedded spawn calls
/// (`f"{os.system('find /')}"`) are still discovered while the f-string expression itself remains dynamic.
fn lex_fstring(
    src: &str,
    mut i: usize,
    quote: u8,
    triple: bool,
    is_raw: bool,
    fexprs: &mut Vec<Vec<Tok>>,
) -> Result<(Tok, usize), Defer> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let delim_len = if triple { 3 } else { 1 };

    while i < n {
        let b = bytes[i];
        if !triple && (b == b'\n' || b == b'\r') {
            return Err(Defer);
        }
        if b == quote && (!triple || (i + 2 < n && bytes[i + 1] == quote && bytes[i + 2] == quote)) {
            return Ok((Tok::FString, i + delim_len));
        }
        if b == b'\\' {
            if i + 1 >= n {
                return Err(Defer);
            }
            let ch = src[i + 1..].chars().next().ok_or(Defer)?;
            i += 1 + ch.len_utf8();
            continue;
        }
        if b == b'{' {
            if i + 1 < n && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            // Scan embedded expression up to matching `}` (handling nested brackets and quotes).
            let expr_start = i + 1;
            let (expr_end, after_brace) = scan_fexpr(src, expr_start, is_raw)?;
            let inner = &src[expr_start..expr_end];
            // Strip optional debug `=` suffix (`f"{x=}"` -> `x`).
            let expr_src = inner.trim_end();
            let expr_src = expr_src.strip_suffix('=').unwrap_or(expr_src);
            if !expr_src.trim().is_empty() {
                let (inner_toks, nested_fexprs) = tokenize(expr_src)?;
                fexprs.push(inner_toks);
                fexprs.extend(nested_fexprs);
            }
            i = after_brace;
            continue;
        }
        if b == b'}' {
            if i + 1 < n && bytes[i + 1] == b'}' {
                i += 2;
                continue;
            }
            return Err(Defer);
        }
        let ch = src[i..].chars().next().ok_or(Defer)?;
        i += ch.len_utf8();
    }
    Err(Defer)
}

/// Find `(expr_end, after_closing_brace)` starting right after `{` inside an f-string.
/// Stops `expr_end` before any top-level `!` conversion or `:` format spec, while advancing `after_closing_brace`
/// past the matching `}`.
fn scan_fexpr(src: &str, start: usize, _is_raw: bool) -> Result<(usize, usize), Defer> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = start;
    let mut depth = 0usize;
    let mut expr_end: Option<usize> = None;

    while i < n {
        let b = bytes[i];
        if let Some(end) = expr_end {
            // Inside conversion (`!r`) or format spec (`:.2f`), skip until matching `}` (nested `{...}` allowed in spec).
            if b == b'{' {
                depth += 1;
                i += 1;
            } else if b == b'}' {
                if depth == 0 {
                    return Ok((end, i + 1));
                }
                depth -= 1;
                i += 1;
            } else if b == b'\\' {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if b == b'#' {
            while i < n && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let q = b;
            let tri = i + 2 < n && bytes[i + 1] == q && bytes[i + 2] == q;
            i += if tri { 3 } else { 1 };
            let mut closed = false;
            while i < n {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q && (!tri || (i + 2 < n && bytes[i + 1] == q && bytes[i + 2] == q)) {
                    i += if tri { 3 } else { 1 };
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(Defer);
            }
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                if depth == 0 {
                    return Err(Defer);
                }
                depth -= 1;
                i += 1;
            }
            b'}' => {
                if depth == 0 {
                    return Ok((i, i + 1));
                }
                depth -= 1;
                i += 1;
            }
            b'!' if depth == 0 && i + 1 < n && bytes[i + 1] != b'=' => {
                expr_end = Some(i);
                i += 1;
            }
            b':' if depth == 0 && !(i + 1 < n && bytes[i + 1] == b'=') => {
                expr_end = Some(i);
                i += 1;
            }
            _ => i += 1,
        }
    }
    Err(Defer)
}

fn collect_imports(toks: &[Tok], imports: &mut HashMap<String, String>) {
    let n = toks.len();
    let mut i = 0;
    while i < n {
        match &toks[i] {
            Tok::Ident(kw) if kw == "import" => {
                i += 1;
                while let Some((dotted, next)) = read_dotted(toks, i) {
                    i = next;
                    let alias = if matches!(toks.get(i), Some(Tok::Ident(w)) if w == "as") {
                        if let Some(Tok::Ident(name)) = toks.get(i + 1) {
                            i += 2;
                            Some(name.as_str())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if dotted == "os" || dotted == "subprocess" {
                        let key = alias.unwrap_or(dotted.as_str()).to_string();
                        imports.insert(key, dotted);
                    }
                    if matches!(toks.get(i), Some(Tok::Comma)) {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            Tok::Ident(kw) if kw == "from" => {
                let mut j = i + 1;
                while matches!(toks.get(j), Some(Tok::Dot)) {
                    j += 1;
                }
                let Some((module, after_mod)) = read_dotted(toks, j) else {
                    i += 1;
                    continue;
                };
                if !matches!(toks.get(after_mod), Some(Tok::Ident(w)) if w == "import") {
                    i += 1;
                    continue;
                }
                i = after_mod + 1;
                let parens = matches!(toks.get(i), Some(Tok::LParen));
                if parens {
                    i += 1;
                }
                while i < n {
                    if parens && matches!(toks.get(i), Some(Tok::RParen)) {
                        i += 1;
                        break;
                    }
                    if !parens && matches!(toks.get(i), Some(Tok::Newline | Tok::Semi)) {
                        break;
                    }
                    let Some(Tok::Ident(name)) = toks.get(i) else {
                        if matches!(toks.get(i), Some(Tok::Comma)) {
                            i += 1;
                            continue;
                        }
                        break;
                    };
                    let name = name.clone();
                    i += 1;
                    let alias = if matches!(toks.get(i), Some(Tok::Ident(w)) if w == "as") {
                        if let Some(Tok::Ident(a)) = toks.get(i + 1) {
                            i += 2;
                            Some(a.as_str())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if module == "os" || module == "subprocess" {
                        let key = alias.unwrap_or(name.as_str()).to_string();
                        imports.insert(key, format!("{module}.{name}"));
                    }
                    if matches!(toks.get(i), Some(Tok::Comma)) {
                        i += 1;
                    } else if !parens {
                        break;
                    }
                }
            }
            _ => i += 1,
        }
    }
}

fn read_dotted(toks: &[Tok], mut i: usize) -> Option<(String, usize)> {
    let Tok::Ident(first) = toks.get(i)? else { return None };
    let mut out = first.clone();
    i += 1;
    while matches!(toks.get(i), Some(Tok::Dot)) {
        if let Some(Tok::Ident(part)) = toks.get(i + 1) {
            out.push('.');
            out.push_str(part);
            i += 2;
        } else {
            break;
        }
    }
    Some((out, i))
}

fn is_spawn_api(api: &str) -> bool {
    matches!(
        api,
        "subprocess.run"
            | "subprocess.call"
            | "subprocess.check_call"
            | "subprocess.check_output"
            | "subprocess.Popen"
            | "subprocess.getoutput"
            | "subprocess.getstatusoutput"
            | "os.system"
            | "os.popen"
            | "os.execv"
            | "os.execve"
            | "os.execvp"
            | "os.execvpe"
            | "os.spawnv"
            | "os.spawnve"
            | "os.spawnvp"
            | "os.spawnvpe"
            | "os.posix_spawn"
            | "os.posix_spawnp"
            | "os.execl"
            | "os.execle"
            | "os.execlp"
            | "os.execlpe"
            | "os.spawnl"
            | "os.spawnle"
            | "os.spawnlp"
            | "os.spawnlpe"
    )
}

#[derive(Debug, Clone)]
enum PyExpr {
    Str(String),
    BoolTrue,
    List(Vec<PyExpr>),
    Dynamic,
}

impl PyExpr {
    fn as_word(&self) -> Word {
        match self {
            PyExpr::Str(s) => Word { text: s.clone(), ..Word::default() },
            _ => Word { text: "$computed".to_string(), dynamic: true, ..Word::default() },
        }
    }
}

struct PyCall {
    api: String,
    args: Vec<PyExpr>,
    keywords: Vec<(Option<String>, PyExpr)>,
}

/// Find the matching `)` / `]` / `}` index for the opening bracket at `open_at`.
fn matching_close(toks: &[Tok], open_at: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in toks.iter().enumerate().skip(open_at) {
        match tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a token slice at top-level commas, omitting a single trailing empty slice from a trailing comma.
fn split_top_commas(slice: &[Tok]) -> Vec<&[Tok]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, tok) in slice.iter().enumerate() {
        match tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth = depth.saturating_sub(1),
            Tok::Comma if depth == 0 => {
                parts.push(&slice[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < slice.len() {
        parts.push(&slice[start..]);
    }
    parts
}

fn has_top_level_comma(slice: &[Tok]) -> bool {
    let mut depth = 0usize;
    for tok in slice {
        match tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth = depth.saturating_sub(1),
            Tok::Comma if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn has_top_level_for(slice: &[Tok]) -> bool {
    let mut depth = 0usize;
    for tok in slice {
        match tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth = depth.saturating_sub(1),
            Tok::Ident(w) if depth == 0 && w == "for" => return true,
            _ => {}
        }
    }
    false
}

fn parse_expr(slice: &[Tok]) -> Result<PyExpr, Defer> {
    if slice.is_empty() {
        return Ok(PyExpr::Dynamic);
    }
    // Single `( ... )`: transparent grouping when there is no top-level comma and non-empty; tuple otherwise.
    if matches!(slice.first(), Some(Tok::LParen)) && matching_close(slice, 0) == Some(slice.len() - 1) {
        let inner = &slice[1..slice.len() - 1];
        if inner.is_empty() {
            return Ok(PyExpr::List(Vec::new()));
        }
        if has_top_level_for(inner) {
            return Ok(PyExpr::Dynamic);
        }
        if !has_top_level_comma(inner) {
            return parse_expr(inner);
        }
        let mut elts = Vec::new();
        for part in split_top_commas(inner) {
            elts.push(parse_expr(part)?);
        }
        return Ok(PyExpr::List(elts));
    }
    // Single `[ ... ]`: list literal (excluding list comprehensions).
    if matches!(slice.first(), Some(Tok::LBracket)) && matching_close(slice, 0) == Some(slice.len() - 1) {
        let inner = &slice[1..slice.len() - 1];
        if inner.is_empty() {
            return Ok(PyExpr::List(Vec::new()));
        }
        if has_top_level_for(inner) {
            return Ok(PyExpr::Dynamic);
        }
        let mut elts = Vec::new();
        for part in split_top_commas(inner) {
            elts.push(parse_expr(part)?);
        }
        return Ok(PyExpr::List(elts));
    }
    // Boolean literal `True`.
    if slice.len() == 1 && matches!(&slice[0], Tok::Ident(w) if w == "True") {
        return Ok(PyExpr::BoolTrue);
    }
    // Implicit adjacent string or bytes literal concatenation (`"a" "b"` or `b"a" b"b"`).
    if slice.iter().all(|t| matches!(t, Tok::Str(_))) {
        let mut joined = String::new();
        for t in slice {
            if let Tok::Str(s) = t {
                joined.push_str(s);
            }
        }
        return Ok(PyExpr::Str(joined));
    }
    if slice.iter().all(|t| matches!(t, Tok::Bytes(_))) {
        let mut joined = Vec::new();
        for t in slice {
            if let Tok::Bytes(b) = t {
                joined.extend_from_slice(b);
            }
        }
        // Python `os.fsdecode` surrogate-escapes non-UTF-8 bytes; defer those fail-closed.
        let text = String::from_utf8(joined).map_err(|_| Defer)?;
        return Ok(PyExpr::Str(text));
    }
    if slice.iter().all(|t| matches!(t, Tok::Str(_) | Tok::Bytes(_))) {
        // Mixed str + bytes literal is a Python SyntaxError: defer so `ast.parse` rejects it.
        return Err(Defer);
    }
    Ok(PyExpr::Dynamic)
}

fn parse_call_args(inner: &[Tok], api: String) -> Result<PyCall, Defer> {
    let mut args = Vec::new();
    let mut keywords = Vec::new();
    for part in split_top_commas(inner) {
        if part.is_empty() {
            continue;
        }
        if matches!(part[0], Tok::DoubleStar) {
            keywords.push((None, parse_expr(&part[1..])?));
        } else if part.len() >= 2 && matches!(&part[0], Tok::Ident(_)) && matches!(part[1], Tok::Eq) {
            let Tok::Ident(name) = &part[0] else { unreachable!() };
            keywords.push((Some(name.clone()), parse_expr(&part[2..])?));
        } else {
            args.push(parse_expr(part)?);
        }
    }
    Ok(PyCall { api, args, keywords })
}

fn find_calls(toks: &[Tok], imports: &HashMap<String, String>, out: &mut Vec<PyCall>) -> Result<(), Defer> {
    let n = toks.len();
    let mut i = 0;
    while i < n {
        let prev = i.checked_sub(1).and_then(|p| toks.get(p));
        // Pattern 1: `<ident> . <attr> (` where `<ident>` is NOT preceded by `.`.
        if i + 3 < n
            && !matches!(prev, Some(Tok::Dot))
            && matches!(&toks[i], Tok::Ident(_))
            && matches!(toks[i + 1], Tok::Dot)
            && matches!(&toks[i + 2], Tok::Ident(_))
            && matches!(toks[i + 3], Tok::LParen)
        {
            if let (Tok::Ident(obj), Tok::Ident(attr)) = (&toks[i], &toks[i + 2]) {
                if let Some(module) = imports.get(obj) {
                    let api = format!("{module}.{attr}");
                    if is_spawn_api(&api) {
                        let close = matching_close(toks, i + 3).ok_or(Defer)?;
                        out.push(parse_call_args(&toks[i + 4..close], api)?);
                    }
                }
            }
            i += 1;
            continue;
        }
        // Pattern 2: `<ident> (` where `<ident>` is NOT preceded by `.`, `def`, or `class`.
        if i + 1 < n
            && !matches!(prev, Some(Tok::Dot))
            && !matches!(prev, Some(Tok::Ident(w)) if w == "def" || w == "class" || w == "case")
            && matches!(&toks[i], Tok::Ident(_))
            && matches!(toks[i + 1], Tok::LParen)
        {
            if let Tok::Ident(func) = &toks[i] {
                if let Some(api) = imports.get(func) {
                    if is_spawn_api(api) {
                        let close = matching_close(toks, i + 1).ok_or(Defer)?;
                        out.push(parse_call_args(&toks[i + 2..close], api.clone())?);
                    }
                }
            }
        }
        i += 1;
    }
    Ok(())
}

fn py_arg<'a>(call: &'a PyCall, index: usize, keyword: &str) -> Option<&'a PyExpr> {
    call.args
        .get(index)
        .or_else(|| call.keywords.iter().find(|(k, _)| k.as_deref() == Some(keyword)).map(|(_, v)| v))
}

fn py_kw<'a>(call: &'a PyCall, keyword: &str) -> Option<&'a PyExpr> {
    call.keywords.iter().find(|(k, _)| k.as_deref() == Some(keyword)).map(|(_, v)| v)
}

/// `_python_spawn(node, api)` -> `(words, source_text, replaced_env)`.
fn python_spawn(call: &PyCall) -> (Option<Vec<Word>>, Option<String>, bool) {
    let (module, name) = call.api.split_once('.').unwrap_or((call.api.as_str(), ""));
    let shell = matches!(py_kw(call, "shell"), Some(PyExpr::BoolTrue));
    let path: Option<&PyExpr>;
    let mut vector: Option<&PyExpr> = None;
    let mut env = false;
    let mut words: Option<Vec<Word>> = None;

    if module == "subprocess" && matches!(name, "run" | "call" | "check_call" | "check_output" | "Popen") {
        vector = py_arg(call, 0, "args");
        path = py_kw(call, "executable");
    } else if matches!(
        call.api.as_str(),
        "subprocess.getoutput" | "subprocess.getstatusoutput" | "os.system" | "os.popen"
    ) {
        let kw = if call.api == "os.system" { "command" } else { "cmd" };
        let text = py_arg(call, 0, kw).map_or_else(
            || Word { text: "$computed".to_string(), dynamic: true, ..Word::default() },
            PyExpr::as_word,
        );
        return if !text.dynamic { (None, Some(text.text), false) } else { (None, None, false) };
    } else if module == "os"
        && matches!(
            name,
            "execv"
                | "execve"
                | "execvp"
                | "execvpe"
                | "spawnv"
                | "spawnve"
                | "spawnvp"
                | "spawnvpe"
                | "posix_spawn"
                | "posix_spawnp"
        )
    {
        let offset = usize::from(name.starts_with("spawn"));
        path = py_arg(call, offset, if matches!(name, "execvp" | "execvpe") { "file" } else { "path" });
        vector = py_arg(call, offset + 1, if name.starts_with("posix_spawn") { "argv" } else { "args" });
        env = name.ends_with('e') || name.starts_with("posix_spawn");
    } else if module == "os"
        && matches!(
            name,
            "execl" | "execle" | "execlp" | "execlpe" | "spawnl" | "spawnle" | "spawnlp" | "spawnlpe"
        )
    {
        let offset = usize::from(name.starts_with("spawn"));
        path = py_arg(call, offset, "path");
        env = name.ends_with('e');
        let end = if env { call.args.len().saturating_sub(1) } else { call.args.len() };
        let start = (offset + 1).min(end);
        words = Some(call.args[start..end].iter().map(PyExpr::as_word).collect());
    } else {
        return (None, None, false);
    }

    env |= call.keywords.iter().any(|(k, _)| k.as_deref() == Some("env"));
    if let Some(PyExpr::List(elts)) = vector {
        words = Some(elts.iter().map(PyExpr::as_word).collect());
    } else if let Some(vec_expr) = vector {
        let text = vec_expr.as_word();
        if !text.dynamic {
            if path.is_some() && !shell {
                words = Some(vec![text]);
            } else {
                return (None, Some(text.text), env);
            }
        }
    }

    let mut words = match words {
        Some(w) if !w.is_empty() => w,
        _ => return (None, None, env),
    };
    if shell {
        return if !words[0].dynamic { (None, Some(words[0].text.clone()), env) } else { (None, None, env) };
    }
    if let Some(path_expr) = path {
        let executable = path_expr.as_word();
        if !executable.dynamic {
            words[0] = executable;
        }
    }
    (Some(words), None, env)
}

fn shlex_join(words: &[Word]) -> String {
    let mut out = String::new();
    for (idx, w) in words.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&super::quote(&w.text));
    }
    out
}

/// Fast ASCII check before tokenizing: if the script is pure ASCII and never spells `os` or `subprocess` as an
/// identifier word, no `import os` / `import subprocess` / `from os` / `from subprocess` can exist.
fn ascii_may_import_spawn_mod(src: &str) -> bool {
    if !src.is_ascii() {
        return true;
    }
    let b = src.as_bytes();
    let is_id = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let has_word = |needle: &[u8]| -> bool {
        let mut from = 0;
        while let Some(pos) = src[from..].find(std::str::from_utf8(needle).unwrap()) {
            let at = from + pos;
            let before_ok = at == 0 || !is_id(b[at - 1]);
            let end = at + needle.len();
            let after_ok = end == b.len() || !is_id(b[end]);
            if before_ok && after_ok {
                return true;
            }
            from = at + 1;
        }
        false
    };
    has_word(b"os") || has_word(b"subprocess")
}

/// One `parsed.scripts` entry's spawn commands, or [`Defer`] when the body needs Python's `ast.parse`.
fn script_spawns_one(
    parsed: &Read,
    language: &str,
    source: &str,
    base_env: &BTreeMap<String, String>,
    max_bytes: usize,
) -> Result<Vec<Command>, Defer> {
    let mut out = Vec::new();
    {
        let mut owners = parsed.commands.iter().filter(|c| {
            c.program() == language
                && (c.stdin_body.as_ref().is_some_and(|(body, _)| body.as_str() == source)
                    || c.args().iter().any(|w| w.text == source))
        });
        let Some(owner) = owners.next() else {
            return Ok(out);
        };
        // Where the reading is not one straight line, `cwd` is only the last cd spelled: the body runs there when each
        // command holding it runs there and nowhere else.
        let mut owner = owner.clone();
        let there = |c: &Command| c.cwds.as_ref().is_some_and(|cwds| cwds.len() == 1 && cwds[0] == owner.cwd);
        let settled = !parsed.cwd_unsettled || (there(&owner) && owners.all(there));
        owner.cwd_unsettled |= !settled;
        out = body_spawns(source, &owner, base_env, max_bytes)?;
    }
    Ok(out)
}

/// The commands a Python body spawns, with `owner` the call whose cwd and origin they inherit.
fn body_spawns(
    source: &str,
    owner: &Command,
    base_env: &BTreeMap<String, String>,
    max_bytes: usize,
) -> Result<Vec<Command>, Defer> {
    let mut out = Vec::new();
    {
        // The ASCII word pre-filter only proves absence for pure-ASCII bodies: non-ASCII text can
        // NFKC-fold into `os`/`subprocess` (fullwidth `ｏｓ`), so those bodies always reach `tokenize`,
        // which defers exactly where Python's own `ast.parse` semantics could diverge.
        if source.is_ascii() && !ascii_may_import_spawn_mod(source) {
            return Ok(out);
        }
        let (toks, fexprs) = tokenize(source)?;
        let mut imports = HashMap::new();
        collect_imports(&toks, &mut imports);
        if imports.is_empty() {
            return Ok(out);
        }
        let mut calls = Vec::new();
        find_calls(&toks, &imports, &mut calls)?;
        for ftoks in &fexprs {
            find_calls(ftoks, &imports, &mut calls)?;
        }
        for call in &calls {
            let (words, mut source_text, replaced_env) = python_spawn(call);
            if words.is_none() && source_text.is_none() {
                continue;
            }
            let mut spawn_cwd = owner.cwd.clone();
            let mut unsettled = owner.cwd_unsettled;
            for (kw, val) in &call.keywords {
                if kw.as_deref() == Some("cwd") {
                    let path = val.as_word();
                    if !path.dynamic {
                        if path.text.starts_with('/') {
                            spawn_cwd = Some(normpath(&path.text));
                        } else if let Some(base) = spawn_cwd.as_deref().filter(|s| !s.is_empty()) {
                            spawn_cwd = Some(normpath(&join(base, &path.text)));
                        } else {
                            spawn_cwd = None;
                            unsettled = true;
                        }
                    } else {
                        spawn_cwd = None;
                        unsettled = true;
                    }
                }
            }
            if let Some(words) = words {
                if words.iter().any(|w| w.dynamic) {
                    out.push(Command {
                        words,
                        assigns: Assigns::default(),
                        redirects: Vec::new(),
                        cwd: spawn_cwd,
                        cwd_unsettled: unsettled,
                        origin: owner.origin,
                        host: owner.host.clone(),
                        wrapped: Vec::new(),
                        stdin_body: None,
                        stdin_body_line: None,
                        piped_from: None,
                        cwds: None,
                        cwd_reached: Vec::new(),
                        cwd_need: Vec::new(),
                        cwd_unknown_cd: None,
                        cwd_unknown_may_stay: false, made_dirs: Vec::new(),
                        stdout_redirected: false,
                        before_opaque: false,
                    });
                    continue;
                }
                source_text = Some(shlex_join(&words));
            }
            let Some(text) = source_text else { continue };
            let empty_env = BTreeMap::new();
            let spawn_env = if replaced_env { &empty_env } else { base_env };
            let nested = read_within(&text, spawn_cwd.as_deref(), spawn_env, 4, max_bytes)
                .map_err(|_| Defer)?;
            for mut child in nested.commands {
                child.cwd_unsettled |= unsettled || nested.cwd_unsettled;
                if unsettled || nested.cwd_unsettled {
                    child.cwds = None;
                }
                if owner.origin == "remote" {
                    child.origin = "remote";
                    child.host = owner.host.clone();
                }
                out.push(child);
            }
        }
    }
    Ok(out)
}

pub fn script_spawns_scored(
    parsed: &Read,
    home: &str,
    max_bytes: usize,
) -> (Vec<(usize, Command)>, Vec<usize>) {
    let mut out: Vec<(usize, Command)> = Vec::new();
    let mut deferred = Vec::new();
    let mut base_env = BTreeMap::new();
    base_env.insert("HOME".to_string(), home.to_string());
    if parsed.cd_searches {
        // The body's shells inherit the CDPATH the call has or sets.
        base_env.insert("CDPATH".to_string(), "?".to_string());
    }

    for (index, (language, source)) in parsed.scripts.iter().enumerate() {
        if !language.starts_with("python") {
            continue;
        }
        match script_spawns_one(parsed, language, source, &base_env, max_bytes) {
            Ok(commands) => out.extend(commands.into_iter().map(|command| (index, command))),
            Err(Defer) => deferred.push(index),
        }
    }
    (out, deferred)
}

/// Every command a Python body spawns, decoded as [`script_spawns_scored`] decodes a call's script: the body's
/// `os`/`subprocess` spawn calls, with `cwd` (`None` when the caller's folder is unknown) and `home` the base its
/// relative paths resolve under. `None` when the body uses syntax this scanner cannot decode (the caller decides that
/// body itself).
pub fn spawned_commands(body: &str, cwd: Option<&str>, home: &str, max_bytes: usize) -> Option<Vec<Command>> {
    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), home.to_string());
    let owner = Command {
        words: Vec::new(),
        assigns: Assigns::default(),
        redirects: Vec::new(),
        cwd: cwd.map(str::to_string),
        cwd_unsettled: false,
        origin: "subst",
        host: None,
        wrapped: Vec::new(),
        stdin_body: None,
        stdin_body_line: None,
        piped_from: None,
        cwds: None,
        cwd_reached: Vec::new(),
        cwd_need: Vec::new(),
        cwd_unknown_cd: None,
        cwd_unknown_may_stay: false, made_dirs: Vec::new(),
        stdout_redirected: false,
        before_opaque: false,
    };
    body_spawns(body, &owner, &env, max_bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_and_spawn(cmd: &str, cwd: &str, home: &str) -> Result<Vec<Command>, Defer> {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_string(), home.to_string());
        let parsed = super::super::read(cmd, Some(cwd), &env, 4);
        let (commands, deferred) = script_spawns_scored(&parsed, home, 4 << 20);
        if !deferred.is_empty() {
            return Err(Defer);
        }
        Ok(commands.into_iter().map(|(_, command)| command).collect())
    }

    #[test]
    fn spawned_commands_reads_a_body_handed_over_without_a_call() {
        let body = "import subprocess\nsubprocess.run(['cp', 'a', '/etc/x'])\n";
        let commands = spawned_commands(body, Some("/work"), "/home/u", 1 << 20).expect("a plain body decodes");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].program(), "cp");
        assert_eq!(commands[0].cwd.as_deref(), Some("/work"));
        // Unknown caller cwd stays None for relative/inherited spawns, and resolves only explicit absolute `cwd=`.
        let unk = spawned_commands(
            "import subprocess\nsubprocess.run(['rm', '-rf', 'rules'])\nsubprocess.run(['rm', '-rf', 'rules'], cwd='sub')\nsubprocess.run(['rm', '-rf', 'rules'], cwd='/tmp/safe')\n",
            None,
            "/home/u",
            1 << 20,
        )
        .expect("unknown cwd decodes");
        assert_eq!(unk.len(), 3);
        assert_eq!(unk[0].cwd, None);
        assert_eq!(unk[1].cwd, None);
        assert_eq!(unk[2].cwd.as_deref(), Some("/tmp/safe"));
        // A body that imports nothing spawns nothing, and a body the tokenizer defers answers None.
        assert!(spawned_commands("x = 1\n", Some("/work"), "/home/u", 1 << 20).unwrap().is_empty());
        assert!(spawned_commands("import os\nos.system(f'{x}'", Some("/work"), "/home/u", 1 << 20).is_none());
    }

    #[test]
    fn extracts_subprocess_and_os_spawn_vectors() {
        let cmds = parse_and_spawn(
            r#"python3 -c 'import subprocess; subprocess.run(["rg", "-n", "x", "/"])'"#,
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].program(), "rg");
        assert_eq!(cmds[0].args().iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), vec!["-n", "x", "/"]);
        assert_eq!(cmds[0].cwd.as_deref(), Some("/repo"));

        let cmds = parse_and_spawn(
            r#"python3 -c 'import subprocess; subprocess.run(["echo", "ok"])'"#,
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].program(), "echo");
        assert_eq!(cmds[0].args()[0].text, "ok");
    }

    #[test]
    fn extracts_aliases_bytes_keywords_exec_spawn_and_cwd() {
        for (body, want_prog, want_arg0, want_cwd) in [
            (r#"import subprocess; subprocess.run(args=["find", "/"])"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.Popen(args=["find", "/"])"#, "find", "/", Some("/repo")),
            (r#"import os; os.execv("/usr/bin/find", ["find", "/"])"#, "find", "/", Some("/repo")),
            (r#"import os; os.execve("/usr/bin/find", ["find", "/"], {})"#, "find", "/", Some("/repo")),
            (r#"import os; os.execl("/usr/bin/find", "find", "/")"#, "find", "/", Some("/repo")),
            (r#"import os; os.execle("/usr/bin/find", "find", "/", {})"#, "find", "/", Some("/repo")),
            (r#"import os; os.spawnv(os.P_WAIT, "/usr/bin/find", ["find", "/"])"#, "find", "/", Some("/repo")),
            (r#"import os; os.spawnve(os.P_WAIT, "/usr/bin/find", ["find", "/"], {})"#, "find", "/", Some("/repo")),
            (r#"import os; os.spawnl(os.P_WAIT, "/usr/bin/find", "find", "/")"#, "find", "/", Some("/repo")),
            (r#"import os; os.spawnle(os.P_WAIT, "/usr/bin/find", "find", "/", {})"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.run(args=[b"find", b"/"])"#, "find", "/", Some("/repo")),
            (r#"import os; os.execv(b"/usr/bin/find", [b"alias", b"/"])"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.run(["alias", "/"], executable="/usr/bin/find")"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.run(args=b"find /", shell=True)"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.run(args=["find", "."], cwd=b"/")"#, "find", ".", Some("/")),
            (r#"from subprocess import run as launch; launch(args=["find", "/"])"#, "find", "/", Some("/repo")),
            (r#"import os as operating; operating.spawnvp(0, "find", ["alias", "/"])"#, "find", "/", Some("/repo")),
            (r#"import os; os.system(command="find /")"#, "find", "/", Some("/repo")),
            (r#"import os; os.popen(cmd=b"find /")"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.getoutput(cmd="find /")"#, "find", "/", Some("/repo")),
            (r#"import subprocess; subprocess.run(args=["find /"], shell=True)"#, "find", "/", Some("/repo")),
            (r#"import os; os.posix_spawn("/usr/bin/find", ["alias", "/"], {})"#, "find", "/", Some("/repo")),
            (r#"import os; os.system("find ~ | head -2")"#, "find", "/home/u", Some("/repo")),
            (r#"import subprocess; subprocess.run(["sh", "-c", "rg needle ~/.fleet"])"#, "sh", "-c", Some("/repo")),
        ] {
            let cmd = format!("python3 - <<'PY'\n{body}\nPY\n");
            let got = parse_and_spawn(&cmd, "/repo", "/home/u").unwrap_or_else(|_| panic!("deferred: {body}"));
            assert!(!got.is_empty(), "no spawns for {body}");
            assert_eq!(got[0].program(), want_prog, "{body}: {got:?}");
            assert_eq!(got[0].args()[0].text, want_arg0, "{body}: {got:?}");
            assert_eq!(got[0].cwd.as_deref(), want_cwd, "{body}: {got:?}");
        }
    }

    #[test]
    fn dynamic_args_and_dynamic_cwd_and_non_imported_methods() {
        let dyn_arg = parse_and_spawn(
            "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['find', root])\nPY\n",
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(dyn_arg.len(), 1);
        assert_eq!(dyn_arg[0].program(), "find");
        assert!(dyn_arg[0].args()[0].dynamic);
        assert_eq!(dyn_arg[0].cwds, None);

        let dyn_cwd = parse_and_spawn(
            "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['find', '.'], cwd=where)\nPY\n",
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(dyn_cwd.len(), 1);
        assert!(dyn_cwd[0].cwd_unsettled);
        assert_eq!(dyn_cwd[0].cwd, None);
        assert_eq!(dyn_cwd[0].cwds, None);

        let app = parse_and_spawn(
            "python3 - <<'PY'\napplication.run(['find', '/'])\nPY\n",
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert!(app.is_empty());

        let os_path_only = parse_and_spawn(
            "python3 -c 'import os.path; print(os.path.sep)'",
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert!(os_path_only.is_empty());
    }

    #[test]
    fn fstrings_and_non_ascii_literals_work_while_nfkc_ident_defers() {
        // Real-world script using subprocess + f-string printing + non-ASCII string literal.
        let ok = parse_and_spawn(
            r#"python3 -c 'import subprocess; out = subprocess.check_output(["echo", "café"]).decode(); print(f"got {len(out)}")'"#,
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].program(), "echo");
        assert_eq!(ok[0].args()[0].text, "café");

        // Spawn hidden inside an f-string expression is STILL extracted!
        let hidden = parse_and_spawn(
            "python3 - <<'PY'\nimport os; print(f'{os.system(\"find /\")}')\nPY\n",
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].program(), "find");
        assert_eq!(hidden[0].args()[0].text, "/");

        // Non-ASCII NFKC identifier defers fail-closed.
        let nfkc = parse_and_spawn(
            "python3 -c 'import \u{ff4f}\u{ff53}; \u{ff4f}\u{ff53}.system(\"ls\")'",
            "/repo",
            "/home/u",
        );
        assert_eq!(nfkc, Err(Defer));
    }

    #[test]
    fn list_comprehension_is_dynamic_and_remote_origin_propagates() {
        let comp = parse_and_spawn(
            "python3 -c 'import subprocess; subprocess.run([x for x in xs])'",
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert!(comp.is_empty());

        let remote = parse_and_spawn(
            r#"ssh node-a 'python3 -c "import os; os.system(\"find /\")"'"#,
            "/repo",
            "/home/u",
        )
        .unwrap();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].origin, "remote");
        assert_eq!(remote[0].host.as_deref(), Some("node-a"));
    }

}
