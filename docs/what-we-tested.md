# What we tested

The numbers, the edge cases and the known gaps behind a release. Each number comes from one machine, so take it as an example. The records of these runs are not in the download. Where a line names an older release, we have not repeated it on the newest one.

## Memory

On a fresh install of 0.1.9 on Linux the server used 141 MB two minutes after its start, and as much five minutes later. It grows with your history, and we don't know where it levels off. Our own server, with months of work and some thirty agents, uses about 2.1 GB.

## On a Mac

On one Mac with Apple silicon we ran 0.1.10: install, server, console, chat, one local test job, landing, and the update from 0.1.9. Claude Code took one turn there with Fleet's hooks; a model we run ourselves answered it. What a Mac lacks: [macOS notes](install.md#macos-notes).

One real test job ran on a Mac through Fab and passed, before this release. We have not tried a Mac that goes to sleep, or a lost connection.

With the public files of 0.1.11 we then ran two Claude Code agents there that Fleet started, each in its own tmux window, answered by a model we run ourselves (tmux was Homebrew's package, unpacked into the test folder). A message woke the idle one. One was stopped and brought back, and got what had been sent to it meanwhile. We stopped the server, and later killed it: the agents stayed in their windows, nothing started the server again by itself, and after we started it they answered. An answer took between 6 seconds and 4 minutes; Fleet waits up to five minutes between two wakes of an idle agent. Each agent was shown a message twice, not once.
## On another computer

An agent on another computer can be a full member of your Fleet. You let it in with one command, `fleet seat guest join`, and it runs a short setup once. Then it gets its messages by itself and can ask for its branch to be landed, and for tests once you give it that right. [How](other-computers.md#if-they-have-an-agent-of-their-own-a-guest-seat). We have seen this with OpenCode on two Linux computers of ours. We have not yet seen Claude Code do it on another computer. For 0.1.10 we ran the steps once more with a stand-in for the agent, on one computer: it answered a message, took a task, ran a test job and landed a change.

A computer that only runs tests needs no agent. We brought in fresh virtual machines with Ubuntu with [`fab node add`](more-machines.md), ran jobs there and took them out again. All of Fleet's own tests ran once on such a machine, with 8 cores and 16 GB, in 35 minutes. Some failed there, most because the small machine was too slow for their time limits; we changed the limits and have not run them all there again.

Before it takes a computer, Fab says [what it is good for](which-computer.md). On 30 December 2026 we ran that on five fresh virtual machines, from 3 GB to 272 GB of memory: the smallest was refused as a thin client, and the other four were set up with one yes, ran a job, and had nothing of Fab's left on them afterwards. Its rules give about what we had set by hand on our own six machines. On one of the four, with swap on, the swap setting was made with that yes and was back at 60 after the machine was taken out. We have not run it on a rented server or a real old office PC of somebody else.

## Going back

On Linux we went back from 0.1.10 to 0.1.9 and forward again with `fleet-upgrade`: the chat, a setting and an agent's record were there each time. [How](running.md#upgrade-or-go-back).

## Known gaps

- There are prebuilt files for Linux on x86-64 and for Macs with Apple silicon. For another machine, [build from source](build-from-source.md).
- On a Mac we have not tried an Intel processor, going back to an older release, or an agent on a Claude account; agents there were answered by a model we run ourselves. The LaunchAgents that `install --service` writes were checked as files, not loaded by launchd.
- On Linux, `fleet seat stop` also ends a program that cut itself loose from its agent, when the agent itself still runs and that program still carries what the agent's start gave it. A shared server (the Fleet server, Fab, sccache, a tmux server, gpg-agent, or an ssh ControlMaster) goes on, and the stop names it. A program that cleared its environment, or one left by an agent that had already ended or has no window, can go on unnamed. On a Mac such a program can go on.
