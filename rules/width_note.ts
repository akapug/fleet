// fleetd/hooks/inject/_whisper.py `_state_line`'s width clauses as a hosted rule (gen5 only: gen3 read them inside its state
// line, in Python): at each prompt, the seat's own width reading (fleetd/bones/width.py `notes`, served by duty 10 as the
// `width.notes` fact) says, in gen3's words, that the seat runs under its width beside an idle resource, that it is below
// its floor with every held row blocked (PROVEN NO WORK, or NO WORK UNKNOWN), or that the capacity board names a free lane
// beside waiting work. The same read posts the seat's `seat.width` event into duty 5's kernel, where the width projection
// folds it, so a seat's own turn opens its under-width and lane-owing obligations as the idle-seat pass does.
//
// Gen3's state line also carries the pulse, the context fill and the lane ledger's clause; gen5 does not print a state line
// yet, so this rule prints only the width's clauses, in the state line's own shape. No seat, or no clause: nothing.
import type { Facts, Host, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "width-note",
  events: ["UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: ["seat.of", "width.notes"],
};

const ABSTAIN: Verdict = { kind: "abstain" };

export function judge(_facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of || !of.seat) return ABSTAIN;
  const said = host.fact("width.notes", of.seat);
  if (!Array.isArray(said) || said.length === 0) return ABSTAIN;
  return { kind: "note", text: "[fleet state] " + said.join(" \u00b7 ") };
}
