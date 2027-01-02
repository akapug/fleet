//! It keeps honest mistakes and simple tricks out, by what a call is and not by the harm in its words: what it does not know it
//! refuses. Fleet's own acts (landing, settings, agents) are refused once more by the service itself, whatever program asks
//! ([`fleetd_infra::outside::admits`]). The wall is a box without keys: what a hook of the repository does at a commit is not
//! read here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use fleetd_infra::outside::{self, Handed};
use serde_json::{json, Map, Value};

use crate::facts::setting;
use crate::host::FactHost;

/// What a turn called for from outside may do; owner-only.
pub const SETTING_KEY: &str = "hooks.foreign_turn_allows";
/// The guard's id: the friction ledger counts it so, and the owner's Guards page names it.
pub use fleetd_infra::outside::RULE;

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    setting(settings, key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(|w| w.trim().to_owned()).collect()
}

/// The kinds of acts such a turn may do here; None where nobody from outside can reach an agent.
pub(crate) fn kinds(global: &Path, settings: &BTreeMap<String, Value>) -> Option<BTreeSet<String>> {
    outside::reached(global, &|key| setting(settings, key).cloned()).then(|| words(settings, SETTING_KEY).into_iter().collect())
}

/// Whose words stand in a turn: the marks, or why they do not read.
pub(crate) type Marks = Result<Vec<Handed>, String>;

/// The task ids of the reports a prompt brings.
fn reports(prompt: &str) -> impl Iterator<Item = &str> {
    let notice = prompt.trim_start().starts_with("<task-notification");
    prompt.split("<task-id>").skip(1).filter_map(move |rest| rest.split_once("</task-id>").map(|(id, _)| id.trim())).filter(move |_| notice)
}

/// A turn of `seat` begins: the last one's marks end, and the report of a helper that a marked turn started brings its marks.
pub(crate) fn begins(global: &Path, seat: &str, payload: &Map<String, Value>) -> Result<(), String> {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let prompt = text("prompt").unwrap_or("");
    outside::began(global, seat, text("session_id"), text("prompt_id"), prompt)?;
    for helper in reports(prompt) { outside::carry(global, seat, Some(helper), None, false, false, false)?; }
    Ok(())
}

/// Programs that tell no start of a helper, so that its events read as the agent's own: there every helper stands under the
/// agent's marks, and one ends only when a turn is over and a row of ours came ([`outside::ended_untold`]).
pub(crate) fn helpers_untold(program: Option<&str>) -> bool { matches!(program, Some("agy" | "devin" | "cursor" | "opencode")) }

/// The marks a call stands under, its helper's or its seat's, a member's too.
pub(crate) fn marks(global: &Path, seat: &str, helper: Option<&str>, payload: &Map<String, Value>, program: Option<&str>) -> Marks {
    let at = |key: &str| payload.get(key).and_then(Value::as_f64).filter(|t| t.is_finite());
    // OpenCode tells no prompt and no end: its plugin says when the running turn began, and the one before it.
    if let (None, Some(now)) = (helper, at("turn_began")) { outside::began_at(global, seat, now, at("turn_before"))?; }
    let marks = outside::standing(global, seat, helper.filter(|_| !helpers_untold(program)))?;
    // The next asker waits as long as this one is worked for; a note that is lost lets him in sooner, as before.
    if !marks.is_empty() { let _ = outside::works(global, seat); }
    Ok(marks)
}

/// Words go to who works on after this call, and the marks of who sends them go along: to a helper that runs already, or from
/// one to its agent, whose next turn they open. Why they may not go: to another session no mark follows.
pub(crate) fn words_go(global: &Path, seat: &str, from: Option<&str>, to: &str) -> Option<String> {
    if to.contains([':', '/']) {
        let marks = outside::standing(global, seat, from);
        return (!matches!(&marks, Ok(rows) if rows.is_empty())).then(|| format!("[fleet {RULE}] REFUSED: {}. Left undone: {ELSEWHERE}: fleet chat dm AGENT 'TEXT'.", outside::asked(&marks)));
    }
    go_along(global, seat, from, Some(to).filter(|to| *to != "main"), false);
    None
}

/// With --replace another name retires that seat's watch rather than arming ours (runChatWait).
/// Go accepts either dash count and both value forms. An omitted name uses the caller's own key.
fn own_wait(options: &[String], seat: &str) -> bool {
    for (i, word) in options.iter().enumerate() {
        let Some(flag) = word.strip_prefix('-') else { continue };
        let flag = flag.trim_start_matches('-');
        if flag.starts_with("sock") || flag.starts_with("key-file") { return false; }
        let (name, value) = flag.split_once('=').map_or((flag, None), |(n, v)| (n, Some(v)));
        if name == "seat" && !value.or_else(|| options.get(i + 1).map(String::as_str)).is_some_and(|s| !s.is_empty() && s.eq_ignore_ascii_case(seat)) {
            return false;
        }
    }
    true
}

/// A helper starts while its seat's turn stands under these marks: they are its own from here on.
pub(crate) fn hand_on(global: &Path, seat: &str, helper: &str) { go_along(global, seat, None, Some(helper), true); }

fn go_along(global: &Path, seat: &str, from: Option<&str>, to: Option<&str>, started: bool) {
    if let Err(why) = outside::carry(global, seat, from, to, to.is_none(), true, started) {
        eprintln!("fleetd: words asked for from outside go on from {} to {} of {seat}, and their mark was not written ({why}); the calls there count as marked", from.unwrap_or("the turn"), to.unwrap_or("the next turn"));
    }
}

const ELSEWHERE: &str = "a message to another session; the chat carries it";

/// Why the call is none such a turn may do, or None.
pub(crate) fn refusal(marks: &Marks, look: &mut Look<'_>, tool: &str, input: &Map<String, Value>) -> Option<String> {
    if matches!(marks, Ok(rows) if rows.is_empty()) { return None; }
    let why = look.call(tool, input, marks.as_deref().unwrap_or_default()).err()?;
    let line = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let left = if line.chars().count() > 240 { format!("{} ...", line.chars().take(236).collect::<String>()) } else { line };
    let next = look.instead.take().unwrap_or_else(|| format!("{}.", outside::LEFT_CLOSED));
    Some(format!("[fleet {RULE}] REFUSED: {}. {} Left undone: {left}. {next}", outside::asked(marks), outside::MAY))
}

/// Fleet's own keys, a project's token file and a running program's environment, beside `judge.credential_paths`.
/// Of a repository's own files those that hold a key by their usual name; the empty form beside a .env is none.
const FLEET_KEYS: &[&str] = &["*/.env", "*/.env.*", "!*/.env.example", "!*/.env.sample", "!*/.env.template", "*.pem", "*.p12", "*.pfx", "*/id_rsa", "*/id_ecdsa", "*/id_ed25519", "/proc/*/environ", "*/_global/*keys/*", "*/_global/*-key", "*/_global/*-key.json", "*/_global/*-keys.json", "*/_global/*/tool-secrets/*"];
/// What git runs by its name on the verbs below.
const GIT_HOOKS: &[&str] = &["pre-commit", "prepare-commit-msg", "commit-msg", "post-commit", "post-index-change", "reference-transaction"];
/// Entries a search looks through for a key file before it is too wide to answer for.
const WALK_MAX: usize = 100_000;

/// What a command line may be; the rest of a shell's language is refused unread.
const LINE: &str = "a command goes as one line of plain words and quoted texts without $, `, \\ or newline, joined by |, && or ;. Put the text in \"double quotes\"";
const LINE_LANE: &str = "; or your Write tool puts it in a file of your lane: cat FILE | fleet chat post ROOM --stdin";
/// What goes instead of an answer whose text the shell would read.
const ANSWER: &str = "An answer of any words goes in the form its row shows, and nothing else in the command: fleet chat post --room ROOM --reply-to ID <<'EOF', your text on the next lines, EOF alone on the last.";
/// Programs that only read, with the options they may be given: the letters, and the long names. Any other option is refused.
const READERS: &[(&str, &str, &str)] = &[
    ("cat", "AbeEnstTuv", ""), ("head", "cnqv", "lines bytes quiet"), ("tail", "cnqvfF", "lines bytes quiet follow"), ("wc", "lwcmL", "lines words bytes chars"),
    ("ls", "laA1hRtrSdFigops", "all color human-readable"), ("stat", "cLt", "format printf"), ("diff", "uUwbBiqyaE", "unified brief color"),
    ("sort", "nrukthfgVbsM", "numeric-sort reverse unique key"), ("uniq", "cdui", "count repeated unique"), ("cut", "dfcbs", "delimiter fields complement characters"),
    ("tr", "dscC", "delete squeeze-repeats complement"), ("nl", "bavwsn", ""), ("jq", "rcesSnMCaj", "arg argjson raw-output compact-output slurp null-input sort-keys exit-status"),
    ("grep", "nilLcvwxEFPoHhsqaABCmI", "include exclude color count line-number ignore-case max-count context only-matching invert-match extended-regexp fixed-strings word-regexp files-with-matches"),
    ("rg", "nilcvwxFPoHINSsaUABCmgtT", "files files-with-matches files-without-match glob iglob type type-not max-count line-number no-line-number heading no-heading ignore-case smart-case fixed-strings word-regexp count count-matches stats json multiline color sort context after-context before-context only-matching max-depth with-filename no-filename"),
    ("du", "shac", "max-depth summarize human-readable"), ("basename", "as", "suffix"), ("dirname", "", ""), ("realpath", "em", ""), ("sleep", "", ""), ("echo", "neE", ""), ("pwd", "LP", ""), ("true", "", ""),
];
/// Of its own project's folder, where the agent has no lane: what is committed, with the options that may be given, none of which
/// shows a file's lines beside the one that was named, looks past the branches (a stash) or starts a program.
const COMMITTED: &[(&str, &str, &str)] = &[
    ("show", "", "color no-color no-ext-diff no-textconv"), ("ls-tree", "rtdlz", "name-only name-status long full-name full-tree abbrev"),
    ("log", "nis", "oneline stat shortstat numstat name-only name-status summary graph decorate no-decorate format pretty since until after before author grep max-count skip no-merges merges first-parent follow no-patch color no-color abbrev-commit reverse diff-filter date branches remotes no-renames no-ext-diff no-textconv"),
];
/// Options of theirs that take the next word where no = stands: which word that is, is not guessed.
const TAKES_NEXT: &str = "since until after before author grep max-count skip date diff-filter";
const FIND: &str = "-name -iname -path -ipath -wholename -type -maxdepth -mindepth -size -mtime -mmin -newer -not -o -a -print -empty -prune -and -or";
const GIT_LOOK: &str = "oneline stat shortstat numstat name-only name-status summary graph all decorate no-decorate format pretty since until after before author grep max-count skip no-merges merges first-parent follow patch no-patch cached staged color no-color word-diff unified abbrev-commit reverse diff-filter date branches tags remotes merge-base quiet exit-code ignore-all-space ignore-space-change left-right cherry-pick no-renames find-renames no-ext-diff no-textconv root";
const GIT_VERBS: &[(&str, &str, &str)] = &[
    ("status", "sbuvno", "short branch porcelain untracked-files ignored long"), ("log", "pnsSGLiwbMCUuEgcz", GIT_LOOK), ("show", "pnsiwbMCUuz", GIT_LOOK), ("diff", "pnsSGiwbMCUuzR", GIT_LOOK),
    ("rev-parse", "", "abbrev-ref show-toplevel short verify git-dir git-common-dir"), ("ls-files", "comdstuz", "others modified deleted stage exclude-standard error-unmatch"), ("blame", "Lwlse", "porcelain date"),
    ("add", "Auvn", "all update verbose dry-run intent-to-add"), ("commit", "mavqsF", "message all verbose quiet signoff allow-empty file no-edit only dry-run"),
];
/// Fleet's own verbs, by kind. The service that answers them refuses the writes among them once more.
const VERBS: &[(&str, &str)] = &[
    ("chat", "fleet chat read"), ("chat", "fleet chat search"), ("chat", "fleet chat rooms"), ("chat", "fleet chat pending"), ("chat", "fleet chat seats"), ("chat", "fleet chat wait"),
    ("chat", "fleet chat post"), ("chat", "fleet chat reply"), ("chat", "fleet chat dm"), ("chat", "fleet dm"), ("chat", "fleet chat ack"), ("chat", "fleet chat react"),
    ("tasks", "fab task show"), ("tasks", "fab task list"), ("tasks", "fab task history"), ("tasks", "fab task priorities"), ("tasks", "fab task health"), ("tasks", "fab task add"), ("tasks", "fab task comment"),
    ("fleet", "fleet q"), ("fleet", "fleet whoami"), ("fleet", "fleet map"), ("fleet", "fleet help"), ("fleet", "fleet room fleets"), ("fleet", "fab work list"), ("fleet", "fab work claim"), ("fleet", "fab status"),
    ("fleet", "fleet land unread"), ("fleet", "fleet land heads"), ("fleet", "fleet land may"), ("fleet", "fleet land danger"), ("fleet", "fleet land where"), ("fleet", "fleet land out"),
    ("fleet", "fleet settings effective"), ("fleet", "fleet settings explain"), ("fleet", "fleet settings get"), ("fleet", "fleet settings show"), ("fleet", "fleet settings list"), ("fleet", "fleet settings snapshot"), ("fleet", "fleet settings stamped"),
    ("fleet", "fleet seat list"), ("fleet", "fleet seat status"), ("fleet", "fleet seat state"), ("fleet", "fleet seat who"), ("fleet", "fleet seat where"), ("fleet", "fleet seat helpers"), ("fleet", "fleet seat board"), ("fleet", "fleet seat boot-brief"),
    ("test", "fab job get"), ("test", "fab job show"), ("test", "fab job state"), ("test", "fab job wait"), ("test", "fab job log"), ("test", "fab job list"), ("test", "fab job top"), ("test", "fab log"),
];

/// Whether a command of Fleet's own programs opens with a verb on the list (`VERBS`): a read, or a write the service admits for any asker.
pub(crate) fn listed(program: &str, args: &[String]) -> bool {
    let line: Vec<&str> = std::iter::once(program).chain(args.iter().map(String::as_str)).collect();
    VERBS.iter().any(|(_, verb)| { let verb: Vec<&str> = verb.split(' ').collect(); line.starts_with(&verb) })
}

/// One look at one call: the agent, where it stands, and the facts asked while looking.
pub(crate) struct Look<'a> {
    pub seat: &'a str,
    pub cwd: Option<&'a str>,
    pub environ: &'a BTreeMap<String, String>,
    pub settings: &'a BTreeMap<String, Value>,
    pub kinds: &'a BTreeSet<String>,
    pub facts: Option<&'a mut (dyn FactHost + 'static)>,
    /// What goes instead of a read that was refused: the command that prints what is committed there.
    pub instead: Option<String>,
}

type Said = Result<(), String>;

/// The commands of one line, when every word of it stands there as the program will get it: plain signs and quoted texts, joined by
/// |, && or ;. Nothing else of a shell's language is read here, so nothing of it can be read otherwise than the shell does.
fn plain(text: &str) -> Result<Vec<Vec<String>>, ()> {
    let (mut out, mut now, mut word): (Vec<Vec<String>>, Vec<String>, Option<String>) = (Vec::new(), Vec::new(), None);
    let (mut need, mut rest) = (false, text.trim_matches(' '));
    while let Some(c) = rest.chars().next() {
        let joined = ["&&", ";", "|"].iter().find(|j| rest.starts_with(**j)).filter(|_| !rest.starts_with("||"));
        if let Some(j) = joined {
            now.extend(word.take());
            if now.is_empty() { return Err(()); }
            out.push(std::mem::take(&mut now));
            need = *j != ";";
            rest = rest[j.len()..].trim_start_matches(' ');
        } else if let Some(after) = rest.strip_prefix("2>&1").filter(|after| word.is_none() && (after.is_empty() || after.starts_with([' ', ';', '|']))) {
            rest = after;
        } else if matches!(c, '\'' | '"') {
            let mut after = &rest[1..];
            loop {
                let (body, tail) = after.split_once(c).ok_or(())?;
                if body.contains(['\\', '$', '`', '\n', '\r', '\0']) { return Err(()); }
                word.get_or_insert_default().push_str(body);
                if c == '\'' {
                    if let Some(next) = tail.strip_prefix("\\''") {
                        word.get_or_insert_default().push('\'');
                        after = next;
                        continue;
                    }
                }
                rest = tail;
                break;
            }
        } else if c == ' ' {
            now.extend(word.take());
            rest = &rest[1..];
        } else if c.is_ascii_alphanumeric()
            || "_./:@,+%^-".contains(c)
            || matches!(c, '=' | '~') && (c != '=' || !now.is_empty()) && word.as_ref().is_some_and(|w| !w.ends_with(['=', ':']))
        {
            word.get_or_insert_default().push(c);
            rest = &rest[1..];
        } else {
            return Err(());
        }
    }
    now.extend(word);
    if need && now.is_empty() { return Err(()); }
    if !now.is_empty() { out.push(now); }
    Ok(out)
}

/// The answer to a row in the form the row itself shows (room post or direct reply), its text on lines of its own: the command's words, that text the
/// last of them. The mark is in quotes, so the shell reads nothing in the text and ends it at the first line that is the mark alone. No other
/// command, no option beside these and nothing after the mark, so [`plain`] says the rest.
fn answer(text: &str, marks: &[Handed]) -> Option<Vec<String>> {
    let (line, below) = text.split_once(" <<'EOF'\n")?;
    let below: Vec<&str> = below.split('\n').collect();
    let (said, after) = below.split_at(below.iter().position(|l| *l == "EOF")?);
    if after[1..].iter().any(|l| !l.trim_matches(' ').is_empty()) || said.iter().any(|l| l.contains('\0')) { return None; }
    let mut words = plain(line).ok().filter(|all| all.len() == 1)?.pop()?;
    let named = |word: &str| !word.is_empty() && !word.starts_with('-');
    match words.as_slice() {
        [fleet, chat, post, room, place, reply, row] if [fleet, chat, post, room, reply].into_iter().eq(["fleet", "chat", "post", "--room", "--reply-to"])
            && named(place) && named(row) => {}
        // Only the header shown by way_back, with the full id of a row handed to this turn.
        [_, _, _, row] if named(row) && line.strip_prefix("fleet chat reply ") == Some(row.as_str()) && marks.iter().any(|mark| mark.row == *row) => {}
        _ => return None,
    }
    words.push(said.join("\n"));
    Some(words)
}

/// Count a literal answer as one command under the same marks in REPL and Bash.
fn commands(command: &str, marks: &[Handed]) -> Result<Vec<Vec<String>>, ()> {
    answer(command, marks).map(|words| vec![words]).map_or_else(|| plain(command), Ok)
}

/// The one tool a REPL code is, where it is a single call whose texts stand there as they are: a shell line, or a file written.
fn one_tool(code: &str, marks: &[Handed]) -> Option<(&'static str, Map<String, Value>)> {
    /// A quoted text that JavaScript takes as it stands, and what comes after it.
    fn quoted(code: &str) -> Option<(&str, &str)> {
        let quote = code.chars().next().filter(|c| matches!(c, '\'' | '"' | '`'))?;
        let (body, after) = code[1..].split_once(quote)?;
        let odd = body.contains('\\') || if quote == '`' { body.contains("${") } else { body.contains(['\n', '\r']) };
        (!odd).then_some((body, after.trim_start()))
    }
    let code = code.trim();
    let code = code.strip_suffix(';').unwrap_or(code).trim_end();
    let code = code.strip_prefix("await ").unwrap_or(code).trim_start();
    if let Some(line) = code.strip_prefix('$').filter(|line| line.starts_with('`')) {
        let (line, after) = quoted(line)?;
        // JavaScript normalizes carriage returns in templates; the shell must see exactly the lines we checked.
        if line.contains('\r') { return None; }
        if !matches!(after, "" | ".text()" | ".nothrow()") {
            // The stop hook asks for .timeout(3000). A decimal literal only, never a JS expression or a chain.
            let ms = after.strip_prefix(".timeout(")?.strip_suffix(')')?;
            if ms.is_empty() || !ms.bytes().all(|b| b.is_ascii_digit()) || commands(line, marks).ok()?.len() != 1 { return None; }
        }
        return Some(("Bash", Map::from_iter([("command".to_owned(), json!(line))])));
    }
    let (file, after) = quoted(code.strip_prefix("write(")?.trim_start())?;
    let (_, after) = quoted(after.strip_prefix(',')?.trim_start())?;
    (after == ")").then(|| ("Write", Map::from_iter([("file_path".to_owned(), json!(file))])))
}

/// The words of `args` that are no option, an option's value among them; or the option that is not on the list.
fn operands<'w>(args: &'w [String], short: &str, long: &str) -> Result<Vec<&'w str>, String> {
    let (mut out, mut rest) = (Vec::new(), false);
    for word in args {
        if rest || word == "-" || !word.starts_with('-') { out.push(word.as_str()); continue; }
        if word == "--" { rest = true; continue; }
        let known = match word.strip_prefix("--") {
            Some(name) => {
                let (name, value) = name.split_once('=').map_or((name, None), |(n, v)| (n, Some(v)));
                out.extend(value);
                long.split(' ').any(|l| l == name)
            }
            None => word[1..].chars().all(|c| c.is_ascii_digit() || short.contains(c)),
        };
        if !known { return Err(format!("the option {word}")); }
    }
    Ok(out)
}

/// The words of a git line of [`COMMITTED`] that are no option nor an option's value, and those behind --.
fn operands_of<'w>(args: &'w [String], short: &str, long: &str) -> Result<(Vec<&'w str>, &'w [String]), String> {
    let cut = args.iter().position(|w| w == "--").unwrap_or(args.len());
    let (mut out, mut number) = (Vec::new(), false);
    for word in &args[..cut] {
        if std::mem::take(&mut number) {
            if word.is_empty() || !word.chars().all(|c| c.is_ascii_digit()) { return Err("-n without a number".to_owned()); }
        } else if !word.starts_with('-') {
            out.push(word.as_str());
        } else if TAKES_NEXT.split(' ').any(|l| word.strip_prefix("--") == Some(l)) {
            return Err(format!("the option {word} without =: {word}=VALUE"));
        } else if ["%G", "%+G", "%-G", "% G"].iter().any(|sign| word.contains(sign)) {
            return Err(format!("{word}: %G starts a program"));
        } else {
            operands(std::slice::from_ref(word), short, long)?;
            number = word == "-n";
        }
    }
    if number { return Err("-n without a number".to_owned()); }
    Ok((out, args.get(cut + 1..).unwrap_or_default()))
}

/// A word as [`plain`] reads it back, quoted where it has to be; None where it cannot.
fn quoted_word(word: &str) -> Option<String> {
    let bare = word.chars().all(|c| c.is_ascii_alphanumeric() || "_./:@,+%-".contains(c));
    if bare { return Some(word.to_owned()); }
    (!word.contains(['\'', '\\', '$', '`', '\n', '\r', '\0'])).then(|| format!("'{word}'"))
}

/// Where a search looks: its words without the pattern, which names no file, and without an option's own value.
fn searched(args: &[String]) -> Result<Vec<&str>, String> {
    const LONG: &str = "include exclude max-count context glob iglob type type-not sort after-context before-context max-depth";
    let (mut free, mut rest, mut value, mut pattern) = (Vec::new(), false, false, true);
    for word in args {
        if std::mem::take(&mut value) { continue; }
        if rest || word == "-" || !word.starts_with('-') { free.push(word.as_str()); continue; }
        match word.strip_prefix("--") {
            Some("") => rest = true,
            Some("color") => return Err("the option --color without =".to_owned()),
            Some(name) => { value = LONG.split(' ').any(|l| l == name); pattern &= name != "files"; }
            None => value = word.find(['A', 'B', 'C', 'm', 'g', 't', 'T']).is_some_and(|at| at + 1 == word.len()),
        }
    }
    if pattern && !free.is_empty() { free.remove(0); }
    Ok(free)
}

impl Look<'_> {
    fn home(&self) -> &str { self.environ.get("HOME").map_or("", String::as_str) }

    fn may(&self, kind: &str, what: &str) -> Said {
        if self.kinds.contains(kind) { Ok(()) } else { Err(format!("{what} (the owner took {kind} off the list)")) }
    }

    fn line_refusal(&mut self, cwd: &str) -> String {
        if self.kinds.contains("write") && self.lane(cwd).is_ok() { format!("{LINE}{LINE_LANE}") } else { LINE.to_owned() }
    }

    fn call(&mut self, tool: &str, input: &Map<String, Value>, marks: &[Handed]) -> Said {
        let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let named = |of: &[&str]| -> Vec<String> { input.iter().filter(|(key, _)| of.iter().any(|w| key.to_lowercase().contains(w))).filter_map(|(_, v)| v.as_str()).filter(|v| !v.is_empty()).map(str::to_owned).collect() };
        let mut at: Vec<String> = self.cwd.map(str::to_owned).into_iter().collect();
        // A file tool may take a step up before it follows a link, a shell after it; which way a program enters the folder it is
        // given for a command is not known here either.
        let up = named(&["path", "file", "dir", "folder"]).iter().any(|p| Path::new(p).components().any(|c| c == std::path::Component::ParentDir));
        if up && (!matches!(tool, "Bash" | "Monitor") || at.iter().any(|at| self.lane(at).is_err())) { return Err(format!("{tool} of a path with ..; name it without")); }
        match tool {
            "Bash" | "Monitor" => {
                if at.is_empty() { return Err("a command in a folder that does not read".to_owned()); }
                let command = text("command").ok_or("a command that does not read")?;
                let lines = commands(command, marks).map_err(|()| {
                    if command.trim_start().starts_with("fleet chat post ") { self.instead = Some(ANSWER.to_owned()); }
                    self.line_refusal(&at[0])
                })?;
                for words in lines {
                    // refusal() clips the line. The reason must survive even a long chat body.
                    self.one(&words, &mut at).map_err(|why| format!("{why}: {}", words.join(" ")))?;
                }
                Ok(())
            }
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
                self.may("write", tool)?;
                let mut paths = named(&["path"]);
                paths.dedup();
                if paths.len() != 1 { return Err(format!("{tool} without one file")); }
                self.writes(&paths[0], &at)
            }
            "Read" | "Grep" | "Glob" | "LS" | "NotebookRead" | "list" | "list_dir" | "grep_search" | "find_by_name" => {
                self.may("read", tool)?;
                let mut paths = named(&["path", "file", "dir", "folder"]);
                if tool == "Glob" { paths.extend(text("pattern").filter(|p| p.starts_with(['/', '~']) || p.contains("..")).map(|p| p[..p.find(['*', '?', '[', '{']).unwrap_or(p.len())].to_owned())); }
                if paths.is_empty() { paths.push(".".to_owned()); }
                for path in paths {
                    let whole = self.whole(&path, &at).pop().ok_or("a path that does not read")?;
                    self.readable(&whole)?;
                    if matches!(tool, "Grep" | "grep_search") { self.no_key_in(&whole)?; }
                }
                Ok(())
            }
            // A helper stands under the same marks, and so does what it is told later.
            "Agent" | "Skill" => self.may("helpers", tool),
            "SendMessage" => {
                self.may("helpers", tool)?;
                if text("to").or_else(|| text("recipient")).is_some_and(|to| to.contains([':', '/'])) { return Err(ELSEWHERE.to_owned()); }
                Ok(())
            }
            // Its own notes and questions.
            "TodoWrite" | "TodoRead" | "TaskCreate" | "TaskUpdate" | "TaskList" | "TaskGet" | "TaskOutput" | "BashOutput" | "AskUserQuestion" | "EnterPlanMode" | "ExitPlanMode" | "ToolSearch" | "StructuredOutput" | "Poll" => Ok(()),
            // Its code reads files and the network without a word to Fleet. Where the owner let "repl" go, the two forms that are
            // one other tool and nothing else are looked at as that tool: a Claude with REPL alone has no other way to its answer.
            "REPL" if !self.kinds.contains("repl") => Err("REPL, whose code reads files and the network without a word to Fleet; end this turn, and answer in the next one of ours".to_owned()),
            "REPL" => match text("code").and_then(|code| one_tool(code, marks)) {
                Some((tool, input)) => self.call(tool, &input, marks),
                None => Err("REPL needs one literal call: await $`COMMAND` (optionally .timeout(3000)), or await write('FILE', `TEXT`) for a text of its own, which cat FILE | fleet chat post ROOM --stdin then sends".to_owned()),
            },
            _ => Err(format!("{tool}, which is not on the list")),
        }
    }

    /// A path as the call means it, from each folder it may stand in.
    fn whole(&self, path: &str, at: &[String]) -> Vec<String> {
        let path = match path.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", self.home()),
            _ => path.to_owned(),
        };
        if path.starts_with('/') { return vec![path]; }
        at.iter().map(|at| format!("{at}/{path}")).collect()
    }

    /// Whether `path`, a real one, lies in a lane of this agent's own; not the lane's folder itself.
    fn own(&mut self, path: &str) -> bool {
        let Some(facts) = self.facts.as_mut() else { return false };
        facts.read("lane.own", &json!({ "seat": self.seat, "path": path })) == Ok(Value::Bool(true))
    }

    fn is_secret(&self, path: &str) -> bool {
        if self.environ.get("FLEETD_KEY_FILE").is_some_and(|own| *own == path) { return true; }
        let (mut held, listed) = (false, words(self.settings, "judge.credential_paths"));
        for pattern in listed.iter().map(String::as_str).chain(FLEET_KEYS.iter().copied()) {
            let (not, pattern) = pattern.strip_prefix('!').map_or((false, pattern), |p| (true, p));
            let pattern = pattern.strip_prefix('~').map_or_else(|| pattern.to_owned(), |rest| format!("{}{rest}", self.home()));
            if held == not && fleetd_infra::glob::fnmatch_case(path, &pattern) { held = !not; }
        }
        held
    }

    /// Where a path leads by the file system itself: every link followed, and each `..` taken behind it, as the kernel does. What is
    /// not there yet stands in the nearest folder that is; None where that cannot be said. Every question about a path asks here.
    fn real(path: &str) -> Result<String, String> {
        let mut had = Path::new(path);
        let real = loop {
            if let Ok(real) = std::fs::canonicalize(had) { break real; }
            // A link that leads nowhere yet, or a step up out of a folder that is not there.
            if std::fs::symlink_metadata(had).is_ok() || had.ends_with("..") { return Err(format!("{path} leads nowhere that can be told")); }
            had = had.parent().ok_or_else(|| format!("{path} does not read"))?;
        };
        Ok(real.join(Path::new(path).strip_prefix(had).unwrap_or(Path::new(""))).to_string_lossy().trim_end_matches('/').to_owned())
    }

    /// A file or folder that may be read out: in the agent's own lane, and no key.
    fn readable(&mut self, path: &str) -> Said {
        self.no_key(path)?;
        let Err(why) = self.lane(path) else { return Ok(()) };
        Err(self.committed_form(&Self::real(path)?).map_or(why.clone(), |not| format!("{why}, {not}")))
    }

    fn no_key(&self, path: &str) -> Said {
        if self.is_secret(&Self::real(path)?) || self.is_secret(path) { Err(format!("read {path}, a key or token file")) } else { Ok(()) }
    }

    /// The checkout of this agent's own project that `real` lies in, as the record of its seat names it.
    fn project(&mut self, real: &str, rev: Option<&str>) -> Result<Option<Value>, String> {
        let Some(facts) = self.facts.as_mut() else { return Ok(None) };
        let mut ask = json!({ "seat": self.seat, "path": real });
        if let Some(rev) = rev { ask["rev"] = json!(rev); }
        Ok(Some(facts.read("project.own", &ask)?).filter(|own| !own.is_null()))
    }

    /// A file or folder of its own project that may not be read as it lies there: notes the command that prints what is committed
    /// of it, or says that nothing is. None where it is not its project's.
    fn committed_form(&mut self, real: &str) -> Option<&'static str> {
        if !self.kinds.contains("git") { return None; }
        let own = self.project(real, None).ok()??;
        let (top, file) = (own["top"].as_str()?, own["file"].as_str()?);
        let at = if self.cwd.and_then(|cwd| Self::real(cwd).ok()).as_deref() == Some(top) { String::new() } else { format!("-C {} ", quoted_word(top)?) };
        let run = match own["kind"].as_str() {
            Some("blob") => format!("run git {at}show {} now, and answer from what it prints.", quoted_word(&format!("HEAD:{file}"))?),
            Some("tree") => format!("run git {at}ls-tree -r --name-only HEAD now: it names the files, and git {at}show HEAD:FILE prints one."),
            _ => return Some("and it is not committed"),
        };
        self.instead = Some(format!("What is committed there you may read: {run}"));
        None
    }

    /// The agent's own lane, or what lies in it.
    fn lane(&mut self, path: &str) -> Said {
        let real = Self::real(path)?;
        if self.own(&real) || self.own(&format!("{real}/here")) { Ok(()) } else { Err(format!("{path} is not in your own lane")) }
    }

    /// A word that names something there has to name something readable; any other word is only text.
    fn named(&mut self, word: &str, at: &[String]) -> Said {
        for path in self.whole(word, at) {
            if std::fs::symlink_metadata(&path).is_ok() { self.readable(&path)?; }
        }
        Ok(())
    }

    /// A search through a whole folder brings up what lies in it: no key file may.
    fn no_key_in(&mut self, path: &str) -> Said {
        let (mut open, mut seen) = (vec![PathBuf::from(path)], 0);
        while let Some(folder) = open.pop() {
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                seen += 1;
                if seen > WALK_MAX { return Err(format!("a search of {path}: too much lies in it to say that no key does; name a smaller folder")); }
                let of = entry.path();
                if self.is_secret(&of.to_string_lossy()) { return Err(format!("a search of {path}: {} lies in it, a key or token file; name another folder", of.display())); }
                if entry.file_type().is_ok_and(|t| t.is_dir()) && !matches!(entry.file_name().to_str(), Some(".git" | "node_modules" | "target")) { open.push(of); }
            }
        }
        Ok(())
    }

    /// A file of its own lane, and none that says what a program does by itself: a folder of settings, a hook of git's, or a part of
    /// what git takes for a repository (a folder with a HEAD, whose config can name a program).
    fn writes(&mut self, path: &str, at: &[String]) -> Said {
        let whole = self.whole(path, at).pop().ok_or("a path that does not read")?;
        self.no_key(&whole)?;
        self.lane(&whole)?;
        let real = Self::real(&whole)?;
        if !self.own(&real) { return Err(format!("write {path}, which is not in your own lane")); }
        for part in Path::new(&real).ancestors() {
            if !self.own(&part.to_string_lossy()) { break; }
            let name = part.file_name().and_then(|n| n.to_str()).unwrap_or(".");
            if name.starts_with('.') || GIT_HOOKS.contains(&name) || name.eq_ignore_ascii_case("HEAD") || part.join("HEAD").exists() { return Err(format!("write {path}: a program takes its settings or its orders from there")); }
        }
        Ok(())
    }

    /// One command. `at`: the folders it may stand in, since a `cd` before it may have failed.
    fn one(&mut self, words: &[String], at: &mut Vec<String>) -> Said {
        let (program, args) = words.split_first().ok_or("nothing")?;
        let helped = matches!(program.as_str(), "fleet" | "fab" | "git") && args.len() <= 3 && args.last().is_some_and(|w| w == "--help");
        if helped && args[..args.len() - 1].iter().all(|w| w.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !w.starts_with('-')) { return Ok(()); }
        match program.as_str() {
            "cd" => {
                self.may("read", program)?;
                let [to] = args else { return Err("cd to one folder, written out".to_owned()) };
                for path in self.whole(to, at) {
                    if to.starts_with('-') || !Path::new(&path).is_dir() { return Err(format!("{to} is no folder")); }
                    let there = Self::real(&path)?;
                    // It stands there already.
                    if at.iter().any(|at| Self::real(at).as_ref() == Ok(&there)) { continue; }
                    self.readable(&path)?;
                    at.push(there);
                }
                Ok(())
            }
            "git" => self.git(args, at),
            "fleet" | "fab" => self.ours(program, args, at),
            "sed" => {
                self.may("read", program)?;
                let [n, lines, files @ ..] = args else { return Err("sed only prints lines: sed -n 10,40p FILE".to_owned()) };
                if n != "-n" || !lines.chars().all(|c| c.is_ascii_digit() || ",$p;".contains(c)) || files.iter().any(|f| f.starts_with('-')) { return Err("sed only prints lines: sed -n 10,40p FILE".to_owned()); }
                files.iter().try_for_each(|f| self.named(f, at))
            }
            "find" => {
                self.may("read", program)?;
                if let Some(other) = args.iter().find(|w| w.starts_with('-') && !FIND.split(' ').any(|f| f == *w)) { return Err(format!("the option {other}")); }
                args.iter().try_for_each(|w| self.named(w, at))?;
                self.named(".", at)
            }
            _ => {
                let Some((_, short, long)) = READERS.iter().find(|r| r.0 == program) else {
                    return Err(format!("{program} is not on the list; Read, Grep and Glob look into files"));
                };
                self.may("read", program)?;
                let mut words = operands(args, short, long)?;
                if matches!(program.as_str(), "rg" | "grep") { words = searched(args)?; }
                match program.as_str() {
                    "uniq" if words.len() > 1 => return Err("uniq writes a second file".to_owned()),
                    "jq" if words.iter().any(|w| w.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).any(|name| matches!(name, "env" | "ENV" | "include" | "import"))) => return Err("jq reads the environment by env, and other files by include and import".to_owned()),
                    "echo" => return Ok(()),
                    _ => {}
                }
                words.iter().try_for_each(|w| self.named(w, at))?;
                if program == "rg" {
                    if words.is_empty() { words.push("."); }
                    for folder in words.iter().flat_map(|w| self.whole(w, at)).collect::<Vec<_>>() { self.readable(&folder)?; self.no_key_in(&folder)?; }
                }
                Ok(())
            }
        }
    }

    fn git(&mut self, args: &[String], at: &[String]) -> Said {
        self.may("git", "git")?;
        let (mut at, mut args) = (at.to_vec(), args);
        loop {
            match args {
                [first, rest @ ..] if first == "--no-pager" => args = rest,
                [first, dir, rest @ ..] if first == "-C" => { at = self.whole(dir, &at); args = rest; }
                _ => break,
            }
        }
        let (verb, args) = args.split_first().ok_or("git without a verb")?;
        if let Some((_, short, long)) = COMMITTED.iter().find(|v| v.0 == verb) {
            if at.iter().any(|dir| self.lane(dir).is_err()) { return self.committed(verb, operands_of(args, short, long)?, &at); }
        }
        let Some((_, short, long)) = GIT_VERBS.iter().find(|v| v.0 == verb) else { return Err(format!("git {verb} is not on the list")) };
        // How another copy stands may be asked; what is in it, no.
        if verb != "status" { at.iter().try_for_each(|dir| self.lane(dir))?; }
        for word in operands(args, short, long)? {
            let file = word.split_once(':').map_or(word, |(_, path)| path);
            if self.whole(file, &at).iter().any(|p| self.is_secret(p) || Self::real(p).is_ok_and(|p| self.is_secret(&p))) { return Err(format!("read {file}, a key or token file")); }
            self.named(word, &at)?;
        }
        Ok(())
    }

    /// git in the folder of the agent's own project, where it has no lane: files, names and messages of commits that a branch holds.
    /// What lies in the work tree, the index or a stash nobody committed, and a whole commit's lines may be a key's.
    fn committed(&mut self, verb: &str, (words, paths): (Vec<&str>, &[String]), at: &[String]) -> Said {
        let mut top = String::new();
        for dir in at {
            let real = Self::real(dir)?;
            let Some(own) = self.project(&real, None)? else { return Err(format!("{dir} is neither in your own lane nor your project's folder")) };
            top = own["top"].as_str().unwrap_or_default().to_owned();
            // git looks for its repository from the folder up, and one that lies in this one is another.
            if real != top { return Err(format!("git reads your project from its own folder: git -C {top} {verb}")); }
        }
        // A file by its place in the project, as git takes it.
        let file = |look: &Self, path: &str| -> Said {
            let parts: Vec<&str> = path.split('/').filter(|p| !matches!(*p, "" | ".")).collect();
            if parts.contains(&"..") { return Err(format!("{path}: name it from the project's folder, without ..")); }
            if look.is_secret(&format!("{top}/{}", parts.join("/"))) { Err(format!("read {path}, a key or token file")) } else { Ok(()) }
        };
        for (n, word) in words.iter().enumerate() {
            match (verb, word.split_once(':')) {
                ("show" | "ls-tree", Some((rev, path))) => { self.commit(rev, &top)?; file(self, path)?; }
                ("show", None) => return Err(format!("git show {word} prints every file of a commit; name one: git show {word}:FILE, or git log --stat")),
                ("ls-tree", None) if n == 0 => self.commit(word, &top)?,
                ("log", None) => for rev in word.trim_start_matches('^').split("..").map(|rev| rev.trim_start_matches('.')).filter(|rev| !rev.is_empty()) {
                    // No commit, and no word that git could take for one: a file's name.
                    if !self.on_a_branch(rev, &top)? { if rev.contains(['^', '~', '@', '!']) { return Err(format!("{rev} names no commit")); } file(self, rev)?; }
                },
                ("ls-tree", None) => file(self, word)?,
                _ => return Err(format!("{word}: name a commit as HEAD, HEAD~2, a branch or its number")),
            }
        }
        if verb != "log" && words.is_empty() { return Err(if verb == "show" { "git show prints every file of a commit; name one: git show HEAD:FILE" } else { "name the commit: git ls-tree -r --name-only HEAD" }.to_owned()); }
        for path in paths {
            if verb == "show" { return Err("git show takes files as HEAD:FILE".to_owned()); }
            if path.starts_with(':') { return Err(format!("{path}: name the file itself")); }
            file(self, path)?;
        }
        Ok(())
    }

    /// `rev` is a commit of a branch, and no other object by its number.
    fn commit(&mut self, rev: &str, top: &str) -> Said {
        if self.on_a_branch(rev, top)? { Ok(()) } else { Err(format!("{rev} names no commit")) }
    }

    /// Whether `rev` names a commit; one that no branch holds, a stash above all, is refused.
    fn on_a_branch(&mut self, rev: &str, top: &str) -> Result<bool, String> {
        if rev.is_empty() || rev.starts_with('-') || !rev.chars().all(|c| c.is_alphanumeric() || "_./~^@-+!".contains(c)) { return Err(format!("{rev}: name a commit as HEAD, HEAD~2, a branch or its number")); }
        match self.project(top, Some(rev))?.as_ref().map(|own| &own["commit"]) {
            Some(Value::String(held)) if held == "branch" => Ok(true),
            Some(Value::Null) => Ok(false),
            _ => Err(format!("{rev} is on no branch, so nobody committed it to the project")),
        }
    }

    /// Fleet's own words, whole: no option stands before the verb.
    fn ours(&mut self, program: &str, args: &[String], at: &[String]) -> Said {
        let line = std::iter::once(program).chain(args.iter().map(String::as_str)).collect::<Vec<_>>();
        if line.starts_with(&["fab", "test"]) { return Err("a test runs the code of the lane, and that reaches what the computer it runs on does; one of ours runs it".to_owned()); }
        let found = VERBS.iter().find(|(_, verb)| { let verb: Vec<&str> = verb.split(' ').collect(); line.starts_with(&verb) });
        let Some((kind, verb)) = found else { return Err("not a word of Fleet's on the list".to_owned()) };
        self.may(kind, program)?;
        if *verb == "fleet chat wait" && !own_wait(&args[2..], self.seat) {
            return Err(format!("wait only for your own inbox: fleet chat wait --seat {} --replace, with the usual socket and key", self.seat));
        }
        if *kind == "chat" && line.iter().any(|w| outside::orders(w)) { return Err("an order ([ACT]) to another agent; as a plain sentence it goes".to_owned()); }
        // A file it is to read or send; a sentence names none.
        line.iter().map(|w| w.split_once('=').filter(|_| w.starts_with('-')).map_or(*w, |(_, v)| v)).try_for_each(|w| self.named(w.trim_start_matches('@'), at))
    }
}

#[cfg(test)]
#[path = "outside_turn_tests.rs"]
mod tests;
