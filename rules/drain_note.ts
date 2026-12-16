// fleetd/hooks/rungs/drain_note.py as a hosted rule: a note at the TaskStop of a working builder with uncommitted work.
//
// Ported by hand, line for line: the setting, the task id of the stop, the ledger row it names, the dirty read, and
// `note_text` with `laneledger._short`. The ledger is the world: `lane.rows` is `laneledger.current().rows(payload)`
// (null when no ledger is bound) and `lane.dirty` is its `dirty_of(row)`. The rule never refuses.
import type { Facts, Host, Json, LaneRow, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "drain-note",
  events: ["PreToolUse:TaskStop"],
  phase: "judge",
  cost: "cheap",
  facts: ["setting:lane_ledger.drain_note", "payload:tool_input", "lane.rows", "lane.dirty"],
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

/** `drain_note.task_of`: the stop's task id, or null. */
function taskOf(input: Json): string | null {
  const tin = isObject(input) ? input : {};
  const task = truthy(tin.task_id) ? tin.task_id : tin.shell_id;
  return typeof task === "string" && task ? task : null;
}

/** Python's str() of a label that `or "?"` left: a string, an int or a bool. */
function str(value: Json): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" && Number.isInteger(value)) return String(value);
  if (value === true) return "True";
  throw new TypeError("a lane label is not text: " + JSON.stringify(value));
}

/** `laneledger._short(label)`, width 40, on code points. */
function short(label: Json): string {
  const text = str(truthy(label) ? label : "?").split(PY_BLANKS).filter((w) => w !== "").join(" ");
  const cps = Array.from(text);
  return cps.length <= 40 ? text : cps.slice(0, 39).join("") + "~";
}

function noteText(row: LaneRow, dirty: number, dirtyFiles: readonly string[] | null): string {
  const files = (dirtyFiles ?? []).map((f) => Array.from(f).slice(3).join("")).slice(0, 5);
  const more = dirty - files.length;
  const ahead = row.ahead;
  return (
    "[fleet drain] stopping " + short(row.label) + " drops its in-flight work: " + dirty + " uncommitted file" +
    (dirty !== 1 ? "s" : "") + " in " + (row.worktree === null ? "None" : row.worktree) + " (" + files.join(", ") +
    (more > 0 ? ", +" + more : "") + ")" +
    (ahead ? "; " + ahead + " commit" + (ahead !== 1 ? "s" : "") + " not on main" : "") +
    ". Drain means let it finish: no new spawns until the count falls; never stop a working builder to hit a number. " +
    "Stop it only when its work is wrong, and commit or carry what it made first."
  );
}

export function judge(_facts: Facts, host: Host): Verdict {
  const on = host.fact("setting", "lane_ledger.drain_note");
  // settings.or_default: a setting that reads None is the named default, True.
  if (!truthy(on === null ? true : on)) return ABSTAIN;
  const task = taskOf(host.fact("payload", "tool_input"));
  if (task === null) return ABSTAIN;
  const rows = host.fact("lane.rows");
  if (rows === null) return ABSTAIN;
  const row = rows.find((r) => r.agent === task || r.agent.slice(r.agent.lastIndexOf("/") + 1) === task);
  if (row === undefined || !row.running || !row.exists) return ABSTAIN;
  const read = host.fact("lane.dirty", row.agent);
  if (!read.dirty) return ABSTAIN;
  return { kind: "note", text: noteText(row, read.dirty, read.dirty_files) };
}
