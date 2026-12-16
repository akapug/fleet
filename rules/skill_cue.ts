// fleetd/hooks/rungs/skill_cue.py as a hosted rule: a failing command is /fix's moment and a push that landed on main is
// /dogfood's, said once per context through the door's latch.
//
// Ported by hand, line for line: the gates, `_landed` (the advance line, the push words), `rows()`, the steer key and
// the line (`skillfront.pointer`, `door_notes.fit` and `pk.slug` are pure text, ported here). The world is asked as facts:
// the push's git commands (`git.calls`, `_git.git_call` of each local git command), the project a directory belongs to
// (`registry.project`, `registry.project_for_cwd`), the caller's own directory (`caller.cwd`, `caller.getcwd()`),
// whether the skill is installed and automatic (`skill.automatic`, `_automatic(skill, _homes())`), and the latch
// (`door_notes.say`: the door's pure `door.said` read, and the `mark_scope_note` effect that spends it once the answer
// has left, as every other door line spends it).
//
// WHERE IT DEFERS. The host answers `caller.cwd` from the caller it read (rust/crates/fleetd-rulehost/src/
// skill_cue_facts.rs); a host that names no caller (the C ABI, a batch call with no `_cwd`) answers
// `{not_moved: "skill-cue.caller_cwd"}`, and the call goes to Python whole. Until 12-02 every host did, at every cue
// moment of a registered project (57 hand-backs in 25 minutes live).
import type { Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "skill-cue",
  events: ["PostToolUse:Bash", "PostToolUse:Monitor", "PostToolUseFailure:Bash", "PostToolUseFailure:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:session_id", "payload:cwd", "payload:agent_id", "payload:tool_response", "payload:error", "git.calls",
    "setting:door.skill_rows", "setting:door.line_bytes", "registry.project", "caller.cwd", "skill.automatic", "door.said",
  ],
  effects: ["mark_scope_note"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const MOMENTS: { readonly [moment: string]: string } = {
  failure: "a failing command or test",
  landed: "a push to main that just landed",
};
const ADVANCE = /(?<![^\n])(?![ \t]*!)[^\n]*->[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*(?:refs\/heads\/)?main(?![\p{L}\p{N}_])/u;
const NOT_A_LAND: readonly string[] = ["-n", "--dry-run", "-d", "--delete", "--mirror", "--prune", "--tags", "--all", "-f", "--force"];
const SKILL_NAME = /^[a-z0-9][a-z0-9-]*$/;
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const NOT_BLANK = new RegExp(PY_BLANK.replace("[", "[^"), "u");
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const PY_RUNS = new RegExp(PY_BLANK + "+", "g");
const ELLIPSIS = "\u2026";

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function pyFloat(n: number): string {
  if (Number.isNaN(n)) return "nan";
  if (!Number.isFinite(n)) return n > 0 ? "inf" : "-inf";
  const [mantissa, exp] = n.toExponential().split("e");
  const e = Number(exp);
  const digits = mantissa.replace("-", "").replace(".", "");
  const sign = n < 0 ? "-" : "";
  if (e < -4 || e >= 16) {
    const body = digits.length > 1 ? digits[0] + "." + digits.slice(1) : digits;
    return sign + body + "e" + (e < 0 ? "-" : "+") + String(Math.abs(e)).padStart(2, "0");
  }
  if (e < 0) return sign + "0." + "0".repeat(-e - 1) + digits;
  const whole = digits.length > e + 1 ? digits.slice(0, e + 1) + "." + digits.slice(e + 1) : digits + "0".repeat(e + 1 - digits.length) + ".0";
  return sign + whole;
}

function pyReprText(text: string): string {
  const quote = text.includes("'") && !text.includes('"') ? '"' : "'";
  let out = quote;
  for (const ch of text) {
    const cp = ch.codePointAt(0) as number;
    if (ch === "\\" || ch === quote) out += "\\" + ch;
    else if (ch === "\t") out += "\\t";
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (cp !== 0x20 && /[\p{Cc}\p{Cf}\p{Cs}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]/u.test(ch)) {
      out += cp <= 0xff ? "\\x" + cp.toString(16).padStart(2, "0") : cp <= 0xffff ? "\\u" + cp.toString(16).padStart(4, "0")
        : "\\U" + cp.toString(16).padStart(8, "0");
    } else out += ch;
  }
  return out + quote;
}

function pyRepr(value: Json): string {
  if (typeof value === "string") return pyReprText(value);
  if (Array.isArray(value)) return "[" + value.map(pyRepr).join(", ") + "]";
  if (value !== null && typeof value === "object") {
    const map = value as { readonly [key: string]: Json };
    return "{" + Object.keys(map).map((k) => pyReprText(k) + ": " + pyRepr(map[k])).join(", ") + "}";
  }
  return pyStr(value);
}

/** Python's str() of a JSON value. */
function pyStr(value: Json): string {
  if (typeof value === "string") return value;
  if (value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloat(value);
  return pyRepr(value);
}

/** Python's int() of a setting value. */
function pyInt(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(/[^0-9+-]/g, ""));
  }
  throw new TypeError(key + " is not an integer: " + JSON.stringify(value));
}

/** `for x in value`: a str's characters, a list's items, a dict's keys; anything else raises. */
function each(value: Json): Json[] {
  if (typeof value === "string") return Array.from(value);
  if (Array.isArray(value)) return [...value];
  if (value !== null && typeof value === "object") return Object.keys(value);
  throw new TypeError("object is not iterable");
}

function utf8(cp: number): number {
  return cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
}

/** door_notes.fit: one line under `cap` UTF-8 bytes, cut at a word and marked with an ellipsis when cut. */
function fit(raw: string, cap: number): string {
  const text = raw.replace(PY_STRIP, "").split(PY_RUNS).filter((w) => w !== "").join(" ");
  const chars = Array.from(text);
  const size = chars.reduce((n, ch) => n + utf8(ch.codePointAt(0) as number), 0);
  if (size <= cap) return text;
  // bytes[:cap - 3], decoded with the partial last character dropped; a negative end counts from the end, as Python's.
  let end = cap - 3;
  if (end < 0) end = Math.max(0, size + end);
  let cut: string[] = [];
  let used = 0;
  for (const ch of chars) {
    const n = utf8(ch.codePointAt(0) as number);
    if (used + n > end) break;
    cut.push(ch);
    used += n;
  }
  const space = cut.lastIndexOf(" ");
  if (space > Math.floor(cut.length / 2)) cut = cut.slice(0, space);
  return cut.join("").replace(/[ ,;:]+$/, "") + ELLIPSIS;
}

/** pk.slug. */
function slug(text: string): string {
  return Array.from(text.replace(/[^A-Za-z0-9_-]/gu, "-").replace(/^-+|-+$/g, "").toLowerCase()).slice(0, 60).join("") || "default";
}

function rows(host: Host): { [moment: string]: string } {
  const out: { [moment: string]: string } = {};
  const said = host.fact("setting", "door.skill_rows");
  for (const word of truthy(said) ? each(said) : []) {
    const text = pyStr(word);
    const at = text.indexOf("=");
    if (at < 0) continue;
    const moment = text.slice(0, at);
    const skill = text.slice(at + 1);
    if (Object.prototype.hasOwnProperty.call(MOMENTS, moment) && SKILL_NAME.test(skill) &&
        !Object.prototype.hasOwnProperty.call(out, moment)) {
      out[moment] = skill;
    }
  }
  return out;
}

function landed(facts: Facts, host: Host): boolean {
  if (!(facts.command ?? "").includes("push")) return false;
  const response = host.fact("payload", "tool_response");
  let text: string;
  if (response !== null && typeof response === "object" && !Array.isArray(response)) {
    const fields = response as { readonly [key: string]: Json };
    const stdout = fields["stdout"] ?? null;
    const stderr = fields["stderr"] ?? null;
    text = (truthy(stdout) ? pyStr(stdout) : "") + "\n" + (truthy(stderr) ? pyStr(stderr) : "");
  } else {
    text = truthy(response) ? pyStr(response) : "";
  }
  if (!ADVANCE.test(text)) return false;
  for (const call of host.fact("git.calls", { verbs: ["push"] })) {
    if (call.verb !== "push") continue;
    const words = call.rest.map((w) => w.text);
    if (words.some((w) => NOT_A_LAND.includes(w) || w.startsWith("--force") || w.startsWith("-o") ||
        w.startsWith("--push-option"))) continue;
    const args = words.filter((w) => !w.startsWith("-"));
    if (args.length !== 2) continue;
    const spec = args[1].replace(/^\++/, "");
    const at = spec.indexOf(":");
    const src = at < 0 ? spec : spec.slice(0, at);
    const dst = at < 0 ? "" : spec.slice(at + 1);
    if ((at < 0 && (src === "main" || src === "refs/heads/main")) || (src !== "" && (dst === "main" || dst === "refs/heads/main"))) {
      return true;
    }
  }
  return false;
}

export function judge(facts: Facts, host: Host): Verdict {
  const session = host.fact("payload", "session_id");
  const cwd = host.fact("payload", "cwd");
  if (!(typeof session === "string" && NOT_BLANK.test(session) && typeof cwd === "string" && NOT_BLANK.test(cwd))) {
    return ABSTAIN;
  }
  const agent = host.fact("payload", "agent_id");
  if ((typeof agent === "string" && NOT_BLANK.test(agent)) || typeof facts.command !== "string") return ABSTAIN;
  let moment: string;
  if (facts.event === "PostToolUse") {
    if (!landed(facts, host)) return ABSTAIN;
    moment = "landed";
  } else {
    if (typeof host.fact("payload", "error") !== "string") return ABSTAIN;
    moment = "failure";
  }
  const skill = rows(host)[moment];
  if (!skill) return ABSTAIN;
  const scope = host.fact("registry.project", cwd);
  if (!scope) return ABSTAIN;
  const callerCwd = host.fact("caller.cwd");
  if (callerCwd !== null && typeof callerCwd === "object" && "not_moved" in callerCwd && callerCwd.not_moved) {
    return { kind: "cannot_decide", why: "not_moved:" + callerCwd.not_moved };
  }
  if (scope !== host.fact("registry.project", callerCwd)) return ABSTAIN;
  if (!host.fact("skill.automatic", skill)) return ABSTAIN;
  const pointer = "[fleet skill] /" + skill + ": " + MOMENTS[moment] + ".";
  const line = fit(pointer, pyInt(host.fact("setting", "door.line_bytes"), "door.line_bytes"));
  // `door_notes.say`: said once per context; spent by the effect once the answer has left.
  const steer = "door.skill." + slug(scope) + "." + skill;
  if (host.fact("door.said", { steer })) return ABSTAIN;
  const effects: Effect[] = [{ op: "mark_scope_note", args: { session: session.replace(PY_STRIP, ""), agent: null, steer } }];
  return line ? { kind: "note", text: line, effects } : { kind: "abstain", effects };
}
