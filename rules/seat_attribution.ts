// fleetd/hooks/rungs/seat_attribution.py as a hosted rule: a seat's push that credits a model in a commit.
//
// Ported by hand, line for line. The rung's own decision stays here: its mode and seat gates, the push loop and its
// `unsure` bookkeeping, `_published_tips`' word checks (a dynamic or glob word, a destination option or its abbreviation,
// a git option before `push` other than `-C`, a GIT_ assignment but the config-file pair), the refspec walk with its delete and glob arms, the
// HEAD fallback, the rescan past other remotes' tips, and the refusal's text (`attribution.refusal`, a pure text helper).
// What other modules and git answer is asked as facts (rust/crates/fleetd-rulehost/RULES.md, "seat-attribution's facts"):
//   git.push_words         `_git.git(call, "push")` with each push's words after `git`, its assigned names and globs
//   git.rev_parse          `git rev-parse --verify <src>^{commit}`: exit code and stdout; null where Python's except caught
//   git.published_tips     `_published_tips` past its word checks: the config walk, the push url, `_live_commits`;
//                          `ok` false with the target's own tracking refs (`_tracking_commits`) when the live refs did not answer
//   git.other_remote_tips  `_other_remote_tips`
//   git.scan_commits       `_scan_commits` with `attribution.credit`; null where it raised OSError or SubprocessError
// Each git read carries `seconds` (`judge.attribution_git_seconds`), the bound its reader keeps.
//
// NOT EXPRESSED: none. The rung writes nothing.
//
// A setting or a fact that is not the shape the Python rung reads throws: the host answers cannot_decide.
import type { CommitScan, Facts, GitPush, Host, Json, PublishedTips, PushWord, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "seat-attribution",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "costly",
  facts: [
    "setting:judge.attribution_mode", "seat.chat_name", "git.push_words", "setting:judge.attribution_git_seconds",
    "git.published_tips", "git.rev_parse", "setting:judge.attribution_max_commits", "setting:judge.attribution_marks",
    "setting:judge.attribution_models", "git.scan_commits", "git.other_remote_tips",
  ],
};

const MODE_KEY = "judge.attribution_mode";
const MARKS_KEY = "judge.attribution_marks";
const MODELS_KEY = "judge.attribution_models";
const MAX_KEY = "judge.attribution_max_commits";
const SECONDS_KEY = "judge.attribution_git_seconds";
const DESTINATION_OPTIONS: readonly string[] = ["--repo", "--receive-pack", "--exec", "--upload-pack"];
/** GIT_ assignments that pick only which config FILES git reads. The fleet contract runs git with GIT_CONFIG_GLOBAL=/dev/null,
 *  and every git fact here already reads with it (facts/git.rs), so the destination's live refs still prove what it holds
 *  (12-08: refusing on them judged a published snapshot's old credit on every push of every lane cut from it). Any other
 *  GIT_ assignment (GIT_DIR, GIT_SSH_COMMAND, ...) can move what the push reads or where it goes, and still cancels the proof. */
const CONFIG_FILE_ASSIGNS: readonly string[] = ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM"];
/** `re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", ...)`. */
const SHA = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/;
/** Python's str.isspace() set, at either end: what `str.strip()` takes off. */
const PY_STRIP = /^[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+|[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/g;
/** The line boundaries of Python's str.splitlines(). */
const PY_LINES = /\r\n|[\n\r\x0b\x0c\x1c\x1d\x1e\x85\u2028\u2029]/;
const ABSTAIN: Verdict = { kind: "abstain" };
/** `_published_tips`' answer when the destination cannot be read: no commit is taken as published. */
const UNREAD: PublishedTips = { ok: false, commits: [], target: null, destination: null };

/** Python's int() of a setting value: a number truncates toward zero, a string of digits parses, anything else throws. */
function pyInt(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(/[^0-9+-]/g, ""));
  }
  throw new TypeError(key + " is not an integer: " + JSON.stringify(value));
}

/** Python's float() of a setting value: a number, a bool, or a decimal string; anything else throws. */
function pyFloat(value: Json, key: string): number {
  if (typeof value === "number") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(PY_STRIP, ""));
  }
  throw new TypeError(key + " is not a number: " + JSON.stringify(value));
}

/** Python's str.splitlines(): no trailing empty line, and "" has none. */
function splitlines(text: string): string[] {
  if (text === "") return [];
  const lines = text.split(PY_LINES);
  if (lines[lines.length - 1] === "") lines.pop();
  return lines;
}

/** `text[:n]` as Python counts it, in code points. */
function head(text: string, n: number): string {
  return Array.from(text).slice(0, n).join("");
}

function object(value: Json, why: string): { readonly [key: string]: Json } {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw new TypeError(why);
  return value as { readonly [key: string]: Json };
}

function texts(value: Json, why: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) throw new TypeError(why);
  return value as readonly string[];
}

function pushWords(value: Json, why: string): readonly PushWord[] {
  if (!Array.isArray(value)) throw new TypeError(why);
  return value.map((item) => {
    const w = object(item, why);
    if (typeof w.text !== "string" || typeof w.dynamic !== "boolean" || typeof w.glob !== "boolean") throw new TypeError(why);
    return { text: w.text, dynamic: w.dynamic, glob: w.glob };
  });
}

/** The `git.push_words` answer, or a throw: a wrong shape is a failure to report, never an allow. */
function pushes(value: Json): readonly GitPush[] {
  const why = "git.push_words is not a list of git pushes";
  if (!Array.isArray(value)) throw new TypeError(why);
  return value.map((item) => {
    const row = object(item, why);
    if ((row.at !== null && typeof row.at !== "string") || typeof row.help !== "boolean") throw new TypeError(why);
    return {
      at: row.at as string | null,
      args: texts(row.args, why),
      assigns: texts(row.assigns, why),
      help: row.help,
      rest: pushWords(row.rest, why),
      positional: pushWords(row.positional, why),
    };
  });
}

/** `_destination_option`: git takes a long option's prefix and its --no- form, so an abbreviation can redirect the push. */
function destinationOption(word: string): boolean {
  let option = word.split("=", 1)[0];
  if (option.startsWith("--no-")) option = "--" + option.slice(5);
  return option.startsWith("--") && option.length > 2 && DESTINATION_OPTIONS.some((name) => name.startsWith(option));
}

/** `_published_tips`: its own word checks here, then the destination's reads as one fact. */
function publishedTips(host: Host, push: GitPush, at: string): PublishedTips {
  if (push.rest.some((w) => w.dynamic || w.glob || destinationOption(w.text))) return UNREAD;
  const words = push.args;
  let i = 0;
  while (i < words.length && words[i] !== "push") {
    if (words[i] !== "-C") return UNREAD;
    i += 2;
  }
  if (push.assigns.some((name) => name.startsWith("GIT_") && !CONFIG_FILE_ASSIGNS.includes(name))) return UNREAD;
  const target = push.positional.length > 0 ? push.positional[0].text : null;
  if (target !== null && target.startsWith("-")) return UNREAD;
  const seconds = pyFloat(host.fact("setting", SECONDS_KEY), SECONDS_KEY);
  const said = object(host.fact("git.published_tips", { at, target, seconds }) as unknown as Json, "git.published_tips is not an answer");
  if (typeof said.ok !== "boolean" || (said.target !== null && typeof said.target !== "string") ||
      (said.destination !== null && typeof said.destination !== "string")) {
    throw new TypeError("git.published_tips is not an answer");
  }
  return {
    ok: said.ok,
    commits: texts(said.commits, "git.published_tips commits"),
    target: said.target as string | null,
    destination: said.destination as string | null,
  };
}

/** One `_scan_commits` answer: null where it raised. */
function scanned(value: CommitScan | null): CommitScan | null {
  if (value === null) return null;
  const row = object(value as unknown as Json, "git.scan_commits is not an answer");
  if (typeof row.rc !== "number") throw new TypeError("git.scan_commits is not an answer");
  if (row.hit !== null) {
    const hit = texts(row.hit, "git.scan_commits hit");
    if (hit.length !== 2) throw new TypeError("git.scan_commits hit is not [sha, said]");
    return { rc: row.rc, hit: [hit[0], hit[1]] };
  }
  return { rc: row.rc, hit: null };
}

/** `attribution.refusal`: the one sentence both guards refuse with. */
function refusal(sha: string, said: string): string {
  return "commit " + head(sha.replace(PY_STRIP, ""), 12) + " carries `" + head(said, 120) + "`, and no AI authoring line " +
    "reaches a remote. Rewrite that commit on your lane (`git commit --amend` or a rebase of it) as the owner's name, then push.";
}

export function judge(_facts: Facts, host: Host): Verdict {
  const mode = host.fact("setting", MODE_KEY);
  if (mode === "off" || !host.fact("seat.chat_name")) return ABSTAIN;
  let unsure = false;
  for (const c of pushes(host.fact("git.push_words") as unknown as Json)) {
    if (c.help) continue;
    if (c.at === null) {
      unsure = true;
      continue;
    }
    const at = c.at;
    const { ok, commits: published, target, destination } = publishedTips(host, c, at);
    const revs: string[] = [];
    let unnamed = false;
    const seconds = pyFloat(host.fact("setting", SECONDS_KEY), SECONDS_KEY);
    for (const w of c.positional.slice(1)) {
      if (w.dynamic || w.glob) {
        unsure = true;
        unnamed = true;
        continue;
      }
      const src = w.text.replace(/^\++/, "").split(":", 1)[0];
      if (!src) {
        // `:dst` deletes: it names no commit to judge.
        unnamed = true;
        continue;
      }
      // A literal source is resolved in THIS checkout; a missing or ambiguous one adds nothing readable.
      const parsed = host.fact("git.rev_parse", { at, rev: src, seconds });
      if (parsed === null) {
        unsure = true;
        continue;
      }
      const row = object(parsed as unknown as Json, "git.rev_parse is not an answer");
      if (typeof row.rc !== "number" || typeof row.out !== "string") throw new TypeError("git.rev_parse is not an answer");
      const lines = splitlines(row.out);
      if (row.rc || lines.length !== 1 || !SHA.test(lines[0])) {
        unsure = true;
        continue;
      }
      revs.push(lines[0]);
    }
    if (revs.length === 0 && unnamed) {
      // A refspec was given but its tip cannot be named: HEAD is not the pushed commit.
      unsure = true;
      continue;
    }
    if (revs.length === 0) revs.push("HEAD");
    const cap = pyInt(host.fact("setting", MAX_KEY), MAX_KEY);
    const marks = host.fact("setting", MARKS_KEY);
    const models = host.fact("setting", MODELS_KEY);
    let scan = scanned(host.fact("git.scan_commits", { at, revs, excluded: published, cap, seconds, marks, models }));
    if (scan === null) {
      unsure = true;
      continue;
    }
    if (scan.rc) {
      // No repository or no such ref: the push fails on its own and publishes nothing.
      continue;
    }
    let hit = scan.hit;
    if (hit && ok) {
      const extra = texts(host.fact("git.other_remote_tips", { at, target, destination, seconds }) as Json,
                          "git.other_remote_tips is not a list of commits");
      if (extra.length > 0) {
        // `sorted(set(published) | set(extra))`: commit ids are ASCII, so code units sort as Python's code points.
        const excluded = Array.from(new Set([...published, ...extra])).sort();
        scan = scanned(host.fact("git.scan_commits", { at, revs, excluded, cap, seconds, marks, models }));
        if (scan === null) {
          unsure = true;
          continue;
        }
        if (scan.rc) continue;
        hit = scan.hit;
      }
    }
    if (hit) {
      if (mode === "warn") continue;
      const [sha, said] = hit;
      return { kind: "refuse", reason: refusal(sha, said) };
    }
  }
  return unsure ? { kind: "cannot_decide", why: "a push this rung could not read" } : ABSTAIN;
}
