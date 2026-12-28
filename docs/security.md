# Security and privacy

What Fleet may do on your machine, what it writes, who can reach it and what it sends.

## What an agent may do

**Agents start with permission prompts off.** How a Claude Code agent starts depends on one thing: whether you have accepted Claude Code's own page about skipped permission prompts in that agent's settings folder. Fleet never accepts it for you.

- **Not accepted**, as in every new folder: Fleet starts it with `--allowedTools`, the list in `seat.dont_ask_tools`, and `--permission-mode dontAsk`. It may read and edit files and run `fleet`, `fab`, everyday `git` and a few reading commands such as `ls` and `grep`. Claude Code refuses everything else and asks nobody. `fleet settings get seat.dont_ask_tools` prints the list. It is not a sandbox: `fab` runs any command as a job.
- **Accepted**, or when Fleet cannot read the answer in that folder: Fleet starts it with `--permission-mode bypassPermissions`. It can run any command you can.

Other agent programs start with their own no-approval flags and can run any command you can. To be asked first in Claude Code: `fleet settings set seat.launch_permission_mode manual --because "ask me first"`. A `--permission-mode MODE` in an agent's own start line replaces that setting, but not the rule above, and not a stricter mode that `seats.role_traits` gives the agent. Hook rules catch accidents. They are not a sandbox, so run Fleet only where you would run the agent itself.

[Hook rules](../rules/README.md) are checks that Fleet runs before an agent acts. They stop a forced push to `main`, a hard reset that loses work, or a private key sent to a website, among others. The agent reads why, and what to do instead. Some are on by default and the rest are opt-in.

## What it writes

Fleet keeps its data in `~/.fleet`, Fab's in `~/.fab` and a cache in `~/.cache/fleet`. Each lane gets a folder in `<project>-wt`, beside your project. It also writes hooks and settings into each seat's Claude Code settings folder. [This page](what-fleet-changes-in-claude-code.md) lists every change, and `fleet claude-changes` compares most of them with your machine. Some files lie elsewhere: agy agents write in `~/.gemini`, Codex agents in `~/.codex`, Grok agents in `~/.grok`, Devin, Cursor, OpenCode and Grok agents link `~/.claude/skills` where you have none, `fleet projects add --apply` and each lane write in the project's `.git/config`, `--service` writes two systemd user units, and cleanup moves old files to `~/.trash`, or to `.fleet-trash` at the top of their own disk. [Stop or remove Fleet](remove.md) lists each place and how to undo it.

## Who can reach it

The server uses a private socket file. The console and sign-in page listen on `127.0.0.1` only, by the name `fleet-HOST.localhost`, which your browser keeps on this machine. Anyone who can log in to the same machine can open the console and see names, titles, states and counts. What was said, run and written stays hidden until you sign in. If you use Tailscale, you can open the console to devices you name (`console.tailnet_bind` and `console.tailnet_peers`); it is off until you do, and those devices see no more than that until you enroll one for sign-in (`console.owner_devices`) or name your Tailscale login (`console.owner_logins`), see [Read the console from your laptop](other-computers.md#read-the-console-from-your-laptop). Access from your own network (`console.lan_name`) is also off by default. Enable it only on a trusted network: the read-only page sends your session cookie over plain HTTP.

**Signing in.** `fleet door` prints a private link that signs in whoever opens it. It works once and uses its own port, not 7433. Every program that runs as your user can ask for such a link too, your agents included. Fleet's guide tells agents never to use a person's console session, but nothing stops one.

**Keys.** The administrator key and each agent's key are files that only your user can read, under `~/.fleet/_global`.

## What leaves the machine

Your agent programs talk to their own providers. Fleet asks those providers how much quota you have left, using the sign-ins on your machine. Where a Claude sign-in is about to run out and Orca reports its account as not in use, or can't read its quota, Fleet sends one short request to Haiku from it, at most every 30 minutes. That uses a little quota and renews the sign-in in the folder that holds it: Orca's, one in `~/.claude-homes`, or your own `~/.claude` (to stop it: `fleet settings set usageread.keepalive_client '' --because "no keepalive"`). Fleet says so once in the `alerts` room, before the first one. Git pushes, Fab jobs on machines you add, and phone messages go where you set them up to go. So do voice calls. If you let the console send notifications to a browser (`console.push_enabled`, off by default), they go through the push service of that browser's maker. Fleet sends no usage reports about you, and it starts your agents with Claude Code's telemetry off, unless you [leave one out](what-fleet-changes-in-claude-code.md#environment-variables).

A downloaded Fleet doesn't look for new releases by itself. `fleet upstream-watch run`, by hand or on a timer, asks GitHub, npm and the makers' sites about the programs Fleet works with. When you add a project, it runs your install and test commands before it asks about them, also when you only want to see what it would set. They run as your user, with your environment and your network, in a temporary copy of `main`. That copy is not a sandbox: the commands can fetch packages and do whatever you can do. If you connected another machine to Fab, your code can go there. If the remote is on a public host, it asks that host once, without a login, whether everybody can read the repository.

## Voice calls

**Recordings.** The console records no voice calls until you set this up. When you set `console.voice_stt` to `parakeet` and name a transcription server in `console.voice_stt_url`, the console keeps your last 20 recordings on disk, each with its transcript. They are in `~/.fleet/_global/fleetd-front/console/voice-turns`, in files that only your user can read. A recording the server could not transcribe is not kept unless you set `console.voice_stt_keep_failed` to `true`, and with no server named the console writes none. To keep none, run `fleet settings set console.voice_stt_keep_turns 0 --because "no recordings"`. The console then keeps no new ones, and deletes the old ones at its next start or the next voice request. If it cannot read your settings, it deletes nothing.

**Where your voice goes.** Your recordings go to the transcription server you name. While you speak, short pieces also go to `console.voice_eot_url`, to tell when you have finished. If that is empty and the server's address ends in `/v1/audio/transcriptions`, they go to `/v1/audio/eot` there. If you set `console.voice_front_url`, your words and a summary of your agents' work go to the model there. If you set `console.voice_tts` to `kokoro`, the text of each reply goes to the speech server in `console.voice_kokoro_url`. All these addresses are empty until you fill them in. If you turn on `console.voice_browser_speech`, your browser does the speech recognition instead, and some browsers send the sound to their maker. Until you do one of these, the call takes typed words and shows replies as text. To switch a part off, set `console.voice_stt` or `console.voice_tts` to `none`; with both `none` there is no voice button.
