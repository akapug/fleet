# Red flags — these thoughts mean STOP, you're skipping the discipline

| You're thinking… | Reality |
|---|---|
| "I'll just grep the current code." | Read the **history** first — `git log`/`blame` answers "what changed" in minutes. |
| "It probably works like X." | You're theorizing. Ground-truth X before building on it. |
| "It compiles / tests pass — done." | Did the test see the REAL, non-empty input + the real symptom? Verify, then claim. |
| "Let me tweak that pattern again." | A failed hypothesis pivots cause CATEGORY; stop re-tuning. |
| "I'll fix it at the error site." | Trace to the owner layer or it reappears. |
| "I told them it's fixed." | Did you RUN it and cite output? If not, say "not yet verified." |
| "The guard/swap/hook ran — fine." | Did it actually FIRE on real input, or no-op and print OK? Prove it fired. |
| "Ship the new path now, clean the old later." | The old reachable path is the next bug. Retire it now (#18). |
| "The bench is green, so the tune worked." | BENCH THE ACTUAL COMPLAINT, in the state it was reported (reopen-after-sleep, not cold launch). A proxy bench says so in one line: a number from a bench that does not reproduce the complaint is not evidence. |
