import type {
  DoorSensorAdmit,
  DoorStoreEntries,
  DoorStoreEntry,
  DoorStoreRoutes,
  Effect,
  Facts,
  Host,
  Json,
  PaneGrammar,
  RungDescriptor,
  ShellCommand,
  ShellWord,
  Verdict,
} from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "door-notes",
  events: [
    "PreToolUse:Write",
    "PreToolUse:Edit",
    "PreToolUse:NotebookEdit",
    "PreToolUse:MultiEdit",
    "PreToolUse:Bash",
    "PreToolUse:Monitor",
    "PreToolUse:Agent",
    "PreToolUse:Task",
    "PreToolUse:SendMessage",
  ],
  phase: "judge",
  cost: "cheap",
  facts: [
    "shell.parse",
    "payload:tool_input",
    "payload:session_id",
    "payload:agent_id",
    "setting:doors.brief_kinds",
    "setting:judge.rungs",
    "setting:seathooks.agent_bridge",
    "env:FLEET_AGENT_HARNESS",
    "pane.tables",
    "door.store_routes",
    "door.store_entries",
    "door.unread_routes",
    "door.sensor_admit",
    "door.said",
    "seat.names",
  ],
  effects: ["mark_scope_note", "sensorgate_log"],
};

const PREFIX = "[fleet door] ";
const LINE_BYTES = 250;

const SENSOR_PREFIX = "[fleet sensor] ";
const AGENT_NOTE = " is an agent, not a helper of yours: fleet dm ";
const WRITES: readonly string[] = ["Write", "Edit", "NotebookEdit", "MultiEdit"];
const SHELL: readonly string[] = ["Bash", "Monitor"];
const CLI_NAMES: readonly string[] = ["fab", "fleet"];
const VALUE_LEAVES: readonly string[] = ["--kind"];
const FLAG_RE = /^--([a-z][a-z0-9-]*)(?:=([\s\S]*))?$/;
const WORD_RE = /^[a-z][a-z0-9-]*$/;
const LETTERS_RE = /[a-z]+/g;
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const PY_RUNS = new RegExp(PY_BLANK + "+", "g");
const ELLIPSIS = "\u2026";
const ABSTAIN: Verdict = { kind: "abstain" };

const DM = "act.fleet.dm";
const CHAT_DM = "act.fleet.chat.dm";
const CHAT_POST = "act.fleet.chat.post";
const DISPATCH_SEND = "act.fleet.dispatch.send";
/** The flags whose value is not part of a row's body (`_VALUED`). */
const VALUED: readonly string[] = ["--room", "--reply-to", "--seat", "--dm", "--body-file"];
const FYI_LEAD = "FYI, nothing to do: ";  // recorded-literal: classify.FYI_LEAD, imported by the rung (not spelled in meld_first.py); declared_fyi's FYI lead, not a fixture value
/** Python's str.isspace() set, as a character class body (no brackets). */
const PY_SPACE = "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
// `_LEAD_TOKENS.match(text).group(0)`: leading @mentions and [TAG]s, each trailed by spaces/commas/colons. Anchored, so
// it answers the empty string as Python's re.match does when nothing leads.
const LEAD_TOKENS = new RegExp("^(?:(?:@[A-Za-z0-9._-]+|\\[[A-Za-z][A-Za-z0-9" + PY_SPACE + ";:.,/-]*\\])[" +
  PY_SPACE + ",:]*)*", "u");
// `_FYI_TAG.search(lead)`: `\[FYI(?:\]|[\s;:,/][^\]]*\])` under re.I.
const FYI_TAG = new RegExp("\\[FYI(?:\\]|[" + PY_SPACE + ";:,/][^\\]]*\\])", "iu");

/** `_body(words)`: the words past the valued flags (and their values), flags dropped, joined by one space. */
function body(words: readonly string[]): string {
  const out: string[] = [];
  let skip = false;
  for (const word of words) {
    if (skip) {
      skip = false;
    } else if (VALUED.includes(word)) {
      skip = true;
    } else if (!word.startsWith("--")) {
      out.push(word);
    }
  }
  return out.join(" ");
}

/** `needs_act.declared_fyi({"text": text})`: whether the typed row leads with FYI. */
function declaredFyi(text: string): boolean {
  if (!text) return false;
  const lead = (LEAD_TOKENS.exec(text) as RegExpExecArray)[0];
  return FYI_TAG.test(lead) || text.slice(lead.length).startsWith(FYI_LEAD);
}

/** The two tables of `pane.tables` this rule reads. */
interface Tables {
  readonly sends: { readonly [program: string]: readonly (readonly string[])[] };
  readonly grammar: { readonly [program: string]: PaneGrammar };
}

/** The pane-send route a command stands in, or undefined: `_route`'s `hosts.typed_sends` loop. */
function paneSend(c: ShellCommand, tables: Tables): string | undefined {
  const pairs: ShellWord[] = c.args.map((w) => ({ text: w.text, dynamic: w.dynamic }));
  const spellings = Object.prototype.hasOwnProperty.call(tables.sends, c.program) ? tables.sends[c.program] : [];
  for (const argv of typedSends(c.program, pairs, tables)) {
    const spelling = spelled(argv, spellings) as readonly string[];
    return "act.cmd." + c.program + "." + spelling.join(".");
  }
  return undefined;
}

/** `hosts.typed_sends(program, words)`: every send the call makes, each as the words it types with, its verb spelled as
 *  `sends` spells it; a send the host answers with help, or refuses before it types, is none. */
function typedSends(program: string, words: readonly ShellWord[], tables: Tables): ShellWord[][] {
  const spellings = Object.prototype.hasOwnProperty.call(tables.sends, program) ? tables.sends[program] : [];
  const grammar = Object.prototype.hasOwnProperty.call(tables.grammar, program) ? tables.grammar[program] : undefined;
  let found: (ShellWord[] | null)[];
  if (grammar && grammar.style === "getopt") {
    found = getoptSequence(words, grammar).map((command) => getoptSend(command, grammar, spellings));
  } else if (grammar && grammar.style === "long") {
    found = [longSend(words, spellings)];
  } else {
    const helps = words.some((w) => w.text === "-h" || w.text === "--help");
    found = [helps || spelled(words, spellings) === null ? null : [...words]];
  }
  return found.filter((argv): argv is ShellWord[] => argv !== null && argv.length > 0);
}

/** `_route(c)`: the route an ask of a peer takes on this command, or undefined. A row that declares [FYI] asks nothing. */
function meldRoute(c: ShellCommand, tables: Tables): string | undefined {
  const words = c.args.map((w) => w.text);
  const pane = paneSend(c, tables);
  if (pane !== undefined) return pane;
  if (c.args.some((w) => w.text === "-h" || w.text === "--help")) return undefined;
  if (c.program === "fab") {
    const isSend = words.length >= 2 && words[0] === "dispatch" && words[1] === "send";
    if (!isSend) return undefined;
    return words.includes("review") && words.includes("--kind") ? DISPATCH_SEND : undefined;
  }
  if (c.program !== "fleet") return undefined;
  let chosen: string;
  let rest: readonly string[];
  if (words.length >= 1 && words[0] === "dm") {
    chosen = DM;
    rest = words.slice(2);
  } else if (words.length >= 2 && words[0] === "chat" && words[1] === "dm") {
    chosen = CHAT_DM;
    rest = words.slice(3);
  } else if (words.length >= 2 && words[0] === "chat" && words[1] === "post") {
    rest = words.slice(2);
    if (!(rest.includes("--dm") || lstripPy(body(rest)).startsWith("@"))) return undefined;
    chosen = CHAT_POST;
  } else {
    return undefined;
  }
  return declaredFyi(body(rest)) ? undefined : chosen;
}

/** Python's `str.lstrip()` with no argument: strip its str.isspace() set off the front. */
function lstripPy(text: string): string {
  return text.replace(new RegExp("^[" + PY_SPACE + "]+", "u"), "");
}
// END shared:meld-route

/** `hosts._spelled`: the spelling `words` start with, or null. */
function spelled(words: readonly ShellWord[], spellings: readonly (readonly string[])[]): readonly string[] | null {
  return spellings.find((s) => words.length >= s.length && s.every((part, idx) => words[idx].text === part)) ?? null;
}

/** `hosts._getopt_sequence`: past the program's own options, split at each separator word or trailing separator. */
function getoptSequence(words: readonly ShellWord[], grammar: PaneGrammar): ShellWord[][] {
  const options = grammar.options ?? "";
  const sep = grammar.separator ?? "";
  let i = 0;
  while (i < words.length) {
    const text = words[i].text;
    if (text === "--") {
      i += 1;
      break;
    }
    if (!text.startsWith("-") || text === "-") break;
    i += 1;
    const chars = Array.from(text);
    for (let k = 1; k < chars.length; k++) {
      if (options.includes(chars[k])) {
        if (k + 1 >= chars.length) i += 1;
        break;
      }
    }
  }
  const commands: ShellWord[][] = [[]];
  for (const w of words.slice(i)) {
    if (sep && w.text === sep) {
      commands.push([]);
    } else if (sep && w.text.endsWith(sep) && !w.text.endsWith("\\" + sep)) {
      commands[commands.length - 1].push({ text: w.text.slice(0, w.text.length - sep.length), dynamic: w.dynamic });
      commands.push([]);
    } else {
      commands[commands.length - 1].push(w);
    }
  }
  return commands;
}

/** `hosts._getopt_send`: one command as the send it is, its alias resolved and each flag cluster split, or null. */
function getoptSend(command: readonly ShellWord[], grammar: PaneGrammar,
                    spellings: readonly (readonly string[])[]): ShellWord[] | null {
  if (command.length === 0) return null;
  const aliases = grammar.aliases ?? {};
  const head = command[0].text;
  const verb = Object.prototype.hasOwnProperty.call(aliases, head) ? aliases[head] : head;
  const cmd: ShellWord[] = [{ text: verb, dynamic: command[0].dynamic }, ...command.slice(1)];
  const spelling = spelled(cmd, spellings);
  if (spelling === null) return null;
  const valuesTable = grammar.values ?? {};
  const key = spelling.join(" ");
  const values = Object.prototype.hasOwnProperty.call(valuesTable, key) ? valuesTable[key] : "";
  const out: ShellWord[] = cmd.slice(0, spelling.length);
  let i = spelling.length;
  while (i < cmd.length) {
    const { text, dynamic } = cmd[i];
    if (text === "-h" || (text.startsWith("--") && text !== "--")) return null;
    if (text === "--" || !text.startsWith("-") || text === "-") break;
    i += 1;
    const chars = Array.from(text);
    for (let k = 1; k < chars.length; k++) {
      out.push({ text: "-" + chars[k], dynamic });
      if (values.includes(chars[k])) {
        const rest = chars.slice(k + 1).join("");
        if (rest) {
          out.push({ text: rest, dynamic });
        } else if (i < cmd.length) {
          out.push(cmd[i]);
          i += 1;
        }
        break;
      }
    }
  }
  return [...out, ...cmd.slice(i)];
}

/** `hosts._long_send`: a long-flag CLI's reading of its command path past its flags, or null for help or no send. */
function longSend(words: readonly ShellWord[], spellings: readonly (readonly string[])[]): ShellWord[] | null {
  if (words.some((w) => w.text === "--help" || w.text.startsWith("--help="))) return null;
  for (const spelling of spellings) {
    const at: number[] = [];
    let i = 0;
    while (i < words.length && at.length < spelling.length) {
      const text = words[i].text;
      if (text.startsWith("--")) {
        const follows = i + 1 < words.length ? words[i + 1].text : null;
        const takes = !text.includes("=") && follows !== null && !follows.startsWith("--") && follows !== spelling[at.length];
        i += takes ? 2 : 1;
        continue;
      }
      if (text !== spelling[at.length]) break;
      at.push(i);
      i += 1;
    }
    if (at.length === spelling.length) {
      return [...at.map((k) => words[k]), ...words.filter((_w, k) => !at.includes(k))];
    }
  }
  return null;
}
// END shared:pane-grammar

/** `pane.tables` as the two tables meld-first reads, or null when it is not the shape `door_store::read_pane_tables`
 *  answers. A table this rule cannot trust defers the call: read wrong, a send reads as none, its route as unread, and a
 *  rule Python says stays silent. */
function meldTablesOf(raw: Json): Tables | null {
  if (!isObject(raw) || !isObject(raw.sends) || !isObject(raw.grammar)) return null;
  for (const spellings of Object.values(raw.sends)) {
    if (!Array.isArray(spellings)) return null;
    for (const s of spellings) {
      if (!Array.isArray(s) || s.length === 0 || s.some((part) => typeof part !== "string")) return null;
    }
  }
  for (const grammar of Object.values(raw.grammar)) {
    if (!isObject(grammar)) return null;
  }
  return raw as unknown as Tables;
}

/** `meld_first._reads(call)`: every route the rung reads for itself, less the ones `commands` stand in. */
function meldUnreadRoutes(commands: readonly ShellCommand[], tables: Tables): string[] {
  const stands: { [route: string]: boolean } = {};
  for (const c of commands) {
    if (c.origin === "remote") continue;
    const found = meldRoute(c, tables);
    if (found !== undefined) stands[found] = true;
  }
  const out: string[] = [];
  for (const r of [DM, CHAT_DM, CHAT_POST, DISPATCH_SEND]) {
    if (!stands[r]) out.push(r);
  }
  for (const program of Object.keys(tables.sends)) {
    for (const spelling of tables.sends[program]) {
      const r = "act.cmd." + program + "." + spelling.join(".");
      if (!stands[r]) out.push(r);
    }
  }
  return out;
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function pyInt(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const n = Number(value.trim());
    if (Number.isFinite(n)) return Math.trunc(n);
  }
  throw new TypeError(key + " is not an int");
}

function strList(value: Json): string[] {
  if (!Array.isArray(value)) return [];
  return value.map((v) => String(v ?? ""));
}

function basename(path: string): string {
  const parts = path.split("/");
  return parts[parts.length - 1] ?? "";
}

function escapeRe(ch: string): string {
  return ch.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function editGlobRe(glob: string): RegExp | null {
  const g = glob.trim().toLowerCase().replace(/\\/g, "/");
  if (!g || g === "/") return null;
  const out: string[] = [];
  let i = g.startsWith("/") ? 1 : 0;
  while (i < g.length) {
    if (g.startsWith("**/", i)) {
      out.push("(?:.*/)?");
      i += 3;
    } else if (g.startsWith("**", i)) {
      out.push(".*");
      i += 2;
    } else if (g[i] === "*") {
      out.push("[^/]*");
      i += 1;
    } else if (g[i] === "?") {
      out.push("[^/]");
      i += 1;
    } else {
      out.push(escapeRe(g[i]));
      i += 1;
    }
  }
  const head = g.startsWith("/") ? "^/" : "(?:^|/)";
  try {
    return new RegExp(head + out.join("") + "$", "u");
  } catch {
    return null;
  }
}

/** `path` is facts.target: tool_input's file_path (a NotebookEdit's notebook_path) when it is a non-empty string. */
function editRoutes(tool: string, path: string | null, editRouteNames: readonly string[]): [string, string][] {
  if (path === null) return [];
  const low = path.replace(/\\/g, "/").toLowerCase();
  const trimmed = path.replace(/[/\\]+$/, "");
  const base = basename(trimmed) || path;
  const label = (tool === "Write" ? "a write to " : "an edit of ") + base;
  const out: [string, string][] = [];
  for (const route of editRouteNames) {
    const rx = editGlobRe(route.slice("act.edit.".length));
    if (rx && rx.test(low)) out.push([route, label]);
  }
  return out;
}

const READ_ONLY_FLAGS: readonly string[] = ["--help", "--dry-run"];
const CMD_RUNNERS: readonly string[] = ["npx", "pnpx", "bunx", "uvx"];
const CMD_OPTION_VALUES: readonly string[] = [
  "fleet:--project|--repo|--client-root|--key|--generation",
  "fab:--project|--repo|--client-root|--key|--generation",
  "git:-c|-C|--git-dir|--work-tree|--namespace|--exec-path",
  "sudo:-u|-g|-h|-p|-C|-T|-r|-t|-U",
  "systemctl:-t|--type|-H|--host|-M|--machine|-n|--lines|-o|--output|-p|--property|--state|--signal",
  "timeout:-k|--kill-after|-s|--signal",
  "make:-C|-f|--file|-j|--jobs|-I",
];

function optionValues(): { [prog: string]: { [opt: string]: boolean } } {
  const table: { [prog: string]: { [opt: string]: boolean } } = {};
  for (const row of CMD_OPTION_VALUES) {
    const sep = row.indexOf(":");
    if (sep < 0) continue;
    const prog = row.slice(0, sep).trim().toLowerCase();
    const opts = row.slice(sep + 1).split("|");
    if (!table[prog]) table[prog] = {};
    for (const o of opts) {
      const t = o.trim();
      if (t) table[prog][t] = true;
    }
  }
  return table;
}

function pastOptions(words: readonly string[], i: number, values: { [prog: string]: { [opt: string]: boolean } }): number {
  if (i >= words.length) return i;
  const prog = basename(words[i]).toLowerCase();
  const star = values["*"] ?? {};
  const own = values[prog] ?? {};
  let j = i + 1;
  while (j < words.length && words[j].startsWith("-") && words[j] !== "--") {
    if (!words[j].includes("=") && (star[words[j]] || own[words[j]])) {
      j += 1;
    }
    j += 1;
  }
  return j < words.length && words[j] === "--" ? j + 1 : j;
}

function verbRoutes(
  said: string,
  rawArgv: readonly string[],
  values: { [prog: string]: { [opt: string]: boolean } },
  readOnlyFlags: readonly string[],
): [string, string][] {
  const start = pastOptions([said, ...rawArgv], 0, values) - 1;
  const argv = rawArgv.slice(start);
  if (argv.length === 0 || !WORD_RE.test(argv[0])) return [];
  const verb = argv[0];
  const rest = argv.slice(1);
  for (const w of rest) {
    if (readOnlyFlags.indexOf(w) >= 0) return [];
  }
  const out: [string, string][] = [["act.fleet." + verb, said + " " + verb]];
  if (rest.length > 0 && WORD_RE.test(rest[0])) {
    out.push(["act.fleet." + verb + "." + rest[0], said + " " + verb + " " + rest[0]]);
  }
  for (let i = 0; i < rest.length; i++) {
    const word = rest[i];
    if (word === "--") break;
    const got = FLAG_RE.exec(word);
    if (!got) continue;
    const flagName = got[1];
    out.push(["act.fleet." + verb + "." + flagName, said + " " + verb + " --" + flagName]);
    if (VALUE_LEAVES.indexOf("--" + flagName) >= 0) {
      const val = got[2] !== undefined ? got[2] : (i + 1 < rest.length ? rest[i + 1] : "");
      if (val && WORD_RE.test(val)) {
        out.push(["act.fleet." + verb + "." + val, said + " " + verb + " --" + flagName + " " + val]);
      }
    }
  }
  return out;
}

function shellRoutes(host: Host, knownRoutes: { readonly [route: string]: boolean }): [string, string][] {
  const runners: { [r: string]: boolean } = {};
  for (const r of CMD_RUNNERS) {
    runners[r.toLowerCase()] = true;
  }
  const values = optionValues();
  const depth = 6;
  const readOnlyFlags = READ_ONLY_FLAGS;
  const parsed = host.fact("shell.parse");
  const out: [string, string][] = [];
  const seenPairs: { [key: string]: boolean } = {};
  for (const c of parsed.commands) {
    if (c.origin !== "top" && c.origin !== "shell-c") continue;
    const words = c.words.filter((w) => !w.dynamic).map((w) => w.text);
    if (words.length === 0) continue;
    const program = c.program;
    if (CLI_NAMES.indexOf(program) >= 0) {
      const argv = c.args.map((w) => w.text);
      for (const pair of verbRoutes(program, argv, values, readOnlyFlags)) {
        out.push(pair);
      }
      continue;
    }
    let i = 0;
    while (i < words.length && runners[basename(words[i]).toLowerCase()]) {
      i = pastOptions(words, i, values);
    }
    if (i >= words.length) continue;
    const progWord = basename(words[i]).toLowerCase();
    const starts = [i + 1];
    const past = pastOptions(words, i, values);
    if (past !== i + 1) starts.push(past);
    for (const start of starts) {
      const tokens = [progWord, ...words.slice(start, start + depth - 1).map((w) => w.toLowerCase())];
      for (let k = 1; k <= tokens.length; k++) {
        if (tokens[k - 1].includes(".")) break;
        const route = "act.cmd." + tokens.slice(0, k).join(".");
        const label = tokens.slice(0, k).join(" ");
        const pairKey = route + "\0" + label;
        if (Object.prototype.hasOwnProperty.call(knownRoutes, route) && !seenPairs[pairKey]) {
          seenPairs[pairKey] = true;
          out.push([route, label]);
        }
      }
    }
  }
  return out;
}

function extractLetters(text: string): { [w: string]: boolean } {
  const out: { [w: string]: boolean } = {};
  const low = text.toLowerCase();
  LETTERS_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = LETTERS_RE.exec(low)) !== null) {
    out[m[0]] = true;
  }
  return out;
}

function briefRoutes(host: Host, head: string, whole: string): [string, string][] {
  const tokens = extractLetters(head);
  const every = extractLetters(whole);
  for (const k of Object.keys(tokens)) every[k] = true;
  const out: [string, string][] = [];
  for (const row of strList(host.fact("setting", "doors.brief_kinds"))) {
    const sep = row.indexOf(":");
    if (sep < 0) continue;
    const rawKind = row.slice(0, sep).trim().toLowerCase();
    const words = row.slice(sep + 1).split("|");
    const at = rawKind.indexOf("@");
    const kind = at >= 0 ? rawKind.slice(0, at) : rawKind;
    const scope = at >= 0 ? rawKind.slice(at + 1) : "";
    if (at >= 0 && scope !== "all") continue;
    const bag = at >= 0 ? every : tokens;
    let matched = false;
    for (const w of words) {
      const t = w.trim().toLowerCase();
      if (t && bag[t]) {
        matched = true;
        break;
      }
    }
    if (matched) out.push(["act.brief." + kind, "a " + kind + " brief"]);
  }
  return out;
}

function isAlnum(ch: string): boolean {
  return /[\p{L}\p{N}]/u.test(ch);
}

function namesCone(text: string, cones: readonly string[]): boolean {
  const low = text.toLowerCase();
  for (const raw of cones) {
    const c = raw.trim().toLowerCase();
    if (!c) continue;
    let i = low.indexOf(c);
    while (i >= 0) {
      const before = i > 0 ? low[i - 1] : "";
      const after = i + c.length < low.length ? low[i + c.length] : "";
      const beforeOk = !before || (!isAlnum(before) && before !== "_" && before !== "." && before !== "-");
      const afterOk = c.endsWith("/") || !after || (!isAlnum(after) && after !== "_" && after !== "-");
      if (beforeOk && afterOk) return true;
      i = low.indexOf(c, i + 1);
    }
  }
  return false;
}

function splitWords(text: string): string[] {
  const trimmed = text.replace(PY_STRIP, "");
  return trimmed ? trimmed.split(PY_RUNS) : [];
}

function briefOf(tool: string, inputs: { readonly [key: string]: Json }, host: Host): [string, string][] {
  const leading = 12;
  let routes: [string, string][];
  let text: string;
  if (tool === "SendMessage") {
    const message = typeof inputs.message === "string" ? inputs.message : "";
    routes = briefRoutes(host, splitWords(message).slice(0, leading).join(" "), message);
    text = message;
  } else {
    const prompt = typeof inputs.prompt === "string" ? inputs.prompt : "";
    const desc = typeof inputs.description === "string" ? inputs.description : "";
    const head = [desc, ...splitWords(prompt).slice(0, leading)].join(" ");
    routes = [["act.spawn", "an Agent spawn"], ...briefRoutes(host, head, prompt)];
    text = desc + "\n" + prompt;
  }
  const hasRead = routes.some((r) => r[0] === "act.brief.read");
  const hasBuild = routes.some((r) => r[0] === "act.brief.build");
  const readOnly = hasRead && !hasBuild;
  if (!readOnly && namesCone(text, CHANGE_CONES)) {
    routes.push(["act.brief.change", "a change brief"]);
  }
  return routes;
}

const CHANGE_CONES: string[] = [
  "fleetd/hooks", "fleetd/chatread", "fleetd/seats", "fleetd/defaults.d",
  "fleetd/bones/seatwake", "fleetd/capacity", "fleetd/capboard",
  "fleetd/console_capacity", "fleetd/lanecap", "fleetd/capwords",
  "fleetd/capwordvalues", "fleetd/foldcheckpoint", "fleetd/foldknobs",
  "fleetd/burnfold", "fleetd/modulesfold", "fleetd/poolfold",
  "fleetd/prunefold", "fleetd/searchfold", "fleetd/sessionfold",
  "fleetd/standupfold", "fleetd/landmeter", "fleetd/landops",
  "fleetd/landprojverb", "fleetd/landreliability", "fleetd/projectlands",
  "fleetd/workread_landed", "fleetd/releasehealth", "land/",
  "scripts/deploy.py", "scripts/node_release.py", "scripts/release_census.py",
  "scripts/seat_config.py",
];

function utf8(cp: number): number {
  return cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
}

function fit(raw: string, cap: number): string {
  const text = raw.replace(PY_STRIP, "").split(PY_RUNS).filter((w) => w !== "").join(" ");
  const chars = Array.from(text);
  const size = chars.reduce((n, ch) => n + utf8(ch.codePointAt(0) as number), 0);
  if (size <= cap) return text;
  let end = cap - 3;
  if (end < 0) end = Math.max(0, size + end);
  let cut: string[] = [];
  let used = 0;
  for (const ch of chars) {
    const n = utf8(ch.codePointAt(0) as number);
    if (used + n > end) break;
    cut.push(ch);
    used += n;
  }
  const space = cut.lastIndexOf(" ");
  if (space > Math.floor(cut.length / 2)) cut = cut.slice(0, space);
  return cut.join("").replace(/[ ,;:]+$/, "") + ELLIPSIS;
}

// Only the private Rust replay fact host can supply this status. The live reader builds its own
// route-index answer, never from payload data, and the live event table has no replay event.
type RouteIndex = DoorStoreRoutes | { readonly status: "route_replay"; readonly routes: readonly string[] }; // Private fact envelope.

function routePairs(tool: string, isShell: boolean, target: string | null, inputsOf: () => { readonly [key: string]: Json },
                    routeIndex: RouteIndex, host: Host): [string, string][] {
  if (WRITES.indexOf(tool) >= 0) {
    const edits = routeIndex.status === "route_replay"
      ? routeIndex.routes.filter((r) => r.startsWith("act.edit.")) : routeIndex.edit_routes;
    return editRoutes(tool, target, edits);
  }
  if (isShell) {
    const knownRoutes: { [route: string]: boolean } = {};
    for (const r of routeIndex.routes) knownRoutes[r] = true;
    return shellRoutes(host, knownRoutes);
  }
  return briefOf(tool, inputsOf(), host);
}

export function judge(facts: Facts, host: Host): Verdict {
  const tool = typeof facts.tool === "string" ? facts.tool : "";
  const isShell = SHELL.indexOf(tool) >= 0;
  if (isShell && !(facts.command ?? "").trim()) return ABSTAIN;

  const cwd = facts.cwd ?? "";
  const routeIndex = host.fact("door.store_routes", { cwd }) as RouteIndex;
  if (routeIndex.status === "cold") return { kind: "cannot_decide", why: "not_moved:door.store_cold" };
  if (routeIndex.status === "unreadable") return { kind: "cannot_decide", why: "not_moved:door.store_unreadable" };

  let tin: { readonly [key: string]: Json } | null = null;
  const inputsOf = (): { readonly [key: string]: Json } => {
    if (tin === null) {
      const raw = host.fact("payload", "tool_input");
      tin = isObject(raw) ? raw : {};
    }
    return tin;
  };
  const backgrounded = (): boolean => inputsOf().run_in_background === true;
  let stands = routePairs(tool, isShell, facts.target, inputsOf, routeIndex, host);
  // The private Rust caller decodes Note as data, never as a live hook answer. Replay keeps
  // `store.acts.stands` order (spawn first); only the live consumer moves it to the end.
  if (routeIndex.status === "route_replay") return { kind: "note", text: JSON.stringify(stands) };
  // The note stands on its own: a send to an agent has no door entry to read, so it is said even when `stands` is empty.
  const agentNote = agentNoteOf(tool, inputsOf, host);
  if (stands.length === 0) return agentNote === null ? ABSTAIN : { kind: "note", text: agentNote };

  // Stable partition putting `act.spawn` last, matching Python `sorted(stands, key=lambda row: row[0] == "act.spawn")`.
  stands = [
    ...stands.filter((r) => r[0] !== "act.spawn"),
    ...stands.filter((r) => r[0] === "act.spawn"),
  ];

  const matchedRoutes: string[] = [];
  const seenRoutes: { [route: string]: boolean } = {};
  for (const [route] of stands) {
    if (!seenRoutes[route]) {
      seenRoutes[route] = true;
      matchedRoutes.push(route);
    }
  }
  const fetched = host.fact("door.store_entries", {
    cwd,
    routes: matchedRoutes,
    include_unpinned: isShell,
  }) as DoorStoreEntries;
  if (fetched.status === "cold") return { kind: "cannot_decide", why: "not_moved:door.store_cold" };
  if (fetched.status === "not_moved") {
    return { kind: "cannot_decide", why: "not_moved:" + (fetched.reason ?? "door.bucket_cap") };
  }
  if (fetched.status === "unreadable") return { kind: "cannot_decide", why: "not_moved:door.store_unreadable" };

  const FOREGROUND_RULES: readonly string[] = ["long-tool-calls-run-in-background"];
  const foreground: { [id: string]: boolean } = {};
  for (const id of FOREGROUND_RULES) {
    foreground[id] = true;
  }

  // Every deferral but a sensor admission's is decided before checking latches or staging any effect. A sensor-bound
  // entry is admitted where it is reached (`door.sensor_admit` below, as Python's loop calls `sensorgate.admit`), and its
  // deferral there drops every effect staged before it: a NotMoved commits none, so no latch is spent.
  let needsUnread = false;
  for (const [route] of stands) {
    for (const entry of fetched.entries[route] ?? []) {
      if (foreground[entry.id] && backgrounded()) continue;
      if (entry.sensor_cells.length > 0) continue;
      if (isShell && !entry.pinned) needsUnread = true;
    }
  }

  const unread: { [route: string]: boolean } = {};
  if (needsUnread) {
    const got = host.fact("door.unread_routes", { tool, command: facts.command ?? "" });
    if (got !== null) {
      for (const r of got) unread[r] = true;
    } else {
      const rawRungs = host.fact("setting", "judge.rungs");
      if (!Array.isArray(rawRungs) || rawRungs.some((r) => typeof r !== "string")) {
        return { kind: "cannot_decide", why: "not_moved:door.unread_routes" };
      }
      if (rawRungs.includes("meld-first")) {
        const tables = meldTablesOf(host.fact("pane.tables") as unknown as Json);
        if (tables === null) return { kind: "cannot_decide", why: "not_moved:door.unread_routes" };
        for (const r of meldUnreadRoutes(host.fact("shell.parse").commands, tables)) unread[r] = true;
      }
    }
  }

  const cap = LINE_BYTES;
  const most = 2;
  const rawSid = host.fact("payload", "session_id");
  const sid = typeof rawSid === "string" ? rawSid.trim() : "";
  const rawAgent = host.fact("payload", "agent_id");
  const agent = typeof rawAgent === "string" && rawAgent.trim() ? rawAgent.trim() : null;

  const lines: string[] = [];
  const effects: Effect[] = [];
  const seen: { [id: string]: boolean } = {};

  for (const [route, label] of stands) {
    const bucket: readonly DoorStoreEntry[] = fetched.entries[route] ?? [];
    for (const entry of bucket) {
      const isSensed = entry.sensor_cells.length > 0;
      if (!isSensed && !entry.pinned) {
        if (!isShell || unread[route]) continue;
      }
      const rule = entry.id;
      if (seen[rule] || lines.length >= most || (foreground[rule] && backgrounded())) continue;
      seen[rule] = true;
      if (isSensed) {
        const admitted = host.fact("door.sensor_admit", {
          id: rule,
          cells: entry.sensor_cells,
          moment: route + " (" + label + ")",
        }) as DoorSensorAdmit;
        if (admitted.status === "not_moved") {
          const detail = typeof admitted.detail === "string" && admitted.detail !== "" ? ":" + admitted.detail : "";
          return { kind: "cannot_decide", why: "not_moved:" + admitted.reason + detail };
        }
        // `sensorgate._log`'s row, written after the answer (trusted and staged both), as `caller.after(spend)` writes it.
        if (admitted.row) effects.push({ op: "sensorgate_log", args: { row: admitted.row } });
        if (admitted.reading) {
          lines.push(fit(SENSOR_PREFIX + admitted.reading + ", and you just ran " + label + ". " + entry.line, cap));
        }
        continue;
      }
      const steer = entry.steer || ("door.store." + rule);
      if (host.fact("door.said", { steer })) continue;
      const formatted = fit(PREFIX + "you just ran " + label + ". " + entry.line, cap);
      lines.push(formatted);
      if (sid) {
        effects.push({ op: "mark_scope_note", args: { session: sid, agent, steer } });
      }
    }
  }
  if (agentNote !== null) lines.push(agentNote);
  if (lines.length === 0) return effects.length > 0 ? { kind: "abstain", effects } : ABSTAIN;
  return effects.length > 0
    ? { kind: "note", text: lines.join("\n"), effects }
    : { kind: "note", text: lines.join("\n") };
}

/** The note for a SendMessage whose `to` names a seat the register holds a record for, else null. The register is read
 *  only for that tool, so a call that is not one reads no fact it did not read before. */
function agentNoteOf(tool: string, inputsOf: () => { readonly [key: string]: Json }, host: Host): string | null {
  if (tool !== "SendMessage") return null;
  const to = inputsOf().to;
  if (typeof to !== "string" || to === "") return null;
  const names = host.fact("seat.names");
  if (!Array.isArray(names)) return null;
  for (const name of names) {
    if (typeof name === "string" && name !== "" && name.toLowerCase() === to.toLowerCase()) {
      return bridged(name, inputsOf(), host) ? null : PREFIX + to + AGENT_NOTE + to + " -- TEXT";
    }
  }
  return null;
}

function bridged(name: string, input: { readonly [key: string]: Json }, host: Host): boolean {
  const helper = host.fact("payload", "agent_id");
  return input.to === name && typeof input.message === "string" && input.message !== ""
    && !(typeof helper === "string" && helper !== "")
    && host.fact("env", "FLEET_AGENT_HARNESS") === "claude"
    && host.fact("setting", "seathooks.agent_bridge") !== false;
}
