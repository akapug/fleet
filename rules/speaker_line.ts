// fleetd/hooks/prompt.py `speaker_block` + fleetd/hooks/ownerwords.py `speaker_lines` as a hosted rule:
// who typed this prompt, one line per speaker segment, at this prompt only.
//
// The decision is Python's own, in its order: blank prompt -> abstain; Fleet's fixed pane nudge -> `fleet (injection)`
// when `prompt.speakers` is non-empty; otherwise a machine prompt (the seven payload stamps or the machine frames
// promptshape.opens_a_machine_envelope / harnesstext.GHOST_TIP_RE / drain._injected_prompt) -> abstain; otherwise parse
// `prompt.speakers` (`tag|name|pronouns|style`), mask `<pasted_content>` blocks, split on whitespace-preceded `{tag}`
// tokens, and render `[fleet speaker] ...` lines capped at 200 Unicode code points.
//
// Held to fail-closed deferral: if `prompt.speakers` is not an array of strings or `prompt.default_speaker` is neither
// null nor a string, defer (`not_moved:speaker-line.setting`) so Python decides rather than losing or guessing a line.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "speaker-line",
  events: ["UserPromptSubmit"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:prompt",
    "payload:agent_id",
    "payload:agentId",
    "payload:agent_type",
    "payload:isSidechain",
    "payload:isMeta",
    "payload:isSynthetic",
    "payload:isCompactSummary",
    "payload:promptSource",
    "payload:origin",
    "payload:message",
    "payload:content",
    "setting:prompt.speakers",
    "setting:prompt.default_speaker",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const SPEAKER_LINE_MAX = 200;
const STAMPS: readonly string[] = [
  "agent_id",
  "agentId",
  "agent_type",
  "isSidechain",
  "isMeta",
  "isSynthetic",
  "isCompactSummary",
];

/** Python's str.isspace() characters, as a character-class body. */
const PY_S = "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
const NOT_BLANK = new RegExp("[^" + PY_S + "]", "u");
const PY_SPACE_CHAR = new RegExp("^[" + PY_S + "]$", "u");
const PY_LSTRIP = new RegExp("^[" + PY_S + "]+", "u");
const PY_RSTRIP = new RegExp("[" + PY_S + "]+$", "u");
/** promptshape.MACHINE_OPENERS: the fixed frames a harness or another agent's turn opens with. */
const MACHINE_OPENERS: readonly string[] = [
  "<task-notification>", "<agent-message", "<cross-session-message", "<system-reminder>", "[fleet chat", // recorded-literal: promptshape.MACHINE_OPENERS
  "[Monitor expired", "[from ", "This session is being continued", "<artifact-content-authored-by-others", // recorded-literal: promptshape.MACHINE_OPENERS
];
/** promptshape.FLEET_NUDGE. */
const FLEET_NUDGE = new RegExp(
  "^[" + PY_S + "]*Rows addressed to you from [^" + PY_S + "]+ are waiting: run fleet chat read, " +
    "then act on the newest ask\\.",
  "u",
); // recorded-literal: promptshape.FLEET_NUDGE
/** harnesstext.GHOST_TIP_RE and FROM_LABEL_RE. */
const GHOST_TIP = new RegExp("^[" + PY_S + "]*\\[ghost tip\\]", "u"); // recorded-literal: harnesstext.GHOST_TIP_LABEL
const FROM_LABEL = new RegExp("^[" + PY_S + "]*\\[from ", "u");
/** ownerwords._PASTED and ownerwords._TAG. */
const PASTED = /<pasted_content\b[^>]*>[\s\S]*?(?:<\/pasted_content\b[^>]*>|$)/g; // recorded-literal: ownerwords._PASTED
const TAG_RE = /\{([A-Za-z][A-Za-z0-9_-]*)\}/g;

interface SpeakerRow {
  readonly tag: string;
  readonly name: string;
  readonly pronouns: string;
  readonly style: string;
}

interface Segment {
  readonly tag: string;
  readonly by: "tag" | "default" | "injection";
}

function defer(why: string): Verdict {
  return { kind: "cannot_decide", why: "not_moved:speaker-line." + why };
}

function truthy(value: Json): boolean {
  if (value === null) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function pyStrip(text: string): string {
  return text.replace(PY_LSTRIP, "").replace(PY_RSTRIP, "");
}

function pyRstrip(text: string): string {
  return text.replace(PY_RSTRIP, "");
}

function stripChars(text: string, chars: string): string {
  let start = 0;
  let end = text.length;
  while (start < end && chars.includes(text[start])) start += 1;
  while (end > start && chars.includes(text[end - 1])) end -= 1;
  return text.slice(start, end);
}

/** Python's `text.split("|", 3)`: at most 3 splits, keeping the remainder in the 4th element. */
function splitPipe3(text: string): string[] {
  const out: string[] = [];
  let at = 0;
  for (let i = 0; i < 3; i += 1) {
    const idx = text.indexOf("|", at);
    if (idx < 0) break;
    out.push(text.slice(at, idx));
    at = idx + 1;
  }
  out.push(text.slice(at));
  return out;
}

/** promptshape.opens_a_machine_envelope, harnesstext.GHOST_TIP_RE, drain._injected_prompt: a machine frame. */
function machine(prompt: string, host: Host): boolean {
  const opened = prompt.replace(PY_LSTRIP, "");
  if (MACHINE_OPENERS.some((opener) => opened.startsWith(opener))) return true;
  if (GHOST_TIP.test(prompt)) return true;
  if (host.fact("payload", "isMeta") === true || host.fact("payload", "promptSource") === "system") return true;
  const origin = host.fact("payload", "origin");
  const kind = isObject(origin) ? (origin.kind ?? null) : null;
  if (truthy(kind) && kind !== "human") return true;
  const message = host.fact("payload", "message");
  let content: Json = isObject(message) ? (message.content ?? null) : host.fact("payload", "content");
  if (Array.isArray(content)) {
    content = content
      .filter((b) => isObject(b) && typeof b.text === "string")
      .map((b) => (b as { text: string }).text)
      .join("\n");
  }
  return typeof content === "string" && (FROM_LABEL.test(content) || GHOST_TIP.test(content));
}

export function judge(_facts: Facts, host: Host): Verdict {
  const text = host.fact("payload", "prompt");
  if (typeof text !== "string" || !NOT_BLANK.test(text)) return ABSTAIN;
  const nudge = FLEET_NUDGE.test(text);
  if (!nudge) {
    for (const key of STAMPS) {
      if (truthy(host.fact("payload", key))) return ABSTAIN;
    }
    if (machine(text, host)) return ABSTAIN;
  }
  const rawSpeakers = host.fact("setting", "prompt.speakers");
  if (!Array.isArray(rawSpeakers)) return defer("setting");
  const table: Map<string, SpeakerRow> = new Map();
  for (const entry of rawSpeakers) {
    if (typeof entry !== "string") return defer("setting");
    const parts = splitPipe3(entry).map(pyStrip);
    while (parts.length < 4) parts.push("");
    const tag = stripChars(parts[0], "{}").toLowerCase();
    if (tag && !table.has(tag)) {
      table.set(tag, { tag, name: parts[1] || tag, pronouns: parts[2], style: parts[3] });
    }
  }
  if (table.size === 0) return ABSTAIN;

  const rawDefault = host.fact("setting", "prompt.default_speaker");
  if (rawDefault !== null && typeof rawDefault !== "string") return defer("setting");
  const defaultTag = stripChars(rawDefault ?? "", "{} ").toLowerCase();

  const segs: Segment[] = [];
  if (nudge) {
    segs.push({ tag: "fleet", by: "injection" });
  } else {
    const seen = text.replace(PASTED, (match) => " ".repeat(match.length));
    const cuts: Array<{ readonly start: number; readonly tag: string }> = [];
    TAG_RE.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = TAG_RE.exec(seen)) !== null) {
      if (m.index === 0 || PY_SPACE_CHAR.test(seen[m.index - 1])) {
        const tag = m[1].toLowerCase();
        if (table.has(tag)) {
          cuts.push({ start: m.index, tag });
        }
      }
    }
    const add = (tag: string, by: "tag" | "default" | "injection"): void => {
      if (segs.length > 0 && segs[segs.length - 1].tag === tag && segs[segs.length - 1].by === by) return;
      segs.push({ tag, by });
    };
    const headSeen = cuts.length > 0 ? seen.slice(0, cuts[0].start) : seen;
    if (NOT_BLANK.test(headSeen) || cuts.length === 0) {
      if (defaultTag) add(defaultTag, "default");
    }
    for (const cut of cuts) {
      add(cut.tag, "tag");
    }
  }
  if (segs.length === 0) return ABSTAIN;

  const lines: string[] = [];
  for (let i = 0; i < segs.length; i += 1) {
    const seg = segs[i];
    const row = table.get(seg.tag) ?? { tag: seg.tag, name: seg.tag, pronouns: "", style: "" };
    const who = row.pronouns ? row.name + ", " + row.pronouns : row.name;
    const part = segs.length > 1 ? "part " + (i + 1) + " of " + segs.length + ": " : "";
    const byLabel = seg.by === "tag" ? "tag" : seg.by === "injection" ? "injection" : "default, untagged"; // recorded-literal: ownerwords.speaker_lines
    let line = "[fleet speaker] " + part + who + " (" + byLabel + ")"; // recorded-literal: ownerwords.speaker_lines
    if (row.style) line += " - style: " + row.style; // recorded-literal: ownerwords.speaker_lines
    const chars = Array.from(line);
    if (chars.length > SPEAKER_LINE_MAX) {
      line = pyRstrip(chars.slice(0, SPEAKER_LINE_MAX - 1).join("")) + "\u2026";
    }
    lines.push(line);
  }
  return { kind: "note", text: lines.join("\n") };
}
