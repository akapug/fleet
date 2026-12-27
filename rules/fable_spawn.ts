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
    "payload:transcript_path", "transcript.model", "seat.of", "seat.record", "seat.chat_name",
    "setting:capacity.fable_reasoned_spawns_per_day", "setting:capacity.fable_reason_min_chars", "friction.bypass_prefix",
    "friction.passes", "payload:tool_use_id", "payload:session_id", "setting:seat.helper_kind_models",
    "setting:seat.model_tier_models", "setting:seat.model_tiers", "setting:seat.helper_kind_model_wins",
    "env:FLEET_MODEL_BACKEND", "env:ANTHROPIC_DEFAULT_OPUS_MODEL",
    "env:ANTHROPIC_DEFAULT_SONNET_MODEL", "env:ANTHROPIC_DEFAULT_HAIKU_MODEL", "env:ANTHROPIC_DEFAULT_FABLE_MODEL"],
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

const KINDS = "seat.helper_kind_models";
const TIERS = "seat.model_tier_models";
/** The tier words smallest first: the order a dearer model is judged by, the seat's own list and no rule of my own. */
const ORDER = "seat.model_tiers";
const WINS = "seat.helper_kind_model_wins";
/** The words the Agent tool's `model` takes, each with the variable that pins it. */
const PINS: readonly (readonly [string, string])[] = [
  ["opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"], ["sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"],
  ["haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"], ["fable", "ANTHROPIC_DEFAULT_FABLE_MODEL"],
];
/** The brief's own line, in capitals: a `kind:` inside quoted YAML is no answer. */
const KIND_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?KIND`?[ \t]*:[ \t]*([^\n]*)/u;

/** The brief's own line saying WHY this spawn wants a dearer model than its kind: `MODEL: <word> because <reason>`, the
 * reason at least `MODEL_WHY_MIN` characters. A `model:` inside quoted YAML is no answer, as `KIND` is not. */
const MODEL_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?MODEL`?[ \t]*:[ \t]*(\S+)[ \t]+because[ \t]+([^\n]+)/iu;
/** The fewest characters the reason must hold: the same door `capacity.fable_reason_min_chars` holds for Fable. */
const MODEL_WHY_MIN = 20;

/** `stated_model_why`: the brief's `MODEL: <word> because <reason>` line as [word, reason], or null. The word is the model
 * it names, stripped of its case and of any `[1m]` window suffix, as the spawn's own `model` field is read. */
function statedModelWhy(fields: { readonly [key: string]: Json }): readonly [string, string] | null {
  const prompt = fields["prompt"];
  if (typeof prompt !== "string") return null;
  const found = MODEL_LINE.exec(prompt);
  if (found === null) return null;
  const word = strip(found[1]).replace(SUFFIX, "").toLowerCase();
  const reason = strip(found[2]);
  return word === "" || reason === "" ? null : [word, reason];
}

/** The brief's stated kind as the setting spells it (`Long build | two days` is `long-build`), or null. The transcript fold
 * reads the same line the same way (rust/crates/fleetd-planner/src/agentcost.rs `stated_kind`). */
function statedKind(fields: { readonly [key: string]: Json }): string | null {
  const prompt = fields["prompt"];
  const found = typeof prompt === "string" ? KIND_LINE.exec(prompt) : null;
  if (found === null) return null;
  // The word ends where a separator ends it: `|`, `,`, `;` and `(`, and a full stop followed by a blank or the line's end, so
  // `KIND: build. CLASS: x` states build; a full stop inside a word (`v1.2`) is no separator.
  const word = strip(found[1].split(/[|,;(]|\.(?=[ \t]|$)/)[0]).replace(/^[`'"]+|[`'".]+$/g, "");
  return word === "" ? null : word.toLowerCase().replace(/[ \t_]+/g, "-");
}

/** True when `named` runs a model DEARER than `want` in `order` (the seat's own tier words, smallest first), judged by
 * the tier word each id holds as a whole word, as rust/crates/fleetd-seats/src/model.rs `tier` does. An id holding no
 * tier word is judged by nothing: no dearer, no cheaper, and it runs as asked. */
function dearerThan(named: string, want: string, order: readonly string[]): boolean {
  const at = (id: string): number => {
    const hay = key(id);
    let found = -1;
    for (let i = 0; i < order.length; i++) {
      const word = order[i];
      if (word === "" || !hay.includes(word)) continue;
      const before = hay[hay.indexOf(word) - 1] ?? "";
      const after = hay[hay.indexOf(word) + word.length] ?? "";
      const edge = (c: string) => c === "" || !/[a-z0-9]/i.test(c);
      if (edge(before) && edge(after)) found = i;
    }
    return found;
  };
  const a = at(named);
  const b = at(want);
  return a >= 0 && b >= 0 && a > b;
}

/** `<name>=<id>` words as pairs, the later word of a name standing; a word that does not read sets nothing. */
function pairs(value: Json): Map<string, string> {
  const out: Map<string, string> = new Map();
  for (const word of Array.isArray(value) ? value : []) {
    if (typeof word !== "string") continue;
    const at = word.indexOf("=");
    const [name, id] = [strip(word.slice(0, at)).toLowerCase(), key(word.slice(at + 1))];
    if (at > 0 && name !== "" && id !== "") out.set(name, id);
  }
  return out;
}

/** No model and no kind: nobody chose, so the spawner is told the words. No kind is guessed from the helper's type (a builder
 * may be building a guard). */
function unsaid(kinds: Map<string, string>): string {
  const by: Map<string, string[]> = new Map();
  for (const [kind, id] of kinds) by.set(id, [...(by.get(id) ?? []), kind]);
  return "fable-spawn: no model and no KIND: line, so this helper runs its default, as a rule Opus. One line in the brief, KIND: <word>, " +
    "chooses: " + [...by].map(([id, words]) => words.join(", ") + " run " + id).join("; ") + " (" + KINDS + ").";
}

const CLAUDE_WORDS: readonly string[] = ["claude", "anthropic", "opus", "sonnet", "haiku", "fable"];

function isObject(value: Json | undefined): value is { readonly [key: string]: Json } {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value);
}

function isClaudeWord(raw: Json | undefined): boolean {
  if (typeof raw !== "string") return false;
  const v = strip(raw).toLowerCase();
  if (v === "") return false;
  return CLAUDE_WORDS.some((w) => v === w || v.startsWith(w + "-") || v.startsWith(w + "_") || v.startsWith(w + "/"));
}

function isAgyTranscriptPath(path: string): boolean {
  const norm = path.replace(/\\/g, "/");
  if (norm.includes("/.system_generated/logs/")) return true;
  return /\/conversations\/[^/]+\.(?:db|pb)$/i.test(norm);
}

function resolveSeat(facts: Facts, host: Host): string | null {
  if (typeof facts.seat === "string" && strip(facts.seat) !== "") return strip(facts.seat);
  const of = host.fact("seat.of");
  if (isObject(of) && !("not_moved" in of) && typeof of["seat"] === "string" && strip(of["seat"]) !== "") {
    return strip(of["seat"]);
  }
  const cn = host.fact("seat.chat_name");
  return typeof cn === "string" && strip(cn) !== "" ? strip(cn) : null;
}

/** True when the spawning seat or transcript is proven non-Claude (Gemini/Antigravity, Codex, Qwen, DeepSeek, Grok,
 *  Devin, etc.), so inherited-model and helper-kind checks must not emit Claude-only advice telling the seat to name
 *  "opus"/"sonnet". */
function isNonClaudeSeat(facts: Facts, host: Host): boolean {
  const tp = host.fact("payload", "transcript_path");
  if (typeof tp === "string" && isAgyTranscriptPath(tp)) return true;
  const seat = resolveSeat(facts, host);
  if (seat === null) return false;
  const rec = host.fact("seat.record", seat);
  if (!isObject(rec) || "not_moved" in rec) return false;
  const fw = rec["family_word"];
  if (typeof fw === "string" && strip(fw) !== "") return !isClaudeWord(fw);
  const named = [rec["family"], rec["provider"], rec["model"], rec["upstream_model"], rec["harness"]]
    .filter((v): v is string => typeof v === "string" && strip(v) !== "");
  if (named.length === 0) return false;
  const isClaude = isClaudeWord(rec["family"]) || isClaudeWord(rec["provider"])
    || isClaudeWord(rec["model"]) || isClaudeWord(rec["upstream_model"])
    || (typeof rec["harness"] === "string" && strip(rec["harness"]).toLowerCase() === "claude-native");
  return !isClaude;
}

/** What the kind of work says of a spawn the Fable door let by. */
function helper(facts: Facts, host: Host, fields: { readonly [key: string]: Json }): Verdict {
  const kind = statedKind(fields);
  const field = fields["model"];
  const named = typeof field === "string" && !namesNone(fields) ? key(field) : null;
  const known = named !== null && (named.startsWith("claude-") || PINS.some(([word]) => word === named));
  const unnamed = namesNone(fields);
  if (kind === null && !known && !unnamed) return ABSTAIN;
  const kinds = pairs(host.fact("setting", KINDS));
  if (kinds.size === 0) return ABSTAIN;
  const backend = host.fact("env", "FLEET_MODEL_BACKEND");
  if (backend !== null && backend !== "" && backend !== "native") return ABSTAIN;
  if (isNonClaudeSeat(facts, host)) return ABSTAIN;
  if (kind === null && unnamed) return { kind: "note", text: unsaid(kinds) };
  const set = pairs(host.fact("setting", TIERS));
  const runs: Map<string, string> = new Map();
  for (const [word, name] of PINS) {
    const id = key(host.fact("env", name) ?? "") || set.get(word);
    if (id !== undefined) runs.set(word, id);
  }
  const order = (Array.isArray(host.fact("setting", ORDER)) ? host.fact("setting", ORDER) as Json[] : [])
    .filter((w): w is string => typeof w === "string").map((w) => strip(w).toLowerCase());
  const wins = host.fact("setting", WINS) !== false;
  const model = named === null ? null : runs.get(named) ?? (named.startsWith("claude-") ? named : null);
  const said: string[] = [];
  let ask: string | null = null;
  if (kind !== null) {
    const want = kinds.get(kind);
    if (want === undefined) {
      said.push("KIND '" + kind + "' is UNKNOWN to " + KINDS + " (it holds " + [...kinds.keys()].join(", ") + "), so it chooses no model.");
    } else if (model !== want) {
      const word = PINS.map(([w]) => w).find((w) => runs.get(w) === want);
      if (named !== null) {
        const why = statedModelWhy(fields);
        const dearer = dearerThan(named, want, order);
        // The brief's own line is the door: a reason of at least MODEL_WHY_MIN characters stands, and the spawn runs the
        // model it names. A line naming another model than the call names is no line for this call.
        const saidWhy = why !== null && why[1].length >= MODEL_WHY_MIN && why[0] === key(named);
        if (dearer && wins && !saidWhy) {
          ask = word ?? named;
          said.push("KIND " + kind + " runs " + want + " (" + KINDS + "): this spawn names " + repr(named) +
            ", which is dearer, so it now asks for model \"" + ask + "\". To run " + repr(named) + " anyway add a line: MODEL: " + named +
            " because <at least " + MODEL_WHY_MIN + " characters of why>.");
        } else {
          said.push("KIND " + kind + " is set to " + want + (word === undefined ? "" : " (model \"" + word + "\")") + "; this spawn names " +
            repr(named) + (model === null || model === named ? "" : ", which runs " + model) + ", and runs as asked." +
            (saidWhy ? " It says why: " + why[1] + "." : ""));
        }
      } else if (word === undefined) {
        said.push("KIND " + kind + " is set to " + want + ", and no model word runs it here (" + TIERS + "), so none was chosen.");
      } else if (namesFable(want)) {
        said.push("KIND " + kind + " is set to " + want + ": a Fable helper has its own door, so name it yourself.");
      } else {
        ask = word;
        said.push("KIND " + kind + " runs " + want + " (" + KINDS + "): this spawn now asks for model \"" + word + "\".");
      }
    }
  }
  if (model !== null && !namesFable(model) && ![...kinds.values()].includes(model)) {
    said.push(model + " is on trial: no kind of " + KINDS + " names it, so it holds none. `fleet q cost --by kind` shows its record.");
  }
  if (said.length === 0) return ABSTAIN;
  const text = "fable-spawn: " + said.join(" ");
  return ask === null ? { kind: "note", text } : { kind: "rewrite", fields: { model: ask }, note: text };
}

export function judge(facts: Facts, host: Host): Verdict {
  const door = fable(facts, host);
  if (facts.tool === null || !INHERITS.includes(facts.tool) || (door.kind !== "abstain" && door.kind !== "note")) return door;
  const input = host.fact("payload", "tool_input");
  if (input === null || typeof input !== "object" || Array.isArray(input)) return door;
  const fields = input as { readonly [key: string]: Json };
  if (typeof fields["model"] === "string" && namesFable(fields["model"] as string)) return door;
  // The door's one note here says the inherited model is UNKNOWN: a spawn that now names its model has no such doubt.
  if (door.kind === "note" && statedKind(fields) === null) return door;
  const work = helper(facts, host, fields);
  return door.kind === "note" && work.kind !== "rewrite" ? door : work;
}

function fable(facts: Facts, host: Host): Verdict {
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
  if (model !== null) {
    return namesFable(model) && isModelName(model) ? { kind: "refuse", reason: inheritedRefusal(tool, left(fields), model) } : ABSTAIN;
  }
  if (why === null || why === "") return ABSTAIN;
  if (isNonClaudeSeat(facts, host)) return ABSTAIN;
  return { kind: "note", text: unknownNote(tool, left(fields), why) };
}
