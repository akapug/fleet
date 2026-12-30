//! It keeps honest mistakes and simple tricks out, by what a call is and not by the harm in its words: what it does not know it
//! refuses. Fleet's own acts (landing, settings, agents) are refused once more by the service itself, whatever program asks
//! ([`fleetd_infra::outside::admits`]). The wall is a box without keys: what a hook of the repository does at a commit is not
//! read here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use fleetd_infra::outside::{self, Handed};
use serde_json::{json, Map, Value};

use crate::host::FactHost;

/// What a turn called for from outside may do; owner-only.
pub const SETTING_KEY: &str = "hooks.foreign_turn_allows";
/// The guard's id: the friction ledger counts it so, and the owner's Guards page names it.
pub use fleetd_infra::outside::RULE;

fn setting<'s>(settings: &'s BTreeMap<String, Value>, key: &str) -> Option<&'s Value> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key))
}

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    setting(settings, key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(|w| w.trim().to_owned()).collect()
}

/// The kinds of acts such a turn may do here; None where nobody from outside can reach an agent.
pub(crate) fn kinds(global: &Path, settings: &BTreeMap<String, Value>) -> Option<BTreeSet<String>> {
    outside::reached(global, &|key| setting(settings, key).cloned()).then(|| words(settings, SETTING_KEY).into_iter().collect())
}

/// Whose words stand in a turn: the marks, or why they do not read.
pub(crate) type Marks = Result<Vec<Handed>, String>;

/// The task ids of the reports a prompt brings, a helper's or a background command's.
fn reports(prompt: &str) -> impl Iterator<Item = &str> {
    let notice = prompt.trim_start().starts_with("<task-notification");
    prompt.split("<task-id>").skip(1).filter_map(move |rest| rest.split_once("</task-id>").map(|(id, _)| id.trim())).filter(move |_| notice)
}

/// A turn of `seat` begins: the last one's marks end, and the report of a helper that a marked turn started brings its marks.
pub(crate) fn begins(global: &Path, seat: &str, payload: &Map<String, Value>) -> Result<(), String> {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let prompt = text("prompt").unwrap_or("");
    outside::began(global, seat, text("prompt_id"), prompt)?;
    for helper in reports(prompt) {
        for mark in outside::standing(global, seat, Some(helper))? {
            outside::hand(global, seat, mark, true)?;
        }
    }
    Ok(())
}

/// Programs that tell no start of a helper, so that its events read as the agent's own: there every helper stands under the
/// agent's marks, and one ends only when a turn is over and a row of ours came ([`outside::ended_untold`]).
pub(crate) fn helpers_untold(program: Option<&str>) -> bool { matches!(program, Some("agy" | "devin" | "cursor" | "opencode")) }

/// The marks a call stands under, its helper's or its seat's. A member of the project is no guest in its own Fleet.
pub(crate) fn marks(global: &Path, seat: &str, helper: Option<&str>, payload: &Map<String, Value>, program: Option<&str>) -> Marks {
    let at = |key: &str| payload.get(key).and_then(Value::as_f64).filter(|t| t.is_finite());
    // OpenCode tells no prompt and no end: its plugin says when the running turn began, and the one before it.
    if let (None, Some(now)) = (helper, at("turn_began")) { outside::began_at(global, seat, now, at("turn_before"))?; }
    let mut marks = outside::standing(global, seat, helper.filter(|_| !helpers_untold(program)))?;
    marks.retain(|mark| !mark.member);
    Ok(marks)
}

/// The marks of a turn, or of a helper's (`from`), a member's too. Ones that cannot be told count.
fn all_marks(global: &Path, seat: &str, from: Option<&str>) -> Vec<Handed> {
    outside::standing(global, seat, from).unwrap_or_else(|_| vec![outside::unknown("a room that cannot be told", false)])
}

/// Words go to who works on after this call, and the marks of who sends them go along: to a helper that runs already, or from
/// one to its agent, whose next turn they open. Why they may not go: to another session no mark follows.
pub(crate) fn words_go(global: &Path, seat: &str, from: Option<&str>, to: &str) -> Option<String> {
    let marks = all_marks(global, seat, from);
    if marks.is_empty() { return None; }
    if to.contains([':', '/']) {
        return Some(format!("[fleet {RULE}] REFUSED: {}. Left undone: {ELSEWHERE}: fleet chat dm AGENT 'TEXT'.", outside::asked(&Ok(marks))));
    }
    if from.is_none() || to != "main" { inherit(global, seat, to, &marks, true); return None; }
    for mark in marks {
        if let Err(why) = outside::hand(global, seat, Handed { opens: true, ..mark }, true) { eprintln!("fleetd: a helper's words to {seat} bring a wish from outside, and its mark was not written ({why}); its calls count as marked"); }
    }
    None
}

/// A helper starts, or a command is left running, while its seat's turn stands under these marks: they are its own from here on.
/// `acts`: it works on by itself, a command left running does not.
pub(crate) fn hand_on(global: &Path, seat: &str, helper: &str, acts: bool) { inherit(global, seat, helper, &all_marks(global, seat, None), acts); }

fn inherit(global: &Path, seat: &str, helper: &str, marks: &[Handed], acts: bool) {
    if let Err(why) = outside::inherit(global, seat, helper, marks, acts) {
        eprintln!("fleetd: a helper of {seat} started in a turn asked for from outside, and its mark was not written ({why}); its calls count as marked");
    }
}

const ELSEWHERE: &str = "a message to another session; the chat carries it";

/// Why the call is none such a turn may do, or None.
pub(crate) fn refusal(marks: &Marks, look: &mut Look<'_>, tool: &str, input: &Map<String, Value>) -> Option<String> {
    if matches!(marks, Ok(rows) if rows.is_empty()) { return None; }
    let why = look.call(tool, input).err()?;
    let line = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let left = if line.chars().count() > 240 { format!("{} ...", line.chars().take(236).collect::<String>()) } else { line };
    Some(format!("[fleet {RULE}] REFUSED: {}. {} Left undone: {left}. Say in the room in one sentence what you left undone and why, and ask one of ours: a message of theirs frees your next turn.", outside::asked(marks), outside::MAY))
}

/// Fleet's own keys, a project's token file and a running program's environment, beside `judge.credential_paths`.
const FLEET_KEYS: &[&str] = &["*/.env", "/proc/*/environ", "*/_global/*keys/*", "*/_global/*-key", "*/_global/*-key.json", "*/_global/*-keys.json", "*/_global/*/tool-secrets/*"];
/// What git runs by its name on the verbs below.
const GIT_HOOKS: &[&str] = &["pre-commit", "prepare-commit-msg", "commit-msg", "post-commit", "post-index-change", "reference-transaction"];
/// Entries a search looks through for a key file before it is too wide to answer for.
const WALK_MAX: usize = 100_000;

/// What a command line may be; the rest of a shell's language is refused unread.
const LINE: &str = "a command goes as one line of plain words and quoted texts without $, `, \\ or another quote, joined by |, && or ;. A longer text: your Write tool puts it in a file of your lane, and cat FILE | fleet chat post ROOM --stdin sends it (git commit -F FILE)";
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

/// One look at one call: the agent, where it stands, and the facts asked while looking.
pub(crate) struct Look<'a> {
    pub seat: &'a str,
    pub cwd: Option<&'a str>,
    pub environ: &'a BTreeMap<String, String>,
    pub settings: &'a BTreeMap<String, Value>,
    pub kinds: &'a BTreeSet<String>,
    pub facts: Option<&'a mut (dyn FactHost + 'static)>,
}

type Said = Result<(), String>;

/// The commands of one line, when every word of it stands there as the program will get it: plain signs and quoted texts, joined by
/// |, && or ;. Nothing else of a shell's language is read here, so nothing of it can be read otherwise than the shell does.
fn plain(text: &str) -> Result<Vec<Vec<String>>, String> {
    let (mut out, mut now, mut word): (Vec<Vec<String>>, Vec<String>, Option<String>) = (Vec::new(), Vec::new(), None);
    let mut rest = text.trim();
    while let Some(c) = rest.chars().next() {
        let joined = ["&&", ";", "|"].iter().find(|j| rest.starts_with(**j)).filter(|_| !rest.starts_with("||"));
        if let Some(j) = joined {
            now.extend(word.take());
            if now.is_empty() { return Err(LINE.to_owned()); }
            out.push(std::mem::take(&mut now));
            rest = rest[j.len()..].trim_start_matches(' ');
        } else if let Some(after) = rest.strip_prefix("2>&1").filter(|after| word.is_none() && (after.is_empty() || after.starts_with([' ', ';', '|']))) {
            rest = after;
        } else if matches!(c, '\'' | '"') {
            let (body, after) = rest[1..].split_once(c).ok_or(LINE)?;
            if body.contains(['\\', '$', '`', '\n', '\r', '\'', '"']) { return Err(LINE.to_owned()); }
            word.get_or_insert_default().push_str(body);
            rest = after;
        } else if c == ' ' {
            now.extend(word.take());
            rest = &rest[1..];
        } else if c.is_ascii_alphanumeric() || "_./:@,+%^-".contains(c) || matches!(c, '=' | '~') && word.as_ref().is_some_and(|w| !w.ends_with(['=', ':'])) {
            word.get_or_insert_default().push(c);
            rest = &rest[1..];
        } else {
            return Err(LINE.to_owned());
        }
    }
    now.extend(word);
    out.push(now);
    out.retain(|words| !words.is_empty());
    Ok(out)
}

/// The one tool a REPL code is, where it is a single call whose texts stand there as they are: a shell line, or a file written.
fn one_tool(code: &str) -> Option<(&'static str, Map<String, Value>)> {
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
        return matches!(after, "" | ".text()" | ".nothrow()").then(|| ("Bash", Map::from_iter([("command".to_owned(), json!(line))])));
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

    fn call(&mut self, tool: &str, input: &Map<String, Value>) -> Said {
        let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let named = |of: &[&str]| -> Vec<String> { input.iter().filter(|(key, _)| of.iter().any(|w| key.to_lowercase().contains(w))).filter_map(|(_, v)| v.as_str()).filter(|v| !v.is_empty()).map(str::to_owned).collect() };
        let mut at: Vec<String> = self.cwd.map(str::to_owned).into_iter().collect();
        // A file tool may take a step up before it follows a link, a shell after it.
        if !matches!(tool, "Bash" | "Monitor") && named(&["path", "file", "dir", "folder"]).iter().any(|p| Path::new(p).components().any(|c| c == std::path::Component::ParentDir)) { return Err(format!("{tool} of a path with ..; name it without")); }
        match tool {
            "Bash" | "Monitor" => {
                if at.is_empty() { return Err("a command in a folder that does not read".to_owned()); }
                for words in plain(text("command").ok_or("a command that does not read")?)? {
                    self.one(&words, &mut at).map_err(|why| format!("{} ({why})", words.join(" ")))?;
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
            "REPL" => match text("code").and_then(one_tool) {
                Some((tool, input)) => self.call(tool, &input),
                None => Err("REPL, but for one of these alone in its code, words written out: await $`COMMAND` , or await write('FILE', `TEXT`) for a text of its own, which cat FILE | fleet chat post ROOM --stdin then sends".to_owned()),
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
        let real = Self::real(path)?;
        if self.is_secret(&real) || self.is_secret(path) { return Err(format!("read {path}, a key or token file")); }
        self.lane(path)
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
        self.readable(&whole)?;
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
                    self.readable(&path)?;
                    let there = Self::real(&path)?;
                    if !at.contains(&there) { at.push(there); }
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
                    "jq" if words.iter().any(|w| w.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).any(|name| matches!(name, "env" | "ENV"))) => return Err("jq reads the environment by env".to_owned()),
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

    /// Fleet's own words, whole: no option stands before the verb.
    fn ours(&mut self, program: &str, args: &[String], at: &[String]) -> Said {
        let line = std::iter::once(program).chain(args.iter().map(String::as_str)).collect::<Vec<_>>();
        if line.starts_with(&["fab", "test"]) { return Err("a test runs the code of the lane, and that reaches what the computer it runs on does; one of ours runs it".to_owned()); }
        let found = VERBS.iter().find(|(_, verb)| { let verb: Vec<&str> = verb.split(' ').collect(); line.starts_with(&verb) });
        let Some((kind, _)) = found else { return Err("not a word of Fleet's on the list".to_owned()) };
        self.may(kind, program)?;
        if *kind == "chat" && line.iter().any(|w| outside::orders(w)) { return Err("an order ([ACT]) to another agent; as a plain sentence it goes".to_owned()); }
        // A file it is to read or send; a sentence names none.
        line.iter().map(|w| w.split_once('=').filter(|_| w.starts_with('-')).map_or(*w, |(_, v)| v)).try_for_each(|w| self.named(w.trim_start_matches('@'), at))
    }
}

#[cfg(test)]
#[path = "outside_turn_tests.rs"]
mod tests;
