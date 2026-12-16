// fleetd/hooks/rungs/force_push.py as a hosted rule: the trunk, a push that rewrites or deletes it. A forced push whose
// target the rule cannot read is unsettled: a note and a friction_record effect, never a refusal (owner 12-02).
//
// Ported by hand, line for line. The Python rung reads the call's shell twice: the commands of its forge CLIs, and its
// git pushes through the rung's git helper (_git.git, _git.wants_help, _git.push_words, _git.head). The helper's reads
// are the host's `git.calls` and `git.head` facts (rust/crates/fleetd-rulehost/RULES.md): the rule asks them and never
// re-implements them. The forge commands come from `shell.parse`, asked only where a forge CLI is configured; Python
// takes the reading for its own reasons even where none is.
//
// Python's `re` and a JS RegExp disagree where a guard is probed, so the one pattern here is written as Python's means it:
//   \b         a boundary on [\p{L}\p{N}_], Python's Unicode \w (JS \b and \w are ASCII-only, also under /u)
//   re.escape  the characters Python's re.escape escapes, which are the ones a pattern means specially
// The pattern is built at run time from the trunk names, as Python builds it, so tests.parity.regex_parity reads none
// of it: tests/parity/test_rulehost_binding.py holds it on the inputs where the two disagree.
//
// A setting or a fact that is not the shape the Python rung reads throws: the host answers cannot_decide, and the
// judge lets the call go on with its unsettled note and row, as it does for every rung that cannot settle.
import type { Effect, Facts, GitCall, GitHead, Host, Json, RungDescriptor, ShellWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "force-push",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:judge.trunk_branches", "setting:judge.forge_clis", "shell.parse", "git.calls", "git.head",
    "friction.bypass_prefix", "payload:session_id",
  ],
  effects: ["friction_record"],
};

/** One part of the call the rule could not read: (branch, why). */
type Unsettled = readonly [string, string];

/** `judge.unsettled`: one note line, and the `friction_record` effect of its count. */
function unsettledVerdict(host: Host, unsettled: readonly Unsettled[]): Verdict {
  const reason = String(host.fact("friction.bypass_prefix")) + "guard-unsettled." + descriptor.id;
  const session = host.fact("payload", "session_id");
  const effect: Effect = {
    op: "friction_record",
    args: { guard: "argv-guard", reason, session: typeof session === "string" ? session : null, facts: { branch: unsettled[0][0] } },
  };
  return {
    kind: "note",
    text: "[fleet argv-guard] NOTE: " + descriptor.id + " could not settle this call (" + unsettled.map((u) => u[1]).join("; ") +
      "); call allowed, an unsettled guard never refuses. Counted as " + reason + ".",
    effects: [effect],
  };
}

const FORCE: readonly (readonly [string, number])[] = [
  ["--force", 5], ["--force-with-lease", 9], ["--force-if-includes", 9], ["--mirror", 3], ["--delete", 5], ["--prune", 5],
];
const HEADS = "refs/heads/";
const ABSTAIN: Verdict = { kind: "abstain" };

/** Python's `\b` at a place: exactly one of the characters either side is a word character. */
const BOUNDARY = "(?:(?<=[\\p{L}\\p{N}_])(?![\\p{L}\\p{N}_])|(?<![\\p{L}\\p{N}_])(?=[\\p{L}\\p{N}_]))";

function words(value: Json, key: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) throw new TypeError(key + " is not a list of words");
  return value as readonly string[];
}

function object(value: Json, why: string): { readonly [key: string]: Json } {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw new TypeError(why);
  return value as { readonly [key: string]: Json };
}

function word(value: Json, where: string): ShellWord {
  const row = object(value, where + " is not a shell word");
  if (typeof row.text !== "string" || typeof row.dynamic !== "boolean") throw new TypeError(where + " is not a shell word");
  return { text: row.text, dynamic: row.dynamic };
}

function gitCall(value: Json): GitCall {
  const row = object(value, "git.calls holds a push that is not one git command");
  if (typeof row.verb !== "string" || typeof row.help !== "boolean" || (row.at !== null && typeof row.at !== "string") ||
      !Array.isArray(row.rest) || row.push === null) {
    throw new TypeError("git.calls holds a push that is not one git command");
  }
  const push = object(row.push, "git.calls holds a push without its push words");
  if (!Array.isArray(push.flags) || !Array.isArray(push.positional)) throw new TypeError("git.calls holds a push without its push words");
  return {
    at: row.at as string | null, verb: row.verb, rest: row.rest.map((w) => word(w, "git.calls rest")), help: row.help,
    push: { flags: words(push.flags, "git.calls push flags"), positional: push.positional.map((w) => word(w, "git.calls push positional")) },
  };
}

function head(value: Json): GitHead {
  const row = object(value, "git.head did not answer a git directory and a branch");
  const gitdir: Json = row.gitdir, branch: Json = row.branch;
  if ((gitdir !== null && typeof gitdir !== "string") || (branch !== null && typeof branch !== "string")) {
    throw new TypeError("git.head did not answer a git directory and a branch");
  }
  return { gitdir: gitdir as string | null, branch: branch as string | null };
}

function says(target: string): Verdict {
  return {
    kind: "refuse",
    reason:
      "a forced or deleting push to " + target + ". Other seats' work is on trunk, and this push can drop it. " +
      "Merge up and push plainly; a lane branch may be forced when the push names that branch.",
  };
}

/** Python's re.escape, for a pattern under /u: what it does not escape, it leaves, and so does this. */
function escaped(text: string): string { return text.replace(/[\\^$.*+?()[\]{}|/]/g, "\\$&"); }

/** Unambiguous git long-option prefix match (ignoring `=...` value). */
function longPrefix(flag: string, full: string, minLen: number): boolean {
  const eq = flag.indexOf("=");
  const name = eq < 0 ? flag : flag.slice(0, eq);
  return name.length >= minLen && name.length <= full.length && full.startsWith(name);
}

/** Track `-n`/`--dry-run` vs `--no-dry-run` left-to-right over `git push` flags (already stopped at `--`). */
function isDryRun(flags: readonly string[]): boolean {
  let dry = false;
  for (const t of flags) {
    if (longPrefix(t, "--dry-run", 4)) dry = true;
    else if (longPrefix(t, "--no-dry-run", 7)) dry = false;
    else if (t.startsWith("-") && !t.startsWith("--")) {
      for (const ch of t.slice(1)) { if (ch === "o") break; if (ch === "n") dry = true; }
    }
  }
  return dry;
}

function forces(flags: readonly string[]): boolean {
  for (const t of flags) {
    if (t.startsWith("--")) { if (FORCE.some(([full, minLen]) => longPrefix(t, full, minLen))) return true; }
    else if (t.startsWith("-")) {
      for (const ch of t.slice(1)) { if (ch === "o") break; if (ch === "f" || ch === "d") return true; }
    }
  }
  return false;
}

/** Raw-text check used only when `shell.parse().unread !== null` (same pattern as `credential_read.ts:908`). */
function couldBePush(command: string | null, forge: readonly Json[]): boolean {
  return command !== null && (/\bpush\b/i.test(command) || forge.some((c) => typeof c === "string" && c !== "" && command.includes(c)));
}

export function judge(facts: Facts, host: Host): Verdict {
  const trunk = words(host.fact("setting", "judge.trunk_branches"), "judge.trunk_branches");
  const forge = host.fact("setting", "judge.forge_clis");
  if (!Array.isArray(forge)) throw new TypeError("judge.forge_clis is not a list");
  let shellUnread: string | null = null, shellRead = false;
  if (forge.length > 0) {
    const onTrunk = new RegExp("refs/heads/(?:" + trunk.map(escaped).join("|") + ")" + BOUNDARY, "u");
    const parsed = host.fact("shell.parse");
    shellRead = true;
    shellUnread = parsed.unread;
    for (const c of parsed.commands) {
      if (c.origin === "remote" || !forge.includes(c.program)) continue;
      const args = c.args.map((w) => w.text);
      if (args.length > 0 && args[0] === "api" && args.some((w) => w.includes("force")) && args.some((w) => onTrunk.test(w))) {
        return { kind: "refuse", reason: "this `" + c.program + " api` call force-moves a trunk branch. Trunk only moves by a plain push." };
      }
    }
  }
  const unsettled: Unsettled[] = [];
  const calls = host.fact("git.calls", { verbs: ["push"] }) as unknown as Json;
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  for (const entry of calls) {
    const call = gitCall(entry);
    if (call.help) continue;
    if (call.push === null) throw new TypeError("git.calls holds a push without its push words");
    const flags = call.push.flags, specs = call.push.positional.slice(1);
    if (isDryRun(flags)) continue;
    const forced = forces(flags) || specs.some((w) => w.text.startsWith(":") || w.text.startsWith("+"));
    if (!forced) continue;
    if (flags.some((t) => longPrefix(t, "--mirror", 3) || longPrefix(t, "--all", 4) || longPrefix(t, "--branches", 3))) {
      return { kind: "refuse", reason: "`git push --mirror` or `--all` with force rewrites every branch, trunk with them." };
    }
    const targets: string[] = [];
    for (const w of specs) {
      if (w.dynamic) { unsettled.push(["dynamic-target", "a forced push to a target the shell has yet to expand"]); continue; }
      const plus = w.text.replace(/^\++/, ""), cut = plus.lastIndexOf(":"), dst = cut < 0 ? plus : plus.slice(cut + 1);
      targets.push(dst.startsWith(HEADS) ? dst.slice(HEADS.length) : dst);
    }
    let aimed = targets;
    if (specs.length === 0 || aimed.includes("HEAD")) {
      const branch = call.at ? head(host.fact("git.head", call.at) as unknown as Json).branch : null;
      if (branch === null) {
        unsettled.push(["unnamed-target", "a forced push to a target this call doesn't name"]);
        aimed = aimed.filter((t) => t !== "HEAD");
      } else aimed = (aimed.length > 0 ? aimed : ["HEAD"]).map((t) => (t === "HEAD" ? branch : t));
    }
    for (const dst of aimed) if (trunk.includes(dst)) return says(dst);
  }
  if (unsettled.length > 0) return unsettledVerdict(host, unsettled);
  if (!shellRead && couldBePush(facts.command, forge)) shellUnread = host.fact("shell.parse").unread;
  if (shellUnread !== null && couldBePush(facts.command, forge)) return { kind: "cannot_decide", why: "force_push: shell unread (" + shellUnread + ")" };
  return ABSTAIN;
}
