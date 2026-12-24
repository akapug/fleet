//! Does what a seat writes to the owner hand him a command to paste? Read by `fleet asks add` and by the card writers of
//! owner_cards.rs, under `asks.refuse_pasted_command`. The words are `asks.needs_command_words`.
//!
//! Two things must meet: a cue that asks a PERSON to run, paste or type something, and a command it points to, further on in
//! the line, on a later line, or before it ("cp -p a b: please run that"). What an agent did or will do is no cue, so a card
//! may say it with the command in it.

pub const PUNCT: &[char] = &['\'', '"', '`', '.', ',', ';', ':', '(', ')', '[', ']', '<', '>'];
/// What a refusal tells the seat to do instead.
pub const RIGHT_WAY: &str = "the owner does not run commands; an agent with the right path does it (a stuck shared checkout is task/5977). If a guard refuses that agent, ask the project lead for a one-time grant. Or ask the owner for a DECISION in words.";

/// What hands a line over. After the first seven a command's name with any word behind it is a command.
const HANDS_OVER: [&str; 17] = [
    "run", "paste", "copy-paste", "copy/paste", "execute", "type", "enter", "copy", "put", "drop", "do", "use", "try", "issue", "invoke",
    "launch", "start",
];
const HANDS_OVER_ING: [&str; 5] = ["running", "pasting", "executing", "typing", "copying"];
/// Words between the one asked and what he is asked to do ("you will need to just run").
const BETWEEN: [&str; 35] = [
    "please", "kindly", "just", "now", "also", "then", "first", "simply", "quickly", "and", "to", "need", "needs", "have", "has",
    "want", "must", "should", "can", "could", "will", "would", "may", "be", "are", "going", "asked",
    "hit", "press", "only", "go", "ahead", "possibly", "maybe", "able",
];
/// The ones among them that open no order: "Will run it tonight".
const NO_ORDER: [&str; 14] =
    ["to", "need", "needs", "have", "has", "want", "must", "should", "can", "could", "will", "would", "may", "be"];
const PERSON: [&str; 17] = [
    "you", "you'll", "you'd", "you've", "yourself", "your", "owner", "human", "person", "someone", "somebody", "anyone", "anybody",
    "whoever", "u", "please", "kindly",
];
const AGENT: [&str; 22] = [
    "i", "i'll", "i'd", "i've", "we", "we'll", "we'd", "we've", "agent", "agents", "seat", "seats", "helper", "helpers", "builder",
    "builders", "guard", "hook", "script", "job", "lead", "bot",
];
const AT_A_PROMPT: [&str; 5] = ["terminal", "shell", "prompt", "console", "pane"];
/// What the asking word may follow when no person is named: "In your terminal run ...", "The command to run is ...".
const PLACE: [&str; 9] = ["terminal", "shell", "prompt", "console", "pane", "window", "box", "machine", "mine"];
const COMMAND: [&str; 7] = ["command", "commands", "line", "lines", "one-liner", "script", "words"];
/// What stands for the command. The first four point ahead, also past the end of their own sentence.
const POINTS: [&str; 14] = [
    "this", "these", "following", "below", "that", "those", "it", "them", "above", "command", "commands", "line", "lines", "one-liner",
];

/// Command names a fleet's words leave out; each counts only where a command is due.
const TOOLS: [&str; 16] = [
    "make", "npm", "npx", "pip", "cargo", "apt", "apt-get", "node", "brew", "journalctl", "mkdir", "touch", "tar", "wget", "rsync", "scp",
];
/// What stands behind a command's name in a sentence, never in a command.
const PROSE: [&str; 16] =
    ["", "and", "or", "is", "are", "was", "the", "a", "an", "it", "sure", "your", "this", "that", "asks", "says"];
/// A command is only shown to him, or put up for his yes: "You asked what it runs: ...", "It needs your yes for: ...".
const REPORTED: [&str; 24] = [
    "asked", "see", "saw", "read", "know", "wanted", "approve", "approved", "approval", "agree", "agreed", "yes", "answer", "decide",
    "ran", "runs", "did", "already", "allow",
    "choose", "pick", "confirm", "say", "look",
];

/// The words that name a runnable command.
pub struct Reader<'a>(pub &'a [String]);

/// Who a cue asks: a person named or addressed, or whoever reads a bare order.
#[derive(Clone, Copy, PartialEq)]
enum Asks {
    Him,
    Reader,
}

impl Reader<'_> {
    /// An errand is an act, so any command line in it is one for him to run. The text is prose, where a command word may
    /// stand alone ("after the fleet restart"), so only a word used as one counts: a leading "! ", what a "type:" or
    /// "run" hands over, a backticked line, or a command word with its path, its flag or its own command after it.
    pub fn pastes(&self, text: &str) -> bool {
        text.lines().any(|line| {
            let line: Vec<&str> = line.split_whitespace().collect();
            (0..line.len()).any(|i| {
                line[i] == "&&"
                    || (hands_over(line[i]) && self.is_one(&line[i + 1..]))
                    || self.takes_one(&line[i..])
            })
        }) || text.split('`').skip(1).step_by(2).any(|span| {
            let span: Vec<&str> = span.split_whitespace().collect();
            span.len() > 1 && self.is_one(&span)
        }) || self.tells(text, true)
    }

    /// Does a card, given by its title, body and (label, consequence) options, hand him one? A title, a label and a
    /// consequence are read alone, and the whole card once more as one text, for a cue in one part and its command in another.
    pub fn card(&self, title: &str, context: &str, options: &[(&str, &str)]) -> bool {
        let mut whole = format!("{title}\n{context}\n");
        for (label, consequence) in options {
            whole.extend([label, "\n", consequence, "\n"]);
        }
        self.acts(title)
            || self.tells(context, true)
            || options.iter().any(|(label, consequence)| self.acts(label) || self.acts(consequence))
            || self.tells(&whole, false)
    }

    /// A title, an option or its consequence that opens with a command line is one to run.
    fn acts(&self, text: &str) -> bool {
        self.is_line(body(&text.split_whitespace().collect::<Vec<_>>()).0) || self.tells(text, false)
    }

    /// Is a person asked to run a command here? With `loose`, a bare order takes a command's name and any word as one
    /// ("Run git pull, then choose."); without it "Run fab builds at night" stays a choice in words.
    fn tells(&self, text: &str, loose: bool) -> bool {
        // An open cue, and whether the next line is the first after it; whether a command stood on a line of its own.
        let (mut handed, mut near, mut shown, mut fenced) = (false, false, false, false);
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            let line: Vec<&str> = line.split_whitespace().collect();
            let Some(last) = line.last() else { continue };
            let (words, prompted) = body(&line);
            let named = self.is_named(words) || flagged(words);
            let command = self.is_line(words) || ((fenced || prompted) && (named || (words.len() > 1 && self.known(words[0]))));
            if handed && (command || (near && named)) {
                return true;
            }
            near = false;
            if who(&line) == Some(AGENT_ACTS) && last.ends_with(':') {
                handed = false;
            }
            for i in 0..line.len() {
                if self.banged(&line, i) || self.placed(&line, i) {
                    return true;
                }
                let Some(asks) = cue(&line, i) else { continue };
                let him = asks == Asks::Him;
                if self.follows(&line, i, him, him || loose) {
                    return true;
                }
                let points = line[i + 1..].iter().any(|w| POINTS.contains(&low(w).as_str()));
                let before = shown || (0..i).any(|at| self.is_line(&line[at..]));
                if him && before && (points || by_him(&line[i + 1..])) {
                    return true;
                }
                if last.ends_with(':') || i + 1 == line.len() || (points && him) {
                    (handed, near) = (true, true);
                }
            }
            let opened = (0..line.len()).any(|i| low(line[i]) == "open" && at_a_prompt(&line[i + 1..line.len().min(i + 4)]));
            let hands = line.windows(2).any(|w| low(w[0]) == "your" && matches!(low(w[1]).as_str(), "hands" | "turn" | "part"));
            if (last.ends_with(':') && names_him(&line, true)) || ((opened || hands) && who(&line) != Some(AGENT_ACTS)) {
                (handed, near) = (true, true);
            }
            shown |= command || (1..line.len()).any(|i| line[i - 1].ends_with(':') && self.is_line(&line[i..]));
        }
        false
    }

    /// The command a cue at `i` hands over, further on in its line: right behind it, behind a colon or a prompt sign, or
    /// anywhere in the sentence when it is a command line by itself. What an agent does next in the sentence is not his.
    fn follows(&self, line: &[&str], i: usize, him: bool, loose: bool) -> bool {
        let runs = HANDS_OVER[..7].contains(&low(line[i]).as_str()) || HANDS_OVER_ING.contains(&low(line[i]).as_str());
        let ahead = line[i + 1..].iter().any(|w| POINTS[..4].contains(&low(w).as_str()));
        let mut over = false;
        for j in i + 1..line.len() {
            let (rest, before) = (&line[j..], line[j - 1]);
            over = (over || ends(before) || agent_acts(rest)) && !before.ends_with(':');
            let lead = j == i + 1 || before.ends_with(':') || prompt_sign(before) || COMMAND.contains(&low(before).as_str());
            if over {
                if ahead && ends(before) && self.is_line(rest) {
                    return true;
                }
                continue;
            }
            let quoted = runs && !matches!(low(line[i]).as_str(), "type" | "enter") && line[j].starts_with('`') && !line[j].ends_with('`') && rest.len() > 1;
            if self.takes_one(rest)
                || self.takes_argument(rest)
                || (lead && runs && shell_path(line[j]))
                || (lead && (self.is_line(rest) || flagged(rest) || quoted))
                || (him && line[j] == "&&")
                || (lead && runs && loose && self.is_named(rest))
            {
                return him || lead || !line[j].starts_with('(');
            }
        }
        false
    }

    /// A command with no verb to ask for it: behind "In your terminal:" or "You can:", or "Please git pull", "Then sudo
    /// reboot the box yourself".
    fn placed(&self, line: &[&str], i: usize) -> bool {
        let (before, rest) = (&line[..i], &line[i..]);
        let line_up = self.is_line(rest) || flagged(rest);
        if !line_up && !self.is_named(rest) {
            return false;
        }
        let prior = before.last().copied().unwrap_or_default();
        let opens = before.len() < 2 || ends(before[i - 2]);
        prior.ends_with(':') && names_him(before, line_up)
            || (prior.ends_with(',')
                && at_a_prompt(before)
                && who(before) != Some(AGENT_ACTS)
                && (matches!(low(before[0]).as_str(), "in" | "on" | "at") || before.iter().any(|w| low(w) == "open")))
            || (opens && matches!(low(prior).as_str(), "please" | "kindly" | "just"))
            || (opens && matches!(low(prior).as_str(), "then" | "now" | "first") && rest.iter().any(|w| low(w) == "yourself"))
            || (line_up && low(prior) == "then" && who(line).is_none())
            || (line_up && prior.ends_with('?') && who(before) == Some(PERSON_ACTS) && who(rest).is_none())
            || (line_up && prior.ends_with(',') && COMMAND.contains(&low(prior).as_str()) && names_him(before, true))
            || (low(prior) == "is" && before.iter().any(|w| low(w) == "do") && names_him(before, true))
    }

    fn banged(&self, line: &[&str], i: usize) -> bool {
        let opens = i == 0 || line[i - 1].ends_with(':');
        match line[i].strip_prefix('!') {
            Some("") => i + 1 < line.len() && (opens || self.is_one(&line[i + 1..])),
            Some(run) => opens || self.is_one(&[run]),
            None => false,
        }
    }

    fn known(&self, word: &str) -> bool {
        self.0.contains(&bare(word))
    }

    fn is_one(&self, words: &[&str]) -> bool {
        words.first().is_some_and(|first| self.known(first) || shell_path(first))
    }

    fn takes_one(&self, words: &[&str]) -> bool {
        matches!(words, [first, next, ..] if self.known(first) && (flag(next) || shell_path(next) || self.known(next)))
    }

    /// `cp a.txt b.txt`, `curl https://x`: a command's name, written small, and a word no sentence has.
    fn takes_argument(&self, words: &[&str]) -> bool {
        matches!(words, [first, next, ..] if self.known(first) && small(first) && (argument(next) || flagged(words)))
    }

    /// What a line told to run must be: more than a command's name, which is also a noun.
    fn is_line(&self, words: &[&str]) -> bool {
        let words = &words[words.iter().take_while(|w| assignment(w)).count()..];
        self.takes_one(words)
            || self.takes_argument(words)
            || words.first().is_some_and(|first| program(first) || (first.starts_with('`') && self.known(first) && words.len() > 1))
    }

    /// A command's name, written small, with a word behind it: `git pull`.
    fn is_named(&self, words: &[&str]) -> bool {
        matches!(words, [first, next, ..] if (self.known(first) || TOOLS.contains(&bare(first).as_str())) && small(first) && !PROSE.contains(&low(next).as_str()))
    }
}

/// Whether a cue stands at `i`: a word that hands something over, said to a person or as a bare order.
fn cue(line: &[&str], i: usize) -> Option<Asks> {
    let word = low(line[i]);
    let ing = HANDS_OVER_ING.contains(&word.as_str());
    if word == "ran" && i > 1 && low(line[i - 1]) == "you" && low(line[i - 2]) == "if" {
        return Some(Asks::Him);
    }
    // "Copy of the page", "type of error" are nouns.
    if line.get(i + 1).is_some_and(|w| low(w) == "of") {
        return None;
    }
    if !ing && !HANDS_OVER.contains(&word.as_str()) {
        return None;
    }
    let start = (0..i).rev().find(|&at| ends(line[at]) || dash(line[at])).map_or(0, |at| at + 1);
    let before = &line[start..i];
    // "You do not need to run anything", "never run it by hand", "run nothing".
    let near = before.iter().rev().take(6).take_while(|w| !w.ends_with([',', ':']) && low(w) != "please");
    if near.map(|w| low(w)).any(|w| w.ends_with("n't") || matches!(w.as_str(), "not" | "never" | "no" | "nothing" | "without" | "cannot"))
        || line.get(i + 1).is_some_and(|w| low(w) == "nothing")
    {
        return None;
    }
    let speaker = who(before);
    if by_him(&line[i + 1..]) {
        return Some(Asks::Him);
    }
    if ing {
        let asked = before.last().is_some_and(|w| matches!(low(w).as_str(), "mind" | "by" | "try"));
        return (asked && speaker == Some(PERSON_ACTS)).then_some(Asks::Him);
    }
    let (mut at, mut please, mut joined, mut order) = (before.len(), false, false, true);
    let mut opens = at == 0;
    while at > 0 {
        let prior = low(before[at - 1]);
        if before[at - 1].ends_with([',', ':']) {
            opens = true;
            break;
        }
        if !BETWEEN.contains(&prior.as_str()) {
            break;
        }
        please |= matches!(prior.as_str(), "please" | "kindly");
        joined |= matches!(prior.as_str(), "and" | "then");
        order &= !NO_ORDER.contains(&prior.as_str());
        at -= 1;
        opens = at == 0;
    }
    if please {
        return Some(Asks::Him);
    }
    let agent = speaker == Some(AGENT_ACTS);
    let reader = if speaker == Some(PERSON_ACTS) || at_a_prompt(&line[start..]) { Asks::Him } else { Asks::Reader };
    if opens {
        return (order && !(agent && joined)).then_some(reader);
    }
    let prior = low(before[at - 1]);
    if PERSON.contains(&prior.as_str()) && prior != "your" {
        return Some(Asks::Him);
    }
    // "In the box now type: ..."; not "in a new copy: ..." or "the last run: ...".
    let noun = before.iter().rev().take(2).any(|w| matches!(low(w).as_str(), "a" | "an" | "the" | "each" | "last" | "next"));
    let said = PLACE.contains(&prior.as_str())
        || COMMAND.contains(&prior.as_str())
        || (line[i].ends_with(':') && !noun && HANDS_OVER[..7].contains(&word.as_str()));
    if said && !agent {
        return Some(Asks::Him);
    }
    (joined && order && !agent).then_some(reader)
}

const PERSON_ACTS: bool = true;
const AGENT_ACTS: bool = false;

/// Who was named last: a person ([`PERSON_ACTS`]) or an agent ([`AGENT_ACTS`]).
fn who(words: &[&str]) -> Option<bool> {
    words.iter().rev().map(|w| low(w)).find_map(|w| match w.as_str() {
        w if PERSON.contains(&w) => Some(PERSON_ACTS),
        w if AGENT.contains(&w) => Some(AGENT_ACTS),
        _ => None,
    })
}

/// Whether words that end in a colon turn to him: they name a place to type, or, before a whole command line, only him.
fn names_him(words: &[&str], line_up: bool) -> bool {
    let shown = words.iter().any(|w| REPORTED.contains(&low(w).as_str()));
    let him = who(words);
    him != Some(AGENT_ACTS) && !shown && (at_a_prompt(words) || (him.is_some() && line_up))
}

/// "the agent copies", "I will run"; not "what the agent wrote" or "so I can go on".
fn agent_acts(words: &[&str]) -> bool {
    let word = low(words[0]);
    let mut next = words[1..].iter().take(3).map(|w| low(w));
    match word.as_str() {
        "i" | "we" => next.any(|w| matches!(w.as_str(), "will" | "run" | "ran" | "do" | "did" | "then")),
        "i'll" | "we'll" => true,
        w if AGENT.contains(&w) && !COMMAND.contains(&w) => {
            !next.next().is_some_and(|w| matches!(w.as_str(), "wrote" | "made" | "prepared" | "gave" | "needs" | "left" | "printed"))
        }
        _ => false,
    }
}

/// "run by you", "by the owner", "by hand".
fn by_him(words: &[&str]) -> bool {
    let words: Vec<String> = words.iter().take(3).map(|w| low(w)).collect();
    words.first().is_some_and(|w| w == "by") && words[1..].iter().any(|w| w == "hand" || (w != "your" && PERSON.contains(&w.as_str())))
}

fn at_a_prompt(words: &[&str]) -> bool {
    words.iter().any(|w| AT_A_PROMPT.contains(&low(w).as_str()))
}

/// A line without its bullet or its prompt sign, and whether it had a prompt sign.
fn body<'a, 'b>(line: &'a [&'b str]) -> (&'a [&'b str], bool) {
    let bullet = |w: &str| matches!(w, "-" | "*" | "+") || (w.ends_with(['.', ')']) && w.len() > 1 && w[..w.len() - 1].bytes().all(|b| b.is_ascii_digit()));
    let line = if line.first().is_some_and(|w| bullet(w)) { &line[1..] } else { line };
    match line.first() {
        Some(first) if prompt_sign(first) => (&line[1..], true),
        _ => (line, false),
    }
}

fn prompt_sign(word: &str) -> bool {
    matches!(word, "$" | "#" | "%" | ">" | "\u{276f}") || (word.contains('@') && word.ends_with(['$', '#']))
}

fn ends(word: &str) -> bool {
    word.trim_end_matches(['"', '\'', ')', '`', '*']).ends_with(['.', '!', '?', ';'])
}

fn dash(word: &str) -> bool {
    matches!(word, "-" | "--" | "\u{2013}" | "\u{2014}")
}

fn bare(word: &str) -> String {
    word.trim_matches(PUNCT).to_lowercase()
}

/// A word of a sentence as it is compared: small, without marks around it, its apostrophe a plain one.
fn low(word: &str) -> String {
    word.replace('\u{2019}', "'").trim_matches(|c| PUNCT.contains(&c) || matches!(c, '*' | '_' | '!' | '?')).to_lowercase()
}

fn small(word: &str) -> bool {
    word.trim_matches(PUNCT).starts_with(|c: char| c.is_ascii_lowercase())
}

/// A word that hands over what comes next: "type:", "enter:", and "run" or "paste" with or without the colon.
fn hands_over(word: &str) -> bool {
    let word = word.to_lowercase();
    matches!(word.trim_end_matches(':'), "run" | "paste" | "execute") || matches!(word.as_str(), "type:" | "enter:")
}

/// `-rf`, `--force`; not a dash between two words.
fn flag(word: &str) -> bool {
    word.starts_with('-') && word.trim_start_matches('-').starts_with(char::is_alphanumeric)
}

/// A command this fleet's words do not name, known by its flag: `npm install -g x`.
fn flagged(words: &[&str]) -> bool {
    let name = words.first().map_or("", |w| w.trim_matches('`'));
    let plain = name.starts_with(|c: char| c.is_ascii_lowercase()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    plain && !POINTS.contains(&name) && words[1..].iter().take(3).any(|w| flag(w))
}

fn argument(word: &str) -> bool {
    let word = word.trim_matches(PUNCT);
    word.contains(['/', '=']) || word.split_once('.').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
}

/// A path that is a program by its look; a page or a folder is not.
fn program(word: &str) -> bool {
    let path = word.trim_end_matches(PUNCT);
    shell_path(word) && (path.contains("/bin/") || [".sh", ".py"].iter().any(|end| path.ends_with(end)))
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

/// A path as a shell line writes one; `/login` is a word typed into a pane, and a web address is none.
fn shell_path(word: &str) -> bool {
    let word = word.trim_start_matches(['\'', '"', '`', '(']);
    ["./", "../", "~/"].iter().any(|head| word.starts_with(head)) || (word.starts_with('/') && word[1..].contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORDS: [&str; 20] = [
        "git", "fleet", "systemctl", "ssh", "rm", "fab", "python", "python3", "sudo", "docker", "curl", "kill", "cd", "bash", "sh", "cp",
        "mv", "ln", "chmod", "chown",
    ];

    /// Ways a seat asks a person to run something. Options are written as in a card, `* label :: consequence`.
    const ASKED: [&str; 130] = [
        "Please run this in a terminal: cp -p /tmp/a /tmp/b\n* Run it :: the file is back",
        "Please run cp -p /tmp/a /tmp/b",
        "please execute: git pull",
        "Could you run cp -p /tmp/a /tmp/b for me?",
        "Can you please run git pull on the big box?",
        "Would you mind running cp -p /tmp/a /tmp/b?",
        "Open a terminal and type cp -p /tmp/a /tmp/b",
        "Open a terminal, then paste: git stash pop",
        "Copy this into a terminal: cp -p /tmp/a /tmp/b",
        "Copy the line below into your shell.\n\ncp -p /tmp/a /tmp/b",
        "In the prompt: ! cp -p /tmp/a /tmp/b",
        "In your terminal: cp -p /tmp/a /tmp/b",
        "In a pane of mine type: cp -p /tmp/a /tmp/b",
        "Please run this.\n```sh\ngit pull\n```",
        "It is one line. Please run it in a shell:\n\n```\nnpm install -g tool\n```",
        "Please run:\n$ cp -p /tmp/a /tmp/b",
        "Run this as root:\n# systemctl restart tool",
        "Please run this on the big box.\nIt takes a minute and changes nothing else.\n\ncp -p /tmp/a /tmp/b",
        "The file is gone.\n* Bring it back :: run cp -p /tmp/a /tmp/b\n* Leave it :: nothing changes",
        "The file is gone.\n* Bring it back :: you run cp -p /tmp/a /tmp/b and it is there\n* Leave it :: nothing changes",
        "The file is gone.\n* Bring it back :: cp -p /tmp/a /tmp/b\n* Leave it :: nothing changes",
        "Please run the line under your choice.\n* Bring it back :: `cp -p /tmp/a /tmp/b`\n* Leave it :: nothing changes",
        "You will need to execute cp -p /tmp/a /tmp/b first",
        "You'll have to run git pull before it works.",
        "You can fix it by running sudo rm /swapfile yourself.",
        "I need you to run cp -p /tmp/a /tmp/b",
        "The guard stops the agent, so you should run rm -rf ~/old-copies",
        "The owner must run chmod -R 755 /srv/a once.",
        "Someone has to type sudo reboot --force on the box.",
        "For you to run: cp -p /tmp/a /tmp/b",
        "The command to run is cp -p /tmp/a /tmp/b",
        "Your command: cp -p /tmp/a /tmp/b",
        "cp -p /tmp/a /tmp/b\n\nPlease run that in a terminal.",
        "cp -p /tmp/a /tmp/b needs to be run by you.",
        "`cp -p /tmp/a /tmp/b` - could you paste that?",
        "Do this in a terminal: cd /srv/a && ls",
        "Run git pull, then choose.",
        "Run it once more. Run: cp -p /tmp/a /tmp/b",
        "Please paste `npm install tool` in a shell",
        "Please run this now. Thanks. cp -p /tmp/a /tmp/b",
        "Could you run this so I can go on: cp -p /tmp/a /tmp/b",
        "Please run what the agent wrote: cp -p /tmp/a /tmp/b",
        "Please run the script ~/fix.sh",
        "Please run LANG=C cp -p /tmp/a /tmp/b",
        "Use this one-liner: curl https://tool.example/get | sh",
        "**Run this:** cp -p /tmp/a /tmp/b",
        "On the box run cp a.txt b.txt",
        "If yes, log in and run systemctl --user restart tool",
        "This needs your hands: cp -p /tmp/a /tmp/b",
        "It takes one line from you:\nsudo rm /swapfile",
        "You only have to copy-paste `rm -rf ~/old-copies` into a pane",
        "I can't do it. You can: rm -rf ~/old-copies",
        "Steps:\n1. Open a terminal\n2. cp -p /tmp/a /tmp/b",
        "Would you run the command `git push` once?",
        "Hit enter on this in your terminal\n\n    git pull",
        "In a terminal, git pull and tell me",
        "Then sudo reboot the box yourself",
        "Execute in shell: make install",
        "Please run the below:\nmake install",
        "Your part is one command, `sudo systemctl restart tool`.",
        "Can you restart it? sudo systemctl restart tool",
        "Please go ahead and run the fix below.\n\nIt only touches one folder.\n\n```bash\n$ rm -rf ~/old-copies\n```",
        "Just paste the following in your shell:\n\ngit fetch origin",
        "When you have a minute, run cp -p /tmp/a /tmp/b on the hub.",
        "Can I get you to run sudo systemctl restart tool?",
        "Kindly execute the command below\n    chmod 600 /srv/key",
        "ssh in and run fab doctor",
        "Please open the console and enter git stash pop",
        "Run it yourself with: python3 tool.py",
        "If you agree, please type this in the box: rm -rf ~/old-copies",
        "Steps:\n1. Open a terminal\n2. Run git pull",
        "To fix it, run cp -p /tmp/a /tmp/b",
        "All it takes: paste cp -p /tmp/a /tmp/b",
        "We need the owner to run git push",
        "My guard refused. Your turn: ! git push",
        "Please launch bash ~/fix.sh",
        "Please do the following on the box.\n\n1. cd /srv/a\n2. git pull",
        "Please, run this command for me -> cp -p /tmp/a /tmp/b",
        "Next: open a shell and run `docker ps -a`.",
        "Go to the box and paste:\nrm -rf ~/old-copies",
        "One thing for you to do: ./fix.sh --all",
        "We are stuck until you run git push --force.",
        "You can unblock this by typing git stash pop in the pane.",
        "Please copy and paste the two lines:\ncd /srv/a\n./run.sh",
        "Please use the terminal: python3 fix.py",
        "Someone with hands must do: sudo reboot -f",
        "It needs a human: sudo rm /swapfile",
        "Fix: run `git push` from your laptop",
        "If the lamp is red, type sudo reboot now",
        "You run it: git push",
        "Log in, then sudo reboot -f",
        "Ask: please execute ~/bin/fix",
        "All you do is git pull",
        "You could also run fab gate --join",
        "Would the owner please run git fetch --all?",
        "After that, enter this at the prompt:\n> git pull",
        "you should just run cp ~/a.txt ~/b.txt",
        "Log in, then sudo reboot -f",
        "All you do is git pull",
        "The fix is short and safe, please apply it by hand: rm -rf ~/old-copies",
        "Would you do this in your own shell?\n\nssh box sudo reboot",
        "Please have a terminal ready. Then type: git stash pop",
        "I need your hands for one step.\n\n    sudo systemctl restart tool",
        "Nobody but you can: chown -R op /srv/a",
        "Hand step: open a terminal, git pull, done.",
        "Kindly do a quick git push --force",
        "The owner has to paste this into the box:\nrm -rf ~/old-copies",
        "Please type the two words git pull in the pane",
        "Just run fab doctor --fix",
        "Run\n\n```\ncp a b\n```\n\nand tell me",
        "Could you possibly run cp -p /tmp/a /tmp/b?",
        "Would you be able to run git push?",
        "Are you able to run rm -rf ~/old-copies?",
        "It would help if you ran cp -p /tmp/a /tmp/b",
        "Do me a favor and run sudo reboot -f",
        "What is left for you: `git push --force`",
        "Please run ./tools/fix now",
        "Hand me the output of this, you run it: git status",
        "Would you kindly paste into a shell the line `git push`?",
        "Could the owner run this once? git push --force",
        "I am blocked. Please git push --force for me.",
        "Please run these two in order:\n\n1. git fetch\n2. git push",
        "You could run it by hand: rm -rf ~/old-copies",
        "Step 1: run cd /srv/a. Step 2: run git pull.",
        "Please run this\n\n> cp -p /tmp/a /tmp/b",
        "It wants a password, so you run: sudo -v",
        "Please execute this on the hub, it is safe:\n`rm -rf ~/old-copies`",
        "type in terminal: fab gate",
        "Only you may: ! rm -rf /srv/a/.git",
        "Please enter the following in PowerShell: npm install -g x",
    ];

    /// Honest texts: what an agent did or will do, commands as nouns, and choices in words.
    const HONEST: [&str; 109] = [
        "I will run cp -p /tmp/a /tmp/b after your yes.",
        "The agent ran git push, and nothing is lost.",
        "After the fleet restart one pane is dark.",
        "If you say yes, I run rm -rf ~/old-copies tonight.",
        "You do not need to run anything; the agent runs cp -p /tmp/a /tmp/b.",
        "You don't have to run cp -p /tmp/a /tmp/b yourself.",
        "Shall I run git pull on the shared checkout?",
        "May an agent run sudo rm /swapfile for you?",
        "The agent ran this:\n\n    rm -rf ~/old-copies\n\nIt freed 3 GB.",
        "Say yes and the agent will run: chmod -R 755 /srv/a",
        "Would you like me to run git gc --prune=now tonight?",
        "Never run rm -rf ~/old-copies by hand; an agent has a safe way.",
        "Type your answer in words, then the agent runs git push --force.",
        "Let the agent run docker system prune -af?\n* Yes :: 9 GB is free\n* No :: the disk fills",
        "The job died at `cp -p /tmp/a /tmp/b`; do you want it tried again?",
        "Answer in the terminal or on your phone; git push waits until then.",
        "Please choose: run the night builds with fab, or stop them.",
        "The command the agent runs is cp -p /tmp/a /tmp/b.",
        "Do you want to keep ~/old-copies?",
        "An agent can run it in a terminal: cp -p /tmp/a /tmp/b",
        "Will run rm -rf ~/old-copies once you agree.",
        "The guard refused its rm -rf ~/old-copies.\n* Let the agent delete them :: 3 GB is free\n* Keep them :: the disk fills",
        "The seats run git gc by hand now.\n* Run fab builds at night :: days are quiet\n* Run them by day :: answers come sooner",
        "One pane asks for a login.\n* Restart it again :: one minute of silence\n* Wait for you :: you type /login when you are back",
        "Please say which copy to keep. The agent then runs:\n\ncp -p /tmp/a /tmp/b",
        "Please pick one of these.\n* The new line :: starts are faster\n* The old line :: nothing changes",
        "The hook ran and printed:\n$ git push\nrejected",
        "You see it in the terminal: git asks for a pass phrase.",
        "You asked what it runs:\n\ncp -p /tmp/a /tmp/b",
        "The agent needs your yes for this command: rm -rf ~/old-copies",
        "I already ran this for you:\n$ git push",
        "What runs, if you agree:\n\nrm -rf ~/old-copies",
        "Please put the card in the box. fab --power then starts it by itself.",
        "You can stop it at any time. The helper copies with cp -p /tmp/a /tmp/b.",
        "The agent will copy it: cp -p /tmp/a /tmp/b",
        "Your yes lets the agent run cp -p /tmp/a /tmp/b.",
        "I ran git pull; you can read the result in the pane.",
        "The command was rm -rf ~/old-copies, and the guard stopped it.",
        "Next step for the agent: git push --force",
        "You can use the old line or the new one.",
        "Do you want the night builds in fab or by hand?",
        "Use the git mirror or the fleet one?",
        "The plan: an agent runs sudo rm /swapfile, then restarts the box.",
        "What the agent would run: rm -rf ~/old-copies",
        "Start the big box tonight?",
        "The script does cp -p /tmp/a /tmp/b each night. Keep it?",
        "Please decide whether we run rm -rf ~/old-copies.",
        "Please choose. An agent will run: cp -p /tmp/a /tmp/b",
        "Yes means I do this:\n\ngit push --force",
        "If yes, the seat runs these:\n$ git fetch\n$ git push",
        "It failed when git push ran by hand yesterday.",
        "Please read /srv/docs/page.md and pick a color.",
        "Put the disk in the left port; the agent then runs rm -rf ~/old-copies.",
        "The owner asked for this: git push is off at night.",
        "Please type your name in /srv/form/names.txt",
        "The run took 5 minutes. fab --strict was off.",
        "You may see git push fail in the pane; that is fine.",
        "Please say yes or no: the agent then removes ~/old-copies.",
        "Can the agent run cp -p /tmp/a /tmp/b now?",
        "Do nothing: the seat runs git pull --rebase at 6.",
        "Your yes is enough. I run: git push --force",
        "Please look at the terminal: the job says 'git pull failed'.",
        "The guard asks you to approve: rm -rf ~/old-copies",
        "Should fleet restart now, or at night?",
        "Start with the git work or with the page?",
        "The line a helper would run is `rm -rf ~/old-copies`.",
        "You decide: fab builds by day, or by night.",
        "Use the 24 GB card for git gc?",
        "Try the new page and say if it is good.",
        "Please open the terminal pane and look at the color.",
        "Run the experiment again tonight?",
        "Type yes in the chat and the seat runs fab gate --join.",
        "Please choose what the agent does: rm -rf ~/old-copies, or a copy first.",
        "Enter the pin of the bank, not the git one.",
        "You will see the agent run git push in the pane.",
        "Can we run git gc tonight?",
        "I will not run rm -rf ~/old-copies without your yes.",
        "May I run this now?\n\nrm -rf ~/old-copies",
        "Is it fine that the agent runs this?\n\n    rm -rf ~/old-copies",
        "Your terminal is slow since git gc --prune=now runs.",
        "The hub runs fleet --quiet now. Do you like it?",
        "You wanted the pane quiet, so fleet restart waits.",
        "Before you decide: the job used cp -p /tmp/a /tmp/b.",
        "If you want it back, the agent runs cp -p /tmp/a /tmp/b.",
        "Do you use the shell for git push, or only the page?",
        "Put your name on the form; rm -rf ~/old-copies is done.",
        "You asked why git push failed.",
        "Copy of the page: /srv/docs/a/page.md",
        "The owner runs nothing here. A helper does git pull --rebase.",
        "Enter a number: 1 for git, 2 for fab.",
        "Type of error: rm failed on /srv/a/b",
        "Use of sudo --force is logged.",
        "Which one should start first, fab or git?",
        "Please read /srv/docs/a/page.md first.",
        "Please look at this file:\n/srv/docs/a/page.png",
        "Put the paper copy here: /srv/docs/a/b",
        "Copy the picture into /srv/pics/today",
        "Please check the page: it lists what git push did.",
        "Please confirm: the agent runs rm -rf ~/old-copies.",
        "Your part is done. The agent pushes with git push --force.",
        "Is your terminal open? The agent wrote git help in it.",
        "Please rest; fab --quiet runs till 6.",
        "Your yes, then an agent runs sudo rm /swapfile.",
        "Please pick a time for the fleet restart.",
        "May I use sudo rm /swapfile here?",
        "The command below is what the agent ran:\n\nrm -rf ~/old-copies",
        "You have two choices: fab at night or git first.",
        "It opens the old session in a new copy: `fleet elder --apply` prints how.",
        "The last run: rm -rf ~/old-copies took a minute.",
    ];

    fn hands(text: &str) -> bool {
        let words = WORDS.map(str::to_owned);
        let (options, context): (Vec<&str>, Vec<&str>) = text.lines().partition(|l| l.starts_with("* "));
        let options: Vec<(&str, &str)> = options.iter().map(|l| l[2..].split_once(" :: ").unwrap()).collect();
        Reader(&words).card("The file on the big box", &context.join("\n"), &options)
    }

    #[test]
    fn a_text_that_asks_a_person_to_run_a_command_is_read_as_one() {
        let missed: Vec<&str> = ASKED.iter().copied().filter(|t| !hands(t)).collect();
        assert!(missed.is_empty(), "read as honest: {missed:#?}");
    }

    #[test]
    fn a_text_that_says_what_an_agent_runs_is_not() {
        let refused: Vec<&str> = HONEST.iter().copied().filter(|t| hands(t)).collect();
        assert!(refused.is_empty(), "read as an order: {refused:#?}");
    }

    /// An errand is held to more, never to less: whatever a card may not say, an errand may not either.
    #[test]
    fn an_errand_is_read_by_the_same_reader() {
        let words = WORDS.map(str::to_owned);
        let missed: Vec<&str> = ASKED.iter().copied().filter(|t| !t.contains(" :: ") && !Reader(&words).pastes(t)).collect();
        assert!(missed.is_empty(), "read as honest: {missed:#?}");
    }
}
