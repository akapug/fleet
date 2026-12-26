# fix: the opening move in full

Read this when the failure is live and its cause is unknown, when a chat, wake or handoff symptom looks new, or before a costly live cycle. SKILL.md keeps the three steps.

**For a LIVE FAILURE whose cause is unknown: the first goal is FULL ILLUMINATION, beside any relief that restores normal work (recorded with its undo, never called the fix): a complete, cited map of EVERY mechanism that could produce the symptom — never the first plausible one. Acting (fix / disarm / commit-a-hypothesis) on a FRAGMENT is the anti-pattern `partial-finding-then-act` — and a symptom that recurs AFTER your disarm is a second mechanism you never enumerated. When the surface is broad, commission the illumination as a background subagent so it arrives as ONE map instead of fragmenting across turns. THEN act once, correctly.** A reshape of known shape is not a diagnosis. Read the cone and cut.

1. **OBSERVE the real symptom.** Reproduce it / read the actual error / parse the real log or live
   state. Quote the evidence. You cannot fix what you haven't seen fail.
2. **READ THE HISTORY.** `git log --oneline -- <touched file>`, `git blame` the suspect lines, and
   `git log -S "<symbol>"` / grep planning commits + the durable comms log for the feature
   (`fleet chat` / `fleet store events`). For ANY
   "changed / regressed / used to work" question this is the FASTEST answer and you do it FIRST — not
   after hours of grepping current code. Also: `git reflog`, `git stash list`, `git fsck --unreachable`
   for work that may be unmerged/squashed-away.
   - **a2a-comms symptom → REGRESSED-until-proven-novel**: an a2a bug OR
     optimization is presumed previously-solved until the history proves otherwise — so this step,
     BEFORE step 3's hypothesis, is mandatory and has three named sources: (1) sweep the repo
     history — `git log --all --grep=<capability>` — for the prior fix lineage;
     (2) search the fleet store (`fleet store resolve`) for the owner's advice + design
     docs on the capability; (3) DEPLOY-TIER
     check — a landed-but-not-live fix reads IDENTICAL to a regression (a BINARY fix on `main` whose
     daemon never swapped is not live; the "what stopped FIRING?" question applied to the deploy
     path). The answer is usually already in the log/corpus; skipping this re-invents a running
     capability. Class: `reinvented-running-capability` / `landed-sha-not-running-exe`.
3. **STATE ONE HYPOTHESIS** out loud: "X is broken because Y; if so, Z will be true." Prove or kill Y
   with the CHEAPEST DISCRIMINATING PROBE first — web/prior-art, a deterministic in-test repro, a cheap
   read — *before* you burn an expensive live cycle (fire / reseed / restart / redeploy). A live cycle
   tests one config, costs real resources, and its snapshots can LIE (a `cp` of a mid-write store reads
   all-None; a torn binary "succeeds" then fails to fetch) — so it churns iterations a deterministic
   probe would have settled in one (a standalone build before a live reboot catches a
   broken artifact fetch before the reboot aborts). No edit before a named hypothesis.

If you have not done all three, you are guessing. Stop and do them.

**Backfill the already-affected (a fix is reactive by definition).** The bug already ran — it
corrupted state, sent wrong messages, or left someone un-served, and fixing the code does NOT un-do
that. After the root-cause fix, remediate the instances the bug already hit (not just prevent
recurrence): reversible/contained state → fix it now unprompted; destructive/outward (re-send comms,
re-notify humans, rewrite shared state) → propose it with the fix (the same ask-list gate). It
doubles as a live QA on real already-broken state.
