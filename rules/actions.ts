// fleetd/hooks/rungs/actions.py as a hosted rule: a GitHub Actions run or workflow file needs the owner's word.
//
// Ported by hand, line for line, in the rung's own order of reads: the override list, then the forge CLIs' commands of the
// call, then the commands' redirects and `tee` targets. Two reads are the world's and are facts: `registry.project` is
// `registry.project_for_cwd(c.cwd)` (the registry's longest-prefix law), asked only where `_admitted_run` asks it, and the
// settings are settings. The command's own reading is `shell.parse`, the host's one reading of the text, which also
// carries the `bound` names an override may lift.
//
// NOT EXPRESSED: nothing. This rung's work is its refusal and reads only; it writes no state.
//
// STUB-BACKED (Gate 6b): `registry.project` has no Rust reader yet (answered from the fixture, not the host). This rule
// may be committed and LANDED, but its EVENT MUST NOT BE FLIPPED LIVE onto this rule until `registry.project` has a Rust
// reader. A stub is good enough to prove the port, never to route the event.
import type { Facts, Host, Json, RungDescriptor, ShellCommand, ShellRead, ShellReadWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "actions",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:judge.actions_override",
    "setting:judge.forge_clis",
    "setting:argv_guard.actions_workflow_runs",
    "shell.parse",
    "registry.project",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** `gh workflow run`'s value options, including the inherited repository selector. */
const RUN_VALUE_FLAGS: readonly string[] = ["--ref", "-r", "--field", "-F", "--raw-field", "-f", "--repo", "-R"];
/** The two-word starts the rung refuses, as Python's `words[:2] in (...)`. */
const STARTS: readonly string[][] = [["workflow", "run"], ["workflow", "enable"], ["run", "rerun"]];
/** The methods an `api` call posts with, as a bare word. */
const METHODS: readonly string[] = ["POST", "PUT", "PATCH", "DELETE"];
/** The method flags an `api` call posts with, as a prefix of the word. */
const METHOD_FLAGS: readonly string[] = ["-XP", "-XD", "--method=P", "--method=D"];

function strings(value: Json, key: string): string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) {
    throw new TypeError(key + " is not a list of words");
  }
  return value as string[];
}

/** Python's `needle in overrides`: membership in a list, a substring of a string, a throw on anything else. */
function names(overrides: Json, needle: string): boolean {
  if (Array.isArray(overrides)) return overrides.some((item) => item === needle);
  if (typeof overrides === "string") return overrides.includes(needle);
  throw new TypeError("judge.actions_override is not a list of names: " + JSON.stringify(overrides));
}

/** Python's `overrides[0]`: the first element of a list, the first code point of a string, a throw on anything else. */
function first(overrides: Json): string {
  if (Array.isArray(overrides) && overrides.length > 0 && typeof overrides[0] === "string") return overrides[0];
  if (typeof overrides === "string" && overrides.length > 0) return Array.from(overrides)[0];
  throw new RangeError("judge.actions_override names no admitted spelling: " + JSON.stringify(overrides));
}

/** `call.programs(*names)`: the call's commands that run on this machine under one of `names`. */
function programs(read: ShellRead, names_: readonly string[]): ShellCommand[] {
  return read.commands.filter((c) => c.origin !== "remote" && names_.includes(c.program));
}

/** Python's `os.path.basename` on a POSIX path: the text after the last `/`, `""` when it ends in one. */
function basename(path: string): string {
  const cut = path.lastIndexOf("/");
  return cut < 0 ? path : path.slice(cut + 1);
}

/** `_literal_word(w)`: nothing about this word is left for the shell to settle or expand. */
function literalWord(w: ShellReadWord): boolean {
  return !(w.dynamic || w.glob || w.literal_prefix !== null);
}

/** `_bound_override(call, overrides)`, which Python writes `any(bound.get(o.partition("=")[0]) == o.partition("=")[2]
 * for o in overrides)`: `for o in a_string` walks its characters, so a string override is iterated code point by point. */
function boundOverride(read: ShellRead, overrides: Json): boolean {
  let list: readonly string[];
  if (typeof overrides === "string") list = Array.from(overrides);
  else if (Array.isArray(overrides) && overrides.every((item) => typeof item === "string")) list = overrides as string[];
  else throw new TypeError("judge.actions_override is not a list of names");
  for (const o of list) {
    const eq = o.indexOf("=");
    const key = eq < 0 ? o : o.slice(0, eq);
    const value = eq < 0 ? "" : o.slice(eq + 1);
    // `bound.get(key)` is None when absent; a JS absent key is undefined, which equals no string.
    if (key in read.bound && read.bound[key] === value) return true;
  }
  return false;
}

/** `_admitted_run(call, c)`, asking the registry for the command's project and the runs setting where Python asks them. */
function admittedRun(host: Host, read: ShellRead, c: ShellCommand): boolean {
  const args = c.args;
  if (read.cwd_unsettled || c.cwd_unsettled) return false;
  if (args.length < 2 || args[0].text !== "workflow" || args[1].text !== "run") return false;
  if (!literalWord(args[0]) || !literalWord(args[1])) return false;
  let operand = "";
  let i = 2;
  let options = true;
  while (i < args.length) {
    const w = args[i];
    if (w.split || w.glob) return false;
    const text = w.text;
    if (options && text === "--" && literalWord(w)) {
      options = false;
      i += 1;
      continue;
    }
    if (options && text.startsWith("-") && text !== "-") {
      const eq = text.indexOf("=");
      const flag = eq < 0 ? text : text.slice(0, eq);
      if (eq >= 0 && RUN_VALUE_FLAGS.concat(["--json"]).includes(flag) &&
          (w.literal_prefix === null || w.literal_prefix.startsWith(flag + "="))) {
        i += 1; // --ref="$BR" stays one value, even when empty
        continue;
      }
      if (literalWord(w) && text === "--json") {
        i += 1; // boolean: its JSON comes from stdin
        continue;
      }
      if (literalWord(w) && RUN_VALUE_FLAGS.includes(text)) {
        if (i + 1 >= args.length || args[i + 1].split || args[i + 1].glob) return false;
        i += 2; // --ref "$BR" consumes exactly one word
        continue;
      }
      if (RUN_VALUE_FLAGS.includes(text.slice(0, 2)) && text.length > 2 &&
          (w.literal_prefix === null || w.literal_prefix.length > 2)) {
        i += 1; // attached short value, e.g. -rmain or -fx=1
        continue;
      }
      return false; // unknown or unsettled option shape
    }
    if (!literalWord(w)) return false;
    operand = text;
    break;
  }
  if (!operand || !c.cwd) return false;
  const project = host.fact("registry.project", c.cwd);
  if (project !== null && typeof project !== "string") throw new TypeError("registry.project is not a name");
  if (!project) return false;
  const admitted: Set<string> = new Set();
  for (const e of strings(host.fact("setting", "argv_guard.actions_workflow_runs"), "argv_guard.actions_workflow_runs")) {
    const at = e.indexOf(":");
    if (at >= 0 && e.slice(0, at) === project) admitted.add(e.slice(at + 1));
  }
  return admitted.has(operand) || admitted.has(basename(operand));
}

/** `_write_targets(call)`: every redirect's target and every literal `tee` argument of the call's local commands. */
function writeTargets(read: ShellRead): ShellReadWord[] {
  const out: ShellReadWord[] = [];
  for (const c of read.commands) {
    if (c.origin === "remote") continue;
    for (const pair of c.redirects) {
      if (pair[0] === ">" || pair[0] === ">>" || pair[0] === ">|" || pair[0] === "<>") out.push(pair[1]);
    }
    if (c.program === "tee") {
      for (const w of c.args) {
        if (!w.text.startsWith("-")) out.push(w);
      }
    }
  }
  return out;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const overrides = host.fact("setting", "judge.actions_override");
  const forge = strings(host.fact("setting", "judge.forge_clis"), "judge.forge_clis");
  const read = host.fact("shell.parse");
  for (const c of programs(read, forge)) {
    let lifted = false;
    if (overrides !== null && typeof overrides === "object" && !Array.isArray(overrides)) {
      throw new TypeError("judge.actions_override is not a list of names");
    }
    for (const name of Object.keys(c.assigns)) {
      if (names(overrides, name + "=" + c.assigns[name].text)) lifted = true;
    }
    if (lifted || boundOverride(read, overrides)) continue;
    const args = c.args.map((w) => w.text);
    const help = c.args.some((w) => w.text === "-h" || w.text === "--help");
    if (help || admittedRun(host, read, c)) continue;
    const starts = args.length >= 2 && STARTS.some((s) => s[0] === args[0] && s[1] === args[1]);
    const posts = args.length > 0 && args[0] === "api" && args.some((w) => w.includes("/actions/")) &&
      args.some((w) => METHODS.includes(w) || METHOD_FLAGS.some((flag) => w.startsWith(flag)));
    if (starts || posts) {
      return {
        kind: "refuse",
        reason:
          "this starts or changes a GitHub Actions run, and CI runs on our own nodes, never on GitHub's hosted runners. " +
          "A workflow the owner cleared takes " + first(overrides) + " at the front.",
      };
    }
  }
  for (const target of writeTargets(read)) {
    if (target.text.includes(".github/workflows/")) {
      return {
        kind: "refuse",
        reason: "this writes a GitHub Actions workflow (" + target.text + "), and CI runs on our own nodes.",
      };
    }
  }
  return ABSTAIN;
}
