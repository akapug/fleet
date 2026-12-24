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

## Use one

Copy the skill folder into the folder where your agent program looks for skills. For a Claude Code agent with its own settings folder:

```sh
mkdir -p "$HOME/.fleet/homes/demo-claude/skills"
cp -R contrib/cultures/newsroom/skills/newsroom "$HOME/.fleet/homes/demo-claude/skills/"
```

Then ask the agent to run `/newsroom`.

`fleet culture list` shows these folders, but `fleet culture use` refuses them in 0.1, because they do not have the `culture.json` file it needs.
