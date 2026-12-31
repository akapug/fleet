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

Fleet doesn't need one and doesn't include one. Several providers discourage or forbid using a subscription sign-in through a proxy, and may close an account for it, so it is at your own risk. To stay within the spirit of their terms: read them first, use an API key where a subscription sign-in isn't allowed, use only your own accounts, never share or resell access, and don't work around a limit. A model on your own hardware has none of these questions.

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

## What we learned

- **A model without a good program of its own does well in Claude Code.** There it gets all of Fleet's hooks: it wakes by itself, the rules protect it, and it keeps your words through a compaction.
- **A maker's own program is woken differently.** Fleet types a line into its window. Its shell commands and file writes meet the same protection rules as Claude Code's.
- **Keep what matters at the top or the bottom for `agy`.** It shortens a long result to about its first and last 4.5 KB. Write longer results to a file.
- **A Devin agent can sit and wait for its own helper.** Ctrl-B moves the helper to the background.
- **A local model can connect directly to Claude Code or through a proxy.** A server that speaks Claude Code's API directly can use `--harness claude-native --endpoint URL` (with `--token-file PATH` when needed). Use a proxy when a particular model server rejects Claude Code's request options (such as effort settings) or needs request translation or keepalives.
- **A small card wants a small first prompt.** pi adds about 1,400 tokens of its own. Claude Code's tool list alone was about 42,000 until we dropped the tools the agent never used.

## Add one

Do steps 1 to 3 of the [Quickstart](../README.md#quickstart) first. Install the program and sign in, as the user who runs Fleet. `fleet seat add` finds a program you installed after `fleetd` started. To start it in a window, the server needs it on its own `PATH`: if the start says it is not installed, start `fleetd` again from a terminal that finds it.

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

# 6. Qwen in Claude Code through a local proxy; CLAUDE_CODE_SUBAGENT_MODEL is what keeps its helpers on the same card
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

Fleet expects OpenCode's own free models, so tell it four things once: where the program is, how to start it, how to see that the server answers, and which model names to accept.

```sh
fleet settings set seats.vendor_cli_bin '["opencode=/path/to/opencode"]' --because "where I put it"
fleet settings set seats.vendor_cli_cmd '["opencode=cd {worktree} && OC={seatdir}/opencode && mkdir -p \"$OC/config\" && export OPENCODE_CONFIG_DIR=\"$OC/config\" XDG_DATA_HOME=\"$OC/data\" XDG_STATE_HOME=\"$OC/state\" XDG_CACHE_HOME=\"$OC/cache\" OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_DISABLE_FREE_MODELS=1 OPENCODE_CONFIG_CONTENT=\"$(cat $HOME/local-model.json)\" && exec {bin} --standalone --auto"]' --because "my own model"
fleet settings set seats.vendor_cli_login_check '["opencode=curl -s -m 8 -o /dev/null http://127.0.0.1:8080/v1/models"]' --because "my own model"
fleet settings set seats.vendor_cli_model_regex '["opencode=[A-Za-z0-9][A-Za-z0-9._-]*"]' --because "my own model"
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
