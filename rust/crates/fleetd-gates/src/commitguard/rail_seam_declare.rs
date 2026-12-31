
use super::git::{merging_parents, show, Repo};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

const RUNG: &str = "[fab seam-declare]";
// The archive's census derives this from its release-owned scanner directory, not from the checkout.
const PRODUCT: &str = "scanners";
const DECLARE_OUT: &str = "way out: declare the module in fab/modules.py in two lane commits — \
    (1) add it to one bucket of SEAM_BUCKETS (the bucket its imports sit in; drop a deleted module \
    from its bucket) and commit; (2) add ('<module>', '<bucket>', '<sha of commit 1>') to \
    DIRECTORY_CATALOG_ADDITIONS and commit, since a commit cannot cite its own sha; then push again";
const PATH_BYTES: usize = 1024 * 1024;
const SOURCE_BYTES: usize = 512 * 1024;
const MAX_DEPTH: usize = 48;

#[derive(Debug, PartialEq, Eq)]
enum State {
    Ok,
    Refuse(String),
    Unknown(String),
}

type Paths = BTreeSet<Vec<u8>>;

fn read(repo: &Repo, args: &[&str], limit: usize) -> Option<Vec<u8>> {
    let mut cmd = vec![
        "--no-pager",
        "--no-replace-objects",
        "--no-lazy-fetch",
        "--no-optional-locks",
        "--literal-pathspecs",
    ];
    cmd.extend_from_slice(args);
    let got = repo.git_read(&cmd, None, &[], limit);
    // A capped child can exit zero even if only a prefix of stdout was read.
    (got.ok() && got.out.len() < limit).then_some(got.out)
}

fn paths(raw: &[u8]) -> Option<Paths> {
    if !raw.is_empty() && !raw.ends_with(b"\0") {
        return None;
    }
    Some(
        raw.split(|b| *b == 0)
            .filter(|p| p.starts_with(b"fab/") && p.ends_with(b".py"))
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

fn index_entries(raw: &[u8]) -> Option<(Paths, Option<&str>)> {
    let records = raw
        .strip_suffix(b"\0")
        .or_else(|| raw.is_empty().then_some(raw))?;
    let mut paths = Paths::new();
    let mut catalogue_oid = None;
    for record in records.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|b| *b == b'\t')?;
        let path = &record[tab + 1..];
        if !path.starts_with(b"fab/") || !path.ends_with(b".py") {
            continue;
        }
        paths.insert(path.to_vec());
        if path == b"fab/modules.py" {
            let mut fields = record[..tab].split(|b| *b == b' ');
            let (mode, oid, stage) = (fields.next()?, fields.next()?, fields.next()?);
            if matches!(mode, b"100644" | b"100755") && stage == b"0" {
                if !matches!(oid.len(), 40 | 64) || !oid.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                catalogue_oid = std::str::from_utf8(oid).ok();
            }
        }
    }
    Some((paths, catalogue_oid))
}

fn staged_state(repo: &Repo) -> State {
    let index = read(
        repo,
        &[
            "ls-files",
            "--cached",
            "--stage",
            "-z",
            "--full-name",
            "--",
            "fab",
        ],
        PATH_BYTES,
    );
    let (paths_in_index, catalogue_oid) = index
        .as_deref()
        .and_then(index_entries)
        .map_or((None, None), |(paths, oid)| (Some(paths), oid));
    // A repository that has never had fab/modules.py has no seam declarations to read: the check has
    // nothing to do and says nothing. Its trees are HEAD and, for a merge in progress, every parent;
    // none of them holding the file and the index staging none means no census is owed. A repository
    // that has the file in HEAD and loses it in the index still warns below.
    if paths_in_index
        .as_ref()
        .is_some_and(|paths| !paths.contains(&b"fab/modules.py".to_vec()))
        && proven_no_parent_has_catalogue(repo)
    {
        return State::Ok;
    }
    staged(
        paths_in_index,
        || {
            read(
                repo,
                &["ls-tree", "-r", "-z", "--name-only", "HEAD", "--", "fab"],
                PATH_BYTES,
            )
            .and_then(|raw| paths(&raw))
        },
        // Bind the source to the same index observation as the path set; no symlink or checkout read.
        || read(repo, &["cat-file", "blob", catalogue_oid?], SOURCE_BYTES),
    )
}

/// Proves that no parent tree of this commit holds fab/modules.py. The parents are HEAD, and for a
/// merge in progress each merged side ([`merging_parents`], which also reads the sides git names only
/// in the environment before it writes MERGE_HEAD). An unborn HEAD names no tree at all, so it proves
/// nothing either: the answer is then false, and the caller keeps the reading that warns. A failed read
/// proves nothing and is not absence: the answer is then false too.
fn proven_no_parent_has_catalogue(repo: &Repo) -> bool {
    let parents = merging_parents(repo);
    !parents.is_empty()
        && parents.iter().all(|parent| {
            match read(
                repo,
                &[
                    "ls-tree",
                    "-z",
                    "--name-only",
                    parent,
                    "--",
                    "fab/modules.py",
                ],
                PATH_BYTES,
            ) {
                Some(raw) => raw.is_empty(),
                None => false,
            }
        })
}

fn staged(
    index: Option<Paths>,
    head: impl FnOnce() -> Option<Paths>,
    source: impl FnOnce() -> Option<Vec<u8>>,
) -> State {
    let Some(index) = index else {
        return State::Unknown("the index of this repository cannot be read, so whether this commit declares every fab module is UNMEASURED".into());
    };
    // An unreadable HEAD (including an unborn branch) is not proof that the paths are unchanged.
    if index.is_empty() || head().as_ref() == Some(&index) {
        return State::Ok;
    }
    let Ok(index) = index
        .iter()
        .map(|path| std::str::from_utf8(path))
        .collect::<Result<Vec<_>, _>>()
    else {
        return State::Unknown("the index contains a fab source path that is not UTF-8".into());
    };
    let Some(source) = source() else {
        return State::Unknown("fab/modules.py is missing or unreadable in the index, so the declarations this commit would land cannot be read".into());
    };
    let buckets = std::str::from_utf8(&source)
        .map_err(|_| "the staged blob is not UTF-8")
        .and_then(declarations);
    match buckets {
        Ok(buckets) => match census(&index, &buckets) {
            Ok(()) => State::Ok,
            Err(state) => state,
        },
        Err(why) => unreadable(why),
    }
}

fn unreadable(why: &str) -> State {
    State::Unknown(format!(
        "the fab/modules.py of this tree cannot be read as seam declarations ({why})"
    ))
}

fn warning(err: &mut dyn Write, why: &str) {
    let _ = writeln!(
        err,
        "{RUNG} WARNING: {why} -- the staged seam-declaration check was NOT taken"
    );
}

/// Native rung entry, not an installer or a profile switch.
pub(super) fn run_staged(repo: &Repo, err: &mut dyn Write) -> i32 {
    match staged_state(repo) {
        State::Ok => 0,
        State::Unknown(why) => {
            warning(err, &why);
            0
        }
        State::Refuse(why) => {
            let _ = writeln!(
                err,
                "{RUNG} REFUSED: the tree this commit would produce does not declare every fab module, so its seam census cannot be taken: {why}\n{DECLARE_OUT}"
            );
            1
        }
    }
}

fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut escaped = String::from(quote);
    for c in show(text.as_bytes()).chars() {
        if c == quote {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped.push(quote);
    escaped
}

fn census(index: &[&str], buckets: &Literal) -> Result<(), State> {
    let refuse = |why: String| State::Refuse(why);
    let Literal::Dict(buckets) = buckets else {
        return Err(refuse("empty or invalid seam buckets".into()));
    };
    if buckets.is_empty() {
        return Err(refuse("empty or invalid seam buckets".into()));
    }
    let mut declared = BTreeMap::new();
    for (bucket, names) in buckets {
        let invalid = || refuse(format!("invalid bucket declaration: {}", bucket.repr()));
        let (Literal::Text(bucket), Literal::Tuple(names)) = (bucket, names) else {
            return Err(invalid());
        };
        if bucket.is_empty() || names.is_empty() {
            return Err(invalid());
        }
        for name in names {
            let invalid = || refuse(format!("invalid unit declaration: {}", name.repr()));
            let Literal::Text(name) = name else {
                return Err(invalid());
            };
            if !name.is_ascii() {
                return Err(unreadable(
                    "non-ASCII unit identifier is outside the native literal subset",
                ));
            }
            if !identifier(name) {
                return Err(invalid());
            }
            if declared.insert(name.as_str(), bucket.as_str()).is_some() {
                return Err(refuse(format!(
                    "duplicate unit declaration: {name} ({PRODUCT}:{name})"
                )));
            }
        }
    }
    let mut units = BTreeMap::new();
    for path in index {
        let relative = path.strip_prefix("fab/").unwrap();
        let p = Path::new(relative);
        if p.is_absolute()
            || p.extension().and_then(|e| e.to_str()) != Some("py")
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(refuse(format!(
                "invalid source path: {}",
                show(relative.as_bytes())
            )));
        }
        let is_package = relative.contains('/');
        let unit = if let Some((first, _)) = relative.split_once('/') {
            first
        } else {
            relative.strip_suffix(".py").unwrap()
        };
        if units
            .insert(unit, is_package)
            .is_some_and(|old| old != is_package)
        {
            let unit = show(unit.as_bytes());
            return Err(refuse(format!(
                "module/package collision: {unit} ({PRODUCT}:{unit})"
            )));
        }
    }
    let missing: BTreeSet<_> = units
        .keys()
        .copied()
        .filter(|name| !declared.contains_key(name))
        .collect();
    let stale: BTreeSet<_> = declared
        .iter()
        .filter_map(|(&name, &bucket)| {
            (!units.contains_key(name) && !matches!(bucket, "FLEET" | "web" | "retire"))
                .then_some(name)
        })
        .collect();
    if missing.is_empty() && stale.is_empty() {
        return Ok(());
    }
    let listing =
        |names: &BTreeSet<&str>| names.iter().map(|s| repr(s)).collect::<Vec<_>>().join(", ");
    let products = missing
        .union(&stale)
        .map(|s| format!("{PRODUCT}:{}", show(s.as_bytes())))
        .collect::<Vec<_>>()
        .join(", ");
    Err(refuse(format!(
        "unclassified units [{}]; stale declarations [{}] -- add each new unit to one bucket of SEAM_BUCKETS in fab/modules.py (the bucket its imports sit in) and drop each stale one -- product units {products}",
        listing(&missing),
        listing(&stale)
    )))
}

// The registry is Python source, but only two top-level literal assignments are data for this rung.
// Lex the entire blob for logical lines, comments, strings and grouping (never import or run it).
// This is not a Python grammar: unrelated statements are opaque, and unsupported table literals
// are Unknown, not fabricated placements. Both source size and nesting are bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delimiter {
    Paren,
    Bracket,
    Brace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    String(&'a str, bool), // content, raw
    Open(Delimiter),
    Close(Delimiter),
    Symbol(u8),
    Operator,
}

impl Token<'_> {
    fn grouping(byte: u8) -> Option<Self> {
        const PYTHON_GROUPS: [(Delimiter, [u8; 2]); 3] = [
            (Delimiter::Paren, *b"()"),
            (Delimiter::Bracket, *b"[]"),
            (Delimiter::Brace, *b"{}"),
        ];
        for (kind, [open, close]) in PYTHON_GROUPS {
            if byte == open {
                return Some(Self::Open(kind));
            }
            if byte == close {
                return Some(Self::Close(kind));
            }
        }
        None
    }
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

fn declarations(source: &str) -> Result<Literal, &'static str> {
    if source.starts_with('\u{feff}') {
        return Err("SyntaxError: UTF-8 byte order mark in Python text");
    }
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    let bytes = normalized.as_bytes();
    if bytes.contains(&0) {
        return Err("SyntaxError: NUL in source");
    }
    let mut tables = [None, None];
    let mut line = Vec::new();
    let mut stack = Vec::new();
    let (mut at, mut start, mut indented) = (0, true, false);
    while let Some(&b) = bytes.get(at) {
        match b {
            b' ' | b'\t' | 0x0c => {
                if start {
                    indented = b != 0x0c;
                }
                at += 1;
                continue;
            }
            b'#' => {
                while bytes.get(at).is_some_and(|b| *b != b'\n') {
                    at += 1;
                }
                continue;
            }
            b'\n' => {
                if stack.is_empty() {
                    if !indented {
                        assignments(&line, &mut tables)?;
                    }
                    line.clear();
                    start = true;
                    indented = false;
                }
                at += 1;
                continue;
            }
            b'\\' if bytes.get(at + 1) == Some(&b'\n') => {
                at += 2;
                start = false;
                continue;
            }
            b'\\' => return Err("SyntaxError: invalid line continuation"),
            _ => {}
        }
        start = false;
        let token = if matches!(b, b'\'' | b'"') {
            let (end, content) = quoted(bytes, at)?;
            at = end;
            Token::String(&normalized[content], false)
        } else if word(b) {
            let begin = at;
            while bytes.get(at).copied().is_some_and(word) {
                at += 1;
            }
            let prefix = &normalized[begin..at];
            if matches!(bytes.get(at), Some(b'\'' | b'"')) {
                match prefix.to_ascii_lowercase().as_str() {
                    "r" | "u" => {
                        let (end, content) = quoted(bytes, at)?;
                        at = end;
                        Token::String(&normalized[content], prefix.eq_ignore_ascii_case("r"))
                    }
                    "f" | "fr" | "rf" | "t" | "tr" | "rt" => {
                        let (end, content) = quoted(bytes, at)?;
                        // A matching quote inside a replacement field isn't the end of its string.
                        // Do not let tokens after such a fence be counted as top-level assignments.
                        if !closed_format_fields(&bytes[content]) {
                            return Err("unsupported formatted-string syntax");
                        }
                        at = end;
                        Token::Operator // Unlike plain strings, never a table literal.
                    }
                    "b" | "br" | "rb" => {
                        at = quoted(bytes, at)?.0;
                        Token::Operator
                    }
                    _ => Token::Word(prefix),
                }
            } else {
                Token::Word(prefix)
            }
        } else {
            at += 1;
            if let Some(group) = Token::grouping(b) {
                match group {
                    Token::Open(kind) => {
                        stack.push(kind);
                        if stack.len() > MAX_DEPTH {
                            return Err("nesting limit reached");
                        }
                    }
                    Token::Close(kind) if stack.pop() != Some(kind) => {
                        return Err("SyntaxError: unmatched closing delimiter");
                    }
                    _ => {}
                }
                group
            } else if matches!(
                b,
                b'=' | b'+'
                    | b'-'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'&'
                    | b'|'
                    | b'^'
                    | b'@'
                    | b':'
                    | b'<'
                    | b'>'
                    | b'!'
            ) && bytes.get(at) == Some(&b'=')
            {
                at += 1;
                Token::Operator
            } else {
                Token::Symbol(b)
            }
        };
        if !indented {
            line.push(token);
        }
    }
    if !stack.is_empty() {
        return Err("SyntaxError: unclosed delimiter");
    }
    assignments(&line, &mut tables)?;
    let [Some(buckets), Some(_baseline)] = tables else {
        return Err("ValueError: missing literal seam declarations");
    };
    Ok(buckets)
}

fn quoted(bytes: &[u8], at: usize) -> Result<(usize, std::ops::Range<usize>), &'static str> {
    let quote = bytes[at];
    let triple = [quote; 3];
    let fence = if bytes[at..].starts_with(&triple) {
        &triple[..]
    } else {
        &triple[..1]
    };
    let start = at + fence.len();
    let mut end = start;
    while let Some(&b) = bytes.get(end) {
        if bytes[end..].starts_with(fence) {
            return Ok((end + fence.len(), start..end));
        }
        match b {
            b'\\' => end += 2,
            b'\n' if fence.len() == 1 => break,
            _ => end += 1,
        }
    }
    Err("SyntaxError: unterminated string")
}

fn closed_format_fields(bytes: &[u8]) -> bool {
    use Delimiter::Brace;
    use Token::{Close, Open};
    let (mut at, mut depth) = (0, 0);
    while let Some(&b) = bytes.get(at) {
        match (Token::grouping(b), b) {
            (Some(Open(Brace) | Close(Brace)), _)
                if depth == 0 && bytes.get(at + 1) == Some(&b) =>
            {
                at += 1;
            }
            (Some(Open(Brace)), _) => depth += 1,
            (Some(Close(Brace)), _) if depth == 0 => return false,
            (Some(Close(Brace)), _) => depth -= 1,
            (_, b'#') if depth != 0 => return false, // May be a comment inside a replacement field.
            (_, b'\'' | b'"') if depth != 0 => {
                let Ok((end, _)) = quoted(bytes, at) else {
                    return false;
                };
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    depth == 0
}

fn assignments(line: &[Token<'_>], tables: &mut [Option<Literal>; 2]) -> Result<(), &'static str> {
    use Delimiter::Paren;
    use Token::{Close, Open, Symbol, Word};
    // Semicolons in an inline suite are still inside that suite, not module assignments.
    if matches!(
        line.first(),
        Some(Word(
            "if" | "elif"
                | "else"
                | "while"
                | "for"
                | "try"
                | "except"
                | "finally"
                | "with"
                | "def"
                | "class"
                | "async"
        ))
    ) {
        return Ok(());
    }
    let (mut depth, mut start) = (0, 0);
    let mut targets = Vec::new();
    let mut plain_chain = true;
    for (i, &token) in line
        .iter()
        .chain(std::iter::once(&Symbol(b';')))
        .enumerate()
    {
        match token {
            Open(_) => depth += 1,
            Close(_) => depth -= 1,
            Symbol(b'=') if depth == 0 => {
                let mut target = &line[start..i];
                while let [Open(Paren), inner @ .., Close(Paren)] = target {
                    target = inner;
                }
                match target {
                    [Word("SEAM_BUCKETS")] => targets.push((0, "SEAM_BUCKETS")),
                    [Word("SEAM_BASELINE")] => targets.push((1, "SEAM_BASELINE")),
                    [Word(alias)] if !alias.is_ascii() => {
                        // Python normalizes source identifiers; do not miss an alias for a table.
                        return Err(
                            "non-ASCII assignment target is outside the native literal subset",
                        );
                    }
                    [Word(alias)]
                        if identifier(alias)
                            && !matches!(
                                *alias,
                                "True"
                                    | "False"
                                    | "None"
                                    | "lambda"
                                    | "pass"
                                    | "return"
                                    | "del"
                                    | "yield"
                                    | "raise"
                                    | "assert"
                                    | "break"
                                    | "continue"
                                    | "global"
                                    | "nonlocal"
                                    | "import"
                                    | "from"
                                    | "in"
                                    | "is"
                                    | "not"
                                    | "and"
                                    | "or"
                                    | "as"
                                    | "await"
                                    | "if"
                                    | "elif"
                                    | "else"
                                    | "while"
                                    | "for"
                                    | "try"
                                    | "except"
                                    | "finally"
                                    | "with"
                                    | "def"
                                    | "class"
                                    | "async"
                            ) => {}
                    _ => plain_chain = false,
                }
                start = i + 1;
            }
            Symbol(b';') if depth == 0 => {
                if !targets.is_empty() && !plain_chain {
                    return Err("unsupported seam table assignment target");
                }
                for (slot, name) in targets.drain(..) {
                    if tables[slot].is_some() {
                        return Err(if slot == 0 {
                            "ValueError: duplicate seam table: SEAM_BUCKETS"
                        } else {
                            "ValueError: duplicate seam table: SEAM_BASELINE"
                        });
                    }
                    let mut parser = Literals(&line[start..i]);
                    let value = parser.tuple(None).map_err(|error| match (error, name) {
                        ("duplicate key", "SEAM_BUCKETS") => {
                            "ValueError: duplicate literal key in SEAM_BUCKETS"
                        }
                        ("duplicate key", _) => {
                            "ValueError: duplicate literal key in SEAM_BASELINE"
                        }
                        _ => "ValueError: expected a supported literal seam table",
                    })?;
                    if !parser.0.is_empty() {
                        return Err("ValueError: expected a supported literal seam table");
                    }
                    tables[slot] = Some(value);
                }
                plain_chain = true;
                start = i + 1;
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug)]
enum Literal {
    Text(String),
    Tuple(Vec<Self>),
    Dict(Vec<(Self, Self)>),
    List(Vec<Self>),
    Set(Vec<Self>),
    Integer(i128),
    Bool(bool),
    None,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key<'a> {
    Text(&'a str),
    Tuple(Vec<Self>),
    Integer(i128),
    None,
}

impl Literal {
    fn key(&self) -> Option<Key<'_>> {
        Some(match self {
            Self::Text(s) => Key::Text(s),
            Self::Integer(n) => Key::Integer(*n),
            Self::Bool(b) => Key::Integer(i128::from(*b)),
            Self::None => Key::None,
            Self::Tuple(xs) => Key::Tuple(xs.iter().map(Self::key).collect::<Option<_>>()?),
            _ => return None,
        })
    }

    fn repr(&self) -> String {
        let sequence = |xs: &[Self]| xs.iter().map(Self::repr).collect::<Vec<_>>().join(", ");
        match self {
            Self::Text(s) => repr(s),
            Self::Tuple(xs) => {
                format!("({}{})", sequence(xs), if xs.len() == 1 { "," } else { "" })
            }
            Self::Dict(xs) => format!(
                "{{{}}}",
                xs.iter()
                    .map(|(k, v)| format!("{}: {}", k.repr(), v.repr()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::List(xs) => format!("[{}]", sequence(xs)),
            Self::Set(xs) => format!("{{{}}}", sequence(xs)),
            Self::Integer(n) => n.to_string(),
            Self::Bool(true) => "True".into(),
            Self::Bool(false) => "False".into(),
            Self::None => "None".into(),
        }
    }
}

struct Literals<'a, 't>(&'t [Token<'a>]);

impl<'a> Literals<'a, '_> {
    fn take(&mut self, token: Token<'a>) -> bool {
        if self.0.first() == Some(&token) {
            self.0 = &self.0[1..];
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: Token<'a>) -> Result<(), &'static str> {
        self.take(token).then_some(()).ok_or("delimiter")
    }

    // A parenthesized single value is not a tuple without its comma.
    fn tuple(&mut self, end: Option<Token<'a>>) -> Result<Literal, &'static str> {
        if end.is_some_and(|token| self.take(token)) {
            return Ok(Literal::Tuple(Vec::new()));
        }
        let first = self.atom()?;
        if !self.take(Token::Symbol(b',')) {
            if let Some(end) = end {
                self.expect(end)?;
            }
            return Ok(first);
        }
        Ok(Literal::Tuple(self.tail(vec![first], end)?))
    }

    fn tail(
        &mut self,
        mut values: Vec<Literal>,
        end: Option<Token<'a>>,
    ) -> Result<Vec<Literal>, &'static str> {
        loop {
            if end.map_or(self.0.is_empty(), |token| self.take(token)) {
                return Ok(values);
            }
            values.push(self.atom()?);
            if !self.take(Token::Symbol(b',')) {
                if let Some(end) = end {
                    self.expect(end)?;
                }
                return Ok(values);
            }
        }
    }

    fn atom(&mut self) -> Result<Literal, &'static str> {
        use Delimiter::{Brace, Bracket, Paren};
        use Token::{Close, Open, String, Symbol, Word};
        let Some((&first, rest)) = self.0.split_first() else {
            return Err("literal");
        };
        self.0 = rest;
        match first {
            String(text, raw) => {
                let mut s = unescape(text, raw)?;
                while let Some((&String(text, raw), rest)) = self.0.split_first() {
                    s.push_str(&unescape(text, raw)?);
                    self.0 = rest;
                }
                Ok(Literal::Text(s))
            }
            Word("None") => Ok(Literal::None),
            Word("True") => Ok(Literal::Bool(true)),
            Word("False") => Ok(Literal::Bool(false)),
            Word(n) => integer(n).map(Literal::Integer),
            Symbol(sign @ (b'+' | b'-')) => {
                let Some((Word(n), rest)) = self.0.split_first() else {
                    return Err("integer");
                };
                self.0 = rest;
                let n = integer(n)?;
                Ok(Literal::Integer(if sign == b'-' { -n } else { n }))
            }
            Open(Paren) => self.tuple(Some(Close(Paren))),
            Open(Bracket) => Ok(Literal::List(self.tail(Vec::new(), Some(Close(Bracket)))?)),
            Open(Brace) => self.braces(),
            _ => Err("literal"),
        }
    }

    fn braces(&mut self) -> Result<Literal, &'static str> {
        use Token::{Close, Symbol};
        let end = Close(Delimiter::Brace);
        if self.take(end) {
            return Ok(Literal::Dict(Vec::new()));
        }
        let first = self.atom()?;
        if !self.take(Symbol(b':')) {
            let values = if self.take(Symbol(b',')) {
                self.tail(vec![first], Some(end))?
            } else {
                self.expect(end)?;
                vec![first]
            };
            if values.iter().any(|v| v.key().is_none()) {
                return Err("unhashable set element");
            }
            return Ok(Literal::Set(values));
        }
        let mut items = vec![(first, self.atom()?)];
        while !self.take(end) {
            self.expect(Symbol(b','))?;
            if self.take(end) {
                break;
            }
            let key = self.atom()?;
            self.expect(Symbol(b':'))?;
            items.push((key, self.atom()?));
        }
        let mut keys = BTreeSet::new();
        for (key, _) in &items {
            if !keys.insert(key.key().ok_or("unhashable key")?) {
                return Err("duplicate key");
            }
        }
        Ok(Literal::Dict(items))
    }
}

fn integer(raw: &str) -> Result<i128, &'static str> {
    // Registry counts use decimal. Reject unsupported spellings, rather than misreading e.g. 01.
    if raw.is_empty()
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.starts_with('0') && raw.bytes().any(|b| b != b'0'))
    {
        return Err("integer");
    }
    raw.parse().map_err(|_| "integer")
}

fn unescape(text: &str, raw: bool) -> Result<String, &'static str> {
    if raw || !text.contains('\\') {
        return Ok(text.into());
    }
    let mut chars = text.chars();
    let mut s = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            s.push(c);
            continue;
        }
        let c = match chars.next().ok_or("escape")? {
            c @ ('\\' | '\'' | '"') => c,
            '\n' => continue,
            'a' => '\x07',
            'b' => '\x08',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            width @ ('x' | 'u' | 'U') => {
                let mut n = 0;
                for _ in 0..match width {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                } {
                    n = n * 16 + chars.next().and_then(|c| c.to_digit(16)).ok_or("escape")?;
                }
                char::from_u32(n).ok_or("escape")?
            }
            _ => return Err("escape"),
        };
        s.push(c);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MODULES: &str =
        "SEAM_BUCKETS = {'core': ('modules', 'alpha')}\nSEAM_BASELINE = {('core', 'web'): 3}\n";
    const INDEX: &[u8] = b"fab/modules.py\0fab/alpha/__init__.py\0fab/alpha/inner.py\0";

    fn judge(index: &[u8], source: &str) -> State {
        staged(paths(index), || None, || Some(source.as_bytes().to_vec()))
    }

    #[test]
    fn empty_and_unchanged_path_sets_do_not_read_declarations() {
        assert_eq!(
            staged(
                paths(b"README\0"),
                || panic!("read HEAD"),
                || panic!("read blob")
            ),
            State::Ok
        );
        let head = b"fab/alpha/inner.py\0fab/alpha/__init__.py\0fab/modules.py\0fab/README\0";
        assert_eq!(
            staged(paths(INDEX), || paths(head), || panic!("read blob")),
            State::Ok
        );
        assert!(
            matches!(staged(paths(b"fab/modules.py\0"), || paths(head), || Some(MODULES.as_bytes().to_vec())),
            State::Refuse(why) if why.contains("stale declarations ['alpha']"))
        );
    }

    #[test]
    fn census_places_nested_paths_and_distinguishes_missing_stale_and_colliding_units() {
        let with_external = MODULES.replace(
            "'core':",
            "'FLEET': ('remote',), 'web': ('site',), 'retire': ('retired',), 'core':",
        );
        assert_eq!(judge(INDEX, &with_external), State::Ok);
        let wrong = with_external.replace("'alpha'", "'zeta'");
        assert!(matches!(judge(INDEX, &wrong), State::Refuse(why)
            if why.contains("unclassified units ['alpha']; stale declarations ['zeta']")
                && why.ends_with("product units scanners:alpha, scanners:zeta")));
        assert!(
            matches!(judge(&[INDEX, b"fab/alpha.py\0"].concat(), MODULES), State::Refuse(why)
            if why == "module/package collision: alpha (scanners:alpha)")
        );
        assert!(
            matches!(judge(&[INDEX, b"fab/.py\0"].concat(), MODULES), State::Refuse(why)
            if why == "invalid source path: .py")
        );
        assert!(
            matches!(judge(&[INDEX, b"fab/one\ntwo.py\0"].concat(), MODULES), State::Refuse(why)
            if why.contains("['one\\ntwo']") && !why.contains('\n'))
        );
    }

    #[test]
    fn literal_declaration_errors_refuse_only_after_the_tables_are_read() {
        for (table, why) in [
            ("{}", "empty or invalid seam buckets"),
            ("None", "empty or invalid seam buckets"),
            ("{'core': ['alpha']}", "invalid bucket declaration: 'core'"),
            ("{'core': ('alpha')}", "invalid bucket declaration: 'core'"),
            ("{'core': (23,)}", "invalid unit declaration: 23"),
            (
                "{'core': ('alpha', 'alpha')}",
                "duplicate unit declaration: alpha (scanners:alpha)",
            ),
        ] {
            assert_eq!(
                judge(
                    INDEX,
                    &format!("SEAM_BUCKETS = {table}\nSEAM_BASELINE = {{}}\n")
                ),
                State::Refuse(why.into())
            );
        }
        for (source, why) in [
            ("SEAM_BUCKETS = {}", "missing literal seam declarations"),
            (
                "SEAM_BUCKETS = {'a': (), 'a': ()}\nSEAM_BASELINE = {}",
                "duplicate literal key in SEAM_BUCKETS",
            ),
            (
                "SEAM_BUCKETS = {}\nSEAM_BASELINE = [{(1,): 1, (True,): 2}]",
                "duplicate literal key in SEAM_BASELINE",
            ),
            (
                "SEAM_BUCKETS = {}\nSEAM_BUCKETS = {}\nSEAM_BASELINE = {}",
                "duplicate seam table: SEAM_BUCKETS",
            ),
            (
                "SEAM_BUCKETS = build()\nSEAM_BASELINE = {}",
                "expected a supported literal seam table",
            ),
            ("SEAM_BUCKETS = {\nSEAM_BASELINE = {}", "unclosed delimiter"),
            (
                "SEAM_BUCKETS = call() = {}\nSEAM_BASELINE = {}",
                "unsupported seam table assignment target",
            ),
        ] {
            assert!(
                matches!(judge(INDEX, source), State::Unknown(detail) if detail.contains(why)),
                "{source}"
            );
        }
    }

    #[test]
    fn token_boundaries_do_not_count_comments_docstrings_or_nested_assignments() {
        let source = r#""""
SEAM_BUCKETS = {'decoy': ('pretend',)}
SEAM_BASELINE = {}
"""
# SEAM_BUCKETS = bad()
if False: ignored = None; SEAM_BUCKETS = bad()
def example():
    SEAM_BASELINE = bad()
text = f"literal {{braces}} and {value['key']}"
(SEAM_BUCKETS) = alias = {r'core': ('modules', 'al' u'ph\x61',)}; SEAM_BASELINE = {('core', 'web'): +3}
"#;
        assert_eq!(judge(INDEX, source), State::Ok);
        // An early same-quote fence inside the f-string's field is not permission to lex its body.
        let source = format!("{MODULES}text = f\"{{values[\"key\"]}}\"");
        assert!(
            matches!(judge(INDEX, &source), State::Unknown(why) if why.contains("formatted-string"))
        );
    }

    #[test]
    fn grouping_keeps_literal_tables_separate_from_equal_operators_and_format_fields() {
        let source = r#"
SEAM_BUCKETS == {}
SEAM_BASELINE |= {}
other = ([one != two, one <= two, one >= two, (bound := 3)], {'key': ')]}'})
text = f"{{literal}} {values[{1, 2}]:{width}}"
(SEAM_BUCKETS) = {'core': ('modules', 'alpha')}; SEAM_BASELINE = [{('core', 'web'): 3}]
"#;
        assert_eq!(judge(INDEX, source), State::Ok);

        for invalid in ["extra = ([)]", "extra = {]", "extra = (}"] {
            assert!(
                matches!(judge(INDEX, &format!("{MODULES}{invalid}")),
                State::Unknown(why) if why.contains("unmatched closing delimiter")),
                "{invalid}"
            );
        }
        assert!(
            matches!(judge(INDEX, &format!("{MODULES}text = f\"literal }}\"")),
            State::Unknown(why) if why.contains("unsupported formatted-string syntax"))
        );
    }

    #[test]
    fn index_snapshot_binds_only_a_regular_stage_zero_catalogue() {
        let oid = "1111111111111111111111111111111111111111";
        for (mode, stage, expected) in [
            ("100644", 0, Some(oid)),
            ("120000", 0, None),
            ("100644", 2, None),
        ] {
            let raw = format!("{mode} {oid} {stage}\tfab/modules.py\0");
            assert_eq!(
                index_entries(raw.as_bytes()),
                Some((paths(b"fab/modules.py\0").unwrap(), expected))
            );
            assert_eq!(index_entries(raw.trim_end_matches('\0').as_bytes()), None);
        }
    }

    #[test]
    fn unreadable_index_and_blob_are_not_empty_or_red() {
        assert!(
            matches!(staged(paths(b"truncated"), || panic!("read HEAD"), || panic!("read blob")),
            State::Unknown(why) if why.ends_with("UNMEASURED"))
        );
        assert!(matches!(staged(paths(INDEX), || None, || None),
            State::Unknown(why) if why.contains("missing or unreadable in the index")));
        assert!(matches!(staged(paths(INDEX), || None, || Some(vec![0xff])),
            State::Unknown(why) if why.contains("not UTF-8")));
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            loop {
                let root = std::env::temp_dir().join(format!(
                    "rail-seam-test-{}-{}",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&root) {
                    Ok(()) => return Self(root),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("create scratch repository: {e}"),
                }
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cli_judges_the_index_not_the_worktree_without_running_a_hook() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut repo = Repo::at(root);
        repo.env = [
            ("GIT_DIR", root.join(".git")),
            ("GIT_COMMON_DIR", root.join(".git")),
            ("GIT_WORK_TREE", root.clone()),
            ("GIT_INDEX_FILE", root.join("fixture.index")),
            ("GIT_CONFIG_GLOBAL", PathBuf::from("/dev/null")),
            ("GIT_CONFIG_NOSYSTEM", PathBuf::from("1")),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into_os_string().into_string().unwrap()))
        .collect();
        let git = |args: &[&str]| {
            let mut command = vec!["-c", "core.hooksPath=/dev/null"];
            command.extend_from_slice(args);
            let result = repo.git_read(
                &command,
                None,
                &["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"],
                65536,
            );
            assert!(result.ok(), "git {args:?}: {}", result.err_text());
        };
        let run = || {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = super::super::rail_staged::invoke(
                &repo,
                "seam-declare",
                &["--staged".into()],
                &mut out,
                &mut err,
            );
            assert!(out.is_empty());
            (rc, String::from_utf8(err).unwrap())
        };
        git(&["init", "-q", "--template="]);
        fs::create_dir(root.join("fab")).unwrap();
        fs::write(root.join("fab/alpha.py"), "# fixture\n").unwrap();
        let modules = root.join("fab/modules.py");
        // Remove only the unit, not the comma that keeps the bucket a tuple.
        fs::write(
            &modules,
            MODULES.replace("('modules', 'alpha')", "('modules',)"),
        )
        .unwrap();
        git(&["add", "--", "fab"]);
        fs::write(
            &modules,
            format!("{MODULES}raise RuntimeError('registry must not run')\n"),
        )
        .unwrap();
        let (rc, report) = run();
        assert_eq!(rc, 1, "{report}");
        assert!(
            report.starts_with("[fab seam-declare] REFUSED:"),
            "{report}"
        );
        assert!(
            report.contains("unclassified units ['alpha']; stale declarations []"),
            "{report}"
        );
        assert!(report.ends_with(&format!("{DECLARE_OUT}\n")), "{report}");
        git(&["add", "--", "fab/modules.py"]);
        fs::write(&modules, "unstaged working copy is irrelevant").unwrap();
        assert_eq!(run(), (0, String::new()));

        git(&["rm", "-f", "--cached", "--", "fab/modules.py"]);
        let (rc, report) = run();
        assert_eq!(rc, 0, "{report}");
        assert!(
            report.starts_with("[fab seam-declare] WARNING: fab/modules.py"),
            "{report}"
        );
        assert!(
            report.ends_with("-- the staged seam-declaration check was NOT taken\n"),
            "{report}"
        );
    }

    #[test]
    fn a_merge_of_a_repository_that_never_had_the_catalogue_says_nothing_and_one_that_lost_it_warns() {
        fn fixture(scratch: &Scratch) -> (Repo, Box<dyn Fn(&[&str])>, Box<dyn Fn() -> (i32, String)>) {
            let root = &scratch.0;
            let mut repo = Repo::at(root);
            repo.env = [
                ("GIT_DIR", root.join(".git")),
                ("GIT_COMMON_DIR", root.join(".git")),
                ("GIT_WORK_TREE", root.clone()),
                ("GIT_INDEX_FILE", root.join("fixture.index")),
                ("GIT_CONFIG_GLOBAL", PathBuf::from("/dev/null")),
                ("GIT_CONFIG_NOSYSTEM", PathBuf::from("1")),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into_os_string().into_string().unwrap()))
            .collect();
            let git = {
                let repo = repo.clone();
                move |args: &[&str]| {
                    let mut command = vec![
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                    ];
                    command.extend_from_slice(args);
                    let result = repo.git_read(
                        &command,
                        None,
                        &["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"],
                        65536,
                    );
                    assert!(result.ok(), "git {args:?}: {}", result.err_text());
                }
            };
            let run = {
                let repo = repo.clone();
                move || {
                    let (mut out, mut err) = (Vec::new(), Vec::new());
                    let rc = super::super::rail_staged::invoke(
                        &repo,
                        "seam-declare",
                        &["--staged".into()],
                        &mut out,
                        &mut err,
                    );
                    assert!(out.is_empty());
                    (rc, String::from_utf8(err).unwrap())
                }
            };
            (repo, Box::new(git), Box::new(run))
        }

        // A repository that never had the catalogue: its merge owes no census and says nothing.
        let never = Scratch::new();
        let (repo, git, run) = fixture(&never);
        git(&["init", "-q", "--template="]);
        fs::create_dir(repo.root.join("fab")).unwrap();
        fs::write(repo.root.join("fab/alpha.py"), "# fixture\n").unwrap();
        git(&["add", "--", "fab"]);
        git(&["commit", "-q", "-m", "alpha"]);
        git(&["checkout", "-q", "-b", "other"]);
        fs::write(repo.root.join("fab/beta.py"), "# fixture\n").unwrap();
        git(&["add", "--", "fab"]);
        git(&["commit", "-q", "-m", "beta"]);
        git(&["checkout", "-q", "-"]);
        git(&["merge", "-q", "--no-ff", "--no-commit", "other"]);
        assert_eq!(run(), (0, String::new()));

        // A repository that has the file in HEAD and loses it in the merge's index: still warned.
        let lost = Scratch::new();
        let (_repo, git, run) = fixture(&lost);
        git(&["init", "-q", "--template="]);
        fs::create_dir(lost.0.join("fab")).unwrap();
        fs::write(lost.0.join("fab/alpha.py"), "# fixture\n").unwrap();
        fs::write(lost.0.join("fab/modules.py"), MODULES).unwrap();
        git(&["add", "--", "fab"]);
        git(&["commit", "-q", "-m", "with catalogue"]);
        git(&["checkout", "-q", "-b", "other"]);
        git(&["rm", "-q", "--", "fab/modules.py"]);
        git(&["commit", "-q", "-m", "loses catalogue"]);
        git(&["checkout", "-q", "-"]);
        git(&["merge", "-q", "--no-ff", "--no-commit", "other"]);
        let (rc, report) = run();
        assert_eq!(rc, 0, "{report}");
        assert!(
            report.starts_with("[fab seam-declare] WARNING: fab/modules.py"),
            "{report}"
        );
        assert!(
            report.ends_with("-- the staged seam-declaration check was NOT taken\n"),
            "{report}"
        );
    }

    #[test]
    fn invocation_warnings_return_zero_without_inspecting_git() {
        let missing_repo = Repo::at("/nonexistent-rail-seam-repo");
        for (args, expected) in [
            (Vec::new(), "no --staged was given"),
            (
                vec!["--staged".into(), "--root".into()],
                "is not an argument this rung takes",
            ),
            (vec!["--staged".into()], "UNMEASURED"),
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                super::super::rail_staged::invoke(
                    &missing_repo,
                    "seam-declare",
                    &args,
                    &mut out,
                    &mut err
                ),
                0
            );
            let warning = String::from_utf8(err).unwrap();
            assert!(warning.starts_with("[fab seam-declare] WARNING:"));
            assert!(warning.contains(expected));
            assert!(warning.ends_with("-- the staged seam-declaration check was NOT taken\n"));
        }
    }
}
