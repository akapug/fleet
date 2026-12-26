// Ported by hand, line for line: every pattern, the field test, the order the settings are read in, the lines and their
// text. The one helper of another module the rung asks is `angles.named` (the `angles.named` fact, one ask per ANGLES
// line); `angles.ANGLES_MIN` and `angles.RULE` are constants, written here, and the fixture's texts hold them equal.
//
// NOT EXPRESSED: the angles note is counted in the friction ledger (`friction.record("argv-guard",
// "note.angles", ...)`) before it is said. No `EffectTable` op says a friction row yet, so the fixture counts the
// write as `unexpressed`; it waits on such an op.
//
// Python's `re` travels with the rule (RULES.md's table): `\b` and `\w` are Unicode word characters, `\s` and `.strip()`
// are Python's whitespace, `(?m)^` is a line start after `\n` only, and under `re.I` a literal `i` also matches U+0130
// and U+0131, which a JS `/iu` does not fold, so each is written `[iIİı]`. A value of the tool input that is not a string
// reads as Python's `str()` of it: a residual is a float whose value is whole (JSON `1.0` reads as `1`).
import type { Facts, Host, Json, MissingLine, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "class-brief",
  events: ["PreToolUse:Agent", "PreToolUse:Task"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:tool_input", "payload:session_id", "setting:classbrief.mode", "setting:classbrief.agent_types",
    "setting:classbrief.prior_art_mode", "setting:classbrief.prior_art_history", "setting:classbrief.angles_mode",
    "setting:classbrief.angles_agent_types", "angles.named",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const QUOTE_STRIP = /^[`'"]+|[`'"]+$/g;

const CLASS = /(?<![A-Za-z0-9_-])CLASS(?![\p{L}\p{N}_])[ \t]*:?[ \t]*([^\n]*)/gu;
const CURE = /(?<![A-Za-z0-9_-])CURE(?![\p{L}\p{N}_])[ \t:,|]*([^\n]*)/gu;
const BRIDGE_LINE = /(?<![A-Za-z0-9_-])INSTANCE-BRIDGE:[ \t]*([^\n]*?)[ \t]*->[ \t]*([^\n]*)/gu;
const PRIOR_ART = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?PR[iI\u0130\u0131]OR-ART`?[ \t]*:[ \t]*([^\n]*)/giu;
/** The label inside a line, in capitals as CLASS and CURE are read: a one-line brief has no line starts, and its answer
 *  ends at the next label (`LAYER:`, `OPS:`). fleetd-hooks hosted/prior_art.rs reads the same forms. */
const PRIOR_ART_INLINE = /(?<![A-Za-z0-9_-])PRIOR-ART`?[ \t]*:[ \t]*((?:(?!(?<=[ \t])(?!PRIOR-ART)[A-Z][A-Z-]{2,}:)[^\n])*)/gu;
const SOURCE_WORD = /[^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000`]+/gu;
const SOURCE_LINE = /(?:[0-9a-fA-F]{7,40}:)?[^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000:`<>]+:[1-9][0-9]*(?=$|[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000`),;|'"\]-]|[.:][)'"\]]*$|:[0-9])/u;
const EMPTY_SWEEP = /^none-found(?:[ \t]*[;,][ \t]*|[ \t]+)([^\n]+)(?=\n?$)/iu;
const ANGLES = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?ANGLES`?[ \t]*:[ \t]*([^\n]*)/giu;
const ANGLES_INLINE = /(?<![A-Za-z0-9_-])ANGLES`?[ \t]*:[ \t]*((?:(?!(?<=[ \t])(?!ANGLES)[A-Z][A-Z-]{2,}:)[^\n])*)/gu;
const TARGET = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?TARGET`?[ \t]*:[ \t]*([^\n]*)/giu;
const TARGET_INLINE = /(?<![A-Za-z0-9_-])TARGET`?[ \t]*:[ \t]*((?:(?!(?<=[ \t])(?!TARGET)[A-Z][A-Z-]{2,}:)[^\n])*)/gu;
const BENCH = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?BENCH`?[ \t]*:[ \t]*([^\n]*)/giu;
const BENCH_INLINE = /(?<![A-Za-z0-9_-])BENCH`?[ \t]*:[ \t]*((?:(?!(?<=[ \t])(?!BENCH)[A-Z][A-Z-]{2,}:)[^\n])*)/gu;
const DIAGNOSIS = /^[ \t]*(?:[\p{L}\p{N}_./#-]+:[ \t]*)?(?:d[iI\u0130\u0131]agnos(?:e|es|[iI\u0130\u0131]ng)|[iI\u0130\u0131]nvest[iI\u0130\u0131]gat(?:e|es|[iI\u0130\u0131]ng)|root[- ]caus(?:e|es|[iI\u0130\u0131]ng)|debug(?:s|g[iI\u0130\u0131]ng)?)(?![\p{L}\p{N}_])/iu;
const OPS_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?OPS`?[ \t]*:[ \t]*([^\n]*)/giu;
const OPS_INLINE = /(?<![A-Za-z0-9_-])OPS`?[ \t]*:[ \t]*((?:(?!(?<=[ \t])(?!OPS|ROLLBACK)[A-Z][A-Z-]{2,}:)[^\n])*)/gu;
const ROLLBACK = /(?<![\p{L}\p{N}_])rollback(?![\p{L}\p{N}_])[ \t:=,-]*([^|\n]*)/iu;
const COMMIT_ID = /(?<![A-Za-z0-9_./-])(?=[0-9a-f]*[a-f])(?=[0-9a-f]*[0-9])[0-9a-f]{7,40}(?![A-Za-z0-9_-])/u;
/** A commit id that stands by itself, not the head of a malformed `sha:path:line`. */
const COMMIT_ALONE = /(?<![A-Za-z0-9_./-])(?=[0-9a-f]*[a-f])(?=[0-9a-f]*[0-9])[0-9a-f]{7,40}(?![A-Za-z0-9_:-])/u;
const HISTORY_SEARCH = /(?<![\p{L}\p{N}_])g[iI\u0130\u0131]t(?![\p{L}\p{N}_])(?:[ \t]+-C[ \t]+[^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+)?[ \t]+(?:log|blame)(?![\p{L}\p{N}_])/iu;
const SWEEP_PLACEHOLDER = /^(?:TODO|TBD|N\/?A|searched|pend[iI\u0130\u0131]ng|not[- ](?:run|searched)|\.{2,}|\u2026)(?:(?<=[\p{L}\p{N}_])(?![\p{L}\p{N}_])|(?<![\p{L}\p{N}_])(?=[\p{L}\p{N}_])|(?=\n?$))/iu;
const RULES = ["second-bandaid-on-one-subsystem-means-the-design-failed", "a-diagnosis-of-one-instance-is-not-a-diagnosis-of-the-class"];
const ANGLES_MIN = 3;
const ANGLES_RULE = "heuristic:diagnosis-is-a-portfolio-of-angles-not-one-slow-instrument";

const CLASS_LINE: MissingLine = {
  check: "class-brief",
  paste: "CLASS: <name> | CURE: deletes <path or mechanism> | guard: <the test that covers it | new, danger: WORD | none, shown live by COMMAND>",
  why: "CLASS names the class before an instance patch (store " + RULES[0] + "); `INSTANCE-BRIDGE: <why> -> <the class row>` also answers.",
};
const PRIOR_ART_LINE: MissingLine = {
  check: "prior-art",
  paste: "PRIOR-ART: <path:line or sha:path:line>",
  why: "Nothing found: `PRIOR-ART: none-found <the sweep command run across the generations>`.",
};
const HISTORY_LINE: MissingLine = {
  check: "prior-art-history",
  paste: "PRIOR-ART: <path:line> | earlier attempts: <sha what-it-tried, ...>",
  why: "A path:line is today's code, not the attempts that failed before it. Name their commits " +
    "(`git log origin/main --since=14.days -i -E --grep='<symptom words>'`, `git log -S<name>`).",
};
const ANGLES_LINE: MissingLine = {
  check: "angles",
  paste: "ANGLES: <three or more of read, history, upstream, other-family, cheap-probe, each with its target>",
  why: "Run the cheap angles in parallel beside any slow probe, never one slow instrument in series (store " +
    ANGLES_RULE + "). The ANGLES: label may stand anywhere in the brief, as its own word.",
};
const TARGET_LINE: MissingLine = {
  check: "brief-TARGET",
  paste: "TARGET: <the exact artifact this build must make, and the check that reads it>",
  why: "A build or fix hand-off names what it makes and how that artifact is proven, so the door can note a brief " +
    "that only names an activity (fleet ambition line from the Theo harvest B, DECISIONS 12-05; classbrief.mode=target). " +
    "The TARGET: label may stand anywhere in the brief, as its own word.",
};
const BENCH_LINE: MissingLine = {
  check: "brief-BENCH",
  paste: "BENCH: <the command a later reader runs to measure the result, and where its output is kept>",
  why: "A build or fix hand-off names the command that measures its result, so a green claim has a run behind it " +
    "(fleet ambition line from the Theo harvest B, DECISIONS 12-05; classbrief.mode=target). " +
    "The BENCH: label may stand anywhere in the brief, as its own word.",
};
const OPS_ALSO = "No repository edit (box setup, a measurement): `OPS: <which box> | <what changes> | rollback: <how it is undone>` " +
  "replaces CLASS and PRIOR-ART; read, explore and review hand-offs owe neither.";
const GUARD = /(?<![A-Za-z0-9_-])guard:[ \t]*([^\n]*)/gu;
const GUARD_NONE = /^[`'"]*none(?![\p{L}\p{N}_-])/iu;
const SHOWN_LIVE = /(?<![\p{L}\p{N}_])shown live by(?![\p{L}\p{N}_])[ \t:]*([^|\n]*)/iu;
const GUARD_HINT = "[fleet class-brief] NOTE (guard): `guard: none` names no command; write: guard: none, shown live by COMMAND";
const SWITCHES: readonly string[] = ["classbrief.mode", "classbrief.prior_art_mode", "classbrief.prior_art_history"];

type Inputs = { readonly [key: string]: Json };

function strip(text: string): string {
  return text.replace(PY_STRIP, "");
}

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function pyFloat(n: number): string {
  if (Number.isNaN(n)) return "nan";
  if (!Number.isFinite(n)) return n > 0 ? "inf" : "-inf";
  const [mantissa, exp] = n.toExponential().split("e");
  const e = Number(exp);
  const digits = mantissa.replace("-", "").replace(".", "");
  const sign = n < 0 ? "-" : "";
  if (e < -4 || e >= 16) {
    const body = digits.length > 1 ? digits[0] + "." + digits.slice(1) : digits;
    return sign + body + "e" + (e < 0 ? "-" : "+") + String(Math.abs(e)).padStart(2, "0");
  }
  if (e < 0) return sign + "0." + "0".repeat(-e - 1) + digits;
  const whole = digits.length > e + 1 ? digits.slice(0, e + 1) + "." + digits.slice(e + 1) : digits + "0".repeat(e + 1 - digits.length) + ".0";
  return sign + whole;
}

function pyReprText(text: string): string {
  const quote = text.includes("'") && !text.includes('"') ? '"' : "'";
  let out = quote;
  for (const ch of text) {
    const cp = ch.codePointAt(0) as number;
    if (ch === "\\" || ch === quote) out += "\\" + ch;
    else if (ch === "\t") out += "\\t";
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (cp !== 0x20 && /[\p{Cc}\p{Cf}\p{Cs}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]/u.test(ch)) {
      out += cp <= 0xff ? "\\x" + cp.toString(16).padStart(2, "0") : cp <= 0xffff ? "\\u" + cp.toString(16).padStart(4, "0")
        : "\\U" + cp.toString(16).padStart(8, "0");
    } else out += ch;
  }
  return out + quote;
}

function pyRepr(value: Json): string {
  if (typeof value === "string") return pyReprText(value);
  if (Array.isArray(value)) return "[" + value.map(pyRepr).join(", ") + "]";
  if (value !== null && typeof value === "object") {
    return "{" + Object.keys(value).map((k) => pyReprText(k) + ": " + pyRepr((value as Inputs)[k])).join(", ") + "}";
  }
  return pyStr(value);
}

/** Python's str() of a JSON value. */
function pyStr(value: Json): string {
  if (typeof value === "string") return value;
  if (value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloat(value);
  return pyRepr(value);
}

/** `x or ""` then `%s`. */
function said(value: Json | undefined): string {
  return truthy(value) ? pyStr(value as Json) : "";
}

/** Python's `set(value or ())` membership of a str: a str's characters, a list's items, a dict's keys. */
function member(text: string, value: Json): boolean {
  if (!truthy(value)) return false;
  if (typeof value === "string") return Array.from(value).includes(text);
  if (Array.isArray(value)) {
    for (const item of value) {
      if (item !== null && typeof item === "object" && !Array.isArray(item)) throw new TypeError("unhashable type: 'dict'");
      if (Array.isArray(item)) throw new TypeError("unhashable type: 'list'");
    }
    return value.some((item) => item === text);
  }
  if (typeof value === "object" && value !== null) return Object.keys(value).includes(text);
  throw new TypeError("object is not iterable");
}

function field(value: Json | undefined): boolean {
  if (typeof value !== "string") return truthy(value);
  const text = strip(strip(value).replace(QUOTE_STRIP, ""));
  return text !== "" && !text.startsWith("<");
}

function all(pattern: RegExp, text: string): RegExpExecArray[] {
  pattern.lastIndex = 0;
  const out: RegExpExecArray[] = [];
  for (;;) {
    const m = pattern.exec(text);
    if (m === null) return out;
    out.push(m);
    if (m[0] === "") pattern.lastIndex = m.index + (text.codePointAt(m.index)! > 0xffff ? 2 : 1);
  }
}

function sticky(pattern: RegExp, text: string): RegExpExecArray | null {
  const at = new RegExp(pattern.source, pattern.flags.replace("g", "") + "y");
  return at.exec(text);
}

function namesItsClass(text: string): boolean {
  if (all(BRIDGE_LINE, text).some((m) => field(m[1]) && field(m[2]))) return true;
  for (const m of all(CLASS, text)) {
    if (!field(m[1])) continue;
    CURE.lastIndex = m.index + "CLASS".length;
    const cure = CURE.exec(text);
    if (cure && field(cure[1])) return true;
  }
  return false;
}

function namesOpsWork(text: string): boolean {
  for (const m of [...all(OPS_LINE, text), ...all(OPS_INLINE, text)]) {
    const answer = strip(m[1]);
    const head = answer.split("|")[0];
    const undo = ROLLBACK.exec(answer);
    if (field(head) && !sticky(ROLLBACK, strip(head)) && undo && field(undo[1])) return true;
  }
  return false;
}

function answersSource(answer: string): boolean {
  // `fullmatch`: the match is the whole answer.
  const found = EMPTY_SWEEP.exec(answer);
  const sweep = found !== null && found[0].length === answer.length ? found : null;
  if (sweep) {
    const command = strip(strip(sweep[1]).replace(QUOTE_STRIP, ""));
    return field(command) && !sticky(SWEEP_PLACEHOLDER, command);
  }
  if (COMMIT_ALONE.test(answer)) return true;
  return all(SOURCE_WORD, answer).some((w) => sticky(SOURCE_LINE, w[0].replace(/^\(+/, "")) !== null);
}

function namesHistory(answer: string): boolean {
  return COMMIT_ID.test(answer) || HISTORY_SEARCH.test(answer);
}

function priorAnswers(text: string): string[] {
  return [...all(PRIOR_ART, text), ...all(PRIOR_ART_INLINE, text)].map((m) => strip(m[1]));
}

function namesPriorArt(text: string): boolean {
  return priorAnswers(text).filter((a) => field(a)).some(answersSource);
}

function namesLine(start: RegExp, inline: RegExp, text: string): boolean {
  for (const m of [...all(start, text), ...all(inline, text)]) {
    if (field(strip(m[1]))) return true;
  }
  return false;
}

function namesTarget(text: string): boolean {
  return namesLine(TARGET, TARGET_INLINE, text);
}

function namesBench(text: string): boolean {
  return namesLine(BENCH, BENCH_INLINE, text);
}

/** The TARGET/BENCH lines a brief lacks, in the door's order (both are owed by the CLASS kinds). */
function targetBenchLines(text: string): MissingLine[] {
  const lines: MissingLine[] = [];
  if (!namesTarget(text)) lines.push(TARGET_LINE);
  if (!namesBench(text)) lines.push(BENCH_LINE);
  return lines;
}

function namesAngles(host: Host, text: string): number {
  const found: Set<string> = new Set();
  for (const m of [...all(ANGLES, text), ...all(ANGLES_INLINE, text)]) {
    for (const angle of host.fact("angles.named", m[1])) found.add(angle);
  }
  return found.size;
}

function owesAngles(host: Host, kind: string, inputs: Inputs): boolean {
  if (host.fact("setting", "classbrief.angles_mode") !== "on") return false;
  return member(kind, host.fact("setting", "classbrief.angles_agent_types")) || DIAGNOSIS.test(said(inputs["description"]));
}

/** The brief kinds that only read (Python `class_brief.READ_ONLY_TYPES`): a line such a brief lacks is a hint, never a refusal. */
const READ_ONLY_TYPES = ["explorer", "Explore", "research"];

/** True for a brief that only reads and is no diagnosis: a diagnosis owes its angles whatever its kind. */
function readOnly(kind: string, inputs: Inputs): boolean {
  if (!READ_ONLY_TYPES.includes(kind)) return false;
  return !DIAGNOSIS.test(said(inputs["description"]));
}

function priorLines(text: string, history: boolean): MissingLine[] {
  const answers = priorAnswers(text);
  const lines = namesPriorArt(text) ? [] : [PRIOR_ART_LINE];
  if (history && !answers.filter((a) => field(a)).some(namesHistory)) lines.push(HISTORY_LINE);
  return lines;
}

function classLines(host: Host, mode: string, inputs: Inputs, text: string): MissingLine[] {
  const prior = host.fact("setting", "classbrief.prior_art_mode") === "on";
  const history = prior && host.fact("setting", "classbrief.prior_art_history") === "on";
  if (mode === "fields") {
    const missing: MissingLine[] = [];
    for (const key of ["description", "prompt"]) {
      if (!field(inputs[key])) {
        missing.push({ check: "brief-" + key, paste: key + ": <task text>", why: "Delegation needs a concrete " + key + "." });
      }
    }
    if (prior && !namesOpsWork(text)) missing.push(...priorLines(text, history));
    return missing;
  }
  if (namesOpsWork(text)) return [];
  const lines = namesItsClass(text) ? [] : [CLASS_LINE];
  if (prior) lines.push(...priorLines(text, history));
  return lines;
}

function missingLines(host: Host, inputs: Inputs): Verdict | null {
  const mode = said(host.fact("setting", "classbrief.mode"));
  if (mode === "off") return null;
  const kind = said(inputs["subagent_type"]);
  const text = said(inputs["description"]) + "\n" + said(inputs["prompt"]);
  const change = member(kind, host.fact("setting", "classbrief.agent_types"));
  const lines = change ? classLines(host, mode, inputs, text) : [];
  const also = lines.length ? [OPS_ALSO] : [];
  const switches = lines.length ? [...SWITCHES] : [];
  // A read-only brief owes the ANGLES line as a hint (anglesNote), never as this refusal.
  if (owesAngles(host, kind, inputs) && !namesOpsWork(text) && namesAngles(host, text) < ANGLES_MIN && !(readOnly(kind, inputs) && !change)) {
    lines.push(ANGLES_LINE);
    switches.push("classbrief.angles_mode");
  }
  if (!lines.length) return null;
  return { kind: "missing", lines, also, switches, name: "class-brief" };
}

/** The one line a read-only brief gets for the ANGLES line it lacks (Python `class_brief.angles_note`); null when it owes none. */
function anglesNote(host: Host, inputs: Inputs): string | null {
  if (said(host.fact("setting", "classbrief.mode")) === "off") return null;
  const kind = said(inputs["subagent_type"]);
  if (member(kind, host.fact("setting", "classbrief.agent_types")) || !readOnly(kind, inputs)) return null;
  const text = said(inputs["description"]) + "\n" + said(inputs["prompt"]);
  if (!owesAngles(host, kind, inputs) || namesOpsWork(text) || namesAngles(host, text) >= ANGLES_MIN) return null;
  return "[fleet class-brief] NOTE (" + ANGLES_LINE.check + "): " + ANGLES_LINE.paste + " \u2014 " + ANGLES_LINE.why;
}

function targetBenchNote(host: Host, inputs: Inputs): string[] {
  if (said(host.fact("setting", "classbrief.mode")) !== "target") return [];
  const kind = said(inputs["subagent_type"]);
  if (!member(kind, host.fact("setting", "classbrief.agent_types"))) return [];
  const text = said(inputs["description"]) + "\n" + said(inputs["prompt"]);
  if (namesOpsWork(text)) return [];
  return targetBenchLines(text).map((line) => "[fleet class-brief] NOTE (" + line.check + "): " + line.paste + " \u2014 " + line.why);
}

/** The one line a build or fix brief gets for a `guard: none` with no command to show it by; never a refusal. */
function guardNote(host: Host, inputs: Inputs): string[] {
  const text = said(inputs["description"]) + "\n" + said(inputs["prompt"]);
  const bare = all(GUARD, text).some((m) => {
    const answer = strip(m[1]);
    const shown = SHOWN_LIVE.exec(answer);
    return GUARD_NONE.test(answer) && !(shown && field(shown[1]));
  });
  if (!bare || said(host.fact("setting", "classbrief.mode")) === "off") return [];
  return member(said(inputs["subagent_type"]), host.fact("setting", "classbrief.agent_types")) ? [GUARD_HINT] : [];
}

export function judge(_facts: Facts, host: Host): Verdict {
  const raw = host.fact("payload", "tool_input");
  const inputs: Inputs = raw !== null && typeof raw === "object" && !Array.isArray(raw) ? (raw as Inputs) : {};
  const missing = missingLines(host, inputs);
  if (missing !== null) return missing;
  const notes: string[] = [...targetBenchNote(host, inputs), ...guardNote(host, inputs)];
  const angles = anglesNote(host, inputs);
  if (angles) {
    // The friction row's own input (NOT EXPRESSED above): Python reads it as it records the note.
    host.fact("payload", "session_id");
    notes.push(angles);
  }
  if (notes.length) return { kind: "note", text: notes.join("\n") };
  return ABSTAIN;
}
