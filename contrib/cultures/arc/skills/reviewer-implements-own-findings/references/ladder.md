# reviewer-implements-own-findings: the reviewer ladder

Read this before you choose a reader when no reviewer seat can take the row, or record a subagent's or Workflow's read.

## When no reviewer seat can take it

No reviewer is NEVER a blocker. Take the cheapest reader that clears the bar,
so "no workable reviewer", a walled family, or a dispatch refused as UNUSABLE
is a routing fact, never a reason to park a REVERSIBLE lane. Take the ladder in
order:

1. a **fresh-context strong-model read** — the default. From a seat on a strong
   model it is a subagent (**the Agent tool**), briefed like any reviewer with
   the diff and the question and none of the author's context — a subagent's
   own spawn door is bounded (`spawn_budget.max_children_per_subagent` and
   `spawn_budget.max_depth`; no Workflow from a subagent), so past that bound
   it asks its parent seat to run the fresh read. It is a full review leg on a
   **REVERSIBLE** lane;
2. **ONE approval-tier read by a reader that is NOT the author** when the
   lane touches prod, a migration, a deletion of state outside git (data,
   records, a live setting's history), money, credentials, a process kill, a
   public push or a safety door (land, review, a guard, a hook's refusal),
   chosen by `fleet burn` and judged on the RESOLVED model: a fresh-context
   non-author read (never the author's own context). **Every model starts on a
   provisional approval tier and its non-author read binds** unless its earned
   outcome record disqualifies it (`review_policy.never_review_models` ships
   empty). Among readers who clear the bar, route by measured live headroom and
   capability, not a fixed family role, headcount or cap. Ask who can take it
   now: `fleet chat seats --for <row>`, then
   `fab dispatch send <seat> <lane> --ref <tip> --kind review --supersedes <row>`.
   When none can take it, the door read **PARKS until a tier reader can take
   it**.

A subagent or a Workflow run is not a seat, so the seat that ran it records
its read on the row, naming the model and the run. On a row addressed to
another seat, only that seat records it: a lane author never answers another
seat's row with its own run's read or hold. An arrested seat (resting, deaf,
held, or walled) is not that wait: rebind the row to yourself with
`fab dispatch` first, leave a notice, then record. A live reading seat still
records its own row.

```bash
fab dispatch verdict <row> <reviewed-tip> --concur --measured \
  --reviewer-model <model> --reviewer-run <run id> \
  [--author-model <your model>] <evidence>
```

The model-run record admits another family than the author's, or a
fresh-context read when its run record holds every bound: no fork, finished and
not in flight, no Write or Edit to the lane's files in the shared checkout or
the lane worktree (a cure committed in your own clone is the procedure, not a
write to the lane), begun after the reviewed tip was committed, and a
transcript that names the reviewed tip. On fleet 0.1 (`fab train`), a read is a
declared record: record it truthfully with `fab train read <tip>` and never
invent a gate the route does not have. A model `review_policy.never_review_models`
names (empty by default) is refused; a run that IS the context that wrote the
lane is refused with the one fix (record a NEW subagent's run). Multi-round
mutual approval of the same bytes is reserved for the hard seams
`review_policy.fresh_read_doors` names — off them a second-model read is an
advisor, and a nit is one line of prose. Authorship alone is no READY record.
