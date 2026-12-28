// Ported by hand, line for line: the rung's admission (`subagent_cap`, `_unmeasured`, `_judge`), the over-cap test
// (`_over`, with its waiting children), the texts (`_count_text`, `raise_text`, `unread_count`) and the one-ceiling bound
// (`bounded`, `_one_ceiling`). The world is asked as facts: whether a SendMessage resumes a finished child
// (`subagents.resumes`) and one that is nearly full (`subagents.full`), the seat (`seat.of`), the S5 qualification and the authorization limit
// (`subagent_cap.qualification`, `subagent_cap.limit`, each the exception it raised where it did not read), the family's
// proved share (`familylanes.share`), the live count (`subagents.live`), the seats' room a paced cap-0 names teammates
// from (`capacity.read`), the friction ledger's bypass prefix
// (`friction.bypass_prefix`) and tomorrow's date in the owner's zone (`clock.owner_tomorrow`).
//
// An unread cap is counted in the friction ledger (`friction.record("argv-guard", "<prefix>cant-tell.subagent-cap", ...)`)
// before its note is said: the `friction_record` effect, with the row's own inputs (`payload:session_id`, the reader).
import type { Facts, Host, Json, LiveCensus, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "subagent-cap",
  // A Workflow fans out agents of its own (the hooks crate's DELEGATION_TOOLS), so its start is judged like a spawn.
  // `run_subagent` is Devin's, which starts a helper or, with `resume`, wakes a finished one.
  // `manage_subagents` is agy's: under its own name it starts nothing, and only its `list` is answered (`agyList`).
  events: ["PreToolUse:Agent", "PreToolUse:Task", "PreToolUse:Workflow", "PreToolUse:SendMessage",
    "PreToolUse:run_subagent", "PreToolUse:manage_subagents"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "subagents.resumes", "subagents.full", "seat.of", "seat.record", "capacity.read", "capacity.sendable", "subagent_cap.qualification", "subagent_cap.limit", "setting:capacity.one_ceiling",
    "setting:capacity.provider_families", "setting:seats.node_endpoint_families", "familylanes.share", "subagents.live", "setting:subagent_cap.waiting_holds_lane",
    "setting:subagent_cap.waiting_ceiling_x", "friction.bypass_prefix", "payload:session_id", "clock.owner_tomorrow",
    "payload:toolCall", "setting:subagent_cap.agy_list_refused",
  ],
  effects: ["friction_record", "mood_blocker_write"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
type Map = { readonly [key: string]: Json };
const WAITING = "waiting on their own background work";
const CAUGHT: readonly string[] = ["OSError", "ValueError", "TypeError", "KeyError", "AttributeError"]; // recorded-literal: subagent_cap.py's `except` tuple

function dict(value: Json | undefined): Map | null {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value) ? (value as Map) : null;
}

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

/** `map[key]`, which raises KeyError where the key is absent. */
function need(map: Map, key: string): Json {
  if (!Object.prototype.hasOwnProperty.call(map, key)) throw new Error("no key " + key);
  return map[key];
}

/** A number as Python computes with one (a bool is an int); anything else raises. */
function num(value: Json | undefined, what: string): number {
  if (typeof value === "number") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  throw new TypeError(what + " is not a number: " + JSON.stringify(value ?? null));
}

function pyFloatText(n: number): string {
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

function s(value: Json | undefined): string {
  if (value === undefined || value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloatText(value);
  if (typeof value === "string") return value.replace(/\\x([0-9a-fA-F]{2})/g, (_m, h) => String.fromCharCode(parseInt(h, 16)));
  return JSON.stringify(value);
}

/** Python's `"%d" % x`. */
function d(value: Json | undefined, what: string): string {
  return String(Math.trunc(num(value, what)));
}

const DEFAULT_CEILING_X = 2;

function parseCeilingFactor(text: string): number | null {
  const trimmed = text.trim();
  if (!trimmed) return null;
  const v = Number(trimmed);
  return Number.isFinite(v) && v >= 1 && v <= 16 ? v : null;
}

function canonicalFamily(word: string, pairs: readonly [string, string][]): string {
  for (let i = pairs.length - 1; i >= 0; i -= 1) {
    if (pairs[i][0] === word) return pairs[i][1];
  }
  return word;
}

function providerFamilyPairs(host: Host): readonly [string, string][] {
  const raw = host.fact("setting", "capacity.provider_families");
  if (!Array.isArray(raw)) return [];
  const out: [string, string][] = [];
  for (const item of raw) {
    if (typeof item !== "string") continue;
    const eq = item.indexOf("=");
    if (eq <= 0) continue;
    const p = item.slice(0, eq).trim();
    const f = item.slice(eq + 1).trim();
    if (p && f) out.push([p, f]);
  }
  return out;
}

function waitingCeilingX(host: Host, seat: string): number {
  const raw = host.fact("setting", "subagent_cap.waiting_ceiling_x");
  if (typeof raw === "number" || typeof raw === "boolean") {
    return Math.max(1, num(raw, "subagent_cap.waiting_ceiling_x"));
  }
  if (!Array.isArray(raw)) {
    throw new TypeError("subagent_cap.waiting_ceiling_x is not a number or word list: " + JSON.stringify(raw ?? null));
  }
  let needsFamily = false;
  for (const item of raw) {
    if (typeof item !== "string") continue;
    const eq = item.indexOf("=");
    if (eq < 0) continue;
    const who = item.slice(0, eq).trim();
    if (who !== "*" && who !== seat && !who.startsWith("@")) {
      needsFamily = true;
      break;
    }
  }
  let rawFam: string | null = null;
  let famWord: string | null = null;
  let pairs: readonly [string, string][] = [];
  if (needsFamily) {
    const rec = dict(host.fact("seat.record", seat));
    if (rec !== null) {
      if (typeof rec["family"] === "string" && rec["family"].trim()) rawFam = rec["family"].trim();
      if (typeof rec["family_word"] === "string" && rec["family_word"].trim()) famWord = rec["family_word"].trim();
    }
    pairs = providerFamilyPairs(host);
  }
  const canonFam = rawFam !== null ? canonicalFamily(rawFam, pairs) : (famWord !== null ? canonicalFamily(famWord, pairs) : null);
  let bestRank = -1;
  let bestVal = DEFAULT_CEILING_X;
  for (const item of raw) {
    if (typeof item !== "string") continue;
    const word = item.trim();
    const eq = word.indexOf("=");
    let rank: number;
    let valText: string;
    if (eq < 0) {
      rank = 0;
      valText = word;
    } else {
      const who = word.slice(0, eq).trim();
      valText = word.slice(eq + 1).trim();
      if (who.startsWith("@")) {
        if (who.slice(1) !== seat) continue;
        rank = 5;
      } else if (who === seat) {
        rank = 4;
      } else if (who === "*") {
        rank = 1;
      } else if ((rawFam !== null && who === rawFam) || (canonFam !== null && canonicalFamily(who, pairs) === canonFam)) {
        rank = 3;
      } else {
        continue;
      }
    }
    if (bestRank > rank) continue;
    const parsed = parseCeilingFactor(valText);
    if (parsed !== null) {
      bestRank = rank;
      bestVal = parsed;
    }
  }
  return bestVal;
}

function over(host: Host, seat: string, cap: number, live: number, parts: Map): boolean {
  const working = num(Object.prototype.hasOwnProperty.call(parts, "working") ? parts["working"] : live, "working");
  const waiting = num(Object.prototype.hasOwnProperty.call(parts, "waiting") ? parts["waiting"] : 0, "waiting");
  if (truthy(host.fact("setting", "subagent_cap.waiting_holds_lane"))) return live >= cap;
  const ceiling = waitingCeilingX(host, seat);
  return working >= cap || working + waiting >= Math.max(cap, Math.trunc(cap * ceiling));
}

function countText(live: number, parts: Map): string {
  if (!Object.prototype.hasOwnProperty.call(parts, "working")) return d(live, "live") + " live subagents";
  return (truthy(parts["partial"]) ? "at least " : "") + d(live, "live") + " live subagents (" + d(parts["working"], "working") +
    " working, " + d(need(parts, "waiting"), "waiting") + " " + WAITING + ")";
}

/** `SHARE_BINDS`: what a refusal says when the family share binds (`bind_share`), not the seat's own word. */
function shareBinds(share: string): string {
  return "The family share binds this cap, not your own word (" + share + "); raising your own cap changes nothing while it " +
    "binds. The levers are that family budget's N or its split weights (subagent_cap.family_lanes, a settings.set holder's " +
    "write; `fleet capacity board --mine` shows your own width and the split and which seats read idle), or a seat it is divided among going idle; " +
    "ask your lead in your standing room.";
}

/** What a refusal says when something other than the seat's own word binds the cap, or null: a hard ceiling
 * (`subagent_cap.ceiling`, which the door's evidence names with its end), else the family share. */
function heldBy(evidence: Map, share: string | null): string | null {
  if (truthy(evidence["ceiling_word"])) {
    const until = truthy(evidence["ceiling_until"]) ? "ends by itself at " + s(evidence["ceiling_until"]) : "has no end of its own";
    return "A hard ceiling binds this cap, not your own word (" + s(evidence["ceiling_word"]) + ", subagent_cap.ceiling); it " + until +
      ", and raising your own cap changes nothing before. The capacity rules write it (`fleet capacity probe --dry` says which " +
      "reading holds it); your own session is not bounded.";
  }
  return share ? shareBinds(share) : null;
}

function raiseText(host: Host, seat: string, cap: number, live: number, parts: Map, q: Map | null, held: string | null = null): string {
  if (held) return held;
  let n = cap + 1;
  while (over(host, seat, n, live, parts) && n < cap + live + 2) n += 1;
  n = Math.max(n, 2);
  const tomorrow = host.fact("clock.owner_tomorrow");
  const said = truthy(q) && q !== null ? q : {};
  if (said["basis"] === "mode") {
    return "The seat's " + (truthy(said["mode"]) ? s(said["mode"]) : "recorded") + " mode sets this cap and no cap word " +
      "outranks it; ask your lead in your standing room.";
  }
  const source = truthy(said["source"]) ? s(said["source"]) : "";
  if (source.startsWith("fleet seat set --qualified")) {
    return "Any seat may raise its own cap up to its family's current budget, with no settings grant (a count past the " +
      "budget is clamped to it); raise your own cap: fleet seat set " + seat + " --qualified " + n + ' --why "<why>"' +
      ". Past the budget, or for another seat, ask your lead in your standing room.";
  }
  const lanes = ownLanes(host, seat);
  if (lanes !== "unanswered" && typeof lanes["budget"] !== "number") {
    const fam = (typeof lanes["family"] === "string" && lanes["family"] !== "" ? lanes["family"]
      : typeof said["family"] === "string" && said["family"] !== "" ? said["family"] : "").toLowerCase();
    if (fam !== "" && localCardFamilies(host).includes(fam)) {
      const detail = cardCapDetail(said, source);
      return "The cards carry " + d(cap, "cap") + (detail !== "" ? " (" + detail + ")" : "") +
        ", your next free place takes it; no raise by hand.";
    }
    const why = typeof lanes["why"] === "string" && lanes["why"] !== "" ? " (" + lanes["why"] + ")" : "";
    return "A seat's own raise stands under its family's budget, and this family's did not read" + why +
      ", so fleet capacity set would refuse it; ask a holder of settings.set or your lead in your standing room.";
  }
  return "Any seat may raise its own cap up to its family's current budget, with no settings grant (a count past the " +
    "budget is clamped to it); raise your own cap: fleet capacity set " + seat + " " + n + " --until " + tomorrow +
    ' --because "<why>"' + ". Past the budget, or for another seat, ask your lead in your standing room.";
}

function capacityRead(host: Host, seat: string): Json | "unanswered" {
  try {
    const read = host.fact("capacity.read", seat);
    return read === null || read === undefined ? "unanswered" : read;
  } catch {
    return "unanswered";
  }
}

function familyWord(row: Map): string | null {
  const w = row["family_word"];
  if (typeof w === "string" && w !== "") return w.toLowerCase();
  const f = row["family"];
  return typeof f === "string" && f !== "" ? f.toLowerCase() : null;
}

function mates(host: Host, seat: string, otherFamily: boolean): { names: string[]; why: string | null; answered: boolean; cheap: boolean } {
  const none = (why: string, answered = true) => ({ names: [], why, answered, cheap: false });
  const read = capacityRead(host, seat);
  if (read === "unanswered") return none("the seats' room did not read", false);
  const doc = dict(read);
  const room = doc === null ? null : dict(doc["seats_room"]);
  const seats = room !== null && Array.isArray(room["seats"]) ? room["seats"] : null;
  if (seats === null) return none("the seats' room did not read");
  const rows = seats.map(dict).filter((r): r is Map => r !== null && typeof r["name"] === "string" && r["name"] !== "");
  const mine = rows.find((r) => r["name"] === seat) ?? {};
  const own = (word: (row: Map) => string | null): string | null => {
    const said = word(mine);
    if (said !== null) return said;
    try {
      const rec = dict(host.fact("seat.record", seat));
      return rec === null ? null : word(rec);
    } catch {
      return null;
    }
  };
  const projectWord = (r: Map): string | null => typeof r["project"] === "string" && r["project"] !== "" ? r["project"] : null;
  const project = own(projectWord);
  if (project === null) return none("your project did not read");
  const family = otherFamily ? own(familyWord) : null;
  if (otherFamily && family === null) return none("your family did not read");
  const names = rows
    .filter((r) => r["name"] !== seat && projectWord(r) === project && typeof r["room"] === "number" && r["room"] > 0 &&
      r["live"] === true && (!otherFamily || (familyWord(r) ?? family) !== family))
    .map((r) => String(r["name"]));
  let sendable: Map | null = null;
  try {
    sendable = dict(host.fact("capacity.sendable", { seat, names }));
  } catch {
    sendable = null;
  }
  const allowed = sendable !== null && Array.isArray(sendable["names"]) ? sendable["names"] : null;
  return {
    names: names.filter((n) => allowed === null || allowed.includes(n)).slice(0, 2), why: null, answered: true,
    cheap: sendable !== null && sendable["cheap"] === true,
  };
}

function paceZeroTail(host: Host, seat: string, evidence: Map): string {
  const until = truthy(evidence["ceiling_until_said"]) ? s(evidence["ceiling_until_said"])
    : truthy(evidence["ceiling_until"]) ? s(evidence["ceiling_until"]) : "";
  const ends = until !== "" ? "ends " + until : "has no end of its own";
  const free = mates(host, seat, false);
  const room = free.names.length > 0
    ? free.names.join(" and ") + (free.names.length === 1 ? " has" : " have") + " a free place"
    : free.why !== null ? free.why + ", so no teammate is named" : "no teammate of yours has a free place";
  return "Pace bound " + ends + "; " + room + ".";
}

function fullCapTail(host: Host, seat: string, cap: number): string {
  const free = mates(host, seat, true);
  if (!free.answered) return "";
  if (free.cheap && cap > 0 && free.why === null && free.names.length === 0) {
    return " all " + d(cap, "cap") + " places are taken: this waits for the next one that ends; it stays yours.";
  }
  const room = free.names.length > 0
    ? free.names.join(" and ") + " of another family " + (free.names.length === 1 ? "has" : "have") + " a free place"
    : free.why !== null ? free.why + ", so no teammate of another family is named" : "no teammate of another family has a free place";
  if (free.cheap && free.why === null) return " " + room + ".";
  return " " + room + "; a strong seat writes the red test, they build, you read the end.";
}

function localCardFamilies(host: Host): string[] {
  const out: string[] = [];
  try {
    const raw = host.fact("setting", "seats.node_endpoint_families");
    if (!Array.isArray(raw)) return out;
    for (const item of raw) {
      if (typeof item !== "string") continue;
      const colon = item.indexOf(":");
      if (colon <= 0) continue;
      const fam = item.slice(colon + 1).trim().toLowerCase();
      if (fam && !out.includes(fam)) out.push(fam);
    }
  } catch {
    return out;
  }
  return out;
}

function cardCapDetail(said: Map, source: string): string {
  const words = said["words"];
  if (Array.isArray(words)) {
    const items: string[] = [];
    for (const w of words) {
      if (typeof w === "string" && w.trim() !== "") items.push(s(w.trim()));
    }
    if (items.length > 0) return items.join("; ");
  }
  const until = typeof said["until"] === "string" && said["until"].trim() !== "" ? "until " + s(said["until"].trim()) : "";
  if (source !== "" && until !== "") return source + ", " + until;
  return until !== "" ? until : source;
}

function ownLanes(host: Host, seat: string): Map | "unanswered" {
  const read = capacityRead(host, seat);
  if (read === "unanswered") return "unanswered";
  const doc = dict(read);
  if (doc === null) return {};
  return dict(doc["family_lanes"]) ?? {};
}

function unreadCount(host: Host, seat: string, cap: number | null, act: string, why: Map, unread: string): Verdict {
  const what = truthy(why["what"]) ? s(why["what"]) : "the live-subagent census";
  const how = truthy(why["how"]) ? s(why["how"]) : "no reader said why";
  const prefix = host.fact("friction.bypass_prefix");
  const text = "[fleet argv-guard] NOTE: subagent cap NOT CHECKED for " + seat + " (cap " + (cap === null ? "UNKNOWN" : s(cap)) +
    ", " + act + "): " + unread + " did not read: " + what + " " + how + "; spawn allowed, an unread cap never refuses. " +
    "Counted as " + prefix + "cant-tell.subagent-cap.";
  // `friction.record("argv-guard", prefix + "cant-tell.subagent-cap", session=payload["session_id"],
  // facts={"reader": why["reader"] or "unknown", "ms": str(why.get("ms", ""))})`.
  const session = host.fact("payload", "session_id");
  const facts = { reader: truthy(why["reader"]) ? s(why["reader"]) : "unknown", ms: "ms" in why ? s(why["ms"]) : "" };
  return {
    kind: "note",
    text,
    effects: [{
      op: "friction_record",
      args: { guard: "argv-guard", reason: prefix + "cant-tell.subagent-cap", session: typeof session === "string" ? session : null, facts },
    }],
  };
}

function capZeroRefusal(seat: string, reason: string, evidence: Map): Verdict {
  return {
    kind: "refuse",
    reason,
    name: "subagent-cap",
    effects: evidence["ceiling_paced"] === true ? [] : [{ op: "mood_blocker_write", args: { seat, blocker: reason } }],
  };
}

/** What the rule calls a message that wakes a finished helper. It is told, never refused: the helper's warm context is
 * already paid for, so a wake past the width gets one line and the call goes on. */
const WAKE = "resume a finished subagent";

function wakeNote(cap: number, live: number, parts: Map): Verdict {
  const working = num(Object.prototype.hasOwnProperty.call(parts, "working") ? parts["working"] : live, "working");
  const next = d((working >= cap ? working : live) + 1, "live") + (truthy(parts["partial"]) ? " or more" : "");
  return {
    kind: "note",
    text: "[fleet argv-guard] NOTE: this wakes helper " + next + " of " + d(cap, "cap") +
      ": let one finish first, or hand it to one that runs.",
  };
}

function fullNote(host: Host, seat: string): string | null {
  const full = host.fact("subagents.full", seat);
  if (full === null) return null;
  const end = full.end === null || full.end === undefined ? "" :
    " It is told to end at " + full.end + " tokens: that is the share of its window (subagent_cap.full_share) less the 20,000 tokens Claude Code keeps for a reply.";
  return "[fleet argv-guard] NOTE: this helper holds " + full.held + " tokens of " + full.window +
    ": give the next work to a new one, with its report." + end;
}

function judgeCount(host: Host, seat: string, act: string, cap: number, source: string, q: Map | null,
  held: string | null = null): Verdict {
  const census: LiveCensus = host.fact("subagents.live", { enough: cap });
  const parts = census.parts;
  if (census.live === null) return unreadCount(host, seat, cap, act, census.why, "the live count");
  const live = census.live;
  if (act === WAKE) return over(host, seat, cap, live, parts) ? wakeNote(cap, live, parts) : ABSTAIN;
  if (!over(host, seat, cap, live, parts)) {
    if (live >= cap) {
      return {
        kind: "note",
        text: "[fleet argv-guard] NOTE: subagent cap (" + act + "): seat " + seat + " has " + countText(live, parts) + ", cap " +
          d(cap, "cap") + ": allowed, a waiting child holds no lane (subagent_cap.waiting_holds_lane is off).",
      };
    }
    return ABSTAIN;
  }
  return {
    kind: "refuse",
    reason: "subagent cap (" + act + "): seat " + seat + " has " + countText(live, parts) + ", cap " + d(cap, "cap") + " [" +
      source + "]. Drain existing children through land; kill none. " + raiseText(host, seat, cap, live, parts, q, held) +
      fullCapTail(host, seat, cap),
    name: "subagent-cap",
  };
}

function oneCeiling(host: Host): boolean {
  return host.fact("setting", "capacity.one_ceiling") === true;
}

/** `bind_share(limit, source, shared)`: the limit bounded by a proved share, and when the share lowered it, a source naming
 * it and the share's own source as `binds`. */
function bindShare(limit: number | null, source: string, shared: Json): [number | null, string, string | null] {
  const final = bounded(limit, shared);
  if (truthy(shared) && Array.isArray(shared) && shared[0] !== null && shared[0] !== undefined && final !== limit) {
    return [final, s(shared[1]) + " caps " + source, s(shared[1])];
  }
  return [final, source, null];
}

/** `_unmeasured_source(source, q)`: the bracket an unmeasured qualification's refusal names. */
function unmeasuredSource(source: string, q: Map): string {
  return "limit_of: " + source + "; qualification unmeasured: " + s(q["why"]);
}

/** `bounded(final, shared)`: the width bounded by a proved share. */
function bounded(final: number | null, shared: Json): number | null {
  if (!truthy(shared) || !Array.isArray(shared) || shared[0] === null || shared[0] === undefined) return final;
  const lanes = num(shared[0], "share");
  return final === null ? lanes : Math.min(final, lanes);
}

function unmeasured(host: Host, seat: string, act: string, q: Map, evidence: Map): Verdict {
  const why = { reader: "qualification", what: "the seat's qualification", how: "is unmeasured: " + s(q["why"]) };
  const got = host.fact("subagent_cap.limit", seat);
  if ("raised" in got) {
    if (!CAUGHT.includes(got.raised) && got.raised !== "FamilyUnknown") throw new Error(got.raised + ": " + got.text);
    return unreadCount(host, seat, null, act, { ...why, how: why.how + "; and limit_of did not read (" + got.text + ")" }, "the cap");
  }
  let limit = got.limit === null ? null : num(got.limit, "limit");
  let said = got.source;
  let binds: string | null = null;
  if (oneCeiling(host)) [limit, said, binds] = bindShare(limit, got.source, host.fact("familylanes.share", seat));
  if (limit === null) {
    return unreadCount(host, seat, null, act, { ...why, how: why.how + "; and limit_of names no ceiling (" + got.source + ")" },
      "the cap");
  }
  const held = heldBy(evidence, binds);
  if (limit === 0 && act !== WAKE) {
    const tail = evidence["ceiling_paced"] === true
      ? paceZeroTail(host, seat, evidence)
      : raiseText(host, seat, 0, 0, {}, null, held) + fullCapTail(host, seat, 0);
    return capZeroRefusal(seat,
      "subagent cap (" + act + "): seat " + seat + " is main-agent-only, cap 0 [" + unmeasuredSource(said, q) +
      "]. Drain existing children through land; kill none. " + tail, evidence);
  }
  return judgeCount(host, seat, act, limit, unmeasuredSource(said, q), null, held);
}

function agyList(host: Host): Verdict {
  const args = dict(dict(host.fact("payload", "toolCall"))?.["args"]);
  if (args?.["Action"] !== "list" || host.fact("setting", "subagent_cap.agy_list_refused") !== true) return ABSTAIN;
  const of = host.fact("seat.of");
  const seat = "seat" in of && of.seat ? of.seat : null;
  return {
    kind: "refuse",
    reason: "this call loads every old helper and holds gigabytes of memory until a restart. Run \"fleet seat helpers" +
      (seat === null ? "\" with your seat's name" : " " + seat + "\"") + " instead: it lists the helpers that run now.",
    name: "agy-helper-list",
  };
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.tool === "manage_subagents") return agyList(host);
  if (facts.tool === "SendMessage" && !host.fact("subagents.resumes")) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  const seat = of.seat;
  if (!seat) return ABSTAIN;
  const wakes = facts.tool === "SendMessage" || (facts.tool === "run_subagent" && truthy(host.fact("subagents.resumes")));
  const verdict = judgeCap(facts, host, seat, wakes);
  const full = wakes && (verdict.kind === "abstain" || verdict.kind === "note") ? fullNote(host, seat) : null;
  if (full === null) return verdict;
  return verdict.kind === "note" ? { ...verdict, text: verdict.text + "\n" + full } : { kind: "note", text: full };
}

function judgeCap(facts: Facts, host: Host, seat: string, wakes: boolean): Verdict {
  const act = wakes ? WAKE : facts.tool === "Workflow" ? "start a workflow" : "spawn";
  const got = host.fact("subagent_cap.qualification", seat);
  if ("raised" in got) {
    if (got.raised === "FamilyUnknown") {
      return unreadCount(host, seat, null, act, { reader: "family-custody", what: "the seat's family custody", how: got.text },
        "the cap");
    }
    if (!CAUGHT.includes(got.raised)) throw new Error(got.raised + ": " + got.text);
    return unreadCount(host, seat, null, act, {
      reader: "qualification", what: "the seat's qualification read", how: "raised " + got.raised + " (" + got.text + ")",
    }, "the cap");
  }
  const evidence = dict(got.evidence);
  if (evidence === null) throw new TypeError("the qualification's evidence is not a dict");
  const q = dict(need(evidence, "qualification"));
  if (q === null) throw new TypeError("the qualification is not a dict");
  if (q["basis"] === "unmeasured") return unmeasured(host, seat, act, q, evidence);
  let source = "qualified " + d(need(evidence, "qualified"), "qualified") + " (" + s(need(q, "basis")) + ": " + s(need(q, "why")) + ")";
  if (truthy(evidence["family_word"])) source += "; " + s(evidence["family_word"]) + " caps it";
  const binds = truthy(evidence["share_bound"]) ? s(evidence["share_bound"]) : null;
  if (binds !== null) source += "; " + binds + " caps it";
  if (truthy(evidence["ceiling_word"])) source += "; " + s(evidence["ceiling_word"]) + " caps it";
  const held = heldBy(evidence, binds);
  const cap = got.cap;
  if (cap === 0 && act !== WAKE) {
    const tail = evidence["ceiling_paced"] === true
      ? paceZeroTail(host, seat, evidence)
      : raiseText(host, seat, 0, 0, {}, q, held) + fullCapTail(host, seat, 0);
    return capZeroRefusal(seat,
      "subagent cap (" + act + "): seat " + seat + " is main-agent-only, cap 0 [" + source + "]. Drain existing " +
      "children through land; kill none. " + tail, evidence);
  }
  return judgeCount(host, seat, act, num(cap, "cap"), source, q, held);
}
