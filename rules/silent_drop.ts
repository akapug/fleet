// fleetd/hooks/rungs/silent_drop.py as a hosted rule: a proxy seat's turn end, offered to the silent-drop pass.
//
// The rung never refuses: it abstains, and offers the seat (`dropwatch.current().offer(seat)`, the `offer_drop`
// effect) when the pass is bound in this process (the `dropwatch.bound` fact) and the call names a seat (`_seat.of`,
// the `seat.of` fact). Any other failure to name the seat offers nothing, but a NotMoved is not caught there: the call
// goes to the old hook whole.
import type { Facts, Host, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "silent-drop",
  events: ["Stop"],
  phase: "judge",
  cost: "cheap",
  facts: ["dropwatch.bound", "seat.of"],
  effects: ["offer_drop"],
};

const ABSTAIN: Verdict = { kind: "abstain" };

export function judge(_facts: Facts, host: Host): Verdict {
  const bound = host.fact("dropwatch.bound");
  if (typeof bound !== "boolean") throw new TypeError("dropwatch.bound is not a boolean");
  if (!bound) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  if (!of.seat) return ABSTAIN;
  return { kind: "abstain", effects: [{ op: "offer_drop", args: { seat: of.seat } }] };
}
