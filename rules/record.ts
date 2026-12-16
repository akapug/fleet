// fleetd/hooks/rungs/record.py as a hosted rule: every tool call, recorded once the answer has left.
//
// The rung decides nothing: it abstains, and its whole work is three writes after the answer, each a `record_event`
// effect in the rung's order: the call's record (`record.record`), whether it followed a note the turn fired
// (`firelog.followed`), and the fab binding sensor's sight of it (`fabbind.observe`). The executor hands each the call's
// payload; the rule names which.
import type { Effect, Facts, Host, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "record",
  events: ["PostToolUse", "PostToolUseFailure"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: ["record_event"],
};

const WRITES: readonly string[] = ["record", "firelog.followed", "fabbind.observe"];

export function judge(_facts: Facts, _host: Host): Verdict {
  const effects: Effect[] = WRITES.map((name) => ({ op: "record_event", args: { name } }));
  return { kind: "abstain", effects };
}
