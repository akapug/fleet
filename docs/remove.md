# Stop or remove Fleet

**Just stopping?** Wait for jobs to finish and stop your seats first. Press Ctrl-C in the `fleetd` terminal. If you started the services from `--service`, run `systemctl --user stop fleet-fleetd-current.service fleet-fabd.service` instead — on a Mac, `launchctl bootout gui/$(id -u)/fleet-fleetd-current` and the same for `fleet-fabd`. Even with services enabled, `fab init-local` can leave a separate Fab server running until your next login. Use `ps -ax -o pid,command` to find `fabd --state-root` with your `~/.fab/fabd` path and `serve`. Stop only that process with `kill PID`, replacing `PID` with its number. A later `fab` command starts it again.

**Did `fab init-local` set limits for this computer?** On Linux it does so on a new setup. Run `fab init-local --as none` first, while the server still runs: it takes back the setting and the files `40-fleet-this-computer.conf` and `60-fleet-this-computer.conf` it wrote under `~/.config/systemd/user`. If you also typed the lines with `sudo` that it printed, delete the files named `60-fleet.conf` in the folders under `/etc/systemd/system` that those lines name, then restart the computer.

**Installed with `--service`?** Remove the two services before you delete Fleet's folders. Otherwise they stay behind and try to start a program that is gone. On Linux these lines stop them, turn off their start at login and delete their files, with any change you made through `systemctl --user edit`:

```sh
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
systemctl --user disable --now fleet-fleetd-current.service fleet-fabd.service
rm -f "$units/fleet-fleetd-current.service" "$units/fleet-fabd.service"
rm -rf "$units/fleet-fleetd-current.service.d" "$units/fleet-fabd.service.d"
systemctl --user daemon-reload
```

On a Mac the same flag wrote two LaunchAgents instead; these lines boot them out of your login domain if they are loaded and delete their files:

```sh
agents="$HOME/Library/LaunchAgents"
launchctl bootout "gui/$(id -u)/fleet-fleetd-current" 2>/dev/null
launchctl bootout "gui/$(id -u)/fleet-fabd" 2>/dev/null
rm -f "$agents/fleet-fleetd-current.plist" "$agents/fleet-fabd.plist"
```

**Agents or projects in use?** Then Fleet has also written outside its own folders. `fleet claude-changes` lists these places, says which are there now (`not looked for` where the place holds a `*` or a name of yours), and also lists what Fleet changed in your Claude Code folders. Run it while the server still runs. "That program" is agy for `~/.gemini`, Codex for `~/.codex`, Grok for `~/.grok`, and Devin, Cursor, OpenCode or Grok for `~/.claude`. While such an agent runs, Fleet looks every two minutes and puts a missing one back. A `skills` link that points nowhere counts as none. A name after "to stop it" is a setting: turn it off with `fleet settings set NAME false --because "WHY"`:

Four things are narrower or wider than a row says. An upgrade by the installer writes nothing here, also where a row says upgrade: the `tool guide` blocks are written only by `fleet seat supervise --render-guides --apply`, once you set `culture.tool_guide_frame`. In an Orca account that one of your agents uses, the flag is written also while `precompute.force_all_homes` is off. `.fleet-trash` on a mount is made on Linux only. `fleet seat rerender` needs the seat's name or `--all`.

| Place | When Fleet writes it | How to remove it |
|---|---|---|
| `~/.gemini/config/hooks.json` | an agent of that program is added or starts | delete the entry named `fleet` |
| `~/.codex/hooks.json` | an agent of that program is added or starts | under `hooks`, delete the entries whose `command` starts with `: fleet`; yours stay |
| `~/.gemini/config/rules/fleet-seat-guide.md` | an agent of that program starts, and at each upgrade | `rm ~/.gemini/config/rules/fleet-seat-guide.md` |
| `~/.grok/rules/fleet-seat-guide.md` | an agent of that program starts, and at each upgrade | `rm ~/.grok/rules/fleet-seat-guide.md` |
| `~/.gemini/antigravity-cli/settings.json` | an agent of that program starts: its project folder is marked as trusted | delete your agents' folders from the list |
| `~/.codex/config.toml` | an agent of that program starts: its project folder is marked as trusted | delete your agents' folders from the list |
| `~/.grok/trusted_folders.toml` | an agent of that program starts: its project folder is marked as trusted | delete your agents' folders from the list |
| `~/.gemini/config/skills` | an agent of that program starts, and at each upgrade, only where you have no `skills` there: a link to Fleet's skills; where Codex made that folder itself, one link a skill inside it | `rm ~/.gemini/config/skills` if it is a link into `~/.fleet`, else `find ~/.gemini/config/skills -maxdepth 1 -lname '*/.fleet/*' -delete` |
| `~/.codex/skills` | an agent of that program starts, and at each upgrade, only where you have no `skills` there: a link to Fleet's skills; where Codex made that folder itself, one link a skill inside it | `rm ~/.codex/skills` if it is a link into `~/.fleet`, else `find ~/.codex/skills -maxdepth 1 -lname '*/.fleet/*' -delete` |
| `~/.claude/skills` | an agent of that program starts, and at each upgrade, only where you have no `skills` there: a link to Fleet's skills; where Codex made that folder itself, one link a skill inside it | `rm ~/.claude/skills` if it is a link into `~/.fleet`, else `find ~/.claude/skills -maxdepth 1 -lname '*/.fleet/*' -delete` |
| `~/.codex/AGENTS.md` | each upgrade and `fleet seat supervise --render-guides`: only the block between the file's `tool guide` marks | delete the lines between its `tool guide: begin` and `tool guide: end` mark lines |
| `~/.qwen/QWEN.md` | each upgrade and `fleet seat supervise --render-guides`: only the block between the file's `tool guide` marks | delete the lines between its `tool guide: begin` and `tool guide: end` mark lines |
| `~/.config/opencode/AGENTS.md` | each upgrade and `fleet seat supervise --render-guides`: only the block between the file's `tool guide` marks | delete the lines between its `tool guide: begin` and `tool guide: end` mark lines |
| `~/.devin/AGENTS.md` | each upgrade and `fleet seat supervise --render-guides`: only the block between the file's `tool guide` marks | delete the lines between its `tool guide: begin` and `tool guide: end` mark lines |
| `<project>/.git/config` | `fleet projects add --apply`, and each lane an agent claims | `fleet projects forget NAME --apply` before you remove Fleet: it takes its lines `fab.trunkRef` and `fab.trunkRemote` out, or puts back what stood there before; `git branch -D lane/NAME` takes a lane's lines out with its branch |
| `~/.config/orca/claude-profiles/*` | only once you turn `precompute.force_all_homes` on, then every few minutes, in each Claude account Orca keeps, also one that no agent of yours uses: one flag in its `.claude.json` | nothing: it is Claude Code's own cache, and Claude Code fetches it again (to stop it: `precompute.force_all_homes`) |
| `~/.trash` | cleanup moves old logs and finished work here; they are deleted automatically only once you turn on `trash.reap_apply`, or manually when you run `fleet gc --step trash-reap --apply` with a reviewed dry manifest | look through `gcloop`, `work-gc`, `fleet-disk` and `fleet-cache` in it, then `rm -rf ~/.trash/gcloop ~/.trash/work-gc ~/.trash/fleet-disk ~/.trash/fleet-cache` and, once it is empty, `rmdir ~/.trash`; `fleet-cache` appears only once you declare `disk.trash_path`; the setting stops the server's own cleanup, not a `fab work gc --apply` you run (to stop it: `gcloop.enabled`) |
| `<mount>/.fleet-trash` | the same cleanup, for a file on another disk or mount: the folder is at the top of that mount | look through it, then delete it (to stop it: `gcloop.enabled`) |
| `~/corpus-archive` | only when you run `fleet corpus backup`: copies of your agents' transcripts and your own | delete it if you do not want the copies |
| `~/.cache/fleet/config-backups` | Fleet changes a settings file of an agent program: copies of the file as it was before | delete it if you do not want the copies |
| `~/.agent-browser` | an agent starts and the program `agent-browser` is on this computer: a folder for that agent's web pages, with a link to the logins you saved | Check `~/.agent-browser/namespaces` first. If any name like Fleet's (`a` and 16 hexadecimal digits) is yours, skip this step. Otherwise `find ~/.agent-browser -mindepth 4 -maxdepth 4 -path '*/namespaces/a????????????????/state/sessions' ! -path '*/namespaces/*[!0-9a-f]*/state/sessions' -lname ../../../sessions -delete` removes the links, not the saved logins. To remove all empty folders there too: `find ~/.agent-browser -mindepth 1 -type d -empty -delete` and `rmdir ~/.agent-browser` |
| `~/.local/bin/agent` | only when it is a broken link into `~/.grok`: it then leads to Grok's own `agent` again | nothing: it is Grok's link (to stop it: `incidents.effects_enabled`) |
| `~/.gemini/antigravity-cli/expert-packs` | an `fleet expert build` or `fleet expert rebuild` for an agy seat: the whole pack it keeps beside the ported conversation | `rm -rf ~/.gemini/antigravity-cli/expert-packs` |
| `~/.gemini/antigravity-cli/conversations/*.db` | an `fleet expert build` or `fleet expert rebuild` for an agy seat: the `.db` conversation it ports into agy's own store; the folder and agy's own conversations stay | delete the `.db` files the agy experts' records name (`transcript` in `fleet expert list --json`) |
| `<devin config home>/mcp_config.json` | a Devin seat starts or its hooks are rendered (`fleet seat rerender --hooks --apply`) while `seats.devin_mcp_servers` names servers | under `mcpServers`, delete the entries whose `args` end `--header-file <name>.headers`; `rm <devin config home>/mcp_config.json` only when the file holds nothing else |
| `<devin config home>/<name>.headers` | a Devin seat starts or its hooks are rendered, one per server `seats.devin_mcp_servers` names | delete each `<name>.headers` file beside `mcp_config.json` |
| `~/.config/systemd/user/morph-proxy@<seat>.service.d/http1.conf` | a proxy seat's start or `fleet seat rerender`, for a family `proxy.http1_families` names | `rm ~/.config/systemd/user/morph-proxy@<seat>.service.d/http1.conf`; taking the family out of `proxy.http1_families` removes it at the next rerender |

**Did you connect other computers?** Undo that before you remove Fleet, while its server still runs:

- An agent of another computer that you let in: `fleet seat guest leave SEAT` takes its line out of your `~/.ssh/authorized_keys`. On that computer `~/.local/share/fleet-seat/bin/fleet seat-off` takes its setup off, if it made one.
- A computer that runs your tests: `fab node remove NAME` takes Fab's folder and its line in `authorized_keys` off that computer.

A proxy agent's own proxy runs as the transient user unit `fleet-proxy-<seat>.service` on Linux (`<seat>` the seat's name). It ends with the computer's next restart, or now with `systemctl --user stop fleet-proxy-<seat>.service`.

On Linux the chat rooms can lie in memory, in a folder `/dev/shm/fleet-chat-…`; `readlink ~/.fleet/_global/fleetd-front/chat` prints its name while Fleet is still there. Delete that folder with `rm -rf`, or restart the computer: it is gone then. So are the notes about sent messages in `$XDG_RUNTIME_DIR/fleet-chat-intents`.

In Orca, Fleet can leave a workspace for `~/.fleet/orca-panes` and a short note under a project's name: remove both in Orca. Fleet can also keep the results of push tests in the project's `.git/fleet-push-verdicts`; if that folder is there, you can delete it.

**Uninstalling?** Back up anything you need first. If Fleet's hooks are in your own Claude Code settings (0.1.2 could add them, and so does a folder you list in `door.hook_homes`), take them out while the server still runs: `fleet seat supervise --remove-hooks ~/.claude` shows what would go, and `--apply` at the end does it. Your own hooks stay. A `settings.json.fleet-backup` beside the file is a copy Fleet made before it wrote there; 0.1.2 made none. Removing `~/.fleet`, `~/.fab` and `~/.local/share/fabd` erases chat, tasks and keys. Take any config backup you still need out of the folder named above. Then remove the cache with the lines below. Fleet locks the folder of each lane in `<project>-wt`: copy out what you still need, then `git worktree remove -f -f FOLDER` deletes it with every change you did not commit. Remove the three `export` lines from your shell profile.

The cache holds the server's usage readings, with the names of your accounts. It lies in `~/.cache/fleet`, and on a Mac also in `~/Library/Caches/fleet`. These lines delete the files Fleet makes there, each known by its name, also the config backups, and then the folder once it is empty. A file they don't know stays, and they print where it is:

```sh
for cache in "$HOME/.cache/fleet" "$HOME/Library/Caches/fleet" "${XDG_CACHE_HOME:-/dev/null}/fleet"; do
  if [ -L "$cache" ]; then echo "left, a link: $cache"; continue; fi
  [ -d "$cache" ] || continue
  ( cd "$cache" || exit
    find . -type f | grep -Ex '\./(vitals\.json|usage-reader\.json|native-usage-history\.jsonl|config-backups/([0-9]{8}T[0-9]{6}-[0-9]+__[0-9a-f]+(\.orig)?|\.write(-[0-9a-f]+)?\.lock)|chat-intents/([0-9a-f]{32}|\.tmp-[0-9]+)|printed-rings/[0-9a-f]{16}(\.tmp)?)' |
      while IFS= read -r made; do rm -f "$made"; done
    rmdir config-backups chat-intents printed-rings fab-ask-overlay 2>/dev/null )
  rmdir "$cache" 2>/dev/null || { echo "left, not made by Fleet:"; find "$cache" -mindepth 1 ! -type d; }
done
```

**Did you arm the guard with `fab work install-guard`?** Its hooks stay in the project, and without Fleet they refuse every commit and push. Run these lines in each project's main folder. They move Fleet's hooks into the folder they print and put your original hooks back. If you wrote another hook of the same name, it stays and the original keeps its `.fab-user` name. A `.replaced` file is the last copy Fleet kept when a guard hook differed from what that release would write, for example after an edit or a settings change. These lines leave it alone.

```sh
( CDPATH='' cd .git/hooks || exit 1
  chmod u+w . || exit 1
  saved=$(mktemp -d ./fleet-hooks.XXXXXX) || exit 1
  printf 'Keeping guard hooks in %s/%s\n' "$PWD" "$saved"
  for hook in pre-commit pre-merge-commit commit-msg pre-push post-commit; do
    [ ! -L "$hook" ] || continue
    if [ -f "$hook" ] && head -n 8 "$hook" | grep -q '^# fab work managed hook:'; then
      mv "$hook" "$saved/" || exit 1
    fi
    if [ ! -e "$hook" ] && [ -f "$hook.fab-user" ]; then
      mv -n "$hook.fab-user" "$hook" || exit 1
    fi
  done ) &&
git config --unset fab.guard.profile
```

If the project keeps its hooks in a folder Git tracks (`core.hooksPath`), check for `.git/fab-hooks` too. If it exists, remove the lines in your tracked hooks that call it, then move the whole folder into a new, empty folder outside the project. Look through it for your own hooks, including `.fab-user` and `.replaced` files, and keep anything you need.

If `git config merge.jsonl-keyed.driver` names a `fleetd`, unset it too.