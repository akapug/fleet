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
