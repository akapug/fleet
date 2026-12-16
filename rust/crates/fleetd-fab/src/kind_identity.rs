//! gen3's job kind identity (fleet-rebuild a760f49072 fabd/kinduse.py `template`, `kind_of`, `family_of`), ported
//! byte for byte: the key fab's scratch book learns a job's end use under, so a kind gen3 measured is the kind a gen5
//! submit of the same command names. A job's kind is 12 hex of sha256 over Python's `json.dumps([repo_id, verb, template])`:
//! its repo, its gen3 verb (TEST, BUILD or LAND; `gen3_verb`) and its argv as a template, where every hex word of 7 to
//! 64 characters, every absolute or home path and every list of items (dotted names, relative file paths, a newline
//! selection, a JSON list or map of them) is masked, so the same command on another commit, lane or test selection is
//! the same kind. Until 12-09 gen5 keyed its book on the submit's verb or "default", so no gen3 kind ever reached a gen5
//! submit, and one gen5 run of a family put every kind of it on that one run.
//!
//! The oracle is gen3 itself: tests/fixtures/gen3-kind-identity.jsonl holds kinduse's own output for 137 of the hub's
//! live kinds (12-09: gen3's kind_of reproduced all 430 of its book's kinds from their job specs) and the corners the
//! live set may not reach. Python's character classes are read as Python reads a str pattern: `\w` is `_` or
//! Python's `str.isalnum` (Unicode 16.0 `L*` / `N*`, excluding `Other_Alphabetic` combining marks and symbols that
//! `char::is_alphanumeric` accepts), whitespace is `str.isspace` (Rust's White_Space and U+001C..U+001F), and a line
//! break is `str.splitlines`'. A JSON word is read and written by `fleetd_infra::pyjson`, gen5's port of Python's json,
//! with lone UTF-16 surrogate escapes (`\ud800`..`\udfff`) carried through unused Private Use scalars so they shape,
//! sort in code-point order and dump `ensure_ascii` identically to Python.

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// The mark a folded list leaves, however long it was.
pub const LIST: &str = "*";
/// The mark a masked absolute or home path leaves.
pub const PATH_MARK: &str = "/#";
/// A kind's label is its template, cut to this many characters.
pub const LABEL_MAX: usize = 96;
const FAMILY_WORDS: usize = 3;
/// What may wrap an item or a path inside a shell or JSON word, kept around its mark.
const WRAP: &str = "\"'()[]{},;";
const SHELLS: [&str; 7] = ["sh", "bash", "dash", "zsh", "ksh", "ash", "fish"];
const SETUP: [&str; 11] = ["cd", "pushd", "export", "set", "source", ".", "umask", "ulimit", "unset", "true", ":"];
const PREFIX: [&str; 5] = ["env", "exec", "time", "nohup", "command"];

/// A job's kind: its 12-hex id (the book key) and its template as a label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kind { pub id: String, pub label: String }

/// gen3's verb for a job (gen3 jobs.kind, CHECK TEST, BUILD or LAND; gen3's job.submit takes it from the request or its
/// suite): a job that names one keeps it, a land job is LAND, and anything else, a gen5 submit with no verb included,
/// is TEST, as gen5 writes the job into gen3's database (sqlite_store gen3_spec).
pub fn gen3_verb(extra: &BTreeMap<String, Value>, land_priority: bool) -> &'static str {
    verb_of(extra.get("kind").and_then(Value::as_str), land_priority && extra.get("land").is_some())
}

/// The scratch book key of a job of `repo` whose submit said `kind` and ran `argv`: gen3's kind_of over its verb, or
/// the caller's own word when it says one that is no gen3 verb (gen5's explicit kind: gen3's word was always a verb, so
/// no gen3 caller sets one). "default" is what gen5 recorded for a submit with no word before 12-09, never a kind.
pub fn kind_id(repo: &str, kind: Option<&str>, land: bool, argv: &[String]) -> String {
    match kind.filter(|k| !k.is_empty() && !matches!(*k, "TEST" | "BUILD" | "LAND" | "default")) {
        Some(own) => own.to_owned(),
        None => kind_of(Some(repo), Some(verb_of(kind, land)), argv).id,
    }
}

/// The key a project's config doc sits under in its gen5 `Project.extra` (sqlite_store reads gen3's latest
/// project_configs revision into it).
pub const PROJECT_CONFIG_KEY: &str = "config";
/// Beside it, the project_configs revision that doc is (0: none written) and its doc_hash, as gen3's config.get answers them.
pub const PROJECT_CONFIG_REVISION_KEY: &str = "config_revision";
pub const PROJECT_CONFIG_HASH_KEY: &str = "config_doc_hash";

/// A project config doc as gen3 stores it (server.py op_config_set): its canon bytes (compact, keys sorted) and their
/// sha256 hex, the row's doc and doc_hash.
pub fn project_config_row(doc: &Value) -> Result<(Vec<u8>, String), crate::FabError> {
    let bytes = crate::policy::canonical_json_bytes(doc)?;
    let hash = sha256_hex(&bytes);
    Ok((bytes, hash))
}
const SHIPPED_SUITE: &str = "default";

/// The selected suite name, including the configured or shipped default.
pub(crate) fn suite_name<'a>(config: Option<&'a Value>, suite: Option<&'a str>) -> &'a str {
    suite.filter(|s| !s.is_empty()).unwrap_or_else(|| config.and_then(|c| c.get("ci"))
        .and_then(|ci| ci.get("default_suite")).and_then(Value::as_str).unwrap_or(SHIPPED_SUITE))
}

/// gen3's job.submit verb for a request that names none (server.py:1310-1316, `request.get("kind") or suite["kind"]`):
/// the kind of the suite it names, else of the project's `ci.default_suite`. `config` is the project's config override
/// (gen3 project_configs.doc, latest revision), merged as gen3's policy.project_config merges it over the shipped
/// project defaults (fabd/defaults.json project.ci: one suite, "default", of kind TEST): a doc's `ci.suites` replaces
/// the shipped suites, each over the shipped "default" suite, and its `ci.default_suite` names the default. A suite
/// the project has none of is gen3's UNKNOWN_SUITE refusal, `Err(name)`.
pub fn suite_kind(config: Option<&Value>, suite: Option<&str>) -> Result<String, String> {
    const SHIPPED_KIND: &str = "TEST";
    let ci = config.and_then(|c| c.get("ci"));
    let name = suite_name(config, suite);
    match ci.and_then(|c| c.get("suites")).and_then(Value::as_object) {
        Some(suites) if !suites.is_empty() => match suites.get(name) {
            Some(own) => Ok(own.get("kind").and_then(Value::as_str).unwrap_or(SHIPPED_KIND).to_owned()),
            None => Err(name.to_owned()),
        },
        _ if name == SHIPPED_SUITE => Ok(SHIPPED_KIND.to_owned()),
        _ => Err(name.to_owned()),
    }
}

/// gen3 server.py:1325 `request.get("argv") or suite["argv"]`: the argv of the suite a request names (else the project's
/// `ci.default_suite`), read from the same merged config as suite_kind; None when that suite carries no argv (the shipped
/// "default" suite's is null) or names none the project has.
pub fn suite_argv(config: Option<&Value>, suite: Option<&str>) -> Option<Vec<String>> {
    let ci = config.and_then(|c| c.get("ci"))?;
    let name = suite_name(config, suite);
    let words = ci.get("suites")?.get(name)?.get("argv")?.as_array()?;
    let argv: Option<Vec<String>> = words.iter().map(|w| w.as_str().map(str::to_owned)).collect();
    argv.filter(|a| !a.is_empty())
}

/// `gen3_verb` from a submit's parts: its `kind` word and whether it is a land.
pub fn verb_of(kind: Option<&str>, land: bool) -> &'static str {
    match kind { Some("LAND") => "LAND", Some("BUILD") => "BUILD", Some("TEST") => "TEST", _ if land => "LAND", _ => "TEST" }
}

/// kinduse.kind_of: the kind of a job of `repo` and `verb` running `argv` (None hashes as gen3's null).
pub fn kind_of(repo: Option<&str>, verb: Option<&str>, argv: &[String]) -> Kind {
    let words = template(argv).0;
    let doc = PyJson::Array(vec![PyJson::opt(repo), PyJson::opt(verb), PyJson::Array(words.iter().map(|w| PyJson::str(w)).collect())]);
    let id = sha256_hex(pyjson::dumps_spaced(&doc).as_bytes())[..12].to_owned();
    let label = py_split(&words.join(" ")).join(" ");
    let label = if label.chars().count() > LABEL_MAX { label.chars().take(LABEL_MAX - 1).chain(['\u{2026}']).collect() } else { label };
    Kind { id, label }
}

/// kinduse.template: `argv` as a template, and whether a list folded. A word after `-c` (any short flag cluster holding
/// `c`) or `--command` is a program and never folds as a newline selection; two lists in a row are one.
pub fn template(argv: &[String]) -> (Vec<String>, bool) {
    let (mut words, mut folded) = (Vec::<String>::new(), false);
    for (index, word) in argv.iter().enumerate() {
        let program = index > 0 && command_flag(&argv[index - 1]);
        let items = if word.contains('\n') && !program { py_splitlines(word) } else { Vec::new() };
        let (text, here) = if !items.is_empty() && items.iter().all(|i| is_item(i)) { (LIST.to_owned(), true) } else { word_template_in(word, None) };
        folded |= here;
        if text == LIST && words.last().is_some_and(|w| w == LIST) { continue; }
        words.push(text);
    }
    (words, folded)
}

/// kinduse.family_of: the program of a job's command and up to three subcommand words after it, read off its template;
/// for a shell's `-c` script, its first command past any setup, prefix word or assignment.
pub fn family_of(argv: &[String]) -> Option<String> {
    let words = template(argv).0;
    let script = (words.len() > 2 && SHELLS.contains(&words[0].as_str()) && command_flag(&words[1])).then(|| words[2].clone());
    let parts = match &script { Some(s) => split_commands(s), None => vec![words.join(" ")] };
    for part in parts {
        let mut tokens = py_split(&part);
        while tokens.first().is_some_and(|t| is_assign(t) || PREFIX.contains(t)) { tokens.remove(0); }
        let Some(first) = tokens.first() else { continue };
        if SETUP.contains(first) { continue; }
        let mut family = vec![*first];
        family.extend(tokens.iter().skip(1).take(FAMILY_WORDS).copied().take_while(|&t| is_subword(t)));
        return Some(family.join(" "));
    }
    None
}

/// Scratch only: look past a wrapper's prologue without changing the gen3 family used for placement.
/// Read the original script, not its template: split_commands cannot distinguish quotes or comments.
pub fn wrapped_compiler_family(argv: &[String]) -> Option<String> {
    use fleetd_infra::shell::{basename, read_local_routes, ShellReadConfig};
    let (program, args) = argv.split_first()?;
    let python = match basename(program) {
        "python" | "python3" => true,
        "sh" | "bash" | "dash" => false,
        _ => return None,
    };
    let mut args = args.iter().map(String::as_str);
    let flags = if python { "IBESsu" } else { "elux" };
    loop {
        let option = args.next()?.strip_prefix('-')?;
        let prefix = option.strip_suffix('c').unwrap_or(option);
        if option.is_empty() || !prefix.chars().all(|c| flags.contains(c)) { return None; }
        if option.ends_with('c') { break; }
    }
    let script = args.next()?;
    let cfg = ShellReadConfig::default();
    if script.len() > cfg.max_bytes { return None; }
    let compiler = |name: &str| matches!(name, "cargo" | "rustc" | "go" | "npm");
    if python {
        let mut words = literal_subprocess(script)?;
        let program = basename(words.first()?).to_owned();
        if !compiler(&program) { return None; }
        words[0] = program;
        return family_of(&words);
    }
    if script.contains(['$', '`']) { return None; }
    let parsed = read_local_routes(script, cfg).ok()?;
    if parsed.unread.is_some() || parsed.cwd_control() { return None; }
    let mut found = None;
    for cmd in parsed.commands.iter().filter(|cmd| compiler(cmd.program())) {
        if cmd.origin != "top" || cmd.words.iter().any(|w| w.dynamic || w.glob || w.subst || w.text.is_empty() || w.text.contains(py_space)) { return None; }
        let mut words = vec![cmd.program().to_owned()];
        words.extend(cmd.args().iter().map(|w| w.text.clone()));
        let family = family_of(&words)?;
        if found.as_ref().is_some_and(|prev| prev != &family) { return None; }
        found = Some(family);
    }
    found
}

/// One direct subprocess call with a flat, literal argv. The general shell spawn reader also
/// reads scalar strings as shell text, which would turn `run("cargo test")` into a false hit.
fn literal_subprocess(script: &str) -> Option<Vec<String>> {
    let (imports, call) = script.trim().strip_prefix("import ")?.split_once([';', '\n'])?;
    let modules: Vec<_> = imports.split(',').map(str::trim).collect();
    if !modules.contains(&"subprocess") || !modules.iter().all(|m| matches!(*m, "subprocess" | "sys")) { return None; }
    let call = call.trim().trim_end_matches(';').trim_end();
    let call = match call.strip_prefix("sys.exit(") {
        Some(inner) if modules.contains(&"sys") => inner.strip_suffix(')')?.trim(),
        _ => call,
    };
    let (method, args) = call.strip_prefix("subprocess.")?.strip_suffix(')')?.split_once('(')?;
    let (list, rest) = args.trim().strip_prefix('[')?.split_once(']')?;
    match (method.trim_end(), rest.trim()) {
        ("run" | "call" | "check_call" | "check_output" | "Popen", "") => (),
        ("run", ", check=True" | ",check=True") => (),
        _ => return None,
    }
    list.trim().strip_suffix(',').unwrap_or(list).split(',').map(|word| {
        let word = word.trim();
        let quote = word.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let value = word.strip_prefix(quote)?.strip_suffix(quote)?;
        (!value.is_empty() && !value.contains([quote, '\\']) && !value.contains(py_space)).then(|| value.to_owned())
    }).collect()
}

/// Codepoints accepted by Rust's `char::is_alphanumeric` (Unicode 16.0/17.0) but rejected by Python 3.14's `re` `\w`
/// (`_` or `str.isalnum`, Unicode 16.0 `L*` / `N*`): `Other_Alphabetic` marks and symbols (nonspacing marks,
/// spacing combining marks and other symbols) and Unicode 17.0 additions. Sorted, disjoint inclusive ranges.
const NON_PY_WORD: &[(u32, u32)] = &[
    (0x0345, 0x0345), (0x0363, 0x036f), (0x05b0, 0x05bd), (0x05bf, 0x05bf), (0x05c1, 0x05c2), (0x05c4, 0x05c5), (0x05c7, 0x05c7), (0x0610, 0x061a),
    (0x064b, 0x0657), (0x0659, 0x065f), (0x0670, 0x0670), (0x06d6, 0x06dc), (0x06e1, 0x06e4), (0x06e7, 0x06e8), (0x06ed, 0x06ed), (0x0711, 0x0711),
    (0x0730, 0x073f), (0x07a6, 0x07b0), (0x0816, 0x0817), (0x081b, 0x0823), (0x0825, 0x0827), (0x0829, 0x082c), (0x088f, 0x088f), (0x0897, 0x0897),
    (0x08d4, 0x08df), (0x08e3, 0x08e9), (0x08f0, 0x0903), (0x093a, 0x093b), (0x093e, 0x094c), (0x094e, 0x094f), (0x0955, 0x0957), (0x0962, 0x0963),
    (0x0981, 0x0983), (0x09be, 0x09c4), (0x09c7, 0x09c8), (0x09cb, 0x09cc), (0x09d7, 0x09d7), (0x09e2, 0x09e3), (0x0a01, 0x0a03), (0x0a3e, 0x0a42),
    (0x0a47, 0x0a48), (0x0a4b, 0x0a4c), (0x0a51, 0x0a51), (0x0a70, 0x0a71), (0x0a75, 0x0a75), (0x0a81, 0x0a83), (0x0abe, 0x0ac5), (0x0ac7, 0x0ac9),
    (0x0acb, 0x0acc), (0x0ae2, 0x0ae3), (0x0afa, 0x0afc), (0x0b01, 0x0b03), (0x0b3e, 0x0b44), (0x0b47, 0x0b48), (0x0b4b, 0x0b4c), (0x0b56, 0x0b57),
    (0x0b62, 0x0b63), (0x0b82, 0x0b82), (0x0bbe, 0x0bc2), (0x0bc6, 0x0bc8), (0x0bca, 0x0bcc), (0x0bd7, 0x0bd7), (0x0c00, 0x0c04), (0x0c3e, 0x0c44),
    (0x0c46, 0x0c48), (0x0c4a, 0x0c4c), (0x0c55, 0x0c56), (0x0c5c, 0x0c5c), (0x0c62, 0x0c63), (0x0c81, 0x0c83), (0x0cbe, 0x0cc4), (0x0cc6, 0x0cc8),
    (0x0cca, 0x0ccc), (0x0cd5, 0x0cd6), (0x0cdc, 0x0cdc), (0x0ce2, 0x0ce3), (0x0cf3, 0x0cf3), (0x0d00, 0x0d03), (0x0d3e, 0x0d44), (0x0d46, 0x0d48),
    (0x0d4a, 0x0d4c), (0x0d57, 0x0d57), (0x0d62, 0x0d63), (0x0d81, 0x0d83), (0x0dcf, 0x0dd4), (0x0dd6, 0x0dd6), (0x0dd8, 0x0ddf), (0x0df2, 0x0df3),
    (0x0e31, 0x0e31), (0x0e34, 0x0e3a), (0x0e4d, 0x0e4d), (0x0eb1, 0x0eb1), (0x0eb4, 0x0eb9), (0x0ebb, 0x0ebc), (0x0ecd, 0x0ecd), (0x0f71, 0x0f83),
    (0x0f8d, 0x0f97), (0x0f99, 0x0fbc), (0x102b, 0x1036), (0x1038, 0x1038), (0x103b, 0x103e), (0x1056, 0x1059), (0x105e, 0x1060), (0x1062, 0x1064),
    (0x1067, 0x106d), (0x1071, 0x1074), (0x1082, 0x108d), (0x108f, 0x108f), (0x109a, 0x109d), (0x1712, 0x1713), (0x1732, 0x1733), (0x1752, 0x1753),
    (0x1772, 0x1773), (0x17b6, 0x17c8), (0x1885, 0x1886), (0x18a9, 0x18a9), (0x1920, 0x192b), (0x1930, 0x1938), (0x1a17, 0x1a1b), (0x1a55, 0x1a5e),
    (0x1a61, 0x1a74), (0x1abf, 0x1ac0), (0x1acc, 0x1ace), (0x1b00, 0x1b04), (0x1b35, 0x1b43), (0x1b80, 0x1b82), (0x1ba1, 0x1ba9), (0x1bac, 0x1bad),
    (0x1be7, 0x1bf1), (0x1c24, 0x1c36), (0x1dd3, 0x1df4), (0x24b6, 0x24e9), (0x2de0, 0x2dff), (0xa674, 0xa67b), (0xa69e, 0xa69f), (0xa7ce, 0xa7cf),
    (0xa7d2, 0xa7d2), (0xa7d4, 0xa7d4), (0xa7f1, 0xa7f1), (0xa802, 0xa802), (0xa80b, 0xa80b), (0xa823, 0xa827), (0xa880, 0xa881), (0xa8b4, 0xa8c3),
    (0xa8c5, 0xa8c5), (0xa8ff, 0xa8ff), (0xa926, 0xa92a), (0xa947, 0xa952), (0xa980, 0xa983), (0xa9b4, 0xa9bf), (0xa9e5, 0xa9e5), (0xaa29, 0xaa36),
    (0xaa43, 0xaa43), (0xaa4c, 0xaa4d), (0xaa7b, 0xaa7d), (0xaab0, 0xaab0), (0xaab2, 0xaab4), (0xaab7, 0xaab8), (0xaabe, 0xaabe), (0xaaeb, 0xaaef),
    (0xaaf5, 0xaaf5), (0xabe3, 0xabea), (0xfb1e, 0xfb1e), (0x10376, 0x1037a), (0x10940, 0x10959), (0x10a01, 0x10a03), (0x10a05, 0x10a06), (0x10a0c, 0x10a0f),
    (0x10d24, 0x10d27), (0x10d69, 0x10d69), (0x10eab, 0x10eac), (0x10ec5, 0x10ec7), (0x10efa, 0x10efc), (0x11000, 0x11002), (0x11038, 0x11045), (0x11073, 0x11074),
    (0x11080, 0x11082), (0x110b0, 0x110b8), (0x110c2, 0x110c2), (0x11100, 0x11102), (0x11127, 0x11132), (0x11145, 0x11146), (0x11180, 0x11182), (0x111b3, 0x111bf),
    (0x111ce, 0x111cf), (0x1122c, 0x11234), (0x11237, 0x11237), (0x1123e, 0x1123e), (0x11241, 0x11241), (0x112df, 0x112e8), (0x11300, 0x11303), (0x1133e, 0x11344),
    (0x11347, 0x11348), (0x1134b, 0x1134c), (0x11357, 0x11357), (0x11362, 0x11363), (0x113b8, 0x113c0), (0x113c2, 0x113c2), (0x113c5, 0x113c5), (0x113c7, 0x113ca),
    (0x113cc, 0x113cd), (0x11435, 0x11441), (0x11443, 0x11445), (0x114b0, 0x114c1), (0x115af, 0x115b5), (0x115b8, 0x115be), (0x115dc, 0x115dd), (0x11630, 0x1163e),
    (0x11640, 0x11640), (0x116ab, 0x116b5), (0x1171d, 0x1172a), (0x1182c, 0x11838), (0x11930, 0x11935), (0x11937, 0x11938), (0x1193b, 0x1193c), (0x11940, 0x11940),
    (0x11942, 0x11942), (0x119d1, 0x119d7), (0x119da, 0x119df), (0x119e4, 0x119e4), (0x11a01, 0x11a0a), (0x11a35, 0x11a39), (0x11a3b, 0x11a3e), (0x11a51, 0x11a5b),
    (0x11a8a, 0x11a97), (0x11b60, 0x11b67), (0x11c2f, 0x11c36), (0x11c38, 0x11c3e), (0x11c92, 0x11ca7), (0x11ca9, 0x11cb6), (0x11d31, 0x11d36), (0x11d3a, 0x11d3a),
    (0x11d3c, 0x11d3d), (0x11d3f, 0x11d41), (0x11d43, 0x11d43), (0x11d47, 0x11d47), (0x11d8a, 0x11d8e), (0x11d90, 0x11d91), (0x11d93, 0x11d96), (0x11db0, 0x11ddb),
    (0x11de0, 0x11de9), (0x11ef3, 0x11ef6), (0x11f00, 0x11f01), (0x11f03, 0x11f03), (0x11f34, 0x11f3a), (0x11f3e, 0x11f40), (0x1611e, 0x1612e), (0x16ea0, 0x16eb8),
    (0x16ebb, 0x16ed3), (0x16f4f, 0x16f4f), (0x16f51, 0x16f87), (0x16f8f, 0x16f92), (0x16ff0, 0x16ff6), (0x187f8, 0x187ff), (0x18d09, 0x18d1e), (0x18d80, 0x18df2),
    (0x1bc9e, 0x1bc9e), (0x1e000, 0x1e006), (0x1e008, 0x1e018), (0x1e01b, 0x1e021), (0x1e023, 0x1e024), (0x1e026, 0x1e02a), (0x1e08f, 0x1e08f), (0x1e6c0, 0x1e6de),
    (0x1e6e0, 0x1e6f5), (0x1e6fe, 0x1e6ff), (0x1e947, 0x1e947), (0x1f130, 0x1f149), (0x1f150, 0x1f169), (0x1f170, 0x1f189), (0x2b73a, 0x2b73f), (0x2cea2, 0x2cead),
    (0x323b0, 0x33479),
];

/// Python's `\w` over a str (`_` or `str.isalnum`).
fn py_word(c: char) -> bool {
    if c.is_ascii() { return c == '_' || c.is_ascii_alphanumeric(); }
    let u = c as u32;
    c.is_alphanumeric() && NON_PY_WORD.binary_search_by(|&(lo, hi)| {
        if hi < u { Ordering::Less } else if lo > u { Ordering::Greater } else { Ordering::Equal }
    }).is_err()
}

/// Python's str.isspace.
fn py_space(c: char) -> bool { c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c) }

/// Python's str.split().
fn py_split(s: &str) -> Vec<&str> { s.split(py_space).filter(|w| !w.is_empty()).collect() }

/// Python's str.splitlines(): \r\n is one break, and a break that ends the text opens no line.
fn py_splitlines(s: &str) -> Vec<&str> {
    let (mut out, mut start) = (Vec::new(), 0);
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' && it.peek().is_some_and(|&(_, n)| n == '\n') { it.next(); end += 1; }
            start = end;
        }
    }
    if start < s.len() { out.push(&s[start..]); }
    out
}

/// COMMAND_FLAG: `-c`, any short flag cluster holding `c` (`-lc`, `-Ic`), or `--command`.
fn command_flag(w: &str) -> bool {
    w == "--command" || w.strip_prefix('-').is_some_and(|r| r.contains('c') && r.chars().all(|c| c.is_ascii_alphabetic()))
}

/// ASSIGN.match: an assignment word (`A=1`).
fn is_assign(t: &str) -> bool {
    let mut cs = t.chars();
    if !cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') { return false; }
    cs.find(|c| !py_word(*c)) == Some('=')
}

/// SUBWORD: a subcommand word, no option, path, mark, quote, variable or redirect.
fn is_subword(t: &str) -> bool {
    let mut cs = t.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && cs.all(|c| py_word(c) || matches!(c, '.' | ':' | '@' | '+' | '-'))
}

/// SEPARATOR's re.split: a script's commands, cut at `&&`, `||`, `;`, `|` and newlines.
fn split_commands(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut rest) = (Vec::new(), String::new(), s);
    while let Some(c) = rest.chars().next() {
        let cut = if rest.starts_with("&&") || rest.starts_with("||") { 2 } else if matches!(c, ';' | '|' | '\n') { 1 } else { 0 };
        if cut > 0 { out.push(std::mem::take(&mut cur)); rest = &rest[cut..]; }
        else { cur.push(c); rest = &rest[c.len_utf8()..]; }
    }
    out.push(cur);
    out
}

/// ITEM.fullmatch: one item of a list a command works through, a dotted name (a Python module or test id) or a relative
/// file path with an extension, each with an optional `::id` tail.
fn is_item(s: &str) -> bool {
    let (base, tail) = s.find(':').map_or((s, ""), |i| (&s[..i], &s[i..]));
    let tail_ok = tail.is_empty()
        || (tail.starts_with("::") && tail.chars().count() > 2 && tail.chars().all(|c| py_word(c) || matches!(c, '.' | '[' | ']' | ':' | '-')));
    tail_ok && !base.is_empty() && (dotted_name(base) || ["", "./", "../"].iter().any(|p| base.strip_prefix(p).is_some_and(file_path)))
}

/// `[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)+`
fn dotted_name(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() >= 2 && parts.iter().all(|p| { let mut cs = p.chars(); cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && cs.all(py_word) })
}

/// `(?:[\w@+-][\w.@+-]*/)+[\w@+-][\w.@+-]*\.[A-Za-z]\w*`
fn file_path(s: &str) -> bool {
    let lead = |c: char| py_word(c) || matches!(c, '@' | '+' | '-');
    let seg = |p: &str| p.chars().next().is_some_and(lead) && p.chars().all(|c| lead(c) || c == '.');
    let parts: Vec<&str> = s.split('/').collect();
    let Some((last, dirs)) = parts.split_last() else { return false };
    if dirs.is_empty() || !dirs.iter().all(|d| seg(d)) || !seg(last) { return false; }
    let Some(dot) = last.rfind('.') else { return false };
    let mut ext = last[dot + 1..].chars();
    dot > 0 && ext.next().is_some_and(|c| c.is_ascii_alphabetic()) && ext.all(py_word)
}

/// HEX.sub("#"): every hex word of 7 to 64 characters (a tip, a tree, a digest) is `#`.
fn mask_hex(s: &str) -> String {
    let (mut out, mut run) = (String::with_capacity(s.len()), String::new());
    let flush = |run: &mut String, out: &mut String| {
        if (7..=64).contains(&run.chars().count()) && run.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) { out.push('#'); } else { out.push_str(run); }
        run.clear();
    };
    for c in s.chars() { if py_word(c) { run.push(c); } else { flush(&mut run, &mut out); out.push(c); } }
    flush(&mut run, &mut out);
    out
}

/// PATH.sub("/#"): an absolute or home path, wherever it sits in a word (`>/tmp/x`, `--out=/a/b`), not one that
/// continues a name (`a/b` and `x~/y` stay).
fn mask_paths(s: &str) -> String {
    let lead = |c: char| py_word(c) || matches!(c, '.' | '@' | '+' | '-');
    let body = |c: char| !py_space(c) && !"\"'()[]{},;:=".contains(c);
    let cs: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (String::with_capacity(s.len()), 0);
    while i < cs.len() {
        if i == 0 || !lead(cs[i - 1]) {
            let slash = if cs[i] == '~' { i + 1 } else { i };
            if cs.get(slash) == Some(&'/') && cs.get(slash + 1).is_some_and(|&c| lead(c)) {
                let mut end = slash + 2;
                while end < cs.len() && body(cs[end]) { end += 1; }
                out.push_str(PATH_MARK); i = end; continue;
            }
        }
        out.push(cs[i]); i += 1;
    }
    out
}

/// _fold: each run of items is one LIST mark (keeping the wrap of its first and last), every other token has its paths
/// and hex words masked.
fn fold(tokens: &[&str]) -> (Vec<String>, bool) {
    let (mut out, mut run, mut folded) = (Vec::new(), None::<(String, String)>, false);
    for token in tokens {
        let core = token.trim_matches(|c| WRAP.contains(c));
        if !core.is_empty() && is_item(core) {
            let at = token.find(core).unwrap_or(0);
            let (lead, trail) = (&token[..at], &token[at + core.len()..]);
            folded = true;
            run = Some(match run { None => (lead.to_owned(), trail.to_owned()), Some((l, _)) => (l, trail.to_owned()) });
            continue;
        }
        if let Some((l, t)) = run.take() { out.push(format!("{l}{LIST}{t}")); }
        out.push(mask_hex(&mask_paths(token)));
    }
    if let Some((l, t)) = run { out.push(format!("{l}{LIST}{t}")); }
    (out, folded)
}

/// Pick an unused 2,048-codepoint Private Use block (Plane 16 then Plane 15, avoiding noncharacters) so lone
/// surrogates `0xd800..=0xdfff` map bijectively into valid UTF-8 scalars while `pyjson` parses, shapes, sorts and dumps.
fn pick_surrogate_base(s: &str) -> Option<u32> {
    let lower = s.to_ascii_lowercase();
    for plane in [0x10_0000u32, 0x0f_0000u32] {
        for block in 0..30u32 {
            let base = plane + block * 0x800;
            let hi0 = 0xd800 + ((base - 0x1_0000) >> 10);
            if !s.chars().any(|c| (base..base + 0x800).contains(&(c as u32)))
                && !lower.contains(&format!("\\u{hi0:04x}")) && !lower.contains(&format!("\\u{:04x}", hi0 + 1)) { return Some(base); }
        }
    }
    None
}

fn parse_hex4(b: &[u8]) -> Option<u32> {
    let raw = b.get(..4).filter(|r| r.iter().all(u8::is_ascii_hexdigit))?;
    std::str::from_utf8(raw).ok().and_then(|h| u32::from_str_radix(h, 16).ok())
}

/// Replace lone `\ud800`..`\udfff` escapes inside JSON string literals with Private Use scalars at `base`.
fn encode_lone_surrogates(s: &str, reuse: Option<u32>) -> Option<(String, u32)> {
    if !s.contains("\\u") { return None; }
    let base = reuse.or_else(|| pick_surrogate_base(s))?;
    let b = s.as_bytes();
    let (mut out, mut i, mut in_str, mut found) = (String::with_capacity(s.len()), 0usize, false, false);
    while i < b.len() {
        if !in_str {
            if b[i] == b'"' { in_str = true; out.push('"'); i += 1; } else {
                let ch = s[i..].chars().next()?;
                out.push(ch); i += ch.len_utf8();
            }
            continue;
        }
        if b[i] == b'"' { in_str = false; out.push('"'); i += 1; }
        else if b[i] == b'\\' {
            if b.get(i + 1) == Some(&b'u') {
                if let Some(hi) = parse_hex4(&b[i + 2..]) {
                    let paired = (0xd800..0xdc00).contains(&hi) && b.get(i + 6..i + 8) == Some(b"\\u")
                        && parse_hex4(&b[i + 8..]).is_some_and(|lo| (0xdc00..0xe000).contains(&lo));
                    if paired { out.push_str(&s[i..i + 12]); i += 12; }
                    else if (0xd800..0xe000).contains(&hi) { out.push(char::from_u32(base + (hi - 0xd800))?); found = true; i += 6; }
                    else { out.push_str(&s[i..i + 6]); i += 6; }
                } else { out.push_str(&s[i..i + 2]); i += 2; }
            } else if b.get(i + 1).is_some_and(|&n| n < 0x80) { out.push_str(&s[i..i + 2]); i += 2; }
            else { out.push('\\'); i += 1; }
        } else {
            let ch = s[i..].chars().next()?;
            out.push(ch); i += ch.len_utf8();
        }
    }
    found.then_some((out, base))
}

fn decoded_surrogate(b: &[u8], base: u32) -> Option<u32> {
    if b.get(..2) != Some(b"\\u") || b.get(6..8) != Some(b"\\u") { return None; }
    let (hi, lo) = (parse_hex4(&b[2..])?, parse_hex4(&b[8..])?);
    if !(0xd800..0xdc00).contains(&hi) || !(0xdc00..0xe000).contains(&lo) { return None; }
    (0x1_0000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)).checked_sub(base).filter(|&d| d < 0x800).map(|d| 0xd800 + d)
}

/// Restore `ensure_ascii` surrogate pairs emitted for `base..base + 0x800` back to their original `\ud800`..`\udfff`.
fn restore_surrogates(dumped: &str, base: u32) -> String {
    let b = dumped.as_bytes();
    let (mut out, mut i) = (String::with_capacity(dumped.len()), 0usize);
    while i < b.len() {
        if b[i] == b'\\' {
            if let Some(orig) = decoded_surrogate(&b[i..], base) { out.push_str(&format!("\\u{orig:04x}")); i += 12; continue; }
            if i + 1 < b.len() { out.push_str(&dumped[i..i + 2]); i += 2; continue; }
        }
        out.push(b[i] as char); i += 1;
    }
    out
}

fn py_cmp(a: &str, b: &str, base: Option<u32>) -> Ordering {
    let map = |c: char| base.and_then(|o| (c as u32).checked_sub(o).filter(|&d| d < 0x800).map(|d| 0xd800 + d)).unwrap_or(c as u32);
    a.chars().map(map).cmp(b.chars().map(map))
}

fn dump_sorted(value: PyJson, spaced: bool, base: Option<u32>) -> String {
    let sorted_val = sorted(value, base);
    let raw = if spaced { pyjson::dumps_spaced(&sorted_val) } else { pyjson::dumps(&sorted_val) };
    match base { Some(b) => restore_surrogates(&raw, b), None => raw }
}

/// _word: one argv word's template, and whether a list in it folded. Program text (a word with a newline) keeps its
/// text less hex words; a word that is a JSON list or object is read as JSON, so a list in it folds too.
fn word_template_in(word: &str, base: Option<u32>) -> (String, bool) {
    if word.contains('\n') { return (mask_hex(word), false); }
    if word.starts_with(['{', '[']) {
        let loaded = pyjson::loads(word).map(|v| (v, base)).or_else(|| {
            let (encoded, surr_base) = encode_lone_surrogates(word, base)?;
            Some((pyjson::loads(&encoded)?, Some(surr_base)))
        });
        if let Some((value @ (PyJson::Array(_) | PyJson::Object(_)), used_base)) = loaded {
            let mut seen = false;
            return (dump_sorted(shape(&value, &mut seen, used_base), false, used_base), seen);
        }
    }
    let (tokens, folded) = fold(&py_split(word));
    (tokens.join(" "), folded)
}

/// _shape: a JSON value's template; a list of items, or a map keyed by items, folds to LIST.
fn shape(value: &PyJson, seen: &mut bool, base: Option<u32>) -> PyJson {
    match value {
        PyJson::Object(pairs) if !pairs.is_empty() && pairs.iter().all(|(k, _)| is_item(k)) => {
            *seen = true;
            let set: BTreeSet<String> = pairs.iter().map(|(_, v)| dump_sorted(shape(v, seen, base), true, base)).collect();
            PyJson::Object(vec![(LIST.to_owned(), PyJson::Array(set.into_iter().map(PyJson::Str).collect()))])
        }
        PyJson::Object(pairs) => PyJson::Object(pairs.iter().map(|(k, v)| (k.clone(), shape(v, seen, base))).collect()),
        PyJson::Array(items) if !items.is_empty() && items.iter().all(|i| i.as_str().is_some_and(is_item)) => { *seen = true; PyJson::str(LIST) }
        PyJson::Array(items) => PyJson::Array(items.iter().map(|i| shape(i, seen, base)).collect()),
        PyJson::Str(s) => { let (text, folded) = word_template_in(s, base); *seen |= folded; PyJson::Str(text) }
        other => other.clone(),
    }
}

/// `sort_keys=True`: every object's keys in code-point order.
fn sorted(value: PyJson, base: Option<u32>) -> PyJson {
    match value {
        PyJson::Object(pairs) => {
            let mut pairs: Vec<(String, PyJson)> = pairs.into_iter().map(|(k, v)| (k, sorted(v, base))).collect();
            pairs.sort_by(|a, b| py_cmp(&a.0, &b.0, base));
            PyJson::Object(pairs)
        }
        PyJson::Array(items) => PyJson::Array(items.into_iter().map(|i| sorted(i, base)).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_compiler_family_uses_direct_family_only_for_scratch() {
        let shell = ["sh", "-c", "echo start; cargo test --locked"].map(String::from);
        assert_eq!(family_of(&shell).as_deref(), Some("echo start"));
        assert_eq!(wrapped_compiler_family(&shell).as_deref(), Some("cargo test"));
        for (argv, want) in [
            (vec!["python3", "-I", "-c", r#"import subprocess; subprocess.call(["cargo","test","--locked"])"#], "cargo test"),
            (vec!["python", "-c", "import subprocess\nsubprocess.run(['npm', 'run', 'build'], check=True)"], "npm run build"),
            (vec!["python3", "-Ic", "import sys, subprocess; sys.exit(subprocess.call(['cargo','build']))"], "cargo build"),
            (vec!["/bin/bash", "-lc", "echo 'start; cargo test'; cd src && env FOO=1 go test ./..."], "go test"),
            (vec!["sh", "-c", "echo start\nexec /usr/bin/rustc main.rs"], "rustc"),
        ] {
            let args: Vec<_> = argv.iter().map(|s| s.to_string()).collect();
            assert_eq!(wrapped_compiler_family(&args).as_deref(), Some(want), "{argv:?}");
        }
    }

    #[test]
    fn wrapped_compiler_family_rejects_data_and_ambiguous_commands() {
        for argv in [
            ["cargo", "test", "--locked"], ["sh", "-nc", "cargo test"], ["python3", "script.py", "cargo test"],
            ["sh", "-c", "echo cargo test; printf 'start; go test'; # note; npm run build"],
            ["sh", "-c", "cat <<EOF\ncargo test\nEOF"], ["sh", "-c", "command -v cargo"],
            ["sh", "-c", "echo start; cargo $action"], ["sh", "-c", "cargo test && go build"],
            ["python3", "-c", "import subprocess; print(\"subprocess.call(['cargo','test'])\")"],
            ["python3", "-c", "import subprocess; # subprocess.call(['cargo','test'])"],
            ["python3", "-c", "import subprocess; subprocess.run('cargo test')"],
            ["python3", "-c", "import subprocess; subprocess.run(['echo','cargo','test'])"],
            ["python3", "-c", "import subprocess; subprocess.run(['cargo', action])"],
            ["python3", "-c", "import subprocess; subprocess.run(['cargo','test'], executable='echo')"],
        ] {
            assert_eq!(wrapped_compiler_family(&argv.map(String::from)), None, "{argv:?}");
        }
    }
}
