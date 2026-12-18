// The rung's own decision is what a fault means and its `if line`: a NotMoved goes to the old hook whole, and so does
// any other failure, as `session-start.failed` (a fault is not "can't tell": the seat would start unjoined). The line is
// `sessionstart.answer(payload)`, the fact of that name.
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
