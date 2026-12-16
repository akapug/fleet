/**
 * The contract between the rule host (rust/crates/fleetd-rulehost) and one rule file.
 *
 * A rule file is one module. It exports `descriptor` and `judge`, and nothing else is read from it. The world it runs
 * in has no filesystem, network, clock, random source or module loader: the only way out is `host.fact`, and the only
 * way to have an effect is the verdict it returns: its `effects` are named host ops (`EffectTable`), which the host
 * hands its caller and the caller carries out after the verdict, journaled. A rule writes nothing itself.
 *
 * Erasable syntax only (types, interfaces, annotations): `fleetd/hooks/rules/strip.mjs` turns `ts/<name>.ts` into
 * `js/<name>.js` by blanking the types, so line and column numbers are the same in both.
 */

export type Json = null | boolean | number | string | readonly Json[] | { readonly [key: string]: Json };

/** The scalars of one hook call, read from its payload before any rule runs. Frozen. */
export interface Facts {
  /** `hook_event_name`, or "PreToolUse" when the payload names none. */
  readonly event: string;
  /** `tool_name`; "Bash" when it is absent and there is a command; otherwise null. */
  readonly tool: string | null;
  /** `tool_input.command` when it is a string. */
  readonly command: string | null;
  /** How many characters `command` is, as Python's `len()` counts them (code points); null when there is none. */
  readonly command_chars: number | null;
  /** `cwd` when it is an absolute path. */
  readonly cwd: string | null;
  /** The seat the caller was authenticated as, when the host knows it. */
  readonly seat: string | null;
  /**
   * The path a FILE tool names as its subject — `Write`, `Edit`, `MultiEdit` and `NotebookEdit` put it
   * in `tool_input.file_path` / `notebook_path`, never in `command`. Null for a shell call or when the
   * payload names no target.
   *
   * A rule that decides about a destination must read this, not the command: a file tool carries no
   * command, so a rule that judged `command` alone would see every file write as an empty call.
   */
  readonly target: string | null;
}

/** One word of a shell command, quotes gone. `dynamic` means the shell has yet to expand it. `glob` is an unquoted `*`,
 * `?`, `[` or a `{a,b}` brace list: the shell may expand it to other words, so a rule that resolves a path from it, or
 * skips a word it cannot judge, must read it. A `git.calls`/`git.push_words` word carries both flags. */
export interface ShellWord {
  readonly text: string;
  readonly dynamic: boolean;
  readonly glob?: boolean;
}

/** A word as `shell.parse` answers it: everything `shellread.Word` knows of it. */
export interface ShellReadWord extends ShellWord {
  /** An unquoted `*`, `?`, `[` or a `{a,b}` brace list: the shell may expand it to other words. */
  readonly glob: boolean;
  /** Null for a literal; otherwise the text before its first expansion (even one settled from a binding). */
  readonly literal_prefix: string | null;
  /** An unquoted expansion (or a quoted `$@`, array-at, name-at) may change argv's word boundaries. */
  readonly split: boolean;
}

/** One simple command of the call's command text, past its assignments and wrappers (`shellread.Command`). */
export interface ShellCommand {
  /** The program's base name, "" when the first word is an expansion. */
  readonly program: string;
  /** top, subst, shell-c, heredoc or remote. */
  readonly origin: string;
  /** A remote command's ssh destination as spelled (no user@, no :port); null when unsaid. */
  readonly host: string | null;
  /** argv, the program first. */
  readonly words: readonly ShellReadWord[];
  /** `words` past the program. */
  readonly args: readonly ShellReadWord[];
  /** `NAME=value` before the program, and an `env` wrapper's. */
  readonly assigns: { readonly [name: string]: ShellReadWord };
  /** [operator, target]: `>`, `>>`, `<`, `<>`, `>|`, `>&`, `<&` (`&>` is `>`); a `>&2` fd duplication is not here. */
  readonly redirects: readonly (readonly [string, ShellReadWord])[];
  /** The directory it runs in, from the call's cwd and the cd chain before it; null when it can't be said. */
  readonly cwd: string | null;
  /** A prior cd's success is no longer required by this command's && chain. */
  readonly cwd_unsettled: boolean;
  /** Every directory it may run in, whichever earlier literal cd failed. Empty when that cannot be said: a candidate
   *  is unknown, or `ShellRead.cwd_unsettled` (a subshell's or pipeline's cd, a loop, pushd, eval, env -C), so
   *  `(cd /home) && rg x .` never names /home. A rule reads it alone; empty means every relative path is unknown. */
  readonly cwds: readonly string[];
  /** The wrapper programs it ran under (`env`, `sudo`, `timeout`, ...), outermost first. */
  readonly wrapped: readonly string[];
  /** [text, delimiter was quoted] of the here document it reads; null when none. */
  readonly stdin_body: readonly [string, boolean] | null;
  /** The index in `commands` of the command a single `|` piped into this one; null when none. */
  readonly piped_from: number | null;
}

/** The host's one reading of the call's command text (fleetd/hooks/shellread.py `read`, the Rust port's answer). */
export interface ShellRead {
  readonly commands: readonly ShellCommand[];
  /** [program, text] of each body in a language the reader leaves alone. */
  readonly scripts: readonly (readonly [string, string])[];
  /** Why part of the text went unread (`quote`, `heredoc`, `too deep`, `RecursionError`, ...), or null. */
  readonly unread: string | null;
  /** The names the text bound to a literal, as the reader settled them. */
  readonly bound: { readonly [name: string]: string };
  /** Each word a variable was given (`x=...`, `export x=...`, a `for x in` list), literal or not. */
  readonly assigned: readonly ShellReadWord[];
  /** How many `while` and `until` loops it read. */
  readonly loops: number;
  /** Each `for`, `while` and `until` loop it read: `commands[first..end]` run once per time round (a `while`'s condition
   *  with its body, a `for`'s body past `do`, and the substitutions inside them); `items` is a `for`'s list past `in`,
   *  null for a `while`/`until` or a `for` that names no list. An `xargs` that starts its command once per input item
   *  (-I, -n 1, -L 1) is a loop of kind `xargs` over that one command. gen5-only (hub_cost.loop_burst). */
  readonly loop_bodies: readonly { readonly kind: "for" | "while" | "until" | "xargs"; readonly items: readonly ShellReadWord[] | null; readonly first: number; readonly end: number }[];
  /** The reader flattened control flow around a cd, so no command's cwd can grant project-scoped authority. */
  readonly cwd_unsettled: boolean;
}

/** What `path.stat` answers: one lstat (or one stat through links), taken on first ask and the same for the rest of the
 *  call. A path it cannot stat is an answer too: `exists` false, `error` the errno's name (`ENOENT` is Python's
 *  FileNotFoundError, any other its OSError); `error` is null when the stat answered. */
export interface PathStat {
  readonly exists: boolean;
  readonly kind: "file" | "dir" | "symlink" | "other" | null;
  readonly size: number | null;
  readonly mtime_ns: number | null;
  /** How many names the inode has (`st_nlink`); null when the stat did not answer. */
  readonly nlink: number | null;
  readonly error: string | null;
}

/**
 * The host object. `fact` is answered by Rust on first ask inside a hook call, kept for the rest of that call, and
 * written to the call's fact log. A rule may ask only the facts its descriptor lists: any other ask throws, and the
 * rule's answer is `cannot_decide` whatever it then returns.
 */
/**
 * EVERY FACT A RULE MAY ASK FOR, AND WHAT IT ANSWERS (11-25, contract extension 2).
 *
 * This was three hardcoded overloads, so a rung whose read was not `setting`, `path.stat` or
 * `shell.parse` could not be hosted at all — the type checker refused the call and no amount of
 * declaring the fact helped. That closed the door on most of the 46 rungs, whose reads are git, pane
 * and seat lookups rather than settings.
 *
 * A fact is DECLARED here and REGISTERED in the host (`facts.rs` `FactHost::with`); declaring one here
 * without a reader is a type-check pass and a runtime refusal, which is the right way round: the rule
 * compiles, the host decides. Adding a name is additive — the unknown-name refusal below still bites,
 * so a typo is still a compile error rather than a silent `undefined`.
 */
/** One path `git.path_log` read: the path under the worktree top, and its commits newest first. */
export interface PathLogRow {
  readonly path: string;
  readonly commits: readonly { readonly sha: string; readonly ago: string; readonly subject: string }[];
}

export interface FactTable {
  setting: { args: [key: string]; answer: Json };
  /** `os.path.realpath` of an absolute path (`strict=False`): the canonical name, symlinks resolved and a missing tail
   *  kept as spelled (rust/crates/fleetd-rulehost/src/path_facts.rs, Python 3.14's `posixpath.realpath` ported). */
  "path.realpath": { args: [string]; answer: string };
  /** One stat of an absolute path: an lstat for a bare string; `{path, follow: true}` stats through links, as
   *  `os.path.exists`, `isdir` and `getsize` do, and `{path, follow: false}` is `lexists`'s lstat. */
  "path.stat": { args: [path: string | { readonly path: string; readonly follow: boolean }]; answer: PathStat };
  /** The whole file as UTF-8 text, newlines as they are (`{text}`), or why `open(path, encoding="utf-8").read()` raises
   *  or refuses (`{error}`: the errno's name, `decode`, or `too_large` past the reader's bound, never cut).
   *  `{path, lossy: true}` is `open(path, "rb").read().decode("utf-8", "replace")`: never `decode`, and `bytes` the
   *  raw length read. */
  "path.read": {
    args: [path: string | { readonly path: string; readonly lossy: boolean }];
    answer: { readonly text: string; readonly bytes?: number } | { readonly error: string };
  };
  /** `len(os.listdir(path))`, or null when listdir raises. */
  "path.entries": { args: [path: string]; answer: number | null };
  /** Bounded `os.scandir(path)` entry names up to `cap`, stopping on overflow or OS error. */
  "path.listdir": {
    args: [{ readonly path: string; readonly cap: number }];
    answer:
      | { readonly ok: true; readonly names: readonly string[]; readonly read: number }
      | { readonly ok: false; readonly overflow: boolean; readonly read: number };
  };
  /** The notes of a repo memory folder a write repeats (memorygc.duplicates, scored by fleetd-housekeeping
   *  memory_gc::telling_words): each sibling .md but `only` and an index, a single-link regular file that reads as UTF-8,
   *  scored against `text`; [name, score] for each at or past `bar`, in name order, the score unrounded. The host keeps
   *  each sibling's words until its stamp (dev, ino, size, mtime, ctime) moves (fleetd-hooks facts/memory.rs). `ok` is
   *  false when the folder will not list or holds more than `cap` entries. */
  "memory.duplicates": {
    args: [{
      readonly folder: string;
      readonly only: string;
      readonly text: string;
      readonly bar: number;
      readonly cap: number;
      readonly index_names: readonly string[];
    }];
    answer:
      | { readonly ok: true; readonly pairs: readonly (readonly [string, number])[]; readonly listed: number; readonly fresh: number }
      | { readonly ok: false; readonly overflow: boolean };
  };
  "shell.parse": { args: []; answer: ShellRead };
  /** A text the rule hands over (a shell script it read) read as `shellread.read(text, cwd=cwd)` reads it: no
   *  environment, depth 4. Pure parsing; the rule reads the file itself (`path.read`). */
  "shell.read": { args: [{ readonly text: string; readonly cwd: string | null; readonly home?: string }]; answer: ShellRead };
  /** A value from the call's environment, resolved by the host rather than read by the rule. */
  "env": { args: [name: string]; answer: string | null };
  /** One git command of the call, as `git.calls` answers it (`_git.git_call`, `wants_help`, `push_words`): its physical
   * `-C` directory, its verb, the words after it, whether `-h`/`--help` is among them, its `git push` words (those of
   * the push in a `git subtree push` too), and the environment its own words set. */
  "git.calls": { args: [{ readonly verbs: readonly string[] }]; answer: readonly GitCall[] };
  /** The git directory governing a path and the branch its HEAD names (`_git.head`): null branch on a detached HEAD,
   * both null outside a repo. */
  "git.head": { args: [dir: string]; answer: GitHead };
  /** `stash_lane._worktree(dir)`: whether `dir` is a linked worktree (its gitdir has a `commondir` regular file) and the
   * branch HEAD names there, read from `_git.head(os.path.realpath(dir))`. `linked` is false and `branch` null outside a
   * repo, exactly as `_worktree` answers `(False, branch)`. Read from files, never git. */
  "git.worktree": { args: [dir: string]; answer: GitWorktree };
  /** `stash_lane._own_top_stash`'s read: the TOP stash entry's reflog subject (`git stash list --format=%gs`, its first
   * non-empty line, stripped). The Python rung runs `git stash list`; this reader reads the last BOUNDED slice of
   * `<common>/logs/refs/stash` and never spawns git. `proven` is false when the files backend cannot establish the
   * answer — a non-files (reftable) ref store, a `refs/stash` with no reflog, a reflog last line with no subject, or an
   * unreadable reflog — so the rule DEFERS that call to Python (`not_moved`) rather than guessing: `subject` is "" and
   * must not be read as an empty stack. `proven` is true with `subject` "" only for a stack the reader has PROVED
   * empty (no reflog and no `refs/stash`). */
  "git.stash_top": { args: [dir: string]; answer: GitStashTop };
  /** `_git.common_dir(gitdir)`: the shared git directory a linked worktree's gitdir resolves to through its `commondir`
   * file, or the gitdir itself when it has none. Read from files, never git. */
  "git.common_dir": { args: [gitdir: string]; answer: string };
  /** `_git.remote_slugs(at)`: `{remote name: "owner/repo"}` from the `remote "<name>"` sections of the config governing
   * `at` whose `url` a GitHub slug parses; null when there is no git directory there or the config will not read. */
  "git.remote_slugs": { args: [dir: string]; answer: RemoteSlugs | null };
  /** Where a push from `dir` goes, read from every config file git reads and never from git (gen5-only: to
   *  `git.remote_slugs` an unknown remote and one that lives elsewhere look the same). */
  "git.push_to": { args: [GitPushAsk]; answer: GitPushTo };
  /** `public_push._public_known(environ)`: `judge.public_repos` merged with the fab keeper's visibility cache at
   * `<fab home>/_global/.state/<judge.visibility_cache>`, whose fab home is the one the CALLER's environment resolves
   * (`fleethome.resolve_fab`: FAB_HOME, else FLEET_HOME/MELD_HOME, else `~/.fab`). The ask names the two settings the
   * rule read; the environment and the caller's cwd are the host's own (the same ones the `env` fact answers from). A
   * missing cache adds nothing; one that will not read is `unread`. */
  "public.known": {
    args: [{ readonly public_repos: readonly string[]; readonly visibility_cache: string }];
    answer: PublicKnown;
  };
  /** `shared_checkout._moves_checked_out_ref`'s read: the ref `<dir>/.git/HEAD` names, as `ref: <ref>` spells it — the
   * FULL `refs/heads/<branch>`, which is what Python compares a `git update-ref` argument against — or null on a detached
   * HEAD or when the file will not read. Read from the file at `<dir>/.git/HEAD` (never a walked gitdir, never git). */
  "git.checked_out_ref": { args: [dir: string]; answer: string | null };
  /** `shared_checkout._ff_state(top, remote, branch)`: whether `[remote "<remote>"]` is in `<top>/.git/config`, the remote
   * `branch.<branch>.remote` names there (null when unset), the branch `<top>/.git/refs/remotes/<remote>/HEAD` names
   * (null when the clone recorded none), and whether `git --no-optional-locks status --porcelain` printed nothing
   * (null when it failed or ran past its bound). */
  "git.clean_ff": {
    args: [{ readonly top: string; readonly remote: string; readonly branch: string }];
    answer: {
      readonly remote: boolean;
      readonly tracks: string | null;
      readonly head: string | null;
      readonly clean: boolean | null;
    };
  };
  /** `shared_checkout._shared_top(path)`: the shared checkout `path` stands in, or null. A primary worktree that has a
   * linked lane, whose repository declares a `fab "guard"` `profile` among `judge.rail_profile`'s words, and whose top
   * the registry holds. Read from files and the registry, never git. */
  "shared.top": { args: [{ readonly path: string; readonly rail_profile: string }]; answer: string | null };
  /** `shared_checkout.opted_in(top)`: `work.shared_checkout_projects` names the top by its basename, or by a registry
   * project's key or `name`. */
  "shared.opted_in": { args: [{ readonly top: string; readonly projects: readonly string[] }]; answer: boolean };
  /** `fabd.workclaims.read_claims_strict(<chat>/.claims.json)`: the decoded lease ledger (`state`, null when it could
   * not be read), `now_mono` — the monotone clock its rows expire against — and `unreadable`, the reason the ledger
   * could not be read or decoded, which the rung refuses fail-closed on. `state` is null exactly when `unreadable` is a
   * sentence, so a missing ledger is never read as an empty one. */
  "claims.state": { args: []; answer: ClaimsState };
  "git.ignored": { args: [dir: string, path: string]; answer: boolean | null };
  /** Each local `git push` of the call as `_git.git(call, "push")` finds it, with what `git.calls` leaves out: every word
   * after `git` (`args`, text only), the names assigned before it (`assigns`), and a glob reading on the push's words. */
  "git.push_words": { args: []; answer: readonly GitPush[] };
  /** `git -C at rev-parse --verify <rev>^{commit}`, bounded by `seconds` (`judge.attribution_git_seconds`): its exit code
   * and stdout, or null when it could not run or ran past the bound. */
  "git.rev_parse": { args: [{ readonly at: string; readonly rev: string; readonly seconds: number }]; answer: GitRun | null };
  /** `whatchanged.path_log(at, paths, limit, commits, budget_ms)` (rust/crates/fleetd-hooks/src/facts/path_log.rs): the last
   * `commits` non-merge commits on each of the first `limit` `paths` that exist in the worktree above `at` (or whose directory does: a
   * file a revert deleted), newest first,
   * a path with none left out. [] outside a repository or when no name resolves; null when a git failed or the whole
   * read ran past `budget_ms` (every git killed then), which the rule reads as "say nothing". */
  "git.path_log": {
    args: [{ readonly at: string; readonly paths: readonly string[]; readonly limit: number; readonly commits: number; readonly budget_ms: number }];
    answer: readonly PathLogRow[] | null;
  };
  /** seat_attribution `_published_tips`' reads past its own word checks: the push destination of the remote `target`
   * names (null: the one `branch.<b>.pushRemote`, `remote.pushDefault`, `branch.<b>.remote` or "origin" names), its one
   * push url, and the commits of its live refs this clone holds. `ok` false when any of that did not read cleanly; when only
   * the live refs did not answer, `commits` are the target's tracking refs, if its one fetch url is that push url. */
  "git.published_tips": { args: [{ readonly at: string; readonly target: string | null; readonly seconds: number }]; answer: PublishedTips };
  /** seat_attribution `_other_remote_tips`: the live branch and tag commits of every other configured remote this clone
   * holds, sorted; [] when none read. */
  "git.other_remote_tips": {
    args: [{ readonly at: string; readonly target: string | null; readonly destination: string | null; readonly seconds: number }];
    answer: readonly string[];
  };
  /** seat_attribution `_scan_commits`: the first commit of `revs` past `excluded` (at most `cap`) that credits a model
   * (`attribution.credit` with `marks` and `models`), as [sha, what credits it]; `rc` is rev-list's exit code. Null when
   * git could not run or ran past `seconds`. */
  "git.scan_commits": {
    args: [{
      readonly at: string; readonly revs: readonly string[]; readonly excluded: readonly string[]; readonly cap: number;
      readonly seconds: number; readonly marks: Json; readonly models: Json;
    }];
    answer: CommitScan | null;
  };
  /** One top-level field of the hook payload (`call.payload.get(key)`), null when there is none. The host answers it.
   *  The `tool_input` of a write tool (Write, Edit, MultiEdit, NotebookEdit) always fits the fact cap: past it, or past
   *  2,048 edits, the host keeps the tool's own fields and heads of its texts, 64 KiB in all, and says so in names it
   *  discards from what comes in. A Write carries `content_bytes`, `content_lines` and `content_cut: true` (a NotebookEdit the same of
   *  `new_source`): file-write reads the whole content's counts, memory-stamp and quote-check only the head. An Edit and
   *  a MultiEdit carry `edits_bytes`, every old and new text counted, and `edits_cut: true`; their texts are then heads,
   *  and `edits` the first rows, so a rule that needs the file they leave asks `edits_cut` before it applies one. */
  "payload": { args: [key: string]; answer: Json };
  /** The pane/seat facts the typing and custody rungs read. */
  "pane.state": { args: [handle: string]; answer: { text: string; dead: boolean } | null };
  /** `_pane.target(program, words)`: the pane a send names, or why it names none (`pane_facts.rs`). A handle carries
   *  `{not_moved}` while the pane reads past it are Python's, so `pane_typing.py` performs live pane inspection,
   *  presence checks, and custody/panetyped writes. */
  "pane.target": { args: [program: string, words: readonly string[]]; answer: { handle: string | null; why: string | null; readonly not_moved?: string } };
  /** `_pane.agent(program, handle)`: the agent the pane host names in the pane, or null when it cannot say. */
  "pane.agent": { args: [program: string, handle: string]; answer: string | null };
  /** `_pane.composer(program, handle)`: the pane's input-box text and why it cannot be read ("" with a why then). */
  "pane.composer": { args: [program: string, handle: string]; answer: { text: string; why: string | null } };
  /** `_pane.present(program, handle, environ, transcript, ordinary_text=...)`: why a person is in the pane, or null.
   * The call supplies environ/transcript; argv supplies ordinary_text (static text plus explicit Enter only). The
   * caller-pane identity, opt-in and raw parked proof are part of this fact, all STUB until the facts lane. */
  "pane.present": { args: [program: string, handle: string, ordinary_text: boolean]; answer: string | null };
  /** `hosts.sends()`, `hosts.texts()`, `hosts.submits()` and `hosts.targets()` over every pane host: the spelling tables a
   *  send is recognised by. The host builds it from the adapters; the rule reads no module. STUB until the facts lane. */
  "pane.tables": { args: []; answer: PaneTables };
  /** `panecustody.admit(seat, handle, draft)`: whether this seat's own send explains the composer, SPENDING that send's
   *  record as it answers. The spend is a write, so the host makes it and the rule asks the answer. STUB until the facts
   *  lane: a rule has no store, and the spend is an effect no verdict carries. */
  "pane.custody": { args: [seat: string, handle: string, draft: string]; answer: boolean };
  "seat.sessions": { args: []; answer: readonly string[] };
  /** Every seat the register holds a record for (`<state root>/seats/<seat>.json`, a valid seat name), sorted. */
  "seat.names": { args: []; answer: readonly string[] };
  /** Whose this UserPromptSubmit prompt is, by what the hook can know as it runs: "owner" (its written transcript record
   * proves the owner's), "typed" (typed at the pane, no machine stamp or frame, record not yet written: the usual case at
   * hook time), "relayed" (a framed or stamped arrival, or a record that proves another writer). */
  "prompt.provenance": { args: []; answer: "owner" | "typed" | "relayed" };
  /** `_seat.of(payload)`: the seat whose mail the call is about. `not_moved` is its NotMoved (another estate's call). */
  "seat.of": { args: []; answer: { readonly seat: string | null } | { readonly not_moved: string } };
  /** `home.chat_name()`: the caller's FLEET_CHAT_NAME, recut to its keeper; null when unset. */
  "seat.chat_name": { args: []; answer: string | null };
  /** `sessionstart.answer(payload)`, the join and its notice line. `not_moved` is a NotMoved it raised; `failed` names
   * the exception type of any other failure. */
  "sessionstart.answer": { args: []; answer: SessionStartAnswer };
  /** `compaction.for_hook(payload)`: the bounded carry after a compact or a resume (`""` when none), plus its
   *  content digest (`null` when empty) and any pending post-answer effects (`nag_consume`, `skill_receipt`). */
  "compaction.carry": {
    args: [];
    answer: {
      readonly text: string;
      readonly digest: string | null;
      readonly nag_consume?: { readonly session: string; readonly dev: number; readonly ino: number; readonly size: number; readonly mtime_ns: number };
      readonly skill_receipt?: { readonly session: string; readonly identity: string; readonly skills: readonly string[] };
    };
  };
  /** `directives.scope_note(call)`: the act's note beside an open directive it narrows, once per context.
   *  A string is the line when there is no session to latch. Null is already said, or no note. The object is the
   *  line plus the pending `mark_scope_note` (the reader does not write the latch). */
  "directives.scope_note": { args: []; answer: string | null | { readonly line: string; readonly session: string; readonly agent: string | null; readonly steer: string } };
  /** `directives.prompt_lines(payload)`: the open directives said on a prompt (`""` when none) and the exact directive
   *  ids rendered, so a later effect binds/teaches against what was actually read. `teach` is present (true) when the
   *  long header is owed (`hooktext.teach`), `bind` when Python binds the seat's session; the reader writes neither. */
  "directives.prompt_lines": { args: []; answer: { readonly text: string; readonly ids: readonly string[]; readonly teach?: boolean; readonly bind?: boolean } };
  /** `compaction.refocus_turn(payload)`: the refocus line when due (`""` otherwise), the exact prior `turn_count`,
   *  and `goal_digest` (`null` when none). `write` is the pending counter update when this prompt is counted
   *  (`expect` is the count just read, `value` is what gets stored, `0` when due). `cursor` is the updated warm
   *  `refocus_goal.json` cursor when due. Resolves both harness `/goal` and task-ledger fallback natively
   *  (gen3 5268199cce74); the line ends with `refocus.question`, and it never answers `due` (an unreadable ledger is
   *  no line). */
  "refocus.turn": {
    args: [];
    answer: {
      readonly line: string;
      readonly turn_count: number;
      readonly goal_digest: string | null;
      readonly write?: { readonly session: string; readonly expect: number; readonly value: number };
      readonly cursor?: { readonly session: string; readonly cursor: Json };
      readonly due?: boolean;
    };
  };
  /** `owneraskprompt.prompt_lines(payload)`: `{text:""}` when the ask is off, a subagent, or there is no seat.
   *  An unreadable ask throws `not_moved:ownerask.prompt_lines`. */
  "ownerask.prompt_lines": { args: []; answer: { readonly text: string } };
  /** `interrupts.take(home.global_dir(), seat)`, READ, NOT CONSUMED (`interrupts.peek`): the lines the seat reads, and
   *  the ids of EVERY note a take consumes (a failed note, or one naming no sender, is consumed and never read); null
   *  with no state root. The rule consumes them with a `consume_note` effect naming exactly these ids. An id is null
   *  for a note whose persisted id is absent, empty or not a string: there is no identity to claim it by. `unreadable`
   *  (with why) when the notes file is there and will not read (Python's `interrupts.NotesUnreadable`): never no notes. */
  "interrupts.take": { args: [seat: string]; answer: { readonly notes: readonly string[]; readonly ids: readonly (string | null)[] } | { readonly unreadable: string } | null };
  /** `dropwatch.current() is not None`: the silent-drop pass is bound in this process. */
  "dropwatch.bound": { args: []; answer: boolean };
  /** The bound lane ledger's rows for this call (`laneledger.current().rows(payload)`), null when no ledger is bound.
   *  Scoped to the call: when its `tool_input` names a task (`task_id`, else `shell_id`), only the rows whose `agent`
   *  is that task or ends in `/<task>` (the whole census outgrows the fact cap on a long session); a call that names no
   *  task reads every row. A `last_say` of more than 256 characters comes with each run of blanks as one space, ending
   *  after its first 256 non-blank characters: stop-quiet reads it collapsed and cut to 80, alike for the whole line. */
  "lane.rows": { args: []; answer: readonly LaneRow[] | null };
  /** One lane's dirty count and `git status` lines, read now (`LaneLedger.dirty_of`). */
  "lane.dirty": { args: [agent: string]; answer: { readonly dirty: number; readonly dirty_files: readonly string[] | null } };
  /** Stop-hook context and chat/beacon/held/arm checks supplied by the host for hosted Stop rules. */
  "stop.context": { args: []; answer: StopContext };
  "chat.inbox": { args: []; answer: StopCheck<EffectTable["inbox_latch"]> };
  "chat.beacon": { args: []; answer: StopCheck<EffectTable["beacon_latch"]> };
  "stop.held": { args: []; answer: StopCheck };
  "stop.away": { args: []; answer: StopCheck };
  "stop.reply": { args: []; answer: StopCheck };
  /** Pure world-state snapshot for hosted `reply_resolve` in `stop_clean.ts`: the `arrival.reply` index (Python's published one
   *  while current, else the same document the host builds from the store files: fleetd-hooks storeindex.rs),
   *  raw `prompt-census.json`, `stopreply` latch read, and reply settings. No decision logic in Rust: the rule resolves. */
  "stop.reply_data": { args: []; answer: StopReplyData };
  "stop.sensor": { args: []; answer: StopCheck };
  "stop.paused": { args: []; answer: StopCheck };
  /**
   * `transcript_read._inside(word, cwd, roots)`: is this word a path inside one of the call's transcript homes? The host
   * does the filesystem part (`_roots()` globs `door.hook_homes` and each codex home, and `os.path.realpath` resolves
   * both sides); the rule owns everything else. `cwd` is the command's own directory, or null.
   *
   * NOT a fact the host answers yet: it is a STUB (RULES.md, "Stubs until a fact exists"), answered from the case in
   * tests/parity/rulehost_fixtures.py. The facts lane gives it a Rust reader (`home.paths`, `config.homes` and the glob
   * are what it needs) before the rule is routed live.
   */
  "transcript.inside": { args: [text: string, cwd: string | null]; answer: boolean };
  "transcript.model": {
    args: [{ readonly path: string; readonly scan_bytes: number }];
    answer: { readonly model: string | null; readonly why: string | null };
  };
  /**
   * `pkill_pattern._matches_empty(pattern)`: `(empty, why)`. `empty` is true when POSIX ERE — the engine pkill links —
   * matches the empty string, false when it does not (including a pattern ERE rejects), null when the engine cannot say
   * (a resource failure, an unreachable library). `why` is the sentence the refusal embeds: `"the pattern is empty"`, or
   * `"the pattern matches the empty string, so it matches every command line"`, or the engine's reason for a null. A rule
   * cannot call `regcomp`/`regexec`, so this is a fact. Read by rust/crates/fleetd-rulehost/src/pkill_facts.rs.
   */
  "pkill.matches_empty": { args: [pattern: string]; answer: { readonly empty: boolean | null; readonly why: string | null } };
  /**
   * `os.geteuid()`: the caller's effective uid as text, which `pkill_pattern._own` spells as `-u <euid>` when a selector
   * names no owner. The host reads it from its own process (pkill_facts.rs); the rule never guesses it. NOT a `pkill.reach` argument: the rule builds the argv the rung builds, so the same argv is compared.
   */
  "pkill.euid": { args: []; answer: string };
  /**
   * `pkill_pattern._reach`'s count: how many of the caller's own processes `pgrep -c` matches over this argv. Null when
   * pgrep would exit with an error. A rule has no subprocess: pkill_facts.rs counts it from one /proc walk per call, as
   * pgrep would, and an option it does not count is an error (the rule cannot decide), never a guess.
   */
  "pkill.reach": { args: [argv: readonly string[]]; answer: number | null };
  /** `ownerwords.Index.find(span)` (with `refresh_miss(transcript)` on a miss): the newest record holding the span,
   *  or no hit, and `why` when the record is unreadable (`quote_check_facts.rs`). */
  "ownerwords.find": { args: [span: string, transcript: string | null]; answer: RecordFind };
  /** `ownerwords.Index.nearest(sentence, ignore=...)`: the nearest-record clause, or `why` when the record is unreadable
   *  (`quote_check_facts.rs`). */
  "ownerwords.nearest": { args: [sentence: string, width: number]; answer: RecordNearest };
  /**
   * `hashlib.blake2b(normalised_sentence, digest_size=8).hexdigest()`, the latch id `note_lines` keys a note on
   * (`quote_check_facts.rs`).
   */
  "quote.key": { args: [sentence: string]; answer: string };
  /** `state_claim`'s read of the system at the act: whether `subject` holds `read` (`live`, `landed`, `assigned`,
   *  `exists`), `object` the seat an `assigned` read names or null, `paths` the file paths the claim's sentence names
   *  (the checkouts a git read may resolve in beside the cwd's) when it names any (`state_claim.rs`). */
  "state.read": {
    args: [{ readonly read: string; readonly subject: string; readonly object: string | null; readonly paths?: readonly string[] }];
    answer: StateRead;
  };
  /** `angles.named(text)`: the angles one ANGLES answer names, in `angles.ANGLES` order (fleetd/hooks/angles.py). */
  "angles.named": { args: [text: string]; answer: readonly string[] };
  /** Bounded builder-brief advice for declared comma-separated crates; never an admission result. */
  "lane.prior_art": { args: [crates: string]; answer: string };
  /** `seatwho.seat_record(seat)`: the seat register's record of the seat (`Home.records`, the resident state root's
   * `seats/<seat>.json`, never the earlier tree's under the fleet global dir; as `Register.get` shapes it), null when there
   * is none. `{not_moved}` when only Python can say it: no resident state folder bound, a record that does not read, or a
   * seat with no record whose old directory Python would import (rust/crates/fleetd-rulehost/src/seat_facts.rs). Beside the
   * record's own fields, `family_word`: the canonical model-family word the seat-naming canon resolves for it
   * (`seats.name_families`), absent when none resolves. */
  "seat.record": { args: [seat: string]; answer: Json };
  /** `seatwho.seat_record(seat)` as `fleetd/capacity.py` published it beside the seat's capacity reading, under the same
   * freshness (rust/crates/fleetd-rulehost/src/capacity_note_facts.rs); a publication without it does not read. */
  "capacity.seat_record": { args: [seat: string]; answer: Json };
  /** The role names a seat may be addressed by: the selected culture's role catalog (`spawn_budget.ROLES`), in the
   * catalog's order, [] when it carries none. `{not_moved}` for a culture installed in the fleet home, which the host does
   * not read. */
  "spawn.roles": { args: []; answer: readonly string[] | { readonly not_moved: string } };
  /** `registry.project_for_cwd(path)`: the registry project a directory belongs to, or null. */
  "registry.project": { args: [path: Json]; answer: string | null };
  /** `saguide.own_projects()`: the project names fleet claims as its own (`{"dev"}` plus the project of the measured
   * checkout), sorted; `{not_moved}` where the host cannot name the measured checkout and Python's answer must stand. */
  "saguide.own_projects": { args: []; answer: readonly string[] | { readonly not_moved: string } };
  /** `caller.getcwd()`: the resident's own working directory. Native host returns `{not_moved}` when a cue moment
   *  matches a registered project so Python's `skill_cue.py` checks the real IPC caller cwd, skill manifest, and
   *  `door_notes.say` latch spend. */
  "caller.cwd": { args: []; answer: string | { readonly not_moved: string } };
  /** The hook caller's pid tree, `pid comm` for the kernel-attested socket peer and each parent up, at most
   *  `pkill_pattern.LINEAGE_MAX` (`pkill_pattern._lineage`); empty when the call names no peer (a batch call, a test).
   *  pkill-pattern's unit-stop arm writes it into its intent line. */
  "caller.lineage": { args: []; answer: readonly string[] };
  /** `file_write._mounted_devices()`: the resolved /dev path of every block device a mounted filesystem or swap of the
   *  host stands on, and of each disk or device under it (a partition's disk, a mapped device's slaves); null when that
   *  cannot be said (the mount table is unreadable, or a mounted /dev source has no /sys/class/block entry). */
  "disk.held": { args: []; answer: readonly string[] | null };
  /** `file_write._unheld(lock, path, common)`: why the 0-byte git lock at `path` (repository git dir `common`) may still
   *  be held (a process has it open, a git that may take it is running, or the process table cannot be read), or ""
   *  when nothing holds it. */
  "git.lock_held": { args: [path: string, common: string]; answer: string };
  /** skill_cue `_automatic(skill, _homes())`: the skill is installed in the caller's config home and its manifest does not
   * turn automatic use off. */
  "skill.automatic": { args: [skill: string]; answer: boolean };
  /** Pure read-only latch check: whether `steer` has already been spent for this context. */
  "door.said": { args: [{ readonly steer: string }]; answer: boolean };
  /** Host-owned live store route names from Python's published snapshot (`door-notes`). */
  "door.store_routes": { args: [{ readonly cwd: string }]; answer: DoorStoreRoutes };
  /** Host-owned live store entries for ONLY the matched routes of one `door-notes` call (cap-safe). */
  "door.store_entries": {
    args: [{ readonly cwd: string; readonly routes: readonly string[]; readonly include_unpinned?: boolean }];
    answer: DoorStoreEntries;
  };
  /** `fabnodes.node(name, environ)`: the registry's `host` for the node `name` reaches, null when unknown/hub/no registry,
   * or `{not_moved}` when `nodes.toml` cannot be parsed cleanly. */
  "fab.node": { args: [name: string]; answer: string | null | { readonly not_moved: string } };
  /** `judge.unread_routes(call, skip=("door-notes",))`: routes another rung claimed unread for this call, or null when
   * the host cannot read the other rungs (the rule then defers any line the answer would decide). */
  "door.unread_routes": { args: [{ readonly tool: string; readonly command: string }]; answer: readonly string[] | null };
  /** `sensorgate.admit` for a sensor-bound door entry over the resident's published board: reading string (or null) and
   * the log row (or null), or not_moved deferral. */
  "door.sensor_admit": {
    args: [{ readonly id: string; readonly cells: readonly string[]; readonly moment: string }];
    answer: DoorSensorAdmit;
  };
  /** `subagents.live(payload, enough=...)`: the session's live subagents (null when the census did not read), and the
   * `why` and `parts` it filled in. */
  "subagents.live": { args: [{ readonly enough: number | null }]; answer: LiveCensus };
  /** `planpace.pace(seat)`: the seat's fair-share entry while it is paced, else null. */
  "planpace.pace": { args: [seat: string]; answer: Json };
  /** `proxyanswers.qualified_width_bound()`: S5's reached-seat short window is bound in this resident. */
  "proxy.qualified_width_bound": { args: []; answer: boolean };
  /** `subagent_cap.qualification_limit_and_source(seat)`: the S5 cap and its evidence, or the exception it raised. */
  "subagent_cap.qualification": { args: [seat: string]; answer: Qualification };
  /** `planpace.reading(seat)`: the plan's reading for the seat's family. */
  "planpace.reading": { args: [seat: string]; answer: Json };
  /** `planpace.line(reading)`: the sentence a held spawn reads, or null when nothing holds. */
  "planpace.line": { args: [reading: Json]; answer: string | null };
  /** `planpace.summary(reading)`: builders, target, calls, 429s and share per family, for a person. */
  "planpace.summary": { args: [reading: Json]; answer: string };
  /** `planpace._tokens(reading)`: the token axes' clause. */
  "planpace.tokens": { args: [reading: Json]; answer: string };
  /** `planpace.error_pressure(own, tokens)`: the family's errors coincide with its own token-limit pressure. */
  "planpace.error_pressure": { args: [{ readonly own: Json; readonly tokens: Json }]; answer: boolean };
  /** The stack's verdict off the sensors' board (`stack.from_board(sensors.current(), now)`): null where it gives none. */
  "stack.board": { args: []; answer: StackRead | null };
  /** The stack's verdict from the kernel under its lock (`stack.current(wait_s)`): null where it gives none. */
  "stack.current": { args: [wait_s: number]; answer: StackRead | null };
  /** `stack.lowest_phrase(lowest, now)`: the lowest broken layer, said with its reading's age. */
  "stack.phrase": { args: [lowest: Json]; answer: string };
  /** `stack.layer_index(name)`: the layer's place, 0 for `hub`. */
  "stack.layer_index": { args: [name: Json]; answer: number };
  /** `stack.named_layers(text)`: the layers a `LAYER:` answer names. */
  "stack.named_layers": { args: [text: string]; answer: readonly string[] };
  /** The hosted spawn reading: `seat`, `at`, `running`, `limit`, `limit_why`, `mode`, `wall` (text or null),
   * `family_lanes` and `seats_room.seats` rows of `name`, `project`, `family`, `family_word`, `room`, `live`.
   * The full board exceeds the fact's 64 KiB cap; `capacity.line` uses the rendered wall instead of the pools. */
  "capacity.read": { args: [seat: string]; answer: Json };
  /** `width.notes(seat)`: the seat's own width clauses for this turn (fleetd/bones/width.py `notes`), its reading posted as a
   *  `seat.width` event (duty 10, rust/crates/fleetd-planner/src/width.rs). */
  "width.notes": { args: [seat: string]; answer: readonly string[] };
  /** `capacity.line(reading, spawning=True)`: the one capacity-and-pace line. */
  "capacity.line": { args: [reading: Json]; answer: string };
  /** `registry.record_for_cwd(cwd)`'s project key, or null. */
  "registry.cwd_project": { args: [cwd: Json]; answer: string | null };
  /** capacity_note `_team_roles(project)`: each casefolded member seat's role in the project's authored team, or null. */
  "team.roles": { args: [project: Json]; answer: { readonly [seat: string]: string } | null };
  /** `laneledger.spawn_lines(laneledger.current(), payload, seat)`: the lane ledger's spawn lines, [] on any fault. */
  "lane.spawn_lines": { args: [seat: string]; answer: readonly string[] };
  /** `subagents.resumes(payload)`: a SendMessage wakes a finished child of the session, so it adds a lane. */
  "subagents.resumes": { args: []; answer: boolean };
  /** `subagent_cap.limit_and_source(seat)`: the authorization limit (null uncapped) and which layer said it, or what the
   * read raised. */
  "subagent_cap.limit": { args: [seat: string]; answer: CapLimit };
  /** `familylanes.share_of(seat)`: [lanes, source] of the family's proved share naming the seat, or null. */
  "familylanes.share": { args: [seat: string]; answer: Json };
  /** `friction.bypass_prefix()`: the friction ledger's prefix of a bypass row. */
  "friction.bypass_prefix": { args: []; answer: string };
  "friction.passes": {
    args: [{ readonly guard: string; readonly reason: string; readonly window_s: number }];
    answer: { readonly count: number | null; readonly why: string | null };
  };
  /** Tomorrow's date in the owner's zone (`burnread.owner_zone`), as `YYYY-MM-DD`. */
  "clock.owner_tomorrow": { args: []; answer: string };
  /** The call's `time.time()`, in epoch seconds. */
  "clock.time": { args: []; answer: number };
  /** said-done's turn (`fleetd/hooks/promises.py` `turn`, structure only): the transcript tail's newest Claude Code turn as
   * `{prompt_id, prompt, parts, results}`, each tool_use part's `input` as ordered `[key, value]` pairs; an agy transcript
   * as `{agy: rows}`, its records from the newest USER_INPUT on; null when no turn opens in the tail
   * (rust/crates/fleetd-hooks/src/facts/saiddone.rs). Only what said-done judges a promise against, unless `whole`. */
  "saiddone.turn": { args: [{ readonly path: string; readonly scan_bytes: number; readonly whole?: boolean }]; answer: Json };
  /** `<fleet global>/.state/said-done/<seat>.json` as `pk.read_json(path, default={}) or {}` reads it. */
  "saiddone.state": { args: [seat: string]; answer: Json };
  /** `hosts.sends()` (`fleetd/seats/hosts/`): every program's pane-send spellings (a verb, then subverbs), over every host. */
  "hosts.sends": { args: []; answer: { readonly [program: string]: readonly (readonly string[])[] } };
  /** The best-ranked gloss a store entry declares for any of `routes` (`hooks/store.resolve.routed` over `load_all`), or null. */
  "store.gloss": { args: [routes: readonly string[]]; answer: string | null };
  /** `laneledger.Ledger.land_of(row)` for a lane row, keyed by its `agent`: the land in flight, or null when none is. */
  "lane.land": { args: [agent: string]; answer: LandRow | null };
  /** The lanes of one checkout not merged into `base` (one `git for-each-ref --no-merged`, held `cache_s` in the resident):
   *  each lane's name past `refs/remotes/origin/`, tip, committer epoch and the tip's `Fleet-Seat` trailer values. A
   *  failed refresh serves the last answer with `stale_why`; no answer at all is `unread`. */
  "lanes.unlanded": {
    args: [{ readonly at: string; readonly base: string; readonly refs: string; readonly seconds: number; readonly cache_s: number }];
    answer: UnlandedLanes | { readonly unread: string };
  };
  /** Which of `tips` the base already holds by content (tools/prior-art's test: `git merge-tree` of the base and the tip is
   *  clean and writes the base's own tree), one `merge-tree --stdin` for the tips not yet judged at this base commit. */
  "lanes.content_landed": {
    args: [{ readonly at: string; readonly base: string; readonly tips: readonly string[]; readonly seconds: number }];
    answer: ContentLanded;
  };
  /** Host-owned bounded per-session state (`meld-1795682630`): version for CAS, host clock `now`, and state JSON (null fresh). */
  "state.session": { args: [rule: string]; answer: SessionState };
  /** `owedasks.due(seat, scan_first=False)` as the `owedasks.due` fact: whether the seat's owed-ask ledger was stale (a
   *  refresh is owed after the answer), the (id, line) rows it owes — id null for an unread span, which is never a chat
   *  ask to mark told — or the read's raise. STUB until the facts lane. */
  "owedasks.due": { args: [seat: string]; answer: OwedDue };
  /** `call.owed_sources["reviews"](seat)`: the review source's Snapshot as JSON — its (id, line) debts, a `why` when the
   *  read was partial, and the (kind, id) work it found ended — the raise it died with, or null when no provider is bound
   *  (UNBOUND is said UNKNOWN, never empty). STUB until the facts lane. */
  "owedasks.reviews": { args: [seat: string]; answer: OwedSnapshot | OwedRaised | null };
  /** `call.owed_sources["invites"](seat)`: the invite source's Snapshot, as `owedasks.reviews`. STUB until the facts lane. */
  "owedasks.invites": { args: [seat: string]; answer: OwedSnapshot | OwedRaised | null };
  /** `mood.latest`'s two sources for a seat, as the files hold them (rust/crates/fleetd-rulehost/src/mood_facts.rs): the
   * seat's own check-in file's `word` and `at` (null when it holds no object) and its last check-in row in the history,
   * `at` its `ts` read as `pk.parse_ts_epoch` reads it; with the host's clock. `not_moved` is the reader's deferral. */
  "mood.checkin": { args: [seat: string]; answer: MoodCheckin | { readonly not_moved: string } };
  /** `mood_ask.asked_row(state_dir, seat)["at"]`: when the seat was last asked for its mood, null when never. */
  "mood.asked": { args: [seat: string]; answer: { readonly at: number | null } };
  /** The entry chat-delivery's Python pass published for this call's conversation (`chat_delivery.publish`, keyed by the
   *  payload's `session_id`), null when there is none; the host's clock; and the chat dir Python's `chat_dir()` is here
   *  (rust/crates/fleetd-rulehost/src/chat_delivery_facts.rs). */
  "chatdelivery.entry": { args: []; answer: { readonly entry: ChatDeliveryEntry | null; readonly now: number; readonly chat_dir: string | null } };
  /** The digest `chat_delivery.heads` makes of every room log's name, device, inode and size, each listed and stat'ed
   *  now; null when a namespace cannot be listed. */
  "chatdelivery.heads": { args: [chat_dir: string]; answer: { readonly heads: string | null } };
  /** The seat's rest record (`hold.path`) as `chat_delivery.rest_sig` spells it: null when absent, else its
   *  "dev:ino:size:mtime_ns:ctime_ns"; or the reader's deferral. What it says is the Python hold's to read. */
  "chatdelivery.rest": { args: [seat: string]; answer: { readonly sig: string | null } | { readonly not_moved: string } };
  /** The complete transcript lines past the subagent echo's cursor (`saecho._sweep`) that may hold an owner text, or the
   *  reader's deferral when the cursor cannot be read. */
  "saecho.pending": { args: [chat_dir: string]; answer: { readonly lines: number } | { readonly not_moved: string } };
  /**
   * The hub-cost guard's resident state (`fleetd/hooks/hubcost.py`), which a rule cannot read for itself: the cost
   * book, the call's trap plan. Each reader IS the Python function named beside it, which
   * `fleetd/hooks/rules/ts/hub_cost.ts` also names beside the line it replaces.
   *
   * EVERY READER HERE IS A PURE READ. The guard's writes — the trap script, the pending row, the settle — are EFFECTS,
   * not reads (meld-1795669827, `rules/ts/hub_cost.ts` NOT HOSTABLE header). A rule can be deferred or retried, so work
   * performed while it evaluates happens before the verdict is known: a deferral leaves it done and a retry does it
   * twice. So no reader writes; `hubcost.trap` answers the call's trap PLAN (the prefix to run, and the script's text and
   * path) and writes nothing, and the three effect arms stay unported until the verdict `effects` contract lands.
   *
   * NONE of these has a Rust reader yet: every one is a STUB-BACKED fact (GATE 6b). This rule may land on the fixture,
   * but its event must not be flipped live until each reads from Rust.
   */
  /** `hubcost.on_the_hub(call.environ)`: whether this box is the hub the guard judges a call on, or `not_moved`
   * when `hub_compute.scope` or the node registry is absent/ambiguous. */
  "hubcost.env": { args: []; answer: { readonly on_the_hub: boolean } | { readonly not_moved: string } };
  /** Whether `<state>/.state/hub-cost/<tool_use_id>` (or `.k`/`.stop`) exists on disk, read BEFORE the PostToolUse
   * verdict so a live trap defers cleanly to Python rather than failing in the After-phase effect sink. */
  "hubcost.live_trap": { args: [{ readonly tool_use_id: string | null }]; answer: { readonly live: boolean } | { readonly not_moved: string } };
  /** `_owner_lifted(call.environ)`: FAB_ALLOW_LOCAL_SUITE=1 AND a file no agent writes, BOTH halves. A read. */
  "hubcost.owner_lifted": { args: []; answer: boolean };
  /** `scan_reason(local, environ, cwd_unsettled)`: the reason the scan precheck refuses, a `not_moved` deferral
   * when the host defers on-hub PreToolUse to Python, or null. The rung wraps a refusal reason in one of two texts by
   * whether it names `hub_cost.glob_max_entries`; each text names its cap, answered here so the rule reads no setting
   * the refusal did not. */
  "hubcost.scan": {
    args: [];
    answer:
      | {
          readonly reason: string | null;
          readonly scan_max_entries: Json;
          readonly glob_max_entries: Json;
          /** Scans it could not bound, each [branch, reason]: noted and counted, never refused (owner 12-02). */
          readonly unsettled?: readonly (readonly [string, string])[];
        }
      | { readonly not_moved: string }
      | { readonly native: boolean }
      | null;
  };
  /** Raw git tree metadata (`hubcost_facts.rs`): repo root, tracked file count from git index header, 16-hex root commit. */
  "hubcost.tree": { args: [dir: string]; answer: HubcostTree };
  /** Raw published cost-book cells (`hubcost_facts.rs`): zero thresholds or verdicts, only requested raw 12-float cells. */
  "hubcost.book_entries": { args: [{ readonly shapes: readonly string[]; readonly families: readonly string[] }]; answer: HubcostBookEntries };
  /** Raw environment paths for building a pure `TrapPlan` in the TS rule (`hubcost_facts.rs`). */
  "hubcost.trap_env": { args: []; answer: HubcostTrapEnv };
  /** `hubcost.keys_for(call.read.commands, call.cwd, said)`: every command of the call (remote included, which the
   * remote-suite read needs), each with its shape, its ledger key, and the facts `start_reason`/`host_step` read. */
  "hubcost.commands": { args: []; answer: { readonly commands: readonly KeyedCommand[] } };
  /** `hubcost.verdict(keys, conf)`: the first heavy key and the first long key of the cost book, each or null. */
  "hubcost.verdict": { args: [{ readonly keys: readonly (readonly [string, number, string | null])[] }]; answer: BookVerdict };
  /** `hubcost.over_bar(keys, bar)`: the first key whose running CPU cost here reached `bar` (`hub_cost.hub_only_cpu_s`),
   * as [key, cell], or null. */
  "hubcost.over_bar": {
    args: [{ readonly keys: readonly (readonly [string, number, string | null])[]; readonly bar: number }];
    answer: readonly [readonly [string, number, string | null], readonly number[]] | null;
  };
  /** `hub_cost.heavy_cpu_s` and `hub_cost.background_wall_s` (`hubcost.Conf`), the two thresholds the body formats. */
  "hubcost.conf": { args: []; answer: { readonly heavy_cpu_s: number; readonly background_wall_s: number } };
  /** `hubcost._host(commands, call.cwd, said, ...)`: the transport program the WHOLE call runs, or null. */
  "hubcost.host": { args: []; answer: string | null };
  /** `call.owed_sources["node_needs"](root, needs) is True`: whether a bound reader attests this node path. */
  "hubcost.node_needs": { args: [{ readonly root: string; readonly needs: NodeNeeds }]; answer: boolean };
  /** `hubcost.trap_plan(tool_use_id, loop, declared)`: this call's trap PLAN — the prefix text the call runs ahead of
   * it, and the wrapper script's path and text — computed from inputs alone (a pure function). Writing the script and
   * making its fifo is an EFFECT the verdict declares once final, never this reader (NOT HOSTABLE, meld-1795669827). An
   * answer of null means the call's path cannot be named safely, exactly as `hubcost.trap` answers '' for it. */
  "hubcost.trap": { args: [{ readonly loop: boolean; readonly declared: number | null }]; answer: TrapPlan | null };
  /** `away.owner_door(call.environ)`. */
  "hubcost.owner_door": { args: []; answer: boolean };
  /** `actors.sidechain_agent(call.payload) is not None`. */
  "hubcost.sidechain": { args: []; answer: boolean };
  /** MainPID of each named systemd user unit (`{ [unit]: MainPID }`, positive integer PIDs only; inactive/unknown
   *  omitted). Asked lazily by `hub_cost` ONLY when a local command parses a ptrace/attach target PID. */
  "hubcost.unit_main_pids": { args: [units: readonly string[]]; answer: { readonly [unit: string]: number } };
  /** The fleet release daemons among `pids` (`{ [pid]: unit }`): a pid whose `/proc/<pid>/exe` runs from the gen5
   *  estate's releases dir (`release.gen5_follow.estate_root`) or is `fabd`, inside a systemd `.service`. Two /proc
   *  reads per pid, no process. Asked lazily by `hub_cost` with the attach targets, before `hubcost.unit_main_pids`. */
  "hubcost.release_daemons": { args: [pids: readonly number[]]; answer: { readonly [pid: string]: string } };
  /** Commands Python `-c`/heredoc bodies spawn (Gen3 e6b798a1af4c's `py_spawns.rs`, run natively on the
   *  call's cached `shell.parse` read by `fleetd-infra::shell::py_spawns`): `commands` are `shell.read`-shaped
   *  spawn commands and `deferred` lists the `shell.parse.scripts` indices whose bodies need the rule's own
   *  parser. The bare array and `not_moved` answers are Gen3's fact contract, kept for parity replays. */
  "hubcost.script_spawns": {
    args: [];
    answer:
      | { readonly commands: readonly ShellCommand[]; readonly deferred: readonly number[] }
      | readonly ShellCommand[]
      | { readonly not_moved: string };
  };
}


/** One host-owned per-session state snapshot returned by `state.session`. */
export interface SessionState {
  readonly version: number;
  readonly now: number;
  readonly state: Json;
}

export interface HubcostTree {
  readonly root: string | null;
  readonly files: number;
  readonly repo: string | null;
}

export type HubcostBookEntries =
  | {
      readonly status: "ok";
      readonly now: number;
      readonly rows: { readonly [shape: string]: { readonly [bucket: string]: readonly number[] } };
      readonly programs: { readonly [family: string]: readonly number[] };
    }
  | { readonly status: "missing" | "stale" | "corrupt" };

export interface HubcostTrapEnv {
  readonly state_root: string | null;
  readonly cgroup_root: string;
  readonly self_cgroup: string;
}

/** A debt source's read died: the exception's type name and its `str()`, as `aggregate`'s `why` composes them. */
export interface OwedRaised {
  readonly raised: string;
  readonly text: string;
}

/** One conversation's entry as `fleetd/hooks/rungs/chat_delivery.py` `publish` writes it (that module's head). */
export interface ChatDeliveryEntry {
  readonly v: number;
  readonly harness: string;
  readonly seat: string;
  readonly session: string | null;
  readonly key_file: string | null;
  readonly native_joined: boolean;
  readonly chat_dir: string;
  readonly rest: string | null;
  readonly held: boolean;
  readonly seen: string;
  readonly published_at: number;
  readonly seat_until: number;
  readonly quiet: { readonly heads: string; readonly valid_until: number } | null;
}

/** What `mood.checkin` answers: the clock, and the seat's own check-in and its last history row, unchecked. */
export interface MoodCheckin {
  readonly now: number;
  /** `home.state_dir()`, where the ask mark is written (`mood_ask_mark`); null when the host names no state root. */
  readonly state_dir: string | null;
  readonly own: { readonly word: Json; readonly at: Json } | null;
  readonly last: { readonly word: Json; readonly lane: Json; readonly at: number } | null;
}

/** `owedasks.due`'s answer: the seat's owed (id, line) rows — id null for an unread span — and whether the ledger was stale. */
export interface OwedDueRows {
  readonly stale: boolean;
  readonly rows: readonly (readonly [string | null, string])[];
}

/** `owedasks.due`'s answer when the read raised: `stale` as far as it got, and the raise's type and `str()`. */
export type OwedDue = OwedDueRows | (OwedRaised & { readonly stale: boolean });

/** A debt source's `obligations.Snapshot` as JSON: (id, line) debts, a partial-read `why`, and (kind, id) ended work. */
export interface OwedSnapshot {
  readonly debts: readonly (readonly [string, string])[];
  readonly why: string | null;
  readonly ended: readonly (readonly [kind: string, id: string])[];
}

/** Typed per-session state record for `owed-asks`' ration (`fleetd/hooks/rungs/owed_asks.py` `_TOLD`):
 *  seat -> source -> times its UNKNOWN line was told this session. */
export interface OwedToldState {
  readonly told: { readonly [seat: string]: { readonly [source: string]: number } };
}

/** One entry in the host-owned `door.store_entries` route table. */
export interface DoorStoreEntry {
  readonly id: string;
  readonly line: string;
  readonly pinned: boolean;
  readonly sensor_cells: readonly string[];
  readonly steer: string;
  readonly latch_slug: string;
}

/** What `door.store_routes` answers: `"ok"` with route names only, or `"cold"`/`"unreadable"` to defer cleanly. */
export interface DoorStoreRoutes {
  readonly status: "ok" | "cold" | "unreadable";
  readonly routes: readonly string[];
  readonly edit_routes: readonly string[];
}

/** What `door.store_entries` answers: `"ok"` with matched route buckets, or `"cold"`/`"not_moved"`/`"unreadable"`. */
export interface DoorStoreEntries {
  readonly status: "ok" | "cold" | "not_moved" | "unreadable";
  readonly reason?: string;
  readonly entries: { readonly [route: string]: readonly DoorStoreEntry[] };
}

/** What `door.sensor_admit` answers for a sensor-bound door entry: the reading line's lead when it is said, and the
 * `sensorgate._log` row to write after the answer when it is said or staged. */
export type DoorSensorAdmit =
  | { readonly status: "ok"; readonly reading: string | null; readonly row: Json | null }
  | { readonly status: "not_moved"; readonly reason: string };

/** Typed per-session state record for `angle-wait` (`fleetd/hooks/rungs/angle_wait.py` `_Session`). */
export interface AngleWaitState {
  readonly seen: { readonly [angle: string]: number };
  readonly asked: { readonly [seat: string]: number };
  readonly jobs: { readonly [job: string]: readonly [number, number] };
  readonly current: string | null;
  readonly said: readonly string[];
  readonly started: { readonly [tool_use_id: string]: number };
}

/** One land in flight as `lane.land` answers it (the fields `stop_midland` reads of `land/inflight.py`'s record). */
/** One lane `lanes.unlanded` names: not merged into its base. */
export interface UnlandedLane {
  readonly lane: string;
  readonly tip: string;
  /** The tip's committer date, seconds since the epoch. */
  readonly epoch: number;
  /** The tip's `Fleet-Seat` trailer values ([] when it has none). */
  readonly seats: readonly string[];
}

/** `lanes.unlanded`'s answer: the lanes, when they were read, how old that read is, whether git's output cap may have cut
 *  it (`partial`: counts are lower bounds), and why the last refresh failed when this is an older answer. */
export interface UnlandedLanes {
  readonly lanes: readonly UnlandedLane[];
  readonly read_epoch: number;
  readonly age_s: number;
  readonly partial: boolean;
  readonly stale_why: string | null;
  /** Read by this call (`cache_s` 0, or the held read had aged out), not served from the resident's hold. */
  readonly fresh: boolean;
  /** The seat the front proved for this call's key (never the payload's `seat` field), or null when unbound. */
  readonly seat: string | null;
}

/** `lanes.content_landed`'s answer: the tips main holds by content, every tip judged, the base commit, and what cut the
 *  judging short (null: every tip asked was judged). */
export interface ContentLanded {
  readonly landed: readonly string[];
  readonly checked: readonly string[];
  readonly base: string | null;
  readonly why: string | null;
}

export interface LandRow {
  readonly lane: string | null;
  readonly state: string | null;
  readonly where: string | null;
  /** The land's age in whole seconds, or null when the record did not carry it. */
  readonly age_s: number | null;
}

/** The pane host tables `pane.tables` answers: each program's send spellings, text flags, submit flags and target flags,
 *  and how its CLI reads the words around a send (`hosts.grammars()`: a host module's GRAMMAR). */
export interface PaneTables {
  readonly sends: { readonly [program: string]: readonly (readonly string[])[] };
  readonly texts: { readonly [program: string]: readonly string[] };
  readonly submits: { readonly [program: string]: readonly string[] };
  readonly targets: { readonly [program: string]: readonly string[] };
  readonly grammar: { readonly [program: string]: PaneGrammar };
}

/** One CLI's reading of a send (a pane host module's GRAMMAR, fleetd/seats/hosts/). `getopt`: its own value options before the
 *  command, a command-sequence separator, verb aliases, and each send verb's value options. `long`: every word not
 *  starting `--` is the command path. */
export interface PaneGrammar {
  readonly style: string;
  readonly options?: string;
  readonly separator?: string;
  readonly aliases?: { readonly [alias: string]: string };
  readonly values?: { readonly [verb: string]: string };
}

/** One owner-record hit: the record's id and date, the excerpt around the span, and the citation (`ownerwords.cite`). */
export interface RecordHit {
  readonly id: string;
  readonly at: string;
  readonly excerpt: string;
  readonly cite: string;
}

/** What `ownerwords.find` answers: a hit, or no hit, and the `why` when the record could not be read at all (`index.why`). */
export interface RecordFind {
  readonly hit: RecordHit | null;
  readonly why: string | null;
  readonly not_moved?: string;
}

/** What `ownerwords.nearest` answers: the nearest-record clause, or `why` when the record is unreadable. */
export interface RecordNearest {
  readonly clause: string | null;
  readonly why: string | null;
  readonly not_moved?: string;
}

/** What `state.read` answers: whether the system reads the claim's way (`holds`), and what was read (`source`, one
 *  line). `holds` null means no reader could answer — an unreadable source is never a benign default; a source
 *  holding "not read in time" means the act's shared `state_claim.read_budget_ms` was spent before or during the
 *  read, and the reader ran nothing further (rust/crates/fleetd-hooks/src/facts/state_claim.rs). */
export interface StateRead {
  readonly holds: boolean | null;
  readonly source: string;
  /** On an unread claim (`holds` null) only: what of the subject or its paths this session's own tool calls read, so the
   *  claim is the author's reading and the rule says nothing; absent otherwise. */
  readonly session?: string;
}

/** What `sessionstart.answer` answers: the line (null for none) with the writes it asks for once the answer has left (the
 * join's and the boundary's effect args), the NotMoved it raised, or the type of any other raise. */
export type SessionStartAnswer =
  | {
      readonly line: string | null;
      readonly join?: EffectTable["sessionstart_join"];
      readonly boundary?: EffectTable["sessionstart_boundary"];
    }
  | { readonly not_moved: string }
  | { readonly failed: string };

/** What `subagents.live` answers: the count (null unread) and the `why`/`parts` dicts the census fills. */
export interface LiveCensus {
  readonly live: number | null;
  readonly why: { readonly [key: string]: Json };
  readonly parts: { readonly [key: string]: Json };
}

/** What `subagent_cap.limit` answers: the limit (null for uncapped) and its source, or the type and text of what it raised. */
export type CapLimit = { readonly limit: number | null; readonly source: string } | { readonly raised: string; readonly text: string };

/** What a stack read answers, where it gives one: the lowest broken layer below the work (null for none), or the type of
 * what the read raised. */
export type StackRead = { readonly lowest: Json } | { readonly raised: string };

/** What `subagent_cap.qualification` answers: the cap and its evidence, or the type and text of what it raised. */
export type Qualification = { readonly cap: number | null; readonly evidence: Json } | { readonly raised: string; readonly text: string };

/** One row of the lane ledger, the fields a rule reads of it (fleetd/hooks/laneledger.py). */
export interface LaneRow {
  readonly agent: string;
  readonly label: Json;
  readonly worktree: string | null;
  /** The lane's branch name, as the land's own `lane` is written (`laneledger` row `branch`); absent when it names none.
   *  Optional: drain-note's fixture rows carry no branch, and only `stop_midland` reads it. */
  readonly branch?: string | null;
  readonly running: boolean;
  readonly exists: boolean;
  readonly ahead: number | null;
  /** Last assistant line facts (`laneledger` / `subagents.last_said`), read by `stop-quiet`. */
  readonly last_say?: string | null;
  readonly last_say_age_s?: number | null;
  readonly last_say_read?: boolean;
}

/** Stop-hook context read from the call payload, settings, roster, and session state (no side effects). */
export interface StopContext {
  readonly stop_hook_active: boolean;
  readonly native_enabled: boolean;
  readonly store_ok: boolean;
  readonly store_reason: string | null;
  readonly seat: string | null;
  readonly seat_error: string | null;
  readonly session: string | null;
  readonly primary_room: string;
  readonly keeping: boolean;
  readonly delivery_held: boolean;
  readonly phase_drain: boolean;
  readonly inbox_enabled: boolean;
  readonly beacon_enabled: boolean;
  readonly unseated_taught: boolean;
  readonly inbox_taught: boolean;
  readonly beacon_taught: boolean;
  readonly has_last_assistant_message: boolean;
  readonly last_assistant_message: string | null;
  readonly last_assistant_message_truncated: boolean;
  readonly away_ending_applicable: boolean;
  readonly away_ending_mode: string;
  readonly away_ending_enforced: boolean;
  readonly away_turn_marker: string;
  readonly away_owner_door: boolean;
  readonly sensor_stop_block_enabled: boolean;
  readonly paused_guard_enabled: boolean;
}

/** One Stop check result (`chat.inbox`, `chat.beacon`, or `stop.held`). */
export interface StopCheck<L = never> {
  readonly status: "ok" | "not_moved";
  readonly hold: string | null;
  readonly reason: string | null;
  readonly latch?: L | null;
}

export interface StopReplyEntry {
  readonly id: string;
  readonly type: string;
  readonly line: string;
  readonly confidence: number;
  readonly recency: number;
  readonly probes: readonly (readonly [string, boolean])[];
  readonly answers: readonly string[];
}

export type StopReplyData =
  | { readonly status: "not_moved"; readonly reason: string }
  | {
      readonly status: "ok";
      readonly entries: readonly StopReplyEntry[];
      readonly df: { readonly [probe: string]: number };
      readonly census: { readonly turns: number; readonly df: { readonly [word: string]: number } };
      readonly max_chars: number;
      readonly rank_multi: boolean;
      readonly latched_digest: string | null;
      readonly reply_digest: string;
      readonly latch_path: string | null;
    };

/** One git command of the call, as `git.calls` answers it. A word here is a `ShellWord`: its text, whether the shell has
 * yet to expand it, and whether it is a glob. */
export interface GitCall {
  readonly at: string | null;
  readonly verb: string;
  readonly rest: readonly ShellWord[];
  readonly help: boolean;
  /** The words of a `git push`, or of the push in a `git subtree push`. */
  readonly push: { readonly flags: readonly string[]; readonly positional: readonly ShellWord[] } | null;
  /** What its own `NAME=value` words and an `env` wrapper set; null for a value the shell has yet to settle. gen3's
   *  recorded answers hold no such key. */
  readonly env?: { readonly [name: string]: string | null };
}

/** One `git push` of the call, as `git.push_words` answers it. A word here is a `ShellWord` with its glob reading. */
export interface GitPush {
  readonly at: string | null;
  /** The words after `git`, verb and all, as text. */
  readonly args: readonly string[];
  /** The names a `NAME=value` before the command (or an `env` wrapper) assigns, in order. */
  readonly assigns: readonly string[];
  readonly help: boolean;
  readonly rest: readonly PushWord[];
  /** `_git.push_words(rest)`'s positional words. */
  readonly positional: readonly PushWord[];
}

export interface PushWord extends ShellWord {
  readonly glob: boolean;
}

/** One bounded git run: its exit code and its stdout. */
export interface GitRun {
  readonly rc: number;
  readonly out: string;
}

/** What `git.scan_commits` answers when git ran: rev-list's exit code, and the first credited commit as [sha, said]. */
export interface CommitScan {
  readonly rc: number;
  readonly hit: readonly [string, string] | null;
}

/** What `git.published_tips` answers: `_published_tips`' (ok, commits, target, destination). */
export interface PublishedTips {
  readonly ok: boolean;
  readonly commits: readonly string[];
  readonly target: string | null;
  readonly destination: string | null;
}

/** What `git.head` answers: the git directory and the branch HEAD names, null on a detached HEAD and both null
 * outside a repo. */
export interface GitHead {
  readonly gitdir: string | null;
  readonly branch: string | null;
}

/** What `git.worktree` answers (`stash_lane._worktree`): whether the directory is a linked worktree, and the branch
 * HEAD names there (null outside a repo and on a detached HEAD). */
export interface GitWorktree {
  readonly linked: boolean;
  readonly branch: string | null;
}

/** What `git.stash_top` answers: the TOP stash entry's reflog subject, and whether the files backend PROVED it. `proven`
 * false means the reader cannot establish the answer (a reftable ref store, no reflog, an unreadable one) and the rule
 * must defer to Python; only `proven` true with `subject` "" is a proven-empty stack. */
export interface GitStashTop {
  readonly subject: string;
  readonly proven: boolean;
}

/** What `public.known` answers: the slugs the public-push rung treats as public (the setting's merged with the fab
 * keeper's visibility cache, as `_public_known` returns them). */
export interface PublicKnown {
  readonly known: readonly string[];
  /** Listed, but without a current private answer. Unlike an unlisted slug, this cannot use the origin fallback. */
  readonly unknown?: readonly string[];
  /** Why the visibility file, which is there, gave no list (it will not read, or holds another shape), so `known` is not
   *  the whole of it; null when it read or there is none. gen3's recorded answers hold no such key. */
  readonly unread?: string | null;
  /** The slugs the visibility file says are not public; gen3's recorded answers hold no such key. */
  readonly private?: readonly string[];
}

/** What `git.remote_slugs` answers: one `owner/repo` for each remote whose url a GitHub slug parses. */
export interface RemoteSlugs {
  readonly [remote: string]: string;
}

/** One push as `git.push_to` is asked of it, with what its own command writes before it. */
export interface GitPushAsk {
  readonly dir: string;
  /** The remote as the push names it (with its name before a rename), or empty for a push that names none. */
  readonly to: readonly string[];
  /** [branch, open]: a branch the command may have moved to, "" when it cannot be said; `open` when git could have
   *  given it a remote the config does not hold yet. */
  readonly moved: readonly (readonly [string, boolean])[];
  /** [key, value]: a config line the command may have written; a null value is one the shell has yet to settle. */
  readonly set: readonly (readonly [string, string | null])[];
  /** The environment its command gives the push over the caller's, by name; null for a value the shell has yet to settle. */
  readonly env?: { readonly [name: string]: string | null };
}

/** What `git.push_to` answers: every `owner/repo` the push may reach; `unknown`, the names no config here holds and that
 * are no address or path; `unsettled` when an address is the shell's to settle or an included config would not read. */
export interface GitPushTo {
  readonly slugs: readonly string[];
  readonly unknown: readonly string[];
  readonly unsettled: boolean;
  /** Why an address cannot be said though the words are settled (an environment or an ssh config this reader does not
   *  read), with what makes it sayable; null when every one can. */
  readonly untold: string | null;
}

/** One row of the claims ledger `.claims.json` (`fabd/workclaims.py`, `fleetd/workread._claims_decode`): the holder, its
 * session and lease, the fence generation, and the monotone/wall expiries the row reads live until. */
export interface ClaimRow {
  readonly holder: string;
  readonly session?: string | null;
  readonly lease: string;
  readonly fence: number;
  readonly ts: string;
  readonly exp_mono?: number;
  readonly exp_wall?: number;
}

/** What `claims.state` answers: the decoded ledger (`state`, null when `unreadable` is a sentence), the monotone clock
 * `now_mono` its rows are compared against, and `unreadable` — the reason `read_claims_strict` raised. */
export interface ClaimsState {
  readonly state: { readonly [resource: string]: Json } | null;
  readonly now_mono: number;
  readonly unreadable: string | null;
}

/** The names in the table, as a union, so a rule can be held to the declared set. */
export type FactName = keyof FactTable;

export interface Host {
  /** A nested script's commands without the duplicate argv tail or top-level binding and script tables. */
  fact(name: "shell.read", args: FactTable["shell.read"]["args"][0] & { readonly projection: "commands" }):
    Pick<ShellRead, "unread" | "cwd_unsettled"> & { readonly commands: readonly Omit<ShellCommand, "args">[] };
  /** Ask for a declared fact. An undeclared name is a TYPE ERROR, not a runtime surprise. */
  fact<N extends FactName>(name: N, ...args: FactTable[N]["args"]): FactTable[N]["answer"];
}

/** One line a brief owes (`judge.Line`): the check that wants it, the line to paste, a short clause beside it. */
export interface MissingLine {
  readonly check: string;
  readonly paste: string;
  readonly why?: string;
}

/**
 * What one rule answers: the Python judge's own result set (`fleetd/hooks/judge.py`), member for member.
 *
 *   refuse         `Refuse(why, name)`
 *   missing        `Missing(lines, also, switches, name)`: lines the brief lacks; the owner composes the refusal
 *   note           `Note(text)`
 *   prefix         `Prefix(text)`: runs ahead of the command, in the same shell
 *   rewrite        `Rewrite(fields, command, prefix, note, prefix_takes_arg)`: every member optional, as in Python
 *   abstain        a rung that returns nothing
 *   cannot_decide  `CANT_TELL`
 *
 * Every kind but `cannot_decide` may carry `effects` (`EffectTable`): what the rung writes, in its order.
 */
export type Verdict =
  | { readonly kind: "refuse"; readonly reason: string; readonly name?: string; readonly effects?: readonly Effect[] }
  | {
      readonly kind: "missing";
      readonly lines: readonly MissingLine[];
      readonly also?: readonly string[];
      readonly switches?: readonly string[];
      readonly name?: string;
      readonly effects?: readonly Effect[];
    }
  | { readonly kind: "note"; readonly text: string; readonly effects?: readonly Effect[] }
  | { readonly kind: "prefix"; readonly text: string; readonly effects?: readonly Effect[] }
  | {
      readonly kind: "rewrite";
      readonly fields?: { readonly [field: string]: Json };
      readonly command?: string;
      readonly prefix?: string;
      readonly note?: string;
      readonly prefix_takes_arg?: boolean;
      readonly effects?: readonly Effect[];
    }
  | { readonly kind: "abstain"; readonly effects?: readonly Effect[] }
  | { readonly kind: "cannot_decide"; readonly why: string };

/**
 * EVERY WRITE A RULE MAY ASK FOR (the effects contract, meld-1795669827), held equal to
 * `rust/crates/fleetd-rulehost/src/effects.rs` `DECLARED_EFFECTS` by a test. Every argument is required, none other is
 * allowed; a `string` here is non-empty and a `string[]` holds at least one.
 *
 * A rule returns them beside its verdict, `effects: [{op, args}]`, and names only the ops its descriptor declares.
 * The host runs none of them: its caller journals the call's answer and effects together under the call's id before
 * the answer is published, then runs each once, in order, retried until done. A verdict that is `cannot_decide`
 * carries none; the other rules' effects still commit, as Python keeps the other rungs' after-work past one rung's
 * CANT_TELL, and only a NotMoved (`not_moved:<reason>`) sends the whole call, writes and all, to Python. An op that consumes or sets
 * what the rule read names exactly what it read (note ids, a counter's prior value, a note's digest), never "whatever
 * is there now".
 */
export interface EffectTable {
  record_event: { readonly name: string };
  bind_session: { readonly seat: string; readonly session: string };
  set_counter: { readonly counter: string; readonly session: string; readonly expect: number; readonly value: number };
  reset_counter: { readonly counter: string; readonly session: string };
  consume_note: { readonly seat: string; readonly ids: readonly string[] };
  join_seat: { readonly seat: string; readonly session: string };
  mark_scope_note: { readonly session: string; readonly agent: string | null; readonly steer: string };
  offer_drop: { readonly seat: string };
  set_state: { readonly rule: string; readonly session: string | null; readonly agent: string | null; readonly expect: number; readonly value: Json };
  /** `owedasks.mark_told(seat, ids)`: the said chat asks' told marks, under the seat's ledger lock once the answer has left. */
  owed_told: { readonly seat: string; readonly ids: readonly string[] };
  /** `owedasks.refresh(seat)`: the seat's stale owed-ask ledger scanned, after its told marks. */
  owed_refresh: { readonly seat: string };
  hubcost_trap: { readonly folder: string; readonly script: string; readonly text: string };
  hubcost_pend: { readonly tool_use_id: string; readonly keys: Json; readonly command: string | null; readonly cwd: string | null; readonly root: string | null; readonly bg: boolean };
  hubcost_settle: { readonly tool_use_id: string | null };
  touch_seen: { readonly path: string };
  saecho_sweep: { readonly agent_id: string; readonly chat_dir: string; readonly session_id: Json; readonly transcript_path: string | null; readonly agent_transcript_path: string | null; readonly seat: string };
  subagent_tombstone: { readonly session: string; readonly agent: string; readonly chat_dir: string };
  stopreply_latch: { readonly path: string; readonly digest: string };
  turn_close: { readonly session: Json; readonly at: Json; readonly failure: Json };
  clear_tools: { readonly session: Json; readonly at: Json };
  tool_open: { readonly session: Json; readonly tool: string; readonly tool_id: string; readonly at: Json };
  tool_close: { readonly session: Json; readonly tool: string; readonly tool_id: string };
  turn_open: { readonly payload: Json; readonly at: Json };
  post_record: { readonly payload: Json; readonly at: Json; readonly home: string | null };
  directives_bind: { readonly seat: string; readonly session: string; readonly home: string | null };
  hooktext_teach: { readonly session: string; readonly kind: string; readonly home: string | null };
  refocus_turns: { readonly session: string; readonly turns: number };
  mood_ask_mark: { readonly state_dir: string; readonly seat: string; readonly now: Json };
  stoppaused_latch: { readonly path: string; readonly mark: string };
  beacon_latch: { readonly path: string; readonly state: string; readonly epoch: string };
  inbox_latch: { readonly path: string; readonly ids: readonly string[]; readonly seat: string; readonly session: string | null; readonly whole: Json };
  held_latch: { readonly path: string; readonly kept: readonly string[] };
  sensorgate_log: { readonly row: Json };
  pk_event: { readonly verb: string; readonly target: string; readonly summary: string; readonly actor: string | null };
  stopreads_line: { readonly line: string };
  /** SessionStart's join (`crate::sessionstart`): the enrolled seat joined through the front's seam, once the answer has
   * left; `request` is the ask the fact planned it with (`{runtime, room, room_source, cwd}`). */
  sessionstart_join: { readonly seat: string; readonly session: string; readonly request: Json };
  /** SessionStart's context boundary (gen3 `sessionstart.boundary`): the start edge in counters.json, and for a source
   * that does not keep its context the inject seen-state with its epoch marker, the taught texts and the steer latches.
   * `resume` is opaque native custody evidence for the PreCompact record, or null. */
  sessionstart_boundary: { readonly session: string; readonly source: string | null; readonly pane: string | null; readonly epoch: Json; readonly resume: Json };
  keep_goal_cursor: { readonly session: string; readonly cursor: Json };
  consume_nag: { readonly session: string; readonly dev: number; readonly ino: number; readonly size: number; readonly mtime_ns: number };
  commit_skill_receipt: { readonly session: string; readonly identity: string; readonly skills: readonly string[] };
  sensor_log: { readonly row: Json };
  /** `friction.record(guard, reason, session=, facts=)`: one friction ledger row; the host mints its id, stamp and seat. */
  friction_record: { readonly guard: string; readonly reason: string; readonly session: string | null; readonly facts: Json };
  /** `pkill_pattern._intent(text, session)`: one line appended to the fleet intent log (`home.intent_log_file` under the
   *  fleet global dir), `<time in clock.zone> <seat>: <text>`; the host stamps the time and reads the seat as
   *  `friction_record` does. */
  intent_append: { readonly text: string; readonly session: string | null };
  compactend_nag: { readonly session: string; readonly text: string };
  reflex_latch: { readonly session: string; readonly latch: Json };
  greeted_mark: { readonly day: string; readonly ts: string };
  prompt_census_record: { readonly text: string };
  keeper_nag_mark: { readonly seat: string; readonly session: string; readonly count: number };
  panecustody_record: { readonly seat: string; readonly pane: string; readonly text: string | null; readonly now: Json };
  ownerask_publish: { readonly seat: string; readonly doc: Json };
  inject_seen_save: { readonly session: string; readonly state: Json; readonly home: string | null };
  keeper_state_write: { readonly seat: string; readonly state: Json };
  keeper_result_write: { readonly path: string; readonly body: string };
  seatlive_memo_write: { readonly state_dir: string; readonly seat: string; readonly doc: Json };
  seatlive_mood_write: { readonly state_dir: string; readonly seat: string; readonly doc: Json };
  tail_snapshot_write: { readonly path: string; readonly doc: Json };
  replyresolve_snapshot_write: { readonly path: string; readonly doc: Json };
  firelog_append: { readonly seat: string; readonly line: string; readonly home: string | null };
  swallow_log: { readonly where: string; readonly exc: string; readonly msg: string };
  /** said-done's Stop write (`saiddone.at_stop`): append each row as one line to `<fleet global>/.state/said-done.jsonl`
   * under its lock, then write `state` to `<fleet global>/.state/said-done/<seat>.json` when it differs. */
  saiddone_record: { readonly seat: string; readonly rows: readonly string[]; readonly state: Json };
  /** memory-stamp's rewrite of the repo memory file `path` to `text`, a claim taken before the answer is published (a stamp
   * it cannot write leaves the call unanswered, never a "stamped" no file holds): only while the file still
   * reads exactly `expect` (the raw text the rule read and stamped; "" for an empty file) and still stands, unlinked, at
   * its real path in a `<claude home>/projects/<slug>/memory` folder. It keeps its mode. */
  memory_stamp_write: { readonly path: string; readonly expect: string; readonly text: string };
}

export type EffectOp = keyof EffectTable;

/** One write a verdict asks for. */
export type Effect = { [Op in EffectOp]: { readonly op: Op; readonly args: EffectTable[Op] } }[EffectOp];

export interface RungDescriptor {
  /** The rung's name in `judge.rungs` and the friction ledger. */
  readonly id: string;
  /** "Event" or "Event:Tool", as the Python registration's `on`. */
  readonly events: readonly string[];
  /** `preflight` runs before the chain and its refusal ends the call unread; `judge` is a chain rung; `settle` is the
   *  event's settle work, run by id once the answer is decided and never in a chain (no rung, no rung trace). */
  readonly phase: "preflight" | "judge" | "settle";
  /** `costly` does more than read the call's words, so a bulk replay skips it. */
  readonly cost: "cheap" | "costly";
  /** The facts it may ask: a fact name, or `name:arg` for one string argument (`setting:judge.rungs`). */
  readonly facts: readonly string[];
  /** The effect ops its verdicts may carry. An op the host does not declare fails the load. */
  readonly effects?: readonly EffectOp[];
}

/** What a rule file must export. `fleetd/hooks/rules/ts/*.ts` are checked against this in tests/parity. */
export interface RuleModule {
  readonly descriptor: RungDescriptor;
  judge(facts: Facts, host: Host): Verdict;
}

/** One `hubcost.verdict` answer: the first heavy key and the first long key, each `[key, cell, why]` or null. */
export interface BookVerdict {
  readonly heavy: readonly [readonly [string, number, string | null], readonly number[], string] | null;
  readonly long: readonly [readonly [string, number, string | null], readonly number[], string] | null;
}

/**
 * One command the hub-cost guard judged, with the resident's shape and the facts `start_reason`/`host_step` read for it
 * (`hubcost.keys_for`). The `hubcost.commands` fact carries every command of the call, remote included: only one with a
 * shape gets a `key`; `echo`/`cd` (a FREE program) has a null shape and is never judged or charged.
 */
export interface KeyedCommand {
  /** `id(c)`, and the upstream command's id when this one is a pipeline member (`c.piped_from`), else null. */
  readonly id: number;
  readonly piped_from: number | null;
  /** `hubcost.shape(c, said)`: [shape text, index of the program's word, index past the last shape word]. */
  readonly shape: readonly [string | null, number, number];
  /** The ledger key `(shape, bucket, repository)` the shape makes, or null when the shape is None. */
  readonly key: readonly [string, number, string | null] | null;
  readonly origin: string;
  readonly root: string | null;
  readonly cwd: string | null;
  readonly program: string;
  readonly words: readonly KeyedWord[];
  readonly stdin_body: readonly string[] | null;
  /** `hubcost.start_reason(c, ...)`: why this command cannot start here, or null. */
  readonly reason: string | null;
  /** `hubcost.host_step([c], ...)`: the transport program it runs, or null. */
  readonly host: string | null;
}

/** One shell word as `hubcost.shape` and its `_ls_mode`/`_cost_token` read it (`shellread.Word`'s flags). */
export interface KeyedWord {
  readonly text: string;
  readonly dynamic: boolean;
  readonly glob: boolean;
  readonly split: boolean;
}

/** `needs_remedy`'s two name lists, as `hub_cost.needs` declares them. */
export interface NodeNeeds {
  readonly secrets: readonly string[];
  readonly state: readonly string[];
}

/**
 * One call's trap plan (`hubcost.trap_plan`): the prefix `bash <script> ` the call runs ahead of it, and the wrapper
 * script's own path and full text. A PURE plan — the trap `hubcost.trap` would compute and write; the write is an
 * effect (NOT HOSTABLE, meld-1795669827), so a rule reads the plan and writes nothing. `folder` is the traps folder the
 * effect will make, `script` the file it will write `text` to.
 */
export interface TrapPlan {
  readonly path: string;
  readonly folder: string;
  readonly script: string;
  readonly text: string;
  readonly prefix: string;
}
