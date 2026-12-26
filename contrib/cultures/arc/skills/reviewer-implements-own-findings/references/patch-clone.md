# reviewer-implements-own-findings: the PATCH clone

Read this before your first PATCH commit from a clone of your own, or when a guard or `fleet land` refuses it. Extracted from SKILL.md (CHANGELOG.md, Unreleased); SKILL.md keeps the command sequence.

## From SKILL.md: Protocol step 3: the clone and what never to do

   `<repo>` is the shared checkout, never another lane's clone. A clone of
   a lane clone gets that clone as `origin` and no local `main`, and a
   `fleet land` from it refuses. If that clone must land,
   first run `git remote set-url origin <the shared checkout's origin URL>`,
   `git fetch origin` and `git branch main origin/main`.

   Use Protocol step 3's ordinary `fab work clone` from the guarded shared
   checkout into an independently owned, durable destination. For a guarded
   source, the verb arms the clone's leak guard; no scratch-purpose or removal
   receipt is required. `--scratch` is retired and refuses before cloning. An
   undeclared source makes a plain clone, not proof of a guarded PATCH room.
   If guard setup fails, stop and report the refusal; never bypass it.

   The clone's leak guard is only for an independently owned clone whose Git
   common directory and effective hook scope are its own, with no declared or
   installed rail. Compare Git's `rev-parse --path-format=absolute
   --git-common-dir` and `--git-path hooks` answers with the source repo; a
   basename or detached HEAD is not ownership evidence. Shared checkouts and
   linked worktrees keep their existing guard and base protection. An existing
   rail or unreadable guard state takes precedence: the original author cures
   a refusal. Never switch branch/profile, replace hooks, reclone or retry to
   bypass it. If leak was already installed and a rail install refused before
   writing, keep leak and commit in that same clone; no profile change is owed.

   A commit left only in the clone does not resolve in the repo, and
   `--patch-tip` refuses it as cross-repository proof. With no refspec the
   fetch writes objects only: no ref moves, so the rail guard stays whole,
   and `--no-write-fetch-head` leaves the shared checkout's FETCH_HEAD as it
   was. Name the last commit you made; its ancestors come with it. Never
   `git worktree add` or a new branch in the shared checkout (the rail guard
   refuses both for anyone but the integrator), never a commit in a
   `fab work peek` room (every reader of that sha shares it), and never an
   amend or rebase of the reviewed SHA. For an explicit BUILD, a parent may
   instead assign its sole delegate a REGISTERED lane room (`fab work claim`);
   the parent owns the lease through completion or accepted handoff and then
   returns the room (`fab work release`); unfinished work is not released.
   This narrower build allocation is never general reviewer authority. Never
   an unregistered shared worktree or unleased shared-branch creation, a
   protected or shared ref write, a permission bypass, a config/canon edit, a
   test-home leak or a publication.
