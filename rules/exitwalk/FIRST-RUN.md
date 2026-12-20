# exitwalk first run

stop_quiet trigger completed for the tracked issue shape, prose "run it again" exits now walked by landing the
refusal's own `set_state` effects and re-asking the same call). One line per refusing rule of rules/files.txt:

```
actions                  NO-EXIT-NAMED     no backtick exit in refusal text
credential_read          UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
fable_spawn              UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
file_write               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
force_push               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
legacy_fence             UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
hub_cost                 UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
hub_load_guard           UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
image_read               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
max_command_chars        NO-EXIT-NAMED     no backtick exit in refusal text
memory_stamp             UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
owner_door               OTHER-COMMAND     fleet chat post --room owner=OTHER-COMMAND
pane_typing              UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
pkill_pattern            UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
plan_pace                UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
public_push              UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
seat_attribution         UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
shared_checkout          UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
sidechain_beacon         OTHER-COMMAND     cat >=OTHER-COMMAND
spawn_wip                UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
stash_lane               OTHER-COMMAND     git stash pop=OTHER-COMMAND; stash@{N}=UNCLASSIFIED; git stash apply 'stash^{/uniquetag}'=OTHER-COMMAND; git stash apply <sha>=OTHER-COMMAND; git stash push -m <tag>=OTHER-COMMAND
stop_clean               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
stop_midland             NO-EXIT-NAMED     no backtick exit in refusal text
stop_quiet               EXIT-WORKS        (the same call, again)=EXIT-WORKS (the same call passes once the refusal's set_state effect lands)
subagent_cap             UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json

WALK OK: no dead exit among walked rules
```

## Dead exits found in the first run, with owners

The first run found exactly one:

- **rules/stop_quiet.ts** — the refusal ended "or pass `--force` to stop it anyway." Verdict
  EXIT-DEAD-SCHEMA: real at the rule layer (`forced()` read `tin.force` or a description word), dead at the
  first-hand: "TaskStop has no such field"). Owner surface: the sentence itself. **Cured**: the sentence went
  with lane/task14033-1216's stop_quiet rewrite (now on main — the refusal names only exits that exist: the
  lane commits and lands, or the same stop again inside the window). This lane proves the cure end to end:
  the trigger drives stop_quiet to refusal, the walker lands the refusal's `set_state` mark and re-asks the
  identical TaskStop — the rule abstains. EXIT-WORKS.

This run finds **zero** dead exits. The admissions.json row for stop_quiet came out when its owning lane
landed (the walker's two-direction admission check demands it).

## This slice's honest bound

18 of 25 refusing rule files are UNTRIGGERABLE in this slice: their refusals read host-computed facts
(shell.parse past one bare command, git.calls, pane tables, censuses, friction passes) that the walker's
fact table cannot yet fabricate faithfully. They are listed, never failed. 7 of 25 are walked to a verdict
(28%): 1 EXIT-WORKS (stop_quiet, the owner case), 2 OTHER-COMMAND (owner_door, stash_lane — exits that are
different commands, listed not failed), 1 OTHER-COMMAND (sidechain_beacon), 3 NO-EXIT-NAMED (actions,
max_command_chars, stop_midland — prose exits the token walker does not yet parse). The walker fabricates a
naive shell.parse for one bare whitespace-split command and applies `set_state` effects for repeat-call
exits; every other effect op and every computed fact stays the trigger author's fabrication. Next slice:
fact-recorded or ported shellread, then the Rust refused() prose surface and the server RefusalMeaning /
landremedy codes.

## Second run — the fact-fabrication slice

`node rules/exitwalk/walk.mjs` — same tree plus 19 new triggers in triggers.json: the first run's 18
UNTRIGGERABLE rules plus post_guard, a refusing rule that joined files.txt since. Every
refusing rule now reaches a verdict: **0 UNTRIGGERABLE, 0 EXIT-DEAD, WALK OK**. The named piece the first
run owed — host-computed facts fabricated per rule — is done: shell.parse/shell.read objects in the
ShellRead shape, git.*/pane.*/path.*/memory.*/pkill.*/hubcost.* facts taken field-for-field from
rules/host.d.ts and the Rust readers under rust/crates/fleetd-hooks/src/facts/, planpace.line/summary/
tree — over the fabricated reading. Each trigger
names the cheapest refuse path in its rule (e.g. public_push's always-refused `gh release delete`,
hub_cost's protected-root Grep, credential_read's `env` dump) rather than the deepest one.

```
actions                  NO-EXIT-NAMED     no backtick exit in refusal text
credential_read          NO-EXIT-NAMED     no backtick exit in refusal text
fable_spawn              OTHER-COMMAND     fleet settings set capacity.fable_lanes_allowed true --because <why>=OTHER-COMMAND; FABLE: <why this needs Fable and not Opus>=UNCLASSIFIED
file_write               OTHER-COMMAND     fleet away=OTHER-COMMAND; fleet away status=OTHER-COMMAND
force_push               NO-EXIT-NAMED     no backtick exit in refusal text
hub_cost                 OTHER-COMMAND     Grep=UNCLASSIFIED; rg=UNCLASSIFIED; path=UNCLASSIFIED; fab test --repo <checkout> -- rg -n PATTERN <dir>=OTHER-COMMAND
hub_load_guard           OTHER-COMMAND     tail -n 3 ~/.local/state/fleet/runaway-reaper/hub-load-ledger.tsv=OTHER-COMMAND
image_read               NO-EXIT-NAMED     no backtick exit in refusal text
legacy_fence             OTHER-COMMAND     systemctl start fab-release-follow.service=OTHER-COMMAND; fab release door deploy|hotfix|promote|rollback <sha>=OTHER-COMMAND; fab release door status=OTHER-COMMAND; fleetd tick release follow run --channel <channel> --timer=OTHER-COMMAND
max_command_chars        NO-EXIT-NAMED     no backtick exit in refusal text
memory_stamp             OTHER-COMMAND     fleet memory check=OTHER-COMMAND; check: <evidence>=UNCLASSIFIED
owner_door               OTHER-COMMAND     fleet chat post --room owner=OTHER-COMMAND
pane_typing              OTHER-COMMAND     fleet seat type <seat> --text "<line>"=OTHER-COMMAND
pkill_pattern            OTHER-COMMAND     pkill -f 'a||b'=OTHER-COMMAND; pkill -x NAME=OTHER-COMMAND
plan_pace                OTHER-COMMAND     fleet q planpace=OTHER-COMMAND
post_guard               NO-EXIT-NAMED     no backtick exit in refusal text
public_push              SOCIAL-EXIT       gh release delete=OTHER-COMMAND
seat_attribution         OTHER-COMMAND     Generated with [Devin](https://devin.ai) ...=UNCLASSIFIED; git commit --amend=OTHER-COMMAND
shared_checkout          OTHER-COMMAND     git stash=OTHER-COMMAND; fab work=OTHER-COMMAND
sidechain_beacon         OTHER-COMMAND     cat >=OTHER-COMMAND
spawn_wip                UNCLASSIFIED      PRIOR-ART: <sha:path:line or lane> | stopped: <why/where>=UNCLASSIFIED; PRIOR-ART: none-found <the sweep run>=UNCLASSIFIED; OWNER-CLEARED-NEW: <the owner's chat row or word id>=UNCLASSIFIED
stash_lane               OTHER-COMMAND     git stash pop=OTHER-COMMAND; stash@{N}=UNCLASSIFIED; git stash apply 'stash^{/uniquetag}'=OTHER-COMMAND; git stash apply <sha>=OTHER-COMMAND; git stash push -m <tag>=OTHER-COMMAND
stop_clean               OTHER-COMMAND     fleet store get hook:inbox=OTHER-COMMAND
stop_midland             NO-EXIT-NAMED     no backtick exit in refusal text
stop_quiet               EXIT-WORKS        (the same call, again)=EXIT-WORKS (the same call passes once the refusal's set_state effect lands)
subagent_cap             NO-EXIT-NAMED     no backtick exit in refusal text

WALK OK: no dead exit among walked rules
```

Verdict tally across the 26 walked rows: 1 EXIT-WORKS, 15 OTHER-COMMAND, 1 SOCIAL-EXIT, 8 NO-EXIT-NAMED,
1 UNCLASSIFIED (spawn_wip — its refusal names only format placeholders, `PRIOR-ART: <…>` /
`OWNER-CLEARED-NEW: <…>` template tokens no caller can type; seat_attribution carries one such placeholder
beside a real `git commit --amend` exit, so it reads OTHER-COMMAND). What remains untested is what the
taxonomy already says it is: exits that are other commands, asks of a person, or settings information —
listed, not failed. The slice's own bound, said once: a fabricated fact is only as faithful as its
author, and each trigger was verified by replaying the walker's fakeHost against the real judge() with
an empty missing-fact log; the deepest refuse paths (git remotes, censuses, ledger reads) were
deliberately not fabricated where a cheaper refuse proves the same exit surface.
