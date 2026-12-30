# Landing at the pace of agents

This page is for you if several agents work on one project and their finished changes wait in line. With this set-up a change is usually on `main` in under a minute, and the tests run behind it. The numbers on this page come from our own runs and from the landing log of our own projects, which is not in the download.

The usual way is tests first: a pull request waits for its checks, and a merge queue tests changes, alone or in groups, before they go in. With a long test suite and many changes, that wait becomes the narrow place. Fleet can turn the order around:

1. **In front of `main`: a quick look at the merge.** Your change is merged with the newest `main` and the result is built or type-checked, not tested. When a project enables grouping (`"door":{"together":N}` with `N` above 1 in its engine file; off by default, where each change is checked alone), eligible plain changes waiting together share one look.
2. **Behind `main`: the tests.** They run on the newest `main`, over and over. If ten changes came in meanwhile, one run covers all ten.
3. **A test turns red: the engine looks for the change that did it.** It runs that one test again, then on `main` without each suspect, until one change is proven.
4. **That change goes out by itself, in most cases.** The others stay. Its author hears which test, why, and how to bring it back. Sometimes the author is quicker with a cure, or somebody asks for the change to be taken out.
5. **Another reader looks at it after.** If your agents come from more than one maker, a model of another maker is asked to read each risky change once it is in.

So `main` moves fast and is sometimes broken for a while, on purpose. That is the trade.

## If you know GitHub

| You know it as | Here |
|---|---|
| Pull request | `fleet land enter`, one command in the change's folder |
| Required checks | the quick look in front of `main` |
| Merge queue | each change is checked alone by default, or eligible waiting changes share one look when `"door":{"together":N}` is set above 1 |
| CI on every pull request | the tests behind `main`, on its newest commit only |
| Bisect and revert by hand | the engine finds the change, proves it and takes it out |
| Review before merge | a reader of another model family, after; before, for what you choose |
| A deploy from `main` | release from a commit on which no test is known to fail, not simply from the newest |

## What we saw

Fleet's own repository went over to this on 23 December 2026. All days are Pacific time.

| | A day on `main` |
|---|---|
| the week before, 14 to 20 December | 242 to 334 commits |
| the two days before, slow ones for us | 160 and 139 |
| 23 December, the day we switched | 785 |
| 24 December | 1,104 |
| 25 December | 1,359: 1,301 landings and 58 take-outs |

Counted with `git log --first-parent` on `main`.

In the 24 hours to 1:11 PM on 26 December, counted from the engine's own record over the seven projects that use it:

- 1,484 changes landed. Half were on `main` within 34 seconds of asking, nine of ten within two minutes.
- 47 went out again: 27 because a test proved them guilty, 20 because somebody asked for it.
- The busiest hour brought 86.
- Half of the landed changes in Fleet's own repository touched 105 lines or fewer, nine of ten 513 or fewer.

## What it cost

- **`main` was red a lot.** Fleet's own `main` had at least one failing test for 881 of those 1,440 minutes, in 44 spells. Twenty of them lasted longer than 15 minutes. Our goal is three. The other six projects had 0 to 130 such minutes.
- **Bad changes stood on `main` for a while.** Of the 27 that a test took out, half had been there for 17.7 minutes or less, nine of ten for 42 or less, the longest for almost three hours. From a test's first failure to the cure on `main` it took 7.6 minutes or less for half, 24.2 for nine of ten (all seven projects, 24 hours to 1:39 PM). `fleet q lands --hours 24` prints these times for your own projects. Most of that time goes into finding out which change it was.
- **It does not always end by itself.** The 19 longest red spells of a day (each over 15 minutes, 24 hours to 12:18 PM on 26 December) ended like this: nine by an author's cure, eight because the engine took the change out, two because somebody asked for it.
- **Machines.** Six computers ran the tests. The tests behind Fleet's `main` alone took about 940 core-hours that day, without the searches and the quick looks.
- **Agents.** 21 names stand on those landings, one of them a person's. Most agents work with several helpers.

## What we did not show

- Not that the code is better. We counted changes, not quality.
- Not how far it goes. The most we reached in a load test is 391 landings an hour, in one run of twelve minutes. A second try gave about 305.
- Not that it suits a project whose tests find little: a fault that no test sees stays in.

## When the older way is better

Choose [tests before `main`](landing.md#tests-behind-main-or-before-it) when a few changes a day come in, when the whole suite takes a minute or two, or when everybody who pulls `main` needs it to work at any moment. The two ways use the same command, so you can change your mind.

## Switch it on

A project that you add now has it from its first change, on one computer too:

```
fleet projects add "$PWD" --name demo --apply
```

Nothing else is to be started. One that was here before, or that you had put back, takes it with `--tests behind` in the same line. The repository's `main` must be pushed to `origin`.

**Try it with a change that breaks a test.** Make a branch with `git switch -c try-red`, change a line that one of your tests checks, then `git commit -am "break one test"` and `fleet land enter`. After that, do nothing: it goes out by itself, in our walk after a little over half a minute. `fleet land heads` then says that nobody has judged the take-out; nothing waits for that. In our last walk the test was seen red after 5 seconds and the change was out again after 35; the good changes that came before it stayed. Half a minute of that is on purpose: with one computer, the engine lets so much time pass between two failures of the same test before it blames a change, so that a short hiccup of the machine takes nobody out. Up to version 0.1.10 it was two minutes. For a longer pause, write `"engine":{"out":{"apart_ms":120000}}` into the engine's file, `_global/land/NAME.json` under the fleet home. When we blocked a network port that a test needs, no change went out.

**A reader who never saw Fleet did it too.** An agent of another maker, with a running Fleet, this page and a small Python project, followed the steps twice from an empty home, each time as a new session that knew nothing of the last. The second time it had the words you read here. Both times the bad change went out by itself, 132 and 142 seconds after it was sent in or had reached `main` (the pause was still two minutes), and within four minutes of the agent's start. Nobody helped. The first time it had made up its own branch and its own edit, because this page did not say what to type.

**Where you see it:**

- `fleet chat read --room demo` tells what turned red, what went out and how to bring it back: commit the cure on the same branch and enter it again.
- `fleet land heads` shows what is red now and who is suspected.
- `fleet land heads demo --at SHA` says for one exact commit, as JSON, whether every test has an answer there and none is red: what a release may stand on. It ends with 0 for that alone. `--at newest` looks through the 100 landed commits that were listed last, the newest first, for one that stands so. It may find none there.
- `fleet land undo NAME WHY` takes a change out by hand.
- `fleetd` starts the engine and starts it again when it ends. What the engine says is in `~/.fleet/_global/land/demo.engine.log`.
- To go back to tests first: `fleet projects add "$PWD" --name demo --tests before --apply`

**With a second computer** the second failure must come from the other one, and the two must still be half a minute apart. While that computer is away, a bad change stays on `main` until it is back or somebody takes it out.

**Not walked yet:** a remote on another computer or at GitHub. Without a list of your tests, Fleet treats your whole test command as one test, so it names the change but not the single test.
