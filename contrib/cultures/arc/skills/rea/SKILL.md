---
name: rea
description: Rebuild or explain a behavior you can observe but not read; reverse engineering with labelled evidence.
license: AGPL-3.0
metadata:
  author: fleet (curated)
  version: "1.0.0"
  origin: >
    Nate Herk's five-step "reverse engineer anything" method (2026-10); the binary-analysis
    tool is github.com/morluto/rea. These are fleet's own words, and no text was copied.
---

# /rea - reverse engineer anything

Use it when you can observe a behavior or a result but cannot read how it was
made, and you want your own version or an explanation. The target might be
another harness's feature, an upstream's undocumented behavior, a community
benchmark you want to reach, or a config that is mysteriously fast. Fleet
curates this method from outside; it is not fleet's invention. It is available
by name and whispered by symptom, never injected by default.

## The five steps

1. **Pick one behavior.** Choose one feature, one output, or one number,
   never a whole system. Write it as one sentence that a test could check.
2. **Route by build.** Name what the target is made of (language, runtime,
   hardware, model family), then use the tools that fit: source and
   `git log` when you have them, `strace` or logs for a binary, network
   captures for a service, published configs and results for a benchmark.
   Read the source first when it exists. Reverse engineering is for the parts
   you cannot read.
3. **Summarize first.** Before building anything, condense the raw analysis
   into one short note: what it does, how, and what could not be
   determined. Reuse that note; do not reload the raw material.
4. **Label every finding:**
   - **seen**: you observed it, and the note cites where. In fleet terms this
     is MEASURED or TRACED.
   - **inferred**: a guess that follows from the evidence. Name the
     evidence.
   - **unknown**: you could not tell. Unknown is a real answer; never fill
     it in.

   A prediction or plan built on the note states how much of it rests on
   inferred or unknown findings.
5. **Rebuild and test.** Build your own version, run test cases against the
   target's observed behavior, and iterate until they match. A mismatch
   turns a finding back into inferred or unknown. A match is the only
   promotion to seen.

## Reverse-engineering a good output

The method works on results too: winning benchmark runs, strong reviews,
fast deployments. Collect several published examples, label them, and
score your own predictions against them. External results can show where
your model is wrong. They never set your numbers.

## Limits

- Only inspect targets you are allowed to inspect: our own systems, open
  source, public outputs, and software whose license permits it.
- Recreate behavior; never copy code, assets or text.
- A summary that skips the unknowns is laundered vacuity
  (best-practices #21).
