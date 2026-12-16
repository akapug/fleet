// fleetd/hooks/rungs/stash_lane.py as a hosted rule: a bare `git stash pop`/`apply` in a lane worktree takes whatever is
// on top of the shared stash stack — another lane's work — and pops it into the wrong worktree as a conflict.
//
// Ported by hand, line for line. The rung's decision is pure given three reads of the world, each asked as a fact:
//   `git.calls`     the call's `git stash` commands, as `_git.git` finds them (the verb, its words, `-h`/`--help`);
//   `git.worktree`  `stash_lane._worktree(at)`: is `at` a linked worktree, and its HEAD's branch (`_git.head`);
//   `git.stash_top` `stash_lane._own_top_stash`'s read: the TOP stash entry's reflog subject (`git stash list --format=%gs`,
//                   first non-empty line, stripped).
// The rule never runs git and never reads a file: `git.worktree` and `git.stash_top` are the host's readers of those.
//
// NOT EXPRESSED: nothing. The rung's answer is a Refuse or nothing; it has no `caller.after`, writes no file and consumes
// no read. `_own_top_stash` runs `git stash list` in Python; that process is the fact's own read (`git.stash_top`), not a
// step the rule takes, so a replay of the fact reproduces the answer without spawning git.
//
// Python's `re` and a JS RegExp disagree where a guard is probed, so the two patterns are written as Python's means them:
//   \d   -> \p{Nd} under /u (Python's Unicode decimal digits)
//   \s   -> the space class below (U+001C..U+001F and U+0085 are whitespace to Python, not to JS)
//   \A..\Z -> ^..$(?![\s\S]) (`\Z` is end-of-string; a bare `$` also matches before one final \n)
// The patterns keep their Python names so tests.parity.regex_parity can name each port.
import type { GitCall, Facts, Host, Json, RungDescriptor, ShellWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "stash-lane",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["git.calls", "git.worktree", "git.stash_top"],
};

/** The verbs that take a stash off the stack (`stash_lane._TAKES`). */
const TAKES: readonly string[] = ["pop", "apply"];
/** The top of the stack under another name: `stash` and `refs/stash` are `stash@{0}` (`stash_lane._TOP`). */
const TOP: readonly string[] = ["stash", "refs/stash"];
/** `stash_lane._POSITION` = `\A(?:refs/)?stash@\{\d+\}\Z|\A\d+\Z`, anchored full. `\d` -> `\p{Nd}` `/u`; `\A`/`\Z` ->
 * `^`/`$(?![\s\S])` (`\Z` is end-of-string; a bare `$` also matches before one final `\n`). */
const POSITION = /^(?:(?:refs\/)?stash@\{\p{Nd}+\}|\p{Nd}+)$(?![\s\S])/u;
/** `stash_lane._STASH_ON` = `\A(?:(?:WIP|index|untracked files) on |On )([^\s:]+)`. `\s` is Python's whitespace class
 * (RULES.md), not JS's; `\A` -> `^`. */
const STASH_ON = /^(?:(?:WIP|index|untracked files) on |On )([^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000:]+)/u;

const ABSTAIN: Verdict = { kind: "abstain" };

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
  const row = object(value, "git.calls holds a stash that is not one git command");
  if (typeof row.verb !== "string" || typeof row.help !== "boolean" || (row.at !== null && typeof row.at !== "string") ||
      !Array.isArray(row.rest)) {
    throw new TypeError("git.calls holds a stash that is not one git command");
  }
  return {
    at: row.at as string | null,
    verb: row.verb,
    rest: row.rest.map((w) => word(w, "git.calls rest")),
    help: row.help,
    push: null,
  };
}

/** `stash_lane._named`: True by MESSAGE or sha, False by position or not at all, None unsettled. */
function named(words: readonly ShellWord[]): boolean | null {
  for (const item of words) {
    if (item.text === "--" || item.text.startsWith("-")) continue;
    if (item.dynamic) return null;
    return !(POSITION.test(item.text) || TOP.includes(item.text));
  }
  return false;
}

/** `true` when the TOP stash's subject names `branch` (the pop is the lane's own work); `false` when it does not; `null`
 * when the reader could not PROVE the subject (a non-files ref store, no reflog, an unreadable one), so the call must
 * defer to Python rather than read an unproven "" as another branch's entry and refuse a pop Python would allow. */
function ownTopStash(top: { readonly subject: string; readonly proven: boolean }, branch: string): boolean | null {
  if (!top.proven) return null;
  const match = STASH_ON.exec(top.subject);
  return match !== null && match[1] === branch;
}

export function judge(_facts: Facts, host: Host): Verdict {
  let unsure = false;
  const calls = host.fact("git.calls", { verbs: ["stash"] });
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  for (const entry of calls) {
    const call = gitCall(entry);
    if (call.rest.length === 0 || call.help) continue;
    const sub = call.rest[0];
    if (sub.dynamic) {
      unsure = true;
      continue;
    }
    if (!TAKES.includes(sub.text)) continue;
    if (call.at === null) {
      unsure = true;
      continue;
    }
    const tree = host.fact("git.worktree", call.at);
    if (!tree.linked) continue;
    const byName = named(call.rest.slice(1));
    if (byName === null) {
      unsure = true;
      continue;
    }
    if (byName) continue; // named by MESSAGE or sha: the safe path
    // A detached HEAD: `stash_lane._own_top_stash` returns False before it reads `git stash list`, so no `git.stash_top`
    // is asked and the pop refuses, as Python's `not _own_top_stash(at, None)` refuses.
    if (tree.branch === null) {
      return {
        kind: "refuse",
        reason:
          "`git stash " + sub.text + "` in " + call.at + " names no stash by MESSAGE, so it takes whatever is on top of " +
          "the shared stash stack — another lane's work — and pops it into this worktree. Refer to a stash by MESSAGE, " +
          "never `stash@{N}`: an index is a POSITION and shifts under everyone when any stash is dropped. Use " +
          "`git stash apply 'stash^{/uniquetag}'` or `git stash apply <sha>`, or set the work aside as a WIP commit. " +
          "`git stash push -m <tag>` is how the safe path creates one.",
      };
    }
    const own = ownTopStash(host.fact("git.stash_top", call.at), tree.branch);
    if (own === null) {
      // The reader could not PROVE the top entry (a reftable ref store, a missing or unreadable reflog): defer the whole
      // call to the Python rung, which runs `git stash list`, rather than read an unproven "" as another lane's work and
      // refuse a pop the rung would allow. `not_moved` is how a hosted rule hands a call to the old hook whole; a plain
      // `cannot_decide` would refuse live, since stash-lane is a mutating rung.
      return { kind: "cannot_decide", why: "not_moved:stash_lane.unproven_stash_top" };
    } else if (own) {
      continue; // this worktree's own top stash: the safe path
    } else {
      return {
        kind: "refuse",
        reason:
          "`git stash " + sub.text + "` in " + call.at + " names no stash by MESSAGE, so it takes whatever is on top of " +
          "the shared stash stack — another lane's work — and pops it into this worktree. Refer to a stash by MESSAGE, " +
          "never `stash@{N}`: an index is a POSITION and shifts under everyone when any stash is dropped. Use " +
          "`git stash apply 'stash^{/uniquetag}'` or `git stash apply <sha>`, or set the work aside as a WIP commit. " +
          "`git stash push -m <tag>` is how the safe path creates one.",
      };
    }
  }
  return unsure ? { kind: "cannot_decide", why: "stash_lane: a stash call the shell has yet to settle" } : ABSTAIN;
}
