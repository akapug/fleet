# Best practices by decision

Use the same numbers as SKILL.md, which lists the names; the full rules are here.

## NNUTS: What already does this job?

### #26 NEVER FIRST CONTACT unless the owner says it is.

In a long-running
system an apparent first-encounter is almost certainly residue of a prior
deliberate process: default posture is ARCHAEOLOGY — find the prior
process, its scope, and what it skipped, BEFORE designing; the owner is
the sole authority who can declare genuine first contact. A provenance
stamp you did not chase is prior art you are about to re-derive.

### #25 EXISTENCE SWEEP before net-new — the dual of #18.

Before speccing /
dispatching / building ANYTHING net-new — ESPECIALLY on an owner feature
request — sweep what exists (grep the
surfaces, read the siblings, check recent lands + the task list), then
decide build/extend/move/refactor/consolidate with an explicit "prior-art: X@file:line ->
decision because…" line. Make it a gate-artifact: a net-new build-spec or
dispatch carries a prior-art-scan field; the integrator rejects one that
lacks it. Bug classes: `built-new-when-extend-existed`, `prior-art-unswept`.

### #4 Battle-tested primitives beat fresh invention; fork-extend when almost-fit.

Search for the existing primitive first; extend it cleanly
rather than layering a brittle workaround beside it.

### #15 Trace the pipeline before editing the leaf.

Follow the path from
entrypoint to source of truth; fix the owner layer, not the last renderer
that exposed the bug.

## TYPIF: How can the constraint do the work?

### #10 Name the bug class.

Fix the class, not only the instance; if only the
instance is in scope, make the class boundary explicit in the handoff.

### #27 LAW ABOVE THE INSTANCE.

When an incident yields a lesson, capture the
LAW one level above it, with the instance as evidence — an instance-capture
fires only on its own recurrence; the law fires on the whole class. Test:
would a future agent facing a DIFFERENT instance of the same law still be
caught?

### #2 Canonical representation beats ad hoc translation.

One stable value /
event / identity / wire contract over repeated parse-serialize hops.

### #8 Layer-add cost should be uniform.

Prefer declarative, pack-shaped,
cap-gated, replay-safe additions; substrate code only when the primitive
cannot live safely at a higher layer.

### #11 No hardcodes — a setting needs somebody who would set it; else a named constant beside the code that uses it, with its reason.

One of the top rules, for builders AND planners. Keep identity (ids,
paths, users, tenants, hosts, branches, role routing), owner policy,
vendors (GitHub or not), and real user/team choices (guards, rights,
logins, money, publishing, knobs operators actually tune) as live
settings (a key in the release's catalog, with a local override over the
shipped default), a catalog row, or discovery — never an unlabeled
literal. Internal implementation thresholds, retry/buffer numbers, and
one-off bounds nobody would set stay named constants beside the code
that uses them, with a comment stating their reason; related tunables
hang on one key rather than multiplying catalog rows. Bug class:
`hardcode-is-eventual-failure` (and its dual, setting bloat). A setting
presumes the rule earns its place: a gate, quota or required count with
no named harm and no owner ask is deleted, never made configurable.

## 0NSST: the 0ns Standard

Aim for zero: name today's number and the floor. How could the biggest part cost nothing: not run, run once, known, run behind? Dream in the question, measure the answer.

## ABU: What limits throughput?

### #1 Count the layers. Count again.

Name every serialization hop, trust
boundary, state owner, independently-failing layer; hidden N-hop composition
needs a simpler representation or clearer bridge.

### #3 Specialized bridges beat generic dispatch on hot paths.

Bind the
contract once, cache by contract/version/hash; generic JSON/shell dispatch
is fallback, not default.

### #19 Sequence by leverage and reversibility — order is a decision.

Build the
dependency graph over ALL known work; do what unblocks/changes the most
first. Friction cuts rank by payback days (build cost / tax per day); ~2
days pays back goes ahead of features. Finish what this context is warm on
(re-grounding costs a full reload). Cheapest premise/probe checks first;
never stack on unverified state; irreversible/outward-facing steps LAST,
behind a gate; batch costly deploy/CI at milestones. Order sets WHEN, never
WHETHER — small/polish work is sequenced, never dropped as "cosmetic".

### #22 Memory is the coordination read-path; disk is a write-behind log.

Hot
coordination state lives in memory (RAM/tmpfs/in-daemon/in-context) and is
read from there; disk is the append-only durability log, written behind,
NEVER the thing an agent goes and READS to coordinate. If agents read disk rows every turn,
the log became the bus — invert it. Bug class: `disk-as-coordination-read-path`.

### #32 COST SCALES WITH WORK, NOT WITH TIME OR ITEMS.

A recurring path, or a
read path whose input grows, costs in proportion to what changed, never to
clock ticks, item count times process starts, or the size of what it
reads; a full rescan per query is the bug. Build it this way the first
time: cached, indexed or incremental from a cursor; per-item or per-event
work is a function call inside one long-lived resident, never a process
(no shell chain per hook event, no `--help` subprocess per call); every
fold has one owner, runs incrementally from a cursor and publishes in
memory, so readers never refold it; every wait is an event (push stream,
inotify, beacon), never a sleep-poll that forks between checks. State the
cost at rest, at today's size and at 10x (processes per second, cores,
bytes read per query) in the spec and the review, with how it is
measured; no number means not reviewed. A resident with a latency bar
states its concurrency model: what else shares its interpreter or lock,
how many cores it can use, and the bar path's p99 measured while the
heaviest co-tenant runs.
Each piece can be correct alone while the sum pins the box.

## BNW: What restores normal work safely?

### #7 Failure paths are first-class.

Errors name which layer failed and why;
catch-all/ignored/conflated errors destroy diagnosis.

### #9 Gaps are action triggers, not exits.

A named limitation needs a
successor action (fix now, create a task, or request a huddle when no path
is known); "documented honestly" is not done.

### #17 One hypothesis per fix attempt.

Test one cause category per patch; a
failed category pivots or reframes, never re-tunes.

### #14 Cross-family refutation ≠ same-family refinement.

Prefer a refuter
from a different model family hunting the substrate rule the proposal
violates; "looks good" is not refutation.
When the read happens, and what authorizes a land, is the land rule in `/build` (Fleet).
Model-family diversity is preferred, not required.

## DMV: Whose time does this cost?

### #23 ATTENTION BUDGET — the supra-principle for every a2a-comms feature.

Design against all three legs at once: (a) TIMING — what they need arrives
when they need it; (b) RELEVANCE — nothing they don't need (audience by
capability-to-act, budgets on every injection surface); (c) AVAILABILITY —
everything they might need stays reachable on demand (withholding never
removes access). Violating one leg to serve another is the bug. Ask of any
a2a change: whose attention does this spend, on what, could they have
pulled it? Bug class: `attention-budget-unmanaged`.

### #29 PRICE EVERY AGENT-LOOP CHANGE IN MODEL REQUESTS x CONTEXT.

One request
re-sends the whole context since compaction. For any wake, notice,
injection, guard, refusal, review route or delegation ask: how many
requests does it add, at whose context size? Wake only for ACT; hold FYI
for the next tool boundary; warn inside work already happening; run
multi-step reads in a subagent's small context; lead every alarm with who
it wakes and why. The fidelity contract is never traded: ACT wakes within
~1 min, owner/deadline/failure rows never suppressed, the unclassifiable is
ACT, nothing dropped. Measure per seat-hour before and after. Bug class:
`wake-spent-on-no-act`.

### #31 FEWEST WAITS.

Price every act by the waits it costs: model loads,
builds, test runs, review rounds, reboots. Ask whether a person would put
up with this delay, or would batch the independent efforts into the fewest
waits. Batch every independent fix or lever into one build and one best
run, and expect to debug several failures together. Keep attribution cheap:
runtime switches (a bisect then costs a restart, not a rebuild),
minute-scale checks on each part before the long wait, and leave-one-out
on the best result. Serialize only when one step's result changes the
next.

## WWS: What would we have to do twice?

### #33 PLAN BACKWARD FROM THE DONE-STATE.

Any multi-step plan (a migration,
launch, refactor, reorganization, research program) starts from the
done-state, written first in the owner's words as observable facts, and
walks back to today; never plan forward from the work already in flight.
For each step, sweep what already exists and default to copying or
extending it (#25, #4). Price every "later" by the rework it causes: work
built in the old shape before a reorganization moves twice, so the
shape-fixing step goes first, with only in-flight work drained ahead of it
and any irreversible step still behind the gate #19 owes it. Present the
whole plan unasked. When the owner's hunch beats your plan, re-derive all of it that
turn.

### #16 Architecture preflight before code — walk the NOUNS through TIME.

Name
state owner, extension point, invariant, fallback, existing primitive;
then lifecycle-walk every touched object (lane/record/claim/obligation/
session/alert) through its FULL life including stuck/terminal states, and
state the feature's behavior at each stage. Verb-designed features ship
holes that are the same object later in its life. Bug class:
`verb-designed-noun-lifecycle-holed`.

### #30 ROUTING IS NOT PROGRESS: THE ROUTER OWNS THE FIRST COMMIT.

Before
routing priority work, check the builder can FINISH it (credit/usage
window vs build length, writer able to work the lane). Watch for the first
commit; none in ~30 min means re-route or build with your own delegate. A
build handed to land runs the tree-wide pre-gate audits, not only focused
suites.

### #34 Every mechanism is reachable from the running configuration.

A
module, function, verb, setting, event type, rung or page that nothing the
live configuration starts can reach is not a feature; it is drift. Work is
done when the census shows what it added reached from a root, with the
root named. A port or proof that only its own test reaches is deleted, or
moved beside its proof, never shipped. A land never raises the
unreachable count. Bug class: `unreachable-mechanism-is-drift`.

The class: ported-but-never-wired code and one-time proofs pile up across
refactors because each looks finished where it stands. A reachability census
starts from the live roots (route tables, shipped binaries, settings, shipped
docs) and flags every module that no root reaches, with why (no root, only
tests, or gated off). Keep the unreachable baseline strictly shrinking, and
declare any dynamic root explicitly rather than leaving it to prose.

### #24 HUMAN-SURFACE PARITY.

A human-facing feature without a TUI/GUI the
owner has seen and used is NOT DONE; CLI parity is the floor, never the
finish. Spec/review question: "what is the owner's surface, and when does
the owner test it?" Track owner surfaces as first-class rows. Bug class:
`human-surface-never-rowed`.

## JP: What evidence could overturn this decision?

### #18 Premise before proposal.

Confirm the indicted path/data/assumption is
actually populated, on the production path, exercised by the real workload
before refuting or building on it — two strong models can converge on a fix
for a subsystem production never touches (frame-blindness is a property of
the shared frame; #14 does not catch it). Bug class:
`converged-design-on-unverified-premise`.

### #28 SIMULATE THE HINT — the owner is not always there to supply the question.

Retrieval is keyed by the question being held; the facts are
usually already in context in the wrong register. Before choosing, write
the three questions the owner would ask and answer them from context:
HORIZON (what does the next upgrade/reboot/crash/release do to this?),
OWNERSHIP (who keeps this seam aligned, at what cadence, does it happen
today — measure the drift), WHO-CARES (does the other party want this at
all?). And when a STRONG DEFAULT fires, run its stated preconditions first —
a rule's headline is not its scope.

### #12 Cheapest probe before expensive fire.

Before a substrate-floor commit
or costly build/deploy, run the fastest probe that could disprove the
design. `/build` "Toy first, then live at once" (Fleet) says how long, what a toy
is never asked, and which toys there are.

### #13 Feasibility evidence is part of the artifact.

Substrate-floor commits,
design records, or coordination proposals carry the probe, its
exit/result, and precedent or an explicit "none found" plus refuter
verdict.

### #5 Replay and determinism are invariants.

Host time, random ordering,
nondeterministic maps, implicit env state, schema drift enter deterministic
logs only as explicit inputs.

### #6 Capability checks happen at every boundary.

Never rely on "the caller
already checked."

### #20 Seam coherence — validate from each side AND the whole.

A composed seam
must cohere from component A's invariants, B's invariants, AND the whole;
elegance holistically but broken locally is a bad seam. Trace ownership to
the REAL owner, not one consumer's timing. GUARD/WATCHDOG corollary: for
safety nets the COMPOSITION is the unit of correctness — N individually
correct guards can jointly guarantee a blind spot; adding/changing ANY
guard, exemption, or eligibility predicate requires re-deriving the
coverage matrix (obligation-types x guards). Bug classes:
`seam-read-from-one-side`, `watchdogs-correct-composition-holed`.

### #21 Don't launder vacuity.

A tool/proof/spec/plan discharges its
obligation honestly or hands the unmet part back explicitly — never
launder an open gap into a false "done". Verify non-vacuity by READING the
artifact (the term, the diff, the evidence), not trusting a green check.
Bug class: `laundered-vacuity`.
- ABU holds for dates too: a due is a guess until given-vs-taken is recorded (`due_truth` on the row's close or land), a late one names its cause, and the next date starts from the owner's median taken, not the last guess.
