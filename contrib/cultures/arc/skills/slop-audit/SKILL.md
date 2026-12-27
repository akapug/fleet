---
name: slop-audit
description: Final burndown pass, or before an owner review; audit a subsystem for embarrassing architecture and LLM slop.
license: AGPL-3.0
---

# /slop-audit

Find what a senior reviewer would wince at, and fix it. Two lists of smells, then a procedure.
A finding must name a real cost: a wrong answer, wasted work, a bug it hides, or time lost by
the next reader. Style preference alone is out of scope.

## Procedure

1. **Scope.** One subsystem per pass (a package, a resident, a CLI verb family). Write the scope
   down. Skip generated, vendored and fixture files, and dated records (changes/, journals).
2. **Hot paths first.** Read what runs most or grows most: per-event hooks, per-request
   handlers, list and fold readers, startup. Then the code that changed recently. Then the rest.
3. **Check before you flag.** Grep the callers, count the implementations, read the test, run
   the probe. An unconfirmed smell goes in the report as a question.
   **Scan with `rg` or `grep -E`, never a Python `re.findall` over the tree.** A regex with a
   nested quantifier (`(.*)+`, `(\s*\w+)*`) backtracks exponentially on the one line that almost
   matches, and a census over a few hundred modules is exactly where that happens (parallel
   audits can peg cores for minutes in `re.findall`). If you need structure, `rg -l` to a file list and parse only those
   files. Wrap any ad-hoc scan in `timeout 60`; a scan that has not finished in a minute has a
   bug, not a slow machine. Heavy scans go to `fab` with Fleet, or a detached
   background shell without it — never a foreground heredoc.
   **A killed scan is not evidence of no finding.** A scan that never finished says nothing about
   the code; re-run it bounded and discard any verdict derived from a partial result.
4. **Record** each finding as one line: `path:line | smell | fix`. Same smell in many places is
   one line with a count and the paths.
5. **Rank** by embarrassment to a senior reviewer times reach (how often it runs, how many
   callers or readers meet it). Architecture usually outranks slop.
6. **Fix in-pass** when the fix is bounded and a test proves behavior held. Otherwise add ONE
   row (or a comment on the row this pass works under) with the ranked list. Never a row per finding.
7. **Report** the ranked list, what you fixed with the commit sha, and the checks you ran.

## Architecture smells

The cost rule is best-practices #32 (cost scales with work); the hardcode rule is #11. Apply
them by name; this list is their common tells plus the shape mistakes they do not cover.

- **Missing cache on a hot or growing read.** Tell: the same file, query or subprocess runs on
  every call and its input only grows. Fix: an index or cursor with one owner, kept in memory.
- **Cache that hides bad design.** Tell: a cache in front of a full rescan, a TTL picked to dodge
  a staleness bug, two caches of one fact, a cache nobody invalidates or owns. Fix: make the
  read cheap at the source (incremental fold, an index), then delete the cache.
- **Fold or rescan per call.** Tell: each reader re-reads the whole log or tree. Fix: one owner
  folds from a cursor and publishes; readers read the result (#32).
- **Process per item.** Tell: a subprocess, shell chain or `--help` call per event, row or file.
  Fix: a function call inside one long-lived resident (#32).
- **Sleep-poll.** Tell: `while: check; sleep N`. Fix: wait on an event (stream, inotify, beacon).
- **Scalar that should be a list.** Tell: `primary_x` beside `extra_xs`, `x2`, a comma-joined
  string, or a second record made to hold the second value. Fix: one list field.
- **List that is always length one.** Tell: every caller does `[0]`, every writer appends once.
  Fix: a scalar, unless a real second value is planned and named.
- **Stringly-typed state.** Tell: status compared as free strings in many places, parsed out of
  messages, or keyed by `"a:b"` joins. Fix: one enum or table, parsed once at the edge.
- **Duplicate mechanism.** Tell: a second loader, queue, retry helper, config reader or
  formatter beside the canonical one, often with a fix the other lacks. Fix: keep the canonical
  one, port the fix into it, delete the copy.
- **Hardcoded limit or identity.** Tell: a literal count, timeout, path, host, user, seat or
  branch (#11). Fix: a setting with a named default, a catalog row, or discovery.
- **Dead flag or compat shim.** Tell: a setting no path reads, a flag with one value in use, an
  alias for a removed name, an `if old_format:` branch. Fix: delete it and its tests.
- **Wrong owner layer.** Tell: a CLI or UI computes what the resident already knows; a leaf
  re-validates what its caller validated. Fix: move it to the layer that owns the fact.
- **Unbounded growth.** Tell: a log, map or table that only gains entries. Fix: a bound, rotation
  or compaction, stated with its size at 10x.

## LLM slop: code and tests

- **Swallowing try/except.** Tell: a broad except that logs, passes or returns a default around
  code that cannot fail that way. Fix: catch the one error you handle, or let it raise.
- **Fallback chain.** Tell: try A, else B, else C, else a default; the caller never learns
  which ran or why A failed. Fix: one path, and a loud failure that names the cause.
- **Defensive checks for the impossible.** Tell: None and type checks on values a trusted
  caller or the type already guarantees. Fix: delete them; validate once at the boundary.
- **Narrating comments.** Tell: a comment that restates the next line, or tells the edit's
  history ("now we", "updated to", "previously", "fixed the bug where"). Fix: delete it, or
  say why the code is this way. A dated incident cited as the reason for a guard stays.
- **Verbose docstrings.** Tell: Args and Returns sections that repeat the signature; a
  paragraph on a three-line helper. Fix: one line on what it is for, or none.
- **Abstraction for one caller.** Tell: an interface, base class, factory or wrapper with one
  user and no named second. Fix: inline it.
- **Reinvented stdlib.** Tell: a hand-written retry, path join, JSON walk, date parse, or a
  dedupe loop where the language ships one. Fix: the stdlib or the repo's own helper.
- **Magic retries and sleeps.** Tell: `retry(3)`, `sleep(2)` with no stated failure they answer.
  Fix: name the failure and wait on its signal, or delete them.
- **Placeholders.** Tell: unfilled to-do markers, `pass`, `NotImplementedError`, stub returns, "for now" in a
  shipped path. Fix: build it or remove the path.
- **Inconsistent naming.** Tell: one thing called two names across files, or `data`, `result`,
  `info`, `helper`, `manager`, `utils` as names. Fix: one name, the domain word.
- **Leftovers.** Tell: commented-out code, debug prints, a flag pinned on, an unused import or
  parameter. Fix: delete.
- **Tests that test nothing.** Tell: the unit under test is mocked; the only assert is "no
  raise" or `is not None`; the test re-implements the code to compute the expected value;
  breaking the code leaves it green. Fix: assert the observable result; prove it goes red.
- **Copy-paste test blocks.** Tell: the same 15-line setup in many tests, drifting. Fix: one
  local helper or fixture.

## LLM slop: docs and prose

Rewrite with the ste-writing skill. The tells:

- Hedges and filler: "it is important to note", "generally", "may potentially", "in order to".
- Puffery: comprehensive, robust, seamless, powerful, leverage, ensure, delve, crucial.
- Triplets and rhythm: lists of three by habit; every bullet the same length and shape.
- Em-dash stacks: two or more dashes in one sentence, or one in most sentences.
- "Not X, but Y" contrast as the default sentence shape.
- Bold-lead bullets with emoji; headings for sections one paragraph long.
- A summary that restates the section above it; a closing line that sells.
- Claims that drift: counts, sizes and defaults written out in prose instead of pointing at
  the setting or the test that holds them. Check each one against the code.

References: https://github.com/agent-sh/deslop, https://github.com/fumiya-kume/claude-code,
https://github.com/rohitg00/pro-workflow, https://github.com/asyrafhussin/agent-skills,
https://github.com/khasky/awesome-agent-skills, https://en.wikipedia.org/wiki/Wikipedia:Signs_of_AI_writing
