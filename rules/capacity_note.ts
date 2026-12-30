// Ported by hand, line for line: `stack_check` and `layer_answer` (with `_changed_path` and `brief_text`), and the
// note's join. Settings are read as `settings.or_default` reads them (a null is the named default). The world is asked as
// facts: the seat (`seat.of`), the stack's verdict (`stack.board`, the sensors' board through `stack.from_board`, then
// `stack.current` under the kernel's lock), the layer table (`stack.layer_index`, `stack.named_layers`), the broken
// layer's phrase (`stack.phrase`), the capacity reading and its line (`capacity.read`, `capacity.line`) and the lane
// ledger's spawn lines (`lane.spawn_lines`).
//
// A residual of the host: `brief_text` walks the spawn's input in the payload's own key order, and every object
// the host hands a rule is key-sorted (fleetd-core's JsonMap is a BTreeMap). For `{prompt: "LAYER: hub",
// description: "LAYER: fab"}` Python quotes `hub` and the sorted order puts `fab` first here; a passing line
// passes either way, so only the quoted line can differ.
import type { Facts, Host, Json, MissingLine, RungDescriptor, StackRead, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "capacity-note",
  events: ["PreToolUse:Agent", "PreToolUse:Task", "PreToolUse:Workflow"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "seat.of", "setting:stack.hold_seats",
    "setting:stack.hold_spawns", "stack.board", "stack.current", "stack.phrase", "stack.layer_index", "stack.named_layers",
    "payload:tool_input", "capacity.read", "capacity.line",
    "lane.spawn_lines",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
type Map = { readonly [key: string]: Json };
const LAYER_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?LAYER`?[ \t]*:[ \t]*([^\n]*)/giu;
const CHANGES = /^changes[ \t]*:[ \t]*([^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+)/iu;
/** A brief that says, on a line's own start or as its whole clause, that the work only reads: such a spawn changes nothing, so
 *  a broken layer below holds nothing of it whatever kind the harness names (a Codex spawn has no `explorer`). */
const READS_ONLY = /\bchanges[ \t]*:[ \t]*(?:none|nothing)[ \t]*[,;(:-]?[ \t]*(?:strictly )?read[- ]only\b|(?:^|[\n.;:(|])[ \t*_-]*(?:this (?:is|work is) (?:a )?)?(?:strictly )?read[- ]only(?=[ \t*_]*(?:$|[\n.:;)|]|,? *(?:and )?(?:no|do not|don't|never)\b| +(?:work|task|audit|census|count|review|research|investigation|sweep|survey|trace|search|look|check)\b))|(?:^|[\n.;:(])[ \t*_-]*(?:do not|don't|never) (?:edit|change|write|modify)(?: or (?:edit|change|write|modify))? (?:any(?:thing| files?| code)|files?|code)(?=[ \t*_]*(?:$|[\n.;)]))/iu;
const READ_AGENTS: Json = ["Explore", "explorer", "research", "fleet-scoped-reader", "claude-code-guide", "statusline-setup"];
const NOT_A_PATH: readonly string[] = ["none", "nothing", "n/a", "na", "-"];
const BRIEF_MAX = 65536;
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const QUOTES = /^[`'"]+|[`'"]+$/g;

function dict(value: Json | undefined): Map | null {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value) ? (value as Map) : null;
}

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function strip(text: string): string {
  return text.replace(PY_STRIP, "");
}

function pyFloatText(n: number): string {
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
  const map = dict(value);
  if (map !== null) return "{" + Object.keys(map).map((k) => pyReprText(k) + ": " + pyRepr(map[k])).join(", ") + "}";
  return pyStr(value);
}

/** Python's str() of a JSON value. */
function pyStr(value: Json | undefined): string {
  if (value === undefined || value === null) return "None";
  if (typeof value === "string") return value;
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloatText(value);
  return pyRepr(value);
}

/** `str(x or "")`. */
function said(value: Json | undefined): string {
  return truthy(value) ? pyStr(value) : "";
}

/** `x in container`: a substring of a str, an item of a list, a key of a dict. */
function within(x: string, container: Json): boolean {
  if (typeof container === "string") return container.includes(x);
  if (Array.isArray(container)) return container.some((item) => item === x);
  const map = dict(container);
  if (map !== null) return Object.prototype.hasOwnProperty.call(map, x);
  throw new TypeError("argument of type is not iterable");
}

/** settings.or_default: the setting, or `fallback` where it reads null. */
function setting(host: Host, key: string, fallback: Json): Json {
  const value = host.fact("setting", key);
  return value === null ? fallback : value;
}

function codePoints(text: string, end: number): string {
  return Array.from(text).slice(0, end).join("");
}

function briefText(start: Json): string {
  const out: string[] = [];
  const todo: Json[] = [start];
  let size = 0;
  while (todo.length > 0 && size < BRIEF_MAX) {
    const v = todo.pop() as Json;
    if (typeof v === "string") {
      out.push(v);
      size += Array.from(v).length;
    } else if (Array.isArray(v)) {
      todo.push(...[...v].reverse());
    } else {
      const map = dict(v);
      if (map !== null) todo.push(...Object.keys(map).map((k) => map[k]).reverse());
    }
  }
  return codePoints(out.join("\n"), BRIEF_MAX);
}

function changedPath(tail: string): string | null {
  const m = CHANGES.exec(strip(tail).replace(QUOTES, ""));
  if (!m) return null;
  const path = m[1].replace(/^[`'",;]+|[`'",;]+$/g, "");
  if (path.startsWith("<") || NOT_A_PATH.includes(path.toLowerCase()) || !/[/.:]/.test(path)) return null;
  return path;
}

function layerAnswer(host: Host, text: string, broken: Json): string | null {
  const floor = host.fact("stack.layer_index", broken);
  LAYER_LINE.lastIndex = 0;
  for (const m of text.matchAll(LAYER_LINE)) {
    const answer = strip(strip(m[1]).replace(QUOTES, ""));
    const bar = answer.indexOf("|");
    const head = bar < 0 ? answer : answer.slice(0, bar);
    const tail = bar < 0 ? "" : answer.slice(bar + 1);
    if (!strip(head) || strip(head).startsWith("<")) continue;
    const named = host.fact("stack.named_layers", head);
    if (named.length === 0) continue;
    const lowest = Math.min(...named.map((n) => host.fact("stack.layer_index", n)));
    if (lowest <= floor || changedPath(tail)) return codePoints(answer, 120);
  }
  return null;
}

/** What the stack read answers, as `got`: the lowest broken layer, or none to hold on. */
function lowestBroken(host: Host): Map | null {
  const board = host.fact("stack.board");
  if (board !== null && "raised" in board) return null;
  let got: StackRead | null = board;
  if (got === null) {
    const wait = 0.005;
    got = host.fact("stack.current", wait);
    if (got !== null && "raised" in got) return null;
  }
  if (got === null || got.lowest === null) return null;
  const lowest = dict(got.lowest);
  if (lowest === null) throw new TypeError("the lowest broken layer is not a dict");
  return lowest;
}

function stackCheck(host: Host, seat: string | null): [Verdict | null, string | null] {
  if (seat) {
    const seats = setting(host, "stack.hold_seats", []);
    if (truthy(seats) && !within(seat, seats)) return [null, null];
  }
  const lowest = lowestBroken(host);
  if (lowest === null) return [null, null];
  const phrase = host.fact("stack.phrase", lowest);
  const input = dict(host.fact("payload", "tool_input")) ?? {};
  if (!Object.prototype.hasOwnProperty.call(lowest, "layer")) throw new Error("KeyError: 'layer'");
  const layer = lowest["layer"];
  const answer = layerAnswer(host, briefText(input), layer);
  if (answer) return [null, "[fleet stack] " + phrase + ". This spawn states LAYER: " + answer + "."];
  const n = host.fact("stack.layer_index", layer) + 1;
  if (!truthy(setting(host, "stack.hold_spawns", true))) {
    return [null, "[fleet stack] " + phrase + ". Everything above layer " + n + " rests on it (setting stack.hold_spawns is off)."];
  }
  const kind = said(input["subagent_type"]);
  const readAgents = READ_AGENTS;
  if (within(kind, readAgents) || READS_ONLY.test(briefText(input))) {
    return [null, "[fleet stack] " + phrase + ". This spawn is read-only (" + (within(kind, readAgents) ? "kind " + kind : "its brief says so") + "), so it is not held: a read or a search " +
      "changes nothing that exists. Work that changes something still owes `LAYER: <the layer this work is in: hub, fab, land, live, " +
      "routes, tokens, comms, memory, esteem or work> | changes: <existing path this work changes or deletes>`."];
  }
  const line: MissingLine = {
    check: "stack-hold",
    paste: "LAYER: <the layer this work is in: hub, fab, land, live, routes, tokens, comms, memory, esteem or work> | changes: <existing path this work changes or deletes>",
    why: "HELD: " + phrase + " (layer " + n + "; the work above it rests on it, fleet q stack). Name the existing path this " +
      "work changes or deletes. Work that touches nothing that exists is a second system beside the first; say which " +
      "organ it belongs in. A helper that only reads starts as kind explorer, or its line ends `| changes: none, read-only`, and is not held.",
  };
  return [{ kind: "missing", lines: [line], also: [], switches: ["stack.hold_spawns", "stack.hold_seats"], name: "stack-hold" }, null];
}

function sayTheLine(reading: Map): boolean {
  const running = dict(reading["running"]);
  const count = running !== null ? running["count"] : null;
  const limit = reading["limit"];
  const limitWhy = reading["limit_why"];
  const wall = reading["wall"];
  // Reading UNKNOWN: count did not read, or the limit is UNKNOWN (limit_why set).
  if (count === null || count === undefined) return true;
  if (limitWhy !== null && limitWhy !== undefined) return true;
  // Pool at its wall.
  if (truthy(wall)) return true;
  // No limit (Uncapped): no cap to take the last place of or pass; healthy.
  if (limit === null || limit === undefined) return false;
  // Spawn takes the last place or passes the limit.
  return (count as number) + 1 >= (limit as number);
}

export function judge(_facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  const seat = of.seat;
  const [hold, note] = stackCheck(host, seat);
  if (hold !== null) return hold;
  if (!seat) return note ? { kind: "note", text: note } : ABSTAIN;
  const reading = dict(host.fact("capacity.read", seat));
  if (reading === null) throw new TypeError("the capacity reading is not a dict");
  const lanes = host.fact("lane.spawn_lines", seat);
  if (sayTheLine(reading)) {
    const text = host.fact("capacity.line", reading);
    return {
      kind: "note",
      text: text + (note ? "\n" + note : "") + lanes.map((x) => "\n" + x).join(""),
    };
  }
  // Capacity line not said: still carry the stack hint and lane spawn lines when present.
  const parts: string[] = [];
  if (note) parts.push(note);
  parts.push(...lanes);
  if (parts.length === 0) return ABSTAIN;
  return { kind: "note", text: parts.join("\n") };
}
