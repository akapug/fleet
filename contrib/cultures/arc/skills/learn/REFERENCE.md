# learn — reference: rationale, route cells and worked example

Open this when a SKILL.md law needs its rationale or a concrete capture example.
The laws live in SKILL.md.

## Why fleet's store only

Fleet owns its own operational rules; never write fleet lessons into another
project's files or reach across projects for another tool's storage verbs.

## Why each capture law matters

- **One pipe-delimited string, not separate args:** a malformed capture
  swallows the statement into the id.
- **Law 1, verbatim source:** compressions can invert the original meaning.
- **Law 2, symptom keywords:** diagnosis-keyed entries stay invisible when an
  agent only sees the symptom.
- **Law 4, few/short/rare keys:** more keywords buy one entry's recall with
  every other agent's precision; broad single-word keys fire noise.

## Resolve-first — the duplicate cost

Duplicates are worse than misses: they split the DF weight of shared keywords,
so BOTH entries rank lower than either alone, and future updates land on one
while the other rots stale. Fleet prints a near-duplicate warning on add so
you can revise the existing entry instead of minting a sibling.

## Don't canonize your own bugs

Rules are for truths you cannot change; a store entry teaching agents to route
around a 3-line bug in your own CLI canonizes the bug. Open a fix lane and
put the friction tax on it (steps spent routing around the bug x times per
day) so the fix ranks by payback days.

## Route cells and reflexes (long form of law 4)

Measurable moments and how to bind to them:

- A fleet/fab verb or flag, or an Agent spawn: add a ROUTE cell,
  `fleet store keywords <id> --add route:act.fleet.<verb>[.<sub>|.<flag>]` (or
  `route:act.fab.<verb>`, or `route:act.spawn`), or write an act reflex,
  `fleet reflex add <id> | <steer> --signal act --verb "<verb> [--flag]"`.
  argv-guard then says the rule once per context when the agent runs that
  verb, and never refuses. Resolve-test with
  `fleet store resolve --act '<the command>'`.
- A notice kind: `route:arrival.<kind>`.
- A counter or state: `fleet reflex add <id> | <steer> --signal S`.
- A shell command that is not a fleet verb: a hook or a guard — a `--pattern`
  reflex reads PROMPT text only, so it never sees a command the agent runs.

The store keeps only the class. A heuristic's keyword list is not a trigger:
it is keywords.

## Law zero — a worked example

Bind the stimulus, frame and act cells together and verify with `--fires` and
`--quiet`:

```
fleet store add premise "pre-push-budget-teaches-selection | <statement> \
  | trunk red, red on main, main is red, route:act.edit.src/land/**, \
  route:act.edit.src/guard/** | landing" --source "<owner's words>" \
  --fires "main is RED: 2 test(s) failed on main" \
  --fires "main is red on test_checkout again, how do we prevent this next time" \
  --fires '{"tool_name": "Edit", "tool_input": {"file_path": "/work/app/src/land/gate.rs"}}' \
  --quiet "LANDED fresh remote main matched" \
  --quiet "red team review of the auth label"
```

STIMULUS = the alarm (`trunk red`); FRAME = `main is red`; ACT = the land and
guard paths a new-gate edit touches. Note that `route:act.edit.<glob>` matches
trailing path segments, so use `route:act.edit.src/guard/**` rather than a bare
directory name.
