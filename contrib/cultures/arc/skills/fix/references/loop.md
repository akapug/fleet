# fix: the loop in full

Read this when a step of the loop is unclear, or you want the incident behind it. SKILL.md keeps the short form; the step numbers match.

1. **PRESUME the failure is NOT new — name its bug CLASS** (#10). A failed PROCESS (a bug, a dropped
   wire, a skipped step, a punt) is presumed a RECURRENCE: SEARCH the corpus for its class FIRST — the
   `bug_class` handles, the lexicon + premise/punt ledger, `git log -S`, memory — because treating a
   known class as novel re-pays its whole cost AND skips the guard that already exists for it. Most "regressions" are a *firing trigger gone
   silent* (a hook un-enabled, a cache stale, a matcher that didn't track a rename, a reflex not
   re-injected) — ask "what stopped FIRING?", not only "what's wrong with this line." Fix the class.
2. **Trace to the OWNER layer** (#15). Follow data/control from entrypoint to the source of truth; fix
   the owner, not the last renderer/adapter/error-site (those reappear elsewhere).
3. **ONE hypothesis per attempt** (#17). A failed hypothesis PIVOTS to a new cause category — never
   re-tune the same idea (N regex tweaks of one guess is the tell).
   **Final shape, not smallest diff** (`/build`): cut straight to the finished shape and name what the fix deletes.
4. **VERIFY against the REAL symptom** (verify-the-verifier). When the thing verified is a
   GUARD/HOOK, scrub its kill-switch env first — a CLEAN shell, e.g.
   `env -i PATH="$PATH" HOME="$HOME" bash -c '<probe>'` (NOT `env -u FLEET_STOP_GUARD_*`:
   `-u` takes literal names, the glob expands against files — a literal copy unsets nothing):
   a leaked guard-disable var in your pane turns the probe into 0==0 — both sides off, a
   false PASS (env-leak class). Run it; confirm with a SECOND method that
   the *actual reported behavior* goes broken→working on the real, non-empty input. Quote the evidence.
   "compiles / green / launched / sent / it should now" is NOT verified. If your test passed suspiciously
   fast, suspect the TEST (a unit "PASS" that was really a 0-matched filter).
5. **Prove the cure; keep a test only for what would hurt.** Show red before green by Fab job number
   (`fab test --patch FILE` runs a test that stays out of the tree). Commit a test (extending an existing
   one first) only for money, logins, secrets, lost data, refusals, reverts, releases, or a fault that
   reached people — every committed test is read and paid for on every later change.
   If you shipped a new canonical mechanism, RETIRE the old one in the SAME change (#18 supersede-cleanly)
   — no confusable dual-path left for someone to reach. A LIVE failure (dead seat, stalled daemon) gets a
   self-healing loop instead of a test: a scheduled probe applies the remedy you just ran by hand,
   re-probes, and pages the owner once when it does not hold.
6. **Challenge what the fix breaks or misses before claiming "done"** (#14). Where a row carries a REVIEW FIX MODE, the
   reader follows it for a mechanical cure (`/reviewer-implements-own-findings`). A clean source read is not a claim that
   tests ran or that the live symptom healed.
   Keep the repair capability: observed symptom, root cause, history, discriminating probe and regression evidence. Reuse
   evidence already collected for the task rather than repeating an intake or census. A capability pointer is neither
   permission nor an automatic skill invocation, delegation, timer or wake. Follow the current project's review and landing
   policy.
