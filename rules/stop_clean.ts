import type { Effect, Facts, Host, RungDescriptor, StopReplyData, Verdict } from "../host.d.ts";

const TAG = "[fleet stop-guard] ";

const STOP_UNSEATED_NOTE =
  "[fleet] this session carries no seat stamp (FLEET_CHAT_NAME) and no roster binding, so its stop holds nothing of a seat's; `fleet chat join --seat <seat>` binds it. Said once per context.";

const HOOKTEXT_SHORT_INBOX =
  "An addressed row is waiting. Handled? `fleet chat ack <id> <id>` clears them. Else act: `fleet chat read --id <id> --full` prints a cut row whole; `fleet chat read --caught-up` passes the whole set. A re-stop passes.";

const HOOKTEXT_SHORT_BEACON =
  "No live `fleet chat wait --seat <seat>`: nothing wakes this seat, rows wait unread, dispatch stalls. Arm it BEFORE ending the turn as a harness background task; a re-stop passes unless a wait you armed since has already exited.";

export const descriptor: RungDescriptor = {
  id: "stop-clean",
  events: ["Stop"],
  phase: "judge",
  cost: "costly",
  facts: [
    "payload:agent_id",
    "stop.context",
    "chat.inbox",
    "chat.beacon",
    "stop.reply_data",
  ],
  effects: [
    "stopreply_latch",
    "inbox_latch",
    "beacon_latch",
    "hooktext_teach",
    "keeper_nag_mark",
    "record_event",
    "friction_record",
  ],
};

interface HelperNag {
  readonly hold: string;
  readonly seat: string;
  readonly session: string | null;
  readonly count: number;
}

interface StopContextExt {
  readonly stop_hook_active: boolean;
  readonly seat: string | null;
  readonly session: string | null;
  readonly keeping: boolean;
  readonly nested_run?: boolean;
  readonly inbox_enabled: boolean;
  readonly beacon_enabled: boolean;
  readonly unseated_taught: boolean;
  readonly inbox_taught: boolean;
  readonly beacon_taught: boolean;
  readonly has_last_assistant_message: boolean;
  readonly last_assistant_message: string | null;
  readonly stop_line_chars?: number;
  readonly helper_nag?: HelperNag | null;
}

function overBudget(text: string, limit: number): number {
  let worst = 0;
  const lines = text.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    const past = Array.from(lines[i]).length - limit;
    if (past > worst) worst = past;
  }
  return worst;
}

function shortOf(kind: string): string | null {
  if (kind === "inbox") return HOOKTEXT_SHORT_INBOX;
  if (kind === "beacon") return HOOKTEXT_SHORT_BEACON;
  return null;
}

const LONE_COMMON = 0.04;
const CENSUS_MIN_TURNS = 400;
const INFLECT_SUFFIXES = ["es", "ing", "ed", "s", ""];

function isAsciiWord(code: number): boolean {
  return (code >= 97 && code <= 122) || (code >= 48 && code <= 57);
}

function probeInflects(probe: string): boolean {
  return Array.from(probe).length >= 4 && /^\p{L}+$/u.test(probe);
}

/** First word-boundary match of `probe` in lowercased `low`, matching `store/resolve.py:_probe_re`. */
function probeFind(probe: string, low: string): readonly [number, number] | null {
  if (!probe) return null;
  const inflect = probeInflects(probe);
  let start = 0;
  while (start <= low.length - probe.length) {
    const pos = low.indexOf(probe, start);
    if (pos < 0) return null;
    const leftOk = pos === 0 || !isAsciiWord(low.charCodeAt(pos - 1));
    if (leftOk) {
      const baseEnd = pos + probe.length;
      if (inflect) {
        for (let k = 0; k < INFLECT_SUFFIXES.length; k++) {
          const suf = INFLECT_SUFFIXES[k];
          if (low.startsWith(suf, baseEnd)) {
            const end = baseEnd + suf.length;
            if (end === low.length || !isAsciiWord(low.charCodeAt(end))) {
              return [pos, end];
            }
          }
        }
      } else if (baseEnd === low.length || !isAsciiWord(low.charCodeAt(baseEnd))) {
        return [pos, baseEnd];
      }
    }
    start = pos + 1;
  }
  return null;
}

function inflectionAlias(p: string, q: string): boolean {
  const [shortP, other] = Array.from(p).length <= Array.from(q).length ? [p, q] : [q, p];
  const m = probeFind(shortP, other);
  return m !== null && m[0] === 0 && m[1] === other.length;
}

function distinctSupport(spans: readonly (readonly [string, readonly [number, number]])[]): boolean {
  for (let i = 0; i < spans.length; i++) {
    const [p, [a, b]] = spans[i];
    for (let j = i + 1; j < spans.length; j++) {
      const [q, [c, d]] = spans[j];
      if ((b <= c || d <= a) && !inflectionAlias(p, q)) return true;
    }
  }
  return false;
}

function isAsciiAlnum(code: number): boolean {
  return (code >= 48 && code <= 57) || (code >= 65 && code <= 90) || (code >= 97 && code <= 122);
}

/** `replyresolve._carries`: `marker` as a word of its own, no ASCII letter or digit on either side. */
function carries(text: string, marker: string): boolean {
  let start = 0;
  while (true) {
    const pos = text.indexOf(marker, start);
    if (pos < 0) return false;
    const end = pos + marker.length;
    if (!(pos > 0 && isAsciiAlnum(text.charCodeAt(pos - 1))) && !(end < text.length && isAsciiAlnum(text.charCodeAt(end)))) {
      return true;
    }
    start = pos + 1;
  }
}

/** `replyresolve._report`: more than one line holding anything but spaces, tabs and carriage returns. */
function isReport(text: string): boolean {
  const lines = text.split("\n");
  let full = 0;
  for (let i = 0; i < lines.length; i++) {
    const ln = lines[i];
    for (let j = 0; j < ln.length; j++) {
      const c = ln.charCodeAt(j);
      if (c !== 32 && c !== 9 && c !== 13) {
        full += 1;
        break;
      }
    }
    if (full > 1) return true;
  }
  return false;
}

/** `replyresolve.owed`: [] for an entry that lists no answers; else the markers the reply lacks, or null when it owes
 *  nothing (every marker is there, or the reply is one line and was never asked). */
function owed(answers: readonly string[], text: string): readonly string[] | null {
  if (answers.length === 0) return [];
  if (!isReport(text)) return null;
  const lacks: string[] = [];
  for (let i = 0; i < answers.length; i++) {
    if (!carries(text, answers[i])) lacks.push(answers[i]);
  }
  return lacks.length > 0 ? lacks : null;
}

/** `replyresolve.block` + `store.resolve_prompt` over Python's published `arrival.reply` snapshot. */
function resolveReply(
  text: string,
  data: Extract<StopReplyData, { readonly status: "ok" }>,
): { readonly hold: string; readonly effect: Effect | null; readonly winnerId: string } | null {
  if (!text.trim() || data.entries.length === 0) return null;
  const maxChars = data.max_chars > 0 ? data.max_chars : 8000;
  const chars = Array.from(text);
  const tailLow = (chars.length <= maxChars ? text : chars.slice(chars.length - maxChars).join("")).toLowerCase();
  let anySub = false;
  for (let i = 0; i < data.entries.length && !anySub; i++) {
    const probes = data.entries[i].probes;
    for (let j = 0; j < probes.length; j++) {
      const p = probes[j][0];
      if (p && tailLow.includes(p)) {
        anySub = true;
        break;
      }
    }
  }
  if (!anySub) return null;

  const censusMeasured = data.census.turns >= CENSUS_MIN_TURNS;
  const censusFrac = (word: string): number => {
    if (data.census.turns <= 0) return 0.0;
    const count = data.census.df[word.toLowerCase()] ?? 0;
    return count / data.census.turns;
  };

  const foundCache: Map<string, readonly [number, number] | null> = new Map();
  const scored: {
    readonly multiRank: boolean;
    readonly score: number;
    readonly recency: number;
    readonly idx: number;
    readonly lacks: readonly string[];
  }[] = [];

  for (let i = 0; i < data.entries.length; i++) {
    const e = data.entries[i];
    const minLen = e.type === "heuristic" ? 3 : 1;
    let specific = false;
    const matched: string[] = [];
    const spans: (readonly [string, readonly [number, number]])[] = [];
    for (let j = 0; j < e.probes.length; j++) {
      const [p, isGeneric] = e.probes[j];
      if (!p || Array.from(p).length < minLen || !tailLow.includes(p)) continue;
      let sp = foundCache.get(p);
      if (sp === undefined) {
        sp = probeFind(p, tailLow);
        foundCache.set(p, sp);
      }
      if (sp !== null) {
        matched.push(p);
        spans.push([p, sp]);
        if (!isGeneric) specific = true;
      }
    }
    if (matched.length === 0 || !specific) continue;
    const multi = matched.some((m) => m.includes(" ")) || (matched.length > 1 && distinctSupport(spans));
    if (!multi && censusMeasured) {
      let maxFrac = 0.0;
      for (let k = 0; k < matched.length; k++) {
        const f = censusFrac(matched[k]);
        if (f > maxFrac) maxFrac = f;
      }
      if (maxFrac > LONE_COMMON) continue;
    }
    let invDf = 0.0;
    for (let k = 0; k < matched.length; k++) {
      const d = data.df[matched[k]] ?? 1;
      invDf += 1.0 / (d > 0 ? d : 1);
    }
    const lacks = owed(e.answers, text);
    if (lacks === null) continue;
    scored.push({ multiRank: Boolean(data.rank_multi && multi), score: e.confidence * invDf, recency: e.recency, idx: i, lacks });
  }
  if (scored.length === 0) return null;
  scored.sort((a, b) => {
    if (a.multiRank !== b.multiRank) return a.multiRank ? -1 : 1;
    if (a.score !== b.score) return b.score - a.score;
    if (a.recency !== b.recency) return b.recency - a.recency;
    return a.idx - b.idx;
  });
  const winner = data.entries[scored[0].idx];
  if (data.latched_digest !== null && data.latched_digest === data.reply_digest) {
    return null;
  }
  const lacks = scored[0].lacks;
  const hold = `${TAG}REPLY(${winner.id}): your reply's own words reach this rule. Act on it in this turn; if it does not apply, end again (this reply will not be stopped twice).\n  ${winner.line}${lacks.length > 0 ? `\n  Your reply lacks: ${lacks.join(", ")}.` : ""}`;
  const effect: Effect | null = data.latch_path
    ? { op: "stopreply_latch", args: { path: data.latch_path, digest: data.reply_digest, trigger: winner.id } }
    : null;
  return { hold, effect, winnerId: winner.id };
}

/** Record whether a prior stop-reply hold led the seat to change its reply ("acted") or end unchanged ("dismissed").
 *  Writes at most once per latch (marking the latch counted) so repeated Stops never double-count. */
function appendReplyOutcome(
  data: Extract<StopReplyData, { readonly status: "ok" }>,
  session: string | null,
  outcome: "acted" | "dismissed",
  writeCountedLatch: boolean,
  effects: Effect[],
): void {
  if (!data.latched_digest || !data.latched_trigger || data.latched_counted) return;
  effects.push({
    op: "friction_record",
    args: {
      guard: "stop-guard",
      kind: "outcome",
      reason: outcome === "acted" ? "Stop:stop-reply:acted" : "Stop:stop-reply:dismissed",
      session,
      facts: { cell: `stop-reply:${data.latched_trigger}`, outcome },
    },
  });
  if (writeCountedLatch && data.latch_path) {
    effects.push({
      op: "stopreply_latch",
      args: { path: data.latch_path, digest: data.latched_digest, trigger: data.latched_trigger, counted: true },
    });
  }
}

function reStop(facts: Facts, ctx: StopContextExt, host: Host): Verdict {
  const effects: Effect[] = [];
  if (ctx.seat !== null && ctx.has_last_assistant_message && ctx.last_assistant_message !== null) {
    const replyData = host.fact("stop.reply_data");
    if (replyData.status === "ok" && replyData.latched_digest && replyData.latched_trigger && !replyData.latched_counted) {
      const outcome = replyData.reply_digest === replyData.latched_digest ? "dismissed" : "acted";
      appendReplyOutcome(replyData, ctx.session, outcome, true, effects);
    }
  }
  if (ctx.seat === null || ctx.keeping || ctx.nested_run === true || !ctx.beacon_enabled || passedOver(facts, "stop-beacon")) {
    return { kind: "abstain", effects: effects.length > 0 ? effects : undefined };
  }
  const beacon = host.fact("chat.beacon");
  if (beacon.status === "not_moved") {
    return { kind: "abstain", effects: effects.length > 0 ? effects : undefined };
  }
  if (beacon.latch) effects.push({ op: "beacon_latch", args: beacon.latch });
  if (beacon.hold === null && beacon.rest) return { kind: "note", text: beacon.rest, effects: effects.length > 0 ? effects : undefined };
  if (beacon.hold !== null) {
    const stopLimit = typeof ctx.stop_line_chars === "number" ? ctx.stop_line_chars : 300;
    return {
      kind: "refuse",
      reason: formatHeld([["beacon", beacon.hold]], ctx.inbox_taught, ctx.beacon_taught, ctx.session, stopLimit, effects),
      name: "stop-beacon",
      effects: effects.length > 0 ? effects : undefined,
    };
  }
  return { kind: "abstain", effects: effects.length > 0 ? effects : undefined };
}

function formatHeld(
  items: readonly (readonly [string, string])[],
  inboxTaught: boolean,
  beaconTaught: boolean,
  session: string | null,
  stopLineChars: number,
  effects: Effect[],
): string {
  const lines: string[] = [];
  const pulls: string[] = [];
  for (let i = 0; i < items.length; i++) {
    const kind = items[i][0];
    const raw = items[i][1];
    const line = raw.startsWith(TAG) ? raw.slice(TAG.length) : raw;
    const past = overBudget(line, stopLineChars);
    if (past > 0) {
      effects.push({
        op: "record_event",
        args: { name: `hooktext.over-budget:${kind}:${past} chars past hooktext.stop_line_chars` },
      });
    }
    lines.push(items.length === 1 ? line : `${i + 1}. ${line}`);
    const text = shortOf(kind);
    if (text !== null) {
      const taught = kind === "inbox" ? inboxTaught : kind === "beacon" ? beaconTaught : false;
      if (taught) {
        pulls.push(kind);
      } else {
        lines.push(`   ${text}`);
        if (session) {
          effects.push({
            op: "hooktext_teach",
            args: { session, kind, home: null },
          });
        }
      }
    }
  }
  const head = `${TAG}Stop held${items.length > 1 ? ` (${items.length})` : ""}: `;
  const joined = lines.join("\n");
  const base = items.length > 1 ? `${head}\n${joined}` : `${head}${joined}`;
  if (pulls.length === 0) return base;
  return `${base}\nFull text: ${pulls.map((k) => `\`fleet store get hook:${k}\``).join(", ")}`;
}

// A helper runs under its seat's name, and the rows, the beacon and the mood it would be held for are the seat's main
// session's to answer. Its Stop is judged as a kept old session's is. The host names a helper of any program by `agent_id`
// (fleetd-hooks helper.rs); a session it cannot tell is held as a main one.
function isHelper(host: Host): boolean {
  const agent = host.fact("payload", "agent_id");
  return typeof agent === "string" && agent.trim() !== "";
}

/** Whether this hold was turned down by the owner and the rule is asked for what stands behind it. */
function passedOver(facts: Facts, name: string): boolean {
  return facts.passed_over !== undefined && facts.passed_over.includes(descriptor.id + "/" + name);
}

export function judge(facts: Facts, host: Host): Verdict {
  const read: StopContextExt = host.fact("stop.context");
  const ctx: StopContextExt = isHelper(host) ? { ...read, keeping: true } : read;
  if (ctx.stop_hook_active) return reStop(facts, ctx, host);

  if (ctx.seat === null) {
    if (ctx.unseated_taught) return { kind: "abstain" };
    const teachEffects: Effect[] | undefined = ctx.session
      ? [{ op: "hooktext_teach", args: { session: ctx.session, kind: "stop-unseated", home: null } }]
      : undefined;
    return { kind: "note", text: STOP_UNSEATED_NOTE, effects: teachEffects };
  }

  // Resolve the reply BEFORE inbox/beacon so a fail-closed deferral returns before touching their latches or emitting
  // a partial refusal.
  let replyHold: string | null = null;
  let replyWinnerId: string | null = null;
  const effects: Effect[] = [];

  if (ctx.has_last_assistant_message && ctx.last_assistant_message !== null && !passedOver(facts, "stop-reply")) {
    const replyData = host.fact("stop.reply_data");
    if (replyData.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${replyData.reason ?? "stop.reply_resolve"}` };
    }
    const hit = resolveReply(ctx.last_assistant_message, replyData);
    if (hit !== null) {
      replyHold = hit.hold;
      replyWinnerId = hit.winnerId;
    }
    if (replyData.latched_digest && replyData.latched_trigger && !replyData.latched_counted) {
      if (replyData.latched_digest === replyData.reply_digest) {
        appendReplyOutcome(replyData, ctx.session, "dismissed", true, effects);
      } else if (replyWinnerId === null) {
        appendReplyOutcome(replyData, ctx.session, "acted", true, effects);
      } else if (replyWinnerId !== replyData.latched_trigger) {
        appendReplyOutcome(replyData, ctx.session, "acted", false, effects);
      }
    }
    if (hit !== null && hit.effect !== null) {
      effects.push(hit.effect);
    }
  }

  const blocks: Array<readonly [string, string]> = [];
  // A resting seat's Stop owes no beacon (chat.beacon names the rest once): when nothing else holds, the turn ends with it.
  let restNote: string | null = null;
  // Neither does a run the seat started inside its session: the waiter and the rows are the enrolled session's.
  const owes = !ctx.keeping && ctx.nested_run !== true;
  let youngNote: string | null = null;
  if (owes && ctx.inbox_enabled && !passedOver(facts, "stop-inbox")) {
    const inbox = host.fact("chat.inbox");
    if (inbox.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${inbox.reason ?? "chat.inbox_unavailable"}` };
    }
    if (inbox.hold !== null) blocks.push(["inbox", inbox.hold]);
    if (inbox.latch) effects.push({ op: "inbox_latch", args: inbox.latch });
    youngNote = inbox.young ?? null;
  }
  if (owes && ctx.beacon_enabled && !passedOver(facts, "stop-beacon")) {
    const beacon = host.fact("chat.beacon");
    if (beacon.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${beacon.reason ?? "stop.beacon_epoch"}` };
    }
    if (beacon.hold !== null) blocks.push(["beacon", beacon.hold]);
    if (beacon.latch) effects.push({ op: "beacon_latch", args: beacon.latch });
    restNote = beacon.rest ?? null;
  }

  // Order: inbox, beacon, reply; the first names the refusal. One the owner turned down is answered by itself, before them.
  const every: Array<readonly [string, string]> = replyHold !== null ? [...blocks, ["reply", replyHold]] : blocks;
  const down = every.find(([k]) => facts.turned_down !== undefined && facts.turned_down.includes(descriptor.id + "/stop-" + k));
  const allBlocks = down !== undefined ? [down] : every;

  let refuseReason: string | null = null;
  let refuseName = "";
  let refuseCell: string | undefined = undefined;
  if (allBlocks.length > 0) {
    refuseName = "stop-" + allBlocks[0][0];
    if (allBlocks[0][0] === "reply" && replyWinnerId !== null) {
      refuseCell = `stop-reply:${replyWinnerId}`;
    }
    const stopLimit = typeof ctx.stop_line_chars === "number" ? ctx.stop_line_chars : 300;
    refuseReason = formatHeld(allBlocks, ctx.inbox_taught, ctx.beacon_taught, ctx.session, stopLimit, effects);
  } else if (!ctx.keeping && ctx.helper_nag && ctx.helper_nag.hold && !passedOver(facts, "keeper")) {
    if (ctx.helper_nag.session) {
      effects.push({
        op: "keeper_nag_mark",
        args: {
          seat: ctx.helper_nag.seat,
          session: ctx.helper_nag.session,
          count: ctx.helper_nag.count,
        },
      });
    }
    refuseReason = ctx.helper_nag.hold;
    refuseName = "keeper";
  }
  if (refuseReason !== null) {
    return {
      kind: "refuse",
      reason: refuseReason,
      name: refuseName,
      cell: refuseCell,
      effects: effects.length > 0 ? effects : undefined,
    };
  }
  const note = [youngNote, restNote].filter((n) => n !== null).join("\n");
  if (note !== "") return { kind: "note", text: note, effects: effects.length > 0 ? effects : undefined };
  return { kind: "abstain", effects: effects.length > 0 ? effects : undefined };
}
