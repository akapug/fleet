# exitwalk first run

stop_quiet trigger completed for the tracked issue shape, prose "run it again" exits now walked by landing the
refusal's own `set_state` effects and re-asking the same call). One line per refusing rule of rules/files.txt:

```
actions                  NO-EXIT-NAMED     no backtick exit in refusal text
credential_read          UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
fable_spawn              UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
file_write               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
force_push               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
gen3_fence               UNTRIGGERABLE     no trigger in rules/exitwalk/triggers.json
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
