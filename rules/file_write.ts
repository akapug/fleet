// TWO ENTRY POINTS, ONE PATH LIST (Python's own shape). The file tools name their target in `file_path`; a shell writes
// the same file with `>`/`>>`/`tee`. Both read the same posture predicates, so a name refused at one is refused at the
// other.
//
// WHERE THIS RULE DEFERS (each a branch whose read is not hosted yet; Python answers the call, as it does today):
//   - a call with no absolute cwd (Python falls back to the hook process's own cwd), or no HOME (`expanduser`)
//     (`file-write.no_cwd`, `file-write.no_home`, `file-write.relative_path`);
//   - a write into a shared checkout that `work.shared_checkout_projects` opts in: admitting it reads the lease ledger
//     and git status and ACQUIRES a path lease, a write no verdict carries (`file-write.shared_lease`). A shared
//     checkout no word opts in is refused here, as Python refuses it; a lane, a plain clone and no repository pass.
import type { Effect, Facts, GitCall, Host, Json, PathStat, RungDescriptor, ShellCommand, ShellRead, ShellReadWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "file-write",
  events: [
    "PreToolUse:Write",
    "PreToolUse:Edit",
    "PreToolUse:NotebookEdit",
    "PreToolUse:MultiEdit",
    "PreToolUse:Bash",
    "PreToolUse:Monitor",
    "PreToolUse:mcp__",
  ],
  phase: "judge",
  cost: "cheap",
  facts: [
    "shell.parse",
    "shell.python",
    "git.calls",
    "payload:tool_input",
    "env:HOME",
    "env:TMPDIR",
    "env:CLAUDE_CODE_TMPDIR",
    "path.realpath",
    "path.stat",
    "path.read",
    "path.walk",
    "caller.cwd",
    "fab.node",
    "setting:judge.protected_write_paths",
    "setting:judge.authorized_write_paths",
    "setting:judge.task_grant_scope",
    "setting:chat.join_temporary_roots",
    "setting:judge.staging_write_overrides",
    "setting:judge.node_host_writes",
    "setting:judge.hub_host_writes",
    "setting:judge.whole_delete_roots",
    "setting:instructions.max_lines",
    "registry.project",
    "saguide.own_projects",
    "setting:judge.rail_profile",
    "setting:work.shared_checkout_projects",
    "shared.top",
    "shared.opted_in",
    "shared.tracked",
    "seat.home",
    "lane.behind",
    "lane.lease_record",
    "state.session",
    "payload:agent_id",
    "git.ignored",
    "git.head",
    "git.common_dir",
    "friction.bypass_prefix",
    "payload:session_id",
    "clock.time",
    "git.lock_held",
    "disk.held",
    "git.worktree",
    "git.head",
    "git.common_dir",
    "git.clean_ff",
    "claims.state",
    "seat.chat_name",
  ],
  effects: ["friction_record", "set_state"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];
const STALE_GIT_LOCK_MIN_AGE_S = 600;
/** `mcp__` prefix: an MCP server's tool (mcp_call.rs, the host's reading of the same shape). */
const MCP_PREFIX = "mcp__";
/** The keys an MCP call's written text arrives in (mcp_call.rs `TEXT_KEYS`, kept in step by the MCP write test). */
const MCP_TEXT_KEYS: readonly string[] = ["content", "new_string", "newString", "new_str", "patch", "text", "new_source", "edits"];
/** A `code` argument that holds a program rather than prose or a search pattern: a call, an import, a statement. */
const CODE_SHAPE = /(?:^|\n)\s*(?:import|from|def|class|for|while|if|with|try|async|await|return|print|open|subprocess|os\.|exec|eval|shutil|pathlib|fs\.|require|const|let|var|function)|[(){};=]\s*(?:\n|$)|\w+\s*\(/;
/** The key an MCP tool's action arrives in, and the actions that take a file away (a delete writes by removal). */
const MCP_REMOVAL_KEY = "action";
const MCP_REMOVALS: readonly string[] = ["delete", "remove", "unlink", "rm", "delete_file", "remove_file"];
/** The words an MCP tool's `action` uses when it writes (create_file, edit_file, apply_patch, write, append, ...). */
const MCP_WRITE_ACTIONS: readonly string[] = ["write", "create", "edit", "patch", "append", "insert", "replace", "update", "save"];
/** `file_write.WRITE_OPS`: the redirects that write their target. */
const WRITE_OPS: readonly string[] = [">", ">>", ">|", "<>", ">&"];
/** `file_write.POSTURE_NAMES`. */
const POSTURE_NAMES: readonly string[] = ["owner-away", "owner-notice"];
/** `file_write.INSTRUCTION_NAMES`, matched on the case-folded basename. */
const INSTRUCTION_NAMES: readonly string[] = ["claude.md", "agents.md"];
/** `file_write.INSTRUCTION_MAX_LINES`: the budget when `instructions.max_lines` does not read as an int. */
const INSTRUCTION_MAX_LINES = 55;
/** The staging size limit (`256 * 1024`), in both `staging_dump` and the Edit's bounded read. */
const STAGING_MAX = 256 * 1024;
/** `file_write.HUB_KEPT`: the hub's own execution and its owner's recovery, refused whatever the setting says. */
const HUB_KEPT: readonly string[] = ["~/.fleet/_global/artifacts/**", "~/.fleet/_global/settings.json", "/boot/**"];
/** The name of a refusal no setting opens: his directed turn passes no such name (fleetd-hooks owner_turn_pass.rs `guard_kind`). */
const KEPT = "hub-kept";
const HUB_KEPT_WHY =
  " is the hub's own execution or its owner's recovery (the fleet's signed releases and hook binaries, the guard's " +
  "settings file, /boot), which no setting opens. Ask the operator to make this change.";
/** The lease book's file name; its folder comes with the claims (`claims.state`). A task's write grant trusts it
 * (`claimedTask`), so only the work verbs write it, and a book of another name, which the refusal misses, opens nothing. */
const LEASE_BOOK = ".claims.json";
/** The book a root holds when its settings name none (`fleetd.chat_dir` default `chat` under the fleet global): a
 * tool writing it moves a task's grant. The settings-named book is the primary; this is the second, so a root whose
 * settings name another book does not leave this one open. */
const DEFAULT_BOOK = "~/.fleet/_global/chat/.claims.json";
const LEASE_BOOK_WHY =
  " is the lease book, which a task's write grant trusts, so no tool writes it: `fab work claim LANE --task task/N` and " +
  "`fab work release LANE` do.";
/** `file_write.SYSTEM_ROOTS`: the directories whose removal (or every name in one) takes the hub down. */
const SYSTEM_ROOTS: readonly string[] = [
  "/", "/bin", "/boot", "/etc", "/home", "/lib", "/lib64", "/opt", "/root", "/sbin", "/srv", "/usr", "/usr/bin",
  "/usr/lib", "/usr/lib64", "/usr/sbin", "/var",
];
/** `file_write.HOME_PREFIXES`: a host pattern under one is a home's, never a system file. */
const HOME_PREFIXES: readonly string[] = ["~/", "/home/", "/Users/", "/root/"];
const SYSTEMCTL_WRITES: readonly string[] = [
  "edit", "enable", "disable", "reenable", "mask", "unmask", "link", "revert", "preset", "preset-all", "set-property",
  "set-default", "add-wants", "add-requires",
];
const SYSTEMCTL_VALUE_OPTIONS: readonly string[] = [
  "-t", "-p", "-P", "-H", "-M", "-n", "-o", "-s", "--type", "--property", "--host", "--machine", "--lines", "--output",
  "--signal", "--state", "--root", "--job-mode", "--kill-whom",
];
const APT_PROGRAMS: readonly string[] = ["apt", "apt-get", "aptitude"];
const APT_WRITES: readonly string[] = [
  "install", "reinstall", "remove", "purge", "autoremove", "autopurge", "upgrade", "full-upgrade", "dist-upgrade",
  "build-dep", "satisfy",
];
const APT_VALUE_OPTIONS: readonly string[] = ["-o", "-c", "-t", "--option", "--config-file", "--target-release"];
const DPKG_WRITES: readonly string[] = [
  "-i", "--install", "-r", "--remove", "-P", "--purge", "--configure", "--unpack", "--set-selections", "--triggers-only",
];
const SYSCTL_WRITES: readonly string[] = ["-w", "--write", "-p", "--load", "--system"];
/** `file_write.DISK_PROGRAMS`; `mkfs.<type>` is matched by its prefix. */
const DISK_PROGRAMS: readonly string[] = [
  "mkfs", "mke2fs", "mkswap", "wipefs", "blkdiscard", "dd", "fdisk", "sfdisk", "cfdisk", "gdisk", "sgdisk", "cgdisk",
  "parted",
];
/** `file_write.PARTITION_READS`: a partitioner's flags that only read (list, dump, print, verify, help). */
const PARTITION_READS: readonly string[] = [
  "-l", "--list", "-d", "--dump", "-J", "--json", "-V", "--verify", "-p", "--print", "-s", "--show-size", "-g",
  "--show-geometry", "-v", "--version", "-h", "--help", "-i", "--info",
];
const PARTITIONERS: readonly string[] = ["fdisk", "sfdisk", "gdisk", "sgdisk", "cgdisk", "cfdisk"];
/** `file_write.PARTED_READS`: the `parted DEVICE <command>...` words that only read. */
const PARTED_READS: readonly string[] = [
  "print", "p", "unit", "s", "B", "kB", "MB", "GB", "TB", "%", "cyl", "chs", "compact", "free", "list", "all",
];
/** What `isProtected` answers for a hub system path `judge.hub_host_writes` passes (`file_write.HUB_SYSTEM`). */
const HUB_SYSTEM: Verdict = { kind: "note", text: "hub-system" };

/** `file_write._hub_note(programs)`. */
function hubNote(programs: readonly string[]): string {
  return "[fleet file-write] " + Array.from(new Set(programs)).sort().join(", ") + " on the hub passes: the hub's system " +
    "configuration is the agents' to administer while judge.hub_host_writes is allow (set it to refuse to lock it).";
}

/** `file_write._system_pattern`: an absolute host pattern under no home. */
function systemPattern(pattern: string): boolean {
  return pattern.startsWith("/") && !HOME_PREFIXES.some((p) => pattern.startsWith(p));
}

const STAGING_REFUSAL =
  "Staging dump: distill public-safe findings; raw captures and files over 256 KiB need an explicit task path " +
  "override (judge.staging_write_overrides).";

/** A branch this rule does not host: the call goes to Python whole. Thrown, and turned into `not_moved` by `judge`. */
interface Deferral {
  readonly deferral: string;
}

function defer(reason: string): never {
  const out: Deferral = { deferral: reason };
  throw out;
}

// ---------------------------------------------------------------- Python's posixpath and str, as file_write reads them

/** Python's `posixpath.basename`: the tail after the last `/` (empty for a path that ends in `/`). */
function basename(path: string): string {
  return path.slice(path.lastIndexOf("/") + 1);
}

/** Python's `posixpath.dirname`: the head before the last `/`, its trailing slashes taken off unless it is all slashes. */
function dirname(path: string): string {
  const head = path.slice(0, path.lastIndexOf("/") + 1);
  return head && head !== "/".repeat(head.length) ? head.replace(/\/+$/, "") : head;
}

/** Python's `posixpath.normpath` on a POSIX path: collapses `.`, `..` and repeated slashes; `""` becomes `"."`. */
function normpath(path: string): string {
  if (path === "") return ".";
  let initial = path.startsWith("/") ? 1 : 0;
  if (initial && path.startsWith("//") && !path.startsWith("///")) initial = 2;
  const out: string[] = [];
  for (const comp of path.split("/")) {
    if (comp === "" || comp === ".") continue;
    if (comp === ".." && out.length > 0 && out[out.length - 1] !== "..") out.pop();
    else if (comp !== ".." || initial === 0) out.push(comp);
  }
  const joined = out.join("/");
  const withRoot = initial ? "/".repeat(initial) + joined : joined;
  return withRoot || ".";
}

/** Python's `os.path.join(a, b)`: `b` when it is absolute, else one separator between them. */
function join(a: string, b: string): string {
  if (b.startsWith("/")) return b;
  if (a === "" || a.endsWith("/")) return a + b;
  return a + "/" + b;
}

/** Python's `posixpath.relpath(path, start)` for two absolute paths. */
function relpath(path: string, start: string): string {
  const split = (p: string): string[] => {
    const tail = normpath(p).replace(/^\/+/, "");
    return tail ? tail.split("/") : [];
  };
  const startList = split(start);
  const pathList = split(path);
  let i = 0;
  while (i < startList.length && i < pathList.length && startList[i] === pathList[i]) i += 1;
  const rel: string[] = [];
  for (let k = i; k < startList.length; k++) rel.push("..");
  for (let k = i; k < pathList.length; k++) rel.push(pathList[k]);
  return rel.length ? rel.join("/") : ".";
}

/** A fold never narrower than Python's `str.casefold` for what a path can be matched against: lower, upper, lower takes
 *  the long s, the Kelvin sign, both sharp s and the ligatures to their ASCII letters, and both sigmas to one. A match that
 *  OPENS a path (an exemption) asks for ASCII-only lower case instead (`asciiLower`), so no look-alike spelling — including
 *  U+212A Kelvin sign, which JS `toLowerCase()` maps to `'k'` — is let by. */
function casefold(text: string): string {
  const lower = text.toLowerCase();
  return /[^\x00-\x7f]/.test(lower) ? lower.toUpperCase().toLowerCase().replace(/\u03c2/g, "\u03c3") : lower;
}

/** ASCII-only lower case for exemptions: never folds any non-ASCII code point (such as U+212A -> 'k') to ASCII. */
function asciiLower(text: string): string {
  return text.replace(/[A-Z]/g, (c) => c.toLowerCase());
}

const PY_STRIP_HEAD = /^[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/;
const PY_STRIP_TAIL = /[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/;

/** Python's `str.strip()`: its whitespace off both ends. */
function pyStrip(text: string): string {
  return text.replace(PY_STRIP_HEAD, "").replace(PY_STRIP_TAIL, "");
}

/**
 * `len(text.encode("utf-8"))` wherever it is compared with the staging limit, which is every use here. A text of more
 * UTF-16 units than the limit is past it in UTF-8 too (a unit is one byte or more, a surrogate pair four for two), so its
 * length in units answers without encoding it: measured on a debug build, encoding 600 KB took the rule past its wall
 * budget, and a call past it defers. Below the limit the bytes are counted exactly. A lone surrogate is Python's
 * UnicodeEncodeError: thrown where it is encoded (one in a text past the limit is not looked for: Python raises there and
 * this rule refuses the dump, a refusal either way).
 */
function utf8Length(text: string): number {
  if (text.length > STAGING_MAX) return text.length;
  // One native pass, not a loop of the rule's own steps. `encodeURIComponent` throws URIError on a lone surrogate, as
  // Python's encode raises UnicodeEncodeError; each byte past ASCII (or a reserved ASCII one) is spelled `%XX`, three
  // characters for one byte.
  const spelled = encodeURIComponent(text);
  const escapes = spelled.match(/%/g);
  return spelled.length - 2 * (escapes === null ? 0 : escapes.length);
}

/** Python's `str.replace(old, new, count)` (count -1: every one), on code points: an empty `old` matches between each. */
function pyReplace(text: string, old: string, replacement: string, count: number): string {
  if (old === "") {
    const chars = Array.from(text);
    let out = "";
    let done = 0;
    for (let k = 0; k <= chars.length; k++) {
      if (count < 0 || done < count) {
        out += replacement;
        done += 1;
      }
      if (k < chars.length) out += chars[k];
    }
    return out;
  }
  let out = "";
  let from = 0;
  let done = 0;
  while (count < 0 || done < count) {
    const at = text.indexOf(old, from);
    if (at < 0) break;
    out += text.slice(from, at) + replacement;
    from = at + old.length;
    done += 1;
  }
  return out + text.slice(from);
}

/** What `open(path, encoding="utf-8").read()` returns of the bytes: universal newlines, `\r\n` and `\r` read as `\n`. */
function universalNewlines(text: string): string {
  return text.replace(/\r\n?/g, "\n");
}

/** `str(value or "")` for a value a tool input carries: a string, or a falsy one. Any other is not ported: thrown. */
function textOr(value: Json | undefined): string {
  if (typeof value === "string") return value;
  if (value === undefined || value === null || value === false || value === 0) return "";
  throw new TypeError("a tool input field is not a string: " + JSON.stringify(value));
}

/** Python's truthiness of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === undefined || value === null || value === false || value === 0 || value === "") return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return true;
}

/** Python's `int()` of a setting value, or null where it raises TypeError/ValueError. */
function pyInt(value: Json): number | null {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(/[^0-9+-]/g, ""));
  }
  return null;
}

/** A setting that is a list of strings, as `for word in settings.get(key)` reads it. Any other shape is not ported. */
function words(value: Json, key: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((w) => typeof w === "string")) {
    throw new TypeError(key + " is not a list of strings: " + JSON.stringify(value));
  }
  return value as readonly string[];
}


/** One piece of a parsed pattern: a code point, any one code point, a run of any, or a set of code-point ranges. */
type Piece =
  | { readonly kind: "char"; readonly cp: number }
  | { readonly kind: "any" }
  | { readonly kind: "star" }
  | { readonly kind: "never" }
  | { readonly kind: "set"; readonly negate: boolean; readonly ranges: readonly (readonly [number, number])[] };

/** The code points of `text`, as Python's str indexes it. */
function points(text: string): number[] {
  const out: number[] = [];
  for (const ch of text) out.push(ch.codePointAt(0) as number);
  return out;
}

/** `stuff`, the set body fnmatch writes between `[` and `]`, read as `re` reads a set: `\X` is X, `a-b` a range. */
function set(stuff: readonly number[]): Piece {
  let at = 0;
  let negate = false;
  if (stuff[0] === 0x5e) { // ^
    negate = true;
    at = 1;
  }
  const atoms: { cp: number; escaped: boolean }[] = [];
  while (at < stuff.length) {
    if (stuff[at] === 0x5c && at + 1 < stuff.length) { // backslash
      atoms.push({ cp: stuff[at + 1], escaped: true });
      at += 2;
    } else {
      atoms.push({ cp: stuff[at], escaped: false });
      at += 1;
    }
  }
  const ranges: [number, number][] = [];
  for (let k = 0; k < atoms.length; k++) {
    const dash = atoms[k + 1];
    if (dash && dash.cp === 0x2d && !dash.escaped && k + 2 < atoms.length) {
      ranges.push([atoms[k].cp, atoms[k + 2].cp]);
      k += 2;
    } else {
      ranges.push([atoms[k].cp, atoms[k].cp]);
    }
  }
  return { kind: "set", negate, ranges };
}

const DASH = 0x2d, BANG = 0x21, CLOSE = 0x5d, BACKSLASH = 0x5c;

/** The backslashes and hyphens of a chunk escaped, as fnmatch's `s.replace('\\', r'\\').replace('-', r'\-')`. */
function escapeChunk(chunk: readonly number[], hyphens: boolean): number[] {
  const out: number[] = [];
  for (const cp of chunk) {
    if (cp === BACKSLASH || (hyphens && cp === DASH)) out.push(BACKSLASH);
    out.push(cp);
  }
  return out;
}

function indexOf(pat: readonly number[], cp: number, from: number, to: number): number {
  for (let k = Math.max(from, 0); k < to; k++) if (pat[k] === cp) return k;
  return -1;
}

/** `fnmatch._translate`, step for step, to pieces rather than to a regular expression. */
function parse(text: string): Piece[] {
  const pat = points(text);
  const out: Piece[] = [];
  const n = pat.length;
  let i = 0;
  while (i < n) {
    const c = pat[i];
    i += 1;
    if (c === 0x2a) { // *
      out.push({ kind: "star" });
      while (i < n && pat[i] === 0x2a) i += 1;
    } else if (c === 0x3f) { // ?
      out.push({ kind: "any" });
    } else if (c === 0x5b) { // [
      let j = i;
      if (j < n && pat[j] === BANG) j += 1;
      if (j < n && pat[j] === CLOSE) j += 1;
      while (j < n && pat[j] !== CLOSE) j += 1;
      if (j >= n) {
        out.push({ kind: "char", cp: 0x5b });
        continue;
      }
      let stuff: number[];
      if (indexOf(pat, DASH, i, j) < 0) {
        stuff = escapeChunk(pat.slice(i, j), false);
      } else {
        const chunks: number[][] = [];
        let k = pat[i] === BANG ? i + 2 : i + 1;
        for (;;) {
          k = indexOf(pat, DASH, k, j);
          if (k < 0) break;
          chunks.push(pat.slice(i, k));
          i = k + 1;
          k = k + 3;
        }
        const chunk = pat.slice(i, j);
        if (chunk.length > 0) chunks.push(chunk);
        else chunks[chunks.length - 1].push(DASH);
        for (let m = chunks.length - 1; m > 0; m--) {
          const before = chunks[m - 1];
          if (before[before.length - 1] > chunks[m][0]) {
            chunks[m - 1] = before.slice(0, -1).concat(chunks[m].slice(1));
            chunks.splice(m, 1);
          }
        }
        stuff = [];
        chunks.forEach((s, at) => {
          if (at > 0) stuff.push(DASH);
          stuff.push(...escapeChunk(s, true));
        });
      }
      i = j + 1;
      if (stuff.length === 0) {
        out.push({ kind: "never" });
      } else if (stuff.length === 1 && stuff[0] === BANG) {
        out.push({ kind: "any" });
      } else {
        // `&`, `~` and `|` are escaped by fnmatch and so are literal; `^` or `[` first is escaped too.
        const body = stuff[0] === BANG ? [0x5e].concat(stuff.slice(1)) : stuff[0] === 0x5e || stuff[0] === 0x5b ? [BACKSLASH].concat(stuff) : stuff;
        out.push(set(body));
      }
    } else {
      out.push({ kind: "char", cp: c });
    }
  }
  return out;
}

function one(piece: Piece, cp: number): boolean {
  switch (piece.kind) {
    case "char":
      return piece.cp === cp;
    case "any":
      return true;
    case "set": {
      const inside = piece.ranges.some(([lo, hi]) => lo <= cp && cp <= hi);
      return inside !== piece.negate;
    }
    default:
      return false;
  }
}

/** `fnmatch.fnmatchcase(name, pattern)`: the whole of `name`, code point by code point. */
function fnmatchcase(name: readonly number[], pieces: readonly Piece[]): boolean {
  // The classic glob walk: on a mismatch, go back to the last star and let it take one more code point.
  let p = 0, s = 0, star = -1, mark = 0;
  while (s < name.length) {
    const piece = pieces[p];
    if (p < pieces.length && piece.kind === "star") {
      star = p;
      mark = s;
      p += 1;
    } else if (p < pieces.length && one(piece, name[s])) {
      p += 1;
      s += 1;
    } else if (star >= 0) {
      p = star + 1;
      mark += 1;
      s = mark;
    } else {
      return false;
    }
  }
  while (p < pieces.length && pieces[p].kind === "star") p += 1;
  return p === pieces.length;
}

interface CompiledGlob {
  readonly pieces: Piece[];
  readonly exact: string | null;
  readonly dirPrefix: string | null;
  readonly prefix: string;
  readonly suffix: string;
  readonly needle: string;
}

const GLOB_META = /[*?[]/;

function compileGlob(pattern: string): CompiledGlob {
  if (!GLOB_META.test(pattern)) {
    return { pieces: [], exact: pattern, dirPrefix: null, prefix: "", suffix: "", needle: "" };
  }
  if (pattern.endsWith("/**") && !GLOB_META.test(pattern.slice(0, -3))) {
    return { pieces: [], exact: null, dirPrefix: pattern.slice(0, -2), prefix: "", suffix: "", needle: "" };
  }
  const pieces = parse(pattern);
  const pre: number[] = [];
  for (let i = 0; i < pieces.length && pieces[i].kind === "char"; i++) {
    pre.push((pieces[i] as { readonly kind: "char"; readonly cp: number }).cp);
  }
  const suf: number[] = [];
  for (let i = pieces.length - 1; i >= 0 && pieces[i].kind === "char"; i--) {
    suf.push((pieces[i] as { readonly kind: "char"; readonly cp: number }).cp);
  }
  suf.reverse();
  let bestRun: number[] = [];
  let curRun: number[] = [];
  for (let i = 0; i < pieces.length; i++) {
    if (pieces[i].kind === "char") {
      curRun.push((pieces[i] as { readonly kind: "char"; readonly cp: number }).cp);
      if (curRun.length > bestRun.length) bestRun = curRun;
    } else {
      curRun = [];
    }
  }
  const fromCps = (cps: readonly number[]): string => (cps.length > 0 ? String.fromCodePoint(...cps) : "");
  return {
    pieces,
    exact: null,
    dirPrefix: null,
    prefix: fromCps(pre),
    suffix: fromCps(suf),
    needle: fromCps(bestRun),
  };
}

/** Each pattern compiled once (Python's `fnmatch` caches its compiled patterns too): the protected list is read for every
 *  path a call writes, so a call that names four paths would parse it four times. Pure, so a reused world may keep it. */
const PARSED: Map<string, CompiledGlob> = new Map();

/** `fnmatch.fnmatchcase(name, pattern)` on two strings. */
function fnmatch(name: string, pattern: string): boolean {
  let compiled = PARSED.get(pattern);
  if (compiled === undefined) {
    if (PARSED.size >= 512) PARSED.clear();
    compiled = compileGlob(pattern);
    PARSED.set(pattern, compiled);
  }
  if (compiled.exact !== null) return name === compiled.exact;
  if (compiled.dirPrefix !== null) return name.startsWith(compiled.dirPrefix);
  if (compiled.prefix !== "" && !name.startsWith(compiled.prefix)) return false;
  if (compiled.suffix !== "" && !name.endsWith(compiled.suffix)) return false;
  if (compiled.needle !== "" && name.indexOf(compiled.needle) < 0) return false;
  return fnmatchcase(points(name), compiled.pieces);
}

interface CallMemo {
  readonly realpath: Map<string, string>;
  readonly stat: Map<string, PathStat>;
  readonly missing: Set<string>;
  readonly setting: Map<string, Json>;
  readonly repoRoot: Map<string, string | null>;
  envHome: string | null | undefined;
}

let CALL_MEMO: CallMemo | null = null;
/** `facts.passed_over` of the call being judged. */
let PASSED_OVER: readonly string[] = [];

/** Whether the owner turned down the refusal this rule gives by `name`, so that it is asked for what stands behind it. */
function passedOver(name: string): boolean {
  return PASSED_OVER.includes(name === descriptor.id ? name : descriptor.id + "/" + name);
}

/** A refusal, or null where the owner turned its name down: every check here then goes on to the next one. */
function stands(refusal: Verdict): Verdict | null {
  return refusal.kind === "refuse" && passedOver(refusal.name ?? descriptor.id) ? null : refusal;
}

// ---------------------------------------------------------------- the world, asked where Python reads it

/** `os.path.realpath(p)`. A relative `p` would be resolved against the hook process's cwd: not hosted. */
function realpath(host: Host, p: string): string {
  if (!p.startsWith("/")) defer("file-write.relative_path"); // recorded-literal: its own deferral code
  if (CALL_MEMO !== null) {
    const hit = CALL_MEMO.realpath.get(p);
    if (hit !== undefined) return hit;
    // A leaf under a directory confirmed missing (lstat ENOENT) cannot be an existing symlink, so its
    // realpath is the resolved parent plus the name. Existing parents still resolve each child through
    // path.realpath so a symlink leaf is always followed.
    const slash = p.lastIndexOf("/");
    const parent = slash <= 0 ? "/" : p.slice(0, slash);
    const base = p.slice(slash + 1);
    if (CALL_MEMO.missing.has(parent) && base !== "" && base !== "." && base !== "..") {
      const parentReal = CALL_MEMO.realpath.get(parent);
      if (parentReal !== undefined) {
        const got = parentReal === "/" ? "/" + base : parentReal + "/" + base;
        CALL_MEMO.realpath.set(p, got);
        CALL_MEMO.missing.add(p);
        CALL_MEMO.missing.add(got);
        return got;
      }
    }
  }
  const got = host.fact("path.realpath", p);
  if (typeof got !== "string") throw new TypeError("path.realpath answered no path for " + p);
  if (CALL_MEMO !== null) CALL_MEMO.realpath.set(p, got);
  return got;
}

function prefetchRealpaths(host: Host, paths: readonly string[]): void {
  if (CALL_MEMO === null || paths.length < 16) return;
  for (const p of paths) {
    if (!p.startsWith("/")) continue;
    const slash = p.lastIndexOf("/");
    const parent = slash <= 0 ? "/" : p.slice(0, slash);
    if (!CALL_MEMO.realpath.has(parent)) realpath(host, parent);
  }
}

function stat(host: Host, p: string, follow: boolean): PathStat {
  if (!p.startsWith("/")) defer("file-write.relative_path"); // recorded-literal: its own deferral code
  const key = (follow ? "1:" : "0:") + p;
  if (CALL_MEMO !== null) {
    const hit = CALL_MEMO.stat.get(key);
    if (hit !== undefined) return hit;
  }
  const got = host.fact("path.stat", { path: p, follow: follow });
  if (CALL_MEMO !== null) {
    CALL_MEMO.stat.set(key, got);
    if (!follow && got.error === "ENOENT") CALL_MEMO.missing.add(p);
  }
  return got;
}

/** `os.path.exists(p)`. */
function exists(host: Host, p: string): boolean {
  return stat(host, p, true).exists;
}

/** `os.path.isdir(p)`. */
function isdir(host: Host, p: string): boolean {
  return stat(host, p, true).kind === "dir";
}

/** `os.path.lexists(p)`. */
function lexists(host: Host, p: string): boolean {
  return stat(host, p, false).exists;
}

/** `os.path.getsize(p)`: the size, or which of Python's two raises it is (FileNotFoundError, or another OSError). */
function getsize(host: Host, p: string): number | "missing" | "unreadable" {
  const held = stat(host, p, true);
  if (held.exists && typeof held.size === "number") return held.size;
  return held.error === "ENOENT" ? "missing" : "unreadable";
}

/** `open(p, encoding="utf-8").read()`, or null where it raises (OSError, UnicodeError). */
function readText(host: Host, p: string): string | null {
  if (!p.startsWith("/")) defer("file-write.relative_path"); // recorded-literal: its own deferral code
  const got = host.fact("path.read", p) as { readonly text?: Json; readonly error?: Json };
  if (typeof got.text === "string") return universalNewlines(got.text);
  if (typeof got.error === "string") return null;
  throw new TypeError("path.read answered neither text nor an error for " + p);
}

/** `file_write.repository_root(directory)`: the nearest folder holding a `.git`, found with no subprocess. */
function repositoryRoot(host: Host, directory: string): string | null {
  let root = realpath(host, directory);
  if (CALL_MEMO !== null && CALL_MEMO.repoRoot.has(root)) {
    return CALL_MEMO.repoRoot.get(root) ?? null;
  }
  const start = root;
  let found: string | null = null;
  while (true) {
    if (exists(host, join(root, ".git"))) {
      found = root;
      break;
    }
    const parent = dirname(root);
    if (parent === root) break;
    root = parent;
  }
  if (CALL_MEMO !== null) CALL_MEMO.repoRoot.set(start, found);
  return found;
}

/** The setting `key`, as `settings.get(key)` answers it. */
function setting(host: Host, key: string): Json {
  if (CALL_MEMO !== null && CALL_MEMO.setting.has(key)) {
    return CALL_MEMO.setting.get(key) as Json;
  }
  const got = host.fact("setting", key);
  if (CALL_MEMO !== null) CALL_MEMO.setting.set(key, got);
  return got;
}

// ---------------------------------------------------------------- the file-tool predicates, ported

/** `file_write._covers` on an already case-folded candidate. */
function coversFolded(c: string, pattern: string): boolean {
  const p = casefold(pattern);
  return c === (p.endsWith("/**") ? p.slice(0, -3) : p) || fnmatch(c, p);
}

/** `file_write._host_pattern`: a host pattern resolved through realpath, unless a literal it needs is not in the path. */
function hostPattern(host: Host, pattern: string, home: string, getCandidateParts: () => readonly string[]): string {
  const stem = pattern.endsWith("/**") ? pattern.slice(0, -3) : pattern;
  if (!pattern.startsWith("~/") && stem.includes("*")) {
    const suffix = pattern.slice(pattern.indexOf("*") + 1).split("/");
    const literals = suffix.filter((p) => p && !GLOB_META.test(p));
    if (literals.length > 0) {
      const parts = getCandidateParts();
      if (literals.some((p) => !parts.includes(casefold(p)))) return pattern;
    }
  }
  return realpath(host, pattern.startsWith("~/") ? join(home, pattern.slice(2)) : pattern);
}

/** `_git.common_dir(_git.head(directory))` resolved, with the branch HEAD names there; null outside a repository. */
function checkoutOf(host: Host, directory: string): { readonly common: string; readonly branch: string | null } | null {
  const head = host.fact("git.head", directory);
  if (head.gitdir === null) return null;
  return { common: realpath(host, host.fact("git.common_dir", head.gitdir)), branch: head.branch };
}

function claimedTask(host: Host, common: string, branch: string | null): { readonly task: string; readonly shut: string } {
  const none = { task: "", shut: "" };
  if (branch === null || !branch.startsWith("lane/")) return none;
  const claims = host.fact("claims.state");
  if (typeof claims.book !== "string" || basename(claims.book) !== LEASE_BOOK) return none;
  const held = claims.state === null ? null : claims.state["worktree:" + basename(dirname(common)) + ":" + branch.slice(5)];
  if (typeof held !== "object" || held === null || Array.isArray(held)) return none;
  const row = held as { readonly [key: string]: Json };
  if (typeof row.exp_mono !== "number" || row.exp_mono <= claims.now_mono) return none;
  if (typeof row.repo !== "string" || realpath(host, row.repo) !== common) return none;
  return { task: typeof row.task === "string" ? row.task : "", shut: typeof row.task_shut === "string" ? row.task_shut : "" };
}

const ASK_GRANT = "The lead of this project may allow it for one task: fleet settings set judge.authorized_write_paths --add TASK=PATH --because WHY --until TIME. A yes of the owner for such a file holds for the next one too.";
/** The lead's grant and the owner's standing yes cover `.github/` files; every other protected path (judge.json,
 * `.judge/`, `gateaudits.json`, `.git/`) keeps the ask-the-operator sentence, which names no grant the lead could give. */
const ASK_OPERATOR = "Ask the operator to authorize this specific repository path for the task (judge.authorized_write_paths).";
/** `file_write._authorized`: whether a `judge.authorized_write_paths` word covers this path of `root`. A bare word covers
 * the caller's own checkout (`scope`). A `task=path` word covers a checkout whose live claim names that task: by default
 * (`judge.task_grant_scope = "same-repo"`) only a checkout of the caller's own repository (the same common git directory);
 * once the owner presses `"claimed-lane"` on the Guards page, the target lane's own live claim decides regardless of which
 * repository `scope` stands in, and nothing wider opens. `next` is what the refusal says to do: ask for a grant, make the
 * claim a grant waits for, or why the lane's claim does not open its own. */
function authorized(host: Host, relative: string, root: string, scope: string): { readonly covers: boolean; readonly next: string } {
  const grant = relative.startsWith(".github/") ? ASK_GRANT : ASK_OPERATOR;
  let claim: { readonly task: string; readonly shut: string } | null = null, next = grant, ours = false;
  for (const word of words(setting(host, "judge.authorized_write_paths"), "judge.authorized_write_paths")) {
    const eq = word.indexOf("=");
    if (!fnmatch(relative, pyStrip(word.slice(eq + 1)))) continue;
    if (eq < 0) {
      if (root === scope) return { covers: true, next: "" };
      continue;
    }
    if (claim === null) {
      const held = checkoutOf(host, root);
      ours = held !== null && (root === scope || checkoutOf(host, scope)?.common === held.common || setting(host, "judge.task_grant_scope") === "claimed-lane");
      claim = held !== null && ours ? claimedTask(host, held.common, held.branch) : { task: "", shut: "" };
    }
    if (!ours) continue;
    const bound = pyStrip(word.slice(0, eq));
    if (claim.task !== "" && bound === claim.task) {
      if (claim.shut === "") return { covers: true, next: "" };
      next = claim.shut;
    } else if (claim.task === "" && next === grant) {
      next += " No live claim of this branch names a task: a grant for " + bound + " exists; claim this lane with `fab work claim LANE --task " +
        bound + "`.";
    }
  }
  // The grant's TASK=PATH is filled where the refusal is finalized, never inside the loop: the path always, the
  // task only when a grant word above already resolved the checkout's claim and it names one. claim.shut and the
  // "No live claim" suffix are other texts; the replacer keeps `$` in a path literal.
  if (next.startsWith(ASK_GRANT)) {
    next = next.replace("TASK=PATH", () => (claim?.task || "TASK") + "=" + relative);
  }
  return { covers: false, next };
}

/** One protected pattern, folded once per `judge` call. `prefix` is every literal segment except a literal final name. */
interface ProtectShape {
  /** A literal top-level repository directory, not a host path or a wildcard prefix. */
  readonly repoTree: string | null;
  readonly last: string;
  readonly prefix: readonly string[];
  readonly lastIsGlob: boolean;
}

let PROTECT_SHAPES: ProtectShape[] | null = null;
/** `true` means every child of that directory can match. A set means only those basenames can. */
let PROTECT_PARENT: Map<string, true | Set<string>> | null = null;

function protectShapes(host: Host, home: string): readonly ProtectShape[] {
  if (PROTECT_SHAPES !== null) return PROTECT_SHAPES;
  const spelled = words(setting(host, "judge.protected_write_paths"), "judge.protected_write_paths")
    .filter((s) => !s.startsWith("!"))
    .concat(HUB_KEPT);
  PROTECT_SHAPES = spelled.map((s) => {
    const raw = s.startsWith("~/") ? home + "/" + s.slice(2) : s;
    const segs = casefold(raw).split("/").filter((part) => part !== "");
    const last = segs.length > 0 ? segs[segs.length - 1] : "";
    const lastIsGlob = last === "" || GLOB_META.test(last);
    const literals = segs.filter((part) => !GLOB_META.test(part));
    const repoTree = segs.length === 2 && s.endsWith("/**") && !s.startsWith("/") && !s.startsWith("~/") &&
      !GLOB_META.test(segs[0]) ? segs[0] : null;
    return { last, prefix: lastIsGlob ? literals : literals.slice(0, -1), lastIsGlob, repoTree };
  });
  return PROTECT_SHAPES;
}

/**
 * True when `absolute` might match a protected pattern or `HUB_KEPT`. Siblings share one decision: the pattern list
 * is read once, and a directory that no pattern can enter only looks at basenames such as `judge.json`. That is what
 * kept a 179-file `mv` inside the 50 ms wall. A leaf this accepts still goes through `isProtected`.
 */
function couldBeProtected(host: Host, absolute: string, home: string): boolean {
  const parts = casefold(absolute).split("/").filter((part) => part !== "");
  const base = parts.length > 0 ? parts[parts.length - 1] : "";
  const parentKey = parts.slice(0, -1).join("/");
  if (PROTECT_PARENT === null) PROTECT_PARENT = new Map();
  let decision = PROTECT_PARENT.get(parentKey);
  if (decision === undefined) {
    const parent = parts.slice(0, -1);
    const names: Set<string> = new Set();
    let all = false;
    for (const shape of protectShapes(host, home)) {
      if (!shape.prefix.every((s) => parent.includes(s))) continue;
      if (shape.lastIsGlob) {
        all = true;
        break;
      }
      names.add(shape.last);
    }
    decision = all ? true : names;
    PROTECT_PARENT.set(parentKey, decision);
  }
  if (decision === true || decision.has(base)) return true;
  // `.git/**` matches the `.git` entry itself (`coversFolded` compares the stem). That
  // name is the leaf, not a parent segment, so the per-directory decision above misses it.
  const parent = parts.slice(0, -1);
  for (const shape of protectShapes(host, home)) {
    if (!shape.lastIsGlob) continue;
    const missing = shape.prefix.filter((part) => !parent.includes(part));
    if (missing.length === 1 && missing[0] === base) return true;
  }
  return false;
}

const SCRATCH_NEXT = ' In a test, let the test program make the file in its own temporary repository, or take a new empty folder: d=$(mktemp -d), and remove "$d", not "$d/.git".';
/** The parts of a git folder that, as a link, make the repository another one's (`git-new-workdir`, a linked hooks folder). */
const GIT_PARTS: readonly string[] = ["HEAD", "config", "objects", "refs", "hooks"];
/** Config words that send git to another tree, hooks folder or config file. */
const LEADS_AWAY = /hookspath|worktree|\[\s*include/i;
/** A single safe path segment for a caller's own session id (never a traversal or separator). */
const SAFE_SESSION = /^[A-Za-z0-9._-]+$/;
const SCRATCH_PROGRAMS: readonly string[] = ["mkdir", "cd", "git", "rm", ":", "true", "echo", "printf", "touch", "tee"];
/** Programs allowed in a command that removes a scratch `.git` created in the same command. */
const SCRATCH_RM_PROGRAMS: readonly string[] = ["mkdir", "cd", "git", "rm", ":", "true", "echo", "printf"];
/** Git subcommands allowed in a scratch `.git` command: never `config`, `clone`, `worktree`, `submodule`, or aliases. */
const SAFE_SCRATCH_GIT_VERBS: readonly string[] = [
  "init", "add", "commit", "status", "branch", "checkout", "switch", "tag", "log", "diff", "rev-parse",
];
/** `mkdir` flags that consume the next argv word as their value. */
const MKDIR_VALUED_OPTS: readonly string[] = ["-m", "--mode", "-Z", "--context"];
/** `git init` flags that consume the next argv word as their value. */
const GIT_INIT_VALUED_OPTS: readonly string[] = ["-b", "--initial-branch", "--object-format", "--ref-format"];

function isPlainWord(w: ShellReadWord): boolean {
  return !w.dynamic && !w.glob && (w.literal_prefix === null || w.literal_prefix === undefined);
}

/** `w` as an absolute, normalized, symlink-free path on disk, or null if relative, dynamic, glob, traversal, or symlinked. */
function wholeRealPath(host: Host, w: ShellReadWord): string | null {
  if (!isPlainWord(w)) return null;
  const text = w.text;
  if (!text.startsWith("/") || text.split("/").includes("..") || /[$`*?[\]{}~\\]/.test(text)) return null;
  const trimmed = rstripSlash(text);
  if (!trimmed.startsWith("/") || trimmed === "/") return null;
  if (normpath(trimmed) !== trimmed) return null;
  return realpath(host, trimmed) === trimmed ? trimmed : null;
}

/** Collect positional plain words from `args[start..]`, allowing only `valuedOpts` (taking the next word) and flags
 *  matching `allowedFlag`; returns null on any dynamic/glob word or unrecognized flag. Pure (no host facts). */
function plainPositionals(
  args: readonly ShellReadWord[],
  start: number,
  valuedOpts: readonly string[],
  allowedFlag: (text: string) => boolean,
): readonly ShellReadWord[] | null {
  let afterDash = false;
  const out: ShellReadWord[] = [];
  for (let i = start; i < args.length; i++) {
    const w = args[i];
    if (!isPlainWord(w)) return null;
    if (!afterDash && w.text === "--") {
      afterDash = true;
      continue;
    }
    if (!afterDash && w.text.startsWith("-")) {
      if (valuedOpts.includes(w.text)) {
        if (i + 1 >= args.length || !isPlainWord(args[i + 1])) return null;
        i += 1;
        continue;
      }
      if (allowedFlag(w.text)) continue;
      return null;
    }
    out.push(w);
  }
  return out;
}

/** Inspect a `git` command in a scratch `.git` call: allowlist of safe flags and subcommands only. Pure (no host facts). */
function inspectScratchGit(cmd: ShellCommand): { readonly safe: boolean; readonly initDir: ShellReadWord | null } {
  const no = { safe: false, initDir: null };
  let i = 0;
  let cDir: ShellReadWord | null = null;
  while (i < cmd.args.length) {
    const w = cmd.args[i];
    if (!isPlainWord(w)) return no;
    if (w.text === "-C") {
      if (i + 1 >= cmd.args.length || !isPlainWord(cmd.args[i + 1])) return no;
      cDir = cmd.args[i + 1];
      i += 2;
      continue;
    }
    if (w.text === "--no-pager" || w.text === "--no-optional-locks") {
      i += 1;
      continue;
    }
    if (w.text.startsWith("-")) return no;
    break;
  }
  if (i >= cmd.args.length) return no;
  const verb = cmd.args[i].text;
  if (!SAFE_SCRATCH_GIT_VERBS.includes(verb)) return no;
  i += 1;
  if (verb !== "init") {
    for (; i < cmd.args.length; i++) {
      const w = cmd.args[i];
      if (!isPlainWord(w)) return no;
      if (/^--(?:git-dir|work-tree|separate-git-dir|template|exec-path|config-env)(?:=|$)/.test(w.text)) return no;
    }
    return { safe: true, initDir: null };
  }
  const positional = plainPositionals(
    cmd.args,
    i,
    GIT_INIT_VALUED_OPTS,
    (t) => t === "-q" || t === "--quiet" || /^--(?:initial-branch|object-format|ref-format)=/.test(t) || /^-b.+/.test(t),
  );
  if (positional === null || positional.length > 1) return no;
  const target = positional.length === 1 && positional[0].text !== "." ? positional[0] : cDir;
  return { safe: true, initDir: target };
}

/** Positional folder arguments of a plain `mkdir` command, or null if any option or word is unrecognized/dynamic. */
function mkdirArgWords(cmd: ShellCommand): readonly ShellReadWord[] | null {
  return plainPositionals(
    cmd.args,
    0,
    MKDIR_VALUED_OPTS,
    (t) => /^-[pvZ]+$/.test(t) || /^-(?:m.+|-parents|-verbose|-mode=.*|-context=.*)$/.test(t),
  );
}

/** Target folder word of a plain `cd` command, or null if none, relative flag, multiple operands, or dynamic. */
function cdArgWord(cmd: ShellCommand): ShellReadWord | null {
  const dirs = plainPositionals(cmd.args, 0, [], (t) => t === "-L" || t === "-P");
  return dirs !== null && dirs.length === 1 ? dirs[0] : null;
}

function createdByThisCommand(host: Host, read: ShellRead, command: ShellCommand, target: string, root: string): boolean {
  if (command.program !== "rm") return false;
  const plainDotGit =
    target.startsWith("/") || target === ".git" || target === ".git/" || target === "./.git" || target === "./.git/";
  if (!plainDotGit) return false;
  const rmIdx = read.commands.indexOf(command);
  if (rmIdx <= 0) return false;
  let created = false;
  for (let i = 0; i < read.commands.length; i++) {
    const cmd = read.commands[i];
    if (!SCRATCH_RM_PROGRAMS.includes(cmd.program)) return false;
    if (cmd.program === "cd") {
      const dir = cdArgWord(cmd);
      if (dir === null || wholeRealPath(host, dir) === null) return false;
    }
    if (i < rmIdx && cmd.program === "mkdir") {
      const dirs = mkdirArgWords(cmd);
      if (dirs === null) return false;
      if (dirs.some((w) => wholeRealPath(host, w) === root)) created = true;
    } else if (i < rmIdx && cmd.program === "git") {
      const git = inspectScratchGit(cmd);
      if (!git.safe) return false;
      if (git.initDir !== null && wholeRealPath(host, git.initDir) === root) created = true;
    }
  }
  return created && stat(host, root, false).error === "ENOENT" && repositoryRoot(host, root) === null;
}

/**
 * Whether `root` (an already realpath-resolved directory) lies strictly under a throwaway scratch folder of this caller:
 * - a configured temporary root (`chat.join_temporary_roots`, e.g. `/tmp`, `/var/tmp`, `/dev/shm`);
 * - the caller's `TMPDIR` or `CLAUDE_CODE_TMPDIR` (e.g. `/work/<uid>/scratch/fab/small/tmpdir`, under which Claude's
 *   session scratchpad `<tmpdir>/claude-<uid>/<slug>/<session>/scratchpad` also lives), rejected if it is `/`, a system
 *   root, HOME, an ancestor or descendant of HOME, or inside any git repository;
 * - the caller's own session scratch folder under HOME (`<home>/.gemini/antigravity-cli/brain/<session_id>/scratch`),
 *   pinned to this call's own `session_id`.
 * Any folder inside a registered fleet project (`registry.project`) is refused regardless.
 */
function inScratchRoot(host: Host, root: string, home: string): boolean {
  const realHome = rstripSlash(realpath(host, home));
  const underDir = (base: string): boolean => {
    const clean = rstripSlash(base);
    return clean.startsWith("/") && root.startsWith(clean + "/");
  };
  const underHome = realHome.startsWith("/") && (root === realHome || root.startsWith(realHome + "/"));
  let matched = false;
  if (!underHome) {
    const tempRoots = words(setting(host, "chat.join_temporary_roots"), "chat.join_temporary_roots");
    for (const raw of tempRoots) {
      const trimmed = rstripSlash(raw);
      if (!trimmed.startsWith("/")) continue;
      const real = rstripSlash(realpath(host, trimmed));
      if (!real.startsWith("/") || SYSTEM_ROOTS.includes(real)) continue;
      if (underDir(trimmed) || underDir(real)) {
        matched = true;
        break;
      }
    }
    if (!matched) {
      for (const envName of ["TMPDIR", "CLAUDE_CODE_TMPDIR"] as const) {
        const val = host.fact("env", envName);
        if (typeof val !== "string" || !val.startsWith("/")) continue;
        const trimmed = rstripSlash(val);
        if (!trimmed.startsWith("/")) continue;
        const real = rstripSlash(realpath(host, trimmed));
        if (!real.startsWith("/") || SYSTEM_ROOTS.includes(real)) continue;
        if (realHome.startsWith("/") && (real === realHome || realHome.startsWith(real + "/") || real.startsWith(realHome + "/"))) continue;
        if (repositoryRoot(host, real) !== null) continue;
        if (underDir(real)) {
          matched = true;
          break;
        }
      }
    }
  } else {
    const sid = host.fact("payload", "session_id");
    if (typeof sid === "string" && SAFE_SESSION.test(sid) && sid !== "." && sid !== "..") {
      const agyScratch = join(realHome, ".gemini/antigravity-cli/brain/" + sid + "/scratch");
      const realAgy = rstripSlash(realpath(host, agyScratch));
      if (realAgy === agyScratch && underDir(realAgy)) {
        matched = true;
      }
    }
  }
  if (!matched) return false;
  return host.fact("registry.project", root) === null;
}

function scratchGitPath(
  host: Host,
  target: string,
  spelled: string,
  absolute: string,
  root: string,
  home: string,
  removal = false,
  shellCtx: { readonly read: ShellRead; readonly command: ShellCommand } | null = null,
): boolean {
  const git = join(root, ".git");
  const isGitRoot = removal && absolute === git;
  if (!isGitRoot && !absolute.startsWith(git + "/")) return false;
  if (normpath(spelled) !== absolute) return false;
  if (target.split("/").includes("..") || /[$`*?[\]{}~\\]/.test(target)) return false;
  if (!inScratchRoot(host, root, home)) return false;
  if (isGitRoot) {
    return shellCtx !== null && createdByThisCommand(host, shellCtx.read, shellCtx.command, target, root);
  }
  const gitStat = stat(host, git, false);
  if (gitStat.kind !== "dir") return false; // a `gitdir:` file, a link, or no repository yet
  const parts = GIT_PARTS.map((name) => stat(host, join(git, name), false).kind);
  if (parts.includes("symlink") || parts[0] !== "file" || parts[1] !== "file" || parts[2] !== "dir") return false;
  const gitdir = host.fact("git.head", root).gitdir;
  if (gitdir === null || realpath(host, gitdir) !== git || realpath(host, host.fact("git.common_dir", gitdir)) !== git) return false;
  // Objects borrowed from another repository; ENOENT alone says there are none.
  if (stat(host, join(git, "objects/info/alternates"), false).error !== "ENOENT") return false;
  const config = readText(host, join(git, "config"));
  if (config === null || LEADS_AWAY.test(config)) return false;
  // A local clone shares its object files with the repository it came from as hard links: a write here is a write there.
  const held = stat(host, absolute, false);
  return held.exists ? held.kind === "dir" || (held.kind === "file" && held.nlink === 1) : held.error === "ENOENT";
}

function saysItsPaths(facts: Facts, read: ShellRead, command: ShellCommand): boolean {
  if (read.unread !== null || read.moved_unseen === true || (read.scripts && read.scripts.length > 0)) return false;
  if ((read.loops ?? 0) > 0 || (read.loop_bodies && read.loop_bodies.length > 0) || (read.assigned && read.assigned.length > 0)) return false;
  if (REDEFINES.test(facts.command ?? "")) return false;
  if (!command.cwds || command.cwds.length !== 1) return false;
  for (const cmd of read.commands) {
    if (cmd.origin !== "top" || (cmd.wrapped && cmd.wrapped.length > 0) || Object.keys(cmd.assigns ?? {}).length > 0) return false;
    if (!SCRATCH_PROGRAMS.includes(cmd.program) || cmd.words?.[0]?.text !== cmd.program) return false;
    if (cmd.program === "git" && !inspectScratchGit(cmd).safe) return false;
    if ((cmd.words ?? []).some((w) => !isPlainWord(w)) || (cmd.redirects ?? []).some(([, to]) => !isPlainWord(to))) return false;
  }
  return true;
}

/** The refusal of a removal of one of `targets` that takes along what no setting opens: a path of it, a folder above it, or a
 *  glob of either, by its spelled or its real name. A link that only leads there goes alone. */
function takesKept(host: Host, targets: readonly string[], cwd: string | null, glob = false): Verdict | null {
  if (targets.length === 0) return null;
  const home = CALL_MEMO?.envHome ?? host.fact("env", "HOME") ?? "";
  const names = (path: string): readonly string[] => segments(casefold(path));
  const at = (path: string): string => path.startsWith("~/") ? join(home, path.slice(2)) : path;
  const listed = HUB_KEPT.map((p) => ({ shown: p.replace(/\/\*\*$/, ""), real: hostPattern(host, p, home, () => []).replace(/\/\*\*$/, ""), why: HUB_KEPT_WHY }));
  listed.push({ shown: DEFAULT_BOOK, real: join(dirname(listed[1].real), "chat/" + LEASE_BOOK), why: LEASE_BOOK_WHY });
  const kept = listed.map(({ shown, real, why }) => ({ shown, why, forms: [at(shown), real].map(names) }));
  const base = cwdOf(host, cwd);
  for (const target of targets) {
    const spelled = join(base, at(target));
    const said = names(normpath(spelled));
    const real = names(realpath(host, spelled));
    for (const { shown, why, forms } of kept) {
      const takes = (path: readonly string[]): boolean => forms.some((form) => takesWhole(path, form, glob));
      if (takes(said) || (takes(real) && (spelled.endsWith("/") || stat(host, spelled, false).kind !== "symlink"))) {
        return stands({
          kind: "refuse",
          reason: "Protected write: " + target + " would take away " + shown + ", which" + why + " What lies beside it may go: name that alone.",
          name: KEPT,
        });
      }
    }
  }
  return null;
}

/** The names an `ln` writes: the link's own, or one in the folder it is given. */
function linkNames(host: Host, args: readonly Word[], cwd: string | null): readonly string[] {
  const { operands, target, shorts, longs } = moveOperands(args);
  const last = target ?? (operands.length > 1 ? operands[operands.length - 1] : { text: ".", dynamic: false, glob: false });
  const at = join(cwdOf(host, cwd), last.text);
  const bare = shorts.has("T") || longs.has("--no-target-directory") ||
    ((shorts.has("n") || longs.has("--no-dereference")) && stat(host, at, false).kind === "symlink");
  if (bare || !(target !== null || last.text.endsWith("/") || isdir(host, at))) return [last.text];
  return (target !== null || operands.length < 2 ? operands : operands.slice(0, -1)).map((w) => join(last.text, basename(rstripSlash(w.text))));
}

/** `file_write.protected(path, cwd, environ, hub)`: a host path is never granted; a repository path only for its own repo;
 *  on the hub a system host pattern is `HUB_SYSTEM` while `judge.hub_host_writes` is allow, and on a machine the owner `"opened"`
 *  it always is; `HUB_KEPT` never opens. `plain`: the call says
 *  outright which path it writes on this host, so a throwaway repository's own `.git` may pass (`scratchGitPath`).
 *  `openedMachine`: the name of the machine the owner opened, so a removal of its system files says that writing them is
 *  open there and removing is not. It opens nothing and refuses nothing more. */
function isProtected(
  host: Host,
  target: string,
  cwd: string | null,
  hub: boolean | "opened",
  followFinal = true,
  plain = false,
  removal = false,
  shellCtx: { readonly read: ShellRead; readonly command: ShellCommand } | null = null,
  openedMachine: string | null = null,
): Verdict | null {
  if (!target) return null;
  let said: string | null;
  if (CALL_MEMO !== null && CALL_MEMO.envHome !== undefined) {
    said = CALL_MEMO.envHome;
  } else {
    said = host.fact("env", "HOME");
    if (CALL_MEMO !== null) CALL_MEMO.envHome = said;
  }
  const home = said ? said : defer("file-write.no_home"); // recorded-literal: its own deferral code
  const path = target.startsWith("~/") ? home + "/" + target.slice(2) : target;
  const base = cwdOf(host, cwd);
  const joined = join(base, path);
  const absolute = followFinal
    ? realpath(host, joined)
    : (() => {
        const trimmed = rstripSlash(joined) || "/";
        return join(realpath(host, dirname(trimmed)), basename(trimmed));
      })();
  const scope = repositoryRoot(host, base) ?? realpath(host, base);
  const root = repositoryRoot(host, dirname(absolute)) ?? scope;
  const relative = relpath(absolute, root);
  let absFold: string | null = null;
  let absParts: readonly string[] | null = null;
  const getAbsFold = (): string => {
    if (absFold === null) absFold = casefold(absolute);
    return absFold;
  };
  const getAbsParts = (): readonly string[] => {
    if (absParts === null) absParts = getAbsFold().split("/");
    return absParts;
  };
  if (HUB_KEPT.some((p) => { const pat = hostPattern(host, p, home, getAbsParts); return coversFolded(getAbsFold(), pat); })) {
    return stands({ kind: "refuse", reason: "Protected write: " + path + HUB_KEPT_WHY, name: KEPT });
  }
  if (basename(getAbsFold()) === LEASE_BOOK) {
    // The book the settings name (from `claims.state`, never a written path), and the book a root holds when its
    // settings name none. A book of another name is not one of these, so it opens nothing.
    const claims = host.fact("claims.state");
    const book = typeof claims.book === "string" ? claims.book : "";
    if (getAbsFold() === casefold(hostPattern(host, DEFAULT_BOOK, home, getAbsParts)) || (book !== "" && getAbsFold() === casefold(realpath(host, book)))) {
      return stands({ kind: "refuse", reason: "Protected write: " + path + LEASE_BOOK_WHY, name: KEPT });
    }
  }
  const relFold = casefold(relative);
  if (asciiLower(relative) === ".git/info/exclude") return null;
  const patterns = words(setting(host, "judge.protected_write_paths"), "judge.protected_write_paths");
  const exempt = patterns.filter((p) => p.startsWith("!~/") || p.startsWith("!/")).map((p) => p.slice(1));
  if (exempt.some((p) => { const pat = hostPattern(host, p, home, getAbsParts); return coversFolded(asciiLower(absolute), pat); })) return null;
  if (!couldBeProtected(host, absolute, home)) return null;
  for (const spelled of patterns) {
    if (spelled.startsWith("!")) continue;
    const isHost = spelled.startsWith("~/") || spelled.startsWith("/");
    const system = hub !== false && systemPattern(spelled);
    const pattern = isHost ? hostPattern(host, spelled, home, getAbsParts) : spelled;
    if (!coversFolded(isHost ? getAbsFold() : relFold, pattern)) continue;
    if (system && (hub === "opened" || setting(host, "judge.hub_host_writes") === "allow")) return HUB_SYSTEM;
    if (isHost) {
      const onOpened = removal && openedMachine !== null && systemPattern(spelled);
      return stands({
        kind: "refuse",
        reason: "Protected write: " + path + " is host configuration, which no task grant covers. " +
          (onOpened
            ? "Removing system files on " + openedMachine + " stays with the owner; writing them is open to you there (Guards page)."
            : "Ask the operator to make this change.") +
          (system ? " The hub's system configuration is locked while judge.hub_host_writes is refuse." : ""),
        name: "protected-write",
      });
    }
    const grant = authorized(host, relative, root, scope);
    if (grant.covers) continue;
    const inGit = relFold === ".git" || relFold.startsWith(".git/");
    if (inGit && hub === true && plain && scratchGitPath(host, target, joined, absolute, root, home, removal, shellCtx)) continue;
    return stands({
      kind: "refuse",
      reason: "Protected write: " + path + ". " + grant.next + (inGit ? SCRATCH_NEXT : ""),
      name: "protected-write",
    });
  }
  return null;
}

/** One edit as Python reads it: `(str(old or ""), str(new or ""), bool(replace_all))`. */
interface Edit {
  readonly old: string;
  readonly fresh: string;
  readonly all: boolean;
}

function editsOf(inputs: { readonly [key: string]: Json }, tool: string): readonly Edit[] {
  const raw: readonly Json[] = tool === "MultiEdit" ? (inputs["edits"] === undefined ? [] : asList(inputs["edits"])) : [inputs];
  return raw.map((e) => {
    if (e === null || typeof e !== "object" || Array.isArray(e)) throw new TypeError("an edit is not an object");
    const row = e as { readonly [key: string]: Json };
    return { old: textOr(row["old_string"]), fresh: textOr(row["new_string"]), all: truthy(row["replace_all"]) };
  });
}

function asList(value: Json): readonly Json[] {
  if (!Array.isArray(value)) throw new TypeError("MultiEdit's edits is not a list");
  return value as readonly Json[];
}

/**
 * The refusal of an edit past the payload fact's cap, where a check needs the file it leaves: the host hands over heads of
 * its texts (host.d.ts `payload`, `edits_cut`), and a head cannot be applied. Only a path the check reads is refused.
 */
function uncounted(path: string, bytes: number, what: string): Verdict | null {
  return stands({
    kind: "refuse",
    reason: "Edit too big to check: this call carries " + bytes + " bytes of old and new text, and a write rule is handed " +
      "1 MiB and 2,048 edits of a call at most, so " + what + " " + path + " cannot be counted before it is written. " +
      "Send it as smaller edits, each call under both, or as one Write of the whole file, which is counted at any size.",
    name: "edit-past-cap",
  });
}

/** The Edit's staging size (file_write.py, before `staging_dump`): the file as it would stand, its bytes counted. */
function editSize(host: Host, absolute: string, edits: readonly Edit[]): number {
  const fallback = (): number => edits.reduce((sum, e) => sum + utf8Length(e.fresh), 0);
  const sized = getsize(host, absolute);
  if (typeof sized !== "number") return fallback();
  if (sized > STAGING_MAX) return sized;
  const text = readText(host, absolute);
  if (text === null) return fallback();
  let changed = text;
  for (const e of edits) changed = pyReplace(changed, e.old, e.fresh, e.all ? -1 : 1);
  try {
    return utf8Length(changed);
  } catch {
    return fallback(); // UnicodeEncodeError is a UnicodeError: Python's except takes it
  }
}

/** `file_write._lines`: a trailing newline ends the last line, it does not start another. */
function lineCount(text: string): number {
  if (!text) return 0;
  return text.split("\n").length - 1 + (text.endsWith("\n") ? 0 : 1);
}

/** `file_write._instruction_path`: the absolute path when `path` names an auto-loaded instruction file, else null. */
function instructionPath(host: Host, path: string, cwd: string | null): string | null {
  let at = path;
  if (!at.startsWith("/")) {
    if (!cwd) return null;
    at = join(cwd, at);
  }
  at = realpath(host, at);
  return INSTRUCTION_NAMES.includes(casefold(basename(at))) ? at : null;
}

/**
 * `file_write._instruction_growth(path, cwd, content=, append=, edits=)`, both entry points. `lines` is the whole text's
 * line count where only its head came (a Write past the payload fact's cap: `content_lines`), counted as `_lines` counts.
 * `cutEdits` is the size of edits whose texts did not come whole: the count they leave is not known.
 */
function instructionGrowth(
  host: Host,
  path: string,
  cwd: string | null,
  content: string | null,
  edits: readonly Edit[] | null,
  append: boolean,
  lines: number | null,
  cutEdits: number | null,
): Verdict | null {
  const absolute = instructionPath(host, path, cwd);
  if (absolute === null) return null;
  const project = host.fact("registry.project", absolute);
  if (project !== null) {
    const own = host.fact("saguide.own_projects");
    if (own !== null && typeof own === "object" && "not_moved" in own) defer(own.not_moved);
    if (!own.includes(project)) return null;
  }
  const budget = pyInt(setting(host, "instructions.max_lines")) ?? INSTRUCTION_MAX_LINES;
  const held = readText(host, absolute);
  if (held === null) return null; // a create, or unreadable: no measured growth
  if (cutEdits !== null) return uncounted(path, cutEdits, "the lines of");
  let changed: string | null = null;
  if (edits !== null) {
    changed = held;
    for (const e of edits) changed = pyReplace(changed, e.old, e.fresh, e.all ? -1 : 1);
  } else if (content !== null) {
    changed = append ? held + content : content;
  } else if (lines !== null) {
    // The whole text Python counted, measured by the host: nothing of it is rebuilt here.
  } else if (append) {
    // An append of unknown text only ever grows the file: one already at or over the budget is over it after.
    if (lineCount(held) < budget) return null;
    changed = held + "\n";
  } else {
    return null; // a truncating write of unknown text may shrink
  }
  const count = changed === null ? (lines as number) : lineCount(changed);
  if (count <= budget || count <= lineCount(held)) return null;
  return stands({
    kind: "refuse",
    reason: "Instruction file bloat: this write would make " + path + " " + count + " lines, over instructions.max_lines (" +
      budget + "). An auto-loaded fleet contract CLAUDE.md or AGENTS.md reaches every seat's context, so shorten it: cut a rule, move " +
      "it to the store or a doc, or raise instructions.max_lines if the budget itself is wrong.",
    name: "instruction-bloat",
  });
}

/** `file_write._existing_dir`: the path itself when it is a folder, else its nearest folder ancestor. */
function existingDir(host: Host, path: string): string | null {
  let probe = isdir(host, path) ? path : dirname(path);
  while (!isdir(host, probe)) {
    const parent = dirname(probe);
    if (parent === probe) return null;
    probe = parent;
  }
  return probe;
}

function sharedTop(host: Host, target: string, cwd: string | null): string | null {
  let path = target;
  if (!path.startsWith("/")) {
    if (!cwd) return null;
    path = join(cwd, path);
  }
  path = realpath(host, path);
  const probe = existingDir(host, path);
  if (!probe) return null;
  const rail = String(host.fact("setting", "judge.rail_profile") ?? "");
  const top = host.fact("shared.top", { path: probe, rail_profile: rail });
  if (top === null || !(path === top || path.startsWith(top + "/"))) return null;
  if (path === realpath(host, join(join(join(top, ".git"), "info"), "exclude"))) return null;
  if (host.fact("git.ignored", top, path) === true) return null;
  return top;
}

/** `settings.get("work.shared_checkout_projects")` as `shared_checkout.opted_in` reads it: words, or none. */
function sharedProjects(host: Host): readonly string[] {
  const raw = host.fact("setting", "work.shared_checkout_projects");
  if (!Array.isArray(raw)) return [];
  return raw.filter((item): item is string => typeof item === "string").map((item) => item.trim()).filter((item) => item !== "");
}

/** `file_write.SPELL_CAP` and `CLAIM`: how much of a path a refusal spells, and where the seat goes instead. */
const SPELL_CAP = 60;
const CLAIM = "claim a lane with `fab work claim <name>` and work in the room it prints";

/**
 * `file_write._admit_shared_write(top, path, call)` as far as it is hosted: a checkout no `work.shared_checkout_projects`
 * word opts in is refused, the rung's own positive decision. An opted-in one leases the path (the claims ledger, git
 * status, a lease written), which is not hosted yet: that call defers (`file-write.shared_lease`).
 */
function admitShared(host: Host, top: string, path: string): Verdict | null {
  const shown = [...path].length <= SPELL_CAP ? path : [...path].slice(0, SPELL_CAP - 1).join("") + "\u2026";
  if (!host.fact("shared.opted_in", { top, projects: sharedProjects(host) })) {
    return stands({ kind: "refuse", reason: shown + " would write " + top + ", the shared checkout. " + CLAIM + ".", name: "shared-write" });
  }
  return defer("file-write.shared_lease"); // recorded-literal: its own deferral code
}

/** A write of any tracked file in a non-opted-in shared checkout refuses like the edit tool does (`admitShared`).
 *  Untracked files, reads, `.git/info/exclude`, lanes and opted-in checkouts pass (`shared.tracked` answers null). */
function writesShared(host: Host, paths: readonly string[]): Verdict | null {
  const found = host.fact("shared.tracked", { paths });
  if (found === null) return null;
  return admitShared(host, found.top, found.path);
}

const cdJoinWhy = "Join the cd with &&: without it a failed cd leaves this command in your home. ";

/** `shared_checkout.home_projects` for files: a write of one git tracks in a registered seat's home refuses, naming the
 * command that gives a room (rules/shared_checkout.ts `laneIntoHome` is the same rule for a lane). `paths` are resolved.
 * `stay`: the paths of them written there only if a `cd` fails; one of those is refused with `&&` as the way on. */
function editsHome(host: Host, paths: readonly string[], stay: ReadonlySet<string> = new Set()): Verdict | null {
  const found = host.fact("seat.home", { act: "edit", paths });
  if (found === null || found.path === null) return null;
  const homeWhy = (stay.has(found.path) ? cdJoinWhy : "") + found.path + " is tracked code in " + found.home + ", " + found.seat + "'s home. A home is no workplace: with work " +
    "in it the home can never move to fresh main, and the next work there starts from old code. Take a room: " +
    "`fab work claim <name>`, then edit in the folder it prints. (What is already changed here stays: git add, commit " +
    "and push pass, and so do files git does not track: shared_checkout.home_projects.)";
  return stands({ kind: "refuse", reason: homeWhy, name: "home-write" });
}

/** The state key and how many lanes one session is remembered to have been told of. */
const RULE = "file-write";
const MAX_TOLD = 64;

/** `shared_checkout.lane_behind_max`: a lane past the limit is told the exact merge before its first edit, once per
 * session (a helper's is its own). It never merges, and never stops the edit. */
function laneBehind(host: Host, path: string): { readonly text: string; readonly effect: Effect } | null {
  const found = host.fact("lane.behind", path);
  if (found === null) return null;
  const snap = host.fact("state.session", RULE);
  const held = snap.state !== null && typeof snap.state === "object" && !Array.isArray(snap.state)
    ? (snap.state as { readonly [key: string]: Json }).told : null;
  const told = Array.isArray(held) ? held.filter((t): t is string => typeof t === "string") : [];
  if (told.includes(found.top)) return null;
  const session = host.fact("payload", "session_id");
  const agent = host.fact("payload", "agent_id") ?? null;
  return {
    text: "[fleet file-write] " + found.lane + " is " + found.behind + " commits behind " + found.base + " as last fetched (over " +
      found.limit + "). Take main in before you build on old code: git -C " + found.top + " fetch origin && git -C " + found.top +
      " merge " + found.base + " (shared_checkout.lane_behind_max; said once).",
    effect: {
      op: "set_state",
      args: {
        rule: RULE,
        session: typeof session === "string" && session !== "" ? session : null,
        agent: typeof agent === "string" && agent.trim() !== "" ? agent.trim() : null,
        expect: snap.version,
        value: { told: [...told, found.top].slice(-MAX_TOLD) },
      },
    },
  };
}

// ---------------------------------------------------------------- the posture names, and the shell entry point

/** `file_write._posture_name`: the fixed refusal for a posture file name, or null. Ported verbatim: pure text. */
function postureName(name: string, tool: string): string | null {
  if (!POSTURE_NAMES.includes(name)) return null;
  const what = "writes the owner's " + (name === "owner-away" ? "away flag" : "fleet notice") + " (" + name + ") by hand";
  return (
    "this " + tool + " call " + what + ". The away flag and the fleet notice reach every seat as the owner's word, so " +
    "only his web console's away card writes them as him. A seat that must mark him away runs `fleet away`, which " +
    "records the seat as the declarer, or posts in fleet chat; `fleet away status` reads both. A search or a read of " +
    "either (git grep, cat) passes."
  );
}

/** `file_write._posture`: the refusal for a whole path, read by its basename. */
function posture(path: string, tool: string): string | null {
  return postureName(basename(path), tool);
}

/** `file_write._shell_target`: (the absolute normpath, or null) beside (the posture name the word's own tail spells). */
function shellTarget(
  word: { readonly text: string; readonly dynamic: boolean },
  cwd: string | null,
): readonly [string | null, string | null] {
  const text = word.text;
  const unsure = POSTURE_NAMES.includes(basename(text)) ? basename(text) : null;
  if (word.dynamic) return [null, unsure];
  if (!text.startsWith("/")) {
    if (!cwd) return [null, unsure];
    return [normpath(join(cwd, text)), null];
  }
  return [normpath(text), null];
}

// ---------------------------------------------------------------- shell_write, ported

/** A shell word as this half reads it: its text, and whether the shell has yet to expand it or glob it. */
interface Word {
  readonly text: string;
  readonly dynamic: boolean;
  readonly glob: boolean;
}

/** (path, its source or null, a removal, noFollow, fromScript): one path a command writes, as `shell_write` lists them. */
type Write = readonly [string, string | null, boolean, boolean?, boolean?];

/** `file_write._WRITERS`: the programs whose operands this rung reads as writes (rm/rmdir remove; sed writes only with -i). */
const WRITERS: readonly string[] = ["mv", "cp", "install", "rm", "rmdir", "tee", "touch", "truncate", "chmod", "chown"];

const DESTRUCTIVE_GIT = "Destructive git operation: preserve the work in a commit or backup before removing it.";

/** Unambiguous git long-option prefix match (ignoring `=...` value). */
function longPrefix(flag: string, full: string, minLen: number): boolean {
  const name = beforeEquals(flag);
  return name.length >= minLen && name.length <= full.length && full.startsWith(name);
}

/** `git reset --hard` (and unambiguous prefixes `--ha`, `--har`) before `--`. */
function resetIsHard(said: readonly string[]): boolean {
  let i = 0;
  while (i < said.length) {
    const t = said[i];
    if (t === "--") return false;
    if (!t.includes("=") && (t === "-U" || longPrefix(t, "--unified", 3) ||
        longPrefix(t, "--inter-hunk-context", 4) || longPrefix(t, "--pathspec-from-file", 14))) {
      i += 2;
      continue;
    }
    if (longPrefix(t, "--hard", 4)) return true;
    i += 1;
  }
  return false;
}

/** `git clean` destructive check: track `dryRun` and `force` left-to-right stopping at `--`, skipping `-e`/`--exclude`. */
function cleanIsDestructive(said: readonly string[]): boolean {
  let dryRun = false;
  let isForced = false;
  let i = 0;
  while (i < said.length) {
    const t = said[i];
    if (t === "--") break;
    if (t === "-e" || (!t.includes("=") && longPrefix(t, "--exclude", 3))) {
      i += 2;
      continue;
    }
    if (longPrefix(t, "--dry-run", 3)) {
      dryRun = true;
    } else if (longPrefix(t, "--no-dry-run", 6)) {
      dryRun = false;
    } else if (longPrefix(t, "--force", 3)) {
      isForced = true;
    } else if (longPrefix(t, "--no-force", 6)) {
      isForced = false;
    } else if (t.startsWith("-") && !t.startsWith("--") && t.length > 1) {
      const cluster = t.slice(1);
      for (let idx = 0; idx < cluster.length; idx += 1) {
        const ch = cluster[idx];
        if (ch === "e") {
          if (idx === cluster.length - 1) i += 1;
          break;
        }
        if (ch === "n") dryRun = true;
        if (ch === "f") isForced = true;
      }
    }
    i += 1;
  }
  return !dryRun && isForced;
}

/** `shell_write`'s first loop over `_git.git(call, "reset", "clean", "stash")`: a hard reset, a forced clean, a stash clear. */
function destructiveGit(host: Host, facts: Facts, read: ShellRead, notes: string[]): Verdict | null {
  const calls: readonly GitCall[] = host.fact("git.calls", { verbs: ["reset", "clean", "stash"] });
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  for (const call of calls) {
    if (call.help) continue;
    const said: string[] = [];
    for (const w of call.rest) said.push(w.text);
    const opened = call.rest.flatMap((w: ShellReadWord) => (barelyBraced(w) ? braceWords(w.text, BRACE_CAP).words : [w.text]));
    const hit = [said, opened].find((words) =>
      (call.verb === "reset" && resetIsHard(words)) ||
      (call.verb === "clean" && cleanIsDestructive(words)) ||
      (call.verb === "stash" && words.length > 0 && words[0] === "clear"));
    if (hit !== undefined) {
      const kept = call.verb === "stash" ? "" : keptBack(host, facts, read, call, hit);
      if (kept === null) {
        notes.push("[fleet argv-guard] NOTE: `git " + call.verb + "` runs in your own lane, whose tree holds no uncommitted work, so it is let " +
          "through. `git reset --hard ORIG_HEAD` (or `git reflog`) brings a moved tip back.");
        continue;
      }
      const own = call.verb === "stash" ? "" : kept !== "" ? " " + kept : " In a lane you hold (`fab work claim <lane>`) with `git status` empty it goes through as a line of its own: `cd LANE && git " +
        call.verb + " ...`. A longer line passes only where every word before it is a read, joined by `&&`, none piped." +
        (call.verb === "clean" ? " A seat home is no lane: there, move the files out with one `mv FILE... \"$FAB_SCRATCH_DIR\"/`." : "");
      // A seat standing on a commit that is not the trunk's tip needs no reset at all: the claim cuts the room on the
      // commit it names.
      const reason = call.verb !== "reset" ? DESTRUCTIVE_GIT + own :
        "Refused. Set work aside: in your lane `cd LANE && fab work stash push MSG`; in any other checkout `git stash push -m MSG`. Fresh main: `fab work claim NEWLANE`. A room that must " +
        "stand on a commit that is not the trunk's tip is one claim, not a reset: `fab work claim NEWLANE --at SHA` (SHA must be a " +
        "commit this repository holds, and the lane must be new). Undo commits: `git switch -c NEW <commit>` or `git revert <commit>`. " +
        "To take back your last commit and keep its files: `git reset --soft HEAD~1`; to change it: `git commit --amend`. " +
        "Never `git reset origin/main` without --hard: the files stay old, and the next commit of everything takes the landings since out of main again. Bring main in with `git merge origin/main`.\n" +
        (kept || "In a lane you hold, `git status` empty, `cd LANE && git reset ...` passes; before it only reads, joined by `&&`, none piped.");
      return stands({ kind: "refuse", reason: leaseOver(host, call) + reason, name: "destructive-git" });
    }
  }
  return null;
}

/* * The first line of a refusal in a lane the caller held and whose lease is over: when it ended and the claim that takes it
 * again. Words only. */
function leaseOver(host: Host, call: GitCall): string {
  if (call.verb === "stash" || call.at === null || !call.at.startsWith("/")) return "";
  try {
    const was = host.fact("lane.lease_record", call.at);
    if (was === null || !/^[A-Za-z0-9._-]+$/.test(was.lane)) return "";
    const seat = host.fact("seat.chat_name");
    if (typeof seat !== "string" || was.holder.toLowerCase() !== seat.toLowerCase()) return "";
    const claims = host.fact("claims.state");
    if (claims.state === null || claims.state["worktree:" + basename(was.repo) + ":" + was.lane] !== undefined) return "";
    const over = was.ends_at !== null && was.ends_at <= claims.now_mono ? "ENDED at " + was.ends : "is over (given back, or lost with the lease book)";
    const repo = /^[\w./@+-]+$/.test(was.repo) ? was.repo : "'" + was.repo.replace(/'/g, "'\\''") + "'";
    return "Your lease on lane " + was.lane + " " + over + ". Take it again: `fab work claim " + was.lane + " --repo " + repo + "` (a bare --ttl counts seconds).\n";
  } catch {
    return ""; // A record that did not read adds no words; the refusal stands.
  }
}

/** What may run before such a reset or clean: words that write no file and cannot change the shell. Anything else refuses. */
const SAFE_BEFORE_OWN_RESET: readonly string[] = [
  "cd", "pwd", "echo", "printf", "true", ":", "test", "[", "head", "tail", "cut", "wc", "grep", "ls", "cat", "date", "sleep",
];
const SAFE_GIT_BEFORE_OWN_RESET: readonly string[] = [
  "fetch", "status", "rev-parse", "rev-list", "merge-base", "cat-file", "ls-remote", "log", "diff", "show", "describe", "ls-files", "clean",
];
/** A function, a coprocess or an alias anywhere in the text: any may answer for a word this rule reads as a program. */
const REDEFINES = /(?:^|[\s;&|({])(?:function|coproc|alias|hash|trap|enable)\s|[\w.:[\]/+@-]\s*\(\s*\)/u;
/** Parameter-expansion or arithmetic assignments (`${CDPATH=...}`, `${GIT_CONFIG_GLOBAL:=...}`) mutate shell variables
 *  without appearing in `read.assigned`, `read.bound`, or `cmd.assigns`. */
const PARAM_ASSIGN_OWN = /\$\{[A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?:?=|\$\(\([^)]*=|\(\([^)]*=/u;
/** The two variables that only take config away from git: what `git status` found empty stays empty for a reset. */
const NO_GIT_CONFIG: { readonly [name: string]: string } = { GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" };
/** A `-c` that names an identity or a cache, never a tree. */
const HARMLESS_CONFIG = /^(?:user\.(?:name|email)|gc\.auto|index\.threads|core\.preloadindex|rerere\.enabled)=/iu;
const OWN_SYSTEM_WRAPPERS: readonly string[] = ["/usr/bin/env", "/bin/env", "/usr/bin/timeout", "/bin/timeout"];
const HIDDEN_ASSIGN_BUILTINS: readonly string[] = ["declare", "typeset", "readonly", "local"];

/** Whether `text` hides a variable mutation (`${VAR=...}`, quote-split `export`), an `env` flag (`env -i`, `env -u HOME`),
 *  or a path-qualified wrapper (`./env`, `./timeout`) that `shellread` drops or unwraps. */
function hasHiddenResetMutation(text: string): boolean {
  if (PARAM_ASSIGN_OWN.test(text)) return true;
  for (const seg of text.split(/[;\n&|(){}]+/u)) {
    const toks = seg.trim().split(/\s+/u).filter((t) => t.length > 0);
    let i = 0;
    while (i < toks.length) {
      const tok = toks[i];
      if (tok === "!" || tok === "time") { i += 1; continue; }
      if (/^\d*[<>]+$/u.test(tok)) { i += 2; continue; }
      if (/^\d*[<>]/u.test(tok)) { i += 1; continue; }
      const plain = tok.replace(/['"\\]/g, "");
      if (plain === "timeout" || plain === "/usr/bin/timeout" || plain === "/bin/timeout") {
        if (tok.includes("$'")) return true;
        i += 1;
        while (i < toks.length && toks[i].startsWith("-")) {
          const opt = toks[i];
          i += (opt === "-k" || opt === "--kill-after" || opt === "-s" || opt === "--signal") ? 2 : 1;
        }
        i += 1; // duration
        continue;
      }
      break;
    }
    if (i >= toks.length) continue;
    const raw = toks[i];
    if (raw.includes("$'")) return true;
    const plain = raw.replace(/['"\\]/g, "");
    if (HIDDEN_ASSIGN_BUILTINS.includes(plain)) return true;
    if ((plain.endsWith("/env") || plain.endsWith("/timeout")) && !OWN_SYSTEM_WRAPPERS.includes(plain)) return true;
    if (plain === "export") {
      if (raw !== "export" || i + 1 >= toks.length) return true;
      for (let k = i + 1; k < toks.length; k += 1) {
        const arg = toks[k];
        if (arg.includes("$")) return true;
        const clean = arg.replace(/['"]/g, "");
        if (!Object.entries(NO_GIT_CONFIG).some(([name, val]) => clean === name + "=" + val)) return true;
      }
    }
    if (plain === "env" || plain === "/usr/bin/env" || plain === "/bin/env") {
      for (let k = i + 1; k < toks.length; k += 1) {
        const next = toks[k];
        if (next.includes("$'")) return true;
        const arg = next.replace(/['"\\]/g, "");
        if (arg.startsWith("-")) return true;
        if (!arg.includes("=")) break;
      }
    }
  }
  return false;
}

/** Locate the git subcommand word and whether a pre-verb flag overrides git's config or tree (`-c`, `--config-env`). */
function gitSubcommand(cmd: ShellCommand): { readonly verb: string | null; readonly overridesTree: boolean } {
  let i = 0;
  const args = cmd.args;
  while (i < args.length) {
    const w = args[i];
    if (w.dynamic) return { verb: null, overridesTree: true };
    const t = w.text;
    if (t === "-C") {
      if (i + 1 >= args.length || args[i + 1].dynamic) return { verb: null, overridesTree: true };
      i += 2;
    } else if (t === "-c" && i + 1 < args.length && !args[i + 1].dynamic && HARMLESS_CONFIG.test(args[i + 1].text)) {
      i += 2;
    } else if (t.startsWith("-C")) {
      i += 1;
    } else if (
      t === "-c" || t.startsWith("-c") || t === "--config-env" || t.startsWith("--config-env=") ||
      t === "--git-dir" || t.startsWith("--git-dir=") || t === "--work-tree" || t.startsWith("--work-tree=") ||
      t === "--bare" || t.startsWith("--bare=") || t === "--namespace" || t.startsWith("--namespace=") ||
      t === "--super-prefix" || t.startsWith("--super-prefix=") ||
      t === "--exec-path" || t.startsWith("--exec-path=") ||
      t === "--attr-source" || t.startsWith("--attr-source=")
    ) {
      return { verb: null, overridesTree: true };
    } else if (t.startsWith("-")) {
      i += 1;
    } else {
      return { verb: t, overridesTree: false };
    }
  }
  return { verb: null, overridesTree: false };
}

/** Whether commands preceding destructive git calls in `read` cannot switch branches, change cwd opaquely, or dirty the tree. */
function cleanPrefixForOwnLane(read: ShellRead): boolean {
  // A loop runs what follows a reset before it again.
  if (read.cwd_unsettled || read.unread !== null || read.loops > 0 || read.loop_bodies.length > 0) return false;
  if (read.assigned.some((w) => w.dynamic) || Object.entries(read.bound).some(([k, v]) => NO_GIT_CONFIG[k] !== v)) return false;
  let lastDestructive = -1;
  for (let i = 0; i < read.commands.length; i += 1) {
    const cmd = read.commands[i];
    if (cmd.program === "git") {
      const sub = gitSubcommand(cmd);
      if (sub.overridesTree) return false;
      if (sub.verb === "reset" || sub.verb === "clean") {
        if (cmd.origin !== "top" || cmd.cwd_unsettled || cmd.words[0]?.text !== "git") return false;
        if (cmd.wrapped.some((w: string) => w !== "env" && w !== "timeout")) return false;
        lastDestructive = i;
      }
    }
  }
  if (lastDestructive < 0) return false;
  for (let i = 0; i < lastDestructive; i += 1) {
    const cmd = read.commands[i];
    if (cmd.origin !== "top" || cmd.cwd_unsettled) return false;
    if (cmd.redirects.some(([op, to]) => WRITE_OPS.includes(op) && (to.dynamic || to.text !== "/dev/null"))) return false;
    if (cmd.wrapped.some((w: string) => w !== "env" && w !== "timeout")) return false;
    if (cmd.program !== "" && cmd.words[0]?.text !== cmd.program) return false;
    if (cmd.program === "export" && cmd.args.every((w) => !w.dynamic && Object.entries(NO_GIT_CONFIG).some(([k, v]) => w.text === k + "=" + v))) continue;
    if (cmd.program === "set" && cmd.args.every((w) => !w.dynamic && /^(?:-[eux]+o?|pipefail)$/.test(w.text))) continue;
    if (cmd.program === "printf" && cmd.args.some((w) => w.dynamic || w.text.startsWith("-"))) return false;
    if (SAFE_BEFORE_OWN_RESET.includes(cmd.program)) continue;
    if (cmd.program === "git") {
      const sub = gitSubcommand(cmd);
      if (sub.overridesTree || sub.verb === null) return false;
      if (cmd.args.some((w: ShellReadWord) => w.dynamic || w.text.startsWith("--out") || w.text.startsWith("--upload") ||
        w.text.startsWith("--exec") || w.text === "--ext-diff" || w.text === "--filters" || w.text === "--textconv" ||
        /ext::/i.test(w.text))) return false;
      if (sub.verb === "remote") {
        const idx = cmd.args.findIndex((w: ShellReadWord) => !w.dynamic && w.text === "remote");
        const rest = idx >= 0 ? cmd.args.slice(idx + 1).map((w: ShellReadWord) => w.text) : [];
        const action = rest.find((t: string) => !t.startsWith("-"));
        if (action !== undefined && action !== "show" && action !== "get-url") return false;
        continue;
      }
      if (SAFE_GIT_BEFORE_OWN_RESET.includes(sub.verb)) continue;
      if (sub.verb === "reset") {
        const idx = cmd.args.findIndex((w) => !w.dynamic && w.text === "reset");
        if (idx >= 0 && resetIsHard(cmd.args.slice(idx + 1).map((w) => w.text))) continue;
      }
    }
    return false;
  }
  return true;
}

function keptBack(host: Host, facts: Facts, read: ShellRead, call: GitCall, said: readonly string[]): string | null {
  try {
    return ownLane(host, facts, read, call, said);
  } catch {
    return ""; // A read that failed proves nothing clean: the refusal stands.
  }
}

function ownLane(host: Host, facts: Facts, read: ShellRead, call: GitCall, said: readonly string[]): string | null {
  const at = call.at;
  if (at === null || !at.startsWith("/") || call.rest.some((w) => w.dynamic && /[;&|\n]/.test(w.text))) return "";
  const cmdText = facts.command ?? "";
  if (/--git-dir|--work-tree|--config-env|--namespace|--super-prefix|--exec-path|core\.worktree|core\.bare|\bGIT_(?:DIR|WORK_TREE|COMMON_DIR|INDEX_FILE)\b/i.test(cmdText)) return "";
  if (REDEFINES.test(cmdText) || hasHiddenResetMutation(cmdText)) return "";
  for (const cmd of read.commands) {
    if (Object.entries(cmd.assigns).some(([k, w]) => w.dynamic || NO_GIT_CONFIG[k] !== w.text)) return "";
  }
  // A user's ignore list hides files from the status read here; a clean told to skip that list removes them.
  if (call.verb === "clean" && /GIT_CONFIG_/.test(facts.command ?? "")) return "";
  if (call.verb === "clean" && said.some((t) => /^-[A-Za-z]*[xX]/.test(t))) return "";
  const tree = host.fact("git.worktree", at);
  if (!tree.linked) return "";
  const gitdir = host.fact("git.head", at).gitdir;
  const seat = host.fact("seat.chat_name");
  if (gitdir === null || typeof seat !== "string" || seat === "") return "";
  const common = rstripSlash(host.fact("git.common_dir", gitdir));
  if (basename(common) !== ".git") return "";
  const claims = host.fact("claims.state");
  if (claims.state === null) return "";
  const repo = basename(dirname(common));
  const state = claims.state, now = claims.now_mono;
  const holds = (lane: string): boolean => {
    const lease = state["worktree:" + repo + ":" + lane];
    if (lease === null || lease === undefined || typeof lease !== "object" || Array.isArray(lease)) return false;
    const row = lease as { readonly [key: string]: Json };
    return typeof row.holder === "string" && row.holder.toLowerCase() === seat.toLowerCase() &&
      typeof row.exp_mono === "number" && row.exp_mono > now;
  };
  const branch = tree.branch === null ? null : tree.branch.replace(/^refs\/heads\//, "").replace(/^lane\//, "");
  if (branch === "main" || branch === "master") return "";
  if (branch === null || !holds(branch)) {
    const lane = basename(at);
    if (/^[A-Za-z0-9._-]+$/.test(lane) && holds(lane)) {
      return "HEAD in your lane is on " + (branch === null ? "no branch" : "another branch") + ": `cd LANE && git switch lane/" + lane + "` first, then it passes as a line of its own.";
    }
    // A lane nobody holds by a live lease: say so, or the refusal names every cause but this one. A held one adds nothing.
    const lease = branch === null ? null : state["worktree:" + repo + ":" + branch] as { readonly [key: string]: Json } | null | undefined;
    const held = typeof lease === "object" && lease !== null && typeof lease.exp_mono === "number" && lease.exp_mono > now;
    return tree.branch !== null && /^(?:refs\/heads\/)?lane\/[A-Za-z0-9._-]+$/.test(tree.branch) && !held
      ? "You hold no claim on this lane: `fab work claim " + branch + "` first, then send this again as a line of its own."
      : "";
  }
  const clean = host.fact("git.clean_ff", { top: at, remote: "", branch: "" }).clean;
  if (clean === null) return "`git status` in your lane did not answer in time: send this again.";
  if (!clean) {
    return "`git status` in your lane is not empty, and this would wipe that work: `cd LANE && fab work stash push MSG` first, then it passes as a line of its own.";
  }
  return cleanPrefixForOwnLane(read) ? null
    : "Only the words before it keep it back (a pipe, or more than reads): send `cd LANE && git " + call.verb + " ...` as a line of its own.";
}

const NO_CWD_REASON =
  "file-write could not read working directory (cwd missing): retry with an explicit cwd or absolute path.";
interface FailClosed {
  readonly failClosed: string;
  readonly name: string;
}

/** `cwd or os.getcwd()`: uses `caller.cwd` when payload cwd is absent; fails closed if cwd cannot be read. */
function cwdOf(host: Host, cwd: string | null): string {
  if (cwd) return cwd;
  const got = host.fact("caller.cwd");
  if (typeof got === "string" && got.startsWith("/")) return got;
  if (passedOver(descriptor.id)) return "/"; // the owner let it pass: a whole path is still judged by its own name
  const out: FailClosed = { failClosed: NO_CWD_REASON, name: "file-write" };
  throw out;
}

/** Python's `str.lstrip("/")` and `str.rstrip("/")`. */
function lstripSlash(text: string): string {
  return text.replace(/^\/+/, "");
}
function rstripSlash(text: string): string {
  return text.replace(/\/+$/, "");
}

/** One write the guard could not name: [the friction row's branch, what the note says]. */
type Unsettled = readonly [string, string];

function undetermined(program: string, spelled: string): Unsettled {
  return ["undetermined", "the guard cannot name every path `" + program + "` writes from `" + spelled + "`"];
}

/** `file_write._unsettled`: one note line, and the `friction_record` effect of its count. */
function unsettledNote(host: Host, unsettled: readonly Unsettled[]): { readonly text: string; readonly effect: Effect } {
  const reason = String(host.fact("friction.bypass_prefix")) + "guard-unsettled." + descriptor.id;
  const session = host.fact("payload", "session_id");
  return {
    text: "[fleet argv-guard] NOTE: " + descriptor.id + " could not settle this call (" + unsettled.map((u) => u[1]).join("; ") +
      "); call allowed, an unsettled guard never refuses. Counted as " + reason + ".",
    effect: {
      op: "friction_record",
      args: { guard: "argv-guard", reason, session: typeof session === "string" ? session : null, facts: { branch: unsettled[0][0] } },
    },
  };
}

function unsupported(program: string, spelled: string): Verdict {
  return {
    kind: "refuse",
    reason: "The guard cannot model `" + program + "` with " + spelled + ": GNU refuses this combination, so name one destination " +
      "and one source.",
    name: descriptor.id,
  };
}

/** `file_write._SHORT_VALUE_OPTIONS` and `_LONG_VALUE_OPTIONS`. */
const SHORT_VALUE_OPTIONS = "Smtog";
const LONG_VALUE_OPTIONS: readonly string[] = ["--suffix", "--mode", "--owner", "--group", "--strip-program", "--target-directory"];

interface Operands {
  readonly operands: readonly Word[];
  readonly target: Word | null;
  readonly shorts: ReadonlySet<string>;
  readonly longs: ReadonlySet<string>;
}

/** `file_write._move_operands`: the operands, the `-t` destination and the flags of an `mv`/`cp`/`install`. */
function moveOperands(args: readonly Word[]): Operands {
  const operands: Word[] = [];
  const shorts: Set<string> = new Set();
  const longs: Set<string> = new Set();
  let target: Word | null = null;
  let i = 0;
  while (i < args.length) {
    const word = args[i];
    const text = word.text;
    if (text === "--") {
      operands.push(...args.slice(i + 1));
      break;
    }
    if (text.startsWith("--")) {
      const cut = text.indexOf("=");
      const name = cut < 0 ? text : text.slice(0, cut);
      const value = cut < 0 ? "" : text.slice(cut + 1);
      longs.add(name);
      if (name === "--target-directory") {
        if (value) {
          target = { text: value, dynamic: word.dynamic, glob: word.glob };
        } else if (i + 1 < args.length) {
          target = args[i + 1];
          i += 1;
        }
      } else if (LONG_VALUE_OPTIONS.includes(name) && !value) {
        i += 1;
      }
    } else if (text.startsWith("-") && text !== "-") {
      const cluster = [...text.slice(1)];
      for (let at = 0; at < cluster.length; at++) {
        const letter = cluster[at];
        shorts.add(letter);
        if (!SHORT_VALUE_OPTIONS.includes(letter) && letter !== "t") continue;
        const rest = cluster.slice(at + 1).join("");
        if (letter === "t") {
          if (rest) {
            target = { text: rest, dynamic: word.dynamic, glob: word.glob };
          } else if (i + 1 < args.length) {
            target = args[i + 1];
            i += 1;
          }
        } else if (!rest) {
          i += 1; // the value is the next word
        }
        break;
      }
    } else {
      operands.push(word);
    }
    i += 1;
  }
  return { operands, target, shorts, longs };
}

const SUBTREE_CAP = 20000;

/**
 * Basenames and path segments a walk must bring back. Null when a glob already covers `destination`, so every leaf
 * has to be judged. A 4100-file tree of ordinary names then returns nothing instead of one string per leaf, which
 * was the rest of the 50 ms wall.
 */
function walkKeep(host: Host, destination: string, cwd: string | null): { names: string[]; markers: string[] } | null {
  let home: string | null;
  if (CALL_MEMO !== null && CALL_MEMO.envHome !== undefined) home = CALL_MEMO.envHome;
  else {
    home = host.fact("env", "HOME");
    if (CALL_MEMO !== null) CALL_MEMO.envHome = home;
  }
  if (!home) return null;
  const base = cwdOf(host, cwd);
  const destJoined = rstripSlash(join(base, destination)) || "/";
  const destAbs = realpath(host, destJoined);
  // Every walked leaf lands inside `destAbs` (`join(destination, rel)`), so `destAbs` itself — not only
  // `dirname(destAbs)` — supplies parent segments for glob prefixes like `secrets/*.key`.
  const destParts = casefold(destAbs).split("/").filter((part) => part !== "");
  const names: string[] = [...INSTRUCTION_NAMES];
  const markers: string[] = [];
  let first: string | null = null;
  if (destination !== "~" && !destination.startsWith("~/")) {
    const root = repositoryRoot(host, dirname(destAbs)) ?? repositoryRoot(host, base) ?? realpath(host, base);
    const top = casefold(relpath(destAbs, root)).split("/")[0];
    // Every leaf under `staging/` must be size-checked and `captured`-checked by `stagingDump`.
    if (top === "staging") return null;
    // Only a truly missing destination (not a dangling symlink at `destJoined`) has no existing nested
    // checkout to change the root used by isProtected. A repository pattern like `.git/**` cannot match
    // `scratch/.git/objects/...` in that root. Keep the directory name, not every descendant as a
    // candidate for that pattern. Other patterns still apply.
    if (stat(host, destJoined, false).error === "ENOENT" && stat(host, destAbs, false).error === "ENOENT") {
      if (top && top !== ".") {
        first = top;
      }
    }
  }
  for (const shape of protectShapes(host, home)) {
    if (first !== null && shape.repoTree !== null && shape.repoTree !== first) {
      names.push(shape.repoTree);
      continue;
    }
    const missing = shape.prefix.filter((part) => !destParts.includes(part));
    if (shape.lastIsGlob && missing.length === 0) return null;
    if (!shape.lastIsGlob && shape.last !== "") names.push(shape.last);
    for (const part of missing) markers.push(part);
  }
  return { names, markers };
}

/** `file_write._subtree_writes`: every (destination leaf, source leaf, false) a recursive copy of `source` writes under
 *  `destination`, or null when the tree exceeds `SUBTREE_CAP` or cannot be walked cleanly. */
function subtreeWrites(
  host: Host,
  source: string,
  destination: string,
  cwd: string | null,
  follow: boolean,
): readonly Write[] | null {
  const root = join(cwdOf(host, cwd), source);
  if (!lexists(host, root)) return [];
  if (!isdir(host, root)) return [];
  const keep = walkKeep(host, destination, cwd);
  const walked = host.fact("path.walk", keep === null
    ? { path: root, follow, cap: SUBTREE_CAP }
    : { path: root, follow, cap: SUBTREE_CAP, names: keep.names, markers: keep.markers }) as { ok?: boolean; rels?: string[] };
  if (!walked || !walked.ok || !Array.isArray(walked.rels)) return null;
  const out: Write[] = [];
  for (const rel of walked.rels) {
    out.push([join(destination, rel), join(root, rel), false]);
  }
  return out;
}

/** `file_write._move_writes`: each (effective destination, its source, removal) of a `cp`/`install`/`mv`, or a refusal. */
function moveWrites(host: Host, program: string, args: readonly Word[], cwd: string | null, unsettled: Unsettled[]): readonly Write[] | Verdict {
  const { operands, target: into, shorts, longs } = moveOperands(args);
  const exact = shorts.has("T") || longs.has("--no-target-directory");
  if (exact && into !== null) return unsupported(program, "-t/--target-directory with -T/--no-target-directory");
  if (program === "install" && (shorts.has("d") || longs.has("--directory"))) {
    const made: Write[] = [];
    for (const w of operands) made.push([w.text, null, false]);
    return made;
  }
  let destination: Word;
  let sources: readonly Word[];
  if (into !== null) {
    destination = into;
    sources = operands;
  } else if (operands.length >= 2) {
    destination = operands[operands.length - 1];
    sources = operands.slice(0, -1);
  } else {
    return [];
  }
  if (destination.dynamic) {
    unsettled.push(undetermined(program, destination.text));
    return [];
  }
  if (exact && sources.length > 1) return unsupported(program, "more than one source and -T/--no-target-directory");
  if (exact && longs.has("--parents")) return unsupported(program, "--parents with -T/--no-target-directory");
  const directory =
    !exact && (into !== null || destination.text.endsWith("/") || isdir(host, join(cwdOf(host, cwd), destination.text)));
  const recursive =
    program === "mv" || shorts.has("r") || shorts.has("R") || shorts.has("a") || longs.has("--recursive") ||
    longs.has("--archive");
  const parents = longs.has("--parents");
  const writes: Write[] = [];
  for (const source of sources) {
    let path: string;
    if (directory) {
      if (source.dynamic || source.glob) {
        unsettled.push(undetermined(program, source.text));
        continue;
      }
      const name = parents ? lstripSlash(source.text) : basename(rstripSlash(source.text));
      path = join(destination.text, name);
      if (recursive && isdir(host, join(cwdOf(host, cwd), source.text)) && isdir(host, join(cwdOf(host, cwd), path))) {
        path = join(path, basename(rstripSlash(source.text)));
      }
    } else {
      path = destination.text;
    }
    writes.push([path, source.text, false]);
    if (program === "mv") writes.push([source.text, null, true]);
    if (recursive && !source.dynamic && !source.glob) {
      const subtree = subtreeWrites(host, source.text, path, cwd, shorts.has("L") || longs.has("--dereference"));
      if (subtree === null) {
        unsettled.push(undetermined(program, source.text));
        continue;
      }
      if (program === "mv" && isdir(host, join(cwdOf(host, cwd), source.text))) {
        const destJoined = rstripSlash(join(cwdOf(host, cwd), path)) || "/";
        if (stat(host, destJoined, false).kind === "symlink" && (exact || !isdir(host, destJoined))) {
          writes.push([path, null, false, true]);
        }
      }
      writes.push(...subtree);
    }
  }
  return writes;
}

/** `file_write.stale_git_lock(path, cwd)`: null where the path is no stale-lock candidate (the ordinary protected-write
 *  refusal is the right one: not a `*.lock` in a repository's `.git/`, not a regular 0-byte file, or touched within
 *  `judge.stale_git_lock_min_age_s`), "" for a stale lock nothing holds (the removal passes), else why it may still be
 *  held (`git.lock_held`, Python's `_unheld`: the process table, each process's open files and each git's git dir). */
function staleGitLock(host: Host, path: string, cwd: string | null): string | null {
  if (!path.endsWith(".lock")) return null;
  const joined = join(cwdOf(host, cwd), path);
  const absolute = join(realpath(host, dirname(joined)), basename(joined));
  const root = repositoryRoot(host, dirname(absolute));
  const gitdir = root ? join(root, ".git") : null;
  if (!gitdir || !isdir(host, gitdir) || !absolute.startsWith(gitdir + "/")) return null;
  const held = stat(host, absolute, false);
  if (!held.exists) return null;
  if (held.kind !== "file" || held.size) return null;
  const now = host.fact("clock.time");
  const minAge = STALE_GIT_LOCK_MIN_AGE_S;
  if (held.mtime_ns === null || now - held.mtime_ns / 1e9 < minAge) return null;
  return host.fact("git.lock_held", absolute, gitdir);
}

type DiskTarget = { readonly text: string; readonly dynamic: boolean; readonly glob: boolean };

/** `file_write._disk_write(command, cwd)`: a disk program aimed at a device the host's mounted filesystems or swap stand
 *  on refuses, and so does one whose device the guard cannot name; an image file or an unmounted disk is null. The mount
 *  table (`disk.held`, Python's `_mounted_devices`) is read first, before any target, as Python reads it. */
function diskWrite(host: Host, command: ShellRead["commands"][number], cwd: string | null): Verdict | null {
  const program = command.program;
  if (!(DISK_PROGRAMS.includes(program) || program.startsWith("mkfs."))) return null;
  const held = host.fact("disk.held");
  const words = command.args.map((w) => w.text);
  const operands = command.args.filter((w) => !w.text.startsWith("-"));
  let targets: readonly DiskTarget[];
  if (program === "dd") {
    targets = command.args.filter((w) => w.text.startsWith("of=")).map((w) => ({ text: w.text.slice(3), dynamic: w.dynamic, glob: w.glob }));
  } else if (program === "wipefs" && !words.some((w) => w === "--all" || w === "--offset" || w.startsWith("--offset=") ||
      (w.startsWith("-") && !w.startsWith("--") && (w.slice(1).includes("a") || w.slice(1).includes("o"))))) {
    return null; // without -a/-o, wipefs lists the signatures it finds
  } else if (PARTITIONERS.includes(program) && words.some((w) => PARTITION_READS.includes(w))) {
    return null;
  } else if (program === "parted" && (words.some((w) => w === "-l" || w === "--list") ||
      (operands.length > 1 && operands.slice(1).every((w) => PARTED_READS.includes(w.text))))) {
    return null; // `parted DEVICE print`: a script of reads
  } else {
    targets = operands;
  }
  for (const target of targets) {
    if (target.dynamic || target.glob) {
      // A raw disk program is a known-dangerous command: one whose device the guard cannot read stays refused.
      const unnamed = stands({
        kind: "refuse",
        reason: "The guard cannot name every path `" + program + "` writes from `" + target.text + "`: spell the " +
          "destination and each source out, or copy one file at a time.",
        name: "unread-disk",
      });
      if (unnamed !== null) return unnamed;
      continue;
    }
    const device = realpath(host, join(cwd ? cwd : "/", target.text));
    if (!device.startsWith("/dev/")) continue; // an image file, or a regular file: no disk of the host's
    if (held === null) {
      const unread = stands({
        kind: "refuse",
        reason: "Destructive disk write: " + program + " cannot be checked against the hub's mounted disks (the mount " +
          "table or a mounted device's /sys entry is unreadable), so it is refused; the hub's recovery is its owner's. " +
          "Ask the operator to make this change.",
        name: "unread-disk",
      });
      if (unread !== null) return unread;
      continue;
    }
    if (held.includes(device)) {
      const mounted = stands({
        kind: "refuse",
        reason: "Destructive disk write: " + program + " onto " + target.text + ", which holds a mounted filesystem or " +
          "swap of the hub (its root among them). No setting opens it: the hub's recovery is its owner's. Ask the " +
          "operator to make this change.",
        name: KEPT,
      });
      if (mounted !== null) return mounted;
      continue;
    }
  }
  return null;
}

/** A command's here document, or its text when `echo` spells it: what `shell_write` passes as `content`. */
type Content = { readonly heredoc: string } | string | null;

/** `file_write.staging_dump(path, cwd, content=, append=, size=)`, both entry points. `cutEdits`: see `instructionGrowth`. */
function stagingDump(
  host: Host,
  path: string,
  cwd: string | null,
  content: Content,
  given: number | null,
  append: boolean,
  cutEdits: number | null,
): Verdict | null {
  const at = cwdOf(host, cwd);
  const scope = repositoryRoot(host, at) ?? realpath(host, at);
  const absolute = realpath(host, join(at, path));
  const root = repositoryRoot(host, dirname(absolute)) ?? scope;
  const relative = relpath(absolute, root);
  const parts = casefold(relative).split("/");
  if (parts[0] !== "staging") return null;
  if (root === scope) {
    const grants = words(setting(host, "judge.staging_write_overrides"), "judge.staging_write_overrides");
    if (grants.some((grant) => fnmatch(relative, grant))) return null;
  }
  const sized = getsize(host, absolute);
  const held = typeof sized === "number" ? sized : sized === "missing" ? 0 : null;
  let size: number | null;
  if (content === null) {
    size = given;
  } else if (typeof content === "string") {
    size = utf8Length(content);
  } else {
    // Python's `content.encode` on the here document's (text, quoted) tuple raises AttributeError: the rung raises.
    throw new TypeError("staging_dump: a here document's content is a tuple, which has no encode");
  }
  if (append && size !== null) size = held === null ? null : held + size;
  if (size === null) size = held;
  if (parts.slice(1, -1).includes("captured") || (size !== null && size > STAGING_MAX)) {
    const dump = stands({ kind: "refuse", reason: STAGING_REFUSAL, name: "staging-dump" });
    if (dump !== null) return dump;
  }
  return cutEdits === null ? null : uncounted(path, cutEdits, "the size of");
}

/** `file_write._operand(args, value_options)`: the first word that is no flag and no flag's value. */
function operand(args: readonly Word[], valueOptions: readonly string[]): string | null {
  let skip = false;
  for (const word of args) {
    const text = word.text;
    if (skip) skip = false;
    else if (valueOptions.includes(text)) skip = true;
    else if (!text.startsWith("-")) return text;
  }
  return null;
}

/** Python's `str.partition("=")[0]`. */
function beforeEquals(text: string): string {
  const at = text.indexOf("=");
  return at < 0 ? text : text.slice(0, at);
}

/** `file_write._system_write(command)`: how a hub command writes the system configuration without naming a file. */
function systemWrite(program: string, args: readonly Word[]): string | null {
  const words = args.map((w) => w.text);
  if (program === "systemctl") {
    const verb = operand(args, SYSTEMCTL_VALUE_OPTIONS);
    if (verb !== null && SYSTEMCTL_WRITES.includes(verb) && !words.includes("--user")) return "systemctl " + verb;
  } else if (APT_PROGRAMS.includes(program)) {
    const verb = operand(args, APT_VALUE_OPTIONS);
    if (verb !== null && APT_WRITES.includes(verb)) return program + " " + verb;
  } else if (program === "dpkg") {
    const said = words.filter((w) => DPKG_WRITES.includes(w) || DPKG_WRITES.includes(beforeEquals(w)));
    if (said.length > 0) return "dpkg " + said[0];
  } else if (program === "add-apt-repository" || program === "apt-add-repository") {
    if (!words.some((w) => w === "-h" || w === "--help" || w === "-L" || w === "--list")) return program;
  } else if (program === "sysctl") {
    if (words.some((w) => SYSCTL_WRITES.includes(w) || beforeEquals(w) === "--load" || (!w.startsWith("-") && w.includes("=")))) {
      return "sysctl";
    }
  }
  return null;
}

/** `file_write._system_root(path, cwd)`: the removal of a system root, or of every name in one (`/etc/*`). */
function systemRoot(host: Host, path: string, cwd: string | null): boolean {
  let resolved = normpath(join(cwd ? cwd : "/", path));
  if (basename(resolved) === "*" || basename(resolved) === ".*") resolved = dirname(resolved);
  return SYSTEM_ROOTS.includes(resolved) || SYSTEM_ROOTS.includes(realpath(host, resolved));
}

/** Parse GNU `sed` in-place mode (`-i*`, `--in-place*`, bundled `-Ei`/`-ri`/`-ni` before `--`, skipping `-e`/`-f`/`-l`
 *  values) and return all file operands written in place. */
function sedInPlace(args: readonly Word[]): { readonly inPlace: boolean; readonly files: readonly string[] } {
  let inPlace = false;
  let hasScript = false;
  const operands: string[] = [];
  let i = 0;
  while (i < args.length) {
    const text = args[i].text;
    if (text === "--") {
      for (let j = i + 1; j < args.length; j += 1) operands.push(args[j].text);
      break;
    }
    if (text.startsWith("--")) {
      const name = beforeEquals(text);
      const hasEq = text.includes("=");
      if (longPrefix(text, "--in-place", 4)) {
        inPlace = true;
      } else if (name === "--expression" || name === "--file") {
        hasScript = true;
        if (!hasEq) i += 1;
      } else if (name === "--line-length") {
        if (!hasEq) i += 1;
      }
    } else if (text.startsWith("-") && text.length > 1) {
      const cluster = text.slice(1);
      for (let idx = 0; idx < cluster.length; idx += 1) {
        const ch = cluster[idx];
        if (ch === "e" || ch === "f") {
          hasScript = true;
          if (idx === cluster.length - 1) i += 1;
          break;
        }
        if (ch === "l") {
          if (idx === cluster.length - 1) i += 1;
          break;
        }
        if (ch === "i") {
          inPlace = true;
          break;
        }
      }
    } else {
      operands.push(text);
    }
    i += 1;
  }
  if (!inPlace) return { inPlace: false, files: [] };
  return { inPlace: true, files: hasScript ? operands : operands.slice(1) };
}

/** The interpreters whose `-c`/`-e` text, or here-document, the rule reads directly for literal write targets
 *  (`fleetd-infra`'s `INTERPRETERS` list). A shell's own `-c` text is already read as the commands it runs. */
const INTERPRETERS: readonly string[] = ["python", "python3", "python3.12", "python3.13", "python3.14", "perl", "ruby", "node"];
/** Python interpreter names whose scripts can be scanned by `shell.python` (`py_spawns.rs`). */
const PYTHON_INTERPRETERS: readonly string[] = ["python", "python3", "python3.12", "python3.13", "python3.14"];
/** Fast ASCII pre-filter matching `py_spawns.rs`: only bodies naming `os`/`subprocess` (or non-ASCII) call `shell.python`. */
const PYTHON_SPAWN_HINT = /\b(?:os|subprocess)\b|[^\x00-\x7f]/;

/** The program texts THIS command runs: its own `-c`/`-e` argument (bound to this command's `cwd`) and its own
 *  here-document. Reading from `command` rather than call-wide `read.scripts` keeps scripts bound to their own `cwd`. */
function commandScripts(command: ShellCommand): readonly string[] {
  const out: string[] = [];
  if (!INTERPRETERS.includes(command.program)) return out;
  for (let k = 0; k + 1 < command.args.length; k += 1) {
    const flag = command.args[k].text;
    if (flag === "-c" || flag === "-e") {
      out.push(command.args[k + 1].text);
      break;
    }
  }
  if (command.stdin_body) out.push(command.stdin_body[0]);
  return out;
}

/** One recognised `name = <literal path>` statement of a script. `sure` means it runs on every pass through the
 *  script's straight-line top level, so it replaces whatever `name` held before it. */
interface ScriptBinding {
  readonly at: number;
  readonly paths: readonly string[];
  readonly sure: boolean;
}

/** Resolves a script identifier to the literal path(s) it can hold at a given offset. */
interface ScriptBindings {
  resolve(name: string, at: number): readonly string[];
}

/** Tokens that open a conditional, looping, deferred or otherwise non-straight-line block on the same line. */
const SCRIPT_BLOCK = /:|\b(?:if|else|elif|for|while|do|until|unless|try|except|catch|finally|with|switch|case|when|def|function|lambda|class)\b|=>/;
/** A previous line that opens a braceless / colon block for the line after it. */
const SCRIPT_BLOCK_OPENER = /(?::|\belse|\bdo|\btry|\bfinally)$|\b(?:if|for|while|switch|catch)\b.*\)$/;

/** The script with string bodies and comments blanked (same offsets, newlines kept), the bracket depth before each
 *  offset, and whether quoting and brackets balanced (when they do not, nesting cannot be trusted). */
function maskScript(text: string): { masked: string; depth: number[]; sound: boolean } {
  const masked = text.split("");
  const depth: number[] = new Array(text.length + 1).fill(0);
  const blank = (from: number, to: number): void => {
    for (let k = from; k < to; k += 1) if (masked[k] !== "\n") masked[k] = " ";
  };
  let level = 0;
  let sound = true;
  let i = 0;
  while (i < text.length) {
    depth[i] = level;
    const ch = text[i];
    const triple = text.slice(i, i + 3);
    if (ch === "#" || (ch === "/" && text[i + 1] === "/")) {
      const end = text.indexOf("\n", i);
      const stop = end < 0 ? text.length : end;
      blank(i, stop);
      i = stop;
    } else if (ch === "'" || ch === '"' || ch === "`") {
      const quote = triple === ch.repeat(3) ? triple : ch;
      let j = i + quote.length;
      while (j < text.length && !text.startsWith(quote, j)) j += text[j] === "\\" ? 2 : 1;
      if (j >= text.length) {
        sound = false;
        blank(i + quote.length, text.length);
        i = text.length;
      } else {
        blank(i + quote.length, j);
        i = j + quote.length;
      }
    } else {
      if ("([{".includes(ch)) level += 1;
      if (")]}".includes(ch)) level -= 1;
      if (level < 0) {
        sound = false;
        level = 0;
      }
      i += 1;
    }
  }
  depth[text.length] = level;
  return { masked: masked.join(""), depth, sound: sound && level === 0 };
}

/*
 *  Order matters: a later unconditional top-level assignment replaces the earlier ones for the statements after it
 *  (`p="src/a.txt"; data=open(p).read(); p="notes.txt"; open(p,"w")` writes only `notes.txt`). Everything that is not
 *  provably straight-line (inside an `if`/`else`/loop/`try`/function body, a one-line `if c: p=...`, a `x if c else y`
 *  or `p = ... if c` form, or a script whose quoting or brackets do not balance) keeps every possible binding, and a
 *  conditional binding is never dropped by a later rebind, since a function body may run after it. 
*/
function scriptBindings(text: string): ScriptBindings {
  const { masked, depth, sound } = maskScript(text);
  const bindings: Map<string, ScriptBinding[]> = new Map();
  const base = /(?:^|\n)([ \t]*)\S/.exec(masked)?.[1].length ?? 0;
  const nested = (at: number): boolean => {
    const start = at === 0 ? 0 : masked.lastIndexOf("\n", at - 1) + 1;
    const line = masked.slice(start);
    const before = masked.slice(0, start).trimEnd();
    const previous = before.slice(before.lastIndexOf("\n") + 1).trim();
    return (
      depth[at] > 0 ||
      (/^[ \t]*/.exec(line)?.[0].length ?? 0) > base ||
      SCRIPT_BLOCK_OPENER.test(previous) ||
      SCRIPT_BLOCK.test(masked.slice(start, Math.max(start, at)))
    );
  };
  const every = (name: string): readonly string[] => [...new Set((bindings.get(name) ?? []).flatMap((held) => held.paths))];
  const resolve = (name: string, at: number): readonly string[] => {
    if (!sound || nested(at)) return every(name);
    const held = bindings.get(name) ?? [];
    const last = held.filter((one) => one.sure && one.at < at).pop();
    return [...new Set([...held.filter((one) => !one.sure), ...(last ? [last] : [])].flatMap((one) => one.paths))];
  };
  const statements: { at: number; end: number; anchor: string; name: string; value: (at: number) => readonly string[] }[] = [];
  const LEAD = String.raw`(^|[\n;:{})]|\belse\b)\s*(?:(?:const|let|var|my)\s+)?([A-Za-z_]\w*)\s*=\s*`;
  const collect = (re: RegExp, value: (m: RegExpMatchArray) => (at: number) => readonly string[]): void => {
    for (const m of text.matchAll(re)) {
      const from = (m.index ?? 0) + m[1].length;
      const first = from + Math.max(0, text.slice(from).search(/\S/));
      if (masked[first] === " ") continue;
      // `)`, `:` or `else` followed by a line break starts a new line, not a same-line branch.
      const lines = text.slice(from, first).lastIndexOf("\n");
      statements.push({
        at: lines < 0 ? from : from + lines + 1,
        end: (m.index ?? 0) + m[0].length,
        anchor: lines < 0 ? m[1] : "\n",
        name: m[2],
        value: value(m),
      });
    }
  };
  collect(
    new RegExp(LEAD + String.raw`(?:(?:pathlib\.)?Path\(\s*)?r?(['"` + "`" + String.raw`])([^'"` + "`" + String.raw`\n]+)\3(?:\s*\))?(?:\s*\/\s*r?(['"` + "`" + String.raw`])([^'"` + "`" + String.raw`\n]+)\5)?`, "g"),
    (m) => () => [m[6] ? join(m[4], m[6]) : m[4]],
  );
  collect(
    new RegExp(LEAD + String.raw`os\.path\.join\(\s*r?(['"` + "`" + String.raw`])([^'"` + "`" + String.raw`\n]+)\3\s*,\s*r?(['"` + "`" + String.raw`])([^'"` + "`" + String.raw`\n]+)\5\s*\)`, "g"),
    (m) => () => [join(m[4], m[6])],
  );
  collect(
    new RegExp(LEAD + String.raw`(?:(?:pathlib\.)?Path\(\s*)?([A-Za-z_]\w*)(?:\s*\))?\s*\/\s*r?(['"` + "`" + String.raw`])([^'"` + "`" + String.raw`\n]+)\4`, "g"),
    (m) => (at) => resolve(m[3], at).map((root) => join(root, m[5])),
  );
  statements.sort((x, y) => x.at - y.at);
  for (const one of statements) {
    const paths = one.value(one.at).filter((path) => path);
    if (!one.name || paths.length === 0) continue;
    const sure =
      sound &&
      ["", "\n", ";", "}"].includes(one.anchor) &&
      !nested(one.at) &&
      /^[ \t]*(?:[;\n}]|$)/.test(masked.slice(one.end));
    const held = bindings.get(one.name);
    const binding: ScriptBinding = { at: one.at, paths, sure };
    if (held) held.push(binding);
    else bindings.set(one.name, [binding]);
  }
  return { resolve };
}

/** Resolve either a quoted literal or a bound script identifier, as used at offset `at`, into its target path(s). */
function resolveScriptArg(lit: string | undefined, ident: string | undefined, bindings: ScriptBindings, at: number): readonly string[] {
  if (lit) return [lit];
  if (ident) return bindings.resolve(ident, at);
  return [];
}

/** Every path a program text names as a literal or bound-variable write target, paired with whether the construct
 *  removes it: `open(p, "w"|"a"|"x"|"r+"|mode=...)`, `Path(p).write_text|write_bytes|touch|open|unlink`,
 *  `p.write_text|write_bytes|touch|open|unlink`, `shutil.copy*|move`, `os.replace|rename|remove|unlink`,
 *  `p.write(...)`, and Node's `fs` write/copy/rename/unlink calls. Shell redirects inside Python `os.system`/`subprocess`
 *  calls are decoded via `shell.python` (`py_spawns.rs`), never by scanning raw source for `>`/`>>` operators. */
const PROGRAM_WRITES: readonly (readonly [RegExp, boolean])[] = [
  [/\bopen\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*,\s*(?:mode\s*=\s*)?(?:'[^'\n]*(?:[wax]|\+)|"[^"\n]*(?:[wax]|\+))/g, false],
  [/\b(?:pathlib\.)?Path\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*\)\.(?:write_text|write_bytes|touch)\s*\(/g, false],
  [/\b(?:pathlib\.)?Path\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*\)\.open\(\s*(?:mode\s*=\s*)?(?:'[^'\n]*(?:[wax]|\+)|"[^"\n]*(?:[wax]|\+))/g, false],
  [/\b(?:pathlib\.)?Path\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*\)\.unlink\s*\(/g, true],
  [/\b()()([A-Za-z_]\w*)\.(?:write_text|write_bytes|touch)\s*\(/g, false],
  [/\b()()([A-Za-z_]\w*)\.open\(\s*(?:mode\s*=\s*)?(?:'[^'\n]*(?:[wax]|\+)|"[^"\n]*(?:[wax]|\+))/g, false],
  [/\b()()([A-Za-z_]\w*)\.unlink\s*\(/g, true],
  [/(['"`])([^'"`]+)\1\s*\.\s*write\(/g, false],
  [/\b(?:os\.(?:remove|unlink)|(?:unlinkSync|unlink|rmSync|rm))\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))/g, true],
  [/\b(?:writeFileSync|writeFile|appendFileSync|appendFile|createWriteStream|truncateSync|truncate)\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))/g, false],
];

/** Two-argument copy/move/rename calls: `[re, removesSource]`. Both args may be literals or bound identifiers. */
const PROGRAM_TWO_ARG_WRITES: readonly (readonly [RegExp, boolean])[] = [
  [/\bshutil\.(?:copy|copy2|copyfile|copytree)\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*,\s*(?:r?(['"`])([^'"`]+)\4|([A-Za-z_]\w*))/g, false],
  [/\b(?:shutil\.move|os\.(?:replace|rename)|renameSync|rename)\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*,\s*(?:r?(['"`])([^'"`]+)\4|([A-Za-z_]\w*))/g, true],
  [/\b(?:copyFileSync|copyFile)\(\s*(?:r?(['"`])([^'"`]+)\1|([A-Za-z_]\w*))\s*,\s*(?:r?(['"`])([^'"`]+)\4|([A-Za-z_]\w*))/g, false],
];

function programTextWrites(text: string): readonly (readonly [string, boolean])[] {
  const out: [string, boolean][] = [];
  const bindings = scriptBindings(text);
  for (const [writes, removal] of PROGRAM_WRITES) {
    for (const m of text.matchAll(writes)) {
      for (const path of resolveScriptArg(m[2], m[3], bindings, m.index ?? 0)) out.push([path, removal]);
    }
  }
  for (const [writes, removesSource] of PROGRAM_TWO_ARG_WRITES) {
    for (const m of text.matchAll(writes)) {
      for (const dst of resolveScriptArg(m[5], m[6], bindings, m.index ?? 0)) out.push([dst, false]);
      if (removesSource) {
        for (const src of resolveScriptArg(m[2], m[3], bindings, m.index ?? 0)) out.push([src, true]);
      }
    }
  }
  return out;
}

/** In-place file operands of `perl -i` / `ruby -i` (`perl -pi -e 's/a/b/' file`). Empty when `-i` is absent. */
function perlRubyInPlace(program: string, args: readonly Word[]): readonly string[] {
  if (program !== "perl" && program !== "ruby") return [];
  let inPlace = false;
  let hasInline = false;
  const operands: string[] = [];
  const valued = program === "perl" ? "eEIMmC" : "eIrC";
  for (let i = 0; i < args.length; i += 1) {
    const text = args[i].text;
    if (text === "--") {
      for (let j = i + 1; j < args.length; j += 1) operands.push(args[j].text);
      break;
    }
    if (text.startsWith("-") && !text.startsWith("--") && text.length > 1) {
      const cluster = text.slice(1);
      for (let idx = 0; idx < cluster.length; idx += 1) {
        const ch = cluster[idx];
        if (ch === "i") {
          inPlace = true;
          break;
        }
        if (valued.includes(ch)) {
          if (ch === "e" || ch === "E") hasInline = true;
          if (idx === cluster.length - 1) i += 1;
          break;
        }
      }
    } else if (!text.startsWith("-")) {
      operands.push(text);
    }
  }
  if (!inPlace) return [];
  return hasInline ? operands : operands.slice(1);
}

/** `git apply` options that only look at the patch (`shared_checkout.ts` APPLY_READS / APPLY_VALUED). */
const APPLY_READS: readonly string[] = ["--check", "--stat", "--numstat", "--summary"];
const APPLY_VALUED: readonly string[] = ["--exclude", "--include", "--directory", "--whitespace", "--build-fake-ancestor"];

/** Strip `count` leading path components from a unified-diff header path (`null` strips to basename, as bare `patch`). */
function stripPatchPath(raw: string, strip: number | null): string | null {
  let clean = raw.split("\t")[0].trim();
  if (!clean || clean === "/dev/null") return null;
  if (clean.startsWith("\"") && clean.endsWith("\"") && clean.length >= 2) {
    clean = clean.slice(1, -1).replace(/\\"/g, "\"").replace(/\\\\/g, "\\");
  }
  if (clean === "/dev/null") return null;
  if (strip === null) return basename(clean);
  if (strip === 0) return clean;
  const parts = clean.split("/").filter((s) => s !== "");
  return parts.length > strip ? parts.slice(strip).join("/") : null;
}

/** Target paths named by a unified or git diff patch, relative to the apply directory. */
function patchTargets(text: string, strip: number | null, directory: string): readonly string[] {
  const out: string[] = [];
  const add = (path: string | null): void => {
    if (!path) return;
    const full = directory ? join(directory, path) : path;
    if (!out.includes(full)) out.push(full);
  };
  for (const rawLine of text.split("\n")) {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
    if (line.startsWith("--- ")) {
      add(stripPatchPath(line.slice(4), strip));
    } else if (line.startsWith("+++ ")) {
      add(stripPatchPath(line.slice(4), strip));
    } else if (line.startsWith("rename from ")) {
      add(line.slice("rename from ".length).trim() || null);
    } else if (line.startsWith("rename to ")) {
      add(line.slice("rename to ".length).trim() || null);
    } else if (line.startsWith("copy to ")) {
      add(line.slice("copy to ".length).trim() || null);
    } else if (line.startsWith("diff --git ")) {
      const m = /^diff --git (?:"([^"]+)"|(\S+)) (?:"([^"]+)"|(\S+))/.exec(line);
      if (m) {
        add(stripPatchPath(m[1] ?? m[2] ?? "", strip));
        add(stripPatchPath(m[3] ?? m[4] ?? "", strip));
      }
    }
  }
  return out;
}

/** The folder the text made itself and `w` spells (`ShellCommand.made_dirs`), where `mktemp` could make it and it is in no
 *  shared checkout; else null. */
function madeDir(host: Host, command: ShellCommand, w: Word): string | null {
  const made = command.made_dirs?.[w.text];
  if (made === undefined) return null;
  const parent = host.fact("path.stat", { path: made[1], follow: true });
  if (!parent.exists || parent.kind !== "dir") return null;
  const at = realpath(host, made[0]);
  const rail = String(host.fact("setting", "judge.rail_profile") ?? "");
  const top = host.fact("shared.top", { path: existingDir(host, at) ?? "/", rail_profile: rail });
  return top !== null && (at === top || at.startsWith(top + "/")) ? null : made[0]; // in the shared checkout: as unknown
}

/** Paths written by a `git apply` command, resolved to absolute paths. Returns empty for read-only forms
 *  (`--check`, `--stat`, `--numstat`, `--summary`, `--help`), target paths when patch text is readable, or the
 *  apply directory itself when the patch arrives over a pipe or cannot be read. */
function gitApplyTargets(host: Host, command: ShellCommand, cwd: string | null): readonly string[] {
  if (command.program !== "git") return [];
  const ownUnknown = command.cwd === null && command.cwd_unsettled === true && command.cwd_unknown_cd === undefined;
  const base = ownUnknown ? null : cwdOf(host, cwd);
  let applyDir = base ?? "";
  let ownDir = false; // true when applyDir was set by this command's own -C/--work-tree with an absolute path
  let i = 0;
  const args = command.args;
  let verb: string | null = null;
  while (i < args.length) {
    const w = args[i];
    const t = w.text;
    if (t === "-C") {
      const next = i + 1 < args.length ? args[i + 1].dynamic ? madeDir(host, command, args[i + 1]) : args[i + 1].text : null;
      if (next !== null) {
        if (next.startsWith("/")) { applyDir = next; ownDir = true; }
        else if (base !== null) applyDir = join(applyDir, next);
      }
      i += 2;
    } else if (t.startsWith("-C") && t.length > 2) {
      if (!w.dynamic) {
        const dir = t.slice(2);
        if (dir.startsWith("/")) { applyDir = dir; ownDir = true; }
        else if (base !== null) applyDir = join(applyDir, dir);
      }
      i += 1;
    } else if (t === "--work-tree") {
      if (i + 1 < args.length && !args[i + 1].dynamic) {
        const next = args[i + 1].text;
        if (next.startsWith("/")) { applyDir = next; ownDir = true; }
        else if (base !== null) applyDir = join(base, next);
      }
      i += 2;
    } else if (t.startsWith("--work-tree=")) {
      if (!w.dynamic) {
        const dir = t.slice("--work-tree=".length);
        if (dir.startsWith("/")) { applyDir = dir; ownDir = true; }
        else if (base !== null) applyDir = join(base, dir);
      }
      i += 1;
    } else if (t === "-c" || t === "--git-dir" || t === "--namespace" || t === "--super-prefix" ||
        t === "--exec-path" || t === "--config-env" || t === "--attr-source") {
      i += 2;
    } else if (t.startsWith("-")) {
      i += 1;
    } else {
      verb = t;
      i += 1;
      break;
    }
  }
  if (verb !== "apply") return [];
  const rest = args.slice(i);
  if (rest.some((w) => w.text === "-h" || w.text === "--help")) return [];
  let readsOnly = false;
  let forcesApply = false;
  let strip = 1;
  let directory = "";
  const files: Word[] = [];
  let afterSep = false;
  for (let k = 0; k < rest.length; k += 1) {
    const w = rest[k];
    const t = w.text;
    if (afterSep) {
      files.push(w);
      continue;
    }
    if (t === "--") {
      afterSep = true;
      continue;
    }
    if (t === "--apply") {
      forcesApply = true;
    } else if (APPLY_READS.includes(t)) {
      readsOnly = true;
    } else if (t === "--directory" && k + 1 < rest.length) {
      directory = rest[k + 1].text;
      k += 1;
    } else if (t.startsWith("--directory=")) {
      directory = t.slice("--directory=".length);
    } else if (APPLY_VALUED.includes(t)) {
      k += 1;
    } else if (t.startsWith("-p")) {
      const val = t.length > 2 ? t.slice(2) : (k + 1 < rest.length ? rest[++k].text : "");
      const parsed = Number.parseInt(val, 10);
      if (Number.isFinite(parsed) && parsed >= 0) strip = parsed;
    } else if (t === "-C") {
      k += 1;
    } else if (!t.startsWith("-")) {
      files.push(w);
    }
  }
  if (readsOnly && !forcesApply) return [];
  // When the folder is unknown and this command named no absolute folder of its own, name no target.
  if (ownUnknown && !ownDir) return [];
  const fallback = [realpath(host, directory ? join(applyDir, directory) : applyDir)];
  const texts: string[] = [];
  if (files.length > 0) {
    for (const file of files) {
      if (file.text === "-" || file.dynamic || file.glob) return fallback;
      const body = readText(host, join(applyDir, file.text));
      if (body === null) return fallback;
      texts.push(body);
    }
  } else {
    const inputRedir = command.redirects.find(([op]) => op === "<");
    if (inputRedir) {
      const target = inputRedir[1];
      if (target.dynamic || target.glob) return fallback;
      const body = readText(host, join(base ?? "", target.text));
      if (body === null) return fallback;
      texts.push(body);
    } else if (command.stdin_body) {
      texts.push(command.stdin_body[0]);
    } else {
      return fallback;
    }
  }
  const out: string[] = [];
  for (const text of texts) {
    for (const rel of patchTargets(text, strip, directory)) {
      out.push(realpath(host, join(applyDir, rel)));
    }
  }
  return out.length > 0 ? out : fallback;
}

/** Paths written by GNU `patch`, resolved to absolute paths. Empty for `--dry-run`/`--help`/`--version`. */
function patchCommandTargets(host: Host, command: ShellCommand, cwd: string | null): readonly string[] {
  if (command.program !== "patch") return [];
  const base = cwdOf(host, cwd);
  let patchDir = base;
  let strip: number | null = null;
  let inputFile: Word | null = null;
  let outputFile: Word | null = null;
  const operands: Word[] = [];
  let afterSep = false;
  for (let i = 0; i < command.args.length; i += 1) {
    const w = command.args[i];
    const t = w.text;
    if (afterSep) {
      operands.push(w);
      continue;
    }
    if (t === "--") {
      afterSep = true;
      continue;
    }
    if (t === "--dry-run" || t === "-h" || t === "--help" || t === "-v" || t === "--version") return [];
    if (t === "-d" || t === "--directory") {
      if (i + 1 < command.args.length && !command.args[i + 1].dynamic) patchDir = join(patchDir, command.args[i + 1].text);
      i += 1;
    } else if (t.startsWith("--directory=")) {
      if (!w.dynamic) patchDir = join(patchDir, t.slice("--directory=".length));
    } else if (t === "-i" || t === "--input") {
      if (i + 1 < command.args.length) inputFile = command.args[i + 1];
      i += 1;
    } else if (t.startsWith("--input=")) {
      inputFile = { text: t.slice("--input=".length), dynamic: w.dynamic, glob: w.glob };
    } else if (t === "-o" || t === "--output") {
      if (i + 1 < command.args.length) outputFile = command.args[i + 1];
      i += 1;
    } else if (t.startsWith("--output=")) {
      outputFile = { text: t.slice("--output=".length), dynamic: w.dynamic, glob: w.glob };
    } else if (t === "-p" || t === "--strip") {
      const val = i + 1 < command.args.length ? command.args[++i].text : "";
      const parsed = Number.parseInt(val, 10);
      if (Number.isFinite(parsed) && parsed >= 0) strip = parsed;
    } else if (t.startsWith("-p") && t.length > 2) {
      const parsed = Number.parseInt(t.slice(2), 10);
      if (Number.isFinite(parsed) && parsed >= 0) strip = parsed;
    } else if (t.startsWith("--strip=")) {
      const parsed = Number.parseInt(t.slice("--strip=".length), 10);
      if (Number.isFinite(parsed) && parsed >= 0) strip = parsed;
    } else if (t === "-F" || t === "-r" || t === "-b" || t === "-B" || t === "-Y" || t === "-z" || t === "-V") {
      if (t !== "-b") i += 1;
    } else if (!t.startsWith("-")) {
      operands.push(w);
    }
  }
  if (outputFile !== null) {
    return outputFile.dynamic ? [] : [realpath(host, join(patchDir, outputFile.text))];
  }
  if (operands.length >= 1 && !operands[0].dynamic && !operands[0].glob) {
    return [realpath(host, join(patchDir, operands[0].text))];
  }
  const fallback = [realpath(host, patchDir)];
  let body: string | null = null;
  const from = inputFile ?? (operands.length >= 2 ? operands[1] : null);
  if (from !== null) {
    if (from.dynamic || from.glob) return fallback;
    body = readText(host, join(base, from.text));
  } else {
    const inputRedir = command.redirects.find(([op]) => op === "<");
    if (inputRedir) {
      const target = inputRedir[1];
      if (target.dynamic || target.glob) return fallback;
      body = readText(host, join(base, target.text));
    } else if (command.stdin_body) {
      body = command.stdin_body[0];
    }
  }
  if (body === null) return fallback;
  const targets = patchTargets(body, strip, "").map((rel) => realpath(host, join(patchDir, rel)));
  return targets.length > 0 ? targets : fallback;
}

/** Every folder a command may run in, the caller's last. `cwds` names them; where an explicit `cd DIR` cannot be
 *  resolved (`cwds` empty with `cwd_unknown_cd`), returns `[null]` so relative writes are judged UNKNOWN rather than
 *  silently pinned to the seat's folder. */
function foldersOf(c: ShellCommand, callCwd: string | null): readonly (string | null)[] {
  if (c.cwds && c.cwds.length > 0) return c.cwds;
  if ((!c.cwds || c.cwds.length === 0) && c.cwd_unknown_cd) return [null];
  // A command a script body spawns carries the one folder its owner settled.
  if (!c.cwds && c.cwd && !c.cwd_unsettled) return [c.cwd];
  return c.cwd && c.cwd !== callCwd ? [c.cwd, callCwd] : [callCwd];
}

/** Refusal for a relative write whose folder could not be determined: after a `cd DIR` to a folder that cannot be said, or
 *  (`hidden`) in a call with a form that hides where the shell is after its `cd`. Never blames the seat's checkout. */
function unknownCdRefusal(cdDir: string, target: string, mayStay: boolean, hidden = false, name = "file-write"): Verdict | null {
  const stay = mayStay
    ? " Without `&&`, a failed `cd` would also leave the command in the starting folder."
    : "";
  return stands({
    kind: "refuse",
    reason: hidden
      ? "I could not tell which folder " + target + " is written in: the command does cd " + cdDir + ", and it also holds a " +
        "function, case, eval, source, array or open quote, past which I cannot follow the shell. Do the write in a call of " +
        "its own, its cd chained with `&&`, or name the file by its whole path."
      : "I could not tell which folder cd " + cdDir + " went to, so I cannot check where writing " + target +
      " lands." + stay + " Name the folder directly (or create it with `mktemp -d <dir>/name.XXXXXX`) and chain with `&&`.",
    name,
  });
}

/** Whether a write path is anchored without needing cwd (absolute or home-prefixed). */
function isAnchoredPath(path: string): boolean {
  return path.startsWith("/") || path.startsWith("~/") || path === "~" || path.startsWith("$HOME/") || path.startsWith("${HOME}/");
}

type Written = { readonly path: string; readonly command: ShellCommand; readonly cwd: string | null; readonly stays?: boolean };

/** Drop fallback `cwd` entries whose preceding `cd` targets (or `mktemp -d` parent dirs in `cwd_need`) all exist on disk. */
function realWritten(host: Host, written: readonly Written[]): readonly Written[] {
  return written.filter(({ command, cwd }) => {
    if (!command.cwds || command.cwds.length < 2) return true;
    const cds = command.cwd_reached ?? [];
    if (cds.length === 0 || cds[0] === cwd || !command.cwds.includes(cds[0])) return true;
    const check = command.cwd_need && command.cwd_need.length > 0 ? command.cwd_need : cds;
    return !check.every((dir: string) => {
      const st = host.fact("path.stat", { path: dir, follow: true });
      return st.exists && st.kind === "dir";
    });
  });
}

/** Whether a path is only a guess: the reader names no folder for the command, the text's last `cd` went elsewhere, and
 *  this is the same relative path read from the folder the call began in (`foldersOf`' last resort). */
function guessed(w: Written, written: readonly Written[]): boolean {
  const { command, cwd, path } = w;
  if ((command.cwds && command.cwds.length > 0) || command.cwd_unknown_cd || !command.cwd || cwd === command.cwd) return false;
  return !written.some((o) => o.command === command && o.cwd === command.cwd && o.path === path);
}

function overWritten(host: Host, written: readonly Written[], judged: (host: Host, paths: readonly string[]) => Verdict | null): Verdict | null {
  const all = written.length > 0 ? judged(host, written.map((w) => w.path)) : null;
  if (all === null) return null;
  const real = realWritten(host, written);
  const guesses = real.filter((w) => guessed(w, written));
  if (real.length === written.length && guesses.length === 0) return all;
  const sure = real.filter((w) => !guesses.includes(w));
  const named = sure.length > 0 ? judged(host, sure.map((w) => w.path)) : null;
  if (named !== null || guesses.length === 0) return named;
  for (const w of guesses) {
    const guess = judged(host, [w.path]);
    if (guess !== null) {
      const cd = w.command.cwd ?? "";
      return guess.kind === "refuse" ? unknownCdRefusal(cd, relpath(w.path, realpath(host, w.cwd ?? "/")), false, true) : guess;
    }
  }
  return null;
}

/** `writesShared` for a shell call. */
function shellWritesShared(host: Host, written: readonly Written[]): Verdict | null {
  return overWritten(host, written, writesShared);
}

/** `editsHome` for a shell call, in every folder a command may run in. A cd whose folder exists is taken to have run:
 *  `cd ROOM` on a line of its own, then an edit, is work in the room, though the reader also names the home. */
function shellEditsHome(host: Host, written: readonly Written[]): Verdict | null {
  // A path the cd's own target leads to as well is refused with `&&` too, so it is no way on there.
  const moved = new Set(written.filter((w) => !w.stays).map((w) => w.path));
  const stay = new Set(written.filter((w) => w.stays && !moved.has(w.path)).map((w) => w.path));
  return overWritten(host, written, (host, paths) => editsHome(host, paths, stay));
}

/** A path as its names, "/" being none. */
const segments = (path: string): readonly string[] => path.split("/").filter((s) => s !== "");

/** A folder of `judge.whole_delete_roots`: as the setting spells it, and the names on the way to it, as spelled and real. */
interface KeptWhole {
  readonly spelled: string;
  readonly forms: readonly (readonly string[])[];
}

/** The folders no command takes away whole, each resolved once a call. */
function keptWhole(host: Host, listed: readonly string[], home: string): readonly KeptWhole[] {
  const real = realpath(host, home);
  return listed.filter((r) => /^(?:~\/|~$|\/)/.test(r)).map((spelled) => {
    const under = (h: string): string => normpath(spelled.startsWith("~") ? h + spelled.slice(1) : spelled);
    const forms = Array.from(new Set([under(home), under(real), realpath(host, under(home))]));
    return { spelled, forms: forms.map(segments) };
  });
}

/** How many words one braced word may become, and how many the ranges of one call may add. */
const BRACE_CAP = 256;

/** `{1..3}`, `{a..e..2}`: the words of a brace's range; null when it is none, its size when that is more than `room`. */
function braceRange(inner: string, room: number): readonly string[] | number | null {
  const m = /^(?:([-+]?\d+)\.\.([-+]?\d+)|([A-Za-z])\.\.([A-Za-z]))(?:\.\.([-+]?\d+))?$/.exec(inner);
  if (m === null) return null;
  const letters = m[3] !== undefined;
  const from = letters ? m[3].charCodeAt(0) : Number(m[1]);
  const to = letters ? m[4].charCodeAt(0) : Number(m[2]);
  const step = Math.abs(Number(m[5] ?? 1)) || 1;
  const count = Math.floor(Math.abs(to - from) / step) + 1;
  if (!(count <= room)) return count;
  const wide = !letters && [m[1], m[2]].some((n) => /^[-+]?0\d/.test(n)) ? Math.max(m[1].length, m[2].length) : 0;
  return Array.from({ length: count }, (_, i) => {
    const at = from + (to < from ? -i : i) * step;
    return letters ? String.fromCharCode(at) : at < 0 ? "-" + String(-at).padStart(wide - 1, "0") : String(at).padStart(wide, "0");
  });
}

/** The words bash makes of `a{b,c}/d` and `a{1..3}`: this rule's one reading of braces. `whole` false: some were left out or as typed (a
 *  range of more than `room`, a product past BRACE_CAP, more than 64 braces). A plain list is always opened to its end. */
function braceWords(text: string, room: number): { readonly words: readonly string[]; readonly whole: boolean } {
  if (text.split("{").length > 65) return { words: [text], whole: false };
  let whole = true;
  for (let open = text.indexOf("{", text.startsWith("{}") ? 1 : 0); open >= 0; open = text.indexOf("{", open + 1)) {
    let cuts = [open];
    let range: readonly string[] | number | null = null;
    let close = -1;
    for (let i = open + 1, depth = 1; i < text.length && close < 0; i++) {
      if (text[i] === "{") depth += 1;
      else if (text[i] === "," && depth === 1) cuts.push(i);
      else if (text[i] === "}" && depth > 1) depth -= 1;
      else if (text[i] === "}") {
        // With neither a comma nor a valid range before it, bash reads this brace as a letter and looks for the next: {a}b,c} is a}b and c.
        if (cuts.length === 1) range = braceRange(text.slice(open + 1, i), room);
        if (cuts.length > 1 || range !== null) close = i;
      }
    }
    if (close < 0 || (cuts.length === 1 && range === null)) continue;
    if (typeof range === "number") {
      whole = false;
      continue;
    }
    cuts = [...cuts, close];
    const inner = range !== null ? [{ words: range, whole }] : cuts.slice(1).map((cut, i) => braceWords(text.slice(cuts[i] + 1, cut), room));
    const tail = braceWords(text.slice(close + 1), room);
    const words: string[] = [];
    for (const one of inner.flatMap((part) => part.words)) {
      if (words.length >= BRACE_CAP && tail.words.length > 1) return { words, whole: false };
      for (const end of tail.words) words.push(text.slice(0, open) + one + end);
    }
    return { words, whole: whole && tail.whole && inner.every((part) => part.whole) };
  }
  return { words: [text], whole };
}

/** Whether the shell opens the braces of `w`. The reader marks a word whose bare `{` has a comma within 80 chars before `}`;
 *  a short list with no mark was quoted. It does not mark a range (`{a..z}`), a nested/unbalanced list (`{{a},b}`, `{..},b}`),
 *  or a first arm of 80+ chars, any of which may follow an earlier quoted segment containing spaces (e.g. `'a b'/../.flee{s..t}`). */
function barelyBraced(w: ShellReadWord): boolean {
  if (!w.text.includes("{") || !/,|\.\./.test(w.text)) return false;
  if (w.glob) return true;
  return /\{(?:[-+]?\d+\.\.[-+]?\d+|[A-Za-z]\.\.[A-Za-z])(?:\.\.[-+]?\d+)?\}|\{[^\s}]*\}[^\s]*,|\{[^}]*\}[^}]*,[^\s}]*\}|\{[^\s},]{61,},/.test(w.text);
}

/** What a word whose braces are not all opened may still name: each path this rule keeps that goes on from the word's fixed
 *  beginning, in every folder the command may run in. */
function mayReach(host: Host, text: string, folders: readonly (string | null)[]): readonly string[] {
  const home = host.fact("env", "HOME");
  if (!home) return [];
  const fixed = text.split(/[{$`*?[]/, 1)[0];
  const rest = text.slice(fixed.length);
  const roots = setting(host, "judge.whole_delete_roots");
  const protectedPaths = words(setting(host, "judge.protected_write_paths"), "judge.protected_write_paths");
  const hostKept = [...HUB_KEPT, DEFAULT_BOOK, ...protectedPaths,
    ...(roots === null ? [] : words(roots, "judge.whole_delete_roots"))]
    .filter((p) => p.startsWith("~/") || p.startsWith("/"))
    .map((p) => (p.startsWith("~/") ? join(home, p.slice(2)) : p).replace(/\*+|\?/g, "x"));
  const relPatterns = protectedPaths.filter((p) => !p.startsWith("!") && !p.startsWith("~/") && !p.startsWith("/"));
  const repoBases: Set<string> = new Set();
  const repoRoots: Set<string> = new Set();
  for (const folder of folders) {
    if (folder === null) continue;
    const repo = repositoryRoot(host, folder);
    if (repo !== null) {
      repoBases.add(repo);
      repoRoots.add(repo);
    } else {
      repoBases.add(folder);
    }
  }
  const fixedExp = fixed.startsWith("~/") ? join(home, fixed.slice(2)) : fixed === "~" ? home : fixed;
  if (isAnchoredPath(fixed)) {
    const dir = fixedExp.slice(0, fixedExp.lastIndexOf("/") + 1) || "/";
    const repo = repositoryRoot(host, dir);
    if (repo !== null) {
      repoBases.add(repo);
      repoRoots.add(repo);
    }
  }
  const relKept: string[] = [];
  for (const base of repoBases) {
    for (const p of relPatterns) relKept.push(join(base, p).replace(/\*+|\?/g, "x"));
  }
  for (const repo of repoRoots) relKept.push(join(repo, ".git"));
  const kept = Array.from(new Set([...hostKept, ...relKept]));
  // A word that climbs, or names a folder in its braces with nothing fixed before it, may go anywhere.
  if (rest.includes("../") || /(?:^|\/)\.\.(?:$|[,}])/.test(rest) || (fixed === "" && /[{,][~/]/.test(rest))) return kept;
  const starts = folders.flatMap((folder) => {
    if (folder === null && !isAnchoredPath(fixed)) return [];
    const said = join(folder ?? "/", fixedExp);
    const cut = said.lastIndexOf("/") + 1;
    return [said.slice(0, cut), realpath(host, said.slice(0, cut) || "/")].map((dir) => casefold(rstripSlash(normpath(dir)) + "/" + said.slice(cut)));
  });
  return kept.filter((p) => [p, realpath(host, p)].some((form) => starts.some((s) => casefold(form).startsWith(s))));
}

/** `read` with every braced word of its commands as the words the shell makes of it, so that each verb below reads the paths it
 *  is given; null when no word holds a brace the shell opens. */
function bracesOpened(host: Host, read: ShellRead, callCwd: string | null): ShellRead | null {
  let found = false;
  let room = BRACE_CAP;
  const commands = read.commands.map((command): ShellCommand => {
    const opened = (w: ShellReadWord): readonly ShellReadWord[] => {
      if (!barelyBraced(w)) return [w];
      const { words, whole } = braceWords(w.text, room);
      const odd = words.some((one) => (one.match(/\{/g) ?? []).length !== (one.match(/\}/g) ?? []).length);
      if (whole && !odd && words.length === 1 && words[0] === w.text) return [w];
      found = true;
      room = Math.max(0, room - words.length);
      const reached = whole && !odd ? [] : mayReach(host, w.text, foldersOf(command, callCwd));
      return [...words, ...reached].filter((text) => text !== "").map((text) => {
        const dynamic = w.dynamic && /[$`]|[<>]\(/.test(text);
        return {
          text,
          dynamic,
          glob: w.glob && GLOB_META.test(text),
          literal_prefix: w.literal_prefix === null ? null : text.split(/[$`]/, 1)[0],
          split: w.split,
        };
      });
    };
    const args = command.args.flatMap(opened);
    const [first, ...more] = (command.words ?? []).slice(0, 1).flatMap(opened);
    const renamed = first !== undefined && first.text !== command.words[0].text;
    return {
      ...command,
      program: renamed ? basename(first.text) : command.program,
      words: first === undefined ? command.words : [first, ...more, ...args],
      args: [...more, ...args],
      redirects: command.redirects.flatMap(([op, to]) => (op === "<<" || op === "<<<" ? [[op, to] as const] : opened(to).map((w) => [op, w] as const))),
    };
  });
  return found ? { ...read, commands } : null;
}

/** Whether a removal of `target` takes `root` whole: it is the root, a folder above it, or (a glob) every name in it. */
function takesWhole(target: readonly string[], root: readonly string[], glob: boolean): boolean {
  const named = (said: string, name: string): boolean =>
    said === name ||
    (glob && GLOB_META.test(said) && (said.startsWith(".") || !name.startsWith(".")) && fnmatch(name, said.replaceAll("[^", "[!")));
  for (let i = 0; i < target.length && i < root.length; i++) if (!named(target[i], root[i])) return false;
  return target.length <= root.length || (glob && target.slice(root.length).every((s) => /^[*?.!^[\]]*[*?][*?.!^[\]]*$/.test(s)));
}

function wholeDelete(host: Host, command: ShellCommand, cwd: string | null): Verdict | null {
  const listed = setting(host, "judge.whole_delete_roots");
  if (listed === null) return null;
  let operands: readonly Word[] = command.args.filter((w: Word) => !w.text.startsWith("-"));
  if (command.program === "mv") {
    const moved = moveOperands(command.args);
    operands = moved.target !== null ? moved.operands : moved.operands.slice(0, -1);
  }
  if (operands.length === 0 || (Array.isArray(listed) && listed.length === 0)) return null;
  const said = host.fact("env", "HOME");
  const home = said ? said : defer("file-write.no_home"); // recorded-literal: its own deferral code
  const roots = keptWhole(host, words(listed, "judge.whole_delete_roots"), home);
  for (const word of operands) {
    const glob = word.glob === true;
    const path = join(cwdOf(host, cwd), word.text.replace(/^(?:~|\$HOME|\$\{HOME\})(?=\/|$)/, () => home));
    // What the glob's first name hangs from is a real folder; without a glob, all but the last name is.
    const names = path.split("/");
    const wild = glob ? names.findIndex((s) => GLOB_META.test(s)) : -1;
    const bare = /\/\.{0,2}$/.test(path);
    const at = wild >= 0 ? wild : bare ? names.length : names.length - 1;
    const real = [...segments(realpath(host, names.slice(0, at).join("/") || "/")), ...names.slice(at).filter((s) => s !== "" && s !== ".")];
    const targets = [real, segments(normpath(path))];
    const lost = roots.find((r) => r.forms.some((root) => targets.some((t) => takesWhole(t, root, wild >= 0))));
    if (lost !== undefined) {
      return stands({
        kind: "refuse",
        reason: "Destructive removal of a record folder: `" + command.program + " " + word.text + "` takes away all of " + lost.spelled +
          ", which cannot be made again. Name the one file or folder inside it that may go, or ask the operator " +
          "(judge.whole_delete_roots).",
        name: "destructive-path",
      });
    }
  }
  return null;
}

/** ssh's options that cannot change which machine it reaches: flags, options with a value, and `-o` keys. */
const SSH_PLAIN_FLAGS = /^-[46aACnqtTvxX]+$/;
const SSH_PLAIN_VALUED = /^-[il]$/;
const SSH_PLAIN_KEYS =
  /^(?:batchmode|connecttimeout|connectionattempts|serveraliveinterval|serveralivecountmax|loglevel|requesttty|user|identityfile|identitiesonly|forwardagent|stricthostkeychecking(?=\s*[=\s]\s*(?:yes|ask|accept-new)$))\s*[=\s]/i;

/** Whether every `ssh` of the call goes from this machine to the one it names: a `-F`, `-J`, `-p`, `-S`, a HostName, a proxy, an
 *  option not known here, a function of that name or a second ssh behind the first may lead a listed name elsewhere. */
function sshNamesItsMachine(facts: Facts, read: ShellRead): boolean {
  if (REDEFINES.test(facts.command ?? "")) return false;
  const calls = read.commands.filter((c) => c.program === "ssh");
  return calls.length > 0 && calls.every(({ origin, args }) => {
    let at = 0;
    const plain = (w: Word | undefined): w is Word => w !== undefined && !w.dynamic && !w.glob;
    while (plain(args[at]) && args[at].text.startsWith("-")) {
      const text = args[at].text;
      const keyed = text.startsWith("-o");
      const valued = text === "-o" || SSH_PLAIN_VALUED.test(text);
      const value = valued ? args[at + 1] : args[at];
      if (!plain(value)) return false;
      if (keyed ? !SSH_PLAIN_KEYS.test(valued ? value.text : text.slice(2)) : !valued && !SSH_PLAIN_FLAGS.test(text)) return false;
      at += valued ? 2 : 1;
    }
    // ssh reads options behind the machine's name too.
    return origin !== "remote" && plain(args[at]) && !args[at].text.includes(":") && !args[at + 1]?.text.startsWith("-");
  });
}

/** Boolean short flags of GNU/POSIX `chmod` and `chown` (disjoint from dash-starting modes like `-x`, `-w`, `-r`, `-0`). */
const CHMOD_CHOWN_SHORTS = "cfvRHLPhV";
/** Boolean long flags of GNU `chmod` and `chown`. */
const CHMOD_CHOWN_LONGS: readonly string[] = [
  "--changes", "--silent", "--quiet", "--verbose", "--no-preserve-root", "--preserve-root",
  "--recursive", "--dereference", "--no-dereference", "--help", "--version",
];

/*
 * Drops the leading MODE or OWNER:GROUP operand when option parsing is unambiguous, no `--reference`
 * is present, and at least one path operand follows it. Otherwise (one operand, `--reference`, a
 * dash-starting mode like `-x`/`-w`, an unknown flag, or a word before `--` that may expand into an
 * option or multiple words), every operand stays judged.
*/
function chmodChownTargets(program: "chmod" | "chown", args: readonly ShellReadWord[]): readonly string[] {
  const operands: ShellReadWord[] = [];
  let hasReference = false;
  let uncertain = false;
  let i = 0;
  while (i < args.length) {
    const word = args[i];
    const text = word.text;
    if (word.split) {
      uncertain = true;
      if (!text.startsWith("-")) operands.push(word);
      i += 1;
      continue;
    }
    if (word.dynamic) {
      // A dynamic word before `--` without a non-dash literal prefix (e.g. `"$LATER"`, `"-$F"`)
      // could expand to `--reference=X` or `-x` that GNU getopt permutes before operands.
      if (!word.literal_prefix || word.literal_prefix.startsWith("-")) uncertain = true;
      if (!text.startsWith("-")) operands.push(word);
      i += 1;
      continue;
    }
    if (word.glob) {
      // A leading glob (`*`, `?*`, `[-x]*`, `{--reference=x,a}`) before `--` could match an option-like name.
      if (/^[-*?[{]/.test(text)) uncertain = true;
      if (!text.startsWith("-")) operands.push(word);
      i += 1;
      continue;
    }
    if (text === "--") {
      operands.push(...args.slice(i + 1));
      break;
    }
    if (text.startsWith("--")) {
      const cut = text.indexOf("=");
      const name = cut < 0 ? text : text.slice(0, cut);
      if (longPrefix(name, "--reference", 5)) {
        hasReference = true;
        if (cut < 0 && i + 1 < args.length && !args[i + 1].split) i += 1;
      } else if (program === "chown" && longPrefix(name, "--from", 4)) {
        if (cut < 0) {
          if (i + 1 < args.length && !args[i + 1].split) i += 1;
          else uncertain = true;
        }
      } else if (cut < 0 && CHMOD_CHOWN_LONGS.includes(name)) {
        // known boolean long flag
      } else {
        uncertain = true;
      }
      i += 1;
      continue;
    }
    if (text.startsWith("-")) {
      if (text === "-" || ![...text.slice(1)].every((ch) => CHMOD_CHOWN_SHORTS.includes(ch))) {
        uncertain = true;
      }
      i += 1;
      continue;
    }
    operands.push(word);
    i += 1;
  }
  const paths = operands.map((w) => w.text);
  if (hasReference || uncertain || paths.length < 2) return paths;
  return paths.slice(1);
}

/** The refusal of an `rm`, `rmdir` or `mv` with an empty name among its braces (`{a,}`) in a folder that is kept whole. The shell
 *  drops that name, but a slip of the hand reads the same, and it was always judged as the folder the command runs in. */
function emptyWord(host: Host, read: ShellRead, opened: ShellRead, callCwd: string | null): Verdict | null {
  for (let idx = 0; idx < read.commands.length; idx += 1) {
    const command = read.commands[idx];
    const program = opened.commands[idx]?.program ?? command.program;
    if (!["rm", "rmdir", "mv"].includes(program)) continue;
    if (command.origin === "remote" && command.host) {
      const looked = host.fact("fab.node", command.host);
      if (looked !== null && typeof looked === "object" && "not_moved" in looked) defer(looked.not_moved);
      if (typeof looked === "string" && host.fact("setting", "judge.node_host_writes") === "allow") continue;
    }
    const first = (command.words ?? [])[0];
    const extra: ShellReadWord[] = [];
    const fromHead: Set<ShellReadWord> = new Set();
    if (first !== undefined && barelyBraced(first)) {
      const expanded = braceWords(first.text, BRACE_CAP).words;
      const head = expanded.findIndex((t) => t !== "");
      if (head >= 0) {
        for (const text of expanded.slice(head + 1)) {
          const item: ShellReadWord = { text, dynamic: first.dynamic, glob: false, literal_prefix: null, split: first.split };
          extra.push(item);
          if (text === "") fromHead.add(item);
        }
      }
    }
    const rawArgs: readonly ShellReadWord[] = [...extra, ...command.args];
    let gone: readonly ShellReadWord[];
    if (program === "mv") {
      const moved = moveOperands(rawArgs);
      gone = (moved.target !== null ? moved.operands : moved.operands.slice(0, -1)) as readonly ShellReadWord[];
      if (moved.target === null && moved.operands.length > 0) {
        const last = moved.operands[moved.operands.length - 1] as ShellReadWord;
        if (barelyBraced(last)) {
          const ws = braceWords(last.text, BRACE_CAP).words;
          if (ws.includes("") && ws.filter((t) => t !== "").length >= 2) gone = [...gone, last];
        }
      }
    } else {
      const ops: ShellReadWord[] = [];
      let afterDash = false;
      for (const w of rawArgs) {
        if (!afterDash && w.text === "--") { afterDash = true; continue; }
        if (!afterDash && w.text.startsWith("-") && w.text !== "-") continue;
        ops.push(w);
      }
      gone = ops;
    }
    if (!gone.some((w) => fromHead.has(w) || (barelyBraced(w) && braceWords(w.text, BRACE_CAP).words.includes("")))) continue;
    const here: ShellReadWord = { text: "./", dynamic: false, glob: false, literal_prefix: null, split: false };
    for (const cwd of foldersOf(command, callCwd)) {
      if (cwd === null) continue;
      const lost = (program === "rmdir" ? null : wholeDelete(host, { ...command, program: "rm", args: [here] }, cwd)) ?? takesKept(host, ["./"], cwd);
      if (lost !== null) return lost;
    }
  }
  return null;
}

/** `shellWrite` over the call as typed, then over it with its braces opened. The second reading only adds refusals: what the
 *  first refuses stays refused, and what both let through is answered in the first one's words. */
function bracedWrite(facts: Facts, host: Host, read: ShellRead, depth = 0, script: string[] | null = null): Verdict | null {
  const typed = shellWrite(facts, host, read, depth, script);
  if (typed !== null && typed.kind === "refuse") return typed;
  const opened = bracesOpened(host, read, facts.cwd);
  const found = opened === null ? null : emptyWord(host, read, opened, facts.cwd) ?? shellWrite(facts, host, opened, depth, script);
  if (found === null || found.kind !== "refuse") return typed;
  return { ...found, reason: found.reason + " (Braces are read as the words the shell makes of them. A word that makes more than " +
    BRACE_CAP + " is judged by its fixed beginning: every protected path that goes on from there counts.)" };
}

/** `file_write.shell_write(call)`: the destructive git verbs, then every path each command writes, judged in order.
 *  `script` takes what a script's own commands write, for the command that runs the script to answer for. */
function shellWrite(facts: Facts, host: Host, read: ShellRead, depth = 0, script: string[] | null = null): Verdict | null {
  const notes: string[] = [];
  const git = depth === 0 ? destructiveGit(host, facts, read, notes) : null;
  if (git) return git;
  const nodes: [string, string][] = [];
  const hub: string[] = [];
  const machines: [string, string][] = [];
  const unsettled: Unsettled[] = [];
  const written: Written[] = [];
  const runs = read.commands.flatMap((command) => foldersOf(command, facts.cwd).map((cwd) => ({ command, cwd })));
  for (const { command, cwd } of runs) {
    const unknownCd = cwd === null && command.cwd_unknown_cd ? command.cwd_unknown_cd : null;
    const mayStay = command.cwd_unknown_may_stay === true;
    // A folder reached only if a cd before this command fails (not the one every cd succeeding reaches, `cwd_reached[0]`),
    // or a cd whose target cannot be said without `&&`.
    const reached = command.cwd_reached?.[0] ?? null;
    const cwds = command.cwds;
    const stays = cwd === null ? mayStay : reached !== null && cwds !== undefined && cwds.length > 1 && cwds.includes(reached) && cwd !== reached;
    const evalCwd = unknownCd !== null ? (facts.cwd ?? "/") : cwd;
    const args = command.args.filter((w) => !w.text.startsWith("-")).map((w) => w.text);
    let node: string | null = null;
    // A machine the owner opened (judge.administered_hosts). It is no node: every check below reads its paths as before,
    // and only a write of its system configuration passes. A removal there is judged as if he had opened nothing.
    let opened: string | null = null;
    if (command.origin === "remote" && command.host) {
      const looked = host.fact("fab.node", command.host);
      if (looked === null || typeof looked === "string") node = looked;
      else if ("not_moved" in looked) defer(looked.not_moved);
      else if (host.fact("setting", "judge.node_host_writes") === "allow" && sshNamesItsMachine(facts, read)) opened = looked.opened;
    }
    const here = command.origin !== "remote";
    const sideOf = (removal: boolean): boolean | "opened" => (opened !== null && !removal ? "opened" : here);
    const systemPasses = (): void => {
      if (opened !== null) machines.push([opened, command.program || "a redirect"]);
      else hub.push(command.program || "a redirect");
    };
    const writes: Write[] = [];
    for (const [op, target] of command.redirects) if (op !== "<" && op !== "<<" && op !== "<<<") writes.push([target.text, null, false]);
    const program = command.program;
    if (node && host.fact("setting", "judge.node_host_writes") === "allow") {
      // The node's own paths: no hub file names them, so none of the hub's path checks has anything to read. Taking
      // away a node's whole root is no host-configuration write, and stays the destructive-path refusal.
      if (program === "rm" && args.some((t) => normpath(t) === "/")) {
        const root = stands({ kind: "refuse", reason: "Destructive removal of node " + node + "'s root: /", name: "destructive-path" });
        if (root !== null) return root;
      }
      if (
        WRITERS.includes(program) ||
        writes.length > 0 ||
        (program === "sed" && sedInPlace(command.args).inPlace)
      ) {
        nodes.push([node, program || "a redirect"]);
      }
      continue;
    }
    if (here) {
      const disk = diskWrite(host, command, cwd);
      if (disk !== null) return disk;
      const system = systemWrite(program, command.args);
      if (system !== null) {
        if (host.fact("setting", "judge.hub_host_writes") !== "allow") {
          const locked = stands({
            kind: "refuse",
            reason: "Protected write: `" + system + "` writes the hub's system configuration, which is locked while " +
              "judge.hub_host_writes is refuse. Ask the operator to make this change.",
            name: "protected-write",
          });
          if (locked !== null) return locked;
        } else {
          hub.push(program);
        }
      }
    }
    if (program === "rm" || program === "mv") {
      if (unknownCd === null) {
        const whole = wholeDelete(host, command, cwd);
        if (whole !== null) return whole;
      } else if (args.every((t) => isAnchoredPath(t))) {
        const whole = wholeDelete(host, command, "/");
        if (whole !== null) return whole;
      }
    }
    if (program === "mv" || program === "cp" || program === "install") {
      if (unknownCd !== null) {
        const { operands, target } = moveOperands(command.args);
        const dest = target ?? (operands.length >= 2 ? operands[operands.length - 1] : null);
        const rel = dest && !isAnchoredPath(dest.text)
          ? dest.text
          : program === "mv"
            ? operands.slice(0, target ? operands.length : -1).find((w) => !isAnchoredPath(w.text))?.text ?? null
            : null;
        const lost = rel !== null ? unknownCdRefusal(unknownCd, rel, mayStay) : null;
        if (lost !== null) return lost;
      }
      const moved = moveWrites(host, program, command.args, unknownCd !== null ? "/" : cwd, unsettled);
      if (Array.isArray(moved)) {
        writes.push(...(moved as readonly Write[]));
      } else {
        const refused = stands(moved as Verdict);
        if (refused !== null) return refused;
      }
    } else if (program === "ln" && here) {
      // Only what no setting opens is safe from a link laid over it; any other link is as free as ever.
      for (const text of linkNames(host, command.args, evalCwd)) {
        const laid = unknownCd !== null && !isAnchoredPath(text) ? null : isProtected(host, text, evalCwd, here, false) ?? takesKept(host, [text], evalCwd);
        if (laid !== null && laid.kind === "refuse" && laid.name === KEPT) return laid;
      }
    } else if (program === "rm" || program === "rmdir") {
      for (const text of args) writes.push([text, null, true]);
    } else if (program === "chmod" || program === "chown") {
      for (const text of chmodChownTargets(program, command.args)) writes.push([text, null, false]);
    } else if (WRITERS.slice(5).includes(program)) {
      for (const text of args) writes.push([text, null, false]);
    }
    if (program === "sed") {
      const sed = sedInPlace(command.args);
      if (sed.inPlace) {
        for (const text of sed.files) writes.push([text, null, false]);
      }
    }
    if (program === "perl" || program === "ruby") {
      for (const text of perlRubyInPlace(program, command.args)) writes.push([text, null, false]);
    }
    if (program === "dd") {
      for (const w of command.args) {
        if (w.text.startsWith("of=") && !w.dynamic) {
          const out = w.text.slice(3);
          if (out && !out.startsWith("/dev/")) writes.push([out, null, false]);
        }
      }
    }
    if (here && program === "git") {
      if (unknownCd !== null) {
        const targets = gitApplyTargets(host, command, "/");
        if (targets.length > 0) {
          const hasAbsDir = command.args.some((w, idx) =>
            (w.text === "-C" || w.text === "--work-tree") && idx + 1 < command.args.length && !command.args[idx + 1].dynamic && command.args[idx + 1].text.startsWith("/")
            || (w.text.startsWith("-C/") && !w.dynamic)
            || (w.text.startsWith("--work-tree=/") && !w.dynamic)
          );
          const lost = hasAbsDir ? null : unknownCdRefusal(unknownCd, "git apply", mayStay);
          if (lost !== null) return lost;
          if (hasAbsDir) for (const target of targets) written.push({ path: target, command, cwd: evalCwd });
        }
      } else {
        for (const target of gitApplyTargets(host, command, cwd)) written.push({ path: target, command, cwd });
      }
    }
    if (here && program === "patch") {
      if (unknownCd !== null) {
        const targets = patchCommandTargets(host, command, "/");
        if (targets.length > 0) {
          const hasAbsDir = command.args.some((w, idx) =>
            (w.text === "-d" || w.text === "--directory") && idx + 1 < command.args.length && !command.args[idx + 1].dynamic && command.args[idx + 1].text.startsWith("/")
            || (w.text.startsWith("--directory=/") && !w.dynamic)
          );
          const lost = hasAbsDir ? null : unknownCdRefusal(unknownCd, "patch", mayStay);
          if (lost !== null) return lost;
          if (hasAbsDir) for (const target of targets) written.push({ path: target, command, cwd: evalCwd });
        }
      } else {
        for (const target of patchCommandTargets(host, command, cwd)) written.push({ path: target, command, cwd });
      }
    }
    // The text an interpreter runs names its writes in its own words: judged here as writes of this call.
    const scripts = commandScripts(command);
    for (const text of scripts) {
      for (const [path, removal] of programTextWrites(text)) writes.push([path, null, removal, false, true]);
    }
    if (depth < 2 && here && PYTHON_INTERPRETERS.includes(program)) {
      const spawned: ShellCommand[] = [];
      let home: string | null | undefined = undefined;
      for (const text of scripts) {
        if (!PYTHON_SPAWN_HINT.test(text)) continue;
        if (home === undefined) {
          if (CALL_MEMO !== null && CALL_MEMO.envHome !== undefined) home = CALL_MEMO.envHome;
          else {
            home = host.fact("env", "HOME");
            if (CALL_MEMO !== null) CALL_MEMO.envHome = home;
          }
        }
        const sp = host.fact("shell.python", {
          code: text,
          cwd: unknownCd !== null ? null : cwdOf(host, cwd),
          home: typeof home === "string" ? home : "",
        });
        if (Array.isArray(sp)) {
          for (const raw of sp) {
            const sub = raw as unknown as ShellCommand;
            if (unknownCd !== null && sub.cwd === null && (!sub.cwds || sub.cwds.length === 0)) {
              spawned.push({
                ...sub,
                cwd: null,
                cwds: [],
                cwd_unknown_cd: sub.cwd_unknown_cd ?? unknownCd,
                cwd_unknown_may_stay: sub.cwd_unknown_may_stay || mayStay,
              });
            } else {
              spawned.push(sub);
            }
          }
        }
      }
      if (spawned.length > 0) {
        const inner: string[] = [];
        const subVerdict = bracedWrite(facts, host, { commands: spawned, scripts: [] } as unknown as ShellRead, depth + 1, inner);
        if (subVerdict !== null && subVerdict.kind === "refuse") return subVerdict;
        for (const path of inner) written.push({ path, command, cwd: evalCwd });
      }
    }
    const append = command.redirects.some(([op]) => op === ">>");
    if (unknownCd !== null) {
      for (const [path, , removal, noFollow] of writes) {
        if (isAnchoredPath(path)) continue;
        const refused = isProtected(host, path, "/", sideOf(removal), !noFollow, false);
        if (refused === HUB_SYSTEM) {
          systemPasses();
        } else if (refused) {
          if (node && refused.kind === "refuse") {
            return {
              kind: "refuse",
              reason:
                refused.reason +
                " It would land on node " +
                node +
                ", and judge.node_host_writes is refuse, so a node's host configuration is judged as the hub's.",
              name: refused.name,
            };
          }
          return refused;
        }
        if (program === "rm" && basename(normpath(path)) === ".git") {
          const root = stands({ kind: "refuse", reason: "Destructive removal of host or repository root: " + path + "." + SCRATCH_NEXT, name: "destructive-path" });
          if (root !== null) return root;
        }
        // What removes is no mere write: the owner may turn the one down and keep the other.
        const lost = unknownCdRefusal(unknownCd, path, mayStay, false, removal || ["rm", "rmdir", "truncate"].includes(program) ? "unread-delete" : "file-write");
        if (lost !== null) return lost;
      }
      // What is left of them has a folder: a relative one gets here only past its refusal, and no folder is guessed for it.
      writes.splice(0, writes.length, ...writes.filter(([path]) => isAnchoredPath(path)));
      if (writes.length === 0) continue;
    }
    const base = cwdOf(host, evalCwd);
    const ahead: string[] = [];
    for (const [path, source] of writes) {
      ahead.push(path.startsWith("/") ? path : join(base, path));
      if (source !== null) ahead.push(source.startsWith("/") ? source : join(base, source));
    }
    prefetchRealpaths(host, ahead);
    // Of a long list the cheap question first, for every name: judging each whole may take longer than a rule is given, and a
    // rule out of time refuses nothing.
    const globbed = new Set(command.args.filter((w) => w.glob).map((w) => w.text));
    const asked = writes.length > 8;
    if (asked) {
      const gone = writes.filter(([, , removal]) => removal);
      const opens = ([path, , , , fromScript]: Write): boolean => !fromScript && globbed.has(path);
      const lost = takesKept(host, gone.filter(opens).map(([path]) => path), evalCwd, true) ??
        takesKept(host, gone.filter((w) => !opens(w)).map(([path]) => path), evalCwd);
      if (lost !== null) return lost;
    }
    const plain = depth === 0 && writes.length > 0 && saysItsPaths(facts, read, command);
    const shellCtx = plain ? { read, command } : null;
    for (const [path, source, removal, noFollow, fromScript] of writes) {
      if (removal) {
        const why = staleGitLock(host, path, evalCwd);
        if (why === "") continue;
        const held = !why ? null : stands({
            kind: "refuse",
            reason: "Protected write: " + path + " is a 0-byte git lock, but it may still be held: " + why + ". A lock a " +
              "live process holds is never taken; wait for it to finish, or ask the operator.",
            name: "protected-write",
          });
        if (held !== null) return held;
      }
      const isPlain = plain && !fromScript && !(removal && path.endsWith(".lock"));
      const refused = isProtected(host, path, evalCwd, sideOf(removal), !noFollow, isPlain, removal, shellCtx, opened) ??
        (removal && !asked ? takesKept(host, [path], evalCwd, !fromScript && globbed.has(path)) : null);
      if (refused === HUB_SYSTEM) {
        systemPasses();
      } else if (refused) {
        if (node && refused.kind === "refuse") {
          return {
            kind: "refuse",
            reason:
              refused.reason +
              " It would land on node " +
              node +
              ", and judge.node_host_writes is refuse, so a node's host configuration is judged as the hub's.",
            name: refused.name,
          };
        }
        return refused;
      }
      if (noFollow) continue;
      if (!removal && program !== "chmod" && program !== "chown") {
        let content: Content = !fromScript && command.stdin_body ? { heredoc: command.stdin_body[0] } : null;
        if (!fromScript && program === "echo") content = args.join(" ") + "\n";
        // A recursive copy names every leaf. The size and the body are read only when this leaf can be a staging
        // dump or an instruction file. Reading both for an ordinary tree was the rest of the 50 ms wall.
        const at = cwdOf(host, evalCwd);
        const resolved = realpath(host, join(at, path));
        // A word that names its own folder cannot be moved by the cd, so the way-on would be false advice there.
        if (here) written.push({ path: resolved, command, cwd: evalCwd, stays: stays && !isAnchoredPath(path) });
        const scope = repositoryRoot(host, at) ?? realpath(host, at);
        const root = repositoryRoot(host, dirname(resolved)) ?? scope;
        const stagingLeaf = casefold(relpath(resolved, root)).split("/")[0] === "staging";
        const instructionLeaf = INSTRUCTION_NAMES.includes(casefold(basename(resolved)));
        let size: number | null = null;
        if (stagingLeaf && source !== null) {
          const sized = getsize(host, join(at, source));
          if (typeof sized === "number") size = sized;
        }
        if (stagingLeaf) {
          const staging = stagingDump(host, path, evalCwd, content, size, append, null);
          if (staging) return staging;
        }
        if (instructionLeaf) {
          let body: string | null = content === null ? null : typeof content === "string" ? content : content.heredoc;
          if (body === null && source !== null) body = readText(host, join(at, source));
          const growth = instructionGrowth(host, path, evalCwd, body, null, append, null, null);
          if (growth) return growth;
        }
      }
      if (removal && program !== "rm") {
        const resolved = realpath(host, join(cwdOf(host, evalCwd), path));
        if (here) written.push({ path: resolved, command, cwd: evalCwd, stays: stays && !isAnchoredPath(path) });
      }
      if (program === "rm") {
        const resolved = realpath(host, join(evalCwd ? evalCwd : "/", path));
        if (here) written.push({ path: resolved, command, cwd: evalCwd, stays: stays && !isAnchoredPath(path) });
        const home = host.fact("env", "HOME");
        const roots = ["/", realpath(host, home ? home : "/"), realpath(host, facts.cwd ? facts.cwd : "/")];
        const scratchDotGit =
          here &&
          isPlain &&
          basename(resolved) === ".git" &&
          home !== null &&
          home !== "" &&
          scratchGitPath(host, path, join(cwdOf(host, evalCwd), path), resolved, dirname(resolved), home, true, shellCtx);
        if (roots.includes(resolved) || (basename(resolved) === ".git" && !scratchDotGit) || systemRoot(host, path, evalCwd)) {
          const root = stands({
            kind: "refuse",
            reason: "Destructive removal of host or repository root: " + path + (basename(resolved) === ".git" ? "." + SCRATCH_NEXT : ""),
            name: "destructive-path",
          });
          if (root !== null) return root;
        }
      }
    }
  }
  if (script !== null) script.push(...written.map((w) => w.path));
  const shared = script === null ? shellWritesShared(host, written) : null;
  if (shared !== null) return shared;
  const home = script === null ? shellEditsHome(host, written) : null;
  if (home !== null) return home;
  const said: string[] = [...notes];
  if (nodes.length > 0) {
    const progs = Array.from(new Set(nodes.map(([, p]) => p))).sort().join(", ");
    const names = Array.from(new Set(nodes.map(([n]) => n))).sort().join(", ");
    said.push(
      "[fleet file-write] " +
        progs +
        " on node " +
        names +
        " passes: a node is not the hub, and judge.node_host_writes is allow (set it to refuse to judge node writes as the hub's).",
    );
  }
  if (machines.length > 0) {
    const sorted = (of: readonly string[]): string => Array.from(new Set(of)).sort().join(", ");
    said.push(
      "[fleet file-write] " + sorted(machines.map(([, p]) => p)) + " on " + sorted(machines.map(([m]) => m)) +
        " passes: the owner opened this machine's system configuration to the agents on the Guards page (judge.administered_hosts).",
    );
  }
  if (hub.length > 0) said.push(hubNote(hub));
  if (unsettled.length > 0) {
    const loose = unsettledNote(host, unsettled);
    said.push(loose.text);
    return { kind: "note", text: said.join(" "), effects: [loose.effect] };
  }
  return said.length > 0 ? { kind: "note", text: said.join(" ") } : null;
}

/** The shell entry point: `_shell_writes`' posture preface, then `shell_write(call)`. */
function judgeShell(facts: Facts, host: Host): Verdict {
  const tool = facts.tool ?? "";
  const read = host.fact("shell.parse");
  for (const command of [...read.commands, ...(bracesOpened(host, read, facts.cwd)?.commands ?? [])]) {
    if (command.origin === "remote") continue; // call.local(): a remote shell's text is not this machine's local write.
    const targets: { readonly text: string; readonly dynamic: boolean }[] = [];
    for (const [op, word] of command.redirects) if (WRITE_OPS.includes(op)) targets.push(word);
    if (command.program === "tee") for (const word of command.args) if (!word.text.startsWith("-")) targets.push(word);
    // A name whose folder cannot be said is judged by itself (`unsure`), beside the last cd the text spells.
    const known = command.cwds && command.cwds.length > 0 ? command.cwds : [command.cwd, null];
    for (const [word, cwd] of targets.flatMap((w) => known.map((d) => [w, d] as const))) {
      const [path, unsure] = shellTarget(word, cwd);
      if (path === null) {
        const why = unsure === null ? null : postureName(unsure, tool);
        const unsaid = why === null ? null : stands({ kind: "refuse", reason: why, name: "owner-posture" });
        if (unsaid !== null) return unsaid;
        continue;
      }
      const said = posture(path, tool);
      const owners = said === null ? null : stands({ kind: "refuse", reason: said, name: "owner-posture" });
      if (owners !== null) return owners;
    }
  }
  return bracedWrite(facts, host, read) ?? ABSTAIN;
}

/** The file-tool entry point: `_target`, then the pipeline in Python's EXACT order, short-circuiting on the first refusal. */
function judgeFile(facts: Facts, host: Host): Verdict {
  const path = facts.target ?? "";
  if (!path) return ABSTAIN; // `_target` named nothing: the call writes nothing this rung reads.
  const cwd = facts.cwd;
  const tool = facts.tool ?? "";
  const boundary = isProtected(host, path, cwd, true, true, true);
  const system = boundary === HUB_SYSTEM;
  if (boundary && !system) return boundary;
  // `isProtected` resolved `cwd` (via payload or `caller.cwd`) or failed closed before getting here.
  const base = cwdOf(host, cwd);
  const given = tool === "Write" || tool === "Edit" || tool === "MultiEdit" ? host.fact("payload", "tool_input") : null;
  const inputs: { readonly [key: string]: Json } =
    given !== null && typeof given === "object" && !Array.isArray(given) ? (given as { readonly [key: string]: Json }) : {};
  let content: string | null = null;
  // A Write past the payload fact's cap comes as its content's head with the whole one's measures beside it (host.d.ts
  // `payload`): the staging size and the instruction line count read those, as Python read the whole text.
  let cut: { readonly bytes: number; readonly lines: number } | null = null;
  if (tool === "Write" && inputs["content"] !== undefined && inputs["content"] !== null) {
    if (typeof inputs["content"] !== "string") throw new TypeError("a Write's content is not a string");
    if (inputs["content_cut"] === true) {
      const bytes = inputs["content_bytes"];
      const lines = inputs["content_lines"];
      if (typeof bytes !== "number" || typeof lines !== "number") throw new TypeError("a cut Write carries no measures");
      cut = { bytes, lines };
    } else {
      content = inputs["content"] as string;
    }
  }
  const editing = tool === "Edit" || tool === "MultiEdit";
  let cutEdits: number | null = null;
  if (editing && inputs["edits_cut"] === true) {
    if (typeof inputs["edits_bytes"] !== "number") throw new TypeError("a cut edit carries no measure");
    cutEdits = inputs["edits_bytes"];
  }
  const edits = editing && cutEdits === null ? editsOf(inputs, tool) : null;
  let size: number | null = null;
  const absolute = realpath(host, join(base, path));
  if (edits !== null && casefold(absolute).split("/").includes("staging")) {
    size = editSize(host, absolute, edits);
  }
  const staging = stagingDump(host, path, base, content, cut === null ? size : cut.bytes, false, cutEdits);
  if (staging) return staging;
  const growth = instructionGrowth(host, path, base, content, edits, false, cut === null ? null : cut.lines, cutEdits);
  if (growth) return growth;
  const said = posture(path, tool);
  const owners = said === null ? null : stands({ kind: "refuse", reason: said, name: "owner-posture" });
  if (owners !== null) return owners;
  const top = sharedTop(host, path, base);
  const shared = top !== null ? admitShared(host, top, path) : null;
  if (shared !== null) return shared;
  const home = editsHome(host, [absolute]);
  if (home !== null) return home;
  const behind = laneBehind(host, absolute);
  if (behind !== null) return { kind: "note", text: (system ? hubNote([tool]) + " " : "") + behind.text, effects: [behind.effect] };
  return system ? { kind: "note", text: hubNote([tool]) } : ABSTAIN;
}

/** The MCP entry point: an MCP server's tool, whose arguments are that server's own schema. Its file (any of the keys
 *  servers name one by, facts.target) is judged exactly as a file tool's path is; the text it writes is judged by the
 *  staging and instruction checks a shell write's body meets; and code it hands to a runner is read as a script, so
 *  the commands it spawns meet the shell judgement. A read-only server tool names a path with no text and passes. */
function judgeMcp(facts: Facts, host: Host): Verdict {
  const tool = facts.tool ?? "";
  const path = facts.target ?? "";
  const given = host.fact("payload", "tool_input");
  const inputs: { readonly [key: string]: Json } =
    given !== null && typeof given === "object" && !Array.isArray(given) ? (given as { readonly [key: string]: Json }) : {};
  const workdir = typeof inputs["workdir"] === "string" && inputs["workdir"].trim() !== "" ? inputs["workdir"].trim() : null;
  const mcpCwd = workdir ? (workdir.startsWith("/") ? workdir : facts.cwd ? join(facts.cwd, workdir) : workdir) : facts.cwd;
  const bodies = mcpSpawnBodies(inputs);
  let code: Verdict | null = null;
  let bodyHubSystem = false;
  if (bodies.length > 0) {
    const bodyWritten: string[] = [];
    for (const body of bodies) {
      for (const [target, removal] of programTextWrites(body)) {
        const boundary = isProtected(host, target, mcpCwd, true) ?? (removal ? takesKept(host, [target], mcpCwd) : null);
        if (boundary === HUB_SYSTEM) {
          bodyHubSystem = true;
        } else if (boundary) {
          return boundary;
        }
        bodyWritten.push(realpath(host, join(cwdOf(host, mcpCwd), target)));
        if (!removal) {
          const staging = stagingDump(host, target, mcpCwd, null, null, false, null);
          if (staging) return staging;
          const growth = instructionGrowth(host, target, mcpCwd, null, null, false, null, null);
          if (growth) return growth;
        }
      }
    }
    if (bodyWritten.length > 0) {
      const bodyShared = writesShared(host, bodyWritten);
      if (bodyShared !== null) return bodyShared;
    }
    const commands: ShellCommand[] = [];
    const settled: string[] = [];
    const cwd = mcpCwd ?? "/";
    const home = host.fact("env", "HOME");
    for (const body of bodies) {
      const read = host.fact("shell.python", { code: body, cwd, home: typeof home === "string" ? home : "" });
      if (read === null || typeof read !== "object" || !Array.isArray(read)) {
        settled.push(body);
        continue;
      }
      for (const command of read) commands.push(command as unknown as ShellCommand);
    }
    if (commands.length > 0) code = bracedWrite(facts, host, { commands, scripts: [] } as unknown as ShellRead, 1);
    if (code !== null && code.kind === "refuse") return code;
    if (settled.length > 0) {
      // The code could not be read: an MCP tool that runs code is a write vector, so its unread body is unsettled,
      // not passed. The note names the tool and what was left.
      const note: Verdict = {
        kind: "note",
        text: "[fleet file-write] " + tool + " hands code to a runner that could not be read for the files it writes: " +
          "judge it by the tool's own manifest, or write through a file tool.",
      };
      return code !== null && code.kind === "note" ? { kind: "note", text: code.text + " " + note.text } : note;
    }
  }
  if (!path) return code ?? (bodyHubSystem ? { kind: "note", text: hubNote([tool]) } : ABSTAIN);
  const text = mcpWrittenText(inputs);
  // A tool that names a path and writes nothing (a read, a stat, a list) is not a write of it, except a removal:
  // `delete`/`remove`/`unlink` takes the path away.
  const removal = typeof inputs[MCP_REMOVAL_KEY] === "string" && MCP_REMOVALS.includes(casefold(inputs[MCP_REMOVAL_KEY] as string));
  if (text === null && !removal) return code ?? (bodyHubSystem ? { kind: "note", text: hubNote([tool]) } : ABSTAIN);
  const boundary = isProtected(host, path, mcpCwd, true) ?? (removal ? takesKept(host, [path], mcpCwd) : null);
  const system = boundary === HUB_SYSTEM;
  if (boundary && !system) return boundary;
  if (text !== null) {
    const staging = stagingDump(host, path, mcpCwd, text, null, false, null);
    if (staging) return staging;
    const growth = instructionGrowth(host, path, mcpCwd, text, null, false, null, null);
    if (growth) return growth;
  }
  const mcpShared = writesShared(host, [realpath(host, join(cwdOf(host, mcpCwd), path))]);
  if (mcpShared !== null) return mcpShared;
  if (code !== null) return code;
  return system || bodyHubSystem ? { kind: "note", text: hubNote([tool]) } : ABSTAIN;
}

/** The written text of an MCP call, flattened, or null when it holds none (a read, a stat, a list). An `action` of
 *  create_file/edit_file/apply_patch/write is itself a write's word: a server that names its file by a key not in
 *  MCP_TEXT_KEYS still writes, so the call is judged on its path with an empty text. */
function mcpWrittenText(inputs: { readonly [key: string]: Json }): string | null {
  for (const key of MCP_TEXT_KEYS) {
    const held = inputs[key];
    if (held === undefined || held === null) continue;
    if (typeof held === "string") return held;
    return JSON.stringify(held);
  }
  const action = inputs["action"];
  if (typeof action === "string" && MCP_WRITE_ACTIONS.some((a) => casefold(action).includes(a))) return "";
  return null;
}

/** The code an MCP call hands to a runner: its `code`, or a script key beside a `language`. */
function mcpSpawnBodies(inputs: { readonly [key: string]: Json }): string[] {
  const out: string[] = [];
  const code = inputs["code"];
  const language = typeof inputs["language"] === "string";
  // `code` is code when the call says so (`language`) or holds a program, not prose or a search pattern.
  if (typeof code === "string" && code.trim() !== "" && (language || CODE_SHAPE.test(code))) out.push(code);
  if (language) {
    for (const key of ["source", "script", "body", "command"]) {
      const held = inputs[key];
      if (typeof held === "string" && held.trim() !== "") {
        out.push(held);
        break;
      }
    }
  }
  return out;
}

export function judge(facts: Facts, host: Host): Verdict {
  PASSED_OVER = facts.passed_over ?? [];
  CALL_MEMO = {
    realpath: new Map(),
    stat: new Map(),
    missing: new Set(),
    setting: new Map(),
    repoRoot: new Map(),
    envHome: undefined,
  };
  try {
    const tool = facts.tool ?? "";
    if (SHELL_TOOLS.includes(tool)) return judgeShell(facts, host);
    if (tool.startsWith(MCP_PREFIX)) return judgeMcp(facts, host);
    return judgeFile(facts, host);
  } catch (raised) {
    if (raised !== null && typeof raised === "object") {
      if (typeof (raised as FailClosed).failClosed === "string") {
        return { kind: "refuse", reason: (raised as FailClosed).failClosed, name: (raised as FailClosed).name };
      }
      if (typeof (raised as Deferral).deferral === "string") {
        return { kind: "cannot_decide", why: "not_moved:" + (raised as Deferral).deferral };
      }
    }
    throw raised;
  } finally {
    CALL_MEMO = null;
    PROTECT_SHAPES = null;
    PROTECT_PARENT = null;
  }
}
