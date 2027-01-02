// These bytes are load-bearing: a rule that silently changes argv is a STOP-class defect, so every pattern and message
// is a transliteration of the Python, never a paraphrase, and nothing below branches on the SHAPE of a fixture input.
//
// FACTS THIS RULE DECLARES (the host supplies each; the parity test stubs each from Python's own functions):
//   hubcost.env            {on_the_hub, as_typed?}          hubcost.on_the_hub(call.environ)
//   hubcost.owner_lifted   bool                              _owner_lifted(call.environ)  (both halves: flag AND file)
//   hubcost.scan           {reason, scan_max_entries, glob_max_entries, unsettled?} | null   scan_refusal (the filesystem walk, or an unbounded journal read)
//   friction.bypass_prefix string                            friction.bypass_prefix(), for an unsettled scan's count
//   hubcost.commands       {commands: KeyedCommand[]}        shellread's commands + hubcost.shape/tree/repo/bucket/
//                                                            start_reason/host_step, one per command of the call
//   hubcost.conf           {heavy_cpu_s, background_wall_s}  hubcost.Conf()
//   hubcost.host           program | null                    hubcost._host(commands, call.cwd, ...)  (whole call)
//   hubcost.trap           {loop, declared} -> TrapPlan|null  hubcost.trap_plan(...)  (a PURE plan; the write is an effect)
//   hubcost.sidechain      bool                              actors.sidechain_agent(call.payload) is not None
//   path.realpath          path -> path                      os.path.realpath
//   path.stat, path.entries, env:HOME                        the scan precheck's own reads (`nativeScanReason`)
//   shell.parse, payload, env, path.stat  the built facts the body reads directly
//   setting:<key>          every setting the body reads
//
// EFFECTS CONTRACT (meld-1795669827). Three calls in this rung are WRITES, declared as effects on the final verdict
// and executed once by the host sink after the verdict is final (never during fact reads, never on deferral or refusal):
//   hubcost_trap     writes the wrapper script, traps folder, and tick fifo from the pure `hubcost.trap` plan.
//   hubcost_pend     records the measured call's pending row (`<id>.k`) when a trap prefix is emitted.
//   hubcost_settle   settles a completed call on PostToolUse / PostToolUseFailure.
//   friction_record  counts uncertain scans and configured observations (`scanNotes`).
//
// WHAT THE FIXTURE CANNOT PROVE: the reads that ARE a measurement, pinned at the boundary rather than reproduced. The
// rule's decision on a GIVEN answer is proven exactly; the measurement that produces the answer is not:
//   hubcost.book_entries   the learned cost book (a rate over a `hub_cost.rate_window_s` window, CPU seconds learned
//                     from past runs). EXACT: the rule compares `conf.heavy_cpu_s` and `conf.background_wall_s` and
//                     the book's `why` string byte for byte. APPROXIMATE: the book's own rate/window arithmetic,
//                     which the host reader owns and this rule never does.
//   hubcost.commands' reason/host   `start_reason`/`host_step` read declared heap, package-manager argv, script files.
//                     EXACT: the rule's `how` clause and refusal text. APPROXIMATE: the argv they read, which the fixture
//                     answers from the real functions over synthetic commands, not over recorded live traffic.
// A live-traffic replay of recorded hub Bash calls, differences grouped by rule and field, is what would prove the
// measurements; nothing is routed live here, so that replay is a stated condition, not something this lane executes.
//
// Python's `re` and a JS RegExp disagree in exactly the places a guard is probed, so every pattern below is the Python
// one rewritten, not copied (owner_door.ts lists the same five):
//   \b   lookarounds on [\p{L}\p{N}_]   (JS \b and \w are ASCII-only, also under /u)
//   \d   \p{Nd}                         (JS \d is ASCII-only)
//   \s   the PY_S class below           (JS \s lacks U+001C..U+001F and U+0085, adds U+FEFF)
//   .    [^\n]                          (JS . also stops at \r, U+2028 and U+2029)
//   $    (?=\n?$)                       (Python's $ also matches before one final newline)
//   re.I /iu, simple case folding       (without /u, U+017F does not match s)

import type { CompactScriptShellRead, CompactShellCommand, CompactShellCommandObj, CompactShellWord, Effect, Facts, Host, HubcostBookEntries, Json, KeyedCommand, KeyedWord, PathStat, RungDescriptor, ShellCommand, ShellRead, ShellReadWord, TrapPlan, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "hub-cost",
  events: [
    "PreToolUse:Bash",
    "PreToolUse:Monitor",
    "PostToolUse:Bash",
    "PostToolUseFailure:Bash",
    "PostToolUse:Monitor",
    "PostToolUseFailure:Monitor",
    "PreToolUse:Grep",
    "PreToolUse:Glob",
  ],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload",
    "shell.parse",
    "shell.read",
    "hubcost.env",
    "hubcost.owner_lifted",
    "hubcost.commands",
    "hubcost.conf",
    "hubcost.trap",
    "hubcost.scan",
    "hubcost.host",
    "hubcost.sidechain",
    "hubcost.unit_main_pids",
    "hubcost.release_daemons",
    "hubcost.tree",
    "hubcost.pa_search",
    "hubcost.book_entries",
    "hubcost.trap_env",
    "hubcost.script_spawns",
    "hubcost.unit_glob",
    "path.realpath",
    "path.stat",
    "path.read",
    "path.entries",
    "path.listdir",
    "path.walk",
    "env:HOME",
    "setting:hub_cost.glob_max_entries",
    "setting:hub_cost.unsettled_recursive",
    "setting:hub_cost.walk_max_entries",
    "setting:hub_cost.walk_refused_roots",
    "setting:hub_cost.cap",
    "setting:hub_cost.refuse",
    "setting:hub_cost.remote_suite",
    "setting:hub_cost.pyspy_nonblocking",
    "setting:hub_cost.loop_burst",
    "setting:hub_cost.loop_unbounded_action",
    "setting:hub_cost.ptrace_protected_units",
    "setting:hub_cost.test_reroute",
    "setting:hub_cost.hub_only",
    "setting:hub_cost.command_groups",
    "setting:hub_cost.start_heavy",
    "setting:hub_cost.deploy_clones",
    "setting:hub_cost.heavy_cpu_s",
    "setting:hub_cost.scope",
    "setting:box_weight.tool_memory_high_mb",
    "friction.bypass_prefix",
  ],
  effects: ["hubcost_trap", "hubcost_pend", "hubcost_settle", "friction_record"],
};

const LOOP_MAX_S = 1800;
const STALE_S = 604800;
const SHAPE_WORDS = 1;
const SCOPE_WAIT_S = 5.0;
const WALK_CPU_S = 20;
const WALK_MAX_BYTES = 268435456;
const LONG_LIVED: readonly string[] = [
  "rust-analyzer",
  "clangd",
  "pylsp",
  "python -m pylsp",
  "pyright-langserver",
  "typescript-language-server",
  "vscode-json-language-server",
  "gopls",
  "jdtls",
  "basedpyright-langserver",
  "mcp",
  "python -m mcp",
];
const WALK_WALL_S = 120;
const LOOP_BURST_PROGRAMS: string[] = [
  "git", "gh", "ssh", "curl", "grep", "rg", "jq", "python", "node", "fab", "fleet",
];
const TEST_REROUTE_PREFIX = "fab test --repo {repo} -- ";
const TEST_REROUTE_LAUNCHERS: string[] = ["timeout"];
const TEST_REROUTE_BARE = true;
const START_LIGHT: string[] = ["pnpm install --frozen-lockfile --offline --ignore-scripts"];
const HOST_PROGRAMS: string[] = [
  "fab", "move_seat.py", "deploy.py", "install_prepush.py",
  "install_skills.py", "install_commithooks.py", "unit_identity.py", "unit_drain.py",
];
const HOST_SCRIPT_BYTES = 65536;
const SCOPE_TASKS_MAX = 256;
const FAB_SPELLINGS: string[] = [
  "jest=fab jest --repo {repo} --detach -- {args}",
  "npm test=fab js --repo {repo} --detach test {rest}",
  "pnpm test=fab js --repo {repo} --detach test {rest}",
  "yarn test=fab js --repo {repo} --detach test {rest}",
  "cv index=systemctl --user start --no-block cv-index.service",
  "*=fab test --repo {repo} --detach -- {command}",
];
const LAUNCHERS: string[] = [
  "npx", "bunx", "pnpm exec", "pnpm dlx", "npm exec", "yarn exec", "yarn dlx", "uv run", "poetry run", "pipx run",
];
const TREE_BUCKET_DOUBLINGS = 1;
const START_LIGHT_IN_DEPLOY_CLONE: string[] = [
  "pnpm fetch --frozen-lockfile",
  "pnpm install --frozen-lockfile --offline",
];
const STDIO_PLAIN: string[] = ["perf"];
const MEMORY_MIB_FLAGS: string[] = ["--max-old-space-size", "--max_old_space_size"];
const TRANSPORT_SHAPES: string[] = [
  "fab test", "fab build", "fab run", "fab jest", "fab vitest", "fab js", "fab gate",
  "fab job", "fab tail", "fab capacity", "fab nodes", "fab status", "fab artifacts", "fab input",
];
const TRANSPORT_HELPERS: string[] = ["git status", "git rev-parse", "cat", "tail", "head"];
function fabSend(shape: string): boolean {
  const [first, ...rest] = shape.split(" | ");
  return /^fab (test|job)\b/.test(first) && rest.every((s) => /^grep\b/.test(s) || TRANSPORT_HELPERS.includes(s));
}
const SCOPE_SLICES: string[] = ["agents-*"];
const SCOPE_CPU_CORES = 4;
const TOOL_IO_WEIGHT = 1;
const SCOPE_CPU_PERIOD_MS = 10;
const SCOPE_SEAT_SLICE = true;
const HEAVY_SHARE = 0.5;
const LOCAL_MEMORY_MIB = 256;
const HUB_ONLY_PROGRAMS: string[] = ["fleet", "fleetc", "cv"];
const HUB_ONLY_CPU_S = 120;
const NAMED_PATHS_MAX = 9;
const BACKGROUND_WALL_S = 30;
const RATE_CORES = 1;
const MIN_RUNS = 1.5;
const FAMILY_MIN_RUNS = 5;
const SCAN_MAX_ENTRIES = 256;
function globMaxEntries(setting: (key: string) => Json): number {
  const n = Number(setting("hub_cost.glob_max_entries"));
  return Number.isFinite(n) && n >= 1 ? Math.trunc(n) : 32768;
}
const SCOPE_ADOPT_WAIT_S = 0.5;

// --- the shapes this rule reads back from a fact (the types live in host.d.ts beside the other host facts) ---

type Key = readonly [string, number, string | null];

/** Python's str.isspace(), as a JS character class body (JS \s and trim() disagree with it). */
const PY_S = "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
const WORD = "\\p{L}\\p{N}_";
const PUNCTUATION = "();<>|&";
const PIPE = " | ";
const CALL = " ; "; // Between the members of a call priced as one (book.rs CALL).
const V_H = 6; // hubcost.py: N_H,H,N_L,L,T_H,T_L,V_H,V_L,E_H,SEEN,E_W,E_R = range(12)

const NUM_ONLY = /^[0-9]+$/;
// Python's `\d` is Unicode `Nd` (any decimal digit), and its `float()` accepts them; JS `Number` does not. So the
// sleep's number is read as a run of Nd and each digit taken by its offset in the run.
const SLEEP = /^(\p{Nd}+(?:\.\p{Nd}+)?)([smhd]?)$/u;
const UNIT: { [suffix: string]: number } = { "": 1, s: 1, m: 60, h: 3600, d: 86400 };

/** The value (0..9) of one `\p{Nd}` code point: its offset from the start of its contiguous run of ten. */
function ndValue(cp: number): number {
  let start = cp;
  while (start > 0 && /^\p{Nd}$/u.test(String.fromCodePoint(start - 1))) start -= 1;
  return cp - start;
}

/** A run of Unicode decimal digits (`\p{Nd}`, an optional `.`) as its number, as Python's `float()` reads it. */
function pyNumber(digits: string): number {
  let out = 0;
  let scale = 1;
  let after = false;
  for (const ch of digits) {
    if (ch === ".") {
      after = true;
      continue;
    }
    const digit = ndValue(ch.codePointAt(0) as number);
    if (after) {
      scale /= 10;
      out += digit * scale;
    } else {
      out = out * 10 + digit;
    }
  }
  return out;
}

/** Python's `re.escape` for the literals spliced into a pattern (words from a lead, a root path). */
function reEscape(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\/]/g, "\\$&");
}

/** Python's `"%s" % value`: a string as itself, a bool as True/False, an int as its digits, None as None. */
function pyStr(value: Json): string {
  if (value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  return String(value);
}

/** Python's shlex.quote. */
function shQuote(text: string): string {
  if (text === "") return "''";
  if (/^[A-Za-z0-9_@%+=:,./-]+$/.test(text)) return text;
  return "'" + text.split("'").join("'\"'\"'") + "'";
}

/** Python's shlex.join. */
function shJoin(words: readonly string[]): string {
  return words.map(shQuote).join(" ");
}

/** Python's os.path.relpath, lexically (both paths absolute, as the rung passes them). */
function relPath(target: string, start: string): string {
  const norm = (p: string): string[] => {
    const out: string[] = [];
    for (const part of p.split("/")) {
      if (part === "" || part === ".") continue;
      if (part === "..") {
        if (out.length > 0 && out[out.length - 1] !== "..") out.pop();
        else out.push("..");
      } else out.push(part);
    }
    return out;
  };
  const base = norm(start);
  const dest = norm(target);
  let i = 0;
  while (i < base.length && i < dest.length && base[i] === dest[i]) i += 1;
  const up: string[] = [];
  for (let k = i; k < base.length; k++) up.push("..");
  const rest = dest.slice(i);
  if (up.length === 0 && rest.length === 0) return ".";
  return up.concat(rest).join("/");
}

/** `_relative`: the call's text from the repository's root on a node — the hub's absolute root becomes `.`. */
function relative(text: string, root: string): string {
  const stripped = root.replace(/\/+$/, "");
  if (stripped === "") return text;
  const last = stripped[stripped.length - 1];
  const lastIsWord = new RegExp("[" + WORD + "]", "u").test(last);
  const boundary = lastIsWord ? "(?![" + WORD + "])" : "(?=[" + WORD + "])";
  const pattern = new RegExp(reEscape(stripped) + "(?=/|" + boundary + "|$)", "gu");
  return text.replace(pattern, ".");
}

/** `format(template, **values)` for the names the fab-spelling templates carry, `{{`/`}}` unescaped. */
function formatTemplate(template: string, values: { [name: string]: string }): string {
  let out = template.split("{{").join("\u0000").split("}}").join("\u0001");
  for (const name of Object.keys(values)) out = out.split("{" + name + "}").join(values[name]);
  return out.split("\u0000").join("{").split("\u0001").join("}");
}

/** Python's `"%s..." % (a, b)` for a template whose only escapes are `%%` and the positional `%s`. */
function pyFormat(template: string, values: readonly string[]): string {
  let out = "";
  let next = 0;
  for (let i = 0; i < template.length; i++) {
    if (template[i] === "%" && i + 1 < template.length) {
      if (template[i + 1] === "%") {
        out += "%";
        i += 1;
        continue;
      }
      if (template[i + 1] === "s") {
        out += values[next++];
        i += 1;
        continue;
      }
    }
    out += template[i];
  }
  return out;
}

interface SpellingRow {
  readonly lead: string;
  readonly template: string;
}

/** Each `hub_cost.fab_spellings` row, split as `lead, _, template = row.partition("=")`. */
function spellingRows(raw: Json): readonly SpellingRow[] {
  if (!Array.isArray(raw)) throw new TypeError("hub_cost.fab_spellings is not a list");
  return raw.map((row) => {
    const text = String(row);
    const at = text.indexOf("=");
    return at < 0 ? { lead: text, template: "" } : { lead: text.slice(0, at), template: text.slice(at + 1) };
  });
}

/** Python's `shlex.shlex(body, posix=True, punctuation_chars=True)` with `whitespace_split`, or null on a lex error. */
/** Python's `shlex.shlex(body, posix=True, punctuation_chars=True)` with `whitespace_split`, or null on a lex error.
 *
 * shlex's own defaults, NARROWER than Python's `str.isspace()`: whitespace is " \t\r\n" (a NBSP or a U+3000 inside a
 * word stays in the word); the commenter "#" starts a comment at the START of a token and ends the token mid-word
 * (`a#b` is `a`, `a #b` is `a`), but is literal when quoted or escaped; quotes are `'` and `"`; a run of the punctuation
 * chars `();<>|&` is one token. This is what `whole_spelling` reads a call with, so it is shlex, not the shell. */
const SHLEX_SPACE = " \t\r\n";

function shlexWords(body: string): readonly string[] | null {
  const out: string[] = [];
  let token = "";
  let quoted = false;
  let state: "start" | "word" | "punct" = "start";
  let i = 0;
  const n = body.length;
  const endToken = (): void => {
    if (token !== "" || quoted) out.push(token);
    token = "";
    quoted = false;
  };
  const readQuoted = (quote: string): boolean => {
    i += 1;
    quoted = true;
    while (i < n) {
      const c = body[i];
      if (quote === '"' && c === "\\" && i + 1 < n) {
        i += 1;
        token += body[i++];
        continue;
      }
      if (c === quote) {
        i += 1;
        return true;
      }
      token += c;
      i += 1;
    }
    return false; // No closing quotation
  };
  while (i < n) {
    const ch = body[i];
    if (state === "punct") {
      if (PUNCTUATION.includes(ch)) {
        token += ch;
        i += 1;
        continue;
      }
      state = "start";
      endToken();
      continue;
    }
    if (SHLEX_SPACE.includes(ch)) {
      state = "start";
      endToken();
      i += 1;
      continue;
    }
    if (ch === "#") {
      while (i < n && body[i] !== "\n") i += 1;
      state = "start";
      endToken();
      continue;
    }
    if (ch === "\\") {
      if (i + 1 >= n) return null;
      token += body[i + 1];
      i += 2;
      state = "word";
      continue;
    }
    if (ch === "'" || ch === '"') {
      if (!readQuoted(ch)) return null;
      state = "word";
      continue;
    }
    if (PUNCTUATION.includes(ch)) {
      endToken();
      token = ch;
      state = "punct";
      i += 1;
      continue;
    }
    token += ch;
    i += 1;
    state = "word";
  }
  if (state !== "start" || token !== "" || quoted) endToken();
  return out;
}

function isPunctuationRun(text: string): boolean {
  if (text === "") return false;
  for (const ch of text) if (!PUNCTUATION.includes(ch)) return false;
  return true;
}

function samePrefix(actual: readonly string[], prefix: readonly string[]): boolean {
  if (actual.length < prefix.length) return false;
  for (let i = 0; i < prefix.length; i++) if (actual[i] !== prefix[i]) return false;
  return true;
}

/** `whole_spelling`: the command that runs a whole call off the shared machine. */
function wholeSpelling(text: string, root: string, cwd: string | null, rows: readonly SpellingRow[]): string {
  const rel = cwd && root ? relPath(cwd, root) : ".";
  let body = relative(text, root).replace(/^\s*cd \.(?:\/)?\s*&&\s*/, "");
  const words = shlexWords(body);
  const simple = words !== null && words.length > 0 && !words.some(isPunctuationRun);
  if (rel !== "." && rel !== "" && !rel.startsWith("..")) body = "cd " + shQuote(rel) + " && " + body;
  const command = "bash -c " + shQuote(body);
  for (const row of rows) {
    const lead = row.lead.trim();
    if (lead === "*") {
      return formatTemplate(row.template.trim(), { repo: shQuote(root), command, args: "", rest: "" }).trim().split(/\s+/).join(" ");
    }
    const leadWords = lead.split(/\s+/);
    if (!(simple && leadWords.length > 0 && samePrefix(words as readonly string[], leadWords))) continue;
    const args = (words as readonly string[]).slice(1).map(shQuote).join(" ");
    const rest = (words as readonly string[]).slice(leadWords.length).map(shQuote).join(" ");
    return formatTemplate(row.template.trim(), { repo: shQuote(root), command, args, rest }).trim().split(/\s+/).join(" ");
  }
  return "fab test --repo " + shQuote(root) + " --detach -- " + command;
}

/** `spelling`: the fab command that runs this command on a node, alone or as the whole call. */
function spelling(
  command: KeyedCommand,
  root: string,
  cwd: string | null,
  rows: readonly SpellingRow[],
  whole: string | null,
  wholeCwd: string | null,
): string {
  if (whole !== null && whole.trim() !== command.words.map((w) => w.text).join(" ").trim()) {
    return wholeSpelling(whole, root, wholeCwd || cwd, rows);
  }
  const words = command.words.map((w) => w.text);
  let quoted = words.map(shQuote).join(" ");
  const rel = cwd && root ? relPath(cwd, root) : ".";
  if (rel !== "." && rel !== "" && !rel.startsWith("..")) quoted = "sh -c " + shQuote("cd " + shQuote(rel) + " && " + quoted);
  const spelled = command.shape[0];
  const at = command.shape[1];
  const end = command.shape[2];
  for (const row of rows) {
    const lead = row.lead.trim();
    if (lead !== "*" && spelled !== lead && !(spelled || "").startsWith(lead + " ")) continue;
    const rest = words.slice(end).map(shQuote).join(" ");
    const args = words.slice(at + 1).map(shQuote).join(" ");
    return formatTemplate(row.template.trim(), { repo: shQuote(root), command: quoted, args, rest }).trim().split(/\s+/).join(" ");
  }
  return "fab test --repo " + shQuote(root) + " --detach -- " + quoted;
}

/** `_PATH_STOPS`: what ends a word when a call's text is read for absolute paths. */
const PATH_STOPS = " \t\n\r\f\v'\"`;&|()<>=:";

/** `_abs_paths`: every word of `text` that is an absolute path, read with no regex and no shell. */
function absPaths(text: string): string[] {
  const out: string[] = [];
  let word = "";
  for (const ch of text + " ") {
    if (PATH_STOPS.includes(ch)) {
      if (word.startsWith("/")) out.push(word);
      word = "";
    } else {
      word += ch;
    }
  }
  return out;
}

/** `carried`: the text a fab line built by `spelling` carries to the node. */
function carriedText(command: { readonly words: readonly { readonly text: string }[] }, root: string, whole: string | null): string {
  const own = command.words.map((w) => w.text).join(" ");
  if (whole !== null && whole.trim() !== own.trim()) return relative(whole, root);
  return own;
}

/** A command `hub_cost.hub_only` sets aside: its book key, the command, the row that names it, and its tree. */
interface HubOnlyKey {
  key: Key;
  command: KeyedCommand;
  row: string;
  root: string | null;
}

/** `hub_only_row`: the `hub_cost.hub_only` row that names a command, else null. */
function hubOnlyRow(
  command: { readonly program: string; readonly words: readonly { readonly text: string; readonly dynamic: boolean }[] },
  rows: readonly string[],
): string | null {
  if (command.words.length === 0 || command.words[0].dynamic) return null;
  for (const row of rows) {
    const lead = row.split(/\s+/).filter(Boolean);
    if (lead.length === 0 || command.program !== lead[0]) continue;
    const verbs: string[] = [];
    for (const w of command.words.slice(command.program === "git" ? gitVerbAt(command.words, 0) : 1)) {
      if (verbs.length === lead.length - 1 || w.dynamic) break;
      if (!w.text.startsWith("-")) verbs.push(w.text);
    }
    if (verbs.length === lead.length - 1 && verbs.every((v, i) => v === lead[i + 1])) return lead.join(" ");
  }
  return null;
}

const PROGRAM_PLACE = /(?:^|[^A-Za-z0-9])(?:PATH|HOME)\+?=/;
const DECLARES: ReadonlySet<string> = new Set(["export", "declare", "typeset", "readonly", "local", "unset"]);
const REBINDS: ReadonlySet<string> = new Set(["alias", "hash", "read", "mapfile", "readarray", "getopts"]);

/** Whether a call says where programs are found, or what a name runs: an assignment to PATH, HOME or a program's own
 *  `*_HOME` or `*_PATH`, an alias, git's `--exec-path`, or a declaration the reader cannot settle. The words of such a call
 *  do not say what it starts. */
function movesPrograms(parsed: ShellRead, text: string): boolean {
  return PROGRAM_PLACE.test(text) || parsed.commands.some((c) => REBINDS.has(c.program)
    || (c.program === "printf" && c.words.some((w) => w.text.startsWith("-v")))
    || (DECLARES.has(c.program) && c.words.some((w) => w.dynamic || PROGRAM_PLACE.test(w.text + "=")))
    || c.words.some((w) => w.text.startsWith("--exec-path")));
}

/** Whether the running stop gives a call `hub_cost.hub_only_cpu_s`: every command it starts is one `hub_cost.hub_only` names, a
 *  `hub_cost.transport_helpers` helper or a word of the shell, and none is in a loop, went unread or may be another program than it reads (`movesPrograms`). Anything else beside a
 *  named command, known dear or never measured, keeps the call under `hub_cost.heavy_cpu_s`. */
function hubOnlyWhole(parsed: ShellRead, text: string, rows: readonly string[], helpers: readonly string[]): boolean {
  let named = false;
  for (const c of parsed.commands) {
    if (hubOnlyRow(c, rows) !== null) named = true;
    else if (c.words.length > 0 && !FREE_PROGRAMS.has(c.program) && hubOnlyRow(c, helpers) === null) return false;
  }
  return named && parsed.unread === null && parsed.loops === 0 && parsed.loop_bodies.length === 0 && !movesPrograms(parsed, text);
}

/** `no_node_form`: why a call has no node form, else null. */
function noNodeForm(
  programs: readonly string[],
  text: string,
  root: string | null,
  home: Json,
  absent: readonly string[],
): string | null {
  for (const program of programs) {
    if (absent.includes(program) || (absent.includes("cv") && CV_PROGRAM.test(program))) {
      return "`" + program + "` is not installed on fab nodes (hub_cost.hub_only_programs)";
    }
  }
  const places: string[] = [];
  for (const p of [typeof home === "string" ? home : null, root ? pyDirname(pyRstripSlash(root)) : null]) {
    if (p && pyRstripSlash(p)) places.push(pyRstripSlash(p));
  }
  for (const path of absPaths(text || "")) {
    if (places.some((p) => path === p || path.startsWith(p + "/"))) {
      return "`" + path + "` is a path on this machine, which a node's checkout does not have";
    }
  }
  return null;
}

function pyRstripSlash(text: string): string {
  let end = text.length;
  while (end > 0 && text[end - 1] === "/") end--;
  return text.slice(0, end);
}

/** `NO_NODE`: what a refusal says in place of a fab line for a call with no node form. */
function noNodeHow(why: string): string {
  return "It has no node form: " + why + ". A command that belongs on the hub is named in hub_cost.hub_only, which runs it "
    + "here under hub_cost.hub_only_cpu_s; otherwise ask the lead";
}

const STAGED = "`fab run --repo <checkout> --input <dir> -- <command>` (any checkout will do; the job finds <dir> as $FAB_INPUT_DIR)";
/** What `rootsReason` says of such a root; the composer's assistant line reads it (rust/crates/fleetd-hooks/src/pa_hint.rs). */
const OUTSIDE_GIT = "a root outside any git checkout";
const TRANSCRIPTS = " (session transcripts)";
const HIDDEN = " (under a hidden folder)";

/** `hub_only_refusal`. */
function hubOnlyRefusal(shape: string, cpu: number, bar: number, row: string, why: string | null): string {
  return "Refused before exec: `" + shape + "` costs " + fixed0(cpu) + " s of CPU a run here (its running cost), over hub_cost.hub_only_cpu_s "
    + "(" + fixed0(bar) + "), the bar under which hub_cost.hub_only runs `" + row + "` on the hub. It has no node form: "
    + (why || "hub_cost.hub_only names it") + "; ask the lead.";
}

function dedupe(names: readonly string[]): string[] {
  const seen: Set<string> = new Set();
  const out: string[] = [];
  for (const name of names) {
    if (!seen.has(name)) {
      seen.add(name);
      out.push(name);
    }
  }
  return out;
}

/** `_shape_pattern`: a regex for one `hub_cost.test_reroute` shape where a command starts. */
function shapePattern(lead: string, launchers: readonly string[]): RegExp | null {
  const words = lead.split(/\s+/).filter((w) => w !== "");
  if (words.length === 0) return null;
  // `python[0-9.]*(?:[ \t]+-(?!m\b)[A-Za-z]+)*`, its `\b` rewritten as a Unicode word-boundary lookahead.
  const pythonArm = "python[0-9.]*(?:[ \\t]+-(?!m(?![\\p{L}\\p{N}_]))[A-Za-z]+)*";
  const program = "(?:[^" + PY_S + ";&|()<>'\"]*/)?" + (words[0] === "python" ? pythonArm : reEscape(words[0]));
  const rest = words.slice(1).map((w) => "[" + PY_S + "]+" + reEscape(w)).join("");
  const names = launchers.filter((w) => w !== "" && !/[ \t\n;&|()<>'"]/.test(w)).map(reEscape);
  // Allow zero or more chained launchers (e.g. `env K=V timeout 240 go test`, `timeout 300 env K=V cargo test`).
  // `env` explicitly excludes `-C`/`--chdir` so directory-changing invocations never reroute silently.
  const envArm = "(?:[^" + PY_S + ";&|()<>'\"]*/)?env(?:[ \\t]+(?:-u[ \\t]+[A-Za-z_][A-Za-z0-9_]*|--unset=[A-Za-z_][A-Za-z0-9_]*|-i|-0|--ignore-environment|--|[A-Za-z_][A-Za-z0-9_]*=[^" + PY_S + ";&|()<>]*))*[ \\t]+";
  const launcherArm = names.length > 0
    ? "(?:[^" + PY_S + ";&|()<>'\"]*/)?(?:" + names.join("|") + ")(?:[ \\t]+(?:-[^" + PY_S
      + ";&|()<>'\"]*|[0-9][0-9.]*[smhd]?))*[ \\t]+"
    : null;
  const launch = "(?:" + (launcherArm ? envArm + "|" + launcherArm : envArm) + ")*";
  // Allow bash's `time` keyword (`time ...`, `time -p ...`, `time -- ...`) before the rerouted command so `fab test`
  // is inserted after `time`, keeping `time` timing the node run locally on the hub.
  const leadTime = "(?:time(?:[ \\t]+(?:-p|--))?[ \\t]+)?";
  const source = "(?:^|(?<=[\n;&|(]))(?<![A-Za-z_][A-Za-z0-9_]*=\\()([ \\t]*" + leadTime + ")((?:[A-Za-z_][A-Za-z0-9_]*=[^" + PY_S + ";&|()<>]*[ \\t]+)*)("
    + launch + program + rest + ")(?=[" + PY_S + ";&|)]|$)";
  return new RegExp(source, "gu");
}

/** `_typed_at`: the command as the seat wrote it, from `start` to the next separator outside quotes. */
function typedAt(text: string, start: number): string {
  let quote = "";
  let i = start;
  while (i < text.length) {
    const ch = text[i];
    if (quote) {
      if (ch === "\\" && quote === '"') {
        i += 2;
        continue;
      }
      if (ch === quote) quote = "";
    } else if (ch === "'" || ch === '"') {
      quote = ch;
    } else if (ch === "\\") {
      i += 2;
      continue;
    } else if (";&|()<>\n".includes(ch)) {
      if (ch === "<" || ch === ">") {
        let j = i;
        while (j > start && (text[j - 1] === " " || text[j - 1] === "\t")) j -= 1;
        let k = j;
        while (k > start && NUM_ONLY.test(text[k - 1])) k -= 1;
        if (k < j && (k === start || text[k - 1] === " " || text[k - 1] === "\t")) i = k;
      }
      break;
    }
    i += 1;
  }
  return text.slice(start, i).trim();
}

/** Whether what stands at `at` in `text` is read by the call's own shell, where the function a reroute defines
 *  (BARE_NAME) exists: not inside quotes (the text of `bash -c`, `sh -c`, `ssh`, a script string), not in a
 *  here-document's body, not in a comment. A `$( )`, a subshell and backticks are the same shell, quoted around or not. */
function ownShellAt(text: string, at: number): boolean {
  const open: string[] = []; // '"', "(" and "`", innermost last
  const bodies: { readonly word: string; readonly tabs: boolean }[] = [];
  const heredoc = /<<(-?)[ \t]*(?:'([^'\n]*)'|"([^"\n]*)"|\\?([A-Za-z_][^ \t\n;&|()<>]*))/y;
  let i = 0;
  while (i < at) {
    const ch = text[i];
    const top = open.length > 0 ? open[open.length - 1] : "";
    if (ch === "\\") {
      i += 2;
      continue;
    }
    if (ch === "$" && text[i + 1] === "(") {
      open.push("(");
      i += 2;
      continue;
    }
    if (ch === "`") {
      if (top === "`") open.pop();
      else open.push("`");
    } else if (top === '"') {
      if (ch === '"') open.pop();
    } else if (ch === '"') {
      open.push('"');
    } else if (ch === "'") {
      const escapes = text[i - 1] === "$";
      i += 1;
      while (i < text.length && text[i] !== "'") i += escapes && text[i] === "\\" ? 2 : 1;
      if (i >= at) return false;
    } else if (ch === "#" && (i === 0 || " \t\n;&|(".includes(text[i - 1]))) {
      while (i < text.length && text[i] !== "\n") i += 1;
      if (i >= at) return false;
      continue;
    } else if (ch === "(") {
      open.push("(");
    } else if (ch === ")") {
      if (top === "(") open.pop();
    } else if (ch === "<" && text[i + 1] === "<") {
      if (text[i + 2] === "<") {
        i += 3;
        continue;
      }
      heredoc.lastIndex = i;
      const found = heredoc.exec(text);
      if (found) {
        bodies.push({ word: found[2] ?? found[3] ?? found[4], tabs: found[1] === "-" });
        i = heredoc.lastIndex;
        continue;
      }
    } else if (ch === "\n" && bodies.length > 0) {
      let from = i + 1;
      for (const body of bodies.splice(0)) {
        for (;;) {
          if (from >= text.length) return false;
          const end = text.indexOf("\n", from);
          const line = text.slice(from, end < 0 ? text.length : end);
          from = end < 0 ? text.length : end + 1;
          if ((body.tabs ? line.replace(/^\t+/, "") : line) === body.word) break;
        }
      }
      if (from > at) return false;
      i = from;
      continue;
    }
    i += 1;
  }
  return open.length === 0 || open[open.length - 1] !== '"';
}

/** `disclosure`: the line a reroute owes. A disclosure, never a refusal: the call still runs. */
function disclosure(typed: readonly string[], spelled: string, note: string | null = null, hasTsc: boolean = false): string {
  const first = typed[0];
  const rest = typed.length === 1 ? "" : " (and " + (typed.length - 1) + " more)";
  return ("[fleet] ran on a fab node (hub_cost.test_reroute); not a refusal."
    + (hasTsc ? " A node with no `tsc` on its PATH answers command not found, and nothing was checked." : " The command still runs.")
    + (note === null ? "" : " " + note));
}

//: hub_cost.test_reroute_bare: the head that drops fab's own lines so a rerouted run prints what the local one would.
//: This is `_BARE_RUN` exactly as Python holds it after its own `% (BARE_NAME, "%s")` — a ONE-stage template with two
//: `%s` slots and `%%s` escapes; `pyFormat` does the `% (prefix, FAB_OWN)` substitution once.
const BARE_NAME = "__fleet_fab_test";
const FAB_OWN = "^(fab|fab-run|fabd-node): ";
const BARE_RUN = BARE_NAME + "() { %s\"$@\" 2>&1 | awk '/%s/ { if (!o) { h = h $0 ORS } else { t = t $0 ORS } next } "
  + "{ o = 1; printf \"%%s\", t; t = \"\"; print; fflush() } END { if (!o) printf \"%%s\", h }'; "
  + "return \"${PIPESTATUS[0]}\"; }\n";

interface Reroute {
  readonly command: string;
  readonly moved: readonly KeyedCommand[];
  readonly note: string;
  /** The lost-output note when a moved build writes outside its checkout: the file stays on the node. */
  readonly lost?: string;
}

function wantsHelp(words: readonly KeyedWord[]): boolean {
  return words.some((w) => w.text === "-h" || w.text === "--help");
}

function wantsHelpOrVersion(entry: KeyedCommand): boolean {
  const args = entry.words.slice(1);
  if (wantsHelp(args)) return true;
  const prog = entry.program;
  const isTscOrVitest = (prog === "tsc" || prog === "vitest") && args.length === 1;
  for (const w of args) {
    if (w.text === "--") break;
    if (!w.dynamic && (w.text === "--version" || w.text === "-V" || (isTscOrVitest && w.text === "-v"))) return true;
  }
  return false;
}

/** `reroute`: (new command, the moved commands, the disclosure) when every test run can go to a node in place. */
function reroute(
  call: { readonly command: string | null; readonly cwd: string | null; readonly tool: string | null },
  found: readonly KeyedCommand[],
  leads: readonly string[],
  template: string | null,
  launchers: readonly string[],
  bare: boolean,
  realpath: (path: string) => string,
  noNode?: (entry: KeyedCommand) => boolean,
): Reroute | null {
  if (leads.length === 0 || !template || call.tool !== "Bash" || call.command === null) return null;
  const moved: KeyedCommand[] = [];
  const rels: string[] = [];
  const roots: string[] = [];
  let lost: string | null = null;
  for (const entry of found) {
    const spelled = entry.shape[0] || "";
    if (leads.some((lead) => spelled === lead || spelled.startsWith(lead + " "))) {
      if (wantsHelpOrVersion(entry)) return null;
      if (!entry.root) return null;
      if (noNode && noNode(entry)) return null;
      const realRoot = realpath(entry.root);
      const realCwd = realpath(entry.cwd || call.cwd || "");
      if (realCwd !== realRoot && !realCwd.startsWith(realRoot + "/")) return null;
      const rel = realCwd === realRoot ? "" : realCwd.slice(realRoot.length + 1);
      const out = lostBuildOutput(entry, realRoot, entry.cwd || call.cwd || null);
      if (out !== null && lost === null) lost = out;
      moved.push(entry);
      rels.push(rel);
      if (!roots.includes(entry.root)) roots.push(entry.root);
    }
  }
  if (moved.length === 0 || roots.length !== 1) return null;
  const text = call.command;
  const spans: [number, number][] = [];
  const typed: [number, string][] = [];
  for (const lead of leads) {
    const leadWords = lead.split(/\s+/).filter((w) => w !== "");
    if (leadWords.length === 0 || leadWords.some((w) => !text.includes(w))) continue;
    const pattern = shapePattern(lead, launchers);
    if (pattern === null) continue;
    pattern.lastIndex = 0;
    let m = pattern.exec(text);
    while (m !== null) {
      // group 1 is leading whitespace + optional bash `time` prefix; group 2 is the leading NAME=value run.
      const g1Start = m.index + m[1].length;
      spans.push([g1Start, g1Start + m[2].length]);
      typed.push([g1Start, typedAt(text, g1Start)]);
      if (m[0].length === 0) pattern.lastIndex += 1; // never spin on a zero-width match
      m = pattern.exec(text);
    }
  }
  // Words put into another shell's text cannot see the function, and their quotes would break that text's: no reroute.
  if (spans.length !== moved.length || !spans.every(([start]) => ownShellAt(text, start))) return null;
  const root = roots.pop() as string;
  let prefix = formatTemplate(template, { repo: shQuote(root) });
  let head = "";
  if (bare && prefix.endsWith(" ")) {
    head = pyFormat(BARE_RUN, [prefix, FAB_OWN]);
    prefix = BARE_NAME + " ";
  }
  const subFor = (rel: string): string => rel === "" ? "" : "sh -c 'cd \"$1\" && shift && exec \"$@\"' _ " + shQuote(rel) + " ";
  const paired = spans
    .slice()
    .sort((a, b) => a[0] - b[0])
    .map((span, i) => ({ span, rel: rels[i] ?? "" }));
  let out = text;
  const order = paired.slice().sort((a, b) => b.span[0] - a.span[0]);
  for (const { span, rel } of order) {
    const start = span[0];
    const end = span[1];
    const assigns = out.slice(start, end);
    out = out.slice(0, start) + prefix + subFor(rel) + (assigns ? "env " : "") + out.slice(start);
  }
  typed.sort((a, b) => a[0] - b[0]);
  const spelledPrefix = formatTemplate(template, { repo: shQuote(root) }) + subFor(rels[0] ?? "");
  const note = lost === null ? null
    : "The file `" + lost + "` stays on the node and is not brought back by this call:"
      + " rerun with the output under the checkout and `--artifact <that path>` so the job ships it back.";
  const hasTsc = moved.some((entry) => {
    const s = entry.shape?.[0] || "";
    return s === "tsc" || s.startsWith("tsc ");
  });
  return { command: head + out, moved, note: disclosure(typed.map((pair) => pair[1]), spelledPrefix, note, hasTsc), lost: lost ?? undefined };
}

/** `head`, `wc` or `tail -n` with only flags and counts: it reads the pipe, names no file and follows nothing. */
function readsOnlyItsPipe(m: KeyedCommand): boolean {
  if (m.program !== "head" && m.program !== "wc" && !(m.program === "tail" && m.words[1]?.text.startsWith("-n"))) return false;
  return m.words.slice(1).every((w) => !w.dynamic && /^(-[^fF]*|\+?[0-9]+)$/.test(w.text));
}

const SYSTEMCTL_VALUE_OPTS: ReadonlySet<string> = new Set([
  "-t", "--type", "--state", "-H", "--host", "-M", "--machine", "-p", "--property",
  "-n", "--lines", "-o", "--output", "--root", "-s", "--signal", "--kill-whom", "--timestamp",
]);

const PIPE_TRUNC_VALUE_OPTS: ReadonlySet<string> = new Set([
  "-n", "-c", "--lines", "--bytes", "-s", "--sleep-interval", "--pid", "--max-unchanged-stats",
]);

/** `head` or `tail` reading its pipe (no file operand, not following `-f`/`-F`, not `--help`/`--version`). */
function isPositionalPipeTruncator(c: ShellCommand): boolean {
  if (c.program !== "head" && c.program !== "tail") return false;
  if (wantsHelp(c.args)) return false;
  let endOpts = false;
  for (let i = 0; i < c.args.length; i += 1) {
    const t = c.args[i].text;
    if (!endOpts && t === "--") {
      endOpts = true;
      continue;
    }
    if (!endOpts && t.startsWith("-") && t.length > 1) {
      if (t === "--version" || t === "--follow" || t.startsWith("--follow=") || (!t.startsWith("--") && /^-[a-zA-Z]*[fF]/.test(t))) {
        return false;
      }
      if (PIPE_TRUNC_VALUE_OPTS.has(t)) i += 1;
      continue;
    }
    if (t !== "-") return false;
  }
  return true;
}

/** Diagnostic command whose positional truncation (`| head` / `| tail`) hides the real failure, or null. */
function diagnosticPipeSource(c: ShellCommand): string | null {
  if (c.origin === "remote" || wantsHelp(c.args)) return null;
  if (c.program === "journalctl") {
    const [opts] = journalOptions(c.args.map(scanWordOf));
    if (opts.some(([name]) => JOURNAL_NOREAD.has(name))) return null;
    return "journalctl";
  }
  if (c.program === "systemctl") {
    for (let i = 0; i < c.args.length; i += 1) {
      const w = c.args[i];
      const t = w.text;
      if (t === "--") break;
      if (t.startsWith("-")) {
        if (SYSTEMCTL_VALUE_OPTS.has(t)) i += 1;
        continue;
      }
      return !w.dynamic && t === "list-units" ? "systemctl list-units" : null;
    }
    return null;
  }
  if (c.program === "fab") {
    const pos: string[] = [];
    for (const w of c.args) {
      if (w.text === "--") break;
      if (w.text.startsWith("-")) continue;
      if (w.dynamic) break;
      pos.push(w.text);
      if (pos.length === 2) break;
    }
    if (pos[0] === "job" && pos[1] === "log") return "fab job log";
    if (pos[0] === "gate") return "fab gate";
  }
  return null;
}

function diagPipeRefusal(commands: readonly ShellCommand[]): Verdict | null {
  for (const c of commands) {
    if (c.origin === "remote" || c.piped_from === null) continue;
    if (!isPositionalPipeTruncator(c)) continue;
    const up = commands[c.piped_from];
    if (!up) continue;
    const diag = diagnosticPipeSource(up);
    if (diag === null) continue;
    const way = diag === "fab job log"
      ? "Save the full log (`fab job log JOB > FILE`) and read around the first failure, or filter with `grep`."
      : diag === "journalctl"
        ? "Use `journalctl -n N` (or `--since`), save to a file (`> FILE`), or filter with `grep`."
        : diag === "systemctl list-units"
          ? "Narrow with a pattern or flag (`systemctl list-units PATTERN`, `--state=failed`), save to a file (`> FILE`), or filter with `grep`."
          : "Use `--limit`, save to a file (`> FILE`), or filter with `grep`.";
    return {
      kind: "refuse",
      reason: "Refused before exec: `" + diag + " | " + c.program + "` cuts diagnostic output by position, which hides the first failure. " + way,
      cell: "diag_pipe." + diag,
    };
  }
  return null;
}

/* * `charged_keys`: one key per command, except that a pipeline's members are one key (shapes joined by PIPE, in order,
 * at the first member's bucket and repository). A pipeline is charged once, so a heavy call's credit is not given in
 * full to each member nothing proved light.
 * The assistant's own search prints after it has searched, so a plain reader behind it adds nothing to its price
 *. */
function chargedKeys(found: readonly KeyedCommand[]): readonly { readonly key: Key; readonly command: KeyedCommand }[] {
  const byId: Map<number, KeyedCommand> = new Map();
  for (const entry of found) byId.set(entry.id, entry);
  const headOf: Map<number, number> = new Map();
  const groups: Map<number, KeyedCommand[]> = new Map();
  const order: number[] = [];
  for (const entry of found) {
    let first = entry;
    const seen: Set<number> = new Set();
    while (first.piped_from !== null && !seen.has(first.id)) {
      const cached = headOf.get(first.id);
      if (cached !== undefined) {
        const target = byId.get(cached);
        if (target) first = target;
        break;
      }
      seen.add(first.id);
      const up = byId.get(first.piped_from);
      if (!up) break;
      first = up;
    }
    for (const id of seen) headOf.set(id, first.id);
    headOf.set(entry.id, first.id);
    let list = groups.get(first.id);
    if (!list) {
      list = [];
      groups.set(first.id, list);
      order.push(first.id);
    }
    list.push(entry);
  }
  const out: { key: Key; command: KeyedCommand }[] = [];
  const seenKeys: Set<string> = new Set();
  for (const id of order) {
    const all = groups.get(id) as KeyedCommand[];
    const members = isPaSearchCommand(all[0]) ? all.filter((m, i) => i === 0 || !readsOnlyItsPipe(m)) : all;
    const shapes = members.map((m) => (m.key !== null ? m.key : [m.shape[0] || "", 0, null]) as Key);
    const first = shapes[0];
    const key: Key = shapes.length === 1 ? first : [shapes.map((k) => k[0]).join(PIPE), first[1], first[2]];
    const marker = JSON.stringify(key);
    if (!seenKeys.has(marker)) {
      seenKeys.add(marker);
      out.push({ key, command: members[0] });
    }
  }
  return out;
}

function stringList(value: Json, key: string): readonly string[] {
  if (!Array.isArray(value)) throw new TypeError(key + " is not a list");
  return value.map((item) => String(item));
}

function stringOrNull(value: Json): string | null {
  return typeof value === "string" ? value : null;
}

function sameKey(a: Key, b: Key): boolean {
  return a[0] === b[0] && a[1] === b[1] && a[2] === b[2];
}

//: `_WHY`: the two ways a heavy key is named.
const WHY: { [why: string]: string } = {
  measured: "`%s` cost %.0f s of CPU on its last measured run here, in a tree this size",
  family: "`%s` was never measured, and its family's runs were heavy (last %.0f s of CPU)",
};

/** `"%.0f" % value`: Python's round-half-to-even on the integer part (CPU seconds here are whole or .5). */
function fixed0(value: number): string {
  if (!Number.isFinite(value)) return "inf";
  const floor = Math.floor(value);
  const diff = value - floor;
  let rounded: number;
  if (diff > 0.5) rounded = floor + 1;
  else if (diff < 0.5) rounded = floor;
  else rounded = floor % 2 === 0 ? floor : floor + 1;
  return String(rounded);
}

/** `_WHY[why] % (key[0], cell[V_H])`. */
function whyText(why: string, key: Key, cell: readonly number[]): string {
  const first = key[0];
  // `pyFormat` spells only %s: the number is already Python's `%.0f` (`fixed0`).
  return pyFormat(WHY[why].replace("%.0f", "%s"), [first, fixed0(cell[V_H])]);
}

function fixed2(value: number): string {
  return Number.isFinite(value) ? value.toFixed(2) : "inf";
}

/** Truthful heavy-cell clause naming the actual threshold crossed (rate_cores, EWMA heavy_cpu_s, or heavy_share)
 *  so a rate-heavy or EWMA-heavy cell never prints a sub-threshold V_H beside `over hub_cost.heavy_cpu_s`. */
function heavyClause(why: string, key: Key, cell: readonly number[], conf: BookConf, limit: string): string {
  const first = key[0];
  if (why === "measured" && cell[V_H] < conf.heavy_cpu_s) {
    if (cell[E_W] >= conf.background_wall_s && cell[E_R] >= conf.rate_cores) {
      return "`" + first + "` averaged " + fixed2(cell[E_R]) + " cores (" + fixed0(cell[E_H]) + " s of CPU over "
        + fixed0(cell[E_W]) + " s wall) here, in a tree this size, over hub_cost.rate_cores ("
        + pyFloatStr(conf.rate_cores) + ", wall >= hub_cost.background_wall_s " + fixed0(conf.background_wall_s) + ")";
    }
    if (cell[E_W] < conf.background_wall_s && cell[E_H] >= conf.heavy_cpu_s) {
      return "`" + first + "` averaged " + fixed0(cell[E_H]) + " s of CPU a run here, in a tree this size, over hub_cost.heavy_cpu_s (" + limit + ")";
    }
    return "`" + first + "` was heavy on most recent runs here (last " + fixed0(cell[V_H])
      + " s of CPU), over hub_cost.heavy_share (" + pyFloatStr(conf.share) + ")";
  }
  if (why === "family" && cell[V_H] < conf.heavy_cpu_s) {
    // A family hit is decided only by heavy_share over family_min_runs plus freshness (bookHeavy): rate_cores
    // is never read on this arm, so naming it would print a threshold that did not decide the refusal.
    return "`" + first + "` was never measured, and its family was heavy on most recent runs (last " + fixed0(cell[V_H])
      + " s of CPU), over hub_cost.heavy_share (" + pyFloatStr(conf.share) + ")";
  }
  return whyText(why, key, cell) + ", over hub_cost.heavy_cpu_s (" + limit + ")";
}


// --- native on-hub PreToolUse:Bash fast path (fail-closed deferral for anything unrecognized or complex) ---

const N_H = 0;
const H_IDX = 1;
const T_H = 4;
const E_H = 8;
const E_W = 10;
const E_R = 11;

const FREE_PROGRAMS: ReadonlySet<string> = new Set([
  "cd", "pushd", "popd", "dirs", "echo", "printf", "export", "set", "unset", "declare", "typeset",
  "local", "readonly", "read", "test", "[", "[[", "true", "false", ":", "shift", "return", "exit",
  "wait", "type", "hash", "alias", "unalias", "umask", "ulimit", "let", "getopts", "shopt", "jobs",
  "times", "break", "continue", "disown", "help", "history", "mapfile", "readarray", "caller",
]);

const SHELLS: ReadonlySet<string> = new Set(["bash", "sh", "zsh", "dash", "ksh"]);
const INTERPRETERS: ReadonlySet<string> = new Set([
  "python", "python3", "python3.12", "python3.13", "python3.14", "perl", "ruby", "node", "nodejs",
]);
const PYTHON_PROGRAM = /^python(?:[23](?:\.\d+)?)?$/;

const BARE_WORD = /^[A-Za-z][A-Za-z0-9_:+-]*$/;
const KV_NUM = /^([A-Za-z_][A-Za-z0-9_-]*)=([0-9]+)$/;
const JOBS_FLAG = /^(-j|--jobs=)([0-9]+)$/;
const SAFE_PATH = /^[A-Za-z0-9._/+-]+$/;
const SLICE_WORD = /^[A-Za-z0-9*?_.:-]+$/;
const NON_ASCII = /[^\x00-\x7f]/;
const ASCII_SPACE = /[ \t\n\r\x0b\x0c\x1c-\x1f]/;

const PY_SPAWN_API = /\b(?:run|call|check_call|check_output|Popen|getoutput|getstatusoutput|system|popen|exec[lv]p?e?|spawn[lv]p?e?|posix_spawnp?)\b/;

/** Whether `shellread.script_spawns` could yield a command from this Python body. Its AST reads a spawn site only as a call
 *  of an API `_python_spawn` decodes, reached through an `import` of os or subprocess (an alias, or a `from` import):
 *  the body must spell `os` or `subprocess` AND one of those API names. Python's tokenizer folds identifiers to NFKC
 *  (fullwidth `ｏｓ` is `os`), so the body is folded first. A body that spells neither spawns nothing in Python: its
 *  scan has only the call's own commands, which this rule reads. */
function pyMaySpawn(src: string): boolean {
  const folded = src.normalize("NFKC");
  return /\b(?:os|subprocess)\b/.test(folded) && PY_SPAWN_API.test(folded);
}

const PY_SPACE_RE = new RegExp("[" + PY_S + "]", "u");
const LS_VALUE_FLAGS: ReadonlySet<string> = new Set([
  "-I", "--ignore", "--hide", "--quoting-style", "--sort", "--format", "--time",
  "--time-style", "--width", "--tabsize", "-w", "-T",
]);
const PKG_OPERANDS: { readonly [manager: string]: ReadonlySet<string> } = {
  npm: new Set(["--prefix", "--cache", "--registry", "--userconfig", "--workspace", "-w"]),
  pnpm: new Set(["-C", "--dir", "--filter", "--filter-prod", "--store-dir", "--workspace-dir"]),
  yarn: new Set(["--cwd", "--cache-folder", "--modules-folder", "--use-yarnrc"]),
};
const PKG_VERB_ALIAS: { readonly [manager: string]: { readonly [verb: string]: string } } = {
  npm: { i: "install", add: "install" },
  pnpm: { i: "install" },
};
const PKG_DIRS: ReadonlySet<string> = new Set(["-C", "--dir", "--prefix", "--cwd"]);

const CRC32_TABLE: readonly number[] = [
  0x00000000, 0x77073096, 0xee0e612c, 0x990951ba, 0x076dc419, 0x706af48f, 0xe963a535, 0x9e6495a3,
  0x0edb8832, 0x79dcb8a4, 0xe0d5e91e, 0x97d2d988, 0x09b64c2b, 0x7eb17cbd, 0xe7b82d07, 0x90bf1d91,
  0x1db71064, 0x6ab020f2, 0xf3b97148, 0x84be41de, 0x1adad47d, 0x6ddde4eb, 0xf4d4b551, 0x83d385c7,
  0x136c9856, 0x646ba8c0, 0xfd62f97a, 0x8a65c9ec, 0x14015c4f, 0x63066cd9, 0xfa0f3d63, 0x8d080df5,
  0x3b6e20c8, 0x4c69105e, 0xd56041e4, 0xa2677172, 0x3c03e4d1, 0x4b04d447, 0xd20d85fd, 0xa50ab56b,
  0x35b5a8fa, 0x42b2986c, 0xdbbbc9d6, 0xacbcf940, 0x32d86ce3, 0x45df5c75, 0xdcd60dcf, 0xabd13d59,
  0x26d930ac, 0x51de003a, 0xc8d75180, 0xbfd06116, 0x21b4f4b5, 0x56b3c423, 0xcfba9599, 0xb8bda50f,
  0x2802b89e, 0x5f058808, 0xc60cd9b2, 0xb10be924, 0x2f6f7c87, 0x58684c11, 0xc1611dab, 0xb6662d3d,
  0x76dc4190, 0x01db7106, 0x98d220bc, 0xefd5102a, 0x71b18589, 0x06b6b51f, 0x9fbfe4a5, 0xe8b8d433,
  0x7807c9a2, 0x0f00f934, 0x9609a88e, 0xe10e9818, 0x7f6a0dbb, 0x086d3d2d, 0x91646c97, 0xe6635c01,
  0x6b6b51f4, 0x1c6c6162, 0x856530d8, 0xf262004e, 0x6c0695ed, 0x1b01a57b, 0x8208f4c1, 0xf50fc457,
  0x65b0d9c6, 0x12b7e950, 0x8bbeb8ea, 0xfcb9887c, 0x62dd1ddf, 0x15da2d49, 0x8cd37cf3, 0xfbd44c65,
  0x4db26158, 0x3ab551ce, 0xa3bc0074, 0xd4bb30e2, 0x4adfa541, 0x3dd895d7, 0xa4d1c46d, 0xd3d6f4fb,
  0x4369e96a, 0x346ed9fc, 0xad678846, 0xda60b8d0, 0x44042d73, 0x33031de5, 0xaa0a4c5f, 0xdd0d7cc9,
  0x5005713c, 0x270241aa, 0xbe0b1010, 0xc90c2086, 0x5768b525, 0x206f85b3, 0xb966d409, 0xce61e49f,
  0x5edef90e, 0x29d9c998, 0xb0d09822, 0xc7d7a8b4, 0x59b33d17, 0x2eb40d81, 0xb7bd5c3b, 0xc0ba6cad,
  0xedb88320, 0x9abfb3b6, 0x03b6e20c, 0x74b1d29a, 0xead54739, 0x9dd277af, 0x04db2615, 0x73dc1683,
  0xe3630b12, 0x94643b84, 0x0d6d6a3e, 0x7a6a5aa8, 0xe40ecf0b, 0x9309ff9d, 0x0a00ae27, 0x7d079eb1,
  0xf00f9344, 0x8708a3d2, 0x1e01f268, 0x6906c2fe, 0xf762575d, 0x806567cb, 0x196c3671, 0x6e6b06e7,
  0xfed41b76, 0x89d32be0, 0x10da7a5a, 0x67dd4acc, 0xf9b9df6f, 0x8ebeeff9, 0x17b7be43, 0x60b08ed5,
  0xd6d6a3e8, 0xa1d1937e, 0x38d8c2c4, 0x4fdff252, 0xd1bb67f1, 0xa6bc5767, 0x3fb506dd, 0x48b2364b,
  0xd80d2bda, 0xaf0a1b4c, 0x36034af6, 0x41047a60, 0xdf60efc3, 0xa867df55, 0x316e8eef, 0x4669be79,
  0xcb61b38c, 0xbc66831a, 0x256fd2a0, 0x5268e236, 0xcc0c7795, 0xbb0b4703, 0x220216b9, 0x5505262f,
  0xc5ba3bbe, 0xb2bd0b28, 0x2bb45a92, 0x5cb36a04, 0xc2d7ffa7, 0xb5d0cf31, 0x2cd99e8b, 0x5bdeae1d,
  0x9b64c2b0, 0xec63f226, 0x756aa39c, 0x026d930a, 0x9c0906a9, 0xeb0e363f, 0x72076785, 0x05005713,
  0x95bf4a82, 0xe2b87a14, 0x7bb12bae, 0x0cb61b38, 0x92d28e9b, 0xe5d5be0d, 0x7cdcefb7, 0x0bdbdf21,
  0x86d3d2d4, 0xf1d4e242, 0x68ddb3f8, 0x1fda836e, 0x81be16cd, 0xf6b9265b, 0x6fb077e1, 0x18b74777,
  0x88085ae6, 0xff0f6a70, 0x66063bca, 0x11010b5c, 0x8f659eff, 0xf862ae69, 0x616bffd3, 0x166ccf45,
  0xa00ae278, 0xd70dd2ee, 0x4e048354, 0x3903b3c2, 0xa7672661, 0xd06016f7, 0x4969474d, 0x3e6e77db,
  0xaed16a4a, 0xd9d65adc, 0x40df0b66, 0x37d83bf0, 0xa9bcae53, 0xdebb9ec5, 0x47b2cf7f, 0x30b5ffe9,
  0xbdbdf21c, 0xcabac28a, 0x53b39330, 0x24b4a3a6, 0xbad03605, 0xcdd70693, 0x54de5729, 0x23d967bf,
  0xb3667a2e, 0xc4614ab8, 0x5d681b02, 0x2a6f2b94, 0xb40bbe37, 0xc30c8ea1, 0x5a05df1b, 0x2d02ef8d,
];

/** Standard IEEE 802.3 CRC32 over UTF-8 bytes, matching Python's `zlib.crc32(text.encode("utf-8", "replace"))`. */
function crc32Utf8(text: string, appendSpace = false): number {
  let crc = 0xffffffff;
  const n = text.length;
  let i = 0;
  while (i < n) {
    while (i + 3 < n) {
      const c0 = text.charCodeAt(i);
      const c1 = text.charCodeAt(i + 1);
      const c2 = text.charCodeAt(i + 2);
      const c3 = text.charCodeAt(i + 3);
      if ((c0 | c1 | c2 | c3) >= 0x80) break;
      crc = CRC32_TABLE[(crc ^ c0) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ c1) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ c2) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ c3) & 0xff] ^ (crc >>> 8);
      i += 4;
    }
    if (i >= n) break;
    let cp = text.charCodeAt(i);
    if (cp < 0x80) {
      crc = CRC32_TABLE[(crc ^ cp) & 0xff] ^ (crc >>> 8);
      i += 1;
      continue;
    }
    if (cp >= 0xd800 && cp <= 0xdbff && i + 1 < n) {
      const low = text.charCodeAt(i + 1);
      if (low >= 0xdc00 && low <= 0xdfff) {
        cp = 0x10000 + ((cp - 0xd800) << 10) + (low - 0xdc00);
        i += 1;
      } else {
        cp = 0xfffd;
      }
    } else if (cp >= 0xdc00 && cp <= 0xdfff) {
      cp = 0xfffd;
    }
    if (cp < 0x800) {
      crc = CRC32_TABLE[(crc ^ (0xc0 | (cp >> 6))) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ (0x80 | (cp & 0x3f))) & 0xff] ^ (crc >>> 8);
    } else if (cp < 0x10000) {
      crc = CRC32_TABLE[(crc ^ (0xe0 | (cp >> 12))) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ (0x80 | ((cp >> 6) & 0x3f))) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ (0x80 | (cp & 0x3f))) & 0xff] ^ (crc >>> 8);
    } else {
      crc = CRC32_TABLE[(crc ^ (0xf0 | (cp >> 18))) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ (0x80 | ((cp >> 12) & 0x3f))) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ (0x80 | ((cp >> 6) & 0x3f))) & 0xff] ^ (crc >>> 8);
      crc = CRC32_TABLE[(crc ^ (0x80 | (cp & 0x3f))) & 0xff] ^ (crc >>> 8);
    }
    i += 1;
  }
  if (appendSpace) crc = CRC32_TABLE[(crc ^ 0x20) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

function shapeHashSpace(text: string): string {
  return "#" + (crc32Utf8(text, true) & 0xffffff).toString(16).padStart(6, "0");
}

/** `hubcost._ls_mode`: "@directory", "@recursive", or "@unknown". */
function lsMode(words: readonly ShellReadWord[]): string {
  let mode = "@directory";
  let i = 0;
  while (i < words.length) {
    const w = words[i];
    const text = w.text;
    if (w.dynamic || w.split || w.glob) return "@unknown";
    if (text === "--") break;
    if (LS_VALUE_FLAGS.has(text)) {
      i += 2;
      continue;
    }
    if (text.startsWith("--")) {
      if (text.length > 3 && "--recursive".startsWith(text)) mode = "@recursive";
    } else if (text.startsWith("-")) {
      for (let at = 1; at < text.length; at++) {
        const letter = text[at];
        if (letter === "I" || letter === "w" || letter === "T") {
          if (at === text.length - 1) i += 1;
          break;
        }
        if (letter === "R") mode = "@recursive";
      }
    }
    i += 1;
  }
  return mode;
}

/** `hubcost._shell_files`: explicit executed files and interactive mode, or null. */
function shellFiles(words: readonly ShellReadWord[]): readonly [readonly string[], boolean, number] | null {
  let i = 1;
  let noexec = false;
  let stdin = false;
  let interactive = false;
  let dump = false;
  let rcfile: string | null = null;
  let norc = false;
  let inline = false;
  while (i < words.length) {
    const w = words[i];
    if (w.dynamic) return null;
    const t = w.text;
    if (t === "--" || t === "-") {
      i += 1;
      break;
    }
    if ((!t.startsWith("-") && !t.startsWith("+")) || t === "+") break;
    if (t === "--rcfile" || t === "--init-file") {
      i += 1;
      if (i >= words.length) return null;
      rcfile = words[i].dynamic ? null : words[i].text;
    } else if (t === "--dump-strings" || t === "--dump-po-strings") {
      dump = true;
    } else if (t === "--norc") {
      norc = true;
    } else if (!t.startsWith("--")) {
      for (let k = 1; k < t.length; k++) {
        const flag = t[k];
        if (flag === "c") inline = true;
        else if (flag === "n") noexec = t[0] === "-";
        else if (flag === "i") interactive = t[0] === "-";
        else if (flag === "D") dump = t[0] === "-";
        else if (flag === "s") stdin = true;
        else if (flag === "o" || flag === "O") {
          i += 1;
          if (i >= words.length || words[i].dynamic) return null;
          if (flag === "o" && words[i].text === "noexec") noexec = t[0] === "-";
        }
      }
    }
    i += 1;
    if (inline) break;
  }
  if (dump || noexec) return interactive ? [[], true, 0] : null;
  const paths: string[] = interactive && rcfile && !norc ? [rcfile] : [];
  if (!stdin && !inline && i < words.length && !words[i].dynamic) {
    paths.push(words[i].text);
  }
  return paths.length > 0 || interactive ? [paths, interactive, !stdin && !inline ? i : 0] : null;
}

/** A script's first argument that a `# light-modes:` line can name: a literal word (`image`) or flag (`--needs`). */
function lightWord(arg: ShellReadWord | undefined): arg is ShellReadWord {
  return arg !== undefined && !arg.dynamic && !arg.glob && /^(?:--?)?[A-Za-z0-9][A-Za-z0-9_-]*$/.test(arg.text);
}

function lightMode(text: string, arg: ShellReadWord | undefined): boolean {
  if (!lightWord(arg)) return false;
  for (const line of text.split("\n", 40)) {
    if (!line.startsWith("#")) break;
    const said = new RegExp("^#[ \\t]*light-modes:[ \\t]*(.*)$").exec(line);
    if (said === null) continue;
    return said[1].split(/[ \t]+/).includes(arg.text);
  }
  return false;
}

/** `hubcost._word`: shape word normalization matching Python `hubcost.py`. */
function shapeWord(text: string): string {
  if (BARE_WORD.test(text)) return text;
  if (ASCII_SPACE.test(text) || (NON_ASCII.test(text) && PY_SPACE_RE.test(text))) {
    return "#" + (crc32Utf8(text) & 0xffffff).toString(16).padStart(6, "0");
  }
  if (NUM_ONLY.test(text)) {
    const trimmed = text.replace(/^0+/, "") || "0";
    return "~" + trimmed.length;
  }
  if (text.includes("/")) {
    let end = text.length;
    while (end > 0 && text.charCodeAt(end - 1) === 47) end -= 1;
    if (end === 0) return "_";
    const slash = text.lastIndexOf("/", end - 1);
    const tail = text.slice(slash + 1, end);
    return tail || "_";
  }
  const nodot = text.split(".").join("");
  const allDigits = nodot.length > 0 && NUM_ONLY.test(nodot);
  return text.includes(".") && !allDigits ? text : "_";
}

/** `hubcost._cost_token`: cost-carrying numeric option tokens. */
function costToken(text: string): string | null {
  if (text.includes("=")) {
    const m1 = KV_NUM.exec(text);
    if (m1) return m1[1] + "=~" + (m1[2].replace(/^0+/, "") || "0").length;
    if (text.startsWith("--jobs=")) {
      const m2 = JOBS_FLAG.exec(text);
      if (m2) return "-j~" + (m2[2].replace(/^0+/, "") || "0").length;
    }
    return null;
  }
  if (text.startsWith("-j")) {
    const m2 = JOBS_FLAG.exec(text);
    if (m2) return "-j~" + (m2[2].replace(/^0+/, "") || "0").length;
  }
  return null;
}

const NO_GROUPS: ReadonlySet<string> = new Set();

const GIT_VALUED = new Set(["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source"]);

function gitVerbAt(words: readonly { readonly text: string; readonly dynamic: boolean }[], at: number): number {
  let i = at + 1;
  while (i < words.length && !words[i].dynamic && words[i].text.startsWith("-") && words[i].text !== "--help" && words[i].text !== "--") {
    i += GIT_VALUED.has(words[i].text) ? 2 : 1;
  }
  return Math.min(i, words.length);
}

const GIT_PATH_VERBS = new Set(["add", "checkout", "diff", "log", "restore"]);

/** Whether a path names one file by its looks: a dot inside its last part, and nothing that spreads (a folder, a glob,
 *  git's `:` magic). */
function namesAFile(path: string): boolean {
  return !path.startsWith(":") && !/[*?[]/.test(path) && path.slice(path.lastIndexOf("/") + 1).indexOf(".") > 0;
}

/** Whether the git call whose verb stands at `at` works on a few named files only: `checkout --theirs a.rs` is not the
 *  checkout of a branch, so it has a price of its own (`@paths`). More than `most` files (hub_cost.named_paths_max), a
 *  folder, a glob or a computed word is priced as the whole tree. */
function fewNamedPaths(words: readonly ShellReadWord[], at: number, most: number): boolean {
  if (at >= words.length || words[at].dynamic || !GIT_PATH_VERBS.has(words[at].text)) return false;
  const verb = words[at].text;
  const args = words.slice(at + 1);
  if (args.some((w) => w.dynamic || w.glob || w.split || w.text.startsWith("--pathspec-from-file"))) return false;
  const dash = args.findIndex((w) => w.text === "--");
  let names: readonly ShellReadWord[];
  if (dash >= 0) names = args.slice(dash + 1);
  else if (verb === "add" || verb === "restore"
    || (verb === "checkout" && args.some((w) => w.text === "--theirs" || w.text === "--ours"))) {
    names = args.filter((w) => !w.text.startsWith("-"));
  } else return false;
  return names.length > 0 && names.length <= most && names.every((w) => namesAFile(w.text));
}

/** `hubcost.shape`: full port matching Python `hubcost.py`, returning `[spelled, at, end]` or null. */
function nativeShape(
  c: ShellCommand,
  launchers: ReadonlySet<string>,
  want: number,
  groups: ReadonlySet<string> = NO_GROUPS,
  namedMax: number = 0,
): readonly [string, number, number] | null {
  const words = c.words;
  if (words.length === 0 || words[0].dynamic || FREE_PROGRAMS.has(c.program)) return null;
  let spelled = c.program;
  let at = 0;
  for (let step = 0; step < 3; step++) {
    const nxt = at + 1 < words.length && !words[at + 1].dynamic ? words[at + 1].text : "";
    let j: number;
    if (launchers.has(spelled)) {
      j = at + 1;
    } else if (nxt !== "" && launchers.has(spelled + " " + nxt)) {
      j = at + 2;
    } else {
      break;
    }
    while (j < words.length && words[j].text.startsWith("-") && !words[j].dynamic) j += 1;
    if (j >= words.length || words[j].dynamic) return null;
    spelled = words[j].text.split("/").pop() || "";
    at = j;
  }
  if (SHELLS.has(spelled)
    && words.slice(at + 1, at + 4).some((w) => w.text.startsWith("-") && !w.text.startsWith("--") && w.text.slice(1).includes("c"))) {
    const startup = shellFiles(words.slice(at));
    if (startup === null || !startup[1]) return null;
  }
  const isPy = spelled.startsWith("python") && PYTHON_PROGRAM.test(spelled);
  if (isPy) spelled = "python";
  const parts: string[] = spelled === "ls" ? [spelled, lsMode(words.slice(at + 1))] : [spelled];
  let kept = 0;
  let extra = 0;
  let i = spelled === "git" ? gitVerbAt(words, at) : at + 1;
  let end = at + 1;
  // hub_cost.command_groups: a program (or program-verb) whose next word is the command keeps that word too, so
  // `T sub scan` and `T sub refs` are priced apart under a group `T sub`.
  const named: string[] = [spelled];
  if (!isPy && groups.has(spelled)) want = Math.max(want, 1);
  const plain = want;
  const fab = spelled === "fab";
  let dashed = false;
  while (i < words.length && (kept < want || extra < 3)) {
    const w = words[i];
    const t = w.text;
    if (w.dynamic) {
      if (isPy && kept === 0 && parts.length === 1) {
        const tail = t.replace(/\/+$/, "").split("/").pop() || "";
        if (tail !== "" && !tail.includes("$") && !tail.includes("`")) {
          parts.push(shapeWord(tail));
          kept += 1;
          end = i + 1;
        }
      }
      break;
    }
    if (t === "--") {
      if (fab) break; // The words behind it are the node's, and price nothing here.
      dashed = true;
      i += 1;
      continue;
    }
    // `--help` before `--` (and never after `python -c <code>`) prints and exits: its own shape, priced by its own
    // runs, never by the work the same command does without it. Same for documented `<group> <tool> help` (sole trailing
    // word with no intervening flags) and a `fab` call that sends (`--detach`) and does not wait.
    const isGroupToolHelp = !dashed && !isPy && kept > plain && kept === want && t === "help" && i === at + 1 + kept && i + 1 === words.length;
    const tok = !dashed && (t === "--help" || (fab && t === "--detach") || isGroupToolHelp) ? t : costToken(t);
    if (tok !== null) {
      if (extra < 3) {
        parts.push(tok);
        extra += 1;
        end = i + 1;
      }
      i += 1;
    } else if (kept >= want) {
      i += 1;
    } else if (isPy && t === "-m" && i + 1 < words.length && parts.length === 1) {
      parts.push("-m " + words[i + 1].text);
      i += 2;
      end = i;
    } else if (isPy && t === "-c" && i + 1 < words.length && parts.length === 1) {
      parts.push(shapeHashSpace(words[i + 1].text));
      kept += 1;
      i += 2;
      end = i;
      dashed = true;
    } else if (t.startsWith("-") || t.includes("=")) {
      i += 1;
    } else if (t.length > 0 && t.charCodeAt(0) >= 48 && t.charCodeAt(0) <= 57 && NUM_ONLY.test(t)) {
      if (extra < 3) {
        parts.push(shapeWord(t));
        extra += 1;
        end = i + 1;
      }
      i += 1;
    } else {
      // A word only a group keeps names the thing asked for: an id says nothing as "_", so it stays apart as its hash.
      const said = shapeWord(t);
      parts.push(kept >= plain && said === "_" ? shapeHashSpace(t) : said);
      kept += 1;
      i += 1;
      end = i;
      named.push(t);
      if (!isPy && kept >= want && groups.has(named.join(" "))) want = kept + 1;
    }
  }
  if (kept < want && c.stdin_body) {
    parts.push("<<" + shapeHashSpace(c.stdin_body[0]));
  }
  if (namedMax > 0 && spelled === "git" && fewNamedPaths(words, gitVerbAt(words, at), namedMax)) parts.push("@paths");
  return [parts.join(" "), at, end];
}

/** Python's `shlex.split(text)` (posix=True, comments=False), or null on lex error. */
function shlexSplit(text: string): readonly string[] | null {
  const out: string[] = [];
  let token = "";
  let hasToken = false;
  let quote = "";
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (quote) {
      if (quote === '"' && ch === "\\" && i + 1 < text.length) {
        const nxt = text[i + 1];
        token += ('"\\'.includes(nxt) ? nxt : "\\" + nxt);
        i += 2;
        continue;
      }
      if (ch === quote) {
        quote = "";
        i += 1;
        continue;
      }
      token += ch;
      i += 1;
      continue;
    }
    if (SHLEX_SPACE.includes(ch)) {
      if (hasToken) {
        out.push(token);
        token = "";
        hasToken = false;
      }
      i += 1;
      continue;
    }
    if (ch === "\\") {
      if (i + 1 >= text.length) return null;
      token += text[i + 1];
      hasToken = true;
      i += 2;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      hasToken = true;
      i += 1;
      continue;
    }
    token += ch;
    hasToken = true;
    i += 1;
  }
  if (quote) return null;
  if (hasToken) out.push(token);
  return out;
}

/** Expand leading `~` or `~/` using HOME; returns null for `~otheruser`. */
function expandUserPath(raw: string, cwd: string | null, home: string | null): string | null {
  let p = raw;
  if (p === "~") {
    if (!home) return null;
    p = home;
  } else if (p.startsWith("~/")) {
    if (!home) return null;
    p = pyJoin(home, p.slice(2));
  } else if (p.startsWith("~")) {
    return null;
  }
  return pyJoin(cwd || "/", p);
}

/** `hubcost.describes(command, at)`. */
function describes(c: ShellCommand, at: number): boolean {
  const words = c.words;
  const start = at + 1;
  const argCount = words.length - start;
  const rawProg = words[at].text;
  const slash = rawProg.lastIndexOf("/");
  const program = slash >= 0 ? rawProg.slice(slash + 1) : rawProg;
  if (argCount <= 0) return program === "fab";
  if (program === "go" && (words[start].text === "run" || words[start].text === "test")) return false;
  const isNodeOrJava = program === "node" || program === "nodejs" || program === "java";
  const isTscOrVitest = (program === "tsc" || program === "vitest") && argCount === 1;
  const isCompilerOrBuildTool = program === "rustc" || program === "cargo" || program === "clang"
    || program === "clang++" || program === "gcc" || program === "g++";
  for (let i = start; i < words.length; i++) {
    const w = words[i];
    const t = w.text;
    if (t === "--") return false;
    const lightRead = isCompilerOrBuildTool && (t === "--print" || t === "-vV" || t === "--explain");
    if (!w.dynamic && (t === "--help" || t === "-h" || t === "--version" || t === "-V" || (isTscOrVitest && t === "-v") || lightRead)) {
      return true;
    }
    if (isNodeOrJava && !t.startsWith("-")) {
      return false;
    }
  }
  return false;
}

/** `hubcost.memory_mib(command)` for already-shaped `(spelled, at)`. */
function memoryMib(c: ShellCommand, spelled: string, at: number, memFlags: ReadonlySet<string>): number {
  const program = spelled.split(" ")[0];
  if (program !== "node" && program !== "nodejs" && program !== "java") return 0;
  const words = c.words.slice(at + 1).map((w) => w.text);
  const opts = (program === "node" || program === "nodejs") ? c.assigns.NODE_OPTIONS : undefined;
  if (opts) {
    if (opts.dynamic) return Infinity;
    const split = shlexSplit(opts.text);
    if (split === null) return Infinity;
    for (const tok of split) words.push(tok);
  }
  let maximum = 0;
  for (let i = 0; i < words.length; i++) {
    const word = words[i];
    const [flag, equal, val] = partitionEq(word);
    if ((program === "node" || program === "nodejs") && memFlags.has(flag)) {
      const v = equal ? val : (i + 1 < words.length ? words[i + 1] : "");
      if (!NUM_ONLY.test(v)) return Infinity;
      maximum = Math.max(maximum, Number(v));
    } else if (program === "java" && word.startsWith("-Xmx")) {
      const m = /^-Xmx([0-9]+)([kKmMgG]?)$/.exec(word);
      if (!m) return Infinity;
      const mult: { readonly [u: string]: number } = { "": 1 / 1048576, k: 1 / 1024, m: 1, g: 1024 };
      maximum = Math.max(maximum, Number(m[1]) * mult[m[2].toLowerCase()]);
    }
  }
  return maximum;
}

/** `hubcost._manager_argv`. */
function managerArgv(
  c: ShellCommand,
  at: number,
): readonly [string, readonly string[], ReadonlySet<string>, readonly (readonly [string, string])[]] | null {
  const words = c.words.slice(at);
  if (words.length === 0 || words.some((w) => w.dynamic || w.split || w.glob)) return null;
  const manager = words[0].text.split("/").pop() || "";
  const values = PKG_OPERANDS[manager];
  if (!values) return null;
  const verbs: string[] = [];
  const options: Set<string> = new Set();
  const operands: (readonly [string, string])[] = [];
  let i = 1;
  while (i < words.length) {
    const text = words[i].text;
    const [option, equal, val] = partitionEq(text);
    if (values.has(option)) {
      const v = equal ? val : (i + 1 < words.length ? words[i + 1].text : "");
      operands.push([option, v]);
      i += equal ? 1 : 2;
      continue;
    }
    if (text.startsWith("-")) options.add(text);
    else verbs.push(text);
    i += 1;
  }
  if (verbs.length > 0) {
    const aliases = PKG_VERB_ALIAS[manager];
    if (aliases && aliases[verbs[0]]) verbs[0] = aliases[verbs[0]];
  }
  return [manager, verbs, options, operands];
}

function isPkgEntry(
  argv: readonly [string, readonly string[], ReadonlySet<string>, readonly (readonly [string, string])[]],
  entry: string,
): boolean {
  const need = entry.trim().split(/\s+/).filter(Boolean);
  if (need.length === 0 || need[0] !== argv[0]) return false;
  const needVerbs = need.slice(1).filter((t) => !t.startsWith("-"));
  const needOpts = new Set(need.slice(1).filter((t) => t.startsWith("-")));
  if (argv[1].length !== needVerbs.length) return false;
  for (let i = 0; i < needVerbs.length; i++) if (argv[1][i] !== needVerbs[i]) return false;
  if (argv[2].size !== needOpts.size) return false;
  for (const o of needOpts) if (!argv[2].has(o)) return false;
  return true;
}

/** `hubcost._light_start`. */
function lightStart(
  host: Host,
  c: ShellCommand,
  at: number,
  startLight: readonly string[],
  startLightClone: readonly string[],
  deployClones: readonly string[],
  unsettled: Unsettled[],
): boolean {
  const argv = managerArgv(c, at);
  if (argv === null) return false;
  if (startLight.some((entry) => isPkgEntry(argv, entry))) return true;
  const operands = argv[3];
  if (operands.some(([opt]) => !PKG_DIRS.has(opt))
    || !startLightClone.some((entry) => isPkgEntry(argv, entry))) {
    return false;
  }
  if (!c.cwds || c.cwds.length === 0 || !c.cwd) return false;
  const dirs = dedupe(c.cwds.concat([c.cwd]));
  const home = host.fact("env", "HOME");
  const rel = operands.length > 0 ? operands[operands.length - 1][1] : null;
  for (const d of dirs) {
    const joined = rel !== null ? pyJoin(d, rel) : d;
    // A NUL names no directory (Python's realpath raises): not inside a deploy clone, so not the light form.
    if (joined.includes("\u0000")) return false;
    const real = host.fact("path.realpath", joined);
    let inClone = false;
    for (const clone of deployClones) {
      if (!clone.trim()) continue;
      const clonePath = expandUserPath(clone, "/", home);
      if (clonePath === null) {
        unsettled.push(["pretool", "could not resolve a deploy clone for the light-workload check", undefined, "unresolved-deploy-clone"]);
        continue;
      }
      const root = host.fact("path.realpath", clonePath);
      if (real === root || real.startsWith(root.replace(/\/+$/, "") + "/")) {
        inClone = true;
        break;
      }
    }
    if (!inClone) return false;
  }
  return true;
}

/** `hubcost._light_hint`. */
function lightHint(
  prefix: readonly string[],
  startLight: readonly string[],
  startLightClone: readonly string[],
  deployClones: readonly string[],
): string {
  if (prefix.length < 2 || !["install", "add", "fetch"].includes(prefix[1])) return "";
  const forms: string[] = [];
  for (const e of startLight) {
    const tok = e.trim().split(/\s+/)[0];
    if (tok === prefix[0]) forms.push("`" + e + "`");
  }
  const clones = deployClones.filter((c) => c.trim() !== "");
  const inside: string[] = [];
  for (const e of startLightClone) {
    const tok = e.trim().split(/\s+/)[0];
    if (tok === prefix[0]) inside.push("`" + e + "`");
  }
  if (inside.length > 0) {
    forms.push("inside a hub deploy clone (hub_cost.deploy_clones: " + (clones.join(", ") || "none set")
      + ") " + inside.join(" then ") + ", in that order");
  }
  return forms.length > 0 ? "; the light forms are " + forms.join(", or ") : "";
}

/** `hubcost._package_workload`. */
function packageWorkload(c: ShellCommand, at: number): readonly (readonly string[])[] {
  const words = c.words.slice(at);
  const manager = words[0].text.split("/").pop() || "";
  const values = PKG_OPERANDS[manager];
  if (!values) return [];
  let i = 1;
  while (i < words.length) {
    const w = words[i];
    if (w.dynamic || w.split || w.glob) return [];
    const [option, equal] = partitionEq(w.text);
    if (w.text === "--") {
      i += 1;
      break;
    }
    if (!w.text.startsWith("-")) break;
    i += (values.has(option) && !equal) ? 2 : 1;
  }
  if (i >= words.length || words[i].dynamic || words[i].split || words[i].glob) return [];
  const aliases = PKG_VERB_ALIAS[manager];
  let verb = (aliases && aliases[words[i].text]) || words[i].text;
  if (manager === "yarn" && verb === "workspace") {
    if (i + 2 >= words.length || words.slice(i + 1, i + 3).some((w) => w.dynamic || w.split || w.glob)) return [];
    i += 2;
    verb = words[i].text;
  }
  let tool = ["run", "run-script", "exec", "dlx"].includes(verb) ? i + 1 : i;
  if (tool !== i) {
    while (tool < words.length && words[tool].text.startsWith("-") && !words[tool].dynamic) {
      if (words[tool].text === "--") {
        tool += 1;
        break;
      }
      const [option, equal] = partitionEq(words[tool].text);
      tool += ((values.has(option) || option === "--package" || option === "-p") && !equal) ? 2 : 1;
    }
  }
  if (tool >= words.length || words.slice(i, tool + 1).some((w) => w.dynamic || w.split || w.glob)) {
    return [[manager, verb]];
  }
  const tail: string[] = [];
  for (const w of words.slice(tool)) {
    if (w.dynamic || w.split || w.glob) break;
    tail.push(w.text);
  }
  const shapes: (readonly string[])[] = [[manager, verb]];
  if (tool !== i || manager === "pnpm" || manager === "yarn") {
    shapes.push(tail);
    if ((verb === "run" || verb === "run-script") && tail.length > 0) {
      shapes.push([manager, tail[0]]);
    }
  }
  return shapes;
}

/** UTF-8 bytes of `text`, as Python's `len(text.encode("utf-8"))` counts them. */
function utf8Len(text: string): number {
  if (!NON_ASCII.test(text)) return text.length;
  let n = 0;
  const len = text.length;
  for (let i = 0; i < len; i++) {
    const c = text.charCodeAt(i);
    if (c < 0x80) {
      n += 1;
    } else if (c < 0x800) {
      n += 2;
    } else if (c >= 0xd800 && c <= 0xdbff && i + 1 < len) {
      const low = text.charCodeAt(i + 1);
      if (low >= 0xdc00 && low <= 0xdfff) {
        n += 4;
        i += 1;
      } else {
        n += 3;
      }
    } else {
      n += 3;
    }
  }
  return n;
}

/** A literal word, as `shellread.Word(text)` makes one. */
function literalWord(text: string): ShellReadWord {
  return { text, dynamic: false, glob: false, literal_prefix: null, split: false };
}

/** `hubcost._settled_cwd(command)`: the one directory the reader proves `c` runs in, or null. */
function settledCwd(c: ShellCommand): string | null {
  return c.cwd && c.cwds.length > 0 && c.cwds.every((d) => d === c.cwd) ? c.cwd : null;
}

type ParsedShell = Pick<ShellRead, "commands" | "unread" | "cwd_unsettled">;
type ScriptShellResult = CompactScriptShellRead | ParsedShell;

interface ReadMemo {
  homeSet: boolean;
  home: string | null;
  stats: Map<string, PathStat>;
  reads: Map<string, { readonly text: string; readonly bytes: number; readonly utf8Bytes: number } | null>;
  shells: Map<string, Map<string, ParsedShell>>;
  scriptShells: Map<string, Map<string, ScriptShellResult>>;
  leadIndex: Map<readonly string[], Map<string, string[]>>;
  scriptTransports: Map<string, Map<string, boolean>>;
  scriptStartReasons: Map<string, Map<string, StartHit | null>>;
}

function makeReadMemo(): ReadMemo {
  return {
    homeSet: false,
    home: null,
    stats: new Map(),
    reads: new Map(),
    shells: new Map(),
    scriptShells: new Map(),
    leadIndex: new Map(),
    scriptTransports: new Map(),
    scriptStartReasons: new Map(),
  };
}

/** `hubcost._script_text(path, cwd, cap)`: a script's text, or null where Python's read is None (missing, over `cap`,
 *  not openable as a file). Python reads the bytes and decodes them with replacement (`data.decode("utf-8", "replace")`),
 *  so a file that is not UTF-8 is read on: an ELF binary run by its path (a 36 KB brew `node` under the script cap)
 *  is text that does not start `#!`, so no script. The host's lossy read is that decode (`path.read` `{lossy}`), and
 *  `bytes` is the raw length Python's `len(data) > cap` compares. A NUL in the path names no file (Python's stat
 *  raises). An unresolved path or special file is an unsettled input, not proof of load. Never open a special file
 *  in the hook: the read can block. Keep judging the rest of the call. */
function scriptText(host: Host, path: string, cwd: string | null, cap: number, unsettled: Unsettled[], memo?: ReadMemo): { readonly text: string; readonly utf8Bytes: number } | null {
  let home: string | null;
  if (memo) {
    if (!memo.homeSet) {
      memo.home = host.fact("env", "HOME");
      memo.homeSet = true;
    }
    home = memo.home;
  } else {
    home = host.fact("env", "HOME");
  }
  const full = expandUserPath(path, cwd, home);
  if (full === null) {
    unsettled.push(["pretool", "could not resolve a script path for the workload check", undefined, "unresolved-script-path"]);
    return null;
  }
  if (full.includes("\u0000")) return null;
  let st = memo ? memo.stats.get(full) : undefined;
  if (st === undefined) {
    st = host.fact("path.stat", { path: full, follow: true });
    if (memo) memo.stats.set(full, st);
  }
  if (!st.exists) return null;
  if (st.kind === "other") {
    unsettled.push(["pretool", "a non-regular script input was not read for the workload check", "path.stat", "non-regular-script"]);
    return null;
  }
  if (st.kind !== "file" || st.size === null || st.size > cap) return null;
  if (memo && memo.reads.has(full)) {
    const cached = memo.reads.get(full);
    if (!cached || cached.bytes > cap) return null;
    return cached;
  }
  const read = host.fact("path.read", { path: full, lossy: true });
  if ("error" in read) {
    memo?.reads.set(full, null);
    return null;
  }
  // When lossy decoding introduced no U+FFFD replacement, the decoded UTF-8 byte length equals raw `read.bytes`.
  const utf8Bytes = read.bytes !== undefined && !read.text.includes("\ufffd") ? read.bytes : utf8Len(read.text);
  const bytes = read.bytes ?? utf8Bytes;
  const entry = { text: read.text, bytes, utf8Bytes };
  memo?.reads.set(full, entry);
  if (bytes > cap) return null;
  return entry;
}

/** The argv a `#!` line runs (`_shell_script`'s header read), or null where Python gives up on it. */
function shebangArgv(text: string): readonly string[] | null {
  const nl = text.indexOf("\n");
  const line = (nl >= 0 ? text.slice(2, nl) : text.slice(2)).trim();
  if (!line) return null;
  const sp = line.search(/\s/);
  const interpreter = sp >= 0 ? line.slice(0, sp) : line;
  const optional = sp >= 0 ? [line.slice(sp).trim()] : [];
  if ((interpreter.split("/").pop() || "") === "env") {
    // Linux passes one optional shebang argument; env -S explicitly splits that string.
    if (optional.length > 0 && optional[0].startsWith("-S ")) return shlexSplit(optional[0].slice(3));
    return optional;
  }
  return [interpreter, ...optional];
}

interface ScriptSource {
  readonly text: string;
  readonly where: string;
}

/** `hubcost._shell_script(c, at, cwd, cap, transport)`: the shell inputs `c` executes, each to be read separately, or
 *  null. */
function shellScript(host: Host, c: ShellCommand, at: number, cwd: string | null, cap: number, transport: boolean, unsettled: Unsettled[], memo?: ReadMemo): readonly ScriptSource[] | null {
  if (c.words.length <= at) return null;
  const firstWord = c.words[at];
  const firstText = firstWord.text;
  const firstSlash = firstText.lastIndexOf("/");
  const firstBase = firstSlash >= 0 ? firstText.slice(firstSlash + 1) : firstText;
  if (!SHELLS.has(firstBase) && (firstSlash < 0 || firstWord.dynamic)) return null;
  let words: readonly ShellReadWord[] = c.words.slice(at);
  const given: Map<string, { readonly text: string; readonly utf8Bytes: number }> = new Map();
  if (!SHELLS.has(firstBase)) {
    const path = firstText;
    const entry = scriptText(host, path, cwd, cap, unsettled, memo);
    if (entry === null || !entry.text.startsWith("#!")) return null;
    const argv = shebangArgv(entry.text);
    if (!argv || argv.length === 0 || !SHELLS.has(argv[0].split("/").pop() || "")) return null;
    words = argv.map(literalWord).concat([literalWord(path)], words.slice(1));
    given.set(path, entry);
  }
  const invocation = shellFiles(words);
  if (invocation === null) return null;
  const [paths, interactive, scriptAt] = invocation;
  if (transport && interactive) return null;
  const parts: ScriptSource[] = [];
  let given_bytes = 0;
  for (const entry of given.values()) given_bytes += entry.utf8Bytes;
  let remaining = Math.max(0, cap - given_bytes);
  for (const path of paths) {
    const known = given.has(path);
    const entry = known ? (given.get(path) as { readonly text: string; readonly utf8Bytes: number }) : scriptText(host, path, cwd, remaining, unsettled, memo);
    if (entry === null) {
      if (transport) return null;
      continue; // A missing input must not hide a readable heavy sibling.
    }
    const size = entry.utf8Bytes;
    if (size > (known ? cap : remaining)) {
      if (transport) return null;
      continue;
    }
    // The script says of its own first argument that it builds nothing: what it runs below is no part of this call.
    const arg = scriptAt > 0 && path === words[scriptAt]?.text ? words[scriptAt + 1] : undefined;
    if (!transport && lightMode(entry.text, arg)) continue;
    const say = lightWord(arg) ? ": if " + arg.text + " builds nothing, say so in the script, near its top: # light-modes: " + arg.text : "";
    parts.push({ text: entry.text, where: ", in " + path + ", not run by every word of it" + say });
    if (!known) remaining -= size;
  }
  return parts.length > 0 ? parts : null;
}

/** Keep every nested command, sharing its words with args instead of parsing each argument twice. */
function readShell(host: Host, source: string, cwd: string | null, home?: string, memo?: ReadMemo): ParsedShell {
  if (memo) {
    const subKey = (cwd === null ? "\u0000" : "c:" + cwd) + "\u0001" + (home === undefined ? "\u0000" : "h:" + home);
    let byCtx = memo.shells.get(source);
    const hit = byCtx?.get(subKey);
    if (hit) return hit;
    const read = host.fact("shell.read", { text: source, cwd, home, projection: "commands" });
    const parsed: ParsedShell = {
      commands: read.commands as readonly ShellCommand[],
      unread: read.unread,
      cwd_unsettled: read.cwd_unsettled,
    };
    if (!byCtx) {
      byCtx = new Map();
      memo.shells.set(source, byCtx);
    }
    byCtx.set(subKey, parsed);
    return parsed;
  }
  const read = host.fact("shell.read", { text: source, cwd, home, projection: "commands" });
  return { commands: read.commands as readonly ShellCommand[], unread: read.unread, cwd_unsettled: read.cwd_unsettled };
}

/** Read a nested shell script using the compact `"script"` projection (~10x smaller JSON and
 *  fewer QuickJS objects than `"commands"`), falling back cleanly if a host returns full commands. */
function readScriptShell(host: Host, source: string, cwd: string | null, memo?: ReadMemo): ScriptShellResult {
  if (memo) {
    const subKey = cwd === null ? "\u0000" : "c:" + cwd;
    let byCtx = memo.scriptShells.get(source);
    const hit = byCtx?.get(subKey);
    if (hit) return hit;
    const read = host.fact("shell.read", { text: source, cwd, projection: "script" }) as ScriptShellResult;
    if (!byCtx) {
      byCtx = new Map();
      memo.scriptShells.set(source, byCtx);
    }
    byCtx.set(subKey, read);
    return read;
  }
  return host.fact("shell.read", { text: source, cwd, projection: "script" }) as ScriptShellResult;
}

function inflateCompactWord(raw: CompactShellWord): ShellReadWord {
  if (typeof raw === "string") {
    return { text: raw, dynamic: false, glob: false, literal_prefix: null, split: false };
  }
  const flags = raw[1];
  return {
    text: raw[0],
    dynamic: (flags & 1) !== 0,
    glob: (flags & 2) !== 0,
    literal_prefix: null,
    split: (flags & 4) !== 0,
  };
}

function inflateCompactCommand(raw: CompactShellCommand, baseCwd: string | null): ShellCommand {
  if (Array.isArray(raw)) {
    const words = raw.map(inflateCompactWord);
    const cwds = baseCwd !== null ? [baseCwd] : [];
    return {
      program: words.length > 0 ? words[0].text : "",
      origin: "local",
      host: null,
      words,
      args: words.slice(1),
      assigns: {},
      redirects: [],
      cwd: baseCwd,
      cwd_unsettled: false,
      cwds,
      wrapped: [],
      stdin_body: null,
      piped_from: null,
    };
  }
  const obj = raw as CompactShellCommandObj;
  const words = obj.w.map(inflateCompactWord);
  const cwd = "c" in obj ? (obj.c ?? null) : baseCwd;
  const cwds = "cs" in obj ? (obj.cs ?? []) : (cwd !== null ? [cwd] : []);
  const assigns: { [name: string]: ShellReadWord } = {};
  if (obj.no !== undefined) assigns.NODE_OPTIONS = inflateCompactWord(obj.no);
  return {
    program: obj.p !== undefined ? obj.p : (words.length > 0 ? words[0].text : ""),
    origin: obj.o ?? "local",
    host: null,
    words,
    args: words.slice(1),
    assigns,
    redirects: [],
    cwd,
    cwd_unsettled: false,
    cwds,
    wrapped: [],
    stdin_body: obj.s ?? null,
    piped_from: null,
  };
}

/** Fast-skip a compact script command at leaf depth (`depth === 0`) when it cannot match any
 *  `start_heavy`, `long_lived`, `--stdio`, memory-cap, package-manager, launcher, shell, or path-script check. */
function scriptStartSkip(
  raw: CompactShellCommand,
  launchers: ReadonlySet<string>,
  heavyIdx: ReadonlyMap<string, string[]>,
  longIdx: ReadonlyMap<string, string[]>,
): boolean {
  let words: readonly CompactShellWord[];
  let prog: string;
  if (Array.isArray(raw)) {
    words = raw;
    if (words.length === 0) return true;
    prog = words[0] as string;
    if (prog.includes(" ")) return false;
  } else {
    const obj = raw as CompactShellCommandObj;
    if (obj.o === "remote") return true;
    words = obj.w;
    if (words.length === 0) return true;
    const w0 = words[0];
    if (typeof w0 !== "string") {
      if ((w0[1] & 1) !== 0) return true;
      if (w0[0].includes("/") || w0[0].includes(" ")) return false;
      prog = obj.p !== undefined ? obj.p : w0[0];
    } else {
      if (w0.includes("/") || w0.includes(" ")) return false;
      prog = obj.p !== undefined ? obj.p : w0;
    }
  }
  if (!prog || FREE_PROGRAMS.has(prog) || prog === "ssh" || prog === "scp") return true;
  if (SHELLS.has(prog) || prog === "node" || prog === "nodejs" || prog === "java") return false;
  if (PKG_OPERANDS[prog] !== undefined) return false;
  if (prog.startsWith("python") && PYTHON_PROGRAM.test(prog)) return false;
  if (launchers.has(prog)) return false;
  if (words.length > 1) {
    const w1 = words[1];
    const w1Text = typeof w1 === "string" ? w1 : ((w1[1] & 1) === 0 ? w1[0] : "");
    if (w1Text !== "" && launchers.has(prog + " " + w1Text)) return false;
  }
  if (heavyIdx.has(prog) || longIdx.has(prog)) return false;
  for (let i = 1; i < words.length; i++) {
    const w = words[i];
    if (w === "--stdio" || (typeof w !== "string" && (w[1] & 1) === 0 && w[0] === "--stdio")) return false;
  }
  return true;
}

/** Fast-skip a compact script command at leaf depth (`depth === 0`) when it cannot match `hostPrograms`. */
function scriptHostProgSkip(
  raw: CompactShellCommand,
  launchers: ReadonlySet<string>,
  hostPrograms: ReadonlySet<string>,
): boolean {
  let words: readonly CompactShellWord[];
  let prog: string;
  if (Array.isArray(raw)) {
    words = raw;
    if (words.length === 0) return true;
    prog = words[0] as string;
    if (prog.includes(" ")) return false;
  } else {
    const obj = raw as CompactShellCommandObj;
    if (obj.o === "remote") return true;
    words = obj.w;
    if (words.length === 0) return true;
    const w0 = words[0];
    if (typeof w0 !== "string") {
      if ((w0[1] & 1) !== 0) return true;
      if (w0[0].includes("/") || w0[0].includes(" ")) return false;
      prog = obj.p !== undefined ? obj.p : w0[0];
    } else {
      if (w0.includes("/") || w0.includes(" ")) return false;
      prog = obj.p !== undefined ? obj.p : w0;
    }
  }
  if (!prog || FREE_PROGRAMS.has(prog)) return true;
  if (hostPrograms.has(prog) || SHELLS.has(prog) || INTERPRETERS.has(prog)) return false;
  if (prog.startsWith("python") && PYTHON_PROGRAM.test(prog)) return false;
  if (launchers.has(prog)) return false;
  if (words.length > 1) {
    const w1 = words[1];
    const w1Text = typeof w1 === "string" ? w1 : ((w1[1] & 1) === 0 ? w1[0] : "");
    if (w1Text !== "" && launchers.has(prog + " " + w1Text)) return false;
  }
  return true;
}

/** `hubcost._transport(commands, cwd, said, depth)`: "fab" when every command is Fab transport (a bounded,
 *  fully read transport-only shell script counts), else null. */
function nativeTransport(
  host: Host,
  commands: readonly ShellCommand[],
  cwd: string | null,
  launchers: ReadonlySet<string>,
  want: number,
  transportShapes: readonly string[],
  transportHelpers: readonly string[],
  scriptCap: number,
  depth: number,
  unsettled: Unsettled[],
  memo?: ReadMemo,
  singleShape?: readonly [string, number, number],
): string | null {
  let found = false;
  for (let idx = 0; idx < commands.length; idx++) {
    const c = commands[idx];
    if (c.origin === "remote") return null;
    const sh = idx === 0 && commands.length === 1 && singleShape !== undefined
      ? singleShape
      : nativeShape(c, launchers, want);
    if (sh === null || !sh[0]) {
      if (c.words.length > 0 && !FREE_PROGRAMS.has(c.program)) return null;
      continue;
    }
    const [spelled, at] = sh;
    let nodeJob = false;
    if (c.words.length - at >= 3) {
      const w0 = c.words[at].text;
      const sl = w0.lastIndexOf("/");
      if ((sl >= 0 ? w0.slice(sl + 1) : w0) === "fab") {
        const w1 = c.words[at + 1];
        const w2 = c.words[at + 2];
        if (!w1.dynamic && !w1.text.startsWith("-") && !w2.dynamic) {
          if (w2.text === "test" || w2.text === "build" || w2.text === "run" || w2.text === "--") {
            nodeJob = true;
          } else if (w2.text.startsWith("-")) {
            for (let k = at + 3; k < c.words.length; k++) {
              if (c.words[k].text === "--" && !c.words[k].dynamic) {
                nodeJob = true;
                break;
              }
            }
          }
        }
      }
    }
    if (nodeJob || opensAny(spelled, transportShapes, memo)) {
      found = true;
      continue;
    }
    if (opensAny(spelled, transportHelpers, memo)) continue;
    const script = depth > 0 ? shellScript(host, c, at, c.cwd || cwd, scriptCap, true, unsettled, memo) : null;
    if (script === null) return null;
    for (const { text: source } of script) {
      const childCwd = c.cwd || cwd;
      const tKey = memo ? String(depth) + "\u0000" + (childCwd === null ? "\u0001" : "c:" + childCwd) : "";
      let bySrc = memo ? memo.scriptTransports.get(source) : undefined;
      if (bySrc && bySrc.has(tKey)) {
        if (!bySrc.get(tKey)) return null;
        continue;
      }
      const beforeUnsettled = unsettled.length;
      const read = readScriptShell(host, source, childCwd, memo);
      let ok = false;
      if (!read.unread) {
        if ("compact" in read && read.compact) {
          // Inflate commands lazily one by one so non-transport scripts bail on command 0 without inflating all commands.
          let childFound = false;
          let allOk = true;
          for (const raw of read.commands) {
            const child = inflateCompactCommand(raw, read.base_cwd);
            if (child.origin === "remote") { allOk = false; break; }
            const csh = nativeShape(child, launchers, want);
            if (csh === null || !csh[0]) {
              if (child.words.length > 0 && !FREE_PROGRAMS.has(child.program)) { allOk = false; break; }
              continue;
            }
            const res = nativeTransport(host, [child], childCwd, launchers, want, transportShapes, transportHelpers, scriptCap, depth - 1, unsettled, memo, csh);
            if (res !== null) {
              childFound = true;
            } else if (!opensAny(csh[0], transportHelpers, memo)) {
              allOk = false;
              break;
            }
          }
          ok = allOk && childFound;
        } else {
          ok = Boolean(nativeTransport(host, (read as ParsedShell).commands, childCwd, launchers, want, transportShapes, transportHelpers, scriptCap, depth - 1, unsettled, memo));
        }
      }
      if (memo && unsettled.length === beforeUnsettled) {
        if (!bySrc) {
          bySrc = new Map();
          memo.scriptTransports.set(source, bySrc);
        }
        bySrc.set(tKey, ok);
      }
      if (!ok) return null;
    }
    found = true;
  }
  return found ? "fab" : null;
}

/** `hubcost.host_step([c], cwd, said)`: Fab transport, or null. */
function nativeHostStep(
  host: Host,
  c: ShellCommand,
  cwd: string | null,
  launchers: ReadonlySet<string>,
  want: number,
  transportShapes: readonly string[],
  transportHelpers: readonly string[],
  scriptCap: number,
  unsettled: Unsettled[],
  memo?: ReadMemo,
  singleShape?: readonly [string, number, number],
): string | null {
  return nativeTransport(host, [c], cwd, launchers, want, transportShapes, transportHelpers, scriptCap, 1, unsettled, memo, singleShape);
}

/** `hubcost._host(commands, cwd, said, names, cap, depth)`: the host program a command (or a shell script it runs) names. */
function nativeHostProgram(
  host: Host,
  commands: readonly ShellCommand[],
  cwd: string | null,
  launchers: ReadonlySet<string>,
  want: number,
  hostPrograms: ReadonlySet<string>,
  scriptCap: number,
  depth: number,
  unsettled: Unsettled[],
  memo?: ReadMemo,
): string | null {
  for (const c of commands) {
    if (c.origin === "remote") continue;
    const sh = nativeShape(c, launchers, want);
    if (sh === null || !sh[0]) continue;
    const [spelled, at] = sh;
    const sWords = spelled.split(" ");
    if (hostPrograms.has(sWords[0])) return sWords[0];
    const runsScript = SHELLS.has(sWords[0]) || sWords[0] === "python" || INTERPRETERS.has(sWords[0]);
    if (runsScript && sWords.length > 1 && hostPrograms.has(sWords[1])) return sWords[1];
    const script = depth > 0 && scriptCap > 0 ? shellScript(host, c, at, c.cwd || cwd, scriptCap, false, unsettled, memo) : null;
    for (const { text: source } of script ?? []) {
      const read = readScriptShell(host, source, c.cwd || cwd, memo);
      if ("compact" in read && read.compact) {
        const leafDepth = depth === 1;
        for (const raw of read.commands) {
          if (leafDepth && scriptHostProgSkip(raw, launchers, hostPrograms)) continue;
          const child = inflateCompactCommand(raw, read.base_cwd);
          const hit = nativeHostProgram(host, [child], c.cwd || cwd, launchers, want, hostPrograms, scriptCap, depth - 1, unsettled, memo);
          if (hit) return hit;
        }
      } else {
        const hit = nativeHostProgram(host, (read as ParsedShell).commands, c.cwd || cwd, launchers, want, hostPrograms, scriptCap, depth - 1, unsettled, memo);
        if (hit) return hit;
      }
    }
  }
  return null;
}

/** What a start-table match names for the friction row's `facts.cell`: the reason text and the cell
 *  (`start.<setting>.<entry>`) that fired, so a census groups refusals by the table row, not just the rung. */
interface StartHit {
  readonly reason: string;
  readonly cell: string;
}

/** `hubcost.start_reason(c, cwd, said, depth)` native port: a shell script `c` runs is read, and its commands judged at
 *  `depth - 1`; an unread input is noted without discarding independently proven load. */
function nativeStartReason(
  host: Host,
  c: ShellCommand,
  spelled: string,
  at: number,
  cwd: string | null,
  setting: (key: string) => Json,
  startHeavy: readonly string[],
  longLived: readonly string[],
  stdioPlain: readonly string[],
  transportShapes: readonly string[],
  transportHelpers: readonly string[],
  scriptCap: number,
  launchers: ReadonlySet<string>,
  want: number,
  depth: number,
  unsettled: Unsettled[],
  memo?: ReadMemo,
): StartHit | null {
  if (c.program === "ssh" || c.program === "scp" || c.origin === "remote") return null;
  if (describes(c, at)) return null;
  if (nativeHostStep(host, c, cwd, launchers, want, transportShapes, transportHelpers, scriptCap, unsettled, memo, [spelled, at, at])) return null;
  const spelledProg = firstWordOf(spelled);
  if (spelledProg === "node" || spelledProg === "nodejs" || spelledProg === "java") {
    const mem = memoryMib(c, spelled, at, new Set(MEMORY_MIB_FLAGS));
    const limit = LOCAL_MEMORY_MIB;
    if (mem > limit) {
      const memStr = !Number.isFinite(mem) ? "inf" : String(mem);
      return {
        reason: "declared memory capacity " + memStr + " MiB exceeds hub_cost.local_memory_mib (" + pyFloatStr(limit) + ")",
        cell: "start.hub_cost.local_memory_mib." + spelled,
      };
    }
  }
  const managerAt = PKG_OPERANDS[c.program] ? 0 : at;
  const mgrWord = managerAt < c.words.length ? c.words[managerAt].text : "";
  const mgrName = mgrWord.slice(mgrWord.lastIndexOf("/") + 1);
  if (PKG_OPERANDS[mgrName]) {
    const startLight = START_LIGHT;
    const startLightClone = START_LIGHT_IN_DEPLOY_CLONE;
    const deployClones = stringList(setting("hub_cost.deploy_clones"), "hub_cost.deploy_clones");
    if (lightStart(host, c, managerAt, startLight, startLightClone, deployClones, unsettled)) return null;
    const packages = packageWorkload(c, managerAt);
    if (packages.length > 0) {
      const prefixes = startHeavy.map((l) => l.split(/\s+/).filter(Boolean)).filter((p) => p.length > 0);
      for (const pWords of packages) {
        const dashIdx = pWords.indexOf("--");
        const head = dashIdx >= 0 ? pWords.slice(0, dashIdx) : pWords;
        if (head.length === 2 && (head[0] === "tsc" || head[0] === "vitest") && head[1] === "-v") return null;
        for (const prefix of prefixes) {
          if (samePrefix(pWords, prefix)) {
            return {
              reason: "known-heavy workload shape `" + prefix.join(" ") + "` (hub_cost.start_heavy), regardless of learned CPU"
                + lightHint(prefix, startLight, startLightClone, deployClones),
              cell: "start.hub_cost.start_heavy." + prefix.join(" "),
            };
          }
        }
      }
    }
  }
  const heavyLead = openedLead(spelled, startHeavy, memo)
    ?? (opensAnyHead(c.words[at].text, startHeavy, memo) ? openedLead(rawSpelling(c, at), startHeavy, memo) : null);
  if (heavyLead !== null) {
    return {
      reason: "known-heavy workload shape `" + spelled + "` (hub_cost.start_heavy), regardless of learned CPU",
      cell: "start.hub_cost.start_heavy." + heavyLead,
    };
  }
  let hasStdio = false;
  for (let i = 1; i < c.words.length; i++) {
    const w = c.words[i];
    if (w.text === "--stdio" && !w.dynamic) {
      hasStdio = true;
      break;
    }
  }
  const stdioMarked = hasStdio && !stdioPlain.includes(firstWordOf(spelled));
  if (opensAny(spelled, longLived, memo) || stdioMarked) {
    return {
      reason: "long-lived MCP/language-server workload `" + spelled + "`; local backgrounding is not placement",
      cell: "start.long_lived." + spelled,
    };
  }
  const script = depth > 0 ? shellScript(host, c, at, cwd, scriptCap, false, unsettled, memo) : null;
  // A script runs where its caller runs: its commands start from the caller's settled cwd, or from an unknown one.
  const settled = settledCwd(c);
  for (const { text: source, where } of script ?? []) {
    const sKey = memo
      ? String(depth) + "\u0000" + (settled === null ? "\u0001" : "s:" + settled) + "\u0000" + (cwd === null ? "\u0001" : "c:" + cwd)
      : "";
    let bySrc = memo ? memo.scriptStartReasons.get(source) : undefined;
    if (bySrc && bySrc.has(sKey)) {
      const hit = bySrc.get(sKey) ?? null;
      if (hit) return { reason: hit.reason + where, cell: hit.cell };
      continue;
    }
    const beforeUnsettled = unsettled.length;
    let bodyHit: StartHit | null = null;
    // Bash parses startup and script inputs separately: one opaque source must not hide another.
    const parsedScript = readScriptShell(host, source, settled, memo);
    if ("compact" in parsedScript && parsedScript.compact) {
      const heavyIdx = memo ? getLeadIndex(startHeavy, memo) : null;
      const longIdx = memo ? getLeadIndex(longLived, memo) : null;
      const leafDepth = depth === 1;
      for (const raw of parsedScript.commands) {
        if (leafDepth && heavyIdx !== null && longIdx !== null && scriptStartSkip(raw, launchers, heavyIdx, longIdx)) {
          continue;
        }
        const child = inflateCompactCommand(raw, parsedScript.base_cwd);
        if (child.origin === "remote") continue;
        const sh = nativeShape(child, launchers, want);
        if (sh === null || !sh[0]) continue;
        const hit = nativeStartReason(host, child, sh[0], sh[1], child.cwd || cwd, setting, startHeavy, longLived, stdioPlain,
          transportShapes, transportHelpers, scriptCap, launchers, want, depth - 1, unsettled, memo);
        if (hit) {
          bodyHit = hit;
          break;
        }
      }
    } else {
      for (const child of (parsedScript as ParsedShell).commands) {
        if (child.origin === "remote") continue;
        const sh = nativeShape(child, launchers, want);
        if (sh === null || !sh[0]) continue;
        const hit = nativeStartReason(host, child, sh[0], sh[1], child.cwd || cwd, setting, startHeavy, longLived, stdioPlain,
          transportShapes, transportHelpers, scriptCap, launchers, want, depth - 1, unsettled, memo);
        if (hit) {
          bodyHit = hit;
          break;
        }
      }
    }
    if (memo && unsettled.length === beforeUnsettled) {
      if (!bySrc) {
        bySrc = new Map();
        memo.scriptStartReasons.set(source, bySrc);
      }
      bySrc.set(sKey, bodyHit);
    }
    if (bodyHit) return { reason: bodyHit.reason + where, cell: bodyHit.cell };
  }
  return null;
}

/** `hubcost.family`: shape family matching Python `hubcost.py`. */
function shapeFamily(text: string): string {
  if (text.includes(PIPE) || text.includes(CALL)) return text;
  if (text.startsWith("python -m ")) return text.split(" ").slice(0, 3).join(" ");
  if (text.startsWith("ls @directory") || text.startsWith("ls @recursive") || text.startsWith("ls @unknown")) {
    return text.split(" ").slice(0, 2).join(" ");
  }
  return text.split(" ")[0];
}

/** `hubcost.bucket`: `files.bit_length() // doublings`. */
function treeBucket(files: number, doublings: number): number {
  const n = Math.max(0, Math.trunc(files));
  const bits = n === 0 ? 0 : Math.floor(Math.log2(n)) + 1;
  return Math.floor(bits / Math.max(1, doublings));
}

/** `hubcost._raw_spelling`: the words from the program on, less a rustup toolchain word right after it (`cargo +nightly
 *  test` runs `cargo test`). */
function rawSpelling(c: ShellCommand, at: number): string {
  const words = c.words.slice(at).map((w) => w.text);
  if (words.length > 1 && words[1].startsWith("+")) words.splice(1, 1);
  return words.join(" ");
}

const LOOP_ASSIGN_RE = /^[A-Za-z_][A-Za-z0-9_]*\+?=.*$/;

interface LoopWrapperSpec {
  readonly valued: ReadonlySet<string>;
  readonly count: number;
  readonly assigns: boolean;
}

const LOOP_WRAPPERS: { readonly [name: string]: LoopWrapperSpec } = {
  env: { valued: new Set(["-u", "--unset", "-C", "--chdir", "-S", "--split-string"]), count: 0, assigns: true },
  nice: { valued: new Set(["-n", "--adjustment"]), count: 0, assigns: false },
  ionice: { valued: new Set(["-c", "--class", "-n", "--classdata", "-p", "-P", "-u"]), count: 0, assigns: false },
  nohup: { valued: new Set(), count: 0, assigns: false },
  command: { valued: new Set(), count: 0, assigns: false },
  setsid: { valued: new Set(), count: 0, assigns: false },
  exec: { valued: new Set(["-a"]), count: 0, assigns: false },
  time: { valued: new Set(["-f", "-o"]), count: 0, assigns: false },
  sudo: {
    valued: new Set([
      "-u", "--user", "-g", "--group", "-h", "--host", "-p", "--prompt", "-C", "--close-from", "-D",
      "--chdir", "-R", "--chroot", "-T", "--command-timeout", "-r", "--role", "-t", "--type", "-U", "--other-user",
    ]),
    count: 0,
    assigns: true,
  },
  doas: { valued: new Set(["-u", "-C"]), count: 0, assigns: false },
  stdbuf: { valued: new Set(["-i", "-o", "-e"]), count: 0, assigns: false },
  timeout: { valued: new Set(["-k", "--kill-after", "-s", "--signal"]), count: 1, assigns: false },
  chrt: { valued: new Set(["-T", "-P", "-D"]), count: 1, assigns: false },
  taskset: { valued: new Set(), count: 1, assigns: false },
  flock: { valued: new Set(["-w", "--timeout", "-E", "--conflict-exit-code"]), count: 1, assigns: false },
};

function unwrapExecWords(words: readonly string[]): readonly string[] {
  let idx = 0;
  while (idx < words.length && LOOP_ASSIGN_RE.test(words[idx])) idx += 1;
  while (idx < words.length) {
    const raw = words[idx];
    const slash = raw.lastIndexOf("/");
    const name = slash >= 0 ? raw.slice(slash + 1) : raw;
    if (!Object.prototype.hasOwnProperty.call(LOOP_WRAPPERS, name)) break;
    const spec = LOOP_WRAPPERS[name];
    if (name === "command" && idx + 1 < words.length && /^-[vV]$/.test(words[idx + 1])) break;
    let j = idx + 1;
    let count = spec.count;
    let opts = true;
    while (j < words.length) {
      const w = words[j];
      if (opts && w === "--") { j += 1; opts = false; continue; }
      if (opts && w.startsWith("-") && w.length > 1) {
        if (spec.valued.has(w)) { j += 2; continue; }
        if (!w.startsWith("--") && w.length > 2 && spec.valued.has("-" + w[w.length - 1])) { j += 2; continue; }
        j += 1;
        continue;
      }
      if (spec.assigns && LOOP_ASSIGN_RE.test(w)) { j += 1; continue; }
      if (count > 0) { count -= 1; j += 1; continue; }
      break;
    }
    idx = j;
  }
  return words.slice(idx);
}

/** The alternatives of a brace body, split at its own commas only (a comma inside a nested brace or after a backslash
 *  belongs to that word). */
function splitTopCommas(inner: string): string[] {
  const out: string[] = [];
  let depth = 0;
  let start = 0;
  for (let k = 0; k < inner.length; k++) {
    const ch = inner[k];
    if (ch === "\\") { k += 1; continue; }
    if (ch === "{") depth += 1;
    else if (ch === "}") depth -= 1;
    else if (ch === "," && depth === 0) { out.push(inner.slice(start, k)); start = k + 1; }
  }
  out.push(inner.slice(start));
  return out;
}

function pySleptS(body: string): number {
  const code = body.replace(/("|')(?:\\.|(?!\1).)*\1/g, "\"\"").replace(/#.*$/gm, "");
  const re = /\bsleep\s*\(\s*([0-9]+(?:\.[0-9]+)?)\s*\)/g;
  let total = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(code)) !== null) total += Number(m[1]);
  return total;
}

function braceExpansionCount(text: string): number {
  if (!text.includes("{")) return 1;
  let total = 1;
  let i = 0;
  const n = text.length;
  while (i < n) {
    if (text[i] !== "{") { i += 1; continue; }
    let depth = 1;
    let j = i + 1;
    let commas = 0;
    while (j < n && depth > 0) {
      const ch = text[j];
      if (ch === "\\") { j += 2; continue; }
      if (ch === "{") depth += 1;
      else if (ch === "}") depth -= 1;
      else if (ch === "," && depth === 1) commas += 1;
      j += 1;
    }
    if (depth !== 0) { i += 1; continue; }
    const inner = text.slice(i + 1, j - 1);
    let factor = 1;
    const numRange = /^(-?\d+)\.\.(-?\d+)(?:\.\.(-?\d+))?$/.exec(inner);
    const alphaRange = numRange === null ? /^([a-zA-Z])\.\.([a-zA-Z])(?:\.\.(-?\d+))?$/.exec(inner) : null;
    if (numRange !== null) {
      const a = Number(numRange[1]);
      const b = Number(numRange[2]);
      const step = numRange[3] !== undefined ? Math.max(1, Math.abs(Number(numRange[3]))) : 1;
      factor = Math.floor(Math.abs(b - a) / step) + 1;
    } else if (alphaRange !== null) {
      const a = alphaRange[1].charCodeAt(0);
      const b = alphaRange[2].charCodeAt(0);
      const step = alphaRange[3] !== undefined ? Math.max(1, Math.abs(Number(alphaRange[3]))) : 1;
      factor = Math.floor(Math.abs(b - a) / step) + 1;
    } else if (commas > 0) {
      // Each alternative is a word of its own and may hold braces of its own: `{a,{b,c}}` is three words, not two.
      factor = 0;
      for (const alt of splitTopCommas(inner)) factor = Math.min(1000000, factor + braceExpansionCount(alt));
    }
    total = Math.min(1000000, total * Math.max(1, factor));
    i = j;
  }
  return total;
}

function braceWords(w: ScanWord, room: number): ScanWord[] | null {
  if (!w.glob || w.dynamic || w.split || !w.text.includes("{") || w.text.includes("\\")) return null;
  const count = braceExpansionCount(w.text);
  if (count < 2 || count > room) return null;
  const texts = braceTexts(w.text);
  if (texts === null || texts.length > room) return null;
  return texts.map((text) => ({ text, dynamic: false, glob: /[*?[]/.test(text), split: false, literal_prefix: null }));
}

/** The expansion of the first brace list in `text` and, recursively, of the ones after it; null when a brace is not a
 *  comma list (see `braceWords`). */
function braceTexts(text: string): string[] | null {
  const open = text.indexOf("{");
  if (open < 0) return [text];
  let depth = 0;
  let close = -1;
  let commas = false;
  for (let k = open; k < text.length; k++) {
    const ch = text[k];
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) { close = k; break; }
    } else if (ch === "," && depth === 1) commas = true;
  }
  if (close < 0 || !commas) return null;
  const head = text.slice(0, open);
  const tail = text.slice(close + 1);
  const out: string[] = [];
  for (const alt of splitTopCommas(text.slice(open + 1, close))) {
    const more = braceTexts(head + alt + tail);
    if (more === null) return null;
    out.push(...more);
  }
  return out;
}

/** A scanner's words with each literal brace list expanded (`braceWords`) within `room` names, and the names used. */
function braceArgs(args: readonly ScanWord[], room: number): readonly [readonly ScanWord[], number] {
  if (!args.some((w) => w.glob && w.text.includes("{"))) return [args, 0];
  const out: ScanWord[] = [];
  let used = 0;
  for (const w of args) {
    const words = braceWords(w, room - used);
    if (words === null) {
      out.push(w);
    } else {
      out.push(...words);
      used += words.length;
    }
  }
  return [out, used];
}

function pySpawnProgram(call: PyCall): string | null {
  const [words, rawText] = decodePySpawn(call);
  let argv: readonly string[] | null = null;
  if (words !== null && words.length > 0 && !words[0].dynamic) {
    argv = unwrapExecWords(words.map((w) => w.text));
  } else if (rawText !== null) {
    const parts = shlexSplit(rawText);
    if (parts !== null && parts.length > 0) argv = unwrapExecWords(parts);
  }
  if (argv === null || argv.length === 0) return null;
  const raw = argv[0];
  const slash = raw.lastIndexOf("/");
  return slash >= 0 ? raw.slice(slash + 1) : raw;
}

interface PyLoopHit {
  readonly what: string;
  readonly hard: boolean;
  readonly count: number | null;
}

const PY_UNSAFE_DYNAMIC_IDS: ReadonlySet<string> = new Set(["exec", "eval", "globals", "locals", "vars", "setattr"]);

function pyHasStarredElt(part: readonly PyTok[]): boolean {
  if (part.length === 0) return false;
  if (part[0].k === "**") return true;
  if (part[0].k === "other" && part.length > 1) {
    const next = part[1].k;
    if (next === "id" || next === "(" || next === "[" || next === "{" || next === "str" || next === "bytes" || next === "fstr") {
      return true;
    }
  }
  return false;
}

function pyLiteralSeqLen(slice: readonly PyTok[]): number | null {
  if (slice.length === 0) return null;
  const first = slice[0].k;
  if ((first === "[" || first === "(" || first === "{") && pyMatchingClose(slice, 0) === slice.length - 1) {
    const inner = slice.slice(1, -1);
    if (inner.length === 0) return 0;
    if (pyHasTop(inner, "for")) return null;
    if (first === "(" && !pyHasTop(inner, ",")) return pyLiteralSeqLen(inner);
    const parts = pySplitTopCommas(inner);
    for (const part of parts) {
      if (part.length === 0 || pyHasStarredElt(part)) return null;
    }
    return parts.length;
  }
  return null;
}

function pySafeReadUse(toks: readonly PyTok[], j: number, lenShadowed: boolean): boolean {
  const prev = j > 0 ? toks[j - 1] : null;
  const next = j + 1 < toks.length ? toks[j + 1] : null;
  if (prev !== null && prev.k === ".") return true;
  if (prev !== null && prev.k === "id" && prev.v === "in") {
    if (next === null) return true;
    const nk = next.k;
    if (nk === "other" || nk === "]" || nk === ")" || nk === "}" || nk === "nl" || nk === ";" || nk === ",") return true;
    if (nk === "id" && (next.v === "if" || next.v === "for" || next.v === "and" || next.v === "or")) return true;
    return false;
  }
  if (!lenShadowed && j >= 2 && prev !== null && prev.k === "(" && next !== null && next.k === ")"
    && toks[j - 2].k === "id" && (toks[j - 2] as { readonly v: string }).v === "len") {
    return true;
  }
  return false;
}

function pyCollectLiteralBindings(toks: readonly PyTok[], fexprs: readonly (readonly PyTok[])[]): Map<string, number> {
  const out: Map<string, number> = new Map();
  const n = toks.length;
  let lenShadowed = false;
  const candidates: Map<string, { readonly len: number; readonly bindAt: number }> = new Map();
  const disqualified: Set<string> = new Set();

  for (let i = 0; i < n; i++) {
    const t = toks[i];
    if (t.k !== "id") continue;
    const name = t.v;
    if (PY_UNSAFE_DYNAMIC_IDS.has(name)) return out;
    if (name === "import" && i + 1 < n && toks[i + 1].k === "other") return out;
    if ((name === "def" || name === "class") && i + 1 < n && toks[i + 1].k === "id"
      && (toks[i + 1] as { readonly v: string }).v === "len") {
      lenShadowed = true;
    }
    if (name === "len" && (
      (i + 1 < n && toks[i + 1].k === "=")
      || (i > 0 && toks[i - 1].k === "id" && ((toks[i - 1] as { readonly v: string }).v === "as" || (toks[i - 1] as { readonly v: string }).v === "for"))
    )) {
      lenShadowed = true;
    }
    if ((i === 0 || toks[i - 1].k === "nl" || toks[i - 1].k === ";") && i + 1 < n && toks[i + 1].k === "=") {
      let end = i + 2;
      let depth = 0;
      while (end < n) {
        const ek = toks[end].k;
        if (ek === "(" || ek === "[" || ek === "{") depth += 1;
        else if (ek === ")" || ek === "]" || ek === "}") depth = Math.max(0, depth - 1);
        else if (depth === 0 && (ek === "nl" || ek === ";")) break;
        end += 1;
      }
      if (candidates.has(name)) {
        disqualified.add(name);
      } else {
        const len = pyLiteralSeqLen(toks.slice(i + 2, end));
        if (len !== null) candidates.set(name, { len, bindAt: i });
        else disqualified.add(name);
      }
    }
  }
  if (candidates.size === 0) return out;

  for (let j = 0; j < n; j++) {
    const t = toks[j];
    if (t.k !== "id") continue;
    const cand = candidates.get(t.v);
    if (cand === undefined || j === cand.bindAt) continue;
    if (!pySafeReadUse(toks, j, lenShadowed)) disqualified.add(t.v);
  }
  for (const fe of fexprs) {
    for (let j = 0; j < fe.length; j++) {
      const t = fe[j];
      if (t.k !== "id" || !candidates.has(t.v)) continue;
      if (!pySafeReadUse(fe, j, lenShadowed)) disqualified.add(t.v);
    }
  }
  for (const [name, cand] of candidates) {
    if (!disqualified.has(name)) out.set(name, cand.len);
  }
  return out;
}

function pyFindLargeLiteralBinding(src: string, name: string): number | null {
  if (src.indexOf("exec(") >= 0 || src.indexOf("eval(") >= 0 || src.indexOf("globals(") >= 0
    || src.indexOf("locals(") >= 0 || src.indexOf("vars(") >= 0 || src.indexOf("setattr(") >= 0
    || src.indexOf("import *") >= 0) {
    return null;
  }
  const n = src.length;
  const nameLen = name.length;
  let pos = 0;
  let visits = 0;
  let boundLen: number | null = null;
  while (pos < n) {
    const at = src.indexOf(name, pos);
    if (at < 0) break;
    pos = at + nameLen;
    if (!pyWordAt(src, at, nameLen)) continue;
    visits += 1;
    if (visits > 64) return null;
    const lineStart = at > 0 ? src.lastIndexOf("\n", at - 1) + 1 : 0;
    let first = lineStart;
    while (first < at && (src.charCodeAt(first) === 32 || src.charCodeAt(first) === 9)) first += 1;
    if (first < at && src.charCodeAt(first) === 35) continue;
    let before = at - 1;
    while (before >= lineStart && (src.charCodeAt(before) === 32 || src.charCodeAt(before) === 9)) before -= 1;
    let after = at + nameLen;
    while (after < n && (src.charCodeAt(after) === 32 || src.charCodeAt(after) === 9)) after += 1;
    const isLineStartAssign = (before < lineStart || src.charCodeAt(before) === 59)
      && after < n && src.charCodeAt(after) === 61 && src.charCodeAt(after + 1) !== 61;
    if (isLineStartAssign) {
      if (boundLen !== null) return null;
      let rhsStart = after + 1;
      while (rhsStart < n && (src.charCodeAt(rhsStart) === 32 || src.charCodeAt(rhsStart) === 9)) rhsStart += 1;
      const openCh = src[rhsStart];
      if (openCh !== "[" && openCh !== "(" && openCh !== "{") return null;
      let rhsEnd = rhsStart;
      let depth = 0;
      let q = "";
      const limit = Math.min(n, rhsStart + PY_LOOP_SMALL_BYTES);
      while (rhsEnd < limit) {
        const c = src[rhsEnd];
        if (q !== "") {
          if (c === "\\") rhsEnd += 2;
          else if (c === q) { q = ""; rhsEnd += 1; }
          else rhsEnd += 1;
          continue;
        }
        if (c === "#") {
          const nl = src.indexOf("\n", rhsEnd);
          rhsEnd = nl < 0 ? limit : nl + 1;
          continue;
        }
        if (c === "'" || c === '"') { q = c; rhsEnd += 1; continue; }
        if (c === "[" || c === "(" || c === "{") depth += 1;
        else if (c === "]" || c === ")" || c === "}") {
          depth -= 1;
          if (depth === 0) { rhsEnd += 1; break; }
        }
        rhsEnd += 1;
      }
      if (depth !== 0) return null;
      let trail = rhsEnd;
      while (trail < n && (src.charCodeAt(trail) === 32 || src.charCodeAt(trail) === 9)) trail += 1;
      if (trail < n && src[trail] !== "\n" && src[trail] !== "\r" && src[trail] !== ";" && src[trail] !== "#") return null;
      const rhsLex = tokenizePy(src.slice(rhsStart, rhsEnd));
      if (rhsLex === null) return null;
      const len = pyLiteralSeqLen(rhsLex[0]);
      if (len === null) return null;
      boundLen = len;
      pos = rhsEnd;
      continue;
    }
    if (at > 0 && src.charCodeAt(at - 1) === 46) continue;
    const prevSlice = src.slice(Math.max(lineStart, at - 6), at);
    if (/(?:^|[\s(\[{])in[ \t]+$/.test(prevSlice)) {
      const nextCh = after < n ? src[after] : "\n";
      if (nextCh === ":" || nextCh === "]" || nextCh === ")" || nextCh === "}" || nextCh === "\n" || nextCh === "\r" || nextCh === ";" || nextCh === ",") {
        continue;
      }
    }
    return null;
  }
  return boundLen;
}

function pyIterLiteralCount(iterToks: readonly PyTok[], bindings?: ReadonlyMap<string, number>): number | null {
  if (iterToks.length === 0) return null;
  const direct = pyLiteralSeqLen(iterToks);
  if (direct !== null) return direct;
  if (bindings !== undefined && iterToks.length === 1 && iterToks[0].k === "id") {
    const bound = bindings.get(iterToks[0].v);
    if (bound !== undefined) return bound;
  }
  return null;
}

const PY_LOOP_SMALL_BYTES = 4096;
const PY_LOOP_MAX_VISITS = 4096;
const PY_LOOP_MAX_TOK_CALLS = 64;
const PY_LOOP_MAX_BODY_BYTES = 16384;
const PY_LOOP_SPAWN_NEEDLES: readonly string[] = [
  "run", "call", "Popen", "getoutput", "getstatusoutput", "system", "popen", "exec", "spawn",
];

function pyHasSpawnNeedle(text: string): boolean {
  for (let i = 0; i < PY_LOOP_SPAWN_NEEDLES.length; i++) {
    if (text.indexOf(PY_LOOP_SPAWN_NEEDLES[i]) >= 0) return true;
  }
  return false;
}

function pyIsIdentChar(code: number): boolean {
  return (code >= 48 && code <= 57) || (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || code === 95;
}

function pyWordAt(src: string, at: number, len: number): boolean {
  if (at > 0 && pyIsIdentChar(src.charCodeAt(at - 1))) return false;
  const end = at + len;
  if (end < src.length && pyIsIdentChar(src.charCodeAt(end))) return false;
  return true;
}

function pyCheckComprehensions(
  toks: readonly PyTok[],
  imports: Map<string, string>,
  spawns: (program: string) => boolean,
  silentMax: number,
  literalMax: number,
  unboundedRefuse: boolean,
  lang: string,
  bindings?: ReadonlyMap<string, number>,
): PyLoopHit | null {
  let advised: PyLoopHit | null = null;
  for (let i = 0; i < toks.length; i++) {
    const k = toks[i].k;
    if (k !== "[" && k !== "(" && k !== "{") continue;
    const close = pyMatchingClose(toks, i);
    if (close <= i + 1) continue;
    const inner = toks.slice(i + 1, close);
    if (!pyHasTop(inner, "for")) continue;
    let depth = 0;
    let forAt = -1;
    let inAt = -1;
    for (let j = 0; j < inner.length; j++) {
      const tk = inner[j].k;
      if (tk === "(" || tk === "[" || tk === "{") depth += 1;
      else if (tk === ")" || tk === "]" || tk === "}") depth -= 1;
      else if (depth === 0 && tk === "id") {
        const v = (inner[j] as { readonly v: string }).v;
        if (forAt < 0 && v === "for") forAt = j;
        else if (forAt >= 0 && inAt < 0 && v === "in") { inAt = j; break; }
      }
    }
    if (inAt < 0) continue;
    let iterEnd = inner.length;
    depth = 0;
    for (let j = inAt + 1; j < inner.length; j++) {
      const tk = inner[j].k;
      if (tk === "(" || tk === "[" || tk === "{") depth += 1;
      else if (tk === ")" || tk === "]" || tk === "}") depth -= 1;
      else if (depth === 0 && tk === "id" && ((inner[j] as { readonly v: string }).v === "if"
        || (inner[j] as { readonly v: string }).v === "for")) {
        iterEnd = j;
        break;
      }
    }
    const count = pyIterLiteralCount(inner.slice(inAt + 1, iterEnd), bindings);
    if (count !== null && count <= silentMax && count <= literalMax) continue;
    const calls: PyCall[] = [];
    if (findPyCalls(inner.slice(0, forAt), imports, calls)) {
      for (const call of calls) {
        const prog = pySpawnProgram(call);
        if (prog !== null && spawns(prog)) {
          const what = "`" + prog + "` once per item of a Python comprehension loop (`" + lang + "`)";
          const hard = (count !== null && count > literalMax) || (count === null && unboundedRefuse);
          if (hard) return { what, hard: true, count };
          if (advised === null) advised = { what, hard: false, count };
        }
      }
    }
  }
  return advised;
}

function pyCollectLargeImports(src: string, imports: Map<string, string>): void {
  const parts: string[] = [];
  let pos = 0;
  let visits = 0;
  const n = src.length;
  let nextSemi = src.indexOf(";");
  while (pos < n && visits < PY_LOOP_MAX_VISITS && parts.length < PY_LOOP_MAX_TOK_CALLS) {
    const at = src.indexOf("import", pos);
    if (at < 0) break;
    visits += 1;
    const lineStart = at > 0 ? src.lastIndexOf("\n", at - 1) + 1 : 0;
    let lineEnd = src.indexOf("\n", at + 6);
    if (lineEnd < 0) lineEnd = n;
    pos = lineEnd + 1;
    if (!pyWordAt(src, at, 6)) continue;
    let first = lineStart;
    while (first < lineEnd && (src.charCodeAt(first) === 32 || src.charCodeAt(first) === 9)) first += 1;
    if (first >= lineEnd) continue;
    const fc = src.charCodeAt(first);
    if (fc === 35) continue;
    if (fc !== 105 && fc !== 102) {
      if (nextSemi >= 0 && nextSemi < lineStart) nextSemi = src.indexOf(";", lineStart);
      if (nextSemi < 0 || nextSemi >= lineEnd) continue;
    }
    const line = src.slice(first, lineEnd);
    if (line.indexOf("subprocess") < 0 && line.indexOf("os") < 0) continue;
    const trimmed = line.trim();
    if (trimmed.startsWith("import ") || trimmed.startsWith("from ") || line.indexOf(";") >= 0) {
      parts.push(trimmed);
    }
  }
  if (parts.length === 0) return;
  const lexed = tokenizePy(parts.join("\n"));
  if (lexed !== null) collectPyImports(lexed[0], imports);
}

function pyCheckStmtBody(
  bodySrc: string,
  kind: "for" | "while",
  imports: Map<string, string>,
  spawns: (program: string) => boolean,
  lang: string,
  pacedS: number,
): string | null {
  if (pySleptS(bodySrc) >= pacedS) return null;
  if (!pyHasSpawnNeedle(bodySrc)) return null;
  const bodyLex = tokenizePy(bodySrc);
  if (bodyLex === null) return null;
  const calls: PyCall[] = [];
  if (findPyCalls(bodyLex[0], imports, calls)) {
    for (const call of calls) {
      const prog = pySpawnProgram(call);
      if (prog !== null && spawns(prog)) {
        return "`" + prog + "` once per item of a Python `" + kind + "` loop (`" + lang + "`)";
      }
    }
  }
  return null;
}

function pyLoopBurstLarge(
  src: string,
  lang: string,
  spawns: (program: string) => boolean,
  silentMax: number,
  literalMax: number,
  unboundedRefuse: boolean,
  pacedS: number,
): PyLoopHit | null {
  // Fast native C `indexOf` gates keep large scripts (e.g. 120 KiB heredocs) well under QuickJS's step budget.
  if (src.indexOf("for") < 0 && src.indexOf("while") < 0) return null;
  if (src.indexOf("import") < 0) return null;
  if (src.indexOf("subprocess") < 0 && src.indexOf("os") < 0) return null;
  if (!pyHasSpawnNeedle(src)) return null;

  const imports: Map<string, string> = new Map();
  pyCollectLargeImports(src, imports);
  if (imports.size === 0) return null;

  const n = src.length;
  let tokCalls = 0;
  let advised: PyLoopHit | null = null;

  // Comprehensions and statement `for` / `while` loops located via native `indexOf`, avoiding whole-file lex/split.
  for (const kw of ["for", "while"] as const) {
    let pos = 0;
    let visits = 0;
    const kwLen = kw.length;
    let nextParen = kw === "for" ? src.indexOf("(") : -1;
    while (pos < n && visits < PY_LOOP_MAX_VISITS && tokCalls < PY_LOOP_MAX_TOK_CALLS) {
      const at = src.indexOf(kw, pos);
      if (at < 0) break;
      visits += 1;
      const lineStart = at > 0 ? src.lastIndexOf("\n", at - 1) + 1 : 0;
      let lineEnd = src.indexOf("\n", at + kwLen);
      if (lineEnd < 0) lineEnd = n;
      pos = lineEnd + 1;
      if (!pyWordAt(src, at, kwLen)) continue;

      // Check whether `kw` begins the statement on this line (only spaces/tabs before `at`).
      let atLineStart = true;
      for (let k = lineStart; k < at; k++) {
        const ch = src.charCodeAt(k);
        if (ch !== 32 && ch !== 9) { atLineStart = false; break; }
      }

      if (!atLineStart) {
        if (kw !== "for") continue;
        if (nextParen >= 0 && nextParen < lineStart) nextParen = src.indexOf("(", lineStart);
        if (nextParen < 0 || nextParen >= lineEnd) continue;
        const line = src.slice(lineStart, lineEnd);
        if (!pyHasSpawnNeedle(line)) continue;
        if (pySleptS(line) >= pacedS) continue;
        tokCalls += 1;
        const lexed = tokenizePy(line);
        if (lexed !== null) {
          const hit = pyCheckComprehensions(lexed[0], imports, spawns, silentMax, literalMax, unboundedRefuse, lang);
          if (hit !== null) {
            if (hit.hard) return hit;
            if (advised === null) advised = hit;
          }
        }
        continue;
      }

      const rawLine = src.slice(lineStart, lineEnd);
      const trimmed = rawLine.trim();
      const isFor = kw === "for" ? /^for\s+.+\bin\s+(.+):(.*)$/.exec(trimmed) : null;
      const isWhile = kw === "while" ? /^while\s+.+:(.*)$/.exec(trimmed) : null;
      if (isFor === null && isWhile === null) continue;
      let count: number | null = null;
      if (isFor !== null) {
        tokCalls += 1;
        const iterLex = tokenizePy(isFor[1]);
        if (iterLex !== null) {
          count = pyIterLiteralCount(iterLex[0]);
          if (count === null && iterLex[0].length === 1 && iterLex[0][0].k === "id" && tokCalls < PY_LOOP_MAX_TOK_CALLS) {
            tokCalls += 1;
            count = pyFindLargeLiteralBinding(src, iterLex[0][0].v);
          }
        }
        if (count !== null && count <= silentMax && count <= literalMax) continue;
      }
      const indent = at - lineStart;
      const tail = (isFor !== null ? isFor[2] : (isWhile as RegExpExecArray)[1]).trim();
      const bodyParts: string[] = [];
      let bodyBytes = 0;
      if (tail && !tail.startsWith("#")) {
        bodyParts.push(tail);
        bodyBytes += tail.length;
      }
      let cur = lineEnd + 1;
      while (cur < n && bodyBytes < PY_LOOP_MAX_BODY_BYTES) {
        let nextNl = src.indexOf("\n", cur);
        if (nextNl < 0) nextNl = n;
        let bi = 0;
        while (cur + bi < nextNl) {
          const ch = src.charCodeAt(cur + bi);
          if (ch !== 32 && ch !== 9) break;
          bi += 1;
        }
        if (cur + bi < nextNl && src.charCodeAt(cur + bi) !== 35) {
          if (bi <= indent) break;
          const bt = src.slice(cur + bi, nextNl).trim();
          if (bt) {
            bodyParts.push(bt);
            bodyBytes += bt.length + 1;
          }
        }
        cur = nextNl + 1;
      }
      if (bodyParts.length === 0) continue;
      tokCalls += 1;
      const what = pyCheckStmtBody(bodyParts.join("\n"), kw, imports, spawns, lang, pacedS);
      if (what !== null) {
        const hard = kw === "while" || (count !== null && count > literalMax) || (count === null && unboundedRefuse);
        if (hard) return { what, hard: true, count };
        if (advised === null) advised = { what, hard: false, count };
      }
    }
  }
  return advised;
}

function pyLoopBurst(
  parsed: ShellRead,
  spawns: (program: string) => boolean,
  silentMax: number,
  literalMax: number,
  unboundedRefuse: boolean,
  pacedS: number,
): PyLoopHit | null {
  let advised: PyLoopHit | null = null;
  for (const [lang, src] of parsed.scripts) {
    if (!lang.startsWith("python")) continue;
    const owner = parsed.commands.find((c) => c.origin !== "remote" && c.program === lang && (
      (c.stdin_body !== null && c.stdin_body[0] === src) || c.args.some((w) => w.text === src)
    ));
    if (!owner) continue;
    if (src.length > PY_LOOP_SMALL_BYTES) {
      const hit = pyLoopBurstLarge(src, lang, spawns, silentMax, literalMax, unboundedRefuse, pacedS);
      if (hit !== null) {
        if (hit.hard) return hit;
        if (advised === null) advised = hit;
      }
      continue;
    }
    if (!pyMaySpawn(src) || !/\b(?:for|while)\b/.test(src)) continue;
    const lexed = tokenizePy(src);
    if (lexed === null) continue;
    const toks = lexed[0];
    const imports: Map<string, string> = new Map();
    collectPyImports(toks, imports);
    if (imports.size === 0) continue;
    const bindings = pyCollectLiteralBindings(toks, lexed[1]);

    // Comprehensions: `[subprocess.run(["git", ...]) for x in iter]`
    const compHit = pyCheckComprehensions(toks, imports, spawns, silentMax, literalMax, unboundedRefuse, lang, bindings);
    if (compHit !== null) {
      if (compHit.hard) return compHit;
      if (advised === null) advised = compHit;
    }

    // Statement `for ... in ...:` / `while ...:` blocks
    const lines = src.split("\n");
    for (let li = 0; li < lines.length; li++) {
      const rawLine = lines[li];
      const trimmed = rawLine.trim();
      if (!trimmed || trimmed.startsWith("#")) continue;
      const isFor = /^for\s+.+\bin\s+(.+):(.*)$/.exec(trimmed);
      const isWhile = isFor === null ? /^while\s+.+:(.*)$/.exec(trimmed) : null;
      if (isFor === null && isWhile === null) continue;
      let count: number | null = null;
      if (isFor !== null) {
        const iterLex = tokenizePy(isFor[1]);
        count = iterLex !== null ? pyIterLiteralCount(iterLex[0], bindings) : null;
        if (count !== null && count <= silentMax && count <= literalMax) continue;
      }
      const indent = rawLine.length - rawLine.trimStart().length;
      const tail = (isFor !== null ? isFor[2] : (isWhile as RegExpExecArray)[1]).trim();
      const bodyParts: string[] = [];
      if (tail && !tail.startsWith("#")) bodyParts.push(tail);
      for (let lj = li + 1; lj < lines.length; lj++) {
        const bl = lines[lj];
        const bt = bl.trim();
        if (!bt || bt.startsWith("#")) continue;
        const bi = bl.length - bl.trimStart().length;
        if (bi <= indent) break;
        bodyParts.push(bt);
      }
      if (bodyParts.length === 0) continue;
      const kind: "for" | "while" = isFor !== null ? "for" : "while";
      const what = pyCheckStmtBody(bodyParts.join("\n"), kind, imports, spawns, lang, pacedS);
      if (what !== null) {
        const hard = kind === "while" || (count !== null && count > literalMax) || (count === null && unboundedRefuse);
        if (hard) return { what, hard: true, count };
        if (advised === null) advised = { what, hard: false, count };
      }
    }
  }
  return advised;
}

/** One command of a pipeline as its words, the program first. */
type Stage = readonly string[];
/** What a pipeline prints, as far as its text says: at most `lines` lines (null: nothing bounds them), and whether each
 *  line is one word. A file name counts as one word, though it may hold a space. */
interface Printed {
  readonly lines: number | null;
  readonly oneWord: boolean;
}
const UNSAID: Printed = { lines: null, oneWord: false };

/** `-N`, `-n N`, `-nN`, and `--NAME=N` or `--NAME N`: the largest count the options before `--` set, null when none does. */
function countOption(args: Stage, name: string): number | null {
  let most: number | null = null;
  for (const [i, a] of args.entries()) {
    if (a === "--") break;
    const own = a === "-n" || a === "--" + name ? args[i + 1] ?? "" : a.replace("--" + name + "=", "").replace(/^-n?(?=[0-9])/, "");
    if (own !== a && /^[0-9]+$/.test(own)) most = Math.max(most ?? 0, Number(own));
  }
  return most;
}

/** The lines `head` or `tail` keeps: its literal count, 10 without one; null for bytes, all-but-N, from-N, -f, and for
 *  files it prints that many of each (two words, a glob, a brace list, an expansion). */
function keptLines(args: Stage): number | null {
  const rest = args.join(" ").replace(/(^|\s)(?:-[0-9]+|-n ?[0-9]+|--lines[= ][0-9]+)(?=\s|$)/, "$1").trim();
  if (rest.startsWith("-") || /[\s*?[\]{}$]/.test(rest)) return null;
  return countOption(args, "lines") ?? 10;
}

/** A `grep -o` pattern that cannot match a space: no `.`, no negated class, no blank. */
function matchesOneWord(args: Stage): boolean {
  const pattern = args.filter((a) => !a.startsWith("-"));
  return pattern.length > 0 && !/[\s.]|\[\^|\\[sSWDnt]/.test(pattern[0].replace(/\\\./g, ""));
}

const GIT_NAME_LISTS: Readonly<Record<string, RegExp>> = {
  "ls-files": /^(?!-s$|--stage$|-u$|--unmerged$|-t$|-v$|-z$|--eol$|--debug$|--format)/,
  "ls-tree": /^(?!-l$|--long$|-z$|--format)/,
  "diff": /^--(?:name-only|cached|staged|no-renames|diff-filter=[A-Za-z]+)?$/,
  "grep": /^(?!-z$|-c$|-n$|-h$|-O|--count$|-p$|-W$)/,
  "rev-list": /^(?!--(?:parents|children|objects|timestamp|header|pretty|format|left-right|graph|count|bisect|boundary|cherry))/,
};
const GIT_ONE_ATOM = /^--(?:format|pretty)=(?:format:|tformat:)?%(?:[hH]|\((?:refname|refname:short|objectname|objectname:short)\))$/;

/** What `git ARGS` prints. */
function gitPrints(words: Stage): Printed {
  let at = 0;
  while (at < words.length && words[at].startsWith("-")) at += words[at] === "-C" || words[at] === "-c" ? 2 : 1;
  const verb = words[at];
  const args = words.slice(at + 1);
  const plain = args.every((a) => /^[A-Za-z0-9_.\/~=-]+$/.test(a) && !a.includes(".."));
  if (verb === "merge-base") return plain && !args.some((a) => a.startsWith("-")) ? { lines: 1, oneWord: true } : UNSAID;
  if (verb === "rev-parse") {
    const revs = args.filter((a) => !/^--(?:short(?:=[0-9]+)?|verify|quiet)$/.test(a));
    return plain && !revs.some((a) => a.startsWith("-")) ? { lines: revs.length, oneWord: true } : UNSAID;
  }
  if (verb === "log") {
    // A patch, a stat or a name list prints lines past the one the format does.
    const extra = args.some((a) => /^(?:-p|-u|-U[0-9]*|-c|-cc|-m|-L.*|-z|--(?:patch|stat|numstat|shortstat|summary|raw|name-|graph|cc|dirstat|compact|show-).*)$/.test(a));
    if (extra || !args.some((a) => GIT_ONE_ATOM.test(a))) return UNSAID;
    return { lines: countOption(args, "max-count"), oneWord: true };
  }
  if (verb === "for-each-ref") return { lines: countOption(args, "count"), oneWord: args.some((a) => GIT_ONE_ATOM.test(a)) };
  if (!Object.prototype.hasOwnProperty.call(GIT_NAME_LISTS, verb ?? "")) return UNSAID;
  if (!args.every((a) => !a.startsWith("-") || GIT_NAME_LISTS[verb].test(a))) return UNSAID;
  if ((verb === "ls-tree" || verb === "diff") && !args.includes("--name-only")) return UNSAID;
  if (verb === "grep" && !args.some((a) => /^-[a-zA-Z]*l[a-zA-Z]*$/.test(a) || a === "--files-with-matches")) return UNSAID;
  return { lines: verb === "rev-list" ? countOption(args, "max-count") : null, oneWord: true };
}

/** What a pipeline's first command prints; `listed` counts the files `ls` words name, null when it cannot. */
function sourcePrints(stage: Stage, listed: (words: Stage, dirsAsNames: boolean) => number | null): Printed {
  const [program, ...args] = stage;
  const options = args.filter((a) => a.startsWith("-"));
  switch (program.replace(/^.*\//, "")) {
    case "head":
    case "tail":
      // Only what it keeps of a pipe is a bound a loop may count (filterPrints). Standing first it reads a file, or this
      // hook's own input, and one line of either may hold any number of words.
      return UNSAID;
    case "git":
      return gitPrints(args);
    case "pgrep":
      return { lines: null, oneWord: !options.some((a) => /^-[a-z]*[al]|^--list|^-d|^--del/.test(a)) };
    case "ls":
      if (!options.every((a) => /^-[1AadhrtuvSUc]+$/.test(a))) return UNSAID;
      return { lines: listed(args.filter((a) => !a.startsWith("-")), options.some((a) => a.includes("d"))), oneWord: true };
    case "grep":
    case "rg":
      return { lines: null, oneWord: options.some((a) => /^-[a-zA-Z]*l[a-zA-Z]*$/.test(a)) || (options.some((a) => /^-[a-zA-Z]*o[a-zA-Z]*$/.test(a))
        && options.every((a) => /^-[ohinEPwFa]+$/.test(a)) && matchesOneWord(args)) };
    case "find":
      return { lines: null, oneWord: !options.some((a) => /^-(?:exec|ok|printf|print0|fprint|ls|fls)/.test(a)) };
    default:
      return UNSAID;
  }
}

/** What a filter prints of what it reads. One it does not know may print any number of lines. */
function filterPrints(stage: Stage, read: Printed): Printed {
  const [program, ...args] = stage;
  switch (program.replace(/^.*\//, "")) {
    case "head":
    case "tail": {
      const kept = keptLines(args);
      if (kept === null || args.some((a) => !a.startsWith("-") && !/^[0-9]+$/.test(a))) return UNSAID;
      return { lines: read.lines === null ? kept : Math.min(kept, read.lines), oneWord: read.oneWord };
    }
    case "sort":
      return args.every((a) => /^-?[bdfghikMnrRsuV0-9,.]+$/.test(a)) ? read : UNSAID;
    case "uniq":
      return args.every((a) => /^-[diu]+$/.test(a)) ? read : UNSAID;
    case "tac":
      return args.length === 0 ? read : UNSAID;
    case "grep": {
      let hasE = false;
      let onlyMatch = false;
      const pos: string[] = [];
      let endOpts = false;
      let maxCount: number | null = null;
      for (let i = 0; i < args.length; i += 1) {
        const a = args[i];
        if (!endOpts && a === "--") { endOpts = true; continue; }
        if (!endOpts && a.startsWith("-") && a.length > 1) {
          if (a === "-e" || a === "--regexp") {
            if (i + 1 >= args.length) return UNSAID;
            hasE = true;
            i += 1;
            continue;
          }
          if (a.startsWith("-e") || a.startsWith("--regexp=")) { hasE = true; continue; }
          if (a === "-m" || a === "--max-count") {
            const next = args[i + 1] ?? "";
            if (!/^[0-9]+$/.test(next)) return UNSAID;
            maxCount = maxCount === null ? Number(next) : Math.min(maxCount, Number(next));
            i += 1;
            continue;
          }
          const mInline = /^(?:-m|--max-count=)([0-9]+)$/.exec(a);
          if (mInline) {
            const n = Number(mInline[1]);
            maxCount = maxCount === null ? n : Math.min(maxCount, n);
            continue;
          }
          if (/^-[vEFPiwxaIshnq]+$/.test(a)) continue;
          if (/^-[oEPFiwa]+$/.test(a)) { onlyMatch = true; continue; }
          return UNSAID;
        }
        pos.push(a);
      }
      if (hasE ? pos.length !== 0 : pos.length !== 1) return UNSAID;
      if (!onlyMatch) {
        const lines = maxCount === null ? read.lines : (read.lines === null ? maxCount : Math.min(read.lines, maxCount));
        return { lines, oneWord: read.oneWord };
      }
      return { lines: null, oneWord: !hasE && matchesOneWord(pos) };
    }
    case "cut": {
      const text = args.join(" ");
      if (text.trim().length === 0 || !/^(?:-d ?(?:.| )|-f ?[0-9]+|(?:-[cb] ?|--(?:characters|bytes)[= ])(?:[0-9]+(?:-[0-9]*)?|-[0-9]+)(?:,(?:[0-9]+(?:-[0-9]*)?|-[0-9]+))*| )+$/.test(text)) return UNSAID;
      // A field cut at spaces may still hold tabs, so it is one word only when its line was.
      return read;
    }
    case "awk":
      // One field of each line it prints: a field of the default separator is one word.
      return args.length === 1 && /^[^{}]*\{ *print +\$(?:[1-9][0-9]*|NF) *;? *\}\s*$/.test(args[0]) ? { lines: read.lines, oneWord: true } : UNSAID;
    default:
      return UNSAID;
  }
}

function pipelinePrints(stages: readonly Stage[], listed: (words: Stage, dirsAsNames: boolean) => number | null): Printed {
  return stages.slice(1).reduce((read, stage) => filterPrints(stage, read), sourcePrints(stages[0], listed));
}

/** The commands of a one-line pipeline text, quotes read; null for a list, a group, a nested expansion or a redirect
 *  other than `2>/dev/null` and `2>&1`. */
function pipelineStages(text: string): Stage[] | null {
  if (/[\n\x60]/.test(text)) return null;
  const words = shlexWords(text);
  if (words === null) return null;
  const stages: string[][] = [[]];
  for (let i = 0; i < words.length; i += 1) {
    const w = words[i];
    if (w === "2" && ((words[i + 1] === ">" && words[i + 2] === "/dev/null") || (words[i + 1] === ">&" && words[i + 2] === "1"))) {
      i += 2;
    } else if (w === "|") {
      stages.push([]);
    } else if (isPunctuationRun(w)) {
      return null;
    } else if (stages[stages.length - 1].length > 0 || !/^[A-Za-z_][A-Za-z0-9_]*=/.test(w)) {
      stages[stages.length - 1].push(w);
    }
  }
  return stages.every((s) => s.length > 0) ? stages : null;
}

/** How one loop's list is read: where its globs expand, and the call's own text for what a variable was set to. */
interface LoopReading {
  readonly host: Host;
  /** Every directory the loop may start in; empty when that cannot be said. */
  readonly cwds: readonly string[];
  readonly globstar: boolean;
  /** The fixed glob entry bound (GLOB_MAX_ENTRIES). */
  readonly budget: number;
  /** Bounded loop cap (300). */
  readonly most: number;
  /** hub_cost.loop_silent_max. */
  readonly silentMax: number;
  readonly command: string;
}

/** The names glob `word` matches, the most of any directory the loop may start in; null when one cannot be said. A glob
 *  matching nothing is unknown, not one word: the call itself may make the files before the loop runs. */
function globMatches(at: LoopReading, w: ScanWord): readonly string[] | null {
  const word = starsAsBash(w, at.globstar);
  if (!scanListable(word) || at.budget <= 0 || w.text.includes("{")) return null;
  let most: readonly string[] | null = null;
  for (const cwd of word.text.startsWith("/") ? ["/"] : at.cwds) {
    const [names] = globNames(at.host, word, cwd, at.budget);
    if (names === null) return null;
    if (names.length === 1 && names[0] === word.text) continue;
    if (most === null || names.length > most.length) most = names;
  }
  return most;
}

/** The lines `ls WORD...` prints when its words are files, or any names under -d; null when one may be a directory. */
function listedFiles(at: LoopReading, words: Stage, dirsAsNames: boolean): number | null {
  if (words.length === 0) return null;
  let total = 0;
  for (const text of words) {
    if (/[$~{]/.test(text)) return null;
    const glob = /[*?[]/.test(text);
    const names = glob ? globMatches(at, { text, dynamic: false, glob, split: false, literal_prefix: null }) : [text];
    if (names === null) return null;
    total += names.length;
    if (total > at.most) return total;
    for (const name of dirsAsNames ? [] : names) {
      for (const cwd of name.startsWith("/") ? ["/"] : at.cwds) {
        if (at.host.fact("path.stat", { path: pyJoin(cwd, name), follow: true }).kind === "dir") return null;
      }
      if (at.cwds.length === 0 && !name.startsWith("/")) return null;
    }
  }
  return total;
}

/** The `$(...)` that starts `text`, to its closing parenthesis; null when it does not close or hides one in quotes it
 *  cannot read. */
function leadingSubstitution(text: string, from = 0): string | null {
  if (!text.startsWith("$(", from) || text.startsWith("$((", from)) return null;
  let quote = "";
  let depth = 0;
  for (let i = from + 1; i < text.length; i += 1) {
    const c = text[i];
    if (c === "\\" && quote !== "'") i += 1;
    else if (quote !== "") quote = c === quote ? "" : quote;
    else if (c === "'" || c === '"') quote = c;
    else if (c === "(") depth += 1;
    else if (c === ")") {
      depth -= 1;
      if (depth === 0) return text.slice(from, i + 1);
    }
  }
  return null;
}

/** The substitution variable `word` was set to, when the call's text sets it once, as a statement of its own; else null. */
function assignedSubstitution(command: string, word: string): string | null {
  const name = /^\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})$/.exec(word);
  if (!name) return null;
  const v = name[1] ?? name[2];
  // Inside `bash -c '...'` a quote is spelled '\''.
  const text = command.replaceAll("'\\''", "'");
  if (new RegExp("\\b(?:(?:read|mapfile|readarray|getopts)\\b[^;\\n|]*|for\\s+|select\\s+)\\b" + v + "\\b").test(text)) return null;
  const sets = [...text.matchAll(new RegExp("(?<![A-Za-z0-9_])" + v + "(?:\\[[^\\]]*\\])?\\+?=", "g"))];
  if (sets.length !== 1 || !/(?:^|[;\n'"]|&&)\s*$/.test(text.slice(0, sets[0].index))) return null;
  const value = text.slice(sets[0].index + sets[0][0].length).replace(/^"(?=\$\()/, "");
  const found = sets[0][0] === v + "=" ? leadingSubstitution(value) : null;
  return found !== null && /^"?(?:\s|;|&&|$)/.test(value.slice(found.length)) ? found : null;
}

function forItemCount(at: LoopReading, w: ShellReadWord): number | null {
  if (!w.dynamic && !w.glob && !w.split) return braceExpansionCount(w.text);
  // Quoting suppresses word splitting, but not the multiple elements of "$@" or "${array[@]}".
  if (w.dynamic && !w.glob && !w.split) {
    if (w.text.includes("$@") || /\$\{[^}]*@/.test(w.text)) return null;
    return braceExpansionCount(w.text);
  }
  if (w.dynamic) return substitutionCount(at, assignedSubstitution(at.command, w.text) ?? w.text);
  if (w.split) return null;
  return globMatches(at, scanWordOf(w))?.length ?? null;
}

const SUBST_WHOLE = /^\$\(([\s\S]*)\)$/;
const SUBST_SEQ = /^seq[ \t]+(?:(-?[0-9]+)[ \t]+)?(?:(-?[0-9]+)[ \t]+)?(-?[0-9]+)$/;
const SUBST_ECHO = /^echo((?:[ \t]+[A-Za-z0-9_.:@\/+=,%-]+)+)$/;

/** The words an unquoted command substitution yields, when its own text bounds them; null otherwise. */
function substitutionCount(at: LoopReading, text: string): number | null {
  const whole = SUBST_WHOLE.exec(text);
  if (!whole) return null;
  const inner = whole[1].trim();
  const seq = SUBST_SEQ.exec(inner);
  if (seq) {
    const nums = [seq[1], seq[2], seq[3]].filter((x) => x !== undefined).map(Number);
    const [from, step, last] = nums.length === 1 ? [1, 1, nums[0]] : nums.length === 2 ? [nums[0], 1, nums[1]] : nums;
    if (step === 0 || !nums.every(Number.isSafeInteger) || !Number.isSafeInteger(last - from)) return null;
    return Math.max(0, Math.floor((last - from) / step) + 1);
  }
  const echo = SUBST_ECHO.exec(inner);
  if (echo) return echo[1].trim().split(/[ \t]+/).length;
  const stages = pipelineStages(inner);
  if (stages === null) return null;
  const printed = pipelinePrints(stages, (words, dirs) => listedFiles(at, words, dirs));
  return printed.lines !== null && (printed.oneWord || printed.lines <= at.silentMax) ? printed.lines : null;
}

/** Whether every `xargs` the call spells takes one line an item (`-I`, `-i`, `-L`): with `-n`, `-d`, or an option not
 *  known here, a line may be many items. The reader keeps the command an xargs runs, not its options, so the text says. */
function xargsByLine(command: string): boolean {
  const spelled = [...command.matchAll(/\bxargs\b((?:[ \t]+-(?:[IPL][ \t]+[^\s-]\S*|\S+))*)/g)];
  return spelled.length > 0 && spelled.every((m) => {
    const options = m[1].trim().replace(/-([IPL])[ \t]+/g, "-$1").split(/[ \t]+/);
    return options.some((o) => /^-(?:I\S+|i\S*|L[0-9]+)$/.test(o)) && options.every((o) => /^-(?:I\S+|i\S*|L[0-9]+|P[0-9]+|r|t|rt|tr)$/.test(o));
  });
}

/** The lines the pipe into command `index` carries (`... | head -n 5 | while read x`), when its text bounds them. */
function pipedLines(at: LoopReading, commands: readonly ShellCommand[], index: number): Printed {
  const stages: Stage[] = [];
  for (let from = commands[index].piped_from; from !== null && from < index; from = commands[from].piped_from) {
    const c = commands[from];
    if (c.redirects.some(([op]) => op.includes("<"))) return UNSAID;
    // Under xargs it may run many times over, each printing its own lines.
    stages.unshift(c.wrapped.includes("xargs") ? ["xargs"] : c.words.map((w) => w.text));
    index = from;
  }
  if (stages.length === 0 || stages.some((s) => s.length === 0)) return UNSAID;
  return pipelinePrints(stages, (words, dirs) => listedFiles(at, words, dirs));
}

/** One word or operator of a call's own text, as typed: `raw` keeps its quotes, `op` an operator other than `2>/dev/null`. */
interface TypedWord {
  readonly raw: string;
  readonly op: boolean;
  readonly at: number;
  readonly end: number;
}

/** The words of `text` as typed; null for what this does not read (a here-document, a backtick, a comment, a quote or a
 *  `$(` left open), so no command is ever made of a text half read. */
function typedWords(text: string): TypedWord[] | null {
  const out: TypedWord[] = [];
  const quietRe = /2>[ \t]*\/dev\/null(?=[\s;|&)]|$)/y;
  const opRe = /(?:&&|\|\||;;|<<|>>|[;&|\n()<>])/y;
  let i = 0;
  while (i < text.length) {
    if (text[i] === " " || text[i] === "\t") { i += 1; continue; }
    quietRe.lastIndex = i;
    const quiet = text[i] === "2" ? quietRe.exec(text) : null;
    opRe.lastIndex = i;
    const op = quiet ? null : opRe.exec(text);
    if (op?.[0] === "<<" || text[i] === "#") return null;
    if (quiet || op) {
      const raw = (quiet ?? op ?? [""])[0];
      out.push({ raw, op: op !== null, at: i, end: i + raw.length });
      i += raw.length;
      continue;
    }
    const at = i;
    let quoted = false;
    while (i < text.length && (quoted || !/[\s;&|()<>]/.test(text[i]))) {
      const c = text[i];
      if (c === "\x60") return null;
      if (c === "\\") i += 2;
      else if (c === "$" && text[i + 1] === "'" && !quoted) return null;
      else if (c === "'" && !quoted) {
        const close = text.indexOf("'", i + 1);
        if (close < 0) return null;
        i = close + 1;
      } else if (c === "$" && text[i + 1] === "(") {
        const inner = leadingSubstitution(text, i);
        if (inner === null) return null;
        i += inner.length;
      } else {
        if (c === '"') quoted = !quoted;
        i += 1;
      }
    }
    if (quoted || i === at || i > text.length) return null;
    out.push({ raw: text.slice(at, i), op: false, at, end: i });
  }
  return out;
}

/** One `for x in LIST; do BODY; done` or `LIST | while read x; do BODY; done` of a call's text, or another shell loop
 *  (`name` empty). `at`..`end` is what a command in its place replaces. */
interface TypedLoop {
  readonly name: string;
  readonly list: readonly string[];
  readonly body: readonly TypedWord[];
  readonly at: number;
  readonly end: number;
  /** What reads its output: nothing past the call's own, a `| head`, or something that may count on its lines as they were. */
  readonly read: "call" | "other";
}

/** The shell loops of `words`, the one that closes first first, as the reader's `loop_bodies` has them. */
function typedLoops(text: string, words: readonly TypedWord[]): TypedLoop[] | null {
  const heads: number[] = [];
  const out: TypedLoop[] = [];
  const starts = (i: number): boolean => i === 0 || words[i - 1].op && !/[<>]/.test(words[i - 1].raw) || /^(?:do|then|else|if|\{|!)$/.test(words[i - 1].raw);
  for (const [i, w] of words.entries()) {
    if (w.op || !starts(i)) continue;
    if (/^(?:for|while|until|select)$/.test(w.raw)) heads.push(i);
    if (w.raw !== "done") continue;
    const h = heads.pop();
    if (h === undefined) return null;
    let open = -1;
    for (let k = h + 1; k < i; k += 1) {
      if (!words[k].op && words[k].raw === "do" && starts(k)) { open = k; break; }
    }
    if (open < 0) return null;
    const head = words.slice(h, open).filter((x) => x.raw !== ";" && x.raw !== "\n");
    const after = words.slice(i + 1, i + 3).map((x) => x.raw);
    const read = after.length === 0 || /^[;\n]$/.test(after[0]) || after[0] === "|" && after[1] === "head" ? "call" as const : "other" as const;
    const loop = { body: words.slice(open + 1, i), end: w.end, read };
    const raw = head.map((x) => x.raw);
    let from = h - 1;
    while (from >= 0 && !(words[from].op && /^(?:;|\n|&&?|\|\||[()])$/.test(words[from].raw)) && !/^(?:do|then|else|\{)$/.test(words[from].raw)) from -= 1;
    if (raw[0] === "for" && /^[A-Za-z_][A-Za-z0-9_]*$/.test(raw[1] ?? "") && raw[2] === "in" && raw.length > 3 && !head.some((x) => x.op)) {
      out.push({ ...loop, name: raw[1], list: raw.slice(3), at: words[h].at });
    } else if (/^while read (?:-r )?[A-Za-z_][A-Za-z0-9_]*$/.test(raw.join(" ")) && words[h - 1]?.raw === "|") {
      out.push({ ...loop, name: raw[raw.length - 1], list: ["$(" + text.slice(words[from + 1].at, words[h - 1].at).trim() + ")"], at: words[from + 1].at });
    } else out.push({ ...loop, name: "", list: [], at: words[h].at });
  }
  return heads.length === 0 ? out : null;
}

/** Whether `word` is `$(...)` of programs that only read: what a ready command may run again. */
function listsOnly(word: string): boolean {
  if (leadingSubstitution(word) !== word) return false;
  const stages = pipelineStages(word.slice(2, -1).trim());
  return stages !== null && !/\$\(|[<>]\(/.test(word.slice(2)) && stages.every(([program, ...args]) => {
    if (program === "git") {
      const at = args[0] === "-C" ? 2 : 0;
      return /^(?:ls-files|ls-tree|for-each-ref|rev-list|grep|diff|log)$/.test(args[at] ?? "") && !args.some((a) => /^(?:-O|--open|--output|--ext-diff|--textconv)/.test(a));
    }
    if (program === "sort") return !args.some((a) => /^-[a-zA-Z]*[oT]|^--(?:output|compress|temp)/.test(a));
    if (program === "uniq") return args.every((a) => /^-[cdiu]+$/.test(a));
    return ["cat", "ls", "grep", "cut", "head", "tail", "tr"].includes(program);
  });
}

const READY_CALL_CHARS = 2000;

const PLAIN_WORD = /^[A-Za-z0-9_.\/@:+=,-][A-Za-z0-9_.\/@:+=,~-]*$/;

function readyCommand(command: string, index: number, count: number, most: number): string | null {
  if (command.length > READY_CALL_CHARS) return null;
  const shell = /^\s*bash\s+-c\s+'((?:[^']|'\\'')*)'\s*$/.exec(command);
  const text = shell ? shell[1].replaceAll("'\\''", "'") : command;
  const words = typedWords(text);
  const loops = words && typedLoops(text, words);
  if (!loops || loops.length !== count) return null;
  const loop = loops[index];
  // Inside a loop of its own that the text does not bound, one process is one a round.
  let round = 1;
  for (const outer of loops) {
    if (outer === loop || outer.at > loop.at || outer.end < loop.end) continue;
    if (outer.name === "" || !outer.list.every((w) => PLAIN_WORD.test(w))) return null;
    round *= outer.list.length;
  }
  if (round > most || loop.name === "" || loop.body.length === 0) return null;
  return quotedList(text, loop, Math.floor(most / round)) ?? (loop.read === "call" ? oneProcess(loop) : null);
}

/** The loop with each `$NAME` of its list in quotes, when the text sets NAME once to one plain word: the same words, now
 *  as many as the text says. */
function quotedList(text: string, loop: TypedLoop, most: number): string | null {
  if (loop.list.length > most) return null;
  const before = text.slice(0, loop.at);
  const list = loop.list.map((w) => {
    if (PLAIN_WORD.test(w)) return w;
    const v = /^\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})(?:\/[A-Za-z0-9_.\/@:+-]*)?$/.exec(w);
    const name = v?.[1] ?? v?.[2];
    if (name === undefined || new RegExp("\\b(?:(?:read|mapfile|readarray|getopts|unset|eval|source)\\b[^;\\n|]*|(?:for|select)[ \\t]+)\\b" + name + "\\b").test(text)) return null;
    const sets = [...text.matchAll(new RegExp("(?<![A-Za-z0-9_])" + name + "(?:\\[[^\\]]*\\])?\\+?=", "g"))];
    return sets.length === 1 && new RegExp("(?:^|[;\\n]|&&)[ \\t]*" + name + "=([\"']?)[A-Za-z0-9_.\\/@:+-]+\\1[ \\t]*(?:;|\\n|&&)").test(before) ? '"' + w + '"' : null;
  });
  if (list.some((w) => w === null) || list.every((w, i) => w === loop.list[i])) return null;
  const raw = text.slice(loop.at, loop.end);
  const spelled = loop.list.join(" ");
  const at = raw.indexOf(spelled);
  return at < 0 ? null : raw.slice(0, at) + list.join(" ") + raw.slice(at + spelled.length);
}

/** The one process that prints what `loop` prints; see `readyCommand`. */
function oneProcess(loop: TypedLoop): string | null {
  const item = (w: string | undefined): boolean => w !== undefined && ["$" + loop.name, "${" + loop.name + "}", '"$' + loop.name + '"', '"${' + loop.name + '}"'].includes(w);
  const names = (w: string): boolean => new RegExp("\\$(?:\\{[#!]?)?" + loop.name + "\\b").test(w);
  /** The words of an `echo` with the item cut out, or null when it says more than plain text and the item, or has options. */
  const said = (words: readonly string[]): string[] | null => {
    if (words[0] !== "echo" || words.length < 2 || /^["']?-/.test(words[1])) return null;
    const cut = words.slice(1).map((w) => /^"[^"\\]*"$/.test(w) ? w.slice(1, -1) : w).join(" ").split(new RegExp("\\$(?:" + loop.name + "\\b|\\{" + loop.name + "\\})"));
    return cut.every((part) => /^[A-Za-z0-9_ .,:=()\/-]*$/.test(part)) ? cut : null;
  };
  const statements: TypedWord[][] = [[]];
  for (const w of loop.body) {
    if (w.op && (w.raw === ";" || w.raw === "\n")) statements.push([]);
    else statements[statements.length - 1].push(w);
  }
  const all = statements.filter((s) => s.length > 0);
  const header = all.length === 2 && all[0].every((w) => !w.op) ? said(all[0].map((w) => w.raw)) : null;
  const last = all[all.length - 1];
  if (!last || last.some((w) => w.op && !/^(?:\||&&|\|\|)$/.test(w.raw))) return null;
  const list = loop.list.join(" ");
  const substituted = loop.list.length === 1 && listsOnly(list);
  const globbed = loop.list.every((w) => PLAIN_WORD.test(w.replace(/[*?]/g, "")));
  const variable = loop.list.length === 1 && /^\$[A-Za-z_][A-Za-z0-9_]*$/.test(list);
  if (!substituted && !globbed && !variable && !(last[0].raw === "git" && last[1]?.raw === "merge-base")) return null;
  const raw = last.map((w) => w.raw);
  /** Whether a word always expands to one argument: no operator, no unquoted expansion, glob or brace, no `"$@"`, `"${@}"`
   *  or `"${a[@]}"`. */
  const singleWord = (word: string): boolean => {
    if (word.length === 0) return false;
    let dq = false;
    for (let i = 0; i < word.length; i += 1) {
      const c = word[i];
      if (c === "\\") { if (i + 1 >= word.length) return false; i += 1; continue; }
      if (c === "'" && !dq) {
        const close = word.indexOf("'", i + 1);
        if (close < 0) return false;
        i = close;
        continue;
      }
      if (c === '"') { dq = !dq; continue; }
      if (dq) {
        if (c === "$" && /^\$(?:@|\{[^}]*(?:@|\[\*\]))/.test(word.slice(i))) return false;
        continue;
      }
      if (/[$*?\[{;&|<>()\s]/.test(c)) return false;
    }
    return !dq;
  };
  /** A `grep` of one pattern over the item, as [options, pattern, quiet]; `allowed` its option letters. */
  const grepOf = (words: readonly string[], allowed: RegExp, over: (w: string | undefined) => boolean): [string[], string, string] | null => {
    if (words[0] !== "grep") return null;
    const quiet = words[words.length - 1] === "2>/dev/null" ? " 2>/dev/null" : "";
    const body = quiet ? words.slice(0, -1) : words;
    const options: string[] = [];
    let i = 1;
    for (; i < body.length && body[i].startsWith("-"); i += 1) {
      if (/^-[ABC]$/.test(body[i]) && /^[0-9]+$/.test(body[i + 1] ?? "")) options.push(body[i], body[i += 1]);
      else if (/^-[ABC][0-9]+$/.test(body[i]) || allowed.test(body[i])) options.push(body[i]);
      else return null;
    }
    const pattern = body[i];
    const rest = body.slice(i + 1);
    if (pattern === undefined || !singleWord(pattern) || /^['"]?-/.test(pattern) || names(pattern) || /\$\(/.test(pattern) || !(over(undefined) ? rest.length === 0 : rest.length === 1 && over(rest[0]))) return null;
    return [options, pattern, quiet];
  };
  const has = (options: readonly string[], letter: string): boolean => options.some((o) => /^-[a-zA-Z]+$/.test(o) && o.includes(letter));
  const files = list + (globbed ? "" : " /dev/null");
  // `grep -q P $f && echo $f`
  if (all.length === 1 && raw.length > 4 && raw[raw.length - 3] === "&&" && raw[raw.length - 2] === "echo" && item(raw[raw.length - 1])) {
    const g = grepOf(raw.slice(0, -3), /^-[qEFPiwxasv]+$/, item);
    if (g && has(g[0], "q") && !g[0].some((o) => /^-[ABC]/.test(o))) {
      const options = g[0].map((o) => o.replace("q", "")).filter((o) => o !== "-");
      return ["grep -l", ...options, "-e", g[1], "--", files].join(" ") + g[2];
    }
  }
  // `n=$(grep -c P "$f"); [ "$n" -gt 0 ] && echo "$n $f"`, and `echo "$f $(grep -c P $f)"`
  if (globbed) {
    const counted = all.length === 2 && all[0].length === 1 ? /^([A-Za-z_][A-Za-z0-9_]*)=\$\((grep [^]*)\)$/.exec(all[0][0].raw) : null;
    const shown = all.length === 1 && last.length === 2 && raw[0] === "echo" ? /^"([^"$]*)\$\{?([A-Za-z_][A-Za-z0-9_]*)\}? \$\((grep [^]*)\)"$/.exec(raw[1]) : null;
    const inner = counted?.[2] ?? (shown?.[2] === loop.name && shown[1] === "" ? shown[3] : null);
    const g = inner ? grepOf((typedWords(inner) ?? []).map((w) => w.raw), /^-[cEFPiwxasv]+$/, item) : null;
    if (g && has(g[0], "c") && !g[0].some((o) => /^-[ABC]/.test(o))) {
      const line = ["grep -H", ...g[0], "-e", g[1], "--", files].join(" ") + g[2];
      if (shown) return line;
      if (counted && raw.join(" ") === '[ "$' + counted[1] + '" -gt 0 ] && echo "$' + counted[1] + " $" + loop.name + '"') return line + " | grep -v ':0$'";
    }
  }
  // `git merge-base --is-ancestor $s REV && echo "ok $s" || echo "no $s"`: which of the commits REV holds.
  if (all.length === 1 && raw.slice(0, 3).join(" ") === "git merge-base --is-ancestor" && item(raw[3]) && PLAIN_WORD.test(raw[4] ?? "") && !raw[4].startsWith("-")) {
    const rest = raw.slice(raw[5] === "2>/dev/null" ? 6 : 5);
    const or = rest.indexOf("||");
    const yes = rest[0] === "&&" ? said(rest.slice(1, or < 0 ? undefined : or)) : null;
    const no = or < 0 ? null : said(rest.slice(or + 1));
    const source = substituted ? list.slice(2, -1).trim()
      : loop.list.every((w) => PLAIN_WORD.test(w) || or < 0 && /^\$[A-Za-z_][A-Za-z0-9_]*$/.test(w)) ? "printf '%s\\n' " + list : null;
    if (yes && source && (or < 0 || no)) {
      const print = (parts: readonly string[]): string => "print " + parts.flatMap((p, i) => [...(i > 0 ? ["s"] : []), ...(p ? ['"' + p + '"'] : [])]).join(" ");
      return source + " | sed 's/.*/&^{commit} &/' | git cat-file --batch-check='%(objectname) %(rest)' | awk 'NR==FNR{m[$1];next}{s=$2;if(s==\"missing\"||s==\"ambiguous\"){s=$1;sub(/\\^.*/,\"\",s)}if($1 in m)"
        + print(yes) + (no ? ";else " + print(no) : "") + "}' <(git rev-list " + raw[4] + " --) -";
    }
  }
  if (all.length !== 1 && header === null || raw.includes("&&") || raw.includes("||")) return null;
  // `git show REV:$f`, alone or into a grep.
  const shown = raw[0] === "git" && raw[1] === "show" ? new RegExp("^\"?([A-Za-z0-9_.\\/][A-Za-z0-9_.\\/-]*):\\$\\{?" + loop.name + "\\}?\"?$").exec(raw[2] ?? "") : null;
  if (shown && raw.length === 3 && header && header.length === 2 && substituted && !/[%'|&\\]/.test(header.join(""))) {
    return list.slice(2, -1).trim() + " | sed 's|.*|" + shown[1] + ":& &|' | git cat-file --batch='" + header[0] + "%(rest)" + header[1] + "'";
  }
  // One grep, then what cuts its lines: a head is so many lines a file, a cut leaves room for the file's name.
  const stages: string[][] = [[]];
  for (const w of raw) {
    if (w === "|") stages.push([]);
    else stages[stages.length - 1].push(w);
  }
  let filters = "";
  let kept = false;
  const named = shown ? "$1 FS $2" : "$1";
  for (const stage of stages.splice(shown ? 2 : 1)) {
    const cut = /^cut -c ?1?-([0-9]+)$/.exec(stage.join(" "));
    const head = /^head(?: -n ?| -)([0-9]+)$/.exec(stage.join(" "));
    if (cut) filters += " | cut -c1-" + (Number(cut[1]) + 200);
    else if (head) {
      filters += " | awk -F: 'n[" + named + "]++<" + head[1] + "'";
      kept = true;
    } else return null;
  }
  const g = shown ? substituted && stages.length === 2 && raw[3] === "|" ? grepOf(stages[1], /^-[nEFiwcov]+$/, (w) => w === undefined) : null
    : grepOf(stages[0], /^-[nEFPiwxaocsvHh]+$/, item);
  if (!g || kept && g[0].some((o) => /^-[ABC]/.test(o))) return null;
  // git grep with no path left searches them all, so a path that names nothing stands beside the list.
  if (shown) return ["git grep", ...(has(g[0], "E") || has(g[0], "F") ? [] : ["-G"]), ...g[0], "-e", g[1], shown[1], "--", list, ":/no-such-file"].join(" ") + g[2] + filters;
  if (has(g[0], "c") && !globbed) return null;
  return ["grep", ...g[0], ...(has(g[0], "H") && !has(g[0], "h") ? [] : ["-H"]), "-e", g[1], "--", files].join(" ") + g[2] + filters;
}

/** The process starts a poll's round may hold for each second it sleeps: more is a burst that repeats without end. */
const POLL_STARTS_PER_S = 4;

/** A refused loop: what it starts, spelled with its shape, and the command that does its work in one process, if one is sure. */
interface LoopHit {
  readonly what: string;
  readonly ready: string | null;
}

interface LoopJudgement {
  readonly kind: "advise" | "refuse";
  readonly hit?: LoopHit;
  readonly note?: string;
}

const LOOP_LITERAL_MAX = 300;
const LOOP_SILENT_MAX_DEFAULT = 50;
const MUST_RUN: readonly string[] = ["git commit", "git push", "git checkout", "git merge", "git rebase", "git add"];

function loopBurstRefusal(burst: LoopHit, most: number): string {
  // With no ready command, the paced form leads: the loop as written plus one word. Not for a loop that already sleeps, or xargs.
  const paced = /xargs|loop that sleeps/.test(burst.what) ? ""
    : "Paced, it runs as written: put `sleep 1` inside the loop. ";
  const ready = burst.ready === null ? paced : "READY, your own words: send this in the loop's place, the rest of the call as it was "
    + "(a line of a file names the file):\n" + burst.ready + "\n";
  return "Refused before exec: this call starts " + burst.what + " (hub_cost.loop_burst). " + ready + "A loop like it ran 372 git execs "
    + "in 20 s on the hub (12-08) and starved the owner's window. A loop whose own text bounds it to "
    + most + " items (bounded loop cap) runs as written: `for x in a b c`, `for x in $(ls -t *.log | head -n N)`, "
    + "`for x in $(git log --format=%h | head -n N)`, `... | head -n N | while read -r x`, `$(seq 1 N)`; so does one that "
    + "sleeps at least hub_cost.loop_paced_sleep_s each time round. For the whole set run one process: "
    + "`git rev-list --stdin`, `git cat-file --batch`, `git for-each-ref`, one `git log` over the range, one `jq` over "
    + "many files, or a python script that loops internally; or move it off the hub as a fab job: "
    + "`fab test --repo <checkout> -- <cmd>`.";
}

function loopBurst(host: Host, parsed: ShellRead, command: string, setting: (key: string) => Json): LoopJudgement | null {
  const programs = new Set(LOOP_BURST_PROGRAMS);
  if (programs.size === 0) return null;
  const spawns = (program: string): boolean => programs.has(program) || (programs.has("python") && PYTHON_PROGRAM.test(program));
  const literalMax = LOOP_LITERAL_MAX;
  const silentMax = LOOP_SILENT_MAX_DEFAULT;
  const unboundedRefuse = setting("hub_cost.loop_unbounded_action") === "refuse";
  const pacedS = 1;
  const commands = parsed.commands;
  const bodies = parsed.loop_bodies || [];
  let advice: string | null = null;
  /** The seconds a loop's literal sleeps add up to each time round. */
  const sleeps = (body: (typeof bodies)[number]): number => {
    let slept = 0;
    for (const c of commands.slice(body.first, body.end)) {
      if (c.origin === "remote" || c.program !== "sleep") continue;
      for (const w of c.args) {
        if (!w.dynamic && (w.text === "infinity" || w.text === "inf")) return Infinity;
        const m = w.dynamic ? null : SLEEP.exec(w.text);
        if (m) slept += pyNumber(m[1]) * UNIT[m[2]];
      }
    }
    return slept;
  };
  /** Endless loops with no finite collection (while true, while :, until false, while [ 1 ], until ..., C-style for ((...)))
   *  ALWAYS refuse even when hub_cost.loop_unbounded_action="advise". */
  const isEndless = (body: (typeof bodies)[number]): boolean => {
    if (body.kind === "until") return true;
    if (body.kind === "while") {
      const first = commands[body.first];
      return !(first && first.program === "read");
    }
    if (body.kind === "for" && body.items === null) {
      return /\bfor[ \t]*\(\(/.test(command);
    }
    return false;
  };
  /** How often the loop goes round, its text's own bound; else what leaves it open, spelled. */
  const rounds = (body: (typeof bodies)[number]): number | string => {
    const first = commands[body.first];
    const at: LoopReading = {
      host, command, globstar: globstarNamed(commands), most: literalMax, silentMax, cwds: first ? first.cwds ?? [] : [],
      budget: globMaxEntries(setting),
    };
    if (body.kind === "for") {
      if (body.items === null) return "a `for` loop with no bounded literal list";
      let total = 0;
      for (const w of body.items) {
        const n = forItemCount(at, w);
        if (n === null) return "a `for` over `" + w.text + "`, a list only the shell's expansion knows the length of";
        total += n;
      }
      return total;
    }
    if (body.kind === "xargs") {
      const piped = pipedLines(at, commands, body.first);
      if (piped.lines !== null && (piped.oneWord || xargsByLine(command))) return piped.lines;
      return "`xargs` input (-I, -n <= 4 or -L <= 4 starts a process per item or tiny batch)";
    }
    // A `while read` goes round once per line piped in, when it reads that pipe and nothing else.
    if (body.kind === "while" && first && first.program === "read" && first.redirects.length === 0
      && first.args.every((w) => !w.text.startsWith("-") || w.text === "-r" || w.text === "-ra")) {
      const { lines } = pipedLines(at, commands, body.first);
      if (lines !== null) return lines;
    }
    return "a `" + body.kind + "` loop" + (commands.slice(body.first, body.end).some((c) => c.origin !== "remote" && c.program === "read")
      ? " that reads its input line by line"
      : " with no sleep of hub_cost.loop_paced_sleep_s (" + pyFloatStr(pacedS) + " s) in it");
  };
  const shellLoops = bodies.filter((b) => b.kind !== "xargs");
  for (const [index, body] of bodies.entries()) {
    const hit = commands.slice(body.first, body.end).find((c) => c.origin !== "remote" && spawns(c.program));
    if (!hit || sleeps(body) >= pacedS) continue;
    const own = rounds(body);
    // The refusal stands whatever becomes of its help: a throw here would let the loop run.
    const ready = (): string | null => {
      try {
        return body.kind === "xargs" ? null : readyCommand(command, shellLoops.indexOf(body), shellLoops.length, literalMax);
      } catch {
        return null;
      }
    };
    if (typeof own === "string") {
      const loopHit: LoopHit = { what: "`" + hit.program + "` once per item of " + own, ready: ready() };
      if (isEndless(body) || unboundedRefuse) return { kind: "refuse", hit: loopHit };
      // unbounded loops in advise mode: no note, just continue
      continue;
    }
    // An inner loop closes first, so the loops around this one come after it; one nothing bounds is judged at its own turn.
    let total = own;
    let pace: number | null = null;
    let outerUnbounded = false;
    for (const outer of bodies.slice(index + 1)) {
      if (outer.first > body.first || outer.end < body.end) continue;
      const slept = sleeps(outer);
      if (slept >= pacedS) {
        // A poll holds the rate however often it goes round, unless each round is itself a burst.
        if (total > slept * POLL_STARTS_PER_S) pace = slept;
        break;
      }
      if (isEndless(outer)) {
        return { kind: "refuse", hit: { what: "`" + hit.program + "` inside an endless `" + outer.kind + "` loop", ready: null } };
      }
      const times = rounds(outer);
      if (typeof times === "number") total *= times;
      else {
        outerUnbounded = true;
        break;
      }
    }
    if (pace !== null || total > literalMax) {
      const literal = body.kind === "for" && (body.items ?? []).every((w: ShellReadWord) => !w.dynamic && !w.glob && !w.split);
      const what = "`" + hit.program + "` once per item of " + (body.kind === "xargs" ? "`xargs` input of " : "a `" + body.kind + "` over ")
        + own + (literal ? " literal words" : " items") + (total > own ? " inside other loops, " + total + " in all" : "")
        + (total > literalMax ? ", over the " + literalMax + "-item loop cap"
          : " in a loop that sleeps " + pyFloatStr(pace ?? 0) + " s a round, over " + POLL_STARTS_PER_S + " a second slept");
      return { kind: "refuse", hit: { what, ready: pace === null ? ready() : null } };
    }
    if (!outerUnbounded && total > silentMax) {
      const literal = body.kind === "for" && (body.items ?? []).every((w: ShellReadWord) => !w.dynamic && !w.glob && !w.split);
      const what = "`" + hit.program + "` once per item of " + (body.kind === "xargs" ? "`xargs` input of " : "a `" + body.kind + "` over ")
        + own + (literal ? " literal words" : " items") + (total > own ? " inside other loops, " + total + " in all" : "");
      // counted loops in advise mode: no note, just continue
    }
  }
  for (const c of commands) {
    if (c.origin === "remote") continue;
    if (c.program === "find") {
      const words = c.args.map((w) => w.text);
      for (let i = 0; i < words.length - 1; i++) {
        if (!["-exec", "-execdir", "-ok", "-okdir"].includes(words[i])) continue;
        let end = i + 1;
        while (end < words.length && words[end] !== ";" && words[end] !== "+") end += 1;
        if (end < words.length && words[end] === ";" && end > i + 1) {
          const unwrapped = unwrapExecWords(words.slice(i + 1, end));
          if (unwrapped.length > 0) {
            const prog = unwrapped[0].replace(/^.*\//, "");
            if (spawns(prog)) {
              const loopHit: LoopHit = { what: "`" + prog + "` once per file of `find " + words[i] + " ... ;` (`+` hands it the whole list)", ready: null };
              if (unboundedRefuse) return { kind: "refuse", hit: loopHit };
              // find with spawns in advise mode: no note, just continue
            }
          }
        }
        i = end;
      }
    }
  }
  const inPython = pyLoopBurst(parsed, spawns, silentMax, literalMax, unboundedRefuse, pacedS);
  if (inPython !== null) {
    const loopHit: LoopHit = { what: inPython.what, ready: null };
    if (inPython.hard) return { kind: "refuse", hit: loopHit };
    // python loops in advise mode: no note, just continue
  }
  return null;
}

/** `hub_cost._PYSPY_ATTACH`: py-spy's verbs that attach to a running process. */
const PYSPY_ATTACH: readonly string[] = ["dump", "record", "top"];
const PYSPY_VALUED_LONG: ReadonlySet<string> = new Set(["--output", "--rate", "--duration", "--format"]);
const PYSPY_VALUED_SHORT = "ordf";

/** `hub_cost.pyspy_blocking(commands)`: the first py-spy attach that would pause its target, spelled, else null. Only
 *  literal words decide: a dynamic word that is not a --pid value might be --nonblocking. */
function pyspyBlocking(commands: readonly { program: string; origin: string; args: readonly ShellReadWord[] }[]): string | null {
  for (const c of commands) {
    if (c.program !== "py-spy" || c.origin === "remote") continue;
    const words = c.args;
    const verb = words.find((w) => !w.text.startsWith("-"));
    if (verb === undefined || verb.dynamic || !PYSPY_ATTACH.includes(verb.text)) continue;
    let attach = false;
    let settled = true;
    let i = 0;
    while (i < words.length) {
      const w = words[i];
      if (!w.dynamic && w.text === "--") break;
      if (!w.dynamic && (w.text === "--pid" || w.text === "-p")) {
        attach = true;
        i += 2;
        continue;
      }
      if (w.dynamic) {
        settled = false;
      } else if (w.text.startsWith("--pid=")) {
        attach = true;
      } else if (w.text === "--nonblocking") {
        attach = false;
        settled = false;
        break;
      } else if (PYSPY_VALUED_LONG.has(w.text)) {
        i += 2;
        continue;
      } else if (w.text.startsWith("-") && !w.text.startsWith("--") && w.text.length > 1) {
        const body = w.text.slice(1);
        let consumedNext = false;
        for (let j = 0; j < body.length; j += 1) {
          const ch = body[j];
          if (ch === "p") {
            attach = true;
            if (j === body.length - 1) consumedNext = true;
            break;
          }
          if (PYSPY_VALUED_SHORT.includes(ch)) {
            if (j === body.length - 1) consumedNext = true;
            break;
          }
        }
        i += consumedNext ? 2 : 1;
        continue;
      }
      i += 1;
    }
    if (attach && settled) return ["py-spy", ...words.map((w) => w.text)].join(" ");
  }
  return null;
}

interface PtraceHit {
  readonly command: string;
  readonly unit: string;
  readonly pid: number;
}

interface PtraceTarget {
  readonly command: string;
  readonly pids: readonly number[];
}

interface PtraceCommand {
  readonly program: string;
  readonly origin: string;
  readonly args: readonly ShellReadWord[];
  readonly stdin_body?: readonly [string, boolean] | null;
}

const STRACE_VALUED_SHORT = "abeEIlOoPsSuUX";
const STRACE_ATTACH_LONG: ReadonlySet<string> = new Set(["--attach"]);
const STRACE_VALUED_LONG: ReadonlySet<string> = new Set([
  "--output", "--trace", "--trace-fds", "--trace-path", "--string-limit", "--sort-by", "--user", "--env",
  "--interruptible", "--columns", "--signal", "--abbrev", "--verbose", "--raw", "--read", "--write", "--fault",
  "--inject", "--delay", "--tamper", "--status", "--argv0", "--stack-trace-frame-limit", "--decode-fds", "--decode-pids",
  "--syscall-limit", "--detach-on", "--quiet", "--kvm", "--namespace", "--const-print-style",
  "--summary-syscall-overhead", "--summary-sort-by", "--summary-columns",
]);

const LTRACE_VALUED_SHORT = "aABDeFlnosuwx";
const LTRACE_ATTACH_LONG: ReadonlySet<string> = new Set();
const LTRACE_VALUED_LONG: ReadonlySet<string> = new Set([
  "--align", "--config", "--debug", "--indent", "--library", "--output", "--where", "--filter", "--user", "--string-length",
]);

const PERF_GLOBAL_VALUED: ReadonlySet<string> = new Set(["--debugfs-dir", "--exec-path", "--buildid-dir"]);
const PERF_TRACE_VALUED_SHORT = "eoFGuCmDi";
const PERF_TRACE_ATTACH_LONG: ReadonlySet<string> = new Set(["--pid", "--tid"]);
const PERF_TRACE_VALUED_LONG: ReadonlySet<string> = new Set([
  "--event", "--output", "--uid", "--cpu", "--mmap-pages", "--delay", "--duration", "--call-graph", "--max-stack",
  "--min-stack", "--max-events", "--proc-map-timeout", "--cgroup", "--filter-pids", "--filter", "--expr", "--input",
  "--pf", "--pfm-events", "--summary-mode",
]);

const GDB_PID_FLAGS: ReadonlySet<string> = new Set(["-p", "--pid", "-pid", "--pi", "-pi"]);
const GDB_EVAL_FLAGS: ReadonlySet<string> = new Set([
  "-ex", "--eval-command", "-eval-command", "-iex", "--init-eval-command", "-init-eval-command",
]);
const GDB_VALUED_FLAGS: ReadonlySet<string> = new Set([
  "-c", "--core", "-core", "-d", "--directory", "-directory", "-e", "--exec", "-exec",
  "-s", "--symbols", "-symbols", "-se", "-x", "--command", "-command", "-ix", "--init-command", "-init-command",
  "-cd", "-b", "-l", "-tty", "--tty", "-i", "--interpreter", "-interpreter", "-data-directory", "--data-directory",
]);

function parsePidList(raw: string): number[] {
  const out: number[] = [];
  for (const part of raw.split(",")) {
    if (/^[1-9][0-9]*$/.test(part)) {
      const n = Number(part);
      if (Number.isSafeInteger(n) && n > 0) out.push(n);
    }
  }
  return out;
}

function isAttachLong(flag: string, attachLong: ReadonlySet<string>): boolean {
  if (attachLong.has(flag)) return true;
  if (flag.length < 4 || !flag.startsWith("--")) return false;
  for (const name of attachLong) {
    if (name.startsWith(flag)) return true;
  }
  return false;
}

/** Parse PIDs attached via short/long options ahead of any launched command (`--` or first positional stops). */
function scanAttachOptions(
  words: readonly ShellReadWord[],
  start: number,
  pidChars: string,
  valuedShort: string,
  valuedLong: ReadonlySet<string>,
  attachLong: ReadonlySet<string>,
): number[] {
  const pids: number[] = [];
  let i = start;
  while (i < words.length) {
    const w = words[i];
    if (w.dynamic) {
      i += 1;
      continue;
    }
    const t = w.text;
    if (t === "--" || !t.startsWith("-") || t === "-") break;
    if (t.startsWith("--")) {
      const eq = t.indexOf("=");
      if (eq !== -1) {
        const flag = t.slice(0, eq);
        if (isAttachLong(flag, attachLong)) pids.push(...parsePidList(t.slice(eq + 1)));
        i += 1;
      } else if (isAttachLong(t, attachLong)) {
        if (i + 1 < words.length && !words[i + 1].dynamic) pids.push(...parsePidList(words[i + 1].text));
        i += 2;
      } else if (valuedLong.has(t)) {
        i += 2;
      } else {
        i += 1;
      }
      continue;
    }
    const body = t.slice(1);
    let consumedNext = false;
    for (let j = 0; j < body.length; j += 1) {
      const ch = body[j];
      const rest = body.slice(j + 1);
      if (pidChars.includes(ch)) {
        if (rest.length > 0) {
          pids.push(...parsePidList(rest));
        } else if (i + 1 < words.length) {
          if (!words[i + 1].dynamic) pids.push(...parsePidList(words[i + 1].text));
          consumedNext = true;
        }
        break;
      }
      if (valuedShort.includes(ch)) {
        if (rest.length === 0) consumedNext = true;
        break;
      }
    }
    i += consumedNext ? 2 : 1;
  }
  return pids;
}

function extractGdbEvalPids(script: string): number[] {
  const out: number[] = [];
  const re = /(?:^|[\s;'"(])att(?:a(?:c(?:h)?)?)?\s+([1-9][0-9]*)\b/gi;
  let m: RegExpExecArray | null = re.exec(script);
  while (m !== null) {
    out.push(...parsePidList(m[1]));
    m = re.exec(script);
  }
  return out;
}

/** Parse PIDs attached by `gdb`: `-p`/`--pid`/`-pid`, `-ex 'attach <pid>'`, heredoc/stdin `attach <pid>`, positional `attach <pid>` or `<bin> <pid>`. */
function gdbAttachPids(words: readonly ShellReadWord[], stdinBody?: readonly [string, boolean] | null): number[] {
  const pids: number[] = [];
  const positionals: string[] = [];
  let afterDoubleDash = false;
  let sawArgsFlag = false;
  let i = 0;
  while (i < words.length) {
    const w = words[i];
    if (w.dynamic) {
      i += 1;
      continue;
    }
    const t = w.text;
    if (afterDoubleDash) {
      positionals.push(t);
      i += 1;
      continue;
    }
    if (t === "--") {
      afterDoubleDash = true;
      i += 1;
      continue;
    }
    if (t === "--args" || t === "-args") {
      sawArgsFlag = true;
      break;
    }
    const eq = t.indexOf("=");
    if (eq !== -1 && t.startsWith("-")) {
      const flag = t.slice(0, eq);
      const val = t.slice(eq + 1);
      if (GDB_PID_FLAGS.has(flag)) pids.push(...parsePidList(val));
      else if (GDB_EVAL_FLAGS.has(flag)) pids.push(...extractGdbEvalPids(val));
      i += 1;
      continue;
    }
    if (GDB_PID_FLAGS.has(t)) {
      if (i + 1 < words.length && !words[i + 1].dynamic) pids.push(...parsePidList(words[i + 1].text));
      i += 2;
      continue;
    }
    if (t.startsWith("-p") && t.length > 2 && /^[1-9][0-9]*$/.test(t.slice(2))) {
      pids.push(...parsePidList(t.slice(2)));
      i += 1;
      continue;
    }
    if (GDB_EVAL_FLAGS.has(t)) {
      if (i + 1 < words.length && !words[i + 1].dynamic) pids.push(...extractGdbEvalPids(words[i + 1].text));
      i += 2;
      continue;
    }
    if (GDB_VALUED_FLAGS.has(t)) {
      i += 2;
      continue;
    }
    if (t.startsWith("-")) {
      i += 1;
      continue;
    }
    positionals.push(t);
    i += 1;
  }
  if (!sawArgsFlag && positionals.length >= 2 && /^[1-9][0-9]*$/.test(positionals[1])) {
    pids.push(...parsePidList(positionals[1]));
  }
  if (stdinBody && typeof stdinBody[0] === "string") {
    pids.push(...extractGdbEvalPids(stdinBody[0]));
  }
  return pids;
}

/** Parse PIDs/TIDs attached by `perf trace` (`-p`/`--pid`/`-t`/`--tid`); other `perf` subcommands (`record`, `stat`, ...) return []. */
function perfTraceAttachPids(words: readonly ShellReadWord[]): number[] {
  let i = 0;
  while (i < words.length) {
    const w = words[i];
    if (w.dynamic) return [];
    const t = w.text;
    if (!t.startsWith("-")) break;
    if (t.includes("=")) {
      i += 1;
    } else if (PERF_GLOBAL_VALUED.has(t)) {
      i += 2;
    } else {
      i += 1;
    }
  }
  if (i >= words.length || words[i].dynamic || words[i].text !== "trace") return [];
  return scanAttachOptions(words, i + 1, "pt", PERF_TRACE_VALUED_SHORT, PERF_TRACE_VALUED_LONG, PERF_TRACE_ATTACH_LONG);
}

/** Collect local ptrace/attach commands that explicitly parse at least one target PID/TID. */
function ptraceTargets(commands: readonly PtraceCommand[]): PtraceTarget[] {
  const targets: PtraceTarget[] = [];
  for (const c of commands) {
    if (c.origin === "remote") continue;
    let pids: number[] = [];
    if (c.program === "strace") {
      pids = scanAttachOptions(c.args, 0, "p", STRACE_VALUED_SHORT, STRACE_VALUED_LONG, STRACE_ATTACH_LONG);
    } else if (c.program === "ltrace") {
      pids = scanAttachOptions(c.args, 0, "p", LTRACE_VALUED_SHORT, LTRACE_VALUED_LONG, LTRACE_ATTACH_LONG);
    } else if (c.program === "gdb") {
      pids = gdbAttachPids(c.args, c.stdin_body);
    } else if (c.program === "perf") {
      pids = perfTraceAttachPids(c.args);
    } else {
      continue;
    }
    if (pids.length > 0) {
      targets.push({ command: [c.program, ...c.args.map((w) => w.text)].join(" "), pids });
    }
  }
  return targets;
}

function matchPtraceProtected(
  targets: readonly PtraceTarget[],
  protectedUnits: readonly string[],
  lookupUnitPids: (units: readonly string[]) => { readonly [unit: string]: number },
  lookupReleaseDaemons: (pids: readonly number[]) => { readonly [pid: string]: string },
): PtraceHit | null {
  if (targets.length === 0 || protectedUnits.length === 0) return null;
  const pids: number[] = [];
  for (const target of targets) for (const pid of target.pids) pids.push(pid);
  const daemons = lookupReleaseDaemons(pids);
  if (daemons && typeof daemons === "object") {
    for (const target of targets) {
      for (const pid of target.pids) {
        const unit = daemons[String(pid)];
        if (typeof unit === "string" && unit.length > 0) return { command: target.command, unit, pid };
      }
    }
  }
  const resolved = lookupUnitPids(protectedUnits);
  const pidToUnit: Map<number, string> = new Map();
  if (resolved && typeof resolved === "object") {
    for (const u of protectedUnits) {
      const direct = resolved[u];
      if (typeof direct === "number" && Number.isInteger(direct) && direct > 0 && !pidToUnit.has(direct)) {
        pidToUnit.set(direct, u);
      }
      const withSvc = u.endsWith(".service") ? u : u + ".service";
      const svcPid = resolved[withSvc];
      if (typeof svcPid === "number" && Number.isInteger(svcPid) && svcPid > 0 && !pidToUnit.has(svcPid)) {
        pidToUnit.set(svcPid, withSvc);
      }
    }
    for (const entry of Object.entries(resolved)) {
      const unit = entry[0];
      const pid = entry[1];
      if (typeof pid === "number" && Number.isInteger(pid) && pid > 0 && !pidToUnit.has(pid)) {
        pidToUnit.set(pid, unit);
      }
    }
  }
  for (const target of targets) {
    for (const pid of target.pids) {
      const unit = pidToUnit.get(pid);
      if (unit !== undefined) return { command: target.command, unit, pid };
    }
  }
  return null;
}

function ptraceRefusal(hit: PtraceHit): string {
  return "Refused before exec: `" + hit.command + "` attaches ptrace to protected core fleet unit "
    + hit.unit + " (pid " + hit.pid + "), which stops its event loop for the duration of the trace "
    + "(incident 2cc1519b). Use `py-spy --nonblocking` or `perf record -F <low> -p "
    + hit.pid + "` instead (hub_cost.ptrace_protected_units).";
}

function firstWordOf(text: string): string {
  const sp = text.indexOf(" ");
  return sp >= 0 ? text.slice(0, sp) : text;
}

function getLeadIndex(leads: readonly string[], memo: ReadMemo): Map<string, string[]> {
  let idx = memo.leadIndex.get(leads);
  if (!idx) {
    idx = new Map();
    for (const lead of leads) {
      if (!lead) continue;
      const head = firstWordOf(lead);
      let bucket = idx.get(head);
      if (!bucket) {
        bucket = [];
        idx.set(head, bucket);
      }
      bucket.push(lead);
    }
    memo.leadIndex.set(leads, idx);
  }
  return idx;
}

function opensAnyHead(headWord: string, leads: readonly string[], memo?: ReadMemo): boolean {
  if (!memo) return true;
  return getLeadIndex(leads, memo).has(firstWordOf(headWord));
}

function opensAny(text: string, leads: readonly string[], memo?: ReadMemo): boolean {
  return openedLead(text, leads, memo) !== null;
}

/** `opensAny`'s match naming the lead that fired — the start-table cell's key — or null. */
function openedLead(text: string, leads: readonly string[], memo?: ReadMemo): string | null {
  let candidates: readonly string[] = leads;
  if (memo) {
    const bucket = getLeadIndex(leads, memo).get(firstWordOf(text));
    if (!bucket) return null;
    candidates = bucket;
  }
  for (const lead of candidates) {
    if (lead && text.startsWith(lead) && (text.length === lead.length || text.charCodeAt(lead.length) === 32)) return lead;
  }
  return null;
}


/** Python `str(float(x))` for positive finite floats like `scope_wait_s` (`5` -> `"5.0"`). */
function pyFloatStr(value: number): string {
  if (!Number.isFinite(value)) return String(value);
  return Number.isInteger(value) ? value.toFixed(1) : String(value);
}

const OOM_SCORE_ADJ_TOOL = 900;

function trapOn(sig: string, body: string): string {
  return "trap " + shQuote(body) + " " + sig + "; ";
}

function termTrap(boundS: number, key: string, slackS: number): string {
  const elapsed = "__fleet_n=${EPOCHREALTIME/[.,]/}; __fleet_z=${__fleet_t0/[.,]/}; "
    + "__fleet_e=$(( (${__fleet_n:-0} - ${__fleet_z:-0}) / 1000000 )); ";
  const plain = "[ -s \"$__fleet_f.stop\" ] || { __fleet_x=; "
    + "if command -v signal-who >/dev/null 2>&1; then __fleet_x=$(signal-who --pid $$ --signal SIGTERM --wait-ms 250 "
    + "--tail 1 2>/dev/null | sed -n 's/.* sender=\\([^ ]*\\).*/\\1/p' | tail -n 1); fi; "
    + "echo \"fleet: read what the call printed, then run it once more (long work: "
    + "fab test --repo . -- CMD). A SIGTERM from ${__fleet_x:-an unknown sender} stopped it after ${__fleet_e}s, "
    + "not its own bound\" >&2; }; ";
  if (boundS > 0) {
    const floor = Math.max(0, boundS - slackS);
    const escapedKey = key.replace(/([\\"$`])/g, "\\$1");
    const said = "echo \"fleet: this call reached its bound (" + escapedKey + "=" + boundS
      + "s) after ${__fleet_e}s; " + (key === "hub_cost.walk_wall_s" ? "name a smaller folder, or run the read on a node"
        : "a wait that must run longer declares its own sleep in the loop, re-arms in under that, or uses a persistent Monitor") + "\" >&2; ";
    return trapOn("TERM", elapsed + "if (( __fleet_e >= " + floor + " )); then " + said + "else " + plain + "fi; exit 143");
  }
  return trapOn("TERM", elapsed + plain + "exit 143");
}

function holdsSelfWait(commands: readonly ShellCommand[]): boolean {
  return commands.some((c) => {
    if (c.origin === "remote") return false;
    const w = c.words;
    if (w.length === 0 || w[0].dynamic) return false;
    const a = w.slice(1).map((x) => x.text);
    if (w[0].text === "fab") {
      return (a[0] === "job" && a[1] === "wait") || (a[0] === "test" && !a.includes("--detach"));
    }
    return w[0].text === "fleet" && a[0] === "chat" && a[1] === "wait";
  });
}

function nativeTrapPlan(
  toolUseId: string | null,
  loop: boolean,
  declared: number,
  trapEnv: { readonly state_root: string | null; readonly cgroup_root: string; readonly self_cgroup: string },
  setting: (key: string) => Json,
  walk = false,
  holdsWait = false,
  scopeOnly = false,
): TrapPlan | null {
  if (!toolUseId || !trapEnv.state_root) return null;
  const folder = trapEnv.state_root.replace(/\/+$/, "") + "/.state/hub-cost";
  const path = folder + "/" + toolUseId;
  if (!SAFE_PATH.test(path)) return null;
  const cg = SAFE_PATH.test(trapEnv.cgroup_root) ? trapEnv.cgroup_root : "/sys/fs/cgroup";
  const me = SAFE_PATH.test(trapEnv.self_cgroup) ? trapEnv.self_cgroup : "/proc/self/cgroup";
  const oom = "echo " + OOM_SCORE_ADJ_TOOL + " >/proc/$$/oom_score_adj 2>/dev/null; ";
  const slices = SCOPE_SLICES.filter((s) => SLICE_WORD.test(s));
  const tickCand = folder + "/.tick";
  const tick = SAFE_PATH.test(tickCand) ? tickCand : null;
  let adopt = "";
  let boundS = 0;
  let boundKey = "";
  if (slices.length > 0 && Boolean(setting("hub_cost.scope"))) {
    const wait = SCOPE_WAIT_S;
    const waitStr = pyFloatStr(wait);
    const poll = 0.005;
    const nonce = crc32Utf8(toolUseId) & 0xfffffff;
    const pause = tick ? "[ -p " + tick + " ] && read -t " + poll + " <>" + tick + ";" : ":;";
    const callMax = scopeOnly ? 0 : 86400;
    const loopMax = LOOP_MAX_S;
    const bounds = loop ? [callMax, loopMax] : [callMax];
    const pos = bounds.filter((b) => b > 0);
    boundS = pos.length > 0 ? Math.min(...pos) : 0;
    const loopBound = loop && boundS > 0 && boundS === bounds[bounds.length - 1];
    boundKey = loopBound ? "the 1800s loop bound" : "the 86400s call bound";
    if (loopBound && declared > boundS) {
      const asked = !Number.isFinite(declared) ? callMax : Math.ceil(declared);
      boundS = callMax > 0 ? Math.min(asked, callMax) : asked;
      boundKey = boundS === asked ? "the declared sleep of the loop" : "the 86400s call bound";
    }
    const walkWall = walk && !holdsWait ? WALK_WALL_S : 0;
    if (walkWall > 0 && !(boundS > 0 && boundS <= walkWall)) {
      boundS = walkWall;
      boundKey = "hub_cost.walk_wall_s";
    }
    const props: string[] = ["PIDs au 1 $$", "Slice s $__fleet_s", "CollectMode s inactive-or-failed"];
    if (boundS > 0) props.push("RuntimeMaxUSec t " + (boundS * 1000000));
    const cores = scopeOnly ? 0 : SCOPE_CPU_CORES;
    if (cores > 0) {
      props.push("CPUQuotaPerSecUSec t " + Math.max(1000, Math.trunc(cores * 1000000)));
      const periodMs = SCOPE_CPU_PERIOD_MS;
      if (periodMs > 0) props.push("CPUQuotaPeriodUSec t " + (periodMs * 1000));
    }
    const highMb = scopeOnly ? 0 : Math.trunc(Number(setting("box_weight.tool_memory_high_mb")));
    if (highMb > 0) props.push("MemoryHigh t " + (highMb * 1048576));
    const tasksMax = scopeOnly ? 0 : SCOPE_TASKS_MAX;
    if (tasksMax > 0) props.push("TasksMax t " + tasksMax);
    const ioWeight = scopeOnly ? 0 : TOOL_IO_WEIGHT;
    if (ioWeight > 0) props.push("IOWeight t " + ioWeight);
    const propsStr = props.length + " " + props.join(" ");   // every word is [A-Za-z0-9_.:-] once expanded: no quoting
    const seat = SCOPE_SEAT_SLICE
      ? "__fleet_s=; __fleet_n=${FLEET_CHAT_NAME-}; case $__fleet_n in ''|.|..|*[!A-Za-z0-9._-]*) ;; *) "
        + "(( ${#__fleet_n} <= 64 )) && __fleet_s=agents-${__fleet_n//[!A-Za-z0-9_]/_}.slice;; esac;"
      : "__fleet_s=;";
    const slicePat = slices.map((s) => (s.endsWith(".slice") ? s : s + ".slice")).join("|");
    const iters = Math.max(1, Math.trunc(wait / poll));
    const got = "[ \"${__fleet_c##*/}\" = \"$__fleet_u\" ]";
    const look = "read -r __fleet_c <" + me + "; __fleet_c=${__fleet_c#0::}; " + got + " && break; " + pause;
    let ask = "";
    const fifo = folder + "/.adopt";
    if (SAFE_PATH.test(fifo)) {
      const tries = Math.max(1, Math.trunc(SCOPE_ADOPT_WAIT_S / poll));
      ask = "{ [ -p " + fifo + " ] && { if read -t 0 -u 3; then " + pause + " fi; ! read -t 0 -u 3 && "
        + "echo \"" + toolUseId + " $__fleet_u $__fleet_p\" >&3; } 3<>" + fifo + "; } 2>/dev/null && "
        + "{ for ((__fleet_i=0; __fleet_i<" + tries + "; __fleet_i++)); do " + look + " done; "
        + "read -r __fleet_c <" + me + "; __fleet_c=${__fleet_c#0::}; }; ";
    }
    adopt = "case ${__fleet_c##*/} in fleet-call-*) ;; *) __fleet_s=${__fleet_c%/*}; __fleet_s=${__fleet_s##*/}; "
      + "case $__fleet_s in " + slicePat + ") ;; *) " + seat + " esac; "
      + "if [ -n \"$__fleet_s\" ]; then __fleet_u=fleet-call-$$-" + nonce + ".scope; __fleet_p=\"" + propsStr + "\"; " + ask
      + got + " || { __fleet_b=$(LC_ALL=C busctl --user --timeout=" + waitStr + " call "
      + "org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager StartTransientUnit "
      + "'ssa(sv)a(sa(sv))' $__fleet_u fail $__fleet_p 0 2>&1); __fleet_r=$?; __fleet_w=; "
      + "case \"$__fleet_r:$__fleet_b\" in 0:*|*:*\"already loaded\"*|*:*\"already exists\"*|*:*UnitExists*) "
      + "__fleet_w=1; for ((__fleet_i=0; __fleet_i<" + iters + "; __fleet_i++)); do " + look + " done;; esac; "
      + "read -r __fleet_c <" + me + "; __fleet_c=${__fleet_c#0::}; }; "
      + got + " || { if [ -n \"$__fleet_w\" ]; then "
      + "__fleet_d=\"the user manager did not place it in $__fleet_s within " + waitStr + "s\"; "
      + "else __fleet_b=${__fleet_b//$'\\r'/}; __fleet_b=${__fleet_b//$'\\n'/ }; __fleet_b=${__fleet_b:0:200}; "
      + "__fleet_d=\"busctl StartTransientUnit for $__fleet_s failed, exit $__fleet_r${__fleet_b:+: $__fleet_b}\"; fi; "
      + "echo \"fleet: this call runs in no scope of its own ($__fleet_d), so no per-call CPU quota "
      + "bounds it\" >&2; }; fi;; esac; ";
  }
  const usage = (tag: string): string =>
    "while read -r __fleet_k __fleet_v; do [ \"$__fleet_k\" = usage_usec ] && echo \"" + tag + " $__fleet_v\"; done "
    + "2>/dev/null <" + cg + "$__fleet_c/cpu.stat";
  // The call's own two limits say nothing when they bite. The scope is gone by PostToolUse, so its events are read here, from inside.
  const hit = (file: string, event: string, said: string): string =>
    "[ -r " + cg + "$__fleet_c/" + file + " ] && while read -r __fleet_k __fleet_v; do [ \"$__fleet_k\" = " + event + " ] && (( __fleet_v )) && echo \"fleet: "
    + said + "\" >&2; done <" + cg + "$__fleet_c/" + file + "; ";
  const limits = scopeOnly
    ? "case ${__fleet_c##*/} in fleet-call-*) " + hit("memory.events", "oom_kill", "the computer ended $__fleet_v program(s) of this command, and only of this one: one command may not "
      + "hold more memory here (fab init-local says what stands). Run it in smaller parts, or with fewer workers") + ";; esac; "
    : "case ${__fleet_c##*/} in fleet-call-*) "
    + hit("memory.events", "high", "MemoryHigh events for this call: $__fleet_v (box_weight.tool_memory_high_mb)")
    + hit("pids.events", "max", "this call reached its task bound (TasksMax=" + SCOPE_TASKS_MAX + ") $__fleet_v times: a new process or thread was refused. Run it with fewer workers, or on a build machine: fab test -- CMD (a browser: fab test --require browser=chromium_headless_shell-1217 -- CMD)")
    + ";; esac; ";
  const exitBody = "{ times; echo \"$__fleet_t0 $EPOCHREALTIME\"; " + usage("u") + "; } 2>/dev/null >>\"$__fleet_f\"; " + limits
    + "[ -s \"$__fleet_f.stop\" ] && cat \"$__fleet_f.stop\" >&2";
  const slackS = 5;
  // A walk of unproven size: behind every other call for the disk and the cores, a few at a time on the whole machine (the
  // lock goes with the last process that holds it), and never without the scope its stops are set on.
  const WALK_MAX_AT_ONCE = 2;
  const slots = walk ? WALK_MAX_AT_ONCE : 0;
  const queued = !walk ? "" : "__fleet_w=; for ((__fleet_i=1; __fleet_i<=" + slots + "; __fleet_i++)); do exec {__fleet_l}>" + folder
    + "/.walk.$__fleet_i; flock -n $__fleet_l && { __fleet_w=1; break; }; exec {__fleet_l}>&-; done; [ -n \"$__fleet_w\" ] || { "
    + "echo \"[fleet] not started: " + slots + " walks of unproven size already run on this machine. "
    + "Try again when one has ended, or name a smaller folder.\" >&2; exit 75; }; "
    + "ionice -c 3 -p $$ 2>/dev/null; renice -n 10 -p $$ >/dev/null 2>&1; ";
  const held = !walk ? "" : "case ${__fleet_c##*/} in fleet-call-*) ;; *) echo \"[fleet] not started: a walk of unproven size runs only in a "
    + "scope that can stop it, and this call got none. Name a smaller folder.\" >&2; exit 75;; esac; ";
  const body = "__fleet_t0=$EPOCHREALTIME; __fleet_f=" + path + "; read -r __fleet_c <" + me + " 2>/dev/null; "
    + "__fleet_c=${__fleet_c#0::}; " + queued + oom + adopt + held + "{ echo \"c $__fleet_c\"; " + usage("s") + "; } >\"$__fleet_f\" 2>/dev/null; "
    + trapOn("EXIT", exitBody) + termTrap(boundS, boundKey, slackS);
  const script = folder + "/scripts/" + toolUseId + ".sh";
  const text = "if [ -d " + shQuote(folder) + " ]; then " + body + (walk ? "else exit 75; " : "") + "fi\neval \"$1\"\n\n";
  return { path, folder, script, text, prefix: "bash " + shQuote(script) + " " };
}

interface BookConf {
  readonly heavy_cpu_s: number;
  readonly background_wall_s: number;
  readonly rate_cores: number;
  readonly min_runs: number;
  readonly share: number;
  readonly stale_s: number;
  readonly family_min: number;
}

function cpuHeavy(cpu: number, wall: number, conf: BookConf, rate: number): boolean {
  if (wall >= conf.background_wall_s) return rate >= conf.rate_cores;
  return cpu >= conf.heavy_cpu_s;
}

/** Dear in most of its runs, or on its average price, and in either case dear more than once (hub_cost.min_runs): one dear
 *  run says what that call asked, not what the command costs (`cv show` of one long session, 318 s, closed it for every
 *  seat). A refused command never runs to lower its price, so dear runs wear out evenly over STALE_S (7 d). */
function cellHeavy(cell: readonly number[], conf: BookConf, now: number): boolean {
  const worn = conf.stale_s > 0 ? Math.max(0, now - cell[T_H]) / conf.stale_s : 0;
  const dear = cell[H_IDX] * Math.max(0, 1 - worn);
  return dear >= conf.min_runs && (cell[H_IDX] >= conf.share * cell[N_H]
    || cpuHeavy(cell[E_H], cell[E_W], conf, cell[E_R]));
}

function cellCleared(
  cell: readonly number[],
  credit: number,
  stamp: number,
  now: number,
  conf: BookConf,
): readonly number[] | null {
  if ((cell[credit] > 0 || (credit === H_IDX && cpuHeavy(cell[E_H], cell[E_W], conf, cell[E_R])))
    && now - cell[stamp] > conf.stale_s) {
    return null;
  }
  return cell;
}

function judgedBucket(
  buckets: { readonly [k: string]: readonly number[] } | undefined,
  b: number,
  where: string | null,
  nIdx: number,
  credit: number,
  stamp: number,
  now: number,
  conf: BookConf,
  nodePrefix: string,
): readonly [readonly number[] | null, boolean] {
  if (!buckets) return [null, false];
  if (where) {
    const repoCell = buckets[nodePrefix + "r:" + where];
    if (repoCell && repoCell.length >= 12 && repoCell[nIdx] > 0) {
      return [cellCleared(repoCell, credit, stamp, now, conf), true];
    }
  }
  const exact = buckets[nodePrefix + String(b)];
  if (exact && exact.length >= 12 && exact[nIdx] > 0) {
    return [cellCleared(exact, credit, stamp, now, conf), true];
  }
  let bestB = -Infinity;
  let bestCell: readonly number[] | null = null;
  for (const k of Object.keys(buckets)) {
    if (!k.startsWith(nodePrefix)) continue;
    const rest = k.slice(nodePrefix.length);
    if (!/^-?[0-9]+$/.test(rest)) continue;
    const kb = Number(rest);
    if (kb < b && kb > bestB) {
      const c = buckets[k];
      if (c && c.length >= 12 && c[nIdx] > 0) {
        bestB = kb;
        bestCell = c;
      }
    }
  }
  if (!bestCell) return [null, false];
  return [cellCleared(bestCell, credit, stamp, now, conf), true];
}

/** Whether a script the priced shape names was written after its last dear run: that price is an older text's, kept under
 *  the same name, and says nothing about the text that is there now. */
function scriptRewritten(host: Host, found: readonly KeyedCommand[], hit: HeavyHit, cwd: string | null): boolean {
  if (hit.why !== "measured") return false;
  const members = new Set(hit.key[0].split(CALL).flatMap((one) => one.split(PIPE)));
  const home = host.fact("env", "HOME");
  return found.some((entry) => {
    if (!members.has(entry.shape[0] as string) || entry.words.length === 0) return false;
    const program = entry.words[0].text.split("/").pop() || "";
    if (!PYTHON_PROGRAM.test(program) && !INTERPRETERS.has(program) && !SHELLS.has(program)) return false;
    const at = entry.words.findIndex((w: ShellReadWord, i: number) => i > 0 && (!w.text.startsWith("-") || w.text === "-c" || w.text === "-m" || w.text === "-e"));
    if (at < 0 || entry.words[at].dynamic || entry.words[at].text.startsWith("-")) return false;
    const path = expandUserPath(entry.words[at].text, entry.cwd || cwd, home);
    if (path === null || path.includes("\u0000")) return false;
    const st = host.fact("path.stat", { path, follow: true });
    return st.kind === "file" && st.mtime_ns !== null && st.mtime_ns / 1e9 > hit.cell[T_H];
  });
}

const PA_SELF_BOUND_EPOCH_S = 1798203500;

/** `pa_nav --action grep` is the one bounded spelling; every other action runs unbounded. */
function paNavActionIsGrep(args: readonly KeyedWord[]): boolean {
  for (let i = 0; i < args.length; i++) {
    const w = args[i];
    if (w.dynamic || w.split || w.glob) continue;
    if (w.text === "--action") {
      const v = args[i + 1];
      if (v !== undefined && !v.dynamic && !v.split && !v.glob && v.text === "grep") return true;
    } else if (w.text === "--action=grep") {
      return true;
    }
  }
  return false;
}

/** Whether `entry` invokes the self-bounded `pa grep` or `pa pa_nav --action grep` search spelling. */
function isPaSearchCommand(entry: KeyedCommand): boolean {
  if (entry.program !== PA_HOST || entry.words.length < 3) return false;
  const words = entry.words;
  if (words[0].dynamic || words[1].dynamic || words[1].text !== "pa") return false;
  const verb = words[2];
  if (verb.dynamic || verb.glob || verb.split) return false;
  return verb.text === "grep" || (verb.text === "pa_nav" && paNavActionIsGrep(words.slice(3)));
}

/** Whether `words` spells a `--path` or `--root` flag at all (even with a dynamic value). */
function paHasDirFlag(words: readonly KeyedWord[]): boolean {
  return words.some((w) => !w.dynamic && !w.split && !w.glob && (
    PA_DIR_FLAGS.has(w.text) || w.text.startsWith("--path=") || w.text.startsWith("--root=")
  ));
}

/** Folders a `pa` search command targets, resolved against `base` (null when unread). */
function paSearchDirs(words: readonly KeyedWord[], base: string | null, home: string | null): string[] {
  const dirs: string[] = [];
  for (const t of paDirs(words)) {
    if (base === null && !t.startsWith("/") && !t.startsWith("~")) continue;
    const p = expandUserPath(t, base, home);
    if (p !== null && !p.includes("\u0000")) dirs.push(p);
  }
  if (dirs.length === 0 && !paHasDirFlag(words) && base !== null) dirs.push(base);
  return dirs;
}

function paSearchOutsideVerdict(
  host: Host,
  entry: KeyedCommand,
  base: string | null,
  lookupTree: (dir: string | null) => { readonly root: string | null; readonly files: number; readonly repo: string | null },
  setting: (key: string) => Json,
): Verdict | null {
  const reason = paSearchOutsideRefusal(host, entry, base, lookupTree, setting);
  return reason === null ? null : { kind: "refuse", reason, cell: "pa_search." + entry.shape[0] };
}

function paSearchOutsideRefusal(
  host: Host,
  entry: KeyedCommand,
  base: string | null,
  lookupTree: (dir: string | null) => { readonly root: string | null; readonly files: number; readonly repo: string | null },
  setting: (key: string) => Json,
): string | null {
  if (!isPaSearchCommand(entry) || wantsHelp(entry.words.slice(1))) return null;
  const home = stringOrNull(host.fact("env", "HOME"));
  const dirs = paSearchDirs(entry.words, base, home);
  if (dirs.length === 0) return null;
  let protectedRoots: readonly string[];
  try {
    protectedRoots = protectedRootsOf(host);
  } catch (raised) {
    if (raised !== SCAN_DEFER) throw raised;
    protectedRoots = ["/", "/home"];
  }
  const outside: string[] = [];
  for (const dir of dirs) {
    if (lookupTree(dir).root !== null) continue;
    const st = host.fact("path.stat", { path: dir, follow: true });
    if (!st.exists || st.kind !== "dir") continue;
    const real = host.fact("path.realpath", dir);
    const resolved = typeof real === "string" ? real : dir;
    if (scanBroad(resolved, protectedRoots)) {
      return "Refused before exec: `" + entry.shape[0] + "` targets a protected root (`" + dir
        + "`). Narrow `--path` to one git checkout or a folder of git repositories (hub_cost.pa_search).";
    }
    outside.push(resolved);
  }
  if (outside.length === 0) return null;
  if (measuredWalk(host, "grep", outside, new Map(), false, setting, null) === null) return null;
  const answer = host.fact("hubcost.pa_search", { dirs: outside, program: entry.words[0].text });
  if (answer === null || typeof answer !== "object" || !Array.isArray(answer.dirs) || answer.dirs.length !== outside.length) {
    return "Refused before exec: `" + entry.shape[0] + "` is outside any git checkout and its folder census could not complete (hub_cost.pa_search). Narrow `--path` to one git checkout, or stage the input: " + STAGED + ".";
  }
  for (const row of answer.dirs) {
    if (row.self !== false || row.complete !== true || !(row.repos > 3 && row.repos > row.plain)) {
      return "Refused before exec: `" + entry.shape[0] + "` is outside any git checkout and `" + row.dir
        + "` is not a folder of git repositories (hub_cost.pa_search). Narrow `--path` to one git checkout or a folder of repositories, or stage the input: " + STAGED + ".";
    }
  }
  const server = answer.server;
  if (server === null || typeof server !== "object" || typeof server.mtime_ns !== "number" || server.mtime_ns / 1e9 < PA_SELF_BOUND_EPOCH_S) {
    return "Refused before exec: `" + entry.shape[0] + "` outside a git checkout requires a self-bounded CLI build (hub_cost.pa_search). Update the CLI or narrow `--path` to one git checkout.";
  }
  return null;
}

function paSearchNote(
  host: Host,
  entry: KeyedCommand,
  key: Key,
  cell: readonly number[],
  why: string,
  base: string | null,
): string | null {
  if (why !== "measured" || !isPaSearchCommand(entry)) return null;
  const words = entry.words;
  const home = stringOrNull(host.fact("env", "HOME"));
  const dirs = paSearchDirs(words, base, home);
  const answer = host.fact("hubcost.pa_search", { dirs, program: words[0].text });
  if (answer === null || typeof answer !== "object" || !Array.isArray(answer.dirs)) return null;
  if (answer.dirs.length !== dirs.length) return null;
  for (const row of answer.dirs) {
    if (row.self !== false || row.complete !== true) return null;
    if (!(row.repos > 3 && row.repos > row.plain)) return null;
  }
  const server = answer.server;
  if (server === null || typeof server !== "object" || typeof server.mtime_ns !== "number") return null;
  if (server.mtime_ns / 1e9 <= cell[T_H]) return null;
  return "[fleet] `" + key[0] + "` was priced heavy before the analysis CLI bounded its own search, and "
    + (dirs.length === 0 ? "the folder it searches cannot be read from the call" : "every folder it searches is mostly git repositories")
    + ": the run is admitted, measured, and the cell re-judged (hub_cost.pa_search).";
}

type BookCells = Omit<Extract<HubcostBookEntries, { status: "ok" }>, "status">;

interface HeavyHit {
  readonly key: Key;
  readonly cell: readonly number[];
  readonly why: "measured" | "family" | "prior" | "node";
}

const EMPTY_CELL: readonly number[] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/** The heavy half of the book's answer, read from the published book. First measured or family hit wins; a node cell is only a note. */
function bookHeavy(
  keys: readonly Key[],
  book: BookCells,
  conf: BookConf,
  now: number,
): HeavyHit | null {
  let nodeHit: HeavyHit | null = null;
  for (const key of keys) {
    const [text, b, where] = key;
    const buckets = book.rows[text];
    const famName = shapeFamily(text);
    const fam = book.programs[famName];
    const known = Boolean(fam && fam.length >= 12 && fam[N_H] >= conf.family_min);
    let [cell, measured] = judgedBucket(buckets, b, where, N_H, H_IDX, T_H, now, conf, "");
    if (!measured) {
      const [nodeCell] = judgedBucket(buckets, b, where, N_H, H_IDX, T_H, now, conf, "n:");
      if (nodeCell !== null && cellHeavy(nodeCell, conf, now) && nodeHit === null) {
        nodeHit = { key, cell: nodeCell, why: "node" };
      }
      cell = null;
    }
    if (cell !== null && cellHeavy(cell, conf, now)) return { key, cell, why: "measured" };
    if (!measured && known && fam !== undefined
      && fam[H_IDX] >= conf.share * fam[N_H] && now - fam[T_H] <= conf.stale_s) {
      return { key, cell: fam, why: "family" };
    }
  }
  return nodeHit;
}

// Python's own walk judged every scanner (find, bfs, fd, rg, grep, du) and every journalctl read before any other
// part of the rung, so the native path deferred each one. This is that walk, transliterated: the grammar is pure
// argv, and the filesystem is asked through the host's built reads (`path.stat`, `path.realpath`, `path.entries`,
// `env:HOME`). What only a directory listing can say (a glob the shell would expand, `_glob_names`) and a stat
// error other than ENOENT (where Python's strict realpath and a stat can part) still defer whole: never a guess.

/** A shellread word as the scan reads it. */
interface ScanWord {
  readonly text: string;
  readonly dynamic: boolean;
  readonly glob: boolean;
  readonly split: boolean;
  readonly literal_prefix: string | null;
}

/** Thrown inside the walk where Python's answer turns on a read this host does not make. */
const SCAN_DEFER: { readonly scanDefer: true } = { scanDefer: true };

function scanLiteral(text: string): ScanWord {
  return { text, dynamic: false, glob: false, split: false, literal_prefix: null };
}

function scanUnknown(text: string): ScanWord {
  return { text, dynamic: true, glob: false, split: false, literal_prefix: null };
}

/** The path bash gives a stream: `<(cmd)` and `>(cmd)` are `/dev/fd/N`. The number is not known, and no reader opens it. */
const STREAM_PATH = "/dev/fd/63";

function scanWordOf(w: ShellReadWord): ScanWord {
  if (w.dynamic && !w.glob && !w.split && (w.literal_prefix ?? null) === null) {
    const text = w.text.replace(/^([^<>]*)[<>]\([\s\S]*\)$/, (_, before: string) => before + STREAM_PATH);
    if (text !== w.text) return scanLiteral(text);
  }
  return { text: w.text, dynamic: w.dynamic, glob: Boolean(w.glob), split: Boolean(w.split), literal_prefix: w.literal_prefix ?? null };
}

/** Whether Python's `len(text)` (code points) is strictly greater than `limit`, in O(limit) without allocation. */
function cpLenGt(text: string, limit: number): boolean {
  const n = text.length;
  if (n <= limit) return false;
  if (n > limit * 2) return true;
  let count = 0;
  for (let i = 0; i < n; ) {
    const cp = text.codePointAt(i) as number;
    count += 1;
    if (count > limit) return true;
    i += cp > 0xffff ? 2 : 1;
  }
  return false;
}

/** posixpath.join(a, b). */
function pyJoin(a: string, b: string): string {
  if (b.startsWith("/") || a === "") return b;
  return a.endsWith("/") ? a + b : a + "/" + b;
}

/** posixpath.dirname. */
function pyDirname(p: string): string {
  const i = p.lastIndexOf("/") + 1;
  let head = p.slice(0, i);
  if (head && head !== "/".repeat(head.length)) head = head.replace(/\/+$/, "");
  return head;
}

/** `_one_file_word`. */
function oneFileWord(w: ScanWord): boolean {
  if (!(w.dynamic || w.split)) return true;
  if (!w.dynamic) return !/[ \t\n]/.test(w.text);
  return !w.split && Boolean(w.literal_prefix) && !(w.literal_prefix as string).startsWith("-");
}

/** `_grep_mode_may_recurse`. */
function grepModeMayRecurse(word: ScanWord | null, attached: string | null): boolean {
  if (word === null) return true;
  if (word.dynamic || word.glob || word.split) return true;
  const value = attached === null ? word.text : attached;
  return !((cpLenGt(value, 2) && "read".startsWith(value)) || (value !== "" && "skip".startsWith(value)));
}

/** `_grep_mode_literal`. */
function grepModeLiteral(word: ScanWord | null): boolean {
  return word !== null && !(word.dynamic || word.glob || word.split);
}

/** `_listable`. */
function scanListable(w: ScanWord): boolean {
  return w.glob && !(w.dynamic || w.split) && !["**", "{", "["].some((t) => w.text.includes(t));
}

// `_expandable`: a glob the scan lists itself, one bounded `path.listdir` per wildcard component (`globNames`), so
// a wildcard in a directory component (`rust/crates/*/src`) expands to the roots it names, judged as literal roots
// are.
function scanExpandable(w: ScanWord): boolean {
  return scanListable(w);
}

// Whether any command of the call names bash's `globstar` (`shopt -s globstar`, `bash -O globstar`). Without it bash
// reads `**` as `*` (the harness's shell snapshot runs `shopt -u globstar`), so `src/**/*.rs` names what `src/*/*.rs`
// names and the scan lists it the same way.
function globstarNamed(commands: readonly ShellCommand[]): boolean {
  return commands.some((c) => c.words.some((w: ShellReadWord) => w.text.includes("globstar")));
}

/** A glob word as bash reads it with globstar off: a run of `*` is one `*`. */
function starsAsBash(w: ScanWord, globstar: boolean): ScanWord {
  if (globstar || !w.glob || w.dynamic || !w.text.includes("**")) return w;
  return { ...w, text: w.text.replace(/\*{2,}/g, "*") };
}

/** A scan's plain bracket set (`t1[345]*`) as `?`: it names every path the set names and maybe more, and each is judged. */
function setsAsAny(w: ScanWord): ScanWord {
  if (!w.glob || w.dynamic || w.split || !w.text.includes("[")) return w;
  return { ...w, text: w.text.replace(/\[[!^]?[A-Za-z0-9_.,-]+\]/g, "?") };
}

/** The filters that hand a list of names on whole: `git ls-files | grep x` still names files of this checkout. */
const NAME_FILTERS: Readonly<Record<string, RegExp>> = {
  grep: /^(?:-[EFviwx]+ )*[^-]\S*$/,
  head: /^(?:-n ?)?-?[0-9]+$/,
  tail: /^(?:-n ?)?-?[0-9]+$/,
  sort: /^(?:-[ru]+)?$/,
  uniq: /^$/,
};

/** `$(git ls-files ...)` as the folder it lists: every name is a tracked path of this checkout, and none at all leaves
 *  `grep -r` the folder itself. Any other substitution stays unknown. */
function trackedNames(w: ScanWord): ScanWord {
  if (!w.dynamic || !w.split) return w;
  const whole = SUBST_WHOLE.exec(w.text);
  const stages = whole === null ? null : pipelineStages(whole[1].trim());
  if (stages === null || stages[0][0] !== "git" || stages[0][1] !== "ls-files") return w;
  if (stages[0].slice(2).some((a) => a.startsWith("-") && a !== "--")) return w;
  const named = stages.slice(1).every(([program, ...args]) =>
    Object.prototype.hasOwnProperty.call(NAME_FILTERS, program) && !args.some((a) => /\s/.test(a)) && NAME_FILTERS[program].test(args.join(" ")));
  return named ? scanLiteral(".") : w;
}

const GIT_PATH_SUBFOLDERS = new Set([
  "hooks", "info", "logs", "refs", "objects", "branches", "commit-graphs", "rebase-apply", "rebase-merge",
  "bisect", "worktrees", "modules", "lfs", "rerebase",
]);

/** The substitution's git subfolder, when it is `$(git rev-parse --git-path <sub>)` naming one folder from
 *  {@link GIT_PATH_SUBFOLDERS}; null for any other word (dynamic, split apart, piped or another git verb). */
function gitPathOperand(w: ScanWord): string | null {
  if (!w.dynamic) return null;
  const whole = SUBST_WHOLE.exec(w.text);
  if (whole === null) return null;
  const stages = pipelineStages(whole[1].trim());
  if (stages === null || stages.length !== 1) return null;
  const argv = stages[0];
  return argv.length === 4 && argv[0] === "git" && argv[1] === "rev-parse" && argv[2] === "--git-path"
    && GIT_PATH_SUBFOLDERS.has(argv[3]) ? argv[3] : null;
}

/** The scanners whose glob words the scan lists itself (`expandScanGlobs`). */
const GLOB_LISTED: ReadonlySet<string> = new Set(["rg", "grep", "du", "find"]);

/** `_computed_operand`. */
function computedOperand(args: readonly ScanWord[], at: number, program: string): boolean {
  const w = args[at];
  if (w.dynamic || w.split) return true;
  if (!w.glob) return false;
  if (GLOB_LISTED.has(program) && scanExpandable(w)) return false;
  return !w.text.startsWith("-") || args.slice(0, at).some((a) => a.text === "--");
}

/** str.partition("="). */
function partitionEq(text: string): readonly [string, string, string] {
  const at = text.indexOf("=");
  return at < 0 ? [text, "", ""] : [text.slice(0, at), "=", text.slice(at + 1)];
}

const FD_VALUES: ReadonlySet<string> = new Set([
  "-e", "--extension", "-t", "--type", "-E", "--exclude", "--and", "--ignore-file",
  "-j", "--threads", "--base-directory", "--changed-within", "--changed-before",
  "--change-newer-than", "--change-older-than", "--owner", "--min-depth", "--mindepth",
  "-c", "--color", "-S", "--size",
]);

/** Safe fd flags that only filter/format output and never follow symlinks or execute commands. */
const FD_SAFE_FLAGS: ReadonlySet<string> = new Set([
  "-H", "--hidden", "-I", "--no-ignore", "--no-ignore-vcs", "-i", "--ignore-case",
  "-s", "--case-sensitive", "-F", "--fixed-strings", "-g", "--glob", "-a", "--absolute-path",
  "-p", "--full-path", "-0", "--print0", "-1", "-u", "--unrestricted", "--strip-cwd-prefix",
  "-f", "--files",
]);

/** `_parse_alternate_scan`: (roots, depths) of a bfs or fd argv. */
function parseAlternateScan(args: readonly ScanWord[], program: string): readonly [readonly ScanWord[], readonly (string | null)[]] {
  if (args.some((w) => w.dynamic || w.glob || w.split)) return [[scanUnknown("$computed")], [null]];
  const roots: ScanWord[] = [];
  let depths: (string | null)[] = [];
  let i = 0;
  let pattern = program !== "fd";
  let unknown = false;
  while (i < args.length) {
    const w = args[i];
    const text = w.text;
    const [option, equals, joined] = partitionEq(text);
    const maximum = program === "bfs" ? "-maxdepth" : "-d";
    if (text.startsWith("-")) {
      if (text === "--") {
        i += 1;
        continue;
      }
      if (option === maximum || option === "--search-path" || (program === "fd" && (option === "--max-depth" || option === "--maxdepth"))) {
        const value = equals ? joined : (i + 1 < args.length ? args[i + 1].text : null);
        if (value === null) return [[scanUnknown("$missing-option-value")], [null]];
        if (option === "--search-path") roots.push(equals ? scanLiteral(value) : args[i + 1]);
        else depths.push(value);
        i += equals ? 1 : 2;
        continue;
      }
      if (program === "fd" && text.startsWith("-d") && cpLenGt(text, 2)) {
        depths.push(text.slice(2));
        i += 1;
        continue;
      }
      if (text === "-f" && program === "bfs") {
        if (i + 1 >= args.length) return [[scanUnknown("$missing-root")], [null]];
        roots.push(args[i + 1]);
        i += 2;
        continue;
      }
      if (program === "fd" && FD_VALUES.has(option)) {
        if (!equals) {
          if (i + 1 >= args.length) return [[scanUnknown("$missing-option-value")], [null]];
          i += 1;
        }
        i += 1;
        continue;
      }
      if (program === "fd" && !equals && FD_SAFE_FLAGS.has(option)) {
        i += 1;
        continue;
      }
      unknown = true;
      i += 1;
      continue;
    }
    if (program === "fd" && !pattern) pattern = true;
    else roots.push(w);
    i += 1;
  }
  if (unknown) depths = [null];
  return [roots.length > 0 ? roots : [scanLiteral(".")], depths];
}

const SCAN_VALUES: { readonly [program: string]: ReadonlySet<string> } = {
  rg: new Set(["-e", "--regexp", "-f", "--file", "-g", "--glob", "--iglob", "-t", "--type",
    "-T", "--type-not", "-m", "--max-count", "-d", "--max-depth", "--maxdepth",
    "--max-filesize", "-j", "--threads", "-A", "-B", "-C", "--context", "-E", "--encoding",
    "--sort", "--sortr"]),
  grep: new Set(["-d", "--directories", "-D", "--devices", "-e", "--regexp", "-f", "--file", "-m", "--max-count", "-A", "-B", "-C",
    "--context", "--include", "--exclude", "--exclude-dir"]),
  du: new Set(["-d", "--max-depth", "-B", "--block-size", "--exclude", "-X", "--exclude-from"]),
};

const GREP_SKIP_VALUE: ReadonlySet<string> = new Set(["-e", "--regexp", "-f", "--file", "-m", "--max-count", "-A", "-B", "-C", "--context"]);

/** `_grep_recursion`: [spelled, maybe] for a grep argv — whether its own words spell recursion, and whether only an
 *  expansion may. */
function grepRecursion(args: readonly ScanWord[]): readonly [boolean, boolean] {
  let spelled = false;
  let maybe = false;
  let i = 0;
  while (i < args.length) {
    const text = args[i].text;
    maybe = maybe || (!oneFileWord(args[i]) && !["/", "./", "../", "~"].some((p) => text.startsWith(p)));
    if (text === "--") break;
    if (text.startsWith("--") && "--directories".startsWith(partitionEq(text)[0])) {
      const eq = text.includes("=");
      const mode = eq ? args[i] : (i + 1 < args.length ? args[i + 1] : null);
      if (grepModeMayRecurse(mode, eq ? partitionEq(text)[2] : null)) {
        if (grepModeLiteral(mode)) spelled = true;
        else maybe = true;
      } else {
        // GNU grep last-flag-wins: literal `--directories=skip` or `--directories=read` disables an earlier `-r`/`-R`.
        spelled = false;
      }
      i += eq ? 1 : 2;
      continue;
    }
    if (GREP_SKIP_VALUE.has(text)) {
      i += 2;
      continue;
    }
    if (text.startsWith("--")) {
      if (cpLenGt(text, 3) && ["--recursive", "--dereference-recursive"].some((opt) => opt.startsWith(text))) {
        spelled = true;
      }
    } else if (text.startsWith("-")) {
      for (let pos = 1; pos < text.length; ) {
        const cp = text.codePointAt(pos) as number;
        const step = cp > 0xffff ? 2 : 1;
        const letter = text.slice(pos, pos + step);
        if ("defmABC".includes(letter)) {
          if (letter === "d") {
            const value = text.slice(pos + step);
            const mode = value ? args[i] : (i + 1 < args.length ? args[i + 1] : null);
            if (grepModeMayRecurse(mode, value || null)) {
              if (grepModeLiteral(mode)) spelled = true;
              else maybe = true;
            } else {
              // GNU grep last-flag-wins: literal `-d skip` or `-d read` disables an earlier `-r`/`-R`.
              spelled = false;
            }
          }
          if (pos + step === text.length) i += 1;
          break;
        }
        if (letter === "r" || letter === "R") spelled = true;
        pos += step;
      }
    }
    i += 1;
  }
  return [spelled, maybe];
}

/** `_recursion_spelled`: find, bfs, fd, rg and du always walk; grep only when it spells -r. */
function recursionSpelled(program: string, args: readonly ScanWord[]): boolean {
  return program !== "grep" || grepRecursion(args)[0];
}

/** An operand that is one stream, whatever the program: no tree, and nothing a stat here could say, since `/dev/fd/N`
 *  would name this server's own descriptor. `-` is standard input to grep and rg, a file's name to the others. */
function streamOperand(program: string, w: ScanWord): boolean {
  if (w.dynamic || w.glob || w.split) return false;
  return /^\/dev\/(?:stdin|fd\/[0-9]+)$/.test(w.text) || (w.text === "-" && (program === "grep" || program === "rg"));
}

/** `_scan_roots`: the trees a scanner's operands name (none when each is a stream), or null for a nonrecursive read.
 *  `behindPipe` says the command stands after a `|` and so reads the pipe, not this folder. */
function scanRoots(program: string, args: readonly ScanWord[], behindPipe = false): readonly ScanWord[] | null {
  if (!["find", "bfs", "fd", "rg", "grep", "du"].includes(program)) return null;
  if (args.length > 0 && (args[0].text === "--help" || args[0].text === "--version") && !args[0].dynamic) return null;
  if (program === "grep") {
    const [spelled, maybe] = grepRecursion(args);
    if (!spelled && !maybe) return null;
  }
  // One quoted word the shell fills in (`grep -rn "$w" src`, `grep -rl "\"$k\"" src`) is the pattern where a pattern
  // stands. Were it an option, it could take the next word with it and leave the walk this folder, so the folder is
  // judged too. As a root it is unknown.
  const filled = program === "rg" || (program === "grep" && grepRecursion(args)[0])
    ? args.findIndex((w) => w.dynamic && !w.split && !w.glob && w.text.includes("$") && !/\$[@*]|\$\{[^}]*[@*]\}/.test(w.text)) : -1;
  if (filled >= 0) {
    const stand = scanLiteral("$filled");
    const roots = scanRoots(program, args.map((w, at) => at === filled ? stand : w), behindPipe);
    return roots === null || roots.includes(stand) ? [scanUnknown("$computed")] : [...roots, scanLiteral(".")];
  }
  if (args.some((_, at) => computedOperand(args, at, program))
    || args.some((w) => w.text.startsWith("--files0-from") || w.text.startsWith("-files0-from"))) {
    return [scanUnknown("$computed")];
  }
  if (program === "bfs" || program === "fd") return parseAlternateScan(args, program)[0].filter((w) => !streamOperand(program, w));
  const roots: ScanWord[] = [];
  let pattern = program !== "rg" && program !== "grep";
  let files = false;
  let operands = false;
  let i = 0;
  const values = SCAN_VALUES[program];
  while (i < args.length) {
    const w = args[i];
    const text = w.text;
    if (program === "find") {
      if (text === "-D") {
        i += 2;
        continue;
      }
      if (text === "-H" || text === "-L" || text === "-P" || /^-O[0-3]$/.test(text)) {
        i += 1;
        continue;
      }
      if (text === "--") {
        i += 1;
        continue;
      }
      if (text.startsWith("-") || text === "!" || text === "(") break;
      roots.push(w);
      i += 1;
      continue;
    }
    if (!operands && text === "--") {
      operands = true;
      i += 1;
      continue;
    }
    if (!operands && text.startsWith("-") && text !== "-") {
      if (program === "rg" && text === "--files") {
        pattern = true;
        files = true;
      }
      const option = partitionEq(text)[0];
      if (values.has(option)) {
        if (option === "-e" || option === "--regexp" || option === "-f" || option === "--file") pattern = true;
        i += text.includes("=") ? 1 : 2;
        continue;
      }
      if (!text.startsWith("--")) {
        for (let pos = 1; pos < text.length; ) {
          const cp = text.codePointAt(pos) as number;
          const step = cp > 0xffff ? 2 : 1;
          const flag = "-" + text.slice(pos, pos + step);
          if (values.has(flag)) {
            if (flag === "-e" || flag === "-f") pattern = true;
            if (pos + step === text.length) i += 1;
            break;
          }
          pos += step;
        }
      }
      i += 1;
      continue;
    }
    if (!pattern) pattern = true;
    else roots.push(w);
    i += 1;
  }
  if (roots.length > 0) return roots.filter((w) => !streamOperand(program, w));
  return behindPipe && program === "rg" && !files ? null : [scanLiteral(".")];
}

const GREP_VALUES: ReadonlySet<string> = SCAN_VALUES.grep;

/** `_grep_file_operands`: the words a non-recursive grep opens, or null when an expansion could move them. */
function grepFileOperands(args: readonly ScanWord[]): readonly ScanWord[] | null {
  let pattern = false;
  let dashed = false;
  const found: ScanWord[] = [];
  let i = 0;
  while (i < args.length) {
    const w = args[i];
    const text = w.text;
    if (!oneFileWord(w)) return null;
    if (!dashed && text === "--") {
      dashed = true;
      i += 1;
      continue;
    }
    if (!dashed && text.startsWith("-") && text !== "-") {
      const option = partitionEq(text)[0];
      if (GREP_VALUES.has(option)) {
        if (option === "-e" || option === "--regexp" || option === "-f" || option === "--file") pattern = true;
        i += text.includes("=") ? 1 : 2;
        continue;
      }
      if (!text.startsWith("--")) {
        for (let pos = 1; pos < text.length; ) {
          const cp = text.codePointAt(pos) as number;
          const step = cp > 0xffff ? 2 : 1;
          const letter = text.slice(pos, pos + step);
          if (GREP_VALUES.has("-" + letter)) {
            if (letter === "e" || letter === "f") pattern = true;
            if (pos + step === text.length) i += 1;
            break;
          }
          pos += step;
        }
      }
      i += 1;
      continue;
    }
    if (!pattern) pattern = true;
    else found.push(w);
    i += 1;
  }
  return found;
}

/** Compile Python's `fnmatch.translate(pat)` once per glob component. */
function fnmatchRe(pat: string): RegExp {
  let re = "^";
  let i = 0;
  const n = pat.length;
  while (i < n) {
    const c = pat[i++];
    if (c === "*") {
      re += ".*";
    } else if (c === "?") {
      re += ".";
    } else if (c === "[") {
      let j = i;
      if (j < n && pat[j] === "!") j += 1;
      if (j < n && pat[j] === "]") j += 1;
      while (j < n && pat[j] !== "]") j += 1;
      if (j >= n) {
        re += "\\[";
      } else {
        let stuff = pat.slice(i, j);
        let neg = false;
        if (stuff.startsWith("!")) {
          neg = true;
          stuff = stuff.slice(1);
        }
        stuff = stuff.replace(/\\/g, "\\\\");
        if (stuff.startsWith("^")) stuff = "\\" + stuff;
        re += "[" + (neg ? "^" : "") + stuff + "]";
        i = j + 1;
      }
    } else {
      re += reEscape(c);
    }
  }
  re += "$";
  return new RegExp(re, "s");
}

function spellJoin(spelled: string, part: string): string {
  return (!spelled || spelled.endsWith("/")) ? spelled + part : spelled + "/" + part;
}

function pyBasename(p: string): string {
  return p.slice(p.lastIndexOf("/") + 1);
}

/** `_glob_names`: expand shell glob `w` in `cwd` using bounded `path.listdir` and `path.stat`, matching `hub_cost.py`. */
function globNames(
  host: Host,
  w: ScanWord,
  cwd: string | null,
  budget: number,
  dashedMatch = false,
): readonly [readonly string[] | null, number] {
  if (!w.text.startsWith("/") && !cwd) return [null, 0];
  const parts = w.text.split("/");
  const absolute = parts[0] === "";
  let found: (readonly [string, string])[] = [[absolute ? "/" : "", absolute ? "/" : (cwd as string)]];
  let read = 0;
  for (const part of absolute ? parts.slice(1) : parts) {
    const joined: (readonly [string, string])[] = [];
    if (!/[*?[]/.test(part)) {
      for (const [spelled, real] of found) {
        const path = pyJoin(real, part);
        read += 1;
        if (read > budget) return [null, read];
        let exists = part === "" || part === "." || part === "..";
        if (!exists) {
          exists = !path.includes("\u0000") && host.fact("path.stat", { path, follow: false }).exists;
        }
        if (exists) joined.push([spellJoin(spelled, part), path]);
      }
    } else {
      const partRe = fnmatchRe(part);
      const partDot = part.startsWith(".");
      for (const [spelled, real] of found) {
        const names: string[] = [];
        for (const d of [".", ".."]) {
          // A leading dot is matched only by a pattern that spells it: `*` never yields `..`.
          if (partDot && partRe.test(d)) names.push(d);
        }
        const rem = budget - read;
        if (rem < 0) return [null, read];
        if (real.includes("\u0000")) throw SCAN_DEFER;
        const listing = host.fact("path.listdir", { path: real, cap: rem });
        read += listing.read;
        if (!listing.ok) {
          if (listing.overflow) return [null, read];
          continue;
        }
        for (const entryName of listing.names) {
          if ((dashedMatch && entryName.startsWith("-"))
            || ((partDot || !entryName.startsWith(".")) && partRe.test(entryName))) {
            names.push(entryName);
          }
        }
        names.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
        for (const name of names) {
          joined.push([spellJoin(spelled, name), pyJoin(real, name)]);
        }
      }
    }
    found = joined;
    if (found.length === 0) break;
  }
  return [found.length > 0 ? found.map(([s]) => s) : [w.text], read];
}

/** Expand a literal `~`, `~/...`, `$HOME`, `${HOME}`, `$HOME/...` or `${HOME}/...` path against `home`. */
function expandHomeLiteral(word: ScanWord, home: string | null): string | null {
  if (!home || word.glob || word.split) return null;
  if (!word.dynamic) {
    if (word.text === "~") return home;
    if (word.text.startsWith("~/")) return home + word.text.slice(1);
    return null;
  }
  const m = /^\$(?:HOME|\{HOME\})(\/[A-Za-z0-9_.\/+@%,-]*)?$/.exec(word.text);
  return m ? home + (m[1] ?? "") : null;
}

/** Literal directory prefix before the first glob/brace metacharacter in `pattern`. */
function globHeadAny(pattern: string): string {
  const at = ["*", "?", "[", "{"].map((ch) => pattern.indexOf(ch)).filter((i) => i >= 0);
  const cut = at.length ? Math.min(...at) : pattern.length;
  const prefix = pattern.slice(0, cut);
  if (prefix === "") return ".";
  if (prefix === "/") return "/";
  if (prefix.endsWith("/")) return prefix.slice(0, -1) || "/";
  return pyDirname(prefix) || ".";
}

/** `_grep_file_globs`: count and check a non-recursive grep's shell globs natively. */
function grepFileGlobs(
  host: Host,
  args: readonly ScanWord[],
  cwds: readonly (string | null)[],
  cap: number,
  used: number,
  protectedRootsFn: () => readonly string[],
  advice: string[],
): readonly [string | null, number] {
  const operands = grepFileOperands(args);
  if (!operands || operands.length === 0) return [null, used];
  const globs = operands.filter((w) => w.glob);
  if (globs.length === 0) return [null, used];
  const spelled = globs.map((w) => w.text).join(" ");
  const typed = "`grep -n -E PATTERN -- " + spelled + "`";
  const explicit = "`grep -n -E PATTERN -- /abs/dir/file1 /abs/dir/file2`";
  const unexpanded = globs.filter((w) => w.text.includes("**") || w.text.includes("{"));
  if (unexpanded.length > 0) {
    const pr = protectedRootsFn();
    let targetsProtectedOrUnknown = false;
    for (const w of unexpanded) {
      const headText = globHeadAny(w.text);
      const isAbsOrTilde = headText.startsWith("/") || headText === "~" || headText.startsWith("~/");
      if (!isAbsOrTilde && cwds.includes(null)) {
        targetsProtectedOrUnknown = true;
        break;
      }
      const targets = isAbsOrTilde ? [null] : cwds;
      for (const cwd of targets) {
        const resolved = scanPath(host, scanLiteral(headText), cwd);
        if (resolved === null || scanBroad(resolved, pr)) {
          targetsProtectedOrUnknown = true;
          break;
        }
      }
      if (targetsProtectedOrUnknown) break;
    }
    if (targetsProtectedOrUnknown) {
      return ["`grep` names a shell glob this guard cannot expand (" + spelled + "). Type the files after --: " + explicit, used];
    }
    advice.push("[fleet hub-cost] note: `grep` uses an unexpanded brace/glob pattern (" + spelled + "); prefer explicit paths after `--` or `git grep` inside a repo.");
    return [null, used];
  }
  if (cwds.includes(null) && globs.some((w) => !w.text.startsWith("/"))) {
    // Adding -- only protects against option names. It cannot settle the cwd.
    const example = globs.length === 1 && /^[a-zA-Z0-9_./*?-]+$/.test(spelled) ? spelled : "files/*";
    return ["`grep` names a shell glob in a directory this read cannot see (" + spelled + "). The working directory is unknown. "
      + "Use an absolute glob (replace /abs/dir with the actual directory): `grep -n -E PATTERN -- /abs/dir/" + example + "`", used];
  }
  let guarded = false;
  let count = 0;
  for (const w of globs) {
    if (!guarded) {
      for (const earlier of args) {
        if (earlier === w) break;
        if (earlier.text === "--") {
          guarded = true;
          break;
        }
      }
    }
    const targets = w.text.startsWith("/") ? cwds.slice(0, 1) : cwds;
    for (const cwd of targets) {
      const [names, read] = globNames(host, w, cwd, cap - used - count, w.text.includes("[") && !guarded);
      count += read;
      if (names === null) {
        return ["`grep` expands `" + w.text + "` past " + String(cap) + " directory entries (the glob entry bound). Name fewer files: " + explicit, used];
      }
      for (const name of names) {
        if (!guarded && pyBasename(name).startsWith("-")) {
          return ["`grep` expands `" + w.text + "` to `" + name + "`, which grep would read as an option. Type the files after --: " + typed, used];
        }
      }
    }
  }
  return [null, used + count];
}

/** `_cwd_candidates`. */
function cwdCandidates(c: ShellCommand): readonly (string | null)[] {
  const cwds = c.cwds as readonly (string | null)[] | null | undefined;
  if (cwds !== null && cwds !== undefined) return cwds.length > 0 ? cwds : [null];
  return c.cwd_unsettled ? [null] : [c.cwd];
}

/** `_broad`: whether path is a protected root or holds one. */
function scanBroad(path: string, protectedRoots: readonly string[]): boolean {
  const lead = path.replace(/\/+$/, "") + "/";
  return protectedRoots.some((r) => path === r || r.startsWith(lead));
}

/** `_scan_path`: the root's real path, or null when it cannot be said. Python's strict realpath falls back to
 *  lenient realpath on FileNotFoundError and returns None on any other OSError or ValueError (NUL byte, ELOOP,
 *  ENOTDIR, EACCES, ENAMETOOLONG). */
function scanPath(host: Host, word: ScanWord, cwd: string | null): string | null {
  let text = word.text;
  if (word.text.startsWith("~") || word.text.startsWith("$HOME") || word.text.startsWith("${HOME}")) {
    const expanded = expandHomeLiteral(word, stringOrNull(host.fact("env", "HOME")));
    if (expanded === null) return null;
    text = expanded;
  } else if (word.dynamic || word.glob || word.split || (!cwd && !word.text.startsWith("/"))) {
    return null;
  }
  const joined = pyJoin(cwd || "/", text);
  if (joined.includes("\u0000")) return null;
  const stat = host.fact("path.stat", { path: joined, follow: true });
  if (stat.error === "ENOTDIR") return pyNormpath(joined);
  if (stat.error !== null && stat.error !== "ENOENT") return null;
  const real = host.fact("path.realpath", joined);
  if (typeof real !== "string") throw SCAN_DEFER;
  return real;
}

/** `_names_protected`: whether a literal, non-option argv word names a protected root, itself or as a glob's directory. */
function scanNamesProtected(host: Host, word: ScanWord, cwd: string | null, protectedRoots: readonly string[]): boolean {
  if (word.dynamic || word.split || word.text.startsWith("-")) return false;
  const path = scanPath(host, word, cwd) ?? scanGlobParent(host, word, cwd, protectedRoots);
  return path !== null && scanBroad(path, protectedRoots);
}

/** `_glob_parent`: a glob root whose literal directory is a protected root (`find ~/*`, `cd ~ && rg x *`) names that
 *  directory, so the walk it spells is judged as the protected root's own; null for any other word. */
function scanGlobParent(host: Host, word: ScanWord, cwd: string | null, protectedRoots: readonly string[]): string | null {
  if (!word.glob || word.dynamic || word.split) return null;
  const parent = scanPath(host, scanLiteral(pyDirname(word.text) || "."), cwd);
  return parent !== null && scanBroad(parent, protectedRoots) ? parent : null;
}

/** `_expand_scan_globs`: expand rg, grep, du and find globs natively using bounded `path.listdir`. */
function expandScanGlobs(
  host: Host,
  program: string,
  args: readonly ScanWord[],
  cwd: string | null,
  cap: number,
  used: number,
  protectedRoots: readonly string[],
): { readonly viewArgs: readonly ScanWord[] | null; readonly expanded: boolean; readonly names: readonly ScanWord[]; readonly used: number; readonly reason: string | null } {
  if (!GLOB_LISTED.has(program) || !args.some((w) => w.glob)) {
    return { viewArgs: args, expanded: false, names: [], used, reason: null };
  }
  const outArgs: ScanWord[] = [];
  const names: ScanWord[] = [];
  let dashed = false;
  let curUsed = used;
  for (const w of args) {
    dashed = dashed || w.text === "--";
    if (!w.glob || (w.text.startsWith("-") && !dashed)) {
      outArgs.push(w);
      continue;
    }
    if (!scanExpandable(w)) {
      return { viewArgs: null, expanded: false, names: [], used: curUsed, reason: null };
    }
    const listed = scanPath(host, scanLiteral(pyDirname(w.text) || "."), cwd);
    if (listed === null) {
      return { viewArgs: null, expanded: false, names: [], used: curUsed, reason: null };
    }
    if (scanBroad(listed, protectedRoots)) {
      // A glob listing a protected root's own directory (`~/*`, `/home/*`) is that root less its dotfiles: left
      // unexpanded, it names that root (`scanGlobParent`), a decision, never an unknown.
      return { viewArgs: args, expanded: false, names: [], used: curUsed, reason: null };
    }
    const [spelled, read] = globNames(host, w, cwd, cap - curUsed);
    curUsed += read;
    if (spelled === null) {
      return {
        viewArgs: null,
        expanded: false,
        names: [],
        used: curUsed,
        reason: "`" + program + "` expands `" + w.text + "` past " + String(cap) + " directory entries (the glob entry bound). Name the files or narrower roots",
      };
    }
    // Past `--` a name that opens with a dash is a name (`grep -rn -- "$p" src --include=*.rs`).
    if (!dashed && spelled.some((name) => name.startsWith("-"))) {
      return { viewArgs: null, expanded: false, names: [], used: curUsed, reason: null };
    }
    for (const name of spelled) {
      const lit = scanLiteral(name);
      outArgs.push(lit);
      names.push(lit);
    }
  }
  return { viewArgs: outArgs, expanded: true, names, used: curUsed, reason: null };
}

/** First expression index of a `find` argv (past root paths and leading `-H`/`-L`/`-P`), or `-1`. */
function findExprIndex(words: readonly ScanWord[]): number {
  return words.findIndex((w) => (w.text.startsWith("-") && !["-H", "-L", "-P"].includes(w.text)) || w.text === "!" || w.text === "(");
}

/** Shared leading `-maxdepth` check for `shallowScan` (0/1, allowing a quoted dynamic root) and
 *  `cleanProtectedDepth` (1/2 on `HOME`/`.fleet`/`.claude`/`.codex`, requiring literal non-following roots). */
function findLeadingMaxDepth(words: readonly ScanWord[], allowed: readonly string[], strictRoots: boolean): number | null {
  const at = findExprIndex(words);
  if (at < 0 || at + 1 >= words.length || words[at].text !== "-maxdepth" || !allowed.includes(words[at + 1].text)) return null;
  if (words.slice(0, at).some((w) => w.glob || w.split || (strictRoots && (w.dynamic || w.text === "-L" || w.text === "-H")))) return null;
  if (words.slice(at).some((w) => w.dynamic || w.glob || w.split)) return null;
  const after = ["-o", "-or", ",", "!", "-not", "-exec", "-execdir", "-ok", "-okdir", "-files0-from", "-maxdepth", "-L", "-H", "-follow"];
  if (words.slice(at + 2).some((w) => after.includes(w.text))) return null;
  return Number(words[at + 1].text);
}

/** `_shallow_scan`. */
function shallowScan(program: string, words: readonly ScanWord[]): number | null {
  if (program === "bfs" || program === "fd") {
    const depths = parseAlternateScan(words, program)[1];
    return depths.length === 1 && depths[0] === "0"
      && !words.some((w) => w.text === "--files0-from" || w.text === "-files0-from") ? 0 : null;
  }
  if (program !== "find") return null;
  // A quoted non-split, non-glob dynamic root (`find "$(git rev-parse --git-common-dir)/hooks" -maxdepth 1`) cannot
  // inject flags past `-maxdepth`; the options from `-maxdepth` onwards must still all be literal.
  return findLeadingMaxDepth(words, ["0", "1"], false);
}

/** Predicates of `find` that consume one value argument that cannot alter traversal depth. */
const FIND_VALUE_PREDS: ReadonlySet<string> = new Set(
  "-name -iname -path -ipath -wholename -iwholename -regex -iregex -type -xtype -size -mtime -mmin -atime -amin -ctime -cmin -newermt -newer -anewer -cnewer -printf -fprintf -fprint -fprint0 -user -group -uid -gid -perm -mindepth -links -inum -samefile -fstype -regextype -ilname -lname -used -context".split(" "),
);

/** Explicit literal depth bound spelled on a `find`, `bfs`, or `fd` command, for bounded `path.walk` measurement.
 *  GNU `find` treats `-maxdepth` as a global traversal option regardless of `-o`/`!`/`(`; taking `Math.max` when
 *  repeated is conservatively safe (e.g. `-maxdepth 0 -maxdepth 9` => 9). Returns null whenever traversal depth is
 *  unbounded, dynamic, or combined with `-exec`/`-ok`/`-files0-from`/`-L`/`-H`. */
function explicitMaxDepth(program: string, words: readonly ScanWord[]): number | null {
  if (program === "bfs" || program === "fd") {
    if (words.some((w) => w.text === "--files0-from" || w.text === "-files0-from")) return null;
    const depths = parseAlternateScan(words, program)[1];
    if (depths.length === 0 || depths.some((d) => d === null || !/^[0-9]+$/.test(d))) return null;
    return Math.max(...depths.map((d) => Number(d)));
  }
  if (program !== "find") return null;
  const at = findExprIndex(words);
  if (at < 0) return null;
  if (words.slice(0, at).some((w) => w.text === "-L" || w.text === "-H")) return null;
  const bad = new Set(["-exec", "-execdir", "-ok", "-okdir", "-files0-from", "-L", "-H", "-follow"]);
  const depths: number[] = [];
  for (let i = at; i < words.length; i++) {
    const w = words[i];
    if (w.dynamic || w.glob || w.split) return null;
    if (bad.has(w.text)) return null;
    if (w.text === "-maxdepth") {
      const val = words[i + 1];
      if (!val || val.dynamic || val.glob || val.split || !/^[0-9]+$/.test(val.text)) return null;
      depths.push(Number(val.text));
      i += 1;
      continue;
    }
    if (FIND_VALUE_PREDS.has(w.text)) {
      if (i + 1 >= words.length) return null;
      i += 1;
    }
  }
  return depths.length > 0 ? Math.max(...depths) : null;
}

function cleanProtectedDepth(program: string, words: readonly ScanWord[]): number | null {
  if (program !== "find") return null;
  const at = findExprIndex(words);
  if (at < 0) return null;
  if (words.slice(0, at).some((w) => w.dynamic || w.glob || w.split || w.text === "-L" || w.text === "-H")) return null;
  const forbidden = new Set(["-o", "-or", ",", "!", "-not", "-exec", "-execdir", "-ok", "-okdir", "-files0-from", "-L", "-H", "-follow"]);
  let depth: number | null = null;
  for (let i = at; i < words.length; i++) {
    const w = words[i];
    if (w.dynamic || w.glob || w.split || forbidden.has(w.text)) return null;
    if (w.text === "-maxdepth") {
      if (depth !== null) return null;
      const val = words[i + 1];
      if (!val || val.dynamic || val.glob || val.split || (val.text !== "1" && val.text !== "2")) return null;
      depth = Number(val.text);
      i += 1;
      continue;
    }
    if (FIND_VALUE_PREDS.has(w.text)) {
      const val = words[i + 1];
      if (!val || val.dynamic || val.glob || val.split) return null;
      i += 1;
    }
  }
  return depth;
}

const JOURNAL_UNIT: ReadonlySet<string> = new Set(["-u", "--unit", "--user-unit"]);
const JOURNAL_FILTER: ReadonlySet<string> = new Set(["-u", "--unit", "--user-unit", "-t", "--identifier", "-k", "--dmesg", "-p",
  "--priority", "--invocation", "-I"]);
const JOURNAL_BOUND: ReadonlySet<string> = new Set(["-n", "--lines", "-S", "--since", "--after-cursor", "--cursor", "--cursor-file",
  "-f", "--follow", "-e", "--pager-end"]);
const JOURNAL_NOREAD: ReadonlySet<string> = new Set(["-h", "--help", "--version", "--disk-usage", "--list-boots", "--header",
  "--verify", "--flush", "--rotate", "--sync", "--relinquish-var", "--smart-relinquish-var", "--vacuum-size",
  "--vacuum-time", "--vacuum-files", "--list-catalog", "--dump-catalog", "--update-catalog", "--setup-keys",
  "--new-id128", "-F", "--field", "-N", "--fields", "--list-namespaces", "--list-invocations"]);
const JOURNAL_SHORT_VALUE = "oDpgcSUtTuFMi";
const JOURNAL_LONG_VALUE: ReadonlySet<string> = new Set(["--output", "--directory", "--priority", "--grep", "--cursor", "--since",
  "--until", "--identifier", "--exclude-identifier", "--unit", "--user-unit", "--field", "--machine", "--file",
  "--after-cursor", "--cursor-file", "--namespace", "--root", "--image", "--image-policy", "--output-fields",
  "--facility", "--invocation", "--vacuum-size", "--vacuum-time", "--vacuum-files", "--interval", "--verify-key",
  "--synchronize-on-exit"]);
// Python's `re.match`: \d is any Unicode decimal digit and $ also matches before one final newline.
const JOURNAL_BOOT = /^(?:[+-]?\p{Nd}+|[0-9a-fA-F]{32}(?:[+-]\p{Nd}+)?|all)(?=\n?$)/u;
const JOURNAL_LINES = /^(?:\+?\p{Nd}+|all)(?=\n?$)/u;
const JOURNAL_OPTIONAL: { readonly [name: string]: RegExp } = {
  "-b": JOURNAL_BOOT, "--boot": JOURNAL_BOOT, "-n": JOURNAL_LINES, "--lines": JOURNAL_LINES,
};

/** `_journal_optional`. */
function journalOptional(name: string, args: readonly ScanWord[], i: number): ScanWord | null {
  const pattern = JOURNAL_OPTIONAL[name];
  if (pattern === undefined || i + 1 >= args.length || args[i + 1].dynamic || !pattern.test(args[i + 1].text)) return null;
  return args[i + 1];
}

/** `_journal_options`: [(option, value or null)] and the positional words, read the way getopt reads them. */
function journalOptions(args: readonly ScanWord[]): readonly [readonly (readonly [string, ScanWord | null])[], readonly ScanWord[]] {
  const opts: (readonly [string, ScanWord | null])[] = [];
  const positional: ScanWord[] = [];
  let i = 0;
  while (i < args.length) {
    const w = args[i];
    const t = w.text;
    if (t === "--") {
      positional.push(...args.slice(i + 1));
      break;
    }
    if (t.startsWith("--")) {
      const [name, eq, value] = partitionEq(t);
      if (eq) {
        opts.push([name, { text: value, dynamic: w.dynamic, glob: w.glob, split: false, literal_prefix: null }]);
      } else if (JOURNAL_LONG_VALUE.has(name) && i + 1 < args.length) {
        opts.push([name, args[i + 1]]);
        i += 1;
      } else {
        const taken = journalOptional(name, args, i);
        opts.push([name, taken]);
        if (taken !== null) i += 1;
      }
    } else if (t.startsWith("-") && cpLenGt(t, 1) && !w.dynamic) {
      for (let pos = 1; pos < t.length; ) {
        const cp = t.codePointAt(pos) as number;
        const step = cp > 0xffff ? 2 : 1;
        const letter = t.slice(pos, pos + step);
        const end = pos + step;
        if (JOURNAL_SHORT_VALUE.includes(letter)) {
          if (end < t.length) {
            opts.push(["-" + letter, { text: t.slice(end), dynamic: w.dynamic, glob: w.glob, split: false, literal_prefix: null }]);
          } else if (i + 1 < args.length) {
            opts.push(["-" + letter, args[i + 1]]);
            i += 1;
          } else {
            opts.push(["-" + letter, null]);
          }
          break;
        }
        if (letter === "n" || letter === "b") {
          if (end < t.length) {
            opts.push(["-" + letter, { text: t.slice(end), dynamic: w.dynamic, glob: w.glob, split: false, literal_prefix: null }]);
          } else {
            const taken = journalOptional("-" + letter, args, i);
            opts.push(["-" + letter, taken]);
            if (taken !== null) i += 1;
          }
          break;
        }
        opts.push(["-" + letter, null]);
        pos = end;
      }
    } else {
      positional.push(w);
    }
    i += 1;
  }
  return [opts, positional];
}

/** `journal_reason`: why this local journalctl read is unbounded on the hub, or null. */
function journalReason(program: string, args: readonly ScanWord[]): string | null {
  if (program !== "journalctl") return null;
  const [opts, positional] = journalOptions(args);
  const names = new Set(opts.map(([name]) => name));
  if ([...names].some((n) => JOURNAL_NOREAD.has(n))) return null;
  const user = names.has("--user");
  for (const [name, value] of opts) {
    if (JOURNAL_UNIT.has(name) && value !== null && !value.dynamic && /[*?[]/.test(value.text)) {
      const lister = "systemctl" + (user ? " --user" : "") + " list-units --all --plain --no-legend " + shQuote(value.text);
      return "`journalctl " + name + " " + value.text + "` names units by a glob. Run `" + lister + "` first, which lists them; then "
        + "one call with `-u NAME` for each, which reads in milliseconds. A glob is expanded against every unit name in every "
        + "journal file before one entry is read, so -n, --since, timeout and a pipe do not bound it (17 s of CPU in 20 s on the hub)";
    }
  }
  if ([...names].some((n) => JOURNAL_FILTER.has(n) || JOURNAL_BOUND.has(n))
    || positional.some((w) => w.dynamic || w.text.includes("=") || w.text.startsWith("/"))) {
    return null;
  }
  return "`journalctl` with no unit, identifier or match and no --since, -n or cursor reads the whole journal (on the "
    + "hub, days of every unit: `journalctl --user` alone was still printing after 20 s of CPU), and a pipe after "
    + "it (| tail, | grep) does not bound that read. Name the unit (`-u UNIT`), or give a window and a line cap "
    + "(`--since -1h -n 500`)";
}

/** Extract literal unit glob patterns from a `journalctl` command when unit glob(s) are its only journal refusal. */
function journalUnitGlobs(args: readonly ScanWord[]): { readonly user: boolean; readonly patterns: readonly string[] } | null {
  const [opts] = journalOptions(args);
  const names = new Set(opts.map(([name]) => name));
  if ([...names].some((n) => JOURNAL_NOREAD.has(n))) return null;
  const user = names.has("--user");
  const patterns: string[] = [];
  for (const [name, value] of opts) {
    if (JOURNAL_UNIT.has(name) && value !== null && !value.dynamic && !value.split && /[*?[]/.test(value.text)) {
      if (!patterns.includes(value.text)) patterns.push(value.text);
    }
  }
  return patterns.length > 0 ? { user, patterns } : null;
}

const JCTL_SKIP_WRAPPERS: ReadonlySet<string> = new Set(["timeout", "nice", "ionice", "time", "nohup", "command", "stdbuf", "env"]);
const JCTL_UNIT_GLOB_CAP = 32;

interface JctlTok {
  readonly start: number;
  readonly end: number;
  readonly text: string;
  readonly sep: boolean;
}

interface JctlEdit {
  readonly start: number;
  readonly end: number;
  readonly repl: string;
}

/** Replace exact `-u <glob>` / `--unit=<glob>` / `--user-unit <glob>` spans inside `journalctl` commands in `text`.
 *  Returns null (fail closed) unless every expected glob pattern was cleanly rewritten outside quotes/comments. */
function rewriteJournalUnitGlobs(text: string, replacements: ReadonlyMap<string, readonly string[]>): string | null {
  const toks: JctlTok[] = [];
  let i = 0;
  const n = text.length;
  while (i < n) {
    const ch = text[i];
    if (ch === " " || ch === "\t" || ch === "\r") { i += 1; continue; }
    if (ch === "#") { while (i < n && text[i] !== "\n") i += 1; continue; }
    if (ch === "\n" || ch === ";" || ch === "(" || ch === ")") {
      toks.push({ start: i, end: i + 1, text: ch, sep: true });
      i += 1;
      continue;
    }
    if (ch === "&" || ch === "|") {
      const end = i + 1 < n && text[i + 1] === ch ? i + 2 : i + 1;
      toks.push({ start: i, end, text: text.slice(i, end), sep: true });
      i = end;
      continue;
    }
    const start = i;
    let val = "";
    while (i < n) {
      const c = text[i];
      if (c === " " || c === "\t" || c === "\r" || c === "\n" || c === ";" || c === "&" || c === "|" || c === "(" || c === ")") break;
      if (c === "'") {
        i += 1;
        while (i < n && text[i] !== "'") val += text[i++];
        if (i >= n) return null;
        i += 1;
      } else if (c === '"') {
        i += 1;
        while (i < n && text[i] !== '"') {
          if (text[i] === "\\" && i + 1 < n) { i += 1; val += text[i++]; }
          else val += text[i++];
        }
        if (i >= n) return null;
        i += 1;
      } else if (c === "\\" && i + 1 < n) {
        i += 1;
        val += text[i++];
      } else {
        val += text[i++];
      }
    }
    toks.push({ start, end: i, text: val, sep: false });
  }
  const edits: JctlEdit[] = [];
  const matched: Set<string> = new Set();
  let segStart = 0;
  while (segStart < toks.length) {
    let segEnd = segStart;
    while (segEnd < toks.length && !toks[segEnd].sep) segEnd += 1;
    let k = segStart;
    while (k < segEnd) {
      const t = toks[k].text;
      if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(t)) { k += 1; continue; }
      const base = t.includes("/") ? t.slice(t.lastIndexOf("/") + 1) : t;
      if (JCTL_SKIP_WRAPPERS.has(base)) {
        k += 1;
        while (k < segEnd && (toks[k].text.startsWith("-") || /^[0-9][0-9.]*[smhd]?$/.test(toks[k].text) || (base === "env" && /^[A-Za-z_][A-Za-z0-9_]*=/.test(toks[k].text)))) {
          if (base === "env" && toks[k].text === "-u" && k + 1 < segEnd) k += 2;
          else k += 1;
        }
        continue;
      }
      break;
    }
    if (k < segEnd) {
      const cmdTok = toks[k].text;
      const base = cmdTok.includes("/") ? cmdTok.slice(cmdTok.lastIndexOf("/") + 1) : cmdTok;
      if (base === "journalctl") {
        let j = k + 1;
        while (j < segEnd) {
          const w = toks[j];
          if (w.text === "--") break;
          if ((w.text === "-u" || w.text === "--unit" || w.text === "--user-unit") && j + 1 < segEnd) {
            const v = toks[j + 1];
            const units = replacements.get(v.text);
            if (units) {
              const flag = w.text === "--user-unit" ? "--user-unit" : "-u";
              edits.push({ start: w.start, end: v.end, repl: units.map((u) => flag + " " + shQuote(u)).join(" ") });
              matched.add(v.text);
            }
            j += 2;
            continue;
          }
          if (w.text.startsWith("--unit=") || w.text.startsWith("--user-unit=")) {
            const eq = w.text.indexOf("=");
            const pat = w.text.slice(eq + 1);
            const units = replacements.get(pat);
            if (units) {
              const flag = w.text.startsWith("--user-unit=") ? "--user-unit" : "-u";
              edits.push({ start: w.start, end: w.end, repl: units.map((u) => flag + " " + shQuote(u)).join(" ") });
              matched.add(pat);
            }
          } else if (w.text.startsWith("-u") && w.text.length > 2) {
            const pat = w.text.slice(2);
            const units = replacements.get(pat);
            if (units) {
              edits.push({ start: w.start, end: w.end, repl: units.map((u) => "-u " + shQuote(u)).join(" ") });
              matched.add(pat);
            }
          }
          j += 1;
        }
      }
    }
    segStart = segEnd + 1;
  }
  if (edits.length === 0 || matched.size !== replacements.size) return null;
  let out = text;
  for (let e = edits.length - 1; e >= 0; e -= 1) {
    out = out.slice(0, edits[e].start) + edits[e].repl + out.slice(edits[e].end);
  }
  return out;
}

/** `_UNSETTLED_WALK`: the note of a walk let run without being settled. */
function unsettledWalk(program: string): string {
  return "`" + program + "` has recursive work at an unresolved root or through followed symlinks";
}

/** `WALK_MARK`: what marks a walk refused for starting outside one git checkout. */
const WALK_MARK = "(hub_cost.unsettled_recursive)";

/** `_PROTECTED_WALK`: a walk of a NAMED protected root whose bound is not proven, the incident's own shape. */
function protectedWalk(program: string, args: readonly ScanWord[] = []): string {
  const filled = args.find((w) => w.dynamic && w.text.includes("$"));
  return "`" + program + "` has unknown recursive work at a protected/unresolved root or through followed symlinks"
    + (filled === undefined ? "" : ": this guard cannot read " + filled.text + ", so write the path itself in its place");
}

/** `protected_roots`: /, /home, HOME and its .fleet, .claude and .codex, each resolved (SCAN_DEFER where it cannot be). */
function protectedRootsOf(host: Host): string[] {
  const home = host.fact("env", "HOME");
  const roots = ["/", "/home"];
  if (home) {
    for (const p of [home, pyJoin(home, ".fleet"), pyJoin(home, ".claude"), pyJoin(home, ".codex")]) {
      const real = host.fact("path.realpath", p);
      if (typeof real !== "string") throw SCAN_DEFER;
      roots.push(real);
    }
  }
  return roots;
}

/** `_checkout_of`: the nearest directory at or above a resolved path with a `.git` entry, or null. One lstat per
 *  ancestor (`os.path.lexists`: any stat error reads as absent), memoized across roots of a walk. */
function checkoutOf(host: Host, path: string, memo: Map<string, string | null>): string | null {
  const seen: string[] = [];
  let at = path;
  let result: string | null = null;
  for (;;) {
    const cached = memo.get(at);
    if (cached !== undefined) {
      result = cached;
      break;
    }
    seen.push(at);
    if (host.fact("path.stat", { path: pyJoin(at, ".git"), follow: false }).exists) {
      result = at;
      break;
    }
    const up = pyDirname(at);
    if (up === at) {
      result = null;
      break;
    }
    at = up;
  }
  for (const dir of seen) memo.set(dir, result);
  return result;
}

/** A stat of the directory itself only requires access to its parent. Resolve a child so the shell must be
 *  able to enter each target before we discard the fallback of a failed `cd D; command`. */
function canReachCds(host: Host, c: ShellCommand, cds: readonly string[]): boolean {
  const check = c.cwd_need && c.cwd_need.length > 0 ? c.cwd_need : cds;
  return check.every((dir) => {
    const st = host.fact("path.stat", { path: dir + "/.", follow: true });
    return st.exists && st.kind === "dir";
  });
}

/** `_walk_paths`: the roots a walk starts from where it runs; the directory every cd reaches, when each it rests on
 *  (or `cwd_need` for `mktemp -d` parents) exists. The reader's `cwd_reached` says it; `cwd`, the last cd spelled,
 *  answers only for a record made before that. */
function walkPaths(host: Host, c: ShellCommand, byCwd: ReadonlyMap<string | null, (string | null)[]>,
  paths: readonly (string | null)[], readUnsettled: boolean): readonly (string | null)[] {
  const cds = c.cwd_reached ?? (readUnsettled || c.cwd === null ? [] : [c.cwd]);
  const here = cds.length > 0 && byCwd.size > 1 ? byCwd.get(cds[0]) : undefined;
  if (here === undefined) return paths;
  return canReachCds(host, c, cds) ? here : paths;
}

/** Narrow a multi-cwd list to the reached cd target when every directory it rests on (`cwd_need` or `cwd_reached`)
 *  exists on disk (matches `walkPaths` for non-recursive `grepFileGlobs`). */
function reachedCwds(host: Host, c: ShellCommand, cwds: readonly (string | null)[], readUnsettled: boolean): readonly (string | null)[] {
  if (cwds.length < 2) return cwds;
  const cds = c.cwd_reached ?? (readUnsettled || c.cwd === null ? [] : [c.cwd]);
  if (cds.length === 0 || !cwds.includes(cds[0])) return cwds;
  return canReachCds(host, c, cds) ? [cds[0]] : cwds;
}

function commandFolders(host: Host, c: ShellCommand): readonly (string | null)[] {
  return reachedCwds(host, c, cwdCandidates(c), c.cwd_unsettled);
}

/** The walk a call is let run with because the call is stopped at WALK_CPU_S (20 s): the refusal it would have got, kept
 *  for the parts of the rule after the scan, which refuse with it where the stop could not be set. */
interface BoundedWalk {
  /** Whether this call can be stopped at all: a Bash call with a scope of its own and a watch that ends it. */
  may(): boolean;
  /** The call's own directory: where a root nobody can read may fall back to. */
  readonly cwd: string | null;
  why: string | null;
  /** A walk a python body spells (`pyWalkWhy`): run under the CPU stop where one can be set, else as typed. */
  soft: string | null;
  /** By refused reason, the one command that does the refused search another way (`readyWalk`). */
  readonly ready: Map<string, string>;
}

/** The folders of every seat's sessions, and fleet's own state: no bound makes a read of all of them worth its cost. */
const WHOLE_TRANSCRIPTS = [".claude/projects", ".codex/sessions", ".fleet/fleet-claude-home/projects"];
const FLEET_STATE = ".fleet/_global";

function atOrUnder(path: string, dir: string): boolean {
  return path === dir || path.startsWith(dir + "/");
}

/** Find's and fd's words that write, or start a program for what they find, and rg's that starts one per file. */
const WALK_ACTS = /^(?:-(?:delete|exec|execdir|ok|okdir|fprint|fprint0|fprintf|fls)|-[a-zA-Z]*[xX]|--exec(?:-batch)?(?:=.*)?|--pre(?:=.*)?)$/;

/** Whether the call does something for each name a walk of it prints: by the walker's own words, an `xargs`, a `read` loop,
 *  or a `for` over what a command prints. */
function actsPerName(parsed: Pick<ShellRead, "commands" | "loop_bodies">): boolean {
  return parsed.commands.some((c: ShellCommand) => ["xargs", "parallel", "read", "mapfile", "readarray"].includes(c.program)
      || c.wrapped.some((w: string) => w === "xargs" || w === "parallel")
      || (["find", "bfs", "fd", "rg"].includes(c.program)
        && c.args.some((w: ShellReadWord) => (c.program === "fd" || !/^-[a-zA-Z]*[xX]$/.test(w.text)) && WALK_ACTS.test(w.text))))
    || (parsed.loop_bodies ?? []).some((b: { readonly items: readonly ShellReadWord[] | null }) => (b.items ?? []).some((w: ShellReadWord) => /\$\(|`/.test(w.text)));
}

/** Whether a walk past what may be measured runs under the call's CPU stop instead of being refused. A root nobody can
 *  read runs too, unless the call stands in a protected folder it may fall back to. */
function boundable(host: Host, program: string, checked: readonly (string | null)[], maxDepth: number | null, follows: boolean,
  bounded: BoundedWalk, setting: (key: string) => Json): boolean {
  if (follows || !bounded.may()) return false;
  const home = host.fact("env", "HOME");
  const pr = protectedRootsOf(host);
  if (checked.includes(null) && (bounded.cwd === null || scanBroad(bounded.cwd, pr))) return false;
  const under = (rel: string): string[] => {
    if (!home) return [];
    const said = pyJoin(home, rel);
    const real = host.fact("path.realpath", said);
    return typeof real === "string" && real !== said ? [said, real] : [said];
  };
  const whole = WHOLE_TRANSCRIPTS.flatMap(under);
  const state = under(FLEET_STATE);
  const listed = stringList(setting("hub_cost.walk_refused_roots"), "hub_cost.walk_refused_roots").map((w) => {
    const said = w.trim().startsWith("~/") && home ? pyJoin(home, w.trim().slice(2)) : w.trim();
    return { dir: said.replace(/\/+$/, ""), below: said.endsWith("/") };
  }).filter((row) => row.dir.startsWith("/"));
  return checked.every((p) => {
    if (p === null) return true;
    if (["/proc", "/sys", "/dev"].some((dir) => atOrUnder(p, dir)) && !atOrUnder(p, "/dev/shm")) return false;
    if (whole.some((dir) => atOrUnder(dir, p))) return false;
    if (listed.some((row) => atOrUnder(row.dir, p) || (row.below && atOrUnder(p, row.dir)))) return false;
    // Fleet's state: a names-only walk with a depth of its own, never a read of what is in it.
    if (state.some((dir) => atOrUnder(p, dir))) return !WALK_CONTENT.has(program) && maxDepth !== null;
    return true;
  });
}

/** The refused search as one command that runs, with its own pattern and roots filled in; "" where its words do not
 *  say them. */
function readyWalk(host: Host, program: string, args: readonly ScanWord[], why: string, roots: readonly string[],
  cwd: string | null): string {
  if ((program !== "grep" && program !== "rg") || roots.length === 0) return "";
  const values = SCAN_VALUES[program];
  const allowFlags = program === "grep" ? "ilwEFP" : "ilwFP";
  const flags: string[] = [];
  const patterns: string[] = [];
  let explicitPattern = false;
  let operands = false;
  for (let i = 0; i < args.length; i += 1) {
    const w = args[i];
    const text = w.text;
    if (!operands && text === "--") {
      operands = true;
      continue;
    }
    if (!operands && text.startsWith("-") && text !== "-") {
      if (program === "rg" && text === "--files") return "";
      const [option, eq, attached] = partitionEq(text);
      if (option === "-f" || option === "--file") return "";
      if (option === "-e" || option === "--regexp") {
        explicitPattern = true;
        if (eq) {
          if (w.dynamic) return "";
          patterns.push(attached);
        } else {
          const next = args[++i];
          if (!next || next.dynamic) return "";
          patterns.push(next.text);
        }
        continue;
      }
      if (values.has(option)) {
        if (!eq) i += 1;
        continue;
      }
      if (!text.startsWith("--")) {
        for (let pos = 1; pos < text.length; ) {
          const cp = text.codePointAt(pos) as number;
          const step = cp > 0xffff ? 2 : 1;
          const letter = text.slice(pos, pos + step);
          if (letter === "f") return "";
          if (letter === "e") {
            explicitPattern = true;
            const rest = text.slice(pos + step);
            if (rest) {
              if (w.dynamic) return "";
              patterns.push(rest);
            } else {
              const next = args[++i];
              if (!next || next.dynamic) return "";
              patterns.push(next.text);
            }
            break;
          }
          if (values.has("-" + letter)) {
            if (pos + step === text.length) i += 1;
            break;
          }
          if (allowFlags.includes(letter)) flags.push(letter);
          pos += step;
        }
      }
      continue;
    }
    if (!explicitPattern && patterns.length === 0) {
      if (w.dynamic) return "";
      patterns.push(text);
    }
  }
  if (patterns.length === 0) return "";
  const pattern = { text: patterns[0] };
  const said = (flags.length ? "-n" + [...new Set(flags)].join("") : "-n") + patterns.map((p) => " -e " + shQuote(p)).join("");
  if (why.includes(OUTSIDE_GIT + TRANSCRIPTS)) return patterns.length === 1 ? "`cv search " + shQuote(pattern.text) + "` (transcripts have their own index)" : "";
  if (why.includes(OUTSIDE_GIT + HIDDEN)) {
    return "`grep -d skip " + said + " " + roots.map((r) => shQuote(r) + "/*").join(" ") + "` (the files directly in "
      + (roots.length > 1 ? "them" : "it") + ")";
  }
  if (why.includes(OUTSIDE_GIT)) {
    const here = cwd === null ? null : checkoutOf(host, cwd, new Map());
    return here === null || roots.length !== 1 ? "" : "`fab run --repo " + shQuote(here) + " --input " + shQuote(roots[0])
      + " -- sh -c " + shQuote("grep -r " + said + ' "$FAB_INPUT_DIR"') + "` (on a node)";
  }
  return why.includes("more than one git checkout")
    ? "`" + roots.map((r) => "git -C " + shQuote(r) + " grep " + said + " -- .").join("; ") + "`" : "";
}

/** `_walk_reason`: a tree walk with no proven depth bound, judged by its roots. A walk the argv spells runs only from
 *  roots inside ONE git checkout; otherwise refused under hub_cost.unsettled_recursive=refuse, noted under =note. */
function walkReason(host: Host, program: string, args: readonly ScanWord[], paths: readonly (string | null)[],
  follows: boolean, setting: (key: string) => Json, unsettled: Unsettled[], maxDepth: number | null, bounded: BoundedWalk,
  unknownCd: string | null = null, unknownMayStay = false): string | null {
  if (!recursionSpelled(program, args)) return null;
  const before = bounded.why;
  const why = rootsReason(host, program, paths, follows, setting, unsettled, maxDepth, bounded, unknownCd, unknownMayStay);
  const refused = why ?? (bounded.why !== before ? bounded.why : null);
  if (refused !== null) {
    const roots = [...new Set(paths.filter((p): p is string => p !== null && host.fact("path.stat", { path: p, follow: true }).kind === "dir"))];
    const ready = readyWalk(host, program, args, refused, paths.includes(null) ? [] : roots, bounded.cwd);
    if (ready) bounded.ready.set(refused, ready);
  }
  return why;
}

/** `_roots_reason`: THE ROOT RULE for a walk with no proven bound, the shell's and a built-in search tool's alike: it
 *  runs only from roots inside ONE git checkout; otherwise refused under hub_cost.unsettled_recursive=refuse, noted
 *  under =note. A root that walks nothing (missing, or an existing non-directory: a regular file) is not judged. */
function rootsReason(host: Host, program: string, paths: readonly (string | null)[], follows: boolean,
  setting: (key: string) => Json, unsettled: Unsettled[], maxDepth: number | null = null, bounded: BoundedWalk | null = null,
  unknownCd: string | null = null, unknownMayStay = false): string | null {
  // A root that does not exist walks nothing (`os.path.exists`), and an existing root that is not a directory walks
  // nothing either: the same rule searchToolReason applies (st.kind !== "dir" returns null). Only existing directory
  // roots and the unresolved null root are judged.
  const checked: (string | null)[] = [];
  const seenPaths: Set<string | null> = new Set();
  for (const p of paths) {
    if (seenPaths.has(p)) continue;
    seenPaths.add(p);
    if (p === null) {
      checked.push(null);
      continue;
    }
    const st = host.fact("path.stat", { path: p, follow: true });
    if (st.exists && st.kind === "dir") checked.push(p);
  }
  if (checked.length === 0) return null;
  const memo: Map<string, string | null> = new Map();
  const homes: Set<string | null> = new Set();
  for (const p of checked) {
    if (p === null) {
      homes.add(null);
    } else {
      // Every remaining root is a directory (non-dirs were left out above): its own directory starts the checkout walk.
      homes.add(checkoutOf(host, p, memo));
    }
  }
  if (!homes.has(null) && homes.size === 1) {
    if (follows) unsettled.push(["recursive", unsettledWalk(program), undefined, "follows-symlinks"]);
    return null;
  }
  const measured = measuredWalk(host, program, checked, memo, follows, setting, maxDepth);
  if (measured === null) {
    if (follows) unsettled.push(["recursive", unsettledWalk(program), undefined, "follows-symlinks"]);
    return null;
  }
  if (setting("hub_cost.unsettled_recursive") === "refuse") {
    let where: string;
    if (checked.some((p) => p === null)) {
      where = unknownCd
        ? "a root this guard cannot resolve (I could not tell which folder cd " + unknownCd + " went to" +
          (unknownMayStay ? "; without `&&`, a failed `cd` may stay in the starting folder" : "") + ")"
        : "a root this guard cannot resolve";
    } else if (homes.has(null)) {
      const hidden = checked.filter((p): p is string => p !== null && p.includes("/."));
      where = OUTSIDE_GIT + (hidden.some((p) => /(?:claude|codex)[^/]*\/(?:.*\/)?(?:projects|sessions)(?:\/|$)/.test(p)) ? TRANSCRIPTS
        : hidden.length > 0 ? HIDDEN : "") + measured;
    } else {
      where = "roots in more than one git checkout";
    }
    const why = "`" + program + "` walks the tree from " + where + " " + WALK_MARK;
    if (bounded === null || !boundable(host, program, checked, maxDepth, follows, bounded, setting)) return why;
    bounded.why ??= why;
    return null;
  }
  unsettled.push(["recursive", unsettledWalk(program), undefined, "unresolved-root"]);
  return null;
}

/** The walkers that read every file's bytes, so WALK_MAX_BYTES (256 MiB) bounds their walk too; find, du, bfs, fd and a
 *  built-in Glob read names and metadata only. */
const WALK_CONTENT: ReadonlySet<string> = new Set(["grep", "rg", "Grep"]);

function measuredWalk(host: Host, program: string, checked: readonly (string | null)[], memo: Map<string, string | null>,
  follows: boolean, setting: (key: string) => Json, maxDepth: number | null = null): string | null {
  const maxEntries = Math.trunc(Number(setting("hub_cost.walk_max_entries")));
  if (!(maxEntries > 0) || checked.some((p) => p === null)) return "";
  const content = WALK_CONTENT.has(program);
  const maxBytes = content ? WALK_MAX_BYTES : 0;
  const inside: Set<string> = new Set();
  const outside: string[] = [];
  for (const p of checked as readonly string[]) {
    const home = checkoutOf(host, p, memo);
    if (home === null) outside.push(p);
    else inside.add(home);
  }
  const targets = inside.size > 1 ? (checked as readonly string[]) : outside;
  const bound = "hub_cost.walk_max_entries=" + String(maxEntries) + (content ? " or 268435456 bytes" : "");
  // The bounds are the call's, shared by its roots: a list of roots (typed, a glob's names or a brace list's members)
  // walks at most what one root may, so `rg x /big/{a,b,c}{a,b,c}{a,b,c}` cannot multiply the bound by 27.
  let entriesLeft = maxEntries;
  let bytesLeft = maxBytes;
  for (const root of targets) {
    if (root.includes("\u0000")) return "";
    const baseAsk = content
      ? { path: root, follow: follows, cap: entriesLeft, names: [], max_bytes: bytesLeft, entries: true }
      : { path: root, follow: follows, cap: entriesLeft, names: [], entries: true };
    const ask = maxDepth !== null ? { ...baseAsk, max_depth: maxDepth } : baseAsk;
    const walked = host.fact("path.walk", ask) as { ok?: boolean; overflow?: boolean; bytes?: number; entries?: number } | null;
    if (!walked || walked.ok !== true) {
      return walked && walked.overflow ? " that holds more than " + bound + (targets.length > 1 ? " across its roots" : "") + " (`" + root + "`)" : "";
    }
    if (content && typeof walked.bytes !== "number") return "";
    if (typeof walked.entries !== "number") return "";
    entriesLeft -= walked.entries;
    if (content) bytesLeft -= walked.bytes as number;
    if (entriesLeft < 0 || bytesLeft < 0) return " that holds more than " + bound + " across its roots (`" + root + "`)";
  }
  return null;
}

const CV_MARK = "`cv ";
const CV_PROGRAM = /^cv(?:\.[0-9]+\.[0-9]+\.[0-9]+)?$/;
const CV_EXACT_ID = /^[iI][dD]=(?:[a-zA-Z0-9._:\/@+-]+|"[^"]+")$/;

/** `_cv_one_session`: only a literal exact-ID query narrows stats to one session. */
function cvOneSession(args: readonly ScanWord[]): boolean {
  let query: string | null = null;
  for (let i = 0; i < args.length; i++) {
    const w = args[i];
    if (w.dynamic || w.glob || w.split) return false;
    const text = w.text;
    if (["--frozen", "--json", "--tokens"].includes(text)) continue;
    if (query !== null) return false;
    if (text === "-q" || text === "--query") {
      const value = args[++i];
      if (!value || value.dynamic || value.glob || value.split) return false;
      query = value.text;
    } else if (text.startsWith("--query=")) {
      query = text.slice("--query=".length);
    } else if (text.startsWith("-q")) {
      query = text.slice(text.startsWith("-q=") ? 3 : 2);
    } else {
      return false;
    }
  }
  return query !== null && CV_EXACT_ID.test(query);
}

const CV_FREEZE = "export CV_FROZEN=1\n";
const CV_FROZEN_FORM = "`cv --frozen search 'QUERY' --limit 20`";
const CV_RUN_HINT = "It runs as " + CV_FROZEN_FORM + " (index-only: measured 15.5 s, 8 CPU-s, 15 MB written; a search "
  + "that is not frozen measured 60 s+ and 5.4 GB written in cv's store bookkeeping). "
  + "Exit 75 (HUB_CV_BUSY) means cv-index holds the hub's one cv lock: retry in a minute. "
  + "`cv show <id>` reads one session, `fleet chat search WORDS` the rooms";

type CvJudgement = { readonly reason: string } | "freeze" | null;

function cvFrozenWord(w: ScanWord | undefined): boolean | null {
  if (!w || w.dynamic || w.glob || w.split) return null;
  return w.text === "1" || w.text === "true";
}

function cvJudge(args: readonly ScanWord[], frozenAssign: ScanWord | undefined, rewritable: boolean): CvJudgement {
  let at = 0;
  let frozen = false;
  while (at < args.length && args[at].text === "--frozen" && !args[at].dynamic) {
    at++;
    frozen = true;
  }
  if (at === args.length || args[at].dynamic) return null;
  const verb = args[at].text;
  if (verb !== "search") return null;
  const tail = args.slice(at + 1);
  let scan = false;
  let split = false;
  for (const w of tail) {
    if (w.text === "--" && !w.dynamic) break;
    if (w.split || w.glob) {
      split = true;
      break;
    }
    if (w.dynamic) continue;
    if (w.text === "-h" || w.text === "--help") return null;
    if (w.text === "--frozen") frozen = true;
    if (w.text === "--scan") scan = true;
  }
  if (scan) {
    return { reason: CV_MARK + "search --scan` streams every transcript live instead of reading the index, the shape that "
      + "drove the hub's load from 19 to 51 on 12-06. Drop --scan. " + CV_RUN_HINT };
  }
  if (split) {
    return { reason: CV_MARK + "search` has an unquoted expansion the shell may split into flags (--scan), so its cost "
      + "can't be judged before it runs. Quote it (`cv search \"$Q\"`). " + CV_RUN_HINT };
  }
  const assigned = frozenAssign === undefined ? null : cvFrozenWord(frozenAssign);
  if (frozenAssign !== undefined && assigned !== true) {
    return { reason: CV_MARK + "search` with CV_FROZEN set to anything but 1 or true runs cv's store bookkeeping on the "
      + "shared hub. Drop that assignment. " + CV_RUN_HINT };
  }
  if (frozen || assigned === true) return null;
  if (!rewritable) return { reason: CV_MARK + "search` from this tool is not frozen and this rule can't add it. " + CV_RUN_HINT };
  return "freeze";
}

const SCAN_PROGRAMS: ReadonlySet<string> = new Set(["find", "bfs", "fd", "rg", "grep", "du", "journalctl"]);

/** `_literal_cd_dir`: the absolute literal directory the last bare `cd` before `target` leaves us in, or null. */
function literalCdDir(commands: readonly ShellCommand[], target: ShellCommand): string | null {
  let settled: string | null = null;
  for (const earlier of commands) {
    if (earlier === target) return settled;
    if (earlier.program !== "cd") continue;
    const words = earlier.args.filter((w) => !(!w.dynamic && w.text.startsWith("-")));
    settled = words.length > 0 && !words[0].dynamic && words[0].text.startsWith("/") ? words[0].text : null;
  }
  return null;
}

/** What the call's own text says about places: the variables it sets once to a plain path, and every
 *  directory its commands can stand in when a loop or a group hides which one. */
interface SaidPlaces {
  readonly vars: readonly { readonly name: string; readonly value: string; readonly origins: readonly string[] }[];
  /** The lists of `for NAME in WORD...` whose words are all plain, for each NAME nothing else in the text sets. */
  readonly lists: ReadonlyMap<string, readonly (readonly string[])[]>;
  readonly text: string;
  /** Null when a command may stand somewhere the text does not say. */
  readonly dirs: readonly string[] | null;
  readonly own: ReadonlySet<ShellCommand>;
  /** Straight-line resolved directory before each command index when no cd is in a loop/branch. */
  readonly linearDir: ReadonlyMap<ShellCommand, string>;
}

const DIR_KEEPING_WRAPPERS = new Set(["timeout", "nice", "ionice", "time", "nohup", "command", "stdbuf"]);
/** The programs whose words the reader reads as commands of their own; it does not hand those the wrappers above them. */
const TEXT_RUNNERS = new Set(["bash", "sh", "zsh", "dash", "ksh", "eval", "ssh"]);
/** A longer call is a pasted script: it keeps the reader's answer. */
const SAID_MAX_CHARS = 16384;
const SAID_SET = /(^|[;\n])[ \t]*([A-Za-z_][A-Za-z0-9_]*)=(["']?)((?:(?<==)~\/)?[A-Za-z0-9_.\/+@%,][A-Za-z0-9_.\/+@%,-]*)\3(?=[ \t]*(?:;|\n|&&))/g;
const SAID_FOR = /\bfor[ \t]+([A-Za-z_][A-Za-z0-9_]*)[ \t]+in((?:[ \t]+[A-Za-z0-9_.\/+@%,][A-Za-z0-9_.\/+@%,-]*)+)[ \t]*[;\n]/g;

/** `text` with each quoted part empty; null when it ends inside a quote (`"the disk's size"` holds one quote, not two). */
function unquoted(text: string): string | null {
  let out = "";
  let quote = "";
  for (let i = 0; i < text.length; i += 1) {
    const c = text[i];
    if (c === "\\" && quote !== "'") {
      if (quote === "") out += c;
      i += 1;
    } else if (quote !== "") quote = c === quote ? "" : quote;
    else if (c === "'" || c === '"') quote = c;
    else out += c;
  }
  return quote === "" ? out : null;
}

/** Read `SaidPlaces`. The reader binds a variable to the last literal it was given, in whatever branch, subshell or other
 *  shell; a walk may start there only when the text proves the value: one assignment in all, a statement of its own that
 *  nothing before it can skip, and no later way to change it. `Q=/x; bash -c 'rg y $Q/'` walks / (Q is not exported). */
function saidPlaces(host: Host, parsed: ShellRead, command: string, cwd: string | null, home: string | null): SaidPlaces {
  const vars: { name: string; value: string; origins: readonly string[] }[] = [];
  const lists: Map<string, readonly (readonly string[])[]> = new Map();
  const shell = /^[ \t]*bash[ \t]+-c[ \t]+'/.exec(command);
  // Counted from the reader's words, not the text: `s""h -c '...'` is a shell too.
  const shells = parsed.commands.filter((c) => TEXT_RUNNERS.has(c.program) && (c.program === "ssh" ? shell !== null
    : c.program === "eval" || c.args.some((w) => w.dynamic || (/^-[^-]/.test(w.text) && w.text.includes("c"))))).length;
  const text = (shell ? command.slice(shell[0].length) : command).replaceAll("'\\''", "'");
  const hasDotSource = parsed.commands.some((c: ShellCommand) => c.program === ".") || /(?:^|[;&|\n])[ \t]*\.\s/.test(command);
  if (parsed.unread === null && command.length <= SAID_MAX_CHARS && !/\b(?:eval|source|unset|IFS|alias)\b/.test(command) && !hasDotSource && shells === (shell ? 1 : 0)) {
    for (const m of text.matchAll(SAID_SET)) {
      const [whole, , name, , value] = m;
      const before = unquoted(text.slice(0, m.index));
      // A relative value is a plain word, which another variable may hold too: it is this one's when the text says it once.
      const once = /^~?\//.test(value) || text.split(/[^A-Za-z0-9_.\/+@%,-]+/).filter((t) => t === value).length === 1;
      const told = (text.match(new RegExp("(?<![A-Za-z0-9_])" + name + "(?:\\[[^\\]]*\\])?:?\\+?=", "g")) ?? []).length === 1
        && !new RegExp("\\b(?:read|mapfile|readarray|getopts|for|select|printf|let|declare|typeset|local|export|readonly)\\b[^;\\n|]*\\b" + name + "\\b").test(text.replace(whole, ""));
      if (told && once && before !== null && !/[(){}#\\]|<<|[&|]\s*$|(?:^|[\s;&|])(?:if|then|elif|else|case|while|until|for|do|select|function|coproc)\s/.test(before)) {
        const origins = shell ? ["shell-c"] : ["top", "subst"];
        vars.push({ name, value, origins });
        if (value.startsWith("~/") && home) vars.push({ name, value: pyJoin(home, value.slice(2)), origins });
      }
    }
    for (const [, name, list] of text.matchAll(SAID_FOR)) lists.set(name, [...lists.get(name) ?? [], list.trim().split(/[ \t]+/)]);
    for (const [name, own] of [...lists]) {
      const sets = (text.match(new RegExp("(?<![A-Za-z0-9_])" + name + "(?:\\[[^\\]]*\\])?:?\\+?=|\\b(?:for|select)[ \\t]+" + name + "\\b", "g")) ?? []).length;
      if (sets !== own.length || new RegExp("\\b(?:read|mapfile|readarray|getopts|printf|let|declare|typeset|local|export|readonly)\\b[^;\\n|]*\\b" + name + "\\b").test(text)) lists.delete(name);
    }
  }
  const dirs: Set<string> = new Set();
  let known = parsed.unread === null && cwd !== null && !parsed.moved_unseen;
  const hasCdPath = /\bCDPATH\b/.test(command);
  const bodies = parsed.loop_bodies || [];
  const inLoop = (idx: number): boolean => bodies.some((b: { readonly first: number; readonly end: number }) => idx >= b.first && idx < b.end);
  const anyCdInControl = parsed.commands.some((c: ShellCommand, i: number) => c.program === "cd" && (c.origin !== "top" || inLoop(i)));
  const strippedAll = unquoted(text);
  // Only reject linearCur when control flow (`if`, `case`, `||`, `(`, `)`) could skip or branch around a `cd`.
  // Check the unquoted text strictly before the last `cd` token so quoted `(parens)` or later `$(...)`/`if` never
  // invalidate an unconditional leading `cd /abs/repo`.
  let hasBranchBeforeCd = false;
  if (parsed.commands.some((c: ShellCommand) => c.program === "cd")) {
    if (strippedAll === null) {
      hasBranchBeforeCd = true;
    } else {
      const cdMatches = [...strippedAll.matchAll(/(?:^|[\s;&|])cd(?=$|[\s;&|])/g)];
      const lastCdAt = cdMatches.length > 0 ? (cdMatches[cdMatches.length - 1].index ?? 0) : strippedAll.length;
      hasBranchBeforeCd = /\b(?:if|then|elif|else|case|function|coproc)\b|\|\||[()]/.test(strippedAll.slice(0, lastCdAt));
    }
  }
  let linearCur: string | null = known && !hasCdPath && !anyCdInControl && !hasBranchBeforeCd ? cwd : null;
  const linearDir: Map<ShellCommand, string> = new Map();
  const checkoutMemo: Map<string, string | null> = new Map();
  if (cwd !== null) dirs.add(cwd);
  for (let idx = 0; idx < parsed.commands.length; idx++) {
    const c = parsed.commands[idx];
    if (c.origin === "remote") continue;
    if (c.words.length === 0) continue;
    const lead = c.words[0];
    if (lead.dynamic || lead.split) {
      known = false;
      linearCur = null;
    }
    // `env -C / bash -c '...'`: what the inner shell runs stands where the wrapper put it.
    if (TEXT_RUNNERS.has(c.program) && !c.wrapped.every((w: string) => DIR_KEEPING_WRAPPERS.has(w))) {
      known = false;
      linearCur = null;
    }
    if (linearCur !== null) linearDir.set(c, linearCur);
    if (c.program !== "cd") continue;
    const cdArgs = c.args.length > 0 && !c.args[0].dynamic && c.args[0].text === "--" ? c.args.slice(1) : c.args;
    if (cdArgs.length === 0) {
      if (home) {
        dirs.add(pyNormpath(home));
        linearCur = !inLoop(idx) && linearCur !== null ? pyNormpath(home) : null;
      } else {
        known = false;
        linearCur = null;
      }
      continue;
    }
    const to = cdArgs[0];
    if (cdArgs.length !== 1) {
      known = false;
      linearCur = null;
      continue;
    }
    const expanded = expandHomeLiteral(scanWordOf(to), home);
    const toplevelSubst = to.dynamic && !to.glob && SUBST_WHOLE.exec(to.text);
    if (expanded !== null) {
      const target = pyNormpath(expanded);
      dirs.add(target);
      linearCur = !inLoop(idx) && linearCur !== null ? target : null;
    } else if (toplevelSubst && /^git[ \t]+rev-parse[ \t]+--show-toplevel$/.test(toplevelSubst[1].trim()) && linearCur !== null) {
      const repoRoot = checkoutOf(host, linearCur, checkoutMemo);
      if (repoRoot !== null) {
        const target = pyNormpath(repoRoot);
        dirs.add(target);
        linearCur = !inLoop(idx) ? target : null;
      } else {
        known = false;
        linearCur = null;
      }
    } else if (!to.dynamic && !to.glob && !to.split && to.literal_prefix === null) {
      if (to.text.startsWith("/")) {
        const target = pyNormpath(to.text);
        dirs.add(target);
        linearCur = !inLoop(idx) && linearCur !== null ? target : null;
      } else {
        const next = parsed.commands[idx + 1];
        const readerSettled = next !== undefined && next.cwds && next.cwds.length > 0 && next.cwds.every((d: string | null) => d !== null);
        if (!inLoop(idx) && !hasCdPath && to.text !== "-" && !to.text.includes("..") && linearCur !== null && readerSettled) {
          const target = pyNormpath(pyJoin(linearCur, to.text));
          dirs.add(target);
          linearCur = target;
        } else {
          known = false;
          linearCur = null;
        }
      }
    } else {
      known = false;
      linearCur = null;
    }
  }
  return { vars, lists, text, dirs: known ? [...dirs] : null, own: new Set(parsed.commands), linearDir: known ? linearDir : new Map() };
}

/** `w` with its unquoted `$NAME` settled, when `said` proves NAME's value and the word is `$NAME` or `$NAME/plain/path`:
 *  such a value holds no space or glob, so the shell cannot split it. */
function saidWord(said: SaidPlaces, c: ShellCommand, w: ScanWord): ScanWord {
  if (!w.split || w.dynamic || w.literal_prefix !== "" || !said.own.has(c)) return w;
  for (const v of said.vars) {
    if (!v.origins.includes(c.origin) || !w.text.startsWith(v.value)) continue;
    const rest = w.text.slice(v.value.length);
    if (!(w.glob ? /^\/[A-Za-z0-9_.\/+@%,*?-]*$/ : /^(?:\/[A-Za-z0-9_.\/+@%,-]*)?$/).test(rest)) continue;
    if (said.text.includes("$" + v.name + rest) || said.text.includes("${" + v.name + "}" + rest)) return { ...scanLiteral(w.text), glob: w.glob };
  }
  return w;
}

/** A word of a `for` body that is a plain path but for the loop's own variable, as the words it stands for in every round:
 *  `for d in a b; do find $d/src; done` walks a/src and b/src. Judged together, they are judged no softer than one by one. */
function loopWords(said: SaidPlaces, parsed: Pick<ShellRead, "commands" | "loop_bodies">, c: ShellCommand, w: ScanWord): readonly ScanWord[] {
  if (!(w.dynamic || w.split) || w.glob || !said.own.has(c)) return [w];
  const at = parsed.commands.indexOf(c);
  for (const [name, own] of said.lists) {
    const values = own.find((list) => (parsed.loop_bodies ?? []).some((b) => b.kind === "for" && at >= b.first && at < b.end
      && b.items !== null && b.items.length === list.length && b.items.every((item, i) => !item.dynamic && !item.glob && item.text === list[i])));
    if (values === undefined) continue;
    const spelled = new RegExp("([A-Za-z0-9_./+@%,-]*)(?:\\$" + name + "(?![A-Za-z0-9_])|\\$\\{" + name + "\\})([A-Za-z0-9_./+@%,-]*)", "g");
    for (const [whole, before, after] of said.text.matchAll(spelled)) {
      // The reader settles the word on one item of one of this name's lists, or leaves it as typed.
      if (before.startsWith("-") || (w.text !== whole && !own.some((list) => list.some((value) => w.text === before + value + after)))) continue;
      return values.map((value) => scanLiteral(before + value + after));
    }
  }
  return [w];
}

function pyWalkWhy(host: Host, c: ShellCommand, setting: (key: string) => Json): string | null {
  const at = c.args.findIndex((w) => !w.text.startsWith("-") || w.text === "-" || /^-[A-Za-z]*c$/.test(w.text));
  const inline = at >= 0 && c.args[at].text !== "-" && c.args[at].text.startsWith("-");
  const body = inline ? c.args[at + 1] : null;
  // A script file started by name is not read, whatever is piped to it.
  const src = inline ? (body && !body.dynamic ? body.text : "") : at < 0 || c.args[at].text === "-" ? c.stdin_body?.[0] ?? "" : "";
  if (!src.includes("walk") && !src.includes("rglob") && !src.includes("recursive")) return null;
  if (!/\bos\s*\.\s*walk\b|\brglob\s*\(|\brecursive\s*=\s*True\b/.test(src)) return null;
  const toks = tokenizePy(src)?.[0] ?? [];
  const id = (i: number): string => { const t = toks[i]; return t?.k === "id" ? t.v : ""; };
  // Price the walk operand, not a path elsewhere in the script or an unrelated argument.
  const roots: (string | null)[] = [];
  const dirs = commandFolders(host, c);
  const args = (i: number) => pySplitTopCommas(toks.slice(i + 2, pyMatchingClose(toks, i + 1)));
  for (let i = 0; i < toks.length; i++) {
    if (toks[i + 1]?.k !== "(") continue;
    let operand: PyTok[];
    if (id(i) === "walk" && toks[i - 1]?.k === "." && id(i - 2) === "os") operand = args(i)[0] ?? [];
    else if (id(i) === "Path" && id(pyMatchingClose(toks, i + 1) + 2) === "rglob") operand = args(i)[0] ?? [];
    else if (/^i?glob$/.test(id(i))) {
      const parts = args(i);
      if (!parts.some(([k, eq, v]) => k?.k === "id" && k.v === "recursive" && eq?.k === "=" && v?.k === "id" && v.v === "True")) continue;
      operand = parts[0] ?? [];
    } else continue;
    // The operand's own literal: its first word or a call's first argument, not the tail of `d + "/**"`.
    const literal = operand.find((t, k) => t.k === "str" && (k === 0 || operand[k - 1].k === "("));
    const arg = operand.some(t => t.k === "id" && t.v === "argv") ? c.args[at + (inline ? 2 : 1)] : null;
    const text = literal?.k === "str" ? literal.v : arg && !arg.dynamic ? arg.text : ".";
    const root = text.replace(/[^\/]*[*?[].*$/s, "") || ".";
    for (const dir of dirs) roots.push(scanPath(host, scanLiteral(root), dir));
  }
  return rootsReason(host, c.program, roots, false, setting, []);
}

/** `scan_reason(scan_commands(call), call.environ, call.read.cwd_unsettled)` on the host's reads: the refusal reason,
 *  null when the scan passes, or SCAN_DEFER (thrown) where only a read this host does not make could say. */
function nativeScanReason(host: Host, parsed: Pick<ShellRead, "commands" | "loop_bodies" | "cwd_unsettled">, told: () => SaidPlaces,
  setting: (key: string) => Json, unsettled: Unsettled[], cv: { freeze: boolean; readonly rewritable: boolean }, advice: string[],
  journalRewrites: Map<string, readonly string[]>, bounded: BoundedWalk): string | null {
  let protectedRoots: string[] | null = null;
  const getProtectedRoots = (): readonly string[] => {
    if (protectedRoots === null) protectedRoots = protectedRootsOf(host);
    return protectedRoots;
  };
  let cap: number | null = null;
  let entriesCap = 0;
  let used = 0;
  let named = 0;
  const globstar = globstarNamed(parsed.commands);
  for (const c of parsed.commands) {
    if (c.origin === "remote") continue;
    if (CV_PROGRAM.test(c.program)) {
      const frozenAssign = c.assigns.CV_FROZEN;
      const judged = cvJudge(c.args.map(scanWordOf), frozenAssign === undefined ? undefined : scanWordOf(frozenAssign), cv.rewritable);
      if (judged === "freeze") cv.freeze = true;
      else if (judged !== null) return judged.reason;
      continue;
    }
    if (PYTHON_PROGRAM.test(c.program)) bounded.soft ??= pyWalkWhy(host, c, setting);
    if (!SCAN_PROGRAMS.has(c.program)) continue;
    if (cap === null) {
      cap = SCAN_MAX_ENTRIES;
      entriesCap = globMaxEntries(setting);
    }
    // A literal brace list is the words bash makes of it, each judged as typed; its names count against the glob bound.
    const [typed, braced] = braceArgs(c.args.flatMap((w: ShellReadWord) => {
      const word = w.split ? trackedNames(saidWord(told(), c, scanWordOf(w))) : scanWordOf(w);
      return (word.dynamic || word.split ? loopWords(told(), parsed, c, word) : [word]).map((one) => starsAsBash(one, globstar));
    }), entriesCap - named);
    named += braced;
    const args = recursionSpelled(c.program, typed) ? typed.map(setsAsAny) : typed;
    const journal = journalReason(c.program, args);
    if (journal) {
      const globs = cv.rewritable && c.origin === "top" ? journalUnitGlobs(args) : null;
      if (globs !== null) {
        let allExpanded = true;
        const expandedHere: [string, readonly string[]][] = [];
        for (const pat of globs.patterns) {
          const ans = host.fact("hubcost.unit_glob", { user: globs.user, patterns: [pat], cap: JCTL_UNIT_GLOB_CAP });
          if (ans && ans.ok === true && Array.isArray(ans.units) && ans.units.length > 0 && ans.units.length <= JCTL_UNIT_GLOB_CAP) {
            expandedHere.push([pat, ans.units]);
          } else {
            allExpanded = false;
            break;
          }
        }
        if (allExpanded && expandedHere.length === globs.patterns.length) {
          const totalUnits = expandedHere.reduce((acc, [, u]) => acc + u.length, 0);
          if (totalUnits <= JCTL_UNIT_GLOB_CAP) {
            for (const [pat, units] of expandedHere) journalRewrites.set(pat, units);
            const summary = expandedHere.map(([pat, units]) => "`" + pat + "` -> " + units.map((u) => "-u " + u).join(" ")).join(", ");
            advice.push("[fleet] expanded journalctl unit glob (" + summary + "): runs in milliseconds instead of scanning every journal file.");
            continue;
          }
        }
      }
      return journal;
    }
    const gitPath = args.map((w) => gitPathOperand(w)).find((sub) => sub !== null) ?? null;
    let roots = scanRoots(c.program, args, c.piped_from !== null);
    if (roots === null && c.program !== "grep") continue;
    let cwds = cwdCandidates(c);
    if (roots === null && c.program === "grep" && (cwds.length === 0 || (cwds.length === 1 && cwds[0] === null))) {
      const settled = literalCdDir(parsed.commands, c);
      if (settled !== null && cap > 0 && !settled.includes("\u0000")) {
        const listing = host.fact("path.listdir", { path: settled, cap: cap - 1 });
        if (listing.ok) cwds = [settled];
      }
    }
    if (roots === null) {
      const [reason, nextNamed] = grepFileGlobs(host, args, reachedCwds(host, c, cwds, parsed.cwd_unsettled), entriesCap, named, getProtectedRoots, advice);
      named = nextNamed;
      if (reason) return reason;
      continue;
    }
    // `$(git rev-parse --git-path <sub>)` as the literal git-dir folder git names for `<sub>`: resolved from each
    // settled cwd's checkout, the walk judged as that folder under the usual bounds. The substitution itself still
    // walks only the folder git points at (hooks, logs, refs, objects, info and the rest) — a bounded, known walk.
    if (gitPath !== null) {
      const gitDirMemo: Map<string, string | null> = new Map();
      const resolved: (string | null)[] = cwds.map((cwd) => {
        if (cwd === null || cwd.includes("\u0000")) return null;
        const checkout = checkoutOf(host, cwd, gitDirMemo);
        if (checkout === null) return null;
        const gitDir = host.fact("path.stat", { path: pyJoin(checkout, ".git"), follow: true });
        return gitDir.exists ? pyJoin(pyJoin(checkout, ".git"), gitPath) : null;
      });
      roots = resolved.map((p) => (p === null ? scanUnknown("$computed") : scanLiteral(p)));
    }
    const pr = getProtectedRoots();
    // A loop or a group after `cd /room` or `cd "$HOME/..."` leaves the reader no directory. Where straight-line `cd`
    // resolves to an existing directory (with no cd inside loops/branches), use it directly; else judge every dir in `told().dirs`.
    let anyOf: readonly string[] | null = null;
    if (cwds.length === 1 && cwds[0] === null && c.wrapped.every((w: string) => DIR_KEEPING_WRAPPERS.has(w))) {
      if (told().own.has(c)) {
        const linear = told().linearDir.get(c);
        if (linear !== undefined && !linear.includes("\u0000")) {
          const st = host.fact("path.stat", { path: linear, follow: true });
          if (st.exists && st.kind === "dir") cwds = [linear];
          else anyOf = told().dirs;
        } else {
          anyOf = told().dirs;
        }
      } else if (c.cwd !== null && !c.cwd.includes("\u0000") && told().dirs !== null) {
        // Spawned command (e.g. from python heredoc after straight-line `cd /repo\n`): `py_spawns` clears `cwds` when
        // `cd` ended a chain without `&&`, while keeping `c.cwd` set (dynamic `cwd=` in Python sets `c.cwd = null`).
        const normSpawn = pyNormpath(c.cwd);
        const pyLinear = [...told().linearDir.entries()]
          .filter(([cmd]) => cmd.program.startsWith("python"))
          .map(([, dir]) => dir);
        if (pyLinear.length > 0 && pyLinear.every((dir) => dir === normSpawn)) {
          const st = host.fact("path.stat", { path: normSpawn, follow: true });
          if (st.exists && st.kind === "dir") cwds = [normSpawn];
          else anyOf = told().dirs;
        } else if (told().dirs!.includes(normSpawn)) {
          anyOf = told().dirs;
        }
      }
    }
    if (anyOf !== null) cwds = anyOf;
    const paths: (string | null)[] = [];
    const byCwd: Map<string | null, (string | null)[]> = new Map();
    for (const cwd of cwds) {
      const exp = expandScanGlobs(host, c.program, args, cwd, entriesCap, named, pr);
      named = exp.used;
      if (exp.reason !== null) return exp.reason;
      const here: readonly ScanWord[] = exp.viewArgs === null
        ? [scanUnknown("$computed")]
        : (!exp.expanded ? roots : (scanRoots(c.program, exp.viewArgs) || []).concat(exp.names));
      const these = here.map((w) => scanPath(host, w, cwd) ?? scanGlobParent(host, w, cwd, pr));
      byCwd.set(cwd, these);
      paths.push(...these);
    }
    const follows = args.some((w) => w.text === "--follow" || w.text === "--dereference" || w.text === "--dereference-recursive"
      || ((c.program === "find" || c.program === "bfs") && w.text === "-follow")
      || (c.program === "grep" && w.text.startsWith("--") && cpLenGt(w.text, 3) && "--dereference-recursive".startsWith(w.text))
      || (w.text.startsWith("-") && !w.text.startsWith("--") && w.text.slice(1).includes(c.program === "grep" ? "R" : "L")));
    const effective = anyOf !== null ? paths : walkPaths(host, c, byCwd, paths, parsed.cwd_unsettled);
    let atProtected = effective.some((p) => p !== null && scanBroad(p, pr));
    if (!atProtected && effective.some((p) => p === null)) {
      // Roots it cannot settle beside a literal word that names a protected root (`find ~ -maxdepth "$D"`,
      // `grep $OPTS needle ~/.fleet`): the walk it may spell is that root's, so it is judged as named.
      atProtected = cwds.some((cwd) => args.some((w) => scanNamesProtected(host, w, cwd, pr)));
    }
    const depth = shallowScan(c.program, args);
    const maxDepth = depth === null ? explicitMaxDepth(c.program, args) : null;
    if (atProtected && (depth === null || effective.some((p) => p === null))) {
      // A clean leading `-maxdepth 2` on `HOME`/`.fleet`/`.claude`/`.codex` (never `/` or `/home`) is measured at
      // depth 2 against `hub_cost.walk_max_entries`; anything deeper, dynamic, symlink-following, or over cap refuses.
      const pDepth = !follows && !effective.some((p) => p === null)
        && effective.every((p) => p !== null && p !== "/" && p !== "/home")
        ? cleanProtectedDepth(c.program, args) : null;
      if (pDepth !== null) {
        const checked = effective.filter((p): p is string => p !== null);
        if (measuredWalk(host, c.program, checked, new Map(), false, setting, pDepth) === null) continue;
      }
      // A walk of a NAMED protected root (/, /home, HOME, its .fleet/.claude/.codex) whose bound is not proven is the
      // incident's own shape: a decision, refused.
      return protectedWalk(c.program, args);
    }
    if (depth === null) {
      // A walk with no proven -maxdepth 0/1 bound: judged by where it starts (`walkReason`), bounded by `maxDepth` when spelled.
      const unknownCd = c.cwds && c.cwds.length === 0 && c.cwd_unknown_cd ? c.cwd_unknown_cd : null;
      for (const starts of anyOf !== null ? [...byCwd.values()] : [effective]) {
        const walk = walkReason(host, c.program, args, starts, follows, setting, unsettled, maxDepth, bounded, unknownCd, c.cwd_unknown_may_stay === true);
        if (walk !== null) return walk;
      }
      continue;
    }
    if (paths.some((p) => p === null)) {
      // A shallow find whose root the scan cannot resolve reads one listing at most: noted, never refused.
      unsettled.push(["recursive", unsettledWalk(c.program), undefined, "unresolved-root"]);
      continue;
    }
    if (!follows && !atProtected) continue;
    for (const path of paths as string[]) {
      used += 1;
      if (used > cap) return "shallow metadata work exceeds the " + String(cap) + " entry bound";
      if (depth) {
        const entries = host.fact("path.entries", path);
        if (entries === null) {
          unsettled.push(["root-metadata", "shallow metadata work is unknown: root metadata is unavailable", "path.entries", "unavailable"]);
          // The roots after it are still measured against the cap.
          continue;
        }
        used += entries;
        if (used > cap) return "shallow metadata work exceeds the " + String(cap) + " entry bound";
      }
    }
  }
  return null;
}

/** `SEARCH_TOOLS`: the harness's built-in search tools, as the rungs read their names (Devin's mapped by its adapter). */
const SEARCH_TOOLS: readonly string[] = ["Grep", "Glob"];

/** `_glob_head`: the literal directory an absolute glob pattern opens with. */
function globHead(pattern: string): string {
  const at = ["*", "?", "[", "{"].map((ch) => pattern.indexOf(ch)).filter((i) => i >= 0);
  const cut = at.length ? Math.min(...at) : pattern.length;
  return pyDirname(pattern.slice(0, cut)) || "/";
}

/** `search_tool_reason`: why a built-in search tool's call is refused, or null; its root judged by `rootsReason`, the
 *  shell walk's own rule, after the protected roots' own check. A root it cannot read or resolve is noted, never refused. */
function searchToolReason(host: Host, tool: string, cwd: string | null, setting: (key: string) => Json,
  unsettled: Unsettled[]): string | null {
  const raw = host.fact("payload", "tool_input");
  const given: { readonly [key: string]: Json } = raw !== null && typeof raw === "object" && !Array.isArray(raw)
    ? raw as { readonly [key: string]: Json } : {};
  const path = given["path"];
  if (path !== undefined && path !== null && typeof path !== "string") {
    unsettled.push(["recursive", unsettledWalk(tool), "payload", "non-string-path"]);
    return null;
  }
  let text: string | null = typeof path === "string" && path !== "" ? path : null;
  if (tool === "Glob") {
    const pattern = given["pattern"];
    if (typeof pattern === "string" && !pattern.includes("**")) return null;
    if (typeof pattern === "string" && pattern.startsWith("/")) text = globHead(pattern);
  }
  if (!text) text = ".";
  const home = host.fact("env", "HOME");
  if (home && (text === "~" || text.startsWith("~/"))) text = home + text.slice(1);
  if (!text.startsWith("/") && cwd === null) {
    unsettled.push(["recursive", unsettledWalk(tool), "payload", "missing-cwd"]);
    return null;
  }
  const joined = pyJoin(cwd || "/", text);
  if (joined.includes("\u0000")) {
    unsettled.push(["recursive", unsettledWalk(tool), "payload", "nul-path"]);
    return null;
  }
  const st = host.fact("path.stat", { path: joined, follow: true });
  if (st.error === "ENOENT") return null;
  if (st.error !== null) {
    unsettled.push(["recursive", unsettledWalk(tool), "path.stat", st.error]);
    return null;
  }
  if (st.kind !== "dir") return null;
  const root = host.fact("path.realpath", joined);
  if (typeof root !== "string") throw SCAN_DEFER;
  if (scanBroad(root, protectedRootsOf(host))) return protectedWalk(tool);
  return rootsReason(host, tool, [root], false, setting, unsettled);
}

/** Judge a built-in search by the same root evidence as a shell walk. */
function judgeSearchTool(facts: Facts, host: Host, setting: (key: string) => Json, unsettled: Unsettled[]): Verdict {
  const tool = facts.tool as string;
  let reason: string | null = null;
  try {
    reason = searchToolReason(host, tool, facts.cwd, setting, unsettled);
  } catch (raised) {
    if (raised !== SCAN_DEFER) throw raised;
    unsettled.push(["recursive", unsettledWalk(tool), "path.realpath", "unreadable"]);
  }
  if (reason !== null) {
    reason = "Refused before traversal: " + reason + ". A built-in " + tool + " walks every file under its root, as `rg` "
      + "does, so on the hub it starts only from a root inside one git checkout: give it a `path` inside the clone or "
      + "worktree you work in, or a subdirectory of it. A search across checkouts runs on a node: "
      + "`fab test --repo <checkout> -- rg -n PATTERN <dir>`.";
    if (setting("hub_cost.refuse") !== "observe") return { kind: "refuse", reason };
  }
  const loose = scanNotes(host, unsettled, reason, "search");
  if (loose.notes.length === 0) return { kind: "abstain" };
  return { kind: "rewrite", note: loose.notes.join("\n"), effects: loose.effects };
}

/** `scan_refusal`'s texts around a reason, naming each cap as Python prints the setting. */
function scanRefusal(reason: string, scanMax: Json, globMax: Json, ready?: string): Verdict {
  if (reason.startsWith(CV_MARK) || reason.startsWith("`journalctl")) {
    return { kind: "refuse", reason: "Refused before exec: " + reason + "." };
  }
  if (reason.endsWith(WALK_MARK)) {
    return {
      kind: "refuse",
      reason: ready ? "Refused before traversal. Run instead: " + ready + ". Why: " + reason
        + "; on the hub a recursive walk starts only inside one git checkout."
        : "Refused before traversal: " + reason + ". On the hub a recursive walk starts only from a root that resolves "
        + "inside one git checkout. Inside a repo, `git grep -n PATTERN -- PATH` or `git ls-files PATH` reads "
        + "the index, never the tree; or name the walk's root as a literal path inside the checkout. "
        + (reason.includes(OUTSIDE_GIT + TRANSCRIPTS) ? "Transcripts have their own index: `cv search QUERY` finds the session, `cv show <id>` reads it"
          : reason.includes(OUTSIDE_GIT + HIDDEN) ? "Here, name the files"
          : reason.includes(OUTSIDE_GIT) ? "For files no checkout holds, name the files, or run it on a node: " + STAGED
          : "Run a heavy read on a node: `fab test --repo <path> -- <cmd>`") + ". A read of files named by a variable is not "
        + "a walk: drop -r (`grep -n PATTERN \"$f\"`)."
        + (reason.startsWith("`du`") ? " To size a large folder, read what the disk watch already counted (`journalctl --user -u drive-map-check.service -n 40`)." : ""),
    };
  }
  if (reason.includes("(the glob entry bound)")) {
    return {
      kind: "refuse",
      reason: "Refused before expansion: " + reason + "; the glob entry bound=" + pyStr(globMax)
        + ". A glob is a file list, so naming the files or a narrower glob is the bound.",
    };
  }
  return {
    kind: "refuse",
    reason: "Refused before traversal: " + reason + " (hub_cost.scan_max_entries=" + pyStr(scanMax)
      + "). " + (reason.startsWith("`find`") ? "A file of the code, by name: `git ls-files | grep -F NAME` in your checkout. " : "")
      + "Narrow the root to the needed subdirectory or explicit files, or "
      + (reason.startsWith("shallow metadata work exceeds")
        ? "list the one folder with `ls -A ROOT` (`find ROOT -maxdepth 0` reads the root alone). "
        : "use a metadata-only `find ROOT -maxdepth 0` / `find ROOT -maxdepth 1` within this bound. ")
      + "-newermt filters results, not traversal; "
      + "head, timeout and du --max-depth do not bound traversal. For off-hub work, stage only "
      + "the required input: " + STAGED + "; this does not "
      + "make the hub filesystem available on a node.",
  };
}

/** One scan the rule could not bound: [branch, note text, optional failing fact, optional concise cause token]. */
type Unsettled = readonly [string, string, string?, string?];

function scanNotes(host: Host, unsettled: readonly Unsettled[], observed: string | null, branch: "search" | "cv") {
  const notes: string[] = [];
  const effects: Effect[] = [];
  if (!unsettled.length && !observed) return { notes, effects };
  const prefix = String(host.fact("friction.bypass_prefix"));
  const session = stringOrNull(host.fact("payload", "session_id"));
  const count = (kind: string, branch: string, fact?: string, cause?: string): string => {
    const reason = prefix + kind + "." + descriptor.id;
    const facts: { [k: string]: Json } = { branch };
    if (fact) facts["fact"] = fact;
    if (cause) facts["cause"] = cause;
    effects.push({ op: "friction_record", args: { guard: "argv-guard", reason, session, facts } });
    return reason;
  };
  if (unsettled.length) {
    const first = unsettled[0];
    const reason = count("guard-unsettled", first[0], first[2], first[3]);
    notes.push("[fleet argv-guard] NOTE: " + descriptor.id + " could not settle this call (" + dedupe(unsettled.map((u) => u[1])).join("; ")
      + "); call allowed, an unsettled guard never refuses. Counted as " + reason + ".");
  }
  if (observed) {
    count("observe", branch);
    notes.push("[fleet] hub-cost observe (hub_cost.refuse=observe): would refuse — " + observed.replace(/\s+/g, " ").slice(0, 300));
  }
  return { notes, effects };
}

/** posixpath.normpath. */
function pyNormpath(path: string): string {
  if (path === "") return ".";
  const initial = path.startsWith("//") && !path.startsWith("///") ? 2 : (path.startsWith("/") ? 1 : 0);
  const comps: string[] = [];
  for (const comp of path.split("/")) {
    if (comp === "" || comp === ".") continue;
    if (comp !== ".." || (initial === 0 && comps.length === 0) || comps[comps.length - 1] === "..") {
      comps.push(comp);
    } else if (comps.length > 0) {
      comps.pop();
    }
  }
  const joined = "/".repeat(initial) + comps.join("/");
  return joined === "" ? "." : joined;
}

function utf8DecodeStrict(bytes: readonly number[]): string | null {
  let out = "";
  let i = 0;
  while (i < bytes.length) {
    const b0 = bytes[i];
    if (b0 < 0x80) {
      out += String.fromCharCode(b0);
      i += 1;
    } else if (b0 >= 0xc2 && b0 <= 0xdf) {
      if (i + 1 >= bytes.length) return null;
      const b1 = bytes[i + 1];
      if ((b1 & 0xc0) !== 0x80) return null;
      out += String.fromCodePoint(((b0 & 0x1f) << 6) | (b1 & 0x3f));
      i += 2;
    } else if (b0 >= 0xe0 && b0 <= 0xef) {
      if (i + 2 >= bytes.length) return null;
      const b1 = bytes[i + 1];
      const b2 = bytes[i + 2];
      if ((b1 & 0xc0) !== 0x80 || (b2 & 0xc0) !== 0x80) return null;
      const cp = ((b0 & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (b2 & 0x3f);
      if (cp < 0x800 || (cp >= 0xd800 && cp <= 0xdfff)) return null;
      out += String.fromCodePoint(cp);
      i += 3;
    } else if (b0 >= 0xf0 && b0 <= 0xf4) {
      if (i + 3 >= bytes.length) return null;
      const b1 = bytes[i + 1];
      const b2 = bytes[i + 2];
      const b3 = bytes[i + 3];
      if ((b1 & 0xc0) !== 0x80 || (b2 & 0xc0) !== 0x80 || (b3 & 0xc0) !== 0x80) return null;
      const cp = ((b0 & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((b2 & 0x3f) << 6) | (b3 & 0x3f);
      if (cp < 0x10000 || cp > 0x10ffff) return null;
      out += String.fromCodePoint(cp);
      i += 4;
    } else {
      return null;
    }
  }
  return out;
}

type PyTok =
  | { readonly k: "id"; readonly v: string }
  | { readonly k: "str"; readonly v: string }
  | { readonly k: "bytes"; readonly v: readonly number[] }
  | { readonly k: "fstr" | "(" | ")" | "[" | "]" | "{" | "}" | "," | "." | "=" | "**" | ";" | "nl" | "other" };

const PY_SPAWN_APIS: ReadonlySet<string> = new Set([
  "subprocess.run", "subprocess.call", "subprocess.check_call", "subprocess.check_output",
  "subprocess.Popen", "subprocess.getoutput", "subprocess.getstatusoutput",
  "os.system", "os.popen",
  "os.execv", "os.execve", "os.execvp", "os.execvpe",
  "os.spawnv", "os.spawnve", "os.spawnvp", "os.spawnvpe",
  "os.posix_spawn", "os.posix_spawnp",
  "os.execl", "os.execle", "os.execlp", "os.execlpe",
  "os.spawnl", "os.spawnle", "os.spawnlp", "os.spawnlpe",
]);

function parsePyStrPrefix(word: string): { readonly raw: boolean; readonly bytes: boolean; readonly fmt: boolean } | null {
  switch (word.toLowerCase()) {
    case "r": return { raw: true, bytes: false, fmt: false };
    case "u": return { raw: false, bytes: false, fmt: false };
    case "b": return { raw: false, bytes: true, fmt: false };
    case "rb": case "br": return { raw: true, bytes: true, fmt: false };
    case "f": case "t": return { raw: false, bytes: false, fmt: true };
    case "rf": case "fr": case "rt": case "tr": return { raw: true, bytes: false, fmt: true };
    default: return null;
  }
}

function pyHexVal(code: number): number {
  if (code >= 48 && code <= 57) return code - 48;
  if (code >= 97 && code <= 102) return code - 87;
  if (code >= 65 && code <= 70) return code - 55;
  return -1;
}

function scanPyFExpr(src: string, start: number): readonly [number, number] | null {
  const n = src.length;
  let i = start;
  let depth = 0;
  let exprEnd = -1;
  while (i < n) {
    const ch = src[i];
    if (exprEnd >= 0) {
      if (ch === "{") { depth += 1; i += 1; }
      else if (ch === "}") { if (depth === 0) return [exprEnd, i + 1]; depth -= 1; i += 1; }
      else if (ch === "\\") { i += 2; }
      else { i += 1; }
      continue;
    }
    if (ch === "#") {
      while (i < n && src[i] !== "\n" && src[i] !== "\r") i += 1;
      continue;
    }
    if (ch === "'" || ch === "\"") {
      const tri = i + 2 < n && src[i + 1] === ch && src[i + 2] === ch;
      i += tri ? 3 : 1;
      let closed = false;
      while (i < n) {
        if (src[i] === "\\") { i += 2; continue; }
        if (src[i] === ch && (!tri || (i + 2 < n && src[i + 1] === ch && src[i + 2] === ch))) {
          i += tri ? 3 : 1;
          closed = true;
          break;
        }
        i += 1;
      }
      if (!closed) return null;
      continue;
    }
    if (ch === "(" || ch === "[" || ch === "{") { depth += 1; i += 1; }
    else if (ch === ")" || ch === "]") { if (depth === 0) return null; depth -= 1; i += 1; }
    else if (ch === "}") { if (depth === 0) return [i, i + 1]; depth -= 1; i += 1; }
    else if (ch === "!" && depth === 0 && src[i + 1] !== "=") { exprEnd = i; i += 1; }
    else if (ch === ":" && depth === 0 && src[i + 1] !== "=") { exprEnd = i; i += 1; }
    else { i += 1; }
  }
  return null;
}

function lexPyFString(src: string, start: number, quote: string, triple: boolean, fexprs: PyTok[][]): number | null {
  const n = src.length;
  const delimLen = triple ? 3 : 1;
  let i = start;
  while (i < n) {
    const ch = src[i];
    if (!triple && (ch === "\n" || ch === "\r")) return null;
    if (ch === quote && (!triple || (i + 2 < n && src[i + 1] === quote && src[i + 2] === quote))) {
      return i + delimLen;
    }
    if (ch === "\\") {
      if (i + 1 >= n) return null;
      i += 2;
      continue;
    }
    if (ch === "{") {
      if (src[i + 1] === "{") { i += 2; continue; }
      const span = scanPyFExpr(src, i + 1);
      if (span === null) return null;
      let exprSrc = src.slice(i + 1, span[0]).trimEnd();
      if (exprSrc.endsWith("=")) exprSrc = exprSrc.slice(0, -1);
      if (exprSrc.trim() !== "") {
        const inner = tokenizePy(exprSrc);
        if (inner === null) return null;
        fexprs.push(inner[0]);
        for (const nested of inner[1]) fexprs.push(nested);
      }
      i = span[1];
      continue;
    }
    if (ch === "}") {
      if (src[i + 1] === "}") { i += 2; continue; }
      return null;
    }
    i += 1;
  }
  return null;
}

function lexPyString(
  src: string,
  start: number,
  isRaw: boolean,
  isBytes: boolean,
  isFmt: boolean,
  fexprs: PyTok[][],
): readonly [PyTok, number] | null {
  const n = src.length;
  const quote = src[start];
  const triple = start + 2 < n && src[start + 1] === quote && src[start + 2] === quote;
  const delimLen = triple ? 3 : 1;
  let i = start + delimLen;
  if (isFmt) {
    const end = lexPyFString(src, i, quote, triple, fexprs);
    return end === null ? null : [{ k: "fstr" }, end];
  }
  const bodyStart = i;
  let outStr = "";
  const outBytes: number[] = [];
  const pushByte = (b: number): void => {
    if (isBytes) outBytes.push(b);
    else outStr += String.fromCharCode(b);
  };
  while (i < n) {
    const ch = src[i];
    if (!triple && (ch === "\n" || ch === "\r")) return null;
    if (ch === quote && (!triple || (i + 2 < n && src[i + 1] === quote && src[i + 2] === quote))) {
      const end = i + delimLen;
      if (isRaw) {
        const rawBody = src.slice(bodyStart, i);
        if (isBytes) {
          const rawBytes: number[] = [];
          for (let k = 0; k < rawBody.length; k++) {
            const c = rawBody.charCodeAt(k);
            if (c >= 0x80) return null;
            rawBytes.push(c);
          }
          return [{ k: "bytes", v: rawBytes }, end];
        }
        return [{ k: "str", v: rawBody }, end];
      }
      return [isBytes ? { k: "bytes", v: outBytes } : { k: "str", v: outStr }, end];
    }
    if (ch === "\\") {
      if (i + 1 >= n) return null;
      if (isRaw) { i += 2; continue; }
      const esc = src[i + 1];
      i += 2;
      if (esc === "\n") continue;
      if (esc === "\r") { if (src[i] === "\n") i += 1; continue; }
      if (esc === "\\") { pushByte(92); continue; }
      if (esc === "'") { pushByte(39); continue; }
      if (esc === "\"") { pushByte(34); continue; }
      if (esc === "a") { pushByte(7); continue; }
      if (esc === "b") { pushByte(8); continue; }
      if (esc === "f") { pushByte(12); continue; }
      if (esc === "n") { pushByte(10); continue; }
      if (esc === "r") { pushByte(13); continue; }
      if (esc === "t") { pushByte(9); continue; }
      if (esc === "v") { pushByte(11); continue; }
      if (esc >= "0" && esc <= "7") {
        let val = esc.charCodeAt(0) - 48;
        for (let k = 0; k < 2 && i < n && src[i] >= "0" && src[i] <= "7"; k++) {
          val = val * 8 + (src.charCodeAt(i) - 48);
          i += 1;
        }
        if (isBytes) outBytes.push(val & 0xff);
        else outStr += String.fromCodePoint(val);
        continue;
      }
      if (esc === "x") {
        if (i + 2 > n) return null;
        const hi = pyHexVal(src.charCodeAt(i));
        const lo = pyHexVal(src.charCodeAt(i + 1));
        if (hi < 0 || lo < 0) return null;
        i += 2;
        pushByte((hi << 4) | lo);
        continue;
      }
      if ((esc === "u" || esc === "U") && !isBytes) {
        const digits = esc === "u" ? 4 : 8;
        if (i + digits > n) return null;
        let val = 0;
        for (let k = 0; k < digits; k++) {
          const d = pyHexVal(src.charCodeAt(i + k));
          if (d < 0) return null;
          val = (val << 4) | d;
        }
        i += digits;
        if (val > 0x10ffff) return null;
        outStr += String.fromCodePoint(val);
        continue;
      }
      if (esc === "N" && !isBytes) return null;
      if (isBytes) {
        const code = esc.charCodeAt(0);
        if (code >= 0x80) return null;
        outBytes.push(92, code);
      } else {
        outStr += "\\" + esc;
      }
      continue;
    }
    const code = src.charCodeAt(i);
    if (isBytes) {
      if (code >= 0x80) return null;
      if (!isRaw) outBytes.push(code);
    } else if (!isRaw) {
      outStr += ch;
    }
    i += 1;
  }
  return null;
}

function isPyIdStart(ch: string, code: number): boolean {
  if (code < 0x80) return (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || code === 95;
  return !PY_SPACE_RE.test(ch);
}

function isPyIdCont(ch: string, code: number): boolean {
  if (code < 0x80) return (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || (code >= 48 && code <= 57) || code === 95;
  return !PY_SPACE_RE.test(ch);
}

function tokenizePy(src: string): readonly [PyTok[], PyTok[][]] | null {
  const n = src.length;
  let i = 0;
  const toks: PyTok[] = [];
  const fexprs: PyTok[][] = [];
  const stack: string[] = [];
  while (i < n) {
    const ch = src[i];
    const code = src.charCodeAt(i);
    if (ch === " " || ch === "\t" || ch === "\x0c") { i += 1; continue; }
    if (ch === "\\") {
      if (src[i + 1] === "\n") { i += 2; continue; }
      if (src[i + 1] === "\r" && src[i + 2] === "\n") { i += 3; continue; }
      return null;
    }
    if (ch === "#") {
      while (i < n && src[i] !== "\n" && src[i] !== "\r") i += 1;
      continue;
    }
    if (ch === "\n" || ch === "\r") {
      i += (ch === "\r" && src[i + 1] === "\n") ? 2 : 1;
      if (stack.length === 0) toks.push({ k: "nl" });
      continue;
    }
    if (ch === "'" || ch === "\"") {
      const res = lexPyString(src, i, false, false, false, fexprs);
      if (res === null) return null;
      toks.push(res[0]);
      i = res[1];
      continue;
    }
    if (isPyIdStart(ch, code)) {
      const start = i;
      i += 1;
      while (i < n && isPyIdCont(src[i], src.charCodeAt(i))) i += 1;
      const word = src.slice(start, i);
      if (i < n && (src[i] === "'" || src[i] === "\"")) {
        const pref = parsePyStrPrefix(word);
        if (pref === null) return null;
        const res = lexPyString(src, i, pref.raw, pref.bytes, pref.fmt, fexprs);
        if (res === null) return null;
        toks.push(res[0]);
        i = res[1];
        continue;
      }
      toks.push({ k: "id", v: word.normalize("NFKC") });
      continue;
    }
    if (code >= 48 && code <= 57) {
      while (i < n && (isPyIdCont(src[i], src.charCodeAt(i)) || src[i] === ".")) i += 1;
      toks.push({ k: "other" });
      continue;
    }
    if (ch === "(") { stack.push(")"); toks.push({ k: "(" }); i += 1; continue; }
    if (ch === "[") { stack.push("]"); toks.push({ k: "[" }); i += 1; continue; }
    if (ch === "{") { stack.push("}"); toks.push({ k: "{" }); i += 1; continue; }
    if (ch === ")" || ch === "]" || ch === "}") {
      if (stack.pop() !== ch) return null;
      toks.push({ k: ch });
      i += 1;
      continue;
    }
    if (ch === "," || ch === "." || ch === ";") { toks.push({ k: ch }); i += 1; continue; }
    if (ch === "=") {
      if (src[i + 1] === "=") { toks.push({ k: "other" }); i += 2; }
      else { toks.push({ k: "=" }); i += 1; }
      continue;
    }
    if (":!<>+-*/%&|^@".includes(ch)) {
      const tri = src.slice(i, i + 3);
      if (tri === "**=" || tri === "//=" || tri === "<<=" || tri === ">>=") {
        toks.push({ k: "other" }); i += 3;
      } else if (ch === "*" && src[i + 1] === "*") {
        toks.push({ k: "**" }); i += 2;
      } else if (src[i + 1] === "=" || (ch === "/" && src[i + 1] === "/") || (ch === "<" && src[i + 1] === "<")
        || (ch === ">" && src[i + 1] === ">") || (ch === "-" && src[i + 1] === ">")) {
        toks.push({ k: "other" }); i += 2;
      } else {
        toks.push({ k: "other" }); i += 1;
      }
      continue;
    }
    if (ch === "~") { toks.push({ k: "other" }); i += 1; continue; }
    return null;
  }
  return stack.length === 0 ? [toks, fexprs] : null;
}

function readPyDotted(toks: readonly PyTok[], i: number): readonly [string, number] | null {
  const first = toks[i];
  if (!first || first.k !== "id") return null;
  let out = first.v;
  i += 1;
  while (i + 1 < toks.length && toks[i].k === "." && toks[i + 1].k === "id") {
    out += "." + (toks[i + 1] as { readonly k: "id"; readonly v: string }).v;
    i += 2;
  }
  return [out, i];
}

function collectPyImports(toks: readonly PyTok[], imports: Map<string, string>): void {
  const n = toks.length;
  let i = 0;
  while (i < n) {
    const t = toks[i];
    if (t.k === "id" && t.v === "import") {
      i += 1;
      for (;;) {
        const dot = readPyDotted(toks, i);
        if (dot === null) break;
        const dotted = dot[0];
        i = dot[1];
        let alias: string | null = null;
        if (i + 1 < n && toks[i].k === "id" && (toks[i] as { readonly v: string }).v === "as" && toks[i + 1].k === "id") {
          alias = (toks[i + 1] as { readonly v: string }).v;
          i += 2;
        }
        if (dotted === "os" || dotted === "subprocess") imports.set(alias || dotted, dotted);
        if (i < n && toks[i].k === ",") i += 1;
        else break;
      }
      continue;
    }
    if (t.k === "id" && t.v === "from") {
      let j = i + 1;
      while (j < n && toks[j].k === ".") j += 1;
      const dot = readPyDotted(toks, j);
      if (dot === null) { i += 1; continue; }
      const mod = dot[0];
      const afterMod = dot[1];
      if (afterMod >= n || toks[afterMod].k !== "id" || (toks[afterMod] as { readonly v: string }).v !== "import") {
        i += 1;
        continue;
      }
      i = afterMod + 1;
      const parens = i < n && toks[i].k === "(";
      if (parens) i += 1;
      while (i < n) {
        if (parens && toks[i].k === ")") { i += 1; break; }
        if (!parens && (toks[i].k === "nl" || toks[i].k === ";")) break;
        if (toks[i].k !== "id") {
          if (toks[i].k === ",") { i += 1; continue; }
          break;
        }
        const name = (toks[i] as { readonly v: string }).v;
        i += 1;
        let alias: string | null = null;
        if (i + 1 < n && toks[i].k === "id" && (toks[i] as { readonly v: string }).v === "as" && toks[i + 1].k === "id") {
          alias = (toks[i + 1] as { readonly v: string }).v;
          i += 2;
        }
        if (mod === "os" || mod === "subprocess") imports.set(alias || name, mod + "." + name);
        if (i < n && toks[i].k === ",") i += 1;
        else if (!parens) break;
      }
      continue;
    }
    i += 1;
  }
}

type PyExpr =
  | { readonly k: "str"; readonly v: string }
  | { readonly k: "true" }
  | { readonly k: "list"; readonly elts: readonly PyExpr[] }
  | { readonly k: "dyn" };

interface PyCall {
  readonly api: string;
  readonly args: readonly PyExpr[];
  readonly keywords: readonly (readonly [string | null, PyExpr])[];
}

function pyExprAsWord(expr: PyExpr): ShellReadWord {
  if (expr.k === "str") return { text: expr.v, dynamic: false, glob: false, literal_prefix: null, split: false };
  return { text: "$computed", dynamic: true, glob: false, literal_prefix: null, split: false };
}

function pyMatchingClose(toks: readonly PyTok[], openAt: number): number {
  let depth = 0;
  for (let idx = openAt; idx < toks.length; idx++) {
    const k = toks[idx].k;
    if (k === "(" || k === "[" || k === "{") depth += 1;
    else if (k === ")" || k === "]" || k === "}") {
      depth -= 1;
      if (depth === 0) return idx;
      if (depth < 0) return -1;
    }
  }
  return -1;
}

function pySplitTopCommas(slice: readonly PyTok[]): PyTok[][] {
  const parts: PyTok[][] = [];
  let depth = 0;
  let start = 0;
  for (let idx = 0; idx < slice.length; idx++) {
    const k = slice[idx].k;
    if (k === "(" || k === "[" || k === "{") depth += 1;
    else if (k === ")" || k === "]" || k === "}") depth = Math.max(0, depth - 1);
    else if (k === "," && depth === 0) {
      parts.push(slice.slice(start, idx));
      start = idx + 1;
    }
  }
  if (start < slice.length) parts.push(slice.slice(start));
  return parts;
}

function pyHasTop(slice: readonly PyTok[], target: "," | "for"): boolean {
  let depth = 0;
  for (const t of slice) {
    if (t.k === "(" || t.k === "[" || t.k === "{") depth += 1;
    else if (t.k === ")" || t.k === "]" || t.k === "}") depth = Math.max(0, depth - 1);
    else if (depth === 0) {
      if (target === "," && t.k === ",") return true;
      if (target === "for" && t.k === "id" && t.v === "for") return true;
    }
  }
  return false;
}

function parsePyExpr(slice: readonly PyTok[]): PyExpr | null {
  if (slice.length === 0) return { k: "dyn" };
  if (slice[0].k === "(" && pyMatchingClose(slice, 0) === slice.length - 1) {
    const inner = slice.slice(1, -1);
    if (inner.length === 0) return { k: "list", elts: [] };
    if (pyHasTop(inner, "for")) return { k: "dyn" };
    if (!pyHasTop(inner, ",")) return parsePyExpr(inner);
    const elts: PyExpr[] = [];
    for (const part of pySplitTopCommas(inner)) {
      const e = parsePyExpr(part);
      if (e === null) return null;
      elts.push(e);
    }
    return { k: "list", elts };
  }
  if (slice[0].k === "[" && pyMatchingClose(slice, 0) === slice.length - 1) {
    const inner = slice.slice(1, -1);
    if (inner.length === 0) return { k: "list", elts: [] };
    if (pyHasTop(inner, "for")) return { k: "dyn" };
    const elts: PyExpr[] = [];
    for (const part of pySplitTopCommas(inner)) {
      const e = parsePyExpr(part);
      if (e === null) return null;
      elts.push(e);
    }
    return { k: "list", elts };
  }
  if (slice.length === 1 && slice[0].k === "id" && slice[0].v === "True") return { k: "true" };
  if (slice.every((t) => t.k === "str")) {
    return { k: "str", v: slice.map((t) => (t as { readonly v: string }).v).join("") };
  }
  if (slice.every((t) => t.k === "bytes")) {
    const joined: number[] = [];
    for (const t of slice) {
      for (const b of (t as { readonly v: readonly number[] }).v) joined.push(b);
    }
    const text = utf8DecodeStrict(joined);
    return text === null ? null : { k: "str", v: text };
  }
  if (slice.every((t) => t.k === "str" || t.k === "bytes")) return null;
  return { k: "dyn" };
}

function parsePyCallArgs(inner: readonly PyTok[], api: string): PyCall | null {
  const args: PyExpr[] = [];
  const keywords: [string | null, PyExpr][] = [];
  for (const part of pySplitTopCommas(inner)) {
    if (part.length === 0) continue;
    if (part[0].k === "**") {
      const e = parsePyExpr(part.slice(1));
      if (e === null) return null;
      keywords.push([null, e]);
    } else if (part.length >= 2 && part[0].k === "id" && part[1].k === "=") {
      const e = parsePyExpr(part.slice(2));
      if (e === null) return null;
      keywords.push([part[0].v, e]);
    } else {
      const e = parsePyExpr(part);
      if (e === null) return null;
      args.push(e);
    }
  }
  return { api, args, keywords };
}

function findPyCalls(toks: readonly PyTok[], imports: ReadonlyMap<string, string>, out: PyCall[]): boolean {
  const n = toks.length;
  for (let i = 0; i < n; i++) {
    const prev = i > 0 ? toks[i - 1] : null;
    if (i + 3 < n && (prev === null || prev.k !== ".") && toks[i].k === "id" && toks[i + 1].k === "."
      && toks[i + 2].k === "id" && toks[i + 3].k === "(") {
      const obj = (toks[i] as { readonly v: string }).v;
      const attr = (toks[i + 2] as { readonly v: string }).v;
      const mod = imports.get(obj);
      if (mod !== undefined) {
        const api = mod + "." + attr;
        if (PY_SPAWN_APIS.has(api)) {
          const close = pyMatchingClose(toks, i + 3);
          if (close < 0) return false;
          const call = parsePyCallArgs(toks.slice(i + 4, close), api);
          if (call === null) return false;
          out.push(call);
        }
      }
      continue;
    }
    if (i + 1 < n && (prev === null || (prev.k !== "." && !(prev.k === "id" && (prev.v === "def" || prev.v === "class" || prev.v === "case"))))
      && toks[i].k === "id" && toks[i + 1].k === "(") {
      const fn = (toks[i] as { readonly v: string }).v;
      const api = imports.get(fn);
      if (api !== undefined && PY_SPAWN_APIS.has(api)) {
        const close = pyMatchingClose(toks, i + 1);
        if (close < 0) return false;
        const call = parsePyCallArgs(toks.slice(i + 2, close), api);
        if (call === null) return false;
        out.push(call);
      }
    }
  }
  return true;
}

function pyCallArg(call: PyCall, index: number, keyword: string): PyExpr | null {
  if (index < call.args.length) return call.args[index];
  for (const [k, v] of call.keywords) if (k === keyword) return v;
  return null;
}

function pyCallKw(call: PyCall, keyword: string): PyExpr | null {
  for (const [k, v] of call.keywords) if (k === keyword) return v;
  return null;
}

function decodePySpawn(call: PyCall): readonly [ShellReadWord[] | null, string | null, boolean] {
  const dot = call.api.indexOf(".");
  const mod = dot >= 0 ? call.api.slice(0, dot) : call.api;
  const name = dot >= 0 ? call.api.slice(dot + 1) : "";
  const shellKw = pyCallKw(call, "shell");
  const shell = shellKw !== null && shellKw.k === "true";
  let pathExpr: PyExpr | null = null;
  let vecExpr: PyExpr | null = null;
  let replacedEnv = false;
  let words: ShellReadWord[] | null = null;

  if (mod === "subprocess" && (name === "run" || name === "call" || name === "check_call" || name === "check_output" || name === "Popen")) {
    vecExpr = pyCallArg(call, 0, "args");
    pathExpr = pyCallKw(call, "executable");
  } else if (call.api === "subprocess.getoutput" || call.api === "subprocess.getstatusoutput" || call.api === "os.system" || call.api === "os.popen") {
    const kw = call.api === "os.system" ? "command" : "cmd";
    const arg = pyCallArg(call, 0, kw);
    const w = arg === null ? pyExprAsWord({ k: "dyn" }) : pyExprAsWord(arg);
    return !w.dynamic ? [null, w.text, false] : [null, null, false];
  } else if (mod === "os" && (name === "execv" || name === "execve" || name === "execvp" || name === "execvpe"
    || name === "spawnv" || name === "spawnve" || name === "spawnvp" || name === "spawnvpe"
    || name === "posix_spawn" || name === "posix_spawnp")) {
    const offset = name.startsWith("spawn") ? 1 : 0;
    pathExpr = pyCallArg(call, offset, (name === "execvp" || name === "execvpe") ? "file" : "path");
    vecExpr = pyCallArg(call, offset + 1, name.startsWith("posix_spawn") ? "argv" : "args");
    replacedEnv = name.endsWith("e") || name.startsWith("posix_spawn");
  } else if (mod === "os" && (name === "execl" || name === "execle" || name === "execlp" || name === "execlpe"
    || name === "spawnl" || name === "spawnle" || name === "spawnlp" || name === "spawnlpe")) {
    const offset = name.startsWith("spawn") ? 1 : 0;
    pathExpr = pyCallArg(call, offset, "path");
    replacedEnv = name.endsWith("e");
    const end = replacedEnv ? Math.max(0, call.args.length - 1) : call.args.length;
    const start = Math.min(offset + 1, end);
    words = call.args.slice(start, end).map(pyExprAsWord);
  } else {
    return [null, null, false];
  }

  if (call.keywords.some(([k]) => k === "env")) replacedEnv = true;
  if (vecExpr !== null && vecExpr.k === "list") {
    words = vecExpr.elts.map(pyExprAsWord);
  } else if (vecExpr !== null) {
    const text = pyExprAsWord(vecExpr);
    if (!text.dynamic) {
      if (pathExpr !== null && !shell) words = [text];
      else return [null, text.text, replacedEnv];
    }
  }
  if (words === null || words.length === 0) return [null, null, replacedEnv];
  if (shell) return !words[0].dynamic ? [null, words[0].text, replacedEnv] : [null, null, replacedEnv];
  if (pathExpr !== null) {
    const exe = pyExprAsWord(pathExpr);
    if (!exe.dynamic) words[0] = exe;
  }
  return [words, null, replacedEnv];
}

function pyScriptSpawns(host: Host, parsed: ShellRead, unsettled: Unsettled[], only?: ReadonlySet<number>): ShellCommand[] {
  const out: ShellCommand[] = [];
  let home: string | null = null;
  for (const [index, [lang, src]] of parsed.scripts.entries()) {
    if (only !== undefined && !only.has(index)) continue;
    if (!lang.startsWith("python")) continue;
    const owners = parsed.commands.filter((c) => c.program === lang && (
      (c.stdin_body !== null && c.stdin_body[0] === src) || c.args.some((w) => w.text === src)
    ));
    if (owners.length === 0) continue;
    const owner = owners[0];
    // As the reader's `script_spawns_one`: past control flow the body's folder is one only when every command holding it says so.
    const ownerUnsettled = owner.cwd_unsettled || (parsed.cwd_unsettled
      && !owners.every((c) => c.cwds.length === 1 && c.cwds[0] === owner.cwd));
    if (!pyMaySpawn(src)) continue;
    const lexed = tokenizePy(src);
    if (lexed === null) {
      unsettled.push(["scan", "`" + lang + "` inline script could not be parsed for spawned commands", undefined, "script-parse"]);
      continue;
    }
    const imports: Map<string, string> = new Map();
    collectPyImports(lexed[0], imports);
    if (imports.size === 0) continue;
    const calls: PyCall[] = [];
    let ok = findPyCalls(lexed[0], imports, calls);
    for (const ft of lexed[1]) if (ok) ok = findPyCalls(ft, imports, calls);
    if (!ok) {
      unsettled.push(["scan", "`" + lang + "` inline script call arguments could not be parsed", undefined, "script-call-args"]);
      continue;
    }
    for (const call of calls) {
      const [words, rawText, replacedEnv] = decodePySpawn(call);
      if (words === null && rawText === null) continue;
      let spawnCwd: string | null = owner.cwd;
      let cwdUnsettled = ownerUnsettled;
      for (const [kw, val] of call.keywords) {
        if (kw === "cwd") {
          const p = pyExprAsWord(val);
          if (!p.dynamic) {
            const base = spawnCwd && spawnCwd !== "" ? spawnCwd : "/";
            spawnCwd = pyNormpath(pyJoin(base, p.text));
          } else {
            spawnCwd = null;
            cwdUnsettled = true;
          }
        }
      }
      let sourceText = rawText;
      if (words !== null) {
        if (words.some((w) => w.dynamic)) {
          const prog = words[0].dynamic ? "" : words[0].text.slice(words[0].text.lastIndexOf("/") + 1);
          out.push({
            program: prog,
            origin: owner.origin,
            host: owner.host,
            words,
            args: words.slice(1),
            assigns: {},
            redirects: [],
            cwd: spawnCwd,
            cwd_unsettled: cwdUnsettled,
            cwds: cwdUnsettled || spawnCwd === null ? [] : [spawnCwd],
            wrapped: [],
            stdin_body: null,
            piped_from: null,
          });
          continue;
        }
        sourceText = shJoin(words.map((w) => w.text));
      }
      if (sourceText === null) continue;
      if (!replacedEnv && home === null) {
        const h = host.fact("env", "HOME");
        home = typeof h === "string" ? h : "";
      }
      let nested: ReturnType<typeof readShell>;
      try {
        nested = readShell(host, sourceText, spawnCwd, replacedEnv ? undefined : home as string);
      } catch {
        unsettled.push(["scan", "`" + lang + "` spawned command could not be parsed", "shell.read", "spawned-cmd-parse"]);
        continue;
      }
      for (const child of nested.commands) {
        const dropCwds = cwdUnsettled || nested.cwd_unsettled;
        out.push({
          program: child.program,
          origin: owner.origin === "remote" ? "remote" : child.origin,
          host: owner.origin === "remote" ? owner.host : child.host,
          words: child.words,
          args: child.words.slice(1),
          assigns: child.assigns,
          redirects: child.redirects,
          cwd: child.cwd,
          cwd_unsettled: child.cwd_unsettled || dropCwds,
          cwds: dropCwds ? [] : child.cwds,
          wrapped: child.wrapped,
          stdin_body: child.stdin_body,
          piped_from: child.piped_from,
        });
      }
    }
  }
  return out;
}

/** The `pa` host's program name, spelled with its escape: this file is published and the export scan refuses the
 *  private name written out (the same `\u0061` the arc culture's settings carry). */
const PA_HOST = "poly\u0061na";

/** `pa`'s folder arguments: --path/--root as `--flag value` or `--flag=value`. Its args are `--key value` pairs,
 *  `--key=value`, or one JSON object — a JSON object, a dynamic or glob word names nothing the rule can read, so
 *  it adds no candidate. */
const PA_DIR_FLAGS: ReadonlySet<string> = new Set(["--path", "--root"]);

function paDirs(args: readonly KeyedWord[]): readonly string[] {
  const out: string[] = [];
  for (let i = 0; i < args.length; i++) {
    const w = args[i];
    if (w.dynamic || w.split || w.glob) continue;
    const t = w.text;
    if (!t.startsWith("--")) continue;
    const eq = t.indexOf("=");
    const name = eq < 0 ? t : t.slice(0, eq);
    if (!PA_DIR_FLAGS.has(name)) continue;
    if (eq >= 0) {
      if (t.length > eq + 1) out.push(t.slice(eq + 1));
    } else if (i + 1 < args.length) {
      const v = args[i + 1];
      if (!v.dynamic && !v.split && !v.glob) {
        out.push(v.text);
        i += 1;
      }
    }
  }
  return out;
}

function searchedDirs(c: ShellCommand, base: string | null, host: Host): readonly string[] {
  if (c.program === PA_HOST && c.args.length > 0 && !c.args[0].dynamic && c.args[0].text === "pa") {
    const home = stringOrNull(host.fact("env", "HOME"));
    const out: string[] = [];
    for (const t of paDirs(c.args)) {
      if (base === null && !t.startsWith("/") && !t.startsWith("~")) continue;
      const p = expandUserPath(t, base, home);
      if (p !== null && !p.includes("\u0000")) out.push(p);
    }
    return out;
  }
  const roots = scanRoots(c.program, c.args.map(scanWordOf));
  if (roots === null) return [];
  const out: string[] = [];
  for (const w of roots) {
    let p: string | null;
    try {
      p = scanPath(host, w, base);
    } catch (raised) {
      if (raised !== SCAN_DEFER) throw raised;
      return [];
    }
    if (p !== null) out.push(p);
  }
  return out;
}

/** Value-taking flags of `go test` / `go build` (both `-flag val` and `-flag=val`, single or double dash). */
const GO_TEST_VALUED_FLAGS: ReadonlySet<string> = new Set([
  "-C", "-o", "-p", "-parallel", "-cpu", "-timeout", "-count", "-run", "-skip", "-list", "-shuffle",
  "-bench", "-benchtime", "-fuzz", "-fuzztime", "-fuzzminimizetime",
  "-tags", "-mod", "-modfile", "-overlay", "-pkgdir", "-exec", "-toolexec", "-compiler", "-buildmode",
  "-buildvcs", "-installsuffix", "-pgo", "-vet",
  "-gcflags", "-ldflags", "-asmflags", "-gccgoflags",
  "-covermode", "-coverpkg", "-coverprofile", "-cpuprofile", "-memprofile", "-memprofilerate",
  "-blockprofile", "-blockprofilerate", "-mutexprofile", "-mutexprofilefraction", "-trace", "-outputdir",
]);

function isGoTestCommand(c: ShellCommand, at: number): boolean {
  if (at + 1 >= c.words.length || c.words[at].dynamic || c.words[at + 1].dynamic) return false;
  const prog = c.words[at].text;
  const base = prog.slice(prog.lastIndexOf("/") + 1);
  return base === "go" && c.words[at + 1].text === "test";
}

/** The output path a build names outside its checkout, or null: `go build -o PATH`, `cargo build --target-dir PATH`
 *  or `--artifact-dir PATH`. `entry` is the moved command, `root` its git root (already realpath'd), `cwd` the folder
 *  it runs in. A path under the checkout resolves inside it and returns null; an absolute or `~` path that is not
 *  under the checkout is the lost file, returned as spelled. A dynamic word, an absent flag or no build verb returns
 *  null: the build stays rerouted as today, and only a path the call itself names is said. */
function lostBuildOutput(entry: KeyedCommand, root: string, cwd: string | null): string | null {
  const words = entry.words;
  const at = entry.shape[1];
  if (at < 0 || at >= words.length || words[at].dynamic) return null;
  const program = words[at].text.slice(words[at].text.lastIndexOf("/") + 1);
  const isGoBuild = program === "go" && at + 1 < words.length && !words[at + 1].dynamic && words[at + 1].text === "build";
  // `cargo build`: the `build` verb is shape word `at + 1` (SHAPE_WORDS keeps one word past the program).
  const isCargoBuild = program === "cargo" && at + 1 < words.length && !words[at + 1].dynamic && words[at + 1].text === "build";
  if (!isGoBuild && !isCargoBuild) return null;
  let outPath: string | null = null;
  // Past the program and its verb: `go build` keeps `-o` at at+2, `cargo build` at at+2 too (the verb is at+1).
  const start = at + 2;
  for (let i = start; i < words.length; i++) {
    const w = words[i];
    if (w.dynamic || w.text === "--") break;
    if (!w.text.startsWith("-") || w.text === "-") continue;
    const norm = w.text.replace(/^-+/, "");
    const eq = norm.indexOf("=");
    const flag = eq >= 0 ? norm.slice(0, eq) : norm;
    const want = isGoBuild ? flag === "o" : (flag === "target-dir" || flag === "artifact-dir");
    if (!want) continue;
    outPath = eq >= 0 ? norm.slice(eq + 1) : (i + 1 < words.length && !words[i + 1].dynamic ? words[++i].text : null);
    break;
  }
  if (outPath === null || outPath === "") return null;
  const full = outPath.startsWith("/") ? outPath
    : outPath.startsWith("~") ? expandUserPath(outPath, cwd, null)
      : pyJoin(cwd || "/", outPath);
  if (full === null || full.includes("\u0000")) return null;
  const realRoot = pyRstripSlash(root);
  const real = pyNormpath(full);
  if (real === realRoot || real.startsWith(realRoot + "/")) return null;
  return outPath;
}

/** If `go test` carries `-C DIR`, return the resolved target directory (or null when dynamic/unresolvable);
 *  return `undefined` when the command is not `go test` with `-C`. */
function goTestChdir(c: ShellCommand, at: number, curCwd: string | null, home: string | null): string | null | undefined {
  if (!isGoTestCommand(c, at)) return undefined;
  let dir: string | null | undefined = undefined;
  for (let i = at + 2; i < c.words.length; i++) {
    const w = c.words[i];
    if (w.dynamic) break;
    if (w.text === "--") break;
    if (!w.text.startsWith("-") || w.text === "-") continue;
    const norm = w.text.startsWith("--") && w.text.length > 2 ? w.text.slice(1) : w.text;
    const eq = norm.indexOf("=");
    const flag = eq >= 0 ? norm.slice(0, eq) : norm;
    const eqVal = eq >= 0 ? norm.slice(eq + 1) : null;
    if (flag === "-C") {
      let val: string | null = eqVal;
      if (val === null) {
        if (i + 1 >= c.words.length || c.words[i + 1].dynamic) return null;
        val = c.words[++i].text;
      }
      if (!val) return null;
      if (!val.startsWith("/") && !val.startsWith("~") && curCwd === null) return null;
      dir = expandUserPath(val, curCwd, home);
      continue;
    }
    if (eqVal === null && GO_TEST_VALUED_FLAGS.has(flag)) {
      if (i + 1 >= c.words.length) break;
      i += 1;
    }
  }
  return dir;
}

/** True only when `c` is `go test` narrowed to one named test (`-run` with a concrete name, no wildcards/alternation,
 *  no `-bench`/`-fuzz`, no `-count` > 1) and at most one concrete package (never `...`, `all`, `std`, `cmd`, or globs). */
function isSingleNamedGoTest(c: ShellCommand, at: number): boolean {
  if (!isGoTestCommand(c, at)) return false;
  let hasRun = false;
  const pkgs: string[] = [];
  let i = at + 2;
  for (; i < c.words.length; i++) {
    const w = c.words[i];
    if (w.dynamic || w.glob) return false;
    if (w.text === "--") {
      for (let j = i + 1; j < c.words.length; j++) {
        const tw = c.words[j];
        if (tw.dynamic) return false;
        if (tw.text.startsWith("-test.bench") || tw.text.startsWith("--test.bench") ||
            tw.text.startsWith("-test.fuzz") || tw.text.startsWith("--test.fuzz")) return false;
      }
      break;
    }
    if (w.text.startsWith("-") && w.text !== "-") {
      const norm = w.text.startsWith("--") && w.text.length > 2 ? w.text.slice(1) : w.text;
      const eq = norm.indexOf("=");
      const flag = eq >= 0 ? norm.slice(0, eq) : norm;
      const eqVal = eq >= 0 ? norm.slice(eq + 1) : null;
      if (flag === "-bench" || flag === "-fuzz") return false;
      if (flag === "-run") {
        let val: string | null = eqVal;
        if (val === null) {
          if (i + 1 >= c.words.length || c.words[i + 1].dynamic) return false;
          val = c.words[++i].text;
        }
        // `-run` finds its word anywhere in a name: `Test` alone is every test of the package.
        if (!/^\^?(?:Test|Example|Fuzz)[A-Z0-9_][A-Za-z0-9_]*\$?(?:\/[^|*?+]*)?$/.test(val)) return false;
        hasRun = true;
        continue;
      }
      if (flag === "-count") {
        let val: string | null = eqVal;
        if (val === null) {
          if (i + 1 >= c.words.length || c.words[i + 1].dynamic) return false;
          val = c.words[++i].text;
        }
        if (val !== "1") return false;
        continue;
      }
      if (eqVal === null && GO_TEST_VALUED_FLAGS.has(flag)) {
        if (i + 1 >= c.words.length || c.words[i + 1].dynamic) return false;
        i += 1;
      }
      continue;
    }
    pkgs.push(w.text);
  }
  if (!hasRun || pkgs.length > 1) return false;
  if (pkgs.length === 1) {
    const pkg = pkgs[0];
    if (pkg.includes("...") || pkg === "all" || pkg === "std" || pkg === "cmd" || /[*?[\]]/.test(pkg)) return false;
  }
  return true;
}

function judgeNative(facts: Facts, host: Host, toolUseId: string | null, unsettled: Unsettled[], extraNotes: readonly string[]): Verdict {
  const readMemo = makeReadMemo();
  const settingCache: Map<string, Json> = new Map();
  const setting = (key: string): Json => {
    const hit = settingCache.get(key);
    if (hit !== undefined) return hit;
    const val = host.fact("setting", key);
    settingCache.set(key, val);
    return val;
  };
  // Python's `hub_cost(call)` has no tool gate past the search tools: whatever the call's command reads as is judged.
  const parsed = host.fact("shell.parse");
  let scanCommands: readonly ShellCommand[] = parsed.commands;
  if (parsed.scripts.some(([lang]) => lang.startsWith("python"))) {
    const spawnsFact = host.fact("hubcost.script_spawns");
    if (Array.isArray(spawnsFact)) {
      if (spawnsFact.length > 0) scanCommands = parsed.commands.concat(spawnsFact);
    } else if ("not_moved" in spawnsFact) {
      // An older host may defer the entire batch rather than listing script indices.
      scanCommands = parsed.commands.concat(pyScriptSpawns(host, parsed, unsettled));
    } else if ("commands" in spawnsFact && "deferred" in spawnsFact) {
      const jsSpawns = pyScriptSpawns(host, parsed, unsettled, new Set(spawnsFact.deferred));
      const spawns = spawnsFact.commands.concat(jsSpawns);
      if (spawns.length > 0) scanCommands = parsed.commands.concat(spawns);
    }
  }
  // `refused = tail.measured("hub-cost/scan", scan_refusal, call)`: first, before any other part of the rung.
  let scanWhy: string | null = null;
  let places: SaidPlaces | null = null;
  const told = (): SaidPlaces => (places ??= saidPlaces(host, parsed, facts.command ?? "", facts.cwd, stringOrNull(host.fact("env", "HOME"))));
  // A command the answer may not change is refused wherever only the change would have let it through.
  const asTyped = host.fact("hubcost.env").as_typed === true;
  const rewritable = facts.tool === "Bash" && !asTyped;
  const cv = { freeze: false, rewritable };
  const scanAdvice: string[] = [];
  const bounded: BoundedWalk = {
    may: () => rewritable && toolUseId !== null && Boolean(setting("hub_cost.cap")) && Boolean(setting("hub_cost.scope"))
      && !actsPerName({ commands: scanCommands, loop_bodies: parsed.loop_bodies }),
    cwd: facts.cwd,
    why: null,
    soft: null,
    ready: new Map(),
  };
  const walkRefused = (): Verdict => scanRefusal(bounded.why as string, SCAN_MAX_ENTRIES, globMaxEntries(setting),
    bounded.ready.get(bounded.why as string));
  const journalRewrites: Map<string, readonly string[]> = new Map();
  try {
    scanWhy = nativeScanReason(host, { commands: scanCommands, loop_bodies: parsed.loop_bodies, cwd_unsettled: parsed.cwd_unsettled }, told, setting, unsettled, cv, scanAdvice, journalRewrites, bounded);
  } catch (raised) {
    if (raised === SCAN_DEFER) {
      unsettled.push(["scan", "filesystem metadata could not be read for scan precheck", "path.realpath", "unreadable"]);
    } else {
      throw raised;
    }
  }
  let journalRewritten: string | null = null;
  if (scanWhy === null && journalRewrites.size > 0) {
    journalRewritten = rewriteJournalUnitGlobs(facts.command ?? "", journalRewrites);
    if (journalRewritten === null) {
      // Fail closed if the exact token span could not be rewritten unambiguously.
      const firstPat = [...journalRewrites.keys()][0];
      const lister = "systemctl list-units --all --plain --no-legend " + shQuote(firstPat);
      scanWhy = "`journalctl -u " + firstPat + "` names units by a glob. Run `" + lister + "` first (add --user for user units), then one call with `-u NAME` for each: journalctl expands a glob "
        + "against every unit name before one entry is read, and -n, --since, timeout and a pipe do not bound that";
    }
  }
  // Only the existing CV observation arm continues to charging. Other positive checks still apply.
  if (scanWhy !== null && !(scanWhy.startsWith(CV_MARK) && setting("hub_cost.refuse") === "observe")) {
    return scanRefusal(scanWhy, SCAN_MAX_ENTRIES, globMaxEntries(setting), bounded.ready.get(scanWhy));
  }
  const commands = parsed.commands;
  const diagPipe = diagPipeRefusal(commands);
  if (diagPipe !== null) return diagPipe;

  const launchers = new Set(LAUNCHERS);
  const want = SHAPE_WORDS;
  const doublings = TREE_BUCKET_DOUBLINGS;
  const testReroute = stringList(setting("hub_cost.test_reroute"), "hub_cost.test_reroute").map((w) => w.trim()).filter(Boolean);
  const startHeavy = stringList(setting("hub_cost.start_heavy"), "hub_cost.start_heavy").map((w) => w.trim()).filter(Boolean);
  const longLived = LONG_LIVED;
  const stdioPlain = STDIO_PLAIN;
  const transportShapes = TRANSPORT_SHAPES;
  const transportHelpers = TRANSPORT_HELPERS;
  const hostPrograms = new Set(HOST_PROGRAMS);
  const scriptCap = HOST_SCRIPT_BYTES;

  // `remote = tail.measured("hub-cost/remote", remote_suite, call, said)`
  if (facts.tool === "Bash" && Boolean(setting("hub_cost.remote_suite"))) {
    for (const c of commands) {
      if (c.origin !== "remote") continue;
      const sh = nativeShape(c, launchers, want);
      const spelled = sh ? sh[0] : "";
      if (spelled && opensAny(spelled, testReroute)) {
        return {
          kind: "refuse",
          reason: "`" + spelled + "` runs on another machine through ssh, outside a fab admission: fab's placement can't see its cores, and "
            + "nothing of this call's ends it there (hub_cost.remote_suite). Run it as a fab job, which hands back a job "
            + "number at once: `fab test --repo <checkout> -- <command>` for a repo's tests, "
            + STAGED + " for files outside one.",
        };
      }
    }
  }

  const localCommands: ShellCommand[] = commands.filter((c) => c.origin !== "remote");
  const treeCache: Map<string, { readonly root: string | null; readonly files: number; readonly repo: string | null }> = new Map();
  const lookupTree = (dir: string | null): { readonly root: string | null; readonly files: number; readonly repo: string | null } => {
    if (!dir) return { root: null, files: 0, repo: null };
    const hit = treeCache.get(dir);
    if (hit) return hit;
    const ans = host.fact("hubcost.tree", dir);
    treeCache.set(dir, ans);
    return ans;
  };

  let found: KeyedCommand[] = [];
  const rawById: Map<number, ShellCommand> = new Map();
  const folderById: Map<number, string | null> = new Map();
  /** Each `go test` in a folder the guard cannot tell, or one that may be a checkout. */
  const placeless: Set<number> = new Set();
  const groupsSaid = setting("hub_cost.command_groups");
  const groups = new Set(Array.isArray(groupsSaid) ? stringList(groupsSaid, "hub_cost.command_groups").map((w) => w.trim()).filter(Boolean) : []);
  const namedMax = NAMED_PATHS_MAX;
  for (let idx = 0; idx < commands.length; idx++) {
    const c = commands[idx];
    if (c.origin === "remote") continue;
    const sh = nativeShape(c, launchers, want, groups, namedMax);
    if (sh === null) continue;
    const spelled = sh[0];
    const folders = commandFolders(host, c);
    const curDir = folders.length === 1 ? folders[0] : null;
    const goDir = isGoTestCommand(c, sh[1]) ? goTestChdir(c, sh[1], curDir, stringOrNull(host.fact("env", "HOME"))) : undefined;
    const baseDir = goDir !== undefined ? goDir : curDir;
    const searched = searchedDirs(c, baseDir, host);
    const trees = searched.length > 0 ? searched.map((dir) => lookupTree(dir)) : [lookupTree(baseDir)];
    const info = trees.reduce((a, b) => (b.files > a.files ? b : a));
    const key: Key = [spelled, treeBucket(info.files, doublings), info.repo];
    rawById.set(idx, c);
    folderById.set(idx, curDir);
    if (isGoTestCommand(c, sh[1])) {
      const dirs = goDir !== undefined ? [goDir] : folders;
      if (dirs.some((dir) => dir === null || lookupTree(dir).root !== null)) placeless.add(idx);
    }
    found.push({
      id: idx,
      piped_from: c.piped_from,
      shape: sh,
      key,
      origin: c.origin,
      root: info.root,
      cwd: curDir ?? c.cwd,
      program: c.program,
      words: c.words,
      stdin_body: c.stdin_body ? [c.stdin_body[0]] : null,
      reason: null,
      host: null,
    });
  }

  let rewritten: string | null = journalRewritten;
  let saidReroute: string | null = null;
  if (rewritable && rewritten === null) {
    const rerouteLaunchers = TEST_REROUTE_LAUNCHERS;
    const hubOnlyProgs = HUB_ONLY_PROGRAMS;
    const homeEnv = host.fact("env", "HOME");
    const routed = reroute(
      facts,
      found,
      testReroute,
      TEST_REROUTE_PREFIX,
      rerouteLaunchers,
      TEST_REROUTE_BARE,
      (p) => (!p || !p.startsWith("/") ? p : host.fact("path.realpath", p)),
      // Reroute moves ONLY `entry` to the node; sibling commands and output redirects stay on the hub.
      // Check only `entry`'s own program, words, env assignments, and input redirects (`<`).
      // Use `folderById` (already narrowed on disk via `commandFolders` / `canReachCds`) instead of raw
      // `cwd_unsettled`, so straight-line `cd D\n`, `cd D && a; b`, and `cd D && a || b` chains reroute
      // once every `cd` target is proven reachable while dynamic, missing, or conditional `cd`s stay refused.
      (entry) => {
        const rawCmd = rawById.get(entry.id);
        const curDir = folderById.get(entry.id) ?? null;
        if (!rawCmd || ((facts.cwd !== null || rawCmd.cwd_unsettled) && curDir === null) ||
            (Array.isArray(rawCmd.cwds) && rawCmd.cwds.length === 0)) {
          return true;
        }
        const ownParts: string[] = entry.words.map((w) => w.text);
        for (const val of Object.values(rawCmd.assigns)) ownParts.push(val.text);
        for (const [op, target] of rawCmd.redirects) {
          if (op.includes("<")) ownParts.push(target.text);
        }
        return noNodeForm([entry.program], ownParts.join(" "), entry.root, homeEnv, hubOnlyProgs) !== null;
      },
    );
    if (routed !== null) {
      rewritten = routed.command;
      saidReroute = routed.note;
      const movedIds = new Set(routed.moved.map((m) => m.id));
      found = found.filter((entry) => !movedIds.has(entry.id));
    }
  }
  // Index-only `cv search`: an unfrozen `cv search` runs index-only, every cv of the call inheriting the export.
  if (cv.freeze) rewritten = CV_FREEZE + (rewritten ?? facts.command ?? "");

  const exemptLocalGoTests: Set<number> = new Set();
  for (const entry of found) {
    const rawCmd = rawById.get(entry.id);
    if (!rawCmd || !entry.shape[0]) continue;
    const paVerdict = paSearchOutsideVerdict(host, entry, folderById.get(entry.id) ?? null, lookupTree, setting);
    if (paVerdict !== null) return paVerdict;
    if (entry.root === null && !placeless.has(entry.id) && isSingleNamedGoTest(rawCmd, entry.shape[1])) {
      exemptLocalGoTests.add(entry.id);
      continue;
    }
    const hit = nativeStartReason(
      host,
      rawCmd,
      entry.shape[0],
      entry.shape[1],
      entry.cwd || facts.cwd,
      setting,
      startHeavy,
      longLived,
      stdioPlain,
      transportShapes,
      transportHelpers,
      scriptCap,
      launchers,
      want,
      1,
      unsettled,
      readMemo,
    );
    if (hit !== null) {
      const hostProg = nativeHostProgram(host, localCommands, facts.cwd, launchers, want, hostPrograms, scriptCap, 1, unsettled, readMemo);
      let how: string;
      if (hostProg) {
        how = "split host writes/Fab transport from compute; use `fab run --repo <checkout> -- <compute-command>`";
      } else if (entry.root) {
        const nowhere = noNodeForm(localCommands.map((x) => x.program), carriedText(entry, entry.root, facts.command), entry.root,
          host.fact("env", "HOME"), HUB_ONLY_PROGRAMS);
        const spellRows = nowhere === null ? spellingRows(FAB_SPELLINGS) : [];
        how = nowhere !== null
          ? noNodeHow(nowhere)
          : "run on a node: `" + spelling(entry, entry.root, entry.cwd || facts.cwd, spellRows, facts.command, facts.cwd) + "`";
      } else if (isGoTestCommand(rawCmd, entry.shape[1])) {
        how = placeless.has(entry.id) ? "it may run in a git checkout: name its folder itself, in place of a variable, and chain the cd with `&&`" : "outside a git checkout there is nothing fab can ship directly; one test named with `-run`, of one package, runs here; for more, stage the folder on a node: " + STAGED;
      } else {
        const dir = entry.cwd || facts.cwd;
        const stagedCmd = (raw: string, at: string): string => {
          const leadingCd = /^[ \t]*cd(?:[ \t]+(?:-[LP@]+|--))*[ \t]+(?:'[^']*'|"(?:\\.|[^"\\])*"|\\.|[^\s;&|'"\\])+[ \t]*(?:&&|;|\r?\n)\s*/;
          let body = relative(raw, at);
          while (leadingCd.test(body)) body = body.replace(leadingCd, "");
          return body;
        };
        how = "stage the input: " + (dir === null || scanBroad(dir, protectedRootsOf(host)) || host.fact("path.stat", { path: dir, follow: true }).kind !== "dir" ? STAGED
          : "`fab run --repo <checkout> --input " + shQuote(dir) + " -- sh -c "
            + shQuote('d=$(mktemp -d) && cp -r "$FAB_INPUT_DIR/." "$d" && cd "$d" && ' + stagedCmd(facts.command ?? "", dir)) + "` (any checkout will do)");
      }
      return {
        kind: "refuse",
        reason: "Refused before exec: " + hit.reason + ". " + how + ". Heavy work never starts on the hub, foreground or background.",
        cell: hit.cell,
      };
    }
  }

  const charged = chargedKeys(found);
  // `hub_only_row`: a command `hub_cost.hub_only` names is judged by its own bar; a charged pipeline by the command
  // that opens it, as Python's found list holds it.
  const onlyRows = stringList(setting("hub_cost.hub_only"), "hub_cost.hub_only");
  // Built-in must-run steps: steps the work can't go without and no node can take are measured and told, whatever they
  // cost last; the watch on the running call still bounds them.
  const mustRows = MUST_RUN;
  const must: Key[] = [];
  const only: HubOnlyKey[] = [];
  const noteOnly = (key: Key, command: KeyedCommand, root: string | null): void => {
    if (must.some((k) => sameKey(k, key)) || only.some((o) => sameKey(o.key, key))) return;
    const row = hubOnlyRow(command, onlyRows);
    if (hubOnlyRow(command, mustRows) !== null) must.push(key);
    else if (row !== null) only.push({ key, command, row, root });
  };
  const foundKeySet: Set<string> = new Set();
  const exemptKeys: Key[] = [];
  for (const f of found) {
    if (f.key !== null) {
      foundKeySet.add(JSON.stringify(f.key));
      noteOnly(f.key, f, f.root);
      if (exemptLocalGoTests.has(f.id)) exemptKeys.push(f.key);
    }
  }
  for (const item of charged) {
    const marker = JSON.stringify(item.key);
    if (foundKeySet.has(marker)) continue;
    foundKeySet.add(marker);
    noteOnly(item.key, item.command, item.command.root);
    if (exemptLocalGoTests.has(item.command.id)) exemptKeys.push(item.key);
    found.push({
      id: -1 - found.length,
      piped_from: null,
      shape: [item.key[0], 0, 0],
      key: item.key,
      origin: "top",
      root: item.command.root,
      cwd: null,
      program: item.key[0].split(" ")[0],
      words: [],
      stdin_body: null,
      reason: null,
      host: null,
    });
  }
  // The stop ends the whole call, so a walk never runs under it beside a step that must not be cut short.
  if (bounded.why !== null && must.length > 0) return walkRefused();
  // A call of several commands is judged by its own shape too, the one price a dear run of it left (book.rs credit). One
  // that holds a hub_cost.hub_only or must_run command is not: that command's price is allowed here.
  if (charged.length > 1 && only.length === 0 && must.length === 0) {
    const first = charged[0];
    const whole: Key = [charged.map((item) => item.key[0]).join(CALL), first.key[1], first.key[2]];
    found.push({
      id: -1 - found.length,
      piped_from: null,
      shape: [whole[0], 0, 0],
      key: whole,
      origin: "top",
      root: first.command.root,
      cwd: null,
      program: first.command.program,
      words: [],
      stdin_body: null,
      reason: null,
      host: null,
    });
  }
  const keys: Key[] = [];
  const seenKeys: Set<string> = new Set();
  for (const c of found) {
    if (c.key !== null) {
      const marker = JSON.stringify(c.key);
      if (!seenKeys.has(marker)) {
        seenKeys.add(marker);
        keys.push(c.key);
      }
    }
  }
  const families: string[] = dedupe(keys.map((k) => shapeFamily(k[0])));

  const toolInput = host.fact("payload", "tool_input");
  const given: { readonly [key: string]: Json } =
    toolInput !== null && typeof toolInput === "object" && !Array.isArray(toolInput)
      ? (toolInput as { readonly [key: string]: Json })
      : {};
  const background = facts.tool === "Monitor" || given.run_in_background === true;
  const notes: string[] = extraNotes.concat(scanAdvice);
  if (cv.freeze) {
    notes.push("[fleet] `cv search` runs index-only on the hub (CV_FROZEN=1 exported first): the "
      + "unfrozen form measured 60 s+ and 5.4 GB written in cv's store bookkeeping, the frozen one 15.5 s. The index is at "
      + "most cv-index.timer's interval behind; `cv show <id>` reads one session as it is now.");
  }

  if (keys.length > 0) {
    const judgedKeys = keys.filter((k) =>
      !must.some((m) => sameKey(m, k)) &&
      !only.some((o) => sameKey(o.key, k)) &&
      !exemptKeys.some((e) => sameKey(e, k)) &&
      !fabSend(k[0])
    );
    const reading = host.fact("hubcost.book_entries", { keys, families });
    // No usable samples: still judge configured family priors and charge this run.
    // With no cells there are no timestamps to compare against the clock.
    if (reading.status !== "ok") unsettled.push(["book", "the hub cost book is " + reading.status, "hubcost.book_entries", reading.status]);
    const book: BookCells = reading.status === "ok" ? reading : { rows: {}, programs: {}, now: 0 };
    const conf: BookConf = {
      heavy_cpu_s: Number(setting("hub_cost.heavy_cpu_s")),
      background_wall_s: BACKGROUND_WALL_S,
      rate_cores: RATE_CORES,
      min_runs: MIN_RUNS,
      share: HEAVY_SHARE,
      stale_s: STALE_S,
      family_min: FAMILY_MIN_RUNS,
    };
    const now = book.now;
    const limit = pyFloatStr(conf.heavy_cpu_s);
    for (const key of must) {
      const dear = bookHeavy([key], book, conf, now);
      if (dear === null || dear.why === "node") continue;
      notes.push("[fleet] " + heavyClause(dear.why, dear.key, dear.cell, conf, limit)
        + ". It runs all the same: it has no node form and the work can't go without it (built-in must-run step)." + (asTyped ? "" : " This run is measured."));
    }
    const judged: Key[] = judgedKeys.slice();
    let hit = judged.length > 0 ? bookHeavy(judged, book, conf, now) : null;
    while (hit && hit.why !== "node") {
      const entry = found.find((e) => e.key !== null && sameKey(e.key, hit!.key)) as KeyedCommand;
      const rawCmd = rawById.get(entry.id);
      const transport = wantsHelp(entry.words.slice(1))
        ? null
        : (rawCmd ? nativeHostStep(host, rawCmd, entry.cwd || facts.cwd, launchers, want, transportShapes, transportHelpers, scriptCap, unsettled, readMemo) : null);
      if (!transport) {
        const stale = scriptRewritten(host, found, hit, facts.cwd);
        const paNote = stale ? null : paSearchNote(host, entry, hit.key, hit.cell, hit.why, folderById.get(entry.id) ?? null);
        if (!stale && paNote === null) break;
        if (paNote !== null && !asTyped) notes.push(paNote);
        const dropped = judged.findIndex((k) => sameKey(k, hit!.key));
        if (dropped < 0) break;
        judged.splice(dropped, 1);
        hit = judged.length > 0 ? bookHeavy(judged, book, conf, now) : null;
        continue;
      }
      notes.push("[fleet] " + heavyClause(hit.why, hit.key, hit.cell, conf, limit)
        + ", but it runs `" + transport + "` transport (hub_cost.transport_shapes), so its cost is noted without recursive Fab-to-Fab.");
      const dropAt = judged.findIndex((k) => sameKey(k, hit!.key));
      if (dropAt >= 0) judged.splice(dropAt, 1);
      hit = judged.length > 0 ? bookHeavy(judged, book, conf, now) : null;
    }
    if (hit && hit.why !== "node") {
      const c = found.find((entry) => entry.key !== null && sameKey(entry.key, hit!.key)) as KeyedCommand;
      if (!wantsHelp(c.words.slice(1))) {
        const said = heavyClause(hit.why, hit.key, hit.cell, conf, limit);
        const bookCell = "book." + hit.why + "." + hit.key[0];
        if (c.root) {
          const nowhere = noNodeForm(localCommands.map((x) => x.program), carriedText(c, c.root, facts.command), c.root,
            host.fact("env", "HOME"), HUB_ONLY_PROGRAMS);
          if (nowhere !== null) {
            return { kind: "refuse", reason: said + ". " + noNodeHow(nowhere) + ".", cell: bookCell };
          }
          const spellRows = spellingRows(FAB_SPELLINGS);
          return {
            kind: "refuse",
            reason: said + ". The machine every seat shares stays free: run it on a node, "
              + "which hands back a job number at once: `" + spelling(c, c.root, c.cwd || facts.cwd, spellRows, facts.command, facts.cwd)
              + "`. Then `fab job wait <job>` in the background, or `fab job log <job>`.",
            cell: bookCell,
          };
        }
        return {
          kind: "refuse",
          reason: "Refused before exec: `" + hit.key[0] + "` is heavy outside a git tree. Stage the input: "
            + STAGED + "; local backgrounding is not placement.",
          cell: bookCell,
        };
      }
    }
    // `hub_cost.hub_only`: the set-aside keys by their own bar, from the same published cells (`hubcost.over_bar`).
    if (only.length > 0) {
      const bar = HUB_ONLY_CPU_S;
      for (const o of only) {
        const [cell] = judgedBucket(book.rows[o.key[0]], o.key[1], o.key[2], N_H, H_IDX, T_H, now, conf, "");
        if (cell === null || !(cell[E_H] >= bar)) continue;
        const nowhere = noNodeForm(localCommands.map((x) => x.program),
          o.root ? carriedText(o.command, o.root, facts.command) : facts.command || "", o.root,
          host.fact("env", "HOME"), HUB_ONLY_PROGRAMS);
        return { kind: "refuse", reason: hubOnlyRefusal(o.key[0], cell[E_H], bar, o.row, nowhere), cell: "book.hub-only." + o.key[0] };
      }
    }
    if (hit && hit.why === "node" && !asTyped) {
      notes.push("[fleet] `" + hit.key[0] + "` was never measured here, and on a fab node it cost " + fixed0(hit.cell[V_H])
        + " s of CPU, scaled to here, over hub_cost.heavy_cpu_s (" + limit + "). Node CPU never refuses a call here: this run is measured, and "
        + "bounded at that line (hub_cost.cap).");
    }
  }

  let declared = 0;
  for (const c of localCommands) {
    if (c.program !== "sleep") continue;
    for (const w of c.args) {
      const m = w.dynamic ? null : SLEEP.exec(w.text);
      if (m) declared += pyNumber(m[1]) * UNIT[m[2]];
      else if (w.text === "infinity") {
        declared = Infinity;
        break;
      }
    }
    if (!Number.isFinite(declared)) break;
  }

  const loops = Boolean(parsed.loops);
  const poll = loops && Boolean(host.fact("hubcost.sidechain"))
    && localCommands.some((c) => c.program === "sleep") && !localCommands.some((c) => c.program === "read");
  const loop = facts.tool === "Bash" && loops && (background || poll);
  const loose = scanNotes(host, unsettled, scanWhy, "cv");
  notes.unshift(...loose.notes);
  const holdsWait = bounded.why !== null && holdsSelfWait(commands);
  const soft = bounded.soft !== null && bounded.why === null && must.length === 0 && bounded.may() ? bounded.soft : null;
  if (bounded.why !== null) {
    if (keys.length === 0) return walkRefused();
    notes.push("[fleet] " + bounded.why.slice(0, -WALK_MARK.length - 1) + ": it runs; it is stopped only if it takes more than "
      + pyFloatStr(WALK_CPU_S) + " s of walk CPU"
      + (holdsWait ? ", or the call's own wait ends it" : " or " + pyFloatStr(WALK_WALL_S) + " s in all (hub_cost.walk_wall_s)")
      + ". Inside a repo `git grep` reads the index and needs no stop.");
  }
  if (keys.length === 0 && !loop && rewritten === null && notes.length === 0) {
    return { kind: "abstain" };
  }

  const trapEnv = host.fact("hubcost.trap_env");
  const plan = !asTyped && (keys.length > 0 || loop) ? nativeTrapPlan(toolUseId, loop, declared, trapEnv, setting, bounded.why !== null, holdsWait) : null;
  const prefix = plan === null ? "" : plan.prefix;
  if (bounded.why !== null && !prefix) return walkRefused();
  if (soft !== null && prefix) {
    notes.push("[fleet] " + soft.slice(0, -WALK_MARK.length - 1) + ": it runs; it is stopped only if it takes more than "
      + pyFloatStr(WALK_CPU_S) + " s of walk CPU.");
  }
  const effects: Effect[] = loose.effects.slice();
  if (plan !== null && prefix) {
    effects.push({
      op: "hubcost_trap",
      args: { folder: plan.folder, script: plan.script, text: plan.text },
    });
    if (toolUseId !== null && toolUseId !== "") {
      const firstRoot = found.find((entry) => Boolean(entry.root))?.root ?? null;
      const agentId = stringOrNull(host.fact("payload", "agent_id"));
      effects.push({
        op: "hubcost_pend",
        args: {
          tool_use_id: toolUseId,
          keys: charged.map((item) => [item.key[0], item.key[1], item.key[2]]),
          command: rewritten ?? facts.command,
          cwd: facts.cwd,
          root: firstRoot,
          bg: background || loop,
          ...(hubOnlyWhole(parsed, facts.command ?? "", onlyRows, transportHelpers) ? { hub_only: true } : {}),
          ...(bounded.why !== null || soft !== null ? { walk: true } : {}),
          ...(agentId !== null && agentId !== "" ? { agent_id: agentId } : {}),
        },
      });
    }
  }
  if (rewritten !== null && saidReroute !== null) {
    notes.unshift(saidReroute);
  }
  const note = notes.length > 0 ? notes.join("\n") : undefined;
  if (prefix || note || rewritten !== null) {
    return {
      kind: "rewrite",
      fields: {},
      command: rewritten ?? undefined,
      prefix,
      prefix_takes_arg: Boolean(prefix),
      note,
      effects: effects.length > 0 ? effects : undefined,
    };
  }
  return { kind: "abstain" };
}

// --- the judge body: the Python rung's own order of reads, so a fact the rung skips the rule skips ---

export function judge(facts: Facts, host: Host): Verdict {
  // `tool_use_id = call.payload.get("tool_use_id")`, read first, before the event is even looked at.
  const toolUseId = stringOrNull(host.fact("payload", "tool_use_id"));

  // The native settlement sink owns pending measurements, including live traps.
  if (facts.event !== "PreToolUse") {
    return {
      kind: "abstain",
      effects: [{ op: "hubcost_settle", args: { tool_use_id: toolUseId } }],
    };
  }

  const env = host.fact("hubcost.env");
  if (("on_the_hub" in env && !env.on_the_hub) || host.fact("hubcost.owner_lifted")) return { kind: "abstain" };
  if ("on_the_hub" in env && env.limits_only === true) return ownScope(facts, host, toolUseId, env.as_typed === true);
  // Uncertain location is not evidence of being off the hub. Keep checking and charging.
  const location = "not_moved" in env ? "the node registry is unreadable or ambiguous" : null;
  const verdict = judgePreTool(facts, host, toolUseId, location ? [["location", location, "hubcost.env", "not-moved"]] : []);
  // Refusals don't carry scanNotes: its "call allowed" explanation would be wrong here.
  if (location && verdict.kind === "refuse") {
    return { ...verdict, reason: verdict.reason + " Hub limits apply because " + location + " (nodes.toml)." };
  }
  return verdict;
}

/** `hub_compute.scope` limits: the command runs as it is, in a scope of its own, so that one which takes too much memory ends
 *  alone and the agent beside it works on (fab init-local --as hub or both). Nothing is judged, moved, refused or stopped. */
function ownScope(facts: Facts, host: Host, toolUseId: string | null, asTyped: boolean): Verdict {
  if (facts.tool !== "Bash" || asTyped || !facts.command) return { kind: "abstain" };
  const plan = nativeTrapPlan(toolUseId, false, 0, host.fact("hubcost.trap_env"), (key) => host.fact("setting", key), false, false, true);
  if (plan === null) return { kind: "abstain" };
  return {
    kind: "rewrite",
    fields: {},
    prefix: plan.prefix,
    prefix_takes_arg: true,
    effects: [{ op: "hubcost_trap", args: { folder: plan.folder, script: plan.script, text: plan.text } }],
  };
}

function judgePreTool(facts: Facts, host: Host, toolUseId: string | null, unsettled: Unsettled[]): Verdict {
  const setting = (key: string): Json => host.fact("setting", key);
  if (facts.tool !== null && SEARCH_TOOLS.includes(facts.tool)) return judgeSearchTool(facts, host, setting, unsettled);

  const loopNotes: string[] = [];
  if ((facts.tool === "Bash" || facts.tool === "Monitor") && Boolean(setting("hub_cost.loop_burst"))) {
    const burst = loopBurst(host, host.fact("shell.parse"), facts.command ?? "", setting);
    if (burst !== null) {
      if (burst.kind === "refuse" && burst.hit) {
        return { kind: "refuse", reason: loopBurstRefusal(burst.hit, LOOP_LITERAL_MAX) };
      }
      if (burst.kind === "advise" && burst.note) {
        loopNotes.push(burst.note);
      }
    }
  }

  // `pyspy_blocking(call.local())`: a blocking py-spy attach stops the process it samples.
  let parsedCommands: readonly PtraceCommand[] | null = null;
  if (Boolean(setting("hub_cost.pyspy_nonblocking"))) {
    parsedCommands = host.fact("shell.parse").commands;
    const spied = pyspyBlocking(parsedCommands);
    if (spied !== null) {
      return {
        kind: "refuse",
        reason: "Refused before exec: `" + spied + "` attaches without --nonblocking, so py-spy stops its target for every "
          + "sample; on the hub its target is most often the live fleetd front every seat's hook call waits on. Add "
          + "--nonblocking: `py-spy dump --nonblocking --pid <pid>` reads the same stacks without pausing it "
          + "(hub_cost.pyspy_nonblocking).",
      };
    }
  }

  const ptraceCommands = parsedCommands !== null
    ? parsedCommands
    : (facts.command !== null && /(?:strace|ltrace|gdb|perf)/.test(facts.command.replace(/["'\\]/g, "")) ? host.fact("shell.parse").commands : null);
  if (ptraceCommands !== null) {
    const targets = ptraceTargets(ptraceCommands);
    if (targets.length > 0) {
      const protectedUnits = stringList(setting("hub_cost.ptrace_protected_units"), "hub_cost.ptrace_protected_units");
      if (protectedUnits.length > 0) {
        const ptraceHit = matchPtraceProtected(
          targets,
          protectedUnits,
          (units) => host.fact("hubcost.unit_main_pids", units),
          (pids) => host.fact("hubcost.release_daemons", pids),
        );
        if (ptraceHit !== null) {
          return { kind: "refuse", reason: ptraceRefusal(ptraceHit) };
        }
      }
    }
  }

  return judgeNative(facts, host, toolUseId, unsettled, loopNotes);
}
