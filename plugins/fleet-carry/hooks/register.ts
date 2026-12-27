// fleet-carry: fleet's verbatim carry and the most recent turns, inside Claude Code's own compaction.
//
// On a compaction of the main conversation (`auto`, `manual`, `plugin`), Claude Code compacts as its own first
// (`next(e)`, its precomputed summary included). Then, after its summary and before what it kept:
//   1. the carry file fleetd publishes for the session (powercompact.fallback_carry: every owner word, newest first),
//      verbatim, as one message, inside FLEET_CARRY_MAX_PCT of the auto-compact threshold /context reports;
//   2. the messages it was about to drop, newest first, kept by their engine handle (whole, tool calls and results
//      included), until the kept tail holds FLEET_CARRY_TAIL_PCT of that threshold.
// The carry file opens with the owner's STANDING GRANTS card and his standing rules when he set any (fleetd powercompact
// standing_head), so a cut, which takes the oldest words, leaves them. The message ends with the fleet facts card, except a
// headless helper's.
// `precompute` and a subagent's compaction pass through. A configured carry that fails leaves core's compaction
// intact except for old synthetic messages carrying potentially withdrawn grants or rules.
import type { On, Register, SessionCompactInput, SessionCompactResult, SessionMessage } from 'claude-code'

/** compaction.carry_tail_pct: the kept tail, in percent of the auto-compact threshold. */
export const DEFAULT_TAIL_PCT = 10
/** compaction.carry_max_pct: the carry message's bound, in percent of the auto-compact threshold. */
export const DEFAULT_MAX_PCT = 40
/* * Tokens per character fleet measured on a lead seat's transcript. */
export const TOKENS_PER_CHAR = 0.42
/** The share of the threshold a compaction always leaves free for work: what fleet adds never takes it. */
export const FREE_PCT = 50
/** The threshold assumed when neither /context nor the compaction reports one (Claude Code's 200k window, less its buffer). */
export const FALLBACK_THRESHOLD = 167_000
export const TAG = '[fleet carry, in the compaction itself]'
/** The fleet facts card's bound, in characters (~1.5k tokens at TOKENS_PER_CHAR). */
export const FACTS_MAX_CHARS = 3500
const FACT_FIELDS = ['family', 'model', 'pool_group', 'lanes', 'project', 'role', 'state'] as const

type SeatFact = { family?: unknown; model?: unknown; pool_group?: unknown; lanes_cap?: unknown; lanes_used?: unknown; project?: unknown; role?: unknown; state?: unknown }
/** seat.facts as the rule host computes it (fleetd-rulehost facts.rs; meld-1796262501): one source, rendered here, never assumed. */
type SeatFacts = { at?: unknown; max_age_s?: unknown; as_of?: unknown; version?: unknown; last_error?: unknown; seats?: Record<string, SeatFact>; groups?: { same_pool?: unknown; same_model?: unknown } }

const cell = (v: unknown) => {
  if (typeof v !== 'string' && !(typeof v === 'number' && Number.isFinite(v))) return 'UNKNOWN'
  const text = String(v).replace(/[|\r\n]/g, ' ')
  return text.length > 0 && text.length <= 128 ? text : 'UNKNOWN'
}

/** Why the facts file did not read, one line inside the card: a missing file names no publisher wrote it. */
export const notPublished = (err: unknown) => {
  const text = String((err as { message?: unknown })?.message ?? err).replace(/[|\r\n]+/g, ' ').trim()
  const why = /ENOENT|no such file|not found/i.test(text) ? 'no front has written it (fleetd-rs seat_facts_publish)' : text || 'unreadable'
  return why.length <= 160 ? why : `${why.slice(0, 157)}...`
}

const freshness = (facts: SeatFacts | undefined, now: number) => {
  // A failed board read keeps the last good seats (or none, with no stamp) and says why: the card says it too.
  const failed = typeof facts?.last_error === 'string' && facts.last_error !== ''
    ? `last board read failed: ${facts.last_error.replace(/[|\r\n]+/g, ' ').slice(0, 160)}` : undefined
  const at = typeof facts?.at === 'number' ? facts.at * 1000 : NaN
  const maxAge = facts?.max_age_s
  if (facts?.version === 'v1' && facts.at === null && failed) return { fresh: false, why: `seat.facts not published: ${failed}` }
  if (facts?.version !== 'v1' || !Number.isFinite(at) || !Number.isFinite(now) || at > now ||
      typeof maxAge !== 'number' || !Number.isFinite(maxAge) || maxAge <= 0) return { fresh: false, why: 'seat.facts invalid' }
  const age = (now - at) / 1000
  if (age > maxAge) return { fresh: false, why: `seat.facts stale (${Math.floor(age)} s old)${failed ? `; ${failed}` : ''}` }
  return { fresh: true, why: failed }
}

/** carry.facts_scope: `team` (default) rows for this seat's team and one pointer per other project; `all` every seat a row. */
export type FactsScope = 'team' | 'all'
export const factsScope = (raw: string | undefined): FactsScope => (raw === 'all' ? 'all' : 'team')
/** Where a seat reads one other project's seats in full: the capacity board seat.facts is computed from. */
export const FACTS_POINTER = 'fleet capacity board --project <name>'

/** seat.facts' groups of `key` whose members are all seats of this snapshot, each of at least two. */
const groupsOf = (facts: SeatFacts | undefined, seats: Record<string, SeatFact>, key: 'same_pool' | 'same_model') => {
  const sets = (facts?.groups as Record<string, unknown> | undefined)?.[key]
  return Array.isArray(sets) ? sets.filter((g): g is string[] =>
    Array.isArray(g) && g.length >= 2 && g.every((name) => typeof name === 'string' && Object.hasOwn(seats, name))) : []
}

/** One seat's cells in FACT_FIELDS order. */
const cellsOf = (seats: Record<string, SeatFact>, name: string) => {
  const f = Object.hasOwn(seats, name) ? seats[name] ?? {} : {}
  const lanes = f.lanes_used == null && f.lanes_cap == null ? 'UNKNOWN' : `${cell(f.lanes_used)}/${cell(f.lanes_cap)}`
  // An opaque pool ID is not an account label. Never render a raw or masked label from this field.
  const pool = typeof f.pool_group === 'string' && /^[0-9a-f]{16}$/.test(f.pool_group) ? f.pool_group : undefined
  return [f.family, f.model, pool, lanes, f.project, f.role, f.state].map(cell)
}

/*
 * The fleet facts card: seat.facts as a table, stamped as-of, inside FACTS_MAX_CHARS, `self` first. With no fact (not
 * published yet, unreadable) every field reads UNKNOWN: a missing fact is said, never filled from names.
*/
export const factsCard = (facts: SeatFacts | undefined, self: string | undefined, source: string, why?: string, scope: FactsScope = 'team') => {
  const seats = facts?.seats && typeof facts.seats === 'object' ? facts.seats : {}
  const others = Object.keys(seats).sort().filter((name) => name !== self)
  const groups = { pool: groupsOf(facts, seats, 'same_pool'), model: groupsOf(facts, seats, 'same_model') }
  const intro = `FLEET FACTS (computed by fleet, not assumed; as of ${cell(facts?.as_of)}, version ${cell(facts?.version)}${why ? `; ${why}` : ''}; source ${cell(source)}). UNKNOWN means fleet does not know: ask or check, never guess.`

  let names: string[]
  let shownGroups = groups
  const after: string[] = []
  if (scope === 'all') {
    names = self ? [self, ...others] : others
  } else {
    const project = self && Object.hasOwn(seats, self) && typeof seats[self]?.project === 'string' && seats[self]!.project !== ''
      ? seats[self]!.project as string : undefined
    const ours = (name: string) => project !== undefined && seats[name]?.project === project
    const sharers = new Set([...groups.pool, ...groups.model].filter((g) => self !== undefined && g.includes(self)).flat())
    const mates = others.filter(ours)
    const sharing = others.filter((name) => !ours(name) && sharers.has(name))
    names = [...(self ? [self] : []), ...mates, ...sharing]
    const team = new Set(names)
    const held = (g: string[]) => g.some((name) => name === self || ours(name))
    shownGroups = { pool: groups.pool.filter(held), model: groups.model.filter(held) }
    // Every other seat: a count per project, the working ones named, and where to read that project in full.
    const byProject = new Map<string, { n: number; working: number }>()
    for (const name of others.filter((name) => !team.has(name))) {
      const p = seats[name]?.project
      const key = typeof p === 'string' && cell(p) !== 'UNKNOWN' ? cell(p) : '(no project)'
      const count = byProject.get(key) ?? { n: 0, working: 0 }
      count.n += 1
      if (seats[name]?.state === 'Working') count.working += 1
      byProject.set(key, count)
    }
    const projects = [...byProject.keys()].sort((a, b) => Number(a === '(no project)') - Number(b === '(no project)') || a.localeCompare(b))
      .map((p) => `${p} ${byProject.get(p)!.n}${byProject.get(p)!.working ? ` (${byProject.get(p)!.working} working)` : ''}`)
    const otherPool = groups.pool.length - shownGroups.pool.length
    const otherModel = groups.model.length - shownGroups.model.length
    const rest = otherPool || otherModel ? `; ${otherPool} other same-pool and ${otherModel} other same-model group(s) in seat.facts` : ''
    if (projects.length) {
      // The pointer gets at most a quarter of the card: past it, the projects it could not name are counted.
      let listed = projects.length
      const line = (k: number) => `other projects: ${projects.slice(0, k).join(', ')}${k < projects.length ? `, +${projects.length - k} more` : ''} -> ${FACTS_POINTER}${rest}`
      while (listed > 0 && line(listed).length > FACTS_MAX_CHARS / 4) listed -= 1
      after.push(line(listed))
    } else if (rest) after.push(`other groups${rest.slice(1)}`)
  }

  // Columns: in scope team, one with no value in any row of the team is named once at the end, not drawn.
  const rows = names.map((name) => ({ name, cells: cellsOf(seats, name) }))
  const keep = FACT_FIELDS.map((_, i) => scope === 'all' || rows.some((r) => r.cells[i] !== 'UNKNOWN'))
  const fields = FACT_FIELDS.filter((_, i) => keep[i])
  const dropped = FACT_FIELDS.filter((_, i) => !keep[i])
  const head = [intro, `| seat |${fields.map((f) => ` ${f} |`).join('')}`, `|${' --- |'.repeat(fields.length + 1)}`]
  const tail: string[] = []
  for (const [label, sets] of [['same pool', shownGroups.pool], ['same model', shownGroups.model]] as const) {
    const line = `${label}: ${sets.map((g) => g.map(cell).join(' + ')).join('; ') || 'UNKNOWN'}`
    // Each group line gets at most a quarter of the card; don't present a partial group as complete.
    tail.push(line.length <= FACTS_MAX_CHARS / 4 ? line : `${label}: (past card bound; see seat.facts)`)
  }
  tail.push(...after)
  if (dropped.length) tail.push(`UNKNOWN: ${dropped.join(', ')} not published for these seats`)

  const lines = [...head]
  const omitted = `(${names.length} more seat(s) past this card's bound; see seat.facts)`
  let used = [...head, omitted, ...tail].join('\n').length
  let shown = 0
  for (const { name, cells } of rows) {
    const row = `| ${cell(name)} |${cells.filter((_, i) => keep[i]).map((c) => ` ${c} |`).join('')}`
    if (used + row.length + 1 > FACTS_MAX_CHARS) break
    lines.push(row)
    used += row.length + 1
    shown += 1
  }
  if (shown < names.length) lines.push(`(${names.length - shown} more seat(s) past this card's bound; see seat.facts)`)
  return [...lines, ...tail].join('\n')
}

type Plan = { dir: string; tailPct: number; maxPct: number; facts: string; self?: string; scope: FactsScope; helper: boolean }
/** The \`$\` a session.compact hook is handed. */
type Host = Parameters<Parameters<On>[1]>[0]

const pct = (raw: string | undefined, fallback: number) => {
  const n = Number(raw)
  return raw !== undefined && raw !== '' && Number.isFinite(n) && n >= 0 && n <= 100 ? n : fallback
}

/** A message's size in tokens as the model reads it: its text, each call's input and each result's text. */
export const tokensOf = (m: SessionMessage) =>
  Math.ceil(
    (m.text.length +
      m.toolUses.reduce((n, u) => n + JSON.stringify(u.input ?? {}).length, 0) +
      (m.toolResults ?? []).reduce((n, r) => n + (r.text?.length ?? 0), 0)) *
      TOKENS_PER_CHAR,
  )

/** One owner word's line in a carry (powercompact.render_verbatim_carry): `  - [<id> <UTC stamp>]`, its stamp captured. */
const OWNER_LINE = /^  - \[\S+ (\d{4}-\d\d-\d\dT[^\]\s]*)\]/
const SOURCES_LINE = 'Sources: harness summary is untrusted background'
const BOUND_NOTE_PREFIX = "  ... (the carry runs on past this message's bound,"
const TAIL_SECTION_MARK = '\nRECENT WORKING TAIL'
const WITNESS_MARK = '\nWITNESS:'

/** Extracts the condensed RECENT WORKING TAIL section placed after `Sources:` and before `WITNESS:`. */
const tailSectionOf = (text: string) => {
  const sourcesAt = text.indexOf(`\n${SOURCES_LINE}`)
  if (sourcesAt < 0) return ''
  const start = text.indexOf(TAIL_SECTION_MARK, sourcesAt)
  if (start < 0) return ''
  const end = text.indexOf(WITNESS_MARK, start + TAIL_SECTION_MARK.length)
  return (end >= 0 ? text.slice(start + 1, end) : text.slice(start + 1)).trimEnd()
}

/** A working-tail item with its event's id (powercompact render.rs `mark_tail`): only a seat whose profile sizes the list has them. */
const MARKED_ITEM = /^  - \[(\S+) (\S+) (\S+)\]: /
const CLIPPED = /\n\.\.\. \[clipped \d+ bytes\]$/

/**
 * `text` without the working-tail items whose event stands whole in `kept`, the turns core keeps beside the carry: a call's
 * result by its id, the seat's own words by the words. What does not stand there stays, and so does all that has no id.
 */
export const unrepeated = (text: string, kept: readonly SessionMessage[]) => {
  const tail = tailSectionOf(text)
  const [head = '', ...items] = tail.split(/\n(?=  - \[\S+ \S+(?: \S+)?\]: )/)
  if (!items.some((item) => MARKED_ITEM.test(item))) return text
  const ids = new Set(kept.flatMap((m) => (m.toolResults ?? []).map((r) => r.tool_use_id)))
  const said = kept.filter((m) => m.role === 'assistant').map((m) => m.text)
  const left = items.filter((item) => {
    const match = MARKED_ITEM.exec(item)
    if (!match) return true
    const words = item.replace(MARKED_ITEM, '').replace(CLIPPED, '').trim()
    return !ids.has(match[3]!) && !(item.startsWith('  - [assistant ') && said.some((s) => s.trim() === words || (words.length > 40 && s.includes(words))))
  }).map((item) => item.replace(MARKED_ITEM, '  - [$1 $2]: '))
  return text.replace(`\n${tail}`, () => (left.length ? `\n${[head, ...left].join('\n')}` : ''))
}

/** An owner word's reply mark (powercompact replies.rs), after its id and time. */
const REPLY_MARK = /^(  - \[\S+ [^\]\n]*\]) \[(?:answered [^\]\n]*|no reply seen|reply unknown)\]/

/** `text` with its oldest owner words' reply marks dropped until it fits `maxChars`: a mark goes before any word. */
const unmarked = (text: string, maxChars: number) => {
  let over = text.length - maxChars
  if (over <= 0) return text
  const lines = text.split('\n')
  const end = lines.findIndex(line => line.startsWith(SOURCES_LINE))
  for (let i = (end < 0 ? lines.length : end) - 1; i >= 0 && over > 0; i -= 1) {
    const bare = lines[i]!.replace(REPLY_MARK, '$1')
    over -= lines[i]!.length - bare.length
    lines[i] = bare
  }
  return lines.join('\n')
}

/** A pasted block of the owner's prompt longer than this gives way, to its first line and size, before any of his words do. */
export const PASTE_KEEP_CHARS = 400
const PASTE_SHORT = '[pasted, shortened here: '
/** The carry with each long pasted block shortened to its first line and size: what he wrote around it stays whole. */
export const shortPastes = (text: string) =>
  text.replace(/<pasted_content id="([^"]*)">([\s\S]*?)<\/pasted_content id="\1">/g, (block, _id: string, body: string) => {
    const pasted = body.trim()
    if (pasted.length <= PASTE_KEEP_CHARS) return block
    const lines = pasted.split('\n')
    return `${PASTE_SHORT}${pasted.length} characters, ${lines.length} line(s), opening "${lines[0]!.trim().slice(0, 200)}"]`
  })

/** The carry text inside `maxTokens`: whole, or its first (newest) whole lines and a line naming the file for the rest,
 *  keeping the condensed RECENT WORKING TAIL inline when it fits beside the owner words. */
export const bounded = (whole: string, maxTokens: number, path: string, pastesUpTo = maxTokens) => {
  const maxChars = Math.floor(maxTokens / TOKENS_PER_CHAR)
  // What gives way first: the reply marks, then the long pastes, then the oldest words.
  const room = Math.min(maxChars, Math.floor(pastesUpTo / TOKENS_PER_CHAR))
  const bare = unmarked(whole, room)
  if (bare.length <= room) return { text: bare, cut: false }
  const text = unmarked(shortPastes(whole), maxChars)
  if (text.length <= maxChars) return { text, cut: false }
  const tail = tailSectionOf(text)
  const tailFits = tail.length > 0 && tail.length <= Math.min(10_000, Math.floor(maxChars / 3)) && tail.length + 1200 < maxChars
  const reserveTail = tailFits ? tail.length + 1 : 0
  const head = text.slice(0, Math.max(0, maxChars - 400 - reserveTail))
  const at = head.lastIndexOf('\n')
  const kept = at > 0 ? head.slice(0, at) : head
  const includeTail = tailFits && !kept.includes(TAIL_SECTION_MARK)
  const keptBytes = kept.length + (includeTail ? tail.length + 1 : 0)
  const note = `${BOUND_NOTE_PREFIX} ${maxTokens} tokens: ${Math.max(0, text.length - keptBytes)} more characters, older, verbatim at ${path})`
  return {
    text: includeTail ? `${kept}\n${note}\n${tail}` : `${kept}\n${note}`,
    cut: true,
  }
}

/** The stamps of the owner words a carry text holds, newest first: each owner word's first line before the Sources line. */
export const ownerStamps = (text: string) => {
  const out: string[] = []
  for (const line of text.split('\n')) {
    if (line.startsWith(SOURCES_LINE) || line.startsWith(BOUND_NOTE_PREFIX)) break
    const m = OWNER_LINE.exec(line)
    if (m) out.push(m[1]!)
  }
  return out
}

/** A UTC stamp as the owner reads time, '2026-11-24 8:02pm PT' (powercompact's standinggrants.pacific): US Pacific, PDT
 *  from 2am on the second Sunday of March to 2am on the first Sunday of November. */
export const pacific = (stamp: string) => {
  const t = Date.parse(stamp)
  if (!Number.isFinite(t)) return `${stamp} (UTC)`
  const y = new Date(t).getUTCFullYear()
  const sunday = (month: number, nth: number) => 1 + ((7 - new Date(Date.UTC(y, month, 1)).getUTCDay()) % 7) + 7 * (nth - 1)
  const pdt = t >= Date.UTC(y, 2, sunday(2, 2), 10) && t < Date.UTC(y, 10, sunday(10, 1), 9)
  const p = new Date(t - (pdt ? 7 : 8) * 3_600_000)
  const two = (n: number) => String(n).padStart(2, '0')
  const h = p.getUTCHours()
  return `${p.getUTCFullYear()}-${two(p.getUTCMonth() + 1)}-${two(p.getUTCDate())} ${h % 12 || 12}:${two(p.getUTCMinutes())}${h < 12 ? 'am' : 'pm'} PT`
}

/** The carry message's opening for a carry cut at its bound: how far back its owner words run inline and how many older
 *  ones are only in the file. The SessionStart(compact) answer reads the same counts from this compaction's record. */
export const partly = (inline: readonly string[], total: number, path: string) => {
  const older = total - inline.length
  const back = pacific(inline[inline.length - 1]!)
  if (older <= 0) return `The carry is inline: every owner word, back to ${back}; only what follows them runs past its bound, in ${path}.`
  return `The carry is partly inline: inline back to ${back}; ${older} older owner word(s) in ${path}.`
}

/**
 * Where the extra kept tail starts in `messages`: walk back from `coreStart` while the tail stays inside `budget`
 * tokens (`used` already spent on what core kept), then step forward past any user message that answers a tool call,
 * so no kept result is left without its call.
 */
export const tailStart = (messages: readonly SessionMessage[], coreStart: number, used: number, budget: number) => {
  let start = coreStart
  while (start > 0) {
    const cost = tokensOf(messages[start - 1]!)
    if (used + cost > budget) break
    used += cost
    start -= 1
  }
  while (start < coreStart && (messages[start]!.toolResults?.length ?? 0) > 0) start += 1
  return start
}

// An unpinned last grant or changed SETTLED line leaves no current head to contradict a retained one. Even if the
// replacement cannot fit or the plugin fails, only keep synthetic carries that contain no standing or settled head.
function withoutStaleHead(result: SessionCompactResult): SessionCompactResult {
  if (!result.messages) return result
  const messages = result.messages.filter((m: SessionMessage) => !m.text.startsWith(TAG) ||
    (!m.text.includes('STANDING GRANTS (') && !m.text.includes('HIS STANDING RULES,') && !m.text.includes('SETTLED WITH THE OWNER')))
  return messages.length === result.messages.length ? result : { ...result, messages }
}

/** A skipped carry has no owner-word count, so the SessionStart answer knows to supply the current head. */
async function skipped(
  $: Host,
  dir: string,
  e: SessionCompactInput,
  result: SessionCompactResult,
  why: string,
  measures: Record<string, unknown>,
): Promise<SessionCompactResult> {
  const session = await $.session.id()
  const stem = `${dir.replace(/\/+$/, '')}/${session.replace(/[^A-Za-z0-9._-]/g, '_')}`
  const row = { at: await $.clock.now(), session, trigger: e.trigger, skipped: why, messages_before: e.messages.length, ...measures }
  void $.fs.write(`${stem}.carry.plugin.json`, JSON.stringify(row) + '\n').catch(() => {})
  return withoutStaleHead(result)
}

export const register: Register = (on) => {
  on('session.compact', async ($, e: SessionCompactInput, next): Promise<SessionCompactResult> => {
    if (e.agentId !== undefined || e.trigger === 'precompute') return next(e)
    const result = await next(e)
    let dir: string | undefined
    try {
      dir = await $.env.get('FLEET_CARRY_DIR')
      if (!dir) return result
      // Core compacted nothing: recorded, so the board can tell this fold's missing carry message from a lost one.
      if (result.messages === undefined) return await skipped($, dir, e, result, `core compacted nothing: ${result.skip}`, {})
      const plan: Plan = {
        dir,
        tailPct: pct(await $.env.get('FLEET_CARRY_TAIL_PCT'), DEFAULT_TAIL_PCT),
        maxPct: pct(await $.env.get('FLEET_CARRY_MAX_PCT'), DEFAULT_MAX_PCT),
        facts: (await $.env.get('FLEET_FACTS_FILE')) || `${dir.replace(/\/+$/, '').replace(/\/powercompact$/, '')}/rulehost/seat-facts.json`,
        self: (await $.env.get('FLEET_CHAT_NAME')) || undefined,
        scope: factsScope(await $.env.get('FLEET_FACTS_SCOPE')),
        helper: Boolean((await $.env.get('FLEET_HELPER_AGENT'))?.trim()),
      }
      return await carried($, e, result, plan)
    } catch (err) {
      if (!dir) return result
      return skipped($, dir, e, result, `error after core compacted: ${String(err).slice(0, 200)}`, {}).catch(() => withoutStaleHead(result))
    }
  }).catch(($, e, next) => next(e))
}

// The window as /context measures it: the auto-compact threshold, else the window it measures against, else the
// conversation's size when core compacted it.
async function threshold($: Host, before: number | undefined) {
  try {
    const usage = await $.session.usage({ breakdown: 'summary' })
    const b = usage.context.breakdown
    const t = b?.autoCompactThreshold ?? b?.rawMaxTokens
    if (typeof t === 'number' && t > 0) return { tokens: t, from: b?.autoCompactThreshold ? '/context auto-compact threshold' : '/context window' }
  } catch {
    // no reading: fall through
  }
  if (typeof before === 'number' && before > 0) return { tokens: before, from: 'the size core compacted at' }
  return { tokens: FALLBACK_THRESHOLD, from: 'fleet-carry fallback' }
}

async function carried(
  $: Host,
  e: SessionCompactInput,
  core: SessionCompactResult & { messages: readonly SessionMessage[] },
  plan: Plan,
): Promise<SessionCompactResult> {
  const session = await $.session.id()
  const stem = `${plan.dir.replace(/\/+$/, '')}/${session.replace(/[^A-Za-z0-9._-]/g, '_')}`
  const path = `${stem}.fallback.carry.full.txt`
  const limit = await threshold($, core.tokensBefore)

  // A carry message core kept is of an earlier moment: grants and rules since taken back stand in it. This compaction's own
  // takes its place, no larger than it, so nothing is held twice. On a quick repeat, the whole injected message must fit at
  // half size.
  const old = core.messages.filter((m) => m.text.startsWith(TAG)).reduce((n, m) => n + tokensOf(m), 0)
  const result = old === 0 ? core : {
    ...core,
    messages: core.messages.filter((m) => !m.text.startsWith(TAG)),
    tokensAfter: core.tokensAfter === undefined ? undefined : Math.max(0, core.tokensAfter - old),
  }
  const mine = e.messages.findLastIndex((m) => m.text.startsWith(TAG))
  const since = mine < 0 ? 0 : e.messages.slice(mine + 1).reduce((n, m) => n + tokensOf(m), 0)
  const soon = mine >= 0 && since < (limit.tokens * (plan.tailPct + 10)) / 100
  const halved = old > 0 ? old : soon ? Math.floor(tokensOf(e.messages[mine]!) / 2) : Infinity

  // Room: what the threshold leaves once FREE_PCT of it stays free and core's own compaction is counted. The owner's
  // words take it first, then the recent turns.
  const coreAfter = result.tokensAfter ?? result.messages.reduce((n, m) => n + tokensOf(m), 0)
  const room = Math.max(0, Math.floor((limit.tokens * (100 - FREE_PCT)) / 100) - coreAfter)
  const messageBudget = Math.min(room, halved)
  if (messageBudget <= 0) {
    const why = room <= 0 ? `no room: core's ${coreAfter} tokens leave nothing of the ${FREE_PCT}% of ${limit.tokens} kept free` : 'no room at half size: a repeat soon after a carried compaction'
    return skipped($, plan.dir, e, core, why, { threshold: limit.tokens, core_after: coreAfter, room, soon, since })
  }

  // The last part of an added message always carries facts, but includes no values from an expired snapshot.
  const now = await $.clock.now()
  let facts: SeatFacts | undefined
  let factsWhy: string | undefined
  try {
    const raw = await $.fs.read(plan.facts)
    const snapshot = JSON.parse(typeof raw === 'string' ? raw : '') as SeatFacts
    const verdict = freshness(snapshot, now)
    factsWhy = verdict.why
    if (verdict.fresh) facts = snapshot
  } catch (err) {
    factsWhy = `seat.facts not published: ${notPublished(err)}`
  }
  // A headless helper works on one row and leads nobody: fleet's SessionStart answer gives it its order and that row back
  // (fleetd-hooks history.rs order_again), and the table of seats stays away.
  const card = plan.helper ? '' : factsCard(facts, plan.self, plan.facts, factsWhy, plan.scope)
  const noCarryIntro = `${TAG} The owner carry was not read inline; its existing pointer stands.`
  const carryIntro = `${TAG} Below are the provenance-qualified owner words published for this seat, newest first. `
  const whole = 'The carry is inline: do not Read it again.'
  const backTo = (inline: readonly string[]) => (inline.length ? ` It holds what the owner typed to this seat back to ${pacific(inline[inline.length - 1]!)}.` : '')
  // The longest opening a cut carry can have, counted before the cut is known.
  const sample = ['2026-11-24T00:00:00.000Z']
  const pastesIn = ` Long pasted blocks are shortened to one line here; ${path} holds them whole.`
  const partialMax = Math.max(partly(sample, 1_000_000, path).length, partly(sample, 1, path).length) + 4
  const reserved = Math.ceil((carryIntro.length + Math.max(whole.length + backTo(sample).length, partialMax) + pastesIn.length + 6 + card.length) * TOKENS_PER_CHAR)
  const carryBudget = Math.min(Math.floor((limit.tokens * plan.maxPct) / 100), messageBudget - reserved)

  let carry: { text: string; cut: boolean } | undefined
  let owners: { inline: string[]; total: number } | undefined
  let stamp = ''
  let miss: string | undefined
  try {
    const raw = await $.fs.read(path)
    const text = typeof raw === 'string' ? unrepeated(raw.trimEnd(), result.messages) : ''
    if (text === '') miss = 'empty carry file'
    else if (carryBudget < 1000) miss = `no room: ${room} tokens past ${FREE_PCT}% of ${limit.tokens} free and core's ${coreAfter}`
    else {
      stamp = new Date((await $.fs.stat(path)).mtimeMs).toISOString()
      // Long pastes also give way to the recent turns: the carry keeps them only where the kept tail's whole share fits too.
      carry = bounded(text, carryBudget, path, carryBudget - Math.max(0, Math.floor((limit.tokens * plan.tailPct) / 100) - (room - reserved - carryBudget)))
      const all = ownerStamps(text)
      owners = { inline: carry.cut ? ownerStamps(carry.text) : all, total: all.length }
      // The words stand under his grants and rules: a cut that reaches no word may have cut a grant short of its limits.
      if (carry.cut && owners.inline.length === 0) {
        miss = `no room: ${carryBudget} tokens end before his first word`
        carry = undefined
      }
    }
  } catch (err) {
    miss = `no carry file read: ${String(err)}`
  }
  const intro = carry ? carryIntro + (carry.cut && owners ? partly(owners.inline, owners.total, path) : whole + backTo(owners?.inline ?? [])) + (carry.text.includes(PASTE_SHORT) ? pastesIn : '') : noCarryIntro
  const message: SessionMessage = { role: 'user', text: [intro, carry?.text, card].filter(Boolean).join('\n\n'), toolUses: [] }
  const carryTokens = tokensOf(message)
  if (carryTokens > messageBudget) {
    const why = soon ? `the carry message (${carryTokens} tokens) does not fit at half size (${messageBudget}): a repeat soon after a carried compaction` : `the carry message (${carryTokens} tokens) is past its budget (${messageBudget})`
    return skipped($, plan.dir, e, core, why, { threshold: limit.tokens, core_after: coreAfter, room, soon, since, carry_tokens: carryTokens, message_budget: messageBudget, miss })
  }

  // What core kept: its messages that carry a handle of e.messages, from the first one on; before it, its summary.
  const index = new Map<string, number>()
  e.messages.forEach((m, i) => m.handle !== undefined && index.set(m.handle, i))
  const first = result.messages.findIndex((m) => m.handle !== undefined && index.has(m.handle))
  const head = first < 0 ? result.messages : result.messages.slice(0, first)
  const kept = first < 0 ? [] : result.messages.slice(first)
  const coreStart = first < 0 ? e.messages.length : index.get(result.messages[first]!.handle!)!
  const coreTail = kept.reduce((n, m) => n + tokensOf(m), 0)
  // The kept tail's budget counts what core kept; past the room the owner's words left, only core's stays.
  const tailBudget = soon ? coreTail : Math.min(Math.floor((limit.tokens * plan.tailPct) / 100), coreTail + Math.max(0, room - carryTokens))
  // An old carry is synthetic, not a recent turn to restore before the new one.
  let start = Math.min(coreStart, Math.max(mine + 1, tailStart(e.messages, coreStart, coreTail, tailBudget)))
  while (start < coreStart && (e.messages[start]!.toolResults?.length ?? 0) > 0) start += 1
  const extra = e.messages.slice(start, coreStart)
  const tailTokens = coreTail + extra.reduce((n, m) => n + tokensOf(m), 0)
  const messages = [...head, message, ...extra, ...kept]

  const row = {
    at: now,
    session,
    trigger: e.trigger,
    path,
    carry_chars: carry?.text.length ?? 0,
    carry_cut: carry?.cut ?? false,
    owner_words_total: owners?.total ?? 0,
    owner_words_inline: owners?.inline.length ?? 0,
    owner_inline_newest: owners?.inline[0] ?? '',
    owner_inline_oldest: owners?.inline.at(-1) ?? '',
    carry_stamp: stamp,
    miss,
    facts_as_of: facts ? cell(facts.as_of) : 'UNKNOWN',
    facts_chars: card.length,
    soon,
    threshold: limit.tokens,
    threshold_from: limit.from,
    core_after: coreAfter,
    room,
    carry_budget: carryBudget,
    tail_budget: tailBudget,
    tail_tokens: tailTokens,
    core_kept: kept.length,
    extra_kept: extra.length,
    messages_before: e.messages.length,
    messages_after: messages.length,
  }
  void $.fs.write(`${stem}.carry.plugin.json`, JSON.stringify(row) + '\n').catch(() => {})
  return { ...result, messages }
}
