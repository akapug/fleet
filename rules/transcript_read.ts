// Ported by hand, branch for branch: the cheap two-`in` gate over the command text and the call's cwd, the skip of the
// right tools (`fleet`/`fab` and `cv` itself), the first local command that names a transcript home, and the reader
// with no path of its own that reads the directory it runs in.
//
// NO PATTERN IS COPIED: the rung's own `in` and `startswith` are the rule's own, and the only text test is the marker
// list's `in`.
//
// Once-per-context latch: pure read-only `door.said` + atomic `mark_scope_note` effect (same contract as `door_notes.ts`).
import type { Effect, Facts, Host, Json, RungDescriptor, ShellCommand, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "transcript-read",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["setting:door.line_bytes", "shell.parse", "transcript.inside", "door.said", "payload:session_id", "payload:agent_id"],
  effects: ["mark_scope_note"],
};

/** The programs whose output is transcript bytes: a search is answered with `cv search`, a read with `cv show`/`cv cat`. */
const SEARCH: readonly string[] = ["rg", "grep", "egrep", "fgrep", "ugrep", "ag", "ack"];
const READ: readonly string[] = ["cat", "head", "tail", "less", "more", "bat", "jq", "sed", "awk", "strings", "zcat",
  "nl", "tac", "xxd", "od", "wc", "sort", "uniq", "cut", "python", "python3", "python3.14", "perl", "ruby", "node"];

/**
 * The words a command must carry before the roots are expanded: a transcript home's own directory names. Kept to the
 * homes themselves, so a command naming an ordinary `projects/` or `sessions/` dir pays no lookup.
 */
const MARKERS: readonly string[] = ["/.claude", "/.codex", "/.claude-homes/", "/.codex-homes/"];
/** The door latch this line spends, once per context. */
const LATCH = "door.cv.transcript-read";
const SEARCH_LINE =
  "[fleet cv] that greps a transcript by hand. `cv search QUERY` finds it across every session; " +
  "`cv show <id> --kind prompt,answer` reads one. `cv --help` lists the rest.";
const READ_LINE =
  "[fleet cv] that reads a transcript by hand. `cv show <id>` prints a session, `cv cat <id> <tool_use_id>` one " +
  "call; `cv search QUERY` finds it. `cv --help` lists the rest.";

/** `home.CLI_NAMES`: the right tools, which the rung never answers (they read a transcript on purpose). */
const CLI_NAMES: readonly string[] = ["fab", "fleet"];

/** The command's local form: `call.local()` drops a remote shell's text. */
function local(commands: readonly ShellCommand[]): readonly ShellCommand[] {
  return commands.filter((c) => c.origin !== "remote");
}

/** Python's str.isspace() set: what `str.split()` splits on and `str.strip()` trims. */
const PY_S = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_S + "+|" + PY_S + "+$", "g");
const PY_RUNS = new RegExp(PY_S + "+");
const ELLIPSIS = "…";

function utf8(cp: number): number {
  return cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
}

/** `door_notes.fit(text, cap)`: one line under `cap` UTF-8 bytes, cut at a word and marked with an ellipsis when cut. */
function fit(raw: string, cap: number): string {
  const text = raw.replace(PY_STRIP, "").split(PY_RUNS).filter((w) => w !== "").join(" ");
  const chars = Array.from(text);
  const size = chars.reduce((n, ch) => n + utf8(ch.codePointAt(0) as number), 0);
  if (size <= cap) return text;
  // bytes[:cap - 3], decoded with the partial last character dropped; a negative end counts from the end, as Python's.
  let end = cap - 3;
  if (end < 0) end = Math.max(0, size + end);
  const cut: string[] = [];
  let used = 0;
  for (const ch of chars) {
    const n = utf8(ch.codePointAt(0) as number);
    if (used + n > end) break;
    cut.push(ch);
    used += n;
  }
  const space = cut.lastIndexOf(" ");
  const kept = space > Math.floor(cut.length / 2) ? cut.slice(0, space) : cut;
  return kept.join("").replace(/[ ,;:]+$/, "") + ELLIPSIS;
}

/** `int(settings.get(key))`. */
function pyInt(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(/[^0-9+-]/g, ""));
  }
  throw new TypeError(key + " is not an integer: " + JSON.stringify(value));
}

export function judge(facts: Facts, host: Host): Verdict {
  try {
    return decide(facts, host);
  } catch (_err) {
    // The rung's own blanket `except Exception: return None`: a note rung that raises is a cant-tell row on every call,
    // so a shape this rule cannot read is no note at all, never a refusal and never a fact-fault.
    return { kind: "abstain" };
  }
}

/** Every folder a command may run in, the caller's last. `cwds` names them; where it cannot (a cd to an expansion, in a
 *  loop, in a function) the last cd spelled and the caller's own are judged. */
function foldersOf(c: ShellCommand, callCwd: string | null): readonly (string | null)[] {
  if (c.cwds && c.cwds.length > 0) return c.cwds;
  return c.cwd !== null && c.cwd !== callCwd ? [c.cwd, callCwd] : [callCwd];
}

function decide(facts: Facts, host: Host): Verdict {
  const command = facts.command;
  const cwd = facts.cwd;
  const text = (command ?? "") + "\n" + (cwd ?? "");
  // Python's `text.strip()` is false for "" and for runs of its own whitespace; a blank text has no marker, so the
  // marker test alone is the rung's `not text.strip() or not any(marker ...)`.
  if (!MARKERS.some((marker) => text.includes(marker))) return { kind: "abstain" };

  let line: string | null = null;
  for (const c of local(host.fact("shell.parse").commands)) {
    if (CLI_NAMES.includes(c.program) || c.program === "cv") continue;
    const isSearch = SEARCH.includes(c.program);
    const isRead = READ.includes(c.program);
    const folders = foldersOf(c, cwd);
    for (const w of c.args) {
      if (w.dynamic || w.text.startsWith("-")) continue;
      if (folders.some((dir) => host.fact("transcript.inside", w.text, dir))) {
        line = isSearch ? SEARCH_LINE : READ_LINE;
        break;
      }
    }
    if (line) break;
    // A reader or search with no path of its own reads the directory it runs in.
    if ((isSearch || isRead) && folders.some((dir) => dir !== null && host.fact("transcript.inside", dir, null))) {
      line = isSearch ? SEARCH_LINE : READ_LINE;
      break;
    }
  }
  if (!line) return { kind: "abstain" };
  const fitted = fit(line, pyInt(host.fact("setting", "door.line_bytes"), "door.line_bytes"));
  if (host.fact("door.said", { steer: LATCH })) return { kind: "abstain" };
  const rawSid = host.fact("payload", "session_id");
  const sid = typeof rawSid === "string" ? rawSid.trim() : "";
  const rawAgent = host.fact("payload", "agent_id");
  const agent = typeof rawAgent === "string" && rawAgent.trim() ? rawAgent.trim() : null;
  if (!fitted) return { kind: "abstain" };
  const effects: Effect[] = sid ? [{ op: "mark_scope_note", args: { session: sid, agent, steer: LATCH } }] : [];
  return effects.length > 0 ? { kind: "note", text: fitted, effects } : { kind: "note", text: fitted };
}
