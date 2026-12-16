// fleetd/hooks/rungs/interrupt_note.py as a hosted rule: a turn fleet interrupted, said beside the seat's next prompt.
//
// The rung's own decision is its gate (a subagent's prompt takes nothing), the seat, and its `if lines`. The seat is
// `_seat.of` (the `seat.of` fact). `interrupts.take` is a read and a claim of what was read: the read is the
// `interrupts.take` fact, which reads without consuming (`interrupts.peek`; null where Python's OSError said there is no
// state root), and the claim is a `consume_note` effect naming exactly the ids read, so a note left since the read is
// not eaten. The claim runs before the note text is
// published; a claim that cannot take every id it names publishes nothing and the call goes back to Python.
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "interrupt-note",
  events: ["UserPromptSubmit", "SessionStart"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:agent_id", "payload:agentId", "payload:agent_type", "payload:isSidechain", "seat.of", "interrupts.take"],
  effects: ["consume_note"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const SUBAGENT_KEYS: readonly string[] = ["agent_id", "agentId", "agent_type", "isSidechain"];

/** Python's truth of a JSON value. */
function truthy(value: Json): boolean {
  if (value === null) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

export function judge(_facts: Facts, host: Host): Verdict {
  // `any(...)` stops at the first truthy key, and so do the asks.
  for (const key of SUBAGENT_KEYS) {
    if (truthy(host.fact("payload", key))) return ABSTAIN;
  }
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  if (!of.seat) return ABSTAIN;
  const taken = host.fact("interrupts.take", of.seat);
  if (taken === null) return ABSTAIN;
  // A notes file that is there and will not read is not "no notes": nothing is claimed and the call goes to Python,
  // which says it could not read them (interrupts.NotesUnreadable, UNREADABLE_LINE).
  if ("unreadable" in taken) return { kind: "cannot_decide", why: "not_moved:interrupt-note.unreadable" };
  if (taken.ids.length === 0) return ABSTAIN;
  const ids: string[] = [];
  for (const id of taken.ids) {
    // A note with no identity the host can name is not claimed by a made-up one: the whole call goes to Python, which
    // takes it by its persisted id. No intent is journaled for it.
    if (typeof id !== "string" || id === "") return { kind: "cannot_decide", why: "not_moved:interrupt-note.unidentified" };
    ids.push(id);
  }
  const effects: Effect[] = [{ op: "consume_note", args: { seat: of.seat, ids } }];
  if (taken.notes.length === 0) return { kind: "abstain", effects };
  return { kind: "note", text: taken.notes.join("\n"), effects };
}
