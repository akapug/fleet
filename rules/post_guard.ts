// Reads `post_guard.rules` (`["<project>:<regex>=>refuse|note"]`), matches against all candidate
// projects for the caller (registry `cwd_project` and `seat.record.project`, with `*` or trailing
// `<prefix>*` project selectors), extracts outbound chat body text from `fleet chat post`,
// `fleet chat dm`, `fleet chat meld say`, and `fleet chat meld rapid`, and refuses or notes
// matching posts. Empty disables the guard.
import type { Facts, Host, Json, RungDescriptor, ShellCommand, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "post-guard",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:post_guard.rules",
    "payload:cwd",
    "shell.parse",
    "registry.cwd_project",
    "seat.of",
    "seat.chat_name",
    "seat.record",
  ],
};

const TAG = "[fleet post-guard]";
const ABSTAIN: Verdict = { kind: "abstain" };
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];

const VALUE_FLAGS: readonly string[] = [
  "--room", "-r", "--sock", "--as", "--seat", "--to", "--reply-to", "--kind", "--thread",
  "--from", "--limit", "--after", "--id", "--format", "--file", "-f",
  "--dm", "--idempotency-key", "--hold-why", "--body-file",
  "--foreign-service", "--foreign-channel", "--foreign-author", "--foreign-id",
  "--marker", "--class", "--hold-class", "--project", "--fabd-repo", "--hold",
];

interface ActSpec {
  readonly prefix: readonly string[];
  readonly skipFirstPos: "never" | "always" | "unless_room_flag";
  readonly skipFlags?: readonly string[];
}

const CHAT_ACTS: readonly ActSpec[] = [
  { prefix: ["fleet", "chat", "post"], skipFirstPos: "never" },
  { prefix: ["fleet", "chat", "dm"], skipFirstPos: "always", skipFlags: ["--read"] },
  { prefix: ["fleet", "chat", "meld", "say"], skipFirstPos: "unless_room_flag" },
  { prefix: ["fleet", "chat", "meld", "rapid"], skipFirstPos: "unless_room_flag" },
  { prefix: ["fleet", "chat", "meeting", "say"], skipFirstPos: "unless_room_flag" },
  { prefix: ["fleet", "chat", "meeting", "rapid"], skipFirstPos: "unless_room_flag" },
];

interface ParsedRule {
  readonly project: string;
  readonly pattern: string;
  readonly re: RegExp;
  readonly action: "refuse" | "note";
}

function isObject(value: Json | undefined): value is { readonly [key: string]: Json } {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value);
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

function normalizeProgram(program: string): string {
  const slash = program.lastIndexOf("/");
  const base = slash >= 0 ? program.slice(slash + 1) : program;
  return base === "fleetc" ? "fleet" : base;
}

function matchAct(argv: readonly string[]): ActSpec | null {
  for (let i = 0; i < CHAT_ACTS.length; i++) {
    const spec = CHAT_ACTS[i];
    if (argv.length < spec.prefix.length) continue;
    let ok = true;
    for (let j = 0; j < spec.prefix.length; j++) {
      if (argv[j] !== spec.prefix[j]) {
        ok = false;
        break;
      }
    }
    if (ok) return spec;
  }
  return null;
}

/** Extract piped upstream message text from `echo`, `printf`, or `cat` feeding a chat command. */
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
      out.push(args.slice(i + 1).join(" "));
    } else if (i < args.length) {
      out.push(args[i]);
    }
  }
  return out.join("\n").trim();
}

/** Extract outbound chat body text from `PreToolUse:Bash|Monitor`, or null when the call posts no chat. */
function chatPostText(host: Host): string | null {
  const parsed = host.fact("shell.parse");
  const commands = parsed.commands;
  const sent: string[] = [];
  for (let idx = 0; idx < commands.length; idx++) {
    const c = commands[idx];
    if (c.origin === "remote") continue;
    const argv = [normalizeProgram(c.program), ...c.args.map((w) => w.text)];
    const spec = matchAct(argv);
    if (spec === null) continue;

    const pos: string[] = [];
    let afterDashDash = false;
    let sawRoomFlag = false;
    let roomFlagVal: string | null = null;
    let skipCmd = false;

    for (let i = spec.prefix.length; i < argv.length; i++) {
      const w = argv[i];
      if (!afterDashDash && (w === "-h" || w === "--help")) {
        skipCmd = true;
        break;
      }
      if (!afterDashDash && spec.skipFlags !== undefined && spec.skipFlags.includes(w)) {
        skipCmd = true;
        break;
      }
      if (!afterDashDash && w === "--") {
        afterDashDash = true;
        continue;
      }
      if (!afterDashDash && w.startsWith("-")) {
        if (w === "-") continue;
        if (w.startsWith("--room=")) {
          sawRoomFlag = true;
          roomFlagVal = w.slice("--room=".length);
          continue;
        }
        if (w.startsWith("-r=")) {
          sawRoomFlag = true;
          roomFlagVal = w.slice("-r=".length);
          continue;
        }
        if ((w === "--room" || w === "-r") && i + 1 < argv.length) {
          sawRoomFlag = true;
          roomFlagVal = argv[i + 1];
          i += 1;
          continue;
        }
        if (!w.includes("=") && VALUE_FLAGS.includes(w)) {
          i += 1;
        }
        continue;
      }
      if (w.trim() !== "") pos.push(w);
    }
    if (skipCmd) continue;

    if (spec.skipFirstPos === "always" && pos.length > 0) {
      pos.shift();
    } else if (spec.skipFirstPos === "unless_room_flag" && pos.length > 0) {
      if (!sawRoomFlag || (roomFlagVal !== null && pos[0] === roomFlagVal)) {
        pos.shift();
      }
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

function resolveProjects(facts: Facts, host: Host): readonly string[] {
  const projects: string[] = [];
  const add = (value: unknown): void => {
    if (typeof value !== "string") return;
    const norm = value.trim().toLowerCase();
    if (norm !== "" && !projects.includes(norm)) projects.push(norm);
  };

  let cwd: string | null = typeof facts.cwd === "string" && facts.cwd.trim() !== "" ? facts.cwd.trim() : null;
  if (cwd === null) {
    const payloadCwd = host.fact("payload", "cwd");
    if (typeof payloadCwd === "string" && payloadCwd.trim() !== "") cwd = payloadCwd.trim();
  }
  if (cwd !== null) {
    add(host.fact("registry.cwd_project", cwd));
  }

  let seat: string | null = typeof facts.seat === "string" && facts.seat.trim() !== "" ? facts.seat.trim() : null;
  if (seat === null) {
    const of = host.fact("seat.of");
    if (isObject(of) && !("not_moved" in of) && typeof of.seat === "string" && of.seat.trim() !== "") {
      seat = of.seat.trim();
    }
  }
  if (seat === null) {
    const cn = host.fact("seat.chat_name");
    if (typeof cn === "string" && cn.trim() !== "") seat = cn.trim();
  }
  if (seat !== null) {
    const rec = host.fact("seat.record", seat);
    if (isObject(rec) && !("not_moved" in rec)) {
      add(rec.project);
    }
  }
  return projects;
}

function matchesProject(selector: string, projects: readonly string[]): boolean {
  if (selector === "*") return true;
  if (projects.length === 0) return false;
  if (selector.endsWith("*")) {
    const prefix = selector.slice(0, -1);
    return projects.some((p) => p.startsWith(prefix));
  }
  return projects.includes(selector);
}

function parseRule(raw: string): ParsedRule | null {
  const colon = raw.indexOf(":");
  if (colon <= 0) return null;
  const project = raw.slice(0, colon).trim().toLowerCase();
  if (project === "") return null;
  const rest = raw.slice(colon + 1);
  const arrow = rest.lastIndexOf("=>");
  if (arrow <= 0) return null;
  const pattern = rest.slice(0, arrow);
  if (pattern.trim() === "") return null;
  const action = rest.slice(arrow + 2).trim().toLowerCase();
  if (action !== "refuse" && action !== "note") return null;
  let re: RegExp;
  try {
    re = new RegExp(pattern, "i");
  } catch {
    return null;
  }
  return { project, pattern, re, action };
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.event !== "PreToolUse" || facts.tool === null || !SHELL_TOOLS.includes(facts.tool)) {
    return ABSTAIN;
  }

  const rawRules = settingWords(host, "post_guard.rules");
  if (rawRules.length === 0) return ABSTAIN;

  const text = chatPostText(host);
  if (text === null) return ABSTAIN;

  const projects = resolveProjects(facts, host);
  let refused: { readonly rule: ParsedRule; readonly matched: string } | null = null;
  const notes: string[] = [];

  for (let i = 0; i < rawRules.length; i++) {
    const rule = parseRule(rawRules[i]);
    if (rule === null) continue;
    if (!matchesProject(rule.project, projects)) continue;
    const m = rule.re.exec(text);
    if (m === null) continue;
    if (rule.action === "refuse") {
      if (refused === null) {
        refused = { rule, matched: m[0] };
      }
    } else {
      notes.push(`${TAG} Note for project '${rule.project}' (matched: '${m[0]}', rule: '${rule.pattern}').`);
    }
  }

  if (refused !== null) {
    const reason = `${TAG} Outbound chat post refused for project '${refused.rule.project}' (matched: '${refused.matched}', rule: '${refused.rule.pattern}'). Adjust the post or update post_guard.rules.`;
    return { kind: "refuse", reason, name: descriptor.id };
  }
  if (notes.length > 0) {
    return { kind: "note", text: notes.join("\n") };
  }
  return ABSTAIN;
}
