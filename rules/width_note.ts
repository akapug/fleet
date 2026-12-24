// A clause is said when it is news to the session: the clauses said are kept in its `state.session` row, their counts left out,
// and one seen again within RESAID_S is not repeated, so a line that stands for an hour of prompts is one line.
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "width-note",
  events: ["UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: ["seat.of", "width.notes", "payload:session_id", "state.session"],
  effects: ["set_state"],
};

const RULE = "width-note";
const ABSTAIN: Verdict = { kind: "abstain" };
/** A clause gone this long is news again. */
const RESAID_S = 3600;
/** A count in a clause: digits that are no part of an id, a row's number or a width. */
const COUNT = /(?<![\w/])\d+\b/g;

/** The clauses said, with when each was last seen. */
function heard(state: Json, now: number): { [clause: string]: number } {
  const out: { [clause: string]: number } = {};
  if (state === null || typeof state !== "object" || Array.isArray(state)) return out;
  const map = state as { readonly [clause: string]: Json };
  for (const clause of Object.keys(map)) {
    const at = map[clause];
    if (typeof at === "number" && now - at < RESAID_S) out[clause] = at;
  }
  return out;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of || !of.seat) return ABSTAIN;
  const said = host.fact("width.notes", of.seat);
  if (!Array.isArray(said) || said.length === 0) return ABSTAIN;
  const session = host.fact("payload", "session_id");
  if (typeof session !== "string" || session === "") return { kind: "note", text: "[fleet state] " + said.join(" \u00b7 ") };
  const snap = host.fact("state.session", RULE);
  const seen = heard(snap.state, snap.now);
  const news = said.filter((clause) => !(clause.replace(COUNT, "#") in seen));
  for (const clause of said) seen[clause.replace(COUNT, "#")] = snap.now;
  const effects: Effect[] = [{ op: "set_state", args: { rule: RULE, session, agent: null, expect: snap.version, value: seen } }];
  return news.length === 0 ? { kind: "abstain", effects } : { kind: "note", text: "[fleet state] " + news.join(" \u00b7 "), effects };
}
