import type { Effect, Facts, Host, Json, RungDescriptor, SessionState, Verdict } from "./host.d.ts";

export const descriptor: RungDescriptor = {
  id: "owing-stop",
  events: ["Stop"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "seat.of",
    "payload:stop_hook_active",
    "payload:session_id",
    "payload:agent_id",
    "setting:capacity.teammate_families",
    "capacity.read",
    "width.owing",
    "seat.fresh_start_drain",
    "state.session",
    "subagents.live",
    "subagent_cap.limit",
  ],
  effects: ["set_state"],
};

const RULE = "owing-stop";
const MAX_MARKS = 128;
const ABSTAIN: Verdict = { kind: "abstain" };
const TAG = "[fleet owing-stop] ";
const WHITE_EDGE = /^[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+|[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/gu;
type Map = { readonly [key: string]: Json };

function dict(value: Json | undefined): Map | null {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value) ? (value as Map) : null;
}

function text(value: Json | undefined): string {
  return typeof value === "string" ? value : "";
}

function numberOf(value: Json | undefined): number {
  return typeof value === "number" ? value : 0;
}

/** A setting, or `fallback` where it reads null (teammate_note.ts's `setting`). */
function setting(host: Host, key: string, fallback: Json): Json {
  const value = host.fact("setting", key);
  return value === null ? fallback : value;
}

function words(host: Host, key: string, fallback: string[]): string[] {
  const value = setting(host, key, fallback);
  return Array.isArray(value) ? value.map((w) => String(w).toLowerCase()) : fallback;
}

function seatsOf(reading: Map): Map[] {
  const room = dict(reading["seats_room"] ?? null);
  const listed = room === null ? null : room["seats"];
  return (Array.isArray(listed) ? listed : []).map(dict).filter((s): s is Map => s !== null);
}

/** The deficit's held row ids, oldest first; `task` stands in for a fact older than the `held` field. */
function heldRows(deficit: { readonly task: string; readonly held: readonly string[] }): string[] {
  const raw: readonly Json[] = Array.isArray(deficit.held) ? deficit.held : [];
  const rows: string[] = [];
  for (const id of raw) {
    if (typeof id === "string" && id !== "" && !rows.includes(id)) rows.push(id);
  }
  if (rows.length === 0 && typeof deficit.task === "string" && deficit.task !== "") rows.push(deficit.task);
  return rows;
}

/** The row ids this session's stops already named (stop_quiet.ts's marks shape: a plain list under `said`). */
function saidRows(state: Json): string[] {
  if (state === null) return [];
  const obj = dict(state);
  if (obj === null || !Array.isArray(obj["said"])) throw new TypeError("the owing-stop state is not its own shape");
  return obj["said"].map((m) => {
    if (typeof m !== "string") throw new TypeError("the owing-stop state is not its own shape");
    return m;
  });
}

/** The key the host keeps a rule's state under, as `set_state` names it (session_state.rs `SessionKey::from_payload`). */
function stateSession(host: Host): string | null {
  const raw: Json = host.fact("payload", "session_id") ?? null;
  if (typeof raw === "string") return raw === "" ? null : raw;
  if (raw === null || raw === false || (typeof raw === "number" && raw === 0)) return null;
  return JSON.stringify(raw);
}

/** The sidechain agent of that key: `agent_id` trimmed of White_Space, or none. */
function stateAgent(host: Host): string | null {
  const raw: Json = host.fact("payload", "agent_id") ?? null;
  if (typeof raw !== "string") return null;
  const trimmed = raw.replace(WHITE_EDGE, "");
  return trimmed === "" ? null : trimmed;
}

function reasonText(seat: string, owes: number, fresh: readonly string[], block: boolean): string {
  const lanes = Math.trunc(owes);
  return TAG + seat + " owes " + String(lanes) + " idle lane" + (lanes === 1 ? "" : "s") +
    " beside held row" + (fresh.length === 1 ? "" : "s") + " " + fresh.join(", ") +
    " that nothing is running. Before this Stop ends, spawn helpers on them — one Agent per row " +
    "(or `fab dispatch send <seat> <lane> '<message>' --ref TIP --kind build --new-work`)" +
    (block ? ", or record a proven block on each (`fab task comment <row> \"BLOCKED: waits for task/N: <why>\"`; a seat's name, live:SHA or at:TIME may stand in place of task/N)" : "") +
    ". This hold is once per held row; a re-stop passes.";
}

export function judge(_facts: Facts, host: Host): Verdict {
  // The Stop a held Stop already kept going: pass it, as stop_clean's re-stop and hub_load_guard do.
  if (host.fact("payload", "stop_hook_active") === true) return ABSTAIN;
  // The seat's lanes are the seat's to fill: a helper has one row, and a hold on its Stop told it to spawn for all the others.
  if (stateAgent(host) !== null) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of || typeof of.seat !== "string" || of.seat === "") return ABSTAIN;
  const seat = of.seat;
  const deficit = host.fact("width.owing").find((d) => d.seat === seat && numberOf(d.owes) > 0);
  if (deficit === undefined) return ABSTAIN;
  const held = heldRows(deficit);
  if (held.length === 0) return ABSTAIN;
  const drain = dict(host.fact("seat.fresh_start_drain", seat));
  if (drain !== null && drain["state"] === "draining") return ABSTAIN;
  const snap: SessionState = host.fact("state.session", RULE);
  if (typeof snap.version !== "number" || typeof snap.now !== "number") throw new TypeError("state.session is not a SessionState");
  const said = saidRows(snap.state);
  const fresh = held.filter((id) => !said.includes(id));
  if (fresh.length === 0) return ABSTAIN;
  const reading = dict(host.fact("capacity.read", seat));
  if (reading === null) return ABSTAIN;
  // The teammate_note.ts:111 check: the seat's own board row is an always-on family, with room above 0 — the board's
  // room is also where the local meter's stepped-down ceiling lands, so a full card reads 0 and stays quiet.
  const mates = words(host, "capacity.teammate_families", ["savant", "qwen4", "devin"]);
  const ownRow = seatsOf(reading).find((s) => s["name"] === seat);
  if (ownRow === undefined) return ABSTAIN;
  const familyOf = (s: Map): string => (text(s["family"]) || text(s["name"])).toLowerCase();
  if (!mates.some((f) => familyOf(ownRow).includes(f))) return ABSTAIN;
  if (!(numberOf(ownRow["room"]) > 0)) return ABSTAIN;
  const lim = host.fact("subagent_cap.limit", seat);
  const cap = "raised" in lim ? null : lim.limit;
  let told = numberOf(deficit.owes);
  let block = true;
  if (typeof cap === "number") {
    const census = host.fact("subagents.live", { enough: cap });
    if (census.live !== null) {
      const free = cap - census.live;
      told = Math.min(told, free);
      if (told <= 0) return ABSTAIN;
      block = free >= fresh.length;
    }
  }
  const next = said.slice();
  for (const id of fresh) {
    if (!next.includes(id)) next.push(id);
  }
  while (next.length > MAX_MARKS) next.shift();
  const effects: Effect[] = [{
    op: "set_state",
    args: { rule: RULE, session: stateSession(host), agent: stateAgent(host), expect: snap.version, value: { said: next } },
  }];
  return { kind: "refuse", reason: reasonText(seat, told, fresh, block), name: "owing-stop", effects };
}
