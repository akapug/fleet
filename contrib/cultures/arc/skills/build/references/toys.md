# Toys: what can answer a question before live does

The rule is in `/build`: toy first, then live at once. A toy is a fast, disposable harness or test that exercises the real seam on a cold home or throwaway environment before you switch live traffic onto a change.

**Show that it can say no.** Run the toy on the old or a broken version first, and keep that red beside the green. A toy that passes on the broken code proves nothing.

**Limits.** A toy answers in 30 minutes total, built and run; ask it once, old beside the new.
One green goes straight to the live step on one seat: no extra rounds, no hours spent on a new harness. With no toy or no answer in
those 30 minutes, go live on that seat anyway. A toy never stands in for live. A toy question is one small job (1 to 4 cores,
normal class); if it waits over 10 minutes for a node, tell the test runner's owner the job id: a wait is not "no answer". Only a step
the rollback cannot undo may be rehearsed for longer; name that step.

**Never ask a toy** whether the owner will like it, whether it looks right, or whether it holds for days. Only live answers those.
