// Ported by hand, branch for branch: the cheap tool gate (`_act_text`: the shell acts, the spawn briefs, the write
// paths), the subject and quote/number/rule scan (`attributions`, PURE and ported whole), and the note composition
// (`note_lines`) with its `_clip`, `_when` and the two record reads.
//
// EVERY pattern is the Python one rewritten, not copied (`\b`, `\s`, `.`, `$`, `re.I`; RULES.md's table). `_alternation`
// is ported as a pattern BUILDER, so a setting's phrases are escaped and joined exactly as Python joins them.
//
// WHAT THE RECORD IS. Non-attribution calls abstain natively in QuickJS without touching the record. When
// `attributions()` is non-empty, the host reads `quote_check.record_file` (the owner_words timer's record) and, on a
// miss, the active transcript (fleetd-hooks facts/ownerwords.rs); a record that does not read answers `why` (UNKNOWN).
// Script-parity fixtures still exercise `note_lines`, `quote.key`, `door.said`, and `mark_scope_note` end-to-end.
import type { Effect, Facts, Host, Json, RungDescriptor, ShellCommand, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "quote-check",
  events: [
    "UserPromptSubmit",
    "PreToolUse:Bash",
    "PreToolUse:Monitor",
    "PreToolUse:Write",
    "PreToolUse:Edit",
    "PreToolUse:MultiEdit",
    "PreToolUse:Agent",
    "PreToolUse:Task",
    "PreToolUse:Workflow",
  ],
  phase: "judge",
  cost: "costly",
  facts: [
    "setting:quote_check.enabled",
    "payload:tool_input",
    "payload:transcript_path",
    "payload:session_id",
    "payload:agent_id",
    "shell.parse",
    "ownerwords.find",
    "ownerwords.nearest",
    "ownerwords.asked",
    "ownerwords.names",
    "seat.names",
    "quote.key",
    "door.said",
  ],
  effects: ["mark_scope_note"],
};

const QUOTE_SHELL_ACTS: readonly string[] = ["fleet chat post", "fleet chat dm", "fleet dm", "fleet store add", "fleet settings set"];
const QUOTE_SPAWN_TOOLS: readonly string[] = ["Agent", "Task", "Workflow"];
const QUOTE_WRITE_PATHS: readonly string[] = ["*/memory/*.md", "*/MEMORY.md", "*/PLAN.md", "*/plans/*.md"];
const QUOTE_REPORT_SUBJECTS: readonly string[] = ["his word", "his words", "his order", "his yes", "owner rule"];
const QUOTE_OWNER_PHRASES: readonly string[] = [
  "owner's word", "owner's words", "owner's rule", "owner's ruling", "owner's goal", "owner's order",
  "owner word", "word of the owner", "words of the owner",
];
const SPEECH_VERBS: ReadonlySet<string> = new Set([
  "said", "says", "set", "ruled", "wants", "asked", "told", "decided", "repeated", "wrote", "approved",
]);
const QUOTE_RULE_WORDS: readonly string[] = [
  "never", "always", "must", "must not", "mustn't", "only", "forbid", "forbids", "forbidden",
  "prohibit", "prohibits", "prohibited", "cap", "capped", "limit", "at most", "no more than",
  "not allowed", "required", "requires",
];
const QUOTE_NUMBER_WORDS: readonly string[] = [
  "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
  "twenty", "thirty", "fifty", "hundred", "half", "percent",
];
const QUOTE_MIN_CHARS = 8;
const QUOTE_CONTEXT_CHARS = 300;
const QUOTE_SENTENCE_CHARS = 160;
const QUOTE_MAX_ATTRIBUTIONS = 3;

const TAG = "[fleet quote-check]";
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];
const WRITE_TOOLS: readonly string[] = ["Write", "Edit", "MultiEdit"];
/** Python's Unicode word character, as a class body: `\w` is `[\p{L}\p{N}_]`, and the lookarounds spell Python's `\b`. */
const W = "\\p{L}\\p{N}_";  // the BODY of Python's \w class, no brackets: callers wrap it once as [...]

/** Python's str.isspace() set: what `str.split()` splits on. */
const PY_S = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_RUNS = new RegExp(PY_S + "+");
function splitWords(text: string): string[] {
  return text.split(PY_RUNS).filter((p) => p !== "");
}

/** Python's truth of a JSON value. */
function truthy(value: Json | null | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** `_alternation(phrases)`: the phrases escaped, a space as `\s+`, longest first, joined by `|`. */
function alternation(phrases: readonly string[]): string {
  const seen: Set<string> = new Set();
  const unique: string[] = [];
  for (const p of phrases) if (!seen.has(p)) { seen.add(p); unique.push(p); }
  unique.sort((a, b) => Array.from(b).length - Array.from(a).length);
  return unique.map((p) => pyEscape(p).replace(/\\ /g, "\\s+")).join("|");
}

function pyEscape(text: string): string {
  return text.replace(/[\\^$.*+?()[\]{}| ]/g, (ch) => "\\" + ch);
}

/** `_QUOTES`: straight or curly doubles anywhere; singles only where they do not sit inside a word. */
const QUOTE_DOUBLE = /"([^"\n]+)"/g;
const QUOTE_CURLY = /“([^”\n]+)”/g;
const QUOTE_SINGLE = /(?<![A-Za-z0-9])'([^'\n]+?)'(?![A-Za-z0-9])/g;

function splitSentences(text: string): string[] {
  return text.split(new RegExp("(?<=[.!?])" + PY_S + "+|\\n+", "u"));
}

const N = "\\p{Nd}";
const NS = PY_S;
const WB = "(?<![" + W + "])";
const WA = "(?![" + W + "])";
const DATE_TIME =
  WB + N + "{1,2}-" + N + "{1,2}" + WA + "|" +
  WB + N + "{1,2}:" + N + "{2}(?::" + N + "{2})?" + NS + "*(?:am|pm)?|" +
  WB + N + "{1,2}" + NS + "*(?:am|pm)" + WA;
const TIME_OR_ID = new RegExp(
  "(?:" +
    WB + N + "{4}-" + N + "{2}-" + N + "{2}" + WA + "|" +
    DATE_TIME + "|" +
    WB + "(?=[0-9a-f]*[0-9])(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}" + WA + "|" +
    WB + "(?:record|card|row|id)" + NS + "+[0-9a-f]{7,40}" + WA +
  ")",
  "iu",
);
const NOT_NUMBERS = new RegExp(
  "(?:" +
    WB + N + "{4}-" + N + "{2}-" + N + "{2}(?:[t ]" + NS + "*[\\p{Nd}:.]+z?)?" + WA + "|" +
    DATE_TIME + "|" +
    WB + "[a-z][\\p{L}\\p{N}_.-]*/" + N + "+" + WA + "|#" + N + "+" + WA + "|" +
    WB + "(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}" + WA + "|" +
    WB + "v?" + N + "+(?:\\." + N + "+){2,}" + WA + "|" + WB + "0\\." + N + WA +
  ")",
  "giu",
);
const SEAT_NAME_NUMBER = "(?<![" + W + "\\-])@?\\p{L}[\\p{L}\\p{N}_.]*-(?:(?:[\\p{N}_.][\\p{L}\\p{N}_.]*)?-)*\\p{L}[\\p{L}\\p{N}_.]*-(?:[\\p{L}\\p{N}_.]*-)*" + N + "+(?![" + W + "\\-])";
const RULE_NUMBERS = new RegExp("(?:" + NOT_NUMBERS.source + ")|(?:" + SEAT_NAME_NUMBER + ")", "giu");

/** One attribution: the (whitespace-joined) sentence, its quoted spans, and whether a rule/number backs it. */
type Attribution = readonly [string, readonly string[], boolean];

/** His own possessive at the head of what follows him, skipped before speech words are read. */
const POSSESSIVE_HEAD = new RegExp("^" + PY_S + "*['’]s(?![" + W + "])", "u");

const TO_HIM = /(?:^|[^\p{L}\p{N}_-])(?:for|(?<!according )to|waits? on|waiting on|(?:tell|told|telling|ask|asks|asked|asking|show|shows|showed|write|wrote|answer|answers|answered|remind|reminded))\s*$/iu;
const QUOTE_BEFORE_HIM = /\x00\d+\x00/;
/** Where his clause ends: what is quoted past it is not given to him. */
const CLAUSE_END = /[;|]|\s[-–—]\s|—|(?<![\p{L}\p{N}_])(?:but|while|whereas|instead|without)(?![\p{L}\p{N}_])/iu;
/** Another speaker between him and a quote: `..., the brief says "..."`. */
const OTHER_SPEAKS = /(?<![\p{L}\p{N}_])(?:says?|said|reads|prints?|printed|answers?|answered|wrote|called|named)(?![\p{L}\p{N}_])/iu;
/** What may stand between two quotes of one speaker. */
const QUOTE_JOIN = /^[\s,.:()/&+…-]*(?:(?:and|or|then|also)[\s,]*)?$/iu;
const HIS_SPEECH = "(?:said|says|asked|wrote|ruled|decided|told|repeated|approved)";
const FILLER = "(?:" + HIS_SPEECH + "|as|per|from|by|in|the)";
const MARKS = "[\\s,.()/–—-]";
const QUOTE_THEN_HIM = new RegExp(
  "^" + MARKS + "*(?:(?:" + FILLER + "[\\s,]*){0,4}" +
    "|(?:is|was|are|were)[\\s,]+" + HIS_SPEECH + "(?:[\\s,]+" + FILLER + ")*" + MARKS + "*)$",
  "iu",
);
const GIVEN_WORDS = 12;
const STRAIGHT = /^(?:\s*['’]s\s+[\p{L}]+)?[^\p{L};|]*(?:(?:am|pm|pt|z|verbatim)(?![\p{L}\p{N}_])[^\p{L};|]*)*$/iu;
const OPENED_WORDS = 3;
const CALLED_PROGS: readonly string[] = ["fleet", "fab", "git", "cargo"];
const SPOKEN_WORDS: readonly string[] = ["s", "is", "was", "are", "were", "should", "must", "needs", "will", "never", "always", "can"];
function is_call(span: string): boolean {
  const words = splitWords(span);
  if (words.length === 0 || !CALLED_PROGS.includes(words[0].toLowerCase())) return false;
  const after = words.slice(1, 3).map((w) => w.replace(/[^a-z]/gu, "").toLowerCase());
  return !after.some((w) => SPOKEN_WORDS.includes(w));
}

function reaches(gap: string, verbed: boolean, directOnly = false): boolean {
  if (STRAIGHT.test(gap)) return true;
  if (verbed) return !OTHER_SPEAKS.test(gap.replace(/^\s*\S*\s*\S*/u, ""));
  if (directOnly) return false;
  if (CLAUSE_END.test(gap) || splitWords(gap).length > GIVEN_WORDS) return false;
  if (gap.split(")").length > gap.split("(").length) return false;
  const colon = gap.indexOf(":");
  if (colon >= 0 && splitWords(gap.slice(colon + 1)).length > OPENED_WORDS) return false;
  return !OTHER_SPEAKS.test(gap.replace(/^\s*\S*\s*\S*/u, ""));
}

const SIGN_AFTER = /^(?:is|was|are|were|as|per|from|by|in|the|of|on|at|to|for|am|pm|pt|z|utc|gmt|est|pdt|pst|cet|verbatim|ago|today|yesterday|morning|afternoon|evening|night)$/iu;
function signs(after: string): boolean {
  if (POSSESSIVE_HEAD.test(after)) return true;
  const first = (after.match(/[A-Za-z]+/g) ?? []).at(0)?.toLowerCase();
  return first === undefined || SPEECH_VERBS.has(first) || SIGN_AFTER.test(first);
}

/** The placeholders (`\x00N\x00`) of the quotes `text` gives to the speaker at `from`..`to`. */
function given(text: string, from: number, to: number, verbed: boolean, directOnly = false): number[] {
  const marks = Array.from(text.matchAll(/\x00(\d+)\x00/g));
  const out: number[] = [];
  let at = to;
  for (const m of marks.filter((q) => q.index >= to)) {
    const gap = text.slice(at, m.index);
    const said = out.length === 0 ? reaches(gap, verbed, directOnly) : QUOTE_JOIN.test(gap);
    if (!said) break;
    out.push(parseInt(m[1], 10));
    at = m.index + m[0].length;
  }
  if (out.length > 0) return out;
  at = from;
  for (const m of marks.filter((q) => q.index < from).reverse()) {
    const gap = text.slice(m.index + m[0].length, at);
    if (!(out.length === 0 ? QUOTE_THEN_HIM : QUOTE_JOIN).test(gap)) break;
    if (out.length === 0 && /^[.,()\s–—-]*$/.test(gap) && !signs(text.slice(to))) break;
    out.push(parseInt(m[1], 10));
    at = m.index;
  }
  return out;
}

function reports(word: string, lead: string, tail: string): boolean {
  if (/(?:^|\s)(?:if|when|until|unless|whether|once)\s*$/iu.test(lead)) return false;
  if (word.toLowerCase() === "owner rule") return true;
  return /^\s*(?:were|was|are|is|of|:)(?![\p{L}\p{N}_])/iu.test(tail);
}

function lastMatchEnd(re: RegExp, s: string): number {
  re.lastIndex = 0;
  let end = -1;
  for (let hit = re.exec(s); hit !== null; hit = re.exec(s)) {
    end = hit.index + hit[0].length;
  }
  re.lastIndex = 0;
  return end;
}

/** `attributions(text)` with the owner names read from `host`. Returns [] when nothing matches the narrow form. */
function attributions(host: Host, text: string): Attribution[] {
  if (!text) return [];
  const names = (host.fact("ownerwords.names") ?? []).filter((n: string) => n !== "");
  const nameSet = new Set(names.map((n: string) => n.toLowerCase()));
  const reportSet = new Set(QUOTE_REPORT_SUBJECTS);
  const ownerPhraseSet = new Set(QUOTE_OWNER_PHRASES);
  const allSubjects = [...QUOTE_REPORT_SUBJECTS, ...QUOTE_OWNER_PHRASES, "owner", ...names];
  const subj = new RegExp(
    "(?<![" + W + "\\-])(" + alternation(allSubjects) + ")(?![" + W + "\\-]|'(?!s(?!" + W + ")))",
    "giu",
  );
  const foldedText = text.replace(/\u2019/g, "'");
  const undatedAll = " " + splitWords(foldedText.replace(NOT_NUMBERS, " ")).join(" ") + " ";
  if (!subj.test(undatedAll)) {
    subj.lastIndex = 0;
    return [];
  }
  subj.lastIndex = 0;
  const ruleRe = new RegExp("(?<![" + W + "\\-])(?:" + alternation(QUOTE_RULE_WORDS) + ")(?![" + W + "\\-])", "iu");
  const numRe = new RegExp("(?<![" + W + "\\-])(?:" + alternation(QUOTE_NUMBER_WORDS) + ")(?![" + W + "])", "iu");
  const escapeU = (s: string): string => s.replace(/[\\^$.*+?()[\]{}|]/g, "\\$&").replace(/ /g, "\\s+");
  const ownerNames = ["owner", "owner's", ...names].sort((a, b) => b.length - a.length);
  const ownerRe = new RegExp("(?<![" + W + "\\-])(?:" + ownerNames.map(escapeU).join("|") + ")(?![" + W + "\\-])", "giu");
  const him = ownerRe.test(undatedAll);
  ownerRe.lastIndex = 0;
  const ownerSet = new Set(["owner", ...nameSet]);
  let seatReLoaded = false;
  let seatRe: RegExp | null = null;
  const loadSeatRe = (): RegExp | null => {
    if (!seatReLoaded) {
      seatReLoaded = true;
      const rawSeats = host.fact("seat.names");
      const seatList = Array.isArray(rawSeats)
        ? rawSeats
            .filter((s: unknown): s is string => typeof s === "string" && s !== "" && !ownerSet.has(s.toLowerCase()))
            .sort((a, b) => b.length - a.length)
        : [];
      seatRe = seatList.length > 0
        ? new RegExp("(?<![" + W + "\\-])@?(?:" + seatList.map(escapeU).join("|") + ")(?![" + W + "\\-])", "giu")
        : null;
    }
    return seatRe;
  };

  const CODE_PAREN = /(?:[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|js|mjs|py|go|c|h|sh|json|toml|yaml|yml)(?::\d+(?:-\d+)?)?|::|=>|==|!=|\{)/;
  const codeFree = text
    .replace(/`[^`\n]*`/g, (m) => {
      const inner = m.slice(1, -1);
      const keepSeat = /^@?[a-z][a-z0-9]*(?:-[a-z0-9]+)+$/i.test(inner) && !subj.test(inner);
      subj.lastIndex = 0;
      return keepSeat ? " " + inner + " " : " ".repeat(m.length);
    })
    .replace(/\([^()\n]*\)/g, (m, off, s) => {
      if (!CODE_PAREN.test(m)) return m;
      const line = s.slice(s.lastIndexOf("\n", off) + 1, off);
      if (((line.match(/"/g) ?? []).length & 1) === 1) return m;
      return " ".repeat(m.length);
    });

  const spans: string[] = [];
  const hold = (m: RegExpExecArray): string => {
    spans.push(m[1]);
    return "\x00" + (spans.length - 1) + "\x00";
  };
  let masked = codeFree.replace(QUOTE_DOUBLE, (...args) => hold([args[0], args[1]] as unknown as RegExpExecArray));
  masked = masked.replace(QUOTE_CURLY, (...args) => hold([args[0], args[1]] as unknown as RegExpExecArray));
  masked = masked.replace(QUOTE_SINGLE, (...args) => hold([args[0], args[1]] as unknown as RegExpExecArray));

  const out: Attribution[] = [];
  let priorContext = "";
  for (const sentence of splitSentences(masked)) {
    const hasTimeOrId = TIME_OR_ID.test(sentence);
    const undated = splitWords(sentence.replace(/\u2019/g, "'").replace(NOT_NUMBERS, " ")).join(" ");
    const his: Set<number> = new Set();
    let reported = false;
    subj.lastIndex = 0;
    for (let m = subj.exec(undated); m !== null; m = subj.exec(undated)) {
      const key = splitWords(m[0].toLowerCase()).join(" ");
      const isName = nameSet.has(key);
      const isReport = reportSet.has(key);
      const isOwnerPhrase = ownerPhraseSet.has(key);
      const isDatedOwner = key === "owner" && hasTimeOrId;
      if (!isName && !isReport && !isOwnerPhrase && !isDatedOwner) continue;
      const lead = Array.from(undated.slice(0, m.index)).slice(-60).join("");
      const tail = undated.slice(m.index + m[0].length);
      if (isDatedOwner && /(?:project|task|row|room|repo|seat|role|member|guest|admin|editor|viewer|visitor)\s*(?:(?:and|or|,|\/)\s*)?$/iu.test(lead)) {
        continue;
      }
      if ((isName || isDatedOwner) && !QUOTE_BEFORE_HIM.test(lead) &&
        TO_HIM.test(lead.replace(/\bthe\s*$/iu, "")) && !POSSESSIVE_HEAD.test(tail) &&
        !(tail.match(/[A-Za-z]+/g) ?? []).slice(0, 2).some((w) => SPEECH_VERBS.has(w.toLowerCase()))) {
        continue;
      }
      if (key.startsWith("his ")) {
        const seats = loadSeatRe();
        if (seats !== null) {
          const prefix = priorContext ? priorContext + " " + undated.slice(0, m.index) : undated.slice(0, m.index);
          const seatEnd = lastMatchEnd(seats, prefix);
          if (seatEnd >= 0 && seatEnd > lastMatchEnd(ownerRe, prefix)) continue;
        }
      }
      const verbed = (tail.match(/[A-Za-z]+/g) ?? []).slice(0, 2).some((w) => SPEECH_VERBS.has(w.toLowerCase()));
      for (const n of given(undated, m.index, m.index + m[0].length, verbed, isDatedOwner)) {
        if (is_call(spans[n])) continue;
        his.add(n);
      }
      if (isReport && (him || key === "owner rule") && reports(key, lead, tail)) {
        reported = true;
      }
    }
    priorContext = priorContext ? priorContext + " " + undated : undated;
    if (his.size === 0 && !reported) continue;
    const unmask = (s: string): string => s.replace(/\x00(\d+)\x00/g, (_m, i: string) => '"' + spans[parseInt(i, 10)] + '"');
    const quoted = Array.from(his).sort((a, b) => a - b).map((n) => unmask(spans[n]))
      .filter((q) => splitWords(q).join(" ").length >= QUOTE_MIN_CHARS);
    const bare = sentence.replace(/\x00\d+\x00/g, " ");
    const hasRule = reported && (ruleRe.test(bare) || numRe.test(bare) || /\p{Nd}/u.test(bare.replace(RULE_NUMBERS, " ")));
    if (quoted.length > 0 || hasRule) {
      const shown = sentence.replace(/\x00(\d+)\x00/g, (_m, i: string) => '"' + spans[parseInt(i, 10)] + '"');
      out.push([splitWords(shown).join(" "), quoted, hasRule]);
    }
  }
  return out;
}

/** `_when(at)`: the record's date, cut to the minute. */
function when(at: string | null): string {
  const text = (at ?? "date unknown").slice(0, 16).replace(/T/g, " ");
  return text;
}

/** `_clip(text, n)`: Python's slice and rstrip with an ellipsis. A code-point count. */
function clip(text: string, n: number): string {
  const cps = Array.from(text);
  if (cps.length <= n) return text;
  const cut = cps.slice(0, n - 1).join("");
  return cut.replace(new RegExp(PY_S + "+$", "g"), "") + "…";
}

export function judge(facts: Facts, host: Host): Verdict {
  if (!truthy(host.fact("setting", "quote_check.enabled"))) return { kind: "abstain" };
  // A prompt's record is its settlement's (`settle.prompt_open`), never this rung's.
  if (facts.event === "UserPromptSubmit") return { kind: "abstain" };
  let parsed: ShellCommands | null = null;
  const commands = (): ShellCommands => parsed ??= host.fact("shell.parse").commands.filter((c) => c.origin !== "remote");
  const quotes = judgeQuotes(facts, host, commands);
  const asked = askedBefore(facts, host, commands);
  if (asked === null || (quotes.kind !== "abstain" && quotes.kind !== "note")) return quotes;
  if (quotes.kind === "abstain") return asked;
  return { kind: "note", text: asked.text + "\n" + quotes.text, effects: [...(asked.effects ?? []), ...(quotes.effects ?? [])] };
}

type ShellCommands = readonly ShellCommand[];

/** The note of his earlier words for a chat row that hands him a question, once a question in one context. */
function askedBefore(facts: Facts, host: Host, commands: () => ShellCommands): Extract<Verdict, { kind: "note" }> | null {
  if (facts.tool === null || !SHELL_TOOLS.includes(facts.tool) || !/\b(?:fleet\s+(?:chat|dm)|fab\s+task\s+comment)\b/.test(facts.command ?? "")) return null;
  const said: string[] = [];
  const effects: Effect[] = [];
  for (const c of commands()) {
    const argv = [c.program, ...c.args.map((w) => w.text)];
    const act = argv.slice(0, 4).join(" ");
    if (!/^(?:fleet (?:chat|dm)|fab task comment)\b/.test(act)) continue;
    const text = [...argv.slice(1).filter((w) => w.includes(" ")), ...(c.stdin_body ? [c.stdin_body[0]] : [])].join("\n");
    const note = text ? host.fact("ownerwords.asked", act, text) : null;
    if (!note) continue;
    const steer = "asked-before." + note.key;
    if (said.includes(note.text) || host.fact("door.said", { steer })) continue;
    said.push(note.text);
    const sid = host.fact("payload", "session_id");
    const agent = host.fact("payload", "agent_id");
    if (typeof sid === "string" && sid.trim()) {
      effects.push({ op: "mark_scope_note", args: { session: sid.trim(), agent: typeof agent === "string" && agent.trim() ? agent.trim() : null, steer } });
    }
  }
  return said.length > 0 ? { kind: "note", text: said.join("\n"), effects } : null;
}

function judgeQuotes(facts: Facts, host: Host, commands: () => ShellCommands): Verdict {
  const text = actText(host, facts, commands);
  if (text !== null && typeof text !== "string") {
    return { kind: "cannot_decide", why: "not_moved:quote-check.write_content_incomplete" };
  }
  if (!text || attributions(host, text).length === 0) return { kind: "abstain" };

  const most = QUOTE_MAX_ATTRIBUTIONS;
  const built = noteLines(host, text, most);
  if (built.not_moved) {
    return { kind: "cannot_decide", why: "not_moved:" + built.not_moved };
  }

  const said: string[] = [];
  const effects: Effect[] = [];
  const seenSteer: { [steer: string]: boolean } = {};
  let sidLoaded = false;
  let sid = "";
  let agent: string | null = null;
  let unread: string | null = null;
  for (const note of built.notes) {
    if (note.status === "observed") continue;
    if (!sidLoaded) {
      sidLoaded = true;
      const rawSid = host.fact("payload", "session_id");
      sid = typeof rawSid === "string" ? rawSid.trim() : "";
      const rawAgent = host.fact("payload", "agent_id");
      agent = typeof rawAgent === "string" && rawAgent.trim() ? rawAgent.trim() : null;
    }
    const steer = "quote-check." + note.key;
    if (seenSteer[steer] || host.fact("door.said", { steer })) continue;
    seenSteer[steer] = true;
    said.push(note.lines.join("\n"));
    unread = unread ?? note.unread;
    if (sid) {
      effects.push({ op: "mark_scope_note", args: { session: sid, agent, steer } });
    }
  }
  if (said.length === 0) return { kind: "abstain" };
  if (unread !== null) {
    // A quote that stands in the record is answered without the transcript, so quoting is what verifies it then.
    const way = unread.includes("transcript")
      ? "To verify, put his exact words in quotation marks: a quote that stands in his record is found there all the same."
      : "To verify, read his record (setting quote_check.record_file).";
    said.push("  UNKNOWN: owner words could not be verified (" + unread + "); no misattribution finding. " + way);
  }
  return effects.length > 0
    ? { kind: "note", text: said.join("\n"), effects }
    : { kind: "note", text: said.join("\n") };
}

/** One composed note, its status the rung's own. */
interface Note {
  readonly key: string;
  readonly lines: readonly string[];
  readonly status: "UNKNOWN" | "attested" | "observed";
  /** Why a lookup did not read, when the status is UNKNOWN. */
  readonly unread: string | null;
}

interface NoteResult {
  readonly notes: readonly Note[];
  readonly not_moved?: string;
}

/** `note_lines(text, index, transcript)`: typed note evidence for each attribution. */
function noteLines(host: Host, text: string, most: number): NoteResult {
  const width = QUOTE_CONTEXT_CHARS;
  const cap = QUOTE_SENTENCE_CHARS;
  const transcript = host.fact("payload", "transcript_path");
  const transcriptPath = typeof transcript === "string" ? transcript : null;
  const out: Note[] = [];
  for (const [sentence, quoted, hasRule] of attributions(host, text).slice(0, most)) {
    let lines = [TAG + " you attribute to the owner: " + clip(sentence, cap)];
    let own = false;
    let heard = false;
    let unread: string | null = null;
    for (const span of quoted) {
      const found = host.fact("ownerwords.find", span, transcriptPath);
      if (found.not_moved) return { notes: [], not_moved: found.not_moved };
      if (found.why !== null) {
        unread = found.why;
        continue;
      }
      if (found.hit && found.hit.heard) {
        // He said it by phone and typed nothing: his words all the same, and whoever passes them on as his is told how they came.
        heard = true;
        lines.push('  "' + clip(span, 80) + '": ' + found.hit.heard + " (" + when(found.hit.at) + "). Say that he said it by phone.");
        continue;
      }
      if (found.hit && found.hit.doubt) {
        if (!found.hit.unnamed) own = true;
        lines.push('  "' + clip(span, 80) + '" is in record ' + found.hit.id.slice(0, 8) + " (" + when(found.hit.at) +
          "), which is not proven to be his: " + found.hit.doubt + ".");
        continue;
      }
      if (found.hit) {
        lines.push('  "' + clip(span, 80) + '" is his, record ' + found.hit.id.slice(0, 8) + " (" + when(found.hit.at) +
          "), in context: \"" + found.hit.excerpt + "\"; " + found.hit.cite);
        continue;
      }
      own = true;
      const noQuotes = span.replace(/["“”]/gu, "");
      const retries: string[] = [];
      if (noQuotes !== span) {
        retries.push(noQuotes);
        // Also try removing first word from the quote-stripped version
        const noFirstFromNoQuotes = noQuotes.split(/\s+/).slice(1).join(" ");
        if (noFirstFromNoQuotes.split(/\s+/).filter(Boolean).length >= 3) {
          retries.push(noFirstFromNoQuotes);
        }
      }
      const noFirstWord = span.split(/\s+/).slice(1).join(" ");
      if (noFirstWord.split(/\s+/).filter(Boolean).length >= 3 && noFirstWord !== span && !retries.includes(noFirstWord)) {
        retries.push(noFirstWord);
      }
      let retryHit: { id: string; at: string; excerpt: string; cite: string } | null = null;
      for (const retrySpan of retries) {
        const retry = host.fact("ownerwords.find", retrySpan, transcriptPath);
        if (retry.not_moved) return { notes: [], not_moved: retry.not_moved };
        if (retry.why !== null || !retry.hit || retry.hit.doubt) continue;
        if (retry.hit.id) {
          retryHit = { id: retry.hit.id, at: retry.hit.at, excerpt: retry.hit.excerpt, cite: retry.hit.cite };
          break;
        }
      }
      if (retryHit) {
        lines.push('  "' + clip(span, 80) + '": not his words as written; his record says: "' + clip(retryHit.excerpt, 80) +
          '"; ' + retryHit.cite + ".");
        continue;
      }
      const near = host.fact("ownerwords.nearest", sentence, width);
      if (near.not_moved) return { notes: [], not_moved: near.not_moved };
      const clause = near.why !== null
        ? " His record is empty here (" + near.why + "): nothing to compare."
        : (near.clause ?? " No record of his shares a rare word with it.");
      lines.push('  "' + clip(span, 80) + '": no record of his holds these words. His page answers were not read.' + clause);
    }
    if (quoted.length === 0 && hasRule) {
      const miss = host.fact("ownerwords.nearest", sentence, width);
      if (miss.not_moved) return { notes: [], not_moved: miss.not_moved };
      if (miss.why !== null) {
        unread = miss.why;
      } else {
        own = true;
        lines.push("  no quote of his words backs this." + (miss.clause ?? " No record of his shares a rare word with it."));
      }
    }
    if (unread !== null) {
      lines = [lines[0]];
      own = false;
      heard = false;
    }
    if (own) lines.push("  Quote his words or label this as yours.");
    // The latch id is a stock Python blake2b digest the rule cannot recompute (no crypto, no BigInt): the host answers it.
    const key = host.fact("quote.key", splitWords(sentence.toLowerCase()).join(" "));
    out.push({ key, lines, unread, status: unread !== null ? "UNKNOWN" : own || heard ? "attested" : "observed" });
  }
  return { notes: out };
}

/** `_act_text(call)`: the words this act carries, null for an unrelated act, or incomplete for a cut write. */
function actText(host: Host, facts: Facts, commands: () => ShellCommands): string | null | { incomplete: true } {
  let inputs: { readonly [key: string]: Json } | null = null;
  const inputsOf = (): { readonly [key: string]: Json } => {
    if (inputs === null) {
      const tin = host.fact("payload", "tool_input");
      inputs = isObject(tin) ? tin : {};
    }
    return inputs;
  };
  if (facts.tool !== null && SHELL_TOOLS.includes(facts.tool)) {
    const acts = QUOTE_SHELL_ACTS;
    const act = acts.length > 0 ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(acts) + ")(?![" + W + "\\-])", "u") : null;
    const command = facts.command ?? "";
    if (act === null || !acts.some((lead) => command.includes(splitWords(lead)[0] ?? ""))) return null;
    const sent: string[] = [];
    for (const c of commands()) {
      const argv = [c.program, ...c.args.map((w) => w.text)];
      if (act.test(argv.join(" "))) {
        const spoken = argv.slice(1).filter((w) => w.includes(" ") && splitWords(w).join(" ") !== "");
        sent.push(spoken.length > 0 ? spoken.join("\n") : argv.slice(1).join(" "));
        if (c.stdin_body) sent.push(c.stdin_body[0]);
      }
    }
    return sent.length > 0 ? sent.join("\n") : null;
  }
  // Only the payload host marks a write as cut. A prefix cannot support a whole-act attribution judgment.
  const incompleteWrite = (input: { readonly [key: string]: Json }): boolean =>
    facts.tool === "Write" ? input["content_cut"] === true : WRITE_TOOLS.includes(facts.tool ?? "") && input["edits_cut"] === true;
  if (facts.tool !== null && QUOTE_SPAWN_TOOLS.includes(facts.tool)) {
    const input = inputsOf();
    return incompleteWrite(input) ? { incomplete: true } : strings(input).join("\n");
  }
  if (facts.tool !== null && WRITE_TOOLS.includes(facts.tool)) {
    // facts.target is the file_path when it is a non-empty string; any other file_path is read as Python's str() reads it.
    const path = facts.target ?? String(inputsOf()["file_path"] ?? "");
    if (!QUOTE_WRITE_PATHS.some((g) => fnmatch(path, g))) return null;
    const written = inputsOf();
    if (incompleteWrite(written)) return { incomplete: true };
    if (facts.tool === "Write") return String(written["content"] ?? "");
    if (facts.tool === "Edit") return String(written["new_string"] ?? "");
    const edits = written["edits"];
    if (!Array.isArray(edits)) return "";
    return edits.filter((e) => isObject(e)).map((e) => String((e as { readonly [k: string]: Json })["new_string"] ?? "")).join("\n");
  }
  return null;
}

/** `_strings(value, depth)`: every string in a JSON value, four levels deep at most. */
function strings(value: Json, depth = 0): string[] {
  if (typeof value === "string") return [value];
  const out: string[] = [];
  if (depth < 4 && isObject(value)) {
    for (const key of Object.keys(value)) out.push(...strings(value[key], depth + 1));
  } else if (depth < 4 && Array.isArray(value)) {
    for (const v of value) out.push(...strings(v, depth + 1));
  }
  return out;
}

function fnmatch(name: string, pattern: string): boolean {
  // A faithful fnmatch is in credential_read.ts and call_nice.ts; here the gate only needs `*`/`?`/`[...]` over whole
  // paths, and a glob the door ships is `*/memory/*.md`-shaped. This is fnmatchcase over code points.
  return fnmatchcase(Array.from(name), pattern);
}

function fnmatchcase(name: readonly string[], pattern: string): boolean {
  const pieces = parseGlob(pattern);
  let p = 0, s = 0, star = -1, mark = 0;
  while (s < name.length) {
    const piece = pieces[p];
    if (p < pieces.length && piece.kind === "star") {
      star = p;
      mark = s;
      p += 1;
    } else if (p < pieces.length && one(piece, name[s])) {
      p += 1;
      s += 1;
    } else if (star >= 0) {
      p = star + 1;
      mark += 1;
      s = mark;
    } else {
      return false;
    }
  }
  while (p < pieces.length && pieces[p].kind === "star") p += 1;
  return p === pieces.length;
}

type Piece =
  | { readonly kind: "char"; readonly cp: string }
  | { readonly kind: "any" }
  | { readonly kind: "star" }
  | { readonly kind: "never" }
  | { readonly kind: "set"; readonly negate: boolean; readonly ranges: readonly (readonly [string, string])[] };

function parseGlob(pattern: string): Piece[] {
  const cps = Array.from(pattern);
  const out: Piece[] = [];
  let i = 0;
  while (i < cps.length) {
    const c = cps[i];
    i += 1;
    if (c === "*") {
      out.push({ kind: "star" });
      while (i < cps.length && cps[i] === "*") i += 1;
    } else if (c === "?") {
      out.push({ kind: "any" });
    } else if (c === "[") {
      let j = i;
      if (j < cps.length && cps[j] === "!") j += 1;
      if (j < cps.length && cps[j] === "]") j += 1;
      while (j < cps.length && cps[j] !== "]") j += 1;
      if (j >= cps.length) {
        out.push({ kind: "char", cp: "[" });
        continue;
      }
      let body = cps.slice(i, j);
      i = j + 1;
      let negate = false;
      if (body[0] === "!") {
        negate = true;
        body = body.slice(1);
      }
      if (body.length === 1 && body[0] === "!") {
        out.push({ kind: "any" });
        continue;
      }
      if (body.length === 0) {
        out.push({ kind: "never" });
        continue;
      }
      const ranges: [string, string][] = [];
      for (let k = 0; k < body.length; k++) {
        if (body[k + 1] === "-" && k + 2 < body.length) {
          ranges.push([body[k], body[k + 2]]);
          k += 2;
        } else {
          ranges.push([body[k], body[k]]);
        }
      }
      out.push({ kind: "set", negate, ranges });
    } else {
      out.push({ kind: "char", cp: c });
    }
  }
  return out;
}

function one(piece: Piece, ch: string): boolean {
  switch (piece.kind) {
    case "char":
      return piece.cp === ch;
    case "any":
      return true;
    case "set": {
      const inside = piece.ranges.some(([lo, hi]) => lo <= ch && ch <= hi);
      return inside !== piece.negate;
    }
    default:
      return false;
  }
}
