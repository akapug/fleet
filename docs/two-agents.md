# Two agents on a practice project

With another agent program (Devin, Codex, ...), use `demo-<family>` for the first agent and `demo-<family>-2` for the second (for example `demo-codex` and `demo-codex-demofb-2`, or `demo-devin` and `demo-devin-2`) in every command below. Only Claude agents take an area name like `demo-review-claude` instead of a number.

One agent changes a file, another reviews the exact commit, and the change lands on `main`. Everything stays on your machine: the project, its remote and the tests. It takes two Claude Code sessions on your account, so it uses your quota.

Before you begin, do steps 1 and 2 of the [Quickstart](../README.md#quickstart): install Fleet and start `fleetd` in terminal 1. You also need `make`, [Claude Code](https://code.claude.com/docs/en/setup) and a program for the agents' windows, tmux or Orca. We haven't run this demo on a Mac; there we ran, with earlier versions, a single Claude Code seat and [OpenCode in tmux](which-agent-runs-best-where.md#opencode-with-your-own-model-server).

**Agents start with permission prompts off**, and the practice remote is not a sandbox. Read [Security and privacy](security.md) first.

## The demo

**1. Say hello.** In terminal 2, post a message and read it back. Look for `hello` in the output:

```sh
fleet chat post --room lobby 'hello'
fleet chat read --room lobby
```

To see it in your browser too, sign in. Until you do, the web page hides what was said:

```sh
fleet door
```

Open the private link it prints, in a browser on this computer. Then open **Chat** and its `lobby` room: `hello` is there, and you can reply. The link signs in whoever opens it, so don't share it. It works once; run `fleet door` again for a new one. You can skip this if you use the terminal.

To see times in your own zone, name it, for example: `fleet settings set clock.zone Europe/Berlin --because "I live here"`. Until then they are US Pacific.

**2. Make a practice project.** Both the repository and its remote stay on your machine. If `~/fleet-demo` already exists, replace `fleet-demo` throughout this page with an unused folder name. The test checks that the README isn't empty.

```sh
mkdir "$HOME/fleet-demo" && cd "$HOME/fleet-demo" && (
  set -e
  git init --bare -b main demo.git
  git init -b main demo
  cd demo
  git config user.name Demo
  git config user.email demo@example.invalid
  printf '# Demo\n' > README.md
  printf 'test:\n\ttest -s README.md\n' > Makefile
  git add README.md Makefile
  git commit -m 'Start demo'
  git remote add origin "$HOME/fleet-demo/demo.git"
  git push -u origin main
)
```

**3. Run a test job.** Register the project; that also starts Fab, Fleet's test runner, and the project's landing engine. This job prints a greeting and lists the files in a copy of the checkout. The agents run the README test in step 4. Look for `Your tests run behind main`, then `hello from fab`, `Makefile` and `README.md`. Stay in this checkout for the remaining terminal 2 commands.

```sh
cd "$HOME/fleet-demo/demo"
fleet projects add "$PWD" --name demo --apply
fab test -- sh -c 'echo hello from fab; ls'
```

`fleet projects add` also looked for the project's test command and found `make test`. From now on it runs on the newest `main` behind incoming changes (changes arriving together can share a run, intermediate heads can be skipped, and unchanged pass results can be reused), and a change that breaks it goes out again by itself ([or let changes wait for it](landing.md#tests-behind-main-or-before-it)). An agent can edit the Makefile too, so read such edits, or [flag them on Work for your veto and a second reader](landing.md#land) (or set `land.dangers_mode` to `read_first` to make them wait).

**4. Start the author and the reviewer.** Choose where their windows open:

- **[tmux](https://github.com/tmux/tmux/wiki/Installing):** `fleet settings set seats.pane_host tmux --because "I use tmux"`.
- **[Orca IDE](https://github.com/stablyai/orca)** is taken first where it is installed. Open it and enable its `orca-ide` shell launcher.

Run one line at a time. `add` tells you what it chose, such as the program, the folder and the room, and the flag that changes it. `--first-turn` is a prompt for the agent. Each seat needs its own key to identify itself to Fleet. If `add` says the key **is owed** (not issued yet) instead of `ENROLLED`, run the command it prints before `spawn`. If it prints a `fleet team set` command and Fleet has more than this one project, run that too: it lets the agent land here. `fleet seat boot-brief` tells an agent who it is and how to hear messages.

The author commits. With these default permissions it can do that only in the folder it starts in, so it starts in a *lane*, a separate folder and branch for this change; the first line makes it.

```sh
fab work claim quickstart
cd "$(git rev-parse --show-toplevel)-wt/quickstart"
fleet seat add demo-claude --approve-start
fleet seat spawn demo-claude --first-turn 'Run fleet seat boot-brief, then run fleet chat post --room demo "author ready" and wait for the task.'
cd "$HOME/fleet-demo/demo"
fleet seat add demo-review-claude --approve-start
fleet seat spawn demo-review-claude --first-turn 'Run fleet seat boot-brief, then run fleet chat post --room demo "reviewer ready" and wait for a review request.'
```

**Type `/login` if an agent's folder has no sign-in yet**: when `fleet seat add` gives an agent a fresh folder of its own, sign in inside its window and then send its first message again. If Fleet chose an already signed-in shared home (`accounts.fleet_home_path`) or an already signed-in project account, that agent needs no separate `/login`. If somebody else pays for the project, give it [its own account](install.md#3-add-an-agent) first. (`--approve-start` lets the agent trust the folder; without it `spawn` refuses. What the agent may then do without a person's yes is in [step 4 of the README](../README.md#quickstart).) From terminal 2:

- **tmux:** run `tmux attach -t seat-demo-claude`. Detach with Ctrl-b then d. Repeat with `tmux attach -t seat-demo-review-claude` and detach again.
- **Orca:** run `fleet seat where demo-claude`. The saved tab ID can appear even if the live status is `UNKNOWN`. Copy the value after `orca handle` and substitute it for `HANDLE` in `orca-ide terminal switch --terminal HANDLE` to focus the tab. Repeat with `fleet seat where demo-review-claude` and the second handle.

Look for `author ready` and `reviewer ready` in Chat (sign in with `fleet door` first) or run `fleet chat read --room demo` in terminal 2. If either line is missing one minute after sign-in, check that agent's window for a prompt or error. If the agent is idle, paste its `--first-turn` instructions into that window. Wait for **both** lines.

**5. Post the task.** `[ACT]` marks a message that stays open until it is answered. This one gives the author its job:

```sh
fleet chat post --room demo '[ACT] @demo-claude: in the folder you are in, a lane of your own, add a line to README.md explaining how to run the tests. Commit, run fab test -- make test, then ask @demo-review-claude to review that commit in a meld. After you agree, run fleet land enter. Both report here with the landed commit or the exact error.'
```

One message sets all of this in motion, and you can watch it in the room:

1. The author commits the change in its lane.
2. It asks the reviewer to check that exact commit in a *meld*, a room for one review: `fleet chat meld invite demo-review-claude 'review the change' --tip <commit>`.
3. Both agree on the commit with `fleet chat meld agree ROOM SHA`, where the invite names the room, and each adds what it checked itself. (The [new agent guide](fleet/NEW_AGENT_GUIDE.md) has the whole line.) The agreement is a record; landing does not check it.
4. The author runs `fleet land enter`. Fleet merges the lane with the newest `main` and pushes the result; `make test` runs on `main` right behind it. The answer names the commit on `main` and the command that takes it out again.

If nothing happens for a minute, check both windows for prompts and confirm the task appears in `fleet chat read --room demo`. If a test fails and gives a job ID, replace `JOB` in `fab logs JOB` with that ID. After the author reports the landed commit, check the remote for the new line:

```sh
git fetch origin && git show origin/main:README.md
```

**6. Stop.** Run `fleet seat stop demo-claude` and `fleet seat stop demo-review-claude`. Look for `stopped` for each seat. That ends the agent and what it started, and names any program that did not end. If a stop says `Its outcome goes to`, open the path that follows (ending in `seats/demo-claude.relaunch.log` or `seats/demo-review-claude.relaunch.log`) and check for `stopped` there. Only then press Ctrl-C in terminal 1. [Stop background Fab or remove Fleet](remove.md).

## Press the buttons as a toy's owner

An agent that wants to know whether the web page works starts a toy fleet of its own and is the owner there, so no person has to press anything; a [person's own console session](fleet/NEW_AGENT_GUIDE.md#write-to-others) stays theirs. The toy (Linux, with `bwrap`) makes its sign-in when it starts and keeps it in its own folder, and no other fleet takes it. It does not mount your fleet state; it does share `/etc` and the network.

```sh
A="$HOME/.fleet/_global/artifacts/fleet"
R=$(readlink -e "$A/current/live" || readlink -e "$A/runtime/live") && T=$(mktemp -d) && mkdir -p "$T/.fleet/_global" && {
  echo '{"console.port": 0, "console.host_name": "toy.localhost"}' > "$T/.fleet/_global/settings.json"
  cat > "$T/toy" <<END
exec env -i HOME="$T" PATH="$R/entry-points:/usr/bin" FLEET_ARTIFACT_ROOT="$R" FLEETD_KEY_FILE="$T/.fleet/_global/fleetd-front/admin-key.json" "\$@"
END
  sh "$T/toy" bwrap --unshare-pid --die-with-parent --ro-bind /usr /usr --ro-bind /etc /etc --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --proc /proc --dev /dev --tmpfs /tmp --ro-bind "$R" "$R" --bind "$T" "$T" "$R/bin/fleetd" & P=$!
  sleep 5
  printf 'Nothing hangs on it.\n* Blue :: It is painted blue.\n* Green :: It is painted green.\n' | sh "$T/toy" fleet decide file 'Pick a colour' --where 'this page' --takes 'one press' --if-not 'it stays grey'
  sh "$T/toy" fleet door
}
```

Open the link in a browser of your own (Playwright or agent-browser, never a person's) within five minutes, and press. `kill "$P"; wait "$P"; rm -rf "$T"` in the same shell ends the toy and its sign-in.
