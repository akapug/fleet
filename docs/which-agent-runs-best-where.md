# Which agent runs best where

The same model can be a good or a bad colleague, depending on the program it runs in. This page says what worked for us, for every family of models we ran as Fleet agents. If we didn't try something, it says so. Corrections from your own runs are welcome.

*Family*, *model*, *program*, *seat* and *window* mean what [the README](../README.md#works-with) says they mean.

## The table

| Family | Run it in | Other programs we tried | How a message wakes it | Its limits | Recipe |
|---|---|---|---|---|---|
| Claude | Claude Code | pi, once: too little to judge | It listens by itself the whole time | A 5-hour and a weekly limit. Fleet reads both. | 1 |
| GPT (Codex) | Claude Code through a proxy | Its own program: not tried as a lasting seat | As Claude | The account's own limits | 2 |
| Gemini | Its own program, `agy` | It ran in Claude Code through a proxy before; we moved to `agy` | Fleet types a line into its window, or its own wait wakes it | A 5-hour and a weekly limit for each login. Fleet reads both. | 3 |
| Devin | Its own program, `devin` | It ran in Claude Code through a proxy before; we moved to `devin` | Fleet types a line into its window | A daily and a weekly limit, read with your Devin sign-in. The free model has its own, which shows as a message on the screen. | 4 |
| Grok | Its own program, `grok` | It ran in Claude Code through a proxy before; we moved to `grok` | Fleet types a line into its window | It sees the limit message on the screen | 5 |
| Qwen, on our own graphics cards | Claude Code through a local proxy, or pi: both work | oh-my-pi took 2.4 times the turns, and half its runs didn't stop by themselves. Our set-up may be to blame. | In Claude Code, as Claude. In pi, through Fleet's hooks and a typed line. | No login and no quota, only the card: 6 requests at once on 24 GB, with a window of about 216K tokens | 6, 7 |
| DeepSeek | Claude Code through a proxy | None | As Claude | The account's own limits | 2 |

Kimi, GLM and MiniMax ran in Claude Code through a proxy, and Morph there and in pi. We don't use them every day now, so we have no advice on them.

**Before you use a proxy**, read [the note in the README](../README.md#works-with). Some providers don't allow a subscription sign-in there.

## What we learned

- **A model without a good program of its own does well in Claude Code.** There it gets all of Fleet's hooks: it wakes by itself, the rules protect it, and it keeps your words through a compaction.
- **A maker's own program is woken differently.** Fleet types a line into its window. Its shell commands and file writes meet the same protection rules as Claude Code's.
- **Keep what matters at the top or the bottom for `agy`.** It shortens a long result to about its first and last 4.5 KB. Write longer results to a file.
- **A Devin agent can sit and wait for its own helper.** Ctrl-B moves the helper to the background.
- **A local model needs a proxy between it and Claude Code.** Claude Code sends effort settings that some model servers refuse, and gives up after 300 seconds without a byte. The proxy translates the first and keeps the line alive.
- **A small card wants a small first prompt.** pi adds about 1,400 tokens of its own. Claude Code's tool list alone was about 42,000 until we dropped the tools the agent never used.

## The recipe lines

Replace `NAME`, `P`, `DIR`, `PROXY_DIR`, `ROOM`, `FAMILY` and `MODEL` with your seat name, project, checkout folder, your proxy's folder, room, model family and model. Claude Code seats need `--config-home HOME_DIR` and a first sign-in; see section 5 of the [install guide](install.md#5-add-an-agent).

```sh
# 1. Claude in Claude Code
fleet seat add NAME --harness claude-native --family claude --project P --cwd DIR --config-home HOME_DIR --room ROOM

# 2. Any family through your proxy, in Claude Code (GPT, DeepSeek, GLM, Kimi)
fleet seat add NAME --harness claude-proxy --family FAMILY --model MODEL --proxy-dir PROXY_DIR --project P --cwd DIR --config-home HOME_DIR --room ROOM

# 3. Gemini in its own CLI
fleet seat add NAME --harness vendor-cli --cli agy --family gemini --model gemini-4-neon-high --project P --cwd DIR --room ROOM

# 4. Devin in its own CLI
fleet seat add NAME --harness vendor-cli --cli devin --family devin --model swe-2-flash --project P --cwd DIR --room ROOM

# 5. Grok in its own CLI
fleet seat add NAME --harness vendor-cli --cli grok --family grok --model grok-4.7 --project P --cwd DIR --room ROOM

# 6. Qwen in Claude Code through a local proxy; CLAUDE_CODE_SUBAGENT_MODEL is what keeps its helpers on the same card
fleet seat add NAME --harness claude-proxy --family qwen4 --model qwen4-35b-a3b --proxy-dir PROXY_DIR --project P --cwd DIR --config-home HOME_DIR --room ROOM

# 7. Qwen in pi through a local launcher of your own
fleet seat add NAME --harness vendor-cli --family qwen4 --model qwen4-35b-a3b --project P --cwd DIR --room ROOM \
  --agent-cmd 'python3 -I LAUNCHER/pi_local.py seat --pi pi --config-dir DIR_Q --recipe qwen4.json RUN_DIR'
```

### OpenCode with your own model server

Any server that speaks the OpenAI API works. Save its address and the model's name as `~/local-model.json`:

```json
{"model": "local/MODEL", "small_model": "local/MODEL", "share": "disabled",
 "provider": {"local": {"npm": "@ai-sdk/openai-compatible", "name": "Local",
   "options": {"baseURL": "http://127.0.0.1:8080/v1", "apiKey": "none"},
   "models": {"MODEL": {"name": "My model", "tool_call": true, "limit": {"context": 131072, "output": 8192}}}}}}
```

Fleet expects OpenCode's own free models, so tell it four things once: where the program is, how to start it, how to see that the server answers, and which model names to accept.

```sh
fleet settings set seats.vendor_cli_bin '["opencode=/path/to/opencode"]' --because "where I put it"
fleet settings set seats.vendor_cli_cmd '["opencode=cd {worktree} && OC={seatdir}/opencode && mkdir -p \"$OC/config\" && export OPENCODE_CONFIG_DIR=\"$OC/config\" XDG_DATA_HOME=\"$OC/data\" XDG_STATE_HOME=\"$OC/state\" XDG_CACHE_HOME=\"$OC/cache\" OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_CONFIG_CONTENT=\"$(cat $HOME/local-model.json)\" && exec {bin} --standalone --auto"]' --because "my own model"
fleet settings set seats.vendor_cli_login_check '["opencode=curl -s -m 8 -o /dev/null http://127.0.0.1:8080/v1/models"]' --because "my own model"
fleet settings set seats.vendor_cli_model_regex '["opencode=[A-Za-z0-9][A-Za-z0-9._-]*"]' --because "my own model"
fleet seat add NAME --harness vendor-cli --cli opencode --family FAMILY --model MODEL --project P --cwd DIR --room ROOM
```

`--auto` starts OpenCode without permission prompts. We ran these lines once, with OpenCode 2.5.1 and a Qwen model.

The proxy's folder (`--proxy-dir`) holds its `config.yaml` and `token`, as section 5 of the install guide describes. The local model server's URL, its launcher path and run directory are yours to fill in. `fleet seat spawn NAME` starts the seat after its add, and `fleet seat list` shows what is running.
