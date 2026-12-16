// fleetd/hooks/rungs/owed_asks.py + fleetd/obligations.py (`aggregate`, `Projection`, `is_unknown`) +
// `_rationed` as a hosted rule: one OWED note from the chat ledger, the review source and the invite source.
//
// The three sources are facts: `owedasks.due` is the chat ledger's own read (its (id, line) rows and whether it was
// stale), `owedasks.reviews`/`owedasks.invites` are the construction-bound providers' Snapshots — null is UNBOUND,
// said UNKNOWN, never empty. The per-session UNKNOWN ration (`owed_asks._TOLD`) is host-owned per-session state:
// `state.session` in, `set_state` out, keyed by the payload's session exactly as `_TOLD`'s held session is.
//
// The after-answer ledger writes are effects, in the order `delivered()` makes them: `owed_told`
// (`owedasks.mark_told(seat, chat_ids)`) when chat debts were said, then `owed_refresh` (`owedasks.refresh(seat)`)
// when the ledger read stale; the host runs both once the answer has left, under the ledger's own lock. A fact answered
// `{not_moved}` (the ledger reader's word that only Python can say this call:
// rust/crates/fleetd-rulehost/src/owed_facts.rs) sends the call to Python whole, at the read that said it.
//
// Deviations held to Python's own safe direction: a session_id that is not a string keys the state slot by its compact
// JSON (SessionKey::from_payload), where `_TOLD` keyed the raw value — two spellings of one session (5 and "5") share a
// slot here and not there; a seat returning to an OLD session id finds its earlier counts here where `_TOLD` reset them
// (session ids do not recur). An `int()` the setting's string form cannot parse in Unicode digits beyond ASCII rations
// nothing, as an unreadable limit does in Python.
import type { Effect, Facts, Host, Json, OwedRaised, RungDescriptor, SessionState, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "owed-asks",
  events: ["PostToolUse", "PostToolUseFailure"],
  phase: "judge",
  cost: "costly",
  facts: [
    "seat.of",
    "payload:session_id",
    "payload:agent_id",
    "owedasks.due",
    "owedasks.reviews",
    "owedasks.invites",
    "setting:owed_asks.unknown_per_session",
    "state.session",
  ],
  effects: ["set_state", "owed_told", "owed_refresh"],
};

const UNKNOWN_PER_SESSION = "owed_asks.unknown_per_session";
const UNKNOWN_HEAD = "[fleet] UNKNOWN owed ";
const CHAT_UNKNOWN_HEAD = "[fleet chat] UNKNOWN owed ";
const ABSTAIN: Verdict = { kind: "abstain" };
const VALUE_ERROR = "ValueError"; // recorded-literal: the `raised` field's type name; CPython spells it, no Python literal does
const UNPACK_TOO_MANY = "too many values to unpack (expected 2)"; // recorded-literal: CPython's own unpack text, recorded in the UNKNOWN line
const UNPACK_TOO_FEW = "not enough values to unpack (expected 2, got "; // recorded-literal: CPython's own unpack text, recorded in the UNKNOWN line

/** A run of Python's str.isspace() characters: what str.split() and str.strip() treat as blank. */
const PY_S = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_RUNS = new RegExp(PY_S + "+");
const PY_EDGE = new RegExp("^" + PY_S + "*$");
const PY_TRIM = new RegExp("^" + PY_S + "+|" + PY_S + "+$", "g");
/** `pk.launder`'s dropped categories (Cc, Cf, Zl, Zp), tab excepted. */
const LAUNDER = /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/u;

interface OwedDebt {
  readonly source: string;
  readonly identity: string | null;
  readonly line: string;
}

interface OwedEnded {
  readonly source: string;
  readonly kind: string;
  readonly identity: string;
}

interface Aggregate {
  readonly debts: OwedDebt[];
  readonly chatIds: string[];
  readonly ended: OwedEnded[];
}

interface Snapshot {
  readonly debts: Json[];
  readonly why: Json;
  readonly ended: Json[];
}

/** A source read's failure as `aggregate` catches it: the exception's type name and its `str()`. Thrown as a plain
 *  tagged object — a class's field declarations are not erasable syntax the stripper blanks. */
interface OwedRaise {
  readonly raised: string;
  readonly message: string;
}

function owedRaise(raised: string, text: string): OwedRaise {
  return { raised, message: text };
}

function isOwedRaise(exc: unknown): exc is OwedRaise {
  return typeof exc === "object" && exc !== null && "raised" in exc && "message" in exc;
}

function isObject(value: Json | undefined): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Python's truth of a JSON value (`if why:`, `not session`). */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined || value === false || value === 0 || value === "") return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return true;
}

/** `str(text)` for the scalars `_line` can meet; containers fall back to compact JSON (providers keep `why` a string). */
function pyStr(value: Json): string {
  if (typeof value === "string") return value;
  if (value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloat(value);
  return JSON.stringify(value) ?? "";
}

/** Python's str() of a float where JS differs (an integral float keeps ".0"). */
function pyFloat(value: number): string {
  return Number.isInteger(value) ? String(value) + ".0" : String(value);
}

/** `pk.launder`: drop Cc/Cf/Zl/Zp except tab. */
function scrub(text: string): string {
  let out = "";
  for (const ch of text) {
    if (ch === "\t" || !LAUNDER.test(ch)) out += ch;
  }
  return out;
}

/** `obligations._line`: `" ".join(str(text).split())` scrubbed — runs of Python whitespace collapse to one space. */
function line(text: Json): string {
  return scrub(pyStr(text).split(PY_RUNS).filter((p) => p !== "").join(" "));
}

/** `text.strip() == ""`: the string is blank under Python's whitespace set. */
function blank(text: string): boolean {
  return PY_EDGE.test(text);
}

/** `obligations.is_unknown`: an UNKNOWN line carries no identity and one of the two UNKNOWN heads. */
function isUnknown(entry: OwedDebt): boolean {
  return entry.identity === null &&
    (entry.line.startsWith(UNKNOWN_HEAD) || (entry.source === "chat" && entry.line.startsWith(CHAT_UNKNOWN_HEAD)));
}

/** Python's `for a, b in pair` unpack of one row: a 2-list or a 2-code-point string; else the raise it makes. */
function unpack2(value: Json): [Json, Json] {
  if (Array.isArray(value)) {
    if (value.length === 2) return [value[0], value[1]];
    throw owedRaise(VALUE_ERROR, value.length > 2 ? UNPACK_TOO_MANY : UNPACK_TOO_FEW + value.length + ")");
  }
  if (typeof value === "string") {
    const chars = Array.from(value);
    if (chars.length === 2) return [chars[0], chars[1]];
    throw owedRaise(VALUE_ERROR, chars.length > 2 ? UNPACK_TOO_MANY : UNPACK_TOO_FEW + chars.length + ")");
  }
  throw owedRaise("TypeError", "cannot unpack non-iterable " + pyTypeName(value) + " object");
}

/** The Python type name a JSON value's unpack/iteration error quotes. */
function pyTypeName(value: Json): string {
  if (value === null) return "NoneType";
  if (typeof value === "boolean") return "bool";
  if (typeof value === "number") return Number.isInteger(value) ? "int" : "float";
  if (typeof value === "object") return "dict";
  return typeof value;
}

/** Iterate a Snapshot field that must be a list: `for x in got.debts` raises `'int' object is not iterable` otherwise. */
function rowsOf(rows: Json): Json[] {
  if (!Array.isArray(rows)) {
    throw owedRaise("TypeError", "'" + pyTypeName(rows) + "' object is not iterable");
  }
  return rows as Json[];
}

/** A `{raised, text}` fact answer read back as the raise it stands for, or null for anything else. */
function raisedOf(answer: Json): OwedRaised | null {
  if (!isObject(answer)) return null;
  const raised = answer.raised;
  const text = answer.text;
  return typeof raised === "string" && typeof text === "string" ? { raised, text } : null;
}

/** `aggregate`'s per-source read of one provider answer: a Snapshot's JSON, a raise, or UNBOUND (null). */
function snapshotOf(answer: Json): Snapshot {
  if (answer === null) throw owedRaise(VALUE_ERROR, "canonical reader is not bound");
  const raised = raisedOf(answer);
  if (raised !== null) throw owedRaise(raised.raised, raised.text);
  if (!isObject(answer)) throw owedRaise("TypeError", "canonical reader must return Snapshot");
  return {
    debts: rowsOf(answer.debts === undefined ? [] : answer.debts),
    why: answer.why === undefined ? null : answer.why,
    ended: rowsOf(answer.ended === undefined ? [] : answer.ended),
  };
}

/** A fact's `{not_moved: why}`: the reader's word that the call is Python's whole; null for any other answer. */
function notMovedOf(answer: Json): string | null {
  return isObject(answer) && typeof answer.not_moved === "string" ? answer.not_moved : null;
}

/** `owedasks.due`'s answer as the chat Snapshot `aggregate` wraps it in: `Snapshot(rows)` — why None, ended (). */
function chatSnapshot(answer: Json): Snapshot {
  const raised = raisedOf(answer);
  if (raised !== null) throw owedRaise(raised.raised, raised.text);
  const rows = isObject(answer) && answer.rows !== undefined ? answer.rows : null;
  return { debts: rowsOf(rows), why: null, ended: [] };
}

/** `obligations.aggregate`: each canonical provider once; a broken owner is UNKNOWN, never hides the others. */
function aggregate(answers: readonly (readonly [string, Json])[]): Aggregate {
  const debts: OwedDebt[] = [];
  const chatIds: string[] = [];
  const ended: OwedEnded[] = [];
  for (const [source, answer] of answers) {
    const seen: Set<string> = new Set();
    let why: Json = null;
    const srcEnded: OwedEnded[] = [];
    try {
      const snap = source === "chat" ? chatSnapshot(answer) : snapshotOf(answer);
      why = snap.why;
      for (const pair of snap.ended) {
        const [kind, identity] = unpack2(pair);
        if (typeof kind !== "string" || kind === "" || typeof identity !== "string" || identity === "") {
          throw owedRaise(VALUE_ERROR, "ended work needs a kind and a full id");
        }
        srcEnded.push({ source, kind: line(kind), identity: line(identity) });
      }
      for (const pair of snap.debts) {
        const [identity, text] = unpack2(pair);
        if (source === "chat" && identity === null && typeof text === "string" && !blank(text)) {
          debts.push({ source, identity: null, line: line(text) });
          continue;    // an unread span is not a chat ask to mark_told
        }
        if (typeof identity !== "string" || identity === "" || typeof text !== "string" || blank(text)) {
          throw owedRaise(VALUE_ERROR, "canonical debt needs a full id and a line");
        }
        if (seen.has(identity)) continue;
        seen.add(identity);
        let shown = line(text);
        if (source !== "chat") shown = "[fleet] OWED ASK (" + source + " " + line(identity) + "): " + shown;
        debts.push({ source, identity, line: shown });
        if (source === "chat") chatIds.push(identity);
      }
    } catch (exc) {
      why = isOwedRaise(exc) ? exc.raised + ": " + exc.message
        : exc instanceof Error ? exc.name + ": " + exc.message : "Exception: " + String(exc);
    }
    if (why === null) {
      for (const e of srcEnded) ended.push(e);   // a source the read could not finish names no ended work
    }
    if (truthy(why)) {
      debts.push({ source, identity: null,
        line: UNKNOWN_HEAD + source + " source: " + line(why) + ". Obligations are not cleared." });
    }
  }
  // `tuple(dict.fromkeys(ended))`: dedup on (source, kind, identity), first occurrence wins.
  const seenEnded: Set<string> = new Set();
  const deduped: OwedEnded[] = [];
  for (const e of ended) {
    const key = e.source + "" + e.kind + "" + e.identity;
    if (!seenEnded.has(key)) {
      seenEnded.add(key);
      deduped.push(e);
    }
  }
  return { debts, chatIds, ended: deduped };
}

/** `Projection.text` over the rationed debts: the debt lines, then the ended-work count when any source reported it. */
function projectionText(debts: readonly OwedDebt[], ended: readonly OwedEnded[]): string | null {
  if (debts.length === 0) return null;
  const lines = debts.map((d) => d.line);
  if (ended.length > 0) {
    const owed = debts.filter((d) => !isUnknown(d)).length;
    const retired = ended.filter((e) => e.kind === "retired").length;
    const superseded = ended.filter((e) => e.kind === "superseded").length;
    lines.push("[fleet] OWED COUNT: " + owed + " owed, " + retired + " retired, " + superseded +
      " superseded; ended work is named here, never counted as clearance");
  }
  return lines.join("\n");
}

/** `int(settings.get(key))`: the setting's JSON as Python's int() reads it — truncating floats, 1/0 bools, strict digit
 *  strings (underscores between digits allowed). Anything else throws, and the caller rations nothing, as Python's
 *  `except` does. Non-ASCII digits int() would take are refused here: the unrationed every-call line is the safe side. */
function pyIntSetting(value: Json): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const m = /^([+-]?)(\d(?:_?\d)*)$/.exec(value.replace(PY_TRIM, ""));
    if (m !== null) {
      const digits = m[2].replace(/_/g, "");
      if (digits.length > 15) return m[1] === "-" ? -Infinity : Infinity;
      const n = Number(digits);
      return m[1] === "-" ? -n : n;
    }
  }
  throw new TypeError("int() argument is not an int");
}

/** The `{told: {seat: {source: count}}}` map inside a `state.session` value; anything else reads as empty. */
function toldOf(state: Json): { [seat: string]: { [source: string]: number } } {
  const out: { [seat: string]: { [source: string]: number } } = {};
  if (!isObject(state) || !isObject(state.told)) return out;
  for (const seat of Object.keys(state.told)) {
    const counts = state.told[seat];
    if (!isObject(counts)) continue;
    const held: { [source: string]: number } = {};
    for (const source of Object.keys(counts)) {
      const n = counts[source];
      if (typeof n === "number" && Number.isFinite(n)) held[source] = n;
    }
    out[seat] = held;
  }
  return out;
}

/** `SessionKey::from_payload`'s session: the string itself, else the value's compact JSON. */
function sessionKey(raw: Json): string {
  return typeof raw === "string" ? raw : JSON.stringify(raw) ?? "";
}

export function judge(_facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  const seat = of.seat;
  const rawSession = host.fact("payload", "session_id");
  if (seat === null || seat === "") return ABSTAIN;
  const rawAgent = host.fact("payload", "agent_id");
  const sidechain = typeof rawAgent === "string" && rawAgent.trim() !== "" ? rawAgent.trim() : null;
  if (sidechain !== null || !truthy(rawSession)) return ABSTAIN;

  // `obligations.aggregate` reads each canonical provider once, in this order; a raise inside one is its UNKNOWN, never a
  // lost call. A provider whose reader says `not_moved` sends the call to Python at that read, before the next is asked.
  const answers: [string, Json][] = [];
  for (const [source, fact] of [["chat", "owedasks.due"], ["review", "owedasks.reviews"], ["invite", "owedasks.invites"]] as const) {
    const answer = host.fact(fact, seat) as unknown as Json;
    const moved = notMovedOf(answer);
    if (moved !== null) return { kind: "cannot_decide", why: "not_moved:" + moved };
    answers.push([source, answer]);
  }
  const due = aggregate(answers);

  // `delivered()`, the rung's one after-answer item: `mark_told` of the chat ids said, then `refresh` when the ledger
  // read stale (`said.stale`, part of the `owedasks.due` answer). Both are after-phase effects, in that order.
  const after: Effect[] = [];
  if (due.chatIds.length > 0) after.push({ op: "owed_told", args: { seat, ids: due.chatIds } });
  const chat = answers[0][1];
  if (isObject(chat) && chat.stale === true) after.push({ op: "owed_refresh", args: { seat } });

  // `_rationed` + `_render`: each source's UNKNOWN line is kept for the session's first
  // `owed_asks.unknown_per_session` tellings; a limit that can't be read rations nothing — the old every-call line.
  let limit: number | null = null;
  try {
    limit = pyIntSetting(host.fact("setting", UNKNOWN_PER_SESSION));
  } catch {
    limit = null;
  }
  let kept: OwedDebt[] = due.debts;
  let effect: Effect | null = null;
  // Only an UNKNOWN line is rationed: with none, the per-session state is neither read nor written.
  if (limit !== null && due.debts.some(isUnknown)) {
    const snap = host.fact("state.session", "owed-asks") as SessionState;
    if (!isObject(snap as unknown as Json) || typeof snap.version !== "number" || typeof snap.now !== "number") {
      throw new TypeError("state.session is not a SessionState");
    }
    const told = toldOf(snap.state);
    const mine = told[seat] ?? {};
    const next: { [source: string]: number } = {};
    for (const source of Object.keys(mine)) next[source] = mine[source];
    kept = [];
    for (const entry of due.debts) {
      if (isUnknown(entry)) {
        const toldCount = next[entry.source] ?? 0;
        if (toldCount >= limit) continue;
        next[entry.source] = toldCount + 1;
      }
      kept.push(entry);
    }
    told[seat] = next;
    // A ration that moved no count writes nothing.
    if (kept.some(isUnknown)) effect = {
      op: "set_state",
      args: { rule: "owed-asks", session: sessionKey(rawSession), agent: null, expect: snap.version,
        value: { told } as unknown as Json },
    };
  }
  const effects: Effect[] = effect === null ? after : after.concat([effect]);
  const text = projectionText(kept, due.ended);
  if (text === null) return effects.length === 0 ? ABSTAIN : { kind: "abstain", effects };
  return effects.length === 0 ? { kind: "note", text } : { kind: "note", text, effects };
}
