// The memory-stamp rung (gen3 fleetd/hooks/rungs/memory_stamp.py over fleetd/memorygc.py's write seam, answered natively
// by rust/crates/fleetd-hooks/src/rungs/memstamp.rs and held equal to the Python rung by
// tests/parity/test_memory_stamp_native.py) as a hosted rule.
//
// THE CLASS (owner 2026-12-01 17:45Z). A harness's repo memory folder (<claude home>/projects/<slug>/memory) is shared by
// every Claude-harness seat in the repo and reloaded after a fold, so whatever is written there reaches every seat's
// start until someone deletes it. Repo memory holds ONLY dated circumstances; base rules live in the fleet store.
//
// WHAT IT DOES, on a Write, Edit or MultiEdit of a repo memory FILE (an .md in projects/<slug>/memory at its real path,
// not a link, not MEMORY.md or a name memory.index_names matches):
//   - PreToolUse: the text the write would leave is read; a frontmatter type memory.refused_types names (a base rule)
//     is refused toward fleet store add, and so is one with no check: while memory.require_check is on.
//   - PostToolUse: the file gets whatever it lacks of type, written, by and until; an until later than the one the
//     write replaced counts a renewal (renewed:); the seat is told what was stamped, which sibling it repeats
//     (memory.gc.duplicate_similarity) and whether its until is past memory.max_ttl_h.
// Every other write abstains after the path test, which reads the path off the call's scalars and asks no payload
// fact: a Write or Edit anywhere else never carries its content into this rule (the tool_input of a big Write is
// serialized, copied into the engine and parsed there, on the rule's own wall). Nothing here refuses by throwing: what
// cannot be read abstains.
//
// THE REWRITE IS AN EFFECT. A rule writes nothing: the stamped text goes out as memory_stamp_write {path, expect, text},
// a claim the host takes inside the commit, before the answer is published (effects/sinks.rs), as gen3's rung wrote the
// file before it answered: the answer that says "stamped" is read with the stamp on disk. The host writes it only while
// the file still reads exactly expect (the text this rule read and stamped) and still stands, unlinked, at its real path
// in a memory folder; a stamp it cannot write leaves the call with no answer, as gen3's failed write said nothing. That
// guard is a byte re-read then an atomic replace, not an atomic compare-and-swap: a write another editor makes between
// the host's re-read and its rename is lost (docs/duty6-hooks.md).
//
// What it reads of the world, where gen3 reads it:
//   os.path.realpath(folder)                 path.realpath
//   os.path.islink(real)                     path.stat {path, follow: false}
//   open(real, encoding="utf-8").read()      path.read (newlines translated here, as text mode does)
//   memorygc._files + memorygc.duplicates    memory.duplicates (the host keeps each sibling's words until it changes)
//   time.time()                              clock.time
//   home.chat_name()                         seat.chat_name
//   tool_input["file_path"], cwd             facts.target, facts.cwd (the call's scalars: no fact is asked)
//   tool_input, tool_response                payload:<key>, asked only of a write to a memory file (tool_input only
//                                            before it: after it the file on disk is read)
//   settings.get(key)                        setting:<key>
// One gap: gen3 reads a sibling that is not UTF-8 with errors="replace"; the host leaves such a sibling out of the
// duplicate score. The sibling listing is bounded by memory.stamp_siblings_max (gen3 lists the whole folder): past it
// no sibling is scored.
import type { Effect, Facts, Host, Json, PathStat, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "memory-stamp",
  events: [
    "PreToolUse:Write",
    "PreToolUse:Edit",
    "PreToolUse:MultiEdit",
    "PostToolUse:Write",
    "PostToolUse:Edit",
    "PostToolUse:MultiEdit",
  ],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:tool_input",
    "payload:tool_response",
    "path.realpath",
    "path.stat",
    "path.read",
    "clock.time",
    "seat.chat_name",
    "setting:memory.refused_types",
    "setting:memory.default_ttl_h",
    "setting:memory.max_ttl_h",
    "setting:memory.require_check",
    "setting:memory.gc.duplicate_similarity",
    "setting:memory.index_names",
    "setting:memory.stamp_siblings_max",
    "memory.duplicates",
  ],
  effects: ["memory_stamp_write"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** memorygc.INDEX: the harness's own index, always navigation. */
const INDEX = "MEMORY.md";
/** memorygc.TYPE: what a repo memory note is. */
const TYPE = "circumstance";
/** The fields a stamp gives a note that lacks them, in the order it adds them. */
const STAMPED: readonly string[] = ["type", "written", "by", "until"];
/** The parent key whose indented keys stand in for missing top-level ones (the harness's own frontmatter). */
const NEST_PARENT = "metadata";

// ------------------------------------------------------------------------------------------------------- text helpers

/** Python's str.isspace: Unicode White_Space plus the four information separators (\x1c-\x1f). */
function pySpace(c: string): boolean {
  return /^[\t\n\v\f\r \x1c-\x1f\x85\xa0  - \u2028\u2029  　]$/.test(c);
}

function pyStrip(s: string): string {
  const cs = Array.from(s);
  let a = 0;
  let b = cs.length;
  while (a < b && pySpace(cs[a])) a++;
  while (b > a && pySpace(cs[b - 1])) b--;
  return cs.slice(a, b).join("");
}

function pyRstrip(s: string): string {
  const cs = Array.from(s);
  let b = cs.length;
  while (b > 0 && pySpace(cs[b - 1])) b--;
  return cs.slice(0, b).join("");
}

function trimTabs(s: string): string {
  return s.replace(/^[ \t]+/, "").replace(/[ \t]+$/, "");
}

/** open(path, encoding="utf-8").read(): universal newlines. */
function universal(text: string): string {
  return text.split("\r\n").join("\n").split("\r").join("\n");
}

/** Python's repr(str) of a word. */
function pyRepr(s: string): string {
  const quote = s.indexOf("'") >= 0 && s.indexOf('"') < 0 ? '"' : "'";
  let out = quote;
  for (const c of Array.from(s)) {
    const code = c.codePointAt(0) as number;
    if (c === "\\") out += "\\\\";
    else if (c === "\n") out += "\\n";
    else if (c === "\r") out += "\\r";
    else if (c === "\t") out += "\\t";
    else if (c === quote) out += "\\" + c;
    else if (code < 0x20 || code === 0x7f) out += "\\x" + (code < 16 ? "0" : "") + code.toString(16);
    else out += c;
  }
  return out + quote;
}

// -------------------------------------------------------------------------------------------------------- frontmatter

/** ^([A-Za-z_][\w-]*)[ \t]*:[ \t]*(.*?)[ \t]*$ : [key, value], or null. */
function keyLine(line: string): [string, string] | null {
  const m = /^([A-Za-z_][\p{Alphabetic}\p{N}_-]*)[ \t]*:(.*)$/su.exec(line);
  if (m === null) return null;
  return [m[1], trimTabs(m[2])];
}

/** memorygc _KEY and _NESTED: [indent, key, value], the indent empty for a top-level key. */
function anyKey(line: string): [string, string, string] | null {
  const indent = (/^[ \t]*/.exec(line) as RegExpExecArray)[0];
  const kv = keyLine(line.slice(indent.length));
  return kv === null ? null : [indent, kv[0], kv[1]];
}

/** memorygc._keys(head): [key lowercased, raw value, nested] for each top-level key and each one under metadata:. */
function keys(head: readonly string[]): [string, string, boolean][] {
  let parent: string | null = null;
  const out: [string, string, boolean][] = [];
  for (const line of head) {
    const found = anyKey(line);
    if (found === null) continue;
    const [indent, key, val] = found;
    if (indent === "") {
      parent = key.toLowerCase();
      out.push([parent, val, false]);
    } else if (parent === NEST_PARENT) {
      out.push([key.toLowerCase(), val, true]);
    }
  }
  return out;
}

/** memorygc._value(raw): one YAML scalar unwrapped (an unquoted # comment and matching outer quotes dropped). */
function value(raw: string): string {
  const text = pyStrip(raw);
  if (text === "" || text.startsWith("#")) return "";
  const quote = text[0];
  if (quote === "'" || quote === '"') {
    const chars = Array.from(text);
    let i = 1;
    while (i < chars.length) {
      const ch = chars[i];
      if (quote === '"' && ch === "\\" && i + 1 < chars.length) {
        i += 2;
        continue;
      }
      if (ch === quote) {
        if (quote === "'" && i + 1 < chars.length && chars[i + 1] === "'") {
          i += 2;
          continue;
        }
        const tail = pyStrip(chars.slice(i + 1).join(""));
        if (tail === "" || tail.startsWith("#")) return chars.slice(1, i).join("");
        break;
      }
      i++;
    }
    let a = 0;
    let b = text.length;
    while (a < b && text[a] === quote) a++;
    while (b > a && text[b - 1] === quote) b--;
    return text.slice(a, b);
  }
  // re.split(r"[ \t]+#", text, 1)[0].rstrip()
  const cut = /[ \t]+#/.exec(text);
  return pyRstrip(cut === null ? text : text.slice(0, cut.index));
}

interface Split {
  readonly fields: Map<string, string> | null;
  readonly head: string[];
  readonly body: string;
}

/** memorygc.split(text): the fields (null when the text opens with no --- block), the frontmatter lines, the body. */
function split(text: string): Split {
  const lines = text.split("\n");
  if (pyStrip(lines[0]) !== "---") return { fields: null, head: [], body: text };
  for (let end = 1; end < lines.length; end++) {
    if (pyStrip(lines[end]) !== "---") continue;
    const head = lines.slice(1, end);
    const fields: Map<string, string> = new Map();
    const nested: Map<string, string> = new Map();
    for (const [key, raw, deep] of keys(head)) {
      const into = deep ? nested : fields;
      if (!into.get(key)) into.set(key, value(raw));
    }
    for (const [key, v] of nested) {
      if (!fields.get(key)) fields.set(key, v);
    }
    return { fields, head, body: lines.slice(end + 1).join("\n") };
  }
  return { fields: null, head: [], body: text };
}

function fieldsOf(text: string): Map<string, string> {
  const none: Map<string, string> = new Map();
  return split(text).fields ?? none;
}

/** memorygc._set(head, key, value): the top-level line of key replaced, else the one nested under metadata: (its indent
 *  kept), else key: value appended at the top level. */
function setKey(head: readonly string[], key: string, val: string): string[] {
  const rows = keys(head);
  const top = rows.some(([k, , deep]) => k === key && !deep);
  const deepToo = !top && rows.some(([k, , deep]) => k === key && deep);
  const out: string[] = [];
  let done = false;
  let parent: string | null = null;
  for (const line of head) {
    const found = anyKey(line);
    const topLine = found !== null && found[0] === "";
    if (found !== null && topLine) parent = found[1].toLowerCase();
    if (found !== null && !done && topLine && top && found[1].toLowerCase() === key) {
      out.push(key + ": " + val);
      done = true;
    } else if (found !== null && !done && deepToo && !topLine && parent === NEST_PARENT && found[1].toLowerCase() === key) {
      out.push(found[0] + key + ": " + val);
      done = true;
    } else {
      out.push(line);
    }
  }
  if (!done) out.push(key + ": " + val);
  return out;
}

/** memorygc.refused_type(text): the base-rule type the text carries (lowercased), else null. */
function refusedType(text: string, refused: readonly string[]): string | null {
  const got = (fieldsOf(text).get("type") ?? "").toLowerCase();
  return got !== "" && refused.indexOf(got) >= 0 ? got : null;
}

// --------------------------------------------------------------------------------------------------------------- time

function daysFromCivil(y: number, m: number, d: number): number {
  const yy = m <= 2 ? y - 1 : y;
  const era = Math.floor((yy >= 0 ? yy : yy - 399) / 400);
  const yoe = yy - era * 400;
  const doy = Math.floor((153 * ((m + 9) % 12) + 2) / 5) + d - 1;
  const doe = yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy;
  return era * 146097 + doe - 719468;
}

function pad(n: number, width: number): string {
  let s = String(n);
  while (s.length < width) s = "0" + s;
  return s;
}

/** memorygc.fmt(ts): %Y-%m-%dT%H:%MZ of time.gmtime(ts). */
function fmt(ts: number): string {
  const secs = Math.floor(ts);
  const days = Math.floor(secs / 86400);
  const sod = secs - days * 86400;
  const z = days + 719468;
  const era = Math.floor((z >= 0 ? z : z - 146096) / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365);
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const d = doy - Math.floor((153 * mp + 2) / 5) + 1;
  const m = mp < 10 ? mp + 3 : mp - 9;
  const y = yoe + era * 400 + (m <= 2 ? 1 : 0);
  return pad(y, 4) + "-" + pad(m, 2) + "-" + pad(d, 2) + "T" + pad(Math.floor(sod / 3600), 2) + ":" +
    pad(Math.floor((sod % 3600) / 60), 2) + "Z";
}

/** memorygc._READ_FORMATS, in order. */
const READ_FORMATS: readonly string[] = [
  "%Y-%m-%dT%H:%MZ", "%Y-%m-%dT%H:%M:%SZ", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M", "%Y-%m-%d %H:%MZ",
  "%Y-%m-%dT%HZ", "%Y-%m-%d",
];

/** The [slot, low, high] a %-directive fills, or null for one READ_FORMATS never uses. */
function directive(dir: string): readonly number[] | null {
  if (dir === "m") return [1, 1, 12];
  if (dir === "d") return [2, 1, 31];
  if (dir === "H") return [3, 0, 23];
  if (dir === "M") return [4, 0, 59];
  if (dir === "S") return [5, 0, 61];
  return null;
}

/** time.strptime(raw, form) for the directives READ_FORMATS use: [y, m, d, H, M, S], or null. */
function strptime(raw: string, form: string): number[] | null {
  const s = Array.from(raw);
  const f = Array.from(form);
  let i = 0;
  let j = 0;
  const got = [1900, 1, 1, 0, 0, 0];
  const digit = (k: number): boolean => k < s.length && s[k] >= "0" && s[k] <= "9";
  const num = (a: number, b: number): number => parseInt(s.slice(a, b).join(""), 10);
  while (j < f.length) {
    if (f[j] === "%" && j + 1 < f.length) {
      const dir = f[j + 1];
      j += 2;
      if (dir === "Y") {
        if (!(digit(i) && digit(i + 1) && digit(i + 2) && digit(i + 3))) return null;
        got[0] = num(i, i + 4);
        i += 4;
        continue;
      }
      const spec = directive(dir);
      if (spec === null) return null;
      // %d also takes " [1-9]".
      if (dir === "d" && s[i] === " " && i + 1 < s.length && s[i + 1] >= "1" && s[i + 1] <= "9" && !digit(i + 2)) {
        got[2] = num(i + 1, i + 2);
        i += 2;
        continue;
      }
      if (!digit(i)) return null;
      const width = digit(i + 1) ? 2 : 1;
      const v = num(i, i + width);
      if (v < spec[1] || v > spec[2]) return null;
      got[spec[0]] = v;
      i += width;
      continue;
    }
    if (pySpace(f[j])) {
      const start = i;
      while (i < s.length && pySpace(s[i])) i++;
      if (i === start) return null;
      j++;
      continue;
    }
    if (i >= s.length || s[i].toLowerCase() !== f[j].toLowerCase()) return null;
    i++;
    j++;
  }
  if (i !== s.length) return null;
  const y = got[0];
  const leap = (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0;
  const mdays = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  if (got[2] > mdays[got[1] - 1]) return null;
  return got;
}

/** memorygc.parse_when(text): epoch seconds of a stamp, null when it reads as no UTC moment. */
function parseWhen(text: string): number | null {
  const raw = value(text);
  for (const form of READ_FORMATS) {
    const t = strptime(raw, form);
    if (t !== null) return daysFromCivil(t[0], t[1], t[2]) * 86400 + t[3] * 3600 + t[4] * 60 + t[5];
  }
  return null;
}

// -------------------------------------------------------------------------------------------------------------- stamp

interface Knobs {
  readonly refused: readonly string[];
  readonly ttlH: number;
  readonly maxTtlH: number;
  readonly requireCheck: boolean;
  readonly duplicateBar: number;
  readonly indexNames: readonly string[];
  readonly siblingsMax: number;
}

/** Python's truthiness of a JSON value. */
function truthy(v: Json | undefined): boolean {
  if (v === null || v === undefined || v === false || v === 0 || v === "") return false;
  if (Array.isArray(v)) return v.length > 0;
  if (typeof v === "object") return Object.keys(v).length > 0;
  return true;
}

function wordList(v: Json): string[] {
  return Array.isArray(v) ? v.filter((w): w is string => typeof w === "string") : [];
}

function number(v: Json, fallback: number): number {
  return typeof v === "number" && isFinite(v) ? v : fallback;
}

/** The settings the rung reads, each at its catalog default when it does not read as its type. */
function knobs(host: Host): Knobs {
  return {
    refused: wordList(host.fact("setting", "memory.refused_types")).map((t) => t.toLowerCase()),
    ttlH: number(host.fact("setting", "memory.default_ttl_h"), 72),
    maxTtlH: number(host.fact("setting", "memory.max_ttl_h"), 720),
    requireCheck: truthy(host.fact("setting", "memory.require_check")),
    duplicateBar: number(host.fact("setting", "memory.gc.duplicate_similarity"), 0.5),
    indexNames: wordList(host.fact("setting", "memory.index_names")),
    siblingsMax: number(host.fact("setting", "memory.stamp_siblings_max"), 0),
  };
}

/** Python's int(text) for a renewal count (underscores between digits allowed), null where it raises. */
function pyInt(text: string): number | null {
  const m = /^([+-]?)([0-9]+(?:_[0-9]+)*)$/.exec(pyStrip(text));
  if (m === null) return null;
  const n = parseInt(m[2].split("_").join(""), 10);
  return m[1] === "-" ? -n : n;
}

interface Stamped {
  readonly text: string | null;
  readonly changed: readonly string[];
  readonly until: number | null;
}

/** memorygc.stamp(text, now, seat, setting, original): the new text (null when nothing changed), what changed, the until. */
function stamp(text: string, now: number, seat: string | null, k: Knobs, original: string | null): Stamped {
  const parts = split(text);
  const none: Map<string, string> = new Map();
  const fields = parts.fields ?? none;
  let head = parts.fields === null ? [] : parts.head;
  const body = parts.fields === null ? text : parts.body;
  const changed: string[] = [];
  const wanted = (key: string): string => {
    if (key === "type") return TYPE;
    if (key === "written") return fmt(now);
    if (key === "by") return seat ? seat : "unknown";
    return fmt(now + k.ttlH * 3600);
  };
  const refused = refusedType(text, k.refused);
  for (const key of STAMPED) {
    const have = fields.get(key) ?? "";
    if (key === "type" && have !== "") {
      if (have.toLowerCase() !== TYPE && refused === null) {
        changed.push("type " + have + " -> " + TYPE);
        head = setKey(head, key, TYPE);
      }
      continue;
    }
    if (have === "") {
      const want = wanted(key);
      changed.push(key + " " + want);
      head = setKey(head, key, want);
      fields.set(key, want);
    }
  }
  const untilText = fields.get("until");
  const until = untilText === undefined ? null : parseWhen(untilText);
  const was = original ? fieldsOf(original).get("until") : undefined;
  const wasAt = was === undefined ? null : parseWhen(was);
  if (until !== null && wasAt !== null && until > wasAt) {
    const prior = fields.get("renewed") ?? "";
    const n = prior === "" ? null : pyInt(prior);
    const renewed = n === null ? 1 : n + 1;
    head = setKey(head, "renewed", String(renewed));
    changed.push("renewed " + renewed);
  }
  if (changed.length === 0) return { text: null, changed, until };
  return { text: "---\n" + head.join("\n") + "\n---\n" + body, changed, until };
}

// --------------------------------------------------------------------------------------------------------- duplicates

/** Python's round(x, 2): correctly rounded, a tie on the exact binary value to even. */
function round2(x: number): number {
  const y = x * 100;
  const f = Math.floor(y);
  if (y - f === 0.5 && (f + 0.5) / 100 === x) return (f % 2 === 0 ? f : f + 1) / 100;
  return Number(x.toFixed(2));
}

/** memorygc.duplicates(files, setting, only=name): [other, score] for each sibling at or past the bar, in name order. The
 *  host scores the folder (the memory.duplicates fact): it keeps each sibling's words until the file changes, so a write
 *  costs a stat a sibling and a read of each one that changed, never a re-read and re-split of the whole folder. Past
 *  memory.stamp_siblings_max entries, or 0, no sibling is scored. */
function duplicates(host: Host, real: string, text: string, k: Knobs): [string, number][] {
  if (k.siblingsMax <= 0) return [];
  const got = host.fact("memory.duplicates", {
    folder: dirname(real),
    only: basename(real),
    text,
    bar: k.duplicateBar,
    cap: k.siblingsMax,
    index_names: k.indexNames,
  });
  if (!got.ok) return [];
  return got.pairs.map((p): [string, number] => [p[0], round2(p[1])]);
}

// -------------------------------------------------------------------------------------------------------------- paths

function basename(path: string): string {
  return path.slice(path.lastIndexOf("/") + 1);
}

/** os.path.dirname of an absolute path, trailing slashes dropped. */
function dirname(path: string): string {
  const at = path.lastIndexOf("/");
  if (at <= 0) return "/";
  return path.slice(0, at).replace(/\/+$/, "") || "/";
}

/** memorygc.is_index(name): MEMORY.md, or a name one memory.index_names entry matches (exact, or *<suffix>). */
function isIndex(name: string, patterns: readonly string[]): boolean {
  return name === INDEX ||
    patterns.some((p) => p === name || (Array.from(p).length > 1 && p.startsWith("*") && name.endsWith(p.slice(1))));
}

function lstat(host: Host, path: string): PathStat {
  return host.fact("path.stat", { path, follow: false });
}

/** memorygc.memory_file(path): the real path of a repo memory FILE a write may be stamped in, else null. */
function memoryFile(host: Host, path: string, indexNames: readonly string[]): string | null {
  const name = basename(path);
  if (!name.endsWith(".md") || isIndex(name, indexNames)) return null;
  const folder = host.fact("path.realpath", dirname(path));
  if (folder === "/" || basename(folder) !== "memory") return null;
  const slugDir = dirname(folder);
  if (slugDir === "/" || basename(dirname(slugDir)) !== "projects") return null;
  const real = folder + "/" + name;
  return lstat(host, real).kind === "symlink" ? null : real;
}

/** The file's text as Python's text mode reads it, and the raw text beside it; null when it will not read. */
function readText(host: Host, path: string): { readonly raw: string; readonly text: string } | null {
  const got = host.fact("path.read", path);
  if (!("text" in got)) return null;
  return { raw: got.text, text: universal(got.text) };
}

/** str(e.get(key) or ""): an edit's old or new string. */
function editStr(v: Json | undefined): string {
  if (!truthy(v)) return "";
  if (typeof v === "string") return v;
  if (v === true) return "True";
  if (typeof v === "number") return String(v);
  return JSON.stringify(v);
}

/** str.replace(old, new, count): every match, or the first; an empty old inserts between code points. */
function replace(text: string, old: string, next: string, all: boolean): string {
  if (old === "") return all ? next + Array.from(text).map((c) => c + next).join("") : next + text;
  if (all) return text.split(old).join(next);
  const at = text.indexOf(old);
  return at < 0 ? text : text.slice(0, at) + next + text.slice(at + old.length);
}

type Inputs = { readonly [key: string]: Json };

/** memory_stamp._after(call, real): the text the write would leave, null when it cannot be settled. */
function after(tool: string | null, inputs: Inputs, host: Host, real: string): string | null {
  if (tool === "Write") {
    const content = inputs["content"];
    return typeof content === "string" ? content : null;
  }
  const read = readText(host, real);
  if (read === null) return null;
  let changed = read.text;
  const listed = inputs["edits"];
  const edits: readonly Json[] = tool === "MultiEdit" ? (Array.isArray(listed) ? listed : []) : [inputs];
  for (const e of edits) {
    if (e === null || typeof e !== "object" || Array.isArray(e)) continue;
    const edit = e as Inputs;
    changed = replace(changed, editStr(edit["old_string"]), editStr(edit["new_string"]), truthy(edit["replace_all"]));
  }
  return changed;
}

// --------------------------------------------------------------------------------------------------------------- rung

function refusal(reason: string): Verdict {
  return { kind: "refuse", reason };
}

export function judge(facts: Facts, host: Host): Verdict {
  // The path off the call's scalars: facts.target is tool_input["file_path"] when it is a non-empty string (so the
  // tool_input is an object), facts.cwd the payload's cwd when it is absolute. No payload fact is asked before the path
  // names a memory file.
  const raw = facts.target;
  if (raw === null || raw === "") return ABSTAIN;
  let path = raw;
  if (!path.startsWith("/")) {
    // Python joins a relative path to the call's cwd, else to the resident's own working directory, which names no
    // seat's folder: a relative path with no absolute cwd is no memory file here.
    const cwd = facts.cwd;
    if (cwd === null || !cwd.startsWith("/")) return ABSTAIN;
    path = cwd.replace(/\/+$/, "") + "/" + path;
  }
  // The path shape first (every other write abstains after it), then the settings an index test needs.
  if (memoryFile(host, path, []) === null) return ABSTAIN;
  const k = knobs(host);
  const real = memoryFile(host, path, k.indexNames);
  if (real === null) return ABSTAIN;
  const name = basename(real);

  if (facts.event === "PreToolUse") {
    // A memory file before the write: the write itself (a Write's content, an Edit's strings). After it, the file on
    // disk is what is read, and the tool_input is never asked.
    const inputs = host.fact("payload", "tool_input");
    if (inputs === null || typeof inputs !== "object" || Array.isArray(inputs)) return ABSTAIN;
    if ((inputs as Inputs)["edits_cut"] === true) {
      // An edit past the payload fact's cap comes as heads of its texts (host.d.ts `payload`), which cannot be applied:
      // the frontmatter it leaves is not known. A file that does not read is settled by no edit (`after`).
      if ((k.refused.length === 0 && !k.requireCheck) || readText(host, real) === null) return ABSTAIN;
      return refusal(
        "[memory] REFUSED: this call carries " + String((inputs as Inputs)["edits_bytes"]) + " bytes of old and new text for " +
          name + ", and a write rule is handed 1 MiB and 2,048 edits of a call at most, so the type and check: it leaves cannot " +
          "be read before it is written. Send it as smaller edits, each call under both.",
      );
    }
    const text = after(facts.tool, inputs as Inputs, host, real);
    if (text === null) return ABSTAIN;
    const typ = refusedType(text, k.refused);
    if (typ !== null) {
      return refusal(
        "[memory] REFUSED: " + name + " is typed " + pyRepr(typ) + ", a base rule, in a repo memory folder. Repo " +
          "memory holds only dated circumstances that every seat sees at start; a rule lives in the fleet store: " +
          "`fleet store add` (`--pin` for one every seat must see at start). A temporary fact belongs here as type: " +
          "circumstance with an until:.",
      );
    }
    if (k.requireCheck && !fieldsOf(text).get("check")) {
      return refusal(
        "[memory] REFUSED: " + name + " carries no check:. Every repo memory circumstance names the command or " +
          "evidence that re-proves it. `fleet memory check` only lists unverified notes; it runs nothing. Add a " +
          "frontmatter line `check: <evidence>` and write it again at the moment of proof.",
      );
    }
    return ABSTAIN;
  }

  const read = readText(host, real);
  if (read === null) return ABSTAIN;
  if (refusedType(read.text, k.refused) !== null) return ABSTAIN;
  const now = host.fact("clock.time");
  const response = host.fact("payload", "tool_response");
  const original =
    response !== null && typeof response === "object" && !Array.isArray(response) ? (response as Inputs)["originalFile"] : null;
  const stamped = stamp(read.text, now, host.fact("seat.chat_name"), k, typeof original === "string" ? original : null);
  const said: string[] = [];
  const effects: Effect[] = [];
  if (stamped.text !== null) {
    effects.push({ op: "memory_stamp_write", args: { path: real, expect: read.raw, text: stamped.text } });
    const fields = fieldsOf(stamped.text);
    said.push(
      "[memory] stamped " + name + ": " + stamped.changed.join(", ") + ". Repo memory holds dated circumstances; the gc " +
        "report flags it after until " + (fields.get("until") ?? "None") + " (renew by writing a later until)." +
        (fields.get("check") ? "" : " Add a check: line naming evidence that re-proves the fact.") +
        " Re-read the file before your next Edit of it.",
    );
  }
  for (const [other, score] of duplicates(host, real, stamped.text ?? read.text, k)) {
    said.push(
      "[memory] " + name + " says what " + other + " already says (" + (score * 100).toFixed(0) + "% of words shared): " +
        "merge them into one file and delete the other.",
    );
  }
  if (stamped.until !== null && stamped.until - now > k.maxTtlH * 3600) {
    said.push(
      "[memory] " + name + " lives until " + fmt(stamped.until) + ", past memory.max_ttl_h: a fact meant to last is no " +
        "circumstance. A permanent one every seat must see at start is a pinned store rule (`fleet store add --pin`); " +
        "then delete this file.",
    );
  }
  if (said.length === 0) return ABSTAIN;
  return { kind: "note", text: said.join("\n"), effects };
}
