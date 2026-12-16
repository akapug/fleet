// fleetd/hooks/rungs/refocus.py as a hosted rule: the open directives, the owner's questions, and the refocus line
// on a prompt, and an act's scope note beside a directive it narrows.
//
// The rung's own decision is which leg runs (the event), its `if line`, and the order it joins the three prompt
// lines in. Each line is a subsystem's: `directives.scope_note(call)`, `directives.prompt_lines(payload)`,
// `owneraskprompt.prompt_lines(payload)` and `compaction.refocus_turn(payload)`, asked as the facts of those names.
//
// The counter (`set_counter`), scope latch (`mark_scope_note`), and warm goal cursor (`keep_goal_cursor`) are all
// expressed as effects; `refocus.turn` resolves both the harness `/goal` (via warm cursor) and task-ledger fallback
// natively, and `ownerask.prompt_lines` resolves both empty and matched owner-ask lines natively (only stale cites
// still defer).
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "refocus",
  events: [
    "UserPromptSubmit",
    "PreToolUse:Bash",
    "PreToolUse:Monitor",
    "PreToolUse:Agent",
    "PreToolUse:Task",
    "PreToolUse:Workflow",
  ],
  phase: "judge",
  cost: "cheap",
  facts: ["directives.scope_note", "directives.prompt_lines", "ownerask.prompt_lines", "refocus.turn"],
  effects: ["set_counter", "mark_scope_note", "keep_goal_cursor"],
};

const ABSTAIN: Verdict = { kind: "abstain" };

/** A fact value's `not_moved` field, as `not_moved:<reason>`. */
function notMovedField(value: Json): string | null {
  if (value === null || typeof value !== "object" || Array.isArray(value) || !("not_moved" in value)) return null;
  const why = value.not_moved;
  if (typeof why !== "string" || why === "") return null;
  return why.startsWith("not_moved:") ? why : "not_moved:" + why;
}

/** A thrown fact error whose message contains `not_moved:`. Any other throw stays a throw. */
function thrownNotMoved(raised: unknown): string | null {
  const msg =
    raised !== null && typeof raised === "object" && "message" in raised
      ? String((raised as { readonly message: unknown }).message)
      : String(raised);
  const at = msg.indexOf("not_moved:");
  return at >= 0 ? msg.slice(at) : null;
}

function asked(host: Host, name: "directives.scope_note" | "directives.prompt_lines" | "ownerask.prompt_lines" | "refocus.turn"): Json {
  switch (name) {
    case "directives.scope_note":
      return host.fact(name) as unknown as Json;
    case "directives.prompt_lines":
      return host.fact(name) as unknown as Json;
    case "ownerask.prompt_lines":
      return host.fact(name) as unknown as Json;
    case "refocus.turn":
      return host.fact(name) as unknown as Json;
  }
}

function readFact(host: Host, name: "directives.scope_note" | "directives.prompt_lines" | "ownerask.prompt_lines" | "refocus.turn"): Json {
  let value: Json;
  try {
    value = asked(host, name);
  } catch (raised) {
    const why = thrownNotMoved(raised);
    if (why !== null) {
      const deferral: { readonly defer: string } = { defer: why };
      throw deferral;
    }
    throw raised;
  }
  const moved = notMovedField(value);
  if (moved !== null) {
    const deferral: { readonly defer: string } = { defer: moved };
    throw deferral;
  }
  return value;
}

function deferred(raised: unknown): string | null {
  if (raised !== null && typeof raised === "object" && "defer" in raised) {
    const why = (raised as { readonly defer?: unknown }).defer;
    if (typeof why === "string") return why;
  }
  return null;
}

function withEffects(verdict: Verdict, effects: readonly Effect[]): Verdict {
  if (effects.length === 0) return verdict;
  if (verdict.kind === "note") return { kind: "note", text: verdict.text, effects };
  return { kind: "abstain", effects };
}

function scopeObject(value: Json): value is {
  readonly line: string;
  readonly session: string;
  readonly steer: string;
  readonly agent?: string | null;
} {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false;
  const row = value as { readonly [key: string]: Json };
  if (typeof row.line !== "string" || typeof row.session !== "string" || typeof row.steer !== "string") return false;
  return row.agent === undefined || row.agent === null || typeof row.agent === "string";
}

function judgeScope(host: Host): Verdict {
  const note = readFact(host, "directives.scope_note");
  if (typeof note === "string" || note === null) {
    const line = note ?? "";
    return line ? { kind: "note", text: line } : ABSTAIN;
  }
  if (!scopeObject(note)) throw new TypeError("directives.scope_note is not text");
  const effects: Effect[] = [];
  if (note.session !== "" && note.steer !== "") {
    effects.push({
      op: "mark_scope_note",
      args: { session: note.session, agent: note.agent ?? null, steer: note.steer },
    });
  }
  return withEffects(note.line ? { kind: "note", text: note.line } : ABSTAIN, effects);
}

function textOf(value: Json, name: string): { readonly text: string; readonly teach: boolean; readonly bind: boolean } {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new TypeError(name + " is not text");
  }
  const row = value as { readonly text?: Json; readonly teach?: Json; readonly bind?: Json };
  if (typeof row.text !== "string") throw new TypeError(name + " is not text");
  return { text: row.text, teach: row.teach === true, bind: row.bind === true };
}

function counterWrite(value: Json | undefined): { readonly session: string; readonly expect: number; readonly value: number } | null {
  if (value === undefined || value === null || typeof value !== "object" || Array.isArray(value)) return null;
  const row = value as { readonly session?: Json; readonly expect?: Json; readonly value?: Json };
  if (typeof row.session !== "string" || row.session === "" || typeof row.expect !== "number" || typeof row.value !== "number") {
    return null;
  }
  return { session: row.session, expect: row.expect, value: row.value };
}

function judgePrompt(host: Host): Verdict {
  const prompt = textOf(readFact(host, "directives.prompt_lines"), "directives.prompt_lines");
  // The session bind and the teach (`prompt.bind`, `prompt.teach`) are the prompt's settlement's, written once the answer
  // has left: fleetd/hooks/settle.py `prompt` -> directives.py `settle_prompt`, the after-only op a native answer runs.
  const asks = textOf(readFact(host, "ownerask.prompt_lines"), "ownerask.prompt_lines");
  const turnValue = readFact(host, "refocus.turn");
  if (turnValue === null || typeof turnValue !== "object" || Array.isArray(turnValue)) {
    throw new TypeError("refocus.turn is not text");
  }
  const turn = turnValue as { readonly line?: Json; readonly write?: Json; readonly cursor?: Json; readonly due?: Json };
  if (typeof turn.line !== "string") throw new TypeError("refocus.turn is not text");
  const effects: Effect[] = [];
  const write = counterWrite(turn.write);
  if (write !== null) {
    effects.push({
      op: "set_counter",
      args: { counter: "refocus.turns", session: write.session, expect: write.expect, value: write.value },
    });
  }
  if (turn.cursor !== undefined && turn.cursor !== null && typeof turn.cursor === "object" && !Array.isArray(turn.cursor)) {
    const c = turn.cursor as { readonly session?: Json; readonly cursor?: Json };
    if (typeof c.session === "string" && c.session !== "" && c.cursor !== undefined) {
      effects.push({
        op: "keep_goal_cursor",
        args: { session: c.session, cursor: c.cursor },
      });
    }
  }
  const said = [prompt.text, asks.text, turn.line].filter((part) => part !== "");
  return withEffects(said.length > 0 ? { kind: "note", text: said.join("\n") } : ABSTAIN, effects);
}

export function judge(facts: Facts, host: Host): Verdict {
  try {
    return facts.event === "UserPromptSubmit" ? judgePrompt(host) : judgeScope(host);
  } catch (raised) {
    const why = deferred(raised) ?? thrownNotMoved(raised);
    if (why !== null) return { kind: "cannot_decide", why };
    throw raised;
  }
}
