// UNREAD: a reader that could not read (`holds` null) accuses no one. The claim is said once as UNREAD with what
// could not be read, and not at all when the reader's `session` names what of it this session's own tool calls
// read. The claim's file paths go to the reader (`claimPaths`), which resolves the checkout a git read runs in
// from them when the call's cwd is none.
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "state-claim",
  events: [
    "UserPromptSubmit",
    "PreToolUse:Bash",
    "PreToolUse:Monitor",
    "PreToolUse:Agent",
    "PreToolUse:Task",
    "PreToolUse:Workflow",
    "Stop",
  ],
  phase: "judge",
  cost: "costly",
  facts: [
    "payload:tool_input",
    "payload:session_id",
    "payload:agent_id",
    "payload:last_assistant_message",
    "setting:state_claim.enabled",
    "setting:state_claim.subject_words",
    "payload:stop_hook_active",
    "stop.turn_owner",
    "shell.parse",
    "state.read",
    "quote.key",
    "door.said",
  ],
  effects: ["mark_scope_note"],
};

const CLAIM_SHELL_ACTS: readonly string[] = ["fleet chat post", "fleet chat dm", "fleet dm", "fleet store add"];
const CLAIM_SPAWN_TOOLS: readonly string[] = ["Agent", "Task", "Workflow"];
const CLAIM_HEDGE_WORDS: readonly string[] = [
  "unchecked", "unknown", "inferred", "i think", "probably", "maybe", "might", "if", "unless", "whether",
  "when", "until", "once", "as soon as", "after", "before",
];
const CLAIM_SENTENCE_CHARS = 160;
const CLAIM_MAX_CLAIMS = 3;
const CLAIM_UNCHECKED_ENABLED = true;
const CLAIM_UNCHECKED_PHRASES: readonly string[] = [
  "i haven't checked", "i have not checked", "i haven't rechecked", "i have not rechecked",
  "i didn't check", "i did not check", "i haven't verified", "i have not verified",
  "i didn't verify", "i did not verify", "i haven't looked", "i have not looked",
  "i didn't look", "i did not look", "i never checked", "i never verified",
  "not sure why", "unclear why", "haven't checked", "has not checked",
  "not checked", "unverified", "unchecked",
];

const TAG = "[fleet state-claim]";
/** After a command's code span: what it answered. Quoted so, it is what was seen run, no claim about the release. */
const ANSWERED = /^\s+(?:answers|answered|says|said|prints|printed|returns|returned)\b/;
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];
/** Python's Unicode word character, as a class body: `\w` is `[\p{L}\p{N}_]`; the lookarounds spell `\b`. */
const W = "\\p{L}\\p{N}_";
/** Python's str.isspace() set: what `str.split()` splits on (quote_check.ts's PY_S). */
const PY_S = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_RUNS = new RegExp(PY_S + "+");
const PY_SPACE_ONE = new RegExp("^" + PY_S + "$");
const PY_TRIM = new RegExp("^" + PY_S + "+|" + PY_S + "+$", "g");
const PY_TAIL = new RegExp(PY_S + "+$", "g");
const TAIL_PUNCT = /[\s\p{P}]+$/u;
const WORD_CHAR = /[\p{L}\p{N}_]/u;
const TOKEN_SPANS = /`[^`]*`/g;
const TOKEN_IDS = /task\/\d+|[0-9a-fA-F]{7,40}/g;
let bareRefRe: RegExp | null = null;
let gitRevBaseRe: RegExp | null = null;
let gitRevSuffixRe: RegExp | null = null;
let taskIdRe: RegExp | null = null;
let landedTailPunctRe: RegExp | null = null;

function isGitRevTokenChar(code: number): boolean {
  return (
    isAsciiWord(code) ||
    code === 43 || // +
    code === 45 || // -
    code === 46 || // .
    code === 47 // /
  );
}

/** True when `raw` has single-token git revision syntax acceptable to `git merge-base --is-ancestor`:
 *  a SHA, branch/tag name, `refs/...`, or rev expression (`HEAD~1`, `main^2`, `main@{0}`, `v1^{commit}`),
 *  never whitespace, options, apostrophes, ranges (`..`), multi-word prose, or task IDs (`^task/\d+$`). */
function isValidGitRev(raw: string): boolean {
  if (raw === "" || raw.startsWith("-")) return false;
  let split = raw.length;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw.charCodeAt(i);
    if (ch === 126 || ch === 94 || (ch === 64 && i + 1 < raw.length && raw.charCodeAt(i + 1) === 123)) {
      split = i;
      break;
    }
  }
  const base = raw.slice(0, split);
  const suffix = raw.slice(split);
  if (suffix !== "") {
    if (gitRevSuffixRe === null) {
      gitRevSuffixRe = /^(?:\^(?:[0-9]*|\{[A-Za-z0-9]*\})|~[0-9]*|@\{[A-Za-z0-9._/+-]+\})*$/;
    }
    if (!gitRevSuffixRe.test(suffix)) return false;
  }
  if (base === "") return suffix.startsWith("@{");
  if (taskIdRe === null) taskIdRe = /^task\/\d+$/i;
  if (taskIdRe.test(base)) return false;
  if (gitRevBaseRe === null) gitRevBaseRe = /^(?:@|[A-Za-z0-9_][A-Za-z0-9._/+-]*)$/;
  if (!gitRevBaseRe.test(base)) return false;
  if (
    base.startsWith(".") ||
    base.startsWith("/") ||
    base.endsWith(".") ||
    base.endsWith("/") ||
    base.endsWith(".lock") ||
    base.indexOf(".lock/") >= 0 ||
    base.indexOf("..") >= 0 ||
    base.indexOf("//") >= 0 ||
    base.indexOf("/.") >= 0
  ) {
    return false;
  }
  return true;
}

function hasRevStructure(rev: string): boolean {
  return (
    rev.indexOf("/") >= 0 ||
    rev.indexOf("~") >= 0 ||
    rev.indexOf("^") >= 0 ||
    rev.indexOf("@{") >= 0
  );
}

function lastBareRef(prefix: string): Tok | null {
  if (prefix.indexOf("refs/") < 0) return null;
  if (bareRefRe === null) bareRefRe = /refs\/[A-Za-z0-9._/+~^@{}-]+/g;
  bareRefRe.lastIndex = 0;
  let last: Tok | null = null;
  let m: RegExpExecArray | null;
  while ((m = bareRefRe.exec(prefix)) !== null) {
    const start = m.index;
    if (start > 0 && isGitRevTokenChar(prefix.charCodeAt(start - 1))) {
      bareRefRe.lastIndex = start + 1;
      continue;
    }
    const text = m[0];
    if (isValidGitRev(text)) {
      last = { start, end: start + text.length, text };
    }
  }
  return last;
}

function isAsciiWord(code: number): boolean {
  return (
    (code >= 48 && code <= 57) ||
    (code >= 65 && code <= 90) ||
    (code >= 97 && code <= 122) ||
    code === 95
  );
}

function isWordBefore(text: string, idx: number): boolean {
  if (idx <= 0) return false;
  const code = text.charCodeAt(idx - 1);
  if (code < 128) return isAsciiWord(code);
  if (code >= 0xdc00 && code <= 0xdfff && idx >= 2) {
    return WORD_CHAR.test(text.slice(idx - 2, idx));
  }
  return WORD_CHAR.test(text[idx - 1]);
}

function isWordAt(text: string, idx: number): boolean {
  if (idx >= text.length) return false;
  const code = text.charCodeAt(idx);
  if (code < 128) return isAsciiWord(code);
  if (code >= 0xd800 && code <= 0xdbff && idx + 1 < text.length) {
    return WORD_CHAR.test(text.slice(idx, idx + 2));
  }
  return WORD_CHAR.test(text[idx]);
}

function isIdentJoiner(text: string, idx: number): boolean {
  if (idx < 0 || idx >= text.length) return false;
  const ch = text.charCodeAt(idx);
  return ch === 45 || ch === 47; // '-' or '/'
}

function isWordBoundary(text: string, start: number, end: number): boolean {
  return !isWordBefore(text, start) && !isWordAt(text, end);
}

function isPySpaceCode(text: string, idx: number): boolean {
  const ch = text.charCodeAt(idx);
  if (ch < 128) {
    return ch === 32 || (ch >= 9 && ch <= 13) || (ch >= 28 && ch <= 31);
  }
  return PY_SPACE_ONE.test(text[idx]);
}

function hasWordMatch(text: string, re: RegExp): boolean {
  re.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    if (isWordBoundary(text, m.index, m.index + m[0].length)) return true;
    re.lastIndex = m.index + 1;
  }
  return false;
}

const LISTS: readonly (readonly [readonly string[], string, boolean, boolean])[] = [
  [["is live", "are live", "is in the live release"], "live", true, false],
  [["isn't live", "is not live", "aren't live", "are not live"], "live", false, false],
  [["landed", "has landed", "is on main"], "landed", true, false],
  [["hasn't landed", "has not landed", "never landed", "is not on main", "is not landed", "isn't landed", "was not landed", "wasn't landed", "did not land", "didn't land", "not yet landed", "not landed"], "landed", false, false],
  [["was assigned to", "is assigned to"], "assigned", true, false],
  [["exists", "already exists"], "exists", true, false],
  [["was never built", "never built", "doesn't exist", "does not exist"], "exists", false, false],
  [["has no", "have no"], "exists", false, true],
  [["is stuck", "are stuck", "is hung", "are hung", "is jammed", "are jammed", "is frozen", "are frozen"], "stuck", true, false],
];

function truthy(value: Json | null | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function splitWords(text: string): string[] {
  return text.split(PY_RUNS).filter((p) => p !== "");
}

const NON_ASCII = /[^\x00-\x7f]/;
const PY_EXTRA_SPACE = /[\x1c-\x1f\x85]/;

/** `_words(key)`: the setting's non-blank words, each `str()`ed and stripped (quote_check.ts's). */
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
    const stripped = PY_EXTRA_SPACE.test(text) ? text.replace(PY_TRIM, "") : text.trim();
    if (stripped) out.push(stripped);
  }
  return out;
}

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

/** `re.escape` as Python 3.7+ escapes it, a space as `\s+`, longest first, joined by `|` (quote_check.ts's). */
function alternation(phrases: readonly string[]): string {
  const seen: Set<string> = new Set();
  const unique: string[] = [];
  for (const p of phrases) if (!seen.has(p)) { seen.add(p); unique.push(p); }
  unique.sort((a, b) => Array.from(b).length - Array.from(a).length);
  return unique.map((p) => pyEscape(p).replace(/\\ /g, "\\s+")).join("|");
}

function pyEscape(text: string): string {
  return text.replace(/[\\^$.*+?()[\]{}| -]/g, (ch) => "\\" + ch);
}

/** `_clip(text, n)`: Python's slice and rstrip with an ellipsis, a code-point count (quote_check.ts's). */
function clip(text: string, n: number): string {
  const cps = Array.from(text);
  if (cps.length <= n) return text;
  const cut = cps.slice(0, n - 1).join("");
  return cut.replace(PY_TAIL, "") + "…";
}

/** The text's sentences: split at `.`, `!`, `?` followed by whitespace or the end, and at newlines, none of it
 *  inside a `code span`. The punctuation stays on its sentence (a trailing `?` is how a question is known). */
function sentences(text: string): string[] {
  const out: string[] = [];
  const len = text.length;
  let start = 0;
  let code = false;
  for (let i = 0; i < len; i++) {
    const ch = text.charCodeAt(i);
    if (ch === 96) {
      code = !code;
      continue;
    }
    if (code) continue;
    if (
      ch === 10 ||
      ((ch === 46 || ch === 33 || ch === 63) && (i + 1 >= len || isPySpaceCode(text, i + 1)))
    ) {
      const s = text.slice(start, i + 1).trim();
      if (s !== "") out.push(s);
      start = i + 1;
    }
  }
  if (start < len) {
    const tail = text.slice(start).trim();
    if (tail !== "") out.push(tail);
  }
  return out;
}

/** Code spans and double-quoted spans blanked to spaces, position for position: a verb inside either is text to run,
 *  show or quote — never the author's claim (the row's spec.trigger). Newlines are kept so positions still align with
 *  the sentence the note quotes. */
function maskQuoted(sentence: string): string {
  // Code-unit positions throughout: verbHits and tokens index the same strings, so a length-preserving blank keeps
  // every index aligned with the sentence the note quotes.
  return sentence.replace(/`[^`\n]*`|"[^"\n]*"/g, (m) => " ".repeat(m.length));
}

/** The act text with fenced code blocks and quoted lines (`>` first non-space) blanked to spaces, newlines kept: those
 *  regions are never the author's claim, and blanking before sentence splitting keeps their line breaks harmless. */
function maskBlocks(text: string): string {
  if (text.indexOf("```") < 0 && text.indexOf(">") < 0) return text;
  // A fence opens and closes only at a line's start (three backticks inside a line hide nothing after them); an
  // unclosed fence runs to the end, as in Markdown.
  let fence = false;
  return text
    .split("\n")
    .map((line) => {
      const marker = /^\s*```/.test(line);
      if (!fence && !marker && !/^\s*>/.test(line)) return line;
      if (marker) fence = !fence;
      return " ".repeat(line.length);
    })
    .join("\n");
}

interface VerbGroup {
  readonly words: readonly string[];
  readonly lowerWords: readonly string[];
  readonly ascii: boolean;
  readonly read: string;
  readonly asserts: boolean;
  readonly hasNo: boolean;
  re: RegExp | null;
  reAscii: RegExp | null;
}

/** Longest whitespace-delimited token of a lowercased phrase: a necessary literal substring for any match. */
function phraseAnchor(lowerPhrase: string): string {
  let best = "";
  for (const part of lowerPhrase.split(/\s+/)) {
    if (part.length > best.length) best = part;
  }
  return best;
}

/** Load the verb lists once; keep a fast literal-anchor prefilter + lazy regexes without Unicode lookarounds so
 *  multi-paragraph Stop messages stay well inside the 50 ms QuickJS CPU wall even in debug builds. */
function loadVerbGroups(host: Host): {
  readonly groups: VerbGroup[];
  readonly anchors: readonly string[];
  readonly allLower: readonly string[];
} {
  const groups: VerbGroup[] = [];
  const allLower: string[] = [];
  const anchorSet: Set<string> = new Set();
  for (const [words, read, asserts, hasNo] of LISTS) {
    if (words.length === 0) continue;
    const lowerWords: string[] = [];
    let ascii = true;
    for (const w of words) {
      if (NON_ASCII.test(w)) ascii = false;
      const lw = w.toLowerCase();
      lowerWords.push(lw);
      allLower.push(lw);
      const a = phraseAnchor(lw);
      if (a) anchorSet.add(a);
    }
    groups.push({
      words,
      lowerWords,
      ascii,
      read,
      asserts,
      hasNo,
      re: null,
      reAscii: null,
    });
  }
  return {
    groups,
    anchors: Array.from(anchorSet),
    allLower,
  };
}

function hasAnyAnchor(lower: string, anchors: readonly string[]): boolean {
  for (let i = 0; i < anchors.length; i++) {
    if (lower.indexOf(anchors[i]) >= 0) return true;
  }
  return false;
}

interface Hit {
  readonly start: number;
  readonly end: number;
  readonly read: string;
  readonly asserts: boolean;
  readonly hasNo: boolean;
}

/** Every verb match in the sentence, longest-first per position and non-overlapping across lists: `never landed`
 *  is one claim, not `never landed` and a second `landed` inside it. */
function verbHits(sentence: string, groups: readonly VerbGroup[]): Hit[] {
  const hits: Hit[] = [];
  const asciiSentence = !NON_ASCII.test(sentence);
  const lower = asciiSentence ? sentence.toLowerCase() : "";
  for (const v of groups) {
    let re: RegExp;
    let hay: string;
    if (asciiSentence && v.ascii) {
      if (v.reAscii === null) v.reAscii = new RegExp(alternation(v.lowerWords), "g");
      re = v.reAscii;
      hay = lower;
    } else {
      if (v.re === null) v.re = new RegExp(alternation(v.words), "giu");
      re = v.re;
      hay = sentence;
    }
    re.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = re.exec(hay)) !== null) {
      const start = m.index;
      const end = start + m[0].length;
      if (
        isWordBoundary(sentence, start, end) &&
        !isIdentJoiner(sentence, start - 1) &&
        !isIdentJoiner(sentence, end)
      ) {
        hits.push({ start, end, read: v.read, asserts: v.asserts, hasNo: v.hasNo });
      } else {
        re.lastIndex = start + 1;
      }
    }
  }
  if (hits.length <= 1) return hits;
  hits.sort((a, b) => a.start - b.start || b.end - a.end);
  const out: Hit[] = [];
  let last = -1;
  for (const h of hits) {
    if (h.start < last) continue;
    out.push(h);
    last = h.end;
  }
  return out;
}

interface Tok {
  readonly start: number;
  readonly end: number;
  readonly text: string;
}

/** The fleet-target tokens of a sentence: code spans (text without backticks), task ids and hex shas (7-40). A sha or
 *  task id inside a code span is the span's own text, never a second token. */
function tokens(sentence: string): Tok[] {
  const out: Tok[] = [];
  const spans: (readonly [number, number])[] = [];
  TOKEN_SPANS.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = TOKEN_SPANS.exec(sentence)) !== null) {
    spans.push([m.index, m.index + m[0].length]);
    out.push({ start: m.index, end: m.index + m[0].length, text: m[0].slice(1, -1) });
  }
  const inside = (i: number): boolean => spans.some(([a, b]) => i >= a && i < b);
  TOKEN_IDS.lastIndex = 0;
  while ((m = TOKEN_IDS.exec(sentence)) !== null) {
    const start = m.index;
    const end = start + m[0].length;
    if (
      !isWordBoundary(sentence, start, end) ||
      isIdentJoiner(sentence, start - 1) ||
      isIdentJoiner(sentence, end)
    ) {
      TOKEN_IDS.lastIndex = start + 1;
      continue;
    }
    if (inside(start)) continue;
    out.push({ start, end, text: m[0] });
  }
  return out.sort((a, b) => a.start - b.start || b.end - a.end);
}

function clauseBounds(masked: string, start: number, end: number): readonly [number, number] {
  let lo = 0;
  for (let i = start - 1; i >= 0; i--) {
    const ch = masked.charCodeAt(i);
    if (ch === 59 || ch === 124) { // ';' or '|'
      lo = i + 1;
      break;
    }
  }
  let hi = masked.length;
  for (let i = end; i < masked.length; i++) {
    const ch = masked.charCodeAt(i);
    if (ch === 59 || ch === 124) { // ';' or '|'
      hi = i;
      break;
    }
  }
  return [lo, hi];
}

function isSeatToken(text: string): boolean {
  if (text === "" || /\s|\//.test(text) || isSha(text)) return false;
  return /^[A-Za-z][A-Za-z0-9_.-]*$/.test(text);
}

/** The claim's target: the nearest code span, task id or sha before the verb in the same clause; else the phrase from
 *  the last subject word in the same clause to the verb. `has no` names its target after the verb instead (the row's
 *  spec.trigger). `command` is true for a token, or the fallback's phrase when that phrase is one joined word
 *  (`state-claim`, `rule-host`) and so names a table's own row. False for a MULTI-WORD phrase, which is prose and is
 *  never looked up in the tables. */
function targetOf(
  sentence: string,
  hit: Hit,
  getSubjectRe: () => RegExp | null,
  toks: readonly Tok[],
): { readonly text: string; readonly command: boolean } | null {
  // A token is the command form: the words the sentence wrote as one word, or inside a code span.
  const token = (tok: Tok, text: string): { readonly text: string; readonly command: boolean } => ({
    text,
    command: true,
  });
  const [clauseStart, clauseEnd] = clauseBounds(sentence, hit.start, hit.end);
  if (hit.hasNo) {
    const after = toks.filter((t) => t.start >= hit.end && t.end <= clauseEnd);
    return after.length > 0 ? token(after[0], after[0].text) : null;
  }
  const before = toks.filter((t) => t.start >= clauseStart && t.end <= hit.start);
  const prefix = sentence.slice(clauseStart, hit.start);
  if (hit.read === "landed") {
    const bareRef = lastBareRef(prefix);
    const tok = before.length > 0 ? before[before.length - 1] : null;
    if (bareRef !== null && (tok === null || clauseStart + bareRef.end > tok.end)) {
      return token(bareRef, bareRef.text);
    }
    if (tok !== null) {
      const candidate = tok.text.trim();
      return isValidGitRev(candidate) ? token(tok, candidate) : null;
    }
  } else if (before.length > 0) {
    const tok = before[before.length - 1];
    const text = tok.text;
    // A release table names rules, verbs, settings and facts: never a path, a ref, a task, a glob or another program's command.
    if (hit.read === "live" || hit.read === "exists") {
      return namesATable(text) || (hit.read === "live" && isSha(text)) ? token(tok, text) : null;
    }
    if (hit.read === "stuck") {
      return isSeatToken(text) ? token(tok, text) : null;
    }
    return token(tok, text);
  }
  const subjectRe = getSubjectRe();
  if (subjectRe === null) return null;
  subjectRe.lastIndex = 0;
  let lastIndex = -1;
  let m: RegExpExecArray | null;
  while ((m = subjectRe.exec(prefix)) !== null) {
    if (isWordBoundary(prefix, m.index, m.index + m[0].length)) {
      lastIndex = m.index;
    } else {
      subjectRe.lastIndex = m.index + 1;
    }
  }
  if (lastIndex < 0) return null;
  let absLast = clauseStart + lastIndex;
  if (hit.read === "landed") {
    while (absLast > clauseStart && isGitRevTokenChar(sentence.charCodeAt(absLast - 1))) {
      absLast -= 1;
    }
    if (landedTailPunctRe === null) landedTailPunctRe = /[\s,;:!?)\]]+$/;
    const phrase = sentence.slice(absLast, hit.start).replace(landedTailPunctRe, "").trim();
    return isValidGitRev(phrase) && hasRevStructure(phrase) ? { text: phrase, command: false } : null;
  }
  const phrase = sentence.slice(absLast, hit.start).replace(TAIL_PUNCT, "").trim();
  // A task is owned by its id, never by a phrase about it.
  if (hit.read === "assigned") return null;
  if (hit.read === "stuck") {
    // A seat is one joined identifier (`fleet-demonc-qwen-2`); prose like "fleet nothing" or bare "seat" is never a seat name.
    return JOINED_WORD.test(phrase) && isSeatToken(phrase) ? { text: phrase, command: false } : null;
  }
  if (hit.read === "live" || hit.read === "exists") {
    return JOINED_WORD.test(phrase) ? { text: phrase, command: true } : null;
  }
  return phrase === "" ? null : { text: phrase, command: false };
}

/** One joined word a release table can hold as its own row: `state-claim`, `judge.mode`, `rule-host`. */
const JOINED_WORD = /^[A-Za-z0-9]+(?:[-_.][A-Za-z0-9]+)+$/;

/** The product verb a release's route table ships: a root (`fleet`, `fab`, `lab`, `fleetd`) plus space-joined words. */
const PRODUCT_VERB = /^(?:fleet|fab|lab|fleetd)(?: [A-Za-z0-9-][A-Za-z0-9_.-]*)+$/i;

function isSha(text: string): boolean {
  return /^[0-9a-fA-F]{7,40}$/.test(text);
}

function namesATable(text: string): boolean {
  if (PRODUCT_VERB.test(text)) return true;
  return /^[A-Za-z][A-Za-z0-9_.-]*$/.test(text) && !isSha(text);
}

/** `assigned`'s object: the first word after the verb, trailing punctuation dropped. */
function objectAfter(sentence: string, hit: Hit): string | null {
  const m = /^\s*(\S+)/.exec(sentence.slice(hit.end));
  if (m === null) return null;
  const word = m[1].replace(/[\p{P}`]+$/u, "");
  return word === "" ? null : word;
}

const SHELL_SYNTH = /[\\$`~]/;

/** Necessary literal check before compiling `act` or crossing FFI for `shell.parse`. Any command carrying shell
 *  escape/expansion syntax (`\`, `$`, `` ` ``, `~`), or any act phrase containing quotes, falls through to `shell.parse`. */
function mayMatchShellAct(command: string, acts: readonly string[]): boolean {
  if (SHELL_SYNTH.test(command)) return true;
  let plain: string | null = null;
  for (let i = 0; i < acts.length; i++) {
    const phrase = acts[i];
    if (phrase.indexOf("'") >= 0 || phrase.indexOf('"') >= 0) return true;
    if (plain === null) {
      plain = command.indexOf("'") >= 0 || command.indexOf('"') >= 0 ? command.replace(/['"]/g, "") : command;
    }
    const words = splitWords(phrase);
    let all = true;
    for (let j = 0; j < words.length; j++) {
      if (plain.indexOf(words[j]) < 0) {
        all = false;
        break;
      }
    }
    if (all) return true;
  }
  return false;
}

let pathRe: RegExp | null = null;
function claimPaths(sentence: string): string[] {
  if (sentence.indexOf("/") < 0) return [];
  if (pathRe === null) pathRe = /(?:^|[\s(\[`'",;])(\/?(?:[A-Za-z0-9_.@+-]+\/)+[A-Za-z0-9_@+-][A-Za-z0-9_.@+-]*\.[A-Za-z0-9]+)(?=$|[\s)\]`'",;:]|\.(?:$|\s))/g;
  pathRe.lastIndex = 0;
  const out: string[] = [];
  let m: RegExpExecArray | null;
  while ((m = pathRe.exec(sentence)) !== null && out.length < 4) {
    if (m[1].indexOf("..") < 0 && !out.includes(m[1])) out.push(m[1]);
  }
  return out;
}

/** `_act_text`: the words this act carries — a shell act's message words, a brief's `tool_input.prompt`, or a Stop's
 *  `last_assistant_message` — or null when the act is not one this rule reads. */
function actText(host: Host, facts: Facts): string | null {
  if (facts.event === "Stop") {
    const last = host.fact("payload", "last_assistant_message");
    return typeof last === "string" && last.trim() !== "" ? last : null;
  }
  if (facts.tool === null) return null;
  if (CLAIM_SPAWN_TOOLS.includes(facts.tool)) {
    const tin = host.fact("payload", "tool_input");
    const prompt = isObject(tin) ? tin["prompt"] : null;
    return typeof prompt === "string" && prompt.trim() !== "" ? prompt : null;
  }
  if (SHELL_TOOLS.includes(facts.tool)) {
    if (facts.command === null || facts.command === "") return null;
    const acts = CLAIM_SHELL_ACTS;
    if (acts.length === 0 || !mayMatchShellAct(facts.command, acts)) return null;
    const act = new RegExp("(?<![" + W + "\\-])(?:" + alternation(acts) + ")(?![" + W + "\\-])", "u");
    const sent: string[] = [];
    for (const c of host.fact("shell.parse").commands) {
      if (c.origin === "remote") continue;
      const argv = [c.program, ...c.args.map((w) => w.text)];
      if (!act.test(argv.join(" "))) continue;
      const spoken = argv.slice(1).filter((w) => w.includes(" ") && splitWords(w).join(" ") !== "");
      sent.push(spoken.length > 0 ? spoken.join("\n") : argv.slice(1).join(" "));
      if (c.stdin_body) sent.push(c.stdin_body[0]);
    }
    return sent.length > 0 ? sent.join("\n") : null;
  }
  return null;
}

function uncheckedNote(host: Host, facts: Facts, text: string): Verdict {
  if (facts.event !== "Stop") return { kind: "abstain" };
  const said = uncheckedSaid(host, text);
  return said === null ? { kind: "abstain" } : { kind: "note", text: said };
}

/*
 *  Only where the turn was the owner's (`stop.turn_owner`, `owner_provenance::StopTurn`): between agents a label is
 *  right as it is. `null` — a turn that does not read, or no provenance — stays silent rather than guessing whose
 *  turn it is. `stop_hook_active` says a Stop chain is already running, so the re-stop is not a new turn. 
*/
function uncheckedSaid(host: Host, text: string): string | null {
  if (!CLAIM_UNCHECKED_ENABLED) return null;
  if (truthy(host.fact("payload", "stop_hook_active"))) return null;
  if (host.fact("stop.turn_owner") !== true) return null;
  const phrases = CLAIM_UNCHECKED_PHRASES;
  if (phrases.length === 0) return null;
  const re = new RegExp(alternation(phrases), "giu");
  for (const sentence of sentences(maskBlocks(text))) {
    if (sentence.endsWith("?")) continue;
    // A phrase inside a code span or double quotes is text to run, show or quote, never the agent's admission
    // (the claim scan's maskQuoted).
    if (!hasWordMatch(maskQuoted(sentence), re)) continue;
    return [
      TAG + " you told the owner something was not checked: " + clip(sentence, CLAIM_SENTENCE_CHARS),
      "  Can one command settle it now? Then check it and say what you saw — or say why you cannot.",
    ].join("\n");
  }
  return null;
}

const TASK_STATE_PHRASES: readonly (readonly [readonly string[], string])[] = [
  [[
    "is not done", "isn't done", "not yet done", "not done",
    "is not closed", "isn't closed", "not yet closed", "not closed",
    "hasn't closed", "has not closed", "hasn't been closed", "has not been closed",
    "is still open", "is open", "stays open", "remains open",
    "is still active", "is active", "is still in progress", "is in progress",
    "is still pending", "is pending",
  ], "open"],
  [["is not open", "isn't open", "no longer open", "is closed", "was closed", "has closed", "has been closed", "already closed"], "closed"],
  [["is done", "is finished", "is complete", "is completed", "already done"], "done"],
  [["is abandoned", "was abandoned", "has been abandoned"], "abandoned"],
];

const OWNER_CARD_OPEN_RE = /\b(?:no|zero|0)\s+(?:open|pending)\s+(?:owner\s+|decision\s+)?(?:cards?|decisions?|asks?)\b|\b(?:no|zero|0)\s+(?:owner\s+)?(?:cards?|decisions?|asks?)\s+(?:waiting|pending|open)\b/i;
const OWNER_CARD_ABSENCE_RE = /\b(?:(?:still\s+)?(?:no|zero|0)\s+(?:new\s+|owner\s+|decision\s+|open\s+|pending\s+)?(?:cards?|decisions?|asks?)|nothing\s+(?:new\s+)?(?:has\s+been\s+|was\s+)?filed)\b/i;
const OWNER_CARD_CONTEXT_RE = /\b(?:card|cards|ask|asks|filed|since|after|waiting|pending|open|owner|your\s+page|still\s+no|new\s+decision|decision\s+card)\b/i;
const GPU_CARD_RE = /\b(?:gpu|rtx|pcie|vram|cuda|nvidia|amd|intel|slot|graphics|b70)\b/i;
const SINCE_TIME_RE = /\b(?:since|after)\s+(\d{4}-\d{2}-\d{2}t\d{2}:\d{2}(?::\d{2})?(?:z|[+-]\d{2}:?\d{2})?|\d{1,2}:\d{2}\s*(?:a\.?m\.?|p\.?m\.?)?(?:\s*(?:pt|pst|pdt|mt|mst|mdt|ct|cst|cdt|et|est|edt|utc|gmt|z))?|\d{1,2}:\d{2}z)\b/i;
const REL_WINDOW_RE = /\b(?:in|for)\s+the\s+(?:last|past)\s+(\d+\s*(?:minutes?|mins?|m|hours?|hrs?|h|days?|d))\b/i;

interface OwnerClaimCandidate {
  readonly sentence: string;
  readonly read: "task_state" | "owner_cards";
  readonly subject: string;
  readonly object: string | null;
}

let taskStateRe: RegExp | null = null;
let taskStateMap: { [phrase: string]: string } | null = null;

function ensureTaskStateMatcher(): { readonly re: RegExp; readonly map: { [phrase: string]: string } } {
  if (taskStateRe === null || taskStateMap === null) {
    const all: string[] = [];
    const map: { [phrase: string]: string } = {};
    for (const [phrases, state] of TASK_STATE_PHRASES) {
      for (const p of phrases) {
        const lp = p.toLowerCase();
        all.push(lp);
        map[lp] = state;
      }
    }
    taskStateRe = new RegExp(alternation(all), "g");
    taskStateMap = map;
  }
  return { re: taskStateRe, map: taskStateMap };
}

function collectOwnerClaims(text: string, getHedgeRe: () => RegExp | null): OwnerClaimCandidate[] {
  const lowerAll = text.toLowerCase();
  const hasTask = lowerAll.indexOf("task/") >= 0;
  const hasCardWord =
    lowerAll.indexOf("card") >= 0 ||
    lowerAll.indexOf("decision") >= 0 ||
    lowerAll.indexOf("ask") >= 0 ||
    lowerAll.indexOf("filed") >= 0;
  if (!hasTask && !hasCardWord) return [];
  const out: OwnerClaimCandidate[] = [];
  const hRe = getHedgeRe();
  for (const sentence of sentences(maskBlocks(text))) {
    if (sentence.endsWith("?")) continue;
    const masked = maskQuoted(sentence);
    if (hRe !== null && hasWordMatch(masked, hRe)) continue;
    const maskedLower = masked.toLowerCase();

    if (hasTask && sentence.toLowerCase().indexOf("task/") >= 0) {
      const { re, map } = ensureTaskStateMatcher();
      re.lastIndex = 0;
      const toks = tokens(sentence);
      let m: RegExpExecArray | null;
      let lastEnd = -1;
      while ((m = re.exec(maskedLower)) !== null) {
        const start = m.index;
        const end = start + m[0].length;
        if (start < lastEnd || !isWordBoundary(masked, start, end) || isIdentJoiner(masked, start - 1) || isIdentJoiner(masked, end)) {
          re.lastIndex = start + 1;
          continue;
        }
        lastEnd = end;
        const [lo] = clauseBounds(masked, start, end);
        const before = toks.filter((t) => t.start >= lo && t.end <= start);
        const tok = before.length > 0 ? before[before.length - 1] : null;
        if (tok === null) continue;
        const id = tok.text.trim();
        if (!/^task\/\d+$/i.test(id)) continue;
        const normPhrase = splitWords(m[0]).join(" ");
        const claimed = map[normPhrase];
        if (claimed) {
          out.push({ sentence, read: "task_state", subject: id.toLowerCase(), object: claimed });
        }
      }
    }

    if (hasCardWord) {
      const absMatch = OWNER_CARD_ABSENCE_RE.exec(masked);
      if (absMatch !== null) {
        const [lo, hi] = clauseBounds(masked, absMatch.index, absMatch.index + absMatch[0].length);
        const clause = masked.slice(lo, hi);
        if (OWNER_CARD_CONTEXT_RE.test(clause) && !(clause.toLowerCase().indexOf("card") >= 0 && GPU_CARD_RE.test(clause))) {
          const sinceM = SINCE_TIME_RE.exec(clause);
          const relM = sinceM === null ? REL_WINDOW_RE.exec(clause) : null;
          if (sinceM !== null) {
            out.push({ sentence, read: "owner_cards", subject: "since", object: sinceM[1].trim() });
          } else if (relM !== null) {
            out.push({ sentence, read: "owner_cards", subject: "since", object: relM[1].trim() });
          } else if (OWNER_CARD_OPEN_RE.test(clause)) {
            out.push({ sentence, read: "owner_cards", subject: "open", object: null });
          } else {
            out.push({ sentence, read: "owner_cards", subject: "recent", object: null });
          }
        }
      }
    }
  }
  return out;
}

export function judge(facts: Facts, host: Host): Verdict {
  // The owner's own prompt is never checked (the row's spec.trigger).
  if (facts.event === "UserPromptSubmit") return { kind: "abstain" };
  if (!truthy(host.fact("setting", "state_claim.enabled"))) return { kind: "abstain" };
  const text = actText(host, facts);
  if (text === null) return { kind: "abstain" };
  const { groups, anchors, allLower } = loadVerbGroups(host);
  const hasMainAnchors = allLower.length > 0 && hasAnyAnchor(text.toLowerCase(), anchors);
  if (!hasMainAnchors && facts.event !== "Stop") return { kind: "abstain" };
  let anyRe: RegExp | null = null;
  const getAnyRe = (): RegExp => {
    if (anyRe === null) anyRe = new RegExp(alternation(allLower));
    return anyRe;
  };

  let subjectLoaded = false;
  let subjectRe: RegExp | null = null;
  const getSubjectRe = (): RegExp | null => {
    if (!subjectLoaded) {
      subjectLoaded = true;
      const subjectWords = settingWords(host, "state_claim.subject_words");
      subjectRe = subjectWords.length > 0 ? new RegExp(alternation(subjectWords), "giu") : null;
    }
    return subjectRe;
  };
  let hedgeLoaded = false;
  let hedgeRe: RegExp | null = null;
  const getHedgeRe = (): RegExp | null => {
    if (!hedgeLoaded) {
      hedgeLoaded = true;
      hedgeRe = CLAIM_HEDGE_WORDS.length > 0 ? new RegExp(alternation(CLAIM_HEDGE_WORDS), "giu") : null;
    }
    return hedgeRe;
  };
  const getCap = (): number => CLAIM_SENTENCE_CHARS;
  const getMost = (): number => CLAIM_MAX_CLAIMS;

  const said: string[] = [];
  const effects: Effect[] = [];
  const seenSteer: { [steer: string]: boolean } = {};
  let reads = 0;
  let sidLoaded = false;
  let sid = "";
  let agent: string | null = null;
  // state_claim.read_budget_ms is one budget for every state.read of this act, kept inside the reader: once a read
  // answers "not read in time" the budget is spent, the rule reads no further claim and notes once that it could
  // not check — never hook_unavailable, never hook_deadline.
  let budgetHit = false;

  const noteScope = (steer: string): void => {
    if (!sidLoaded) {
      sidLoaded = true;
      const rawSid = host.fact("payload", "session_id");
      sid = typeof rawSid === "string" ? rawSid.trim() : "";
      const rawAgent = host.fact("payload", "agent_id");
      agent = typeof rawAgent === "string" && rawAgent.trim() ? rawAgent.trim() : null;
    }
    if (sid) {
      effects.push({ op: "mark_scope_note", args: { session: sid, agent, steer } });
    }
  };

  if (hasMainAnchors) {
    for (const sentence of sentences(maskBlocks(text))) {
      if (budgetHit) break;
      if (sentence.endsWith("?")) continue;
      const sentLower = sentence.toLowerCase();
      if (!hasAnyAnchor(sentLower, anchors) || !getAnyRe().test(sentLower)) continue;
      const masked = maskQuoted(sentence);
      const maskedLower = masked.toLowerCase();
      if (!hasAnyAnchor(maskedLower, anchors) || !getAnyRe().test(maskedLower)) continue;
      const hRe = getHedgeRe();
      if (hRe !== null && hasWordMatch(sentence, hRe)) continue;
      const hits = verbHits(masked, groups);
      if (hits.length === 0) continue;
      const toks = tokens(sentence);
      for (const hit of hits) {
        if (reads >= getMost()) break;
        const target = targetOf(masked, hit, getSubjectRe, toks);
        // An empty target (an empty code span) or one shaped as an option (a leading -) is no fleet target: never read.
        if (target === null || target.text.trim() === "" || target.text.trim().startsWith("-")) continue;
        // Plain words naming a fleet thing are a mention, never a claim about the release: nothing is read, and a true
        // sentence about a running process stands. Only the command form is looked up there — a token the sentence
        // wrote: a code span's own words, a task id, a sha.
        const read = hit.read === "live" || hit.read === "exists";
        if (read && !target.command) continue;
        const subject = target.text;
        const ran = sentence.indexOf("`" + subject + "`");
        if (read && ran >= 0 && ANSWERED.test(sentence.slice(ran + subject.length + 2))) continue;
        const object = hit.read === "assigned" ? objectAfter(masked, hit) : null;
        if (hit.read === "assigned" && object === null) continue;
        // Once per distinct claim per context, as quote-check: the sentence's latch id, skipped when door.said says it
        // was already told.
        const steer = "state-claim." + host.fact("quote.key", splitWords(sentence.toLowerCase()).join(" "));
        if (seenSteer[steer] || host.fact("door.said", { steer })) continue;
        reads += 1;
        const paths = claimPaths(sentence);
        const answer = host.fact(
          "state.read",
          paths.length > 0 ? { read: hit.read, subject, object, paths } : { read: hit.read, subject, object },
        );
        const holds = answer.holds;
        const source = typeof answer.source === "string" && answer.source !== "" ? answer.source : "the reader gave no source";
        const unread =
          holds === null &&
          typeof answer.source === "string" &&
          answer.source.indexOf("not read in time") >= 0;
        if (unread) {
          // The read itself ran out of the act's budget: the claim is unchecked, and no further claim is read.
          budgetHit = true;
          break;
        }
        if (holds !== null && holds === hit.asserts) continue;
        // A reader that could not read accuses no one. The claim is UNREAD: silent when this session's own tool calls read
        // its target or paths (`session`), else said once as unread, never as the author's.
        if (holds === null && typeof answer.session === "string" && answer.session !== "") continue;
        if (holds === null && typeof answer.source === "string" && answer.source === "") continue;
        seenSteer[steer] = true;
        const stop = source.endsWith(".") ? "" : ".";
        said.push(
          holds === null
            ? TAG + " UNREAD, no finding: could not check " + clip(sentence, getCap()) + "\n  " + source + stop
            : [
                TAG + " you state as fact: " + clip(sentence, getCap()),
                "  the system reads otherwise: " + source + stop,
                "  Read it, then say it, or label it unchecked.",
              ].join("\n"),
        );
        noteScope(steer);
      }
      if (reads >= CLAIM_MAX_CLAIMS) break;
    }
  }

  if (facts.event === "Stop" && !budgetHit && reads < getMost()) {
    const ownerClaims = collectOwnerClaims(text, getHedgeRe);
    if (
      ownerClaims.length > 0 &&
      !truthy(host.fact("payload", "stop_hook_active")) &&
      host.fact("stop.turn_owner") === true
    ) {
      for (const claim of ownerClaims) {
        if (reads >= getMost()) break;
        const steer = "state-claim." + host.fact("quote.key", splitWords(claim.sentence.toLowerCase()).join(" "));
        if (seenSteer[steer] || host.fact("door.said", { steer })) continue;
        reads += 1;
        const answer = host.fact("state.read", {
          read: claim.read,
          subject: claim.subject,
          object: claim.object,
        });
        const holds = answer.holds;
        const timedOut =
          holds === null &&
          typeof answer.source === "string" &&
          answer.source.indexOf("not read in time") >= 0;
        if (timedOut) {
          budgetHit = true;
          break;
        }
        // Only emit on a proven contradiction (holds === false): unreadable ledgers stay silent so zero UNREAD noise is added.
        if (holds !== false) continue;
        seenSteer[steer] = true;
        const source = typeof answer.source === "string" && answer.source !== "" ? answer.source : "the reader gave no source";
        const stop = source.endsWith(".") ? "" : ".";
        said.push(
          [
            TAG + " you state as fact: " + clip(claim.sentence, getCap()),
            "  the system reads otherwise: " + source + stop,
            "  Read it, then say it, or label it unchecked.",
          ].join("\n"),
        );
        noteScope(steer);
      }
    }
  }
  if (budgetHit) {
    // One line, once: the claims past the spent budget were never read, so they are unchecked — said as such, never
    // as "the system reads otherwise".
    const steer = "state-claim.read-budget";
    if (!host.fact("door.said", { steer })) {
      said.push(TAG + " could not check every claim: not read in time.");
      noteScope(steer);
    }
  }
  if (said.length === 0) return uncheckedNote(host, facts, text);
  return effects.length > 0
    ? { kind: "note", text: said.join("\n"), effects }
    : { kind: "note", text: said.join("\n") };
}
