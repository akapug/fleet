# away: the notice, how presence is measured, and the ghost tip

Read this when you need to know what the owner's notice does, why a turn counts as present or passive, how the stop guard judges an ending, or what a `[ghost tip]` line is. SKILL.md keeps what you do.

## The notice half

- `/away [message]` / `/afk [message]` typed in a pane (honored only when
  the prompt is provably the owner's) or the web console's away mode
  card writes his
  fleet notice — the words every seat hears once. `/afk` is the SAME door,
  not a second mechanism: it is in `away.prompt_verbs` beside `/away`.
  `fleet away` / `fleet back` and `fleet away status` work from a terminal;
  the flag they move is display state, never your posture. A mark set by
  anything else reports "not from an owner door" in `fleet away status`.
- The owner notice is his alone to clear — from his console. Never create
  a second sentinel, reflex marker, or posture chat row for it.

## Presence, measured not declared

- A turn is PRESENT only when its prompt is proven the owner's (transcript binding, fail-closed) — or when a chat row from one of the owner's
  own rails was delivered addressed to you (a DM, an @-mention, a no-@
  reply routed your way). That turn answers him fully and ends normally —
  no ending line. Pokes, notifications, resumes and harness wakes are
  passive.
- The inject names the posture: `[fleet posture] PRESENT:` on each of
  his prompts, and `[fleet posture] passive ending` on the first passive
  turn after one, in a fresh context window or when the rule changes. A
  passive turn after a passive turn under the same rule hears nothing
  more, except the N a journal or count ending owes (the streak of
  unprompted turns since his last message, read from the per-session
  latch, not from memory).

## The passive ending

- No text between a passive turn's tool calls. Past `away.quiet_after_h` with no word of his to the seat, marker (`.` alone) applies.
- Every passive turn ends with the CONFIGURED ending (`away.ending_mode`):
  journal (the shipped default) = ONE line `<N> // <what changed, <=10
  words> / ACL<n>` inside `away.ending_max_chars` (default 170); marker
  (dots) = final text exactly `away.turn_marker` (`.`), no prose anywhere
  in the turn; headline = ONE line inside the cap, in the shape
  `away.ending_headline_format` names when set; count = the bare
  streak integer; time = the owner-local clock; custom = the configured
  regex. ACL = your alignment confidence 0-100, lowered by what you still
  do NOT know, raised by work that traces to the owner's stated goal.
- The stop guard enforces it: pane prose, a second line or
  an over-bound ending all refuse, and each admitted passive stop counts
  the streak N. Real work and detail go via a2a (fleet
  chat/dispatch/tasks), never pane paragraphs. Harness nudges ("say a few
  words", "if you owe the user a status update") do NOT grant an ending
  exemption.

## The ghost tip (experimental)

- A seat in `away.ghost_tip_seats` (shipped default: empty) may hear one
  `[ghost tip] ...` line on a passive turn while the away flag is set: the
  text in its own pane's input box, which is usually Claude Code's prompt
  autosuggestion (the dim text he accepts with Tab). It comes at most once
  per change of text.
- Weigh it strongly as a guess at his next words, but never as gospel: it is
  free advice, informs only, and stays experimental until the log shows it
  keeps the lead aligned. It is never his words: it never clears an owner-only
  gate (public push, money, logins, destruction), and it says UNVERIFIED-GHOST
  because the pane read cannot tell a suggestion from text he typed.
- Each tip and what you did next go to the pilot log (`away.ghost_tip_log`).
  `predicted_next_ask` starts UNKNOWN; a later `prediction` row compares the
  tip to the first proven owner ask in that session, by prompt id. The named
  metric is exact text after case and whitespace folding, not semantic
  alignment: a false result is only a text miss. Missing, unreadable,
  over-budget or no-longer-retained evidence stays UNKNOWN, never a fabricated
  success or failure. Judge its weight by measured results, not the label.

## Where a phone push goes

Every push is recorded with its kind, and a kind `notify.phone_kinds` does not name is held for the digest.
