import type { Effect, Facts, Host, Json, RungDescriptor, ShellCommand, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "hub-load-guard",
  events: ["Stop", "PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:hub_load_guard.enabled",
    "setting:hub_load_guard.words",
    "setting:hub_load_guard.roles",
    "setting:hub_load_guard.seats",
    "setting:hub_load_guard.command",
    "setting:hub_load_guard.ledger_path",
    "setting:hub_load_guard.shell_acts",
    "payload:stop_hook_active",
    "payload:last_assistant_message",
    "payload:transcript_path",
    "payload:session_id",
    "payload:agent_id",
    "env:FLEET_SEAT_ROLE",
    "shell.parse",
    "seat.of",
    "seat.chat_name",
    "seat.record",
    "saiddone.turn",
    "quote.key",
    "door.said",
  ],
  effects: ["mark_scope_note"],
};

const TAG = "[fleet hub-load-guard]";
const ABSTAIN: Verdict = { kind: "abstain" };
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];
// The reaper ledger the refusal names, read from hub_load_guard.ledger_path (a local override on the hub sets the
// real path; the shipped default is neutral, no hard-coded host path). The command is tail -n 3 of that path.
const DEFAULT_LEDGER_PATH = "~/.local/state/fleet/runaway-reaper/hub-load-ledger.tsv";
const TURN_SCAN_BYTES = 262144;

const VALUE_FLAGS: readonly string[] = [
  "--room", "-r", "--sock", "--as", "--seat", "--to", "--reply-to", "--kind", "--thread",
  "--from", "--limit", "--after", "--id", "--format", "--file", "-f",
];

// Quantitative figure matchers for the four required reaper axes. Tight enough that prose naming the labels
// without numbers never satisfies a figure, while matching all real ledger/reaper/digest phrasings.
const FIG_BUSY = /(?:\bbusy\s*(?:[:=]\s*)?\d|\b\d+(?:\.\d+)?(?:\s*(?:\/|of)\s*\d+)?\s+cores\s+busy\b)/i;
const FIG_VISIBLE = /\bvisible(?:\s+(?:processes|procs))?\s*(?:[:=]\s*)?\d/i;
const FIG_UNATTRIBUTED = /\bunattributed(?:\s*\(?short[- ]lived\)?)?\s*(?:[:=]\s*)?\d/i;
const FIG_BIRTHS = /(?:\bbirths\s*(?:[:=]\s*)?\d|\b\d[\d,]*(?:\.\d+)?\s+births(?:\/s)?\b)/i;

const FIGURES: readonly (readonly [string, RegExp])[] = [
  ["busy", FIG_BUSY],
  ["visible", FIG_VISIBLE],
  ["unattributed", FIG_UNATTRIBUTED],
  ["births", FIG_BIRTHS],
];

function isObject(value: Json | undefined): value is { readonly [key: string]: Json } {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value);
}

function isAsciiLetter(code: number): boolean {
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122);
}

function settingWords(host: Host, key: string): readonly string[] {
  const value = host.fact("setting", key);
  if (typeof value === "string") {
    const trimmed = value.trim();
    return trimmed ? [trimmed] : [];
  }
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (let i = 0; i < value.length; i++) {
    const item = value[i];
    const s = (typeof item === "string" ? item : String(item)).trim();
    if (s) out.push(s);
  }
  return out;
}

function settingLedgerPath(host: Host): string {
  const raw = host.fact("setting", "hub_load_guard.ledger_path");
  if (typeof raw === "string" && raw.trim() !== "") return raw.trim();
  return DEFAULT_LEDGER_PATH;
}

function settingCommand(host: Host): string {
  const raw = host.fact("setting", "hub_load_guard.command");
  if (typeof raw === "string" && raw.trim() !== "") return raw.trim();
  return `tail -n 3 ${settingLedgerPath(host)}`;
}

function escapeRe(text: string): string {
  return text.replace(/[\\^$.*+?()[\]{}|-]/g, "\\$&");
}

/** A cause said in words. The noun alone ("asks for a cause") claims none. */
const CAUSE = /\b(?:because|due to|caus(?:ed|ing) by|the cause (?:is|was)|causes|driven by|comes? from|came from|mostly from|explains|why|culprit|to blame)\b|\bit(?: is|'s|\u2019s) [^.!?\n]{0,80}, not\b/i;
const QUOTES = "\"'`\u201c\u201d";

/** A cause stands in the line that holds `low[start, end)`, and the phrase is no quoted name ("hub load", a rule). */
function causeBeside(low: string, start: number, end: number): boolean {
  if (start > 0 && end < low.length && QUOTES.includes(low[start - 1]) && QUOTES.includes(low[end])) return false;
  const to = low.indexOf("\n", end);
  return CAUSE.test(low.slice(low.lastIndexOf("\n", start) + 1, to < 0 ? low.length : to));
}

/** First configured hub-load phrase with a cause beside it, matched with letter boundaries (so `load` matches
 *  `load`, `load5`, `HUB_LOAD` while never matching `download`, `payload`, `reload`, `workload`, `loaded`; `pinned` never matches `unpinned`). */
function matchedTrigger(text: string, words: readonly string[]): string | null {
  const low = text.toLowerCase();
  for (let i = 0; i < words.length; i++) {
    const phrase = words[i];
    const lp = phrase.toLowerCase();
    const parts = lp.split(/\s+/).filter((p) => p !== "");
    if (parts.length === 0) continue;
    if (low.indexOf(parts[0]) < 0) continue;
    const pattern = parts.map(escapeRe).join("\\s+");
    const re = new RegExp(pattern, "g");
    let m: RegExpExecArray | null;
    while ((m = re.exec(low)) !== null) {
      const start = m.index;
      const end = start + m[0].length;
      const leftOk = start === 0 || !isAsciiLetter(low.charCodeAt(start - 1));
      const rightOk = end >= low.length || !isAsciiLetter(low.charCodeAt(end));
      if (leftOk && rightOk && causeBeside(low, start, end)) return phrase;
      re.lastIndex = start + 1;
    }
  }
  return null;
}

/** Match a local shell command against configured shell acts (e.g. `fleet chat post`, `fleet chat dm`),
 *  returning the index in `argv` past the matched verb prefix, or -1 if it does not match. */
function actPrefixLen(argv: readonly string[], acts: readonly string[]): number {
  for (let i = 0; i < acts.length; i++) {
    const parts = acts[i].split(/\s+/).filter((p) => p !== "");
    if (parts.length === 0 || argv.length < parts.length) continue;
    let ok = true;
    for (let j = 0; j < parts.length; j++) {
      if (argv[j] !== parts[j]) {
        ok = false;
        break;
      }
    }
    if (ok) return parts.length;
  }
  return -1;
}

/** Extract piped upstream message text from `echo`, `printf`, or `cat` feeding `fleet chat post`. */
function pipedText(upstream: ShellCommand): string {
  const out: string[] = [];
  if (upstream.stdin_body) out.push(upstream.stdin_body[0]);
  const prog = upstream.program;
  const args = upstream.args.map((w) => w.text);
  if (prog === "echo") {
    let i = 0;
    while (i < args.length && /^-[neE]+$/.test(args[i])) i++;
    if (i < args.length) out.push(args.slice(i).join(" "));
  } else if (prog === "printf") {
    let i = 0;
    if (i < args.length && args[i] === "--") i++;
    if (i + 1 < args.length) {
      // Skip the format string (e.g. '%s\n') and collect the formatted operands.
      out.push(args.slice(i + 1).join(" "));
    } else if (i < args.length) {
      out.push(args[i]);
    }
  }
  return out.join("\n").trim();
}

/** Extract chat-post body text from a `PreToolUse:Bash|Monitor` call, or null when the call posts no chat. */
function chatPostText(host: Host, acts: readonly string[]): string | null {
  if (acts.length === 0) return null;
  const parsed = host.fact("shell.parse");
  const commands = parsed.commands;
  const sent: string[] = [];
  for (let idx = 0; idx < commands.length; idx++) {
    const c = commands[idx];
    if (c.origin === "remote") continue;
    const argv = [c.program, ...c.args.map((w) => w.text)];
    const skip = actPrefixLen(argv, acts);
    if (skip < 0) continue;
    const pos: string[] = [];
    let afterDashDash = false;
    for (let i = skip; i < argv.length; i++) {
      const w = argv[i];
      if (!afterDashDash && w === "--") {
        afterDashDash = true;
        continue;
      }
      if (!afterDashDash && w.startsWith("-")) {
        if (w === "-") continue;
        if (!w.includes("=") && VALUE_FLAGS.includes(w)) {
          i += 1;
        }
        continue;
      }
      if (w.trim() !== "") pos.push(w);
    }
    if (pos.length > 0) sent.push(pos.join("\n"));
    if (c.stdin_body && c.stdin_body[0].trim() !== "") sent.push(c.stdin_body[0]);
    if (c.piped_from !== null && c.piped_from >= 0 && c.piped_from < commands.length) {
      const piped = pipedText(commands[c.piped_from]);
      if (piped !== "") sent.push(piped);
    }
  }
  const joined = sent.join("\n").trim();
  return joined !== "" ? joined : null;
}

/** Resolve whether this caller is covered by `hub_load_guard.roles` / `hub_load_guard.seats`. */
function isGuardedSeat(host: Host): boolean {
  const roles = settingWords(host, "hub_load_guard.roles").map((r) => r.toLowerCase());
  const seats = settingWords(host, "hub_load_guard.seats").map((s) => s.toLowerCase());
  if (roles.includes("*") || seats.includes("*")) return true;

  const envRole = host.fact("env", "FLEET_SEAT_ROLE");
  if (typeof envRole === "string" && roles.includes(envRole.trim().toLowerCase())) return true;

  const of = host.fact("seat.of");
  let seat: string | null = !("not_moved" in of) && typeof of.seat === "string" && of.seat.trim() !== ""
    ? of.seat.trim()
    : null;
  if (seat === null) {
    const cn = host.fact("seat.chat_name");
    if (typeof cn === "string" && cn.trim() !== "") seat = cn.trim();
  }
  if (seat === null) return false;
  if (seats.includes(seat.toLowerCase())) return true;

  const rec = host.fact("seat.record", seat);
  if (!isObject(rec) || "not_moved" in rec) return false;

  if (typeof rec.role === "string" && roles.includes(rec.role.trim().toLowerCase())) return true;
  if (Array.isArray(rec.roles)) {
    for (let i = 0; i < rec.roles.length; i++) {
      const r = rec.roles[i];
      if (typeof r === "string" && roles.includes(r.trim().toLowerCase())) return true;
    }
  }
  if (Array.isArray(rec.tags)) {
    for (let i = 0; i < rec.tags.length; i++) {
      const t = rec.tags[i];
      if (typeof t === "string" && roles.includes(t.trim().toLowerCase())) return true;
    }
  }
  if (isObject(rec.launch_env)) {
    const lrole = rec.launch_env["FLEET_SEAT_ROLE"];
    if (typeof lrole === "string" && roles.includes(lrole.trim().toLowerCase())) return true;
  }
  return false;
}

function missingFigures(text: string): string[] {
  const missing: string[] = [];
  for (let i = 0; i < FIGURES.length; i++) {
    if (!FIGURES[i][1].test(text)) missing.push(FIGURES[i][0]);
  }
  return missing;
}

interface TurnInfo {
  readonly readText: string;
  readonly turnId: string | null;
}

/** Read this turn's prompt and tool-result text (plus turn id) from `saiddone.turn`, or null when unavailable. */
function readCurrentTurn(host: Host): TurnInfo | null {
  const tpath = host.fact("payload", "transcript_path");
  if (typeof tpath !== "string" || tpath.trim() === "") return null;
  const turn = host.fact("saiddone.turn", { path: tpath, scan_bytes: TURN_SCAN_BYTES, whole: true });
  if (!isObject(turn)) return null;

  if (Array.isArray(turn.agy)) {
    const chunks: string[] = [];
    let turnId: string | null = null;
    for (let i = 0; i < turn.agy.length; i++) {
      const row = turn.agy[i];
      if (!isObject(row)) continue;
      if (turnId === null && row.type === "USER_INPUT" && typeof row.step_index === "number") {
        turnId = "agy:" + String(row.step_index);
      }
      if (row.type !== "PLANNER_RESPONSE" && typeof row.content === "string" && row.content !== "") {
        chunks.push(row.content);
      }
    }
    return { readText: chunks.join("\n"), turnId };
  }

  const chunks: string[] = [];
  if (typeof turn.prompt === "string" && turn.prompt !== "") chunks.push(turn.prompt);
  if (isObject(turn.results)) {
    const keys = Object.keys(turn.results);
    for (let i = 0; i < keys.length; i++) {
      const v = turn.results[keys[i]];
      if (typeof v === "string" && v !== "") chunks.push(v);
    }
  }
  const turnId = typeof turn.prompt_id === "string" && turn.prompt_id.trim() !== ""
    ? turn.prompt_id.trim()
    : null;
  return { readText: chunks.join("\n"), turnId };
}

export function judge(facts: Facts, host: Host): Verdict {
  // Reversible only via boolean `hub_load_guard.enabled = false`; report-only is not an option.
  if (host.fact("setting", "hub_load_guard.enabled") === false) return ABSTAIN;

  const isStop = facts.event === "Stop";
  if (isStop && host.fact("payload", "stop_hook_active") === true) return ABSTAIN;

  let text: string | null = null;
  if (isStop) {
    const last = host.fact("payload", "last_assistant_message");
    if (typeof last === "string" && last.trim() !== "") text = last;
  } else if (facts.tool !== null && SHELL_TOOLS.includes(facts.tool)) {
    text = chatPostText(host, settingWords(host, "hub_load_guard.shell_acts"));
  }
  if (text === null) return ABSTAIN;

  const words = settingWords(host, "hub_load_guard.words");
  if (words.length === 0) return ABSTAIN;
  const trigger = matchedTrigger(text, words);
  if (trigger === null) return ABSTAIN;

  if (!isGuardedSeat(host)) return ABSTAIN;

  const missingInText = missingFigures(text);
  let turnInfo: TurnInfo | null = null;
  let notReadMissing: string[] = [];

  if (missingInText.length === 0) {
    turnInfo = readCurrentTurn(host);
    if (turnInfo === null) return ABSTAIN;
    notReadMissing = missingFigures(turnInfo.readText);
    if (notReadMissing.length === 0) return ABSTAIN;
  } else if (isStop) {
    turnInfo = readCurrentTurn(host);
  }

  const effects: Effect[] = [];
  if (isStop) {
    const latchKey = turnInfo !== null && turnInfo.turnId !== null
      ? "turn:" + turnInfo.turnId
      : "msg:" + host.fact("quote.key", text.trim().toLowerCase().replace(/\s+/g, " "));
    const steer = "hub-load-guard." + latchKey;
    if (host.fact("door.said", { steer })) return ABSTAIN;
    const rawSid = host.fact("payload", "session_id");
    const sid = typeof rawSid === "string" ? rawSid.trim() : "";
    const rawAgent = host.fact("payload", "agent_id");
    const agent = typeof rawAgent === "string" && rawAgent.trim() !== "" ? rawAgent.trim() : null;
    if (sid !== "") {
      effects.push({ op: "mark_scope_note", args: { session: sid, agent, steer } });
    }
  }

  const cmd = settingCommand(host);
  const stopTail = isStop
    ? " (Stop is refused once; a re-stop passes.)"
    : " Include busy/visible/unattributed/births from this turn's reading in the post.";
  const reason = missingInText.length > 0
    ? `${TAG} You gave a cause for the hub's load (matched: ${trigger}) without the four reaper figures (missing: ${missingInText.join(", ")}). Run \`${cmd}\` first and cite busy/visible/unattributed/births read this turn.${stopTail}`
    : `${TAG} You gave a cause for the hub's load (matched: ${trigger}) with figures not read this turn (missing from this turn's tool output: ${notReadMissing.join(", ")}). Run \`${cmd}\` first and cite the current reading.${stopTail}`;

  return {
    kind: "refuse",
    reason,
    name: "hub-load-guard",
    effects: effects.length > 0 ? effects : undefined,
  };
}
