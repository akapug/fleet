// At a Stop that lets the turn end, the turn just ended is read from the transcript's tail (the host assembles it:
// saiddone.turn), every promise of its final reply is judged against the turn's own acts, and the seat's still-open
// promises against this turn's acts. The rule writes nothing: it returns ONE saiddone_record effect, the rows to append
// to <fleet global>/.state/said-done.jsonl (each already the line Python's ledgerfile writes) and the seat's new state,
// which the host writes inside the Stop's commit (rust/crates/fleetd-hooks/src/saiddone.rs).
//
// Ported by hand, function for function. The patterns are Python's: the setting patterns are read at call time and the
// module's own patterns are Python's source text, and both go through pyRe below, which rewrites the places Python's re
// and a JS RegExp part (the owner-door rule names them):
//   \b \B   lookarounds on [\p{L}\p{N}_], Python's Unicode \w   (JS \b and \w are ASCII-only, also under /u)
//   \w \W   [\p{L}\p{N}_] and its complement
//   \d \D   \p{Nd} and \P{Nd}                                   (JS \d is ASCII-only)
//   \s \S   PY_S, every str.isspace() character                  (JS \s lacks U+001C..U+001F and U+0085, adds U+FEFF)
//   .       [^\n]                                                (JS . also stops at \r, U+2028 and U+2029)
//   ^ $     start of text, and (?=\n?$)                          (Python's $ also matches before one final newline)
//   \A \Z   start and end of text
//   (?P<n>  (?<n>; (?i) leading global flag -> /iu
// A construct pyRe does not know throws, so the rule answers cannot_decide rather than a different match.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

const K_ENABLED = "saiddone.enabled";
const K_SCAN = "saiddone.scan_bytes";
const K_PATTERN = "carry.commit_pattern";
const K_NEGATION = "carry.commit_negation";
const K_WAIT = "saiddone.wait_pattern";
const K_TIME = "saiddone.time_pattern";
const K_OTHER = "saiddone.other_pattern";
const K_PLAN = "saiddone.plan_pattern";
const K_WAIT_ONLY = "saiddone.wait_only_pattern";
const K_ACTORS = "saiddone.other_actors";
const K_DELEGATE_TOOLS = "saiddone.delegate_tools";
const K_DELEGATE_COMMANDS = "saiddone.delegate_commands";
const K_DO_TOOLS = "saiddone.do_tools";
const K_DO_COMMANDS = "saiddone.do_commands";
const K_MATCH = "saiddone.match_words";
const K_IGNORE = "saiddone.ignore_words";
const K_SHARE = "saiddone.match_share";
const K_ACT_CHARS = "saiddone.act_chars";
const K_WINDOW = "saiddone.window_days";
const K_WIDTH = "saiddone.sentence_chars";
const K_TRACK = "saiddone.track_turns";
const K_REMIND = "saiddone.remind_after_turns";

export const descriptor: RungDescriptor = {
  id: "said-done",
  events: ["Stop"],
  phase: "settle",
  cost: "cheap",
  facts: [
    "payload:agent_id",
    "payload:transcript_path",
    "payload:session_id",
    "payload:last_assistant_message",
    "setting:" + K_ENABLED,
    "setting:" + K_NEGATION,
    "env:HOME",
    "seat.chat_name",
    "seat.record",
    "clock.time",
    "saiddone.turn",
    "saiddone.state",
    "saiddone.clock_due_at",
    "path.read",
  ],
  effects: ["saiddone_record"],
};

const SAIDDONE_CONSTS: { readonly [key: string]: Json } = {
  [K_SCAN]: 4194304,
  [K_PATTERN]: "(?i)\\b(?:I(?:'ll|\u2019ll| will| shall| am going to| owe| route| land| review| chase| dispatch| take| handle| follow up| check back| ping)\\b|I am \\w+ing\\b.{0,80}\\bthen\\b|within the (?:hour|day|next \\w+)|by (?:tonight|tomorrow|end of day)|\\bnext I(?:'d|\u2019d| would)\\b|\\bnot done yet\\b|(?:\\bis|'s|\u2019s) (?:the )?(?:piece|step|thing|part) to (?:build|do|fix|add|write|land) next\\b|(?:\\bis|'s|\u2019s) the next (?:piece|step|thing|part)\\b|\\b(?:it|this|that) still needs to\\b)",
  [K_WAIT]: "(?i)\\b(?:once|when|after|as soon as|the moment|until)\\s+(?!I\\b)(?P<event>[^,.;:!?]{3,100})",
  [K_TIME]: "(?i)\\b(?:in|within|for|at|by|before|until|till|after|around|about)\\s+(?:the\\s+)?(?=\\d|noon\\b|midnight\\b|tomorrow\\b|tonight\\b|today\\b|next\\s|this\\s+(?:morning|afternoon|evening)|morning\\b|afternoon\\b|evening\\b|[ap]\\.?m\\b)|\\b\\d{1,2}:\\d{2}\\b|\\b\\d{1,2}\\s*(?:[ap]\\.?m\\.?|o'clock)\\b|\\b\\d{1,2}\\s*(?:Z|UTC)\\b|\\b(?:noon|midnight|today|tonight|tomorrow)\\b|\\b(?:this|next)\\s+(?:morning|afternoon|evening|week|month|year|quarter|weekend|monday|tuesday|wednesday|thursday|friday|saturday|sunday)\\b|\\b(?:mon|tues|wednes|thurs|fri|satur|sun)day\\b|\\bend of (?:the )?(?:day|week|month|year|quarter)\\b",
  [K_OTHER]: "(?i)\\A\\W*(?:@?[a-z0-9]+(?:-[a-z0-9]+){1,}|the (?:builder|helper|reader|keeper|agent|lead|owner))\\b(?:(?!\\bI\\b)[^.;])*?\\b(?:will|'ll|\u2019ll|is going to)\\b|\\b(?:you|he|she|they)\\s*:",
  [K_PLAN]: "(?i)\\b(?:(?:give|show|write|draft|make) (?:me )?(?:a|the|your) plan|what would you do|how would you (?:do|build|approach)|propose (?:a|the|how))\\b",
  [K_WAIT_ONLY]: "(?i)\\bI(?:'ll|\u2019ll|'d|\u2019d| will| shall| would| can| am going to| am about to)?(?:\\s+(?:then|also|just|only|now|first|still))*\\s+(?:review|re-?read|read|wait|await|watch|take\\b[^,.;:!?]{0,80}?\\b(?:when|once|after|as soon as))\\b",
  [K_ACTORS]: ["codex", "claude", "gemini", "kimi", "neon", "flash", "morph", "grok", "glm", "qwen", "deepseek", "opus", "sonnet", "haiku", "meta", "agy", "he", "she", "they"],
  [K_DELEGATE_TOOLS]: ["Agent", "Task", "SendMessage"],
  [K_DELEGATE_COMMANDS]: "\\bfab task (?:add|handoff|comment|claim)\\b|\\bfab dispatch send\\b|\\bfleet chat (?:post|reply|dm)\\b[\\s\\S]*@[A-Za-z0-9][\\w.-]*|\\bfab work claim\\b|\\btools/lane (?:take|wave-start)\\b|\\bgit worktree add\\b|\\bfleet seat spawn\\b",
  [K_DO_TOOLS]: ["Edit", "Write", "MultiEdit", "NotebookEdit"],
  [K_DO_COMMANDS]: "\\bgit (?:-c \\S+ )*(?:commit|push|merge)\\b|\\bfleet store (?:add|revise|confirm|demote|gloss)\\b|\\bfleet (?:settings|capacity) set\\b|\\bfleet land\\b|\\bfleet notify\\b",
  [K_MATCH]: 3,
  [K_IGNORE]: ["that", "this", "with", "from", "have", "will", "into", "what", "when", "then", "them", "they", "their", "there", "here", "just", "also", "only", "about", "after", "before", "still", "next", "done", "work", "thing", "piece", "part", "step", "need", "needs", "make", "sure", "going", "now", "today", "tonight", "fleet", "seat", "seats", "chat", "post", "room", "task", "stdin", "tail", "head", "echo", "grep", "true", "false", "none", "your", "you're", "it's", "that's", "isn't", "don't", "i'll", "i'd", "would", "could", "should", "than", "each", "every", "some", "more", "most", "other", "which", "where", "while", "because", "does", "doing", "being", "been", "were", "said", "says", "fab", "eof", "cut", "null", "python3", "print", "json", "sys", "import"],
  [K_SHARE]: 50,
  [K_ACT_CHARS]: 1200,
  [K_WINDOW]: 7,
  [K_WIDTH]: 220,
  [K_TRACK]: 60,
  [K_REMIND]: 3,
};

const ABSTAIN: Verdict = { kind: "abstain" };
const STARTED = "started";
const WAITING = "waiting";
const UNSTARTED = "unstarted";
const PLAN = "plan";
const DELEGATE = "delegate";
const DO = "do";
const HOUR = 3600.0;
const OWNER_WINDOW_S = 3 * 24 * HOUR;
const REMINDED_MAX = 500;
const RESULT_CHARS = 4000;

// -- Python's str, as the reader needs it ------------------------------------------------------------------------------

/** Every character str.isspace() holds, as the inside of a character class. */
const PY_S = "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
const PY_W = "\\p{L}\\p{N}_";
const SPACE = new RegExp("[" + PY_S + "]", "u");
const SPACES = new RegExp("[" + PY_S + "]+", "gu");

function isSpace(ch: string): boolean {
  return SPACE.test(ch);
}

/** str.strip() (chars omitted) or str.strip(chars). */
function strip(text: string, chars?: string): string {
  const units = Array.from(text);
  const gone = (ch: string): boolean => (chars === undefined ? isSpace(ch) : chars.includes(ch));
  let a = 0;
  let b = units.length;
  while (a < b && gone(units[a])) a++;
  while (b > a && gone(units[b - 1])) b--;
  return units.slice(a, b).join("");
}

/** str.split() with no separator: the runs of non-space, no empties. */
function splitSpace(text: string): string[] {
  return text.split(SPACES).filter((w) => w !== "");
}

/** text[:n] over code points. */
function head(text: string, n: number): string {
  if (n <= 0) return "";
  if (text.length <= n) return text;
  // Even an unbroken word can be the entire edit. The first n code points use at most 2n UTF-16 units.
  return Array.from(text.slice(0, 2 * n)).slice(0, n).join("");
}

function length(text: string): number {
  return Array.from(text).length;
}

/** Python's sorted() of strings: code point order (a JS sort is UTF-16 order, which parts above U+FFFF). */
function sorted(items: Iterable<string>): string[] {
  return Array.from(items).sort((x, y) => {
    const a = Array.from(x);
    const b = Array.from(y);
    for (let i = 0; i < Math.min(a.length, b.length); i++) {
      const d = (a[i].codePointAt(0) as number) - (b[i].codePointAt(0) as number);
      if (d !== 0) return d;
    }
    return a.length - b.length;
  });
}

/** repr of a float as json.dumps spells it. */
function floatText(v: number): string {
  if (!Number.isFinite(v)) throw new TypeError("a float json cannot spell: " + v);
  if (Number.isInteger(v) && Math.abs(v) < 1e16) return v.toFixed(0) + ".0";
  return String(v);
}

/** str(value) of a JSON value, as Python spells the few kinds a transcript field holds. */
function pyStr(value: Json | undefined): string {
  if (value === null || value === undefined) return "None";
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? "True" : "False";
  if (typeof value === "number") return Number.isInteger(value) ? value.toFixed(0) : String(value);
  return JSON.stringify(value);
}

function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined || value === false || value === 0 || value === "") return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return true;
}

/** str(value or ""). */
function text(value: Json | undefined): string {
  return truthy(value) ? pyStr(value) : "";
}

/** int(value) of a setting or a state field. */
function int(value: Json | undefined, what: string): number {
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "string" && /^[\t-\r\x1c-\x20]*[-+]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20]*$/.test(value)) {
    return parseInt(value.replace(/_/g, ""), 10);
  }
  throw new TypeError(what + " is not an int: " + JSON.stringify(value));
}

function isDict(value: Json | undefined): value is { readonly [key: string]: Json } {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value);
}

/** The JSON of a row as ledgerfile writes it: json.dumps(row, ensure_ascii=False, separators=(",", ":")), with the
 *  fields Python holds as floats (FLOATS) spelled as floats. */
const FLOATS = new Set(["at", "due_at"]);
function dumps(value: unknown, key?: string): string {
  if (value === null || value === undefined) return "null";
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") return key !== undefined && FLOATS.has(key) ? floatText(value) : pyStr(value);
  if (typeof value === "string") return JSON.stringify(value);
  if (Array.isArray(value)) return "[" + value.map((v) => dumps(v)).join(",") + "]";
  const obj = value as { [k: string]: unknown };
  return "{" + Object.keys(obj).map((k) => JSON.stringify(k) + ":" + dumps(obj[k], k)).join(",") + "}";
}

// -- sha1, over str.encode("utf-8", "replace") -------------------------------------------------------------------------

function utf8(s: string): number[] {
  const out: number[] = [];
  for (const ch of s) {
    let c = ch.codePointAt(0) as number;
    if (c >= 0xd800 && c <= 0xdfff) c = 0x3f; // a lone surrogate: "replace" writes "?"
    if (c < 0x80) out.push(c);
    else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
    else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
  }
  return out;
}

function sha1(s: string): string {
  const bytes = utf8(s);
  const bits = bytes.length * 8;
  bytes.push(0x80);
  while (bytes.length % 64 !== 56) bytes.push(0);
  const hi = Math.floor(bits / 0x100000000);
  const lo = bits >>> 0;
  bytes.push((hi >>> 24) & 255, (hi >>> 16) & 255, (hi >>> 8) & 255, hi & 255);
  bytes.push((lo >>> 24) & 255, (lo >>> 16) & 255, (lo >>> 8) & 255, lo & 255);
  let h0 = 0x67452301;
  let h1 = 0xefcdab89;
  let h2 = 0x98badcfe;
  let h3 = 0x10325476;
  let h4 = 0xc3d2e1f0;
  const w: number[] = new Array(80);
  for (let i = 0; i < bytes.length; i += 64) {
    for (let t = 0; t < 16; t++) {
      w[t] = ((bytes[i + 4 * t] << 24) | (bytes[i + 4 * t + 1] << 16) | (bytes[i + 4 * t + 2] << 8) | bytes[i + 4 * t + 3]) | 0;
    }
    for (let t = 16; t < 80; t++) {
      const x = w[t - 3] ^ w[t - 8] ^ w[t - 14] ^ w[t - 16];
      w[t] = (x << 1) | (x >>> 31);
    }
    let a = h0;
    let b = h1;
    let c = h2;
    let d = h3;
    let e = h4;
    for (let t = 0; t < 80; t++) {
      let f: number;
      let k: number;
      if (t < 20) {
        f = (b & c) | (~b & d);
        k = 0x5a827999;
      } else if (t < 40) {
        f = b ^ c ^ d;
        k = 0x6ed9eba1;
      } else if (t < 60) {
        f = (b & c) | (b & d) | (c & d);
        k = 0x8f1bbcdc;
      } else {
        f = b ^ c ^ d;
        k = 0xca62c1d6;
      }
      const temp = (((a << 5) | (a >>> 27)) + f + e + k + w[t]) | 0;
      e = d;
      d = c;
      c = (b << 30) | (b >>> 2);
      b = a;
      a = temp;
    }
    h0 = (h0 + a) | 0;
    h1 = (h1 + b) | 0;
    h2 = (h2 + c) | 0;
    h3 = (h3 + d) | 0;
    h4 = (h4 + e) | 0;
  }
  return [h0, h1, h2, h3, h4].map((v) => (v >>> 0).toString(16).padStart(8, "0")).join("");
}

// -- Python's re, rewritten for a JS RegExp ----------------------------------------------------------------------------

const BOUND = "(?:(?<=[" + PY_W + "])(?![" + PY_W + "])|(?<![" + PY_W + "])(?=[" + PY_W + "]))";
const NOT_BOUND = "(?:(?<=[" + PY_W + "])(?=[" + PY_W + "])|(?<![" + PY_W + "])(?![" + PY_W + "]))";
const SYNTAX = "^$\\.*+?()[]{}|/";

function hexAt(src: string, i: number, n: number): string {
  const h = src.slice(i, i + n);
  if (h.length !== n || !/^[0-9A-Fa-f]+$/.test(h)) throw new SyntaxError("a short hex escape at " + i);
  return h;
}

/** One escape after a backslash at src[i] (i is the escaped character): [its JS text, the next index]. */
function escape(src: string, i: number, inClass: boolean): [string, number] {
  const c = src[i];
  if (c === undefined) throw new SyntaxError("a pattern ends in a backslash");
  switch (c) {
    case "n":
    case "t":
    case "r":
    case "f":
    case "v":
      return ["\\" + c, i + 1];
    case "a":
      return ["\\x07", i + 1];
    case "x":
      return ["\\x" + hexAt(src, i + 1, 2), i + 3];
    case "u":
      return ["\\u" + hexAt(src, i + 1, 4), i + 5];
    case "U":
      return ["\\u{" + hexAt(src, i + 1, 8) + "}", i + 9];
  }
  if (inClass) {
    if (c === "w") return [PY_W, i + 1];
    if (c === "s") return [PY_S, i + 1];
    if (c === "d") return ["\\p{Nd}", i + 1];
    if (c === "b") return ["\\x08", i + 1];
  } else {
    // Try the first literal before the Unicode lookbehind. Otherwise each command alternative
    // checks both sides of a boundary at every position in a long Bash input. Two letters
    // guarantee the first is a mandatory word character, not the target of a quantifier.
    if (c === "b" && /^[A-Za-z]{2}/.test(src.slice(i + 1, i + 3))) {
      return [src[i + 1] + "(?<![" + PY_W + "][^])", i + 2];
    }
    if (c === "b") return [BOUND, i + 1];
    if (c === "B") return [NOT_BOUND, i + 1];
    if (c === "w") return ["[" + PY_W + "]", i + 1];
    if (c === "W") return ["[^" + PY_W + "]", i + 1];
    if (c === "s") return ["[" + PY_S + "]", i + 1];
    if (c === "S") return ["[^" + PY_S + "]", i + 1];
    if (c === "d") return ["\\p{Nd}", i + 1];
    if (c === "D") return ["\\P{Nd}", i + 1];
    if (c === "A") return ["(?<![\\s\\S])", i + 1];
    if (c === "Z") return ["(?![\\s\\S])", i + 1];
    if (c >= "1" && c <= "9" && !/[0-9]/.test(src[i + 1] ?? "")) return ["\\" + c, i + 1];
  }
  if (/[A-Za-z0-9]/.test(c)) throw new SyntaxError("an escape this reader does not translate: \\" + c);
  if (SYNTAX.includes(c) || (inClass && c === "-")) return ["\\" + c, i + 1];
  return [c, i + 1];
}

/** A character class starting at src[i] (just past "["): [its JS text, the next index]. */
function charClass(src: string, i: number): [string, number] {
  let negated = false;
  if (src[i] === "^") {
    negated = true;
    i++;
  }
  const items: string[] = [];
  const neg: Set<string> = new Set();
  let first = true;
  for (;;) {
    const c = src[i];
    if (c === undefined) throw new SyntaxError("an unterminated character class");
    if (c === "]" && !first) {
      i++;
      break;
    }
    first = false;
    if (c === "\\") {
      const e = src[i + 1];
      if (e === "W" || e === "S" || e === "D") {
        neg.add(e.toLowerCase());
        i += 2;
        continue;
      }
      if (e === "w" || e === "s" || e === "d") neg.add("+" + e);
      const [t, j] = escape(src, i + 1, true);
      items.push(t);
      i = j;
      continue;
    }
    items.push(c === "[" || c === "]" ? "\\" + c : c);
    i++;
  }
  if (["s", "w", "d"].some((k) => neg.has(k))) {
    // [\s\S]-shaped: a shorthand beside its complement holds every character.
    const whole = ["s", "w", "d"].some((k) => neg.has(k) && neg.has("+" + k));
    if (!whole) throw new SyntaxError("a negated shorthand inside a class");
    return [negated ? "(?!)" : "[^]", i];
  }
  return ["[" + (negated ? "^" : "") + items.join("") + "]", i];
}

/** Python's re.compile(src) as a JS RegExp ("g" in extra for the finders). */
function pyRe(src: string, extra = ""): RegExp {
  let i = 0;
  let ignore = false;
  let dotall = false;
  let multi = false;
  for (;;) {
    const m = /^\(\?([aiLmsux]+)\)/.exec(src.slice(i));
    if (!m) break;
    for (const f of m[1]) {
      if (f === "i") ignore = true;
      else if (f === "s") dotall = true;
      else if (f === "m") multi = true;
      else if (f !== "u") throw new SyntaxError("a flag this reader does not translate: " + f);
    }
    i += m[0].length;
  }
  let out = "";
  while (i < src.length) {
    const c = src[i];
    if (c === "\\") {
      const [t, j] = escape(src, i + 1, false);
      out += t;
      i = j;
    } else if (c === "[") {
      const [t, j] = charClass(src, i + 1);
      out += t;
      i = j;
    } else if (c === ".") {
      out += dotall ? "[^]" : "[^\\n]";
      i++;
    } else if (c === "^") {
      out += multi ? "(?<![^\\n])" : "(?<![\\s\\S])";
      i++;
    } else if (c === "$") {
      out += multi ? "(?=\\n|(?![\\s\\S]))" : "(?=\\n?(?![\\s\\S]))";
      i++;
    } else if (c === "(" && src[i + 1] === "?") {
      const rest = src.slice(i);
      const named = /^\(\?P<([A-Za-z_][A-Za-z0-9_]*)>/.exec(rest);
      const back = /^\(\?P=([A-Za-z_][A-Za-z0-9_]*)\)/.exec(rest);
      if (named) {
        out += "(?<" + named[1] + ">";
        i += named[0].length;
      } else if (back) {
        out += "\\k<" + back[1] + ">";
        i += back[0].length;
      } else if (/^\(\?(?::|=|!|<=|<!)/.test(rest)) {
        const m = /^\(\?(?::|=|!|<=|<!)/.exec(rest) as RegExpExecArray;
        out += m[0];
        i += m[0].length;
      } else {
        throw new SyntaxError("a group this reader does not translate at " + i);
      }
    } else if (c === "{") {
      const q = /^\{([0-9]*)(,([0-9]*))?\}/.exec(src.slice(i));
      if (q && (q[1] !== "" || (q[2] !== undefined && q[3] !== ""))) {
        out += "{" + (q[1] === "" ? "0" : q[1]) + (q[2] !== undefined ? "," + q[3] : "") + "}";
        i += q[0].length;
      } else {
        out += "\\{";
        i++;
      }
    } else if (c === "}" || c === "]") {
      out += "\\" + c;
      i++;
    } else {
      out += c;
      i++;
    }
  }
  return new RegExp(out, "u" + (ignore ? "i" : "") + extra);
}

/** re.compile(get(key)), or the PatternFault Python raises past the reader. */
function compiled(get: Getter, key: string, extra = ""): RegExp {
  const src = get(key);
  if (typeof src !== "string") throw new TypeError("PatternFault: " + key + " does not compile (not a str)");
  try {
    return pyRe(src, extra);
  } catch (err) {
    throw new TypeError("PatternFault: " + key + " does not compile (" + String(err) + ")");
  }
}

function search(re: RegExp, s: string): RegExpExecArray | null {
  re.lastIndex = 0;
  return re.exec(s);
}

function findall(re: RegExp, s: string): RegExpExecArray[] {
  re.lastIndex = 0;
  return Array.from(s.matchAll(re));
}


const SPLIT = pyRe(String.raw`(?<=[.!?])\s+|\n`);
const HEADLINE = /^\s*(?:[*_`>#-]\s*)*ACL[^\n/]{0,32}\/\//i;
const WORD = pyRe(String.raw`[a-z0-9][a-z0-9'-]*[a-z0-9]|[a-z0-9]`, "g");
const QUOTED = pyRe('"[^"]*"|“[^”]*”|`[^`]*`', "g");
const TASK = pyRe(String.raw`\btask/\d+\b`, "g");
const ADDRESSED = pyRe(String.raw`(?<![\w.])@([A-Za-z0-9][\w.-]*[A-Za-z0-9])|\bfab task handoff\s+\S+\s+([A-Za-z0-9][\w.-]*)`, "g");
const NAME = pyRe(String.raw`[A-Za-z0-9][\w.-]*[A-Za-z0-9]`, "g");
const SEGMENT = pyRe(String.raw`[^a-z0-9]+`);
const BODY_FILE = pyRe(String.raw`--body-file\s+(\S+)`);
const BODY_SUBST = pyRe(String.raw`"\$\(\s*cat\s+([^)\s]+)\s*\)"|\`cat\s+([^\`\s]+)\``);
const CHAT_BODY = pyRe(String.raw`\bfleet chat (?:post|reply|dm)\b`);
const REPL_TOOLS = new Set(["REPL", "Eval"]);
const REPL_ACT = pyRe(String.raw`\btools\.(?:Monitor|CronCreate|Agent|ScheduleWakeup)\(`);
/** The seat's own pronoun: a clause holding it is the seat's, whoever else it names. */
const FIRST = pyRe(String.raw`\bI\b`);
/** A clause's subject word: its first word, an @ and a possessive dropped (a seat name whole, hyphens and all). */
const SUBJECT = pyRe(String.raw`\A[^\w@]*@?(\w(?:[\w.-]*\w)?)`);
const CLAUSE = pyRe(String.raw`[;:]|,\s*(?=(?:(?:but|and|so|then|yet)\s+)?I\b)|\s+(?:but|and|so|then|yet)\s+(?=I\b)`);
const AGY_DELIVERED = pyRe(String.raw`\[Message\]\s+timestamp=`);
const AGY_TYPES = new Set(["USER_INPUT", "SYSTEM_MESSAGE", "PLANNER_RESPONSE", "GENERIC"]);
const AGY_TOOLS: { readonly [name: string]: string } = {
  run_command: "Bash",
  edit_file: "Edit",
  write_file: "Write",
  send_message: "SendMessage",
  invoke_subagent: "Agent",
  post_message: "SendMessage",
};
const REQUEST_OPEN = "<USER_REQUEST>";
const REQUEST_CLOSE = "</USER_REQUEST>";

type Getter = (key: string) => Json;
type Pairs = readonly (readonly [string, Json])[];
interface Part {
  readonly type: string;
  readonly text?: Json;
  readonly id?: Json;
  readonly name?: Json;
  readonly input?: Pairs | null;
}
interface Turn {
  readonly prompt_id: Json;
  readonly prompt: string;
  readonly parts: readonly Part[];
  readonly results: { readonly [id: string]: string };
  readonly final: string;
  readonly to_owner?: boolean;
}
interface Act {
  readonly kind: string;
  readonly tool: string;
  readonly text: string;
  readonly to: Set<string>;
  readonly unread: string | null;
  readonly tasks: Set<string>;
  readonly whole?: boolean;
}
interface Said {
  readonly sentence: string;
  readonly context: string;
  state: string;
  event: string | null;
  act: string | null;
  readonly words: string[];
  readonly unread: string[];
  readonly timed: boolean;
}

/** The call's world, read once each. */
interface World {
  readonly host: Host;
  readonly get: Getter;
  readonly names: Map<string, Set<string>>;
}

function world(host: Host): World {
  const settings: Map<string, Json> = new Map();
  const get: Getter = (key: string): Json => {
    if (Object.prototype.hasOwnProperty.call(SAIDDONE_CONSTS, key)) return SAIDDONE_CONSTS[key];
    if (!settings.has(key)) settings.set(key, host.fact("setting", key));
    return settings.get(key) as Json;
  };
  const names: Map<string, Set<string>> = new Map();
  return { host, get, names };
}

function sentences(t: string): string[] {
  const kept = t.split("\n").filter((line) => !HEADLINE.test(line)).join("\n");
  return kept.split(SPLIT).filter((s) => s !== undefined && s !== "" && strip(s) !== "").map((s) => strip(s));
}

/** The sentence's clauses with quotes blanked and, in each, nothing from a negated future on. */
function clauses(sentence: string, negation: RegExp | null): string[] {
  const bare = sentence.replace(QUOTED, " ");
  if (negation === null) return [bare];
  const kept: string[] = [];
  for (const clause of bare.split(CLAUSE)) {
    const cut = search(negation, clause);
    kept.push(cut ? clause.slice(0, cut.index) : clause);
  }
  return kept;
}

/** The patterns that read a sentence's commitments, compiled once a call. */
interface Reader {
  readonly pattern: RegExp;
  readonly negation: RegExp | null;
  readonly waitOnly: RegExp;
  readonly actors: Set<string>;
}

function reader(w: World): Reader {
  const listed = w.get(K_ACTORS);
  return {
    pattern: compiled(w.get, K_PATTERN),
    negation: compiled(w.get, K_NEGATION),
    waitOnly: compiled(w.get, K_WAIT_ONLY, "g"),
    actors: new Set(truthy(listed) ? (listed as readonly Json[]).map((x) => pyStr(x).toLowerCase()) : []),
  };
}

/** What a sentence commits this seat to, clause by clause. A promise is a first-person commitment to start work this
 *  seat owns: a clause with no "I" whose subject is another actor (saiddone.other_actors) reports their work and is no
 *  commitment of the seat's; a clause whose every promise phrase is a first-person verb that only waits on another seat's
 *  event (saiddone.wait_only_pattern: review, read, wait for, take when) is a wait, never a start. `own` holds the
 *  clauses that commit the seat to start work, `waits` the waiting verbs, `kept` every clause not another actor's. */
interface Commitments {
  readonly own: string[];
  readonly waits: string[];
  readonly waiting: string[];
  readonly kept: string[];
}

function commitments(sentence: string, r: Reader): Commitments {
  const own: string[] = [];
  const waits: string[] = [];
  const kept: string[] = [];
  const waiting: string[] = [];
  for (const clause of clauses(sentence, r.negation)) {
    if (search(FIRST, clause) === null) {
      const subject = search(SUBJECT, clause);
      const name = subject ? subject[1].toLowerCase() : "";
      if (name && [name].concat(name.split(SEGMENT)).some((x) => r.actors.has(x))) continue;
    }
    kept.push(clause);
    if (search(r.pattern, clause) === null) continue;
    const found = findall(r.waitOnly, clause);
    if (found.length && search(r.pattern, clause.replace(r.waitOnly, " ")) === null) {
      for (const m of found) waits.push(strip(m[0]));
      waiting.push(clause);
    } else {
      own.push(clause);
    }
  }
  return { own, waits, waiting, kept };
}

function said(t: string, r: Reader): [string, string][] {
  const out: [string, string][] = [];
  const parts = sentences(t);
  const hit = (s: string): boolean => {
    const c = commitments(s, r);
    return c.own.length > 0 || c.waits.length > 0;
  };
  let i = 0;
  while (i < parts.length) {
    if (hit(parts[i])) {
      let j = i;
      while (j + 1 < parts.length && hit(parts[j + 1])) j++;
      out.push([parts.slice(i, j + 1).join(" "), i ? parts[i - 1] : ""]);
      i = j + 1;
    } else {
      i++;
    }
  }
  return out;
}

function fold(word: string): string {
  if (word.length > 5 && word.endsWith("ies")) return word.slice(0, -3) + "y";
  if (word.length > 6 && word.endsWith("sses")) return word.slice(0, -2);
  if (word.length > 4 && word.endsWith("s") && !word.endsWith("ss")) return word.slice(0, -1);
  if (word.length > 6 && word.endsWith("ing")) return word.slice(0, -3);
  if (word.length > 5 && word.endsWith("ed")) return word.slice(0, -2);
  return word;
}

function words(t: string, w: World): Set<string> {
  const listed = w.get(K_IGNORE);
  const ignore: Set<string> = new Set(truthy(listed) ? (listed as readonly Json[]).map((x) => pyStr(x).toLowerCase()) : []);
  const out: Set<string> = new Set();
  for (const m of findall(WORD, t.toLowerCase())) {
    const raw = m[0];
    for (let piece of [raw].concat(raw.split("-"))) {
      piece = strip(piece, "'");
      if (length(piece) >= 4 && !ignore.has(piece)) out.add(fold(piece.replace(/'/g, "")));
    }
  }
  for (const x of ignore) out.delete(fold(x));
  return out;
}

/** Python's errno -> exception class name, as open() raises it. */
function excName(errno: string): string {
  if (errno === "ENOENT") return "FileNotFoundError";
  if (errno === "EACCES" || errno === "EPERM") return "PermissionError";
  if (errno === "EISDIR") return "IsADirectoryError";
  if (errno === "ENOTDIR") return "NotADirectoryError";
  return "OSError";
}

function expanduser(path: string, w: World): string {
  if (path !== "~" && !path.startsWith("~/")) return path;
  const home = w.host.fact("env", "HOME");
  if (typeof home !== "string") return path;
  return home.replace(/\/+$/, "") + path.slice(1) || "/";
}

function bodyText(command: string, w: World): [string, string | null] {
  const found = search(BODY_FILE, command) || search(BODY_SUBST, command);
  if (!found) return ["", null];
  const path = (found[1] || found[2]) as string;
  const why = (name: string): [string, string] => ["", "body file " + path + " unread (" + name + ")"];
  const full = expanduser(path, w);
  if (full.includes("\0")) return why("ValueError");
  // A relative FILE is opened against the resident's own directory in Python; the host reads absolute paths only, and
  // what a seat names relative to ITS directory is not there.
  if (!full.startsWith("/")) return why("FileNotFoundError");
  const read = w.host.fact("path.read", full);
  if ("error" in read) {
    if (read.error === "decode") throw new TypeError("body file " + path + " is not UTF-8: errors=replace is Python's");
    return why(excName(read.error));
  }
  const body = read.text.replace(/\r\n?/g, "\n");
  return [head(body, int(w.get(K_ACT_CHARS), K_ACT_CHARS)), null];
}

function seatNames(seat: string, w: World): Set<string> {
  const held = w.names.get(seat);
  if (held) return held;
  const out = new Set(seat.toLowerCase().split(SEGMENT).filter((x) => x !== ""));
  // seatwho.seat_record: an unbound register, or one only Python can read, is the seat's own id (never a fault).
  const record = w.host.fact("seat.record", seat);
  if (isDict(record) && !("not_moved" in record)) {
    for (const field of ["family", "model", "upstream_model"]) {
      const value = record[field];
      if (typeof value === "string") {
        for (const x of value.toLowerCase().split(SEGMENT)) if (x !== "") out.add(x);
      }
    }
  }
  w.names.set(seat, out);
  return out;
}

function namesSeat(token: string, seat: string, w: World): boolean {
  token = token.toLowerCase();
  if (length(token) < 3) return false;
  for (const seg of seatNames(seat, w)) {
    if (token === seg) return true;
    if (seg.startsWith(token) && /[0-9]/.test(seg.slice(token.length))) return true;
    if (seg.endsWith(token) && /[0-9]/.test(seg.slice(0, seg.length - token.length))) return true;
  }
  return false;
}

function namedSeats(t: string, to: Set<string>, w: World): string[] {
  const tokens = new Set(t.toLowerCase().split(SEGMENT).filter((x) => x !== ""));
  if (tokens.size === 0) return [];
  return sorted(Array.from(to).filter((seat) => Array.from(tokens).some((tok) => namesSeat(tok, seat, w))));
}

function pairsGet(pairs: Pairs, key: string): Json | undefined {
  let found: Json | undefined = undefined;
  for (const [k, v] of pairs) if (k === key) found = v;
  return found;
}

function acts(parts: readonly Part[], results: { readonly [id: string]: string }, w: World): Act[] {
  const dl = w.get(K_DELEGATE_TOOLS);
  const dol = w.get(K_DO_TOOLS);
  const delegate: Set<string> = new Set(truthy(dl) ? (dl as readonly Json[]).map((x) => x as string) : []);
  const doTools: Set<string> = new Set(truthy(dol) ? (dol as readonly Json[]).map((x) => x as string) : []);
  const dcmd = compiled(w.get, K_DELEGATE_COMMANDS);
  const docmd = compiled(w.get, K_DO_COMMANDS);
  const out: Act[] = [];
  for (const part of parts) {
    if (part.type !== "tool_use") continue;
    const name = text(part.name);
    const args: Pairs = part.input ?? [];
    let t: string;
    let kind: string | null;
    let unread: string | null;
    let whole = false;
    if (name === "Bash") {
      t = text(pairsGet(args, "command"));
      const [body, why] = bodyText(t, w);
      unread = why;
      t = t + "\n" + body;
      kind = search(dcmd, t) ? DELEGATE : search(docmd, t) ? DO : null;
      if (!kind && unread && search(CHAT_BODY, t)) kind = DELEGATE;
    } else if (REPL_TOOLS.has(name)) {
      t = text(pairsGet(args, "code"));
      kind = search(REPL_ACT, t) !== null || search(CHAT_BODY, t) !== null ? DELEGATE : null;
      whole = true;
      unread = null;
    } else {
      t = args.filter(([, v]) => typeof v === "string").map(([, v]) => v as string).join(" ");
      kind = delegate.has(name) ? DELEGATE : doTools.has(name) ? DO : null;
      unread = null;
    }
    if (!kind) continue;
    const id = part.id;
    const saidBack = typeof id === "string" && Object.prototype.hasOwnProperty.call(results, id) ? results[id] : "";
    const to: Set<string> = new Set();
    for (const m of findall(ADDRESSED, t)) to.add((m[1] || m[2] || "").toLowerCase());
    const sendTo = pairsGet(args, "to");
    if (name === "SendMessage" && typeof sendTo === "string") to.add(sendTo.toLowerCase());
    const tasks: Set<string> = new Set(findall(TASK, t).map((m) => m[0]));
    for (const m of findall(TASK, saidBack)) tasks.add(m[0]);
    out.push({ kind, tool: name, text: t, to, unread, tasks, whole });
  }
  return out;
}

function link(sentence: string, context: string, act: Act, w: World, toOwner = false): string[] | null {
  const t = sentence + " " + context;
  const hit: Set<string> = new Set();
  for (const m of findall(TASK, t)) if (act.tasks.has(m[0])) hit.add(m[0]);
  for (const m of findall(NAME, t)) {
    const n = m[0].toLowerCase().replace(/^@+/, "");
    if (act.to.has(n)) hit.add(n);
  }
  if (!toOwner) {
    for (const seat of namedSeats(t, act.to, w)) hit.add(seat);
  }
  return hit.size ? sorted(hit) : null;
}

const BACKTICKED = new RegExp("`([^`\\n]{3,80})`", "g");
const NAMED_TOKEN = new RegExp("[A-Za-z0-9]+(?:[/_.-]+[A-Za-z0-9]+)+", "g");
const DONE_WORD = pyRe(String.raw`(?i)\bdone\b`);
const NOT_DONE = pyRe(
  String.raw`(?i)\b(?:not|never|no|isn['’]t|aren['’]t|wasn['’]t|weren['’]t|haven['’]t|hasn['’]t|hadn['’]t|won['’]t|can['’]t|cannot|still\s+not|yet\s+to\s+be)\s+(?:yet\s+|all\s+|quite\s+)?done\b`,
  "g",
);

function namedTargets(sentence: string): Set<string> {
  const out: Set<string> = new Set();
  for (const m of findall(BACKTICKED, sentence)) {
    const inner = strip(m[1]).toLowerCase();
    if (length(inner) >= 3) out.add(inner);
  }
  for (const m of findall(NAMED_TOKEN, sentence)) {
    const tok = strip(m[0], ".,;:!?\"'()[]").toLowerCase();
    if (length(tok) >= 4 && !tok.includes("'")) {
      out.add(tok);
      const slash = tok.lastIndexOf("/");
      if (slash >= 0 && length(tok.slice(slash + 1)) >= 4) out.add(tok.slice(slash + 1));
    }
  }
  return out;
}

function match(promiseWords: Set<string>, act: Act, w: World, sentence: string | null, context = "", toOwner = false): string[] | null {
  if (sentence !== null) {
    const tie = link(sentence, context, act, w, toOwner);
    if (tie) return tie;
  }
  if (toOwner) {
    const named: Set<string> = sentence !== null ? namedTargets(sentence) : new Set();
    if (named.size === 0) return null;
    const hay = act.text.toLowerCase();
    const hit = sorted(Array.from(named).filter((tok) => hay.includes(tok)));
    return hit.length > 0 ? hit : null;
  }
  const theirs = words(act.whole ? act.text : head(act.text, int(w.get(K_ACT_CHARS), K_ACT_CHARS)), w);
  const shared = new Set(Array.from(promiseWords).filter((x) => theirs.has(x)));
  if (promiseWords.size === 0 || shared.size < int(w.get(K_MATCH), K_MATCH)) return null;
  return 100 * shared.size >= int(w.get(K_SHARE), K_SHARE) * promiseWords.size ? sorted(shared) : null;
}

function answeredToOwner(item: Item, finalText: string, w: World): string | null {
  const finalTasks = new Set(findall(TASK, finalText).map((m) => m[0]));
  const hasDone = search(DONE_WORD, finalText.replace(NOT_DONE, " ")) !== null;
  if (finalTasks.size === 0 && !hasDone) return null;
  const sent = text(item.sentence);
  const itemTasks = findall(TASK, sent).map((m) => m[0]);
  if (itemTasks.length > 0) {
    const same = itemTasks.filter((t) => finalTasks.has(t));
    if (same.length > 0) return sorted(new Set(same)).join(", ");
    return null;
  }
  const finalLower = finalText.toLowerCase();
  const named = namedTargets(sent);
  if (named.size > 0) {
    if (Array.from(named).some((tok) => finalLower.includes(tok))) {
      return finalTasks.size > 0 ? sorted(finalTasks).join(", ") : "done";
    }
    return null;
  }
  const mine = truthy(item.words) ? (item.words as unknown as string[]) : [];
  if (mine.length === 0) return null;
  const finalWords = words(finalText, w);
  let hits = 0;
  for (const x of mine) {
    if (finalWords.has(x)) hits++;
  }
  if (hits >= Math.min(2, mine.length)) {
    return finalTasks.size > 0 ? sorted(finalTasks).join(", ") : "done";
  }
  return null;
}

function actLine(act: Act, shared: readonly string[]): string {
  return act.kind + " " + act.tool + " (" + shared.slice(0, 6).join(", ") + ")";
}

function read(final: string, turnActs: readonly Act[], prompt: string, w: World, toOwner = false): Said[] {
  const r = reader(w);
  const wait = compiled(w.get, K_WAIT);
  const other = compiled(w.get, K_OTHER);
  const timedRe = compiled(w.get, K_TIME);
  const planned = prompt !== "" && search(compiled(w.get, K_PLAN), prompt) !== null;
  const handing = turnActs.filter((a) => a.kind === DELEGATE);
  const unread = sorted(new Set(handing.filter((a) => a.unread).map((a) => a.unread as string)));
  const out: Said[] = [];
  for (const [sentence, context] of said(final, r)) {
    if (search(other, sentence.replace(QUOTED, " "))) continue;
    const c = commitments(sentence, r);
    const bare = c.kept.join(" ; ");
    const row: Said = {
      sentence,
      context,
      state: UNSTARTED,
      event: null,
      act: null,
      words: sorted(words(sentence + " " + context, w)),
      unread,
      timed: search(timedRe, bare) !== null,
    };
    const found = search(wait, bare);
    if (planned) {
      row.state = PLAN;
    } else if (found) {
      row.state = WAITING;
      row.event = strip((found.groups && found.groups.event) || found[0]);
    } else if (c.own.length === 0 && search(timedRe, c.waiting.join(" ; ")) === null) {
      // A waiting clause that names its own time ("I will read the readings at 11 PM") is a promise for that time.
      row.state = WAITING;
      row.event = c.waits.join("; ");
    } else {
      for (const act of handing) {
        const tie = link(sentence, context, act, w, toOwner);
        if (tie) {
          row.state = STARTED;
          row.act = actLine(act, tie);
          break;
        }
      }
    }
    out.push(row);
  }
  return out;
}

/** The final reply of a turn's parts: the text after its last tool call. */
function finalOf(parts: readonly Part[]): string {
  let last = -1;
  parts.forEach((p, k) => {
    if (p.type === "tool_use") last = k;
  });
  return strip(parts.slice(last + 1).filter((p) => p.type === "text").map((p) => text(p.text)).join("\n"));
}

// -- agy (promises.agy_turn): the host hands the records from the newest USER_INPUT on ---------------------------------

interface AgyCall {
  readonly name: Json;
  readonly id: Json;
  readonly args: Pairs | null;
}
interface AgyRow {
  readonly type: string;
  readonly content: Json;
  readonly step_index: Json;
  readonly created_at: Json;
  readonly tool_calls: readonly (AgyCall | null)[];
  readonly has_tools: boolean;
}

function agyArg(value: Json): Json {
  if (typeof value !== "string") return value;
  try {
    const decoded = JSON.parse(value) as Json;
    return typeof decoded === "string" ? decoded : value;
  } catch {
    return value;
  }
}

function agyPart(call: AgyCall | null, fallback: string): Part | null {
  if (call === null) return null;
  const name = text(call.name);
  if (!name) return null;
  const given: [string, Json][] = (call.args ?? []).map(([k, v]) => [k, agyArg(v)] as [string, Json]);
  const g = (key: string): string => text(pairsGet(given, key));
  const tid = truthy(call.id) ? pyStr(call.id) : fallback;
  const fleet = Object.prototype.hasOwnProperty.call(AGY_TOOLS, name) ? AGY_TOOLS[name] : name;
  let input: Pairs = given;
  if (name === "run_command") input = [["command", g("CommandLine")]];
  else if (name === "edit_file" || name === "write_file") input = [["file_path", g("Path")]];
  else if (name === "send_message") input = [["to", g("Recipient")], ["message", g("Message")]];
  else if (name === "invoke_subagent") input = [["prompt", g("Prompt")]];
  else if (name === "post_message") {
    const t = g("text");
    const found = search(ADDRESSED, t);
    input = [["to", found ? (found[1] || found[2] || "").toLowerCase() : ""], ["message", t]];
  }
  return { type: "tool_use", id: tid, name: fleet, input };
}

function agyOpens(rows: readonly AgyRow[], i: number): boolean {
  const d = rows[i];
  if (d.type === "USER_INPUT") return true;
  if (d.type !== "SYSTEM_MESSAGE" || !search(AGY_DELIVERED, text(d.content))) return false;
  const prev = i ? rows[i - 1] : null;
  return prev === null || (prev.type === "PLANNER_RESPONSE" && !prev.has_tools);
}

function agyWords(content: Json): string {
  if (typeof content !== "string") return "";
  let start = content.indexOf(REQUEST_OPEN);
  if (start < 0) return content;
  start += REQUEST_OPEN.length;
  const end = content.indexOf(REQUEST_CLOSE, start);
  return strip(end >= 0 ? content.slice(start, end) : content.slice(start));
}

function agyTurn(rows: readonly AgyRow[]): Turn | null {
  let start = -1;
  for (let i = rows.length - 1; i >= 0; i--) {
    if (agyOpens(rows, i)) {
      start = i;
      break;
    }
  }
  if (start < 0) return null;
  const opener = rows[start];
  const body = rows.slice(start + 1);
  const parts: Part[] = [];
  const results: { [id: string]: string } = {};
  body.forEach((d, k) => {
    if (d.type !== "PLANNER_RESPONSE") return;
    const t = text(d.content);
    if (t && t !== "None") parts.push({ type: "text", text: t });
    const made: string[] = [];
    d.tool_calls.forEach((call, n) => {
      const part = agyPart(call, pyStr(d.step_index) + ":" + n);
      if (part !== null) {
        parts.push(part);
        made.push(part.id as string);
      }
    });
    const following: AgyRow[] = [];
    for (const later of body.slice(k + 1)) {
      if (later.type !== "GENERIC") break;
      following.push(later);
    }
    if (made.length && following.length === made.length) {
      made.forEach((tid, n) => {
        results[tid] = head(text(following[n].content), RESULT_CHARS);
      });
    }
  });
  const content = text(opener.content);
  return {
    prompt_id: "agy:" + pyStr(opener.step_index),
    prompt: opener.type === "USER_INPUT" ? agyWords(content) : content,
    parts,
    results,
    final: finalOf(parts),
  };
}

function turnOf(raw: Json): Turn | null {
  if (!isDict(raw)) return null;
  const toOwner = raw.to_owner === true;
  if ("agy" in raw) {
    const rows = (raw.agy as readonly Json[]).filter((r) => isDict(r) && AGY_TYPES.has(r.type as string));
    const t = agyTurn(rows as unknown as readonly AgyRow[]);
    if (!t) return null;
    return toOwner
      ? { prompt_id: t.prompt_id, prompt: t.prompt, parts: t.parts, results: t.results, final: t.final, to_owner: true }
      : t;
  }
  const parts = raw.parts as unknown as readonly Part[];
  return {
    prompt_id: raw.prompt_id,
    prompt: raw.prompt as string,
    parts,
    results: raw.results as { readonly [id: string]: string },
    final: finalOf(parts),
    to_owner: toOwner,
  };
}


const TRAILING = new RegExp("[" + PY_S + "]+$", "u");

function clip(t: Json | undefined, n: number): string {
  const s = splitSpace(text(t)).join(" ");
  return length(s) <= n ? s : head(s, Math.max(0, n - 1)).replace(TRAILING, "") + "…";
}

function pid(seat: string, prompt: Json, sentence: string): string {
  return sha1(seat + "|" + pyStr(prompt) + "|" + sentence).slice(0, 12);
}

function dueFp(seat: string, sentence: Json | undefined): string {
  return sha1(seat + "|" + splitSpace(text(sentence).toLowerCase()).join(" ")).slice(0, 12);
}

type State = { [key: string]: Json | undefined };
type Item = { [key: string]: Json | undefined };
type Row = { [key: string]: unknown };

function judgeTurn(
  seat: string,
  prior: Json,
  turn: Turn | null,
  w: World,
  now: number,
  session: Json,
  finalGiven: Json,
): [Row[], State] {
  if (truthy(prior) && !isDict(prior)) throw new TypeError("the seat's state is not a dict");
  const state: State = truthy(prior) ? (JSON.parse(JSON.stringify(prior)) as State) : {};
  if (!("turns" in state)) state.turns = 0;
  if (!("hours" in state)) state.hours = {};
  if (!("open" in state)) state.open = [];
  if (!Array.isArray(state.reminded)) state.reminded = [];
  const final =
    typeof finalGiven === "string" && strip(finalGiven) !== "" ? finalGiven : turn !== null ? turn.final || "" : "";
  const prompt: Json = turn !== null && truthy(turn.prompt_id) ? turn.prompt_id : Math.trunc(now).toFixed(0);
  const key = sha1(pyStr(prompt) + "|" + final).slice(0, 16);
  if (state.last === key) return [[], state];
  state.last = key;
  const n = int(state.turns, "turns") + 1;
  state.turns = n;
  const hourNow = Math.floor(now / HOUR);
  const bucket = hourNow.toFixed(0);
  const keepHours = int(w.get(K_WINDOW), K_WINDOW) * 24;
  if (!isDict(state.hours)) throw new TypeError("the seat's hours are not a dict");
  const hours: { [h: string]: Json } = {};
  for (const [h, c] of Object.entries(state.hours)) if (int(h, "hour") > hourNow - keepHours) hours[h] = c;
  hours[bucket] = (Object.prototype.hasOwnProperty.call(hours, bucket) ? (hours[bucket] as number) : 0) + 1;
  state.hours = hours;
  const width = int(w.get(K_WIDTH), K_WIDTH);
  const turnActs = acts(turn !== null ? turn.parts : [], turn !== null ? turn.results : {}, w);
  const rows: Row[] = [];
  const still: Item[] = [];
  const track = int(w.get(K_TRACK), K_TRACK);
  const toOwner = turn !== null && turn.to_owner === true;
  if (!Array.isArray(state.open)) throw new TypeError("the seat's open promises are not a list");
  for (const item of state.open as unknown as Item[]) {
    const itemToOwner = truthy(item.to_owner);
    const itemAt = typeof item.at === "number" && Number.isFinite(item.at) ? item.at : null;
    if (itemToOwner) {
      if (itemAt !== null ? now - itemAt > OWNER_WINDOW_S : n - int(item.turn, "turn") > track) continue;
    } else if (n - int(item.turn, "turn") > track) {
      continue;
    }
    let hit: string | null = null;
    for (const act of turnActs) {
      const mine = item.words;
      const shared = match(new Set(truthy(mine) ? (mine as unknown as string[]) : []), act, w, text(item.sentence), "", itemToOwner);
      if (shared) {
        hit = actLine(act, shared);
        break;
      }
    }
    if (hit) {
      rows.push({ kind: "started", id: item.id, seat, at: now, turn: n, turns_later: n - int(item.turn, "turn"), act: hit });
    } else if (itemToOwner && toOwner && final !== "") {
      const by = answeredToOwner(item, final, w);
      if (by !== null) {
        rows.push({ kind: "answered", id: item.id, seat, at: now, turn: n, turns_later: n - int(item.turn, "turn"), act: by });
      } else {
        still.push(item);
      }
    } else {
      still.push(item);
    }
  }
  for (const row of read(final, turnActs, turn !== null ? turn.prompt || "" : "", w, toOwner)) {
    const id = pid(seat, prompt, row.sentence);
    const saidRow: Row = {
      kind: "said",
      id,
      seat,
      session,
      prompt,
      turn: n,
      at: now,
      sentence: clip(row.sentence, width),
      state: row.state,
      event: row.event,
      act: row.act,
      timed: row.timed,
      unread: row.unread.length ? row.unread : null,
    };
    if (toOwner) saidRow.to_owner = true;
    rows.push(saidRow);
    if (row.state === UNSTARTED || row.state === WAITING) {
      const openItem: Item = { id, turn: n, at: now, state: row.state, words: row.words, timed: row.timed, sentence: clip(row.sentence, width) };
      if (toOwner) openItem.to_owner = true;
      still.push(openItem);
    }
  }
  const bar = int(w.get(K_REMIND), K_REMIND);
  if (bar > 0) {
    const reminded = state.reminded as unknown as string[];
    for (const item of still) {
      if (item.state !== UNSTARTED || truthy(item.reminded)) continue;
      let timed: Json | undefined = item.timed;
      if (timed === null || timed === undefined) timed = search(compiled(w.get, K_TIME), text(item.sentence)) !== null;
      if (!truthy(timed)) continue;
      if (item.due_at === undefined) item.due_at = w.host.fact("saiddone.clock_due_at", text(item.sentence));
      if (n - int(item.turn, "turn") < bar) continue;
      const dueAt = item.due_at;
      if (typeof dueAt !== "number" || !Number.isFinite(dueAt)) {
        item.reminded = now;
        continue;
      }
      const fp = dueFp(seat, item.sentence);
      if (reminded.includes(fp)) continue;
      reminded.push(fp);
      reminded.splice(0, Math.max(0, reminded.length - REMINDED_MAX));
      item.reminded = now;
      rows.push({
        kind: "due",
        id: item.id,
        seat,
        at: now,
        sentence: item.sentence,
        turns: n - int(item.turn, "turn"),
        due_at: dueAt,
      });
    }
  }
  state.open = still as unknown as Json;
  return [rows, state];
}

export function judge(facts: Facts, host: Host): Verdict {
  const w = world(host);
  if (truthy(host.fact("payload", "agent_id")) || !truthy(w.get(K_ENABLED))) return ABSTAIN;
  const seat = host.fact("seat.chat_name");
  const transcript = host.fact("payload", "transcript_path");
  if (typeof seat !== "string" || seat === "" || !truthy(transcript)) return ABSTAIN;
  if (typeof transcript !== "string") throw new TypeError("transcript_path is not a str");
  const now = host.fact("clock.time");
  const turn = turnOf(host.fact("saiddone.turn", { path: transcript, scan_bytes: int(w.get(K_SCAN), K_SCAN) }));
  const prior = host.fact("saiddone.state", seat);
  const [rows, state] = judgeTurn(
    seat,
    prior,
    turn,
    w,
    now,
    host.fact("payload", "session_id"),
    host.fact("payload", "last_assistant_message"),
  );
  void facts;
  return {
    kind: "abstain",
    effects: [{ op: "saiddone_record", args: { seat, rows: rows.map((r) => dumps(r)), state: state as Json } }],
  };
}
