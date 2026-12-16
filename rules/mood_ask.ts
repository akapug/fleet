// fleetd/hooks/rungs/mood_ask.py as a hosted rule: a seat that has not checked in for `mood.ask_every_s`, and was not
// asked inside the same span, hears one line beside its next prompt asking how the work is going.
//
// The decision is the rung's own, in its order: a subagent's prompt is never asked (`actors.sidechain_agent`), the
// `mood` control (`alive_toggles.on`, its key `alive.mood`), the cadence, the seat, then `due`: the seat's latest
// check-in (`mood.latest`, whose choice between the seat's own file and a newer lane row is made here, from the two
// records `mood.checkin` reads) and its ask mark (`mood.asked`).
//
// THE ASK. A call that owes an ask says `mood_ask.line` and asks for the mark `mark_asked` writes after the answer
// (`caller.after`) as the `mood_ask_mark` effect, which fleetd-hooks commits once the answer has left
// (settle.rs, settle_batch3_wired.rs `mood_ask_mark`) into the state dir `mood.checkin` names. A host that names no
// state dir has nowhere to write the mark, and defers: `not_moved:mood-ask.mark-asked`. A reader's `{not_moved}` sends
// the call to Python at that read.
//
// Held to Python's safe direction: a setting this rule cannot read as the catalog types it (`alive.mood` a bool,
// `mood.ask_every_s` an int) defers rather than guess how Python's fold would cast it, and so does a lane row whose
// `lane` is not text (`str()` of another value is Python's spelling).
import type { Facts, Host, Json, MoodCheckin, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "mood-ask",
  events: ["UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:agent_id", "setting:alive.mood", "setting:mood.ask_every_s", "seat.of", "mood.checkin", "mood.asked"],
  effects: ["mood_ask_mark"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const EVERY_KEY = "mood.ask_every_s";
/** Any character Python's str.isspace() is false for: a string with none is what str.strip() empties. */
const NOT_BLANK = /[^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/u;
/** `mood._WORD`: a check-in's word (WORD_MAX 24). */
const WORD = /^[a-z][a-z-]{0,23}$/;
/** `mood.LANE`: a lane check-in's name. */
const LANE = /^[A-Za-z0-9][A-Za-z0-9._/-]{0,63}$/;

interface Reading {
  readonly word: string;
  readonly at: number;
}

/** mood_ask.LINE, around its one `%s`. */
const LINE_HEAD = "MOOD: last check-in: "; // recorded-literal: mood_ask.LINE
const LINE_TAIL =
  ". One line, then carry on: `fleet seat mood set <word> --rating 1-5 [--why \"...\"] [--blocker \"... pain:<slug>\"]` " + // recorded-literal: mood_ask.LINE
  "(5 happy). Recurring pain slugs: `fleet seat mood rank`."; // recorded-literal: mood_ask.LINE

/** `mood._ago(seconds)`: whole days, hours or minutes, else seconds; `int()` truncates toward zero. */
function ago(seconds: number): string {
  const s = Math.trunc(seconds);
  for (const [size, unit] of [[86400, "d"], [3600, "h"], [60, "m"]] as const) {
    if (s >= size) return Math.floor(s / size) + unit;
  }
  return s + "s";
}

/** `mood_ask.line(latest, now)`. */
function line(latest: Reading | null, now: number): string {
  const said = latest === null ? "none yet" : latest.word + ", " + ago(Math.max(0, now - latest.at)) + " ago";
  return LINE_HEAD + said + LINE_TAIL;
}

function defer(why: string): Verdict {
  return { kind: "cannot_decide", why: "not_moved:mood-ask." + why };
}

/** Python's truth of a JSON value. */
function truthy(value: Json): boolean {
  if (value === null) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

/** `mood._reading(got, at)`'s time, or null when the word or the time is not one a check-in carries. */
function reading(word: Json, at: Json): Reading | null {
  return typeof word === "string" && WORD.test(word) && typeof at === "number" ? { word, at } : null;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const agent = host.fact("payload", "agent_id");
  if (typeof agent === "string" && NOT_BLANK.test(agent)) return ABSTAIN;
  const on = host.fact("setting", "alive.mood"); // recorded-literal: alive_toggles.REGISTRY["mood"]'s key, read by the rung through alive_toggles.on
  if (typeof on !== "boolean") return defer("setting");
  if (!on) return ABSTAIN;
  const every = host.fact("setting", EVERY_KEY);
  if (typeof every !== "number" || !Number.isInteger(every)) return defer("setting");
  if (every <= 0) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of || !of.seat) return ABSTAIN;
  const seat = of.seat;
  const read = host.fact("mood.checkin", seat);
  if ("not_moved" in read) return { kind: "cannot_decide", why: "not_moved:" + read.not_moved };
  const { now, own: file, last: row, state_dir: stateDir } = read as MoodCheckin;
  const own = file === null ? null : reading(file.word, file.at);
  let latest = own;
  if (row !== null && truthy(row.lane)) {
    if (typeof row.lane !== "string") return defer("lane");
    if (LANE.test(row.lane) && (own === null || row.at >= Math.trunc(own.at))) latest = reading(row.word, row.at) ?? own;
  }
  if (latest !== null && now - latest.at < every) return ABSTAIN;
  const asked = host.fact("mood.asked", seat).at;
  if (asked !== null && now - asked < every) return ABSTAIN;
  if (typeof stateDir !== "string" || stateDir === "") return defer("mark-asked"); // recorded-literal: its own deferral code
  return {
    kind: "note",
    text: line(latest, now),
    effects: [{ op: "mood_ask_mark", args: { state_dir: stateDir, seat, now } }],
  };
}
