# Exploratory work, and benchmarking the actual complaint

## An exploratory brief says so in words

A brief that says "bold, we can do our own thing, throw it away if it fails" gets different
behaviour than one framed as a promise. Say which part is the probe and which is the promise,
so nobody downstream treats a probe as a commitment. Exploratory work may aim as high as it
likes precisely because it may be thrown away — the permission to throw it away is what buys
the ambition. A brief that quietly turns a probe into a deliverable gets neither: the ambition
shrinks to what can be promised, and the throw-away freedom is gone.

## Bench the actual complaint before tuning anything

Build tunes things too, not only fix. Before tuning any performance or behaviour target,
bench the actual complaint: the exact symptom that was reported, in the state it was reported.
Reopen-after-sleep is not cold launch. If the bench measures a proxy, say so in one line and
name the real complaint — a number from a bench that does not reproduce the complaint is not
evidence, and tuning against it makes the code faster at something nobody reported.

Aim high. A fix aimed at the bench that reproduces the complaint is the cheap one; a bench
aimed at the easy symptom is the expensive one, because it spends the effort and leaves the
complaint standing.

The fix skill's red-flags table (fix/references/red-flags.md) carries the same rule from the repair side; this is the build-side
statement of it.
