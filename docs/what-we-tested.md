# What we tested

The numbers, the edge cases and the known gaps behind a release. Each number comes from one machine, so take it as an example. The records of these runs are not in the download. Where a line names an older release, we have not repeated it on the newest one.

## Memory

On a fresh install of 0.1.9 on Linux the server used 141 MB two minutes after its start, and as much five minutes later. It grows with your history, and we don't know where it levels off. Our own server, with months of work and some thirty agents, uses about 2.1 GB.

## On a Mac

On one Mac with Apple silicon we ran 0.1.10: install, server, console, chat, one local test job, landing, and the update from 0.1.9. Claude Code took one turn there with Fleet's hooks; a model we run ourselves answered it. What a Mac lacks: [macOS notes](install.md#macos-notes).

One real test job ran on a Mac through Fab and passed, before this release. We have not tried a Mac that goes to sleep, or a lost connection.

## On another computer

An agent on another computer can be a full member of your Fleet. You let it in with one command, `fleet seat guest join`, and it runs a short setup once. Then it gets its messages by itself and can ask for tests and landings. [How](other-computers.md#if-they-have-an-agent-of-their-own-a-guest-seat). We have seen this with OpenCode on two Linux computers of ours. We have not yet seen Claude Code do it on another computer. For 0.1.10 we ran the steps once more with a stand-in for the agent, on one computer: it answered a message, took a task, ran a test job and landed a change.

A computer that only runs tests needs no agent. We brought in fresh virtual machines with Ubuntu with [`fab node add`](more-machines.md), ran jobs there and took them out again. All of Fleet's own tests ran once on such a machine, with 8 cores and 16 GB, in 35 minutes. Some failed there, most because the small machine was too slow for their time limits; we changed the limits and have not run them all there again.

## Going back

On Linux we went back from 0.1.10 to 0.1.9 and forward again with `fleet-upgrade`: the chat, a setting and an agent's record were there each time. [How](running.md#upgrade-or-go-back).

## Known gaps

- There are prebuilt files for Linux on x86-64 and for Macs with Apple silicon. For another machine, [build from source](build-from-source.md).
- On a Mac we have not tried this release with an agent that Fleet starts, an Intel processor, or going back to an older release; Claude Code took one turn there, with Fleet's hooks and a model we run ourselves.
- A program that cut itself loose from its agent, such as a daemon, can go on after `fleet seat stop`.
- Some switches from 0.1.10 are missing in 0.1.11 and return in 0.1.12: which messages wake an agent, whether Fleet rests an agent at its usage limit and starts it again when the limit ends, the line it is sent then, the note on waiting cards and the tab groups in Orca, how large a secret may be, and some smaller ones. Until then Fleet uses the values it ships with. A value of your own stays in your settings file, and Fleet does not read it.
