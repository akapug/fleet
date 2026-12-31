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
const QUOTE_SUBJECT_WORDS: readonly string[] = [
  "owner", "per the owner", "his ruling", "his rule", "his word", "his words", "his correction",
  "his line", "his cap", "his limit", "his call", "his order", "his ask", "his decision",
  "his veto", "his goal", "his request", "he said", "he says", "he set", "he ruled", "he wants",
  "he asked", "he told", "he decided", "he repeated", "he wrote", "he approved", "your ruling",
  "your correction", "you ruled", "you said",
];
const QUOTE_NOT_SUBJECT_BEFORE: readonly string[] = [
  "row", "rows", "lane", "task", "file", "code", "seat", "repo", "process", "project",
  "account", "pool", "lock", "page", "unit", "key", "slot", "piece", "rung", "source",
  "flipmeter", "component", "keeper", "module", "class", "package", "folder", "directory",
  "branch", "pr", "ticket", "record", "snapshot", "surface", "named", "unnamed", "failed",
  "lineage", "domain", "duty", "cone",
];
const QUOTE_NOT_SUBJECT_AFTER: readonly string[] = [
  "snapshot", "snapshots", "field", "fields", "key", "keys", "id", "ids", "pk.atomic_write",
  "pk", "path", "paths", "file", "files", "module", "modules", "class", "component", "kernel",
  "source", "record", "records", "cursor", "cursors", "ledger", "ledgers", "row", "rows",
  "entry", "entries", "mapping", "registry", "dict", "getter", "setter",
];
const QUOTE_NOT_SUBJECT_PHRASES: readonly string[] = ["not the", "not from the", "not a", "not an", "from the fleet lead"];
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

/** `_words(key)`: the setting's non-blank words, each `str()`ed and stripped. */
function settingWords(host: Host, key: string): readonly string[] {
  const value = host.fact("setting", key);
  if (typeof value === "string") {
    const stripped = value.trim();
    return stripped ? [stripped] : [];
  }
  if (!truthy(value) || !Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) {
    const text = typeof item === "string" ? item : String(item);
    const stripped = text.replace(new RegExp("^" + PY_S + "+|" + PY_S + "+$", "g"), "");
    if (stripped) out.push(stripped);
  }
  return out;
}

/** `int(settings.get(key))`. */
function settingInt(host: Host, key: string): number {
  const value = host.fact("setting", key);
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const n = Number(value);
    if (Number.isFinite(n)) return Math.trunc(n);
  }
  throw new TypeError(key + " is not an integer");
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
/** Straight doubles: `"([^"\n]+)"`. `.` is `[^\n]` (Python's `.` excludes only \n). */
const QUOTE_DOUBLE = /"([^"\n]+)"/g;
/** Curly doubles: `“([^”\n]+)”`. */
const QUOTE_CURLY = /“([^”\n]+)”/g;
/** Singles not inside a word: `(?<![A-Za-z0-9])'([^'\n]+?)'(?![A-Za-z0-9])`. The lookarounds are ASCII, as Python's. */
const QUOTE_SINGLE = /(?<![A-Za-z0-9])'([^'\n]+?)'(?![A-Za-z0-9])/g;

/** `_SENTENCE = re.compile(r"(?<=[.!?])\s+|\n+")`: split after `.`/`!`/`?` followed by Python's whitespace, or on \n runs. */
function splitSentences(text: string): string[] {
  // Python's `re.split` with a zero-width-ish lookbehind piece: split on `(?<=[.!?])\s+` first, then on `\n+`.
  return text.split(new RegExp("(?<=[.!?])" + PY_S + "+|\\n+", "u"));
}

/** `_NOT_NUMBERS`: what a digit may be without being a rule's number. Each `\b` is Unicode, each `\d` is `\p{Nd}`, each
 *  `\s` is `PY_S`, `[\w.-]` is `[\p{L}\p{N}_.-]`, `/i` is `/iu`. Built from named pieces so a reader checks each divergence
 *  against RULES.md's table. */
const N = "\\p{Nd}";
const NS = PY_S; // Python's `\s`, one character class
const WB = "(?<![" + W + "])";   // Python's `\b` on the left
const WA = "(?!" + W + ")";      // Python's `\b` on the right
const NOT_NUMBERS = new RegExp(
  "(?:" +
    WB + N + "{4}-" + N + "{2}-" + N + "{2}(?:[t ]" + NS + "*[\\p{Nd}:.]+z?)?" + WA + "|" +
    WB + N + "{1,2}-" + N + "{1,2}" + WA + "|" +
    WB + N + "{1,2}:" + N + "{2}(?::" + N + "{2})?" + NS + "*(?:am|pm)?|" +
    WB + N + "{1,2}" + NS + "*(?:am|pm)" + WA + "|" +
    WB + "[a-z][\\p{L}\\p{N}_.-]*/" + N + "+" + WA + "|#" + N + "+" + WA + "|" +
    WB + "(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}" + WA + "|" +
    WB + "v?" + N + "+(?:\\." + N + "+){2,}" + WA + "|" + WB + "0\\." + N + WA +
  ")",
  "giu",
);
const SEAT_NAME_NUMBER = "(?<![" + W + "\\-])@?\\p{L}[\\p{L}\\p{N}_.]*-(?:(?:[\\p{N}_.][\\p{L}\\p{N}_.]*)?-)*\\p{L}[\\p{L}\\p{N}_.]*-(?:[\\p{L}\\p{N}_.]*-)*" + N + "+(?![" + W + "\\-])";
/** NOT_NUMBERS plus the seat-name arm: what a digit may be without being a rule's number. */
const RULE_NUMBERS = new RegExp("(?:" + NOT_NUMBERS.source + ")|(?:" + SEAT_NAME_NUMBER + ")", "giu");

/** One attribution: the (whitespace-joined) sentence, its quoted spans, and whether a rule/number backs it. */
type Attribution = readonly [string, readonly string[], boolean];

/** A label colon after a bare subject: at most four words between him and it, its date and time already blanked by
 *  NOT_NUMBERS (`owner: "..."`, `policy:`, `policy ~07:50Z:`, `policy 2:06pm PT, verbatim:`, `owner
 *  12-09 19:33Z, relaying autosuggest:`). */
const LABEL_SEP = "(?:" + PY_S + "|[(),~\\[\\]/\\-–—])";
const LABEL_COLON = new RegExp("^" + LABEL_SEP + "*(?:[A-Za-z]+(?:" + LABEL_SEP + "+[A-Za-z]+){0,3}" + LABEL_SEP + "*)?:");
/** A quote masked to \x00N\x00 right after him, past his possessive: `the owner's "80% line"`, `owner "ship it"`. */
const QUOTE_AFTER = new RegExp("^" + PY_S + "*(?:['’]s)?" + PY_S + "*\\x00\\d+\\x00", "u");
/** His own possessive at the head of what follows him, skipped before the speech words are read. */
const POSSESSIVE_HEAD = new RegExp("^" + PY_S + "*['’]s(?![" + W + "])", "u");
/** A bare subject alone in a table cell: a `|` before it, and a `|`, a sentence end or nothing after it. */
const TABLE_LEAD = new RegExp("\\|" + PY_S + "*$");
const TABLE_TAIL = new RegExp("^" + PY_S + "*(?:\\||[.!?]|$)");
/** A task field holds one seat, optionally followed by its availability. Read it before NOT_NUMBERS erases both
 *  `task/42` and the date, leaving `owner lilac is walled until ):` looking like a four-word speaker label. */
const TASK_OWNER_FIELD = new RegExp(
  /(\btask\/\d+\b(?:[^)\]]{0,120}?[(:,;|\[])?\s*)/.source +
  /owner(?:\s*:\s*|\s+)@?([a-z][a-z0-9_.-]{0,63})(?:\s+is\s+[a-z-]+(?:\s+until\s+\d{1,2}-\d{1,2})?)?/.source +
  /(?=\s*(?:[)\],;|]|[.!?]?$))/.source, "gi",
);
/** How far around a bare subject `speaks` reads: four words after and three before fit well inside it. */
const SPEECH_SPAN = 120;

interface Speech {
  readonly verbs: ReadonlySet<string>;
  readonly nouns: ReadonlySet<string>;
}
const PRONOUNS: readonly string[] = ["he", "she", "they", "you"];
function speechWords(subject: readonly string[]): Speech {
  const bare = new Set(subject.map((w) => splitWords(w.toLowerCase())).filter((p) => p.length === 1).map((p) => p[0]));
  const verbs: Set<string> = new Set();
  const nouns: Set<string> = new Set();
  for (const phrase of subject) {
    const parts = splitWords(phrase.toLowerCase());
    const last = parts[parts.length - 1];
    if (parts.length < 2 || bare.has(last)) continue;
    (PRONOUNS.includes(parts[0]) ? verbs : nouns).add(last);
  }
  return { verbs, nouns };
}

function speaks(lead: string, rest: string, speech: Speech): boolean {
  const tail = rest.slice(0, SPEECH_SPAN);
  const after = (tail.replace(POSSESSIVE_HEAD, " ").match(/[A-Za-z]+/g) ?? []).slice(0, 4);
  const ofField = OF_AFTER.test(tail) && !after.some((w) => speech.verbs.has(w.toLowerCase()) || speech.nouns.has(w.toLowerCase()));
  // A quote of his right before him is his even across a row's `owner of X`: `"ship it", said the owner of this repo`
  // is inverted speech, and the field arm that landed for item 215 left it unlooked-up by stopping the whole function.
  // `a teammate ruled that "..." for the owner of task/42` is not: `for` is no reporting word, so the ruling stays the
  // teammate's.
  const quoteAt = lastMatchEnd(/\x00\d+\x00/gu, lead);
  const quoteFirst = quoteAt >= 0 && /[A-Za-z]/u.test(lead.slice(quoteAt)) && QUOTE_THEN_HIM.test(lead.slice(quoteAt));
  if (ofField && !quoteFirst) return false;
  if (after.some((w, i) => /^(?:been|being)$/i.test(w) && after.slice(i + 1).some((p) => speech.verbs.has(p.toLowerCase())))) return false;
  if (LABEL_COLON.test(tail) || QUOTE_AFTER.test(tail)) return true;
  // In “it read … as words attributed to the owner, and asked …”, the hook asked, not the owner.
  // Discount only the verb immediately after the conjunction, not other speech in the sentence.
  const reportedLabel = /\bas words attributed to the (?:human )?$/i.test(lead) && /^, (?:and|then) /i.test(tail);
  const ofObject = OF_OBJECT.test(lead) && !POSSESSIVE_HEAD.test(tail);
  if (after.some((w, i) => !(reportedLabel && i === 1) && !ofObject && speech.verbs.has(w.toLowerCase()))) return true;
  if (!ofObject && after.slice(0, 2).some((w) => speech.nouns.has(w.toLowerCase()))) return true;
  // `Said the owner` is his speech; who `asks the owner` speaks to him.
  const before = (lead.match(/[A-Za-z]+/g) ?? []).slice(-3);
  return before.some((w) => speech.verbs.has(w.toLowerCase()) && !/^ask/i.test(w));
}

/** An `owner` that is a role: `by owner`, `each owner`, `without an owner`. */
const ROLE_LEAD = /(?:^|[^\p{L}\p{N}_-])(?:an|its|their|each|no|one|every|any|whose|last|largest|another|by)\s*$/iu;
const BY_LEAD = /(?:^|[^\p{L}\p{N}_-])by\s*$/iu;
const OF_OBJECT = /\bof\s+(?:the\s+|a\s+|an\s+|his\s+|her\s+|their\s+|my\s+|your\s+|its\s+)?$/iu;
const OF_AFTER = /^\s+of\s/iu;
/** One of the other roles a site account goes by, joined to `owner` in a list of accounts. */
const ROLE_ACCOUNT = "(?:member|guest|visitor|editor|viewer|admin)";
/** `and`, a comma or a slash: what joins the two roles of a list. */
const ROLE_JOIN = PY_S + "*(?:and|,|" + "/" + ")" + PY_S + "*";
/** `owner` stands right after a ROLE (`member and owner`), or right before one (`owner and member`). */
const ROLE_BEFORE_OWNER = new RegExp(ROLE_ACCOUNT + ROLE_JOIN + "$", "iu");
const ROLE_AFTER_OWNER = new RegExp("^" + ROLE_JOIN + ROLE_ACCOUNT + "(?![\\p{L}\\p{N}_])", "iu");
const ROLE_COLON = new RegExp("^" + LABEL_SEP + "*:", "u");
function joinedRoleList(lead: string, tail: string): boolean {
  const head = tail.slice(0, SPEECH_SPAN);
  if (ROLE_BEFORE_OWNER.test(lead)) return ROLE_COLON.test(head);
  const joined = ROLE_AFTER_OWNER.exec(head);
  return joined !== null && ROLE_COLON.test(head.slice(joined[0].length));
}
const TO_HIM = /(?:^|[^\p{L}\p{N}_-])(?:for|(?<!according )to|waits? on|waiting on|(?:tell|told|telling|ask|asks|asked|asking|show|shows|showed|write|wrote|answer|answers|answered|remind|reminded))\s*$/iu;
const QUOTE_BEFORE_HIM = /\x00\d+\x00/;
/** `owner some-seat`: the seat that holds the thing, by its name. */
const ROLE_SEAT = /^\s+@?[a-z][a-z0-9]*(?:-[a-z0-9]+)+(?![\p{L}\p{N}_])/u;
/** A quote he is the speaker of stands right after him, a label colon or a reporting verb between them. */
const QUOTE_NEXT = /^[^\x00:;]{0,40}:?\s*\x00/u;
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
/** How many words of his own clause may stand between him and the quote. */
const GIVEN_WORDS = 12;
const STRAIGHT = /^(?:\s*['’]s\s+[\p{L}]+)?[^\p{L};|]*(?:(?:am|pm|pt|z|verbatim)(?![\p{L}\p{N}_])[^\p{L};|]*)*$/iu;
/** How many words may stand between a colon and the quote it opens. */
const OPENED_WORDS = 3;
const CALLED_PROGS: readonly string[] = ["fleet", "fab", "git", "cargo"];
const SPOKEN_WORDS: readonly string[] = ["s", "is", "was", "are", "were", "should", "must", "needs", "will", "never", "always", "can"];
function is_call(span: string): boolean {
  const words = splitWords(span);
  if (words.length === 0 || !CALLED_PROGS.includes(words[0].toLowerCase())) return false;
  const after = words.slice(1, 3).map((w) => w.replace(/[^a-z]/gu, "").toLowerCase());
  return !after.some((w) => SPOKEN_WORDS.includes(w));
}

/** Whether `gap`, the text between him and the first quote after him, still gives him the quote. After a verb of speech of his own
 *  (`verbed`) it does up to the end of the sentence, unless another speaks between them. */
function reaches(gap: string, verbed: boolean): boolean {
  if (STRAIGHT.test(gap)) return true;
  if (verbed) return !OTHER_SPEAKS.test(gap.replace(/^\s*\S*\s*\S*/u, ""));
  if (CLAUSE_END.test(gap) || splitWords(gap).length > GIVEN_WORDS) return false;
  if (gap.split(")").length > gap.split("(").length) return false;
  const colon = gap.indexOf(":");
  if (colon >= 0 && splitWords(gap.slice(colon + 1)).length > OPENED_WORDS) return false;
  return !OTHER_SPEAKS.test(gap.replace(/^\s*\S*\s*\S*/u, ""));
}

/** What may stand after him and still leave a quote that came before him his: nothing, his possessive, a filler or a
 *  date's words, or one of his own speech verbs. `QUOTE_THEN_HIM` reads only the gap BETWEEN the two and cannot see
 *  past his name, so `"...", Quinn made it today's hill` (the row d7534da475b5) read the quotation as his. Any word
 *  outside this list opens the next clause and signs nothing. The filler words are `QUOTE_THEN_HIM`'s
 *  own plus the prepositions a date signs with; the rest are what NOT_NUMBERS leaves of `12-16 1:33 PM PT`. Read only
 *  where the gap itself holds no speech word, so the inverted `"...", said the owner of this repo` stays his speech
 *. */
const SIGN_AFTER = /^(?:is|was|are|were|as|per|from|by|in|the|of|on|at|to|for|am|pm|pt|z|utc|gmt|est|pdt|pst|cet|verbatim|ago|today|yesterday|morning|afternoon|evening|night)$/iu;
function signs(after: string, speech: Speech): boolean {
  if (POSSESSIVE_HEAD.test(after)) return true;
  const first = (after.match(/[A-Za-z]+/g) ?? []).at(0)?.toLowerCase();
  return first === undefined || speech.verbs.has(first) || SIGN_AFTER.test(first);
}

/** The placeholders (`\x00N\x00`) of the quotes `text` gives to the speaker at `from`..`to`. */
function given(text: string, from: number, to: number, verbed: boolean, speech: Speech): number[] {
  const marks = Array.from(text.matchAll(/\x00(\d+)\x00/g));
  const out: number[] = [];
  let at = to;
  for (const m of marks.filter((q) => q.index >= to)) {
    const gap = text.slice(at, m.index);
    const said = out.length === 0
      ? reaches(gap, verbed)
      : QUOTE_JOIN.test(gap);
    if (!said) break;
    out.push(parseInt(m[1], 10));
    at = m.index + m[0].length;
  }
  if (out.length > 0) return out;
  at = from;
  for (const m of marks.filter((q) => q.index < from).reverse()) {
    const gap = text.slice(m.index + m[0].length, at);
    if (!(out.length === 0 ? QUOTE_THEN_HIM : QUOTE_JOIN).test(gap)) break;
    // Only marks stand between the quote and him, so QUOTE_THEN_HIM cannot see what he does after his name.
    if (out.length === 0 && /^[.,()\s–—-]*$/.test(gap) && !signs(text.slice(to), speech)) break;
    out.push(parseInt(m[1], 10));
    at = m.index;
  }
  return out;
}

/** Whether a subject with no quote reports what he said: a verb of speech, a label colon, or a noun of speech that says what
 *  it is (`his words were never ...`, `the owner's 80% line`). `His word covers it` and `if he says` report nothing. */
function reports(word: string, lead: string, tail: string, speech: Speech): boolean {
  const supposed = /(?:^|\s)(?:if|when|until|unless|whether|once)\s*$/iu.test(lead);
  // `The cure he asked for` names a thing; it says none of his words.
  if (/[\p{L}\p{N}]\s*$/u.test(lead) && /asked$/iu.test(word) && /^\s*(?:for|about)(?![\p{L}\p{N}_])/iu.test(tail)) return false;
  const parts = splitWords(word.toLowerCase());
  const noun = parts.length === 1
    ? (/^\s*(?:['’]s)?\s*(words?)(?![\p{L}\p{N}_])/iu.exec(tail)?.[0] ?? null)
    : speech.nouns.has(parts[parts.length - 1]) ? "" : null;
  if (noun === null) return !supposed;
  return /^\s*(?:were|was|are|is|of|:)(?![\p{L}\p{N}_])/iu.test(tail.slice(noun.length)) || /^\s*:/u.test(tail.slice(noun.length));
}

/** End offset of the last regex match in `s`, or `-1` when none matches. */
function lastMatchEnd(re: RegExp, s: string): number {
  re.lastIndex = 0;
  let end = -1;
  for (let hit = re.exec(s); hit !== null; hit = re.exec(s)) {
    end = hit.index + hit[0].length;
  }
  re.lastIndex = 0;
  return end;
}

/** `attributions(text, worker_directed)` with the settings read from `host`. Returns [] when the text names no owner. */
function attributions(host: Host, text: string, workerDirected: boolean): Attribution[] {
  let subject: readonly string[] = QUOTE_SUBJECT_WORDS;
  if (workerDirected) {
    subject = subject.filter((word) => {
      const lead = splitWords(word.toLowerCase());
      return lead.length === 0 || (lead[0] !== "you" && lead[0] !== "your");
    });
  }
  if (!text || subject.length === 0) return [];
  const names = (host.fact("ownerwords.names") ?? []).filter((n: string) => n !== "" && !subject.includes(n));
  // `(?i)(?<![\w-])(...)(?![\w-]|'(?!s\b))`: a Unicode word character, `-`, and a `'s` right after is the possessive.
  const subj = new RegExp(
    "(?<![" + W + "\\-])(" + alternation([...subject, ...names]) + ")(?![" + W + "\\-]|'(?!s(?!" + W + ")))",
    "giu",
  );
  const undated_all = " " + splitWords(text.replace(NOT_NUMBERS, " ")).join(" ") + " ";
  if (!subj.test(undated_all)) {
    subj.lastIndex = 0;
    return [];
  }
  subj.lastIndex = 0;
  const before = new Set(QUOTE_NOT_SUBJECT_BEFORE.map((w) => w.toLowerCase()));
  const after = new Set(QUOTE_NOT_SUBJECT_AFTER.map((w) => w.toLowerCase()));
  const notPhrases = QUOTE_NOT_SUBJECT_PHRASES;
  const phraseRe = notPhrases.length > 0
    ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(notPhrases) + ")" + PY_S + "*$", "iu")
    : null;
  const rules = QUOTE_RULE_WORDS;
  const ruleRe = rules.length > 0 ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(rules) + ")(?![" + W + "\\-])", "iu") : null;
  const nums = QUOTE_NUMBER_WORDS;
  const numRe = nums.length > 0 ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(nums) + ")(?![" + W + "])", "iu") : null;
  const least = QUOTE_MIN_CHARS;
  const speech = speechWords(subject);
  const spans: string[] = [];
  // "He" is him only where the text names him.
  const escapeU = (s: string): string => s.replace(/[\\^$.*+?()[\]{}|]/g, "\\$&").replace(/ /g, "\\s+");
  const ownerNames = ["owner", "owner's", "owner’s", ...names].sort((a, b) => b.length - a.length);
  const ownerRe = new RegExp("(?<![" + W + "\\-])(?:" + ownerNames.map(escapeU).join("|") + ")(?![" + W + "\\-])", "giu");
  const him = ownerRe.test(text);
  ownerRe.lastIndex = 0;
  const ownerSet = new Set(["owner", ...names.map((n: string) => n.toLowerCase())]);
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

  // Mask each quoted span with a NUL placeholder, as Python does, so a sentence split does not cut a quote.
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
    // Mask only the assignment for subject matching. Another subject in this very sentence still speaks, and the
    // original sentence below supplies its quotes, numbers and displayed text.
    const subjects = sentence.replace(TASK_OWNER_FIELD, (match, lead, seat) => {
      const word = seat.toLowerCase().replace(/\.$/, "");
      const field = match.slice(lead.length);
      if (speech.verbs.has(word) || speech.nouns.has(word) || ruleRe?.test(field) || numRe?.test(field)) return match;
      return lead;
    });
    const undated = splitWords(subjects.replace(NOT_NUMBERS, " ")).join(" ");
    const his: Set<number> = new Set();
    let reported = false;
    let direct = false; // reported, and not by a label with other words before its colon: a bare number may be his rule
    subj.lastIndex = 0;
    for (let m = subj.exec(undated); m !== null; m = subj.exec(undated)) {
      const lead = Array.from(undated.slice(0, m.index)).slice(-60).join("");
      const found = lead.slice(-40).match(/[A-Za-z]+/g);
      let prior: string[] = found === null ? [] : Array.from(found);
      if (prior.length > 1 && prior[prior.length - 1].toLowerCase() === "s" && /['’]s\s*$/.test(lead)) {
        prior = prior.slice(0, -1);
      }
      const bareSubject = !splitWords(m[0]).join(" ").includes(" ");
      let negated = (bareSubject && prior.length > 0 && before.has(prior[prior.length - 1].toLowerCase())) ||
        (phraseRe !== null && phraseRe.test(lead));
      const tail = undated.slice(m.index + m[0].length);
      if (!negated && bareSubject && !QUOTE_BEFORE_HIM.test(lead) && joinedRoleList(lead, tail)) negated = true;
      if (!negated && after.size > 0 && !new RegExp("^" + PY_S + "*['’]s(?!" + W + ")", "u").test(tail)) {
        const nxt = new RegExp("^" + PY_S + "*([" + W + "][\\p{L}\\p{N}_.-]*)", "u").exec(tail);
        negated = nxt !== null && after.has(nxt[1].toLowerCase());
      }
      // A table's column header (`| owner |`, `| owner.` closing a header line) names no one; a cell that goes on
      // (`| owner said "never run >4" |`) is read as any sentence is.
      if (!negated && bareSubject && TABLE_LEAD.test(lead) && TABLE_TAIL.test(tail)) negated = true;
      // A multi-word subject (`he said`, `per the owner`) carries its own speech; a bare one must speak (`speaks`).
      if (!negated && bareSubject && (ROLE_LEAD.test(lead) && !(BY_LEAD.test(lead) && QUOTE_NEXT.test(tail)) || (!QUOTE_NEXT.test(tail) && ROLE_SEAT.test(tail)))) negated = true;
      if (!negated && (bareSubject || names.includes(m[0].toLowerCase())) && !QUOTE_BEFORE_HIM.test(lead) && TO_HIM.test(lead.replace(/\bthe\s*$/iu, "")) && !POSSESSIVE_HEAD.test(tail) &&
        !(tail.match(/[A-Za-z]+/g) ?? []).slice(0, 2).some((w) => speech.verbs.has(w.toLowerCase()))) negated = true;
      const first = splitWords(m[0].toLowerCase())[0];
      if (!negated && (first === "he" || first === "his" || first === "him")) {
        const seats = loadSeatRe();
        if (seats !== null) {
          const prefix = priorContext ? priorContext + " " + undated.slice(0, m.index) : undated.slice(0, m.index);
          const seatEnd = lastMatchEnd(seats, prefix);
          if (seatEnd >= 0 && seatEnd > lastMatchEnd(ownerRe, prefix)) {
            negated = true;
          }
        }
      }
      // A quote right at him is given to him without a verb; his name is nobody else's, so a colon before the quote or his name
      // after it will do.
      const gap = tail.slice(0, Math.max(0, tail.indexOf("\x00")));
      const beside = (gap !== "" && STRAIGHT.test(gap)) || (names.includes(m[0].toLowerCase()) && (/:\s*$/u.test(gap) || /\x00[^\x00]*$/u.test(lead)));
      if (negated || (bareSubject && !beside && !speaks(lead, tail, speech))) continue;
      const verbed = [splitWords(m[0]).pop() ?? "", ...(tail.match(/[A-Za-z]+/g) ?? []).slice(0, 2)].some((w) => speech.verbs.has(w.toLowerCase()));
      for (const n of given(undated, m.index, m.index + m[0].length, verbed, speech)) {
        if (is_call(spans[n])) continue;
        his.add(n);
      }
      if (!names.includes(m[0].toLowerCase()) && (him || (first !== "he" && first !== "his")) && reports(m[0], lead, tail, speech)) {
        reported = true;
        direct ||= !bareSubject || /^\s*:/u.test(tail) || POSSESSIVE_HEAD.test(tail) || !LABEL_COLON.test(tail) ||
          (tail.match(/[A-Za-z]+/g) ?? []).slice(0, 2).some((w) => speech.verbs.has(w.toLowerCase()) || speech.nouns.has(w.toLowerCase()));
      }
    }
    priorContext = priorContext ? priorContext + " " + undated : undated;
    if (his.size === 0 && !reported) continue;
    // Resolve any placeholders in the quoted spans (for nested quotes)
    const unmask = (s: string): string => s.replace(/\x00(\d+)\x00/g, (_m, i: string) => '"' + spans[parseInt(i, 10)] + '"');
    let quoted = Array.from(his).sort((a, b) => a - b).map((n) => unmask(spans[n]));
    quoted = quoted.filter((q) => splitWords(q).join(" ").length >= least);
    const bare = sentence.replace(/\x00\d+\x00/g, " ");
    const hasRule = reported && ((ruleRe !== null && ruleRe.test(bare)) || (numRe !== null && numRe.test(bare)) ||
      (direct && /\p{Nd}/u.test(bare.replace(RULE_NUMBERS, " "))));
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
  const workerDirected = facts.tool !== null && QUOTE_SPAWN_TOOLS.includes(facts.tool) ||
    /\bfleet\s+(?:chat|dm)\b/.test(facts.command ?? "");
  if (!text || attributions(host, text, workerDirected).length === 0) return { kind: "abstain" };

  const most = QUOTE_MAX_ATTRIBUTIONS;
  const built = noteLines(host, text, workerDirected, most);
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

/** `note_lines(text, index, worker_directed, transcript)`: typed note evidence for each attribution. */
function noteLines(host: Host, text: string, workerDirected: boolean, most: number): NoteResult {
  const width = QUOTE_CONTEXT_CHARS;
  const cap = QUOTE_SENTENCE_CHARS;
  const transcript = host.fact("payload", "transcript_path");
  const transcriptPath = typeof transcript === "string" ? transcript : null;
  const out: Note[] = [];
  for (const [sentence, quoted, hasRule] of attributions(host, text, workerDirected).slice(0, most)) {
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
