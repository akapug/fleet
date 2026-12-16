// The command-length preflight of fleetd/hooks/judge.py `decide`, as a hosted rule.
//
// Python: on a PreToolUse call of a shell tool (or of no named tool), a command that is blank ends the call
// unread, and one longer than judge.max_command_chars CHARACTERS is refused. A JS string's .length counts UTF-16
// units and trim() is not str.strip(), so neither is used for the answer: the length is the host's
// `facts.command_chars`, and blank is the pattern below.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "max-command-chars",
  events: ["PreToolUse"],
  phase: "preflight",
  cost: "cheap",
  facts: ["setting:judge.max_command_chars"],
};

const SHELL: readonly string[] = ["Bash", "Monitor"];
const ABSTAIN: Verdict = { kind: "abstain" };

// Any character Python's str.isspace() is false for: a command with none is what str.strip() empties. JS trim()
// keeps U+001C..U+001F and U+0085 and removes U+FEFF. Written as a search for the first character that is NOT blank,
// which ends at the first character of any real command; the same test anchored (/^[blank]*$/) is retried from
// every position of a command that fails it, 400000 times at the shipped cap.
const NOT_PY_BLANK = /[^\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/;

/** Python's int() of a setting value: a number truncates toward zero, a string of digits parses, anything else throws. */
function pyInt(value: Json): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(/[^0-9+-]/g, ""));
  }
  throw new TypeError("judge.max_command_chars is not an integer: " + JSON.stringify(value));
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.event !== "PreToolUse" || !(facts.tool === null || SHELL.includes(facts.tool))) return ABSTAIN;
  const command = facts.command === null ? "" : facts.command;
  if (!NOT_PY_BLANK.test(command)) return ABSTAIN;
  const max = pyInt(host.fact("setting", "judge.max_command_chars"));
  // The count is the host's (Python's len(str): code points), taken once in Rust. Walking the UTF-16 units of a
  // command at the shipped cap here took 27 to 79 ms, against a 5 ms budget.
  const chars = facts.command_chars ?? 0;
  if (chars > max) {
    return {
      kind: "refuse",
      reason: "command is " + chars + " chars, over judge.max_command_chars (" + max + "): split or shorten it.",
    };
  }
  return ABSTAIN;
}
