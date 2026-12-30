// A seat with helper places orchestrates: told so where its CLI's start text does not reach it, and told again, inside a
// running turn, once its own calls pile up while places are free and rows are ready.
//
// The line is said on the call that passes `lead.hand_own_calls`, only when `width.room` reads a free place AND ready work: an
// `[ACT]` ask just sent to the seat, or a ready row (the width sensor's own numbers, one reader). A stretch of hand work, from one helper start to the next,
// hears it again after `HAND_WINDOW_S` (1200 s), then each time after a pause three times as long. Never to a helper, never to a seat
// of width 1 or 0, never a refusal.
//
// THE ROW is the host's `state.session` value: the count since the last helper start, when the line was last said, and one tally
// a day (own calls, helpers started, lines said, lines a helper start followed within ANSWERED_S). `fleet q width --days N`
// reads the same rows, so the reading is what the rule counted.
import type { Effect, Facts, Host, Json, RungDescriptor, SessionState, ShellCommand, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "lead-hand",
  events: ["PostToolUse", "PostToolUseFailure"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:agent_id", "payload:tool_input", "payload:transcript_path",
    "payload:session_id", "env", "shell.parse", "seat.of", "seat.fresh_start_drain", "state.session", "width.room",
    "subagents.live", "subagent_cap.limit", "setting:lanefill.headless_seats", "setting:bones.lanefill.enabled",
  ],
  effects: ["set_state"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** A helper start speaks for its seat this long: a line it follows this soon was answered, and none is said sooner after it. */
const ANSWERED_S = 600;
/** A look that found no free place or no ready row is not repeated sooner: the slots memo behind it moves no faster. */
const LOOK_S = 60;
/** The days one session's row keeps. */
const DAYS_KEPT = 8;
const EDIT_TOOLS: readonly string[] = ["Edit", "Write", "NotebookEdit", "MultiEdit"];
/** A helper start, in each CLI's own word where the adapter leaves it (Devin's `run_subagent`). */
const START_TOOLS: readonly string[] = ["Agent", "Task", "Workflow", "run_subagent", "invoke_subagent", "spawn_subagent"];
/** Work sent to a helper that already runs, or wakes for it: its address is the helper's id, a peer's is a name. */
const SEND_TOOL = "SendMessage";
/** The tools that look, or wait on the seat's own command, by each CLI's name for them. */
const LOOK_TOOLS: readonly string[] = [
  "Read", "Grep", "Glob", "LS", "WebFetch", "WebSearch", "BashOutput", "find_file_by_name", "get_output", "webfetch", "web_search",
  "web_fetch", "list_dir", "list_directory", "lsp", "grep_search", "find_by_name", "codebase_search", "search_web", "read_url_content",
];
/** What of `fleet` and `fab` hands work out, talks about it or lands it. */
const DOORS: readonly string[] = [
  "chat", "task", "land", "work", "dispatch", "seat", "expert", "plan", "capacity", "store", "meld", "agents",
];
/** A land command that only looks at its queue. */
const LAND_LOOKS = /^(?:--?)?(?:status|show|log|logs|list|tickets?)$/;
/** What a background command (`tasks/b1x2.output`) or a helper (`tasks/a` and its hex id) of the seat's session writes. */
const TASK_OUTPUT = /\/tasks\/([^/]+)\.output$/;
const HELPER_ID = /^a[0-9a-f]{12,}$/;
const GIT_LANDS: readonly string[] = ["push", "merge", "fetch"];
const NEUTRAL: readonly string[] = ["cd", "echo", "printf", "true", "false", ":", "export", "set", "date", "pwd", "test", "[", "wait", "exit"];
/** Programs that read what they are given: by their files, or, with none named, the command before them in the pipe. */
const FILTERS: readonly string[] = ["cat", "head", "tail", "ls", "wc", "stat", "less", "sort", "uniq", "cut", "column", "tee", "tr", "grep", "rg", "sed", "awk", "jq"];
/** Filters whose first word is a script or a pattern, not a file. */
const SCRIPTED: readonly string[] = ["tr", "grep", "rg", "sed", "awk", "jq"];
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

const HAND_SCRATCH: readonly string[] = [
  "/tmp/", "/var/tmp/", "/dev/shm/", "/scratchpad/", "/.claude/", "/.cache/", "/.fleet/", "/.arc/", "/.fab/", "/.helm/",
];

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
  return HAND_SCRATCH.some((s) => (p + "/").includes(s));
}

/** Every folder `command` may run in; [null] when none can be said, and then a relative path is no scratch. */
function foldersOf(command: ShellCommand): readonly (string | null)[] {
  return command.cwds && command.cwds.length > 0 ? command.cwds : [null];
}

/** Whether a path a command writes is scratch in every folder the command may run in. */
function scratchFor(host: Host, path: string, command: ShellCommand): boolean {
  return foldersOf(command).every((cwd) => scratch(host, path, cwd));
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
  return files.length === 0 || files.some((f) => !scratchFor(host, f, command));
}

function heredoc(host: Host, command: ShellCommand, after: ShellCommand | null): boolean {
  if (command.redirects.some(([op, w]) => WRITES.includes(op) && !scratchFor(host, w.text, command))) return true;
  if (after !== null && after.program === "tee" &&
      after.args.some((w) => !w.text.startsWith("-") && !scratchFor(host, w.text, after))) return true;
  const body = command.stdin_body ? command.stdin_body[0] : "";
  if (PYTHON.test(command.program) && PY_WRITES.test(body)) {
    const paths = Array.from(body.matchAll(PY_PATHS), (m) => m[1]);
    return paths.length === 0 || paths.some((p) => !scratchFor(host, p, command));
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

/** A file whose reading is no look: a helper's result or scratch. The output of the seat's own command is a look wherever it lies. */
function quiet(host: Host, path: string, cwd: string | null): boolean {
  const task = TASK_OUTPUT.exec(path);
  return task === null ? scratch(host, path, cwd) : HELPER_ID.test(task[1]);
}

/** Whether every file `command` names is quiet; null when it names none. */
function scratchFiles(host: Host, command: ShellCommand): boolean | null {
  const words = command.args.map((w) => w.text).filter((w) => !w.startsWith("-") && !/^\d+$/.test(w));
  const files = (SCRIPTED.includes(command.program) ? words.slice(1) : words)
    .concat(command.redirects.filter(([op]) => WRITES.includes(op)).map(([, w]) => w.text).filter((w) => w !== "/dev/null"));
  return files.length === 0 ? null : files.every((f) => foldersOf(command).every((cwd) => quiet(host, f, cwd)));
}

function atADoor(command: ShellCommand): boolean {
  const words = command.args.map((w) => w.text);
  if (command.program === "fleet" || command.program === "fab") {
    return words.length > 0 && DOORS.includes(words[0]) && !(words[0] === "land" && words.some((w) => LAND_LOOKS.test(w)));
  }
  if (command.program === "git") {
    let i = 0;
    while (words[i] === "-C" || words[i] === "-c") i += 2;
    return GIT_LANDS.includes(words[i] ?? "");
  }
  const script = command.program === "bash" || command.program === "sh" ? words[0] ?? "" : command.program;
  return (script === "land" || script.endsWith("/land")) && !words.some((w) => LAND_LOOKS.test(w));
}

/** Whether a shell line is the seat's own looking, building or waiting: any such command in it, or a file it reads that is not
 *  scratch. A filter with no file of its own takes the side of the command it follows. */
function ownLine(host: Host): boolean {
  const commands = host.fact("shell.parse").commands.filter((c) => c.origin !== "remote");
  let door = false;
  let reads = false;
  for (let at = 0; at < commands.length; at += 1) {
    const command = commands[at];
    if (command.program === "sed" && sed(host, command)) return true;
    if (command.stdin_body !== null && heredoc(host, command, at + 1 < commands.length ? commands[at + 1] : null)) return true;
    if (test(command)) return true;
    if (NEUTRAL.includes(command.program) || command.program === "") continue;
    if (atADoor(command)) door = true;
    else if (PYTHON.test(command.program)) reads = reads || scratchFiles(host, command) !== true || command.stdin_body !== null;
    else if (FILTERS.includes(command.program)) reads = reads || scratchFiles(host, command) === false;
    else return true;
  }
  return reads && !door;
}

/** `start`: a helper started. `sent`: a helper of the seat's got its next work. `own`: the seat looked or built by its own hand. null: neither, and nothing is counted. */
function actOf(facts: Facts, host: Host): "start" | "sent" | "own" | null {
  const tool = facts.tool;
  if (tool === null) return null;
  if (START_TOOLS.includes(tool)) return facts.event === "PostToolUse" ? "start" : null;
  if (tool === SEND_TOOL) {
    const input = facts.event === "PostToolUse" ? host.fact("payload", "tool_input") : null;
    const to = input !== null && typeof input === "object" && !Array.isArray(input) ? (input as { readonly [key: string]: Json }).to : null;
    return typeof to === "string" && HELPER_ID.test(to) ? "sent" : null;
  }
  if (EDIT_TOOLS.includes(tool) || LOOK_TOOLS.includes(tool)) {
    return facts.target !== null && quiet(host, facts.target, facts.cwd) ? null : "own";
  }
  if (tool === "Bash") return NOT_BLANK.test(facts.command ?? "") && ownLine(host) ? "own" : null;
  return tool.startsWith("mcp__") && !tool.startsWith("mcp__fleet") ? "own" : null;
}

function sidechain(host: Host): boolean {
  const agent = host.fact("payload", "agent_id");
  if (typeof agent === "string" && NOT_BLANK.test(agent)) return true;
  const path = host.fact("payload", "transcript_path");
  return typeof path === "string" && path.includes("/subagents/");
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

interface Day {
  readonly day: number;
  own: number;
  starts: number;
  said: number;
  answered: number;
}

interface HandHold {
  readonly at: number;
  readonly until: number;
  readonly asks: readonly string[];
  readonly rows: readonly string[];
}

interface Row {
  own: number;
  since: number | null;
  said: number | null;
  open: boolean;
  /** Lines said since the last helper start: each makes the pause before the next HAND_PAUSE_X times as long. */
  times: number;
  looked: number | null;
  told: number | null;
  /** Active 10-minute one-place hold for waiting `[ACT]` or P0/P1 orders named in the last `[fleet hand]` hint. */
  hold: HandHold | null;
  restart_told: string | null;
  days: Day[];
}

function num(value: Json | undefined): number | null {
  return typeof value === "number" ? value : null;
}

function strList(value: Json | undefined): string[] {
  const out: string[] = [];
  for (const item of Array.isArray(value) ? value as readonly Json[] : []) {
    if (typeof item === "string" && item !== "") out.push(item);
  }
  return out;
}

function holdOf(value: Json | undefined): HandHold | null {
  if (value === null || value === undefined || typeof value !== "object" || Array.isArray(value)) return null;
  const h = value as { readonly [key: string]: Json };
  const at = num(h.at);
  const until = num(h.until);
  if (at === null || until === null) return null;
  const asks = strList(h.asks);
  const rows = strList(h.rows);
  return asks.length > 0 || rows.length > 0 ? { at, until, asks, rows } : null;
}

function rowOf(held: Json): Row {
  const map = held !== null && typeof held === "object" && !Array.isArray(held) ? held as { readonly [key: string]: Json } : {};
  const days: Day[] = [];
  for (const raw of Array.isArray(map.days) ? map.days as readonly Json[] : []) {
    if (raw === null || typeof raw !== "object" || Array.isArray(raw)) continue;
    const d = raw as { readonly [key: string]: Json };
    const day = num(d.day);
    if (day !== null) days.push({ day, own: num(d.own) ?? 0, starts: num(d.starts) ?? 0, said: num(d.said) ?? 0, answered: num(d.answered) ?? 0 });
  }
  return {
    own: num(map.own) ?? 0, since: num(map.since), said: num(map.said), open: map.open === true, times: num(map.times) ?? 0, looked: num(map.looked),
    told: num(map.told), hold: holdOf(map.hold),
    restart_told: typeof map.restart_told === "string" && map.restart_told !== "" ? map.restart_told : null,
    days,
  };
}

function today(row: Row, now: number): Day {
  const day = Math.floor(now / 86400);
  const last = row.days[row.days.length - 1];
  if (last !== undefined && last.day === day) return last;
  const fresh: Day = { day, own: 0, starts: 0, said: 0, answered: 0 };
  row.days = row.days.concat([fresh]).slice(-DAYS_KEPT);
  return fresh;
}

const ORCHESTRATOR_LINE = "[fleet seat] You orchestrate up to {width} helpers. Your output is work handed out, read and landed, not files you edit.\nTake each ready row to a helper with a brief \u2014 first the expert whose area it is, then a worker with room; an own helper only for what lies between areas \u2014 and keep your own calls for choosing, reading results and landing.";
const ORCHESTRATOR_LINE_HEADLESS = "[fleet seat] You orchestrate up to {width} helpers. Your output is work handed out, read and landed, not files you edit.\nFleet starts a helper for each row of yours whose brief is whole. Your calls are for reading what comes back, answering, landing, closing and completing briefs; start by hand only what no row holds.";
const HAND_STEER = "[fleet hand] {free} of {width} helpers free{waiting}; ready: {rows}. {n} calls of your own in {minutes} min and no helper started.{helpers} You orchestrate: give each piece of that work its own helper now, then read and land what comes back.";

/** Whether `seat` is named `on` in a `<seat>=on|off` words list (last matching word wins, exact name, any case), as
 *  lane-fill's `names` reads it. A setting that does not read names nobody. */
function wordsSeatOn(value: Json | null, seat: string): boolean {
  if (!Array.isArray(value)) return false;
  let on = false;
  for (const word of value) {
    if (typeof word !== "string") continue;
    const at = word.indexOf("=");
    if (at < 0) continue;
    if (word.slice(0, at).trim().toLowerCase() === seat.trim().toLowerCase()) on = word.slice(at + 1).trim().toLowerCase() === "on";
  }
  return on;
}

function laneFillHeadless(host: Host, seat: string): boolean {
  const enabled = host.fact("setting", "bones.lanefill.enabled");
  return enabled === true && wordsSeatOn(host.fact("setting", "lanefill.headless_seats"), seat);
}

function orchestratorLine(host: Host, seat: string, width: number): string {
  const headless = laneFillHeadless(host, seat);
  return filled(headless ? ORCHESTRATOR_LINE_HEADLESS : ORCHESTRATOR_LINE, { width });
}

function filled(template: string, slots: { readonly [slot: string]: string | number }): string {
  let text = template;
  for (const slot of Object.keys(slots)) text = text.split("{" + slot + "}").join(String(slots[slot]));
  return text;
}

/** Whether the seat's present context began at a boundary its CLI's start text does not cross: Devin starts no session after a
 *  compaction, and Grok reads no hook's words at a start (fleetd-hooks adapters.rs `grok_answer`). */
function unheardStart(host: Host, snap: SessionState): number | null {
  const epoch = snap.epoch ?? null;
  if (epoch === null) return null;
  return epoch.vouch === "precompact" || host.fact("env", "FLEET_AGENT_HARNESS") === "grok" ? epoch.at : null;
}

export function judge(facts: Facts, host: Host): Verdict {
  if (sidechain(host)) return ABSTAIN;
  const session = host.fact("payload", "session_id");
  if (!truthy(session)) return ABSTAIN;
  const act = actOf(facts, host);
  if (act === null) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of || !of.seat) return ABSTAIN;
  const snap = host.fact("state.session", "lead-hand");
  const now = snap.now;
  const row = rowOf(snap.state as Json);
  const day = today(row, now);
  if (row.hold !== null && now >= row.hold.until) row.hold = null;
  if (act !== "own") {
    if (row.open && row.said !== null && now - row.said <= ANSWERED_S) day.answered += 1;
    if (act === "start") {
      day.starts += 1;
      row.hold = null;
    }
    row.own = 0;
    row.since = now;
    row.open = false;
    row.times = 0;
  } else {
    day.own += 1;
    row.own += 1;
    row.since = row.since ?? now;
  }

  const unheard = unheardStart(host, snap);
  const tell = unheard !== null && row.told !== unheard;
  const HAND_WINDOW_S = 1200;
  const HAND_PAUSE_X = 3;
  const HAND_OWN_CALLS = 20;
  const past = act === "own" && now - (row.since ?? now) >= ANSWERED_S &&
    row.own >= HAND_OWN_CALLS &&
    (row.said === null || now - row.said >= HAND_WINDOW_S *
      HAND_PAUSE_X ** Math.max(0, row.times - 1));
  const lines: string[] = [];
  const needCheck = (tell || past) && (row.looked === null || now - row.looked >= LOOK_S || row.restart_told !== null);
  const drain = needCheck || row.hold !== null ? host.fact("seat.fresh_start_drain", of.seat) : null;
  if (drain !== null && drain.state === "draining") {
    row.hold = null;
    if (past) {
      const since = drain.since_iso ?? (drain.since !== null ? String(Math.trunc(drain.since)) : "unknown");
      const key = `${since}|${drain.why}`;
      if (row.restart_told !== key) {
        row.restart_told = key;
        lines.push(`A restart of this seat is queued (${drain.why}, since ${since}): start no helper; the ready rows wait for you.`);
      }
    }
  } else {
    if (needCheck || row.hold !== null) row.restart_told = null;
    if (needCheck) {
      row.looked = now;
      const room = host.fact("width.room", of.seat);
      if (room !== null && tell) {
        row.told = unheard;
        if (room.width > 1) lines.push(orchestratorLine(host, of.seat, room.width));
      }
      const asks = room === null ? [] : (room.asks ?? []).slice(0, 3);
      const asksShown = asks.map((a) => "[ACT] " + a.id + " from " + a.from);
      const readyShown = room === null ? [] : room.ready.slice(0, Math.max(0, 3 - asksShown.length));
      const work = asksShown.concat(readyShown);
      if (room !== null && past && room.width > 1 && room.free > 0 && work.length > 0) {
        const lim = host.fact("subagent_cap.limit", of.seat);
        const cap = "raised" in lim ? null : lim.limit;
        let free = room.free;
        let open = true;
        if (typeof cap === "number") {
          const census = host.fact("subagents.live", { enough: cap });
          if (census.live !== null) {
            const byDoor = cap - census.live;
            if (byDoor <= 0) {
              open = false;
            } else {
              free = byDoor;
            }
          }
        }
        if (open) {
          const minutes = Math.max(1, Math.round((now - (row.since ?? now)) / 60));
          const held = room.helpers ?? [];
          const named = held.slice(0, 3).map((h) => `${h.row}${h.age ? ` (${h.age})` : ""}`);
          const helpers = named.length === 0 ? ""
            : ` Your headless helpers: ${named.join(", ")}${held.length > named.length ? ` +${held.length - named.length}` : ""}.`;
          // Those that only wait for a job take no place (the spawn door's count), so they are said beside the free ones.
          const parked = room.waiting ?? 0;
          const waiting = parked > 0 ? `, ${parked} wait${parked === 1 ? "s" : ""} for a job` : "";
          const steer = filled(HAND_STEER, {
            n: row.own, minutes, free, width: room.width, running: room.running, rows: work.join(", "), helpers, waiting,
          });
          lines.push(steer);
          row.said = now;
          row.open = true;
          row.times += 1;
          day.said += 1;
          const urgent = room.urgent ?? [];
          const holdAsks = asks.map((a) => a.id);
          const holdRows = readyShown.filter((id) => urgent.includes(id));
          row.hold = steer !== "" && (holdAsks.length > 0 || holdRows.length > 0)
            ? { at: now, until: now + ANSWERED_S, asks: holdAsks, rows: holdRows }
            : null;
        }
      }
    }
  }
  const effect: Effect = {
    op: "set_state",
    args: { rule: "lead-hand", session: sessionKey(session), agent: null, expect: snap.version, value: { seat: of.seat, ...row } as unknown as Json },
  };
  const text = lines.filter((line) => line !== "").join("\n");
  return text ? { kind: "note", text, effects: [effect] } : { kind: "abstain", effects: [effect] };
}
