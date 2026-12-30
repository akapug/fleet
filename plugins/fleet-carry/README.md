# fleet-carry

A Claude Code plugin that keeps a person's own words when a long conversation is compacted.

Claude Code compacts a conversation by replacing most of it with a summary. This plugin lets that happen, then adds two things back:

1. **What the person said, word for word**, newest first. Fleet writes these words to a file for each session.
2. **The most recent turns**, whole, with their tool calls and results.

Both are limited to a share of the window, and half of the window always stays free. If the person's words do not all fit, the newest ones go in, and one line names the file that holds the rest.

Under the words stands a short list of what the agent said and ran last. For an agent whose memory profile sizes that list (`compaction.profiles` with `compaction.powercompact_tail_tokens`), whatever the kept turns already hold is left out of it.

Claude Code also attaches the text of every skill opened in the conversation again. The plugin keeps only the names of the old ones and says how to open them. A skill opened since the compaction before, or in the last hour, stays whole.

The words open with the standing permissions the person has given, when there are any. After them the plugin adds a table of the other agents on the team, when Fleet has written one. A fact Fleet does not have reads `UNKNOWN`.

If the plugin cannot add the current carry, it keeps the compacted conversation except for old plugin messages containing standing grants or rules. Those may have been withdrawn. Each run is recorded in `<session>.carry.plugin.json` beside the session's file.

## Turn it on

It needs Claude Code 2.1.312 or later. A Claude seat added with `fleet seat add` turns it on (Fleet finds the plugin in the running release); any other install starts off. To turn it on for another seat, tell Fleet where the installed copy is, then restart the agent:

```sh
fleet settings set carry.plugin_dir '~/.fleet/_global/artifacts/fleet/runtime/live/plugins/fleet-carry' --because "keep my words"
```

### On a Team or Enterprise plan

There the plugin loads and does nothing. Claude Code runs its own `cc-plugin-sec-default` first, which keeps plugins a person installed away from compactions, and it says so in the conversation: `fleet-carry: its session.compact hook was skipped`. Fleet's own hook still gives the newest of the person's words back and names the file with all of them. The old skill texts and the recent turns stay as Claude Code leaves them.

Only the organization's managed settings can change this, with `prependPlugins`. That list also decides whether the protection runs at all, so it is the organization owner's choice.

## Settings

| Setting | What it limits |
|---|---|
| `FLEET_CARRY_TAIL_PCT` (default `10`) | the share of the window for recent turns |
| `compaction.carry_max_pct` | the share of the window for the person's words |
| `skills.restore_drop_stale` | whether the texts of skills opened long ago are left out |

The code is in [hooks/register.ts](hooks/register.ts), with its test beside it.
