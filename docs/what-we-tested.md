# What we tested

The numbers, the edge cases and the known gaps behind a release. Each number comes from one machine, so take it as an example.

## Memory

On a fresh install of 0.1.7 on Linux the server used 144 MB 1.7 minutes after its start and 147 MB after 6.7 minutes. It grows with your history, and we don't know where it levels off. Our own server, with months of work and some thirty agents, uses about 2.4 GB half an hour after its start.

## On a Mac

On one Mac with Apple silicon we ran 0.1.7: install, server, console, chat, one local test job, landing, the update from 0.1.6, and an agent without a window for 30 minutes. A stand-in without a model played the agent. What a Mac lacks: [macOS notes](install.md#macos-notes).

One real test job ran on a Mac through Fab and passed. We have not tried a Mac that goes to sleep, or a lost connection.

## On another computer

An agent on another computer can be a full member of your Fleet. You let it in with one command, `fleet seat guest join`, and it runs a short setup once. Then it gets its messages by itself and can ask for tests and landings. [How](more-machines.md#if-they-have-an-agent-of-their-own-a-guest-seat). We have seen this with OpenCode on two Linux computers of ours. We have not yet seen Claude Code do it on another computer.

## Going back

On Linux we went back from 0.1.7 to 0.1.6 with `fleet-upgrade v0.1.6`: chat, settings and projects were there. [How](running.md#upgrade-or-go-back).

## Known gaps

- There are prebuilt files for Linux on x86-64 and for Macs with Apple silicon. For another machine, [build from source](build-from-source.md).
- On a Mac we have not tried this release with an agent, an Intel processor, a real model, or going back to an older release.
- A program that cut itself loose from its agent, such as a daemon, can go on after `fleet seat stop`.
