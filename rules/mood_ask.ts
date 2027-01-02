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
import type { Effect, Facts, Host, Json, LeadSentenceDue, MoodCheckin, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "mood-ask",
  events: ["UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:agent_id",
    "setting:alive.mood",
    "setting:mood.ask_every_s",
    "seat.of",
    "mood.checkin",
    "mood.asked",
    "mood.lead_sentence",
  ],
  effects: ["mood_ask_mark", "lead_sentence_mark"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const EVERY_KEY = "mood.ask_every_s";
const REASK_S = 1800;
const REASK_MAX_UNANSWERED = 2;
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

const LINE_HEAD = "MOOD: last check-in: ";
const LINE_TAIL =
  ". Check in now, even if unchanged. Run this before resuming work and before your final text (even `.`): " +
  "`fleet seat mood set <word> --rating 1-5` (1 very unhappy, 5 nothing missing); " +
  "under 5 add `--blocker \"what would make it a 5 pain:SLUG\"` (SLUG: its cause in a word).";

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

function sentenceLine(due: LeadSentenceDue): string {
  const what = due.landings === 1 ? "1 change landed" : due.landings + " changes landed";
  return (
    "The owner may ask how " +
    due.project +
    " is; your sentence is " +
    due.hours +
    " hours old and " +
    what +
    " since: fleet projects say " +
    due.project +
    " 'what works now that did not, and what is in the way' (at most 25 words)"
  );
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
  const every = on ? host.fact("setting", EVERY_KEY) : 0;
  if (on && (typeof every !== "number" || !Number.isInteger(every))) return defer("setting");
  const of = host.fact("seat.of");
  if ("not_moved" in of || !of.seat) return ABSTAIN;
  const seat = of.seat;

  const lines: string[] = [];
  const effects: Effect[] = [];

  if (on && typeof every === "number" && every > 0) {
    const read = host.fact("mood.checkin", seat);
    if ("not_moved" in read) return { kind: "cannot_decide", why: "not_moved:" + read.not_moved };
    const { now, own: file, last: row, state_dir: stateDir } = read as MoodCheckin;
    const own = file === null ? null : reading(file.word, file.at);
    let latest = own;
    if (row !== null && truthy(row.lane)) {
      if (typeof row.lane !== "string") return defer("lane");
      if (LANE.test(row.lane) && (own === null || row.at >= Math.trunc(own.at))) latest = reading(row.word, row.at) ?? own;
    }
    if (latest === null || now - latest.at >= every) {
      const askedFact = host.fact("mood.asked", seat);
      const asked = askedFact.at;
      let unanswered = 0;
      if (Array.isArray(askedFact.asks)) {
        for (const t of askedFact.asks) {
          if (typeof t === "number" && (latest === null || t > latest.at)) unanswered += 1;
        }
      } else if (asked !== null && (latest === null || asked > latest.at)) {
        unanswered = 1;
      }
      const cooldown = unanswered > 0 && unanswered <= REASK_MAX_UNANSWERED ? Math.min(every, REASK_S) : every;
      if (asked === null || now - asked >= cooldown) {
        if (typeof stateDir !== "string" || stateDir === "") return defer("mark-asked"); // recorded-literal: its own deferral code
        lines.push(line(latest, now));
        effects.push({ op: "mood_ask_mark", args: { state_dir: stateDir, seat, now } });
      }
    }
  }

  const due = host.fact("mood.lead_sentence", seat);
  if (due !== null && typeof due.state_dir === "string" && due.state_dir !== "") {
    lines.push(sentenceLine(due));
    effects.push({
      op: "lead_sentence_mark",
      args: {
        state_dir: due.state_dir,
        seat,
        project: due.project,
        said_ts: due.said_ts,
        said_text: due.said_text,
        now: due.now,
      },
    });
  }

  if (lines.length === 0) return ABSTAIN;
  return { kind: "note", text: lines.join("\n"), effects };
}
