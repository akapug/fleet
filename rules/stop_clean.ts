import type { Effect, Facts, Host, RungDescriptor, StopReplyData, Verdict } from "../host.d.ts";

const TAG = "[fleet stop-guard] ";

const STOP_UNSEATED_NOTE =
  "[fleet] this session carries no seat stamp (FLEET_CHAT_NAME) and no roster binding, so its stop holds nothing of a seat's; `fleet chat join --seat <seat>` binds it. Said once per context.";

const HOOKTEXT_SHORT_INBOX =
  "An addressed row is waiting. Handled? `fleet chat ack <id> <id>` clears them. Else act: `fleet chat read --id <id> --full` prints a cut row whole; `fleet chat read --caught-up` passes the whole set. A re-stop passes.";

const HOOKTEXT_SHORT_BEACON =
  "No live `fleet chat wait --seat <seat>`: nothing wakes this seat, rows wait unread, dispatch stalls. Arm it BEFORE ending the turn as a harness background task; a re-stop passes unless a wait you armed since has already exited.";

const HOOKTEXT_SHORT_PAUSED =
  "A row you called paused on capacity has an idle capable seat: move it, or say what actually blocks it. A re-stop passes.";

const PAUSED_WORDS = ["paused", "blocked", "held", "waiting", "stalled", "parked", "stuck", "on hold"];
const CAPACITY_WORDS = /\b(?:capacity|walled|wall|quota|rate[ -]limit|out of quota|sip|burn mode)\b/i;
const ROW_ID = /(?:\b[a-z][a-z0-9_-]{0,15}\/\d{1,6}\b|#\d{1,6}\b)/gi;

export const descriptor: RungDescriptor = {
  id: "stop-clean",
  events: ["Stop"],
  phase: "judge",
  cost: "costly",
  facts: [
    "stop.context",
    "chat.inbox",
    "chat.beacon",
    "stop.mood",
    "stop.held",
    "stop.away",
    "stop.reply_data",
    "stop.sensor",
    "stop.paused",
  ],
  effects: [
    "stopreply_latch",
    "inbox_latch",
    "beacon_latch",
    "mood_latch",
    "hooktext_teach",
    "keeper_nag_mark",
    "record_event",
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
  readonly native_enabled: boolean;
  readonly store_ok: boolean;
  readonly store_reason: string | null;
  readonly seat: string | null;
  readonly seat_error: string | null;
  readonly session: string | null;
  readonly primary_room: string;
  readonly keeping: boolean;
  readonly delivery_held: boolean;
  readonly phase_drain: boolean;
  readonly inbox_enabled: boolean;
  readonly beacon_enabled: boolean;
  readonly unseated_taught: boolean;
  readonly inbox_taught: boolean;
  readonly beacon_taught: boolean;
  readonly has_last_assistant_message: boolean;
  readonly last_assistant_message: string | null;
  readonly last_assistant_message_truncated: boolean;
  readonly away_ending_applicable: boolean;
  readonly away_ending_mode: string;
  readonly away_ending_enforced: boolean;
  readonly away_turn_marker: string;
  readonly away_owner_door: boolean;
  readonly sensor_stop_block_enabled: boolean;
  readonly paused_guard_enabled: boolean;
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
  if (kind === "paused") return HOOKTEXT_SHORT_PAUSED;
  return null;
}

function harmlessMarker(text: string, mode: string, marker: string): boolean {
  const bare = text.trim();
  return bare === "" || (bare === marker && (mode === "marker" || mode === "headline"));
}

function pausedClaim(text: string): string[] {
  if (!text || !text.trim()) return [];
  const out: string[] = [];
  const sentences = text.split(/(?<=[.!?;])\s+|\n+/);
  for (let i = 0; i < sentences.length; i++) {
    const sentence = sentences[i];
    const low = sentence.toLowerCase();
    if (!PAUSED_WORDS.some((w) => low.includes(w)) || !CAPACITY_WORDS.test(sentence)) continue;
    ROW_ID.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = ROW_ID.exec(sentence)) !== null) {
      const rid = m[0].startsWith("#") ? m[0].slice(1) : m[0];
      if (!out.includes(rid)) out.push(rid);
    }
  }
  return out;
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
): { readonly hold: string; readonly effect: Effect | null } | null {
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
    ? { op: "stopreply_latch", args: { path: data.latch_path, digest: data.reply_digest } }
    : null;
  return { hold, effect };
}

function reStop(ctx: StopContextExt, host: Host): Verdict {
  if (
    ctx.seat === null || ctx.seat_error !== null || !ctx.native_enabled || !ctx.store_ok ||
    ctx.keeping || !ctx.beacon_enabled || ctx.delivery_held || ctx.phase_drain
  ) {
    return { kind: "abstain" };
  }
  const beacon = host.fact("chat.beacon");
  if (beacon.status === "not_moved") return { kind: "abstain" };
  const effects: Effect[] = beacon.latch ? [{ op: "beacon_latch", args: beacon.latch }] : [];
  if (beacon.hold === null && beacon.rest) return { kind: "note", text: beacon.rest, effects: effects.length > 0 ? effects : undefined };
  if (beacon.hold !== null) {
    const stopLimit = typeof ctx.stop_line_chars === "number" ? ctx.stop_line_chars : 300;
    return {
      kind: "refuse",
      reason: formatHeld([["beacon", beacon.hold]], ctx.inbox_taught, ctx.beacon_taught, ctx.session, stopLimit, effects),
      name: "stop-ending",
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

export function judge(_facts: Facts, host: Host): Verdict {
  const ctx: StopContextExt = host.fact("stop.context");
  if (ctx.stop_hook_active) return reStop(ctx, host);

  if (ctx.native_enabled && !ctx.store_ok) {
    return { kind: "cannot_decide", why: `not_moved:${ctx.store_reason ?? "chat.roster_unavailable"}` };
  }
  if (ctx.seat_error !== null) {
    return { kind: "cannot_decide", why: `not_moved:${ctx.seat_error}` };
  }
  if (ctx.seat === null) {
    if (ctx.unseated_taught) return { kind: "abstain" };
    const teachEffects: Effect[] | undefined = ctx.session
      ? [{ op: "hooktext_teach", args: { session: ctx.session, kind: "stop-unseated", home: null } }]
      : undefined;
    return { kind: "note", text: STOP_UNSEATED_NOTE, effects: teachEffects };
  }
  if (!ctx.native_enabled) {
    return { kind: "cannot_decide", why: "not_moved:stop-clean.native" };
  }
  if (ctx.delivery_held) return { kind: "abstain" };
  if (ctx.phase_drain) {
    return { kind: "cannot_decide", why: "not_moved:stop.phase" };
  }
  if (ctx.last_assistant_message_truncated) {
    return { kind: "cannot_decide", why: "not_moved:stop.truncated_reply" };
  }

  // Evaluate the 4 Stop arms BEFORE inbox/beacon so any fail-closed deferral
  // returns before touching inbox/beacon latches or emitting a partial refusal.
  const extraBlocks: Array<readonly [string, string]> = [];
  const effects: Effect[] = [];

  if (
    ctx.away_ending_mode !== "off" &&
    ctx.away_ending_enforced &&
    ctx.last_assistant_message !== null &&
    !harmlessMarker(ctx.last_assistant_message, ctx.away_ending_mode, ctx.away_turn_marker) &&
    ctx.away_owner_door
  ) {
    const away = host.fact("stop.away");
    if (away.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${away.reason ?? "stop.away_ending"}` };
    }
    if (away.hold !== null) extraBlocks.push(["away", away.hold]);
  }

  if (
    ctx.paused_guard_enabled &&
    ctx.last_assistant_message !== null &&
    pausedClaim(ctx.last_assistant_message).length > 0
  ) {
    const paused = host.fact("stop.paused");
    if (paused.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${paused.reason ?? "stop.paused_block"}` };
    }
    if (paused.hold !== null) extraBlocks.push(["paused", paused.hold]);
  }

  if (ctx.has_last_assistant_message && ctx.last_assistant_message !== null) {
    const replyData = host.fact("stop.reply_data");
    if (replyData.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${replyData.reason ?? "stop.reply_resolve"}` };
    }
    const hit = resolveReply(ctx.last_assistant_message, replyData);
    if (hit !== null) {
      extraBlocks.push(["reply", hit.hold]);
      if (hit.effect !== null) effects.push(hit.effect);
    }
  }

  if (ctx.sensor_stop_block_enabled) {
    const sensor = host.fact("stop.sensor");
    if (sensor.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${sensor.reason ?? "stop.sensor_block"}` };
    }
    if (sensor.hold !== null) extraBlocks.push(["sensor", sensor.hold]);
  }

  const blocks: Array<readonly [string, string]> = [];
  // A resting seat's Stop owes no beacon (chat.beacon names the rest once): when nothing else holds, the turn ends with it.
  let restNote: string | null = null;
  if (!ctx.keeping && ctx.inbox_enabled) {
    const inbox = host.fact("chat.inbox");
    if (inbox.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${inbox.reason ?? "chat.inbox_unavailable"}` };
    }
    if (inbox.hold !== null) blocks.push(["inbox", inbox.hold]);
    if (inbox.latch) effects.push({ op: "inbox_latch", args: inbox.latch });
  }
  if (!ctx.keeping && ctx.beacon_enabled) {
    const beacon = host.fact("chat.beacon");
    if (beacon.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${beacon.reason ?? "stop.beacon_epoch"}` };
    }
    if (beacon.hold !== null) blocks.push(["beacon", beacon.hold]);
    if (beacon.latch) effects.push({ op: "beacon_latch", args: beacon.latch });
    restNote = beacon.rest ?? null;
  }
  if (!ctx.keeping) {
    const mood = host.fact("stop.mood");
    if (mood.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${mood.reason ?? "stop.mood"}` };
    }
    if (mood.hold !== null) blocks.push(["mood", mood.hold]);
    if (mood.latch) effects.push({ op: "mood_latch", args: mood.latch });
  }

  // Order matches Python `stop_clean.py`: inbox, beacon, away, reply, sensor, paused.
  const allBlocks: Array<readonly [string, string]> = [...blocks];
  for (const kind of ["away", "reply", "sensor", "paused"]) {
    for (let i = 0; i < extraBlocks.length; i++) {
      if (extraBlocks[i][0] === kind) allBlocks.push(extraBlocks[i]);
    }
  }

  let refuseReason: string | null = null;
  let refuseName = "";
  if (allBlocks.length > 0) {
    refuseName = blocks.length > 0
      ? (blocks.some(([k]) => k === "inbox") ? "stop-inbox" : blocks.some(([k]) => k === "mood") ? "stop-mood" : "stop-ending")
      : allBlocks.some(([k]) => k === "away")
        ? "stop-ending"
        : allBlocks.some(([k]) => k === "reply")
          ? "stop-reply"
          : allBlocks.some(([k]) => k === "paused")
            ? "stop-paused"
            : "stop-sensor";
    const stopLimit = typeof ctx.stop_line_chars === "number" ? ctx.stop_line_chars : 300;
    refuseReason = formatHeld(allBlocks, ctx.inbox_taught, ctx.beacon_taught, ctx.session, stopLimit, effects);
  } else {
    const held = host.fact("stop.held");
    if (held.status === "not_moved") {
      return { kind: "cannot_decide", why: `not_moved:${held.reason ?? "stop.held"}` };
    }
    if (!ctx.keeping && ctx.helper_nag && ctx.helper_nag.hold) {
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
  }
  if (refuseReason !== null) {
    return {
      kind: "refuse",
      reason: refuseReason,
      name: refuseName,
      effects: effects.length > 0 ? effects : undefined,
    };
  }
  if (restNote !== null) return { kind: "note", text: restNote, effects: effects.length > 0 ? effects : undefined };
  return { kind: "abstain", effects: effects.length > 0 ? effects : undefined };
}
