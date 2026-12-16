// fleetd/hooks/rungs/fable_spawn.py as a hosted rule: a spawn that NAMES the Fable model is refused while
// `capacity.fable_lanes_allowed` is false.
//
// Ported by hand, line for line: the whole decision is the rung's own (the model field, the Workflow script's option
// lexer, the structural walk of `args`). Its one read of the world is the setting, which `usageread._fable_allowed` reads
// as `setting(...) is True`; the payload fields are `payload` facts, asked where Python reads them.
//
// Python's semantics travel with the rule: indexes and slices are code points (the lexer walks `points`), `str.strip()`
// and `str.isspace()` are Python's whitespace set, `str.casefold()` is `toLowerCase` (a model
// that `_MODEL_NAME` admits is ASCII, and only an admitted one is refused, so no fold past ASCII can change a verdict), and `json.loads` reads `NaN` and `Infinity` (JS
// `JSON.parse` refuses them; here they read as null, which names no model either way).
//
// A RESIDUAL OF THE HOST, not of the rule: `_in_container` walks a dict in the payload's own key order, and every object
// the host hands a rule is key-sorted (fleetd-core's JsonMap is a BTreeMap).
// Where one container holds two Fable models, the rule may name the other one in its refusal; it refuses either way.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "fable-spawn",
  events: ["PreToolUse:Agent", "PreToolUse:Task", "PreToolUse:Workflow"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:tool_input", "payload:tool_name", "setting:capacity.fable_lanes_allowed", "payload:agent_id",
    "payload:transcript_path", "transcript.model",
    "setting:capacity.fable_reasoned_spawns_per_day", "setting:capacity.fable_reason_min_chars", "friction.bypass_prefix",
    "friction.passes", "payload:tool_use_id", "payload:session_id"],
  effects: ["friction_record"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const SPAWNS: readonly string[] = ["Agent", "Task", "Workflow"];
/** `INHERITS`: the spawns whose call may leave the model to the spawning session. */
const INHERITS: readonly string[] = ["Agent", "Task"];
const INHERIT = "inherit";
/** `TAIL_BYTES`: how much of the spawning session's transcript the `transcript.model` fact reads. */
const TAIL_BYTES = 1 << 20;
/** The reasoned door: `_FABLE_LINE` (rungs/_brief.py `line("FABLE")`), its two settings, its friction row, its window. */
const FABLE_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?FABLE`?[ \t]*:[ \t]*([^\n]*)/iu;
const PER_DAY = "capacity.fable_reasoned_spawns_per_day";
const MIN_CHARS = "capacity.fable_reason_min_chars";
const GUARD = "fable-spawn";
const PASS_REASON = "fable-reasoned";
const WINDOW_S = 86400;

const SUFFIX = /\[[^\]]*\]$/u;
const FABLE = /(?:^|[^a-z])fable(?:[^a-z]|$)/u;
const ANY_FABLE = /fable/i;
const MODEL_NAME = /[A-Za-z0-9][A-Za-z0-9._:/@+\[\]-]{0,63}$/;
/** `_MODEL_NAME.match`: anchored at the start. */
const MODEL_NAME_AT = new RegExp(MODEL_NAME.source, "y");
const SCAN_MAX = 262144;
const QUOTES = "'\"`";
const IDENT = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_$";
const MODEL = "model";

/** Python's str.isspace() set. */
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const PY_SPACE = new RegExp("^" + PY_BLANK + "$");

function strip(text: string): string {
  return text.replace(PY_STRIP, "");
}

/** The code points of `text`, as Python's str indexes it. */
function points(text: string): string[] {
  return Array.from(text);
}

function key(model: string): string {
  return strip(model).replace(SUFFIX, "").toLowerCase();
}

function namesFable(value: string): boolean {
  return FABLE.test(key(value));
}

function isModelName(value: string): boolean {
  MODEL_NAME_AT.lastIndex = 0;
  return MODEL_NAME_AT.test(strip(value));
}

function pastString(text: readonly string[], at: number): number | null {
  const quote = text[at];
  const n = text.length;
  let i = at + 1;
  while (i < n) {
    const ch = text[i];
    if (ch === "\\") {
      i += 2;
      continue;
    }
    if (ch === quote) return i + 1;
    i += 1;
  }
  return null;
}

function space(text: readonly string[], at: number): number {
  while (at < text.length && PY_SPACE.test(text[at])) at += 1;
  return at;
}

function value(text: readonly string[], at: number): string | null {
  const j = space(text, at);
  if (j >= text.length || !QUOTES.includes(text[j])) return null;
  const end = pastString(text, j);
  return end === null ? null : text.slice(j + 1, end - 1).join("");
}

function modelValues(text: readonly string[]): string[] {
  const out: string[] = [];
  const n = text.length;
  let i = 0;
  while (i < n) {
    const ch = text[i];
    if (QUOTES.includes(ch)) {
      const end = pastString(text, i);
      if (end === null) return out;
      const name = text.slice(i + 1, end - 1).join("");
      const j = space(text, end);
      if (j < n && text[j] === ":" && strip(name).toLowerCase() === MODEL) {
        const found = value(text, j + 1);
        if (found !== null) out.push(found);
      }
      i = end;
      continue;
    }
    if (ch === "/" && i + 1 < n && (text[i + 1] === "/" || text[i + 1] === "*")) {
      if (text[i + 1] === "/") {
        const newline = text.indexOf("\n", i);
        i = newline < 0 ? n : newline + 1;
      } else {
        let close = -1;
        for (let k = i + 2; k + 1 < n; k++) {
          if (text[k] === "*" && text[k + 1] === "/") {
            close = k;
            break;
          }
        }
        i = close < 0 ? n : close + 2;
      }
      continue;
    }
    if ((ch === "m" || ch === "M") && text.slice(i, i + 5).join("").toLowerCase() === MODEL &&
        (i === 0 || !IDENT.includes(text[i - 1]))) {
      const after = i + 5;
      if (after >= n || !IDENT.includes(text[after])) {
        const j = space(text, after);
        if (j < n && text[j] === ":") {
          const found = value(text, j + 1);
          if (found !== null) out.push(found);
          i = j + 1;
          continue;
        }
      }
    }
    i += 1;
  }
  return out;
}

function inContainer(start: Json): string | null {
  const todo: Json[] = [start];
  let seen = 0;
  while (todo.length > 0 && seen < SCAN_MAX) {
    const item = todo.pop() as Json;
    seen += 1;
    if (Array.isArray(item)) {
      for (const v of item) todo.push(v);
    } else if (item !== null && typeof item === "object") {
      for (const k of Object.keys(item)) {
        const v = (item as { readonly [key: string]: Json })[k];
        if (k === "model" && typeof v === "string" && namesFable(v) && isModelName(v)) return strip(v);
        todo.push(v);
      }
    }
  }
  return null;
}

/** Python's json.loads, or undefined where it raises ValueError. `NaN`, `Infinity` and `-Infinity` outside a string read
 * as null: a number names no model, whatever number it is. */
function loads(text: string): Json | undefined {
  let out = "";
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (ch === '"') {
      let j = i + 1;
      while (j < text.length && text[j] !== '"') j += text[j] === "\\" ? 2 : 1;
      out += text.slice(i, j + 1);
      i = j + 1;
      continue;
    }
    const word = /^(?:-?Infinity|NaN)/.exec(text.slice(i, i + 9));
    if (word) {
      out += "null";
      i += word[0].length;
      continue;
    }
    out += ch;
    i += 1;
  }
  try {
    return JSON.parse(out) as Json;
  } catch {
    return undefined;
  }
}

function fableIn(found: Json, how: string): string | null {
  if (how !== "script") {
    let walked: Json = found;
    if (typeof found === "string") {
      const parsed = loads(found);
      if (parsed === undefined) return null;
      walked = parsed;
    }
    return inContainer(walked);
  }
  if (typeof found !== "string") return null;
  const head = points(found).slice(0, SCAN_MAX);
  const text = head.join("");
  if (!ANY_FABLE.test(text)) return null;
  for (const model of modelValues(head)) {
    if (namesFable(model) && isModelName(model)) return strip(model);
  }
  return null;
}

function asked(host: Host): readonly [string, string] | null {
  const input = host.fact("payload", "tool_input");
  if (input === null || typeof input !== "object" || Array.isArray(input)) return null;
  const fields = input as { readonly [key: string]: Json };
  const field = fields["model"];
  if (typeof field === "string" && namesFable(field) && isModelName(field)) return ["model", strip(field)];
  if (host.fact("payload", "tool_name") !== "Workflow") return null;
  for (const how of ["script", "args"]) {
    const found = fableIn(fields[how] ?? null, how);
    if (found !== null) return [how, found];
  }
  return null;
}

/** Python's `%r` of a model `_MODEL_NAME` admitted: printable ASCII with no quote or backslash, so it is single-quoted. */
function repr(model: string): string {
  return "'" + model + "'";
}

function refusal(tool: Json, how: string, model: string): string {
  const where = how === "model" ? "its " + how : "the model literal `model: '" + model + "'` in its " + how;
  return (
    "this " + String(tool) + " spawn asks for the Fable model " + repr(model) + " (" + where + "), and " +
    "capacity.fable_lanes_allowed is false on this host, so no Fable lane runs here: the spawn is refused, not only the " +
    "advice. Name opus, sonnet or haiku, or have the owner run `fleet settings set capacity.fable_lanes_allowed true " +
    "--because <why>`."
  );
}

/** `names_none`: no `model`, a blank one, or `inherit`. */
function namesNone(fields: { readonly [key: string]: Json }): boolean {
  const field = fields["model"];
  return field === undefined || field === null || (typeof field === "string" && (key(field) === "" || key(field) === INHERIT));
}

/** `spawner_model`: [model, why], the model a spawn that names none would inherit; [null, why] when the named transcript
 * yields none (UNKNOWN, one note); [null, null] when there is no session here to read, a subagent's spawn or a payload
 * naming no transcript (silent). */
function spawnerModel(host: Host): readonly [string | null, string | null] {
  const agent = host.fact("payload", "agent_id");
  if (agent !== null && agent !== false && agent !== "" && agent !== 0) return [null, null];
  const path = host.fact("payload", "transcript_path");
  if (typeof path !== "string" || path === "") return [null, null];
  const read = host.fact("transcript.model", { path, scan_bytes: TAIL_BYTES });
  return [read.model, read.why];
}

/** `_left`: how the call left its model to the session, in the refusal's words. */
function left(fields: { readonly [key: string]: Json }): string {
  const field = fields["model"];
  return field === undefined || field === null || (typeof field === "string" && key(field) === "")
    ? "names no model" : "names model 'inherit'";
}

function inheritedRefusal(tool: Json, how: string, model: string): string {
  return (
    "this " + String(tool) + " spawn " + how + ", so it runs this session's own model " + repr(model) + ", and " +
    "capacity.fable_lanes_allowed is false on this host, so no Fable lane runs here: the spawn is refused. Send the same " +
    "spawn again with model \"opus\" (or \"sonnet\" for checked mechanical work), or have the owner run `fleet " +
    "settings set capacity.fable_lanes_allowed true --because <why>`."
  );
}

function unknownNote(tool: Json, how: string, why: string | null): string {
  return (
    "fable-spawn: this " + String(tool) + " spawn " + how + ", so it runs this session's own model, which is UNKNOWN " +
    "here (" + String(why) + "); capacity.fable_lanes_allowed is false, so name model \"opus\" (or \"sonnet\") to be " +
    "sure it is not Fable."
  );
}

/** `_whole`: a count setting as a whole number at least 0; anything else is 0, the door shut. */
function whole(value: Json): number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : 0;
}

/** `stated_reason`: the first `FABLE:` line's value, stripped, or null. */
function statedReason(fields: { readonly [key: string]: Json }): string | null {
  const said = ["description", "prompt"].map((k) => (typeof fields[k] === "string" ? fields[k] as string : ""));
  const found = FABLE_LINE.exec(said[0] + "\n" + said[1]);
  return found === null ? null : strip(found[1]);
}

function door(perDay: number, least: number): string {
  return (
    "A deliberate Fable spawn passes with one brief line `FABLE: <why this needs Fable and not Opus>` of at least " +
    String(least) + " characters, " + String(perDay) + " a day on this host (capacity.fable_reasoned_spawns_per_day)."
  );
}

function shortRefusal(tool: Json, model: string, chars: number, perDay: number, least: number): string {
  return (
    "this " + String(tool) + " spawn asks for the Fable model " + repr(model) + " and its FABLE: line gives " + String(chars) +
    " characters of reason, fewer than capacity.fable_reason_min_chars (" + String(least) + "): say why this work needs " +
    "Fable and not Opus, or name opus. " + door(perDay, least)
  );
}

function spentRefusal(tool: Json, model: string, count: number, perDay: number): string {
  return (
    "this " + String(tool) + " spawn asks for the Fable model " + repr(model) + " with a FABLE: reason, but " + String(count) +
    " reasoned Fable spawns already ran on this host in the last 24 hours, the bound capacity.fable_reasoned_spawns_per_day (" +
    String(perDay) + "): name opus, or have the owner run `fleet settings set capacity.fable_lanes_allowed true --because " +
    "<why>`."
  );
}

function unreadRefusal(tool: Json, model: string, why: string | null, perDay: number): string {
  return (
    "this " + String(tool) + " spawn asks for the Fable model " + repr(model) + " with a FABLE: reason, but the count of " +
    "reasoned Fable spawns in the last 24 hours did not read (" + String(why) + "), so the bound " +
    "capacity.fable_reasoned_spawns_per_day (" + String(perDay) + ") cannot be held: name opus, or have the owner run " +
    "`fleet settings set capacity.fable_lanes_allowed true --because <why>`."
  );
}

function passedNote(tool: Json, model: string, count: number, perDay: number): string {
  return (
    "fable-spawn: this " + String(tool) + " spawn runs the Fable model " + repr(model) + " on its FABLE: reason, reasoned " +
    "Fable spawn " + String(count) + " of " + String(perDay) + " on this host in the last 24 hours " +
    "(capacity.fable_reasoned_spawns_per_day); the pass is a friction ledger row (`fleet friction`)."
  );
}

/** `reasoned`: a spawn that NAMES Fable while the switch is off gets the switch's refusal, or the reasoned pass. */
function reasoned(host: Host, tool: Json, model: string, named: string): Verdict {
  const perDay = whole(host.fact("setting", PER_DAY));
  if (perDay === 0) return { kind: "refuse", reason: named };
  const least = Math.max(1, whole(host.fact("setting", MIN_CHARS)));
  const input = host.fact("payload", "tool_input");
  const fields = input !== null && typeof input === "object" && !Array.isArray(input)
    ? input as { readonly [key: string]: Json } : null;
  const why = fields === null ? null : statedReason(fields);
  if (why === null) return { kind: "refuse", reason: named + " " + door(perDay, least) };
  const chars = Array.from(why).length;
  if (chars < least) return { kind: "refuse", reason: shortRefusal(tool, model, chars, perDay, least) };
  const reason = host.fact("friction.bypass_prefix") + PASS_REASON;
  const read = host.fact("friction.passes", { guard: GUARD, reason, window_s: WINDOW_S });
  if (read.count === null) return { kind: "refuse", reason: unreadRefusal(tool, model, read.why, perDay) };
  if (read.count >= perDay) return { kind: "refuse", reason: spentRefusal(tool, model, read.count, perDay) };
  const facts: { [key: string]: Json } = { model };
  const use = host.fact("payload", "tool_use_id");
  if (typeof use === "string" && use !== "") facts["tool_use"] = use;
  const session = host.fact("payload", "session_id");
  return {
    kind: "note",
    text: passedNote(tool, model, read.count + 1, perDay),
    effects: [{ op: "friction_record", args: { guard: GUARD, reason, session: typeof session === "string" ? session : null, facts } }],
  };
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.tool === null || !SPAWNS.includes(facts.tool)) return ABSTAIN;
  const found = asked(host);
  let fields: { readonly [key: string]: Json } | null = null;
  if (found === null) {
    // `fable_spawn`'s inherited branch: an Agent or Task call that leaves its model to the spawning session.
    const input = host.fact("payload", "tool_input");
    if (!INHERITS.includes(facts.tool) || input === null || typeof input !== "object" || Array.isArray(input)) return ABSTAIN;
    fields = input as { readonly [key: string]: Json };
    if (!namesNone(fields)) return ABSTAIN;
  }
  if (host.fact("setting", "capacity.fable_lanes_allowed") === true) return ABSTAIN;
  const tool = host.fact("payload", "tool_name");
  if (found !== null) return reasoned(host, tool, found[1], refusal(tool, found[0], found[1]));
  if (fields === null) return ABSTAIN;
  const [model, why] = spawnerModel(host);
  if (model === null) return why === null || why === "" ? ABSTAIN : { kind: "note", text: unknownNote(tool, left(fields), why) };
  if (namesFable(model) && isModelName(model)) return { kind: "refuse", reason: inheritedRefusal(tool, left(fields), model) };
  return ABSTAIN;
}
