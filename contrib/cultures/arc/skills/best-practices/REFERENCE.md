# best-practices — reference: incidents, owner canon, long form

Open this when a SKILL.md rule's wording is ambiguous, when you need the
measured evidence behind a heuristic, or when writing a capture that cites one.
The rules live in SKILL.md; this file is their provenance.

Other viable names for the skill: `bedrock`, `keel`, `principal-engineer-spirit`.

## Decision Contract — the recoverable-action canon

For any RECOVERABLE action (durable state, rollback path, respawn-proven),
idle-awaiting-owner costs the same as broken-awaiting-owner — owner attention
on return — but TRYING has upside: some chance of being done instead of
inactive. Attempt with the rollback prepared; park only what a failure would
make irrecoverable. Bug class: `recoverable-parked-for-owner`.

## Heuristic provenance

### #16 — walk the nouns through time

Stale-claim x read-but-unresolved x deadline-less x dead-beacon are all
lifecycle-walk misses. Features designed as verbs on the primary case ship
holes that are just the same object LATER in its own life. The smallest
correct diff is the one at the right layer, not necessarily the nearest line.
Bug class: `verb-designed-noun-lifecycle-holed`.

### #18 — premise before proposal

Two strong models can converge efficiently on a fix aimed at a subsystem
production never touches; cross-family refutation (#14) satisfies author!=eyes
and STILL misses this, because frame-blindness is a property of the shared
FRAME, not the shared family. The refuter's first obligation is the premise.
Bug class: `converged-design-on-unverified-premise`.

### #19 — sequence by leverage and reversibility

Build the ideal DEPENDENCY GRAPH over ALL known work (not just the current
ask) and do what UNBLOCKS or CHANGES the most still-undone tasks first —
global topological impact, not greedy-local "what's next on the list" (a
change that reshapes 5 pending tasks comes before a self-contained one, even
if the self-contained one was mentioned first). Friction is in the graph: a
tax cut (a fix that removes a step agents repeat by hand, a workaround or a
false refusal) ranks by payback days = build cost / tax removed per day, and
one that pays back within about 2 days goes ahead of new features. Exploit HOT
CONTEXT: finish what this context is already warm on before it goes cold —
re-grounding a dropped thread costs a full reload, so context is a prime
resource to spend, not refill. Cheapest premise/probe checks first (#18);
secure a verified base before the next layer (never stack on unverified
state); order irreversible / outward-facing steps LAST and behind a gate
(push, deploy, destructive ops, sends); batch the costly (deploy/CI/QC) at
milestones, stream cheap verified increments. Order sets WHEN, never WHETHER:
small / polish / finish work earns its slot in the graph — it is sequenced
into its right moment, never dropped or written off as "cosmetic." Polish that
serves the goal is part of done, not an optional extra. Wrong order wastes
work (built on a bad premise) or strands it (irreversible-early); using order
as cover to skip the finish is a punt.

### #20 — seam coherence

When composing across projects or components, every seam must cohere THREE
ways at once: from component A's own invariants, from B's own invariants, AND
as the combined whole. A merge elegant holistically but breaking ONE
component's internal logic is a BAD seam — it rots, surprises, and blocks that
component's independent evolution (confederalism for architecture: local
coherence + federated coherence). Trace ownership to the REAL owner, not one
consumer's local note — a consumer's wire-in TIMING is not the primitive's
availability or ownership. Live: "OpenSession is code-analysis-Gate-B-gated"
read code-analysis's consumption-timing (its CONSUMERS-column schedule) as the
primitive's gate — but the spec belonged to one project, the adapter to
another, and the resolution line bound only the adapter. Sharpens #15 (trace
to owner) + #18 (premise before proposal).

GUARD/WATCHDOG corollary: for safety nets specifically, per-spec component
correctness guarantees NOTHING — the COMPOSITION is the unit of correctness.
N guards each with a clean conscience can jointly guarantee a blind spot
(for example: work-offer [unclaimed-only+role-exempt] x review-nag [debts-only]
x notify [unread-only] x escalate [deadline-only] leaves a read-but-unresolved
thread at an exempt seat sleeping forever). Adding/changing ANY guard,
exemption, or eligibility predicate REQUIRES re-deriving the coverage matrix
(obligation-types x guards; every cell covered/exempt-why/HOLE). Bug class:
`watchdogs-correct-composition-holed`.

### #21 — don't launder vacuity

A tool, proof, spec, or plan must either discharge its obligation honestly or
HAND THE UNMET PART BACK explicitly — never launder an open gap (a placeholder
proof, an unverified premise, a matched-buggy-oracle, a stubbed step) into a
false "PROVED" / "done." An unproved spec presented as a guarantee is vacuous,
not honest. Verify non-vacuity by READING the artifact — the generated output,
the actual diff, the cited evidence — not by trusting a green check or
confident framing. Bug class: `laundered-vacuity` (form substituting for a
discharged obligation). Sharpens #9 (documented is not done), #13
(evidence-in-artifact), #14 ("looks good" is not refutation).

### #22 — memory is the coordination read-path

Hot coordination state — who-is-free, what-is-claimed, the latest
signal/decision — lives in MEMORY (RAM/tmpfs `/dev/shm`, in-daemon, or
in-context) and is READ from there every turn. DISK is the append-only
DURABILITY / audit / replay log, written BEHIND from memory (async, post-hoc),
NEVER the thing an agent goes and READS to coordinate. If agents poll disk
every turn to learn current state, the log became the bus — invert it: serve
coordination from memory, demote disk to write-behind. Prior art: write-behind
cache, event-sourcing's in-memory read model, LMAX Disruptor, "the database is
not your message queue." Bug class: `disk-as-coordination-read-path` /
`log-as-bus`.

### #23 — attention budget

Every agent has a finite attention budget; any feature that injects,
delivers, alerts, or drains MUST be designed against all three legs at once:
(a) TIMING — what they need arrives WHEN they need it (contextual firing,
escalation on staleness); (b) RELEVANCE — NOTHING they don't need (audience by
capability-to-act: leadership-only cred state, level-state collapses to
latest, budgets/caps on every injection surface — per-toolcall, per-turn,
drain, alert); (c) AVAILABILITY — everything they MIGHT need stays REACHABLE
on demand (withholding never removes access: digests carry reach-deeper
pointers, the durable log stays queryable). Violating one leg to serve another
is the bug: firehose serves (c) by destroying (b); over-withholding serves (b)
by destroying (c). Design/review question for ANY a2a change: "whose attention
does this spend, on what, and could they have pulled it instead?" Unifies:
whisper budgets, contextual-firing canon, alert audience routing, drain
digests, verdict embargo. Bug class: `attention-budget-unmanaged`.

### #24 — human-surface parity

Owner-facing surfaces (viewers, TUI/web chat, settings editors, away controls)
easily fall out of tracking because agent-facing primitives get rows and
human surfaces don't; no agent feels their absence. CLI parity is the floor,
never the finish. Track human surfaces as first-class items on the board.
Bug class: `human-surface-never-rowed`.

### #25 — existence sweep

#18 guards the premise you build ON; this guards the thing you are about to
CREATE. Every verification reflex (#18 premise, verify-before-done, #15
trace-pipeline) fires AFTER the decision, to check that what you are doing
is true; NONE asks "should I be building this at all, or extending what's
there?" — so this class needs a trigger UPSTREAM of the decision, not another
downstream check (for example, speccing a from-scratch roster tab when an
existing view already renders seat activity and open tasks off the same data).
Bug classes: `built-new-when-extend-existed` / `prior-art-unswept`.

### #26 — never first contact

The LONG-RUNNING-SYSTEM sharpening of #25 and #18. Age flips the burden:
in a system with months of deliberate process-building, any apparent
first-encounter — a stray list, an unexplained provenance stamp, an unowned
surface, a hole that reads nobody-thought-of-this — is almost certainly the
RESIDUE of a prior deliberate process. Look up the prior process, its scope,
and what it intentionally skipped before re-deriving it by hand.

### #27 — law above the instance

The CAPTURE discipline that governs every other capture. This is
fix-propagates-to-class applied to LEARNING itself: #26 exists because one
stranded-tasks incident was pushed up to its law.

### #28 — simulate the hint

Often every fact the right strategy needs is already in context (upstream
version drift, recent updates, prior guidance) — what is missing is not a
fact but the QUESTION, because retrieval is keyed by the question being held
("how do I fix this" rather than "who keeps this aligned next month"). A hint
works by supplying the frame; once it exists every fact snaps to it. Composes
with #25 (existence sweep asks "should I build this at all"); this asks
"should I build it HERE, and who pays to keep it working".

### #29 — price every agent-loop change

Most agent token spend can go to cached re-reads on wakes that needed no act.
One model request re-sends the whole context since compaction (a cache hit
plus the new tail and output). Requests come from turn openers (owner messages
and WAKES), tool-result rounds (independent calls batch into one), and
stop-hook blocks (pure overhead). Measure before and after, per seat-hour and
by request source.

### #30 — routing is not progress

A priority item can sit hours behind a seat whose own guards block its writer
or that hits its rate-limit wall shortly after dispatch. The finder need not
build it, but the finder owns that it gets built.

### #32 — cost scales with work, not with time or items

Per-event shell chains, polling clients that fork subshells, and readers that
refold an entire ledger per tick can each be correct alone while the sum pins
a shared machine. The structural cure is one hook command per event with an
in-process dispatcher, one incremental fold owner, and push streams for waits.

## When to use, in full

Use before consequential choices or reviews: schemas, wires, replay and logs; identity, persistence, restore, handoff, tenancy, auth and capabilities; adapters, plugins, dispatch, FFI, builds, dependencies, forks and primitives. Include every recurring path (hooks, watchers, timers, daemons, folds, projections, waits) and any new or changed read over growing input (corpus, ledger, transcripts, logs, index, history). Skip cosmetic, mechanical and prose changes unless they affect behavior or trust.

## Audit Shape

```
Decision: <A vs B vs C>
Heuristics: <which of #1-34 matter most>
Cheapest probe: <command/source/doc check and result>
Winner: <path>
Why: <failure class avoided + invariant preserved>
proposed_fix: <specific implementation shape>
Confidence: <0-100% if evidence is incomplete>
```

For substrate-floor commits or land proposals, add the feasibility evidence below.

## Feasibility-evidence block (long form)

```
Feasibility-evidence:
  probe: <command or source/doc read>
  exit: <code or n/a> - <one-line result>
  precedent: <file:line / URL / NONE FOUND>
  refuter: <family + verdict, if required>
```
