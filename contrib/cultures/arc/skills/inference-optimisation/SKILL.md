---
name: inference-optimisation
description: Use when asked which language model to run on a card and how fast, or a model server is too slow; under /hillclimb.
license: MIT
---

# /inference-optimisation - the model-server page under /hillclimb

*Made from the [inference-optimisation skill](https://github.com/sybil-solutions/inference-optimisation-skill) by Sybil Solutions contributors (MIT,
see LICENSE): this page is rewritten, references and scripts are theirs with our corrections.*

**"Which model for my card, and how fast?"** `/hillclimb` has the two commands (`fleet upgrades run hillclimb`, then `pick`): they name
the model, the file, its speed and the line that starts it.
**Climbing? `/hillclimb` first**; where the two differ, it wins. **Only measuring, or bringing a server up?** Sections 1 and 5
are enough.

## 1. The hill: which number, at which load

- **Agents read far more than they write.** With 32 chats one graphics card wrote 998 tokens a second when it only wrote, and
  352 in real agent work, where 3 to 4 prompt tokens are read for each one written. Climb on recorded real traffic; a clean run is a probe.
- Say how many chats at once, how long (what fits: `references/ceilings.md`, KV), and the floor for the slowest chat and the first word.
- Tokens a second cannot see a token that need not be written or read. One level up stands: work finished an hour.

## 2. The ceiling, for each part

A step is never faster than its bytes over the measured memory speed, nor than its arithmetic over the measured compute
(`references/ceilings.md`, `scripts/ceiling.py`). That is a floor for the time, **not a finding that memory is what limits you.**

- Put measured time beside the floor for each part: dense layers, experts, attention, recurrent state, output head, host, gaps.
- Work it out at the load you serve. Ours was 1,020 for 24 chats that did not fit the card, and about 800 for the 12 that did.

## 3. Find the largest part before you pick a lever

There is no fixed order of levers. "Limited by memory" and "kernels last" hid the largest part once, and would have hidden it again:

- **Many short launches.** On that card 484 small launches a step cost 3.9 ms where their bytes need 1.95.
- **Another cause for reading than for writing.** With a file larger than the card and all its experts in main memory, writing
  spent 65 percent of the processor's time in one 3-bit routine. Reading prompts spent nearly all of it in the card's driver.

So take the time apart first, **reading and writing separately**: stage times or a kernel profile on the card, and on the host
`perf record -g -p PID -- sleep 8` twice, once while it only reads a long prompt and once while it only writes.

## 4. Ask in this order what the largest part could cost

1. **Nothing, because it is not done.** Prompts read twice (36 percent of what our server read), a client that cuts old text and so
   has the whole chat read again, thinking nobody uses. Look into the request log before the engine.
2. **Once for many:** shared beginnings, weights read once an expert instead of once a chat, kept state in main memory.
3. **Elsewhere:** another card reads the prompts. Price its reading speed and the wait first, then what it would write by itself.
4. **Faster:** settings, drafts, a better number format, a kernel of your own.

Measured cases for each: `references/levers.md`. **A file larger than the card** has its own part there.

## 5. What only goes wrong here

- Count tokens from the server's usage field, never from streamed pieces; size prompts with the real tokenizer.
- Same text before and after for a change that claims to lose nothing; a quality test with a written bar for one that does.
- Long context: find planted facts at half and at full length, with as many chats at once as you promise.
- One job on a card at a time, under a lock. Drain before you stop; a stop in the middle of a prompt can fault the driver.

Read `references/methodology.md` before the first measurement, `references/gotchas.md` before the first start of an engine, and
`references/publishing.md` only when others shall rebuild your result. No bench? `scripts/bench.py`. The Hillclimb tool (`/hillclimb`)
keeps each number (`python3 -m hillclimb add`), names a model, file and start line for a card (`pick`), and what fits (`fits`).