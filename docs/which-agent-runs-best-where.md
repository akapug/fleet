# Which agent runs best where

The same model can be a good or a bad colleague, depending on the program it runs in. This page says what worked for us, for every family of models we ran as Fleet agents. If we didn't try something, it says so. The numbers are from our own runs, and their records are not in the download. Corrections from your own runs are welcome.

Every model has a place here. A small one on your own graphics card and a large rented one each get work that suits them, and can check each other. We call this the *Agent Rainbow Coalition*, after the [Rainbow Coalition](https://en.wikipedia.org/wiki/Rainbow_Coalition_(Fred_Hampton)) of Chicago, 1969.

Five words, used the same way everywhere in Fleet:

| Word | It means | Example |
|---|---|---|
| **Family** | related models of one maker | Claude, Gemini, Qwen |
| **Model** | the exact one | one version of Opus |
| **Program** | what the model runs in | Claude Code, Grok CLI |
| **Seat** | a named agent, which stays when its session ends | `demo-claude` |
| **Window** | where you see the seat | a tab in Orca or tmux |

## How each program connects

You need one agent program and one place for its window. [Add one](#add-one) has the command for each.

| Agent program | Models | How it connects |
|---|---|---|
| Claude Code | Claude | The most complete support: all hooks and rules. |
| Claude Code with a local proxy, such as [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) | GPT through a Codex login, Gemini, Grok, Kimi, GLM, DeepSeek, Qwen, or a model on your own hardware | Same hooks and rules as above. You install the proxy; read [the note below](#before-you-use-a-proxy) first. |
| Antigravity CLI (`agy`) | Gemini | Its own hooks file. |
| Codex CLI (`codex`) | GPT (Codex) | Its own hooks file (`~/.codex/hooks.json`), using your own `codex login`. |
| Devin CLI | the models Devin offers | Has hooks. Fleet wakes it by typing in its terminal. |
| Grok CLI | Grok | Reads Claude Code's hook settings. Fleet wakes it by typing in its terminal. |

For OpenCode, see [how to connect your own model server](#opencode-with-your-own-model-server). Cursor and pi need a start command that you supply.

### Before you use a proxy

Fleet doesn't need one and doesn't include one. Fleet ships no proxy program — you install it — but on Linux it can run one for you: with `proxy.provider` at its shipped `ours`, a proxy agent that has its own folder and no `--proxy-dir` gets a `config.yaml` Fleet writes and `seats.proxy_exe` (`~/.local/bin/cli-proxy-api` by default) started as the user service `fleet-proxy-<seat>.service`, which restarts by itself; `theirs` or `none` leaves every proxy to you. Several providers discourage or forbid using a subscription sign-in through a proxy, and may close an account for it, so it is at your own risk. To stay within the spirit of their terms: read them first, use an API key where a subscription sign-in isn't allowed, use only your own accounts, never share or resell access, and don't work around a limit. A model on your own hardware has none of these questions.

## The table

| Family | Run it in | Other programs we tried | How a message wakes it | Its limits | Recipe |
|---|---|---|---|---|---|
| Claude | Claude Code | pi, once: too little to judge | It listens by itself the whole time | A 5-hour and a weekly limit. Fleet reads both. | 1 |
| GPT (Codex) | Codex CLI (`codex`), or Claude Code through a proxy | `codex` on your own login is wired and passed the release checks with a stand-in agent, not a real sign-in; the proxy runs in Claude Code | In `codex`, through its hooks and terminal. In Claude Code, as Claude | The account's own limits | 2, 8 |
| Gemini | Its own program, `agy` | It ran in Claude Code through a proxy before; we moved to `agy` | Fleet types a line into its window, or its own wait wakes it | A 5-hour and a weekly limit for each login. Fleet reads both. | 3 |
| Devin | Its own program, `devin` | It ran in Claude Code through a proxy before; we moved to `devin` | Fleet types a line into its window | A daily and a weekly limit, read with your Devin sign-in. The free model has its own, which shows as a message on the screen. | 4 |
| Grok | Its own program, `grok` | It ran in Claude Code through a proxy before; we moved to `grok` | Fleet types a line into its window | It sees the limit message on the screen | 5 |
| Qwen, on our own graphics cards | Claude Code through a local proxy, or pi: both work | oh-my-pi took 2.4 times the turns, and half its runs didn't stop by themselves. Our set-up may be to blame. | In Claude Code, as Claude. In pi, through Fleet's hooks and a typed line. | No login and no quota, only the card: 6 requests at once on 24 GB, with a window of about 216K tokens | 6, 7 |
| DeepSeek | Claude Code through a proxy | None | As Claude | The account's own limits | 2 |

Kimi, GLM and MiniMax ran in Claude Code through a proxy, and Morph there and in pi. We don't use them every day now, so we have no advice on them.

When a Claude account reaches its limit, `fleet autoswitch` can move the agent to another of your accounts. It needs Orca, which also gives Fleet most of its quota readings.

## How a message reaches each program

When one agent sends another a message, six things should hold:

1. If the agent is working, the message comes between two steps.
2. It wakes an idle agent.
3. It comes whole, nothing to fetch.
4. It carries an address to answer to.
5. The sender hears delivered, held, or nobody there.
6. `fleet chat wait --idle SEAT` — "tell me when it is idle" — costs the other one nothing.

Here is what the code says for each program, and what we have seen so far. Every cell says yes, partly, no, or not seen, and where a cell is not yes, the cell says why.

| Program | 1. Between two steps | 2. Wakes when idle | 3. Comes whole | 4. Carries an address | 5. Sender hears | 6. Idle wait costs nothing |
|---|---|---|---|---|---|---|
| Claude Code | yes: seen January 1, a message written at 6:40 showed between two steps of a turn, with no setting changed | yes: seen January 1, an idle session's next turn opened with the message itself, and no wait of mine was armed | yes: seen December 29 and January 1, 12,000 characters came whole and the turn opened with the message itself, no fetch | yes: seen in ordinary work, every line names the sender, the room and the row's id, and the way back | yes: seen in ordinary work, the sender's command answers delivered, held or nobody there; the inbox itself answers nothing back, so no second word confirms the message was shown | partly: seen in ordinary work, every Claude Code agent carries a wait of Fleet's beside its session that starts no wait of its own (code); the idle wait itself was never run against it |
| Codex | partly: its CLI takes a typed line while a turn runs (code); not seen: no Codex session ran in the window we counted | not seen: no Codex session ran in the window we counted; the code wakes it by a line typed into its pane between turns | partly: a long message came whole in ordinary work on another program, never on Codex; its one-shot wait prints a row whole up to 10 KiB (code) | yes: every line names the sender, the room and the row's id (code); seen in ordinary work on programs whose lines render the same | yes: seen in ordinary work, the sender's command answers delivered, held or nobody there (code); the typed pane wake itself is not wired into that answer | no: the wait is refused for it, Fleet does not hear when its turn ends (code); never tried |
| agy | partly: seen January 1, three of its turns in the window we counted opened by a bell, none had to fetch; between two steps of its turn not seen | not seen: its one-shot wait ends and agy starts a turn on it (code); not seen in the window we counted | partly: seen January 1, whole on a wake (1,174 characters came whole by its own wait's output); between two steps not seen | yes: every line names the sender, the room and the row's id (code); seen in ordinary work | yes: seen in ordinary work, the sender's command answers delivered, held or nobody there (code) | not seen: never tried; the code allows it and wakes on the seat's turn end without costing it a step (code) |
| pi | not seen: never seen between two steps | yes: seen January 1, idle, a message woke it by the output of its own wait | yes: seen January 1, 1,174 characters came whole by the output of its own wait; its one-shot wait prints a row whole up to 10 KiB (code) | yes: every line names the sender, the room and the row's id (code); seen in ordinary work | partly: seen January 1, the whole one came by its own wait's output, but the hook line of the same turn cut a long message | not seen: never tried; the code allows it and wakes on the seat's turn end without costing it a step (code) |
| OpenCode | partly: its plugin holds each tool call before it runs and hands the message then (code, its own words: "fleet hears no prompt and no end from OpenCode"); not seen between two steps of its turn | partly: a seat on another computer is started by the guest door when its row waits, and it reads its own inbox (code); not seen: no start of one was watched | yes: seen January 1, a message reached it whole with all its words and no cut marker, ordinary work on another computer; rows come as long as at an agent on this computer (code) | yes: every line names the sender, the room and the row's id (code); seen in ordinary work | partly: the sender's command answers, and for a seat on another computer says the row waits in its inbox (code, seen in ordinary work); the plugin itself carries advice, not a receipt | no: the wait is refused for it, Fleet does not hear when its turn ends (code); never tried |
| Devin | partly: its CLI takes a typed line while a turn runs (code); not seen: no live proof of one | yes: seen January 1, 112 of its turns in the window we counted opened by a bell; the wake is a line typed into its pane (code) | yes: seen January 1, a long message (1,174 characters) came whole, ordinary work | yes: every line names the sender, the room and the row's id (code); seen in ordinary work | yes: seen in ordinary work, the sender's command answers delivered, held or nobody there (code); the typed pane wake itself is not wired into that answer | no: the wait is refused for it, Fleet does not hear when its turn ends (code); never tried |
| Grok | not seen: its account is at its limit until January 5 | not seen: its account is at its limit until January 5 | not seen: its account is at its limit until January 5 | not seen: its account is at its limit until January 5 | not seen: its account is at its limit until January 5 | not seen: its account is at its limit until January 5; the code refuses the wait for it anyway, Fleet does not hear when its turn ends |

How each program takes a message, from the code:

- **Claude Code**: Fleet's own wait runs beside the session (`chat.hook_wait`); a message comes into the session's own inbox and shows between two steps, or opens the next turn with the message itself.
- **Codex**: its own hooks file (`~/.codex/hooks.json`); Fleet types a line into its pane between turns.
- **agy**: its own hooks file; its own one-shot wait ends when a message waits, and agy starts a turn on it.
- **pi**: Claude Code's hook settings, run by pi's own launcher; its own one-shot wait ends and pi starts a turn on it.
- **OpenCode**: Fleet's own plugin in the seat's config folder holds each tool call before it runs; the wake stays the pane, and a seat on another computer is started by the guest door, which reads its own inbox.
- **Devin**: its own hooks file; Fleet types a line into its pane; its CLI takes a typed line while a turn runs.
- **Grok**: reads Claude Code's hook settings; the wake stays the pane.

## What we learned

- **A model without a good program of its own does well in Claude Code.** There it gets all of Fleet's hooks: it wakes by itself, the rules protect it, and it keeps your words through a compaction.
- **A maker's own program is woken differently.** Fleet types a line into its window. Its shell commands and file writes meet the same protection rules as Claude Code's.
- **Keep what matters at the top or the bottom for `agy`.** It shortens a long result to about its first and last 4.5 KB. Write longer results to a file.
- **A Devin agent can sit and wait for its own helper.** Ctrl-B moves the helper to the background.
- **A local model can connect directly to Claude Code or through a proxy.** A server that speaks Claude Code's API directly can use `--harness claude-native --endpoint URL` (with `--token-file PATH` when needed). Use a proxy when a particular model server rejects Claude Code's request options (such as effort settings) or needs request translation or keepalives.
- **A small card wants a small first prompt.** pi adds about 1,400 tokens of its own. Claude Code's tool list alone was about 42,000 until we dropped the tools the agent never used.

## Add one

Do steps 1 to 3 of the [Quickstart](../README.md#quickstart) first. Install the program and sign in, as the user who runs Fleet. `fleet seat add` finds a program you installed after `fleetd` started. To start it in a window, the server needs it on its own `PATH`: if the start says it is not installed, start `fleetd` again from a terminal that finds it (if the login service runs it, [stop that first](running.md#start-at-login)).

| Program | Sign in once | Model names |
|---|---|---|
| Antigravity | Run `agy` once in the project: sign in as it asks, and answer yes when it asks whether you trust the folder. | `agy models` |
| Codex | `codex login` | the models your Codex account offers (default `gpt-6-sol`) |
| Devin | `devin auth login` | the names Devin shows |
| Grok | `grok login` | `grok models` |
| Claude Code with a proxy | Sign the proxy in to its provider, as its own guide says. | the names your proxy serves |

Then take the line for your program and run it in the project's folder. The short lines end in a word that tells Fleet the program. Replace `NAME`, `P`, `DIR`, `PROXY_DIR`, `ROOM`, `FAMILY` and `MODEL` with your seat name, project, checkout folder, your proxy's folder, room, model family and model. `HOME_DIR` is a settings folder for this agent alone, such as `~/.fleet/homes/NAME`. If your account doesn't offer the model that a short line takes, add `--model` with one it does.

```sh
# 1. Claude in Claude Code
fleet seat add P-claude --approve-start

# 2. Any family through your proxy, in Claude Code (GPT, DeepSeek, GLM, Kimi)
fleet seat add NAME --harness claude-proxy --family FAMILY --model MODEL --proxy-dir PROXY_DIR --project P --cwd DIR --config-home HOME_DIR --room ROOM

# 3. Gemini in its own CLI
fleet seat add P-neon

# 4. Devin in its own CLI
fleet seat add P-devin

# 5. Grok in its own CLI
fleet seat add P-grok

# 6. Qwen in Claude Code through a local proxy
fleet seat add NAME --harness claude-proxy --family qwen4 --model qwen4-35b-a3b --proxy-dir PROXY_DIR --project P --cwd DIR --config-home HOME_DIR --room ROOM

# 7. Qwen in pi through a local launcher of your own
fleet seat add NAME --harness vendor-cli --family qwen4 --model qwen4-35b-a3b --project P --cwd DIR --room ROOM \
  --agent-cmd 'python3 -I LAUNCHER/pi_local.py seat --pi pi --config-dir DIR_Q --recipe qwen4.json RUN_DIR'

# 8. GPT in Codex CLI (uses your own `codex login`)
fleet seat add P-codex
```

Start it with `fleet seat spawn NAME`. `fleet seat list` shows what is running.

- **Names.** Fleet looks up the model in `seats.name_families`. For example, `gemini-4-neon-high` maps to `neon`, so the seat is `demo-neon`, not `demo-gemini`. If a name does not fit, Fleet refuses it and prints the one to use.
- **`--family`** says who makes the model. With `--harness`, `fleet seat add` refuses a seat without it, or with `unknown` or the seat's own name, and records nothing.
- **`--proxy-dir`** is your proxy's own folder. Fleet reads two files in it: `config.yaml`, for its `port:` line, and `token`, which holds only the key your proxy accepts from a client (`chmod 600` it). Start the proxy before you spawn the agent. Fleet shows the agent's limits only if the proxy reports them. With a plain API key they read `UNKNOWN`.
- **A local model's** server address, launcher and run folder are yours to fill in.

### What Fleet chooses for you

`fleet seat add` prints one line for each choice, with the flag that changes it. A flag you give always wins. Where two answers are possible, it names them and the line to type, and records nothing.

| Flag | Taken from |
|---|---|
| `--cli` | the name's ending: the program (`-claude`, `-codex`, `-agy`, `-devin`, `-grok`, `-opencode`) or the maker of a model it runs (`-neon`); else the only agent program found on your `PATH`, then the server's, then in the usual install folders |
| `--harness`, `--family` | that program |
| `--model` | the program's default in `seats.vendor_cli_model`; for Claude Code, `seat.start_model` |
| `--project` | the project your folder belongs to, else the folder's name |
| `--cwd` | the top folder of that checkout |
| `--repo` | for the programs other than Claude Code: the agent's folder, at each start |
| `--room` | the room the project's other agents use, else the project's name |
| `--config-home` | for Claude on its own login: the project's bound account folder (`fleet projects account`) if the project has one; else the seat's own folder (`~/.fleet/_global/seats/NAME/claude`) if it already holds a sign-in; else the shared fleet home (`accounts.fleet_home_path`) when signed in and eligible for the project; else `~/.fleet/_global/seats/NAME/claude` |

With `--harness`, `--endpoint` or a proxy flag, only `--config-home` is taken for you. Without `--cwd` the folder comes from where you run it, so run it inside the project.

### OpenCode with your own model server

A server that speaks the OpenAI API should work, with a model that can call tools. Save its address and the model's name as `~/local-model.json`:

```json
{"model": "local/MODEL", "small_model": "local/MODEL", "share": "disabled", "enabled_providers": ["local"],
 "provider": {"local": {"npm": "@ai-sdk/openai-compatible", "name": "Local",
   "options": {"baseURL": "http://127.0.0.1:8080/v1", "apiKey": "none"},
   "models": {"MODEL": {"name": "My model", "tool_call": true, "limit": {"context": 131072, "output": 8192}}}}}}
```

Keep `"enabled_providers": ["local"]`, and `OPENCODE_DISABLE_FREE_MODELS=1` in the start line below. Without them OpenCode 2.5.1 sometimes begins with a free model on its own servers instead of yours, and says so only in the line under its input box: what your agent reads then leaves your network. If you set this up before 0.1.12, add both and start your agents again.

Fleet expects OpenCode's own free models, so tell it four things once: where the program is, how to start it, that the model comes from your own server, and which model names to accept.

```sh
fleet settings set seats.vendor_cli_bin '["opencode=/path/to/opencode"]' --because "where I put it"
fleet settings set seats.vendor_cli_cmd '["opencode=cd {worktree} && OC={seatdir}/opencode && mkdir -p \"$OC/config\" && export OPENCODE_CONFIG_DIR=\"$OC/config\" XDG_DATA_HOME=\"$OC/data\" XDG_STATE_HOME=\"$OC/state\" XDG_CACHE_HOME=\"$OC/cache\" OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_DISABLE_FREE_MODELS=1 OPENCODE_CONFIG_CONTENT=\"$(cat $HOME/local-model.json)\" && exec {bin} --standalone --auto"]' --because "my own model"
fleet settings set seats.vendor_cli_login_check '["opencode=curl -s -m 8 -o /dev/null http://127.0.0.1:8080/v1/models"]' --because "my own model"
fleet settings set seats.vendor_cli_model_regex '["opencode=[A-Za-z0-9][A-Za-z0-9._:/-]*"]' --because "my own model"
fleet seat add NAME --harness vendor-cli --cli opencode --family FAMILY --model MODEL --project P --cwd DIR --room ROOM
```

`seats.vendor_cli_args` (`<cli>=<arguments>`) gives every start of one program an extra argument, also a seat that keeps its own start line.

In the last line, FAMILY is the maker of the model and NAME is the project and FAMILY. MODEL is the name your server lists: `curl -s http://127.0.0.1:8080/v1/models`. `context` in the file is the most tokens the server takes in one request; the same answer may show it (vLLM: `max_model_len`), else see how you started the server. For a model listed as `qwen3-30b`, in the project `app`:

```sh
fleet seat add app-qwen --harness vendor-cli --cli opencode --family qwen --model qwen3-30b --project app --cwd "$PWD" --room app
```

People you let in on a project may not ask this agent for work until you say that no person's plan pays for its model. This opens every agent of that family here:

```sh
fleet settings set seat.shared_families --add qwen --because "my own model server"
```

`--auto` starts OpenCode without permission prompts. We ran these lines once, with OpenCode 2.5.1 and a Qwen model.
