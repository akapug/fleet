//! The one masker: a recorded command, a tool's answer or a transcript's words as a reader may see them, with every secret shown as [masked].
//!
//! It is not the outbound guard: secret_guard.patterns refuses a commit or a post, and its default shapes are read here too.

use crate::regex::{secret_patterns_default, Regex};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

pub const MASKED: &str = "[masked]";

/// A value as it is written after its flag or its name: quoted, quoted inside a JSON text, a quote that is not closed on its
/// line, the start of a list ([`list_end`] finds its end), or bare.
const VALUE: &str = r#"(?:\\"(?:[^"\\\n]|\\[^"\n])*\\"|"(?:[^"\\\n]|\\[^\n])*"|'[^'\n]*')[\w$%+/=-]*|\\?["'][^\n]*|\[|(?:[^\s"'`;&|<>\\]|\\[^"'\sn]|\\ )+"#;
/// Any words of the same command: a quoted one is passed over whole, whatever separators it holds.
const WORDS: &str = r#"(?:[ \t]+(?:"(?:[^"\\\n]|\\[^\n])*"|'[^'\n]*'|[^\s"';&|])+)*?"#;
/// Where a command's name may start.
const AT: &str = r#"(?:^|[\s;&|("'`/])"#;

/// What a pattern found: the text left of the value, the name the pattern gave it, what stands between, and the value.
struct Found<'a> {
    left: &'a str,
    name: &'a str,
    sep: &'a str,
    value: &'a str,
    quoted: bool,
    right: &'a str,
}

struct Shape {
    what: &'static str,
    /// One of these, in small letters, is in every text the pattern can match.
    needs: &'static [&'static str],
    /// The value is the group v, d or q; a pattern without one ends where the value starts.
    pattern: &'static str,
    secret: fn(&Found) -> bool,
}

/// The order matters: a header or a url goes before the plain name and value that would read a part of it.
const SHAPES: &[Shape] = &[
    Shape { what: "private key", needs: &["private key"], secret: any,
        pattern: r"-----BEGIN [A-Z ]*PRIVATE KEY-----(?P<v>(?s:.*?)-----END [A-Z ]*PRIVATE KEY-----|(?s:.*))" },
    Shape { what: "authorization header", needs: &["authorization"], secret: any,
        pattern: r#"(?i)authorization\\?["']?[ \t]*[:=][ \t]*\\?["']?(?:(?:bearer|basic|token|digest|negotiate|apikey)[ \t]+)?(?P<v>[^\s"'\\]+)"# },
    Shape { what: "bearer or basic value", needs: &["bearer", "basic"], secret: opaque,
        pattern: r"(?i)\b(?:bearer|basic)[ \t]+(?P<v>[A-Za-z0-9._~+/=-]{6,})" },
    Shape { what: "cookie header", needs: &["cookie"], secret: any,
        pattern: r#"(?i)cookie\\?["']?[ \t]*:[ \t]*\\?["']?(?P<v>[^"'\\\n]*=[^"'\\\n]+)"# },
    Shape { what: "curl cookie", needs: &["curl"], secret: |f| f.value.contains('=') && any(f),
        pattern: r"<AT>curl<WORDS>[ \t]+-b[ \t]*(?P<v><VALUE>)" },
    Shape { what: "url password", needs: &["://"], secret: any,
        pattern: r#"[A-Za-z][A-Za-z0-9+.-]*://[^/@\s:"'\\]*:(?P<v>[^\s"'/\\?#]+)@"# },
    Shape { what: "url token", needs: &["://"], secret: opaque,
        pattern: r#"(?i)https?://(?P<v>[^/@\s:"'\\?#]+)@"# },
    Shape { what: "user and password at a host", needs: &["@"], secret: login_at_host,
        pattern: r#"(?:^|[\s"'=(,])(?P<n>[A-Za-z0-9][A-Za-z0-9._-]*)(?P<s>:)(?P<v>[^\s@/"'\\]+)@(?:[A-Za-z][A-Za-z0-9.-]*|\d+\.\d+\.\d+\.\d+)"# },
    Shape { what: "login flag", needs: &["-u"], secret: login_flag,
        pattern: r#"(?:^|[\s"'])(?:-u|-U|--user|--proxy-user)[ \t]*=?[ \t]*(?:"[^":\\\n]+:(?P<d>[^"\n]+)|'[^':\n]+:(?P<q>[^'\n]+)|(?:\\?")?[^\s:"'\\-][^\s:"'\\]*:(?P<v>[^\s"'`;&|<>\\]+))"# },
    Shape { what: "mysql password", needs: &["mysql", "mariadb"], secret: any,
        pattern: r#"<AT>(?:mysql[a-z]*|mariadb(?:-[a-z]+)?)<WORDS>[ \t]+(?:'-p(?P<q>[^'\n]+)|"-p(?P<d>[^"\n]+)|-p(?P<v><VALUE>))"# },
    Shape { what: "redis password", needs: &["redis-cli", "valkey-cli", "keydb-cli"], secret: any,
        pattern: r"<AT>(?:redis|valkey|keydb)-cli<WORDS>[ \t]+(?:-a|--pass)(?:[ \t]+|=)(?P<v><VALUE>)" },
    Shape { what: "sshpass password", needs: &["sshpass"], secret: any,
        pattern: r"<AT>sshpass(?:[ \t]+-[A-Za-z]\S*)*?[ \t]+-p[ \t]*(?P<v><VALUE>)" },
    Shape { what: "registry login password", needs: &["login"], secret: any,
        pattern: r"<AT>(?:docker|podman|nerdctl|buildah|skopeo|helm|oras|az|oc)<WORDS>[ \t]+login<WORDS>[ \t]+-p[ \t=]*(?P<v><VALUE>)" },
    Shape { what: "openssl password", needs: &["pass:"], secret: any,
        pattern: r#"(?:^|[\s"'])-pass(?:in|out)?[ \t]+(?:\\?"pass:(?P<d>(?:[^"\\\n]|\\[^"\n])+)|'pass:(?P<q>[^'\n]+)|pass:(?P<v><VALUE>))"# },
    Shape { what: "ldap password", needs: &["ldap"], secret: any,
        pattern: r"<AT>ldap[a-z]+<WORDS>[ \t]+-w[ \t]*(?P<v><VALUE>)" },
    Shape { what: "ssh key passphrase", needs: &["ssh-keygen"], secret: any,
        pattern: r"<AT>ssh-keygen<WORDS>[ \t]+-[NP][ \t]*(?P<v><VALUE>)" },
    Shape { what: "vault token", needs: &["vault"], secret: |f| !f.value.contains('=') && opaque(f),
        pattern: r"<AT>vault<WORDS>[ \t]+login(?:[ \t]+-[A-Za-z]\S*)*[ \t]+(?P<v><VALUE>)" },
    Shape { what: "htpasswd password", needs: &["htpasswd"], secret: any,
        pattern: r#"<AT>htpasswd(?:[ \t]+-\S+)*?[ \t]+-[A-Za-z]*b[A-Za-z]*<WORDS>[ \t]+(?P<v><VALUE>)(?:[ \t]*(?:$|[\n;&|<>)])|["'\\])"# },
    Shape { what: "password piped in", needs: &["sudo", "-stdin", "--with-token", "chpasswd"], secret: |f| !ordinary(f, Kind::Password),
        pattern: r#"<AT>(?:echo|printf)(?:[ \t]+-[neE]+)*(?:[ \t]+["']?%s(?:\\+n)?["']?)?[ \t]+(?P<v>(?:<VALUE>)(?:[ \t]+(?:<VALUE>))*?)[ \t]*\|[ \t]*(?:(?:[\w./-]+/)?sudo(?:[ \t]+-\S+)*?[ \t]+-[A-Za-z]*S\b|(?:[^|;&\n]*[ \t])?(?:--(?:password|passphrase|token)-stdin|--with-token|chpasswd)\b)"# },
    Shape { what: "password in a here-string", needs: &["sudo"], secret: |f| !ordinary(f, Kind::Password),
        pattern: r"<AT>sudo<WORDS>[ \t]+-[A-Za-z]*S<WORDS>[ \t]*<<<[ \t]*(?P<v><VALUE>)" },
    Shape { what: "netrc password", needs: &["password"], secret: any,
        pattern: r"\b(?:machine(?:\s|\\n)+[^\s\\]+|default)(?:\s|\\n)+(?:(?:login|account)(?:\s|\\n)+[^\s\\]+(?:\s|\\n)+)*password(?:\s|\\n)+(?P<v><VALUE>)" },
    Shape { what: "session value", needs: &["sess"], secret: session,
        pattern: r#"(?i)(?:^|[\s;&"'?])(?P<n>PHPSESSID|JSESSIONID|(?:[A-Z]+_)*SESSION(?:_?ID|_COOKIE)?)=(?P<v><VALUE>)"# },
    Shape { what: "configured secret", needs: &["config"], secret: configured,
        pattern: r#"<AT>(?:git|npm|pnpm|yarn|aws|pip3?|poetry|gh|glab)<WORDS>[ \t]+config(?:ure)?(?:[ \t]+set)?(?:[ \t]+--?[A-Za-z][\w-]*)*[ \t]+(?P<n>[^\s"'=-][^\s"'=]*)(?P<s>[ \t]+)"# },
    Shape { what: "signed web token", needs: &["eyj"], secret: any,
        pattern: r"(?P<v>\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})" },
    Shape { what: "sign-in code", needs: &["4/0a"], secret: any,
        pattern: r"(?P<v>\b4/0A[A-Za-z0-9_-]{20,})" },
    Shape { what: "flag with a secret's name", needs: NAMES, secret: flagged,
        pattern: r#"(?:^|[\s"'(\[=])--?(?P<n>[A-Za-z][A-Za-z0-9_-]*)(?P<s>[ \t]+|=)"# },
    Shape { what: "name of a secret", needs: NAMES, secret: named,
        pattern: r#"(?P<n>[A-Za-z][A-Za-z0-9_-]*)(?P<s>\\?["']?[ \t]*(?::=|=>|===?|[:=])[ \t]*)"# },
    Shape { what: "provider's token", needs: &["sk", "rk_", "hf_", "xai-", "pat", "npm_", "glpat-", "gsk_", "dop_v1_", "aiza", "asia"], secret: digits,
        pattern: r"(?P<v>\b(?:sk|rk|hf|xai|pat|npm|glpat|gsk|dop_v1|shpat)[-_][A-Za-z0-9_-]{16,}|\bAIza[0-9A-Za-z_-]{30,}|\bASIA[0-9A-Z]{16}\b)" },
];

/// Words a secret's name holds, as NAMED reads one.
const NAMES: &[&str] = &["key", "token", "secret", "pass", "pwd", "credential", "jwt", "cookie", "auth", "dsn"];

fn any(_: &Found) -> bool {
    true
}

/// A word of prose is not opaque: a token has a digit, both cases, or no end.
fn opaque(f: &Found) -> bool {
    let v = f.value;
    v.bytes().any(|b| b.is_ascii_digit()) || v.len() >= 20 || (v.bytes().any(|b| b.is_ascii_lowercase()) && v.bytes().skip(1).any(|b| b.is_ascii_uppercase()))
}

fn digits(f: &Found) -> bool {
    f.value.bytes().filter(u8::is_ascii_digit).count() >= 3
}

/// name:password@host, but not a label before an address, nor an image pinned by its digest.
fn login_at_host(f: &Found) -> bool {
    const LABELS: [&str; 24] = ["mailto", "to", "from", "cc", "bcc", "email", "mail", "contact", "author", "by", "seat", "host", "ssh", "scp", "git", "npm",
        "docker", "image", "at", "id", "owner", "login", "sender", "account"];
    !LABELS.contains(&f.name.to_ascii_lowercase().as_str()) && !["@sha256:", "@sha512:"].iter().any(|d| f.right.starts_with(d))
}

/// -u name:password, but not -u 1000:1000, nor -u https://host.
fn login_flag(f: &Found) -> bool {
    let name = f.left.trim_end_matches(':').rsplit(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '=')).next().unwrap_or("");
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    !f.value.starts_with("//") && !(number(name.trim_start_matches("-u")) && number(f.value))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A password: a number is one too.
    Password,
    /// A token or a key: a number beside such a name is a count.
    Token,
}

/// What a name says of its value, by its complete words: MONKEY is no key and bypass no pass. The bool says that the name is
/// one word that ordinary text also uses.
fn kind(name: &str) -> Option<(Kind, bool)> {
    const FIRST: [&str; 12] = ["no", "without", "skip", "use", "allow", "has", "is", "need", "needs", "show", "max", "min"];
    const LAST: [&str; 46] = ["count", "counts", "limit", "limits", "used", "left", "total", "file", "files", "path", "paths", "dir", "name", "names", "id",
        "ids", "url", "uri", "size", "len", "length", "type", "kind", "ttl", "age", "budget", "usage", "per", "status", "at", "days", "expiry", "stdin", "fd",
        "env", "prompt", "hint", "policy", "rule", "rules", "reason", "mask", "label", "index", "pattern", "patterns"];
    const HANDLES: [&str; 24] = ["pane", "sort", "cache", "partition", "routing", "lookup", "idempotency", "primary", "foreign", "public", "pub", "index",
        "registry", "hot", "press", "group", "map", "dict", "json", "field", "row", "unique", "setting", "settings"];
    const PASSWORDS: [&str; 7] = ["password", "passwd", "passphrase", "passwords", "passcode", "storepass", "keypass"];
    const TOKENS: [&str; 14] = ["token", "secret", "apikey", "privatekey", "accesskey", "credential", "credentials", "jwt", "tokens", "secrets", "cookie",
        "cookies", "apikeys", "sessionkey"];
    let mut spaced = String::with_capacity(name.len() + 4);
    let mut lower = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() && lower { spaced.push('_'); }
        lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        spaced.push(c.to_ascii_lowercase());
    }
    let mut words: Vec<&str> = spaced.split(['_', '-']).filter(|w| !w.is_empty()).collect();
    if FIRST.contains(words.first()?) || LAST.contains(words.last()?) { return None; }
    if words.iter().any(|w| PASSWORDS.iter().any(|p| w.ends_with(p))) { return Some((Kind::Password, false)); }
    if words.iter().any(|w| TOKENS.iter().any(|t| w.ends_with(t))) { return Some((Kind::Token, words.len() == 1)); }
    // What only tells one secret from the next: API_KEY_PROD, DB_PASS_2.
    while words.len() > 1 && words.last().is_some_and(|w| matches!(*w, "prod" | "dev" | "test" | "staging" | "b64" | "base64" | "hex" | "old" | "new") || w.bytes().all(|b| b.is_ascii_digit())) {
        words.pop();
    }
    let before = words.len().checked_sub(2).map(|i| words[i]);
    match *words.last()? {
        "pass" => Some((Kind::Password, before.is_none())),
        "pwd" => before.map(|_| (Kind::Password, false)),
        "key" if before.is_some_and(|b| HANDLES.contains(&b)) => None,
        "key" | "auth" | "dsn" => Some((Kind::Token, before.is_none())),
        _ => None,
    }
}

fn flagged(f: &Found) -> bool {
    // The next word is another flag, or a file the flag names.
    let word = f.sep != "=" && !f.quoted;
    if word && (f.value.starts_with('-') || ["/", "~/", "./", "../"].iter().any(|p| f.value.starts_with(p))) { return false; }
    // openssl's -pass says where the password is; where it is the password itself (pass:), its own row has masked it.
    let source = f.name == "pass" && !f.left.contains("--") && (f.value == "stdin" || ["env:", "file:", "fd:", "pass:"].iter().any(|p| f.value.starts_with(p)));
    !source && kind(f.name).is_some_and(|(kind, _)| !ordinary(f, kind))
}

/// `config set KEY value`: the key's last part names it (registry/:_authToken), as a flag's name does.
fn configured(f: &Found) -> bool {
    let own = f.name.rsplit(['.', '/', ':']).next().unwrap_or(f.name);
    flagged(&Found { left: f.left, name: own, sep: f.sep, value: f.value, quoted: f.quoted, right: f.right })
}

/// A session named by its uuid is an id fleet shows everywhere, and opens nothing.
fn uuid(v: &str) -> bool {
    v.len() == 36 && v.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// PHPSESSID, SESSION_COOKIE: a browser's session, whose value is its key whatever it looks like.
fn session_cookie(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name == "PHPSESSID" || name == "JSESSIONID" || name.ends_with("SESSION_COOKIE")
}

fn session_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["SESSION", "SESSIONID", "SESSION_ID"].iter().any(|s| name.strip_suffix(s).is_some_and(|before| before.is_empty() || before.ends_with('_')))
}

/// A variable's name, as an environment writes one: no small letter in it.
fn shouted(name: &str) -> bool {
    !name.bytes().any(|b| b.is_ascii_lowercase())
}

/// Not an id fleet shows, a count, a word like none, or a variable.
fn unnamed(f: &Found) -> bool {
    !uuid(f.value) && !ordinary(f, Kind::Token)
}

/// A session's key wherever it stands: a cookie's, a variable's opaque value, or a long random one. A log names a session by a
/// short id or by words.
fn session(f: &Found) -> bool {
    const LONG: usize = 16;
    let v = f.value;
    let mixed = v.bytes().any(|b| b.is_ascii_lowercase()) && v.bytes().any(|b| b.is_ascii_uppercase());
    let random = v.bytes().any(|b| b.is_ascii_digit()) || mixed || !v.contains(['-', '_', '.', '/', ' ']);
    unnamed(f) && (session_cookie(f.name) || (session_name(f.name) && ((shouted(f.name) && opaque(f)) || (v.len() >= LONG && random))))
}

/// A session's value in a listing, where one with a space in it is no id either. A line that opens with a small session= is
/// a log's own, and more fields follow it.
fn listed_session(f: &Found) -> bool {
    let spaced = shouted(f.name) && session_name(f.name) && unnamed(f) && f.value.contains(char::is_whitespace);
    spaced || ((session_cookie(f.name) || shouted(f.name)) && session(f))
}

/// USE_TOKEN=x: a name that begins with a switch word is a switch, unless what it is set to is opaque.
fn switched(f: &Found) -> Option<(Kind, bool)> {
    let (first, rest) = f.name.split_once(['_', '-'])?;
    let switch = ["use", "show", "has", "is", "need", "needs", "allow"].contains(&first.to_ascii_lowercase().as_str());
    if switch && f.sep == "=" && opaque(f) { kind(rest) } else { None }
}

/// In a command, a text or code, what opens with a colon or a quoted space is not the name's value: "token=" + word + " x".
fn named(f: &Found) -> bool {
    !f.value.starts_with(':') && !(f.quoted && f.value.starts_with(char::is_whitespace)) && named_value(f)
}

/// The same where the value is known to be the name's, as in a listing.
fn named_value(f: &Found) -> bool {
    let Some((kind, bare)) = kind(f.name).or_else(|| switched(f)) else { return false };
    if ordinary(f, kind) { return false; }
    let (word, colon) = (f.name.to_ascii_lowercase(), f.sep.contains(':'));
    let said = !f.quoted && (colon || f.sep.contains(' '));
    if !bare { return !(said && kind == Kind::Token && f.value.contains('(')); }
    match word.as_str() {
        "pass" => !said && f.value.bytes().any(|b| !b.is_ascii_digit()),
        "key" | "auth" | "dsn" => opaque(f) && !(said && word != "dsn"),
        // token: a word of prose, or a type; TOKEN: is a listing of the environment.
        _ => !said || f.name.bytes().all(|b| !b.is_ascii_lowercase()) || opaque(f),
    }
}

/// A value that is no secret whatever its name: a variable, a type, a switch, a placeholder, an empty list; a count (a number
/// of ten digits or more is none) or a dotted name for a token.
fn ordinary(f: &Found, kind: Kind) -> bool {
    const PLAIN: [&str; 19] = ["true", "false", "null", "none", "nil", "undefined", "string", "str", "bytes", "bool", "int", "option", "required", "optional", "yes", "no",
        "on", "off", "missing"];
    let v = f.value.trim();
    let variable = v.starts_with("$(") || v.strip_prefix('$').is_some_and(|r| {
        let r = r.trim_start_matches('{').trim_end_matches('}');
        !r.is_empty() && r.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    });
    let placeholder = v.bytes().all(|b| matches!(b, b'*' | b'.' | b'x' | b'X' | b'-' | b'[' | b']' | b'{' | b'}' | b'(' | b')')) || (v.starts_with('<') && v.ends_with('>'));
    if v.is_empty() || variable || placeholder || PLAIN.contains(&v.to_ascii_lowercase().as_str()) { return true; }
    let number = v.bytes().filter(u8::is_ascii_digit).count() < 10 && v.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b',' | b'%' | b' ' | b'[' | b']'));
    let dotted = v.contains(['.', '/']) && v.starts_with(|c: char| c.is_ascii_lowercase())
        && v.bytes().all(|b| b.is_ascii_lowercase() || matches!(b, b'_' | b'.' | b'/'));
    kind == Kind::Token && (number || dotted)
}

/// What closes the text around a bare value, and is no part of it.
const CLOSERS: [char; 4] = [',', ')', '}', ']'];

struct Compiled {
    shapes: Vec<Regex>,
    value: Regex,
    known: Vec<Regex>,
}

fn compiled() -> &'static Compiled {
    static C: OnceLock<Compiled> = OnceLock::new();
    C.get_or_init(|| Compiled {
        shapes: SHAPES.iter().map(|s| Regex::new(&s.pattern.replace("<VALUE>", VALUE).replace("<WORDS>", WORDS).replace("<AT>", AT)).unwrap_or_else(|e| panic!("{}: {e}", s.what))).collect(),
        value: Regex::new(&format!("^(?:{VALUE})")).expect("a fixed pattern"),
        // The private key's own look is a row above: it is masked with the lines that follow its first.
        known: secret_patterns_default().into_iter().filter(|(label, _)| label != "private key").map(|(_, re)| re).collect(),
    })
}

/// Where the list that opens at `start` ends: after its own closing bracket, whatever its strings and inner lists hold, and
/// what is written on to it; a list cut short, or with a string that does not close, ends with its line.
fn list_end(text: &str, start: usize) -> usize {
    let rest = &text[start..];
    let line = rest.find('\n').unwrap_or(rest.len());
    let (b, mut i, mut depth, mut string) = (rest.as_bytes(), 0, 0usize, "");
    while i < line {
        // A quote inside a JSON text is written \", and closes as it opened.
        let quote = if rest[i..].starts_with("\\\"") { "\\\"" } else if b[i] == b'"' { "\"" } else if b[i] == b'\'' { "'" } else { "" };
        if !string.is_empty() {
            if quote == string { (i, string) = (i + quote.len(), ""); } else { i += if b[i] == b'\\' && string != "'" { 2 } else { 1 }; }
        } else if !quote.is_empty() {
            (i, string) = (i + quote.len(), quote);
        } else {
            i += 1;
            match b[i - 1] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                let on = b[i..line].iter().take_while(|c| c.is_ascii_alphanumeric() || b"_$%+/=-".contains(c)).count();
                return start + i + on;
            }
        }
        while i < line && !rest.is_char_boundary(i) { i += 1; }
    }
    start + line
}

/// The quote a value opens with, what it holds, and whether the quote closes.
fn unquoted(value: &str) -> (&str, &str, bool) {
    let mark = if value.starts_with("\\\"") { "\\\"" } else if value.starts_with('"') { "\"" } else if value.starts_with('\'') { "'" } else { return ("", value, true) };
    let inner = &value[mark.len()..];
    match inner.rfind(mark) {
        Some(end) => (mark, &inner[..end], true),
        None => (mark, inner, false),
    }
}

fn apply(shape: &Shape, re: &Regex, text: &str) -> String {
    let (mut out, mut copied, mut from) = (String::with_capacity(text.len()), 0, 0);
    while let Some(got) = re.captures_at(text, from) {
        let whole = got.get(0).expect("group 0");
        let group = ["v", "d", "q"].iter().find_map(|g| got.name(g)).map(|m| (m.start(), m.end()));
        let Some((start, end)) = group.or_else(|| compiled().value.find(&text[whole.end()..]).map(|m| (whole.end(), whole.end() + m.end()))) else {
            from = whole.end();
            continue;
        };
        let end = if text[start..].starts_with('[') { list_end(text, start) } else { end };
        let raw = &text[start..end];
        let (mark, inner, closed) = unquoted(raw);
        let of = |g: &str| got.name(g).map_or("", |m| m.as_str());
        // Masked already, in the text or at every place of a list.
        let list = mark.is_empty() && inner.starts_with('[');
        let done = inner.starts_with(MASKED) || (list && inner.contains(MASKED) && !inner.replace(MASKED, "").contains(char::is_alphanumeric));
        let inner = if mark.is_empty() && !list { inner.trim_end_matches(CLOSERS) } else { inner };
        let found = Found { left: &text[whole.start()..start], name: of("n"), sep: of("s"), value: inner, quoted: !mark.is_empty(), right: &text[end..] };
        if inner.is_empty() || done || !(shape.secret)(&found) {
            from = if start > from { start } else { end };
            continue;
        }
        out.push_str(&text[copied..start]);
        out.push_str(mark);
        out.push_str(MASKED);
        if mark.is_empty() {
            // What closes the text around a bare value stays.
            out.push_str(&raw[inner.len()..]);
        } else if closed {
            out.push_str(mark);
        }
        (copied, from) = (end, end);
    }
    if copied == 0 { return text.to_owned(); }
    out.push_str(&text[copied..]);
    out
}

/// One line of a listed environment: the name, and where its value starts. A shell that prints its variables writes a word and
/// any flags before each.
fn entry(line: &str) -> Option<(&str, usize)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let got = RE.get_or_init(|| Regex::new(r"^(?:(?:declare|typeset|export|readonly|local)(?:[ \t]+-[A-Za-z-]+)*[ \t]+)?(?P<n>[A-Za-z_][A-Za-z0-9_]*)=").expect("a fixed pattern")).captures(line)?;
    Some((got.name("n")?.as_str(), got.get(0)?.end()))
}

/// An environment as env, printenv, export -p and declare -x list it: two entries or more on lines that follow each other.
/// Each value runs to the end of its line there, whatever it holds, where a command's value ends at a space or a `;`. In an
/// `output` one entry alone is a listing too: `env | grep TOKEN`.
fn mask_listing(text: &str, output: bool) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let at: Vec<Option<(&str, usize)>> = lines.iter().map(|l| entry(l)).collect();
    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let beside = (i > 0 && at[i - 1].is_some()) || at.get(i + 1).is_some_and(Option::is_some);
        out.push(match at[i] {
            Some((name, start)) if beside || (output && printed_alone(name)) => mask_entry(line, name, start, line.len()),
            _ => mask_escaped_listing(line, output),
        });
    }
    out.join("\n")
}

/// token=x state=idle: with a small name of one word that ordinary text also uses, a line is a log's, and more fields follow.
fn printed_alone(name: &str) -> bool {
    shouted(name) || !kind(name).is_some_and(|(_, bare)| bare)
}

/// The same listing inside a JSON string that is read as text: its lines end with \n written out, and the string with a
/// quote that no backslash escapes.
fn mask_escaped_listing(text: &str, output: bool) -> String {
    if !output && !text.contains("\\n") { return text.to_owned(); }
    // Each piece: where its line starts (after the quote that opens its string, if one does) and where its text ends.
    let (b, mut i, mut start) = (text.as_bytes(), 0, 0);
    let (mut pieces, mut quote) = (Vec::<(usize, usize)>::new(), None);
    while i < b.len() {
        match b[i] {
            b'\\' if b.get(i + 1) == Some(&b'n') => {
                pieces.push((start, quote.unwrap_or(i)));
                (i, quote) = (i + 2, None);
                start = i;
            }
            b'\\' => i += 2,
            b'"' => {
                // An entry ends at its string's quote; any other text before it is only what leads to the next string.
                if quote.is_none() && entry(&text[start..i]).is_some() { quote = Some(i); } else if quote.is_none() { start = i + 1; }
                i += 1;
            }
            _ => i += 1,
        }
    }
    pieces.push((start, quote.unwrap_or(b.len())));
    let at: Vec<Option<(&str, usize)>> = pieces.iter().map(|(s, e)| entry(&text[*s..*e])).collect();
    let (mut out, mut copied) = (String::with_capacity(text.len()), 0);
    for (i, (s, e)) in pieces.iter().enumerate() {
        let beside = (i > 0 && at[i - 1].is_some()) || at.get(i + 1).is_some_and(Option::is_some);
        let Some((name, from)) = at[i].filter(|(name, _)| beside || (output && printed_alone(name))) else { continue };
        out.push_str(&text[copied..*s]);
        out.push_str(&mask_entry(&text[*s..*e], name, from, e - s));
        copied = *e;
    }
    out.push_str(&text[copied..]);
    out
}

fn mask_entry(line: &str, name: &str, start: usize, end: usize) -> String {
    let (mark, inner, closed) = unquoted(&line[start..end]);
    let found = Found { left: &line[..start], name, sep: "=", value: inner, quoted: !mark.is_empty(), right: "" };
    if inner == MASKED || !(named_value(&found) || listed_session(&found)) { return line.to_owned(); }
    format!("{}{mark}{MASKED}{}", &line[..start], if closed { mark } else { "" })
}

fn mask_line(text: &str, output: bool) -> String {
    let low = text.to_ascii_lowercase();
    let c = compiled();
    let mut shown = if low.contains("sess") || NAMES.iter().any(|n| low.contains(n)) { mask_listing(text, output) } else { text.to_owned() };
    for (shape, re) in SHAPES.iter().zip(&c.shapes) {
        if shape.needs.iter().any(|n| low.contains(n)) { shown = apply(shape, re, &shown); }
    }
    c.known.iter().fold(shown, |text, re| if re.is_match(&text) { re.replace_all(&text, MASKED).into_owned() } else { text })
}

/// A text with its secrets masked: a command, or words that may hold one. One that is a JSON document, as a call's input is
/// kept, is read as one.
pub fn mask_text(text: &str) -> String {
    mask_read(text, false)
}

/// A prompt a person typed, with its secrets masked. One that is nothing but a code (what a sign-in page showed, pasted into
/// the pane that asked for it) has no name beside it to be known by: it is masked whole.
///
/// A seat's carry says the same words again at every prompt: the digest of a text that has nothing to mask is kept, and only
/// that, so a text with a secret is read by every shape each time and no secret stays in memory.
pub fn mask_prompt(text: &str) -> String {
    static CLEAN: Mutex<BTreeSet<[u8; 32]>> = Mutex::new(BTreeSet::new());
    let clean = || CLEAN.lock().unwrap_or_else(|e| e.into_inner());
    let digest = crate::crypto::sha256(&[text.as_bytes()]);
    if clean().contains(&digest) {
        return text.to_owned();
    }
    let shown = if lone_code(text.trim()) { MASKED.to_owned() } else { mask_text(text) };
    if shown == text {
        let mut clean = clean();
        if clean.len() >= CLEAN_MAX {
            clean.clear();
        }
        clean.insert(digest);
    }
    shown
}

/// How many digests [`mask_prompt`] keeps: every owner word of some fifty seats, in half a megabyte.
const CLEAN_MAX: usize = 8192;

fn lone_code(t: &str) -> bool {
    if t.is_empty() || t.len() > 4096 || t.contains(char::is_whitespace) {
        return false;
    }
    let all = |f: fn(&u8) -> bool| t.bytes().all(|b| f(&b));
    let digits = t.bytes().filter(u8::is_ascii_digit).count();
    let one_time = (6..=8).contains(&t.len()) && digits == t.len();
    let device = t.split_once('-').is_some_and(|(a, b)| [a, b].iter().all(|p| p.len() == 4 && p.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())));
    // A path, an address, a command's name or a commit is no code.
    let opaque = t.len() >= 20 && digits >= 3 && t.bytes().any(|b| b.is_ascii_alphabetic()) && all(|b| b.is_ascii_alphanumeric() || b"-_./#+=~".contains(b))
        && !t.starts_with(['/', '~', '.']) && !all(|b| b.is_ascii_hexdigit() || *b == b'-') && t.matches('/').count() <= 1 && !t.contains("..");
    one_time || device || opaque
}

/// What a tool printed, with its secrets masked: a line that sets a secret's name is no command there, and nothing follows its
/// value on that line.
pub fn mask_output(text: &str) -> String {
    mask_read(text, true)
}

fn mask_read(text: &str, output: bool) -> String {
    let line = mask_line(text, output);
    if text.trim_start().starts_with(['{', '[']) {
        // Read from the text as it came: the line's masks may cut a list that a secret's name holds, and it reads as none then.
        if let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(text) {
            let mut shown = inner.clone();
            mask_under(&mut shown, "", output);
            // The line keeps the document's own spacing, where it says the same.
            if shown != inner && serde_json::from_str::<Value>(&line).ok().as_ref() != Some(&shown) { return mask_line(&shown.to_string(), output); }
        }
    }
    line
}

/// Every string of a value masked, at every depth, with what only its place says: a string under a field with a secret's
/// name, one that is a secret after the words before it in its list, and what a tool printed ([`mask_output`]).
pub fn mask_value(value: &mut Value) {
    mask_under(value, "", false);
}

/// The fields a record keeps a tool's output in: the notary's, and a tool's own answer.
const OUTPUTS: [&str; 4] = ["excerpt", "output", "stdout", "stderr"];

/// How many words before it say what a list's word is.
const BEFORE: usize = 32;

fn mask_under(value: &mut Value, name: &str, output: bool) {
    match value {
        Value::String(text) => {
            let found = Found { left: "", name, sep: ":", value: text.as_str(), quoted: true, right: "" };
            let header = name.to_ascii_lowercase().ends_with("authorization");
            *text = if !name.is_empty() && !text.is_empty() && (header || named(&found)) { MASKED.into() } else { mask_read(text, output) };
        }
        // A password may be digits alone, and so may a long key.
        Value::Number(number) => {
            let text = number.to_string();
            if named(&Found { left: "", name, sep: ":", value: &text, quoted: false, right: "" }) { *value = Value::String(MASKED.into()); }
        }
        Value::Array(items) => {
            let words: Vec<Option<String>> = items.iter().map(|i| i.as_str().map(str::to_owned)).collect();
            for (i, item) in items.iter_mut().enumerate() {
                mask_under(item, name, output);
                let run: Option<Vec<&str>> = words[i.saturating_sub(BEFORE)..=i].iter().map(Option::as_deref).collect();
                let (Some(run), Value::String(shown)) = (run, &mut *item) else { continue };
                if run.len() < 2 || shown.as_str() == MASKED { continue; }
                let before = run[..run.len() - 1].join(" ");
                if mask_line(&format!("{before} {}", run[run.len() - 1]), false) != format!("{} {}", mask_line(&before, false), mask_line(run[run.len() - 1], false)) {
                    *shown = MASKED.into();
                }
            }
        }
        Value::Object(fields) => {
            let result = fields.get("type").and_then(Value::as_str) == Some("tool_result");
            for (own, field) in fields.iter_mut() {
                let says = kind(own).is_some() || own.to_ascii_lowercase().ends_with("authorization");
                let printed = output || OUTPUTS.contains(&own.as_str()) || (result && own == "content");
                mask_under(field, if says { own } else { name }, printed);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// One row a shape or a form of it: a text with a made-up secret, how it shows, and an ordinary text that looks like it.
    const CASES: &[(&str, &str, &str, &str)] = &[
        ("private key", concat!("echo '-----BEGIN PRIVATE", " KEY-----\nhush\nhush"), concat!("echo '-----BEGIN PRIVATE", " KEY-----[masked]"), "the private key is in the vault"),
        ("authorization header", "curl -H 'Authorization: Bearer hushhush' x", "curl -H 'Authorization: Bearer [masked]' x", "the authorization failed twice"),
        ("authorization header", "curl -H \"Authorization: token hush\" x", "curl -H \"Authorization: token [masked]\" x", "ask for authorization first"),
        ("authorization header", "Proxy-Authorization: Basic aHVzaA==", "Proxy-Authorization: Basic [masked]", "authorization by the owner"),
        ("bearer or basic value", "sent Bearer hush0123 to it", "sent Bearer [masked] to it", "basic authentication and bearer certificates"),
        ("cookie header", "curl -H 'Cookie: sid=hush; a=b' x", "curl -H 'Cookie: [masked]' x", "the cookie: a small file"),
        ("curl cookie", "curl -s -b sid=hush https://example.invalid/", "curl -s -b [masked] https://example.invalid/", "curl -b jar.txt https://example.invalid/"),
        ("url password", "git clone https://me:hush@example.invalid/x", "git clone https://me:[masked]@example.invalid/x", "curl http://example.invalid:8080/a@b"),
        ("url password", "postgres://app:hu:sh@example.invalid:5432/x", "postgres://app:[masked]@example.invalid:5432/x", "ssh://git@example.invalid:22/x"),
        ("url token", "git clone https://hush0123@example.invalid/x", "git clone https://[masked]@example.invalid/x", "git clone https://me@example.invalid/x"),
        ("user and password at a host", "dump scott:hush@example.invalid", "dump scott:[masked]@example.invalid", "git clone git@example.invalid:org/repo"),
        ("user and password at a host", "dump root:hush@10.0.0.5", "dump root:[masked]@10.0.0.5", "write to mailto:sam@example.invalid or cc:ann@example.invalid"),
        ("user and password at a host", "dump app:hush@db", "dump app:[masked]@db", "docker pull nginx:1.27@sha256:0abc"),
        ("login flag", "curl -u me:hush https://example.invalid/", "curl -u me:[masked] https://example.invalid/", "sort -u names.txt"),
        ("login flag", "curl -u \"me:hush hush\" x", "curl -u \"me:[masked]\" x", "docker run -u 1000:1000 image"),
        ("login flag", "curl -u 'me:hush hush' x", "curl -u 'me:[masked]' x", "git push -u origin main"),
        ("login flag", "curl -ume:hush x", "curl -ume:[masked] x", "curl --user-agent tool:1 x"),
        ("login flag", "curl --proxy-user me:hush x", "curl --proxy-user me:[masked] x", "journalctl --user -u fleet.service"),
        ("mysql password", "mysql -u root -phush db", "mysql -u root -p[masked] db", "mysql -h db -P3306 -u root -p db"),
        ("mysql password", "mysqldump -p'hush hush' db", "mysqldump -p'[masked]' db", "mkdir -p/srv/mysql"),
        ("mysql password", "/usr/bin/mysql -e 'select 1; select 2' '-phush hush'", "/usr/bin/mysql -e 'select 1; select 2' '-p[masked]'", "mysql --print-defaults --protocol tcp"),
        ("redis password", "redis-cli -h example.invalid -a hush get x", "redis-cli -h example.invalid -a [masked] get x", "redis-cli -h example.invalid get a; ls -a dir"),
        ("redis password", "redis-cli --pass hush get x", "redis-cli --pass [masked] get x", "redis-cli keys x | grep -a y"),
        ("sshpass password", "sshpass -p hush ssh example.invalid", "sshpass -p [masked] ssh example.invalid", "sshpass -f file ssh -p 22 example.invalid"),
        ("sshpass password", "sshpass -v -p'hush hush' ssh example.invalid", "sshpass -v -p'[masked]' ssh example.invalid", "sshpass -e ssh -p 22 example.invalid"),
        ("flag with a secret's name", "tool --password hush -v", "tool --password [masked] -v", "tool --password-stdin --password -v"),
        ("flag with a secret's name", "tool --password=hush -v", "tool --password=[masked] -v", "tool --no-password name"),
        ("flag with a secret's name", "tool --password \"hush hush\" -v", "tool --password \"[masked]\" -v", "tool --password-file ./pw.txt"),
        ("flag with a secret's name", "tool --api-key hush -v", "tool --api-key [masked] -v", "tool --sort-key name --keyword word"),
        ("flag with a secret's name", "tool --token hush", "tool --token [masked]", "tool --max-tokens 4096 --token $TOKEN --key ./id.pem"),
        ("name of a secret", "PGPASSWORD=hush psql x", "PGPASSWORD=[masked] psql x", "PWD=/srv OLDPWD=/tmp MONKEY=ape bypass=yes"),
        ("name of a secret", "export DB_PASS=12345; run", "export DB_PASS=[masked]; run", "PASS: 12 tests, pass=12 fail=0"),
        ("name of a secret", "MYSQL_PWD='hush hush' mysql", "MYSQL_PWD='[masked]' mysql", "grep 'password=' notes.txt"),
        ("name of a secret", "OPENAI_API_KEY=\"hush hush\" run", "OPENAI_API_KEY=\"[masked]\" run", "API_KEY=$OPENAI_KEY TOKEN=\"${TOKEN}\" SECRET=$(cat x)"),
        ("name of a secret", "AWS_SECRET_ACCESS_KEY=hu/sh+x run", "AWS_SECRET_ACCESS_KEY=[masked] run", "sort_key=name cache_key=page primary_key=row"),
        ("name of a secret", "API_KEY_PROD=hush run", "API_KEY_PROD=[masked] run", "API_KEY_FILE=keys.txt token_count=5 max_tokens=4096"),
        ("name of a secret", "{\"clientSecret\": \"hush\"}", "{\"clientSecret\": \"[masked]\"}", "{\"key\": \"tasks.wip_limit\", \"tokenizer\": \"bpe\"}"),
        ("name of a secret", "say {\\\"token\\\": \\\"hu sh\\\"} x", "say {\\\"token\\\": \\\"[masked]\\\"} x", "the token: a word that opens the door"),
        ("name of a secret", "Password: hush", "Password: [masked]", "password: string, token: Option, secret: required"),
        ("name of a secret", "password=\"hush cut here", "password=\"[masked]", "let token = next.token; Token::new(key)"),
        ("name of a secret", "x-api-key: hush", "x-api-key: [masked]", "cat src/tokens.rs && make test"),
        ("name of a secret", "https://example.invalid/?token=hush&a=b", "https://example.invalid/?token=[masked]&a=b", "sorted(rows, key=len)"),
        ("name of a secret", "PGPASSWORD=hush\\ hush psql x", "PGPASSWORD=[masked] psql x", "tokens = [] and {\"tokens\": {}}"),
        ("name of a secret", "API_KEY=1234567890123456 run", "API_KEY=[masked] run", "tokens=123456789 run"),
        ("name of a secret", "{\"passwords\": [\"hush\", \"hu", "{\"passwords\": [masked]", "passwords: none"),
        ("name of a secret", "say {\"passwords\": [\"hu]sh\", \"hush\"]} x", "say {\"passwords\": [masked]} x", "say tokens: [] x"),
        ("name of a secret", "say {\\\"passwords\\\": [\\\"hu]sh\\\", \\\"hush\\\"]} x", "say {\\\"passwords\\\": [masked]} x", "say secrets=() x"),
        ("name of a secret", concat!("say {\"tokens\": [\"eyJ", "hushhush.hushhush.hushhush\", \"hush\"]} x"), "say {\"tokens\": [masked]} x", "say tokens=[1, 2] x"),
        ("name of a secret", "DB_PASSWORD=[hu]hush run", "DB_PASSWORD=[masked] run", "say password: [] x"),
        ("registry login password", "docker login -u me -p hush example.invalid", "docker login -u me -p [masked] example.invalid", "docker run -p 80:80 login"),
        ("registry login password", "helm registry login -p 'hush hush' x", "helm registry login -p '[masked]' x", "docker login example.invalid; mkdir -p dir"),
        ("openssl password", "openssl rsa -passin pass:hush -in k", "openssl rsa -passin pass:[masked] -in k", "tests pass: 12 of 12"),
        ("ldap password", "ldapsearch -D cn=a -w hush -b dc=x", "ldapsearch -D cn=a -w [masked] -b dc=x", "ldapsearch -x -b dc=x; diff -w a b"),
        ("openssl password", "openssl rsa -passin pass:hush -passout 'pass:hush hush'", "openssl rsa -passin pass:[masked] -passout 'pass:[masked]'", "openssl rsa -passin file:pw.txt -passout env:PW_NAME"),
        ("openssl password", "openssl enc -aes256 -pass pass:hush -in x", "openssl enc -aes256 -pass pass:[masked] -in x", "openssl enc -pass env:PW_NAME; openssl enc -pass file:pw.txt; openssl enc -pass stdin"),
        ("ldap password", "ldapsearch -x '(&(a=b)(c=d))' -w 'hush hush'", "ldapsearch -x '(&(a=b)(c=d))' -w '[masked]'", "ldapsearch -x -D cn=a -W -y pw.txt '(uid=x)'"),
        ("ssh key passphrase", "ssh-keygen -t ed25519 -N hush -f k", "ssh-keygen -t ed25519 -N [masked] -f k", "ssh-keygen -lf k.pub; head -N"),
        ("flag with a secret's name", "keytool -storepass hush -list", "keytool -storepass [masked] -list", "keytool -list -v"),
        ("name of a secret", "say {\"tokens\": [[\"hush\", [\"hu]sh\"]], \"hush\"]} x", "say {\"tokens\": [masked]} x", "say tokens=[[1, 2], [3]] x"),
        ("name of a secret", "say {\\\"passwords\\\": [[\\\"hush\\\"], [\\\"hush\\\"]]} x", "say {\\\"passwords\\\": [masked]} x", "say tokens: [[], []] x"),
        ("name of a secret", "USE_TOKEN=hush1 run", "USE_TOKEN=[masked] run", "USE_TOKEN=true SHOW_SECRET=no use_token=always run"),
        ("name of a secret", "SHOW_SECRET=hush1 run", "SHOW_SECRET=[masked] run", "max_tokens=128k needs_key=name run"),
        ("vault token", "vault login -no-print hvs.hush1", "vault login -no-print [masked]", "the vault login page; vault login -method=oidc role=dev1"),
        ("htpasswd password", "htpasswd -bc users me hush", "htpasswd -bc users me [masked]", "htpasswd -c users me"),
        ("htpasswd password", "htpasswd -nbB me 'hush hush' > users", "htpasswd -nbB me '[masked]' > users", "htpasswd -B -C 10 users me"),
        ("password piped in", "echo hush | sudo -S ls", "echo [masked] | sudo -S ls", "echo $PW | sudo -S ls; echo done | sudo tee x"),
        ("password piped in", "printf '%s\\n' 'hush hush' | sudo -k -S ls", "printf '%s\\n' '[masked]' | sudo -k -S ls", "echo a word | sudo -u me cat"),
        ("password piped in", "echo hush hush | docker login -u me --password-stdin x", "echo [masked] | docker login -u me --password-stdin x", "cat pw.txt | docker login -u me --password-stdin x"),
        ("password in a here-string", "sudo -S ls <<< hush", "sudo -S ls <<< [masked]", "sudo ls <<< word"),
        ("netrc password", "machine example.invalid login me password hush", "machine example.invalid login me password [masked]", "the machine asks for a password twice"),
        ("netrc password", "machine example.invalid\n  login me\n  password hush\n", "machine example.invalid\n  login me\n  password [masked]\n", "machine example.invalid login me"),
        ("session value", "SESSION=hush1 run", "SESSION=[masked] run", "SESSION=main run; session=0a1b2c3d-0a1b-0a1b-0a1b-0a1b2c3d4e5f"),
        ("session value", "GET /?a=b&PHPSESSID=hush1&c=d", "GET /?a=b&PHPSESSID=[masked]&c=d", "tmux new -s session1"),
        ("configured secret", "git config --global github.token hush", "git config --global github.token [masked]", "git config --global credential.helper store; git config user.signingkey ABC1"),
        ("configured secret", "npm config set //example.invalid/:_authToken hush", "npm config set //example.invalid/:_authToken [masked]", "npm config set registry https://example.invalid/"),
        ("configured secret", "aws configure set aws_secret_access_key hush --profile x", "aws configure set aws_secret_access_key [masked] --profile x", "aws configure set region x-1"),
        ("signed web token", concat!("sent eyJ", "hushhush.hushhush.hushhush on"), "sent [masked] on", "the file eyJ.txt"),
        ("sign-in code", concat!("use 4/0A", "hushhush_hushhush-hushhush now"), "use [masked] now", "4/0A and 4/0Ab are short"),
        ("provider's token", concat!("run hf", "_hush0123456789hush"), "run [masked]", "pip install sk-learn-contrib-extras"),
    ];

    #[test]
    fn every_shape_masks_its_secret_and_leaves_its_quiet_text() {
        let mut wrong = Vec::new();
        for (what, secret, shown, quiet) in CASES {
            if mask_text(secret) != *shown { wrong.push(format!("{what}: {secret:?} shows as {:?}", mask_text(secret))); }
            if mask_text(quiet) != *quiet { wrong.push(format!("{what}: the ordinary {quiet:?} shows as {:?}", mask_text(quiet))); }
            if mask_text(shown) != *shown { wrong.push(format!("{what}: masked twice, {shown:?} shows as {:?}", mask_text(shown))); }
            match SHAPES.iter().zip(&compiled().shapes).find(|(s, _)| s.what == *what) {
                Some((shape, re)) => if apply(shape, re, secret) == *secret { wrong.push(format!("{what}: its own row does not find {secret:?}")); },
                None => wrong.push(format!("{what}: no such row")),
            }
        }
        for shape in SHAPES {
            if !CASES.iter().any(|(what, ..)| *what == shape.what) { wrong.push(format!("{}: a row with no case", shape.what)); }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_prompt_that_is_only_a_code_is_masked_whole_and_words_are_not() {
        for code in ["483920", " WDJB-MJHT\n", concat!("4/0A", "hushhush_hushhush-hushhush"), concat!("hush0123456789Hush", "hush#hush42hush")] {
            assert_eq!([mask_prompt(code), mask_prompt(code)], [MASKED, MASKED], "{code}");
        }
        for words in ["yes", "0.1.2", "go 483920 now", "/away", "874c69833283f0b0670a69bcb11a24890ef4a228", "7f9c046e-6433-4eeb-829e-27cc98597f76",
            "https://example.invalid/a/b?c=123456", "rust/crates/fleetd-infra/src/mask123.rs"] {
            assert_eq!([mask_prompt(words), mask_prompt(words)], [words, words]);
        }
    }

    /// What env, printenv, export -p and declare -x print, at a login shell's length: as it is, in the string of a transcript
    /// line, and in such a line cut short, which reads as no document.
    #[test]
    fn a_listed_environment_shows_no_secret_and_every_other_line() {
        let secrets = [("CLAUDE_CODE_MESSAGING_TOKEN", "hush-0a1b2c"), ("ORCA_AGENT_HOOK_TOKEN", "hush one two hush"),
            ("AMT_PASSWORD", "hush;hush&hush|hush<hush>"), ("DB_PASSWORD", "hush\"hush\"hush'hush"), ("API_TOKEN", "[hush]hush hush"),
            ("MY_SECRET", "hush\\hush$hush`hush"), ("LAST_PASSWORD", "hush hush")];
        type Print = fn(&str, &str) -> String;
        let forms: [(&str, Print); 4] = [
            ("env", |n, v| format!("{n}={v}")),
            ("zsh export -p", |n, v| format!("export {n}='{}'", v.replace('\'', "'\\''"))),
            ("sh export -p", |n, v| format!("export {n}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"))),
            ("declare -x", |n, v| format!("declare -x {n}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"))),
        ];
        // The last secret is the last line.
        let secret_at = |i: usize| secrets.get(i / 30).filter(|_| i % 30 == 4);
        let mut wrong = Vec::new();
        for (form, line) in forms {
            let plain = |i: usize| line(&format!("PLAIN_{i}"), &format!("word {i};/bin:/usr/bin"));
            let lines: Vec<String> = (0..185).map(|i| match secret_at(i) {
                Some((n, v)) => line(n, v),
                None => plain(i),
            }).collect();
            let listing = lines.join("\n");
            let record = json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "content": listing}]}}).to_string();
            for (held, text) in [("as it is", listing.clone()), ("transcript line", record.clone()), ("cut line", record[..record.len() - 4].to_owned())] {
                let shown = mask_text(&text);
                if let Some(at) = shown.find("hush") { wrong.push(format!("{form}, {held}: shows {:?}", &shown[at.saturating_sub(40)..(at + 20).min(shown.len())])); }
                let whole = match serde_json::from_str::<Value>(&shown) {
                    Ok(doc) => doc["message"]["content"][0]["content"].as_str().unwrap_or("").to_owned(),
                    Err(_) if held == "cut line" => serde_json::from_str::<Value>(&format!("{shown}{}", &record[record.len() - 4..])).ok().and_then(|d| d["message"]["content"][0]["content"].as_str().map(str::to_owned)).unwrap_or(shown.clone()),
                    Err(_) => shown.clone(),
                };
                let kept = (0..185).filter(|i| secret_at(*i).is_none()).filter(|i| !whole.lines().any(|l| l == plain(*i))).count();
                if kept > 0 { wrong.push(format!("{form}, {held}: {kept} ordinary lines changed")); }
                if whole.lines().count() != 185 { wrong.push(format!("{form}, {held}: {} lines of 185", whole.lines().count())); }
                if whole.matches(MASKED).count() != secrets.len() { wrong.push(format!("{form}, {held}: {} masks of {}", whole.matches(MASKED).count(), secrets.len())); }
                if mask_text(&shown) != shown { wrong.push(format!("{form}, {held}: masked twice differs")); }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Each value of a listing whose secret still shows, in the three places a listing is read.
    fn listed(lines: &[&str]) -> Vec<String> {
        let listing = lines.join("\n");
        let record = json!({"type": "user", "content": listing}).to_string();
        [listing, record.clone(), record[..record.len() - 2].to_owned()].iter().map(|text| mask_text(text)).filter(|shown| shown.contains("hush")).collect()
    }

    /// A value that opens with a space or a colon is a value in a listing, where nothing else can stand after the name.
    #[test]
    fn a_listed_secret_may_open_with_a_space_or_a_colon() {
        for lines in [
            ["PLAIN=word", "API_TOKEN=:hush one two", "DB_PASSWORD= hush one two", "PLAIN_2=word"],
            ["export PLAIN=\"word\"", "export API_TOKEN=\" hush one two\"", "export DB_PASSWORD=\":hush one two\"", "export PLAIN_2=\"word\""],
            ["export PLAIN=word", "export API_TOKEN=' hush one two'", "export DB_PASSWORD=':hush one two'", "export PLAIN_2=word"],
            ["declare -x PLAIN=\"word\"", "declare -x API_TOKEN=\" hush one two\"", "declare -x DB_PASSWORD=\":hush one two\"", "declare -x PLAIN_2=\"word\""],
        ] {
            assert_eq!(listed(&lines), Vec::<String>::new());
            let shown = mask_text(&lines.join("\n"));
            assert_eq!((shown.lines().next(), shown.lines().last(), shown.matches(MASKED).count()), (Some(lines[0]), Some(lines[3]), 2), "{shown}");
        }
        // Outside a listing the same signs are code around a name, not its value.
        for quiet in ["print(\"token=\" + word + \" end\")", "the token=: sign"] { assert_eq!(mask_text(quiet), quiet); }
    }

    #[test]
    fn a_listing_is_read_whatever_flags_its_printer_writes() {
        for lead in ["declare -r -x ", "declare -x -- ", "declare -irx ", "typeset -g -x ", "typeset -gx ", "export -- ", "readonly ", "declare -- "] {
            let lines = [format!("{lead}PLAIN=\"word 1\""), format!("{lead}API_TOKEN=\"hush\\\"hush hush\""), format!("{lead}DB_PASSWORD=hush one two")];
            assert_eq!(listed(&lines.each_ref().map(String::as_str)), Vec::<String>::new(), "{lead}");
            assert_eq!(mask_text(&lines.join("\n")).lines().next(), Some(lines[0].as_str()));
        }
    }

    #[test]
    fn a_listed_session_value_is_masked_to_the_end_of_its_line() {
        for name in ["SESSION", "SESSION_ID", "APP_2_SESSION_ID", "SESSION_COOKIE", "PHPSESSID", "JSESSIONID"] {
            for value in ["hush one two", "hush1 one two", "\"hush;1 one two\""] {
                let line = format!("{name}={value}");
                assert_eq!(listed(&["PLAIN=word", &line, "PLAIN_2=word"]), Vec::<String>::new(), "{line}");
            }
        }
        // What a login shell's sessions are called, and two log lines that open with one.
        for quiet in [
            "SESSION=main\nXDG_SESSION_ID=3\nDESKTOP_SESSION=plasma\nXDG_SESSION_TYPE=tty\nAPP_CHILD_SESSION=1\nAPP_SESSION_ID=0a1b2c3d-0a1b-0a1b-0a1b-0a1b2c3d4e5f",
            "session=s100 state=idle turns=3\nsession=7f9c046e state=busy turns=14 since 09:20",
        ] { assert_eq!(mask_text(quiet), quiet); }
    }

    /// `env | grep TOKEN` prints one entry. What a tool printed says so by its place in a record, and there the value runs to the
    /// end of its line; in a command it ends at a space, and what it runs stays readable.
    #[test]
    fn a_lone_entry_ends_with_its_line_where_a_tool_printed_it() {
        for line in ["API_TOKEN=hush one two", "API_TOKEN=:hush one two", "API_TOKEN=\" hush one two\"", "export API_TOKEN=\"hush; one tw", "db_password=hush one two",
            "SESSION_ID=hush one two", "found 1\nAPI_TOKEN=hush one two\nthe end"] {
            for record in [
                json!({"type": "tool_result", "content": line}), json!({"type": "tool_result", "content": [{"type": "text", "text": line}]}),
                json!({"result_of": "c1", "excerpt": line}), json!({"stdout": line, "stderr": ""}),
            ] {
                let mut shown = record.clone();
                mask_value(&mut shown);
                for said in [shown.to_string(), mask_text(&record.to_string())] {
                    assert!(said.contains(MASKED) && !said.contains("hush") && !said.contains("one"), "{said}");
                    assert_eq!(said.contains("the end"), line.contains("the end"), "the other lines stay: {said}");
                }
            }
        }
        for (text, shown) in [
            ("token=hush1 state=idle turns=3", "token=[masked] state=idle turns=3"), ("auth=ok user=me 3 ms", "auth=ok user=me 3 ms"),
            ("SESSION=main", "SESSION=main"), ("TOKEN_COUNT=3 of 5", "TOKEN_COUNT=3 of 5"),
        ] {
            let mut value = json!({"stdout": text});
            mask_value(&mut value);
            assert_eq!(value["stdout"], shown, "a log's line with more fields after it");
        }
        let mut call = json!({"type": "tool_use", "input": {"command": "API_TOKEN=hush run it"}});
        mask_value(&mut call);
        assert_eq!(call["input"]["command"], "API_TOKEN=[masked] run it");
    }

    /// A log names a session by a short id all day long; a long random value is what opens one.
    #[test]
    fn a_log_line_keeps_its_short_session_id() {
        for quiet in ["turn ended session=7f9c046e in 3 s", "session=s100 started", "resume session_id=run1 now", "session=nightly-build-of-the-docs done", "/log?session=42&a=b"] {
            assert_eq!(mask_text(quiet), quiet);
        }
        for (secret, shown) in [
            ("GET /?session=hush0123hush4567 x", "GET /?session=[masked] x"), ("session_id=HushHushHushHush x", "session_id=[masked] x"),
            ("sessionid=hushhushhushhushhushhush x", "sessionid=[masked] x"), ("app_session_cookie=hush1 x", "app_session_cookie=[masked] x"),
            ("phpsessid=hush x", "phpsessid=[masked] x"),
        ] { assert_eq!(mask_text(secret), shown); }
    }

    #[test]
    fn a_value_is_masked_at_every_depth_and_by_its_place() {
        let mut value = json!({
            "argv": ["mysql", "-u", "root", "-phush", "db"], "login": ["curl", "-u", "me:hush", "https://example.invalid/"], "flag": ["tool", "--password", "hush four", "-v"],
            "env": [{"api_password": "hush", "PATH": "/bin"}], "secrets": {"db": "hush five"}, "headers": {"Authorization": "hush"},
            "input": json!({"command": "sshpass -p hush ssh h", "list": ["--token", "hush"]}).to_string(),
            "quiet": ["sort", "-u", "names.txt"], "key": "tasks.wip_limit", "n": 4,
        });
        mask_value(&mut value);
        let said = value.to_string();
        assert!(!said.contains("hush"), "{said}");
        assert_eq!(value["argv"], json!(["mysql", "-u", "root", MASKED, "db"]));
        assert_eq!(value["flag"], json!(["tool", "--password", MASKED, "-v"]));
        assert_eq!(value["login"][3], "https://example.invalid/");
        // A list under a secret's name, in a text that is a document: each is masked, and it still reads as one.
        assert_eq!(mask_text(r#"{"passwords":["hush","hush2"],"a":[1]}"#), r#"{"a":[1],"passwords":["[masked]","[masked]"]}"#);
        let mut numbers = json!({"password": 12345, "tokens": 512, "list": [{"api_key": 1234567890123456u64}]});
        mask_value(&mut numbers);
        assert_eq!(numbers, json!({"password": MASKED, "tokens": 512, "list": [{"api_key": MASKED}]}));
        assert_eq!((&value["env"][0]["PATH"], &value["quiet"], &value["key"], &value["n"]), (&json!("/bin"), &json!(["sort", "-u", "names.txt"]), &json!("tasks.wip_limit"), &json!(4)));
    }
}
