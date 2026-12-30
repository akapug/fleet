import type { Effect, Facts, Host, Json, LaneRow, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "stop-quiet",
  events: ["PreToolUse:TaskStop"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:lane_ledger.stop_quiet", "setting:lane_ledger.stop_quiet_min", "payload:tool_input",
    "payload:session_id", "payload:agent_id", "lane.rows", "lane.dirty", "lane.stop_ordered", "state.session",
  ],
  effects: ["set_state"],
};

const RULE = "stop-quiet";
const MAX_MARKS = 64;
const ABSTAIN: Verdict = { kind: "abstain" };
const PY_BLANKS = /[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/;
const WHITE_EDGE = /^[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+|[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/gu;

type Mark = [string, number];
type DirtyRead = { readonly kind: "clean" | "unreadable" } | { readonly kind: "dirty"; readonly count: number; readonly files: readonly string[] };

function truthy(v: Json | undefined): boolean {
  if (v === null || v === undefined) return false;
  if (Array.isArray(v)) return v.length > 0;
  if (typeof v === "object") return Object.keys(v).length > 0;
  return v !== false && v !== 0 && v !== "";
}

function isObject(v: Json): v is { readonly [k: string]: Json } {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function str(v: Json): string {
  if (typeof v === "string") return v;
  if (typeof v === "number" && Number.isInteger(v)) return String(v);
  if (v === true) return "True";
  throw new TypeError("a lane label is not text: " + JSON.stringify(v));
}

function collapse(raw: Json, width: number): string {
  const text = str(raw).split(PY_BLANKS).filter((w) => w !== "").join(" ");
  const cps = Array.from(text);
  return cps.length <= width ? text : cps.slice(0, width - 1).join("") + "~";
}

function pyRepr(s: string): string {
  const q = s.includes("'") && !s.includes('"') ? '"' : "'";
  let out = q;
  for (const ch of s) {
    out += ch === "\\" ? "\\\\" : ch === q ? "\\" + q : ch === "\n" ? "\\n" : ch === "\r" ? "\\r" : ch === "\t" ? "\\t" : ch;
  }
  return out + q;
}

function parseDirty(raw: Json): DirtyRead {
  if (!isObject(raw)) return { kind: "unreadable" };
  const count = raw.dirty;
  const files = raw.dirty_files;
  if (typeof count !== "number" || !Number.isFinite(count) || count < 0) return { kind: "unreadable" };
  if (count === 0) return Array.isArray(files) ? { kind: "clean" } : { kind: "unreadable" };
  const names: string[] = [];
  if (Array.isArray(files)) {
    for (const entry of files) {
      if (typeof entry !== "string") continue;
      const cps = Array.from(entry);
      const name = (cps.length > 3 && cps[2] === " " ? cps.slice(3).join("") : entry).trim();
      if (name !== "") names.push(name);
    }
  }
  return { kind: "dirty", count: Math.trunc(count), files: names };
}

function refusalText(row: LaneRow, window: number, dirty: DirtyRead): string {
  const age = typeof row.last_say_age_s === "number" ? Math.floor(row.last_say_age_s / 60) + " min" : "an unknown age";
  const said = !truthy(row.last_say_read) ? "?" : truthy(row.last_say) ? collapse(row.last_say ?? "", 80) : "(no assistant line yet)";
  const folder = row.folder ?? row.worktree;
  const where = folder ? " (it stands in " + folder + ")" : "";
  let about = "its worktree could not be read for uncommitted files" + where + ", and stopping it may leave work uncommitted";
  if (dirty.kind === "dirty") {
    const shown = dirty.files.slice(0, 5);
    const more = dirty.count - shown.length;
    const names = shown.length > 0 ? " (" + shown.join(", ") + (more > 0 ? ", +" + more : "") + ")" : "";
    about = "it has " + dirty.count + (dirty.count === 1 ? " uncommitted file" : " uncommitted files") + names + (folder ? " in " + folder : "") + ", and stopping it leaves that work uncommitted";
  }
  return (
    collapse(truthy(row.label) ? row.label : "?", 40) + " said something " + age +
    " ago, inside lane_ledger.stop_quiet_min (" + Math.trunc(window) + " min): " + about +
    ". Its last line: " + pyRepr(said) + ". Wait for it to commit and land, or run the same stop again to stop it anyway."
  );
}

function marks(state: Json): Mark[] {
  if (state === null) return [];
  if (!isObject(state) || !Array.isArray(state.warned)) throw new TypeError("the stop-quiet state is not its own shape");
  return state.warned.map((m) => {
    if (!Array.isArray(m) || m.length !== 2 || typeof m[0] !== "string" || typeof m[1] !== "number") {
      throw new TypeError("the stop-quiet state is not its own shape");
    }
    return [m[0], m[1]];
  });
}

function stateSession(host: Host): string | null {
  const raw: Json = host.fact("payload", "session_id") ?? null;
  if (typeof raw === "string") return raw === "" ? null : raw;
  if (raw === null || raw === false || (typeof raw === "number" && raw === 0)) return null;
  return JSON.stringify(raw);
}

function stateAgent(host: Host): string | null {
  const raw: Json = host.fact("payload", "agent_id") ?? null;
  if (typeof raw !== "string") return null;
  const trimmed = raw.replace(WHITE_EDGE, "");
  return trimmed === "" ? null : trimmed;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const on = host.fact("setting", "lane_ledger.stop_quiet");
  if (!truthy(on === null ? true : on)) return ABSTAIN;
  const input = host.fact("payload", "tool_input");
  const tin = isObject(input) ? input : {};
  const taskRaw = truthy(tin.task_id) ? tin.task_id : tin.shell_id;
  if (typeof taskRaw !== "string" || !taskRaw) return ABSTAIN;
  const rows = host.fact("lane.rows");
  if (rows === null) return ABSTAIN;
  const row = rows.find((r) => r.agent === taskRaw || r.agent.slice(r.agent.lastIndexOf("/") + 1) === taskRaw);
  if (row === undefined || !truthy(row.last_say_read)) return ABSTAIN;
  const winRaw = host.fact("setting", "lane_ledger.stop_quiet_min");
  const window = winRaw === null || winRaw === undefined ? 10 : Number(winRaw);
  const windowS = window * 60;
  if (row.last_say_age_s === null || row.last_say_age_s === undefined || row.last_say_age_s >= windowS) return ABSTAIN;
  // The owner's own newest turn ordered this stop ("stop the dirty live helper now"): it goes through at once. A turn
  // that orders nothing, or cannot be read, keeps the one-time refusal below.
  if (truthy(host.fact("lane.stop_ordered"))) return ABSTAIN;
  const dirty = parseDirty(host.fact("lane.dirty", { agent: row.agent, fresh_clean: true }));
  if (dirty.kind === "clean") return ABSTAIN;
  const snap = host.fact("state.session", RULE);
  if (typeof snap.version !== "number" || typeof snap.now !== "number") throw new TypeError("state.session is not a SessionState");
  const now = snap.now;
  const prior = marks(snap.state);
  const fresh = (m: Mark): boolean => now >= m[1] && (now - m[1]) < windowS;
  if (prior.some((m) => m[0] === row.agent && fresh(m))) return ABSTAIN;
  const warned = prior.filter((m) => m[0] !== row.agent && fresh(m));
  warned.push([row.agent, now]);
  while (warned.length > MAX_MARKS) warned.shift();
  const effects: Effect[] = [{ op: "set_state", args: { rule: RULE, session: stateSession(host), agent: stateAgent(host), expect: snap.version, value: { warned } } }];
  return { kind: "refuse", reason: refusalText(row, window, dirty), effects };
}
