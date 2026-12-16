// fleetd/hooks/rungs/owner_door.py as a hosted rule: sending to the door only the owner answers.
//
// Ported by hand, line for line. Python's `re` and a JS RegExp disagree in exactly the places a guard is probed, so
// each pattern below is the Python one rewritten, not copied:
//   \b    lookarounds on [\p{L}\p{N}_], Python's Unicode \w  (JS \b and \w are ASCII-only, also under /u)
//   \d    \p{Nd}                                             (JS \d is ASCII-only)
//   \s    PY_S, every str.isspace() character                (JS \s lacks U+001C..U+001F and U+0085, adds U+FEFF)
//   .     [^\n]                                              (JS . also stops at \r, U+2028 and U+2029)
//   $     (?=\n?$)                                           (Python's $ also matches before one final newline)
//   re.I  /iu, simple case folding                           (without /u, U+017F does not match s)
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "owner-door",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["setting:judge.owner_write_paths", "setting:judge.owner_queue_paths", "shell.parse"],
};

const LOOPBACK =
  /(?<![\p{L}\p{N}_])127\.\p{Nd}{1,3}\.\p{Nd}{1,3}\.\p{Nd}{1,3}(?![\p{L}\p{N}_])|(?<![\p{L}\p{N}_])localhost(?![\p{L}\p{N}_])|\[::1\]|(?<![\p{L}\p{N}_])0\.0\.0\.0(?![\p{L}\p{N}_])/u;
const SENDS =
  /^(?:-d|--data[^\n]*|--json|--form|-F|-T|--upload-file|--post[^\n]*)(?=\n?$)|^-[A-Za-z0-9#:]*[dFT](?=\n?$)/u;
const WRITE_METHOD = /^(?:POST|PUT|PATCH)(?=\n?$)/iu;
const SCRIPT_WRITES =
  /(?<![\p{L}\p{N}_])(?:post|put|patch)(?![\p{L}\p{N}_])|method[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*=|(?<![\p{L}\p{N}_])data[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*=|(?<![\p{L}\p{N}_])json[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*=|\.request\(/iu;

const PROGRAMS: readonly string[] = ["curl", "wget", "xh", "http", "https"];
const ABSTAIN: Verdict = { kind: "abstain" };

function words(value: Json, key: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) {
    throw new TypeError(key + " is not a list of words");
  }
  return value as readonly string[];
}

/** Python's `next((p for u in urls for p in paths if p in u), None)`. */
function firstIn(urls: readonly string[], paths: readonly string[]): string | undefined {
  for (const u of urls) {
    for (const p of paths) {
      if (u.includes(p)) return p;
    }
  }
  return undefined;
}

function says(what: string, door: string | undefined): Verdict {
  return {
    kind: "refuse",
    reason:
      "this " + what + " sends to the owner's own door (" + door + "). That door records his word; a seat asks him " +
      "with `fleet chat post --room owner` and waits.",
  };
}

export function judge(facts: Facts, host: Host): Verdict {
  const writePaths = words(host.fact("setting", "judge.owner_write_paths"), "judge.owner_write_paths");
  const queuePaths = words(host.fact("setting", "judge.owner_queue_paths"), "judge.owner_queue_paths");
  const command = facts.command;
  const named = (p: string): boolean => {
    // Python's `p in call.command` raises on a call with no command; so does this.
    if (command === null) throw new TypeError("owner-door: this call has no command text");
    return command.includes(p);
  };
  if (!writePaths.concat(queuePaths).some(named)) return ABSTAIN;
  const read = host.fact("shell.parse");
  for (const c of read.commands) {
    if (c.origin === "remote" || !PROGRAMS.includes(c.program)) continue;
    const args = c.args.map((w) => w.text);
    const urls = args.filter((w) => LOOPBACK.test(w));
    const door = firstIn(urls, writePaths);
    const queue = firstIn(urls, queuePaths);
    if (!door && !queue) continue;
    const sends = args.some((w) => SENDS.test(w));
    let method = "";
    for (let i = 0; i < args.length; i++) {
      if ((args[i] === "-X" || args[i] === "--request") && i + 1 < args.length) {
        method = args[i + 1];
        break;
      }
    }
    let glued = "";
    for (const w of args) {
      if (w.startsWith("-X") && w.length > 2) {
        glued = w.slice(2);
        break;
      }
    }
    const writes = sends || WRITE_METHOD.test(method) || WRITE_METHOD.test(glued);
    if (writes || door) return says("command", door || queue);
  }
  const bodies: string[] = [];
  for (const script of read.scripts) {
    if (LOOPBACK.test(script[1])) bodies.push(script[1]);
  }
  for (const text of bodies) {
    const door = writePaths.find((p) => text.includes(p));
    const queue = queuePaths.find((p) => text.includes(p));
    if (door || (queue && SCRIPT_WRITES.test(text))) return says("script", door || queue);
  }
  if (bodies.length > 0) {
    return { kind: "cannot_decide", why: "a script names the loopback door and this rung cannot read what it sends" };
  }
  return ABSTAIN;
}
