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

[arc](arc/skills) holds our working skills (38 skills for building, debugging, cross-family review, melds, planning, prose cleanup, [/hillclimb](arc/skills/hillclimb/SKILL.md), and [/inference-optimisation](arc/skills/inference-optimisation/SKILL.md), MIT by Sybil Solutions contributors with our corrections). Add missing skills to Fleet's shared skills hub without replacing files, folders or links. Run `(set -e; hub="$HOME/.fleet/_global/skills-hub"; src="${FLEET_ARTIFACT_ROOT:?}/live/contrib/cultures/arc/skills"; mkdir -p "$hub"; for d in "$src"/*; do test -f "$d/SKILL.md"; dst="$hub/${d##*/}"; [ -e "$dst" ] || [ -L "$dst" ] || ln -s "$d" "$dst"; done)`, or copy one folder as shown below.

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
