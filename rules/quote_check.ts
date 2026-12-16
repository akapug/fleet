// fleetd/hooks/rungs/quote_check.py as a hosted rule: text that puts a rule, a number or a prohibition in the owner's
// mouth reads his record at the act, and a not-found or unquoted attribution is a NOTE, never a refusal.
//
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
//
// WHO SPEAKS (gen5 12-09, the owner: "fix those misreading hooks"): a multi-word subject (`he said`, `per the owner`) names
// his speech by itself, as gen3; a bare one (`owner`) attributes only where it speaks (`speaks`: a speech verb or noun
// beside it, a quote right after it, a label colon). Gen3 read every sentence a bare `owner` sat in, so a writer's own
// `served.duty == owner` beside a line number was noted as words put in his mouth. Every gen3 replayed case answers
// as gen3 recorded (gen3_rule_parity.rs); the narrower trigger reads no new fact.
//
// `UserPromptSubmit` abstains. The rung once recorded the owner's prompt there (and this rule deferred the whole prompt
// to Python for it), but the prompt's settlement already writes that record for every prompt, answered by Python or by
// fleetd-rs: fleetd/hooks/settle.py `prompt_open` (`quote_check.record_prompts`), which the after-only op runs for a
// native answer once it has left.
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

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
    "setting:quote_check.shell_acts",
    "setting:quote_check.spawn_tools",
    "setting:quote_check.write_paths",
    "setting:quote_check.subject_words",
    "setting:quote_check.not_subject_before",
    "setting:quote_check.not_subject_after",
    "setting:quote_check.not_subject_phrases",
    "setting:quote_check.rule_words",
    "setting:quote_check.number_words",
    "setting:quote_check.quote_min_chars",
    "setting:quote_check.context_chars",
    "setting:quote_check.sentence_chars",
    "setting:quote_check.max_attributions",
    "payload:tool_input",
    "payload:transcript_path",
    "payload:session_id",
    "payload:agent_id",
    "shell.parse",
    "ownerwords.find",
    "ownerwords.nearest",
    "quote.key",
    "door.said",
  ],
  effects: ["mark_scope_note"],
};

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

/** `re.escape` as Python 3.7+ escapes it: only the special characters escape, and `/` does NOT (unlike a naive class). */
function pyEscape(text: string): string {
  return text.replace(/[\\^$.*+?()[\]{}| -]/g, (ch) => "\\" + ch);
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

/** One attribution: the (whitespace-joined) sentence, its quoted spans, and whether a rule/number backs it. */
type Attribution = readonly [string, readonly string[], boolean];

/** A label colon after a bare subject: at most four words between him and it, its date and time already blanked by
 *  NOT_NUMBERS (`owner: "..."`, `Owner 12-09:`, `owner 12-09 ~07:50Z:`, `Owner 12-08 2:06pm PT, verbatim:`, `owner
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

/** The words a bare subject speaks through (gen5, 12-09): the last word of each multi-word subject phrase, so the setting
 *  that names his speech forms is the one list both read. A pronoun phrase gives a verb (`he said` gives `said`: `owner
 *  said`, `owner 12-09 asked`, `said the owner`); any other gives a noun (`his ruling` gives `ruling`: `the owner's
 *  ruling`, `owner decision`), read only right after him, since a noun further off or before him is another thing's
 *  (`bring-up order (owner ...)`, `owner) over all 3 words`). */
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

/** Whether a bare subject word is the speaker of its sentence: a speech verb within four words after it (`owner said`,
 *  `owner 12-09 asked`) or three before it (`said the owner`), a speech noun within two words after it (its own
 *  possessive `'s` skipped: `the owner's words`, `the owner's first goal`), a quote right after it, or a label colon. A bare `owner` elsewhere (`served.duty == owner`, `owner of the
 *  gen5 front`, `owner 18:46Z is livid`) is a noun in the writer's own sentence, never words put in his mouth. */
function speaks(lead: string, rest: string, speech: Speech): boolean {
  const tail = rest.slice(0, SPEECH_SPAN);
  if (LABEL_COLON.test(tail) || QUOTE_AFTER.test(tail)) return true;
  const after = (tail.replace(POSSESSIVE_HEAD, " ").match(/[A-Za-z]+/g) ?? []).slice(0, 4);
  // In “it read … as words attributed to the owner, and asked …”, the hook asked, not the owner.
  // Discount only the verb immediately after the conjunction, not other speech in the sentence.
  const reportedLabel = /\bas words attributed to the (?:human )?$/i.test(lead) && /^, (?:and|then) /i.test(tail);
  if (after.some((w, i) => !(reportedLabel && i === 1) && speech.verbs.has(w.toLowerCase()))) return true;
  if (after.slice(0, 2).some((w) => speech.nouns.has(w.toLowerCase()))) return true;
  const before = (lead.match(/[A-Za-z]+/g) ?? []).slice(-3);
  return before.some((w) => speech.verbs.has(w.toLowerCase()));
}

/** `attributions(text, worker_directed)` with the settings read from `host`. Returns [] when the text names no owner. */
function attributions(host: Host, text: string, workerDirected: boolean): Attribution[] {
  let subject = settingWords(host, "quote_check.subject_words");
  if (workerDirected) {
    subject = subject.filter((word) => {
      const lead = splitWords(word.toLowerCase());
      return lead.length === 0 || (lead[0] !== "you" && lead[0] !== "your");
    });
  }
  if (!text || subject.length === 0) return [];
  // `(?i)(?<![\w-])(...)(?![\w-]|'(?!s\b))`: a Unicode word character, `-`, and a `'s` right after is the possessive.
  const subj = new RegExp(
    "(?<![" + W + "\\-])(" + alternation(subject) + ")(?![" + W + "\\-]|'(?!s(?!" + W + ")))",
    "giu",
  );
  const undated_all = " " + splitWords(text.replace(NOT_NUMBERS, " ")).join(" ") + " ";
  if (!subj.test(undated_all)) {
    subj.lastIndex = 0;
    return [];
  }
  subj.lastIndex = 0;
  const before = new Set(settingWords(host, "quote_check.not_subject_before").map((w) => w.toLowerCase()));
  const after = new Set(settingWords(host, "quote_check.not_subject_after").map((w) => w.toLowerCase()));
  const notPhrases = settingWords(host, "quote_check.not_subject_phrases");
  const phraseRe = notPhrases.length > 0
    ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(notPhrases) + ")" + PY_S + "*$", "iu")
    : null;
  const rules = settingWords(host, "quote_check.rule_words");
  const ruleRe = rules.length > 0 ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(rules) + ")(?![" + W + "\\-])", "iu") : null;
  const nums = settingWords(host, "quote_check.number_words");
  const numRe = nums.length > 0 ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(nums) + ")(?![" + W + "])", "iu") : null;
  const least = settingInt(host, "quote_check.quote_min_chars");
  const speech = speechWords(subject);
  const spans: string[] = [];

  // Mask each quoted span with a NUL placeholder, as Python does, so a sentence split does not cut a quote.
  const hold = (m: RegExpExecArray): string => {
    spans.push(m[1]);
    return "\x00" + (spans.length - 1) + "\x00";
  };
  let masked = text.replace(QUOTE_DOUBLE, (...args) => hold([args[0], args[1]] as unknown as RegExpExecArray));
  masked = masked.replace(QUOTE_CURLY, (...args) => hold([args[0], args[1]] as unknown as RegExpExecArray));
  masked = masked.replace(QUOTE_SINGLE, (...args) => hold([args[0], args[1]] as unknown as RegExpExecArray));

  const out: Attribution[] = [];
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
    let named = false;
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
      if (!negated && after.size > 0 && !new RegExp("^" + PY_S + "*['’]s(?!" + W + ")", "u").test(tail)) {
        const nxt = new RegExp("^" + PY_S + "*([" + W + "][\\p{L}\\p{N}_.-]*)", "u").exec(tail);
        negated = nxt !== null && after.has(nxt[1].toLowerCase());
      }
      // A table's column header (`| owner |`, `| owner.` closing a header line) names no one; a cell that goes on
      // (`| owner said "never run >4" |`) is read as any sentence is.
      if (!negated && bareSubject && TABLE_LEAD.test(lead) && TABLE_TAIL.test(tail)) negated = true;
      // A multi-word subject (`he said`, `per the owner`) carries its own speech; a bare one must speak (`speaks`).
      if (!negated && (!bareSubject || speaks(lead, tail, speech))) {
        named = true;
        break;
      }
    }
    if (!named) continue;
    let quoted = Array.from(sentence.matchAll(/\x00(\d+)\x00/g)).map((m) => spans[parseInt(m[1], 10)]);
    quoted = quoted.filter((q) => splitWords(q).join(" ").length >= least);
    const bare = sentence.replace(/\x00\d+\x00/g, " ");
    const hasRule = (ruleRe !== null && ruleRe.test(bare)) || (numRe !== null && numRe.test(bare)) ||
      /\p{Nd}/u.test(bare.replace(NOT_NUMBERS, " "));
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
  const text = actText(host, facts);
  if (text !== null && typeof text !== "string") {
    return { kind: "cannot_decide", why: "not_moved:quote-check.write_content_incomplete" };
  }
  const workerDirected = facts.tool !== null && settingWords(host, "quote_check.spawn_tools").includes(facts.tool);
  if (!text || attributions(host, text, workerDirected).length === 0) return { kind: "abstain" };

  const most = settingInt(host, "quote_check.max_attributions");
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
    if (sid) {
      effects.push({ op: "mark_scope_note", args: { session: sid, agent, steer } });
    }
  }
  if (said.length === 0) return { kind: "abstain" };
  return effects.length > 0
    ? { kind: "note", text: said.join("\n"), effects }
    : { kind: "note", text: said.join("\n") };
}

/** One composed note, its status the rung's own. */
interface Note {
  readonly key: string;
  readonly lines: readonly string[];
  readonly status: "UNKNOWN" | "attested" | "observed";
}

interface NoteResult {
  readonly notes: readonly Note[];
  readonly not_moved?: string;
}

/** `note_lines(text, index, worker_directed, transcript)`: typed note evidence for each attribution. */
function noteLines(host: Host, text: string, workerDirected: boolean, most: number): NoteResult {
  const width = settingInt(host, "quote_check.context_chars");
  const cap = settingInt(host, "quote_check.sentence_chars");
  const transcript = host.fact("payload", "transcript_path");
  const transcriptPath = typeof transcript === "string" ? transcript : null;
  const out: Note[] = [];
  for (const [sentence, quoted, hasRule] of attributions(host, text, workerDirected).slice(0, most)) {
    let lines = [TAG + " you attribute to the owner: " + clip(sentence, cap)];
    let own = false;
    let unknown = false;
    for (const span of quoted) {
      const found = host.fact("ownerwords.find", span, transcriptPath);
      if (found.not_moved) return { notes: [], not_moved: found.not_moved };
      if (found.why !== null) {
        unknown = true;
        lines.push("  UNKNOWN: owner words could not be verified (" + found.why + "); no misattribution finding.");
        continue;
      }
      if (found.hit) {
        lines.push('  "' + clip(span, 80) + '" is his, record ' + found.hit.id.slice(0, 8) + " (" + when(found.hit.at) +
          "), in context: \"" + found.hit.excerpt + "\"; " + found.hit.cite);
        continue;
      }
      own = true;
      const near = host.fact("ownerwords.nearest", sentence, width);
      if (near.not_moved) return { notes: [], not_moved: near.not_moved };
      const clause = near.why !== null
        ? " His record is empty here (" + near.why + "): nothing to compare."
        : (near.clause ?? " No record of his shares a rare word with it.");
      lines.push('  "' + clip(span, 80) + '": no record of his holds these words.' + clause);
    }
    if (quoted.length === 0 && hasRule) {
      const miss = host.fact("ownerwords.nearest", sentence, width);
      if (miss.not_moved) return { notes: [], not_moved: miss.not_moved };
      if (miss.why !== null) {
        unknown = true;
        lines.push("  UNKNOWN: owner words could not be verified (" + miss.why + "); no misattribution finding.");
      } else {
        own = true;
        lines.push("  no quote of his words backs this." + (miss.clause ?? " No record of his shares a rare word with it."));
      }
    }
    if (unknown) {
      lines = [lines[0], "  UNKNOWN: owner words could not be fully verified; no misattribution finding."];
      own = false;
    }
    if (own) lines.push("  Quote his words or label this as yours.");
    // The latch id is a stock Python blake2b digest the rule cannot recompute (no crypto, no BigInt): the host answers it.
    const key = host.fact("quote.key", splitWords(sentence.toLowerCase()).join(" "));
    out.push({ key, lines, status: unknown ? "UNKNOWN" : own ? "attested" : "observed" });
  }
  return { notes: out };
}

/** `_act_text(call)`: the words this act carries, null for an unrelated act, or incomplete for a cut write. */
function actText(host: Host, facts: Facts): string | null | { incomplete: true } {
  // The tool_input is asked only where its words are read: a spawn's brief, and a write whose path the write_paths gate
  // admits. A shell act's words are the parsed command, and a write's path is facts.target (gen3's twin asked the
  // tool_input first on every call: ledger/divergences.jsonl quote-check-tool-input-after-the-path, a same-outcome row).
  let inputs: { readonly [key: string]: Json } | null = null;
  const inputsOf = (): { readonly [key: string]: Json } => {
    if (inputs === null) {
      const tin = host.fact("payload", "tool_input");
      inputs = isObject(tin) ? tin : {};
    }
    return inputs;
  };
  if (facts.tool !== null && SHELL_TOOLS.includes(facts.tool)) {
    const acts = settingWords(host, "quote_check.shell_acts");
    const act = acts.length > 0 ? new RegExp("(?<![" + W + "\\-])(?:" + alternation(acts) + ")(?![" + W + "\\-])", "u") : null;
    const command = facts.command ?? "";
    if (act === null || !acts.some((lead) => command.includes(splitWords(lead)[0] ?? ""))) return null;
    const sent: string[] = [];
    for (const c of host.fact("shell.parse").commands.filter((c) => c.origin !== "remote")) {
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
  if (facts.tool !== null && settingWords(host, "quote_check.spawn_tools").includes(facts.tool)) {
    const input = inputsOf();
    return incompleteWrite(input) ? { incomplete: true } : strings(input).join("\n");
  }
  if (facts.tool !== null && WRITE_TOOLS.includes(facts.tool)) {
    // facts.target is the file_path when it is a non-empty string; any other file_path is read as Python's str() reads it.
    const path = facts.target ?? String(inputsOf()["file_path"] ?? "");
    if (!settingWords(host, "quote_check.write_paths").some((g) => fnmatch(path, g))) return null;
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

/** `fnmatch.fnmatch(path, glob)` for the write-path gate, ported from `call_nice.ts` (a rule file owns its helpers). */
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
