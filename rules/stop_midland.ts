// fleetd/hooks/rungs/stop_midland.py as a hosted rule: a TaskStop on a subagent whose lane has a land in flight is
// refused, naming the lane and the land's age.
//
// Ported by hand, line for line, in the rung's own order: the setting, the stop's task id, the ledger's rows for the call,
// the row the id names, and the land that row owns. The world is two facts: `lane.rows` is `laneledger.current().rows`
// (null when no ledger is bound) and `lane.land(row)` is the ledger's `land_of`. `task_of`, `age_text` and `refusal_text`
// are ported whole, with `laneledger._short`.
//
// A setting or a fact that is not the shape the rung reads throws: this is a mutating rung (judge.MUTATING_RUNGS), so a
// throw makes the host answer cannot_decide and the judge refuses the stop, the same call Python's raise makes.
//
// STUB-BACKED (Gate 6b): `lane.land` has no Rust reader yet (it is answered from the fixture, not by the host). This rule
// may be committed and LANDED, but its EVENT MUST NOT BE FLIPPED LIVE onto this rule until `lane.land` (and `lane.rows`,
// shared with drain-note) have Rust readers. A stub is good enough to prove the port, never to route the event.
//
// NOT EXPRESSED: nothing. This rung's work is its refusal and reads only; it writes no state.
import type { Facts, Host, Json, LaneRow, LandRow, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "stop-midland",
  events: ["PreToolUse:TaskStop"],
  phase: "judge",
  cost: "cheap",
  facts: ["setting:lane_ledger.stop_midland", "payload:tool_input", "lane.rows", "lane.land"],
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

/** Python's str() of a label `or "?"` left: a string, an int or a bool. */
function str(value: Json): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" && Number.isInteger(value)) return String(value);
  if (value === true) return "True";
  throw new TypeError("a lane label is not text: " + JSON.stringify(value));
}

/** `"%s" % (lane)`: Python's str() of the value left by an `or` chain, `None` and all. */
function pyStr(value: Json): string {
  if (value === null || value === undefined) return "None";
  return str(value);
}

/** `laneledger._short(label)`, width 40, on code points (default width). */
function short(label: Json): string {
  const text = str(truthy(label) ? label : "?").split(PY_BLANKS).filter((w) => w !== "").join(" ");
  const cps = Array.from(text);
  return cps.length <= 40 ? text : cps.slice(0, 39).join("") + "~";
}

/** `age_text(land)`: the land's age in whole minutes, `?` when the record did not carry it. */
function ageText(age: number | null): string {
  return age === null ? "an unknown age" : Math.trunc(age / 60) + " min";
}

/** Python's `a or b or c`: the first truthy, else the last. */
function or(...values: readonly (string | null)[]): string | null {
  for (const value of values) if (truthy(value)) return value;
  return values.length > 0 ? values[values.length - 1] : null;
}

/** `refusal_text(row, land)`: the lane's `lane`/branch/label, the land's own name, state and age. */
function refusalText(row: LaneRow, land: LandRow): string {
  const lane = or(land.lane, row.branch ?? null, truthy(row.label) ? pyStr(row.label) : null);
  const state = or(land.state, "unknown");
  return (
    short(row.label) + " has a land in flight on " + pyStr(lane) + " (" + pyStr(state) + ", age " + ageText(land.age_s) +
    "): stopping it kills a land that never reached main. A subagent's status is about its TURN, not its WORK, so a lane " +
    "that ended its turn on a land waiter still owns the land. Wait for its LANDED/REFUSED line, or let it finish: if " +
    "the land must die, stop the land first."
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
  // `laneledger._set(SETTING, True)`: settings.or_default, a setting that reads None is its named default, True.
  const on = host.fact("setting", "lane_ledger.stop_midland");
  if (!truthy(on === null ? true : on)) return ABSTAIN;
  const task = taskOf(host.fact("payload", "tool_input"));
  if (task === null) return ABSTAIN;
  const rows = host.fact("lane.rows");
  if (rows === null) return ABSTAIN;
  const row = rowOf(rows, task);
  if (row === undefined) return ABSTAIN;
  const land = host.fact("lane.land", row.agent);
  if (land === null) return ABSTAIN;
  return { kind: "refuse", reason: refusalText(row, land) };
}
