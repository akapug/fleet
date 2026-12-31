# Hook rules

A hook rule is a small check that runs when an agent is about to act, has just acted, gets a prompt, or wants to stop. Each rule is one TypeScript file in this folder. It can let the action pass, add a note for the agent, or refuse the action and say why.

Examples:

- [force_push.ts](force_push.ts) refuses a forced push to the main branch.
- [file_write.ts](file_write.ts) protects host files and stops git commands that destroy uncommitted work.
- [credential_read.ts](credential_read.ts) refuses a command that sends a private key or secrets file over the network.
- [shared_checkout.ts](shared_checkout.ts) keeps the checkout many agents work from as it is: its files, its branch, its hooks and the addresses of its remotes. It also refuses a command that would delete all the work folders beside it at once.
- [stash_lane.ts](stash_lane.ts) stops an agent from taking another lane's stashed work.
- [pkill_pattern.ts](pkill_pattern.ts) refuses a `pkill` pattern that would hit far more than intended, and a `kill` that would end every program of the account.

## How they run

The server, `fleetd`, runs the rules inside itself with an embedded JavaScript engine (QuickJS). You do not need Node. A rule cannot read files, use the network or look at the clock. It asks the server for named facts, such as the current branch, and returns a verdict. [host.d.ts](host.d.ts) describes everything a rule can ask and answer.

If a rule cannot decide, the action goes ahead and the agent gets a note. The exceptions are the rules on forced pushes, on pushes to a public repository and on reading sign-in files: they refuse (`hooks.refuse_on_cannot_decide`). A rule that takes too long is stopped.

Some rules are on by default. Others are opt-in. `fleet pieces` lists every part of Fleet and marks the inactive ones. `fleet hooks` shows which events the server answers and how long they take.

## Change or add a rule

1. Write `my_rule.ts`. Export a `descriptor` (its id, the events it wants, the facts it needs) and a `judge` function. Use only type annotations that can be erased: no enums, no namespaces.
2. Add the file name to [files.txt](files.txt), in alphabetical order. `scripts/stage-fleetd` refuses to install when the list and the folder differ.
3. Build and install again, then restart `fleetd`.

To try a different folder without installing, set `FLEET_RULES_DIR` before you start `fleetd`. If a rule file is missing from an installed copy, hook rules stay off and the agent's action goes ahead unchecked.
