# build: the hooks and chat surfaces

Read this when you need what a hook does, how the stop-guard decides, or how a 1:1 ask reaches another seat. Moved verbatim from SKILL.md (CHANGELOG.md, Unreleased); SKILL.md keeps the steps and the hard rules.

## From SKILL.md: R/H index: Hooks (H)

- **Hooks (H):** the deterministic seam, read with `fleet hooks status` - the per-turn
  inject hook (reflex delivery + brief whisper), the tool-outcome recorder (fleetd's hook path, whose
  counters drive the counter/latch reflexes - the loop-guard analog), and the chat delivery lane
  (SessionStart join, tool-boundary deliver nudge, stop-guard). The stop-guard REFUSES a turn that
  would leave unread rows or a dead wait behind: enforced, not advised (`fab scratch small|big|durable` is the same move for scratch
  placement - the substrate routes small/big/durable and reaps dead-session scratch, so no agent
  reasons about RAM vs disk).

## From SKILL.md: R/H index: Chat surfaces and 1:1 asks

- **Chat surfaces (the interaction grammar):** multi-agent phases run over `fleet chat` - the
  human-included fleet room (`fleet chat post|read`) carries the exchange; `fleet chat dm <seat>` is
  the true 1:1 lane; an addressed message wakes an idle seat - handoffs
  never strand on a sleeping seat. A REPORT THAT NEEDS NO REPLY LEADS WITH `[FYI]`:
  an @-addressed row wakes the seat it names and re-sends its whole context, so LANDED, CONCUR,
  CLOSED, ACK, accepted and read-recorded rows cost that seat a turn to read and
  ack - typed `[FYI]` the same row still lands, is delivered at the reader's next tool call, and
  wakes nobody. Leave an ask, a deadline or an owner-bound row bare or declare `[ACT]`.
- **A 1:1 ask goes by `fleet dm`:** `fleet dm <seat> -- <text>` stores the row and wakes the seat.
  Send it once. Rooms stay for many-to-many.
- **A Claude Code agent's `SendMessage` to a Fleet agent it does not know is carried by Fleet too:**
  send once, and do not work out whether it arrived. `fleet seat who <seat>` prints the target name
  `ListAgents` shows.

## From SKILL.md: Reload triggers (automation beats hoping)

Reload `/build` before a large/new task:
- on plan-mode approval (ExitPlanMode) — the plan is about to become implementation;
- on a fresh seat the SessionStart join + per-turn inject already carry the digest — reload the full
  skill when the first non-trivial slice starts, not before.

## Reflexes, skills and receipts

- **Reflexes (R):** `fleet reflex list` - the always-on (signal -> steer) layer, delivered per-turn
  by `fleet inject` through the wired harness hooks; the every-turn pack is the compressed digest of
  this skill.
- **Skills (S):** `/refine` (converge the shape), `/learn` (evolve the fleet physics);
  deep skills `best-practices`, `ground-truth-cross-reference-loop` (ground a claim across all sources, flag red
  herrings, ask another family), `reviewer-implements-own-findings`.
- **Receipt-verify coordination.** An addressed `fleet chat` message wakes an idle Claude Code agent by itself; another program waits as `fleet seat boot-brief` says. A background `while`/`until` wait ends at 1800 s unless its `sleep` declares longer (capped at 86400 s) or it uses a persistent Monitor. Check delivery, not vibes; coordination FACTS are reads (`fleet chat seats` / `fleet chat claims`), never assumptions.
