// fleetd/hooks/rungs/session_start.py as a hosted rule: SessionStart's join and beacon notice line.
//
// The rung's own decision is what a fault means and its `if line`: a NotMoved goes to the old hook whole, and so does
// any other failure, as `session-start.failed` (a fault is not "can't tell": the seat would start unjoined). The line is
// `sessionstart.answer(payload)`, the fact of that name.
//
// gen3 joined inside the answer. Here the fact reads what the join would answer (the front's seam plans it, writing
// nothing) and hands back the join and the context boundary as effect args; they run only once the answer has left
// (`sessionstart_join`, then `sessionstart_boundary`, gen3's order), so a reply that never reached the seat joins nothing.
import type { Effect, Facts, Host, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "session-start",
  events: ["SessionStart"],
  phase: "judge",
  cost: "cheap",
  facts: ["sessionstart.answer"],
  effects: ["sessionstart_join", "sessionstart_boundary"],
};

export function judge(_facts: Facts, host: Host): Verdict {
  const said = host.fact("sessionstart.answer");
  if ("not_moved" in said) return { kind: "cannot_decide", why: "not_moved:" + said.not_moved };
  if ("failed" in said) return { kind: "cannot_decide", why: "not_moved:session-start.failed" };
  const effects: Effect[] = [];
  if (said.join) effects.push({ op: "sessionstart_join", args: said.join });
  if (said.boundary) effects.push({ op: "sessionstart_boundary", args: said.boundary });
  if (!effects.length) return said.line ? { kind: "note", text: said.line } : { kind: "abstain" };
  return said.line ? { kind: "note", text: said.line, effects } : { kind: "abstain", effects };
}
