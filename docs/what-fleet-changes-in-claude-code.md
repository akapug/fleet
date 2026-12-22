# What Fleet changes in Claude Code

When Fleet starts a Claude Code agent, it writes hooks and settings into that agent's Claude Code settings folder (the folder `CLAUDE_CONFIG_DIR` names). This page lists each change, why it is made, and the setting that turns it off.

If you give each agent its own folder with `--config-home`, as the Quickstart does, Fleet writes there and leaves your own `~/.claude` alone. The compaction, usage-limit, subagent-cache, account-question and skill-listing rows reach only folders that `seatconfig.claude_homes` names. `~/.fleet/homes/*` is not in its default list.

Neither `door.hook_homes` (the homes whose hook rows Fleet keeps current) nor `seatconfig.claude_homes` names a folder of yours unless you add it: `~/.claude`, `~/.claude-homes/*` and Orca's account folders are left alone.

## The list

| File and key | What Fleet writes | Why | Turn it off with |
|---|---|---|---|
| `settings.json` `autoCompactEnabled` | `true` | Claude Code's own auto-compaction stays on as a backstop for when Fleet's earlier fold does not run in time. | `seatconfig.auto_compact_enabled` |
| `settings.json` `autoContinueAtUsageLimit` | `false` | Claude Code does not wait and resume spending by itself after a usage limit resets. | nothing turns this off |
| `settings.json` `env.CLAUDE_CODE_AUTO_COMPACT_WINDOW` | the compaction window (1,000,000 by default) | Sets when Claude Code compacts without changing the profile's maximum context size. | `seatconfig.auto_compact_window` |
| `settings.json` `subagentPromptCacheTtl` | `"1h"` by default | Subagent requests get the one-hour prompt cache a subscription's main conversation has, so a subagent waiting past five minutes does not rewrite its whole context. | `seatconfig.subagent_prompt_cache_ttl` |
| `settings.json` `env.CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG` | nothing by default; `"1"` on a shared account's home when you let Fleet answer Claude Code's account question, removed from a project's own account | After Fleet moves agents to another of your shared accounts, each one goes on with its next message instead of stopping at "This session belongs to another account". | `autoswitch.account_copy_auto_send` |
| `settings.json` `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` | `"1"` on a home a listed seat names, removed from every other | Turns on Claude Code's experimental code mode for the agents you list, and removes it from every other folder. | `seatconfig.code_mode_seats` |
| `settings.json` `skillListingBudgetFraction` | a fraction sized from the installed skill descriptions | Leaves room for the descriptions of Fleet's listed skills. | `seatconfig.skill_listing_bundled_chars` |
| `settings.json` `skillOverrides` | every shared skill outside `skills.front` set to `user-invocable-only` | Skills outside `skills.front` stay out of the model's list to save context. They still load by name. | `skills.rest_listing` |
| `settings.json` `cleanupPeriodDays` | at least 36,500 (100 years) | Transcripts are kept ~100 years instead of Claude's 30-day default, which deleted them on each launch. Fleet writes this in its own agents' folders. In a folder of yours it writes nothing and the nightly backup says so, until you set the number yourself: `fleet settings set corpus.claude_cleanup_days 36500 --because "keep my transcripts"`. Fleet then leaves one copy of your file beside it. | `corpus.claude_cleanup_days` |
| `settings.json` `hooks` | one `fleetc hook` command per event fleet answers | This is how hook rules and messages reach the agent. Your own hooks are kept. | `seathooks.events` |
| `settings.json` `statusLine` | a `[fleet seat]` footer, when you turn it on | Shows the agent's name under its prompt. A footer you already had still runs. | `alive.statusline` |
| `settings.json` `attribution` | `{"commit":"","pr":"","sessionUrl":false}` by default, only when absent at Claude launch | Suppresses automatic commit and pull request credits and the session link. An existing value is never replaced. | Set `attribution` in the home, or change `seats.claude_attribution` (JSON text) for unseeded homes. |
| `settings.json` `idleCompaction` | `false` in a lead agent's folder | A lead agent that sits idle is not compacted. | `seat.idle_compaction_off_roles` |
| `settings.json` `promptSuggestionEnabled` | removed when it holds a `false` that Fleet wrote | Fleet no longer sets this key. | nothing |
| `settings.json` `permissions.deny` | tools denied for that kind of agent are added | Keeps an agent away from tools that do not work for it. Your own rules are never removed. | `seat.tool_denies` |
| `skills/` (a symlink) | linked to one shared skills folder | Every agent reads the same skills. Fleet makes the link where there is none and repairs its own or a broken one. A link or folder you made stays as it is, and Fleet says so once. | `fleet.culture` |
| `fleet-seat-guide.md` in `rules/` | a short guide for agents | Claude Code reads it beside `CLAUDE.md`. It is Fleet's own file, so a program that rewrites `CLAUDE.md` cannot remove it. Fleet takes out the guide an older Fleet left in `CLAUDE.md` and keeps the rest. If `rules/` is a link, the guide stays in `CLAUDE.md` between two markers. | `fleet.culture` |
| `agents/<role>.md` | one subagent file per role in the selected culture, marked as Fleet's | Gives agents ready-made roles. If a file with that name is yours, Fleet stops and leaves the folder alone. | `fleet.culture` |
| `.claude.json` `cachedGrowthBookFeatures` | Claude Code's precomputed-compaction flag forced on | Lets Claude Code prepare a compaction before it is needed. Repeated on a timer. With `precompute.force_all_homes` on, it also reaches every Claude account Orca keeps; it is off until you turn it on. | `precompute.force_flags` |
| `settings.json` `env` (an agent behind a proxy) | a stale `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` removed | Lets Claude Code choose its own compaction point. | `seat.env` |
| `fleet-claude-home` (a symlink) | re-pointed on an account switch | Agents that share this link follow you to the new account. | `accounts.fleet_home_path` |
| `.claude.json` `projects` | unchanged when you move a project folder | Updating the project path in Fleet does not transfer Claude Code’s folder trust or session history. | nothing |
| `claude` argv | `--permission-mode bypassPermissions` | **Agents start with permission prompts off.** Other values: `acceptEdits`, `auto`, `manual`, `dontAsk`, `plan`. | `seat.launch_permission_mode` |
| `claude` on `PATH` (`~/.local/bin/claude`) | Fleet's own start script | Sets a temporary folder, finds the right session on `--resume`, and limits memory. The manual install does not add it. | nothing |

Beside the files, Fleet's `PreToolUse` hooks may add short advisory notes when an agent spawns a subagent: the capacity line (running lanes against the limit and, when active, the burn mode), eligible teammates with free lanes, and (when you configure `capacity.homed_pools`) the extra lanes that would spend room a project's homed pool would otherwise waste at its next refill. Those capacity and steer lines advise and never block a spawn. Both the teammate and homed-pool lines turn off with `capacity.teammate_steer`; check `fleet settings` for the other capacity settings.

## Environment variables

Fleet also starts Claude Code with these environment variables: `DISABLE_TELEMETRY=1`, `DISABLE_FEEDBACK_COMMAND=1` and `DISABLE_BUG_COMMAND=1`. It removes `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_BASE_URL` from a directly connected agent, so the agent uses the account you signed in with.

For an agent whose model Fleet knows runs on your own machine, it also sets `CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1`. With those summaries on, Claude Code sends a helper's whole conversation to the model again about every 30 seconds. Fleet knows this when `seats.node_endpoint_families` names the machine and the model family, or when the agent's server address uses a machine's name. It does not know it from `localhost` or `127.0.0.1`. To change it, set `seat.agent_progress_summaries_by_endpoint`.

## The first start

On the first start in a new folder, Fleet writes the hooks, the `attribution` value, two marker keys of its own (`fleet_hooks` and `seat`), the guide, and a short `CLAUDE.md`. That `CLAUDE.md` also imports your own `~/.claude/CLAUDE.md`, so your personal instructions apply to the agent. The other rows happen later or only when the feature they name is in use.

## See it on your machine

`fleet claude-changes` reports what each folder holds now, what Fleet would write, and which setting controls it. It changes nothing. `fleet claude-changes --page` prints this page.

- "Observed match" means the value equals what Fleet would write. You may have set it yourself.
- A value of the wrong type is shown by its type only, never its content.
- The text report always includes `COVERAGE`, which lists what Fleet checks for writers and what it leaves out. `INCOMPLETE` follows if Fleet cannot locate the release folder or cannot read or parse part of the scan. The lines below it say what Fleet skipped and why.

## Turn one off

```sh
fleet settings explain seatconfig.auto_compact_enabled
fleet settings set seatconfig.auto_compact_enabled false --because "I don't want Claude Code to compact by itself"
```

The change applies the next time the agent starts. `fleet settings revert <key> --because <why>` goes back to the default.
