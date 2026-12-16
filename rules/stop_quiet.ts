// fleetd/hooks/rungs/stop_quiet.py as a hosted rule: a TaskStop on a subagent that said something inside
// `lane_ledger.stop_quiet_min` is refused, naming its last line and that line's age, unless the stop carries `--force`.
//
// Ported by hand, line for line, in the rung's own order: the setting `lane_ledger.stop_quiet`, the stop's task id,
// the ledger's rows (`lane.rows`), the row the id names, `last_say_read`, `lane_ledger.stop_quiet_min`, `last_say_age_s`,
// `forced`, and `refusal_text`.
//
// NOT EXPRESSED: nothing. This rung's work is its refusal and reads only; it writes no state.
import type { Facts, Host, Json, LaneRow, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "stop-quiet",
  events: ["PreToolUse:TaskStop"],
  phase: "judge",
  cost: "cheap",
  facts: ["setting:lane_ledger.stop_quiet", "setting:lane_ledger.stop_quiet_min", "payload:tool_input", "lane.rows"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** A run of Python's str.isspace() characters: what str.split() splits on. */
const PY_BLANKS = /[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/;

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** `task_of(payload)`: the agent a TaskStop names (`task_id`, then `shell_id`), or null. */
function taskOf(input: Json): string | null {
  const tin = isObject(input) ? input : {};
  const task = truthy(tin.task_id) ? tin.task_id : tin.shell_id;
  return typeof task === "string" && task ? task : null;
}

/** `forced(call)`: `force === true` or a `--force`/`force` word in `description`. */
function forced(input: Json): boolean {
  const tin = isObject(input) ? input : {};
  if (tin.force === true) return true;
  const text = tin.description;
  if (typeof text !== "string") return false;
  return text.split(PY_BLANKS).some((w) => w === "--force" || w === "force");
}

/** Python's str() of a label `or "?"` left: a string, an int or a bool. */
function str(value: Json): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" && Number.isInteger(value)) return String(value);
  if (value === true) return "True";
  throw new TypeError("a lane label is not text: " + JSON.stringify(value));
}

/** `laneledger._short(label)`, width 40, on code points (default width). */
function short(label: Json): string {
  const text = str(truthy(label) ? label : "?").split(PY_BLANKS).filter((w) => w !== "").join(" ");
  const cps = Array.from(text);
  return cps.length <= 40 ? text : cps.slice(0, 39).join("") + "~";
}

/** `laneledger._said_text(row, width=80)`. */
function saidText(row: LaneRow): string {
  if (!truthy(row.last_say_read)) return "?";
  const raw = row.last_say;
  if (!truthy(raw)) return "(no assistant line yet)";
  const text = str(raw ?? "").split(PY_BLANKS).filter((w) => w !== "").join(" ");
  const cps = Array.from(text);
  return cps.length <= 80 ? text : cps.slice(0, 79).join("") + "~";
}

/** Python's `repr(s)` for a single-line string (matches `%r` in `refusal_text`). */
function pyRepr(s: string): string {
  const useDouble = s.includes("'") && !s.includes('"');
  const quote = useDouble ? '"' : "'";
  let out = quote;
  for (const ch of s) {
    if (ch === "\\") out += "\\\\";
    else if (ch === quote) out += "\\" + quote;
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (ch === "\t") out += "\\t";
    else out += ch;
  }
  return out + quote;
}

/** `age_text(age_s)`: the lane's last line age in whole minutes. */
function ageText(age: number | null): string {
  return age === null ? "an unknown age" : Math.floor(age / 60) + " min";
}

/** `refusal_text(row, window)`. */
function refusalText(row: LaneRow, window: number): string {
  const said = saidText(row);
  const age = typeof row.last_say_age_s === "number" ? row.last_say_age_s : null;
  return (
    short(row.label) + " said something " + ageText(age) + " ago, inside lane_ledger.stop_quiet_min (" +
    Math.trunc(window) + " min): it is working, not hung, and stopping it takes its uncommitted work and its " +
    "worktree with it. Its last line: " + pyRepr(said) + ". `0 commits, clean tree` reads the same for a lane " +
    "that has not committed yet and one that is hung; this lane is the first. Wait for it to commit and land, " +
    "or pass `--force` to stop it anyway."
  );
}

/** Python's `next((r for r in rows if r["agent"] == task or r["agent"].rsplit("/", 1)[-1] == task), None)`. */
function rowOf(rows: readonly LaneRow[], task: string): LaneRow | undefined {
  for (const r of rows) {
    const tail = r.agent.slice(r.agent.lastIndexOf("/") + 1);
    if (r.agent === task || tail === task) return r;
  }
  return undefined;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const on = host.fact("setting", "lane_ledger.stop_quiet");
  if (!truthy(on === null ? true : on)) return ABSTAIN;
  const input = host.fact("payload", "tool_input");
  const task = taskOf(input);
  if (task === null) return ABSTAIN;
  const rows = host.fact("lane.rows");
  if (rows === null) return ABSTAIN;
  const row = rowOf(rows, task);
  if (row === undefined || !truthy(row.last_say_read)) return ABSTAIN;
  const winRaw = host.fact("setting", "lane_ledger.stop_quiet_min");
  const window = winRaw === null ? 10 : Number(winRaw);
  const age = row.last_say_age_s;
  if (age === null || age === undefined || age >= window * 60) return ABSTAIN;
  if (forced(input)) return ABSTAIN;
  return { kind: "refuse", reason: refusalText(row, window) };
}
