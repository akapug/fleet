// fleetd/hooks/rungs/lead_hand.py as a hosted rule: a seat that builds by hand hears it at the act, once per window.
//
// Ported by hand, line for line: what a hand act is (`hand_kind`: an edit, a heredoc that writes, `sed -i`, a test run),
// what scratch is (`scratch`, with Python's `os.path.join` and `normpath`), who hears it (`sidechain`, `seat_of`, `main_turn_only`) and the
// line. The world is asked as facts: the call's environment (`env`, what `caller.environ` holds), the shell reading
// (`shell.parse`, its local commands as `call.local()` keeps them), the seat (`seat.of`), the session's window (the
// host's `state.session`), the seat's subagent budget as the spawn door reads it (`subagent_cap.qualification`, judged as
// `subagent_cap.main_agent_only` judges it) and the live subagents (`subagents.live`).
//
// THE WINDOW IS THE HOST'S SESSION STATE. Python's rung keeps each session's row in memory (`_SESSIONS`: the act times
// and when the line was last said) and `count` steps it once per counted act. Here that row is the `state.session`
// value `{acts, said}`, stepped the same way at the host's clock and written back with `set_state` (compare-and-set on
// the version read), so the count lives where the answer is made. A row this rule cannot read, or a window past
// WINDOW_HELD acts (the host's per-entry bound), defers: `not_moved:lead-hand.window`.
import type { Effect, Facts, Host, Json, RungDescriptor, SessionState, ShellCommand, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "lead-hand",
  events: [
    "PostToolUse:Edit", "PostToolUse:Write", "PostToolUse:NotebookEdit", "PostToolUse:MultiEdit", "PostToolUse:Bash",
    "PostToolUseFailure:Bash",
  ],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:lead.hand_steer_enabled", "setting:lead.hand_scratch", "setting:lead.hand_steer", "payload:agent_id",
    "payload:transcript_path", "payload:session_id", "env", "shell.parse", "seat.of",
    "setting:lead.hand_window_s", "setting:lead.hand_edits_per_hour", "state.session", "subagent_cap.qualification",
    "subagents.live",
  ],
  effects: ["set_state"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** lead_hand.MAX_ACTS: the acts one session holds. */
const MAX_ACTS = 1024;
/** The acts one `state.session` entry holds under the host's per-entry bound (session_state.rs DEFAULT_MAX_ENTRY_BYTES,
 *  16 KiB, about 20 bytes an act); a window past it defers rather than drop an act Python would count. */
const WINDOW_HELD = 640;
const WINDOW_DEFER: Verdict = { kind: "cannot_decide", why: "not_moved:lead-hand.window" }; // recorded-literal: its own deferral code
// recorded-literal: lead_hand.py `main_turn_only`'s `except` tuple, FamilyUnknown (a ValueError) named as the fact names it
const CAUGHT: readonly string[] = ["OSError", "ValueError", "TypeError", "KeyError", "AttributeError", "FamilyUnknown"];
const EDIT_TOOLS: readonly string[] = ["Edit", "Write", "NotebookEdit", "MultiEdit"];
const WRITES: readonly string[] = [">", ">>", ">|", "<>"];
const IN_PLACE = /^(?:--in-place(?:=[^\n]*)?|-[a-zA-Z]*i[^\n]*)(?=\n?$)/u;
const SED_VALUED: readonly string[] = ["-e", "-f", "--expression", "--file", "-l", "--line-length"];
const PYTHON = /^python[\p{Nd}.]*(?=\n?$)/u;
const PY_WRITES = /\.write_(?:text|bytes)\(|open\([^)\n]*['"][wax]b?\+?['"]|\.write\(|shutil\.(?:copy|move)/u;
const PY_PATHS = /['"]([~/.$][^'"\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*|[\p{L}\p{N}_.-]+\/[^'"\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*)['"]/gu;
const VAR = /\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?/g;
const NOT_BLANK = /[^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/u;

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function pyFloat(n: number): string {
  if (Number.isNaN(n)) return "nan";
  if (!Number.isFinite(n)) return n > 0 ? "inf" : "-inf";
  const [mantissa, exp] = n.toExponential().split("e");
  const e = Number(exp);
  const digits = mantissa.replace("-", "").replace(".", "");
  const sign = n < 0 ? "-" : "";
  if (e < -4 || e >= 16) {
    const body = digits.length > 1 ? digits[0] + "." + digits.slice(1) : digits;
    return sign + body + "e" + (e < 0 ? "-" : "+") + String(Math.abs(e)).padStart(2, "0");
  }
  if (e < 0) return sign + "0." + "0".repeat(-e - 1) + digits;
  const whole = digits.length > e + 1 ? digits.slice(0, e + 1) + "." + digits.slice(e + 1) : digits + "0".repeat(e + 1 - digits.length) + ".0";
  return sign + whole;
}

function pyReprText(text: string): string {
  const quote = text.includes("'") && !text.includes('"') ? '"' : "'";
  let out = quote;
  for (const ch of text) {
    const cp = ch.codePointAt(0) as number;
    if (ch === "\\" || ch === quote) out += "\\" + ch;
    else if (ch === "\t") out += "\\t";
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (cp !== 0x20 && /[\p{Cc}\p{Cf}\p{Cs}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]/u.test(ch)) {
      out += cp <= 0xff ? "\\x" + cp.toString(16).padStart(2, "0") : cp <= 0xffff ? "\\u" + cp.toString(16).padStart(4, "0")
        : "\\U" + cp.toString(16).padStart(8, "0");
    } else out += ch;
  }
  return out + quote;
}

function pyRepr(value: Json): string {
  if (typeof value === "string") return pyReprText(value);
  if (Array.isArray(value)) return "[" + value.map(pyRepr).join(", ") + "]";
  if (value !== null && typeof value === "object") {
    const map = value as { readonly [key: string]: Json };
    return "{" + Object.keys(map).map((k) => pyReprText(k) + ": " + pyRepr(map[k])).join(", ") + "}";
  }
  return pyStr(value);
}

/** Python's str() of a JSON value. */
function pyStr(value: Json): string {
  if (typeof value === "string") return value;
  if (value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloat(value);
  return pyRepr(value);
}

/** `for x in value`: a str's characters, a list's items, a dict's keys; anything else raises. */
function each(value: Json): Json[] {
  if (typeof value === "string") return Array.from(value);
  if (Array.isArray(value)) return [...value];
  if (value !== null && typeof value === "object") return Object.keys(value);
  throw new TypeError("object is not iterable");
}

/** Python's round() of a float to an int: half to even. */
function pyRound(x: number): number {
  const floor = Math.floor(x);
  const diff = x - floor;
  if (diff < 0.5) return floor;
  if (diff > 0.5) return floor + 1;
  return floor % 2 === 0 ? floor : floor + 1;
}

/** posixpath.normpath. */
function normpath(path: string): string {
  if (path === "") return ".";
  const initial = path.startsWith("/") ? (path.startsWith("//") && !path.startsWith("///") ? 2 : 1) : 0;
  const out: string[] = [];
  for (const part of path.split("/")) {
    if (part === "" || part === ".") continue;
    if (part !== ".." || (initial === 0 && out.length === 0) || (out.length > 0 && out[out.length - 1] === "..")) out.push(part);
    else if (out.length > 0) out.pop();
  }
  const joined = "/".repeat(initial) + out.join("/");
  return joined || ".";
}

function join(base: string, path: string): string {
  if (path.startsWith("/")) return path;
  return base === "" || base.endsWith("/") ? base + path : base + "/" + path;
}

function scratch(host: Host, path: string, cwd: string | null): boolean {
  let p = path.replace(VAR, (whole: string, name: string) => {
    const value = host.fact("env", name);
    return value ? value : whole;
  });
  if (p.startsWith("~")) {
    const home = host.fact("env", "HOME");
    if (home) p = home + p.slice(1);
  }
  if (!p) return false;
  if (!p.startsWith("/") && cwd) p = join(cwd, p);
  p = normpath(p);
  if (p.startsWith("/dev/")) return true;
  const fragments = host.fact("setting", "lead.hand_scratch");
  return (truthy(fragments) ? each(fragments) : []).some((s) => (p + "/").includes(pyStr(s)));
}

function sed(host: Host, command: ShellCommand): boolean {
  const words = command.args.map((w) => w.text);
  if (!words.some((w) => IN_PLACE.test(w))) return false;
  let files: string[] = [];
  let script = false;
  let i = 0;
  while (i < words.length) {
    const w = words[i];
    if (SED_VALUED.includes(w)) {
      script = script || ["-e", "-f", "--expression", "--file"].includes(w);
      i += 2;
      continue;
    }
    if (!w.startsWith("-")) files.push(w);
    i += 1;
  }
  files = script ? files : files.slice(1);
  return files.length === 0 || files.some((f) => !scratch(host, f, command.cwd));
}

function heredoc(host: Host, command: ShellCommand, after: ShellCommand | null): boolean {
  if (command.redirects.some(([op, w]) => WRITES.includes(op) && !scratch(host, w.text, command.cwd))) return true;
  if (after !== null && after.program === "tee" &&
      after.args.some((w) => !w.text.startsWith("-") && !scratch(host, w.text, after.cwd))) return true;
  const body = command.stdin_body ? command.stdin_body[0] : "";
  if (PYTHON.test(command.program) && PY_WRITES.test(body)) {
    const paths = Array.from(body.matchAll(PY_PATHS), (m) => m[1]);
    return paths.length === 0 || paths.some((p) => !scratch(host, p, command.cwd));
  }
  return false;
}

function test(command: ShellCommand): boolean {
  const program = command.program;
  const words = command.args.map((w) => w.text);
  if (program === "fab") return words.length > 0 && words[0] === "test";
  if (program === "pytest") return true;
  if (PYTHON.test(program) && words.includes("-m")) {
    const at = words.indexOf("-m");
    return at + 1 < words.length && (words[at + 1] === "unittest" || words[at + 1] === "pytest");
  }
  return false;
}

function handKind(facts: Facts, host: Host): string | null {
  if (facts.tool !== null && EDIT_TOOLS.includes(facts.tool)) {
    // facts.target: tool_input's file_path (a NotebookEdit's notebook_path) when it is a non-empty string. The rule asks
    // no tool_input at all (gen3's twin asked it on every counted call: ledger/divergences.jsonl
    // lead-hand-path-from-the-call, a same-outcome row).
    const path = facts.target;
    return path !== null && scratch(host, path, facts.cwd) ? null : "edit";
  }
  if (facts.tool !== "Bash" || !NOT_BLANK.test(facts.command ?? "")) return null;
  const commands = host.fact("shell.parse").commands.filter((c) => c.origin !== "remote");
  const kinds: Set<string> = new Set();
  commands.forEach((command, at) => {
    if (command.program === "sed" && sed(host, command)) kinds.add("sed");
    else if (command.stdin_body !== null && heredoc(host, command, at + 1 < commands.length ? commands[at + 1] : null)) {
      kinds.add("heredoc");
    } else if (test(command)) kinds.add("test");
  });
  return ["sed", "heredoc", "test"].find((k) => kinds.has(k)) ?? null;
}

function sidechain(host: Host): boolean {
  const agent = host.fact("payload", "agent_id");
  if (typeof agent === "string" && NOT_BLANK.test(agent)) return true;
  const path = host.fact("payload", "transcript_path");
  return typeof path === "string" && path.includes("/subagents/");
}

// A budget that READ 0 (subagent_cap.main_agent_only): the cap 0, its qualification measured. A read that raised the
// door's own exceptions is unread, never 0; any other is a failure, thrown.
function mainTurnOnly(host: Host, seat: string): boolean {
  const got = host.fact("subagent_cap.qualification", seat);
  // The snapshot's own deferral is unread, never a measured 0 (fd5eb1d97dca `not_moved`).
  if ("not_moved" in got) return false;
  if ("raised" in got) {
    if (!CAUGHT.includes(got.raised)) throw new Error(got.raised + ": " + got.text);
    return false;
  }
  if (got.cap !== 0) return false;
  const evidence = got.evidence;
  const q = evidence !== null && typeof evidence === "object" && !Array.isArray(evidence) ? (evidence as Record<string, Json>)["qualification"] : null;
  const basis = q !== null && q !== undefined && typeof q === "object" && !Array.isArray(q) ? (q as Record<string, Json>)["basis"] : null;
  return basis !== "unmeasured";
}

function line(host: Host, n: number, minutes: number, running: string): string {
  const steer = host.fact("setting", "lead.hand_steer");
  let text = truthy(steer) ? pyStr(steer) : "";
  for (const [key, value] of [["{n}", String(n)], ["{minutes}", String(minutes)], ["{running}", running]]) {
    text = text.split(key).join(value);
  }
  return text;
}

/** Python's float() / int() of a setting value: a number, a bool, or a string of digits; anything else throws. */
function pyNumber(value: Json, int: boolean): number {
  if (typeof value === "number" && Number.isFinite(value)) return int ? Math.trunc(value) : value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20]*[+-]?[0-9]+(?:\.[0-9]*)?[\t-\r\x1c-\x20]*$/.test(value) && !(int && value.includes("."))) {
    return Number(value.trim());
  }
  throw new TypeError("not a number: " + JSON.stringify(value));
}

/** The session key `state.session` is keyed by (session_state.rs SessionKey::from_payload). */
function sessionKey(raw: Json): string {
  return typeof raw === "string" ? raw : JSON.stringify(raw) ?? "";
}

/** `count(session, now)` on the host's row -> the acts in the window, the first, whether the line is due, and the write. */
function count(host: Host, session: Json): { acts: number; first: number; due: boolean; now: number; effect: Effect } | null {
  const snap = host.fact("state.session", "lead-hand") as SessionState;
  if (snap === null || typeof snap !== "object" || typeof snap.version !== "number" || typeof snap.now !== "number") {
    return null;
  }
  const window = pyNumber(host.fact("setting", "lead.hand_window_s"), false);
  const limit = pyNumber(host.fact("setting", "lead.hand_edits_per_hour"), true);
  const now = snap.now;
  const held = snap.state as Json;
  let prior: number[] = [];
  let said: number | null = null;
  if (held !== null) {
    if (typeof held !== "object" || Array.isArray(held)) return null;
    const row = held as { readonly [key: string]: Json };
    const acts = row.acts;
    const at = row.said ?? null;
    if (!Array.isArray(acts) || !acts.every((t) => typeof t === "number") || (at !== null && typeof at !== "number")) return null;
    prior = acts as number[];
    said = at as number | null;
  }
  const kept = prior.filter((t) => 0 <= now - t && now - t < window);
  const acts = kept.slice(Math.max(0, kept.length - (MAX_ACTS - 1))).concat([now]);
  if (acts.length > WINDOW_HELD) return null;
  const due = acts.length > limit && (said === null || now - said >= window);
  if (due) said = now;
  const effect: Effect = {
    op: "set_state",
    args: { rule: "lead-hand", session: sessionKey(session), agent: null, expect: snap.version, value: { acts, said } },
  };
  return { acts: acts.length, first: acts[0], due, now, effect };
}

export function judge(facts: Facts, host: Host): Verdict {
  if (!truthy(host.fact("setting", "lead.hand_steer_enabled")) || sidechain(host)) return ABSTAIN;
  const session = host.fact("payload", "session_id");
  if (!truthy(session) || handKind(facts, host) === null) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of || !of.seat) return ABSTAIN;
  const counted = count(host, session);
  if (counted === null) return WINDOW_DEFER;
  const wrote: readonly Effect[] = [counted.effect];
  if (!counted.due || mainTurnOnly(host, of.seat)) return { kind: "abstain", effects: wrote };
  const running = host.fact("subagents.live", { enough: null }).live;
  const text = line(host, counted.acts, Math.max(1, pyRound((counted.now - counted.first) / 60)),
    running === null ? "an unread number of" : String(running));
  return text ? { kind: "note", text, effects: wrote } : { kind: "abstain", effects: wrote };
}
