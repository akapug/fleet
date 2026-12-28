// Ported by hand, branch for branch, in the rung's own order: each command's `-f` pattern (`_pattern`, PURE and ported
// whole), then the empty-string match, then the reach count, and last the interpreter-body kill.
//
// TWO READS ARE NOT THE RULE'S. Neither can be a script:
//   - `pkill.matches_empty(pattern)`: the rung asks the C library's own `regcomp`/`regexec` (`_ere_matches_empty`),
//     the engine pkill links, because Python's `re` is not POSIX ERE (`[[:alpha:]]*` is a class of letters to ERE and
//     a plain set to Python). A rule has no libc, so this is a fact.
//   - `pkill.reach(program, argv)`: `pgrep -c` over the same selection (`_pkill_count`, `_killall_count`, `_own`). A rule
//     has no subprocess, so the argv the rung builds is handed to the host and the count comes back. The rung's argv
//     grammar (`_signal_zero`, `_PKILL_ONLY_*`, `_SIGNAL_WORD`, `_killall_*`) is PURE and is ported below, so the fact
//     answers only "how many does this exact argv match".
// Both, and `pkill.euid`, are read by the host (rust/crates/fleetd-rulehost/src/pkill_facts.rs, held to the rung's
// helpers by tests/fixtures/pkill-facts-parity.json and a differential against the real pgrep); a read the host can't
// answer the way the rung would is an error, so the rule cannot decide and the call defers to Python. The fixture
// answers each from the rung's own helper, so the port is held to the rung's decision.
//
// THE GRAMMAR, from `pkill --help` and `killall --help` on the supported platform: `-f/--full` is a FLAG (the
// pattern is the positional operand), `-q/--queue` and `-e/--echo` are pkill-only, `-s/--signal` takes a value,
// `-<sig>` is the leading signal word, and getopt walks a short bundle left to right with the FIRST value-taking
// letter ending it. Every one of those is the rung's own table, read from the installed help.
//
// THE UNIT-STOP ARM: a `systemctl` stop, restart or kill of a `judge.unit_stop_units` unit refuses unless the
// command sets `judge.unit_stop_reason_env` (`FLEET_WHY='<why>' systemctl...`); refused or run, each act is an
// `intent_append` effect whose text names the verdict, argv, units, reason, session, agent and the caller's pid
// tree (`caller.lineage`, the host's read of the socket peer's /proc tree). The host stamps the time in Pacific
// and the seat when it writes.
//
// NOT EXPRESSED: nothing. It launches no process (the count is the fact's); its writes are the friction row's and the
// intent line's effects.
import type { Effect, Facts, Host, RungDescriptor, ShellCommand, ShellRead, ShellReadWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "pkill-pattern",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["shell.parse", "shell.read", "pkill.matches_empty", "pkill.euid", "pkill.reach", "env", "friction.bypass_prefix", "payload:session_id",
    "payload:agent_id", "setting:judge.unit_stop_units", "setting:judge.unit_stop_reason_env", "caller.lineage"],
  effects: ["friction_record", "intent_append"],
};

/** The programs whose `-f` pattern is matched against every command line. */
const PROC = "p" + "kill";
const LISTER = "p" + "grep";
const MATCHERS: readonly string[] = [PROC, LISTER];

/** Flags that take a value, so the next word is that value and not the pattern. `-n`/`-o` are NOT here: they are the
 *  newest/oldest SELECTORS and take no value. */
const TAKES_VALUE: readonly string[] = ["-P", "--parent", "-u", "--euid", "-U", "--uid", "-G", "--group",
  "-t", "--terminal", "-s", "--session", "-F", "--pidfile", "-q", "--queue", "-O", "--older",
  "-g", "--pgroup", "--signal", "-r", "--runstates", "-d", "--delimiter"];
/** The short letters that take a value, for a bundle like `-fu root`: `u` takes the next word, `f` does not. */
const SHORT_VALUE = "PuUGtsFqOgrd";

/** `_pattern(words)`: (text, dynamic, why). `why` is set when the option or the pattern is unsettled. */
interface PatternRead {
  readonly text: string | null;
  readonly dynamic: boolean;
  readonly why: string | null;
}

function readPattern(words: readonly ShellReadWord[]): PatternRead {
  // No `--` break here: getopt consumes `--` as a required option's VALUE when one is due (`pgrep -d -- $flags`), so a
  // literal `--` is not always a terminator. This prepass infers no option grammar; it refuses any unquoted split or
  // glob anywhere, which is conservative past a true terminator and correct past a false one.
  for (const word of words) {
    if (word.split || word.glob) {
      // An unquoted expansion may split into several argv words, and an unquoted glob expands to filenames. Either can
      // change argv — `who="0 -f"; pkill -u $who 'a||b'` injects a `-f` inside a selector's value — so the call is
      // UNKNOWN before any option is skipped. A quoted word has neither flag and stays a control.
      return { text: word.text, dynamic: true, why: "argument boundaries or glob expansion are unsettled" };
    }
  }
  let full = false;
  let pattern: string | null = null;
  let dynamic = false;
  let unsettled = false;
  let i = 0;
  const n = words.length;
  while (i < n) {
    const word = words[i];
    const text = word.text;
    if (word.dynamic) {
      // getopt permutes options after operands too, so ANY unresolved word before `--` may select `-f` — whether it
      // stands first, last, or is the only word. The answer is UNKNOWN and the rung refuses. Returning here rather than
      // setting a bit keeps it from being erased by the no-pattern or no-full return below.
      return { text, dynamic: true, why: "computed option or pattern" };
    }
    if (text === "--") {
      // The option terminator: every word after it is an operand, even one that starts with a hyphen. A pattern like
      // `-|` is only reachable this way, and it matches the empty string.
      if (pattern === null && i + 1 < n) {
        const operand = words[i + 1];
        // A glob after `--` expands to filenames, and one may hold an empty ERE alternative; reading the literal `*` as
        // an invalid regex is not safe.
        pattern = operand.text;
        dynamic = operand.dynamic || operand.split || operand.glob;
      }
      break;
    }
    if (text === "-f" || (text.length > 2 && text.startsWith("--") && "--full".startsWith(text))) {
      // `-f`, `--full`, and GNU getopt_long's unambiguous abbreviations (`--f`, `--fu`, `--ful`). `-f` is a FLAG, not a
      // value option: the pattern is the positional operand, wherever it stands.
      full = true;
      i += 1;
      continue;
    }
    if (text.startsWith("--full=")) {
      full = true;
      pattern = text.split("=").slice(1).join("=");
      dynamic = word.dynamic;
      i += 1;
      continue;
    }
    if (text.startsWith("-") && !text.startsWith("--") && !TAKES_VALUE.includes(text)) {
      // A bundle of short flags, walked the way getopt walks it: left to right, and the FIRST value-taking letter ends
      // the bundle — its value is the rest of the word if any is attached (`-fu0` is u=0), else the next word (`-fu
      // root` is u=root). So `-uf` is u=f, NOT a full flag, and `-fu0 'a||b'` leaves `a||b` as the pattern.
      const letters = text.slice(1);
      let consumedNext = false;
      for (let at = 0; at < letters.length; at++) {
        const letter = letters[at];
        if (SHORT_VALUE.includes(letter)) {
          consumedNext = at === letters.length - 1;
          break;
        }
        if (letter === "f") full = true;
      }
      i += consumedNext ? 2 : 1;
      continue;
    }
    if (TAKES_VALUE.includes(text)) {
      i += 2;
      continue;
    }
    if (text.startsWith("--")) {
      // A long option this parser does not know. It may take a value, so the word after it may be that value and not
      // the pattern — `pkill -f --ignore-case 'a||b'` would otherwise read `--ignore-case` as the pattern. UNKNOWN.
      unsettled = true;
      i += 1;
      continue;
    }
    if (text.startsWith("-") && pattern === null && !full) {
      // A leading hyphen with no `-f` yet is a flag. Once `-f` is set the pattern is positional, so a word like `-|` is
      // the pattern — pkill takes the first non-option operand, and `-|` is one only after `--`.
      i += 1;
      continue;
    }
    if (pattern === null) {
      pattern = text;
      dynamic = word.dynamic;
    }
    i += 1;
  }
  if (!full) {
    // Every dynamic word returned above, so a call reaching here is fully literal: no -f is settled, and a literal
    // no-full call is admitted.
    return { text: null, dynamic: false, why: "no -f" };
  }
  if (pattern === null) return { text: null, dynamic: false, why: "no pattern" };
  return { text: pattern, dynamic: dynamic || unsettled, why: null };
}

/** The programs that SIGNAL what they match. pgrep only lists, so its reach is not measured. */
const KILLALL = "k" + "illall";
const SIGNALLERS: readonly string[] = [PROC, KILLALL];

/** `REACH_MAX`: how many of your processes one pattern kill may signal (Python's `REACH_MAX`; the refusal says it too). */
const REACH = 4;

/** `_SIGNAL_WORD`: `-9`, `-TERM`, `-SIGKILL`, `-HUP`. A name is two letters or more. */
const SIGNAL_WORD = /(?:^-(?:[0-9]+|(?:SIG)?[A-Z][A-Z0-9+-]+)$)/u;

/** Python's str.isspace() set, as one character class body: Python's `\s`, which JS `\s` is not (RULES.md's table). */
const PY_S = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
/** pkill-only options pgrep rejects: the value-taking queue and the flag-only echo. */
const PKILL_ONLY_VALUE: readonly string[] = ["-q", "--queue"];
const PKILL_ONLY_FLAG: readonly string[] = ["-e", "--echo"];
/** Selectors that already name an owner, so the count does not add the caller's own uid. */
const OWNER_SELECTORS: readonly string[] = ["-u", "--euid", "-U", "--uid"];
/** killall's options: the flags that only change how it reports or waits, and those that take a value. */
const KILLALL_FLAGS: readonly string[] = ["-e", "--exact", "-g", "--process-group", "-i", "--interactive",
  "-q", "--quiet", "-v", "--verbose", "-w", "--wait"];
const KILLALL_VALUE: readonly string[] = ["-y", "--younger-than", "-o", "--older-than", "-n", "--ns", "-Z", "--context"];
const KILLALL_LONG_VALUE_PREFIXES: readonly string[] = ["--younger-than=", "--older-than=", "--ns=", "--context="];
const KILLALL_SHORT_FLAGS = "egiIlqrVvw";
const KILLALL_SHORT_VALUE = "usyonZ";

/** `_signal_zero(text)`: signal 0 delivers nothing. */
function signalZero(text: string): boolean {
  return text === "0" || text === "-0" || text === "SIG0";
}

/** `_own(argv)`: the selection limited to this account. `euid` is asked (a lazy getter) only when no selector names an
 *  owner, so a call that already selects `-u`/`--uid`/`--euid` reads no `pkill.euid`, as `_own` does not call geteuid. */
function own(argv: readonly string[], euid: () => string): string[] {
  if (argv.some((a) => OWNER_SELECTORS.includes(a) || a.startsWith("--euid=") || a.startsWith("--uid="))) {
    return argv.slice();
  }
  return ["-u", euid(), ...argv];
}

/** `_pkill_count(words)`: the argv `pgrep -c` would count, or a zero signal. "zero" is a signal-0 answer. */
type ReachArgv = { readonly argv: readonly string[] } | { readonly zero: true } | { readonly why: string };

function pkillArgv(words: readonly ShellReadWord[], euid: () => string): ReachArgv {
  const argv: string[] = [];
  let i = 0;
  const n = words.length;
  while (i < n) {
    const text = words[i].text;
    if (text === "--") {
      argv.push(...words.slice(i).map((w) => w.text));
      break;
    }
    if (text === "--signal" && i + 1 < n) {
      if (signalZero(words[i + 1].text)) return { zero: true };
      i += 2;
      continue;
    }
    if (text.startsWith("--signal=")) {
      if (signalZero(text.split("=").slice(1).join("="))) return { zero: true };
      i += 1;
      continue;
    }
    if (SIGNAL_WORD.test(text)) {
      if (signalZero(text)) return { zero: true };
      i += 1;
      continue;
    }
    if (PKILL_ONLY_VALUE.includes(text)) {
      i += 2;
      continue;
    }
    if (PKILL_ONLY_FLAG.includes(text)) {
      i += 1;
      continue;
    }
    argv.push(text);
    i += 1;
  }
  return { argv: own(argv, euid) };
}

/** `_killall_count(words)`: per name, a `pgrep` argv; or `["-u", user]` when `-u`/`--user` is given with no name. */
function killallArgvs(words: readonly ShellReadWord[], euid: () => string): ReachArgv[] | { readonly why: string } {
  let regexp = false, nocase = false, operands = false;
  let user: string | null = null;
  const names: string[] = [];
  let i = 0;
  const n = words.length;
  while (i < n) {
    const text = words[i].text;
    if (operands || !text.startsWith("-") || text === "-") {
      names.push(text);
      i += 1;
      continue;
    }
    if (text === "--") {
      operands = true;
      i += 1;
      continue;
    }
    if (text === "-l" || text === "--list" || text === "-V" || text === "--version") return [{ zero: true }];
    if (text === "-r" || text === "--regexp") {
      regexp = true;
      i += 1;
      continue;
    }
    if (text === "-I" || text === "--ignore-case") {
      nocase = true;
      i += 1;
      continue;
    }
    if (text === "-u" || text === "--user") {
      if (i + 1 < n && words[i + 1].text.length > 0) user = words[i + 1].text;
      i += 2;
      continue;
    }
    if (text.startsWith("--user=")) {
      const val = text.slice("--user=".length);
      if (val.length > 0) user = val;
      i += 1;
      continue;
    }
    if (text === "-s" || text === "--signal") {
      if (i + 1 < n && signalZero(words[i + 1].text)) return [{ zero: true }];
      i += 2;
      continue;
    }
    if (text.startsWith("--signal=")) {
      if (signalZero(text.slice("--signal=".length))) return [{ zero: true }];
      i += 1;
      continue;
    }
    if (KILLALL_VALUE.includes(text)) {
      i += 2;
      continue;
    }
    if (KILLALL_LONG_VALUE_PREFIXES.some((p) => text.startsWith(p))) {
      i += 1;
      continue;
    }
    if (SIGNAL_WORD.test(text)) {
      if (signalZero(text)) return [{ zero: true }];
      i += 1;
      continue;
    }
    if (KILLALL_FLAGS.includes(text)) {
      i += 1;
      continue;
    }
    if (!text.startsWith("--") && text.length > 1) {
      const letters = text.slice(1);
      let consumedNext = false;
      for (let at = 0; at < letters.length; at++) {
        const letter = letters[at];
        if (letter === "l" || letter === "V") return [{ zero: true }];
        if (letter === "r") {
          regexp = true;
        } else if (letter === "I") {
          nocase = true;
        } else if (KILLALL_SHORT_VALUE.includes(letter)) {
          const rest = letters.slice(at + 1);
          const val = rest.length > 0 ? rest : (i + 1 < n ? words[i + 1].text : "");
          if (rest.length === 0) consumedNext = true;
          if (letter === "u" && val.length > 0) {
            user = val;
          } else if (letter === "s" && val.length > 0 && signalZero(val)) {
            return [{ zero: true }];
          }
          break;
        } else if (!KILLALL_SHORT_FLAGS.includes(letter)) {
          return { why: "an option this reader does not know" };
        }
      }
      i += consumedNext ? 2 : 1;
      continue;
    }
    return { why: "an option this reader does not know" };
  }
  if (names.length === 0) {
    if (user !== null) return [{ argv: own(["-u", user], euid) }];
    return [];
  }
  const out: ReachArgv[] = [];
  for (const name of names) {
    const argv: string[] = [];
    if (nocase) argv.push("-i");
    if (!regexp) argv.push("-x");
    if (user !== null) argv.push("-u", user);
    out.push({ argv: own([...argv, "--", name], euid) });
  }
  return out;
}

/** `_script_kill(call)`'s patterns: a spawn whose first argument STARTS with a kill program, or a backquote in perl/ruby.
 *  Python's `\w` is `[\p{L}\p{N}_]` (JS `\w` is ASCII, and under /u it does not even parse), and `\b` is the pair of
 *  lookarounds that spell it. */
const W = "\\p{L}\\p{N}_";
const KILL_WORD = "[rRbBuUfF]{0,2}[\"'`]" + PY_S + "*(?:/usr/bin/|/bin/|/usr/local/bin/)?(pkill|killall)(?=" + PY_S + "|\"|'|`|,|\\]|\\)|$)";
const KILL_PROG = new RegExp("(?:[\\[(]" + PY_S + "*)?" + KILL_WORD, "uy");
const SPAWN_KILL_SRC =
  "(?<![" + W + "])(?:run|call|check_call|check_output|Popen|system|popen|getoutput|getstatusoutput|" +
    "exec[" + W + "]*|spawn[" + W + "]*)" + PY_S + "*\\(" + PY_S + "*(?:args" + PY_S + "*=" + PY_S + "*)?(?=(?:[\\[(]" + PY_S + "*)?" + KILL_WORD + ")";
const SPAWN_KILL = new RegExp(SPAWN_KILL_SRC, "u");
const SPAWN_KILL_ALL = new RegExp(SPAWN_KILL_SRC, "gu");
const BACKQUOTE_KILL = new RegExp("(?:`|%x[({\\[])\\s*(?:/usr/bin/|/bin/|/usr/local/bin/)?(pkill|killall)(?![" + W + "])", "u");
const PY_ESCAPES: { readonly [key: string]: string } = {
  "\\": "\\", "'": "'", '"': '"', n: "\n", r: "\r", t: "\t", a: "\x07", b: "\b", f: "\f", v: "\v",
};

function skipPyWs(text: string, i: number): number {
  const n = text.length;
  while (i < n) {
    const ch = text[i];
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      i += 1;
    } else if (ch === "#") {
      const nl = text.indexOf("\n", i);
      i = nl < 0 ? n : nl + 1;
    } else {
      break;
    }
  }
  return i;
}

function readPyString(text: string, start: number): readonly [string, number] | null {
  const n = text.length;
  let i = skipPyWs(text, start);
  let prefix = "";
  while (i < n && prefix.length < 2 && "rRbBuUfF".includes(text[i])) {
    prefix += text[i];
    i += 1;
  }
  if (prefix.toLowerCase().includes("f")) return null;
  if (i >= n || (text[i] !== "'" && text[i] !== '"')) return null;
  const raw = prefix.toLowerCase().includes("r");
  const q = text[i];
  const delim = text.slice(i, i + 3) === q + q + q ? q + q + q : q;
  i += delim.length;
  let out = "";
  while (!text.startsWith(delim, i)) {
    if (i >= n) return null;
    const ch = text[i];
    if (delim.length === 1 && ch === "\n") return null;
    if (ch === "\\") {
      if (i + 1 >= n) return null;
      const nxt = text[i + 1];
      if (raw) {
        out += "\\" + nxt;
        i += 2;
        continue;
      }
      if (nxt === "\n") {
        i += 2;
        continue;
      }
      if ("xuUN01234567".includes(nxt)) return null;
      out += nxt in PY_ESCAPES ? PY_ESCAPES[nxt] : "\\" + nxt;
      i += 2;
      continue;
    }
    out += ch;
    i += 1;
  }
  i += delim.length;
  const j = skipPyWs(text, i);
  if (j < n && !",])".includes(text[j])) return null;
  return [out, j];
}

type PySpawnArg = { readonly kind: "argv"; readonly items: readonly string[] } | { readonly kind: "shell"; readonly text: string };

function readPySpawnArg(text: string, start: number): PySpawnArg | null {
  const n = text.length;
  let i = skipPyWs(text, start);
  if (i >= n) return null;
  if (text[i] === "[" || text[i] === "(") {
    const close = text[i] === "[" ? "]" : ")";
    i += 1;
    const items: string[] = [];
    while (true) {
      i = skipPyWs(text, i);
      if (i < n && text[i] === close) {
        i += 1;
        break;
      }
      const parsed = readPyString(text, i);
      if (parsed === null) return null;
      items.push(parsed[0]);
      i = skipPyWs(text, parsed[1]);
      if (i < n && text[i] === ",") {
        i += 1;
        continue;
      }
      if (i < n && text[i] === close) {
        i += 1;
        break;
      }
      return null;
    }
    i = skipPyWs(text, i);
    if (i >= n || (text[i] !== "," && text[i] !== ")") || items.length === 0) return null;
    if (items.length === 1 && /[ \t\n\r]/.test(items[0])) return { kind: "shell", text: items[0] };
    return { kind: "argv", items };
  }
  const parsed = readPyString(text, i);
  if (parsed === null) return null;
  const [body, j] = parsed;
  if (j >= n || (text[j] !== "," && text[j] !== ")")) return null;
  return { kind: "shell", text: body };
}

function scriptOrigin(commands: readonly ShellCommand[], language: string, text: string): string {
  for (const c of commands) {
    if (c.program === language && (
      (c.stdin_body !== null && c.stdin_body[0] === text) || c.args.some((w) => w.text === text)
    )) {
      return c.origin === "remote" ? "remote" : "script";
    }
  }
  return "script";
}

function literalWord(text: string): ShellReadWord {
  return { text, dynamic: false, glob: false, literal_prefix: null, split: false };
}

interface JudgeCmd {
  readonly program: string;
  readonly origin: string;
  readonly args: readonly ShellReadWord[];
}

/** The identity words that name the caller: $USER, $LOGNAME, $UID, $EUID (with or without braces), $(id -u), $(id -un), $(whoami), and backtick forms. */
const IDENTITY_WORDS: readonly string[] = [
  "$USER", "${USER}", "$LOGNAME", "${LOGNAME}", "$UID", "${UID}", "$EUID", "${EUID}",
  "$(id -u)", "$(id -un)", "$(whoami)",
  "`id -u`", "`id -un`", "`whoami`",
];

/** True when `word` is a dynamic expansion whose whole text is one of `IDENTITY_WORDS` (never a literal `'$USER'`). */
function isIdentityWord(word: ShellReadWord): boolean {
  return word.dynamic && !word.glob && IDENTITY_WORDS.includes(word.text);
}

/** Emit a flag and its following argument, replacing the argument with `euid()` when `isOwner` and it is an identity word. */
function copyOptionValue(
  out: ShellReadWord[],
  args: readonly ShellReadWord[],
  i: number,
  isOwner: boolean,
  euid: () => string,
): readonly [number, boolean] {
  out.push(args[i]);
  if (i + 1 >= args.length) return [i + 1, false];
  if (isOwner && isIdentityWord(args[i + 1])) {
    out.push(literalWord(euid()));
    return [i + 2, true];
  }
  out.push(args[i + 1]);
  return [i + 2, false];
}

/** Match an attached owner-selector word (`--euid=$USER`, `--user=$USER`, `-u$USER`) whose prefix is strictly literal. */
function attachedOwnerFlag(word: ShellReadWord, prefixes: readonly string[]): string | null {
  if (!word.dynamic || word.glob) return null;
  for (const prefix of prefixes) {
    if (word.literal_prefix === prefix && word.text.startsWith(prefix) && IDENTITY_WORDS.includes(word.text.slice(prefix.length))) {
      return prefix.endsWith("=") ? prefix.slice(0, -1) : prefix;
    }
  }
  return null;
}

function settleIdentityWords(host: Host, program: string, args: readonly ShellReadWord[]): readonly ShellReadWord[] {
  const n = args.length;
  let cachedEuid: string | null = null;
  const euid = (): string => {
    if (cachedEuid === null) cachedEuid = host.fact("pkill.euid");
    return cachedEuid;
  };
  let changed = false;
  const out: ShellReadWord[] = [];
  let i = 0;

  if (program === KILLALL) {
    while (i < n) {
      const word = args[i];
      const text = word.text;
      if (!word.dynamic && text === "--") {
        out.push(...args.slice(i));
        break;
      }
      if (!word.dynamic && SIGNAL_WORD.test(text)) {
        out.push(word);
        i += 1;
        continue;
      }
      if (!word.dynamic && (text === "-u" || text === "--user")) {
        const [next, hit] = copyOptionValue(out, args, i, true, euid);
        changed = changed || hit;
        i = next;
        continue;
      }
      const flag = attachedOwnerFlag(word, ["--user=", "-u"]);
      if (flag !== null) {
        out.push(literalWord(flag), literalWord(euid()));
        changed = true;
        i += 1;
        continue;
      }
      if (!word.dynamic && (KILLALL_VALUE.includes(text) || text === "-s" || text === "--signal")) {
        const [next] = copyOptionValue(out, args, i, false, euid);
        i = next;
        continue;
      }
      if (text.startsWith("-") && !text.startsWith("--") && text.length > 1) {
        const letters = text.slice(1);
        let handled = false;
        for (let at = 0; at < letters.length; at++) {
          const letter = letters[at];
          if (KILLALL_SHORT_VALUE.includes(letter)) {
            const isOwner = letter === "u";
            const rest = letters.slice(at + 1);
            const prefix = text.slice(0, 1 + at + 1);
            if (rest.length === 0) {
              if (!word.dynamic && isOwner && i + 1 < n && isIdentityWord(args[i + 1])) {
                if (at > 0) out.push(literalWord("-" + letters.slice(0, at)));
                out.push(literalWord("-u"), literalWord(euid()));
                changed = true;
                i += 2;
              } else if (!word.dynamic) {
                const [next] = copyOptionValue(out, args, i, false, euid);
                i = next;
              } else {
                out.push(word);
                i += 1;
              }
            } else if (isOwner && word.dynamic && !word.glob && word.literal_prefix === prefix && IDENTITY_WORDS.includes(rest)) {
              if (at > 0) out.push(literalWord("-" + letters.slice(0, at)));
              out.push(literalWord("-u"), literalWord(euid()));
              changed = true;
              i += 1;
            } else {
              out.push(word);
              i += 1;
            }
            handled = true;
            break;
          }
          if (!KILLALL_SHORT_FLAGS.includes(letter)) break;
        }
        if (handled) continue;
      }
      out.push(word);
      i += 1;
    }
    return changed ? out : args;
  }

  while (i < n) {
    const word = args[i];
    const text = word.text;
    if (!word.dynamic && text === "--") {
      out.push(...args.slice(i));
      break;
    }
    if (!word.dynamic && SIGNAL_WORD.test(text)) {
      out.push(word);
      i += 1;
      continue;
    }
    if (!word.dynamic && TAKES_VALUE.includes(text)) {
      const [next, hit] = copyOptionValue(out, args, i, OWNER_SELECTORS.includes(text), euid);
      changed = changed || hit;
      i = next;
      continue;
    }
    const flag = attachedOwnerFlag(word, ["--euid=", "--uid="]);
    if (flag !== null) {
      out.push(literalWord(flag), literalWord(euid()));
      changed = true;
      i += 1;
      continue;
    }
    if (text.startsWith("-") && !text.startsWith("--") && text.length > 1) {
      const letters = text.slice(1);
      let handled = false;
      for (let at = 0; at < letters.length; at++) {
        const letter = letters[at];
        if (!SHORT_VALUE.includes(letter)) continue;
        const isOwner = letter === "u" || letter === "U";
        const rest = letters.slice(at + 1);
        const prefix = text.slice(0, 1 + at + 1);
        if (rest.length === 0) {
          if (!word.dynamic && isOwner && i + 1 < n && isIdentityWord(args[i + 1])) {
            if (at > 0) out.push(literalWord("-" + letters.slice(0, at)));
            out.push(literalWord("-" + letter), literalWord(euid()));
            changed = true;
            i += 2;
          } else if (!word.dynamic) {
            const [next] = copyOptionValue(out, args, i, false, euid);
            i = next;
          } else {
            out.push(word);
            i += 1;
          }
        } else if (isOwner && word.dynamic && !word.glob && word.literal_prefix === prefix && IDENTITY_WORDS.includes(rest)) {
          if (at > 0) out.push(literalWord("-" + letters.slice(0, at)));
          out.push(literalWord("-" + letter), literalWord(euid()));
          changed = true;
          i += 1;
        } else {
          out.push(word);
          i += 1;
        }
        handled = true;
        break;
      }
      if (handled) continue;
    }
    out.push(word);
    i += 1;
  }
  return changed ? out : args;
}

function judgeCommands(host: Host, commands: readonly JudgeCmd[], unsettled: [string, string][]): Verdict | null {
  for (const c of commands) {
    if (!MATCHERS.includes(c.program)) continue;
    const args = settleIdentityWords(host, c.program, c.args);
    const pattern = readPattern(args);
    if (pattern.dynamic) {
      // Either the pattern is computed, or a computed word may have been the `-f` itself. Both are UNKNOWN, and UNKNOWN
      // is unsettled, never a refusal.
      unsettled.push(["computed", "`" + c.program + "`'s option or pattern is computed"]);
      continue;
    }
    if (pattern.text === null) {
      const refused = reachRefusal(host, c.program, c.origin, args);
      if (refused) return refused;
      continue;
    }
    const answered = host.fact("pkill.matches_empty", pattern.text);
    if (answered.empty === null) {
      // `_matches_empty` returns (None, why): the why is the engine's reason.
      unsettled.push(["unreadable", "`" + c.program + " -f` pattern can't be read (" + answered.why + ")"]);
      continue;
    }
    if (answered.empty === true) {
      // `_matches_empty` returns (True, why): the why is "the pattern is empty" or "the pattern matches the empty string…".
      return {
        kind: "refuse",
        reason: "this `" + c.program + " -f " + pyRepr(pattern.text) + "` " + answered.why + ". It would match " +
          "every process you own, not the one you named. Name the process by a pattern that cannot match an empty " +
          "command line, or use `" + c.program + " -x NAME`.",
      };
    }
    const refused = reachRefusal(host, c.program, c.origin, args);
    if (refused) return refused;
  }
  for (const c of commands) {
    if (c.program === KILLALL) {
      const args = settleIdentityWords(host, c.program, c.args);
      const refused = reachRefusal(host, c.program, c.origin, args);
      if (refused) return refused;
    }
  }
  return null;
}

/** `_reach_refusal(c)`: a refusal when this local kill would signal more than REACH_MAX, else null. */
function reachRefusal(host: Host, program: string, origin: string, args: readonly ShellReadWord[]): Verdict | null {
  if (!SIGNALLERS.includes(program) || origin === "remote") return null;
  const euid = (): string => host.fact("pkill.euid");
  const argvs = program === PROC ? [pkillArgv(args, euid)] : killallArgvs(args, euid);
  if (!Array.isArray(argvs)) return null; // an option this reader does not know: no count, and the rung admits
  let total = 0;
  for (const one of argvs) {
    if ("zero" in one) return null;
    if ("why" in one) return null;
    const count = host.fact("pkill.reach", [...one.argv]);
    if (count === null) return null;
    total += count;
  }
  if (total <= REACH) return null;
  return {
    kind: "refuse",
    reason: "this `" + program + "` would signal " + total + " of your processes right now (`pgrep -c` over the same " +
      "selection), more than the " + REACH + " a kill of your own job reaches. A short name or a common word matches other seats, " +
      "the IDE and the desktop. List them with `pgrep -a`, then `kill PID` the ones you own, or stop " +
      "their unit. `" + program + " -c` is not a dry run: it signals every match and then counts.",
  };
}

/** The plain kill. */
const PLAIN = "kill";
/** A target that is -1 to the kernel. The program kill reads 4294967295 into 32 bits: -1 again. */
const TARGET_ALL = /^\s*(?:-0*1|4294967295)\s*$/u;
/** kill's words that take the next one as their value; the first three name the signal. */
const PLAIN_SIGNAL: readonly string[] = ["-s", "-n", "--signal"];
const PLAIN_VALUE: readonly string[] = ["-q", "--queue"];
/** kill's words that only list or explain. */
const PLAIN_LIST: readonly string[] = ["-l", "-L", "-t", "--list", "--table", "--help", "-h", "-V", "--version"];
/** Programs that run a command standing among their words. */
const RUNNERS: readonly string[] = ["busybox", "toybox", "systemd-run", "strace", "parallel", "find", "watch", "unshare", "nsenter", "setpriv", "runuser", "chroot"];
/** Interpreters by any name (`python3.11`, `bun`), and the option before the code they run. */
const INTERPRETER = /^(?:python[0-9.]*|node|nodejs|bun|deno|perl|ruby|uv)$/u;
const CODE_OPTION = /^(?:-[A-Za-z]*[cepE]|--eval|--print)$/u;
const FEEDERS: readonly string[] = ["echo", "printf"];
const SHELL_PROGRAMS: readonly string[] = ["sh", "bash", "dash", "zsh", "ksh"];
/** A text worth a second reading: it holds a kill and a -1 past it. Two steps, so a long text is walked once. */
function mentionsAll(text: string): boolean {
  const at = text.search(/(?<![A-Za-z0-9_-])kill(?![A-Za-z0-9_-])/u);
  return at >= 0 && /-0*1(?![0-9A-Za-z_])/u.test(text.slice(at));
}
/** Programs whose own -c takes a line for the shell, and the tmux commands that run or type one. */
const LINE_OPTION: readonly string[] = ["su", "runuser", "script"];
const TMUX_LINE = /^(?:new(?:-session|-window)?|neww|split(?:-window|w)|respawn(?:-pane|-window|p|w)|send(?:-keys)?|run(?:-shell)?|if(?:-shell)?)$/u;
/** The texts `c` hands on to a shell: behind the -c of a shell among its words or of its own, and the lines watch and tmux run. */
function handedTexts(c: ShellCommand): readonly string[] {
  if (c.program === "watch" || c.program === "parallel" || (c.program === "tmux" && c.args.some((w) => TMUX_LINE.test(w.text)))) return c.args.map((w) => w.text);
  if (!LINE_OPTION.includes(c.program) && c.program !== "screen" && !RUNNERS.includes(c.program)) return [];
  const shell = LINE_OPTION.includes(c.program) ? 0 : c.args.findIndex((w) => SHELL_PROGRAMS.includes(w.text.split("/").pop() ?? ""));
  return shell < 0 ? [] : c.args.filter((_, i) => i > shell && /^(?:-[A-Za-z]*c|--command)$/u.test(c.args[i - 1].text)).map((w) => w.text);
}
/** How deep a text inside a text is read (a trap's text, a script's spawn). */
const DEPTH = 3;

/** The words a plain kill takes as targets. The first word like `-TERM` or `-1` is the signal, unless -s or -n named it
 *  (bash, kill_builtin); past the signal, past `--` and past the first target every word is a target. */
function plainTargets(words: readonly ShellReadWord[]): readonly ShellReadWord[] {
  let signal = false;
  for (let i = 0; i < words.length; i++) {
    const text = words[i].text;
    if (text === "--") return words.slice(i + 1);
    if (PLAIN_LIST.includes(text)) return [];
    if (PLAIN_SIGNAL.includes(text) || PLAIN_VALUE.includes(text)) {
      signal = signal || PLAIN_SIGNAL.includes(text);
      i += 1;
    } else if (text.startsWith("--")) {
      signal = signal || text.startsWith("--signal=");
    } else if (!signal && text.startsWith("-") && text.length > 1) {
      signal = true;
    } else {
      return words.slice(i);
    }
  }
  return [];
}

/** Whether this call says that `word` is -1: as it stands, by a name it bound (`PG=1; ... -$PG`), by the default it names
 *  (`-${PG:-1}`), or by an item of the loop it stands in. */
function saysAll(read: ShellRead, at: number, word: ShellReadWord): boolean {
  if (!word.dynamic) return TARGET_ALL.test(word.text);
  const named = /^([^$]*)\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)(?::?[-=]([^{}$]*))?\})$/u.exec(word.text);
  if (named === null) return false;
  const values: string[] = [];
  const bound = read.bound[named[2] ?? named[3]];
  if (bound !== undefined) values.push(bound);
  if (named[4] !== undefined) values.push(named[4]);
  if (named[1] === "") {
    for (const loop of read.loop_bodies) {
      if (loop.first <= at && at < loop.end) values.push(...(loop.items ?? []).filter((w) => !w.dynamic).map((w) => w.text));
    }
  }
  return values.some((value) => TARGET_ALL.test(named[1] + value));
}

/** The words `echo` or `printf` hands to command `c` through a pipe, as far as they are literal. */
function fedWords(read: ShellRead, c: ShellCommand): readonly string[] {
  const from = c.piped_from === null ? undefined : read.commands[c.piped_from];
  if (from === undefined || !FEEDERS.includes(from.program)) return [];
  return from.args.filter((w) => !w.dynamic).map((w) => w.text.replace(/\\n/gu, "\n"));
}

/** Whether `user` names the account this runs as: its number, USER/LOGNAME, or its home folder name. */
function ownAccount(host: Host, user: ShellReadWord): boolean {
  if (isIdentityWord(user) || (!user.dynamic && (user.text === "" || user.text === host.fact("pkill.euid")))) return true;
  if (user.dynamic) return false;
  return [host.fact("env", "USER"), host.fact("env", "LOGNAME"), (host.fact("env", "HOME") ?? "").replace(/\/+$/u, "").split("/").pop()].some((v) => Boolean(v) && user.text === v);
}

/** Whether a pgrep selection names this account and nothing narrower: `-u USER` alone, or with a pattern like `.`. */
function wholeAccount(host: Host, argv: readonly string[]): boolean {
  for (let i = 0; i < argv.length; i++) {
    const text = argv[i];
    const attached = /^(?:-[uU]|--e?uid=)(.+)$/u.exec(text);
    if (OWNER_SELECTORS.includes(text) || attached !== null) {
      if (attached === null) i += 1;
      if (!ownAccount(host, literalWord(attached !== null ? attached[1] : argv[i] ?? ""))) return false;
    } else if (!/^(?:-[faxi]+|--full|--|[.*^$]+)$/u.test(text)) {
      return false;
    }
  }
  return true;
}

function refuseAll(act: string): Verdict {
  return {
    kind: "refuse",
    reason: act + " reaches every program of this user on that machine at once: all agents, fleet, Orca, the desktop. On 12-27 one " +
      "such line, typed to try it out, stopped the hub for an hour. End one process by its number, read in the same minute: " +
      "`kill PID` (`pgrep -a NAME` shows it); end one group with `kill -TERM -- -GROUP`, GROUP above 1. To see what a signal does, use " +
      "a fab job, which has its own processes on another machine: " +
      "`fab test --repo <checkout> -- sh -c 'sleep 60 & kill -TERM $!; wait $!; echo rc=$?'`.",
  };
}

/** Whether `words`, a plain kill's, hold the target -1. */
function killsAll(read: ShellRead, at: number, words: readonly ShellReadWord[]): boolean {
  return plainTargets(words).some((word) => saysAll(read, at, word));
}

function everybody(host: Host, read: ShellRead, depth: number): Verdict | null {
  const texts: string[] = [];
  const scripts: (readonly [string, string])[] = [...read.scripts];
  for (let at = 0; at < read.commands.length; at++) {
    const c = read.commands[at];
    texts.push(...handedTexts(c));
    if (c.program === PLAIN) {
      const fed = c.wrapped.includes("xargs") ? fedWords(read, c).join(" ").split(/\s+/u).filter((w) => w !== "") : [];
      const holds = c.args.some((w) => w.text.includes("{}"));
      const calls = !holds ? [[...c.args, ...fed.map(literalWord)]]
        : fed.map((item) => c.args.map((w) => literalWord(w.text.replace("{}", () => item))));
      if (calls.some((words) => killsAll(read, at, words)) || killsAll(read, at, c.args)) return refuseAll("this `" + PLAIN + "` has the target -1, and that");
    } else if (c.program === "trap") {
      const act = c.args.find((w) => !w.text.startsWith("-"));
      if (act !== undefined) texts.push(act.text);
    } else if (RUNNERS.includes(c.program)) {
      const i = c.args.findIndex((w, j) => !w.dynamic && w.text.split("/").pop() === PLAIN && (c.program !== "find" || (j > 0 && /^-(?:exec|ok)(?:dir)?$/u.test(c.args[j - 1].text))));
      const end = c.program === "find" && i >= 0 ? c.args.findIndex((w, j) => j > i && (w.text === ";" || w.text === "+")) : -1;
      if (i >= 0 && killsAll(read, at, c.args.slice(i + 1, end < 0 ? c.args.length : end))) return refuseAll("this `" + PLAIN + "` has the target -1, and that");
    } else if (SHELL_PROGRAMS.includes(c.program)) {
      texts.push(fedWords(read, c).join(" "));
    } else if (c.program === "k" + "illall5") {
      return refuseAll("`" + c.program + "`");
    } else if (INTERPRETER.test(c.program)) {
      const language = /^(?:python|uv)/u.test(c.program) ? "python" : /^(?:perl|ruby)$/u.test(c.program) ? c.program : "node";
      const code = c.args.findIndex((w) => CODE_OPTION.test(w.text));
      if (code >= 0 && code + 1 < c.args.length) scripts.push([language, c.args[code + 1].text]);
    } else if (SIGNALLERS.includes(c.program) && c.origin === "remote") {
      const words = settleIdentityWords(host, c.program, c.args);
      if (words.length === 0 || words.some((w) => w.dynamic)) continue;
      // No selector names an owner: "" stands for the account the call runs as.
      const argvs = c.program === PROC ? [pkillArgv(words, () => "")] : killallArgvs(words, () => "");
      if (Array.isArray(argvs) && argvs.some((one) => "argv" in one && wholeAccount(host, one.argv))) {
        return refuseAll("this `" + c.program + "` names the account and no program, and that");
      }
    } else if (c.program === "loginctl") {
      const verb = c.args.findIndex((w) => w.text === "terminate-user" || w.text === "kill-user");
      const users = verb < 0 ? [] : c.args.slice(verb + 1).filter((w) => !w.text.startsWith("-"));
      if (users.some((user) => ownAccount(host, user))) return refuseAll("this end of a user by `loginctl`");
    } else if (c.program === "systemctl" && endsUserManager(host, c.args)) {
      return refuseAll("this `systemctl` ends the user manager, and that");
    }
  }
  for (const [language, body] of scripts) {
    const src = body ?? "";
    if (!src.includes(PLAIN)) continue;
    const listed = language === "perl" || language === "ruby";
    const code = codeOnly(language, src);
    if ((listed ? LIST_KILL_ALL : CALL_KILL_ALL).test(code)) return refuseAll("this " + language + " code signals the target -1, and that");
    if (!mentionsAll(src)) continue;
    texts.push(...spawnedTexts(src, code));
    if (listed) texts.push(...[...code.matchAll(/`[^`]*`/gu)].map((m) => src.slice(m.index + 1, m.index + m[0].length - 1)));
  }
  if (depth >= DEPTH) return null;
  for (const text of texts) {
    if (!mentionsAll(text)) continue;
    const refused = everybody(host, host.fact("shell.read", { text, cwd: null }), depth + 1);
    if (refused !== null) return refused;
  }
  return null;
}

/** `systemctl --user exit`, its exit.target, and a stop, restart or kill of the account's own user@ID or user-ID.slice. */
function endsUserManager(host: Host, args: readonly ShellReadWord[]): boolean {
  const at = verbAt(args);
  if (at >= args.length || args[at].dynamic) return false;
  if (args[at].text === "exit") return true;
  const units = args.slice(at + 1);
  if (args[at].text === "start" || args[at].text === "isolate") return units.some((w) => w.text === "exit.target" || w.text === "shutdown.target");
  if (!units.some((w) => /^user[@-]/u.test(w.text))) return false;
  const euid = host.fact("pkill.euid");
  const words = args.map((w) => {
    const own = w.dynamic ? IDENTITY_WORDS.find((id) => w.text.includes(id)) : undefined;
    return own === undefined ? w : literalWord(w.text.replace(own, () => euid));
  });
  return unitHits("systemctl", words, ["user@" + euid, "user-" + euid + ".slice"]).hits.length > 0;
}

/** `os.kill(-1, ...)`, `process.kill(-1)`, `libc.kill(-1, 9)`; killpg of group 1 is the same call. */
const CALL_KILL_ALL = new RegExp("(?<![" + W + "])(?:kill\\s*\\(\\s*(?:pid\\s*=\\s*)?-\\s*1\\s*[,)]|killpg\\s*\\(\\s*1\\s*,)", "u");
/** perl's and ruby's `kill SIGNAL, ..., -1`. */
const LIST_KILL_ALL = new RegExp("(?<![" + W + "])kill(?![" + W + "])[^;\\n]*?(?:,|=>)\\s*-\\s*1\\s*(?=[,;)}\\]\\n]|$|\\s(?:if|unless|or|and)\\s)", "u");
const SPAWN_ANY = new RegExp("(?<![" + W + "])(?:run|call|check_call|check_output|Popen|system|popen|getoutput|getstatusoutput|" +
  "exec[" + W + "]*|spawn[" + W + "]*)\\s*\\(\\s*(?:args\\s*=\\s*)?", "gu");

/** `src` with the inside of its strings and comments blanked, each place kept: a script that only mentions a kill in a text it
 *  prints or writes is not one that sends it. */
function codeOnly(language: string, src: string): string {
  const js = language === "node";
  let out = "";
  let i = 0;
  while (i < src.length) {
    const ch = src[i];
    let end = -1;
    let open = 0;
    if (js ? src.startsWith("//", i) : ch === "#" && src[i - 1] !== "$") {
      end = src.indexOf("\n", i);
      end = end < 0 ? src.length : end;
    } else if (js && src.startsWith("/*", i)) {
      end = src.indexOf("*/", i + 2);
      end = end < 0 ? src.length : end;
    } else if (ch === "'" || ch === '"' || (ch === "`" && js)) {
      const quote = language.startsWith("python") && src.startsWith(ch + ch + ch, i) ? ch + ch + ch : ch;
      open = quote.length;
      end = i + open;
      while (end < src.length && !src.startsWith(quote, end)) {
        if (open === 1 && src[end] === "\n" && ch !== "`" && (js || language.startsWith("python"))) break;
        end += src[end] === "\\" ? 2 : 1;
      }
      end = Math.min(end + (src.startsWith(quote, end) ? open : 0), src.length);
    }
    if (end < 0) {
      out += ch;
      i += 1;
      continue;
    }
    // No u flag: one blank for each code unit keeps every place.
    out += src.slice(i, Math.min(i + open, end)) + src.slice(i + open, Math.max(end - open, i + open)).replace(/[^\n]/g, " ") +
      src.slice(Math.max(end - open, i + open), end);
    i = end;
  }
  return out;
}

/** The shell texts a script body hands to a spawn, an argv written as one. */
function spawnedTexts(src: string, code: string): string[] {
  const texts: string[] = [];
  const quoted = (items: readonly string[]): string => items.map((item) => "'" + item.replace(/'/gu, "'\\''") + "'").join(" ");
  SPAWN_ANY.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = SPAWN_ANY.exec(code)) !== null) {
    const at = match.index + match[0].length;
    if (src[at] === "`") {
      texts.push(src.slice(at + 1).split("`")[0]);
      continue;
    }
    const first = readPySpawnArg(src, at);
    if (first === null) continue;
    if (first.kind === "argv") {
      texts.push(quoted(first.items));
      continue;
    }
    // node's spawn('PROGRAM', ['ARG', ...]).
    const past = readPyString(src, at);
    const rest = past !== null && src[past[1]] === "," ? readPySpawnArg(src, past[1] + 1) : null;
    texts.push(rest !== null && rest.kind === "argv" ? quoted([first.text, ...rest.items]) : first.text);
  }
  return texts;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const read = host.fact("shell.parse");
  const all = everybody(host, read, 0);
  if (all !== null) return all;
  const unsettled: [string, string][] = [];
  const topRefused = judgeCommands(host, read.commands, unsettled);
  if (topRefused) return topRefused;
  for (const [language, text] of read.scripts) {
    const src = text ?? "";
    if (language.startsWith("python")) {
      const origin = scriptOrigin(read.commands, language, text);
      SPAWN_KILL_ALL.lastIndex = 0;
      let match: RegExpExecArray | null;
      while ((match = SPAWN_KILL_ALL.exec(src)) !== null) {
        const at = match.index + match[0].length;
        KILL_PROG.lastIndex = at;
        const progMatch = KILL_PROG.exec(src);
        const progName = progMatch !== null ? progMatch[1] : PROC;
        const parsed = readPySpawnArg(src, at);
        if (parsed === null) {
          unsettled.push(["script-body", "a " + language + " body runs `" + progName + "`, and the guard reads only shell argv"]);
          continue;
        }
        if (parsed.kind === "argv") {
          const prog = parsed.items[0].split("/").pop() ?? "";
          const cmd: JudgeCmd = { program: prog, origin, args: parsed.items.slice(1).map(literalWord) };
          const refused = judgeCommands(host, [cmd], unsettled);
          if (refused) return refused;
        } else {
          const nested = host.fact("shell.read", { text: parsed.text, cwd: null });
          if (nested.unread !== null) {
            unsettled.push(["script-body", "a " + language + " body runs `" + progName + "`, and the guard reads only shell argv"]);
            continue;
          }
          const cmds: readonly JudgeCmd[] = origin === "remote"
            ? nested.commands.map((nc) => ({ program: nc.program, origin: "remote", args: nc.args }))
            : nested.commands;
          if (!cmds.some((nc) => MATCHERS.includes(nc.program) || nc.program === KILLALL)) {
            unsettled.push(["script-body", "a " + language + " body runs `" + progName + "`, and the guard reads only shell argv"]);
            continue;
          }
          const refused = judgeCommands(host, cmds, unsettled);
          if (refused) return refused;
        }
      }
      continue;
    }
    let found = SPAWN_KILL.exec(src);
    let progName: string | null = null;
    if (found !== null) {
      KILL_PROG.lastIndex = found.index + found[0].length;
      const progMatch = KILL_PROG.exec(src);
      progName = progMatch !== null ? progMatch[1] : PROC;
    } else if (language === "perl" || language === "ruby") {
      found = BACKQUOTE_KILL.exec(src);
      if (found !== null) progName = found[1];
    }
    if (found !== null && progName !== null) {
      unsettled.push(["script-body", "a " + language + " body runs `" + progName + "`, and the guard reads only shell argv"]);
      break;
    }
  }
  const stops = unitStops(host, read.commands, unsettled);
  if (stops !== null && stops.kind === "refuse") return stops;
  const notes: string[] = [];
  const effects: Effect[] = [];
  if (stops !== null && stops.kind === "note") {
    notes.push(stops.text);
    effects.push(...(stops.effects ?? []));
  }
  if (unsettled.length > 0) {
    const reason = String(host.fact("friction.bypass_prefix")) + "guard-unsettled." + descriptor.id;
    const session = host.fact("payload", "session_id");
    notes.push("[fleet argv-guard] NOTE: " + descriptor.id + " could not settle this call (" + unsettled.map((u) => u[1]).join("; ") +
      "); call allowed, an unsettled guard never refuses. Counted as " + reason + ".");
    effects.push({
      op: "friction_record",
      args: { guard: "argv-guard", reason, session: typeof session === "string" ? session : null, facts: { branch: unsettled[0][0] } },
    });
  }
  if (notes.length === 0) return { kind: "abstain" };
  return { kind: "note", text: notes.join("\n"), effects };
}

/** `UNIT_STOP_VERBS`: the systemctl verbs that end a unit's processes. `reload` is the door's warm hand-over, not here. */
const UNIT_STOP_VERBS: readonly string[] = ["stop", "restart", "try-restart", "condrestart", "reload-or-restart",
  "try-reload-or-restart", "force-reload", "kill"];
/** `SYSTEMCTL_VALUE`: systemctl's options that take the next word as their value. */
const SYSTEMCTL_VALUE: readonly string[] = ["-t", "--type", "-p", "--property", "-P", "-H", "--host", "-M", "--machine",
  "-n", "--lines", "-o", "--output", "-s", "--signal", "--state", "--kill-whom", "--kill-value", "--job-mode", "--root",
  "--what", "--timestamp", "--image", "--drop-in", "--when"];
const SERVICE_SUFFIX = ".service";
/** `_TRIM`: the ASCII whitespace a reason is trimmed of, as the rung's `str.strip(_TRIM)`. */
const TRIM = " \t\n\r\v\f";

function unitName(text: string): string {
  return text.endsWith(SERVICE_SUFFIX) ? text.slice(0, text.length - SERVICE_SUFFIX.length) : text;
}

/** `_unit_pattern`: `*` and `?` as an anchored regex; null for a class. */
function unitPattern(pattern: string): RegExp | null {
  if (pattern.includes("[")) return null;
  let src = "";
  for (const ch of pattern) {
    if (ch === "*") src += ".*";
    else if (ch === "?") src += ".";
    else src += ch.replace(/[.^${}()|[\]\\+]/gu, "\\$&");
  }
  return new RegExp("^(?:" + src + ")$", "u");
}

interface UnitHits {
  readonly hits: readonly string[];
  readonly why: string | null;
  readonly verb: string | null;
}

/** Where a systemctl call's verb stands: the first word past its options. */
function verbAt(words: readonly ShellReadWord[]): number {
  let i = 0;
  while (i < words.length) {
    const text = words[i].text;
    if (text === "--") return i + 1;
    if (words[i].dynamic || !text.startsWith("-")) break;
    i += SYSTEMCTL_VALUE.includes(text) ? 2 : 1;
  }
  return i;
}

/** `_unit_hits`: the listed units a systemctl stop, restart or kill names, why that can't be said, and the verb. */
function unitHits(program: string, words: readonly ShellReadWord[], units: readonly string[]): UnitHits {
  if (program !== "systemctl") return { hits: [], why: null, verb: null };
  const i = verbAt(words);
  if (i >= words.length) return { hits: [], why: null, verb: null };
  const verbWord = words[i];
  if (!verbWord.dynamic && !UNIT_STOP_VERBS.includes(verbWord.text)) return { hits: [], why: null, verb: null };
  const hits: string[] = [];
  let why: string | null = null;
  let j = i + 1;
  while (j < words.length) {
    const word = words[j];
    const text = word.text;
    if (!word.dynamic && text.startsWith("-")) {
      j += SYSTEMCTL_VALUE.includes(text) ? 2 : 1;
      continue;
    }
    j += 1;
    if (word.dynamic || word.split) {
      why = why ?? "a unit name is computed";
      continue;
    }
    const name = unitName(text);
    if (name.includes("*") || name.includes("?") || name.includes("[")) {
      const pattern = unitPattern(name);
      if (pattern === null) {
        why = why ?? "a unit pattern holds a class";
        continue;
      }
      for (const u of units) if (pattern.test(u) && !hits.includes(u)) hits.push(u);
    } else if (units.includes(name) && !hits.includes(name)) {
      hits.push(name);
    }
  }
  if (verbWord.dynamic) return { hits: [], why: hits.length > 0 || why !== null ? "the systemctl verb is computed" : null, verb: null };
  return { hits, why, verb: verbWord.text };
}

function trimAscii(text: string): string {
  let a = 0;
  let b = text.length;
  while (a < b && TRIM.includes(text[a])) a += 1;
  while (b > a && TRIM.includes(text[b - 1])) b -= 1;
  return text.slice(a, b);
}

/** `_unit_reason`: the reason the command gives in its own environment, trimmed, or null. */
function unitReason(command: ShellCommand, envName: string): string | null {
  const word = envName ? command.assigns[envName] : undefined;
  const text = word !== undefined ? trimAscii(word.text) : "";
  return text ? text : null;
}

/** `_intent_line` + `_intent`: one intent line's effect. The host stamps the time and the seat when it writes. */
function intentEffect(host: Host, verdict: string, command: ShellCommand, hits: readonly string[], reason: string | null): Effect {
  const rawSession = host.fact("payload", "session_id");
  const rawAgent = host.fact("payload", "agent_id");
  const session = typeof rawSession === "string" && rawSession ? rawSession : null;
  const agent = typeof rawAgent === "string" && rawAgent ? rawAgent : null;
  const tree = host.fact("caller.lineage");
  const text = "unit-guard " + verdict + ": " + command.words.map((w) => w.text).join(" ") + " (units " + hits.join(", ") +
    ") | why: " + (reason ?? "(none given)") + " | session " + (session ?? "-") + " agent " + (agent ?? "-") +
    " | pids " + (tree.length > 0 ? tree.join(" < ") : "unread");
  return { op: "intent_append", args: { text, session } };
}

/** `_unit_stops`: a refusal for a listed unit's stop with no reason, a note for one with a reason, else null. */
function unitStops(host: Host, commands: readonly ShellCommand[], unsettled: [string, string][]): Verdict | null {
  const raw = host.fact("setting", "judge.unit_stop_units");
  const units = (Array.isArray(raw) ? raw : []).map((u) => unitName(String(u)));
  if (units.length === 0) return null;
  const rawEnv = host.fact("setting", "judge.unit_stop_reason_env");
  const envName = rawEnv ? String(rawEnv) : "";
  const allowed: [ShellCommand, readonly string[], string][] = [];
  for (const c of commands) {
    const { hits, why, verb } = unitHits(c.program, c.args, units);
    if (why !== null) {
      unsettled.push(["unit-computed", "`systemctl` " + why]);
      continue;
    }
    if (hits.length === 0) continue;
    const reason = unitReason(c, envName);
    if (reason === null) {
      const effect = intentEffect(host, "REFUSED", c, hits, null);
      const form = (envName || "FLEET_WHY") + "='<why>' " + c.words.map((w) => w.text).join(" ");
      return {
        kind: "refuse",
        reason: "this `systemctl " + verb + "` stops " + hits.join(", ") + ", a core fleet unit (judge.unit_stop_units), " +
          "and the call does not say why: on 12-05 the front and fabd were restarted three times and no seat could be " +
          "named. Say why in the call itself and it runs: `" + form + "`. Refused or run, the act is written to the " +
          "intent log with your seat, session and pid tree (this refusal was). The release door's swap and the release " +
          "follower need none of this.",
        effects: [effect],
      };
    }
    allowed.push([c, hits, reason]);
  }
  const effects: Effect[] = allowed.map(([c, hits, reason]) => intentEffect(host, "ALLOWED", c, hits, reason));
  if (allowed.length === 0) return null;
  return {
    kind: "note",
    text: "[fleet argv-guard] NOTE: the stop of " + allowed.flatMap(([, hits]) => hits).join(", ") +
      " is written to the intent log with your reason, seat, session and pid tree (judge.unit_stop_units).",
    effects,
  };
}

/** Python's `%r` of a string: single-quoted, with `'` and `\` escaped, as `repr` writes it for the ASCII cases here. */
function pyRepr(text: string): string {
  // repr picks single quotes unless the text holds a single quote and no double quote; the rung's patterns are regex
  // text that can hold either, so this follows CPython's rule.
  const quote = text.includes("'") && !text.includes('"') ? '"' : "'";
  let out = "";
  for (const ch of text) {
    if (ch === "\\") out += "\\\\";
    else if (ch === quote) out += "\\" + quote;
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (ch === "\t") out += "\\t";
    else out += ch;
  }
  return quote + out + quote;
}
