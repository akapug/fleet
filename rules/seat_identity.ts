// The rung's whole decision is here, in its order: a prompt that is text and not blank, the payload's machine stamps
// (`_machine_prompt`'s keys, asked until one is truthy), the machine frames (promptshape's opening envelope, the
// ghost-tip label, `drain._injected_prompt`), the seat, the word it names (`identity.addressed_elsewhere`) and the
// note's text (`identity.label`, with no home: the record's own family and provider). Its reads of the world are
// facts: `seat.of`, `seat.record` (`seatwho.seat_record`, the seat register's record), `spawn.roles` (the selected
// culture's role names, `spawn_budget.ROLES`, in the catalog's order) and the family words setting.
//
// Python's semantics travel with the rule: `\s` and `str.strip()` are Python's whitespace set (`PY_S`), `\w` and
// `\b` are Python's word characters (letters, numbers, underscore), and `$` also matches before a final newline.
// `str.casefold()` is `toLowerCase` wherever the two agree; a text holding a character they fold apart (CASEFOLD_APART:
// every character whose Python 3.14 `casefold()` is not its `lower()`, or whose JS `toLowerCase` is not Python's
// `lower()`) goes to Python whole, and so does a record field or a family word that is not text (`str()` of another
// value is Python's spelling) and a label word that is not ASCII (`str.upper()` tables drift).
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "seat-identity",
  events: ["UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:prompt", "payload:agent_id", "payload:agentId", "payload:agent_type", "payload:isSidechain", "payload:isMeta",
    "payload:isSynthetic", "payload:isCompactSummary", "payload:promptSource", "payload:origin", "payload:message",
    "payload:content", "seat.of", "seat.record", "setting:judge.attribution_models", "spawn.roles", "prompt.provenance",
    "seat.names",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const STAMPS: readonly string[] = ["agent_id", "agentId", "agent_type", "isSidechain", "isMeta", "isSynthetic", "isCompactSummary"];
/** Python's str.isspace() characters, as a character-class body. */
const PY_S = "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
/** Any character Python's str.isspace() is false for: a prompt with none is what str.strip() empties. */
const NOT_BLANK = new RegExp("[^" + PY_S + "]", "u");
const LSTRIP = new RegExp("^[" + PY_S + "]+", "u");
/** promptshape.MACHINE_OPENERS: the fixed frames a harness or another agent's turn opens with. */
const MACHINE_OPENERS: readonly string[] = [
  "<task-notification>", "<agent-message", "<cross-session-message", "<system-reminder>", "[fleet chat", // recorded-literal: promptshape.MACHINE_OPENERS, which the rung reads through opens_a_machine_envelope
  "[Monitor expired", "[from ", "This session is being continued", "<artifact-content-authored-by-others", // recorded-literal: promptshape.MACHINE_OPENERS, the rung's reader
];
/** promptshape.FLEET_NUDGE. */
const FLEET_NUDGE = new RegExp("^[" + PY_S + "]*Rows addressed to you from [^" + PY_S + "]+ are waiting: run fleet chat read, " +
  "then act on the newest ask\\.", "u");
/** harnesstext.GHOST_TIP_RE and FROM_LABEL_RE. */
const GHOST_TIP = new RegExp("^[" + PY_S + "]*\\[ghost tip\\]", "u"); // recorded-literal: harnesstext.GHOST_TIP_LABEL, the rung's reader
const FROM_LABEL = new RegExp("^[" + PY_S + "]*\\[from ", "u");
/** The characters Python's casefold() and this rule's toLowerCase fold apart. */
const CASEFOLD_APART = /[\u{b5}\u{df}\u{149}\u{17f}\u{1f0}\u{345}\u{390}\u{3b0}\u{3c2}\u{3d0}-\u{3d1}\u{3d5}-\u{3d6}\u{3f0}-\u{3f1}\u{3f5}\u{587}\u{13a0}-\u{13f5}\u{13f8}-\u{13fd}\u{1c80}-\u{1c88}\u{1e96}-\u{1e9b}\u{1e9e}\u{1f50}\u{1f52}\u{1f54}\u{1f56}\u{1f80}-\u{1faf}\u{1fb2}-\u{1fb4}\u{1fb6}-\u{1fb7}\u{1fbc}\u{1fbe}\u{1fc2}-\u{1fc4}\u{1fc6}-\u{1fc7}\u{1fcc}\u{1fd2}-\u{1fd3}\u{1fd6}-\u{1fd7}\u{1fe2}-\u{1fe4}\u{1fe6}-\u{1fe7}\u{1ff2}-\u{1ff4}\u{1ff6}-\u{1ff7}\u{1ffc}\u{a7ce}\u{a7d2}\u{a7d4}\u{ab70}-\u{abbf}\u{fb00}-\u{fb06}\u{fb13}-\u{fb17}\u{16ea0}-\u{16eb8}]/u;
/** Python's \w (str.isalnum() or "_"), and \b built on it. */
const W = "[\\p{L}\\p{N}_]";
const B = "(?:(?<=" + W + ")(?!" + W + ")|(?<!" + W + ")(?=" + W + "))";
/** tokensource._WORD: a family word a provider is named for. */
const TOKEN_WORD = /^[a-z][a-z0-9_-]{0,31}$/;

/** The name of the Error a deferral throws, to the one catch in `judge`. */
const DEFER = "Defer";

function defer(why: string): never {
  const err = new Error("not_moved:seat-identity." + why);
  err.name = DEFER;
  throw err;
}

/** Python's truth of a JSON value. */
function truthy(value: Json): boolean {
  if (value === null) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** `str.casefold()` of a text whose fold this rule can say. */
function casefold(text: string): string {
  if (CASEFOLD_APART.test(text)) defer("casefold");
  return text.toLowerCase();
}

/** `str(value)` of a record field or a word: text only. */
function text(value: Json): string {
  if (typeof value !== "string") defer("record");
  return value;
}

function escape(word: string): string {
  return word.replace(/[\\^$.*+?()[\]{}|/]/g, "\\$&");
}

/** promptshape.opens_a_machine_envelope, harnesstext.GHOST_TIP_RE, drain._injected_prompt: a machine frame. */
function machine(prompt: string, host: Host): boolean {
  const opened = prompt.replace(LSTRIP, "");
  if (MACHINE_OPENERS.some((opener) => opened.startsWith(opener)) || FLEET_NUDGE.test(prompt)) return true;
  if (GHOST_TIP.test(prompt)) return true;
  if (host.fact("payload", "isMeta") === true || host.fact("payload", "promptSource") === "system") return true;
  const origin = host.fact("payload", "origin");
  const kind = isObject(origin) ? (origin.kind ?? null) : null;
  if (truthy(kind) && kind !== "human") return true;
  const message = host.fact("payload", "message");
  let content: Json = isObject(message) ? (message.content ?? null) : host.fact("payload", "content");
  if (Array.isArray(content)) {
    content = content.filter((b) => isObject(b) && typeof b.text === "string").map((b) => (b as { text: string }).text).join("\n");
  }
  return typeof content === "string" && (FROM_LABEL.test(content) || GHOST_TIP.test(content));
}

/** The words of `families or ()`, each `str(w).casefold()`. */
function words(value: Json): string[] {
  if (!truthy(value)) return [];
  if (typeof value === "string") return Array.from(value, (point) => casefold(point));
  if (!Array.isArray(value)) defer("families");
  return value.map((word) => casefold(text(word)));
}

/** The canonical family word `seat.record` resolved for the seat, or null when none resolved. */
function familyWord(record: { readonly [key: string]: Json }): string | null {
  const word = record.family_word ?? null;
  return typeof word === "string" && word ? word : null;
}

/** `identity.addressed_elsewhere(text, record, families, roles)`: [word, kind], or null. A seat's own words are its
 * family, provider and role, and with a canonical family word that word and the words of its model's name. */
function addressed(prompt: string, record: { readonly [key: string]: Json }, families: Json, roles: readonly string[]):
    readonly [string, string] | null {
  const low = casefold(prompt);
  const ours: Set<string> = new Set();
  for (const key of ["family", "provider", "role"]) {
    const value = record[key] ?? null;
    if (truthy(value)) ours.add(casefold(text(value)));
  }
  const word = familyWord(record);
  if (word !== null) {
    ours.add(casefold(word));
    for (const key of ["model", "upstream_model"]) {
      const model = record[key] ?? null;
      if (typeof model === "string") for (const part of casefold(model).split(/[^\p{L}\p{N}]+/u)) if (part) ours.add(part);
    }
  }
  for (const word of words(families)) {
    if (!word || ours.has(word)) continue;
    const named = new RegExp("(?:^|[" + PY_S + "\\[(<'\"`])" + escape(word) + "(?:$|(?=\\n$)|[" + PY_S +
      "\\])>'\",.:;!?]|[0-9])", "u");
    if (named.test(low)) return [word, "model family"];
  }
  for (const word of roles.map((role) => casefold(role))) {
    if (!word || ours.has(word)) continue;
    const role = escape(word);
    const said = new RegExp("(?:you are|you're|" + B + "as)[" + PY_S + "]+(?:the[" + PY_S + "]+)?" + role + B + "|" + B + role +
      "[" + PY_S + "]+seat" + B, "u");
    if (said.test(low)) return [word, "role"];
  }
  return null;
}

/** An ASCII word for the label, whose upper() this rule can say. */
function ascii(word: string): string {
  if (/[^\x00-\x7f]/.test(word)) defer("label");
  return word;
}

/** `identity.label(record)`: `<seat> · <FAMILY> via <Provider>`, or `<seat> · model family UNKNOWN`. The family is the
 * canonical word when one resolved, and a provider that only spells that word (qwen4 for qwen) is no second name. */
function label(record: { readonly [key: string]: Json }): string {
  const named = record.seat ?? null;
  const seat = truthy(named) ? text(named) : "UNKNOWN";
  const word = familyWord(record);
  const family = word !== null ? ascii(word) : typeof record.family === "string" && record.family ? ascii(record.family) : null;
  if (!family) return seat + " · model family UNKNOWN";
  const own = typeof record.provider === "string" && record.provider ? ascii(record.provider) : null;
  const provider = own ?? (TOKEN_WORD.test(family) ? family : null);
  if (!provider || provider.toLowerCase() === family.toLowerCase() ||
      (word !== null && provider.toLowerCase().startsWith(family.toLowerCase()))) return seat + " · " + family.toUpperCase();
  return seat + " · " + family.toUpperCase() + " via " + provider.slice(0, 1).toUpperCase() + provider.slice(1);
}

/*
* The other seat a prompt typed at the owner's pane addresses by name: one it opens with (`@`, `hey` or `hi` before
 * it, `:` or `,` or the end after it) or one it tells this seat it is (`you are`, `you're`, `the` optional). A seat
 * merely named stays quiet: the owner names other seats all the time.
*/
function addressedSeat(prompt: string, mine: string, names: Json): readonly [string, string] | null {
  if (!Array.isArray(names)) return null;
  const low = casefold(prompt);
  const own = casefold(mine.endsWith(".keeper") ? mine.slice(0, -".keeper".length) : mine);
  const opening = openingStarts(low);
  const told = toldStarts(low);
  for (const name of names) {
    if (typeof name !== "string" || !name) continue;
    const word = casefold(name);
    if (word === own) continue;
    if (opening.some((at) => endsAWord(low, at, word) && readAt(OPENING_TAIL, low, at + word.length) >= 0) ||
        told.some((at) => endsAWord(low, at, word))) return [word, "seat"];
  }
  return null;
}

/** Spaces (Python's), one or more, read where `lastIndex` stands. */
const SPACES = new RegExp("[" + PY_S + "]+", "uy");
/** `the` and its spaces, read where `lastIndex` stands. */
const THE = new RegExp("the[" + PY_S + "]+", "uy");
/** `hey` or `hi` and its spaces, read where `lastIndex` stands. */
const GREETING = new RegExp("(?:hey|hi)[" + PY_S + "]+", "uy");
/** What may follow an opening seat name: spaces, then `:`, `,` or the end. */
const OPENING_TAIL = new RegExp("[" + PY_S + "]*(?:[:,]|$)", "uy");
/** A character that would carry a seat name on into a longer word. */
const NAME_GOES_ON = /^[\p{L}\p{N}_-]/u;

/** The end of a sticky pattern's match at `at`, or -1. */
function readAt(pattern: RegExp, text: string, at: number): number {
  pattern.lastIndex = at;
  return pattern.test(text) ? pattern.lastIndex : -1;
}

/** Where `^S*(?:(?:hey|hi)S+)?@?` can leave a seat name to start. */
function openingStarts(low: string): number[] {
  const first = Math.max(readAt(SPACES, low, 0), 0);
  const starts = [first];
  const greeted = readAt(GREETING, low, first);
  if (greeted >= 0) starts.push(greeted);
  for (const at of starts.slice()) if (low.startsWith("@", at)) starts.push(at + 1);
  return starts;
}

/** Where `(?:you are|you're)S+(?:theS+)?` can leave a seat name to start, anywhere in the prompt. */
function toldStarts(low: string): number[] {
  const starts: number[] = [];
  for (const said of ["you are", "you're"]) {
    for (let at = low.indexOf(said); at >= 0; at = low.indexOf(said, at + 1)) {
      const spaced = readAt(SPACES, low, at + said.length);
      if (spaced < 0) continue;
      starts.push(spaced);
      const the = readAt(THE, low, spaced);
      if (the >= 0) starts.push(the);
    }
  }
  return starts;
}

/** `word` stands at `at` and no letter, digit, `_` or `-` follows it. */
function endsAWord(low: string, at: number, word: string): boolean {
  return low.startsWith(word, at) && !NAME_GOES_ON.test(low.slice(at + word.length, at + word.length + 2));
}

function decide(host: Host): Verdict {
  const prompt = host.fact("payload", "prompt");
  if (typeof prompt !== "string" || !NOT_BLANK.test(prompt)) return ABSTAIN;
  for (const key of STAMPS) {
    if (truthy(host.fact("payload", key))) return ABSTAIN;
  }
  if (machine(prompt, host)) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  if (!of.seat) return ABSTAIN;
  const known = host.fact("seat.record", of.seat);
  if (isObject(known) && typeof known.not_moved === "string") return { kind: "cannot_decide", why: "not_moved:" + known.not_moved };
  const record = isObject(known) && truthy(known) ? known : { seat: of.seat };
  const families = host.fact("setting", "judge.attribution_models");
  const roles = host.fact("spawn.roles");
  if (!Array.isArray(roles)) {
    const moved = isObject(roles as Json) ? (roles as { readonly not_moved?: Json }).not_moved : null;
    return { kind: "cannot_decide", why: "not_moved:" + (typeof moved === "string" ? moved : "seat-identity.roles") };
  }
  const provenance = host.fact("prompt.provenance");
  const found = provenance === "owner" || provenance === "typed"
    ? addressedSeat(prompt, of.seat, host.fact("seat.names"))
    : addressed(prompt, record, families, roles);
  if (found === null) return ABSTAIN;
  const [word, kind] = found;
  return {
    kind: "note",
    text: "[fleet seat] this pane is " + label(record) + ", not the " + word + " " + kind +
      " you named: you may mean another seat. Say so if the brief is for this one and I will carry on.",
  };
}

export function judge(_facts: Facts, host: Host): Verdict {
  try {
    return decide(host);
  } catch (err) {
    if (err instanceof Error && err.name === DEFER) return { kind: "cannot_decide", why: err.message };
    throw err;
  }
}
