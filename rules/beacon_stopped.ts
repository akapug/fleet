// fleetd/hooks/rungs/beacon_stopped.py as a hosted rule: a beacon that STOPPED without waking its seat, said to that seat
// at its next tool boundary, once per record.
//
// Ported whole: the line of a stop (`warning`) and `said_line`'s reading of the registry's word
// (fleetd/chatread/beacons.py `wake_state`). WAKING, a waiter of this session registered, running and able to wake the seat,
// is silence. REGISTERED, a waiter registered and running and none a proven wake path of this session, is the census's to
// say: a record the census wrote (`by` "census") binds to the exact waits it judged (pid and start time), and while every
// waiter registered and running now is one of them the registry's reconcile is said (`reconcile_line`, a text builder,
// ported here). Any other waiter, a record naming none, or a wait's own exit record is silence. NONE says the stop with its
// re-arm. UNREAD claims nothing either way, so the record's own word stands as it always did.
//
// THE REGISTRY IS THE HOST'S READ. The rule asks three facts and reads no file (asked of the contract's owner,
// in the porters' room, 2026-11-26; declared here as local types until host.d.ts names them):
//   beacon.stopped(seat)              the seat's stopped record inside its TTL, as `registry.stopped` answers it, or null
//   beacon.wake_state(seat, session)  `{state, standing}`: `registry.wake_state(seat, session)`'s word ("waking",
//                                     "registered", "none" or "unread") and `registry.registered_waits(seat)` as
//                                     [pid, start time] pairs. A registry that will not list answers "unread" with nothing
//                                     standing, as Python's `except` does, and is never an error. fleetd adds `arm`, the
//                                     seat's own beacon in words (its `beacons.arm_recipes` recipe: a Monitor only where the
//                                     recipe follows, else the one-shot): Python told every seat to run a one-shot, "or
//                                     Monitor --follow for a burst", which leaves an agy or pi seat deaf (row 6d973f).
//   seat.chat_session                 the session whose chat cursors belong to the caller, or null (`_seat.chat_session`:
//                                     RULES.md lists it built, host.d.ts's table and the Rust host do not carry it yet)
//
// THE LATCH. Python keeps `_SAID`, one table for the process: a line is said once per (seat, chat session, the record's
// `at`), 64 marks, the oldest dropped first. A rule's world is dropped after each call, so the latch is the host's
// per-session state (`state.session` + `set_state`, as angle-wait keeps its `_SESSIONS`), the marks travelling in it as
// [seat, chat session, at]. That state is keyed by the call's own harness session and sidechain agent, which is the key
// the host has and not Python's: a second harness session of one seat hears a record once more where Python's one table
// would have stayed silent. Never less often than in Python, and never twice in one session.
//
// NOT SEEN FROM HERE, either side: a JSON number written `1.0` in a hand-made record is a float to Python and 1 to JSON, and
// an integer past 2^53 prints rounded. No record the fleet writes has either.
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "beacon-stopped",
  events: ["PostToolUse", "PostToolUseFailure", "UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: ["seat.of", "beacon.stopped", "seat.chat_session", "beacon.wake_state", "state.session", "payload:session_id",
          "payload:agent_id"],
  effects: ["set_state"],
};

const RULE = "beacon-stopped";
const MAX_MARKS = 64;
const ABSTAIN: Verdict = { kind: "abstain" };

type Stopped = { readonly [key: string]: Json };
type Mark = [string, string, Json];

/** The three facts the contract's table does not name yet (the header): asked of the same host object. */
interface BeaconHost {
  fact(name: "beacon.stopped", seat: string): Json;
  fact(name: "beacon.wake_state", seat: string, session: string): Json;
  fact(name: "seat.chat_session"): Json;
}

/** What a stop was, in the seat's words (`warning`'s table). Looked up by the record's own word among these keys. */
const CAUSES: { readonly [how: string]: string } = {
  "no_reader": "its output reached no reader",
  "superseded": "a newer wait of this seat took over",
  "cap-expiry": "it reached its own declared cap",
  "warm-expiry": "it reached its own expiry",
  "lease-inferred": "it reached its lease",
  "auth-failure": "it could not authenticate",
  "error": "it failed",
  "unknown": "its process is gone with no exit of its own (killed: a Monitor's cap, a release change, a crash)",
};

/** Any character Python's str.isspace() is false for: a `why` with none is what str.strip() empties. */
const NOT_BLANK = /[^\t-\r\x1c-\x20 \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/u;
/** Unicode White_Space, the set the host trims a sidechain agent with (Rust `str::trim`; Python's strip also empties U+001C..U+001F). */
const WHITE_START = /^[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/u;
const WHITE_END = /[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/u;

/** Python's truth of a JSON value. */
function truthy(value: Json): boolean {
  if (value === null) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isInt(value: Json): value is number {
  return typeof value === "number" && Number.isInteger(value);
}

/** Python's `==` of two scalars as a registry names them: the same value, a number equal to the number a bool is. */
function same(a: Json, b: Json): boolean {
  if (a === b) return true;
  return (typeof a === "number" || typeof a === "boolean") && (typeof b === "number" || typeof b === "boolean") &&
    Number(a) === Number(b);
}

/** Python's `str(value or "")` of the chat session the seat's cursors belong to. */
function text(value: Json): string {
  if (!truthy(value)) return "";
  if (typeof value === "boolean") return value ? "True" : "False";
  return String(value);
}

function cause(how: Json): string {
  // Python looks the word up in a dict: a list or a dict for a key raises, any other value that is not a key is "it stopped".
  if (how !== null && typeof how === "object") throw new TypeError("unhashable type: '" + (Array.isArray(how) ? "list" : "dict") + "'");
  return typeof how === "string" && Object.prototype.hasOwnProperty.call(CAUSES, how) ? CAUSES[how] : "it stopped";
}

/** The one line a seat reads when its beacon stopped without waking it, with the exact re-arm (`warning`). */
function warning(seat: string, row: Stopped, arm: string | null): string {
  const why = row.why;
  const text = cause(row.how);
  const detail = typeof why === "string" && NOT_BLANK.test(why) && why !== text ? " (" + why + ")" : "";
  return "[fleet beacon] STOPPED without waking you: " + text + detail + ". Re-arm: " + (arm !== null ? arm
    : "`fleet chat wait --seat " + seat + "` in background (Bash run_in_background, or Monitor --follow for a burst)") + ".";
}

/** The pairs a record's `waiters` names (`tuple(w) for w in row.get("waiters") or () if isinstance(w, (list, tuple)) and len(w) == 2`). */
function judgedOf(waiters: Json): (readonly [Json, Json])[] {
  if (!truthy(waiters)) return [];
  if (Array.isArray(waiters)) {
    const out: (readonly [Json, Json])[] = [];
    for (const w of waiters) {
      if (Array.isArray(w) && w.length === 2) out.push([w[0], w[1]]);
    }
    return out;
  }
  if (typeof waiters === "number" || typeof waiters === "boolean") throw new TypeError("a number is not iterable");
  return [];    // a string or an object: its characters or its keys, none of them a pair
}

/** The registry's reconcile (`reconcile_line`): a stop keyed to each wait the census judged, else the seat's own. */
function reconcileLine(seat: string, waiters: Json, arm: string | null): string {
  const keyed: string[] = [];
  for (const w of judgedOf(waiters)) {
    if (isInt(w[0]) && isInt(w[1])) keyed.push(String(w[0]) + ":" + String(w[1]));
  }
  const stops = keyed.length > 0
    ? keyed.map((each) => "`fleet chat wait --down --seat " + seat + " --waiter " + each + "`").join(", ")
    : "`fleet chat wait --down --seat " + seat + "`";
  return "a waiter of this seat is registered and running but is not waking you: run " + stops + ", then " + (arm !== null ? "arm " + arm
    : "`fleet chat wait --seat " + seat + "` as a background task (it stays up through your turns and exits only to wake you)");
}

/** The line for one stopped record, or null where nothing is to be said (`said_line`). */
function saidLine(seat: string, row: Stopped, session: string, ask: BeaconHost): string | null {
  const wake = ask.fact("beacon.wake_state", seat, session);
  if (!isObject(wake) || !Array.isArray(wake.standing)) throw new TypeError("beacon.wake_state is not {state, standing}");
  const standing: (readonly [Json, Json])[] = [];
  for (const pair of wake.standing) {
    if (!Array.isArray(pair) || pair.length !== 2) throw new TypeError("beacon.wake_state names a wait that is not a pair");
    standing.push([pair[0], pair[1]]);
  }
  if (wake.state === "waking") return null;
  // A host that names no arm (gen3's own recorded reads) keeps gen3's words.
  const arm = typeof wake.arm === "string" && wake.arm !== "" ? wake.arm : null;
  if (wake.state === "registered") {
    if (row.by !== "census") return null;
    // The census's word binds only to the exact waits it judged (pid and start time): every waiter registered and running now
    // must be one of them. A newer arm, a reused pid or a record that names none is unknown binding, and nothing is said.
    const waiters: Json = row.waiters ?? null;
    const judged = judgedOf(waiters);
    const bound = standing.every((pair) => judged.some((w) => same(w[0], pair[0]) && same(w[1], pair[1])));
    return standing.length > 0 && bound ? "[fleet beacon] " + reconcileLine(seat, waiters, arm) : null;
  }
  return warning(seat, row, arm);
}

/** The marks the state holds: fresh state (null) is none; anything but their own shape is a fault, never a guessed latch. */
function marks(state: Json): Mark[] {
  const out: Mark[] = [];
  if (state === null) return out;
  if (!isObject(state) || !Array.isArray(state.said)) throw new TypeError("the beacon-stopped state is not its own shape");
  for (const mark of state.said) {
    if (!Array.isArray(mark) || mark.length !== 3) throw new TypeError("the beacon-stopped state is not its own shape");
    out.push([text(mark[0]), text(mark[1]), mark[2] ?? null]);
  }
  return out;
}

/** The key the host keeps a rule's state under, as `set_state` names it (session_state.rs `SessionKey::from_payload`), so the
 * write lands on the entry the rule read: the call's `session_id`, or none for a missing, false or zero one. */
function stateSession(host: Host): string | null {
  const raw: Json = host.fact("payload", "session_id") ?? null;
  if (typeof raw === "string") return raw === "" ? null : raw;
  if (raw === null || raw === false || (typeof raw === "number" && raw === 0)) return null;
  return JSON.stringify(raw);
}

/** The sidechain agent of that key: `agent_id` trimmed of White_Space, or none. */
function stateAgent(host: Host): string | null {
  const raw: Json = host.fact("payload", "agent_id") ?? null;
  if (typeof raw !== "string") return null;
  const trimmed = raw.replace(WHITE_START, "").replace(WHITE_END, "");
  return trimmed === "" ? null : trimmed;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  if (!truthy(of.seat)) return ABSTAIN;
  const seat = String(of.seat);
  const ask = host as unknown as BeaconHost;
  const raw = ask.fact("beacon.stopped", seat);
  if (raw === null) return ABSTAIN;
  if (!isObject(raw)) throw new TypeError("beacon.stopped is not a record");
  const session = text(ask.fact("seat.chat_session"));
  const line = saidLine(seat, raw, session, ask);
  if (line === null) return ABSTAIN;
  // Said once per (seat, chat session, the record's `at`): read now that there is a line, never before.
  const snap = host.fact("state.session", RULE);
  if (typeof snap.version !== "number" || typeof snap.now !== "number") throw new TypeError("state.session is not a SessionState");
  const said = marks(snap.state);
  const at: Json = raw.at ?? null;
  if (said.some((mark) => mark[0] === seat && mark[1] === session && same(mark[2], at))) return ABSTAIN;
  said.push([seat, session, at]);
  while (said.length > MAX_MARKS) said.shift();
  const effects: Effect[] = [{
    op: "set_state",
    args: { rule: RULE, session: stateSession(host), agent: stateAgent(host), expect: snap.version, value: { said } },
  }];
  return { kind: "note", text: line, effects };
}
