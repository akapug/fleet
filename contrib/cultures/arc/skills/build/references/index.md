# build: the hooks and chat surfaces

Read this when you need what a hook does, how the stop-guard decides, or how a 1:1 ask reaches another seat. Moved verbatim from SKILL.md (CHANGELOG.md, Unreleased); SKILL.md keeps the steps and the hard rules.

## From SKILL.md: R/H index: Hooks (H)

- **Hooks (H):** the deterministic seam, read with `fleet hooks status` - the per-turn
  inject hook (reflex delivery + brief whisper), the tool-outcome recorder (fleetd's hook path, whose
  counters drive the counter/latch reflexes - the loop-guard analog), and the chat delivery lane
  (SessionStart join, tool-boundary deliver nudge, stop-guard). The stop-guard REFUSES a turn that
  ends with no armed beacon: a launched seat whose `fleet chat wait` is gone cannot be woken
  by anything, so arming the one-shot background wait is enforced, not advised (`fab scratch small|big|durable` is the same move for scratch
  placement - the substrate routes small/big/durable and reaps dead-session scratch, so no agent
  reasons about RAM vs disk).

## From SKILL.md: R/H index: Chat surfaces and 1:1 asks

- **Chat surfaces (the interaction grammar):** multi-agent phases run over `fleet chat` - the
  human-included fleet room (`fleet chat post|read`) carries the exchange; `fleet chat dm <seat>` is
  the true 1:1 lane; an addressed message reaches an idle seat through its armed beacon - handoffs
  never strand on a sleeping seat. A REPORT THAT NEEDS NO REPLY LEADS WITH `[FYI]`:
  an @-addressed row wakes the seat it names and re-sends its whole context, so LANDED, CONCUR,
  CLOSED, ACK, accepted and read-recorded rows cost that seat a turn to read and
  ack - typed `[FYI]` the same row still lands, is delivered at the reader's next tool call, and
  wakes nobody. Leave an ask, a deadline or an owner-bound row bare or declare `[ACT]`.
- **1:1 asks: native message first, chat row as the record.** A one-to-one ask to another
  seat goes by Claude Code's OWN cross-session `SendMessage` when that seat is live and on the SAME
  config home, with the chat row posted as the durable record - `fleet dm <seat> -- <text>` posts the
  row first and then says which path you got. The vendor's peer registry is per
  `CLAUDE_CONFIG_DIR`, not per machine, so
  cross-home or unknown means the chat row is the ONLY transport - say so, and never read a printed
  hint as a delivery. `fleet seat who <seat>` prints the target name `ListAgents` shows, and exits 0
  only when a native message from your session can reach it. Rooms stay for many-to-many.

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
- **Receipt-verify coordination.** An addressed `fleet chat` message wakes an idle recipient only through its armed beacon — a ONE-SHOT background `fleet chat wait` (`run_in_background: true`, no `--follow`, re-armed on every wake, never detached `&`/`/dev/null` or recorded by ID; Monitor `--follow` is for bursts only; `fleet seat boot-brief --rearm` shows the configured arm/expiry). A background `while`/`until` wait ends at `callbound.loop_max_s` (1800 s) unless its `sleep` declares longer (capped at `callbound.call_max_s`) or it uses a persistent Monitor. Check delivery, not vibes; coordination FACTS are reads (`fleet chat seats` / `fleet chat claims`), never assumptions.
