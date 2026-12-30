# What Fleet changes in Claude Code

When Fleet starts a Claude Code agent, it writes hooks and settings into that agent's Claude Code settings folder (the folder `CLAUDE_CONFIG_DIR` names). This page lists each change, why it is made, and the setting that turns it off.

Each agent has a folder of its own, `~/.fleet/_global/seats/NAME/claude`, unless you name another with `--config-home`. If you signed in to Claude Code in the shared folder `~/.fleet/fleet-claude-home` (`accounts.fleet_home_path`), new Claude agents on your login use that one together. Fleet writes there. In your own `~/.claude` it changes no hooks and no settings. Two things can change there: Fleet may [renew a sign-in that is about to run out](security.md#what-leaves-the-machine), and some other agent programs [get a link to Fleet's skills](remove.md) where you have no `skills` folder. The compaction, usage-limit, subagent-cache, account-question and skill-listing rows go to the folders that `seatconfig.claude_homes` names. The agents' own folders are not in its default list. The skill-listing row also reaches folders that only `door.hook_homes` names.

Neither `door.hook_homes` (the homes whose hook rows Fleet keeps current) nor `seatconfig.claude_homes` names a folder of yours unless you add it: hooks and settings in `~/.claude`, `~/.claude-homes/*` and Orca's account folders are left alone.

## The list

| File and key | What Fleet writes | Why | Turn it off with |
|---|---|---|---|
| `settings.json` `autoCompactEnabled` | `true` | Claude Code's own auto-compaction stays on as a backstop for when Fleet's earlier fold does not run in time. | `seatconfig.auto_compact_enabled` |
| `settings.json` `autoContinueAtUsageLimit` | `false` | Claude Code does not wait and resume spending by itself after a usage limit resets. | nothing turns this off |
| `settings.json` `env.CLAUDE_CODE_AUTO_COMPACT_WINDOW` | the compaction window (1,000,000 by default) | Sets when Claude Code compacts without changing the profile's maximum context size. | `seatconfig.auto_compact_window` |
| `settings.json` `subagentPromptCacheTtl` | `"1h"` | Subagent requests get the one-hour prompt cache a subscription's main conversation has, so a subagent waiting past five minutes does not rewrite its whole context. | nothing turns this off |
| `settings.json` `env.CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG` | nothing by default; `"1"` on a shared account's home when you let Fleet answer Claude Code's account question, removed from a project's own account and from one that neither `switchrule.fallback_order` nor `autoswitch.account_copy_shared` names | After Fleet moves agents to another of your shared accounts, each one goes on with its next message instead of stopping at "This session belongs to another account". | `autoswitch.account_copy_auto_send` |
| `settings.json` `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` | `"1"` on a home a listed seat names, removed from every other | Turns on Claude Code's experimental code mode for the agents you list, and removes it from every other folder. | `seatconfig.code_mode_seats` |
| `settings.json` `skillListingBudgetFraction` | a fraction sized from the installed skill descriptions | Leaves room for the descriptions of Fleet's listed skills. | `skills.front` |
| `settings.json` `skillOverrides` | every shared skill outside `skills.front`, the skills your Claude login syncs (`anthropic-skills:...`) and four of Claude Code's own (`artifact-capabilities`, `claude-api`, `code-review`, `dataviz`) set to `name-only`, unless you set it to `on` or `off` | Skills outside `skills.front` are listed by name alone, without their descriptions, to save context. You and the agent can still load each one by name. | `skills.rest_listing` |
| `settings.json` `cleanupPeriodDays` | at least 36,500 (100 years), at every start of a Claude Code agent, and again while it runs when Fleet mends that file | **Claude Code deletes transcripts after 30 days by default. In an agent's folder Fleet stops that, so they stay and take up disk space.** This holds for any folder you name with `--config-home` too, your own `~/.claude` if you name that. A larger number is never lowered. `fleet corpus backup` raises the number as well, in every agent folder under `~/.fleet`, and copies every transcript it finds, yours too, into `~/corpus-archive`; `--dry` shows what it would do. The installer sets no timer for it. In any other folder that command leaves the number alone and says so, until you set it yourself: `fleet settings set corpus.claude_cleanup_days 36500 --because "keep my transcripts"`. Fleet then leaves one copy of your file beside it. | `corpus.claude_cleanup_days`, 30 or more, before the agent's first start. A number Fleet has raised stays until you change it in the file |
| `settings.json` `hooks` | one `fleetc hook` command per event fleet answers | This is how hook rules and messages reach the agent. Your own hooks are kept. | `seathooks.events` |
| `settings.json` `apiKeyHelper` | a `fleetc` command, only in the folder of a project you gave an API key of its own | Claude Code runs it to get that key from Fleet, so the key itself stands in no settings file. | `fleet projects account NAME --sign-in --apply` |
| `settings.json` `statusLine` | fleet's status line, when you turn it on | Shows the model, the folder and how much of your plan is used, and keeps that reading on this machine. While it is on it stands in place of a footer you had; off puts yours back. | `alive.statusline` |
| `settings.json` `attribution` | `{"commit":"","pr":"","sessionUrl":false}` by default, only when absent at Claude launch | Suppresses automatic commit and pull request credits and the session link. An existing value is never replaced. | Set `attribution` in the home. |
| `settings.json` `disableDeepLinkRegistration` | `"disable"`, only when absent at Claude launch | An agent does not make itself the program that opens `claude-cli://` links on your machine. Without this, Claude Code puts `Claude Code URL Handler.app` in `~/Applications` on a Mac, and a `.desktop` file in `~/.local/share/applications` on Linux. An existing value is never replaced. | Set `disableDeepLinkRegistration` yourself in that file; any value stays |
| `settings.json` `idleCompaction` | `false` in a lead agent's folder | A lead agent that sits idle is not compacted. | nothing (lead role) |
| `settings.json` `promptSuggestionEnabled` | removed when it is `false`, also if you wrote that | Fleet no longer sets this key. | nothing |
| `settings.json` `permissions.deny` | tools denied for that kind of agent are added | Keeps an agent away from tools that do not work for it. Your own rules are never removed. | `seat.tool_denies` |
| `skills/` (a symlink) | linked to one shared skills folder | Every agent reads the same skills. Fleet makes the link where there is none and repairs its own or a broken one. A link or folder you made stays as it is, and Fleet says so once. | `fleet.culture` |
| `fleet-seat-guide.md` in `rules/` | a short guide for agents | Claude Code reads it beside `CLAUDE.md`. It is Fleet's own file, so a program that rewrites `CLAUDE.md` cannot remove it. Fleet takes out the guide an older Fleet left in `CLAUDE.md` and keeps the rest. If `rules/` is a link, the guide stays in `CLAUDE.md` between two markers. | `fleet.culture` |
| `agents/<role>.md` | one subagent file per role in the selected culture, marked as Fleet's | Gives agents ready-made roles. If a file with that name is yours, Fleet stops and leaves the folder alone. | `fleet.culture` |
| `.claude.json` `cachedGrowthBookFeatures` | Claude Code's precomputed-compaction flag forced on | Lets Claude Code prepare a compaction before it is needed. Repeated on a timer. With `precompute.force_all_homes` on, it also reaches every Claude account Orca keeps; it is off until you turn it on. With telemetry off, Claude Code brings no feature flags, so where none are saved yet a compaction is not prepared ahead and the agent waits a minute or two. `seats.do_not_track` set to `false` brings both back: every 6 hours Fleet then starts `claude -p ''` with telemetry on, with each Claude sign-in it knows, those Orca keeps too, to get current flags. | `precompute.force_flags`; `bones.precompute.enabled` stops the 6-hour start too |
| `settings.json` `env` (an agent behind a proxy) | a stale `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` removed | Lets Claude Code choose its own compaction point. | `seat.env` |
| `fleet-claude-home` (a symlink) | re-pointed on an account switch | Agents that share this link follow you to the new account. | `accounts.fleet_home_path` |
| `.claude.json` `projects` | unchanged when you move a project folder | Updating the project path in Fleet does not transfer Claude Code’s folder trust or session history. | nothing |
| `claude` argv | In a folder where you have not accepted Claude Code's page about skipped permission prompts: `--allowedTools`, the list in `seat.dont_ask_tools`, and `--permission-mode dontAsk`. Where you have, or where Fleet cannot read the answer: `--permission-mode bypassPermissions`. | **Agents start with permission prompts off.** With the list, Claude Code refuses every tool and command that is not on it and asks nobody. With `bypassPermissions` the agent can run any command you can. [More](security.md#what-an-agent-may-do). | `seat.launch_permission_mode`: `acceptEdits`, `auto`, `manual`, `dontAsk` or `plan` in place of `bypassPermissions`. The list: `seat.dont_ask_tools`. A stricter mode for some agents: `seats.role_traits` |
| `claude` on `PATH` (`~/.local/bin/claude`) | nothing | This release has no start script for `claude` and leaves yours alone. | nothing |

Beside the files, Fleet's `PreToolUse` hooks may add short advisory notes when an agent spawns a subagent: the capacity line (running lanes against the limit and, when active, the burn mode), eligible teammates with free lanes, and (when you configure `capacity.homed_pools`) the extra lanes that would spend room a project's homed pool would otherwise waste at its next refill. Those capacity and steer lines advise and never block a spawn; check `fleet settings` for the capacity settings.

## Environment variables

Fleet also starts Claude Code with these environment variables: `DISABLE_FEEDBACK_COMMAND=1`, `DISABLE_BUG_COMMAND=1`, and `DISABLE_TELEMETRY=1` with `CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF=1`. The last two are set for every proxy agent and for every native agent unless you change `precompute.seats`. For an agent you leave out, Fleet no longer sets the telemetry flags. An agent that isn't behind a proxy also gets `MCP_TOOL_TIMEOUT` (300,000 ms) and `CLAUDE_SECURESTORAGE_CONFIG_DIR`, which names its own settings folder. If it has no server address of its own either, `ANTHROPIC_DEFAULT_HAIKU_MODEL`, `_SONNET_MODEL`, `_OPUS_MODEL` and `_FABLE_MODEL` say which exact model each short name means (`seat.model_tier_models`). An agent that uses Fleet's plugins gets `CLAUDE_CODE_PLUGIN_DIRS`, and with the `fleet-carry` plugin also `FLEET_CARRY_*` and `CLAUDE_CODE_ENABLE_FUNCTION_HOOKS=1`. From an agent with neither a proxy nor a server address of its own Fleet removes `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN` and `ANTHROPIC_BASE_URL`, so the agent uses the account you signed in with.

For an agent whose model Fleet knows runs on your own machine, it also sets `CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1`. With those summaries on, Claude Code sends a helper's whole conversation to the model again about every 30 seconds. Fleet knows this when `seats.node_endpoint_families` names the machine and the model family, or when the agent's server address uses a machine's name. It does not know it from `localhost` or `127.0.0.1`.

## The first start

On the first start in a new folder, Fleet writes the hooks, the `attribution`, `disableDeepLinkRegistration` and `cleanupPeriodDays` values, the guide, and a short `CLAUDE.md`. That `CLAUDE.md` also imports your own `~/.claude/CLAUDE.md`, so your personal instructions apply to the agent. The other rows happen later or only when the feature they name is in use.

At each start it also fills in what is missing in that folder's `.claude.json`, and never replaces a value that is there: `hasCompletedOnboarding`, `theme` (`dark` by default) and `prStatusFooterEnabled` (`false`). It writes Claude Code's folder trust in two cases. With `--approve-start` it marks the agent's folder and the project it belongs to as trusted. It never accepts Claude Code's page about skipped permission prompts: only you do that, and until you have, that agent starts with `--permission-mode dontAsk` and the list in `seat.dont_ask_tools`. Without that flag, it marks a worktree as trusted only when the same settings folder already trusts its project.

A `settings.json` that an earlier release wrote may still hold two more keys, `fleet_hooks` and `seat`. Fleet no longer writes them and nothing reads them. Fleet knows its own hooks by their command.

## See it on your machine

`fleet claude-changes` reports what a folder holds now, what Fleet would write, and which setting controls it. It changes nothing. It doesn't report the `attribution` and `disableDeepLinkRegistration` values, the first `CLAUDE.md` or the `.claude.json` answers of the first start. Several rows look only in the folders `seatconfig.claude_homes` names. `fleet claude-changes --page` prints this page.

- "Observed match" means the value equals what Fleet would write. You may have set it yourself.
- A value of the wrong type is shown by its type only, never its content.

## Turn one off

```sh
fleet settings explain seatconfig.auto_compact_enabled
fleet settings set seatconfig.auto_compact_enabled false --because "I don't want Claude Code to compact by itself"
```

The change applies the next time the agent starts. `fleet settings revert <key> --because <why>` goes back to the default.
