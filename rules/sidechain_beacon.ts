// fleetd/hooks/rungs/sidechain_beacon.py as a hosted rule: a subagent arming its parent's beacon is refused.
//
// Ported by hand, line for line. `actors.sidechain_agent` is the payload's `agent_id`, stripped as Python's str.strip()
// strips; `_git.wants_help` is a `-h` or `--help` word. The refusal is `actors.sidechain_beacon_refusal()`, whose one
// read of the world, `home.chat_name()`, is the `seat.chat_name` fact, asked only when the rule refuses.
import type { Facts, Host, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "sidechain-beacon",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:agent_id", "shell.parse", "seat.chat_name"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const PROGRAMS: readonly string[] = ["fleet", "fab", "arc", "helm"];
/** fleetd/hooks/actors.py SIDECHAIN_RULE. */
const SIDECHAIN_RULE =
  "the parent alone arms the bare-seat waiter; helpers do not arm, replace, or stop it; use only existing authorized " +
  "role addresses; report to your parent";
/** Python's str.isspace() set: what str.strip() takes off either end. */
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");

function refusal(seat: string | null): string {
  const who = seat ? "seat '" + seat + "'" : "this seat";
  return (
    "a subagent Monitor wakes you, not " + who + "; the parent alone arms the bare-seat waiter. You are a subagent: " +
    SIDECHAIN_RULE + ". Only writing ABOUT it? Say it without the flag word \u2014 this rung reads the shell too, and " +
    "lifts only text it can PROVE is data (a script body, a `cat >` body)."
  );
}

export function judge(facts: Facts, host: Host): Verdict {
  const agent = host.fact("payload", "agent_id");
  if (typeof agent !== "string" || agent.replace(PY_STRIP, "") === "") return ABSTAIN;
  if (facts.command === null) throw new TypeError("the call carries no command text");
  if (!facts.command.includes("wait")) return ABSTAIN;
  for (const c of host.fact("shell.parse").commands) {
    if (c.origin === "remote" || !PROGRAMS.includes(c.program)) continue;
    const words = c.args.map((w) => w.text);
    const arms = words.includes("--follow") || words.includes("--replace");
    if (words.length >= 2 && words[0] === "chat" && words[1] === "wait" && arms &&
        !words.some((w) => w === "-h" || w === "--help")) {
      const seat = host.fact("seat.chat_name");
      if (seat !== null && typeof seat !== "string") throw new TypeError("seat.chat_name is not a name");
      return { kind: "refuse", reason: refusal(seat) };
    }
  }
  return ABSTAIN;
}
