// fleetd/hooks/rungs/call_nice.py as a hosted rule: a heavy command runs niced, every other call stays byte-preserving.
//
// Ported by hand, line for line, in the rung's own order of reads: the level first (0 is off and reads nothing else),
// then the command's own `renice ` lead, then the heavy patterns, and only then the shell reading.
//
// Python matches each local command's words with `fnmatch.fnmatchcase`. That is a regular expression Python builds from
// the pattern (`fnmatch.translate`) and runs with `re`; JS has no fnmatch and its RegExp is not `re`, so `Glob` below is
// fnmatch itself: the same parse of `*`, `?` and `[...]` (the `-` chunks, the empty ranges it drops, `!`), matched on
// code points as Python's str is, and a `[...]` set of code-point ranges. fnmatch's interior `*` is atomic and lazy; on a
// pattern whose pieces between stars are fixed-length that finds the same answer as the backtracking below.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "call-nice",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["setting:judge.call_nice", "setting:judge.call_nice_heavy", "shell.parse"],
};

const ABSTAIN: Verdict = { kind: "abstain" };

/** Python's str.isspace() set: what `str.lstrip()` takes off the front. */
const PY_LEADING_BLANK = /^[\t-\r\x1c-\x20\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/;

/** Python's int() of a setting value: a number truncates toward zero, a string of digits parses, anything else throws. */
function pyInt(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string" && /^[\t-\r\x1c-\x20\x85\xa0]*[+-]?[0-9]+(?:_[0-9]+)*[\t-\r\x1c-\x20\x85\xa0]*$/.test(value)) {
    return Number(value.replace(/[^0-9+-]/g, ""));
  }
  throw new TypeError(key + " is not an integer: " + JSON.stringify(value));
}

/** One piece of a parsed pattern: a code point, any one code point, a run of any, or a set of code-point ranges. */
type Piece =
  | { readonly kind: "char"; readonly cp: number }
  | { readonly kind: "any" }
  | { readonly kind: "star" }
  | { readonly kind: "never" }
  | { readonly kind: "set"; readonly negate: boolean; readonly ranges: readonly (readonly [number, number])[] };

/** The code points of `text`, as Python's str indexes it. */
function points(text: string): number[] {
  const out: number[] = [];
  for (const ch of text) out.push(ch.codePointAt(0) as number);
  return out;
}

/** `stuff`, the set body fnmatch writes between `[` and `]`, read as `re` reads a set: `\X` is X, `a-b` a range. */
function set(stuff: readonly number[]): Piece {
  let at = 0, negate = false;
  if (stuff[0] === 0x5e) { negate = true; at = 1; }
  const atoms: { cp: number; escaped: boolean }[] = [];
  while (at < stuff.length) {
    if (stuff[at] === 0x5c && at + 1 < stuff.length) { atoms.push({ cp: stuff[at + 1], escaped: true }); at += 2; }
    else { atoms.push({ cp: stuff[at], escaped: false }); at += 1; }
  }
  const ranges: [number, number][] = [];
  for (let k = 0; k < atoms.length; k++) {
    const dash = atoms[k + 1];
    if (dash && dash.cp === 0x2d && !dash.escaped && k + 2 < atoms.length) { ranges.push([atoms[k].cp, atoms[k + 2].cp]); k += 2; }
    else ranges.push([atoms[k].cp, atoms[k].cp]);
  }
  return { kind: "set", negate, ranges };
}

const DASH = 0x2d, BANG = 0x21, CLOSE = 0x5d, BACKSLASH = 0x5c;

/** The backslashes and hyphens of a chunk escaped, as fnmatch's `s.replace('\\', r'\\').replace('-', r'\-')`. */
function escapeChunk(chunk: readonly number[], hyphens: boolean): number[] {
  const out: number[] = [];
  for (const cp of chunk) { if (cp === BACKSLASH || (hyphens && cp === DASH)) out.push(BACKSLASH); out.push(cp); }
  return out;
}

function indexOf(pat: readonly number[], cp: number, from: number, to: number): number {
  for (let k = Math.max(from, 0); k < to; k++) if (pat[k] === cp) return k;
  return -1;
}

/** `fnmatch._translate`, step for step, to pieces rather than to a regular expression. */
function parse(text: string): Piece[] {
  const pat = points(text), out: Piece[] = [], n = pat.length;
  let i = 0;
  while (i < n) {
    const c = pat[i];
    i += 1;
    if (c === 0x2a) {
      out.push({ kind: "star" });
      while (i < n && pat[i] === 0x2a) i += 1;
    } else if (c === 0x3f) {
      out.push({ kind: "any" });
    } else if (c === 0x5b) {
      let j = i;
      if (j < n && pat[j] === BANG) j += 1;
      if (j < n && pat[j] === CLOSE) j += 1;
      while (j < n && pat[j] !== CLOSE) j += 1;
      if (j >= n) { out.push({ kind: "char", cp: 0x5b }); continue; }
      let stuff: number[];
      if (indexOf(pat, DASH, i, j) < 0) stuff = escapeChunk(pat.slice(i, j), false);
      else {
        const chunks: number[][] = [];
        let k = pat[i] === BANG ? i + 2 : i + 1;
        for (;;) {
          k = indexOf(pat, DASH, k, j);
          if (k < 0) break;
          chunks.push(pat.slice(i, k)); i = k + 1; k = k + 3;
        }
        const chunk = pat.slice(i, j);
        if (chunk.length > 0) chunks.push(chunk); else chunks[chunks.length - 1].push(DASH);
        for (let m = chunks.length - 1; m > 0; m--) {
          const before = chunks[m - 1];
          if (before[before.length - 1] > chunks[m][0]) {
            chunks[m - 1] = before.slice(0, -1).concat(chunks[m].slice(1)); chunks.splice(m, 1);
          }
        }
        stuff = [];
        chunks.forEach((s, at) => { if (at > 0) stuff.push(DASH); stuff.push(...escapeChunk(s, true)); });
      }
      i = j + 1;
      if (stuff.length === 0) out.push({ kind: "never" });
      else if (stuff.length === 1 && stuff[0] === BANG) out.push({ kind: "any" });
      else {
        const body = stuff[0] === BANG ? [0x5e].concat(stuff.slice(1)) : stuff[0] === 0x5e || stuff[0] === 0x5b ? [BACKSLASH].concat(stuff) : stuff;
        out.push(set(body));
      }
    } else out.push({ kind: "char", cp: c });
  }
  return out;
}

function one(piece: Piece, cp: number): boolean {
  if (piece.kind === "char") return piece.cp === cp;
  if (piece.kind === "any") return true;
  if (piece.kind === "set") return piece.ranges.some(([lo, hi]) => lo <= cp && cp <= hi) !== piece.negate;
  return false;
}

/** `fnmatch.fnmatchcase(name, pattern)`: the whole of `name`, code point by code point. */
function fnmatchcase(name: readonly number[], pieces: readonly Piece[]): boolean {
  let p = 0, s = 0, star = -1, mark = 0;
  while (s < name.length) {
    const piece = pieces[p];
    if (p < pieces.length && piece.kind === "star") { star = p; mark = s; p += 1; }
    else if (p < pieces.length && one(piece, name[s])) { p += 1; s += 1; }
    else if (star >= 0) { p = star + 1; mark += 1; s = mark; }
    else return false;
  }
  while (p < pieces.length && pieces[p].kind === "star") p += 1;
  return p === pieces.length;
}

interface CompiledGlob {
  readonly whole: readonly Piece[]; readonly lead: readonly Piece[];
  readonly wPre: string; readonly wNeed: string; readonly lPre: string; readonly lNeed: string;
}
const GLOBS_CACHE: { readonly words: readonly string[]; readonly globs: readonly CompiledGlob[] }[] = [];

function cpsStr(pieces: readonly Piece[], from: number, to: number): string {
  let out = "";
  for (let i = from; i < to; i++) out += String.fromCodePoint((pieces[i] as { readonly cp: number }).cp);
  return out;
}

function globHints(pieces: readonly Piece[]): [string, string] {
  let pEnd = 0, bestS = 0, bestE = 0, runS = 0;
  while (pEnd < pieces.length && pieces[pEnd].kind === "char") pEnd++;
  for (let i = 0; i <= pieces.length; i++) {
    if (i < pieces.length && pieces[i].kind === "char") continue;
    if (i - runS > bestE - bestS) { bestS = runS; bestE = i; }
    runS = i + 1;
  }
  return [cpsStr(pieces, 0, pEnd), bestS === 0 ? "" : cpsStr(pieces, bestS, bestE)];
}
function sameWords(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}
function compiledGlobs(patterns: readonly string[]): readonly CompiledGlob[] {
  for (let i = 0; i < GLOBS_CACHE.length; i++) {
    if (sameWords(GLOBS_CACHE[i].words, patterns)) {
      const hit = GLOBS_CACHE[i];
      if (i > 0) { GLOBS_CACHE.splice(i, 1); GLOBS_CACHE.unshift(hit); }
      return hit.globs;
    }
  }
  const globs = patterns.map((p) => {
    const whole = parse(p), lead = parse(p + " *");
    const [wPre, wNeed] = globHints(whole), [lPre, lNeed] = globHints(lead);
    return { whole, lead, wPre, wNeed, lPre, lNeed };
  });
  GLOBS_CACHE.unshift({ words: patterns, globs });
  if (GLOBS_CACHE.length > 16) GLOBS_CACHE.pop();
  return globs;
}
/** What `for pattern in patterns` walks: a list's patterns, or, as Python walks a string, its characters one by one. */
function patternsOf(value: Json): readonly string[] {
  if (typeof value === "string") return Array.from(value);
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) throw new TypeError("judge.call_nice_heavy is not a list of patterns");
  return value as readonly string[];
}

export function judge(facts: Facts, host: Host): Verdict {
  const level = pyInt(host.fact("setting", "judge.call_nice"), "judge.call_nice");
  if (!level) return ABSTAIN;
  if (facts.command === null) throw new TypeError("the call carries no command text");
  if (facts.command.replace(PY_LEADING_BLANK, "").startsWith("renice ")) return ABSTAIN;
  const globs = compiledGlobs(patternsOf(host.fact("setting", "judge.call_nice_heavy")));
  for (const command of host.fact("shell.parse").commands) {
    if (command.origin === "remote" || !command.program || command.args.some((word) => word.dynamic)) continue;
    let joined = command.program;
    for (let i = 0; i < command.args.length; i++) joined += " " + command.args[i].text;
    let words: number[] | null = null;
    for (let i = 0; i < globs.length; i++) {
      const g = globs[i];
      if ((g.wPre === "" || joined.startsWith(g.wPre)) && (g.wNeed === "" || joined.includes(g.wNeed))) {
        if (words === null) words = points(joined);
        if (fnmatchcase(words, g.whole)) return { kind: "prefix", text: "renice -n " + level + " -p $$ >/dev/null 2>&1; " };
      }
      if ((g.lPre === "" || joined.startsWith(g.lPre)) && (g.lNeed === "" || joined.includes(g.lNeed))) {
        if (words === null) words = points(joined);
        if (fnmatchcase(words, g.lead)) return { kind: "prefix", text: "renice -n " + level + " -p $$ >/dev/null 2>&1; " };
      }
    }
  }
  return ABSTAIN;
}
