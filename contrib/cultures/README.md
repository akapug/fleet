# Team styles

Each folder here holds one skill: a Markdown file that gives a group of agents roles, a way to hand over work, and a way to review it. Six of them describe the same process with a different theme. Pick the one your team will find easy to remember.

| Style | The lead | The reviewer |
|---|---|---|
| [courtroom](courtroom/skills/courtroom/SKILL.md) | Judge | Prosecution |
| [kitchen-brigade](kitchen-brigade/skills/kitchen-brigade/SKILL.md) | Executive Chef | Expediter |
| [movie-production](movie-production/skills/movie-production/SKILL.md) | Director | Editor |
| [newsroom](newsroom/skills/newsroom/SKILL.md) | Editor-in-Chief | Fact-Checkers |
| [olympus](olympus/skills/olympus/SKILL.md) | Zeus | Ares |
| [startup-company](startup-company/skills/startup-company/SKILL.md) | CEO | QA |

[construction](construction/skills/construction/SKILL.md) is the template for writing a new one. Three older styles do the same job with longer texts: [dnd-party](dnd-party/skills/dnd-party/SKILL.md), [pokemon](pokemon/skills/pokemon/SKILL.md) and [starfleet](starfleet/skills/starfleet/SKILL.md).

[arc](arc/skills) holds our working skills (building, debugging, [testing a phone app](arc/skills/phone-app/SKILL.md), cross-family review, melds, planning, prose cleanup, [/hillclimb](arc/skills/hillclimb/SKILL.md), and [/inference-optimisation](arc/skills/inference-optimisation/SKILL.md), MIT by Sybil Solutions contributors with our corrections). Add missing skills to Fleet's shared skills hub without replacing files, folders or links. Run `(set -e; hub="$HOME/.fleet/_global/skills-hub"; src="${FLEET_ARTIFACT_ROOT:?}/live/contrib/cultures/arc/skills"; mkdir -p "$hub"; for d in "$src"/*; do test -f "$d/SKILL.md"; dst="$hub/${d##*/}"; [ -e "$dst" ] || [ -L "$dst" ] || ln -s "$d" "$dst"; done)`, or copy one folder as shown below.

## Add them as a Claude Code plugin

One command adds 26 of these skills: seventeen from `arc` (best-practices, commonsense, consolidate, council-of-models, drift, ground-truth-cross-reference-loop, grill-me, hillclimb, inference-optimisation, interpret-goal, rea, reframe, refine, repo-explorer, slop-audit, ste-writing, xchk) and the nine team styles other than `construction`. The others expect Fleet.

```sh
claude plugin install fleet-skills --marketplace akapug/fleet
```

A path to a local copy of this repository works in place of `akapug/fleet`. A skill then runs as `/fleet-skills:newsroom`.

## Use one

Copy the skill folder into the folder where your agent program looks for skills. For a Claude Code agent with its own settings folder:

```sh
mkdir -p "$HOME/.fleet/homes/demo-claude/skills"
cp -R contrib/cultures/newsroom/skills/newsroom "$HOME/.fleet/homes/demo-claude/skills/"
```

Then ask the agent to run `/newsroom`.

`fleet culture list` shows these folders, but `fleet culture use` refuses them in 0.1, because they do not have the `culture.json` file it needs.

## Team style: one choice beside the colours

A team style is a theme for the team, not a rule and not a skill. It never carries rules, skills, rights, hooks or settings, and it never gives an agent a character: an agent keeps its name, key and face, and the style only names the post it fills. `plain` is the default and draws nothing, so with no style chosen everything looks and reads exactly as today.

One style is one small file, `style.json`, with two optional maps. Every key is optional: what a style does not name falls back to the plain word, so a new place or area of ours never breaks a style.

Write your own in five lines, as `~/.fleet/_global/cultures/NAME/style.json`, then pick `NAME` on the Team tab:

```json
{"name": "pirates",
 "places": {"person": "Owner of the Fleet", "chief": "Commodore", "lead": "Captain", "expert": "First Mate", "worker": "Deckhand", "helper": "Cabin Hand"},
 "areas": {"console": "Lookout", "change to main": "Harbour Pilot", "accounts": "Purser", "tasks": "Keeper of the Log"}}
```

`places` are the places on the org chart (person, chief, lead, expert, reviewer, builder, worker, helper, front door). `areas` are words to look for in the area an agent's record names: the one that stands first in that text gives the post, for everybody below the lead. Use posts and ranks, never names of characters, and keep each to one short title.

### Verbs

```sh
fleet culture style list              # the styles that carry a style.json, own ones first, the pick starred
fleet culture style show starfleet    # one style's words, read through the one function
fleet culture style copy starfleet my-own   # a copy in the fleet home to start your own from
fleet culture style use starfleet     # answers the exec `fleet settings set fleet.team_style starfleet`
```

`plain` is always listed and always the default; `fleet culture style use plain` (or no style at all) switches back. A style is picked by the setting `fleet.team_style`, never through `fleet.culture` — a culture carries rules, and a style must not.

### Make your own

Copy a shipped one to start from, then edit the copy in the fleet home. Own ones win over shipped ones of one name, so you can keep the shipped folder untouched.

```sh
fleet culture style copy starfleet middle-earth
$EDITOR "$HOME/.fleet/_global/cultures/middle-earth/style.json"
fleet settings set fleet.team_style middle-earth --because "a style of my own"
```

Switch between them by name, one press or one command, and switch back with `plain` at any time. On the console it is one press on the Team tab of the Agents page, and `fleet team` shows the same pick, because both read the one setting.
