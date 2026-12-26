---
name: recall
description: Asked whether we solved this before; search past agent sessions for prior art and their conclusions.
license: AGPL-3.0
metadata:
  author: fleet
  version: "1.0.0"
---

# Recall

## Overview

`recall` is the **cold-recall tier**: the "solved before?" lookup over the
corpus of prior agent sessions. It is the cold half of the split — **hot** live state lives in
`fleet chat` (comms log + cockpit); **cold** "what did we conclude / where's the prior art" lives in cv
(clustervision). Reach for it before re-deriving something a past session already worked out.

The `cv` command gives you semantic and keyword search over your session history. Run `cv search QUERY [--limit N] [--harness H] [--json]` (the spelling `fleet search` answers with) and keep three habits yourself:

- **Isolation on memory-tight hosts.** On a shared machine, bound large index or search runs under a memory cgroup (`systemd-run --user --scope -p MemoryMax=4G cv ...`).
- **Semantic when available.** Uses the cv embedding index when present (`~/.clustervision/embeddings.bin`), keyword full-text otherwise — same output either way.
- **Project-scoped when narrowing.** Use `cv ls --cwd <repo root>` to list sessions for the current repository when global results are noisy.

## Use it

```bash
cv search "<what you're trying to remember>" --limit 5   # the session that holds it
cv show <id>                                            # ... and its conclusions
```

Each result is a **recall card** — `date · harness · a one-line snippet · a cv show <id> pointer` — scan the cards, then pull the full session with the pointer only for the one that matches. Never dump a whole session into your context.

## When NOT to use it

- For HOT "what's happening right now / who's on what" — that's `fleet chat`, not recall.
- To write or distill a durable rule — that's `/learn`, not this read-only search.

## Notes

- Check `cv search --help` and `cv ls --help` for the flags your installed version supports.
- `CLUSTERVISION_HOME` (default `~/.clustervision`) points at the cv data home.
