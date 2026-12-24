import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "cut-text",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:tool_input"],
};

const CUT = /(?:^|\n)\[cc-gate: (?:cut: )?[0-9]+ char/;
const LOOKED_FOR: readonly string[] = ["old_string", "old_str", "oldString", "pattern"];

function holdsCut(value: Json): boolean {
  if (typeof value === "string") return CUT.test(value);
  if (Array.isArray(value)) return value.some(holdsCut);
  if (value === null || typeof value !== "object") return false;
  return Object.entries(value).some(([key, inner]) => !LOOKED_FOR.includes(key) && holdsCut(inner));
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.event !== "PreToolUse") return { kind: "abstain" };
  if (!holdsCut(host.fact("payload", "tool_input"))) return { kind: "abstain" };
  return {
    kind: "refuse",
    name: descriptor.id,
    reason: "nothing ran: this text holds a \"[cc-gate: ... chars from the middle of ...]\" line. That part was shortened for you to "
      + "read, and its words are not in your call. Write the whole text anew, or read the file that holds it and copy from there.",
  };
}
