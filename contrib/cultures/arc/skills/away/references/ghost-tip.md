# The ghost tip (experimental)

- A seat in `away.ghost_tip_seats` (shipped default: empty) may hear one
  `[ghost tip] ...` line on a turn he did not open while his away mark stands: the
  text in its own pane's input box, which is usually Claude Code's prompt
  autosuggestion (the dim text he accepts with Tab). It comes at most once
  per change of text.
- Weigh it strongly as a guess at his next words, but never as gospel: it is
  free advice, informs only, and stays experimental until the log shows it
  keeps the lead aligned. It is never his words: it never clears an owner-only
  gate (public push, money, logins, destruction), and it says UNVERIFIED-GHOST
  because the pane read cannot tell a suggestion from text he typed.
- Each tip and what you did next go to the pilot log (`away-ghost-tips.jsonl`).
  `predicted_next_ask` starts UNKNOWN; a later `prediction` row compares the
  tip to the first proven owner ask in that session, by prompt id. The named
  metric is exact text after case and whitespace folding, not semantic
  alignment: a false result is only a text miss. Missing, unreadable,
  over-budget or no-longer-retained evidence stays UNKNOWN, never a fabricated
  success or failure. Judge its weight by measured results, not the label.
