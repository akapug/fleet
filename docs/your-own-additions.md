# Your own additions

Everything of yours lives in `~/.fleet/_global`, beside what Fleet ships. A release is one sealed folder in that
tree: `~/.fleet/_global/artifacts/fleet/runtime/releases/<commit>`, and the link
`~/.fleet/_global/artifacts/fleet/runtime/live` points at the one installed last. An update builds a new folder beside the
old ones and moves that link. Outside `artifacts/` the installer only makes the folders `fleetd-front` and `seats` where
they are missing, and keeps both closed to other users of the computer. So put your own things anywhere in
`~/.fleet/_global` except `artifacts/`, and an update leaves them as they were.

`ls ~/.fleet/_global/artifacts/fleet/runtime/releases` lists the releases on this computer. Nothing of yours is in
that list.

## A skill of your own

Your agents read the skills in `~/.fleet/_global/skills-hub`. Add a folder there and they see it at their next
start. An agent in a program other than Claude Code does not see them where you already have a `skills` folder of your
own in that program's folder, such as `~/.claude/skills`: Fleet leaves yours alone.

```sh
mkdir -p ~/.fleet/_global/skills-hub/my-style
printf '# My style\n\nBefore you call a change done, run its tests and paste the last ten lines.\n' \
  > ~/.fleet/_global/skills-hub/my-style/SKILL.md
```

Then ask an agent to run `/my-style`. Fleet only adds links for the skills it ships, and never removes a folder of
your own from the hub.

## A tool server of your own

Write one JSON file with your servers, then name it with the setting `mcp.standard_inventory`:

```sh
cat > ~/.fleet/_global/my-servers.json <<'JSON'
{"mcpServers": {"mine": {"command": "npx", "args": ["-y", "some-mcp-server"]}}}
JSON
fleet settings set mcp.standard_inventory my-servers.json --because "my own tool server"
```

A relative path resolves under `~/.fleet/_global`. Every Claude Code agent whose own sources carry no server launches with these, and
`fleet seat add` records the file on a seat that names none; an agent that already names servers keeps its own. Another agent program keeps its own list of servers. A file that does not read stops the start; it is never taken for "none".

## A rule of your own

```sh
fleet store add premise "my-rule | Run the tests before you say a change works. | testing, claims | engineering" \
  --source "me, today: run the tests before you say a change works"
```

`--source` says whose word the rule is and when; for a new premise, under the default `store.premise_warrant` (`refuse`), `add` refuses without it and nothing is written (when `store.premise_warrant` is set to `report`, the premise is written with a note instead, and updating an existing premise is not refused).

That writes `~/.fleet/_global/premises/prior-my-rule.md`, and it stays through an update. An agent, or you, reads it with
`fleet store get premise:my-rule`. On a fresh install Fleet does not show it to agents by itself: `inject.enabled`, which
lets Fleet add rules from this store to what an agent is sent, is off. A rule that every agent must follow belongs in your
project's own `CLAUDE.md` or `AGENTS.md`.

## A setting of your own

```sh
fleet settings set seats.pane_host tmux --because "I use tmux"
```

Settings go to `~/.fleet/_global/settings.json`.

You don't have to know a setting's name. In the console press **Find** (Ctrl-K), type what you want, such as `messages to my phone`,
and press Enter: it opens that switch, which says how it is set now. The switches a person needs most stand together under **Settings**,
**Choices**; `fleet settings` prints the same list in a terminal.

## After an update

An update adds a release folder and moves the `live` link. Check the four you added:

```sh
ls ~/.fleet/_global/skills-hub/my-style/SKILL.md
cat ~/.fleet/_global/my-servers.json
fleet settings get seats.pane_host
fleet store get premise:my-rule
```

Each one prints what you put in it. If one does not, that is a fault in Fleet: say so in an issue.
