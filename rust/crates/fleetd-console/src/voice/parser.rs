//! The lines of the model as they stream in: sentences to speak, and the @ lines that are never read out.

use super::her_words::{clean_spoken_talk, is_self_talk, looks_like_json, to_him};

/// Maximum `@look` directives accepted per model turn (Contract §1).
pub(crate) const MAX_LOOKS_PER_TURN: usize = 3;
/// Maximum `@ask` directives accepted per model turn (Contract §0c).
pub(crate) const MAX_ASKS_PER_TURN: usize = 2;
/// Maximum `@pass` directives accepted per model turn (Contract §1).
pub(crate) const MAX_PASSES_PER_TURN: usize = 1;

/// Parsed `@look` directive kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LookKind {
    Landed,
    Tasks,
    Lead,
    Said,
    Agents,
    Computers,
    /// `@find QUESTION`: the search of `find`, with every reading.
    Find,
}

impl LookKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Landed => "landed",
            Self::Tasks => "tasks",
            Self::Lead => "lead",
            Self::Said => "said",
            Self::Agents => "agents",
            Self::Computers => "computers",
            Self::Find => "find",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LookCmd {
    pub kind: LookKind,
    pub arg: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PassCmd {
    pub target: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AskCmd {
    pub target: String,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Directive {
    Look(LookCmd),
    Ask(AskCmd),
    Pass(PassCmd),
    Quiet,
}

/// Events emitted incrementally by [`TalkStreamParser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StreamEvent {
    Sentence(String),
    Directive(Directive),
}

/// Incremental parser for plain-text-first + `@` directive streaming output.
///
/// - Strips `<think>...</think>` blocks if a model emits them despite thinking-off knobs.
/// - Holds back any line starting with `@` (or leading whitespace at line start) until `\n` or EOF
///   so partial `@loo` / `@pas` tokens are NEVER spoken.
/// - Emits finished sentences the moment a sentence boundary arrives.
/// - Parses sloppy `@look` / `@pass` lines (`PROJECT|`, `SEAT|`, `project: seat`), enforces
///   at most 3 `@look` and 1 `@pass`, and silently drops unknown `@` lines.
pub(crate) struct TalkStreamParser {
    in_think: bool,
    think_buf: String,
    at_line_start: bool,
    holding_at_line: bool,
    holding_fence: bool,
    json_skip: fleetd_infra::json::JsonObjectSkipper,
    saw_json: bool,
    saw_self_talk: bool,
    unsure: bool,
    somebody_named: bool,
    line_buf: String,
    spoken_buf: String,
    look_count: usize,
    ask_count: usize,
    pass_count: usize,
}

impl TalkStreamParser {
    pub(crate) fn new() -> Self {
        Self {
            in_think: false,
            think_buf: String::new(),
            at_line_start: true,
            holding_at_line: false,
            holding_fence: false,
            json_skip: fleetd_infra::json::JsonObjectSkipper::default(),
            saw_json: false,
            saw_self_talk: false,
            unsure: false,
            somebody_named: false,
            line_buf: String::new(),
            spoken_buf: String::new(),
            look_count: 0,
            ask_count: 0,
            pass_count: 0,
        }
    }

    pub(crate) fn saw_json(&self) -> bool {
        self.saw_json
    }

    /// The model talked to itself, and none of it was spoken.
    pub(crate) fn saw_self_talk(&self) -> bool {
        self.saw_self_talk
    }

    /// What it told itself is that it does not know what he means.
    pub(crate) fn unsure(&self) -> bool {
        self.unsure
    }

    /// The sentence being written, once the page can cut its first part off it: `pieces` in console_voice.js, the same measures.
    pub(super) fn opening(&self) -> Option<&str> {
        let said = self.spoken_buf.trim();
        let mark = said.char_indices().skip(12).find(|&(at, c)| ",;:".contains(c) && said[at + 1..].starts_with(char::is_whitespace))?.0;
        (said.chars().count() > 40 && said[mark + 1..].trim().chars().count() >= 8).then_some(said)
    }

    pub(crate) fn push(&mut self, chunk: &str, out: &mut Vec<StreamEvent>) {
        if chunk.is_empty() {
            return;
        }
        // Filter <think>...</think> blocks cleanly even across chunk boundaries.
        let filtered = self.filter_think(chunk);
        for ch in filtered.chars() {
            if self.holding_fence {
                if ch == '\n' {
                    self.holding_fence = false;
                    self.at_line_start = true;
                    self.line_buf.clear();
                }
                continue;
            }
            if self.json_skip.active() {
                if self.json_skip.step(ch) {
                    self.at_line_start = true;
                    self.line_buf.clear();
                }
                continue;
            }
            if self.holding_at_line {
                if ch == '\n' && !(self.line_buf.contains("<function=") && !self.line_buf.contains("</function>")) {
                    let raw = std::mem::take(&mut self.line_buf);
                    self.holding_at_line = false;
                    self.at_line_start = true;
                    self.emit_directive(&raw, out);
                } else {
                    self.line_buf.push(ch);
                }
                continue;
            }

            if self.at_line_start {
                if ch == '\n' {
                    self.line_buf.clear();
                    self.flush_line_break_sentence(out);
                    continue;
                }
                if ch == ' ' || ch == '\t' || ch == '\r' {
                    self.line_buf.push(ch);
                    continue;
                }
                if ch == '`' && self.line_buf.trim().chars().all(|c| c == '`') {
                    self.line_buf.push('`');
                    if self.line_buf.trim() == "```" {
                        self.holding_fence = true;
                        self.at_line_start = false;
                        self.line_buf.clear();
                    }
                    continue;
                }
                if ch == '@' {
                    // Flush any finished speech sitting before this directive line.
                    self.flush_remaining_speech(out);
                    self.line_buf.clear();
                    self.line_buf.push('@');
                    self.holding_at_line = true;
                    self.at_line_start = false;
                    continue;
                }
                // A call in the form the model learned elsewhere, over several lines: no word of it is speech.
                if ch == '<' {
                    self.flush_remaining_speech(out);
                    self.line_buf.clear();
                    self.line_buf.push('<');
                    self.holding_at_line = true;
                    self.at_line_start = false;
                    continue;
                }
                if ch == '{' {
                    self.flush_remaining_speech(out);
                    self.line_buf.clear();
                    self.json_skip.start();
                    self.saw_json = true;
                    self.at_line_start = false;
                    continue;
                }
                // Not an `@`, fence, or JSON line: flush any held leading whitespace/backticks into spoken buffer.
                self.at_line_start = false;
                if !self.line_buf.is_empty() {
                    let held = std::mem::take(&mut self.line_buf);
                    if held.trim().is_empty() {
                        if !self.spoken_buf.is_empty() && !self.spoken_buf.ends_with(' ') {
                            self.spoken_buf.push(' ');
                        }
                    } else {
                        for hc in held.chars() {
                            self.push_spoken_char(hc, out);
                        }
                    }
                }
                self.push_spoken_char(ch, out);
                continue;
            }

            if ch == '\n' {
                self.at_line_start = true;
                self.flush_line_break_sentence(out);
                continue;
            }
            if ch == '@' && self.spoken_buf.trim().is_empty() {
                self.spoken_buf.clear();
                self.line_buf.clear();
                self.line_buf.push('@');
                self.holding_at_line = true;
                continue;
            }
            if ch == '{' && self.spoken_buf.trim().is_empty() {
                self.spoken_buf.clear();
                self.json_skip.start();
                self.saw_json = true;
                continue;
            }
            self.push_spoken_char(ch, out);
        }
    }

    pub(crate) fn finish(&mut self, out: &mut Vec<StreamEvent>) {
        if !self.in_think && !self.think_buf.is_empty() {
            let rem = std::mem::take(&mut self.think_buf);
            if !self.json_skip.active() && !self.holding_fence {
                for ch in rem.chars() {
                    if !self.holding_at_line && ch != '\n' {
                        self.push_spoken_char(ch, out);
                    }
                }
            }
        }
        if self.holding_at_line {
            let raw = std::mem::take(&mut self.line_buf);
            self.holding_at_line = false;
            self.emit_directive(&raw, out);
        }
        if !self.json_skip.active() {
            self.flush_remaining_speech(out);
        } else {
            self.spoken_buf.clear();
        }
    }

    fn filter_think(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        self.think_buf.push_str(chunk);
        loop {
            if self.in_think {
                if let Some(pos) = self.think_buf.find("</think>") {
                    self.think_buf.drain(..pos + 8);
                    self.in_think = false;
                    continue;
                }
                // Keep at most 7 trailing bytes in case `</think>` spans chunks.
                if self.think_buf.len() > 7 {
                    let drop_to = self.think_buf.floor_char_boundary(self.think_buf.len() - 7);
                    self.think_buf.drain(..drop_to);
                }
                break;
            }
            if let Some(pos) = self.think_buf.find("<think>") {
                out.push_str(&self.think_buf[..pos]);
                self.think_buf.drain(..pos + 7);
                self.in_think = true;
                continue;
            }
            // Hold back a potential partial `<think` tag at the very end.
            let hold = partial_tag_suffix(&self.think_buf, "<think>");
            let emit_end = self.think_buf.len() - hold;
            if emit_end > 0 {
                out.push_str(&self.think_buf[..emit_end]);
                self.think_buf.drain(..emit_end);
            }
            break;
        }
        out
    }

    fn push_spoken_char(&mut self, ch: char, out: &mut Vec<StreamEvent>) {
        // If the previous char was sentence-ending punctuation and now whitespace arrives, emit!
        if ch.is_whitespace() && self.ends_with_sentence_punct() {
            let raw = std::mem::take(&mut self.spoken_buf);
            self.emit_cleaned_sentence(&raw, out);
            return;
        }
        self.spoken_buf.push(ch);
    }

    fn flush_line_break_sentence(&mut self, out: &mut Vec<StreamEvent>) {
        if self.ends_with_sentence_punct() {
            let raw = std::mem::take(&mut self.spoken_buf);
            self.emit_cleaned_sentence(&raw, out);
        } else if !self.spoken_buf.is_empty() && !self.spoken_buf.ends_with(' ') {
            self.spoken_buf.push(' ');
        }
    }

    fn flush_remaining_speech(&mut self, out: &mut Vec<StreamEvent>) {
        if self.spoken_buf.trim().is_empty() {
            self.spoken_buf.clear();
            return;
        }
        let raw = std::mem::take(&mut self.spoken_buf);
        // Handle any embedded `@look` / `@pass` that a sloppy model appended on the same line.
        if let Some((before, at_rest)) = split_inline_directive(&raw) {
            if !before.trim().is_empty() {
                self.emit_cleaned_sentence(before, out);
            }
            self.emit_directive(at_rest, out);
            return;
        }
        self.emit_cleaned_sentence(&raw, out);
    }

    fn ends_with_sentence_punct(&self) -> bool {
        let trimmed = self.spoken_buf.trim_end_matches(['"', '\'', ')', ']']);
        let Some(last) = trimmed.chars().last() else {
            return false;
        };
        if !matches!(last, '.' | '?' | '!') {
            return false;
        }
        // Require at least two alphanumeric chars before punctuation so bare "." or "1." doesn't emit.
        let alpha_count = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
        if alpha_count < 2 {
            return false;
        }
        if last == '.' {
            // Avoid splitting common abbreviations like "Mr.", "Dr.", "Ms.", "vs.", "etc.".
            let word = trimmed
                .trim_end_matches('.')
                .rsplit(|c: char| !c.is_ascii_alphabetic())
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(word.as_str(), "mr" | "mrs" | "ms" | "dr" | "st" | "vs" | "eg" | "ie") {
                return false;
            }
            // Avoid splitting numbered list prefixes like "1."
            if trimmed.trim_end_matches('.').chars().all(|c| c.is_ascii_digit() || c.is_whitespace()) {
                return false;
            }
        }
        true
    }

    fn emit_cleaned_sentence(&mut self, raw: &str, out: &mut Vec<StreamEvent>) {
        if looks_like_json(raw) {
            self.saw_json = true;
            return;
        }
        let cleaned = clean_spoken_talk(raw);
        if is_self_talk(&cleaned, self.somebody_named) {
            let norm = format!(" {} ", crate::voice::text::normalize_sentence(&cleaned));
            self.saw_self_talk = true;
            self.unsure |= [
                " clarif", " unclear ", " ambiguous ", " not sure ", " dont know ",
                " what that refers", " what this refers", " what it refers",
                " what he means", " what the owner means", " what the user means",
            ]
            .iter()
            .any(|w| norm.contains(w));
            return;
        }
        if !cleaned.is_empty() {
            let padded = format!(" {} ", cleaned.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), " "));
            self.somebody_named |= [" lead ", " leads ", " agent ", " agents ", " expert ", " experts ", " worker ", " workers ", " seat ", " seats "]
                .iter()
                .any(|w| padded.contains(w));
            out.push(StreamEvent::Sentence(to_him(&cleaned)));
        }
    }

    fn emit_directive(&mut self, raw: &str, out: &mut Vec<StreamEvent>) {
        let called = raw.starts_with('<').then(|| line_of_call(raw).unwrap_or_default());
        let Some(dir) = parse_directive_line(called.as_deref().unwrap_or(raw)) else {
            return;
        };
        match dir {
            Directive::Look(cmd) => {
                if self.look_count < MAX_LOOKS_PER_TURN {
                    self.look_count += 1;
                    out.push(StreamEvent::Directive(Directive::Look(cmd)));
                }
            }
            Directive::Ask(cmd) => {
                if self.ask_count < MAX_ASKS_PER_TURN {
                    self.ask_count += 1;
                    out.push(StreamEvent::Directive(Directive::Ask(cmd)));
                }
            }
            Directive::Pass(cmd) => {
                if self.pass_count < MAX_PASSES_PER_TURN {
                    self.pass_count += 1;
                    out.push(StreamEvent::Directive(Directive::Pass(cmd)));
                }
            }
            Directive::Quiet => {
                out.push(StreamEvent::Directive(Directive::Quiet));
            }
        }
    }
}

/// `<function=look> <parameter=landed> harbor </parameter> </function>` as the line it stands for: `@look landed harbor`.
fn line_of_call(raw: &str) -> Option<String> {
    let (name, rest) = raw.split_once("<function=")?.1.split_once('>')?;
    let mut line = format!("@{name}");
    for part in rest.split('<') {
        let (tag, text) = part.split_once('>').unwrap_or(("", part));
        let topic = tag.strip_prefix("parameter=").filter(|_| name == "look").unwrap_or_default();
        line = format!("{line} {topic} {}", text.trim());
    }
    Some(line.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn split_inline_directive(raw: &str) -> Option<(&str, &str)> {
    for needle in [" @look ", " @find ", " @pass ", " @ask "] {
        if let Some(pos) = raw.find(needle) {
            return Some((&raw[..pos], raw[pos + 1..].trim()));
        }
    }
    None
}

fn partial_tag_suffix(s: &str, tag: &str) -> usize {
    let max = tag.len().saturating_sub(1).min(s.len());
    for len in (1..=max).rev() {
        if s.ends_with(&tag[..len]) {
            return len;
        }
    }
    0
}

/// Parse one `@...` line, tolerating Qwen4's sloppy placeholders (Contract §0d #1):
/// strips `PROJECT|`, `SEAT|`, `WORDS:`, colons, and drops unknown `@` lines.
pub(crate) fn parse_directive_line(raw: &str) -> Option<Directive> {
    let line = raw.trim().trim_start_matches('`').trim_end_matches('`').trim();
    let rest = line.strip_prefix('@')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let verb = parts.next()?.trim().trim_end_matches(':').to_ascii_lowercase();
    let tail = parts.next().unwrap_or("").trim();

    match verb.as_str() {
        "look" => {
            let mut lparts = tail.splitn(2, char::is_whitespace);
            let sub = lparts.next()?.trim().trim_end_matches(':').to_ascii_lowercase();
            let raw_arg = lparts.next().unwrap_or("").trim();
            let arg = clean_directive_arg(raw_arg);
            let kind = match sub.as_str() {
                "landed" | "lands" | "land" => LookKind::Landed,
                "tasks" | "task" | "work" => LookKind::Tasks,
                "lead" | "leads" | "headline" | "headlines" => LookKind::Lead,
                "said" | "chat" | "rooms" | "search" => LookKind::Said,
                "agents" | "agent" | "seats" | "seat" | "who" => LookKind::Agents,
                "find" => LookKind::Find,
                "computers" | "computer" | "boxes" | "box" | "machines" | "machine" | "servers" | "server" | "nodes" | "node" => LookKind::Computers,
                // A look-up of her own making: what she wants to know is clear, so it is searched.
                _ => return Some(clean_directive_arg(tail)).filter(|q| !q.is_empty()).map(|arg| Directive::Look(LookCmd { kind: LookKind::Find, arg })),
            };
            let final_arg = if arg.is_empty() && matches!(kind, LookKind::Landed | LookKind::Agents | LookKind::Lead | LookKind::Computers) {
                "all".to_owned()
            } else if arg.is_empty() {
                return None;
            } else {
                arg
            };
            Some(Directive::Look(LookCmd { kind, arg: final_arg }))
        }
        "find" => Some(clean_directive_arg(tail)).filter(|q| !q.is_empty()).map(|arg| Directive::Look(LookCmd { kind: LookKind::Find, arg })),
        "ask" => {
            if tail.is_empty() {
                return None;
            }
            let cleaned = strip_placeholder_prefix(tail);
            let (target, question) = split_target_and_reason(&cleaned);
            if target.is_empty() || question.is_empty() {
                return None;
            }
            Some(Directive::Ask(AskCmd {
                target: target.trim_start_matches('@').to_owned(),
                question,
            }))
        }
        "pass" => {
            if tail.is_empty() {
                return None;
            }
            // Handle sloppy `SEAT|fleet-demokc-expert reason` or `project-a: project-a-lead reason`.
            let cleaned = strip_placeholder_prefix(tail);
            let (target, reason) = split_target_and_reason(&cleaned);
            if target.is_empty() {
                return None;
            }
            Some(Directive::Pass(PassCmd {
                target: target.trim_start_matches('@').to_owned(),
                reason,
            }))
        }
        // A fault he tells of names no addressee: the front finds the keeper of that part.
        "fault" if !tail.is_empty() => Some(Directive::Pass(PassCmd { target: "fault".to_owned(), reason: strip_placeholder_prefix(tail) })),
        "quiet" => Some(Directive::Quiet),
        // Any other @ line (including unknown commands or future @ask in half-1) is dropped, never spoken.
        _ => None,
    }
}

fn strip_placeholder_prefix(s: &str) -> String {
    let mut cur = s.trim();
    for pfx in ["PROJECT|", "project|", "SEAT|", "seat|", "WORDS|", "words|", "PROJECT:", "SEAT:", "WORDS:"] {
        if let Some(rest) = cur.strip_prefix(pfx) {
            cur = rest.trim();
        }
    }
    cur.to_owned()
}

fn clean_directive_arg(raw: &str) -> String {
    let s = strip_placeholder_prefix(raw);
    // Strip surrounding quotes/brackets and reject flag-looking prefixes (`--foo` -> `foo`).
    let unquoted = s
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '<' | '>' | '[' | ']'))
        .trim();
    // Collapse `project: seat` or `PROJECT|all` leftovers.
    let stripped = if let Some((_, rhs)) = unquoted.split_once('|') {
        if unquoted.starts_with("PROJECT") || unquoted.starts_with("SEAT") {
            rhs.trim()
        } else {
            unquoted
        }
    } else {
        unquoted
    };
    stripped.trim_start_matches('-').trim().to_owned()
}

fn split_target_and_reason(cleaned: &str) -> (String, String) {
    let mut toks = cleaned.split_whitespace();
    let Some(first) = toks.next() else {
        return (String::new(), String::new());
    };
    let first_clean = first.trim_end_matches(':');
    // Handle `project-a: project-a-lead check release` -> take the seat name!
    if first.ends_with(':') {
        if let Some(second) = toks.next() {
            let reason = toks.collect::<Vec<_>>().join(" ");
            return (second.trim_end_matches(':').to_owned(), reason);
        }
    }
    let reason = toks.collect::<Vec<_>>().join(" ");
    (first_clean.to_owned(), reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn talk_stream_parser_emits_first_sentence_early_and_holds_at_lines() {
        let mut p = TalkStreamParser::new();
        let mut ev = Vec::new();
        p.push("Let me check ", &mut ev);
        assert!(ev.is_empty());
        p.push("the landings. ", &mut ev);
        assert_eq!(ev, vec![StreamEvent::Sentence("Let me check the landings.".into())]);
        ev.clear();
        // A long sentence's part up to a comma stands before its end, as the page cuts it; one that may stay short does not.
        p.push("Fleet-dev is the busiest right now, with ", &mut ev);
        assert_eq!(p.opening(), None);
        p.push("forty landings", &mut ev);
        assert_eq!(p.opening(), Some("Fleet-dev is the busiest right now, with forty landings"));
        p.push(".\n", &mut ev);
        ev.clear();
        // Partial @loo must NEVER emit as spoken text.
        p.push("@loo", &mut ev);
        assert!(ev.is_empty(), "partial @ line must be held: {ev:?}");
        p.push("k landed PROJECT|all\n", &mut ev);
        assert_eq!(
            ev,
            vec![StreamEvent::Directive(Directive::Look(LookCmd {
                kind: LookKind::Landed,
                arg: "all".into(),
            }))]
        );
        ev.clear();
        // Unknown @ lines are dropped and never spoken.
        p.push("@bogus something\n", &mut ev);
        p.finish(&mut ev);
        assert!(ev.is_empty(), "unknown @ line must be dropped: {ev:?}");
    }

    #[test]
    fn talk_stream_parser_cleans_markdown_hex_ids_and_sloppy_directives() {
        let mut p = TalkStreamParser::new();
        let mut ev = Vec::new();
        p.push("<think>secret plan</think>**Row a072830f** landed 3.5 MB/s.\n", &mut ev);
        p.push("@pass SEAT|fleet-demokc-expert check backlog\n", &mut ev);
        p.push("@look tasks --lander\n", &mut ev);
        p.push("@look lead project-a\n", &mut ev);
        p.push("@look said voice line\n", &mut ev);
        p.push("@look agents all\n", &mut ev); // 4th look -> dropped (max 3!)
        p.finish(&mut ev);

        assert_eq!(ev[0], StreamEvent::Sentence("Row landed 3.5 MB/s.".into()));
        let looks: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, StreamEvent::Directive(Directive::Look(_))))
            .collect();
        let passes: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, StreamEvent::Directive(Directive::Pass(_))))
            .collect();
        assert_eq!(looks.len(), 3, "max 3 look lines per turn: {ev:?}");
        assert_eq!(passes.len(), 1, "max 1 pass line per turn: {ev:?}");
        assert_eq!(
            passes[0],
            &StreamEvent::Directive(Directive::Pass(PassCmd {
                target: "fleet-demokc-expert".into(),
                reason: "check backlog".into(),
            }))
        );
        assert_eq!(
            looks[0],
            &StreamEvent::Directive(Directive::Look(LookCmd {
                kind: LookKind::Tasks,
                arg: "lander".into(),
            }))
        );
    }

    #[test]
    fn talk_stream_parser_drops_json_blocks_across_chunks() {
        let mut p = TalkStreamParser::new();
        let mut ev = Vec::new();
        p.push("```json\n{\"action\":\"answer\",", &mut ev);
        p.push("\"say\":\"All green. Done.\"}\n```", &mut ev);
        p.finish(&mut ev);
        assert!(p.saw_json(), "parser must record dropped JSON");
        assert!(ev.is_empty(), "JSON must never emit spoken events: {ev:?}");
    }
}
