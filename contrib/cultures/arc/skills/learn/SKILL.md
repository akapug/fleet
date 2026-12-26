---
name: learn
description: Told from now on or make this a rule, or an owner correction or incident taught a lesson; store it to stick.
license: AGPL-3.0
metadata:
  author: akapug
  version: "2.9.0"
---

# /learn — durable capture into the fleet store

A lesson is DURABLE when a future agent meets it **before** repeating the mistake: a typed store entry, keywords in the
words of the symptom, and a replay that proves it fires. In prose, chat or a memory file it is parked. Write to FLEET's
store (`fleet store`), never to another project's artifacts.

**First move on any owner correction of a stated fact:** `fleet store miss --said "<your sentence>" --owner "<his words>"`;
it names why the fact missed and prints the next command.

## Before you capture

1. **Do we own the thing that misbehaved?** Then this is a FIX LANE, not a rule: open it, note its friction tax so it
   ranks by payback days, and store at most a class pointer until it lands. Never teach agents to route around our own bug.
2. **Resolve the lesson's own symptom phrases first.** On a hit, UPDATE that entry (sharpen it, `--source` the new
   incident), `supersede` it if replaced or `confirm` it if re-proven. Never mint a sibling: duplicates rank each other
   down. Only a true zero earns a new id. If the add notes an entry that already holds your keywords, read it and use
   `fleet store revise <id>`; `--force-new` only for a distinct one.
3. **A repeated owner correction** means a rule exists and fired late: move its trigger, never mint a sibling.
4. **Does it belong here?** Not if the repo already says it (code structure, git history) or only this conversation cares.
   What can be enforced (a refusing verb, a census gate, a test) becomes that guard, and the store keeps the class. A
   recurring LIVE failure gets the self-healing loop in `/fix` step 5; each RED fixed by hand becomes its next remedy.

## Law zero: place it BEFORE the decision

A rule keyed on words about the bad act fires too late (the owner's measure: 50-80% of rules fail this way). Before any
`store add`, `reflex add`, skill line or hook, walk back from the act (act <- composing it <- choosing the path <- framing
<- the event that started it). Each row becomes cells AND a replay case:

| Row | Write down | Cell | `--fires` case |
|---|---|---|---|
| STIMULUS | the alarm or notice that started it, verbatim | a 2-3 word phrase from it, or `route:arrival.<kind>` | the alarm line |
| FRAME | the words someone writes while deciding | a 2-3 word symptom phrase | that sentence |
| ACT | the files, verbs or spawn it touches | `route:act.edit.<glob>`, `route:act.cmd.<prog>.<sub>`, `route:act.fleet.<verb>`, `route:act.spawn` | the act as JSON |
| QUIET | ordinary traffic in the same transcript using the entry's words | none | `--quiet`, 2 is good practice |

Bind at the earliest row where the wrong branch is still avoidable and the signal is specific, no earlier: a trigger that
fires on everything is ignored. A worked example: REFERENCE.md.

## The capture

```
fleet store add premise "<kebab-id> | <STATEMENT> | <keywords,csv> | <domain>" \
  --source "<owner's VERBATIM words, or the incident ref>" --rationale "<what happened, measured>" \
  --fires "<the stimulus, verbatim>" --fires "<its frame>" --fires '<the act as JSON>' \
  --quiet "<ordinary line>" --quiet "<routine notice>"
```

One pipe-delimited string, not separate args. Types: `premise` (certain, conf 1.0: owner canon, proven facts), `prior`
(belief + confidence), `heuristic` (a move + trigger), `lexicon` (a term), `reference` (a pointer: field 3 is the URL,
keywords in field 4). The add replays every case and writes only when each `--fires` reaches it and each `--quiet` stays
silent. Good practice is 3 fires, 1 through an act or arrival route, and 2 quiets. A lesson true only for now (today, a
trial, an incident) is a NOTE: add `--until <UTC instant>`; `/note` says how to set the end.

1. **Verbatim source.** Your statement is a compression, and compressions invert. Keep the original attached.
2. **Symptom words, not diagnosis words**: what someone says BEFORE they know the answer ("pane died", "still waiting").
3. **The replay is the resolve-test.** On a refusal, fix the cells it names and run the same add. For an entry that
   exists: `fleet store resolve "<text>"` or `--act '<json>'`. An `act.edit` glob matches the path's TRAILING segments:
   `route:act.edit.fab/**` covers all under `fab/`, `route:act.edit.dispatches.py` that file anywhere, and a bare
   `route:act.edit.fab` only a path that ends in `/fab`.
4. **Few, short, rare keys; on a MISS, sharpen.** If the moment can be measured (a tool call, a verb, a notice, a state, a
   phase), bind to it, not to words: a route cell (`fleet store keywords <id> --add route:...`), an act or counter reflex,
   or a hook for a shell command that is not fleet's (a `--pattern` reflex reads PROMPT text only). Else 3-6 phrases of 2-3
   words; a single word only when rare. On a miss swap a brittle phrase for a shorter, rarer one or add ONE, then replay.
   If only common words would catch it, use a route cell and drop the words it replaces. No lint refuses a bad cell: the
   replay is your only check. Route forms: REFERENCE.md.

After a lesson the owner dictated, post its one-line statement to the room he scans, tagged `owner-canon`: an inverted
capture is then caught the same day.

## When two instructions conflict

1. **Flag it first**: name both sources, quote the clash in a line each, say which you followed and why.
2. **Then reconcile**: one rule that keeps what each got right, BOTH sources updated in the same pass (a store entry
   directly; a skill or doc through a lane in its repo), resolve-tested, one line to the owner. A flag alone leaves the
   clash firing every later turn.
3. **Ask first only** when it needs a vision call or would change the substance of owner canon; wording and scope are yours.

Not a conflict: a narrower rule over a broader default, an inconvenient rule, or one a newer dated ruling replaced: follow
the newest and note it in one line.
