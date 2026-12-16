// fleetd/hooks/rungs/compaction_block.py as a hosted rule: the carry block after a compact or a resume.
//
// The rung's own decision is its gate (a compact or a resume of the main thread) and its `if text`; the carry itself is
// `compaction.for_hook(payload)`, the `compaction.carry` fact.
//
// Whenever the gate passes, carry or none, the rung restarts the seat's refocus count once its answer has left
// (`caller.after(compaction.restart_count(session_id))`): the `reset_counter` effect, which `restart_count` makes only
// for a session id that is a non-empty string.
//
// An unreadable fact defers the whole call. A throw whose message contains `not_moved:`, or a value with a `not_moved`
// field, becomes `{kind:"cannot_decide", why:"not_moved:<reason>"}`. Any other throw stays a throw.
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "compaction-block",
  events: ["SessionStart"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:source", "payload:agent_id", "compaction.carry", "payload:session_id"],
  effects: ["reset_counter", "consume_nag", "commit_skill_receipt"],
};

const ABSTAIN: Verdict = { kind: "abstain" };

/** Python's truth of a JSON value. */
function truthy(value: Json): boolean {
  if (value === null) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

/** A fact value's `not_moved` field, as `not_moved:<reason>`. */
function notMovedField(value: Json): string | null {
  if (value === null || typeof value !== "object" || Array.isArray(value) || !("not_moved" in value)) return null;
  const why = value.not_moved;
  if (typeof why !== "string" || why === "") return null;
  return why.startsWith("not_moved:") ? why : "not_moved:" + why;
}

/** A thrown fact error whose message contains `not_moved:`. */
function thrownNotMoved(raised: unknown): string | null {
  const msg =
    raised !== null && typeof raised === "object" && "message" in raised
      ? String((raised as { readonly message: unknown }).message)
      : String(raised);
  const at = msg.indexOf("not_moved:");
  return at >= 0 ? msg.slice(at) : null;
}

function judgeCarry(_facts: Facts, host: Host): Verdict {
  const source = host.fact("payload", "source");
  const sourceMoved = notMovedField(source);
  if (sourceMoved !== null) return { kind: "cannot_decide", why: sourceMoved };
  if (source !== "compact" && source !== "resume") return ABSTAIN;
  // Python's `payload.get("agent_id")` as a truth: any non-empty value is a subagent's start.
  const agent = host.fact("payload", "agent_id");
  const agentMoved = notMovedField(agent);
  if (agentMoved !== null) return { kind: "cannot_decide", why: agentMoved };
  if (truthy(agent)) return ABSTAIN;
  const carry = host.fact("compaction.carry");
  const carryMoved = notMovedField(carry);
  if (carryMoved !== null) return { kind: "cannot_decide", why: carryMoved };
  if (typeof carry !== "object" || carry === null || Array.isArray(carry) || typeof carry.text !== "string") {
    throw new TypeError("compaction.carry is not text");
  }
  const session = host.fact("payload", "session_id");
  const sessionMoved = notMovedField(session);
  if (sessionMoved !== null) return { kind: "cannot_decide", why: sessionMoved };
  const effects: Effect[] =
    typeof session === "string" && session !== ""
      ? [{ op: "reset_counter", args: { counter: "refocus.turns", session } }]
      : [];
  const nag = (carry as { readonly nag_consume?: Json }).nag_consume;
  if (nag !== undefined && nag !== null && typeof nag === "object" && !Array.isArray(nag)) {
    const n = nag as { readonly session?: Json; readonly dev?: Json; readonly ino?: Json; readonly size?: Json; readonly mtime_ns?: Json };
    if (
      typeof n.session === "string" &&
      n.session !== "" &&
      typeof n.dev === "number" &&
      typeof n.ino === "number" &&
      typeof n.size === "number" &&
      typeof n.mtime_ns === "number"
    ) {
      effects.push({
        op: "consume_nag",
        args: { session: n.session, dev: n.dev, ino: n.ino, size: n.size, mtime_ns: n.mtime_ns },
      });
    }
  }
  const receipt = (carry as { readonly skill_receipt?: Json }).skill_receipt;
  if (receipt !== undefined && receipt !== null && typeof receipt === "object" && !Array.isArray(receipt)) {
    const r = receipt as { readonly session?: Json; readonly identity?: Json; readonly skills?: Json };
    if (
      typeof r.session === "string" &&
      r.session !== "" &&
      typeof r.identity === "string" &&
      r.identity !== "" &&
      Array.isArray(r.skills) &&
      r.skills.length > 0 &&
      r.skills.every((s) => typeof s === "string" && s !== "")
    ) {
      effects.push({
        op: "commit_skill_receipt",
        args: { session: r.session, identity: r.identity, skills: r.skills as readonly string[] },
      });
    }
  }
  return carry.text ? { kind: "note", text: carry.text, effects } : { kind: "abstain", effects };
}

export function judge(facts: Facts, host: Host): Verdict {
  try {
    return judgeCarry(facts, host);
  } catch (raised) {
    const why = thrownNotMoved(raised);
    if (why !== null) return { kind: "cannot_decide", why };
    throw raised;
  }
}
