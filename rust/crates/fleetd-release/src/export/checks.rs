
use super::scrub::{self, NeedleForm, ScrubClass, ScrubFinding, TreeEntry};
use super::{rule_covers, ExportRefs, MANIFEST_PATH};
use fleetd_infra::attribution::{
    has_vendor_address, has_vendor_bot_slug, py_casefold, ATTRIBUTION_KEYS, CREDIT_KEYS, FOOTER_VERBS,
};
use std::collections::{BTreeMap, BTreeSet};

const MARK_SUBSTRINGS: [&str; 7] = [
    "gpt-", "chatgpt", "codex", "copilot", "gemini", "openai", "anthropic",
];
const MODEL_WORDS: [&str; 20] = [
    "claude", "opus", "sonnet", "haiku", "fable", "kimi", "moonshot", "deepseek",
    "grok", "xai", "qwen", "qwenlocal", "cursor", "openrouter", "glm", "gpt",
    "gptoss", "llama", "mistral", "bonsai",
];
const MODEL_ALIASES: [&str; 16] = [
    "moonshot-ai", "qwen-coder", "kimi-k3", "xai-grok", "claude-code", "claude-opus",
    "claude-sonnet", "claude-haiku", "claude-fable", "grok-build", "gpt-oss",
    "or-fast", "or-code", "or-dots", "or-free", "north-mini-code",
];
const VERSION_VARIANTS: [&str; 31] = [
    "agent", "ai", "air", "assistant", "bot", "cli", "code", "coder", "coding", "fast",
    "flash", "heavy", "high", "labs", "llm", "max", "medium", "mini", "model", "preview",
    "pro", "studio", "team", "thinking", "turbo", "opus", "sonnet", "haiku", "fable",
    "astra", "sol",
];
const SAFE_MODEL_PREFIXES: [&str; 10] = [
    "ds4", "gpt-oss", "dots3", "devinswe", "devinglm", "devinds", "devingem",
    "devinkimi", "devingrok", "devin/",
];
const CONNECTIVES: [&str; 15] = [
    "and", "via", "using", "with", "through", "in", "on", "for", "under",
    "from", "at", "as", "to", "by", "of",
];
const REF_EXTS: [&str; 19] = [
    "py", "md", "rst", "json", "jsonl", "toml", "sh", "txt", "go", "patch",
    "service", "timer", "yaml", "yml", "html", "css", "js", "rs", "ts",
];
const QUOTED_LINE_MAX: usize = 120;


fn model_text(value: &str) -> String {
    let lower = value.to_lowercase();
    let (mut out, mut tok) = (String::with_capacity(lower.len()), String::new());
    let flush = |tok: &mut String, out: &mut String| {
        if tok.chars().any(|c| c.is_ascii_lowercase()) {
            out.extend(tok.chars().map(|c| match c { '\u{0430}' | '\u{03b1}' => 'a', '\u{0441}' => 'c', _ => c }));
        } else {
            out.push_str(tok);
        }
        tok.clear();
    };
    for c in lower.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '\u{0430}' | '\u{03b1}' | '\u{0441}') {
            tok.push(c);
        } else {
            flush(&mut tok, &mut out);
            out.push(c);
        }
    }
    flush(&mut tok, &mut out);
    out
}

fn has_digits(s: &str) -> bool { s.bytes().any(|b| b.is_ascii_digit()) }

fn version_with_variants(words: &[&str]) -> bool {
    if words.is_empty() || !has_digits(words[0]) { return false; }
    let mut variants = false;
    for &w in &words[1..] {
        if !variants && has_digits(w) { continue; }
        if !VERSION_VARIANTS.contains(&w) { return false; }
        variants = true;
    }
    true
}

fn has_safe_model_id(text: &str, at_start_only: bool) -> bool {
    let b = text.as_bytes();
    SAFE_MODEL_PREFIXES.iter().any(|&pat| {
        if at_start_only { return text.starts_with(pat); }
        let mut off = 0usize;
        while let Some(pos) = text[off..].find(pat) {
            let abs = off + pos;
            if abs == 0 || !b[abs - 1].is_ascii_alphanumeric() { return true; }
            off = abs + pat.len();
        }
        false
    })
}

fn mark_leads(piece: &str) -> bool {
    piece.starts_with(MARK_SUBSTRINGS[0])
        || MARK_SUBSTRINGS[1..].iter().any(|&m| {
            piece.strip_prefix(m).is_some_and(|r| !r.bytes().next().is_some_and(|c| c.is_ascii_lowercase() || c == b'_'))
        })
}

fn leads_with_model(name: &str, bare: bool) -> bool {
    let canonical = name.split(|c: char| !c.is_ascii_alphanumeric()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    for alias in MODEL_ALIASES {
        let Some(tail) = canonical.strip_prefix(alias) else { continue };
        if tail.is_empty() { return true; }
        if let Some(rest_s) = tail.strip_prefix('-') {
            let rest: Vec<&str> = rest_s.split('-').filter(|s| !s.is_empty()).collect();
            if !rest.is_empty() && (has_digits(rest[0]) || rest.iter().all(|w| VERSION_VARIANTS.contains(w) || has_digits(w))) {
                return true;
            }
        }
    }
    let words: Vec<&str> = name.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))).filter(|s| !s.is_empty()).collect();
    let Some(&first) = words.first() else { return false };
    let parts: Vec<&str> = first.split(['-', '+']).filter(|s| !s.is_empty()).collect();
    if let Some((&last, prefix)) = parts.split_last() {
        if !prefix.is_empty() && has_digits(last) && prefix.iter().any(|p| MODEL_WORDS.contains(p)) { return true; }
    }
    for family in MODEL_WORDS {
        let Some(tail) = first.strip_prefix(family) else { continue };
        if tail.is_empty() && bare && words.len() == 1 { return true; }
        let mut rest: Vec<&str> = tail.trim_start_matches(['-', '.', '+']).split(['-', '+']).filter(|s| !s.is_empty()).collect();
        rest.extend_from_slice(&words[1..]);
        if version_with_variants(&rest) { return true; }
    }
    false
}

fn extract_delimited(text: &str, open: &[char], close: &[char]) -> (String, Vec<String>) {
    let (mut outer, mut inners) = (String::with_capacity(text.len()), Vec::new());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if open.contains(&c) {
            outer.push(',');
            inners.push(chars.by_ref().take_while(|ic| !close.contains(ic)).collect());
        } else {
            outer.push(c);
        }
    }
    (outer, inners)
}

fn split_name_pieces(text: &str) -> Vec<String> {
    let (outer, bracketed) = extract_delimited(text, &['(', '[', '{'], &[')', ']', '}']);
    let trim_c = |c: char| matches!(c, ' ' | '\t' | '.' | ':' | '!' | '?' | '\'' | '"' | '`' | '*' | '_' | '@');
    let mut out = Vec::new();
    let mut flush = |cur: &mut Vec<&str>| {
        if !cur.is_empty() {
            let s = cur.join(" ").trim_matches(trim_c).to_owned();
            if s.chars().any(char::is_alphabetic) { out.push(s); }
            cur.clear();
        }
    };
    for chunk in std::iter::once(outer).chain(bracketed.into_iter().filter(|s| !s.is_empty())) {
        for part in chunk.split([',', ';', ':', '/', '&', '+', '(', ')', '[', ']', '{', '}']) {
            let mut cur = Vec::new();
            for w in part.split_whitespace() {
                let low_w = w.trim_matches(trim_c);
                if matches!(w, "-" | "--" | "\u{2013}" | "\u{2014}" | "against" | "after") || CONNECTIVES.contains(&low_w) {
                    flush(&mut cur);
                } else {
                    let cleaned = w.strip_suffix("'s").or_else(|| w.strip_suffix("\u{2019}s")).unwrap_or(w);
                    cur.push(cleaned.trim_end_matches('.'));
                    if cleaned.ends_with('.') { flush(&mut cur); }
                }
            }
            flush(&mut cur);
        }
    }
    out
}

fn credits_a_model(text: &str) -> bool {
    let (without_angled, raw_angled) = extract_delimited(text, &['<'], &['>']);
    let angled: Vec<&str> = raw_angled.iter().map(String::as_str).map(str::trim).collect();
    if has_vendor_address(&angled.join(" ")) { return true; }
    let before_angle = text.split('<').next().unwrap_or("");
    let mut names = Vec::new();
    if let Some(&first_a) = angled.first() {
        if !first_a.contains('@') && split_name_pieces(before_angle).is_empty() && first_a.chars().any(char::is_alphabetic) {
            names.push(first_a.to_owned());
        }
    }
    names.extend(split_name_pieces(&without_angled));
    let leads = |piece: &str, bare: bool| mark_leads(piece) || has_safe_model_id(piece, true) || leads_with_model(piece, bare);
    names.first().is_some_and(|first| leads(first, true) || names[1..].iter().any(|n| leads(n, false)))
}

fn strip_markdown_links(s: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(s.len()), s);
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let Some((label, after_mid)) = rest[open + 1..].split_once("](") else {
            out.push_str(&rest[open..]);
            return out;
        };
        let Some((_, after_close)) = after_mid.split_once(')') else {
            out.push_str(&rest[open..]);
            return out;
        };
        out.push_str(label);
        rest = after_close;
    }
    out.push_str(rest);
    out
}

fn key_name(key: &str) -> String {
    key.trim().split([' ', '\t', '\x0c', '\x0b', '_', '-']).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-").to_ascii_lowercase()
}

fn match_footer_rest(line: &str) -> Option<&str> {
    let tail = &line[line.find(char::is_alphanumeric)?..];
    let low = tail.to_ascii_lowercase();
    FOOTER_VERBS.iter().find_map(|&v| {
        low.strip_prefix(v)
            .filter(|a| a.chars().next().is_some_and(char::is_whitespace))
            .map(|_| tail[v.len()..].trim_start())
    })
}

fn value_credits_a_model(value: &str) -> bool {
    let low = model_text(value);
    MARK_SUBSTRINGS.iter().any(|m| low.contains(m))
        || has_safe_model_id(&low, false)
        || has_vendor_address(&low)
        || has_vendor_bot_slug(&low)
        || credits_a_model(&low)
}

pub(crate) fn authorship_hits(body: &[u8]) -> Vec<usize> {
    if body[..body.len().min(8192)].contains(&0) { return Vec::new(); }
    let text = String::from_utf8_lossy(body);
    let mut hits = Vec::new();
    for (idx, raw) in text.split('\n').enumerate() {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if raw.chars().next().is_some_and(char::is_whitespace) { continue; }
        let line = raw.trim();
        if line.is_empty() { continue; }
        let is_comment = line.starts_with('#');
        if is_comment && !line[1..].contains(':') { continue; }
        if let Some(rest) = match_footer_rest(line) {
            if credits_a_model(&model_text(&strip_markdown_links(rest))) || has_vendor_address(&py_casefold(rest)) {
                hits.push(idx + 1);
                continue;
            }
        }
        let check_line = if is_comment { line.trim_start_matches('#').trim_start() } else { line };
        if let Some((raw_key, value)) = check_line.split_once(':') {
            let k = key_name(raw_key);
            if ATTRIBUTION_KEYS.contains(&k.as_str()) || (CREDIT_KEYS.contains(&k.as_str()) && value_credits_a_model(value)) {
                hits.push(idx + 1);
            }
        }
    }
    hits
}


fn is_ref_word(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }
fn is_ref_pre_blocked(b: u8) -> bool { is_ref_word(b) || b"./~:@$<{-".contains(&b) }
fn is_ref_post_blocked(b: u8) -> bool { is_ref_word(b) || b"/*<{-".contains(&b) }
fn has_ref_ext(name: &str) -> bool { name.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && REF_EXTS.contains(&ext)) }

pub(super) fn posix_normpath(folder: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in folder.split('/').chain(rel.split('/')) {
        match seg {
            "" | "." => {}
            ".." => if parts.last().is_some_and(|&p| p != "..") { parts.pop(); } else { parts.push(".."); }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn scan_doc_refs(line: &str, accept_bare: impl Fn(&str) -> bool) -> Vec<(String, bool)> {
    let b = line.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0usize);
    while i < b.len() {
        if (!is_ref_word(b[i]) && b[i] != b'-') || (i > 0 && is_ref_pre_blocked(b[i - 1])) { i += 1; continue; }
        let start = i;
        while i < b.len() && (is_ref_word(b[i]) || matches!(b[i], b'.' | b'-' | b'/')) { i += 1; }
        let tok = line[start..i].trim_end_matches('.');
        let end = start + tok.len();
        if end < b.len() && is_ref_post_blocked(b[end]) { continue; }
        if tok.contains('/') {
            if is_ref_word(b[start]) && !tok.contains("//")
                && (tok.ends_with('/') || tok.rsplit_once('/').is_some_and(|(_, f)| !f.is_empty() && has_ref_ext(f)))
            {
                out.push((tok.to_owned(), true));
            }
        } else if has_ref_ext(tok) && accept_bare(tok) {
            out.push((tok.to_owned(), false));
        }
    }
    out
}

// Count unchanged references so historical mentions and runtime examples are not
// mistaken for files a projection introduced. Never quote an unscreened token.
pub(crate) fn dangling_edit_line(
    path: &str, before: &[u8], after: &[u8], kept: &BTreeMap<String, TreeEntry>,
) -> Option<usize> {
    let folder = path.rsplit_once('/').map_or("", |(d, _)| d);
    let real = |p: &str| kept.get(p).is_some_and(|e| e.kind == "blob" && e.mode != "120000");
    let mut original = BTreeMap::<String, usize>::new();
    for line in String::from_utf8_lossy(before).lines() {
        for (token, _) in scan_doc_refs(line, |_| true) {
            *original.entry(token).or_default() += 1;
        }
    }
    for (idx, line) in String::from_utf8_lossy(after).lines().enumerate() {
        for (token, _) in scan_doc_refs(line, |_| true) {
            if let Some(n) = original.get_mut(&token).filter(|n| **n > 0) {
                *n -= 1;
            } else if !token.ends_with('/') && !real(&token) && !real(&posix_normpath(folder, &token)) {
                return Some(idx + 1);
            }
        }
    }
    None
}

pub(crate) fn dangling_refs(
    refs: &ExportRefs,
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
    source_paths: &BTreeSet<String>,
    names: &[String],
    needles: &[NeedleForm],
) -> Vec<ScrubFinding> {
    let files: BTreeSet<&str> = kept.keys().map(String::as_str).collect();
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    for &p in &files {
        let mut idx = 0;
        while let Some(slash) = p[idx..].find('/') {
            if idx + slash > 0 { dirs.insert(&p[..idx + slash]); }
            idx += slash + 1;
        }
    }
    let tops: BTreeSet<&str> = source_paths.iter().map(|p| p.split('/').next().unwrap_or(p)).collect();
    let top_files: BTreeSet<&str> = source_paths.iter().filter(|p| !p.contains('/')).map(String::as_str).collect();
    let older: BTreeSet<&str> = refs.older_roots.iter().map(|r| r.trim_end_matches('/')).collect();
    let mut admit: BTreeMap<&str, BTreeMap<&str, bool>> = BTreeMap::new();
    for row in &refs.admit { admit.entry(row.path.as_str()).or_default().extend(row.refs.iter().map(|r| (r.as_str(), false))); }
    let holds = |p: &str| files.contains(p) || dirs.contains(p);
    let mut out = Vec::new();
    for (path, entry) in kept {
        if entry.kind != "blob" || entry.mode == "120000" || !refs.kinds.iter().any(|k| path.ends_with(k)) { continue; }
        if refs.archives.iter().any(|a| rule_covers(a, path)) { continue; }
        let Some(body) = blobs.get(&entry.oid) else { continue };
        let text = String::from_utf8_lossy(body);
        let folder = path.rsplit_once('/').map_or("", |(d, _)| d);
        let old_page = !refs.history.is_empty() && path.starts_with(&refs.history);
        if old_page && !text.lines().take(5).collect::<Vec<_>>().join("\n").contains(&refs.history_header) {
            out.push(ScrubFinding::new(ScrubClass::HistoryUnmarked, path, format!("is under {} but does not open with {:?}", refs.history, refs.history_header)));
        }
        let mut quoted_lines = BTreeSet::new();
        for (idx, raw_line) in text.split('\n').enumerate() {
            let (n, line) = (idx + 1, raw_line.strip_suffix('\r').unwrap_or(raw_line));
            for (cand, slashed) in scan_doc_refs(line, |s| top_files.contains(s)) {
                let trimmed = cand.trim_end_matches('/');
                if holds(trimmed) || holds(&posix_normpath(folder, trimmed)) { continue; }
                let first = cand.split('/').next().unwrap_or("");
                if (slashed && !tops.contains(first) && !older.contains(first)) || (old_page && older.contains(first)) { continue; }
                if let Some(used) = admit.get_mut(path.as_str()).and_then(|m| m.get_mut(cand.as_str())) { *used = true; continue; }
                let says = if quoted_lines.insert(n) {
                    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
                    let mut masked = scrub::mask_sensitive(&collapsed, names, needles);
                    if masked.chars().count() > QUOTED_LINE_MAX {
                        masked = format!("{}...", masked.chars().take(QUOTED_LINE_MAX - 3).collect::<String>());
                    }
                    format!("; the line says '{masked}'")
                } else {
                    String::new()
                };
                out.push(ScrubFinding::new(
                    ScrubClass::DanglingRef,
                    format!("{path}:{n}"),
                    format!("names {cand}, which the export does not ship{says}; reword the line, ship the file, or admit it in {MANIFEST_PATH} refs.admit with why"),
                ));
            }
        }
    }
    for (path, rs) in admit {
        for (r, used) in rs {
            if !used { out.push(ScrubFinding::new(ScrubClass::StaleRule, format!("refs.admit {path}"), format!("'{r}' admits nothing: drop it"))); }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Shared Python lexical line scanner (`@source_only` + dangling imports)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PyScan {
    open: usize,
    triple: Option<&'static [u8]>,
    cont: bool,
}

impl PyScan {
    fn in_continuation(&self) -> bool { self.triple.is_some() || self.open > 0 || self.cont }

    fn scan_line(&mut self, raw: &str) -> String {
        let b = raw.strip_suffix('\r').unwrap_or(raw).as_bytes();
        let (mut k, mut code) = (0usize, String::new());
        while k < b.len() {
            if let Some(q) = self.triple {
                if b[k] == b'\\' { k += 2; continue; }
                if b[k..].starts_with(q) { self.triple = None; k += 3; } else { k += 1; }
                continue;
            }
            match b[k] {
                b'#' => break,
                q @ (b'"' | b'\'') => {
                    let three: &'static [u8] = if q == b'"' { b"\"\"\"" } else { b"'''" };
                    code.push('_');
                    if b[k..].starts_with(three) { self.triple = Some(three); k += 3; continue; }
                    k += 1;
                    while k < b.len() && b[k] != q { k += if b[k] == b'\\' { 2 } else { 1 }; }
                    k += 1;
                }
                c if b"([{".contains(&c) => { self.open += 1; code.push(c as char); k += 1; }
                c if b")]}".contains(&c) => { self.open = self.open.saturating_sub(1); code.push(c as char); k += 1; }
                c => { code.push(if c.is_ascii() { c as char } else { '_' }); k += 1; }
            }
        }
        self.cont = code.trim_end().ends_with('\\');
        code
    }
}


fn indent_of(line: &str) -> usize { line.bytes().take_while(|b| *b == b' ').count() }
fn is_py_def_or_class(trimmed: &str) -> bool { trimmed.starts_with("def ") || trimmed.starts_with("async def ") || trimmed.starts_with("class ") }

fn parse_py_str_literal(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() >= 2 && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\''))) {
        let inner = &t[1..t.len() - 1];
        if !inner.contains(t.as_bytes()[0] as char) { return Some(inner.to_owned()); }
    }
    None
}

fn parse_source_only_args(arg_str: &str, constants: &BTreeMap<String, String>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for raw in arg_str.trim().split(',') {
        let a = raw.trim();
        if a.is_empty() { continue; }
        if let Some(s) = parse_py_str_literal(a).or_else(|| constants.get(a).cloned()) {
            out.push(s);
        } else {
            return Err(a.to_owned());
        }
    }
    Ok(out)
}

fn collect_decorators(lines: &[&str], mut i: usize, limit: usize, base: usize) -> usize {
    while i < limit && indent_of(lines[i]) == base && lines[i].trim().starts_with('@') {
        let mut scan = PyScan::default();
        scan.scan_line(lines[i]);
        i += 1;
        while i < limit && scan.in_continuation() {
            scan.scan_line(lines[i]);
            i += 1;
        }
    }
    i
}

fn find_py_block_end(lines: &[&str], header_idx: usize, base_indent: usize) -> usize {
    let mut scan = PyScan::default();
    let hdr = scan.scan_line(lines[header_idx]);
    let ht = hdr.trim();
    if !scan.in_continuation() && (ht.ends_with(": pass") || ht.ends_with(": ...")) { return header_idx; }
    let mut end = header_idx;
    for (i, &l) in lines.iter().enumerate().skip(header_idx + 1) {
        if scan.in_continuation() {
            end = i;
            scan.scan_line(l);
            continue;
        }
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') { continue; }
        if indent_of(l) <= base_indent { break; }
        end = i;
        scan.scan_line(l);
    }
    end
}

/// Strip `@source_only(...)` tests whose named paths are not all in `shipped`.
/// Returns `(stripped_bytes, changed, refusals)`.
pub(crate) fn strip_source_only(path: &str, body: &[u8], shipped: &BTreeSet<String>) -> (Vec<u8>, bool, Vec<ScrubFinding>) {
    if !body.windows(b"source_only".len()).any(|w| w == b"source_only") {
        return (Vec::new(), false, Vec::new());
    }
    let text = String::from_utf8_lossy(body);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut constants = BTreeMap::new();
    for &l in &lines {
        if indent_of(l) != 0 { continue; }
        if let Some((lhs, rhs)) = l.split_once('=') {
            let name = lhs.trim();
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                if let Some(val) = parse_py_str_literal(rhs.split('#').next().unwrap_or("")) {
                    constants.insert(name.to_owned(), val);
                }
            }
        }
    }
    let (mut cuts, mut problems, mut emptied) = (Vec::new(), Vec::new(), BTreeMap::new());
    let mut judge_decorators = |dec_start: usize, dec_end: usize| -> bool {
        let mut i = dec_start;
        while i < dec_end {
            let Some(rest) = lines[i].trim().strip_prefix("@source_only(") else { i += 1; continue };
            let (dec_line, mut acc, mut j) = (i + 1, rest.to_owned(), i);
            while !acc.contains(')') && j + 1 < dec_end {
                j += 1;
                let t = lines[j].trim();
                if !t.starts_with('#') { acc.push(' '); acc.push_str(t); }
            }
            let inner = acc.rsplit_once(')').map_or(acc.as_str(), |(a, _)| a);
            match parse_source_only_args(inner, &constants) {
                Ok(paths) => if !paths.iter().all(|p| shipped.contains(p)) { return true; },
                Err(expr) => {
                    problems.push(ScrubFinding::new(
                        ScrubClass::SourceOnlyUnread,
                        format!("{path}:{dec_line}"),
                        format!("source_only({expr}) names no path the export can read; name the path as a string or a module-level constant of this file"),
                    ));
                    return false;
                }
            }
            i = j + 1;
        }
        false
    };

    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.is_empty() || t.starts_with('#') || indent_of(lines[i]) != 0 { i += 1; continue; }
        let dec_start = i;
        i = collect_decorators(&lines, i, lines.len(), 0);
        let dec_end = i;
        if i >= lines.len() || indent_of(lines[i]) != 0 || !is_py_def_or_class(lines[i].trim()) { i = dec_start + 1; continue; }
        let block_end = find_py_block_end(&lines, i, 0);
        if dec_start < dec_end && judge_decorators(dec_start, dec_end) {
            cuts.push((dec_start, block_end));
            i = block_end + 1;
            continue;
        }
        if lines[i].trim().starts_with("class ") {
            let (mut m, mut member_indent, mut total_members, mut cut_members) = (i + 1, None, 0usize, Vec::new());
            while m <= block_end {
                let mt = lines[m].trim();
                if mt.is_empty() || mt.starts_with('#') { m += 1; continue; }
                let ind = indent_of(lines[m]);
                let mi = *member_indent.get_or_insert(ind);
                if ind != mi { m += 1; continue; }
                let m_dec_start = m;
                m = collect_decorators(&lines, m, block_end + 1, mi);
                let m_dec_end = m;
                total_members += 1;
                if m <= block_end && indent_of(lines[m]) == mi && is_py_def_or_class(lines[m].trim()) {
                    let m_end = find_py_block_end(&lines, m, mi);
                    if m_dec_start < m_dec_end && judge_decorators(m_dec_start, m_dec_end) {
                        cut_members.push((m_dec_start, m_end));
                    }
                    m = m_end + 1;
                } else {
                    m = m_dec_start + 1;
                }
            }
            if !cut_members.is_empty() {
                if cut_members.len() == total_members {
                    if let Some(mi) = member_indent { emptied.insert(cut_members[0].0, mi); }
                }
                cuts.extend(cut_members);
            }
        }
        i = block_end + 1;
    }
    if !problems.is_empty() || cuts.is_empty() { return (Vec::new(), false, problems); }
    let gone: BTreeSet<usize> = cuts.into_iter().flat_map(|(s, e)| s..=e).collect();
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    for (idx, &line) in lines.iter().enumerate() {
        if let Some(&ind) = emptied.get(&idx) { out_lines.push(format!("{}pass", " ".repeat(ind))); }
        if !gone.contains(&idx) { out_lines.push(line.to_owned()); }
    }
    (out_lines.join("\n").into_bytes(), true, Vec::new())
}


/// The ast depth of the statement each line starts.
fn statement_depths(lines: &[&str]) -> Vec<usize> {
    const COMPOUND: [&str; 10] = ["if", "for", "while", "with", "def", "class", "try", "async", "match", "case"];
    let (mut depths, mut stack, mut last) = (vec![0usize; lines.len()], Vec::<(usize, usize)>::new(), BTreeMap::<usize, usize>::new());
    let (mut scan, mut pending) = (PyScan::default(), None::<(usize, usize, bool)>);
    for (i, &raw) in lines.iter().enumerate() {
        let starts = !scan.in_continuation();
        let code_owned = scan.scan_line(raw);
        let code = code_owned.trim();
        if starts && !code.is_empty() {
            let ind = indent_of(raw);
            let kw = code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or("");
            let clause = matches!(kw, "elif" | "else" | "except" | "finally");
            while stack.last().is_some_and(|h| h.0 >= ind) { stack.pop(); }
            let d = if clause {
                let owner = last.get(&ind).copied().unwrap_or(1);
                match kw { "elif" => { last.insert(ind, owner + 1); owner + 1 } "except" => owner + 1, _ => owner }
            } else {
                stack.last().map_or(1, |h| h.1 + 1)
            };
            depths[i] = d;
            pending = Some((ind, d, clause || COMPOUND.contains(&kw)));
            if !clause && COMPOUND.contains(&kw) { last.insert(ind, d); }
        } else if let Some(&(_, d, _)) = pending.as_ref() {
            depths[i] = d;
        }
        if !scan.in_continuation() {
            if let Some((ind, d, header)) = pending.take() {
                if header && code.ends_with(':') { stack.push((ind, d)); }
            }
        }
    }
    depths
}

fn extract_py_imports(path: &str, text: &str) -> Vec<(usize, String)> {
    let package: Vec<&str> = path.rsplit_once('/').map_or(Vec::new(), |(d, _)| d.split('/').collect());
    let lines: Vec<&str> = text.split('\n').collect();
    let (mut out, mut scan, mut i) = (Vec::new(), PyScan::default(), 0usize);
    while i < lines.len() {
        let was_triple = scan.triple.is_some();
        let code_owned = scan.scan_line(lines[i]);
        let code = code_owned.trim();
        if was_triple || code.is_empty() { i += 1; continue; }
        let lineno = i + 1;
        let mut stmt = code.to_owned();
        if (stmt.starts_with("from ") || stmt.starts_with("import ")) && scan.open > 0 {
            while i + 1 < lines.len() && scan.open > 0 {
                i += 1;
                stmt.push(' ');
                stmt.push_str(scan.scan_line(lines[i]).trim());
            }
        }
        if let Some(rest) = stmt.strip_prefix("import ") {
            for item in rest.split(',') {
                let mod_name = item.split_whitespace().next().unwrap_or("");
                if !mod_name.is_empty() && mod_name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')) {
                    out.push((lineno, mod_name.to_owned()));
                }
            }
        } else if let Some(rest) = stmt.strip_prefix("from ") {
            if let Some((lhs, rhs)) = rest.split_once(" import ") {
                let lhs = lhs.trim();
                let dots = lhs.bytes().take_while(|b| *b == b'.').count();
                let module = &lhs[dots..];
                if dots > 0 && dots - 1 > package.len() { i += 1; continue; }
                let mut parts: Vec<&str> = if dots > 0 { package[..package.len() - (dots - 1)].to_vec() } else { Vec::new() };
                if !module.is_empty() { parts.extend(module.split('.')); }
                if !parts.is_empty() { out.push((lineno, parts.join("."))); }
                for item in rhs.trim().trim_start_matches('(').trim_end_matches(')').split(',') {
                    let sym = item.split_whitespace().next().unwrap_or("");
                    if !sym.is_empty() && sym != "*" && sym.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                        parts.push(sym);
                        out.push((lineno, parts.join(".")));
                        parts.pop();
                    }
                }
            }
        }
        i += 1;
    }
    let depths = statement_depths(&lines);
    out.sort_by_key(|(lineno, _)| depths.get(lineno - 1).copied().unwrap_or(0));
    out
}

/// The path a `[[test]]` table resolves to as a tree path: cargo's own rule, `path` when the
/// table carries one and `tests/<name>.rs` when it carries only a `name`. `None` is a table cargo cannot resolve
/// at all (no `name` and no `path`), which is not this check's business.
fn test_target_path(folder: &str, table: &[&str]) -> Option<String> {
    let mut name: Option<String> = None;
    let mut path: Option<String> = None;
    for line in table {
        let Some((lhs, rhs)) = line.split_once('=') else { continue };
        let value = rhs.trim().trim_matches('"');
        match lhs.trim() {
            "name" => name = Some(value.to_owned()),
            "path" => path = Some(value.to_owned()),
            _ => {}
        }
    }
    let target = path.or_else(|| name.map(|n| format!("tests/{n}.rs")))?;
    Some(if folder.is_empty() { target } else { format!("{folder}/{target}") })
}

/// Drop the blank lines a removed table left behind, collapsing a run of two or more into one.
fn join_without_blank_runs(lines: &[&str]) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in lines {
        if line.trim().is_empty() { blank = true; continue; }
        if blank && !out.is_empty() { out.push('\n'); }
        blank = false;
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Drop the `[[test]]` tables whose target the export does not ship, so what ships declares only what it carries.
///
/// A table with neither `name` nor `path` declares nothing cargo resolves, and `autotests` is left as written:
/// only the declared targets are pruned here.
pub(crate) fn strip_unshipped_test_targets(
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
) -> (Vec<(String, String, Vec<u8>)>, usize) {
    let mut pending: Vec<(String, String, Vec<u8>)> = Vec::new();
    let mut dropped = 0;
    for (path, entry) in kept {
        if entry.kind != "blob" || !path.ends_with("Cargo.toml") { continue; }
        let Some(body) = blobs.get(&entry.oid) else { continue };
        let Ok(text) = String::from_utf8(body.clone()) else { continue };
        let folder = path.rsplit_once('/').map_or("", |(head, _)| head);
        let lines: Vec<&str> = text.split('\n').collect();
        let mut out: Vec<&str> = Vec::new();
        let mut changed = false;
        let mut i = 0;
        while i < lines.len() {
            if lines[i].trim() != "[[test]]" || indent_of(lines[i]) != 0 {
                out.push(lines[i]);
                i += 1;
                continue;
            }
            let start = i;
            let mut end = i + 1;
            while end < lines.len() && !lines[end].trim_start().starts_with('[') { end += 1; }
            match test_target_path(folder, &lines[start + 1..end]) {
                Some(target) => {
                    if kept.contains_key(&posix_normpath("", &target)) {
                        out.extend(&lines[start..end]);
                    } else {
                        changed = true;
                        dropped += 1;
                    }
                }
                // Unresolvable as written: leave it rather than silently delete a target cargo may accept.
                None => out.extend(&lines[start..end]),
            }
            i = end;
        }
        if !changed { continue; }
        pending.push((path.clone(), entry.mode.clone(), join_without_blank_runs(&out).into_bytes()));
    }
    (pending, dropped)
}

pub(crate) const KEPT_CLIENT_PATCH_PREFIX: &str = "go/kept-client/";
const KEPT_CLIENT_ROOT: &str = "go/client/";

/// True for overlay patches that `scripts/build-kept-fleet` applies onto `go/client/` in C-locale order.
pub(crate) fn is_kept_client_patch(path: &str) -> bool {
    path.strip_prefix(KEPT_CLIENT_PATCH_PREFIX)
        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/') && rest.ends_with(".patch"))
}

fn parse_hunk_counts(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (header, _) = rest.split_once(" @@")?;
    let (old_part, new_part) = header.split_once(" +")?;
    let count = |part: &str| -> Option<usize> {
        match part.split_once(',') {
            Some((_, n)) => n.parse::<usize>().ok(),
            None => Some(1),
        }
    };
    Some((count(old_part)?, count(new_part)?))
}

/// A path of a patch's header; with `strip`, without its first part, whatever that is (a/, b/, c/), as git apply takes it.
fn parse_patch_path(raw: &str, strip: bool) -> Option<String> {
    let trimmed = raw.split('\t').next().unwrap_or(raw).trim_end_matches('\r');
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    if unquoted.is_empty() || unquoted == "/dev/null" {
        return None;
    }
    let rel = if strip { unquoted.split_once('/').map_or(unquoted, |(_, rest)| rest) } else { unquoted };
    let norm = posix_normpath("", rel);
    (!norm.is_empty()).then_some(norm)
}

/// Refuse when an exported `go/kept-client/*.patch` modifies, deletes, renames, or copies a file under
/// `go/client/` that is neither in the exported tree nor created by an earlier patch in C-locale order.
///
/// `scripts/build-kept-fleet` copies `go/client/` and runs `git apply` over every `go/kept-client/*.patch`
/// in C-locale order. Excluding a `go/client/` file that an exported patch edits breaks `stage-fleetd`,
/// `scripts/install`, and `scripts/package-release` in the public copy even when main stays green.
pub(crate) fn dangling_kept_client_patches(
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
) -> Vec<ScrubFinding> {
    let mut out = Vec::new();
    let mut created: BTreeSet<String> = BTreeSet::new();
    let mut deleted: BTreeSet<String> = BTreeSet::new();

    for (path, entry) in kept {
        if entry.kind != "blob" || entry.mode == "120000" || !is_kept_client_patch(path) {
            continue;
        }
        let Some(body) = blobs.get(&entry.oid) else { continue };
        let text = String::from_utf8_lossy(body);
        let lines: Vec<&str> = text.lines().collect();
        let mut seen_missing: BTreeSet<String> = BTreeSet::new();
        let mut old_left = 0usize;
        let mut new_left = 0usize;
        let mut i = 0usize;

        let check_source = |rel: &str,
                            lineno: usize,
                            created: &BTreeSet<String>,
                            deleted: &BTreeSet<String>,
                            seen_missing: &mut BTreeSet<String>,
                            out: &mut Vec<ScrubFinding>| {
            let full_target = posix_normpath("", &format!("{KEPT_CLIENT_ROOT}{rel}"));
            let in_kept = kept
                .get(&full_target)
                .is_some_and(|e| e.kind == "blob" && !deleted.contains(rel));
            if !in_kept && !created.contains(rel) && seen_missing.insert(full_target.clone()) {
                out.push(ScrubFinding::new(
                    ScrubClass::DanglingPatch,
                    format!("{path}:{lineno}"),
                    format!(
                        "patches {full_target}, which the export does not ship; ship it in {MANIFEST_PATH} so scripts/build-kept-fleet can apply this patch"
                    ),
                ));
            }
        };

        while i < lines.len() {
            let line = lines[i];
            if old_left > 0 || new_left > 0 {
                if let Some(first) = line.as_bytes().first() {
                    match first {
                        b' ' => {
                            old_left = old_left.saturating_sub(1);
                            new_left = new_left.saturating_sub(1);
                        }
                        b'-' => old_left = old_left.saturating_sub(1),
                        b'+' => new_left = new_left.saturating_sub(1),
                        b'\\' => {}
                        _ => {
                            old_left = 0;
                            new_left = 0;
                            continue;
                        }
                    }
                } else {
                    // Empty line in a hunk is an empty context line with stripped trailing space.
                    old_left = old_left.saturating_sub(1);
                    new_left = new_left.saturating_sub(1);
                }
                i += 1;
                continue;
            }
            if let Some((o, n)) = parse_hunk_counts(line) {
                old_left = o;
                new_left = n;
                i += 1;
                continue;
            }
            if let Some(raw_src) = line.strip_prefix("--- ") {
                if let Some(raw_dst) = lines.get(i + 1).and_then(|l| l.strip_prefix("+++ ")) {
                    let src = parse_patch_path(raw_src, true);
                    let dst = parse_patch_path(raw_dst, true);
                    if let Some(rel) = &src {
                        check_source(rel, i + 1, &created, &deleted, &mut seen_missing, &mut out);
                    }
                    match (src, dst) {
                        (None, Some(rel)) => {
                            deleted.remove(&rel);
                            created.insert(rel);
                        }
                        (Some(rel), None) => {
                            created.remove(&rel);
                            deleted.insert(rel);
                        }
                        _ => {}
                    }
                    i += 2;
                    continue;
                }
            } else if let Some(raw_src) = line.strip_prefix("rename from ") {
                if let Some(rel) = parse_patch_path(raw_src, false) {
                    check_source(&rel, i + 1, &created, &deleted, &mut seen_missing, &mut out);
                    created.remove(&rel);
                    deleted.insert(rel);
                }
            } else if let Some(raw_dst) = line.strip_prefix("rename to ") {
                if let Some(rel) = parse_patch_path(raw_dst, false) {
                    deleted.remove(&rel);
                    created.insert(rel);
                }
            } else if let Some(raw_src) = line.strip_prefix("copy from ") {
                if let Some(rel) = parse_patch_path(raw_src, false) {
                    check_source(&rel, i + 1, &created, &deleted, &mut seen_missing, &mut out);
                }
            } else if let Some(raw_dst) = line.strip_prefix("copy to ") {
                if let Some(rel) = parse_patch_path(raw_dst, false) {
                    deleted.remove(&rel);
                    created.insert(rel);
                }
            }
            i += 1;
        }
    }
    out
}

pub(crate) fn dangling_imports(
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
    source_blobs: &BTreeSet<String>,
    gated: &BTreeSet<(String, String)>,
) -> Vec<ScrubFinding> {
    let mut out = Vec::new();
    for (path, entry) in kept {
        if entry.kind != "blob" || entry.mode == "120000" || !path.ends_with(".py") { continue; }
        let Some(body) = blobs.get(&entry.oid) else { continue };
        let text = String::from_utf8_lossy(body);
        let mut seen = BTreeSet::new();
        for (lineno, name) in extract_py_imports(path, &text) {
            let stem = name.replace('.', "/");
            for target in [format!("{stem}.py"), format!("{stem}/__init__.py")] {
                if source_blobs.contains(&target) && !kept.contains_key(&target) && seen.insert(target.clone()) {
                    if gated.contains(&(path.clone(), target.clone())) { continue; }
                    out.push(ScrubFinding::new(
                        ScrubClass::DanglingImport,
                        format!("{path}:{lineno}"),
                        format!("imports {target}, which the export does not ship; ship it (an include row in {MANIFEST_PATH}) or leave the importer out with it"),
                    ));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::extract_py_imports;

    #[test]
    fn imports_come_in_the_order_breadth_first_walk_yields_them() {
        let text = "import os\nif x:\n    from app import extra\nelif y:\n    import app.b\nelse:\n    import app.c\ntry:\n    import app.d\nexcept E:\n    import app.e\nfinally:\n    import app.f\ndef f(a,\n      b):\n    import app.g\nfrom app import extra\n";
        let got: Vec<(usize, String)> = extract_py_imports("app/main.py", text);
        let want: Vec<(usize, String)> = [(1, "os"), (17, "app"), (17, "app.extra"), (3, "app"), (3, "app.extra"), (9, "app.d"), (13, "app.f"),
            (16, "app.g"), (5, "app.b"), (7, "app.c"), (11, "app.e")].iter().map(|(l, n)| (*l, (*n).to_owned())).collect();
        assert_eq!(got, want);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::{extract_py_imports, posix_normpath, strip_markdown_links, strip_source_only};
    use std::collections::BTreeSet;

    #[test]
    fn strip_source_only_handles_multiline_decorator_header_and_string_parens() {
        let py = "\
@source_only(
    \"staging/proof.py\",
)
def test_multi_dec(
    x: int,
    note: str = \")\",
):
    from staging import proof
    s = \"(\"
    assert proof.Z == x and note != s

@source_only(\"staging/proof.py\")
def test_multi_hdr(
    a: int,
):
    x = \"(\"
    assert a == 1 and x == \"(\"

def test_keep():
    assert True
";
        let shipped = BTreeSet::new();
        let (out, changed, probs) = strip_source_only("tests/test_x.py", py.as_bytes(), &shipped);
        assert!(probs.is_empty(), "unexpected refusals: {probs:?}");
        assert!(changed, "multiline @source_only tests must be stripped");
        let text = String::from_utf8(out).expect("valid utf-8");
        assert!(!text.contains("test_multi_dec"), "multiline decorator test leaked:\n{text}");
        assert!(!text.contains("test_multi_hdr"), "multiline header test leaked:\n{text}");
        assert!(!text.contains("from staging import proof"), "body leaked:\n{text}");
        assert!(!text.lines().any(|l| l.trim() == "):"), "dangling signature close leaked:\n{text}");
        assert_eq!(text, "\n\ndef test_keep():\n    assert True\n");
        assert!(text.contains("def test_keep():"), "subsequent test was swallowed:\n{text}");
    }

    #[test]
    fn extract_py_imports_handles_hash_in_triple_quote_and_mixed_triple_quotes() {
        let with_hash = "BANNER = \"\"\"\n# closing \"\"\"\nimport private_mod\n";
        assert_eq!(
            extract_py_imports("app/a.py", with_hash),
            vec![(3, "private_mod".to_owned())]
        );
        let mixed = "DOC = \"\"\"inline\"\"\" + '''\nbody\n'''\nimport private_mod2\n";
        assert_eq!(
            extract_py_imports("app/b.py", mixed),
            vec![(4, "private_mod2".to_owned())]
        );
    }

    #[test]
    fn posix_normpath_preserves_leading_parent_traversal() {
        assert_eq!(posix_normpath("docs", "../../secret.py"), "../secret.py");
        assert_eq!(posix_normpath("", "a/../../secret.py"), "../secret.py");
        assert_eq!(posix_normpath("docs/sub", "../guide.md"), "docs/guide.md");
    }

    #[test]
    fn strip_markdown_links_handles_many_unclosed_brackets() {
        let brackets = "[".repeat(50_000);
        assert_eq!(strip_markdown_links(&brackets), brackets);
        let unclosed_url = "[a](".repeat(20_000);
        assert_eq!(strip_markdown_links(&unclosed_url), unclosed_url);
        assert_eq!(
            strip_markdown_links("Generated with [Claude Code](https://example.com/x) and [y](https://example.com/y)"),
            "Generated with Claude Code and y"
        );
    }
}
