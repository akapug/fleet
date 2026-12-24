// Ported by hand, line for line: `stack_check` and `layer_answer` (with `_changed_path` and `brief_text`), `pair_steer`
// (with `_named_partners`, `_same_project`, and the roster's build roles), `spawn_refusal` (with `_count`; its family
// against its budget is the reading's own `family_lanes`), and the note's join. Settings are read as
// `settings.or_default` reads them (a null is the named default). The world is asked as facts: the seat (`seat.of`), the
// stack's verdict (`stack.board`, the sensors' board through `stack.from_board`, then `stack.current` under the kernel's
// lock), the layer table (`stack.layer_index`, `stack.named_layers`), the broken layer's phrase (`stack.phrase`), the
// capacity reading and its line (`capacity.read`, `capacity.line`), the seat's record (`capacity.seat_record`, for its project),
// the project of the spawn's directory (`registry.cwd_project`), the project's authored roster (`team.roles`) and the
// lane ledger's spawn lines (`lane.spawn_lines`).
//
// Python's `re` travels with the rule: a read word is matched between Unicode word boundaries, as `\b%s\b` built
// from it is. A residual of the host: `brief_text` walks the spawn's input in the payload's own key order, and
// every object the host hands a rule is key-sorted (fleetd-core's JsonMap is a BTreeMap). For `{prompt: "LAYER:
// hub", description: "LAYER: fab"}` Python quotes `hub` and the sorted order puts `fab` first here; a passing line
// passes either way, so only the quoted line can differ. A residual: a seat name is case-folded with `toLowerCase`
// and the full foldings that produce an ASCII letter, so two names Python's `str.casefold()` makes equal through
// another full folding read as two names here.
import type { Facts, Host, Json, MissingLine, RungDescriptor, StackRead, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "capacity-note",
  events: ["PreToolUse:Agent", "PreToolUse:Task", "PreToolUse:Workflow"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "seat.of", "setting:stack.hold_seats", "setting:stack.hold_reads_board", "setting:inject.state_wait_ms",
    "setting:stack.hold_spawns", "stack.board", "stack.current", "stack.phrase", "stack.layer_index", "stack.named_layers",
    "payload:tool_input", "payload:cwd", "capacity.read", "capacity.line", "setting:capacity.pair_steer",
    "setting:capacity.pair_read_agents", "setting:capacity.pair_read_words", "setting:capacity.pair_families",
    "setting:capacity.pair_partners", "setting:capacity.pair_same_project", "capacity.seat_record", "registry.cwd_project",
    "team.roles", "setting:lane_ledger.spawn_note", "lane.spawn_lines", "setting:capacity.spawn_guard",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
type Map = { readonly [key: string]: Json };
const BUILD_ROLES: readonly string[] = ["lead", "builder"];
const LAYER_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?LAYER`?[ \t]*:[ \t]*([^\n]*)/giu;
const CHANGES = /^changes[ \t]*:[ \t]*([^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+)/iu;
/** The helper kinds that can change nothing. */
const READ_KINDS: readonly string[] = ["explorer", "Explore", "research"];
/** A brief that says, on a line's own start or as its whole clause, that the work only reads: such a spawn changes nothing, so
 *  a broken layer below holds nothing of it whatever kind the harness names (a Codex spawn has no `explorer`). */
const READS_ONLY = /\bchanges[ \t]*:[ \t]*(?:none|nothing)[ \t]*[,;(:-]?[ \t]*(?:strictly )?read[- ]only\b|(?:^|[\n.;:(|])[ \t*_-]*(?:this (?:is|work is) (?:a )?)?(?:strictly )?read[- ]only(?=[ \t*_]*(?:$|[\n.:;)|]|,? *(?:and )?(?:no|do not|don't|never)\b| +(?:work|task|audit|census|count|review|research|investigation|sweep|survey|trace|search|look|check)\b))|(?:^|[\n.;:(])[ \t*_-]*(?:do not|don't|never) (?:edit|change|write|modify)(?: or (?:edit|change|write|modify))? (?:any(?:thing| files?| code)|files?|code)(?=[ \t*_]*(?:$|[\n.;)]))/iu;
const NOT_A_PATH: readonly string[] = ["none", "nothing", "n/a", "na", "-"];
const BRIEF_MAX = 65536;
const SPAWN_LINE = new RegExp("(?<![^\\n])[ \\t]*(?:[-*][ \\t]+)?`?SPAWN`?[ \\t]*:[ \\t]*[^" +
  "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]", "iu");
const MELD_ROOM = /(?<![\p{L}\p{N}_])meld-[a-z0-9][a-z0-9-]*/u;
const W = "[\\p{L}\\p{N}_]";
const BOUNDARY = "(?:(?<=" + W + ")(?!" + W + ")|(?<!" + W + ")(?=" + W + "))";
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const QUOTES = /^[`'"]+|[`'"]+$/g;
/** The full case foldings (CaseFolding.txt F) whose answer holds an ASCII letter, keyed by the lowercased character. */
const FOLD: { readonly [ch: string]: string } = {
  "\u00df": "ss", "\u0149": "\u02bcn", "\u017f": "s", "\u01f0": "j\u030c", "\u1e96": "h\u0331", "\u1e97": "t\u0308",
  "\u1e98": "w\u030a", "\u1e99": "y\u030a", "\u1e9a": "a\u02be", "\ufb00": "ff", "\ufb01": "fi", "\ufb02": "fl",
  "\ufb03": "ffi", "\ufb04": "ffl", "\ufb05": "st", "\ufb06": "st",
};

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

function casefold(text: string): string {
  let out = "";
  for (const ch of text.toLowerCase()) out += FOLD[ch] ?? ch;
  return out;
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

/** `for x in value`: a str's characters, a list's items, a dict's keys; anything else raises. */
function each(value: Json): Json[] {
  if (typeof value === "string") return Array.from(value);
  if (Array.isArray(value)) return [...value];
  const map = dict(value);
  if (map !== null) return Object.keys(map);
  throw new TypeError("object is not iterable");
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

/** Python's float() of a setting value; anything it cannot read raises. */
function pyFloat(value: Json): number {
  if (typeof value === "number") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const text = strip(value).replace(/_/g, "");
    if (/^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$/.test(text)) return Number(text);
  }
  throw new TypeError("could not convert to float: " + JSON.stringify(value));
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
  const board = truthy(setting(host, "stack.hold_reads_board", true)) ? host.fact("stack.board") : null;
  if (board !== null && "raised" in board) return null;
  let got: StackRead | null = board;
  if (got === null) {
    let wait: number;
    try {
      wait = pyFloat(setting(host, "inject.state_wait_ms", 5)) / 1000.0;
    } catch {
      return null;
    }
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
  // A read or a search changes nothing that exists, so the hold is one hint there (Python class_brief.READ_ONLY_TYPES), never a refusal: a helper that only reads starts as kind explorer and is not held.
  const kind = said(input["subagent_type"]);
  if (READ_KINDS.includes(kind) || READS_ONLY.test(briefText(input))) {
    return [null, "[fleet stack] " + phrase + ". This spawn is read-only (" + (READ_KINDS.includes(kind) ? "kind " + kind : "its brief says so") + "), so it is not held: a read or a search " +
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

function namedPartners(host: Host, seat: string | null): Set<string> {
  const words = setting(host, "capacity.pair_partners", []);
  for (const word of truthy(words) ? each(words) : []) {
    const text = pyStr(word);
    const at = text.indexOf("=");
    const who = at < 0 ? text : text.slice(0, at);
    const names = at < 0 ? "" : text.slice(at + 1);
    if (seat && who === seat) return new Set(names.split("+").filter((n) => n !== ""));
  }
  return new Set();
}

function seatProject(host: Host, seat: string | null): string | null {
  if (seat === null) return null;
  const record = host.fact("capacity.seat_record", seat);
  const map = truthy(record) ? dict(record) : {};
  if (map === null) return null;
  const project = map["project"];
  return typeof project === "string" && project ? project : null;
}

function cwdProject(host: Host): string | null {
  return host.fact("registry.cwd_project", host.fact("payload", "cwd"));
}

function teamRoles(host: Host, project: Json): { [seat: string]: string } | null {
  if (!truthy(project)) return null;
  return host.fact("team.roles", project);
}

function pairSteer(host: Host, reading: Map, seat: string | null): string | null {
  if (!truthy(setting(host, "capacity.pair_steer", true))) return null;
  const input = dict(host.fact("payload", "tool_input")) ?? {};
  const kind = said(input["subagent_type"]);
  if (within(kind, setting(host, "capacity.pair_read_agents", ["Explore", "claude-code-guide", "statusline-setup"]))) return null;
  const head = (said(input["description"]) + " " + codePoints(said(input["prompt"]), 160)).toLowerCase();
  const reads = setting(host, "capacity.pair_read_words", ["read", "review", "audit", "explore", "research", "survey",
    "investigate", "summarize", "summarise", "diagnose", "look up"]);
  for (const w of each(reads)) {
    // re.escape: a JS `/u` pattern refuses `\-` and every other escape of a character that is not syntax, so only the
    // syntax characters are escaped.
    const word = pyStr(w).replace(/[\\^$.*+?()[\]{}|\/]/g, "\\$&");
    if (new RegExp(BOUNDARY + word + BOUNDARY, "u").test(head)) return null;
  }
  const brief = (said(input["description"]) + " " + said(input["prompt"])).toLowerCase();
  if (MELD_ROOM.test(brief)) return null;
  const families = each(setting(host, "capacity.pair_families", ["codex"])).map((f) => pyStr(f).toLowerCase());
  const room = dict(reading["seats_room"] ?? null);
  const listed = truthy(room) && room !== null ? room["seats"] : null;
  const seats: Map[] = (truthy(listed) ? each(listed as Json) : []).map((s) => {
    const row = dict(s);
    if (row === null) throw new TypeError("a seat row is not a dict");
    return row;
  });
  const ownRow = seats.find((s) => seat && s["name"] === seat);
  const own = ownRow === undefined ? null : (ownRow["project"] ?? null);
  const project: Json = seatProject(host, seat) || cwdProject(host) || own;
  const team = teamRoles(host, project);
  let partners: Map[];
  if (team !== null) {
    const builds = new Set(Object.keys(team).filter((name) => BUILD_ROLES.includes(team[name])));
    builds.delete(casefold(seat ?? ""));
    partners = seats.filter((s) => builds.has(casefold(said(s["name"]))));
  } else {
    partners = seats.filter((s) => families.some((f) => (said(s["family"]) || said(s["name"])).toLowerCase().includes(f)));
    const named = namedPartners(host, seat);
    if (named.size > 0) {
      partners = seats.filter((s) => typeof s["name"] === "string" && named.has(s["name"]));
    } else if (truthy(setting(host, "capacity.pair_same_project", true))) {
      partners = partners.filter((s) => truthy(own) && (s["project"] === own || said(s["name"]).startsWith(pyStr(own) + "-")));
    }
  }
  if (partners.some((s) => truthy(s["name"]) && brief.includes(said(s["name"]).toLowerCase()))) return null;
  const free = partners.filter((s) => (truthy(s["room"]) ? (s["room"] as number) : 0) > 0);
  if (free.length === 0) return null;
  const names = free.slice(0, 3).map((s) => pyStr(s["name"]) + " x" + String(Math.trunc(s["room"] as number))).join(", ");
  const subject = team !== null ? (free.length === 1 ? "build seat has" : "build seats have")
    : families.join("/") + " " + (free.length === 1 ? "has" : "seats have");
  return "[fleet steer] a build spawn with no pair: your project's " + subject + " room (" + names + "). Name the partner " +
    "seat or the meld room in this brief and hand it the build half (`fab dispatch send <seat> <lane>`). Keep it " +
    "pair-less when it is a release, land or core-process fix you must see land now; the partner reads it after the land.";
}

/** `_count`: a room or lane count as a number, or 0 (a bool, a word or null is no room). */
function count(value: Json | undefined): number {
  return typeof value === "number" ? value : 0;
}

function spawnRefusal(host: Host, reading: Map, seat: string): string | null {
  if (!truthy(setting(host, "capacity.spawn_guard", true))) return null;
  const lanes = dict(reading["family_lanes"] ?? null) ?? {};
  const family = said(lanes["family"]).toLowerCase();
  const running = lanes["running"];
  const budget = lanes["budget"];
  // `type(x) is int`: a bool, a float or a null is no count.
  if (!family || !Number.isSafeInteger(running) || !Number.isSafeInteger(budget)) return null;
  if ((running as number) < (budget as number)) return null;
  // Over a mode's paced lanes under a spend override in force is no hold (teammate_note.ts states it).
  if (said(lanes["override"]) !== "") return null;
  const input = dict(host.fact("payload", "tool_input")) ?? {};
  if (SPAWN_LINE.test(said(input["description"]) + "\n" + said(input["prompt"]))) return null;
  const room = dict(reading["seats_room"] ?? null);
  const listed = truthy(room) && room !== null ? room["seats"] : null;
  const seats: Map[] = (truthy(listed) ? each(listed as Json) : []).map(dict).filter((s): s is Map => s !== null);
  const ownRow = seats.find((s) => s["name"] === seat);
  const project: Json = seatProject(host, seat) || cwdProject(host) || (ownRow === undefined ? null : (ownRow["project"] ?? null));
  if (!truthy(project)) return null;
  const free = seats.filter((s) => {
    const f = said(s["family_word"]).toLowerCase();
    return f !== "" && f !== family && count(s["room"]) > 0 && s["live"] === true &&
      (s["project"] === project || said(s["name"]).startsWith(pyStr(project) + "-"));
  });
  if (free.length === 0) return null;
  const first = free[0];
  return "[fleet note] this spawn is same-family while " + family + " is at " + String(running) + "/" + String(budget) +
    " lanes, and a seat of another family in this project has room: " + pyStr(first["name"]) + " (" +
    pyStr(first["family_word"]).toLowerCase() + " x" + String(Math.trunc(count(first["room"]))) + "). Next time, hand such work over:\n" +
    "    fleet chat dm " + pyStr(first["name"]) + " '[ACT] <the work, in one line>'\n" +
    "That seat returns by the same ask, so nothing new is opened. Work that needs " +
    "THIS seat's own context says so in one brief line starting `SPAWN: own-context | <why>`.";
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
  const text = host.fact("capacity.line", reading);
  const guardNote = spawnRefusal(host, reading, seat);
  if (guardNote !== null) return { kind: "note", text: guardNote + (text ? "\n" + text : "") };
  const steer = pairSteer(host, reading, seat);
  const lanes = truthy(setting(host, "lane_ledger.spawn_note", true)) ? host.fact("lane.spawn_lines", seat) : [];
  return {
    kind: "note",
    text: text + (steer ? "\n" + steer : "") + (note ? "\n" + note : "") + lanes.map((x) => "\n" + x).join(""),
  };
}
