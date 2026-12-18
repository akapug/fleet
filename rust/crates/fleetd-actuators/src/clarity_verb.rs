//! Read-only, deterministic, 12-rule ASD-STE100-descended clarity die over stdin or a regular
//! file, with curated lexicon reads from `fleetd-store` (`fleet-global` and `project` roots only;
//! unavailable store reports an error rather than rendering a clean check).

use fleetd_infra::argv::{guard_tail, suggest};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::read_regular;
use fleetd_infra::text::repr;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const VERBS: [&str; 1] = ["clarity"];
const SENTENCE_MAX_STRICT: usize = 20;
const SENTENCE_MAX_DESCRIPTIVE: usize = 25;
const SENTENCE_MAX_OWNER: usize = 20;
const PARAGRAPH_MAX_SENTENCES: usize = 6;
const ADVISE_MAX: usize = 3;

#[derive(Clone, Debug)]
struct ClarityKnobs {
    owner_sentence_max: usize,
    paragraph_max_sentences: usize,
    advise_max: usize,
    advise_off: Vec<String>,
}

impl Default for ClarityKnobs {
    fn default() -> Self {
        Self {
            owner_sentence_max: SENTENCE_MAX_OWNER,
            paragraph_max_sentences: PARAGRAPH_MAX_SENTENCES,
            advise_max: ADVISE_MAX,
            advise_off: Vec::new(),
        }
    }
}

impl ClarityKnobs {
    fn load(global: &Path) -> Self {
        let mut out = Self::default();
        let Ok(raw) = read_regular(&global.join("settings.json")) else { return out };
        let Ok(doc) = fleetd_infra::json::decode::<Map<String, Value>>(&raw) else { return out };
        if let Some(v) = doc.get("clarity.owner_sentence_max").and_then(Value::as_i64) {
            out.owner_sentence_max = v.clamp(1, 200) as usize;
        }
        if let Some(v) = doc.get("clarity.paragraph_max_sentences").and_then(Value::as_i64) {
            out.paragraph_max_sentences = v.clamp(1, 100) as usize;
        }
        if let Some(v) = doc.get("clarity.advise_max").and_then(Value::as_i64) {
            out.advise_max = v.clamp(1, 50) as usize;
        }
        if let Some(val) = doc.get("clarity.advise_off") {
            match val {
                Value::Array(items) => {
                    out.advise_off = items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                Value::String(s) => {
                    out.advise_off = s
                        .split(',')
                        .map(|p| p.trim().to_ascii_lowercase())
                        .filter(|p| !p.is_empty())
                        .collect();
                }
                _ => {}
            }
        }
        out
    }

    fn silenced(&self, surface: &str) -> bool {
        let target = surface.trim().to_ascii_lowercase();
        self.advise_off.iter().any(|s| s == "all" || s == &target)
    }
}

const USAGE: &str = "clarity check [<file>|-] [--strict|--owner] [--project P] [--no-store] [--json] | rules [--json] | skill [--project P] [--no-store] — the ASD-STE100-descended clarity die (one rule table, deterministic, exit 1 on violation)";
const USAGE_CHECK: &str = "clarity check [<file>|-] [--strict|--owner] [--project P] [--no-store] [--json]  (no file: reads stdin; --strict = instruction mode, 20-word sentences; --owner = text the OWNER reads, same cap plus the register-gloss rules)";
const USAGE_RULES: &str = "clarity rules [--json] — the one table, inspectable";
const USAGE_SKILL: &str = "clarity skill [--project P] [--no-store] — the write-time system, rendered from the same table";

const NOT_CHECKABLE: [&str; 5] = [
    "approved-word dictionary (needs POS per token)",
    "noun-cluster limit (needs POS sequences)",
    "verb-form / active-voice rules (needs a parse)",
    "gloss-once on the ASCII register operators '|' and '>' (indistinguishable from ordinary punctuation without a parser; the non-ASCII symbols ARE checked)",
    "the verbatim exemption on STRAIGHT SINGLE quotes (the apostrophe is the same character; double, typographic, backtick and blockquote forms ARE exempt)",
];

struct RuleMeta {
    id: &'static str,
    severity: &'static str,
    source: &'static str,
    weak: bool,
    owner_only: bool,
    guidance: &'static str,
}

const RULES: [RuleMeta; 12] = [
    RuleMeta { id: "sentence-length", severity: "error", source: "STE 4.1", weak: false, owner_only: false, guidance: "Write short sentences: max 20 words for an instruction (strict mode) or an owner-bound card (owner mode), max 25 for a descriptive sentence." },
    RuleMeta { id: "paragraph-length", severity: "error", source: "STE 5.1", weak: false, owner_only: false, guidance: "Keep a paragraph to one topic and at most 6 sentences." },
    RuleMeta { id: "no-semicolon", severity: "error", source: "skill", weak: false, owner_only: false, guidance: "Do not use semicolons. Write two sentences." },
    RuleMeta { id: "no-contraction", severity: "error", source: "skill", weak: false, owner_only: false, guidance: "Do not use contractions. Write the words out." },
    RuleMeta { id: "one-instruction", severity: "advisory", source: "STE 4.2", weak: false, owner_only: false, guidance: "Write one instruction per sentence. Do not chain steps with 'and' or 'then'. (The check for this is approximate and reports advisories, never violations.)" },
    RuleMeta { id: "hedge-term", severity: "error", source: "skill", weak: true, owner_only: false, guidance: "Do not use hedge or marketing terms (seamless, seamlessly, robust, ...). This is the weakest rule — a banned-word list moved the measured experiment 3% — and its findings carry a [weak] label." },
    RuleMeta { id: "vague-quantifier", severity: "error", source: "STE AI-06", weak: false, owner_only: false, guidance: "Do not use an approximate quantity word (a number of, a few, a couple of, ...) where the number is knowable. Count it and say the number — 'several rows are stale' costs the reader exactly what they needed." },
    RuleMeta { id: "lexicon-drift", severity: "error", source: "fleet", weak: false, owner_only: false, guidance: "Use the lexicon term, exactly, for a thing the lexicon names — one name for one thing. The fleet store's curated lexicon is the controlled vocabulary." },
    RuleMeta { id: "provenance", severity: "error", source: "fleet", weak: false, owner_only: false, guidance: "Mark every load-bearing claim MEASURED (I ran it, here is the output), TRACED (I read the code path), or INFERRED (I reasoned from a premise)." },
    RuleMeta { id: "gloss-once", severity: "error", source: "fleetese am.6", weak: false, owner_only: true, guidance: "Owner mode: gloss a register symbol ONCE per artifact, in the registered dual form, then use it bare. The expansion must MATCH the register, not merely be present. Quoted evidence is exempt: double, typographic, backtick and blockquote forms, but not straight single quotes." },
    RuleMeta { id: "lexicon-gloss", severity: "error", source: "fleet", weak: false, owner_only: true, guidance: "Owner mode: gloss a lexicon term ONCE per artifact, in the registered dual form (term (its definition)), then use it bare. The expansion must MATCH the lexicon definition — its first sentence suffices when the definition runs several. Quoted evidence is exempt." },
    RuleMeta { id: "mechanism-first", severity: "advisory", source: "fleetese am.6", weak: false, owner_only: true, guidance: "Owner mode: open on the OUTCOME, not the mechanism. The first sentence is the only one a scanning reader is guaranteed to read. (Approximate; advisory only.)" },
];

const ABBREV: &[&str] = &[
    "e.g", "i.e", "vs", "etc", "cf", "no", "al", "fig", "approx", "ca", "incl", "resp", "dr", "mr",
    "mrs", "ms", "st", "inc", "jr", "sr",
];
const PRONOUN_S: &[&str] = &[
    "it", "that", "there", "here", "what", "who", "let", "he", "she", "one", "this", "everything",
    "nothing", "something",
];
const IMPERATIVES: &[&str] = &[
    "add", "apply", "check", "claim", "clear", "close", "commit", "file", "fix", "install", "kill",
    "land", "launch", "measure", "merge", "open", "post", "push", "read", "rebase", "relaunch",
    "release", "remove", "report", "rerun", "restart", "resume", "review", "run", "send", "set",
    "ship", "split", "start", "stop", "update", "use", "verify", "wire", "write",
];
const HEDGE_TERMS: &[&str] = &[
    "seamless", "seamlessly", "robust", "powerful", "cutting-edge", "effortless", "effortlessly",
    "world-class", "next-generation", "revolutionary", "blazing", "lightning-fast", "delightful",
    "turnkey", "best-in-class", "state-of-the-art", "game-changing", "first-class", "battle-tested",
    "enterprise-grade", "supercharge", "unlock", "unleash", "empower", "empowers",
    "it is important to note", "it should be noted", "it is worth noting", "please note that",
    "as mentioned previously", "as noted above", "potentially", "basically", "essentially",
    "arguably", "generally speaking",
];
const VAGUE_QUANTIFIERS: &[&str] = &[
    "a number of", "a few", "a couple of", "several", "various", "numerous", "many", "much of",
    "most of", "some of", "a lot of", "lots of", "a handful of", "multiple", "countless", "myriad",
];
const DRIFT_SYNONYMS: &[(&str, &[&str])] = &[
    ("de-meld", &["unmeld", "un-meld"]),
    ("cli-proxy", &["proxy shim"]),
];
const DRIFT_EXEMPT: &[&str] = &["already done", "as public"];
const QUANT_UNITS: &[&str] = &[
    "%", "percent", "ms", "s", "sec", "seconds", "second", "min", "minutes", "minute", "hours",
    "hour", "days", "day", "kb", "mb", "gb", "bytes", "byte", "tokens", "token", "words", "word",
    "lines", "line", "files", "file", "tests", "test", "seats", "seat", "sentences", "sentence",
    "violations", "violation", "messages", "message", "rounds", "round", "passed", "failed",
    "skipped",
];
const TIERS: &[&str] = &["measured", "traced", "inferred"];
const NORMATIVE: &[&str] = &[
    "max", "maximum", "min", "minimum", "limit", "cap", "capped", "budget", "at most", "up to",
    "must", "should", "shall",
];
const VERDICTS: &[&str] = &[
    "test pass", "test passes", "test passed", "tests pass", "tests passes", "tests passed",
    "suite green", "suite is green", "verified", "confirmed", "reproduced", "no regression",
    "no regressions", "works end\0to\0end",
];
const DENSE: &[(&str, bool, &str)] = &[
    ("\u{2192}", false, "sequence: the left completes before the right begins"),
    ("\u{22a5}", false, "a hard stop with a named cause, never a soft preference"),
    ("\u{22b3}", false, "choose the left over the right, both being available"),
    ("\u{ac}", false, "negation of the adjacent term only, never of the clause"),
    ("\u{b7}", false, "conjunction of independent facts, order-insensitive"),
    ("\u{3bc}", false, "this value came from a run, not a recollection"),
    ("\u{2234}", false, "the right follows from the left as stated, not as inferred"),
    ("\u{21a6}", false, "transformation of one value into another, never mere sequence of two"),
    ("\u{7981}\u{63a8}main", true, "never push to main"),
    ("\u{7981}\u{6539}\u{53f2}", true, "never rewrite landed history"),
];
const MECHANISM_OPENERS: &[&str] = &[
    "refactored", "rewrote", "wired", "implemented", "added", "removed", "patched", "migrated",
    "plumbed", "hooked", "extracted", "renamed", "bumped",
];

type Para = Vec<(usize, String)>;
type Seg = Vec<(usize, Vec<char>)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Strict,
    Descriptive,
    Owner,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Strict => "strict",
            Mode::Descriptive => "descriptive",
            Mode::Owner => "owner",
        }
    }
    fn sentence_max(self) -> usize {
        match self {
            Mode::Strict => SENTENCE_MAX_STRICT,
            Mode::Descriptive => SENTENCE_MAX_DESCRIPTIVE,
            Mode::Owner => SENTENCE_MAX_OWNER,
        }
    }
}

struct Finding {
    rule: &'static str,
    severity: &'static str,
    weak: bool,
    line: usize,
    message: String,
}

/// Duty 14's served `fleet clarity` handler.
pub struct Clarity {
    global: PathBuf,
}

impl Clarity {
    pub fn new(global: &Path) -> Self {
        Self { global: global.to_owned() }
    }
}

fn words_write(_request: &Map<String, Value>) -> bool {
    false
}

impl Duty for Clarity {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(words_write as Writes)
    }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let words = call.words();
        if words.first().map(String::as_str) != Some("clarity") {
            return Err(Refusal::new("unsupported_operation"));
        }
        let cwd = call.request.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        Ok(self.serve(&words[1..], call.stdin(), cwd.as_deref()).to_value())
    }
}

impl Clarity {
    fn serve(&self, args: &[String], stdin: Option<&str>, cwd: Option<&Path>) -> CliAnswer {
        let Some(first) = args.first().map(String::as_str) else {
            return CliAnswer::out(2, vec![format!("usage: fleet {USAGE}")]);
        };
        if matches!(first, "-h" | "--help") {
            return CliAnswer::out(0, vec![format!("usage: fleet {USAGE}")]);
        }
        match first {
            "check" => self.cmd_check(&args[1..], stdin, cwd),
            "rules" => cmd_rules(&args[1..]),
            "skill" => self.cmd_skill(&args[1..]),
            other => {
                let hint = suggest(other, &["check", "rules", "skill"]);
                CliAnswer::refuse(2, format!("fleet clarity: unknown subverb '{other}'{hint} (fleet {USAGE})"))
            }
        }
    }

    fn lexicon_terms(&self, project: Option<&str>) -> (BTreeMap<String, String>, Option<String>) {
        let roots: Vec<_> = fleetd_store::store_model::scoped_roots(&self.global, &BTreeMap::new(), project)
            .into_iter()
            .filter(|r| matches!(r.name, "fleet-global" | "project"))
            .collect();
        let (files, walk_unread) = fleetd_store::store_model::scoped_walk(&roots);
        let is_lex = |p: &Path| {
            p.file_name().and_then(|n| n.to_str()) == Some("lexicon")
                || p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) == Some("lexicon")
        };
        if let Some(u) = walk_unread.iter().find(|u| is_lex(&u.path)) {
            return (BTreeMap::new(), Some(format!("store unreadable ({})", u.named())));
        }
        let lex_files: Vec<_> = files.into_iter().filter(|f| is_lex(f.sig.path())).collect();
        let now = crate::now_secs() as f64;
        let read = fleetd_store::store_model::rows_of_read(&roots, &lex_files, now);
        if let Some(u) = read.unread.first() {
            return (BTreeMap::new(), Some(format!("store unreadable ({})", u.named())));
        }
        let mut out = BTreeMap::new();
        for entry in read.rows {
            if entry.entry_type != "lexicon"
                || !matches!(entry.source_root.as_str(), "fleet-global" | "project")
                || entry.status != "live"
                || fleetd_store::store_model::expired(&entry, now)
            {
                continue;
            }
            let term = entry.id.trim().trim_end_matches(':').trim().to_lowercase();
            if !term.is_empty() {
                out.insert(term, entry.statement);
            }
        }
        (out, None)
    }

    fn cmd_check(&self, args: &[String], stdin: Option<&str>, cwd: Option<&Path>) -> CliAnswer {
        let (tail, pos) = split_args(args, &["--project"]);
        if let Some(guard) = guard_tail(
            "fleet clarity check",
            &tail,
            &["--strict", "--owner", "--json", "--no-store"],
            &["--project"],
            USAGE_CHECK,
        ) {
            return guard_answer(guard);
        }
        let (name, text) = match read_source(&pos, stdin, cwd) {
            Ok(pair) => pair,
            Err(err) => return CliAnswer::out(2, vec![format!("fleet clarity check: {err}")]),
        };
        let has_strict = args.iter().any(|a| a == "--strict");
        let has_owner = args.iter().any(|a| a == "--owner");
        if has_strict && has_owner {
            return CliAnswer::out(
                2,
                vec!["fleet clarity check: --strict and --owner set different caps and different rules; choose one".into()],
            );
        }
        let project = args.windows(2).find_map(|w| (w[0] == "--project").then_some(w[1].as_str()));
        let (lexicon, lex_err) = if args.iter().any(|a| a == "--no-store") {
            (BTreeMap::new(), None)
        } else {
            self.lexicon_terms(project)
        };
        let mode = if has_owner { Mode::Owner } else if has_strict { Mode::Strict } else { Mode::Descriptive };
        let knobs = ClarityKnobs::load(&self.global);
        let findings = if mode == Mode::Owner && knobs.silenced("clarity") {
            Vec::new()
        } else {
            check_text_with_limits(&text, mode, &lexicon, &knobs)
        };
        let n_words = word_count(&text);
        let errors = findings.iter().filter(|f| f.severity == "error").count();
        let rc = if errors > 0 { 1 } else { 0 };
        if args.iter().any(|a| a == "--json") {
            let per100 = if n_words > 0 { ((errors as f64) * 10000.0 / (n_words as f64)).round_ties_even() / 100.0 } else { 0.0 };
            let rows: Vec<Value> = findings
                .iter()
                .map(|f| json!({"rule": f.rule, "severity": f.severity, "weak": f.weak, "line": f.line, "message": f.message}))
                .collect();
            let doc = json!({
                "file": name, "mode": mode.name(), "words": n_words, "violations": errors,
                "advisories": findings.len() - errors, "per_100_words": per100,
                "lexicon_terms": lexicon.len(), "lexicon_error": lex_err, "findings": rows,
            });
            return CliAnswer::out(rc, vec![serde_json::to_string(&doc).unwrap_or_default()]);
        }
        CliAnswer::out(rc, render_report_capped(&name, &findings, n_words, lexicon.len(), lex_err.as_deref(), if mode == Mode::Owner { Some(knobs.advise_max) } else { None }))
    }

    fn cmd_skill(&self, args: &[String]) -> CliAnswer {
        let (mut all, pos) = split_args(args, &["--project"]);
        all.extend(pos);
        if let Some(guard) = guard_tail("fleet clarity skill", &all, &["--no-store"], &["--project"], USAGE_SKILL) {
            return guard_answer(guard);
        }
        let project = args.windows(2).find_map(|w| (w[0] == "--project").then_some(w[1].as_str()));
        let (lexicon, lex_err) = if args.iter().any(|a| a == "--no-store") {
            (BTreeMap::new(), None)
        } else {
            self.lexicon_terms(project)
        };
        let notes = lex_err.map(|e| vec![format!("(lexicon unavailable — rendered without terms: {e})")]).unwrap_or_default();
        CliAnswer { lines: render_skill(&lexicon), notes, rc: 0 }
    }
}

fn guard_answer((rc, msg): (i32, String)) -> CliAnswer {
    let lines: Vec<String> = msg.split('\n').map(str::to_owned).collect();
    if rc == 0 {
        CliAnswer::out(0, lines)
    } else {
        CliAnswer { lines: Vec::new(), notes: lines, rc }
    }
}

fn cmd_rules(args: &[String]) -> CliAnswer {
    if let Some(guard) = guard_tail("fleet clarity rules", args, &["--json"], &[], USAGE_RULES) {
        return guard_answer(guard);
    }
    if args.iter().any(|a| a == "--json") {
        let rows: Vec<Value> = RULES
            .iter()
            .map(|r| json!({"id": r.id, "severity": r.severity, "source": r.source, "weak": r.weak, "guidance": r.guidance}))
            .collect();
        let doc = json!({"rules": rows, "not_checkable": NOT_CHECKABLE});
        return CliAnswer::out(0, vec![serde_json::to_string(&doc).unwrap_or_default()]);
    }
    let width = RULES.iter().map(|r| r.id.len()).max().unwrap_or(0);
    let mut lines: Vec<String> = RULES
        .iter()
        .map(|r| {
            let sev = format!("{}{}{}", r.severity, if r.weak { "/weak" } else { "" }, if r.owner_only { "/owner" } else { "" });
            format!("{:<width$}  {:<14} {:<8} {}", r.id, sev, r.source, r.guidance)
        })
        .collect();
    lines.push(format!("not checkable (stdlib-only, no POS): {}", NOT_CHECKABLE.join("; ")));
    CliAnswer::out(0, lines)
}

fn split_args(args: &[String], valued: &[&str]) -> (Vec<String>, Vec<String>) {
    let (mut tail, mut pos, mut i) = (Vec::new(), Vec::new(), 0);
    while i < args.len() {
        let a = &args[i];
        if valued.contains(&a.as_str()) {
            tail.push(a.clone());
            if let Some(next) = args.get(i + 1) {
                tail.push(next.clone());
            }
            i += 2;
            continue;
        }
        if a.starts_with("--") || a == "-h" { tail.push(a.clone()); } else { pos.push(a.clone()); }
        i += 1;
    }
    (tail, pos)
}

fn read_source(pos: &[String], stdin: Option<&str>, cwd: Option<&Path>) -> Result<(String, String), String> {
    if pos.len() > 1 {
        return Err(format!("one input at most (got {})", pos.len()));
    }
    if let Some(path) = pos.first().filter(|p| p.as_str() != "-") {
        let resolved = match cwd {
            Some(base) if !Path::new(path).is_absolute() => base.join(path),
            _ => PathBuf::from(path.as_str()),
        };
        let bytes = read_regular(&resolved).map_err(|e| format!("cannot read {path}: {e}"))?;
        let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n");
        return Ok((path.clone(), text));
    }
    match stdin {
        Some(s) if !s.trim().is_empty() => Ok(("<stdin>".into(), s.replace("\r\n", "\n").replace('\r', "\n"))),
        _ => Err(format!("no input: name a file, or pipe the text (usage: fleet {USAGE_CHECK})")),
    }
}

fn render_report_capped(
    name: &str,
    findings: &[Finding],
    n_words: usize,
    lexicon_n: usize,
    lexicon_error: Option<&str>,
    advise_cap: Option<usize>,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut shown_adv = 0usize;
    let mut omitted_adv = 0usize;
    for f in findings {
        if f.severity == "advisory" {
            if let Some(cap) = advise_cap {
                if shown_adv >= cap {
                    omitted_adv += 1;
                    continue;
                }
            }
            shown_adv += 1;
        }
        let tag = format!("{}{}{}", f.rule, if f.weak { " weak" } else { "" }, if f.severity == "advisory" { " advisory" } else { "" });
        lines.push(format!("{name}:{}: [{tag}] {}", f.line, f.message));
    }
    if omitted_adv > 0 {
        lines.push(format!("... and {omitted_adv} more clarity advisory finding(s) (clarity.advise_max)"));
    }
    let errors = findings.iter().filter(|f| f.severity == "error").count();
    let advis = findings.len() - errors;
    let per100 = if n_words > 0 { (errors as f64) * 100.0 / (n_words as f64) } else { 0.0 };
    let lex = match lexicon_error {
        Some(err) => format!("lexicon unavailable — the drift rule DID NOT RUN ({err})"),
        None => format!("lexicon: {lexicon_n} term{}", if lexicon_n == 1 { "" } else { "s" }),
    };
    lines.push(format!(
        "fleet clarity: {errors} violation{}, {advis} advisor{} in {n_words} words — {per100:.2} violations per 100 words ({lex})",
        if errors == 1 { "" } else { "s" },
        if advis == 1 { "y" } else { "ies" }
    ));
    lines
}

fn render_skill(lexicon: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = vec![
        "# clarity — the fleet write-time system".into(),
        String::new(),
        "The same table `fleet clarity check` enforces. Forked from ste-writing-skill.md (github.com/woosal1337/blog, ep01) and ASD-STE100; two rules are fleet's own (lexicon-drift, provenance).".into(),
        format!(
            "Modes: strict = instructions, verdicts, runbooks ({SENTENCE_MAX_STRICT}-word cap); descriptive = design posts, docs ({SENTENCE_MAX_DESCRIPTIVE}); owner = anything the OWNER reads ({SENTENCE_MAX_OWNER}, plus the register-gloss rules)."
        ),
        String::new(),
        "## Rules".into(),
    ];
    for r in &RULES {
        let label = format!(
            "{}{}{}{}",
            r.id,
            if r.weak { ", weak" } else { "" },
            if r.severity == "advisory" { ", advisory" } else { "" },
            if r.owner_only { ", owner mode only" } else { "" },
        );
        out.push(format!("- [{label}] {} ({})", r.guidance, r.source));
    }
    out.push(String::new());
    out.push("## Not checkable here (stdlib-only: no POS tagger)".into());
    for item in NOT_CHECKABLE {
        out.push(format!("- {item}"));
    }
    out.push("These need human judgment; the die does not pretend to them.".into());
    if !lexicon.is_empty() {
        out.push(String::new());
        out.push("## The lexicon (one name for one thing)".into());
        for (term, def) in lexicon {
            let head: String = def.split('\n').next().unwrap_or("").chars().take(120).collect();
            out.push(format!("- {term}: {head}"));
        }
    }
    out
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn boundary(s: &[char], pos: usize) -> bool {
    (pos > 0 && is_word(s[pos - 1])) != (pos < s.len() && is_word(s[pos]))
}

fn ci(c: char, p: char) -> bool {
    c == p || (c.is_ascii() && c.to_ascii_lowercase() == p) || matches!((p, c), ('i', '\u{130}' | '\u{131}') | ('s', '\u{17f}') | ('k', '\u{212a}'))
}

fn ci_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c, '\u{130}' | '\u{131}' | '\u{17f}' | '\u{212a}')
}

fn ci_at(s: &[char], at: usize, lit: &str) -> bool {
    for (i, p) in (at..).zip(lit.chars()) {
        let Some(&c) = s.get(i) else { return false };
        if (p == '\0' && c == '\n') || (p != '\0' && !ci(c, p)) {
            return false;
        }
    }
    true
}

fn word_alt(s: &[char], alts: &[&str]) -> bool {
    (0..s.len()).any(|p| boundary(s, p) && alts.iter().any(|a| ci_at(s, p, a) && boundary(s, p + a.chars().count())))
}

fn clip(s: &str) -> String {
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= 90 { joined } else { format!("{}...", joined.chars().take(90).collect::<String>()) }
}

fn casefold(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\u{df}' | '\u{1e9e}' => out.push_str("ss"),
            '\u{17f}' => out.push('s'),
            '\u{fb00}' => out.push_str("ff"),
            '\u{fb01}' => out.push_str("fi"),
            '\u{fb02}' => out.push_str("fl"),
            '\u{fb03}' => out.push_str("ffi"),
            '\u{fb04}' => out.push_str("ffl"),
            '\u{fb05}' | '\u{fb06}' => out.push_str("st"),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

fn norm_gloss(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    casefold(&joined).trim_matches([' ', '.', ',', ';', ':', '!', '?']).to_owned()
}

fn strip_code(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let (n, mut mid, mut i) = (c.len(), Vec::with_capacity(c.len()), 0);
    let fence = |k: usize| k + 3 <= n && c[k] == '`' && c[k + 1] == '`' && c[k + 2] == '`';
    while i < n {
        if fence(i) {
            let end = (i + 3..n).find(|&j| fence(j)).map_or(n, |j| j + 3);
            mid.extend(c[i..end].iter().filter(|&&x| x == '\n'));
            i = end;
        } else {
            mid.push(c[i]);
            i += 1;
        }
    }
    let (mut out, mut i) = (String::with_capacity(mid.len()), 0);
    while i < mid.len() {
        if let Some(j) = (mid[i] == '`').then(|| (i + 1..mid.len()).find(|&j| mid[j] == '`')).flatten() {
            out.push(' ');
            i = j + 1;
            continue;
        }
        out.push(mid[i]);
        i += 1;
    }
    out
}

fn heading_head(s: &[char]) -> Option<usize> {
    let mut i = s.iter().take_while(|c| c.is_whitespace()).count();
    let hashes = i;
    while i < s.len() && s[i] == '#' && i - hashes < 6 { i += 1; }
    if i == hashes { return None; }
    while i < s.len() && s[i].is_whitespace() { i += 1; }
    Some(i)
}

fn list_head(s: &[char]) -> Option<usize> {
    let mut i = s.iter().take_while(|c| c.is_whitespace()).count();
    match s.get(i) {
        Some('-' | '*' | '+') => i += 1,
        Some(&d) if d.is_numeric() => {
            while i < s.len() && s[i].is_numeric() { i += 1; }
            if !matches!(s.get(i), Some('.' | ')')) { return None; }
            i += 1;
        }
        _ => return None,
    }
    let start = i;
    while i < s.len() && s[i].is_whitespace() { i += 1; }
    (i > start).then_some(i)
}

fn sent_split(j: &[char]) -> Vec<(usize, Vec<char>)> {
    let (mut out, mut start, mut i) = (Vec::new(), 0, 0);
    while i < j.len() {
        if j[i].is_whitespace() && i > 0 && matches!(j[i - 1], '.' | '!' | '?' | ':') {
            let mut e = i;
            while e < j.len() && j[e].is_whitespace() { e += 1; }
            if e < j.len() && (j[e].is_ascii_uppercase() || j[e].is_ascii_digit() || matches!(j[e], '"' | '\'' | '-' | '(')) {
                out.push((start, j[start..i].to_vec()));
                start = e;
            }
            i = e;
            continue;
        }
        i += 1;
    }
    out.push((start, j[start..].to_vec()));
    out
}

fn parse(text: &str) -> Vec<Para> {
    let stripped = strip_code(text);
    let (mut paras, mut cur, mut seg): (Vec<Para>, Vec<Seg>, Option<Seg>) = (Vec::new(), Vec::new(), None);
    let close_para = |cur: &mut Vec<Seg>, seg: &mut Option<Seg>, paras: &mut Vec<Para>| {
        if let Some(s) = seg.take().filter(|s| !s.is_empty()) { cur.push(s); }
        let mut para = Vec::new();
        for pieces in cur.drain(..) {
            let (mut marks, mut joined, mut off) = (Vec::new(), Vec::new(), 0);
            for (k, (line, piece)) in pieces.iter().enumerate() {
                marks.push((off, *line));
                if k > 0 { joined.push(' '); }
                joined.extend_from_slice(piece);
                off += piece.len() + 1;
            }
            for (start, piece) in sent_split(&joined) {
                let lead = piece.iter().take_while(|c| c.is_whitespace()).count();
                let s = piece.iter().collect::<String>().trim().to_owned();
                if s.is_empty() { continue; }
                let at = start + lead;
                let line = marks.iter().filter(|(o, _)| *o <= at).map(|(_, l)| *l).max().unwrap_or(0);
                para.push((line, s));
            }
        }
        if !para.is_empty() { paras.push(para); }
    };
    for (idx, raw) in stripped.split('\n').enumerate() {
        let line: Vec<char> = raw.trim().chars().collect();
        if line.is_empty() {
            close_para(&mut cur, &mut seg, &mut paras);
            continue;
        }
        let h = heading_head(&line);
        let heading = h.is_some();
        let item = list_head(&line).is_some();
        let after = &line[h.unwrap_or(0)..];
        let body = after[list_head(after).unwrap_or(0)..].to_vec();
        if body.is_empty() { continue; }
        if heading {
            if let Some(s) = seg.take() { cur.push(s); }
            cur.push(vec![(idx + 1, body)]);
        } else if item || seg.is_none() {
            if let Some(s) = seg.take() { cur.push(s); }
            seg = Some(vec![(idx + 1, body)]);
        } else if let Some(s) = seg.as_mut() {
            s.push((idx + 1, body));
        }
    }
    close_para(&mut cur, &mut seg, &mut paras);
    paras
}

fn words(s: &str) -> Vec<String> {
    let (c, mut out, mut i) = (s.chars().collect::<Vec<_>>(), Vec::new(), 0);
    while i < c.len() {
        if c[i].is_ascii_alphanumeric() {
            let st = i;
            i += 1;
            while i < c.len() && (c[i].is_ascii_alphanumeric() || matches!(c[i], '\'' | '-' | '/')) { i += 1; }
            out.push(c[st..i].iter().collect());
        } else {
            i += 1;
        }
    }
    out
}

fn word_count(text: &str) -> usize {
    parse(text).iter().flatten().map(|(_, s)| words(s).len()).sum()
}

fn merged_boundary(sentence: &str) -> Option<String> {
    let (c, mut p) = (sentence.chars().collect::<Vec<_>>(), 0);
    let head = |x: char| x.is_ascii_alphanumeric() || matches!(x, '\'' | '-' | '.');
    let tailc = |x: char| x.is_ascii_alphanumeric() || matches!(x, '\'' | '-');
    while p < c.len() {
        let mut found = None;
        let mut k = p;
        while k < c.len() {
            if matches!(c[k], '.' | '!' | '?') {
                let mut e = k + 1;
                while e < c.len() && c[e].is_whitespace() { e += 1; }
                if e > k + 1 && e < c.len() && c[e].is_ascii_lowercase() {
                    let mut f = e + 1;
                    while f < c.len() && tailc(c[f]) { f += 1; }
                    found = Some((k, e, f));
                    break;
                }
            }
            if !head(c[k]) { break; }
            k += 1;
        }
        let Some((at, ws, we)) = found else { p += 1; continue; };
        let p0 = p;
        p = we;
        if at > 0 && c[at - 1] == '.' { continue; }
        let left = c[p0..at].iter().collect::<String>().trim_end_matches('.').to_ascii_lowercase();
        if left.contains('.') || ABBREV.contains(&left.as_str()) || (left.len() == 1 && left.chars().all(|x| x.is_ascii_alphabetic())) {
            continue;
        }
        return Some(c[ws..we].iter().collect());
    }
    None
}

fn bare_term(low: &[char], term: &str, alnum: bool) -> bool {
    let t: Vec<char> = term.chars().collect();
    let guard = |x: char| if alnum { x.is_ascii_lowercase() || x.is_ascii_digit() } else { x.is_ascii_lowercase() };
    t.len() <= low.len()
        && (0..=low.len() - t.len()).any(|i| {
            low[i..i + t.len()] == t[..]
                && !(i > 0 && guard(low[i - 1]))
                && !low.get(i + t.len()).is_some_and(|&x| guard(x))
        })
}

fn term_variants(term: &str) -> Vec<String> {
    let parts: Vec<&str> = term.split(|c: char| c == '-' || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 { return Vec::new(); }
    let mut forms: BTreeSet<String> = [parts.join(" "), parts.join("-"), parts.concat()].into_iter().collect();
    forms.remove(term);
    forms.into_iter().filter(|f| !DRIFT_EXEMPT.contains(&f.as_str())).collect()
}

fn check_contractions(s: &str) -> Vec<String> {
    let (c, mut out, mut p) = (s.chars().collect::<Vec<_>>(), Vec::new(), 0);
    let apos = |x: char| x == '\'' || x == '\u{2019}';
    while p < c.len() {
        let mut end = None;
        if is_word(c[p]) && boundary(&c, p) {
            let mut q = p;
            while q < c.len() && is_word(c[q]) { q += 1; }
            if q < c.len() && apos(c[q]) {
                for suf in ["t", "re", "ve", "ll", "d", "m"] {
                    let e = q + 1 + suf.len();
                    if ci_at(&c, q + 1, suf) && boundary(&c, e) { end = Some(e); break; }
                }
            }
            if end.is_none() {
                for stem in PRONOUN_S {
                    let a = p + stem.len();
                    if ci_at(&c, p, stem) && a + 1 < c.len() && apos(c[a]) && ci(c[a + 1], 's') && boundary(&c, a + 2) {
                        end = Some(a + 2);
                        break;
                    }
                }
            }
        }
        if let Some(e) = end { out.push(c[p..e].iter().collect()); p = e; } else { p += 1; }
    }
    out
}

fn chains_imperative(s: &str) -> bool {
    let (c, mut p) = (s.chars().collect::<Vec<_>>(), 0);
    let try_at = |q: usize| -> Option<(usize, String)> {
        let mut i = q;
        while i < c.len() && c[i].is_whitespace() { i += 1; }
        if i == q { return None; }
        let after = if ci_at(&c, i, "and") { i + 3 } else if ci_at(&c, i, "then") { i + 4 } else { return None };
        let mut j = after;
        while j < c.len() && c[j].is_whitespace() { j += 1; }
        if j == after { return None; }
        let mut e = j;
        while e < c.len() && ci_letter(c[e]) { e += 1; }
        (e > j).then(|| (e, c[j..e].iter().collect()))
    };
    while p < c.len() {
        let hit = if matches!(c[p], ',' | ';') { try_at(p + 1) } else { None }.or_else(|| try_at(p));
        match hit {
            Some((e, g)) => {
                if IMPERATIVES.contains(&g.to_lowercase().as_str()) { return true; }
                p = e;
            }
            None => p += 1,
        }
    }
    false
}

fn quant_ratio_range(c: &[char]) -> bool {
    let n = c.len();
    let quant = (0..n).any(|p| {
        if !c[p].is_numeric() || !boundary(c, p) { return false; }
        let mut i = p + 1;
        while i < n && (c[i].is_numeric() || matches!(c[i], ',' | '.')) { i += 1; }
        while i < n && c[i].is_whitespace() { i += 1; }
        QUANT_UNITS.iter().any(|u| ci_at(c, i, u) && !c.get(i + u.chars().count()).is_some_and(|&x| ci_letter(x)))
    });
    let ratio = (0..n).any(|p| {
        if !c[p].is_numeric() || !boundary(c, p) { return false; }
        let mut i = p;
        while i < n && c[i].is_numeric() { i += 1; }
        while i < n && c[i].is_whitespace() { i += 1; }
        if c.get(i) == Some(&'/') { i += 1; } else if c.get(i) == Some(&'o') && c.get(i + 1) == Some(&'f') { i += 2; } else { return false; }
        while i < n && c[i].is_whitespace() { i += 1; }
        let st = i;
        while i < n && c[i].is_numeric() { i += 1; }
        i > st && boundary(c, i)
    });
    let range = (0..n).any(|p| {
        if !boundary(c, p) || !ci_at(c, p, "from") { return false; }
        let mut i = p + 4;
        while i < n && c[i].is_whitespace() { i += 1; }
        if i == p + 4 || i >= n || !c[i].is_numeric() { return false; }
        i += 1;
        while i < n && (c[i].is_numeric() || matches!(c[i], ',' | '.')) { i += 1; }
        let j0 = i;
        while i < n && c[i].is_whitespace() { i += 1; }
        if i == j0 || !ci_at(c, i, "to") { return false; }
        let k0 = i + 2;
        i = k0;
        while i < n && c[i].is_whitespace() { i += 1; }
        if i == k0 || i >= n || !c[i].is_numeric() { return false; }
        let st = i;
        i += 1;
        while i < n && (c[i].is_numeric() || matches!(c[i], ',' | '.')) { i += 1; }
        (st + 1..=i).any(|e| boundary(c, e))
    });
    quant || ratio || range
}

fn speakable(text: &str) -> String {
    let (mut c, mut spans, mut p) = (text.chars().collect::<Vec<_>>(), Vec::new(), 0);
    let n = c.len();
    while p < n {
        let end = match c[p] {
            '"' => (p + 1..n).find(|&j| c[j] == '"').map(|j| j + 1),
            '\u{2018}' => (p + 1..n).find(|&j| c[j] == '\u{2019}').map(|j| j + 1),
            '\u{201c}' => (p + 1..n).find(|&j| c[j] == '\u{201d}').map(|j| j + 1),
            '`' => {
                let mut r = p;
                while r < n && c[r] == '`' { r += 1; }
                let k = r - p;
                (r..n.saturating_sub(k - 1))
                    .find(|&q| c[q..q + k].iter().all(|&x| x == '`'))
                    .and_then(|q| (c.get(q + k) != Some(&'`')).then_some(q + k))
            }
            _ => None,
        }
        .or_else(|| {
            if p > 0 && c[p - 1] != '\n' { return None; }
            let mut i = p;
            while i < n && matches!(c[i], ' ' | '\t') { i += 1; }
            if c.get(i) != Some(&'>') { return None; }
            while i < n && c[i] != '\n' { i += 1; }
            Some(i)
        });
        if let Some(e) = end { spans.push((p, e)); p = e; } else { p += 1; }
    }
    for (a, b) in spans {
        for x in &mut c[a..b] {
            if *x != '\n' { *x = ' '; }
        }
    }
    c.into_iter().collect()
}

fn eq_slice(s: &[char], at: usize, tok: &[char], ignore_case: bool) -> bool {
    at + tok.len() <= s.len()
        && s[at..at + tok.len()].iter().zip(tok).all(|(&a, &b)| a == b || (ignore_case && a.to_lowercase().eq(b.to_lowercase())))
}

fn token_starts(s: &[char], tok: &[char], wordlike: bool, ignore_case: bool, hyphen: bool) -> Vec<usize> {
    let blocked = |x: Option<&char>| x.is_some_and(|&c| if hyphen { is_word(c) || c == '-' } else { c.is_ascii_alphanumeric() || c == '_' });
    let (mut out, mut i) = (Vec::new(), 0);
    while i + tok.len() <= s.len() {
        let prev = i.checked_sub(1).and_then(|k| s.get(k));
        if eq_slice(s, i, tok, ignore_case) && (!wordlike || (!blocked(prev) && !blocked(s.get(i + tok.len())))) {
            out.push(i);
            i += tok.len();
        } else {
            i += 1;
        }
    }
    out
}

fn glossed_heads(s: &[char], tok: &[char], ignore_case: bool) -> Vec<(usize, String)> {
    let (n, mut out, mut i) = (s.len(), Vec::new(), 0);
    while i + tok.len() <= n {
        let mut hit = None;
        if eq_slice(s, i, tok, ignore_case) {
            let mut j = i + tok.len();
            while j < n && s[j].is_whitespace() { j += 1; }
            if j < n && s[j] == '(' {
                let mut k = j + 1;
                while k < n {
                    match s[k] {
                        ')' => { hit = Some((k + 1, s[j + 1..k].iter().collect())); break; }
                        '(' => {
                            let mut m = k + 1;
                            while m < n && s[m] != '(' && s[m] != ')' { m += 1; }
                            if m < n && s[m] == ')' { k = m + 1; } else { break; }
                        }
                        _ => k += 1,
                    }
                }
            }
        }
        if let Some((e, g)) = hit { out.push((i, g)); i = e; } else { i += 1; }
    }
    out
}

struct GlossSpec<'a> {
    token: &'a str,
    wordlike: bool,
    display_want: &'a str,
    wants: Vec<String>,
}

fn check_gloss_specs(
    owner_doc: &[Para],
    specs: &[GlossSpec<'_>],
    ignore_case: bool,
    kind: &str,
    authority: &str,
) -> Vec<(usize, String)> {
    struct Seen {
        spec_idx: usize,
        line: usize,
        first_bare: Option<(usize, usize)>,
        first_good: Option<(usize, usize)>,
        good_n: usize,
        bad: Option<(usize, String)>,
    }
    let mut seen: Vec<Seen> = Vec::new();
    let mut order = 0usize;
    for para in owner_doc {
        for (line, sent) in para {
            order += 1;
            let s: Vec<char> = sent.chars().collect();
            for (spec_idx, spec) in specs.iter().enumerate() {
                let t: Vec<char> = spec.token.chars().collect();
                let occs = token_starts(&s, &t, spec.wordlike, ignore_case, ignore_case);
                if occs.is_empty() { continue; }
                let idx = seen.iter().position(|x| x.spec_idx == spec_idx).unwrap_or_else(|| {
                    seen.push(Seen { spec_idx, line: *line, first_bare: None, first_good: None, good_n: 0, bad: None });
                    seen.len() - 1
                });
                let heads = glossed_heads(&s, &t, ignore_case);
                let entry = &mut seen[idx];
                for occ in occs {
                    let at = (order, occ);
                    if let Some((_, got)) = heads.iter().find(|(st, _)| *st == occ) {
                        let got_norm = norm_gloss(got);
                        if spec.wants.contains(&got_norm) {
                            entry.good_n += 1;
                            if entry.first_good.is_none_or(|g| at < g) { entry.first_good = Some(at); }
                        } else if entry.bad.is_none() {
                            entry.bad = Some((*line, got.clone()));
                        }
                    } else if entry.first_bare.is_none_or(|b| at < b) {
                        entry.first_bare = Some(at);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for e in &seen {
        let tok = specs[e.spec_idx].token;
        let want = specs[e.spec_idx].display_want;
        if let Some((bline, got)) = &e.bad {
            out.push((*bline, format!("{kind} '{tok}' is glossed WRONG: the {authority} says {}, not {}", repr(want), repr(got.trim()))));
        } else if e.first_good.is_none() {
            out.push((e.line, format!("{kind} '{tok}' reaches the owner unglossed — write '{tok} ({want})' once, then use it bare")));
        } else if e.first_bare.is_some() && e.first_bare < e.first_good {
            out.push((e.line, format!("{kind} '{tok}' is used bare BEFORE it is glossed — the first reader meets it undefined; gloss it at its first appearance")));
        } else if e.good_n > 1 {
            out.push((e.line, format!("{kind} '{tok}' is glossed {} times — gloss once per artifact, not per sentence", e.good_n)));
        }
    }
    out.sort();
    out
}

fn check_text_with_limits(
    text: &str,
    mode: Mode,
    lexicon: &BTreeMap<String, String>,
    knobs: &ClarityKnobs,
) -> Vec<Finding> {
    let doc = parse(text);
    let mut out = Vec::new();
    let mut push = |rule: &'static str, severity: &'static str, weak: bool, line: usize, message: String| {
        out.push(Finding { rule, severity, weak, line, message });
    };
    let drift_pats: Vec<(&str, String)> = lexicon
        .keys()
        .flat_map(|term| {
            let mut alts = term_variants(term);
            if let Some((_, syns)) = DRIFT_SYNONYMS.iter().find(|(k, _)| *k == term.as_str()) {
                alts.extend(syns.iter().filter(|s| s.to_lowercase() != *term).map(|s| (*s).to_owned()));
            }
            alts.into_iter().map(move |alt| (term.as_str(), alt))
        })
        .collect();
    let para_max = knobs.paragraph_max_sentences;
    for para in &doc {
        if para.len() > para_max {
            push("paragraph-length", "error", false, para[0].0, format!("paragraph has {} sentences (max {para_max})", para.len()));
        }
        let para_chars: Vec<char> = para.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>().join(" ").chars().collect();
        let has_tier = word_alt(&para_chars, TIERS);
        for (line, s) in para {
            let toks = words(s);
            let limit = match mode {
                Mode::Owner => knobs.owner_sentence_max,
                _ => mode.sentence_max(),
            };
            if toks.len() > limit {
                let base = format!("{} words (max {limit} in {} mode): {}", toks.len(), mode.name(), clip(s));
                let msg = match merged_boundary(s) {
                    Some(word) => format!("{base} — COUNTED AS ONE SENTENCE: a sentence must open with a capital, so the break before '{word}' is invisible here and this is the SUM of two. Capitalise it or reword."),
                    None => base,
                };
                push("sentence-length", "error", false, *line, msg);
            }
            if s.contains(';') {
                push("no-semicolon", "error", false, *line, format!("semicolon — write two sentences: {}", clip(s)));
            }
            for m in check_contractions(s) {
                push("no-contraction", "error", false, *line, format!("contraction '{m}' — write the words out"));
            }
            if toks.first().is_some_and(|w| IMPERATIVES.contains(&w.to_lowercase().as_str())) && chains_imperative(s) {
                push("one-instruction", "advisory", false, *line, format!("may chain more than one instruction (approximate): {}", clip(s)));
            }
            let low: Vec<char> = s.to_lowercase().chars().collect();
            for term in HEDGE_TERMS {
                if bare_term(&low, term, false) {
                    push("hedge-term", "error", true, *line, format!("hedge/marketing term '{term}': {}", clip(s)));
                }
            }
            for term in VAGUE_QUANTIFIERS {
                if bare_term(&low, term, false) {
                    push("vague-quantifier", "error", false, *line, format!("vague quantifier '{term}' — say the number: {}", clip(s)));
                }
            }
            for (term, alt) in &drift_pats {
                if bare_term(&low, &alt.to_lowercase(), true) {
                    push("lexicon-drift", "error", false, *line, format!("'{alt}' drifts from lexicon term '{term}' — one name for one thing: {}", clip(s)));
                }
            }
            if !has_tier && !s.ends_with('?') {
                let sc: Vec<char> = s.chars().collect();
                if !word_alt(&sc, NORMATIVE) && (quant_ratio_range(&sc) || word_alt(&sc, VERDICTS)) {
                    push("provenance", "error", false, *line, format!("load-bearing claim carries no provenance tier (MEASURED / TRACED / INFERRED): {}", clip(s)));
                }
            }
        }
    }
    if mode == Mode::Owner {
        let owner_doc = parse(&speakable(text));
        let dense_specs: Vec<GlossSpec<'_>> = DENSE
            .iter()
            .map(|&(tok, wl, g)| GlossSpec { token: tok, wordlike: wl, display_want: g, wants: vec![norm_gloss(g)] })
            .collect();
        for (line, msg) in check_gloss_specs(&owner_doc, &dense_specs, false, "register symbol", "register") {
            push("gloss-once", "error", false, line, msg);
        }
        if !lexicon.is_empty() {
            let lex_specs: Vec<GlossSpec<'_>> = lexicon
                .iter()
                .map(|(term, stmt)| {
                    let wordlike = term.chars().next().is_some_and(char::is_alphanumeric)
                        && term.chars().next_back().is_some_and(char::is_alphanumeric);
                    let first = stmt.split_once(". ").map_or(stmt.as_str(), |(a, _)| a);
                    GlossSpec {
                        token: term.as_str(),
                        wordlike,
                        display_want: if stmt.is_empty() { "its definition" } else { stmt.as_str() },
                        wants: vec![norm_gloss(stmt), norm_gloss(first)],
                    }
                })
                .collect();
            for (line, msg) in check_gloss_specs(&owner_doc, &lex_specs, true, "lexicon term", "lexicon") {
                push("lexicon-gloss", "error", false, line, msg);
            }
        }
        if let Some((line, s)) = owner_doc.first().and_then(|p| p.first()) {
            let first = s.trim().trim_start_matches(['*', '-', '#', ' ']).to_lowercase();
            if let Some(&verb) = MECHANISM_OPENERS.iter().find(|&&v| first.starts_with(v)) {
                push("mechanism-first", "advisory", false, *line, format!("opens on mechanism ('{verb}') — lead with what changed FOR THE READER, then how: {}", clip(s)));
            }
        }
    }
    out.sort_by_key(|a| (a.line, a.rule));
    out
}

#[cfg(test)]
mod clarity_settings_tests {
    use super::*;

    #[test]
    fn clarity_verb_honours_sentence_paragraph_advise_max_and_advise_off() {
        let dir = std::env::temp_dir().join(format!("g5-clarity-knobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({
                "clarity.owner_sentence_max": 5,
                "clarity.paragraph_max_sentences": 2,
                "clarity.advise_max": 1,
                "clarity.advise_off": []
            }).to_string(),
        ).unwrap();
        let duty = Clarity::new(&dir);
        let text = "Run step one and check it. Run step two and verify it. One two three four five six.";
        let ans = duty.serve(&["check".into(), "--owner".into(), "--no-store".into()], Some(text), None);
        assert_eq!(ans.rc, 1, "{ans:?}");
        let joined = ans.lines.join("\n");
        assert!(joined.contains("max 5 in owner mode"), "{joined}");
        assert!(joined.contains("max 2"), "{joined}");
        assert!(joined.contains("clarity.advise_max"), "{joined}");

        // Silencing with clarity.advise_off=["all"] clears owner-mode findings
        std::fs::write(
            dir.join("settings.json"),
            json!({
                "clarity.owner_sentence_max": 5,
                "clarity.paragraph_max_sentences": 2,
                "clarity.advise_max": 1,
                "clarity.advise_off": ["all"]
            }).to_string(),
        ).unwrap();
        let off = duty.serve(&["check".into(), "--owner".into(), "--no-store".into()], Some(text), None);
        assert_eq!(off.rc, 0, "{off:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
