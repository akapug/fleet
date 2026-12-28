import { expect, test } from 'claude-code/testing'
import type { On, SessionCompactArgs, SessionMessage } from 'claude-code'
import { bounded, factsCard, notPublished, pacific, shortOldPastes } from './register'

const WORDS = Array.from({ length: 373 }, (_, i) => `  - [w${i} 2026-12-02T00:00:00Z]: owner word ${i} ${'x'.repeat(880)}`)
const CARRY = ['[fleet power-compact verbatim]', 'OWNER WORDS (provenance-qualified verbatim, newest first):', ...WORDS].join('\n')

// A conversation of 60 turns: a prompt, a call and its result, a reply; about 1,000 tokens a turn.
const turn = (i: number): SessionMessage[] => [
  { role: 'user', text: `prompt ${i}`, toolUses: [], handle: `h${i}a` },
  { role: 'assistant', text: '', toolUses: [{ tool_use_id: `t${i}`, tool: 'Bash', input: { command: 'ls' } }], handle: `h${i}b` },
  { role: 'user', text: '', toolUses: [], toolResults: [{ tool_use_id: `t${i}`, text: 'r'.repeat(2200), isError: false }], handle: `h${i}c` },
  { role: 'assistant', text: `reply ${i}`, toolUses: [], handle: `h${i}d` },
]
const conversation = Array.from({ length: 60 }, (_, i) => turn(i)).flat()
const auto = { trigger: 'auto', messages: conversation } as unknown as SessionCompactArgs

// The engine beneath the plugin: core keeps the last 2 turns behind its summary, as Claude Code keeps a tail.
function engine(on: On, opts: { dir?: string; carry?: string | null; threshold?: number; tailPct?: string; coreAfter?: number; facts?: unknown; scope?: string; skip?: string; keptCarry?: string; helper?: string } = {}) {
  const writes: Record<string, string> = {}
  const env: Record<string, string | undefined> = {
    FLEET_CARRY_DIR: 'dir' in opts ? opts.dir : '/state/powercompact',
    FLEET_CARRY_TAIL_PCT: opts.tailPct,
    FLEET_CHAT_NAME: 'me',
    FLEET_FACTS_SCOPE: opts.scope,
    get FLEET_HELPER_AGENT() { return opts.helper },
  }
  on('session.id', () => ({ value: 's-1' }))
  on('clock.now', () => ({ value: Date.parse('2026-12-03T01:51:00Z') }))
  on('env.get', (_, e) => ({ value: env[e.name] }))
  on('session.usage', () => ({
    value: { startedAt: 0, rateLimits: [], context: { window: 1_000_000, breakdown: { autoCompactThreshold: opts.threshold ?? 432_000, rawMaxTokens: 500_000 } } },
  }))
  on('fs.read', (_, e) => {
    if (e.path === '/state/rulehost/seat-facts.json') {
      if (opts.facts === undefined) throw new Error('ENOENT')
      return { value: JSON.stringify(opts.facts) }
    }
    if (opts.carry === null || !e.path.endsWith('s-1.fallback.carry.full.txt')) throw new Error('ENOENT')
    return { value: opts.carry ?? CARRY }
  })
  on('fs.stat', () => ({ value: { kind: 'file', size: 1, mtimeMs: 0, isLink: false } }))
  on('fs.write', (_, e) => {
    writes[e.path] = e.text
    return { value: undefined }
  })
  on('session.compact', (_, e) => opts.skip !== undefined ? { skip: opts.skip } : ({
    messages: [
      { role: 'user', text: 'the native summary', toolUses: [] },
      ...(opts.keptCarry ? [{ role: 'user' as const, text: opts.keptCarry, toolUses: [] }] : []),
      ...e.messages.slice(-8),
    ],
    tokensBefore: 432_000,
    tokensAfter: opts.coreAfter ?? 40_000,
  }))
  return { writes }
}

const FACTS = {
  at: Date.parse('2026-12-03T01:50:00Z') / 1000,
  max_age_s: 300,
  as_of: '2026-12-03T01:50:00Z',
  version: 'v1',
  seats: {
    'review-a': { family: 'gemini', model: 'model-g', pool_group: '0000000000000007', lanes_cap: 2, lanes_used: 1, project: 'fleet', role: 'expert', state: 'live' },
    'review-b': { family: 'gemini', model: 'model-g', pool_group: '0000000000000007', lanes_cap: 2, lanes_used: 2, project: 'proj-b', role: 'lead', state: 'live' },
    me: { family: 'claude', model: 'opus', pool_group: '0000000000000001', lanes_cap: 8, lanes_used: 3, project: 'fleet', role: 'lead', state: 'live' },
  },
  groups: { same_pool: [['review-a', 'review-b']], same_model: [['review-a', 'review-b']] },
}

/** The card's one line for columns no shown seat has a value in: here, every column. */
const ALL_UNKNOWN = 'UNKNOWN: family, model, pool_group, lanes, project, role, state not published for these seats'

const texts = (ms: readonly SessionMessage[] | undefined) => (ms ?? []).map((m) => m.text).join('\n')

test('every owner word of a carry far past 10,000 characters reaches the window verbatim', async ($, on) => {
  engine(on)
  const result = await $.session.compact(auto)
  expect(CARRY.length).toBeGreaterThan(300_000)
  expect(result.messages?.[0]?.text).toBe('the native summary')
  const carried = result.messages?.[1]?.text ?? ''
  // One pass over the lines (the test runtime is slow at a substring search per word).
  const lines = new Set(carried.split('\n'))
  expect(WORDS.filter((word) => !lines.has(word)).length).toBe(0)
  expect(carried.includes('do not Read it again')).toBe(true)
})

test('the recent turns core would drop are kept verbatim, by handle, up to the tail budget', async ($, on) => {
  engine(on)
  const result = await $.session.compact(auto)
  const handles = (result.messages ?? []).flatMap((m) => (m.handle ? [m.handle] : []))
  // 10% of a 432,000 threshold is 43,200 tokens: about 43 turns of ~1,000; core kept 2.
  expect(handles.length).toBeGreaterThan(8 + 4 * 30)
  expect(handles.at(-1)).toBe('h59d')
  // Contiguous, oldest first, ending where the conversation ends.
  const at = conversation.findIndex((m) => m.handle === handles[0])
  expect(handles).toEqual(conversation.slice(at).map((m) => m.handle))
  // Never starts on a result whose call was dropped.
  expect(conversation[at]?.toolResults ?? []).toEqual([])
})

test('the tail budget follows the window /context reports', async ($, on) => {
  engine(on, { threshold: 100_000, tailPct: '10', carry: null, coreAfter: 5_000 })
  const small = await $.session.compact(auto)
  const n = (small.messages ?? []).filter((m) => m.handle).length
  expect(n).toBeLessThan(4 * 12)
  expect(n).toBeGreaterThan(8)
})

test('a carry past its bound keeps its newest lines and names the file for the rest', async ($, on) => {
  engine(on, { threshold: 100_000 })
  const result = await $.session.compact(auto)
  const carried = result.messages?.[1]?.text ?? ''
  expect(carried).toContain(WORDS[0])
  expect(carried).not.toContain(WORDS[372])
  expect(carried).toContain('verbatim at /state/powercompact/s-1.fallback.carry.full.txt')
})

test('past its bound a carry gives up long pastes before any of the owner\'s own words', () => {
  const paste = 'a pasted line\n'.repeat(400)
  const carry = [
    'OWNER WORDS (provenance-qualified verbatim, newest first):',
    `  - [w2 2026-12-13T02:42:06.000Z]: this is not a good look <pasted_content id="1a">\n${paste}</pasted_content id="1a"> fix it`,
    '  - [w1 2026-12-09T17:00:22.000Z]: the oldest words, which must stay',
  ].join('\n')
  const got = bounded(carry, 1000, '/f')
  expect(got.cut).toBe(false)
  expect(got.text).toContain('this is not a good look [pasted, shortened here: 5599 characters, 400 line(s), opening "a pasted line"] fix it')
  expect(got.text).toContain('the oldest words, which must stay')
  expect(bounded(carry, 1_000_000, '/f').text).toBe(carry)
  // Room for every word, but the pastes would take the recent turns' share: the pastes go, no word does.
  expect(bounded(carry, 1_000_000, '/f', 1000)).toEqual(got)
})

test('an old paste is shortened where there is room, never one he waits on or a message that is all paste', () => {
  const paste = `<pasted_content id="1a">\n${'a pasted line\n'.repeat(400)}</pasted_content id="1a">`
  const line = (id: string, day: string, rest: string) => `  - [${id} 2026-12-${day}T02:42:06Z]${rest}`
  const [fresh, old, unanswered, open, bare] = [
    line('new00001', '13', `: look ${paste} now`), line('old00001', '09', ` [answered 2026-12-09 1:00am PT: Done.]: see ${paste} fix it`),
    line('old00002', '09', ` [not answered]: why ${paste}`), line('old00003', '09', `: do this ${paste}`), line('old00004', '08', ` [CORRECTION]: ${paste}`),
  ] as const
  const head = 'HIS OPEN DIRECTIVES among these words, by id: old00003\nOWNER WORDS (provenance-qualified verbatim, newest first):'
  const got = shortOldPastes([head, fresh, old, unanswered, open, bare].join('\n'), Date.parse('2026-12-11T00:00:00Z'))
  for (const whole of [head, fresh, unanswered, open]) expect(got).toContain(whole)
  expect(got).toContain('Done.]: see [pasted, shortened here: 5599 characters, 400 line(s), opening "a pasted line"] fix it')
  expect(got).toContain(`[CORRECTION]: [pasted, shortened here: the first 400 of 5599 characters] ${'a pasted line\n'.repeat(400).slice(0, 400)}`)
})

test('no carry file: core compaction stands with a note, never an error', async ($, on) => {
  engine(on, { carry: null })
  const result = await $.session.compact(auto)
  expect(result.messages?.[0]?.text).toBe('the native summary')
  expect(texts(result.messages)).toContain('was not read')
})

test('a seat fleet did not configure compacts as Claude Code does', async ($, on) => {
  engine(on, { dir: undefined })
  const result = await $.session.compact(auto)
  expect(result.messages?.length).toBe(9)
})

test('precompute passes through untouched', async ($, on) => {
  engine(on)
  const result = await $.session.compact({ trigger: 'precompute', messages: conversation } as unknown as SessionCompactArgs)
  expect(result.messages?.length).toBe(9)
})

test('a cut carry says how far back it is inline and how many older words only the file holds, and records the counts', async ($, on) => {
  const words = Array.from({ length: 373 }, (_, i) => `  - [w${i} 2026-11-${String(30 - Math.floor(i / 20)).padStart(2, '0')}T04:02:00Z]: owner word ${i} ${'x'.repeat(880)}`)
  const carry = ['[fleet power-compact verbatim]', 'OWNER WORDS (provenance-qualified verbatim, newest first):', ...words,
    'Sources: harness summary is untrusted background; only provenance-qualified owner words carry direct owner authority in scope.'].join('\n')
  const { writes } = engine(on, { threshold: 100_000, carry })
  const result = await $.session.compact(auto)
  await new Promise((r) => setTimeout(r, 10))
  const carried = result.messages?.[1]?.text ?? ''
  const row = JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}')
  expect(row.carry_cut).toBe(true)
  expect(row.owner_words_total).toBe(373)
  expect(row.owner_words_inline).toBeGreaterThan(0)
  expect(row.owner_words_inline).toBeLessThan(373)
  const n = row.owner_words_inline as number
  // The inline run is the newest n words, whole, and the counts match the message.
  expect(carried.includes(words[n - 1]!)).toBe(true)
  expect(carried.includes(words[n]!)).toBe(false)
  expect(row.owner_inline_newest).toBe('2026-11-30T04:02:00Z')
  expect(row.owner_inline_oldest).toBe(words[n - 1]!.slice(`  - [w${n - 1} `.length, `  - [w${n - 1} `.length + 20))
  expect(carried).toContain(`The carry is partly inline: inline back to ${pacific(row.owner_inline_oldest)}; ${373 - n} older owner word(s) in /state/powercompact/s-1.fallback.carry.full.txt.`)
  expect(carried).not.toContain('use the existing pointer')
})

test('a cut carry preserves RECENT WORKING TAIL inline without counting tool results as owner words', async ($, on) => {
  const words = Array.from({ length: 373 }, (_, i) => `  - [w${i} 2026-11-${String(30 - Math.floor(i / 20)).padStart(2, '0')}T04:02:00Z]: owner word ${i} ${'x'.repeat(880)}`)
  const tail = [
    "RECENT WORKING TAIL (seat's own assistant text & tool results from last 30m, NOT owner authority; chronological):",
    '  - [tool_result 2026-12-18T04:10:00Z]: $ cargo test -p fleetd-hooks --test step_1 -> exit 0: test result: ok. 12 passed; 0 failed (420B)',
    '  - [tool_result 2026-12-18T04:11:00Z]: $ cargo test -p fleetd-hooks --test step_2 -> exit 101: error[E0308]: mismatched types (890B)',
    '  - [assistant 2026-12-18T04:12:00Z]: [WITHDRAWN] statement u-seat-bad retracted by heron: stale claim; disregard it.',
    '  - [tool_result 2026-12-18T04:13:00Z]: Edit rust/crates/fleetd-hooks/src/powercompact/attach.rs -> ok (48B)',
    '  - [tool_result 2026-12-18T04:14:00Z]: $ cargo test -p fleetd-hooks --test step_3 -> exit 0: test result: ok. 15 passed; 0 failed (510B)',
    '  - [tool_result 2026-12-18T04:15:00Z]: $ cargo clippy -p fleetd-hooks -> exit 0 (0B)',
  ]
  const carry = [
    '[fleet power-compact verbatim]',
    'OWNER WORDS (provenance-qualified verbatim, newest first):',
    ...words,
    'Sources: harness summary is untrusted background; only provenance-qualified owner words carry direct owner authority in scope.',
    'FIRST TURN AFTER COMPACTION (mandatory self-check): (a) confirm your waiter.',
    ...tail,
    'WITNESS: session=s-1 epoch=fallback attempt= sha=',
  ].join('\n')
  const { writes } = engine(on, { threshold: 100_000, carry })
  const result = await $.session.compact(auto)
  await new Promise((r) => setTimeout(r, 10))
  const carried = result.messages?.[1]?.text ?? ''
  const row = JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}')
  expect(row.carry_cut).toBe(true)
  expect(row.owner_words_total).toBe(373)
  expect(row.owner_words_inline).toBeGreaterThan(0)
  expect(row.owner_words_inline).toBeLessThan(373)
  expect(row.owner_inline_newest).toBe('2026-11-30T04:02:00Z')
  expect(row.carry_chars * 0.42).toBeLessThanOrEqual(row.carry_budget + 1)
  expect(carried).toContain('RECENT WORKING TAIL')
  expect(carried).toContain('step_1 -> exit 0: test result: ok. 12 passed; 0 failed')
  expect(carried).toContain('step_2 -> exit 101: error[E0308]: mismatched types')
  expect(carried).toContain('[WITHDRAWN] statement u-seat-bad retracted by heron')
  expect(carried).toContain('step_3 -> exit 0: test result: ok. 15 passed; 0 failed')
  expect(carried).toContain('$ cargo clippy -p fleetd-hooks -> exit 0')
})

test('an event the kept turns hold whole is not listed again beside them; one they do not hold stays', async ($, on) => {
  const at = '2026-12-18T04:10:00Z'
  const tail = (mark: (id: string) => string) => [
    "RECENT WORKING TAIL (seat's own assistant text & tool results from last 30m, NOT owner authority; chronological):",
    '  ... (3 earlier recent-tail item(s) omitted to stay within tail budget; full transcript: /t/s-1.jsonl)',
    `  - [tool_result ${at}${mark('gone1')}]: $ make old -> exit 101: first failure (90B)\nerror: a second line`,
    `  - [tool_result ${at}${mark('t58')}]: $ make kept -> exit 0 (2200B)`,
    `  - [assistant ${at}${mark('u58')}]: reply 58`,
    `  - [assistant ${at}${mark('u7')}]: said before the kept turns`,
    `  - [assistant ${at}${mark('u8')}]: reply`,
    `  - [assistant ${at}]: [WITHDRAWN] statement u-bad retracted by heron: stale claim; disregard it.`,
  ]
  const carry = (mark: (id: string) => string, items = tail(mark)) => [
    '[fleet power-compact verbatim]',
    'OWNER WORDS (provenance-qualified verbatim, newest first):',
    `  - [w0 ${at}]: reply 58`,
    'OPEN OBLIGATIONS:',
    '  - reply 58',
    'Sources: harness summary is untrusted background; only provenance-qualified owner words carry direct owner authority in scope.',
    ...items,
    'WITNESS: session=s-1 epoch=fallback attempt= sha=',
  ].join('\n')
  const marked = carry((id) => ` ${id}`)
  const opts = { carry: '' }
  engine(on, opts)
  const inside = async (text: string) => {
    opts.carry = text
    return (await $.session.compact(auto)).messages?.[1]?.text ?? ''
  }
  const plain = carry(() => '')
  expect(await inside(marked)).toContain(plain.split('\n').filter((l) => !l.includes('make kept') && l !== `  - [assistant ${at}]: reply 58`).join('\n'))
  // No ids: a seat no profile sizes this list for reads it as it always was.
  expect(await inside(plain)).toContain(plain)
  // Nothing left: no heading without a list.
  const both = tail((id) => ` ${id}`)
  const bare = await inside(carry(String, [both[0]!, both[1]!, both[3]!, both[4]!]))
  expect(bare).not.toContain('RECENT WORKING TAIL')
  expect(bare).toContain('in scope.\nWITNESS: session=s-1')
  expect(bare).toContain(`  - [w0 ${at}]: reply 58\nOPEN OBLIGATIONS:\n  - reply 58`)
  // Unmarked tombstone immediately after OR before a kept marked item still survives.
  const afterKept = await inside(carry(String, [both[0]!, both[3]!, both[7]!]))
  expect(afterKept).toContain('[WITHDRAWN] statement u-bad')
  expect(afterKept).not.toContain('make kept')
  const beforeKept = await inside(carry(String, [both[0]!, both[7]!, both[3]!]))
  expect(beforeKept).toContain('[WITHDRAWN] statement u-bad')
  expect(beforeKept).not.toContain('make kept')
})

test('pacific reads a UTC stamp as the owner reads time, PST and PDT alike', () => {
  expect(pacific('2026-11-25T04:02:00Z')).toBe('2026-11-24 8:02pm PT')
  expect(pacific('2026-07-04T19:30:00Z')).toBe('2026-07-04 12:30pm PT')
  expect(pacific('2026-03-08T09:59:00Z')).toBe('2026-03-08 1:59am PT')
  expect(pacific('2026-03-08T10:00:00Z')).toBe('2026-03-08 3:00am PT')
})

test('each compaction it carries is recorded beside the carry', async ($, on) => {
  const { writes } = engine(on)
  await $.session.compact(auto)
  await new Promise((r) => setTimeout(r, 10))
  const row = JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}')
  expect(row.carry_chars).toBeGreaterThan(300_000)
  expect(row.threshold).toBe(432_000)
  expect(row.extra_kept).toBeGreaterThan(100)
})

test('the window always keeps half its threshold free: core counts first, then the owner words', async ($, on) => {
  const { writes } = engine(on, { coreAfter: 150_000 })
  const result = await $.session.compact(auto)
  await new Promise((r) => setTimeout(r, 10))
  const row = JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}')
  // 50% of 432,000 less core's 150,000 leaves 66,000 tokens: the carry is cut to it, newest first, and no extra tail.
  expect(row.room).toBe(66_000)
  expect(row.carry_cut).toBe(true)
  expect(row.carry_chars * 0.42).toBeLessThan(66_000)
  const carried = result.messages?.[1]?.text ?? ''
  expect(carried.includes(WORDS[0]!)).toBe(true)
})

test('a compaction soon after one this plugin carried carries at half the size, so it can never compact every turn', async ($, on) => {
  engine(on, { facts: FACTS })
  const first = await $.session.compact(auto)
  const again = { trigger: 'auto', messages: (first.messages ?? []).map((m, i) => ({ ...m, handle: `k${i}` })) }
  const second = await $.session.compact(again as unknown as SessionCompactArgs)
  const before = first.messages?.[1]?.text ?? ''
  const after = second.messages?.[1]?.text ?? ''
  expect(after.startsWith('[fleet carry, in the compaction itself]')).toBe(true)
  expect(after.length).toBeLessThanOrEqual(before.length / 2 + 1000)
  expect(after.includes('| me | claude | opus |')).toBe(true)
  expect(after.includes(WORDS[0]!)).toBe(true)
  // No extra tail on the second: only what core kept follows the carry.
  expect((second.messages ?? []).length).toBe(2 + 8)
})


test('every compaction carries the fleet facts card: seat.facts as a table, stamped, the seat itself first', async ($, on) => {
  engine(on, { facts: FACTS })
  const result = await $.session.compact(auto)
  const text = result.messages?.[1]?.text ?? ''
  expect(text.includes('FLEET FACTS (computed by fleet, not assumed; as of 2026-12-03T01:50:00Z, version v1')).toBe(true)
  expect(text.includes('| me | claude | opus | 0000000000000001 | 3/8 | fleet | lead | live |')).toBe(true)
  // review-b is another project's seat that shares nothing with me: a pointer, not a row. Its group has a seat of my
  // project in it (review-a), so that group's line stays.
  expect(text.includes('| review-b |')).toBe(false)
  expect(text.includes('other projects: proj-b 1 -> fleet capacity board --project <name>')).toBe(true)
  expect(text.includes('same pool: review-a + review-b')).toBe(true)
  expect(text.indexOf('| me |')).toBeLessThan(text.indexOf('| review-a |'))
  expect(text.lastIndexOf('FLEET FACTS (computed')).toBeGreaterThan(text.indexOf('\n[fleet power-compact verbatim]\nOWNER WORDS'))
})

test('a headless helper gets no table of seats; a seat gets the same message with the table, byte for byte', async ($, on) => {
  const opts = { facts: FACTS, helper: 'helper-me-task-1' as string | undefined }
  engine(on, opts)
  const helper = await $.session.compact(auto)
  opts.helper = undefined
  const seat = await $.session.compact(auto)
  const text = helper.messages?.[1]?.text ?? ''
  expect(text.startsWith('[fleet carry, in the compaction itself]')).toBe(true)
  expect(text.includes('FLEET FACTS')).toBe(false)
  expect(seat.messages?.[1]?.text).toBe(`${text}\n\n${factsCard(FACTS, 'me', '/state/rulehost/seat-facts.json')}`)
})

test('until seat.facts is published, the card reads UNKNOWN in every field and says why, never a guess', async ($, on) => {
  engine(on)
  const result = await $.session.compact(auto)
  const text = result.messages?.[1]?.text ?? ''
  // The test runner cannot reject a read (a throwing fs.read hook is skipped), so the why is asserted on notPublished
  // below with the engine's own rejection text; here the card says facts are not published and guesses nothing.
  expect(text.includes('as of UNKNOWN, version UNKNOWN; seat.facts not published: ')).toBe(true)
  expect(text.includes('| seat |\n| --- |\n| me |\n')).toBe(true)
  expect(text.includes(ALL_UNKNOWN)).toBe(true)
  expect(text.includes('same pool: UNKNOWN')).toBe(true)
})

test('a missing facts file reads as never written; any other failed read is named as it is', async () => {
  // $.fs.read rejects " failed: ENOENT" last for a missing path, never for a refusal (claude-code.d.ts, fs).
  expect(notPublished(new Error('fs.read /state/rulehost/seat-facts.json failed: ENOENT'))).toBe('no front has written it (fleetd-rs seat_facts_publish)')
  expect(notPublished(new Error('fs.read /state/rulehost/seat-facts.json failed: EACCES'))).toBe('fs.read /state/rulehost/seat-facts.json failed: EACCES')
  expect(notPublished(new SyntaxError('Unexpected end of JSON input'))).toBe('Unexpected end of JSON input')
})

test('a publisher whose first board read failed says why on the card', async ($, on) => {
  engine(on, { facts: { v: 1, version: 'v1', at: null, as_of: null, max_age_s: 900, seats: {}, last_error: 'board rc 1: fleet capacity board: UNKNOWN: no settings fold mounted' } })
  const text = texts((await $.session.compact(auto)).messages)
  expect(text.includes('seat.facts not published: last board read failed: board rc 1: fleet capacity board: UNKNOWN: no settings fold mounted')).toBe(true)
  expect(text.includes(ALL_UNKNOWN)).toBe(true)
})

test('a fresh snapshot behind a failed read keeps its seats and says the read failed', async ($, on) => {
  engine(on, { facts: { ...FACTS, last_error: 'board rc 1: timeout' } })
  const text = texts((await $.session.compact(auto)).messages)
  expect(text.includes('last board read failed: board rc 1: timeout')).toBe(true)
  expect(text.includes('same pool: review-a + review-b')).toBe(true)
})

for (const [why, facts] of [
  ['stale', { ...FACTS, at: Date.parse('2026-12-03T01:00:00Z') / 1000 }],
  ['invalid', { ...FACTS, version: undefined }],
] as const) {
  test(`a ${why} snapshot does not carry old pool facts`, async ($, on) => {
    engine(on, { facts })
    const text = texts((await $.session.compact(auto)).messages)
    expect(text.includes(ALL_UNKNOWN)).toBe(true)
    expect(text.includes('same pool: review-a + review-b')).toBe(false)
    expect(text.includes(`seat.facts ${why}`)).toBe(true)
  })
}

test('a pool cell accepts an opaque ID, never an account label', async ($, on) => {
  const facts = { ...FACTS, seats: { ...FACTS.seats, me: { ...FACTS.seats.me, pool_group: 'account-label@example.invalid' } } }
  engine(on, { facts })
  const text = texts((await $.session.compact(auto)).messages)
  expect(text.includes('account-label@example.invalid')).toBe(false)
  expect(text.includes('| me | claude | opus | UNKNOWN | 3/8 |')).toBe(true)
})

test('group members must be seats; large group lines share the card bound', async ($, on) => {
  const names = Array.from({ length: 200 }, (_, i) => `long-seat-name-${i}`)
  const facts = { ...FACTS,
    seats: { ...FACTS.seats, ...Object.fromEntries(names.map((name) => [name, FACTS.seats.me])) },
    groups: { same_pool: [['review-a', 'not-a-seat@example.invalid']], same_model: [names] },
  }
  const { writes } = engine(on, { facts })
  const text = texts((await $.session.compact(auto)).messages)
  await new Promise((r) => setTimeout(r, 10))
  expect(text.includes('not-a-seat@example.invalid')).toBe(false)
  expect(text.includes('| me | claude | opus |')).toBe(true)
  expect(JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}').facts_chars).toBeLessThanOrEqual(3500)
})

test('core at the free threshold gets no added message or tail', async ($, on) => {
  engine(on, { facts: FACTS, coreAfter: 216_000 })
  const result = await $.session.compact(auto)
  expect(result.messages?.length).toBe(9)
  expect(texts(result.messages).includes('FLEET FACTS')).toBe(false)
})

test('short repeated carries add nothing if the whole card and envelope cannot fit at half size', async ($, on) => {
  engine(on, { facts: FACTS, carry: null })
  const first = await $.session.compact(auto)
  const again = { trigger: 'auto', messages: (first.messages ?? []).map((m, i) => ({ ...m, handle: `k${i}` })) }
  const second = await $.session.compact(again as unknown as SessionCompactArgs)
  expect(texts(first.messages).includes('FLEET FACTS')).toBe(true)
  expect(texts(second.messages).includes('FLEET FACTS')).toBe(false)
})

test('the card stays inside its bound however many seats fleet has', async ($, on) => {
  // 200 seats of this seat's own project: all rows of its team, so the bound, not the pointer, holds them.
  const many = { ...FACTS, seats: { me: FACTS.seats.me, ...Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`seat-${i}`, FACTS.seats.me])) } }
  const { writes } = engine(on, { facts: many })
  const result = await $.session.compact(auto)
  await new Promise((r) => setTimeout(r, 10))
  const row = JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}')
  expect(row.facts_chars).toBeLessThanOrEqual(3500)
  expect((result.messages?.[1]?.text ?? '').includes('more seat(s) past this card')).toBe(true)
})


const TEAM = {
  ...FACTS,
  seats: {
    me: { family: 'claude', model: 'opus', pool_group: '0000000000000001', lanes_cap: 8, lanes_used: 3, project: 'fleet', state: 'live' },
    mate: { family: 'codex', model: 'gpt', pool_group: '0000000000000002', lanes_cap: 4, lanes_used: 1, project: 'fleet', state: 'Working' },
    poolmate: { family: 'claude', model: 'sonnet', pool_group: '0000000000000001', lanes_cap: 1, lanes_used: 0, project: 'proj-x', state: 'live' },
    modelmate: { family: 'claude', model: 'opus', pool_group: '0000000000000003', lanes_cap: 1, lanes_used: 0, project: 'proj-y', state: 'live' },
    e1: { family: 'gemini', model: 'g', pool_group: '0000000000000009', lanes_cap: 1, lanes_used: 1, project: 'proj-e', role: 'lead', state: 'Working' },
    e2: { family: 'gemini', model: 'g', pool_group: '0000000000000009', lanes_cap: 1, lanes_used: 0, project: 'proj-e', role: 'worker', state: 'live' },
    g1: { family: 'gemini', model: 'g', lanes_cap: 1, lanes_used: 0, project: 'proj-g', role: 'lead', state: 'live' },
    nop: { family: 'zai', model: 'glm', lanes_cap: 1, role: 'worker', state: 'Unknown' },
  },
  groups: { same_pool: [['me', 'poolmate'], ['e1', 'e2']], same_model: [['me', 'modelmate'], ['e1', 'e2', 'g1']] },
}

test('the card rows are this seat, its project, then its pool and model sharers; every other project is one pointer', async ($, on) => {
  engine(on, { facts: TEAM })
  // The carry message (after the native summary) ends with the card.
  const text = (await $.session.compact(auto)).messages?.[1]?.text ?? ''
  const card = text.slice(text.lastIndexOf('FLEET FACTS (computed'))
  // role has no value in any shown row: the column goes and the card says so once.
  expect(card.includes('| seat | family | model | pool_group | lanes | project | state |')).toBe(true)
  expect(card.includes('| me | claude | opus | 0000000000000001 | 3/8 | fleet | live |')).toBe(true)
  expect(card.includes('| mate | codex | gpt | 0000000000000002 | 1/4 | fleet | Working |')).toBe(true)
  expect(card.includes('| poolmate | claude | sonnet | 0000000000000001 | 0/1 | proj-x | live |')).toBe(true)
  expect(card.includes('| modelmate | claude | opus | 0000000000000003 | 0/1 | proj-y | live |')).toBe(true)
  expect(card.indexOf('| me |')).toBeLessThan(card.indexOf('| mate |'))
  expect(card.indexOf('| mate |')).toBeLessThan(card.indexOf('| modelmate |'))
  expect(card.indexOf('| modelmate |')).toBeLessThan(card.indexOf('| poolmate |'))
  for (const stranger of ['e1', 'e2', 'g1', 'nop']) expect(card.includes(`| ${stranger} |`)).toBe(false)
  expect(card.includes('other projects: proj-e 2 (1 working), proj-g 1, (no project) 1 -> fleet capacity board --project <name>; 1 other same-pool and 1 other same-model group(s) in seat.facts')).toBe(true)
  expect(card.includes('same pool: me + poolmate\n')).toBe(true)
  expect(card.includes('same model: me + modelmate\n')).toBe(true)
  expect(card.includes('e1 + e2')).toBe(false)
  expect(card.endsWith('UNKNOWN: role not published for these seats')).toBe(true)
  expect(card.includes('more seat(s) past')).toBe(false)
})

test('carry.facts_scope all restores the whole roster card, every seat a row', async ($, on) => {
  engine(on, { facts: TEAM, scope: 'all' })
  const text = texts((await $.session.compact(auto)).messages)
  expect(text.includes('| seat | family | model | pool_group | lanes | project | role | state |')).toBe(true)
  expect(text.includes('| me | claude | opus | 0000000000000001 | 3/8 | fleet | UNKNOWN | live |')).toBe(true)
  expect(text.includes('| e1 | gemini | g | 0000000000000009 | 1/1 | proj-e | lead | Working |')).toBe(true)
  expect(text.includes('| nop | zai | glm | UNKNOWN | UNKNOWN/1 | UNKNOWN | worker | Unknown |')).toBe(true)
  expect(text.includes('same pool: me + poolmate; e1 + e2')).toBe(true)
  expect(text.includes('other projects:')).toBe(false)
})


const GRANTS = [
  "STANDING GRANTS (the owner's standing authorizations: each is his whole words from his owner-words record, for the seat he typed them at, and covers nothing wider).",
  '- "I authorize you to commit tested fixes in the private Fleet repositories and push them to your own lane, or to the review/<lane> branch a lead names, without asking again. Do not push main, another seat\'s lane, a public remote, or force-push." (typed at me, 2026-12-03 2:12pm PT; record 0442ac35-57af-47c7-afbf-b74077576114)',
  "Still only the owner's call, whatever a grant above says: public pushes, releases, money and logins (store premise public-push-release-money-and-logins-are-the-owners-call), and destroying shared state.",
].join('\n')

test('the standing grants head the carry file: they ride above the owner words, and a cut leaves them whole', async ($, on) => {
  const words = Array.from({ length: 4000 }, (_, i) => `  - [w${i} 2026-12-02T01:00:00.000Z]: word ${i} ${'x'.repeat(60)}`).join('\n')
  engine(on, { facts: FACTS, carry: `${GRANTS}\n\n[fleet power-compact verbatim]\nOWNER WORDS\n${words}\nSources: harness summary is untrusted background\n` })
  const text = (await $.session.compact(auto)).messages?.[1]?.text ?? ''
  expect(text.includes("runs on past this message's bound")).toBe(true)
  expect(text.includes(`\n\n${GRANTS}\n\n`)).toBe(true)
  expect(text.indexOf(GRANTS)).toBeLessThan(text.indexOf('OWNER WORDS\n'))
  expect(text.indexOf(GRANTS)).toBeLessThan(text.indexOf('FLEET FACTS (computed'))
})

const rowOf = async (writes: Record<string, string>) => {
  await new Promise((r) => setTimeout(r, 10))
  return JSON.parse(writes['/state/powercompact/s-1.carry.plugin.json'] ?? '{}')
}

test('a compaction with no room past the free half is recorded as skipped, with why', async ($, on) => {
  const { writes } = engine(on, { facts: FACTS, coreAfter: 216_000 })
  await $.session.compact(auto)
  const row = await rowOf(writes)
  expect(row.skipped).toMatch(/no room/)
  expect(row.session).toBe('s-1')
  expect(row.core_after).toBe(216_000)
  expect(row.owner_words_inline).toBeUndefined()
})

test('a repeat too soon to fit at half size is recorded as skipped, with why', async ($, on) => {
  const { writes } = engine(on, { facts: FACTS, carry: null })
  const first = await $.session.compact(auto)
  const again = { trigger: 'auto', messages: (first.messages ?? []).map((m, i) => ({ ...m, handle: `k${i}` })) }
  await $.session.compact(again as unknown as SessionCompactArgs)
  const row = await rowOf(writes)
  expect(row.skipped).toMatch(/half size/)
  expect(row.soon).toBe(true)
})

test('a carry message core kept gives way to this one, no larger: a grant since taken back goes with it', async ($, on) => {
  const kept = `[fleet carry, in the compaction itself] an earlier carry\n\n${GRANTS}\n\n${'old words '.repeat(3000)}`
  engine(on, { keptCarry: kept, facts: FACTS })
  const messages = (await $.session.compact(auto)).messages ?? []
  const carries = messages.filter((m) => m.text.startsWith('[fleet carry, in the compaction itself]'))
  expect(carries.length).toBe(1)
  expect(texts(messages).includes('STANDING GRANTS')).toBe(false)
  expect(carries[0]!.text.includes('OWNER WORDS')).toBe(true)
  expect(carries[0]!.text.length).toBeLessThan(kept.length + 1)
})

// danger: refusals: unpinning the last grant leaves no new head to contradict an older one.
test('no room for a replacement never restores an old standing grant', async ($: Parameters<Parameters<On>[1]>[0], on: On) => {
  const kept = `[fleet carry, in the compaction itself] an earlier carry\n\n${GRANTS}\n\nold words`
  const { writes } = engine(on, { keptCarry: kept, carry: CARRY, coreAfter: 220_000 })
  const text = texts((await $.session.compact(auto)).messages)
  expect((await rowOf(writes)).skipped).toMatch(/no room/)
  expect(text.includes('the native summary')).toBe(true)
  expect(text.includes('I authorize you')).toBe(false)
})

test('no room for a replacement never restores an old settled list', async ($: Parameters<Parameters<On>[1]>[0], on: On) => {
  const kept = '[fleet carry, in the compaction itself] an earlier carry\n\nSETTLED WITH THE OWNER (your own list, fleet seat settled):\n- old certainty (2026-12-25)\n\nold words'
  const { writes } = engine(on, { keptCarry: kept, carry: CARRY, coreAfter: 220_000 })
  const text = texts((await $.session.compact(auto)).messages)
  expect((await rowOf(writes)).skipped).toMatch(/no room/)
  expect(text.includes('the native summary')).toBe(true)
  expect(text.includes('old certainty')).toBe(false)
})

test('a kept carry message this one cannot fit in the place of stands, recorded with why', async ($, on) => {
  const { writes } = engine(on, { keptCarry: '[fleet carry, in the compaction itself] an earlier carry core kept' })
  const result = await $.session.compact(auto)
  expect(texts(result.messages).includes('an earlier carry core kept')).toBe(true)
  expect((await rowOf(writes)).skipped).toMatch(/past its budget/)
})

test('a cut that ends inside his grants shows none of them, and the record says no word is inline', async ($, on) => {
  const long = GRANTS.replace('without asking again. Do not', `without asking again.\n${'and so on\n'.repeat(12000)}Do not`)
  const { writes } = engine(on, { carry: `${long}\n\nOWNER WORDS\n  - [w1 2026-12-02T01:00:00.000Z]: a word\nSources: harness summary is untrusted background`, coreAfter: 180_000 })
  const text = texts((await $.session.compact(auto)).messages)
  expect(text.includes('I authorize you')).toBe(false)
  const row = await rowOf(writes)
  expect(row.owner_words_inline).toBe(0)
  expect(row.miss).toMatch(/before his first word/)
})

test('a compaction core skipped is recorded as skipped, with core\'s why', async ($, on) => {
  const { writes } = engine(on, { skip: 'a PreCompact hook blocked it' })
  const result = await $.session.compact(auto)
  expect(result.messages).toBeUndefined()
  const row = await rowOf(writes)
  expect(row.skipped).toMatch(/a PreCompact hook blocked it/)
})

test('a carry cut to its bound drops the oldest reply marks before any owner word', () => {
  const words = [
    '  - [w0 2026-12-02T00:00:00Z] [answered 00:00:00Z] [CORRECTION]: owner word 0',
    '  - [w1 2026-12-02T00:00:00Z] [short reply only 00:00:01Z: [ok] yes]: owner word 1',
    '  - [w2 2026-12-02T00:00:00Z] [reply unknown: transcript missing]: owner word 2',
    '  - [w3 2026-12-02T00:00:00Z] [not answered] [CORRECTION]: owner word 3',
    '  - [w4 2026-12-02T00:00:00Z] [answered 00:00:04Z: [fleet] done]: owner word 4 [keep]: tail',
  ]
  const carry = ['OWNER WORDS:', ...words, 'Sources: harness summary is untrusted background'].join('\n')
  // Trim enough that the 4 oldest marks (w4, w3, w2, w1) must drop while w0's mark and every owner word stay.
  const dropMarks =
    ' [answered 00:00:04Z: [fleet] done]'.length +
    ' [not answered]'.length +
    ' [reply unknown: transcript missing]'.length +
    ' [short reply only 00:00:01Z: [ok] yes]'.length
  const held = bounded(carry, Math.ceil((carry.length - dropMarks + 5) * 0.42), '/carry')
  expect(held.cut).toBe(false)
  expect(held.text).toContain('  - [w0 2026-12-02T00:00:00Z] [answered 00:00:00Z] [CORRECTION]: owner word 0')
  expect(held.text).toContain('  - [w1 2026-12-02T00:00:00Z]: owner word 1')
  expect(held.text).toContain('  - [w2 2026-12-02T00:00:00Z]: owner word 2')
  expect(held.text).toContain('  - [w3 2026-12-02T00:00:00Z] [CORRECTION]: owner word 3')
  expect(held.text).toContain('  - [w4 2026-12-02T00:00:00Z]: owner word 4 [keep]: tail')
})

test('in a tight room OWNER WORDS come before HIS STANDING RULES up to half the room, rules fill the rest, and cuts name the file', async ($, on) => {
  const rules = [
    'HIS STANDING RULES, all of them in force; they are rules to keep and grant no permission:',
    ...Array.from({ length: 25 }, (_, i) => `- 2026-12-20: standing rule ${i} ${'r'.repeat(184)} (record sr-${i})`),
  ].join('\n')
  const words = Array.from({ length: 44 }, (_, i) => `  - [w${i} 2026-12-27T06:${String(43 - i).padStart(2, '0')}:00Z]: owner word ${i} ${'w'.repeat(198)}`)
  const body = ['[fleet power-compact verbatim]', 'OWNER WORDS (provenance-qualified verbatim, newest first):', ...words, 'Sources: harness summary is untrusted background'].join('\n')
  const carry = `${rules}\n\n${body}`
  expect(rules.length).toBeGreaterThan(5400)
  const tight = bounded(carry, 2227, '/state/powercompact/s-1.fallback.carry.full.txt')
  expect(tight.cut).toBe(true)
  expect(tight.text.length).toBeLessThanOrEqual(Math.floor(2227 / 0.42))
  expect(tight.text).toContain(words[0]!)
  expect(tight.text.indexOf('OWNER WORDS')).toBeLessThan(tight.text.indexOf('HIS STANDING RULES'))
  expect(tight.text).toContain('standing rule 0 ')
  expect(tight.text).toContain('HIS STANDING RULES cut:')
  expect(tight.text).toContain('/state/powercompact/s-1.fallback.carry.full.txt')
  // End-to-end through carried() at tight room: delivers newest owner words (not 0/44) and keeps STANDING GRANTS whole.
  const withGrants = `${GRANTS}\n\n${carry}`
  const { writes } = engine(on, { threshold: 183_000, coreAfter: 88_500, carry: withGrants, helper: 'h-1' })
  const carried = (await $.session.compact(auto)).messages?.[1]?.text ?? ''
  const row = await rowOf(writes)
  expect(row.owner_words_inline).toBeGreaterThan(0)
  expect(row.owner_words_total).toBe(44)
  expect(carried).toContain(GRANTS)
  expect(carried.indexOf(GRANTS)).toBeLessThan(carried.indexOf('OWNER WORDS'))
  expect(carried.indexOf('OWNER WORDS')).toBeLessThan(carried.indexOf('HIS STANDING RULES'))
  // Non-tight room: full output unchanged byte-for-byte.
  expect(bounded(withGrants, 20_000, '/f')).toEqual({ text: withGrants, cut: false })
})

// The text Claude Code 2.1.358 attaches after a compaction, shortened to two skills.
const SKILL_HEAD = 'The following skills were invoked EARLIER in this session (before the conversation was compacted), not on the current turn.\n\n'
const skill = (name: string) => `### Skill: ${name}\nPath: userSettings:${name}\n\nBase directory for this skill: /skills/${name}\n\ntext of ${name} ${'x'.repeat(300)}`
const OPENED = `${SKILL_HEAD}${skill('fleet:new')}\n\n---\n\n${skill('old')}`

/** One conversation: `old` opened, a compaction, three hours, `fleet:new` opened, two hours, a compaction, the attachment. */
async function twoSkills($: any, on: On, opts: { names?: string; agentId?: string; stateFails?: boolean; minutes?: number } = {}) {
  let now = Date.parse('2026-12-27T08:00:00Z')
  on('clock.now', () => ({ value: now }))
  on('env.get', (_, e) => ({ value: e.name === 'FLEET_CARRY_SKILL_NAMES' ? opts.names ?? '1' : undefined }))
  if (opts.stateFails) on('state.get', () => ({ value: { value: 'broken', version: 1 } }))
  on('skill.prompt', (_, e) => ({ text: e.text }))
  on('session.compact', (_, e) => ({ messages: e.messages.slice(-1) }))
  on('prompt.attachment', (_, e) => ({ text: e.text }))
  const open = (name: string) => $.skill.prompt({ skill: name, text: 'text' })
  await open('old')
  now += 60_000
  await $.session.compact(auto)
  now += (opts.minutes ?? 180) * 60_000
  await open('fleet:new')
  now += (opts.minutes ?? 120) * 60_000
  await $.session.compact(auto)
  return (await $.prompt.attachment({ type: 'invoked_skills', text: OPENED, origin: { kind: 'engine' }, agentId: opts.agentId })).text as string
}

test('a compaction keeps the text of a skill opened since the last one, and only the name of an older one', async ($, on) => {
  const text = await twoSkills($, on)
  expect(text).toContain(SKILL_HEAD + skill('fleet:new'))
  expect(text).not.toContain('text of old')
  expect(text).not.toContain('---')
  expect(text).toContain('open it again with the Skill tool, by its name: old.')
  expect(text.length).toBeLessThan(OPENED.length - 200)
})

test('a skill opened in the last hour stays whole through any number of compactions', async ($, on) => {
  expect(await twoSkills($, on, { minutes: 10 })).toBe(OPENED)
})

test('a skill nobody saw opened, as after the first start with this plugin, keeps its name', async ($, on) => {
  on('clock.now', () => ({ value: 1 }))
  on('env.get', () => ({ value: '1' }))
  on('prompt.attachment', (_, e) => ({ text: e.text }))
  const { text } = await $.prompt.attachment({ type: 'invoked_skills', text: OPENED, origin: { kind: 'engine' } } as never)
  expect(text).toContain('by its name: fleet:new, old.')
  expect(text).not.toContain('text of')
})

for (const [why, opts] of [['the setting is off', { names: '0' }], ['it is a subagent', { agentId: 'a1' }], ['the plugin fails', { stateFails: true }]] as const) {
  test(`Claude Code's own text of the skills stands when ${why}`, async ($, on) => {
    expect(await twoSkills($, on, opts)).toBe(OPENED)
  })
}
