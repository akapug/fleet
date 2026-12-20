# fleetd socket protocol — v1.1

The contract between the compiled client (`client/`, Go) and fleetd
(the paired reviewer seat's skeleton on staging). One writer per domain lives in fleetd;
the client carries no policy and no state.

v1.1 cures the paired reviewer's BREAKs on v1 (a paired-review chat row): the handshake and
the one-request limit now share one connection explicitly, frame bounds and
per-phase deadlines are named, socket resolution fails closed on an explicit
state root, and hook failure semantics distinguish "no answer" from a
server-sent refusal.

## Transport

Unix domain socket, same host only. TCP is a later protocol version, not a
flag.

Path resolution — **fail closed on any explicit selection**:

1. `$FLEETD_SOCK` — explicit socket override (tests, staging). If set, it is
   the ONLY candidate: absent or refusing means dial error, never a fallback.
2. `$FLEET_HOME` (then legacy `$MELD_HOME`) — explicit fleet state root
   (staging isolation). Socket is `<home>/_global/run/fleetd.sock`, the ONLY
   candidate: if it does not exist the client fails. It must NEVER fall
   through to `~/.fleet` — a staging client that silently reaches production
   fleetd is the denied-production-write hole this rule exists to close.
3. Neither set — production default `~/.fleet/_global/run/fleetd.sock`.

`run/` is fleetd-owned runtime state (socket, pid); fleetd creates it.
A path past `sun_path` (108 bytes) still binds and dials: both ends go through a
held descriptor on its directory (`/proc/self/fd/N/fleetd.sock`), so a home's
depth never breaks the socket and the endpoint stays where this names it.

## Framing

`uint32` big-endian length prefix + UTF-8 JSON body.

- `MaxFrameBytes = 16 MiB`. A sender MUST NOT emit a larger body; a receiver
  rejects on the 4-byte length prefix **before** allocating the body.
- **Connection lifecycle**: a connection carries the handshake and exactly
  one application request, in order —
  `hello` → `HelloAck` → one request → one response → server close.
  `hello` is handshake, not an application request; it does not count
  against the one-request limit. A client that pipelines or sends a second
  request gets a close.
- **Per-phase deadlines**: connect, the hello round trip, and the request
  round trip are each bounded independently by the client's `--timeout`
  (default 2000 ms, or the op's `client.op_deadline_ms` rank where the client
  reads it: a verb the front may run to its handler deadline gets a budget
  that covers it). A slow handshake does not eat the call budget and vice
  versa. fleetd should treat each phase's deadline as the client's whole
  patience for that phase.

## Pages

A list answer can pass one frame (at 10x `fab task list --json` is 48.5 MB), so a list route answers in pages its
client follows (`fleetd/pager.py`). The routes that do: `task.list`, `task.show`, `work.list` (their `stdout` streams)
and `owner.run` (`fab dispatch list`, `fab owed`: their `lines` stream).

- The request carries `"pages": true`: this client follows pages. Any route takes the member, as it takes `auth`; only a
  paged route's answer is cut. Without it a route answers whole, refused `response_too_large` past the frame, as before.
- An answer that fits one page (setting `fleetd.page_bytes`, half the frame) goes out as it is.
- A bigger one goes out as `{"page": TEXT, "next_cursor": C}`. The client writes TEXT out at once and asks
  `{"op": "page.next", "cursor": C}` on a new connection with the same key. The last page has `"next_cursor": null` and
  `"rest"`: the answer with its streamed member emptied (`stdout: ""`, `lines: []`), read as a whole answer is read.
  The pages joined are the streamed text byte for byte (`lines` as `line\n` each), so a `json.load` consumer reads
  what it read before.
- The answer is computed once, by the route, and fleetd holds its text for the cursor (`fleetd.page_hold_s`, all held
  text bounded by `fleetd.page_held_bytes`). A cursor is single-use and answers only the principal it was given to, while
  its authority holds; anything else is `page_expired`. A client that printed pages and then lost the next one says the
  output is incomplete (`page_unread`) and never re-runs the verb elsewhere.

## Attempts

A write a client retries after a try it gave up on carries one `"attempt"` (16 to 64 lowercase hex) on every try of it; `chatRetry`
mints it once per call. The try given up on is still running in fleetd, so fleetd keeps one run per (caller, op, attempt, the
request's digest): a later try joins that run and answers what it answers, and once it finished, a try answers from a memo of at
most `attempt_memo` writes held `attempt_memo_timeout` seconds (`fleetd/server.py` Limits). A run that raised is not held. Any route
takes the member; only a writing route joins on it. Another caller, or another request under a reused attempt, is its own write.
A fleetd from before attempts answers `unsupported_field`, and the client sends the same request once more without it.

## Handshake — the version floor

Every connection opens with `hello` before any other op, on the same
connection that carries the request:

```json
→ {"op":"hello","proto":1,"client":"fleetc/0.1","boot_id":"optional"}
← {"ok":true,"proto":1,"server":"fleetd/0.1","min_proto":1,"max_proto":1,"domain_id":"...","challenge":"<fresh per connection>"}
```

The client proceeds iff `min_proto <= client.proto <= max_proto`. On
`ok:false` or a floor violation the client prints the error to stderr and
exits 2 — it never silently talks to a daemon it doesn't understand.
For `fleetc hook` a handshake failure is a `dial_failed` NO ANSWER: UNREAD
(exit 0) when the front is restarting or did not say hello inside `--hello`,
exit 1 otherwise (see "Three outcomes" below).
`boot_id` is correlation only (let fleetd tie a client's calls across
restarts); it is NOT an ack cursor and carries no delivery semantics.

`extensions` is the negotiated-capability member (server admits
`extensions`/`requires` in hello and refuses unknown names). It carries no
credential.

## Proving who is calling

An op that needs a caller carries its proof in the request frame:

```json
→ {"op":"session.whoami","auth":{"key":"<public_key_hex>","sig":"<hex>"}}
```

`sig` is the caller's Ed25519 signature, with its own `<seat>.json` key from
`--key-file` or `$FLEETD_KEY_FILE`, over

```
fleetd-seat-auth/1 \0 <domain_id> \0 <challenge> \0 <public_key_hex>
```

The challenge is new per connection, so no extra round trip is spent and a
captured proof answers nothing else. No `auth` means no caller: `ping`, `hook`
and the `*.stats` counters still answer, and any other op refuses
`authentication_required`. `tests/fleetd/test_seatauth.py` and
the retired identity gate test recorded what this proves.

Authorization failures keep `ok:false` and `error:"AUTH_DENIED"`. The canonical
store check supplies `detail`: the missing capability or inactive scoped grant,
versus a non-current identity/session or mismatched actor/project/repository.
RPC readers preserve it with `StoreError.reply()` or a `Refusal` carrying that
same detail through the server catch; clients use `Response.Text()`.
The detail names the checked method and an authorized remedy, never a request
body, key, signature, credential or identity/session snapshot. A missing grant
asks the administrator to act from their own already-authorized session or
review the scoped grant; it does not grant authority or suggest borrowing a key.

### Seat capability policy

Proof authenticates a key; it does not manufacture authority. Every authorization
continues to require a current session/incarnation and an unrevoked persisted grant
in the exact project/repository scope.

Two fleet settings govern the interim seat capability policy:

- `seats.default_grants` names the persisted capabilities recorded when a fresh
  seat's `identity.add` omits its capability list. Its shipped default grants
  every ordinary persisted seat capability until the fuller node-signing permission
  model exists. `tool_secrets.use` and `tool_secrets.put` remain explicit opt-ins;
  no default adds them. An explicit capability list stays exactly as requested:
  defaults never broaden it, and delegation still requires the caller to hold
  every capability it delegates. The setting requires a nonempty list of unique,
  known persisted capability names. Writing either policy setting requires the
  ordinary `settings.set` operation plus `identity.add` in that same scope.
- `seats.denied_capabilities` (default `[]`) removes named capabilities from an
  already-enrolled identity's effective view. Denial applies at the direct store
  write, classified settings write and other-seat `cli.run` boundaries, including
  the currency check at the end of a long read. Changing a setting or reverting it
  refreshes identity views after commit, so the next call observes the new policy.
  Denial does not erase or revive SQL grants: an explicit `identity.revoke` stays
  authoritative when the policy later changes.

`cli.run` is a route-level effective capability, not a persisted SQL grant. A
valid identity has it unless it is denied, but a classified write behind that
route still needs its own effective write capability. An authenticated dry-run
resume therefore proves the socket, route and `_may_act` checks without tuning
the read-level `cli.run` name into database authority.

An unreadable, malformed or unrecognized authoritative policy value fails closed:
no effective capabilities, including `cli.run`, rather than silently restoring a
shipped default. An invalid empty default refuses omitted-list enrollment with
`INVALID_CONFIGURATION` and creates no principal or grants. Existing identities
keep their original scope, revocation and session rules. The immutable role
recorded by `identity.add` still drives `identity.reconcile`, which adds only
missing required role grants and never treats broad defaults as the role catalog.
These settings do not relax the owner-only public-push, money, login, deployment
or secret gates.

### Authored-project scoped settings

`settings.scoped_set` is not `settings.set`. Project leads retain their authored
roster's non-shared `subagent_cap.by_family` words. With
`seats.project_member_scoped_settings=true` (the shipped default), an enrolled
holder who is an authored team member may set only its own non-shared cap word
and project-scoped fab keys in its authored projects. Members cannot set peers'
cap words. Neither members nor leads can use this grant for foreign projects,
host-wide fab keys, fleet-wide keys, shared pool/family caps or whole-key reverts.
Per-key administrator/owner requirements still apply. Turning the policy off
immediately denies member-only writes, including `fleet capacity set`; it does
not revoke stored grants or remove a lead's standing authority. Invalid policy
or unreadable authored teams grant no member authority. CLI/env labels and the
registry's projected team are never membership evidence.

A seat's OWN cap word needs neither grant. Any enrolled seat may raise or lower
its own `subagent_cap.by_family` word with `fleet capacity set SEAT N --because
TEXT`, within its family's current budget: the `subagent_cap.family_lanes`
budget naming it or its family, else the lanes its family's burn-mode line
states (`fleet capacity board`). A count past that budget is clamped to it and
the answer says so; a budget that does not read refuses a count; `-1`, another
seat's word and a pool, family or provider word are refused. The word lasts
through tomorrow unless it names its own `--until` day, and the settings ledger
records the seat and its reason. The store admits the write as `events.append`,
which every enrolled seat holds, so no existing key needs a new grant.

Fresh enrollments through the canonical seat lifecycle add the scoped capability
only for authored leads or enabled authored members. Existing basic identities
are not rotated or silently widened. From the estate administrator's own already
authenticated session, grant the one capability to an existing active seat:

```
fleet identity grant --name SEAT --public-key PUBLIC_HEX \
  --capabilities settings.scoped_set --project PROJECT --key REQUEST_ID
```

This extends the existing `identity.grant` protocol, not a new enrollment or a
raw settings write. `--project` must name one authored project of that target;
requests mixing other capabilities with `settings.scoped_set` are refused. The
persisted capability remains bound to the identity's existing project/repository;
each write re-derives its allowed authored projects and cap words. It is not a
project wildcard and grants no access outside current authored membership.
`identity.add` and the administrator identity are required for this grant;
unauthenticated callers and privileged seat identities are refused. The target's
public key is input, never a target private-key file. Successful output names
only the seat and added capability. Retries recheck target/key currency, policy,
membership and explicit revocation before replay. Existing secret opt-ins retain
their separate `identity.add` plus `tool_secrets.grant` checks and do not accept
`--project`.

## Ops

### `identity.grant` and team-tool secret opt-in

An already-enrolled identity needs an explicit grant, not a second `identity.add`
or a role reconciliation, to opt into `tool_secrets.use` or `tool_secrets.put`.
The authenticated socket request names the exact existing label and public key:

```json
{"op":"identity.grant","name":"EXISTING_LABEL","public_key":"EXISTING_PUBLIC_KEY_HEX","capabilities":["tool_secrets.use"],"key":"UNIQUE_REQUEST","auth":{"key":"CALLER_PUBLIC_KEY_HEX","sig":"CONNECTION_PROOF"}}
```

Use the administrator's own already-authorized key. The caller must hold both
`identity.add` and `tool_secrets.grant` in the target's project/repository; both
are checked in the store transaction before receipt replay. In secret-opt-in
mode only these two capabilities are accepted (never mixed with the scoped
settings grant described above), and only the requested ones are added. The
label/key pair must identify an active existing identity in that exact scope.
The action preserves its key, principal, seat, session and unrelated grants.
Revoked identities, sessions or requested grants are refused, never revived.
Reuse the same request key and payload after a lost reply. A saved receipt does
not override current authority or target checks. Neither seat defaults nor role
reconciliation expands to include secret use or put.

Granting use does not grant put, reveal a value, or create a tool binding. The
separate keeper needs `tool_secrets.put` to supply a value on stdin through
`fleet secrets put REF`; do not put a value in command arguments or a report.
The binding administrator uses `fleet secrets bind REF /ABS/TOOL IDENTITY`
(requires `tool_secrets.grant`). Only then may the named identity invoke
`fleet secrets run REF -- /ABS/TOOL ARGS...`. Fleetd launches the exact bound
program and injects the value; the caller receives its exit code, not the value.
Output is withheld by default. `--output redacted` is a per-tool binding contract,
not protection against a program that transforms or transmits its credential.
Bind only trusted programs whose caller-controlled arguments cannot run another
program or send the credential elsewhere. Unbinding or revocation refuses the
next run, and another identity, reference or tool cannot borrow the binding.

the retired identity grant acceptance test exercised this sequence with
newly generated keys, an isolated composed socket and synthetic values, using
the existing sealed-program fixture. It checks actual tool delivery and the
absence of the value from replies, put/bind receipts and audit logs, plus denied,
revoked and cross-binding paths. This source fixture does not authorize live
grants, access real credentials, activate a route or establish live acceptance;
both the selected daemon and client must support the new operation.

### `identity.reconcile`

`fleet identity reconcile --name NAME --public-key HEX --role ROLE --key REQUEST
--sock SOCKET --key-file ADMIN_KEY_FILE` (transport spelling: `fleetc identity-reconcile`)
is the upgrade administrator's explicit step when `move_seat` finds an already-enrolled seat.
A move does not widen that seat's grants. The caller uses their own already-authorized administrative
context, never the affected seat's missing authority. Both client and selected daemon must support this
operation; an unsupported operation refuses without a legacy fallback. Reuse REQUEST after a lost reply.

The request fields are `name`, `public_key`, `role`, `key`; no caller-supplied capability list is accepted.
`role` must match the immutable role intent recorded by `identity.add` (`fleetc identity-add --role ROLE`).
Default-capability seat enrollment records `seat`; an explicit custom capability list without a declared role
is untyped, not presumed incomplete. Reconciliation derives required capabilities only for the recorded role
from `ROLE_VERBS`, authorizes `identity.add` and every required capability in the same store transaction,
and adds only missing grants in the caller's exact project/repository. Another requested role is refused,
naming the recorded role, before receipt replay. Enrollment cannot change an existing key's role intent.
Historical `seat-moves` records contain no role provenance, and names and settings are not intent. The adopted
legacy-repair policy permits an explicit administrator stamp, not unique recovery of historical intent: an untyped
seat must hold `seats.manage`, `settings.set` and `settings.revert` in the caller's repository, with no revoked grant.
A different principal holding the whole integrator role must explicitly request `--role integrator`; the immutable
role stamp and missing grants commit together once. Self-stamping, `--role seat`, any missing evidence capability
or any revoked grant refuses without writes. The integrator explicitly accepts the residual that a deliberately
custom-enrolled untyped seat with all three capabilities can qualify; that shape is not proof of its intended role.
Schema 3 adds only immutable scoped role-intent rows. Opening an exact, validated schema-2 store upgrades
it atomically with no inferred roles and preserves old receipt bytes/replay; an altered schema refuses. A separate `fleetd.identity.role/1` namespace records this typed action under
`identity.add`; the public enrollment operation's `KEY_TAKEN` behavior is unchanged. Target identity,
session/incarnation, scope, explicit grant revocation and caller delegation are checked before receipt
replay too. Required catalog changes conflict with an old REQUEST, rather than replaying an obsolete role.
The response gives only `name`, `role`, `added`, plus `unchanged` for an already-complete role. Public key,
principal, session, seat and unrelated grants remain unchanged; a revoked key, session or required grant
is refused, not revived. No service starts, pin changes, deploys or real LAND occur through this door.

### `ping`

```json
→ {"op":"ping"}
← {"ok":true,"data":{"server_time_ms":1730000000000,"proto":1}}
```

Health and budget probe. Cheapest possible round trip.

### `ops.stats` (fleetd-rs only)

```json
→ {"op":"ops.stats"}
← {"ok":true,"data":{"front":"fleetd-rs.native","pid":1,"at":1796000000,"started_at":1795990000,"uptime_s":10000,
   "window_s":900,"bucket_edges_ms":[0.05,...],"totals":{"since_start":{...},"window":{...}},
   "ops":{"chat.rows":{"since_start":{"calls":9,"answered":8,"forwarded":0,"refused":1,"error":0,
   "p50_ms":1.0,"p99_ms":5.0,"p99_censored":false},"window":{...},"refusals":{"op_not_native":1}}}}}
```

Which front answered: each fleetd-rs socket counts every call it took in, by op and by the answer that went on the
wire (rust/crates/fleetd-core/src/opmeter.rs). `answered` is this socket's own handler; `forwarded` an ok answer a
dispatch hook gave without one (the primary socket relaying the Python backend); `refused` any refusal, by reason
(`op_not_native` hand-backs split `op_not_native:slow` / `op_not_native:saturated`); `error` `internal_error` or a
panicked handler. p50/p99 are nearest-rank bucket upper edges over the answered and forwarded calls, since start and
over the last `window_s`. Unauthenticated and served on both sockets whatever `--native-ops` names; the Python front
has no such op (its per-call record is fleetd/frontrecord.py's `ok`). Read it with
`python3 -c 'from fleetd import seatclient; import json; print(json.dumps(seatclient.call("<fleet global>/fleetd-front/run/fleetd-native.sock", None, {"op": "ops.stats"})))'`.

### `hook`

The crown jewel — replaces `fleet inject --hook-json` and
`fleet chat deliver --hook-json`.

```json
→ {"op":"hook","event":"UserPromptSubmit","payload":{ ...raw hook stdin JSON... }}
← {"ok":true,"action":"<text the client prints verbatim to stdout>"}
← {"ok":true,"action":"...","exit":2,"stderr":"<the body's stderr, verbatim>"}
← {"ok":false,"error":"<machine reason>","detail":"<optional why>"}
```

**Three outcomes, and they are not interchangeable:**

1. `ok:true` — an ANSWER. The client prints `action` verbatim (possibly
   `""`) to stdout, prints `stderr` verbatim to stderr when the member is
   present and non-empty, and exits with `exit` when present (0 or 2;
   absent = 0). An informational event's "nothing to inject" is
   `action:""`; a real gate policy's explicit denial is an `ok:true`
   answer carrying the event's documented refusal payload AND `exit:2`
   plus the body's own stderr — the deny-by-rc+stderr path. A client that ignores `exit` turns a denial into an
   allow, so the member is exact, not advisory; `exit`/`stderr` are
   absent on an answer whose body wrote neither, which is the v1.1
   behavior. An `ok:true`+`exit:2` is an ANSWER — the NO ANSWER counter
   does not fire on it.
2. `ok:false` — NO ANSWER, for EVERY event — gate events included. The
   server could not answer. When it could not answer IN TIME OR HAD NO ROOM
   (`hook_deadline`, `handler_deadline`, `hook_unavailable`,
   `work_saturated`) the call is UNREAD (below): exit 0. Any other reason
   (`hook_failed`, a body that crashed; a reason the client does not know)
   is the loud miss: nothing on stdout, one line to stderr, exit 1. Either
   way the harness runs the call unchecked and the miss is counted. `action`
   on an `ok:false` response is ignored. `ok:false` MAY carry `detail` (a
   string): the machine reason's human tail — `hook_unavailable`'s why,
   `hook_deadline`'s overrun, `hook_failed`'s stderr tail; `hook_failed`
   may also carry `rc`, the body child's status, informational only. The
   counter records `detail` on the row when present; `why` stays `error`.
   New reasons (`hook_failed`, `hook_deadline`) need no client logic —
   they are already NO ANSWER.
3. Transport failure — NO ANSWER. A front that is restarting, that said no
   hello inside `--hello`, that let the call's own deadline run out, or that
   dropped the connection before answering is UNREAD. A dial to a root no
   fleetd ever served, or a frame that would not parse, is the loud miss
   (exit 1).

An attempted native `hook` call whose reply is lost is a loud miss
(`call_failed`), even when a typed, zero-effect `not_moved` response admits
one primary retry. That retry is deployment compatibility, not a claim
executor. Its own lost reply is therefore not permission to run a rendered
Python wrapper either; the client reports the attempt and exits 1. An
ordinary primary call keeps its legacy wrapper behavior.

**UNREAD (11-18).** A cold front is the commonest NO ANSWER: every release
restarts it, and for a minute or more after, its hook threads sit behind the
start's warm-up. Printing `fleetc: read: ...: i/o timeout` and exiting 1 there
put a hook error on every seat's pane for every tool call. An unread call
instead exits 0, counts its row (`why`, and for a call the transport's own
words in `detail`), and says on one stderr line `fleetc: fleet state unread:
fleetd gave EVENT no answer in N ms; the call went on without fleet's checks`.
On an event whose plain stdout the harness reads into context
(UserPromptSubmit) the same line goes on stdout, `[fleet] ...`, so the agent
reads that fleet's state is unknown this turn instead of reading nothing. A
tool event's stdout stays empty: it is the harness's decision channel. The
always-hold denials below still hold on an unread call.

The loud miss exits **1**, never 2: on Claude Code exit 2 with empty stdout
is the documented REFUSAL — it blocks the tool call, prompt or stop —
while any other non-zero exit is the documented non-blocking error and
the action goes ahead (https://code.claude.com/docs/en/hooks). A miss
must be a non-blocking error: fleetd down may never arrest every hooked
call. The residual is per-harness — only Claude Code's
no-answer exit semantics are verified against its docs; codex and the
others are unread — so the hook renderer (early's `spec_command`; here the release door's
`_front_hook_command` in the release deploy script) renders
`fleetc hook` only for a home whose harness `hooks.fleetc_harnesses` names.

**The always-hold denials (explicit denials and nested-spawn
refusal always hold).** Ahead of any miss fleetd publishes `<state root>/hook-holds.json`
(fleetd/hooks/holds.py), the state root being the socket's grandparent, beside
`hooks-unanswered.jsonl`. On every NO ANSWER, and only then, the client reads
that one file. Each hold is data: an `event`, a list of `when` clauses over the
payload (`field`, dotted for a nested object, and one test: `in` a list of
strings, or `nonblank`), and the `stderr` to say. A hold whose clauses all
match exits 2 with that stderr: the one exit 2 a miss makes, still counted,
with `held:<name>` in the row's detail. Anything else is the exit-1 miss
above. A missing file holds nothing, and the miss says so on a second stderr
line. A file that exists and cannot be read for any reason other than absence,
a document whose `format` isn't `fleet-hook-holds/1`, or a hold with a clause
the client doesn't know is corrupt: the client cannot prove nothing is held, so
it fails closed — exit 2 with `[fleet holds] BLOCKED:` and the reason on stderr,
still counted with that reason in the row's detail. The binary names no tool,
field or reason, so no policy lives in it, and a timeout alone still never
refuses: only a denial fleetd published as always-hold does.

A rendered hook carries its wrapper behind `--`:

    exec fleetc hook --timeout MS --hello MS -- fleet-hook KIND NAME EVENT BUDGET WHAT CHILD...

and a NO ANSWER that is not a spent deadline execs it instead of exiting, in the same process, with the
payload back on stdin and `--resume cold` in front, so the guard runs cold under
what is left of the budget (FLEET_HOOK_T0 carries the clock) and a failure speaks
through the wrapper's ladder. It is still counted. Nothing runs that tail on an
answer, so a served call is one process. Exit 1 remains for a call with no tail,
or a tail that cannot start. `--hello` bounds the connect and the handshake, so a
hung fleetd costs that (fleetd.hook_client_hello_ms) and not the call's patience.
A hello the front did not answer is ridden out, inside the caller's own
`--timeout`, only while the front is starting: the resident publishes
`serve-phase.json` beside the socket, saying `starting` from the top of its
start and `ready` with READY=1, with the pid, boot id and start tick of the
process that wrote it. A start (or a flip's gap in an estate fleetd has
served) is waited on; a live front that says `ready`, a record whose writer is
gone and a root no fleetd has served are each still the caller's own answer.

Consequences, stated so neither side guesses:

- **Unavailable never refuses.** A missing handler, an over-budget call or
  an internal error produces `ok:false` — never a denial:
  a timeout or a missing handler alone never refuses a call,
  because it arrests the fleet; an unanswered call runs and is counted,
  loudly. Until a gate policy registers, fleetd has no answer for any
  event and every well-formed `hook` request is `ok:false
  hook_unavailable`. The real policy (fleetd/hooks/policy.py, `python3 -S -m
  fleetd`) answers the events `fleetd.hook_events` lists, each a function
  call in fleetd, and adds two reasons with the same meaning: `hook_failed` (the
  body crashed) and `hook_deadline` (past `fleetd.hook_policy_seconds`). A caller
  it cannot stand in for (another fleet home) is `hook_unavailable`, and so is a
  call that reached code that has not moved (`detail` `not_moved:<name>`, counted
  under that name in `hook.stats`): the client's cold tail runs it where one is
  rendered, and past that the call runs unchecked and counted. PreToolUse on Bash
  and Monitor, the refusals of the file tools, PostToolUse, PostToolUseFailure and
  Stop are the judge (fleetd/hooks/judge.py): the rungs named in the `judge.rungs`
  setting, each one file in fleetd/hooks/rungs/ naming the events it answers, over
  one read of the shell text. A rung that reaches what hasn't moved raises the
  not_moved answer above, so a stop that might hold goes to the old guard whole,
  and so does a Write or Edit the file checks pass. A rung that can't tell allows the call and counts it under
  `bypass:cant-tell.<rung>` in the friction ledger, except a rung that protects
  secrets or the trunk, which refuses.
- **What an answer spends is spent once it has left.** A body records what it
  delivered (a seat's seen-state, a reflex latch, a ledger row) only after its
  answer was written to the socket, so a reply lost on the way spends nothing and
  the next turn delivers the same lines. UserPromptSubmit carries no refusal
  while `inject.identity_fence_blocks` is off, its shipped value, so a lost reply
  there can lose one turn's injection and never a denial. A chat row said at a
  tool boundary moves its cursor the same way: a reply lost on the way says the
  row again, and a line still on its way (`chat.boundary_commit_hold_s`) keeps the
  next call quiet. A caller that reads its answer and leaves spends all the same.
- **The caller is the kernel's peer.** The policy reads the environment and cwd
  of the process that dialled (SO_PEERCRED, /proc), so that process must be the
  hook process and must stay alive for the answer. Nothing in the request names
  a seat, a pid or a path.
- **Explicit denials come only from a real gate.** fleetd's gate-policy
  seam is a `hook.policy` handler: when one is registered the `hook` op
  delegates to it and its result passes through verbatim — `ok:true` with
  the event's refusal payload (`hookSpecificOutput` / `decision` shapes
  per https://code.claude.com/docs/en/hooks) or its own `ok:false`. The
  transport never invents a denial. The policy declares
  `fields=("event","payload")` and picks `authenticated` per whether the
  gate may answer without identity — hook calls carry no token.
- **"No server can send a refusal after its transport is dead."** Once the
  connection fails there is no server answer at all; the fail-safe lives
  entirely in client exit semantics (unread exit 0, or empty stdout +
  exit 1 — the non-blocking error, never the exit-2 refusal). Whether a given harness
  treats the miss as block or ignore remains a HARNESS property per
  event — it must be tested against the real hook binding, not inferred
  from the exit code. That test is required evidence before fleetd relies
  on it.
- `event` is the harness hook event name. The client extracts it from
  `payload.hook_event_name` when present; `--event` overrides.
- fleetd owns hook policy: which reflexes/premises/deliveries apply, the
  ~50 ms budget, and which events a real gate answers. A hook that cannot
  answer in budget returns `ok:false` — it never hangs the harness, and it
  never converts unavailability into a refusal.

#### Hook timeout: rendered by the adapter

The client's `--timeout` is a literal 2000 ms for EVERY verb including
`hook` — the client carries no per-event table and no settings reader.
The per-event patience is POLICY: it lives in the setting
`fleetd.hook_client_seconds` (EVENT=seconds words rows, the same shape
as `fleetd.hook_policy_seconds`), which the hook adapter — the thing
that invokes `fleetc hook` — reads when it renders the command line and
passes the event's value as an explicit `--timeout`. An event the
setting does not name stays on fleet-hook; an explicit `--timeout`
always wins over the default. A front seat's switched command (fleet 0.1's deploy script `_front_hook_command`) renders its `--timeout` from
`fleetd.hook_policy_seconds` itself, capped by the wrapper's budget and
the harness's timeout, and carries it as `FLEET_HOOK_PATIENCE_MS` in the
client's environment; the policy, which reads the caller's environment
through /proc, holds the body `fleetd.hook_answer_margin_ms` under it, so
the client's patience and the body's deadline cannot drift apart. The values sit just UNDER the budgets the
answering bodies are held to (`fleetd.hook_policy_seconds`: Stop 20 s,
PreToolUse 8 s, inject-class 10 s), so the client either receives the
body's answer or hands the call to its wrapper, with what is left of the
same budget, while the harness's outer deadline still has room.

#### Caller identity (hook.policy)

fleetd's `hook.policy` handler identifies the caller through the kernel,
not the request: SO_PEERCRED's pid, held by a pidfd for the call's life,
with the process's environment and cwd read through `/proc` and checked
against that pidfd. The dialing process MUST BE the hook process — the
one the harness spawned. No exec-and-detach, no wrapper that forks
between harness and client: a wrapper's environ and cwd are what fleetd
reads and checks against its warm image, and a detached grandchild
presents a different (or no) caller. Hook calls carry no token; this
peer identity IS the authentication.

#### The NO ANSWER counter (client-side)

Only the client knows nothing answered — fleetd may be down — so the count
lives client-side. On each of the three NO ANSWER exits above the client
appends ONE JSON line to `<state_root>/hooks-unanswered.jsonl`:

```json
{"event":"UserPromptSubmit","ts":1730000000123,"why":"dial_failed"}
{"event":"Stop","ts":1730000000456,"why":"hook_deadline","detail":"Stop past 20s"}
```

- `ts` is unix milliseconds; `why` is `dial_failed`, `call_failed`, or the
  `ok:false` response's `error` string verbatim (`hook_unavailable`,
  `hook_failed`, `hook_deadline`, ...). `detail` appears only on the
  `ok:false` path, verbatim from the response's `detail` member when the
  server sent one — the transport misses have none.
- The state root derives from the socket path exactly as the auth token's
  does: the socket is `<state_root>/run/fleetd.sock`, so the root is its
  grandparent directory.
- The append is `O_APPEND|O_CREAT` mode 0600 under a best-effort
  nonblocking flock on a sibling `.lock` file; every failure — missing
  state root, unwritable file, held lock — is silent and NEVER changes the
  hook verb's exit code, stdout or stderr. A missing state root is not
  created for telemetry.
- The bound and rotation are SETTINGS, read on the miss path only (never
  on the hot `ok:true` path), from two files in precedence order:
  1. `<state_root>/settings-overrides.json` — fleetd's own overrides
     envelope `{"version":N,"values":{key:value}}`, `values[key]`;
  2. `<state_root>/settings.json` — fleet's flat `{key:value}` override;
  3. the named defaults — `hooks.unanswered.max_bytes` = 1048576,
     `hooks.unanswered.generations` = 2 (rotated backups; live + `.1` +
     `.2`).
  Any read/parse/type failure at a layer falls through to the next; total
  failure answers the defaults. `generations` is clamped at 16. This is
  telemetry tuning, not a settings engine — the client reads two JSON
  files and nothing else.
- `fleet hooks unanswered [--json] [--hours H]` is the reader: rows per
  UTC hour plus a total over the live file and its `.1`..`.16` backups.

### Authenticated domain ops (staging)

`session.whoami`, `settings.*` and `events.*` — the platform-settings
domains (`fleetd/settingsops.py` serves the agreed contract). Every
one is AUTHENTICATED by the proof above. A request with no proof answers
`{"ok":false,"error":"authentication_required"}`, and a key that did not
sign this connection's challenge answers the same, exit 2 like any other
refusal; there is no unauthenticated bypass. The client takes `--key-file`
or `$FLEETD_KEY_FILE` and derives no seat's path from the socket, because a default
would be one seat's key for every seat. The one key it finds by itself is the
owner's, `<state root>/owner-key.json`, and only for a process that is plainly
his terminal: a tty on stdin, no seat or agent mark, no unit or seat cgroup
(`client/cmd/fleet/ownerkey.go`). A read whose authority changed
while it ran answers `{"ok":false,"error":"authority_lost"}`. `ping`,
`version` and `hook` stay proofless by design (hook must answer without identity).

Request fields ride at top level — the server admits exactly `{"op"}`
union each handler's declared fields:

```json
→ {"op":"session.whoami","env_seat":"optional-claim"}
← {"ok":true,"data":{"principal_id":"...","session_id":"..."}}
→ {"op":"store.learning","task":"task/1"}
← {"ok":true,"data":{"status":"REFUSED","reason":"canonical_task_reader_unavailable"}}
→ {"op":"store.options"}
← {"ok":true,"data":{"stdin_window_ms":200}}
→ {"op":"store.command","args":["get","rule-id"],"cwd":"/explicit/query/lens"?,"stdin":"..."?,"whole":false?}
← {"ok":true,"data":{"stdout":"...","stderr":"...","rc":0,"moved":true}}
→ {"op":"settings.get","key":"...","product":"fleet"?,"project":"..."?}
→ {"op":"settings.get_many","keys":["...","..."],"product":"fleet"?,"project":"..."?}
→ {"op":"settings.version","product":"fleet"?}
→ {"op":"settings.set","key":"...","value":<any JSON>,"because":"...","until":"30m"?,"empty":<bool>?,"expected_version":<int>?,"product":"fleet"?,"project":"..."?}
→ {"op":"settings.revert","key":"..."}   (or "keys":["...",...], or "all":true — exactly one)
→ {"op":"settings.revert","keys":["...",...],"because":"...","expected_version":<int>?,"product":"fleet"?,"project":"..."?}
→ {"op":"settings.snapshot"}   ("settings.stamped" is the same handler)
→ {"op":"settings.effective"}
→ {"op":"settings.explain","key":"..."}
→ {"op":"settings.cli_read","product":"fleet","argv":["get","KEY"]}
→ {"op":"settings.cli_write","product":"fleet","argv":["set","KEY","VALUE","--because","..."]}
→ {"op":"events.append","text":"...","kind":"...","target":"..."}
→ {"op":"events.tail","n":20,"since":<byte-offset>}
→ {"op":"chat.read","room":"main","last":20,"since":<rows>,"session":"<id>"}
→ {"op":"chat.delivered","room":"main","receipt":{...},"session":"<id>","cut":"<reason>"?}
→ {"op":"chat.caught_up","room":"<room>"?,"session":"<id>"}   (`fleet chat read --caught-up`: positions to now, a count by sender)
→ {"op":"chat.pending","seat":"<name>"?,"withdraw":"<id>"?,"expire_older":"<dur>"?}
→ {"op":"chat.rooms"}
→ {"op":"chat.index"}
→ {"op":"cli.run","words":["seat","where","NAME"],"cwd":"...","session":"<id>","stdin":"..."?}
```

`store.learning` is an authenticated read bridge, not a task or rule writer. The only request field is an exact canonical task id. `compose(..., task_source=source, learning_scope={"project_id": authenticated_project_id, "project": canonical_task_project_name, "cwd": explicit_source_cwd})` adapts the SAME strict canonical task owner used by task reads, not a supplied snapshot or another fold. The host explicitly binds one authenticated project id to one task project name: these are different namespaces, never inferred from request data, cwd or daemon environment. The adapter delegates to `canonical_reader`, which checks current authenticated authority before acquisition and again before return, and fences the task's project before detached public/comment hydration. It uses the canonical task comment reader's digest/length/task-bound archive and whole-text proofs; unreadable comments refuse, and source failure remains UNKNOWN. Without both source and scope, the default remains `canonical_task_reader_unavailable`; a scope without a source refuses composition. Qualification uses isolated synthetic tasks only. No operational host binding, real-state capture or route activation is claimed.

A closed task needs a nonempty error `note`, a `closed_reason`, and a latest task comment beginning `fleet-learning/1 ` followed by JSON `{task,cause,change,rule,checks:[{text,expect}]}`. `rule` is an exact typed canonical store identity, and `checks` needs both a positive prompt and an allowed neighbor. Native scope, status, expiry and resolver ranking apply. A passing read returns BASIC, probe hashes and an evidence digest; a failed or missing link returns a named REFUSED, and source failure remains UNKNOWN. Limits are `learning.max_checks` and `learning.max_postmortem_bytes`. Every read rechecks current state; no assessment is persisted, no watcher is armed, and retrieval is not enforcement or live healing. There is no new CLI registration or route change.

`cli.run` is a moved seat or session verb, its words as typed: it answers `{lines,notes,rc}`, and a flag fleetd hasn't taken answers
`not_moved:true` so the old release serves that spelling. `exec` (`{argv,env,cwd,unset}`) tells the client what to become in its own pane.
`stdin` carries only `handoff write`'s prose, read once the connection stands.

`env_seat` is the client's CLAIMED seat name — echoed, never attested;
`seat`/`harness` appear only when the authenticator attests them (staging
auth attests neither). `events.tail`'s `since` is a byte-offset resume
cursor into the current journal; `n` bounds the window (default 20, max
4096). `settings.set`/`settings.revert` are the mutating ops: `value` is
any JSON value, `expected_version` an optional non-negative CAS guard,
`because` the required ledger why (the old `--because` law — a blank one
is refused). Clearing a held non-empty list, map or text to an empty value needs the optional boolean `empty:true`
(`fleet settings set ... --empty`, or `fleetc settings-set --empty`). This acknowledges intent only: catalog and capability
checks still apply. Without it, the refusal reports the old count, not its contents; the override, version and settings
intent ledger remain unchanged. Already-empty overrides are no-ops without the flag. A set or revert of
`subagent_cap.by_family` that raises, uncaps, lets lapse or removes a standing 1-lane-class word (its premise or ledger
reason says `one-lane`, `one lane` or `1-lane`) answers `refused`, nothing written, naming the word, its reason and
`fleet capacity set <name> <n> --force`; no field of these ops overrides it (fleetd/capwordvalues.py `settings_refusal`;
fleetd-rs defers to Python with `op_not_native` a word it reads narrower: not ASCII, or a count past i64). Revert takes `key` XOR `keys` XOR `all:true`; `all:true`
answers invalid_request, not served (a proposed cut in the project's feature checklist). An
unversioned mutation is a new operation on every call, even when its
desired value repeats: A → B → A restores A. For lost-reply-safe
`settings.set` retries, read `settings.version` first and retain the same
`expected_version` and payload when retrying. Those version-bound
requests replay their original receipt without remutation; unversioned
requests cannot distinguish a retry from a new intention.

A PROJECT LEAD holds `settings.scoped_set` instead of `settings.set` (fleetd/scopedsettings.py). Its
`settings.set` and `settings.cli_write set` are admitted as that narrower verb and judged against the caller's own
seat and its authored-team roster: it may write `subagent_cap.by_family` words naming its own seat or a roster seat,
and the write is MERGED, so a word naming anyone else already standing rides through untouched. Any other key is
refused as fleet-wide, a word naming a seat outside its own seat and roster is refused, and `settings.revert` is
refused (a revert drops every word, peers' too). Each refusal names the key and why. A holder of `settings.set`
keeps the whole surface.

`product` selects the settings domain: `"fleet"` (the default — every
pre-product caller keeps its answer) or `"fab"`. Each product reads and
writes its own flat override file — fleet's
`<fleet home>/_global/settings.json`, fab's host
`<fab home>/_global/settings.json` plus the per-project layer
`<fab home>/<project>/settings.json` — at the explicit paths fleetd was
composed with; an absent path reads defaults and refuses writes.
`project` rides get/get_many/set/revert for `"fab"` only (the old
`--project` flag); `"fleet"` refuses the field. `version` is ONE shared
monotonic counter (`<state_root>/settings-versions.json`) bumped by
every committed write on either product or surface, so a CAS guard binds
the same counter everywhere.

`settings.cli_read`/`settings.cli_write` carry the argv tail of the old
nested surface — `fleet settings get KEY --because ...` arrives as
`argv:["get","KEY",...]` — and fleetd runs the ported cmd_settings,
returning `{rc, out[], err[]}`: `out` lines are the old stdout verbatim,
`err` the old stderr, `rc` the old exit code (0 ok, 1 refused, 2 usage).
The client prints them and exits `rc`, so a caller cannot tell the move
happened. `cli_write` serializes through the same apply_operation
receipt path as the structured writes; the client routes `set`/`revert`
tails to it and everything else (including an empty tail — bare
`fleet settings` lists all keys) to `cli_read`. `argv` is at most 64
strings of at most 8192 bytes each.

Client verbs: `fleetc session-whoami`,
`settings-get`, `settings-get-many K1,K2,...`, `settings-version`,
`settings-set --key K --value JSON --because TEXT [--expected-version N]`,
`settings-revert [--key K | --keys K1,K2,... | --all] --because TEXT
[--expected-version N]`,
`settings-snapshot`, `settings-effective`, `settings-explain KEY`,
`settings-stamped`, `events-append`, `events-tail` — flat names because
the client dispatches on a single token — plus the nested surfaces
`fleetc settings <tail>` (product fleet) and `fabc settings <tail>`
(product fab), which forward the tail verbatim and print the rendered
lines. `fabc settings` dials fleetd's socket with the caller's seat key
(`--key-file`/`$FLEETD_KEY_FILE`, `--sock`/`$FLEETD_SOCK`,
`--timeout`), the one verb that crosses from the fabd client to the
settings domain.

### Read-only task/work composition (in progress)

The compiled `fabc task show|list|priorities` and `fabc work list` clients
address fleetd, not fabd. They forward the CLI selector tokens unchanged:

```json
→ {"op":"task.show","args":["task/263","--json"],"cwd":"/owned/checkout"}
← {"ok":true,"data":{"stdout":"<verbatim CLI output>","stderr":"","exit":0}}
```

The existing handshake, seat-key proof, frame bound and per-phase deadlines
apply. The client consumes only `--sock`, `--key-file` and `--timeout`;
selectors, ordering, rendering and exit codes belong to the resident reader.
An unavailable transport is not an empty backlog. A malformed output envelope
fails without printing it. No write verbs route through this door.

`compose(..., task_source=...)` installs the `task.show` and `task.list`
prototypes only with an explicit read-only canonical source/facts binding.
`task.list` accepts an empty selector array; `task.show` requires an ID.
`cwd` is required, must be an absolute NUL-free path, and remains request-local. `--mine`
uses the proved seat's identity, not the daemon's environment or a human
admin's display name; without a seat it refuses without printing any rows.

For an in-process authenticated consumer, `fleetd.taskread.canonical_reader`
exposes that same source as a synchronous `read_task(context, "task/N")`
callback. Bind it with `canonical_reader(task_source, cwd=explicit_project_root,
still_current=server.still_current, project_id=authenticated_project_id,
project=canonical_task_project_name)`; an async handler calls it through
`asyncio.to_thread`, not on the event loop. This is an adapter over the existing
`taskports.Call`/canonical owner, not a new task registry, fold, socket operation
or default activation. `learning_reader` delegates to this same boundary and
only translates its non-sensitive errors into learning policy outcomes.

The callback accepts only a full ID, follows the canonical owner's aliases,
and returns an independently owned, hydrated `public_row` with story/work/stage
facts and the normal bearer-field redaction. Authentication is checked before
source acquisition and again before returning, including an absent result.
The authenticated context must match the bound Store `project_id`; the resolved
row must match the separately bound canonical task `project`. Story hydration
excludes other projects' children. Neither cwd nor a caller-supplied project can
grant scope, and opaque Store UUIDs are never guessed into registry names.
Unscoped and foreign rows refuse with `StoreError("AUTH_DENIED")`. A known absent
ID returns `None`; malformed IDs raise `INVALID_TASK_ID`, unreadable task sources
raise `TASK_SOURCE_UNKNOWN`, and revoked/forged context raises `AUTH_DENIED`.
A tolerant owner raises `STRICT_TASK_READER_REQUIRED`. Public comment hydration
must prove archive task binding, digest, byte length and complete comment count,
including whole-text references. Malformed or unreadable history raises
`TASK_COMMENTS_INCOMPLETE`; archive references are removed from the detached
result only after complete hydration, never from the resident row. A work proof
gap remains the row's named UNKNOWN, not fabricated IDLE. Existing CLI show/list
selection is unchanged.

The task owner can read one explicitly bound ledger or an explicitly rooted
union of the fleet archive and every published project ledger. Missing routed
sources, bad routes, contradictory aliases and changed acquisition keys are
UNKNOWN, not empty or an archive fallback. Copied absolute route paths cannot
escape the bound environment root; staging remaps are explicit operator input.
Unchanged reads reuse parsed rows and the union, while a changed ledger proves
its retained prefix before folding complete new events. Torn tails never advance
the parsed cursor. Close/reopen anchors and the last close clock travel with
the same snapshot; rendering never refolds history or changes process cwd.
The acquired union also exposes pure `normalize_id(token)` and
`resolve_id(token)` for dispatch joins. Normalization preserves valid absent
IDs; resolution follows legacy aliases. Both use that union's captured route
vocabulary, never an ambient request or daemon-home lookup.

The pure trunk-evidence fold preserves first-parent membership, historical
recorded task links, partial lands, reverts and current-tip anchoring. Its inputs
must come from the native repository owner; parsing a supplied window does not
prove source acquisition or authorize an empty fallback on an unread source.

`NativeRegistry(projection_path, authored_path, read_bytes=...)` supplies strict
live merged project membership to those native owners. Both source paths and the
read bound are explicit. The moved canonical merge retains path-stamped authored
records, binding generations, external anchors and forgotten reservations, but
never migrates or writes either source. One latest merge is retained against both
file identities and every path resolution consulted; unchanged settled reads do
not decode or merge again. Corruption, rotation, truncation and alias rebinding
invalidate it, and a changed input cannot publish a stale merge.
`RegistryView` captures that membership for one request. `NativeRetirement` adds
canonical alternate-object-store retirement and keeps only its latest result,
witnessed by project identities, directory shape, alternate files and targets;
unreadable provenance keeps the row, never proves retirement. Unchanged settled
passes do not reread alternates or refold. Org-catalog selection remains unbound.

`compose(..., work_source=...)` additionally installs `work.list` over the actual
`NativeWorkSource.command`, not a supplied board projection. Its caller-owned
source factory must bind this request's cwd and proved seat; a daemon-global or
previous caller's binding refuses before any lease token can be printed. The
factory owns source lifetime. The handler never installs mutation providers.

Default composition does not yet install task/work handlers: complete native
source registration, effective settings, org selection, proof observations and
priorities remain unfinished. The explicit offline work CLI uses captured
settings/projects and is not proof of their live native acquisition.

The staging-only copied-estate task reader, its task-facts join and its proof runner were retired on 11-22
(litany #15): no shipped verb read a copied estate's tasks, and `fab task show|list` is the native task record's.

`fab task priorities` is answered by the native task record (fleetd/follow.py), ranked by
`tasks.priorities` through `taskrows.priorities`. The source-only priorities leaves moved from
early (taskevidence, taskpriorities, priorityinputs: the evidence seam, the archive/stall policy
projection and its gather inputs) were never composed into a verb and were removed on 11-19
with the `tasks.archive.*`, `tasks.mix.*`, `tasks.top.*` and `tasks.stall_notify.*` keys only
they read.

`Owner.claim_history(rows)` is an explicit native claim-history capability over
that same strict task owner and exact snapshot, not another ledger scanner.
The existing incremental fold retains canonical work-stamped claim transitions;
retitles and custody-only handoffs are not movement. Each source retains just
its first event's claim fields and later maximum, so the union re-evaluates the
own-ledger boundary against the archive's last revision without replaying history
or falsely counting a migration snapshot as a claim. Source changes, malformed
history and permissive owners refuse. Unchanged reads parse/read no source bytes;
returning the claim mapping still costs work proportional to its size. Missing
bindings remain UNKNOWN.

The old public priorities effect is not read-only despite its description:
`bin/fab -> fabric.fab_main -> fabric.main -> cli` task table ->
`taskread.cmd_task -> tasks.cmd_task` priorities branch ->
`taskhygiene.priorities_view`. Fresh/missing evidence calls `gather` then
`write_evidence` (temporary file plus atomic replacement in the global state
root); stale cached evidence invokes `_spawn_refresh`, whose child calls
`refresh_evidence` (directory/lock acquisition, `gather`, then `write_evidence`).
Afterward the view applies stall annotations and optional top/seat projections.
The native task contract moves public-priorities refresh to task WRITE:
a task read writes nothing, and the resident alone owns its in-memory fold/cache.
The old stderr/cache/lock effects are therefore explained differences, not
permission for another evidence writer. The write-triggered refresh and all
dependent readers still need private old-write/native-read freshness proof;
work_state/stage answers must match or have a demonstrated named cause.

### The chat read side

`chat.read` takes `room`, `dm`, `seat`, `positional`, `last`, `limit`, `since`,
`after`, `recent`, `id`, `full` and `session`, and answers `lines`, `notes`
(stderr), `rc`, `total`, `fault`, `room` and `receipts`. Every sentence is the old
`cmd_chat`'s. The seat is the key that proved itself, never a flag. Another seat's
lane goes through `fleetd.identity_enforcement` with the capability
`chat.read_any_lane`; a room plus a lane is refused.

A read is two calls because only the client knows what reached its reader. The
read itself moves nothing except the record of which `[n]` named which row. Each
receipt is `{room, receipt:{rows:[{i,id}],had,fits,never}, whole_ids?}`. Once it
has printed the rows the client sends each one back as `chat.delivered`, which
discharges the delivery cursor: one bounded window (`chat.scan_cap_bytes`) past the
cursor, up to the first owed row not shown, up to `chat.delivery_passes` passes,
and a rename commit of the wake cursor then the delivery cursor. A client whose
stdout is a FIFO another process in its session holds sends `cut`, which records
the rows and delivers nothing. `--deliver` skips that check. A call with no session
or with no cursor delivers nothing.

`chat.meld` answers `receipts` of the same shape for the rows a `recv` or a `say` showed (a chunk, the standing rows, and
silently the meld's own protocol rows it read for the seat: its invite, a later READY, a standing room's membership row), and
the client hands each back as `chat.delivered` once it printed them. A read by any verb moves the one delivery cursor, so
`chat.pending`, the inbox and the wake count a meld read as they count a `chat.read`. The meld's own position stays the
floor's state (which chunks the seat was handed at its epoch), never a second record of reading.

`short` asks for one line per row nobody owes this reader, the rendering `chat.short_read_families` gets unless it says `full`. A cut row is `Partial`: no
receipt names it, so it stays owed.

`chat.pending` is the outbound view, a caller's own rows awaiting consume. Its
`--seat` for another seat passes the same setting as a lane. `chat.rooms` is every
room, its count, its owner-unread marker and its last row. `chat.index` reports the
room index that one thread in fleetd keeps. A read and the outbound view never
read a room whole: a room the index does not model (a torn or undecodable line,
bytes past its last newline) falls back to a whole read and says so in `fault`.

### `chat.post` and `chat.ack`, the write side

fleetd writes a room under the room's lock file, the one old processes take (`state/lock/<room>.lock`, and the roster's first for a DM or a
broadcast), so old timers and fleetd can share a room. A room that stays locked past `chat.shared_lock_wait_s` refuses with nothing written,
and the client's retry keeps the row's id. A row's signature covers its final bytes and the key stays in the client, so a post is two calls,
and neither holds anything in fleetd:

```json
→ {"op":"chat.post_prepare","verb":"post|reply|dm","args":["--room","R","text"],"body":"<stdin>"?,"room":"<default>"?,"id":"<12 hex>"}
← {"ok":true,"data":{"row":{...},"room":"R","typed":false,"to":null,"sign_hex":"<bytes>"}}
→ {"op":"chat.post","row":{...},"room":"R","sig":"<hex>","typed":false,"to":null}
← {"ok":true,"data":{"lines":[...],"notes":[...],"rc":0,"room":"R","wrote":true}}
```

The grammar is the server's: `args` is what was typed, past the client's own flags (`--sock`, `--timeout`, `--key-file`, `--body-file`,
`--stdin`), and a refusal is `notes` and `rc` with no `row`. The client mints the row id and keeps it across retries, so a commit whose answer
was lost finds its own row, `wrote:false`, and a retry across a restart writes one row. `chat.post` verifies the signature under the key that
proved itself on this connection, refuses any field `chat.post_prepare` would not write (`origin`, `ambient`) and a row that is not the
caller's, and runs the owner-route refusal again. `SignRow` refuses bytes that don't open with the row domain.

`chat.read`, `chat.post_prepare` and `chat.wait` take `client`: what only the calling process knows, as one field (`cwd`, `family`, `backend`,
`sha_skip`, `shas`, `label`, and for `chat.wait` `release` and `replace`). A room named nowhere comes from `cwd`'s checkout. `family` and `backend` choose the short rendering, `label` is a child's
advisory `display_from`, and `shas` is the padded-sha check as the client measured it in its own checkout: one
`{"token", "prefix", "real"}` per 40-hex token of the call that the checkout can't name (client/cmd/fleet/chatsha.go); fleetd
judges it and runs no git. `chat.meld` also takes `stale` on an `invite --tip` or an `agree ROOM TIP`: whether the checkout holds later
work on the tip's lane or task, and whether its trunk already holds the tip (client/cmd/fleet/chatstale.go), which fleetd prints as
a STALE TIP or LANDED TIP warning, never a refusal. None of them authorizes anything. `chat.post_prepare` answers
`notes`, printed before signing, with the padded-sha warnings. `--to-integrator` and a retired room's target are the server's. After a write,
`fleetd/chatread/parts/rotate.py` cuts a room past `chat.room_size_cap_bytes` under the shared locks, and `notes` carries the rested and
no-beacon lines for each addressee.

`chat.ack` takes `args`, `note` and `session` and answers lines. One record per room goes to `state/ack/<room>.jsonl`, never a row in the room.
The seat is the key that proved itself, so a seat can't clear another's row. A repeat writes nothing.

`chat.redact` takes `args` (`ID --because TEXT`) and `session` and answers lines. It replaces the target row's body with a tombstone in the room log, delivery queues, caches, indexes, and disk journal while preserving the row id and recording who redacted and why. A repeat on an already-redacted row writes nothing.

### `chat.wait` and `chat.rung`, the wake

One bounded, event-driven long poll. The handler declares `waits=True`: from the request on it stands in `max_waits`, not the call pools, so
no count of waiters can refuse a hook. A wait over `max_waits` answers `too_many_waits`, which the client retries.

### The work pool

A read's body runs on fleetd's work pool (`Limits.work_threads`, default 32; `Limits.work_queue`, default 64). A body that cannot start —
every worker busy and the queue past them full — answers `work_saturated`, which the client retries. It never queues invisibly and then reads
as `i/o timeout` at the caller's own deadline, the shape that made a busy front look dead (an earlier incident: 40 concurrent `fleet chat seats` calls,
the last twelve `i/o timeout` while `ping` answered in 3 ms).

```json
→ {"op":"chat.wait","session":"<id>","token":"<opaque>"?,"hold_ms":25000,"room":"<primary>"?,"ambient":false,"follow":false}
← {"ok":true,"data":{"ring":"<id>","line":"[fleet chat → seat @...] ...","token":"<opaque>","instance_id":"<hex>"}}
← {"ok":true,"data":{"ring":null,"token":"<opaque>","instance_id":"<hex>"}}
← {"ok":true,"data":{"superseded":true,"token":"<opaque>","instance_id":"<hex>"}}
← {"ok":true,"data":{"moved":"<release>","token":"<the token it came with>"?,"instance_id":"<hex>"}}
← {"ok":false,"error":"no_roster","detail":"fleet chat wait for <seat>: this seat has no chat roster row, ..."}
→ {"op":"chat.rung","ring":"<id>"}
← {"ok":true,"data":{"moved":true}}
```

A wait from a seat with no chat roster row is refused before anything arms (`no_roster`, fleetd/chatread/ops.py `wait_op`). The
client answers that refusal with the `chat.join` that `fleet chat join` sends, once per process, and asks again
(client/cmd/fleet/main.go `chatWaitNoRoster`); a shell with no `FLEET_CHAT_NAME`, or a wait for a seat the key does not
prove, prints the refusal and joins nothing.

- **A write tells the plane.** A commit notes its room, an inotify watch on the room directories notes a row another process appended, and a
  parked wait walks only the rooms noted. A hold that ends walks every room once, which covers a watch the kernel refused, and a token older
  than a room the plane no longer lists is a look at every room. The token names a place in this instance's stream and nothing else, and one this instance
  did not mint, or none, is a first look: every room, and anything unread rings at once.
- **No position lives in memory.** The wake cursor (`state/cursor/.beacon-<room>.cursor.<seat>.<sid8>`) and the doorbell state
  (`.state/beacon-doorbell/<seat>.json`) are renames. A pass saves a row into the doorbell state and then moves the cursor, and a key already
  held is not recorded again, so a restart between the two repeats nothing.
- **A ring is an offer.** `ring` is a hash of what it covers, saved with the keys before the answer leaves, so the same rows after a restart are
  the same ring. The client prints the line, then sends `chat.rung`, retrying across a restart. That moves exactly the offer's rows from new to
  announced, once. A repeat finds no offer and moves nothing, and a row that arrived after the offer stays new.
- **A wake is an announcement, never a delivery.** A row a ring counted stays owed to the reader until a read delivers it or an ack clears it.
- **The newest wait of a seat and kind stands.** An older one of the same kind still parked answers `superseded` and exits, so a client that
  reconnected replaces the connection it lost. `follow` (sent by `--follow`) is the kind: a one-shot never takes over a follower, nor a
  follower a one-shot, so a delegate's `--room` one-shot stands beside its seat's beacon (setting `chat.wait_takeover`: `kind`, or `seat`
  for one wait per seat).
- **`chat.wait_down` retires a seat's wait and arms nothing.** The parked one answers `superseded`. Its `seat` names whose: the caller's own
  when absent, another seat's only for a key holding `seats.manage` (`capability_not_held` else). `fleetc chat wait --follow` loops one-shot
  waits and is the beacon only of a seat whose `beacons.arm_recipes` recipe follows (the Claude Code harnesses, whose Monitor
  streams each ring); any other seat's beacon is the one-shot `fleet chat wait --seat S`, a background task re-armed after each
  wake, and its `--follow` is refused (`follow_not_this_seats_beacon`). `--once` ends a follow after one ring, and `--replace` says what the newest wait does anyway; `--replace --seat S` (or `--down --seat S`)
  for an S other than the key's own seat (`session.whoami`) takes S's waits down by name and arms nothing, since a key never waits as another seat.
  For the key's own seat, `--replace` arms the newest wait and sends `client.replace: true`, which exempts it from the duplicate-beacon refusal
  (a second live arm on one command is refused, but the caller who asked to replace is not a duplicate).
- **`chat.wait_carry` carries a moved seat's wait over, and ends nothing.** `{"op":"chat.wait_carry","release":"<release>"}`, asked with the
  seat's own key (scripts/move_seat.py asks it for the seat it moves), marks the seat moved onto `<release>`, a directory name under the
  estate's `releases/`, and answers `{"seat","release","waits":[{"pid","kind","release"}]}`: the seat's waits as this fleetd last heard
  them. From then on each `chat.wait` of that seat whose `client.release` names another release answers `moved` before it looks, parked
  or at its next call, with the token it came with, so no ring is in flight. `fleetc chat wait` sends `client.release` (the release its
  executable is under), and on `moved` checks that its own `front-seats/<seat>` pin names that release and execs `<release>/bin/fleetc`
  with its own argv: the same process, output pipe and words, and its first call there is a first look, which rings what came meanwhile
  once. A client that sends no `client.release` is never answered `moved` (its `waits` row has `release` null); one that can't follow its
  pin says why on stderr once, holds on without `client.release` and names it again every `FLEET_CHAT_WAIT_CARRY_RETRY_MS`
  (15 s); no call holds past the next ask, nor dials or reads past the window, while a carry is owed. A carry owed when
  `FLEET_CHAT_WAIT_CARRY_WINDOW_MS` (30 min) has passed, whatever the last answer or transport failure,
  or when `--timeout` passes with one owed, exits 2 with `fleet chat wait: NOT ARMED, re-arm:` and the reason, so no wait stands
  on a client its front has left. The mark is memory: a restart forgets it. `release` null undoes it.
  With no mark for the seat, a fleetd that runs from a release answers `moved` with its own release to a wait whose `client.release`
  names another: a seat with no pin runs the selected release, so its wait follows a release and a rollback at its first call to the
  new front, with no ask per seat. With no pin the client carries onto the release `front` selects, when that is the one named.
- **A wait that can't reach any fleetd says so.** No socket path, or no seat key that loads, is exit 2 before the first call: the retry loop
  rides out a fleetd that isn't answering, and these never heal by waiting.
- **The client rides a restart.** A connection that fails is not an answer: `fleetc chat wait` retries with backoff until `--timeout`, or for good
  with none. The one repeat this leaves: a client killed between printing and `chat.rung` rings again on the next arm.

### The resident's key: `meld.block`, `meld.signer` and `machine.key.rotate`

One key per machine signs for every bot and every agreement, and only the resident holds it (`fleetd/machinekey.py`).
A seat never signs as another: its `meld.block` names no seat (a `seat` field is `unsupported_field`), the resident
takes the name from the connection's proof, and two seats' AGREED on one tip is a `fabd-agreement/1` record the
resident signs (SSHSIG). A bot's row is signed by the same key with the bot's label stamped in `from`; a reader
verifies it only under a subsystem label, so the key never passes for a seat.

```json
→ {"op":"meld.block","room":"R","author":false,"tree":"<40 hex>","block":"MELD OUTCOME: AGREED | ... | TIP: <40 hex> | ...","project":"P"?,"repo":"r"?}
← {"ok":true,"data":{"outcome":"AGREED","tip":"...","agreements":[{"record":"...","signature":"-----BEGIN SSH SIGNATURE-----...","state":"AGREED","publish":{...}}]}}
→ {"op":"meld.signer"}
← {"ok":true,"data":{"public_key":"ssh-ed25519 AAAA...","fingerprint":"SHA256:...","name":"resident-<12 hex>","domain":"...","keys":[{"name","fingerprint","state":"current|retired|revoked","public_key"}]}}
→ {"op":"machine.key.rotate","revoke":false?,"key":"<idempotency key>"?}
← {"ok":true,"data":{"old":{"name","fingerprint","state":"retired|revoked"},"new":{"public_key","fingerprint","name"},"op_id":"..."}}
```

A row that closes on a commit is heard BEFORE it posts: `chat.meld`'s answer gives each such post a `block` ({room, tip, block,
author, key, agree}), the client sends that `meld.block` with the tip's tree from its checkout, and only then signs and commits the
row. `chat.post` with `"meld":true` refuses a row whose block fleetd hasn't heard (`MELD-NOT-HEARD`, rc 2, naming the `agree`
recipe), so no side closes on a block the agreement record lacks.

fabd trusts the public half per project: `admin.agreement.signer.add` with `meld.signer`'s `name` and `public_key`.
Rotation takes `identity.revoke`. The old key file is moved aside, never deleted. A retired key's rows still verify. A
revoked key's rows read BAD-SIG, and fabd's `admin.agreement.signer.revoke` under its name ends its records.

## Budgets (measured on the client's own probes)

| path | laptop p50 | node p50 | bound |
|---|---|---|---|
| exec + stdin drain (floor) | 3.4 ms | ~10 ms | — |
| + unix connect + 4 KB round trip | 3.0 ms | ~10–15 ms | — |
| fleetc ping vs stub (200 reps, node) | 4.1 ms | 4.0 ms | — |
| fleetc hook vs stub (200 reps, node) | 3.7 ms | 4.0 ms | — |
| hook end-to-end (client+fleetd) | — | — | ~50 ms p99 target |
| domain ops vs real fleetd (settings/events/session, localhost) | — | — | ≤ 500 ms/op, client-test bound |

Transport+exec consumes ~6–20% of the 50 ms bound by machine; fleetd's
internal hook work is the residual. The domain-op row is the client
test's asserted bound (generous for shared CI); measured round trips
are logged by `go test ./internal/sock/ -run TestFleetdDomainOpsEndToEnd -v`.

## fabd — the job daemon (NO wire change; this is a port of the existing wire)

`fabd` (fabd/server.py) is the job-state daemon
`fab test`, `fab build`, `fab job`, `fab config` and `fabc whoami` talk
to. It speaks this document's transport and handshake with four deltas,
all of which the compiled client (`client/cmd/fabc`, package
`client/internal/fabd`) already implements — no protocol revision was
needed, this section records what the port had to match.

- **Admin-token hello carries a TOP-LEVEL `token`**, not
  `extensions.token`; key bindings omit it. `client` is `"fabc/0.1"`.
  `requires` is honored the same way (`MISSING_FEATURE` refusal).
- **The ack is richer**: `{"ok":true,"proto":1,"server":"fabd/...",
  "min_proto":1,"max_proto":1,"domain_id","challenge","writer_epoch",
  "schema_version","state_model_floor","features":[...],"principal",
  "fleet","principal_name"}`. A local key binding signs this connection's
  `domain_id` and fresh `challenge` before sending the op.
- **Replies are FLAT** `{"ok":true, ...fields...}`, never fleetd's
  `{"ok":true,"data":{...}}` envelope. `ok:false` carries `error` (the
  machine code) and `detail` (the human tail), same refusal shape.
- **One connection per call**, hello then exactly one op — same lifecycle
  as fleetd's. The exception is `source.put`: after the request frame the
  client streams the git bundle's raw bytes — exactly `size` of them, no
  frame — then reads the reply, with an hour's per-operation budget and
  no retry. `input.put` streams the same way, one chunk of a tar of the
  job's DATA per call: `input.check` (with `size`) refuses an oversize tar
  before a byte goes and answers `have`, the bytes fabd already holds of
  that digest, and `chunk_bytes` (input.chunk_bytes); each put names
  `offset` and `length`, fabd appends and syncs whole chunks, and the
  chunk that completes `size` is checked and stored. A dropped connection
  loses one chunk: the client checks again and goes on from `have`, and a
  rerun of the same DATA resumes there. A frame fabd sends before it has
  read a stream (a refusal) is read after the send fails, and the gateway
  bridge passes it on.
  The Python client sends DATA file by file where fabd serves `input.have`
  (an older fabd answers UNKNOWN_OPERATION and gets the one tar above): the
  input's digest is the sha256 of a canonical manifest (`fabd-input-2`,
  nodejob.input_manifest) naming each path's kind, mode and the sha256 of a
  file's bytes or a link's target. `input.have {sha256}` answers whether fabd
  holds the manifest and which blobs it lacks; `input.manifest {sha256, size}`
  streams the manifest, checked whole with its links; `input.blobs {blobs:
  [[sha256, size], ...]}` streams those blobs back to back, at most
  input.chunk_bytes per call (one bigger blob alone for older clients), each
  published only when its whole bytes are its name.
  A range-capable server advertises `blob_ranges:true` and `received:{blob_sha256:
  byte_offset, ...}` in `input.have` and `input.manifest` replies. The offsets
  describe retained prefixes of missing blobs, not job acceptance. `busy` lists
  missing blobs with an active writer; no cursor is advertised for those blobs.
  `writer_timeout_s` advertises `input.read_timeout_s` (positive whole seconds,
  default 120), the server's idle timeout for an input.blobs raw stream. A single-blob
  `input.blobs` request may add `offset` and `length` (whole bytes inside its
  declared size, length at most input.chunk_bytes); it streams exactly that
  range and answers `have` and `held`. Large and partially received blobs use
  ranges; small whole files still travel in batches. Even a cut chunk's received
  prefix stays at the canonical blob's `.part` path. Only one writer holds that
  part's lock, and a ranged put must start exactly at its current offset.
  Retained prefixes are synced even when the receive ends early; completed
  small whole-file blobs retain the existing no-per-file-fsync fast path.
  `BUSY` or `OFFSET` means check again, never truncate or overwrite the prefix.
  `INPUT_INCOMPLETE` means the raw stream ended early; checksum/authorization/
  size refusals are not transport retries. Only a complete SHA-256-checked blob
  is renamed to its read-only final path; a checksum mismatch drops the bad part.
  After a cut or lost ACK the Python client asks `input.have` again before any
  resend. Completed blobs are omitted and partial blobs start at the server's
  cursor. The existing `fabd.client.RETRY_DELAYS` (0.5, 1, 2, 4, 8 seconds) is
  the shared, finite no-answer retry budget for that upload and its reconciliation
  reads; progress does not reset it. BUSY does not spend that cut budget: the
  client waits up to the advertised writer timeout plus one poll's 8-second grace,
  polling every 8 seconds for the predecessor to close. Repeated BUSY cannot
  extend this monotonic deadline. This lets a silent old request finish its server
  timeout even when the client's SSH keepalive noticed the cut much sooner.
  Exhaustion remains UNKNOWN and the caller's original `--key` is printed.
  No new job identity is minted. The existing service policy owner can change
  `input.read_timeout_s`; no runtime setting changes as part of this source patch.
  Without the capability, whole-blob batches remain compatible (no partial-byte
  resume promise on an old server); legacy clients on the new server wait for the
  same bounded writer lock rather than receiving immediate BUSY. The compiled
  client still uses the tar path.
  Partials share existing input retention/disk limits; the existing sweeper
  joins their writer lock and skips active streams. A crash or idle eviction can
  reduce the retained offset, so the server, never a remembered client count,
  owns the cursor. None of these upload operations admit a job. `job.submit`'s
  existing principal/key/payload identity and receipt replay enforce one accepted
  job; changed DATA under an already accepted key refuses `PAYLOAD_CONFLICT`.
  A resend carries only the files whose bytes changed;
  fabd ships the node only the blobs it lacks, and the node lays the tree out
  as hard links to its read-only blob store. Both stores evict least recently
  used past input.blob_store_max_bytes.
  `job.artifacts` is the reverse: one reply frame, then raw tar bytes
  until fabd closes the connection.

Ops the in-scope verbs use: `whoami`, `config.get`, `config.set`,
`job.submit`, `job.get`, `job.wait`, `job.list`, `job.log`, `job.cancel`,
`job.resize`, `job.top`, `job.reconcile`, `status.read`, `capacity.read`, `source.check`,
`source.put`, `land.log`, `land.status`, `land.resume`, `agreement.publish` (plus `ping` and the
`admin.*` ops the Python client still owns). `job.resize` takes `{project, job, cores}`
and needs the `job.cancel` grant: it moves a RUNNING job's grant between 1 and
its ask (its unit's CPUWeight, and CPUQuota where a cap holds it), replies
`{cores, said}` with the kernel's read-back, and refuses `RESIZE_REFUSED`
(over the ask, or a widen on an interactive host past its load limit),
`NOT_RUNNING` or `RESIZE_UNSUPPORTED`; `job.get` carries `grant` and `busy`. `job.top` takes `{project, job}`
and needs the `job.read` grant, as `job.log` does: it reads a RUNNING job's cgroup on its node over one
`job.top_sample_s` sample and replies `{top, text}` (the reading, and its rendered rows), writing nothing;
it refuses `NOT_RUNNING` ("job not running") or `TOP_UNSUPPORTED` (a local-process job has no cgroup). `fab land` is a `job.submit`
of kind `LAND`, with `modules` for tests the caller adds to the selection.
`fab land --dry-run` uses that same operation with `kind: LAND, dry_run: true`:
no key, source upload/fetch, operation, job, tracking ref or ledger row. It requires
the same repo `job.submit` and `job.land` grants and both commits' history already
held by fabd. Its target is the one the land itself reads (`land.target_ref` of the
effective project config, or `--env` resolved by the existing staging policy), and
`target_source` says which: `project`, `env` or `default` (the project sets none).
With no remote forge (`forge` is `none` or `local`) `remote` is null and the preview
reads fabd's held copy, the copy such a land advances, and compares no client
remote. It returns that remote, `forge`, `target_ref`, `target_source`, `base`,
`tip`, `range` (`base..tip`), `seen_as`, canonical project/repo IDs and config revision, and `agreement`: the land's own
agreement check run read-only on this tip and tree (`state` present, missing, not needed, not asked or unknown, with the
refusal's `code`, `why` and `next` when the land would refuse). It previews no other check and no test, and confers no
authorization on a later submission. Missing history refuses rather than fetching; on a shallow copy a tip that
doesn't visibly descend from the target refuses `TARGET_HISTORY_MISSING`, since the land unshallows first. With a local repo the client's push URLs
must include the configured remote exactly; URL aliases are not inferred. A
client project/repo override that differs from its binding refuses. Job,
selection and placement options are not accepted on previews. A revoked grant,
invalid/missing target or changed project config refuses with no plan or writes.
### Patch-bound LAND v2

V1 stays exact-tip and retains its existing job/exit/idempotency behavior. V2 is
explicit new consent, not an upgrade or reinterpretation of a v1 signature.
`agreement.publish` still takes `record` as the original **string** and
`signature` as its SSHSIG. Both clients forward these strings without parsing,
normalizing, reconstructing patch metadata, or choosing a signing namespace.
Backend validation derives `fabd-agreement/2` only from a valid `v: 2` record;
a v1 signature cannot approve a v2 record.

The v2 record retains the v1 fields (`v`, `domain`, `agreement_id`, `version`,
`state`, `project`, `repo`, `room`, `issued_at`, `seats`, `authors`, `tip`, `tree`)
and requires `binding: lane-patch`, `target_ref`, `base`, `base_tree`,
`delta_algorithm: git-diff-binary-full-index-no-renames-v1`, `delta_sha256`,
`patch_id`, `files`, and `scope_digest`. `tip`/`tree` name the original reviewed
lane **L**, not a composed candidate. `files` is the complete raw-byte-path-sorted
list of `{path_b64,old_mode,new_mode,old_oid,new_oid}`; paths use standard base64,
modes are six-digit Git strings, and absent blobs use all-zero full OIDs.
`scope_digest` binds canonical compact sorted UTF-8 JSON of
`{binding,domain,project,repo,target_ref}`. Exact canonical delta bytes and full
file metadata are backend-owned: clients do not invent a Git recipe or treat
whitespace-insensitive stable `patch_id` as an exact-byte proof. Duplicate or
unknown record fields and malformed/inconsistent metadata are rejected by the
canonical backend validator; publish does not weaken it.

The resident `meld.block` path takes explicit `agreement_v: 2` and `patch`
containing those additional fields, plus explicit project/repo and the original
lane tip/tree. Every authenticated last-word participant must supply identical
v2 scope and patch metadata; a v1 AGREED never silently counts as v2 consent.
The native fleet CLI exposes `--patch-metadata FILE` for this explicit opt-in.
The resident continues to own signing; these client paths neither access a key
nor sign as a participant.

`fab land --tip L --agreement-ref JSON` (or `--ref REF`) submits the existing
published reference **object**, `{domain,id,version,hash}`, as `agreement_ref` on
`job.submit`. The reference version is the agreement's publication version, not
its schema `v`. The backend alone validates the signed patch, composes immutable
candidate **C** on the configured target and selects/qualifies C/C.tree. No
caller-chosen base, target, composition, candidate or test result is accepted.
`--dry-run` remains the non-fetching target/range preview above and rejects
`--agreement-ref` just as it rejects other admission/selection options.

V2 submit and same-key replay return `land_operation` and nullable
`current_candidate_job`; `job`, where present, aliases the current candidate,
never logical completion. Detached output preserves both identities. Replaying
the original submit key does not replenish the movement budget. Main movement
can create a successor immutable candidate, whose tests must run afresh; old
successful tests are history, not authorization for the successor.

* `fab land status OP [--wait] [--json]` sends `land.status` with `project`,
  `repo`, `land_operation`, authorized by the existing scoped `job.read` grant.
  The reply carries the logical `state`/`phase`, `revision`,
  `current_candidate_job`, ordered immutable `candidates`, `reason`,
  `next_action`, and `not_before`, plus `reviewed_tip`/`reviewed_tree`,
  `candidate_tip`/`candidate_tree`, and `target_ref`. JSON preserves the full
  history. `--wait` adds `seen_revision` and `timeout_ms`, using the existing
  server-side event wait/policy clamp, not a get/sleep or terminal-child loop.
* `fab land resume OP --key NEW_KEY [--detach] [--json]` sends `land.resume`
  with the same scope and explicit `key`. The backend revalidates
  `job.submit`, `job.land`, original-operation ownership and control rules.
  This grants one bounded tranche on the **same** operation. Retrying a lost
  response uses that same resume key; a replay is not another tranche. The
  client never resumes automatically or mints a resume key silently.

Only logical `LANDED` exits zero as completed. `FAILED` preserves its nonzero
exit code, `CANCELLED` exits 130, `REFUSED` exits 2, and `UNKNOWN`, active work or
`DEFERRED_UPSTREAM` exit 94 when observed without further waiting. A child
`SUCCEEDED` is not `LANDED`. The human output distinguishes reviewed L from
candidate C; a successful operation names C as landed, never L merely because
L was reviewed. Budget exhaustion remains honest deferred work with the next
action visible; it is neither a test failure nor a successful land. Unknown
pushes are reconciled by the backend before a successor can be attempted.

Both clients speak `input.check`, `input.put` and `job.artifacts`
(`client/cmd/fabc/data.go`), though `bin/fabc` still sends a call
carrying `--input` or `--artifact` to Python. `node.list` (`fab nodes`,
`fab capacity`, and listing holds) and `admin.node.hold` (`fab maint`,
`fab book`) are the node verbs' ops. `job.submit` takes `compiler_use`, `input` (a digest
from `input.put`), `artifacts` (literal relative paths) and
`threads_max` beside its earlier fields.
`job.wait` is a server-side long-poll: the request carries
`seen_revision` and `timeout_ms` (clamped server-side to the policy's
`wait.max_ms`). The client's `follow` loops it, never get+sleep. A placement
retry increments the job revision and wakes this same wait after commit, even
when the state stays ACCEPTED; a timed-out wait also refreshes queue age.

**Multiplexed waits (`job-wait-mux/1`).** An opted-in follower on the
existing forced-command SSH gateway can use one connection for several independent
waits. Only a successful `hello` that advertises `job-wait-mux/1` permits the
client to send `{"op":"job.wait.mux","project":"..."}`. The opener pins that
project and the SSH identity; success is `{"ok":true,"max_jobs":N}`. The
service policy `wait.mux_max_jobs` accepts 0 through 128 and defaults to 0 (not
advertised). To roll back, set it to 0 and restart fabd so it reads the new
policy; ordinary `job.wait` is unchanged.

After the opener, client frames are at most 4 KiB and are either
`{"op":"wait","id":1,"job":"job_...","seen_revision":null,"timeout_ms":30000}`
or `{"op":"cancel","id":1}`. IDs are positive integers, unique in flight;
each canonical job ID can have only one wait in flight on the stream. Revision
and timeout have the ordinary `job.wait` semantics. Replies carry the same `id`
and either `{"ok":true,"job":...}` or `{"ok":false,"error":"...","detail":"..."}`;
later waits can answer first. Each member needs its own `job.read` grant,
rechecked with the credential before returning a job. `cancel` drops only the
waiting read, with no acknowledgement; it never cancels the job.

An idle stream may close after `wait.max_ms`. Drain or loss permits a read-only
reconnect from each job's last seen revision, within the existing follow
patience; it never resubmits work. A protocol or credential error can be
uncorrelated and close the stream. Refusal is not a fallback signal: legacy
waits are used only when a successful hello does not advertise the feature.

**A stream per follower (`job-wait-mux-follow/1`).** A fabd that advertises it
moves the stream's own connection out of its principal's
`stream.max_connections_per_principal` count once the opener arrives, as a
`job.wait` moves its charge to its job; each member stays charged to
(principal, job). Every follow of the compiled client (`fab test`/`build`/`run`,
`fab job wait`, `fab land`, the waits of `fab tail`) then holds one stream for
its job instead of a new channel per revision, and opens it only where the hello
names both features; elsewhere its waits stay legacy, so a fabd without the
charge move never sees one stream per waiting client of a key.

`job.get`, `job.wait`, `job.list`, and the queued rows of `status.read` and
`capacity.read` expose the existing queue evidence as `queue`: `waited_s`
is elapsed seconds since submission (including retries, not a measurement of
the current queue episode), `tries` is the recorded retry count,
`next_attempt_at` is a future `job_queue.not_before` epoch second or null,
and `placement_eta_s` is null. The retry deadline is only a **next attempt not
before** bound, never a placement ETA: pressure and occupied cores do not
prove when placement will succeed. Missing queue metadata, missing reasons
and expired retry bounds remain unknown; the clients say so explicitly. A
job outside ACCEPTED has `queue: null` and never inherits an old queue refusal.
On `capacity.read` a queued row's `queue.blocker` is `{kind: "pin", host, node:
"held"|"excluded", owner}` when the caller's own pin that never moves (strict, or
`node.pin_fallback` queue) names a node fabd deliberately keeps from placement,
else null (`fabd/engine.py` pin_blocker); `owner` names who keeps the hold, never
its reason. fleetd's "unplaced jobs" bar counts such a job apart, never as fab
failing to place.
`reason` preserves the entire native last refusal (including every node's
lawful refusal); a terminal result supplies its own reason instead. List and
queued rows retain the full submitted `resources` and `placement` ask. This
is a projection of existing rows, not another queue, watcher, or placement
policy. List remains page-bounded with indexed queue/result joins, without
per-job history reads. Both clients' existing wait/status output shows queue
age, changed reasons, the next-attempt bound and unknown placement ETA; no
extra process or timer runs at rest.
`job.log` pages `offset`/`limit` bytes, or answers `tail` bytes / `lines`
lines counted from the log's end (stored or live on the node); `tail` and
`lines` clamp to `log.tail_bytes` / `read.tail_lines`. A finished job's
stored log is only its last `log.tail_bytes`; `job.log` with `node: true`
reads the log file on the job's node instead, running or finished:
`limit` bytes (default and cap `read.page_bytes`; 0 reads none) from
`offset` (default 0), both nonnegative integers or INVALID, answering
`text`, `offset`, `next`, `size` (the file's bytes), `eof` (`next` reached
`size`) and `node`. A window past the end answers no bytes with the size.
A job with no node yet answers no bytes and `size` null; a node that no
longer holds the file refuses NOT_FOUND. The caller needs `job.read`, as
for every `job.log`. Every job op's
`job` field takes a job id or the run's node-side effect key, the id
`fab status --job` and `fab tail` carried. `status.read` and
`capacity.read` answer inside the caller's `job.read` grants — a domain
admin sees all — the old verbs' any-seat node read in grant terms.
`capacity.read` probes each inventoried node live and read-only: the
answer reports, it never writes placement's down-cache.

### Forge-key binding

`admin.forge.key.create` is domain-admin-only, checked again inside the writer before any key/file effect. It accepts `project`, `repo`, `remote_url`, independently verified `known_hosts`, optional `mode` (`existing`, the default, or explicit `generated`) and optional `key_path`. Existing mode uses the supplied absolute path or the admin-owned service setting `policy["forge.key_path"]` in `fabd.json` (shipped empty). Empty, unreadable, encrypted, unsafe or malformed paths refuse without generation or permission repair. A supplied path must be a private regular single-link file outside fabd state, never a symlink. Generated mode rejects a supplied path and creates/reuses only its state-owned per-repository key. Success returns the public half and canonical remote, never private material. Both modes retain repository-scoped credentials, strict host verification and isolated SSH options; an active binding to another remote refuses until explicitly revoked. `admin.forge.key.revoke` stops using the binding, not deletes the key. Existing-key files are never copied, chmodded, rewritten or removed by binding, revocation or project cleanup. Other projects/repos do not inherit an active credential from the service's default path.

### Binding and the gateway

The client binds by `--client-root`/`FABD_CLIENT_ROOT` holding
`fabd-client.json`, or directly by `FABD_SOCKET` + `FABD_TOKEN_FILE`
(env wins over the file). A canonical local-key conf names `socket`,
`identity`, `project` and `repo`; a relative identity is under the client
root and an absolute identity is unchanged. If a token file is explicitly
bound it takes precedence over the local identity, with no key fallback on
failure. `FABD_PROJECT` and `FABD_REPO` override labels, never server grants.

The local request carries `auth: {public_key, signature}`: the first two
fields of `identity.pub` and an OpenSSH SSHSIG from `ssh-keygen -Y sign`
under `fabd/agreements.py`'s `PROOF_NAMESPACE` (`fabd-socket/1`), over
`domain_id + NUL + challenge + NUL + public_key` (UTF-8). This is not
fleetd's `key`/`sig` proof. Every call signs its own hello, including retries
and reconnects; no proof is cached, no key is created or registered, and no
agent or interactive credential is used. Missing hello proof fields and
unreadable or unusable identities refuse explicitly as `UNAUTHENTICATED`
without sending the operation or printing signer diagnostics. Signing is
bounded by the call's existing operation timeout.

A gateway conf names host, port, user, `identity`, `known_hosts`, `alias`,
`ssh_persist_s`, `ssh_connect_timeout_s`. It may also name `hosts`, an
ordered list of addresses of the same gateway (same port, same pinned host
key); `hosts` wins over `host`, and `host` keeps the first for older
readers. With two or more, a call dials the address remembered within
`door_remember_s` (default 60, `client.door_remember_s`; 0 probes every
call) under `/tmp/fabc-UID/door/`, else the first in order that accepts a
TCP connect within `door_probe_s` (default 2, `client.door_probe_s`). A
no-answer before fabd's hello forgets the remembered address and goes on to
the next in order; once the request frame went out, a no-answer is UNKNOWN
and is never sent down a second address. With none answering, the
Unreachable names each address and why. A gateway binding dials
`ssh -F none -T` with BatchMode, IdentitiesOnly, no agent, the pinned
host key and per-key ControlMaster/ControlPath/ControlPersist; the
ssh channel's stdin/stdout carry the same frames, so fabd sees one
ordinary connection. The client's ssh key IS the identity — no token
exists on that path.

### Exit-code contract (the client's half)

- Job verbs exit with THE JOB'S code: SUCCEEDED→0, FAILED→its
  `exit_code` (null or 0→1), CANCELLED→130, anything else→94.
- 94 UNKNOWN — no answer was observed; the outcome is unknown and the
  retry keeps the same `--key` (`; outcome UNKNOWN, retry with --key K`
  on the UNKNOWN line). `call_retrying` retries ONLY Unreachable:
  immediate + 0.5/1/2/4/8 s sleeps, six attempts, request bytes never
  change. A Refused (`ok:false`) is an answer — never retried — and
  exits 2.
- 1 — usage and local failures (bad argv, git errors, unreadable files);
  2 — an unknown top-level verb or a refusal. `fabc admin` and
  `fabc client-init` are NOT in the compiled client's scope and stay on
  the Python client.

### A call cut after its request

A restart of fabd ends every connection in flight, the door's ssh
channels too (ssh exits 255 and says nothing). The request may have
been carried out, so no answer is UNKNOWN. Some ops leave the same
state when they arrive twice. Both clients send these again when
they get no answer (`transport.py RESEND_SAFE`, `fabd.go ResendSafe`),
on `call_retrying`'s schedule (0.5/1/2/4/8 s). The ops are
`job.artifacts` (a read), `source.put` (a bundle's objects are
stored under their own ids, and the whole bundle is sent each time)
and `node.gc` (one pass removes what its policy calls garbage at the
time it runs; a second pass after a cut finishes the first). Any
other op gets no answer, is sent once, and stays UNKNOWN. A refusal
is an answer and is never sent again.

### A stopping fabd drains

On SIGTERM fabd takes no new call and lets each call in flight answer
within `service.drain_s` (30 s). A long poll (`job.wait`,
`land.status`) answers what it holds at once. A call still running
when the window ends is cut, as before, and fabd's log names its op.
The door's unit stops fabd alone (`KillMode=mixed`, owned by
`scripts/fabd_node.py`), so the gateway's ssh channels stay up through
the drain.

A connection that has sent no request gets this hello answer:

    {"ok": false, "error": "DRAINING", "wait_s": N, "detail": "..."}

Nothing was asked, so both clients dial again for every op
(`transport.py _redialing`, `fabd.go dial`). They keep dialing through
each DRAINING answer and each no-answer that comes before the request
(the old fabd gone, the next one not yet up). They stop when the
first DRAINING answer's `wait_s` and 20 s more have passed (`DRAIN_START_S`:
on 11-14 the next fabd answered 0.8 to 17.2 s after each stop). The
dials are at most 2 s apart. `wait_s` is what is left of the drain,
plus `service.stop_drain_s`, plus the store's close wait (10 s), plus
the gateway's stop (`gateway.restart_backoff_s`). A door with several
addresses tries the next address first.

`service.drain_s` covers the calls that are one store transaction
(sqlite waits 5 s for the writer) or one node command (`ssh.timeout_s`,
30 s). Calls with longer bounds of their own are cut at the window's
end: `node.wake` and `disk.run` (300 s), land's git steps (600 s) and
scans (300 s), and a slow `source.put`. `source.put`, `job.artifacts`
and `node.gc` are sent again after a cut, as above.

## The two fabc files in a minted release

A release holds `bin/fabc` and `bin/fabc-client`. `bin/fabc` is the tree's
Python shim, which execs `bin/fabc-client`; `bin/fabc-client` is the compiled
client built from `client/cmd/fabc`. The deploy door takes only a compiled
binary as `--fabc` and refuses the shim ("not an ELF binary"). Anything that
carries a release's clients forward, such as release follow when `client/` is
unchanged, carries `bin/fleetc` and `bin/fabc-client`
(`fabd/releasefollow.py` CARRIED_CLIENTS).
