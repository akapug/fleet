//! THE SEAL. Line 2 is `# native guard body-sha256: <hex>`, the sha256 of every other byte of the hook; the managed line and
//! `MARK` sit in the first eight lines. A hand edit, a weakened body or another generation's hook does not read back armed
//! (the kept client's verifyGuardChain, go/client/cmd/fleet/current_guardverify.go).

use std::fmt::Write as _;

/// The markers the follower and the gc read too: a native guard carries its profile's in its first eight lines.
pub use fleetd_infra::guardhooks::{DOORS, MARK, RAIL_MARK};
pub const MANAGED: &str = "# fab work managed hook:";
pub const DIGEST: &str = "# native guard body-sha256: ";

/// What a render bakes in.
pub struct Subs {
    pub fleetd: String,
    pub fleet: String,
    pub hooks_dir: String,
    pub identity_allow: Vec<String>,
    pub secret_patterns: String,
    pub secret_admit: String,
    pub catch_up: u64,
    /// commit_guard.edit_checks_timeout_s, baked into the pre-commit's edit-checks rung.
    pub edit_checks_timeout: u64,
    pub notes: Notes,
    /// The landing system's own folder, `<global>/land/mains`, canonicalized at install. A push whose remote RESOLVES
    /// under it is the landing's work, not the author's: [`PUSH_CHECKS`] answers it before any scan runs. Baked, never
    /// read from the environment, so no run can name its own folder and take its push past the scan.
    pub land_mains: String,
}

/// `work.commit_notes` (on), `work.commit_notes_ref` (reference) and `work.commit_notes_carry` (carry).
pub struct Notes {
    pub on: bool,
    pub reference: String,
    pub carry: String,
}

fn note_block(subs: &Subs) -> String {
    format!("commit_note_ref={}\ncommit_note_carry={}\ncommit_note_on={}\nif [ -x \"$user_hook\" ]; then\n  \"$user_hook\" \"$@\"\nfi\nif [ \"$commit_note_on\" = 1 ] && [ -x \"$native_fleetd\" ]; then\n  \"$native_fleetd\" commit-guard commit-note --ref \"$commit_note_ref\" --carry \"$commit_note_carry\" >/dev/null 2>&1 || true\nfi\n",
        q(&subs.notes.reference), q(&subs.notes.carry), u8::from(subs.notes.on))
}

/// Python's `shlex.quote`.
pub fn q(s: &str) -> String {
    super::secret::shell_quote(s)
}

fn trap(reason: &str) -> String {
    TRAP.replace("@REASON@", reason)
}

const TRAP: &str = r#"# A REFUSAL IS COUNTED, AND ITS OWN LINE IS KEPT: see `fleet friction`. Silent, bounded, fail-open.
fab_rung=
fab_err=$(mktemp 2>/dev/null) || fab_err=
if [ -n "$fab_err" ]; then exec 3>&2; exec 2>"$fab_err"; fi
fab_refusal_counted() {
  fab_rc=$?
  if [ -n "$fab_err" ]; then
    exec 2>&3
    # The whole showing: a pipe whose reader is slow, and non-blocking as git's ssh leaves it, takes only
    # its buffer from cat, so the words end in the middle and nothing says the rest stands. When the whole cannot go,
    # show the lines that decide the refusal, each tried again until the reader takes it, and say where the rest is.
    # The door's own exit code is $fab_rc whatever happens here.
    if ! cat "$fab_err" >&2; then
      sleep 1
      grep -E 'REFUSED|_NAMES:|_NEEDLE:|failed checks:' "$fab_err" | head -40 | while read -r fab_line; do
        fab_try=0
        while [ "$fab_try" -lt 5 ]; do
          printf '%s\n' "$fab_line" | cat >&2 && break
          fab_try=$((fab_try + 1))
          sleep 1
        done
      done
      printf '%s\n' 'the rest was not taken by the terminal' | cat >&2 || :
    fi
  fi
  if [ "$fab_rc" != "0" ] && [ -n "$fab_rung" ] && [ -x "$native_fleet" ]; then
    if [ -n "$fab_err" ]; then
      fab_why=$(sed -n 's/.*REFUSED: //p' "$fab_err" | head -1)
      # A check that rides another rung's call is counted under its own name, the one its refusal says.
      fab_who=$(sed -n '/REFUSED: /{s/^\[fab \([a-z-]*\)\] REFUSED: .*/\1/p;q;}' "$fab_err")
      case "$fab_rung/$fab_who" in
        lease-fence/lane-base|lease-fence/authorship|shared-history/public-trailers) fab_rung=$fab_who;;
      esac
      fab_note="$(git rev-parse --absolute-git-dir 2>/dev/null)/FAB_REFUSAL_WHY"
      [ -n "$fab_why" ] && printf '%s\t%s\n' "$fab_rung" "$fab_why" >"$fab_note" 2>/dev/null
      # The checks a checks-binary refusal named (`failed checks: a b`, task/24253), dot-joined as facts.checks
      # wants; a checker that predates the line still names each check on its `remedy <name>:` lines.
      fab_check_names=$(sed -n 's/^failed checks: //p' "$fab_err" | head -1 | tr ' ' '.')
      if [ -z "$fab_check_names" ]; then
        fab_check_names=$(sed -n 's/^remedy \([^: ]*\):.*/\1/p' "$fab_err" | sort -u | paste -sd. -)
      fi
    fi
    if [ -n "${fab_check_names:-}" ]; then
      fab_stop=$(fab_timeout 5 "$native_fleet" friction record "$fab_rung" --reason @REASON@ --checks "$fab_check_names" 2>/dev/null | sed -n '/RETRY STOP:/p')
    else
      fab_stop=$(fab_timeout 5 "$native_fleet" friction record "$fab_rung" --reason @REASON@ 2>/dev/null | sed -n '/RETRY STOP:/p')
    fi
    if [ -n "$fab_stop" ]; then
      printf '%s\n' "$fab_stop" >&2
    fi
  fi
  [ -n "$fab_err" ] && rm -f "$fab_err"
  [ -n "${fab_push_probe:-}" ] && rm -f "$fab_push_probe"
}
trap fab_refusal_counted EXIT
"#;

const LEASED: &str = r#"fab_skip_leased() {
  fab_lease_rc=9
  fab_lease_line=
  if [ -x "$native_fleet" ]; then
    fab_lease_line=$(fab_timeout 5 "$native_fleet" friction record "$2" --reason "bypass:$1" --lease 2>/dev/null)
    fab_lease_rc=$?
  fi
  [ -n "$fab_lease_line" ] || fab_lease_line="[fleet bypass-lease] $1 IGNORED for $2, so the rung runs: no lease answer (exit $fab_lease_rc)"
  echo "$fab_lease_line" >&2
  [ "$fab_lease_rc" = 0 ] && return 0
  unset "$1"
  return 1
}
"#;

const NEED_FLEETD: &str = r#"if [ ! -x "$native_fleetd" ]; then
  echo "[fab guard] REFUSED: the native guard $native_fleetd is not an executable file, so nothing was scanned; a leak that reaches history stays there after a later delete. Restore it, then retry: fab work install-guard --apply --profile leak" >&2
  exit 2
fi
"#;

const USER_HOOK: &str = r#"if [ -x "$user_hook" ]; then
  "$user_hook" "$@" || exit $?
fi
"#;

/// `timeout` is GNU coreutils, absent on a stock Mac; `gtimeout` is what brew's coreutils names it, and perl's alarm is on every Mac (contrib/env/check knows the same two names).
const FAB_TIMEOUT: &str = r#"fab_timeout() {
  if command -v timeout >/dev/null 2>&1; then timeout "$@"; return; fi
  if command -v gtimeout >/dev/null 2>&1; then gtimeout "$@"; return; fi
  command -v perl >/dev/null 2>&1 || {
    echo "[fab guard] REFUSED: this host has no timeout, gtimeout or perl, so the rung's time bound cannot be kept and it is not run" >&2
    return 127
  }
  perl -e '
use Errno;
use POSIX qw(:signal_h);
my @a = @ARGV;
my ($ka, $secs, @cmd);
if (@a > 2 && $a[0] eq "-k") { $ka = $a[1]; $secs = $a[2]; @cmd = @a[3..$#a]; }
else { $secs = shift @a; @cmd = @a; }
@cmd && $secs =~ /^[0-9]+$/ or exit 125;
if (defined $ka) { $ka =~ /^[0-9]+$/ or exit 125; }
# A signal that lands between the fork and the handlers below would end this wrapper by its default and leave the
# scan, in a group of its own, running with no bound. Hold INT, TERM and HUP across the fork: the
# child unblocks them before exec, the parent after its handlers are set, so a signal sent meanwhile waits and is
# then passed on like any other.
my $held = POSIX::SigSet->new(SIGINT, SIGTERM, SIGHUP);
POSIX::sigprocmask(SIG_BLOCK, $held);
# A shell without job control may start what it puts behind it with INT ignored, and a program hands that down: the scan
# would not hear the INT passed on to it. So it starts with all three as they come.
$SIG{$_} = "DEFAULT" for qw(INT TERM HUP);
my $pid = fork();
defined $pid or exit 125;
if ($pid == 0) { POSIX::sigprocmask(SIG_UNBLOCK, $held); setpgrp(0, 0); exec @cmd; exit 127; }
# Both sides put the child in its own group, like GNU timeout: the parent call also wins when a held signal is
# delivered the moment the parent unblocks, before the child has run its own setpgrp, so kill -$pid finds the
# group. A call after the child exec fails harmlessly (its group is already the child pid).
POSIX::setpgid($pid, $pid);
# The scan answers to a process group of its own, so a signal that ends this wrapper — the INT of a Ctrl-C above
# all — never reaches it and the scan would run past every bound. Pass it on to the whole group, exiting with the
# word GNU timeout gives it: 128 + the signal number.
$SIG{INT}  = sub { kill "INT",  -$pid; exit 130 };
$SIG{TERM} = sub { kill "TERM", -$pid; exit 143 };
$SIG{HUP}  = sub { kill "HUP",  -$pid; exit 129 };
POSIX::sigprocmask(SIG_UNBLOCK, $held);
my $st = 0;
$SIG{ALRM} = sub {
  if ($st == 0) {
    $st = 1;
    kill "TERM", -$pid;
    alarm($ka > 0 ? $ka : 1) if defined $ka;
  } else {
    $st = 2;
    kill "KILL", -$pid;
    alarm(0);
  }
};
alarm($secs);
my $w;
do { $w = waitpid($pid, 0); } while (!defined($w) || ($w < 0 && $!{EINTR}));
$w > 0 or exit 125;
if ($st == 2) { exit 137 }
if ($st == 1) { exit 124 }
my $sig = $? & 127;
exit($sig ? 128 + $sig : $? >> 8);
' -- "$@"
}
"#;

fn head(door: &str, subs: &Subs) -> String {
    format!("#!/bin/sh\n{MANAGED} {door} leak-profile native v1\n{MARK}\nnative_fleetd={}\nnative_fleet={}\nuser_hook={}\n{FAB_TIMEOUT}",
        q(&subs.fleetd), q(&subs.fleet), q(&format!("{}/{door}.fab-user", subs.hooks_dir)))
}

const IDENTITY: &str = r#"[ "$FAB_IDENTITY_SKIP" = "1" ] && fab_skip_leased FAB_IDENTITY_SKIP identity
if [ "$FAB_IDENTITY_SKIP" != "1" ]; then
  fab_rung=identity
  "$native_fleetd" commit-guard identity --allow "$identity_allow" || exit $?
  fab_rung=
fi
"#;

const CARRY: &str = r#"fab_rung=extraction-carry
"$native_fleetd" commit-guard verify-carry || exit $?
fab_rung=
"#;

const CHANGE_RUNG: &str = r#"# The private-name change rung: a merge's staged lines are the commit's, so the same arm (--change) and the same reader
# run at every door. It leaves out the lines the published trunk already holds (git::trunk_credit), so a merge
# that only brings main's lines is clean, and a private name a branch main does not contain still refuses.
if [ "${FAB_PRIVATE_NAME_CHANGE:-}" = "0" ]; then
  :
elif [ "$FAB_PRIVATE_NAME_CHANGE_SKIP" = "1" ] && fab_skip_leased FAB_PRIVATE_NAME_CHANGE_SKIP private-name; then
  :
else
  fab_rung=private-name
  # The bound is the measured default; a run may name its own (the land's own commit does, for the whole fleet tree),
  # clamped to the cap. Only a plain 1-3 digit value is read, so no leading zero reaches test's integer parse.
  fab_change_time=@CHANGE_TIMEOUT@
  case "${@CHANGE_TIME_ENV@:-}" in
    [1-9]|[1-9][0-9]|[1-9][0-9][0-9])
      fab_change_time="${@CHANGE_TIME_ENV@}"
      [ "$fab_change_time" -le @CHANGE_TIMEOUT_MAX@ ] || fab_change_time=@CHANGE_TIMEOUT_MAX@
      ;;
  esac
  fab_timeout "$fab_change_time" "$native_fleetd" commit-guard private-name --change
  fab_change_rc=$?
  fab_rung=
  case "$fab_change_rc" in
    0) ;;
    @CHANGE_REFUSAL@;;
    *) echo "[fab private-name] CANNOT TELL (exit $fab_change_rc): the change scan did not judge this commit, so it is not a pass; the commit goes on, judged at the push where the project has fleet's push hook" >&2;;
  esac
fi
"#;

/// [`CHANGE_RUNG`], with the refusal this door's own says. The bound is baked by [`with_change_timeout`].
fn change_rung(refusal: &str) -> String {
    CHANGE_RUNG.replace("@CHANGE_REFUSAL@", refusal)
}

const GOFMT: &str = r#"if ! git rev-parse --verify --quiet MERGE_HEAD >/dev/null 2>&1 && command -v gofmt >/dev/null 2>&1; then
  fab_idx=$(git rev-parse --git-path index 2>/dev/null)
  case "$(basename "$fab_idx")" in
    index|index.lock) ;;
    *) fab_idx= ;;
  esac
  if [ -n "$fab_idx" ]; then
    fab_go=$(git -c core.quotepath=off diff --cached --name-only --diff-filter=ACMR -- '*.go' 2>/dev/null)
    if [ -n "$fab_go" ]; then
      set --
      fab_left=
      while IFS= read -r fab_file; do
        [ -n "$fab_file" ] && [ -f "$fab_file" ] || continue
        git diff --quiet -- "$fab_file" || { fab_left="$fab_left $fab_file"; continue; }
        set -- "$@" "$fab_file"
      done <<FAB_GO_FILES
$fab_go
FAB_GO_FILES
      fab_did=
      fab_bad=
      for fab_file in "$@"; do
        # One file at a time: gofmt ends by another code when one file does not parse, after it has written the others.
        if gofmt -w -- "$fab_file" 2>/dev/null && git add -- "$fab_file" 2>/dev/null; then
          fab_did="$fab_did $fab_file"
        else
          fab_bad="$fab_bad $fab_file"
        fi
      done
      [ -n "$fab_did" ] && printf '[fab gofmt] formatted and staged:%s\n' "${fab_did# }" >&2
      [ -n "$fab_bad" ] && printf '[fab gofmt] left, gofmt could not format it or it could not be staged again:%s\n' "${fab_bad# }" >&2
      [ -n "$fab_left" ] && printf '[fab gofmt] left, staged and working copies differ:%s\n' "$fab_left" >&2
    fi
  fi
fi
"#;

const PRE_COMMIT_HEAD: &str = r#"[ "$FAB_CONFLICT_MARKER_SKIP" = "1" ] && fab_skip_leased FAB_CONFLICT_MARKER_SKIP conflict-marker
if [ "$FAB_CONFLICT_MARKER_SKIP" != "1" ]; then
  fab_rung=conflict-marker
  "$native_fleetd" commit-guard conflict-marker --staged || exit $?
  fab_rung=
fi
"#;

const PRE_COMMIT_TAIL: &str = r#"[ "$FAB_SECRET_SKIP" = "1" ] && fab_skip_leased FAB_SECRET_SKIP secret
if [ "$FAB_SECRET_SKIP" != "1" ]; then
  fab_rung=secret
  "$native_fleetd" commit-guard secret --staged --patterns "$secret_patterns" --admit-file "$secret_admit" || exit $?
  fab_rung=
fi
# The edit-checks rung: the registry's edit-local checks (the same set the edit-time hook runs: checks --files with no --only)
# over every rust/, go/, rules/, scripts/ and checks/ file and the divergence ledger this commit stages, never the lane's earlier ones: with
# those the cost of a commit grew with the branch until the hub stopped it. A merge stages every file its other parents bring; its own
# are those that differ from every parent, and from the published trunk as last fetched: a file staged as main holds it passed there.
# The land preflight runs checks/run over the whole tree.
# A checker past its timeout (checks answers TERM itself, so one that no longer gets to run is killed 5 s later), one that
# cannot run, or a repository without the checks settings is NOT JUDGED: said aloud, never a pass and never a wait, and the
# land door judges the commit.
if [ "$FAB_EDIT_CHECKS_SKIP" = "1" ] && fab_skip_leased FAB_EDIT_CHECKS_SKIP edit-checks; then
  :
else
  fab_top=$(git rev-parse --show-toplevel 2>/dev/null)
  fab_checks=$(dirname "$native_fleetd")/checks
  if [ -n "$fab_top" ] && [ -f "$fab_top/checks/settings.json" ]; then
    fab_list=$(git -c core.quotepath=off diff --cached --name-only --diff-filter=ACMR -- rust go rules scripts checks ledger/divergences.jsonl 2>/dev/null)
    if [ -n "$fab_list" ]; then
      fab_held=$(cat "$(git rev-parse --git-path MERGE_HEAD 2>/dev/null)" 2>/dev/null
        git rev-parse --verify --quiet 'refs/remotes/origin/HEAD^{commit}' || git rev-parse --verify --quiet 'refs/remotes/origin/main^{commit}')
      for fab_parent in $fab_held; do
        # One that cannot be compared takes nothing off the list.
        fab_differs=$(git -c core.quotepath=off diff --cached --name-only --no-renames "$fab_parent" -- 2>/dev/null) || continue
        fab_list=$(printf '%s\n%s\n' "$fab_list" "$fab_differs" | LC_ALL=C sort | uniq -d)
      done
    fi
    set --
    while IFS= read -r fab_file; do
      [ -n "$fab_file" ] && [ -f "$fab_top/$fab_file" ] && set -- "$@" "$fab_top/$fab_file"
    done <<FAB_EDIT_FILES
$fab_list
FAB_EDIT_FILES
    if [ "$#" -gt 0 ]; then
      fab_rung=edit-checks
      if [ -x "$fab_checks" ]; then
        fab_edit_out=$(fab_timeout -k 5 @EDIT_TIMEOUT@ "$fab_checks" --root "$fab_top" --files "$@" 2>&1)
        fab_edit_rc=$?
      else
        fab_edit_out="$fab_checks is not an executable file"
        fab_edit_rc=127
      fi
      case "$fab_edit_rc" in
        0)
          fab_rung=
          case "$fab_edit_out" in
            *note:\ *) printf '%s\n' "$fab_edit_out" | sed -n '/^note: /p' >&2;;
          esac;;
        1)
          # The owner's word on the checks it names (judge.guard_modes, turned.rs), read now: 9 when each is a note or off.
          printf '%s\n' "$fab_edit_out" | "$native_fleetd" commit-guard turned-down edit-checks >&2
          if [ $? = 9 ]; then fab_rung=; else
          fab_edit_remedy=$(printf '%s\n' "$fab_edit_out" | sed -n 's/^remedy //p' | head -1)
          if [ -n "$fab_edit_remedy" ]; then
            printf '[fab edit-checks] REFUSED: stage the fix and retry -- %s\n' "$fab_edit_remedy" >&2
          else
            echo "[fab edit-checks] REFUSED: a line in a staged file fails a check the land preflight runs; stage the fix for each line below and retry" >&2
          fi
          printf '%s\n' "$fab_edit_out" >&2
          exit 1
          fi;;
        *)
          fab_rung=
          case "$fab_edit_rc" in
            124) fab_edit_out="timed out after @EDIT_TIMEOUT@s${fab_edit_out:+: $fab_edit_out}";;
            137) fab_edit_out="killed: it did not end at @EDIT_TIMEOUT@s, or this host had no memory left for it${fab_edit_out:+: $fab_edit_out}";;
          esac
          [ -n "$fab_edit_out" ] || fab_edit_out="no output"
          echo "[fab edit-checks] NOT JUDGED: UNKNOWN (exit $fab_edit_rc): $fab_edit_out; not a pass; the land door judges it" >&2;;
      esac
    fi
  fi
fi
if [ "$FAB_NEVER_TRACK_SKIP" = "1" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then
  exit 0
fi
fab_rung=never-track
"$native_fleetd" commit-guard never-track --staged || exit $?
exit 0
"#;

const MERGE_REFUSED: &str = r#"fab_merge_refused() {
  echo "[fab merge] the merge is NOT committed and HEAD did not move; git leaves it in progress, and \`git merge --abort\` backs it out." >&2
  echo "[fab merge] a blob over the size line is judged against HEAD at BOTH doors: \`git commit\` refuses it too unless the published trunk (the remote fab.trunkRemote names, else origin) already holds that same blob, and a legitimate one is declared fleet-bulk=ok in .gitattributes." >&2
  echo "[fab merge] needles, conflict markers and e-mail addresses are judged HERE against HEAD alone, but \`git merge --no-commit\` then \`git commit\` (or \`git commit\` on this merge) credits every parent: content a merged parent already carries is admitted there, content no parent carries is refused there too." >&2
  exit "$1"
}
"#;

const MERGE_HEAD: &str = r#"[ "$FAB_CONFLICT_MARKER_SKIP" = "1" ] && fab_skip_leased FAB_CONFLICT_MARKER_SKIP conflict-marker
if [ "$FAB_CONFLICT_MARKER_SKIP" != "1" ]; then
  fab_rung=conflict-marker
  "$native_fleetd" commit-guard conflict-marker --staged || fab_merge_refused $?
  fab_rung=
fi
"#;

const MERGE_TAIL: &str = r#"if [ "$FAB_NEVER_TRACK_SKIP" = "1" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then
  exit 0
fi
fab_rung=never-track
FAB_NEVER_TRACK_DOOR=merge "$native_fleetd" commit-guard never-track --staged || fab_merge_refused $?
exit 0
"#;

/// The leak profile's merge door: conflict-marker, the private-name change rung (its refusal is the merge's own), never-track.
fn merge_rungs() -> String {
    format!("{MERGE_HEAD}{}{MERGE_TAIL}", change_rung("1) fab_merge_refused 1"))
}

/// The push looks back over what the commit hook judged, or was skipped or killed over: a key or a private name
/// that any outgoing commit adds (checks --pushed, pushed.go, which finds the range). Once a ref, not once a
/// commit. What was found decides first: a key, an address, a person's name, an unmarked one or any code nobody
/// listed is refused, whoever reads the remote. In a project without settings names marked as projects and this
/// host's own paths alone have an exit of their own, and are let through where the host-path rung's own answer
/// (hostpath.rs --readers) is a proven private remote: a path is named, and names are the one closing line, however
/// many commits add them. It is asked after such a finding, so a clean push asks nobody. Nor does one ask what an
/// approved upstream has published (`--guard`, upstream.rs): leak judges no commit of those, the names are judged
/// in all. No path of this host, no address and no remote in what the hook says: it is pasted into rooms.
const PUSH_CHECKS: &str = r#"land_mains=@LAND_MAINS@
fab_push_checks() {
  fab_out_rc=127
  fab_out=
  if [ -x "$fab_checks" ]; then
    fab_out=$(fab_timeout @EDIT_TIMEOUT@ "$fab_checks" --pushed --root "$fab_top" --remote "$1" --url "$fab_url" --tip "$2" --old "$3" --remote-refs "$fab_push_probe" --guard "$native_fleetd" 2>&1)
    fab_out_rc=$?
  fi
  fab_unread=
  fab_way="push again; fleet owns it. A leased FAB_EDIT_CHECKS_SKIP=1 passes this rung"
  case "$fab_out_rc" in
    0) ;;
    1)
      case "$fab_out" in
        *"its remote is not proven private"*) ;;
        *"noted, not refused:"*|*"audience not declared:"*)
          [ -n "$fab_readers" ] || fab_readers=$("$native_fleetd" commit-guard hostpath --readers "$1" "$fab_url" "--push-probe=$fab_push_probe" 2>&1)
          if [ "$fab_readers" != PRIVATE ]; then
            fab_out="$fab_out
who can read the remote: ${fab_readers:-UNKNOWN}; its remote is not proven private"
          fi;;
      esac;;
    3)
      # Found, and only words marked as projects or this host's own paths, in a project held to fleet's defaults (checks/pushed.go notedKinds).
      [ -n "$fab_readers" ] || fab_readers=$("$native_fleetd" commit-guard hostpath --readers "$1" "$fab_url" "--push-probe=$fab_push_probe" 2>&1)
      case "$fab_readers" in *"gh repo view"*) fab_unread=1;; esac
      if [ "$fab_readers" = PRIVATE ]; then
        printf '%s\n' "$fab_out" | sed '/^failed checks: /d; /^[0-9a-f]*: EXPORT_PRIVATE_NAMES: /d; s/^/[fab push-checks] /' >&2
        echo "[fab push-checks] named, not refused: the remote is private, and nothing was found but words marked as projects or this host's own paths" >&2
        return 0
      fi
      fab_out="REFUSED by: push-checks, who can read the remote: ${fab_readers:-UNKNOWN}, its remote is not proven private; only on a proven private one are words marked as projects, own names and this host's own paths not refused
$fab_out"
      fab_out_rc=1;;
    124) fab_out="${fab_out:+$fab_out
}not checked: the scan ran past @EDIT_TIMEOUT@ s";;
    126|127)
      # What the shell says of a program that does not start holds its path.
      echo "[fab push-checks] REFUSED (exit $fab_out_rc): nobody looked for private names, addresses or keys in what you push, since the scan program is missing or does not start (checks, beside the guard program this hook names); install the hooks again in this folder (fab work install-guard --apply), then $fab_way" >&2
      exit 1;;
  esac
  if [ "$fab_out_rc" = 1 ]; then
    printf '%s\n' "$fab_out" | "$native_fleetd" commit-guard turned-down push-checks >&2
    [ $? != 9 ] || return 0
  fi
  [ -z "$fab_out" ] || printf '[fab push-checks] %s\n' "$fab_out" >&2
  [ "$fab_out_rc" != 0 ] || return 0
  if [ -n "$fab_unread" ]; then
    echo "[fab push-checks] REFUSED (exit 1): @BLIND@ only the read of the remote failed: run the same \`git push\` again and rewrite nothing (if it stays so, \`gh auth status\`)" >&2
  elif [ "$fab_out_rc" = 1 ]; then
    # A private name has no skip that passes it: the land's own measure has none either, so the row in the project's
    # allow file or a generic word is the way, never FAB_EDIT_CHECKS_SKIP.
    if printf '%s\n' "$fab_out" | grep -q '^REFUSED by: export-private-names'; then
      echo "[fab push-checks] REFUSED (exit 1): an outgoing commit adds what is named above, so rewrite that commit (a later removal still sends it). No skip passes a private name: a name this project may hold gets a row in checks/leak-allow.json (code PRIVATE_NAME, path, id, why), agreed by the project's lead; else a generic word" >&2
    else
      echo "[fab push-checks] REFUSED (exit 1): an outgoing commit adds what is named above, so rewrite that commit (a later removal still sends it). A leased FAB_EDIT_CHECKS_SKIP=1 passes this rung" >&2
    fi
    # The first of them once more, last: whoever reads only the end sees what is refused, and where.
    printf '%s\n' "$fab_out" | sed -n '/^REFUSED/{s/^/[fab push-checks] /p;q;}' >&2
  else
    echo "[fab push-checks] REFUSED (exit $fab_out_rc): the scan could not judge what you push, for the reason above, so it is not known to be clean; cure that, then $fab_way" >&2
  fi
  exit 1
}
# THE LANDING SYSTEM'S OWN FOLDER DECIDES BEFORE ANY SCAN RUNS. `fleet land enter` puts the lane on main, so
# a hand push to the landing's own folder needs no name scan and no advice to rewrite a commit: it answers ONE line and
# stops. The folder is the installer's baked `land_mains` (never the environment), and the remote is RESOLVED before it is
# compared — symlinks and `..` settled, so a folder that is not that folder is no matter what its words say. Only a local
# path counts: an ssh, https or scp-like remote is every other remote, exactly as today.
if [ -n "$land_mains" ]; then
  # Resolve symlinks and `..` portably: fast-path GNU `realpath -m`, else peel non-existent tail segments (failing closed
  # on `..` or dangling symlinks) and resolve the existing prefix via BSD `realpath --` or `cd -P && pwd -P`.
  fab_resolve() {
    fab_p=$1
    if realpath -m -- "$fab_p" 2>/dev/null; then
      return 0
    fi
    fab_tail=
    while [ ! -e "$fab_p" ]; do
      [ -L "$fab_p" ] && return 1
      case "$fab_p" in
        /|.) return 1 ;;
      esac
      fab_seg=${fab_p##*/}
      case "$fab_seg" in
        ''|.)
          fab_p=${fab_p%/*}
          [ -n "$fab_p" ] || fab_p=/
          continue
          ;;
        ..) return 1 ;;
      esac
      fab_tail="/$fab_seg$fab_tail"
      case "$fab_p" in
        */*)
          fab_p=${fab_p%/*}
          [ -n "$fab_p" ] || fab_p=/
          ;;
        *) fab_p=. ;;
      esac
    done
    fab_base=$(realpath -- "$fab_p" 2>/dev/null) || {
      if [ -d "$fab_p" ]; then
        fab_base=$(cd -P -- "$fab_p" 2>/dev/null && pwd -P) || return 1
      else
        [ -L "$fab_p" ] && return 1
        fab_dir=${fab_p%/*}
        [ "$fab_dir" != "$fab_p" ] || fab_dir=.
        [ -n "$fab_dir" ] || fab_dir=/
        fab_base=$(cd -P -- "$fab_dir" 2>/dev/null && pwd -P) || return 1
        fab_base="${fab_base%/}/${fab_p##*/}"
      fi
    }
    if [ -z "$fab_tail" ]; then
      printf '%s\n' "$fab_base"
    else
      printf '%s%s\n' "${fab_base%/}" "$fab_tail"
    fi
  }
  fab_remote=$2
  fab_remote=${fab_remote#file://}
  case "$fab_remote" in
    /*|./|*/*)
      fab_real=$(fab_resolve "$fab_remote") || fab_real=
      case "$fab_real" in
        "$land_mains"/*)
          # The landing system goes on to the scan: its engine pushes there through this hook, from its own clone beside that
          # folder, and fleet land enter first asks this hook by a dry run from the author's folder.
          fab_from=$(git rev-parse --absolute-git-dir 2>/dev/null) && fab_from=$(fab_resolve "$fab_from") || fab_from=
          case "${@ONLY_ASKS@:-}:$fab_from" in
            1:*|*:"${land_mains%/*}"/*) ;;
            *)
              echo "[fab push-checks] no push needed: fleet land enter puts it on main if you are on its team, else hand its sha to its lead (fleet team PROJECT names it)" >&2
              exit 1
              ;;
          esac
          ;;
      esac
      ;;
  esac
fi
# A repository without a work tree is read at its git folder.
fab_top=$(git rev-parse --show-toplevel 2>/dev/null || git rev-parse --absolute-git-dir 2>/dev/null)
fab_checks=$(dirname "$native_fleetd")/checks
if [ ! -e "$fab_checks" ] && [ ! -L "$fab_checks" ] && grep -qF '"no_checks_program":true' "$(dirname "$native_fleetd")/../artifact-manifest.json" 2>/dev/null; then
  # The build's own word (scripts/stage-fleetd): this package never had the program. One that lost it has no such word and refuses below.
  echo "[fab push-checks] NOT CHECKED: this package has no scan program, so nobody looked for keys, addresses or private names in what you push: look yourself before others can read it. The push goes on to the other push guards; of the text you push they read only for home-folder paths" >&2
elif [ "$FAB_EDIT_CHECKS_SKIP" = "1" ] && fab_skip_leased FAB_EDIT_CHECKS_SKIP edit-checks; then
  :
else
  fab_rung=push-checks
  fab_url=$2
  fab_readers=
  while read -r fab_ref fab_new fab_to fab_old; do
    # A deletion sends no files: its new name is all zeros.
    case "$fab_new" in *[!0]*) fab_push_checks "$1" "$fab_new" "$fab_old";; esac
  done <<FAB_PUSH_LINES
$fab_push_stdin
FAB_PUSH_LINES
  fab_rung=
fi
"#;

/// The leak pre-push: git's ref lines read once, the repository's own hook, shared-history, [`PUSH_CHECKS`], host paths.
const PUSH: &str = r#"if ! fab_push_stdin=$(cat && printf x); then
  echo "[fab hostpath] REFUSED: cannot read git's pre-push ref lines — nothing was scanned" >&2
  exit 2
fi
fab_push_stdin=${fab_push_stdin%x}
if [ -x "$user_hook" ]; then
  printf '%s' "$fab_push_stdin" | "$user_hook" "$@" || exit $?
fi
fab_push_probe=$(mktemp 2>/dev/null) || fab_push_probe=
fab_rung=shared-history
fab_held=0
# A refusal ends the hook here. Only one for want of who can see the remote stands until the hook's end: the rest still looks, so that
# what no reading cures is said in the same push.
fab_history_refused() {
  fab_held=$1
  [ "$fab_held" = @NOT_READ@ ] || exit "$fab_held"
}
printf '%s' "$fab_push_stdin" | "$native_fleetd" commit-guard shared-history "--catch-up-timeout=$catch_up" "--write-push-probe=$fab_push_probe" "$@" || fab_history_refused $?
fab_rung=
@PUSH_CHECKS@if [ "$FAB_HOSTPATH_SKIP" = "1" ] && fab_skip_leased FAB_HOSTPATH_SKIP hostpath; then
  exit "$fab_held"
fi
fab_rung=hostpath
printf '%s' "$fab_push_stdin" | "$native_fleetd" commit-guard hostpath --pre-push "$@" "--push-probe=$fab_push_probe" || exit $?
exit "$fab_held"
"#;

/// The change rung's bound in each rendered door (`fab_timeout`, seconds): rail_private_name::CHANGE_TIMEOUT_S, measured,
/// unless the run names its own in FAB_PRIVATE_NAME_CHANGE_TIME_S (the land's own commit does: it commits the whole fleet
/// tree), capped at CHANGE_TIMEOUT_MAX_S. A value that is no whole number of seconds is the measured default, never 0.
fn with_change_timeout(text: &str) -> String {
    use super::rail_private_name::{CHANGE_TIMEOUT_MAX_S, CHANGE_TIMEOUT_S, CHANGE_TIME_ENV};
    text.replace("@CHANGE_TIMEOUT@", &CHANGE_TIMEOUT_S.to_string())
        .replace("@CHANGE_TIME_ENV@", CHANGE_TIME_ENV)
        .replace("@CHANGE_TIMEOUT_MAX@", &CHANGE_TIMEOUT_MAX_S.to_string())
}

/// The edit-checks rung's bound (commit_guard.edit_checks_timeout_s), baked at install.
fn with_edit_timeout(text: &str, subs: &Subs) -> String {
    text.replace("@EDIT_TIMEOUT@", &subs.edit_checks_timeout.to_string())
}

/// A push hook with the scan of what it sends: one body in both profiles. The landing system's own folder is baked in, so
/// both profiles answer a push to it the same one line, before any scan runs.
fn with_push_checks(text: &str, subs: &Subs) -> String {
    with_edit_timeout(
        &text.replace("@PUSH_CHECKS@", &PUSH_CHECKS.replace("@LAND_MAINS@", &q(&subs.land_mains)).replace("@ONLY_ASKS@", fleetd_land::enter_merge::ONLY_ASKS).replace("@BLIND@", fleetd_land::enter_merge::BLIND)).replace("@NOT_READ@", &super::history::NOT_READ.to_string()),
        subs,
    )
}

/// The leak profile's pre-commit rungs: gofmt, conflict-marker, the private-name change rung, secret, edit-checks, never-track.
fn pre_commit_rungs() -> String {
    format!("{GOFMT}{PRE_COMMIT_HEAD}{}{PRE_COMMIT_TAIL}", change_rung("1) exit 1"))
}

pub fn pre_commit(subs: &Subs) -> String {
    let mut t = head("pre-commit", subs);
    let _ = write!(t, "identity_allow={}\nsecret_patterns={}\nsecret_admit={}\n", q(&subs.identity_allow.join("\n")), q(&subs.secret_patterns), q(&subs.secret_admit));
    for part in [NEED_FLEETD, &trap("pre-commit"), LEASED, USER_HOOK, CARRY, IDENTITY, &with_edit_timeout(&with_change_timeout(&pre_commit_rungs()), subs)] {
        t.push_str(part);
    }
    t
}

pub fn pre_merge_commit(subs: &Subs) -> String {
    let mut t = head("pre-merge-commit", subs);
    let _ = writeln!(t, "identity_allow={}", q(&subs.identity_allow.join("\n")));
    for part in [NEED_FLEETD, &trap("pre-merge-commit"), LEASED, USER_HOOK, IDENTITY, MERGE_REFUSED, CARRY, &with_change_timeout(&merge_rungs())] {
        t.push_str(part);
    }
    t
}

const PROVENANCE_STAMP: &str = r#""$native_fleetd" commit-guard commit-message "$1""#;

const PROVENANCE_RECORD: &str = "if [ -x \"$native_fleetd\" ]; then\n  \"$native_fleetd\" commit-guard record-provenance || true\nfi\nexit 0\n";

pub fn commit_msg(subs: &Subs) -> String {
    let mut t = head("commit-msg", subs);
    t.push_str(NEED_FLEETD);
    t.push_str(&trap("commit-msg"));
    t.push_str(LEASED);
    t.push_str(USER_HOOK);
    t.push_str(&leased_rung("FAB_TRAILER_SKIP", "trailer", r#""$native_fleetd" commit-guard trailer "$1""#, "exit $?"));
    t.push_str(&bare_rung("commit-message", PROVENANCE_STAMP, "exit $?"));
    t.push('\n');
    t
}

/// post-commit: the repository's own hook, the commit -> session note, the opted-out identity record; it can never refuse.
pub fn post_commit(subs: &Subs) -> String {
    let mut t = head("post-commit", subs);
    t.push_str(&note_block(subs));
    t.push_str(PROVENANCE_RECORD);
    t
}

/// pre-push: the repository's own hook on the same ref lines, then the shared-history and host-path rungs.
pub fn pre_push(subs: &Subs) -> String {
    let mut t = head("pre-push", subs);
    let _ = writeln!(t, "catch_up={}", subs.catch_up);
    for part in [NEED_FLEETD, &trap("pre-push"), LEASED, &with_push_checks(PUSH, subs)] {
        t.push_str(part);
    }
    t
}

pub fn seal(text: &str) -> String {
    let digest = fleetd_infra::crypto::sha256_hex(text.as_bytes());
    match text.find('\n') {
        Some(at) => format!("{}{DIGEST}{digest}\n{}", &text[..=at], &text[at + 1..]),
        None => format!("{text}\n{DIGEST}{digest}\n"),
    }
}

/// Whether `text` is a sealed native guard (leak or rail) whose body still matches its digest.
pub fn sealed(text: &str) -> bool {
    let head: Vec<&str> = text.lines().take(8).collect();
    if !head.contains(&MARK) && !head.contains(&RAIL_MARK) {
        return false;
    }
    let (mut stamps, mut body) = (Vec::new(), String::new());
    for line in text.split_inclusive('\n') {
        match line.strip_prefix(DIGEST) {
            Some(d) => stamps.push(d.trim().to_owned()),
            None => body.push_str(line),
        }
    }
    stamps.len() == 1 && fleetd_infra::crypto::sha256_hex(body.as_bytes()) == stamps[0]
}

pub fn managed(text: &str) -> bool {
    text.split('\n').take(8).any(|l| l.starts_with(MANAGED))
}

/// Every door's sealed text.
pub fn render(subs: &Subs) -> Vec<(&'static str, String)> {
    DOORS.iter().map(|door| {
        let body = match *door {
            "pre-commit" => pre_commit(subs),
            "pre-merge-commit" => pre_merge_commit(subs),
            "commit-msg" => commit_msg(subs),
            "pre-push" => pre_push(subs),
            _ => post_commit(subs),
        };
        (*door, seal(&body))
    }).collect()
}

// ------------------------------------------------------------------------------------------------------------ the rail profile

pub const RAIL_DOORS: [&str; 5] = ["pre-commit", "pre-merge-commit", "commit-msg", "pre-push", "post-commit"];

/// What a rail render bakes beyond the leak profile's.
pub struct RailSubs {
    pub base: Subs,
    /// The private-name rung's audience, LOCAL, TEAM or WORLD.
    pub audience: String,
    pub admit_id_len: usize,
    /// `private_names.min_len_in_code`, baked into the rail pre-commit hook.
    pub min_len_in_code: usize,
    /// The retired-word ledger (retired_word.ratchet_file) and whether the installed local binding is enabled.
    pub ledger: String,
    pub binding_enabled: bool,
}

fn rail_head(door: &str, subs: &Subs) -> String {
    let own = |kind: &str| q(&format!("{}/{door}.{kind}-user", subs.hooks_dir));
    format!("#!/bin/sh\n{MANAGED} {door} rail-profile native v1\n{RAIL_MARK}\nnative_fleetd={}\nnative_fleet={}\nuser_hook={}\nif [ ! -e \"$user_hook\" ] && [ ! -L \"$user_hook\" ]; then\n  user_hook={}\nfi\n{FAB_TIMEOUT}",
        q(&subs.fleetd), q(&subs.fleet), own("fab"), own("legacy-cli"))
}

/// One skippable rung: its skip is honoured only under the bypass lease that names it.
fn leased_rung(skip: &str, rung: &str, call: &str, on_refusal: &str) -> String {
    format!("[ \"${skip}\" = \"1\" ] && fab_skip_leased {skip} {rung}\nif [ \"${skip}\" != \"1\" ]; then\n  fab_rung={rung}\n  {call} || {on_refusal}\n  fab_rung=\nfi\n")
}

/// One rung with no skip.
fn bare_rung(rung: &str, call: &str, on_refusal: &str) -> String {
    format!("fab_rung={rung}\n{call} || {on_refusal}\nfab_rung=\n")
}

const RETIRED_WORD: &str = r#""$native_fleetd" commit-guard retired-word --staged --ledger "$retired_word_ledger" --binding-enabled "$retired_word_binding""#;
const HARDCODE: &str = r#""$native_fleetd" commit-guard hardcode --staged"#;

pub fn rail_pre_commit(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("pre-commit", s);
    let _ = write!(t, "identity_allow={}\nsecret_patterns={}\nsecret_admit={}\nprivate_name_audience={}\nprivate_name_id_len={}\nprivate_name_min_len_in_code={}\nretired_word_ledger={}\nretired_word_binding={}\n",
        q(&s.identity_allow.join("\n")), q(&s.secret_patterns), q(&s.secret_admit), q(&r.audience), r.admit_id_len, r.min_len_in_code, q(&r.ledger), u8::from(r.binding_enabled));
    let need = NEED_FLEETD.replace("--profile leak", "--profile rail");
    let staged = |verb: &str| format!("\"$native_fleetd\" commit-guard {verb} --staged");
    for part in [need.as_str(), &trap("pre-commit"), LEASED, USER_HOOK] {
        t.push_str(part);
    }
    t.push_str(&leased_rung("FAB_LANE_DISCIPLINE_SKIP", "lane-discipline", &staged("lane-discipline"), "exit $?"));
    t.push_str(IDENTITY);
    t.push_str(&leased_rung("FAB_INFLIGHT_GATE_SKIP", "in-flight-gate", r#""$native_fleetd" commit-guard in-flight-gate"#, "exit $?"));
    t.push_str(&bare_rung("retired-word", RETIRED_WORD, "exit $?"));
    t.push_str(CARRY);
    t.push_str(&leased_rung("FAB_CONFLICT_MARKER_SKIP", "conflict-marker", &staged("conflict-marker"), "exit $?"));
    t.push_str(&leased_rung("FAB_PRIVATE_NAME_SKIP", "private-name",
        r#""$native_fleetd" commit-guard private-name --staged --audience "$private_name_audience" --admit-id-len "$private_name_id_len" --min-len-in-code "$private_name_min_len_in_code""#, "exit $?"));
    t.push_str(&leased_rung("FAB_SECRET_SKIP", "secret",
        r#""$native_fleetd" commit-guard secret --staged --patterns "$secret_patterns" --admit-file "$secret_admit""#, "exit $?"));
    for (skip, rung) in [("FAB_SEAM_DECLARE_SKIP", "seam-declare"), ("FAB_RUNNER_MANIFEST_SKIP", "runner-manifest"),
        ("FAB_CHANGE_NOTE_SKIP", "change-note"), ("FAB_HELP_COMPANION_SKIP", "help-companion")] {
        t.push_str(&leased_rung(skip, rung, &staged(rung), "exit $?"));
    }
    t.push_str(&bare_rung("hardcode", HARDCODE, "exit $?"));
    t.push_str("if [ \"$FAB_NEVER_TRACK_SKIP\" = \"1\" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then\n  exit 0\nfi\nfab_rung=never-track\n\"$native_fleetd\" commit-guard never-track --staged || exit $?\nexit 0\n");
    t
}

pub fn rail_pre_merge_commit(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("pre-merge-commit", s);
    let _ = write!(t, "identity_allow={}\nretired_word_ledger={}\nretired_word_binding={}\n", q(&s.identity_allow.join("\n")), q(&r.ledger), u8::from(r.binding_enabled));
    let need = NEED_FLEETD.replace("--profile leak", "--profile rail");
    for part in [need.as_str(), &trap("pre-merge-commit"), LEASED, USER_HOOK, IDENTITY, MERGE_REFUSED] {
        t.push_str(part);
    }
    t.push_str(&bare_rung("retired-word", RETIRED_WORD, "fab_merge_refused $?"));
    t.push_str(CARRY);
    t.push_str(&leased_rung("FAB_CONFLICT_MARKER_SKIP", "conflict-marker", r#""$native_fleetd" commit-guard conflict-marker --staged"#, "fab_merge_refused $?"));
    // Between conflict-marker and hardcode, where the rail pre-commit puts private-name: after the tree is judged for
    // markers, before the last two rungs. Its refusal is the merge's own (fab_merge_refused), as every rung here says.
    t.push_str(&with_change_timeout(&change_rung("1) fab_merge_refused 1")));
    t.push_str(&bare_rung("hardcode", HARDCODE, "fab_merge_refused $?"));
    t.push_str("if [ \"$FAB_NEVER_TRACK_SKIP\" = \"1\" ] && fab_skip_leased FAB_NEVER_TRACK_SKIP never-track; then\n  exit 0\nfi\nfab_rung=never-track\nFAB_NEVER_TRACK_DOOR=merge \"$native_fleetd\" commit-guard never-track --staged || fab_merge_refused $?\nexit 0\n");
    t
}

const RAIL_PUSH: &str = r#"if ! fab_push_stdin=$(cat && printf x); then
  echo "[fab hostpath] REFUSED: cannot read git's pre-push ref lines — nothing was scanned" >&2
  exit 2
fi
fab_push_stdin=${fab_push_stdin%x}
fab_push_refs() { printf '%s' "$fab_push_stdin"; }
if [ -x "$user_hook" ]; then
  fab_push_refs | "$user_hook" "$@" || exit $?
fi
fab_push_probe=$(mktemp 2>/dev/null) || fab_push_probe=
fab_rung=shared-history
fab_held=0
# A refusal ends the hook here. Only one for want of who can see the remote stands until the hook's end: the rest still looks, so that
# what no reading cures is said in the same push.
fab_history_refused() {
  fab_held=$1
  [ "$fab_held" = @NOT_READ@ ] || exit "$fab_held"
}
fab_push_refs | "$native_fleetd" commit-guard shared-history "--catch-up-timeout=$catch_up" "--write-push-probe=$fab_push_probe" "$@" || fab_history_refused $?
fab_rung=
@PUSH_CHECKS@fab_rung=push-land
fab_push_refs | "$native_fleetd" commit-guard push-land "$@" || exit $?
fab_rung=lease-fence
fab_push_refs | "$native_fleetd" commit-guard lease-fence "$1" || exit $?
fab_rung=push-tests
# Tests cost jobs, and one that waits is asked about again every two minutes: they run for a push that can go.
if [ "$fab_held" = 0 ]; then
  fab_push_refs | "$native_fleetd" commit-guard push-tests "$@" || exit $?
fi
fab_rung=
if [ "$FAB_HOSTPATH_SKIP" = "1" ] && fab_skip_leased FAB_HOSTPATH_SKIP hostpath; then
  exit "$fab_held"
fi
fab_rung=hostpath
fab_push_refs | "$native_fleetd" commit-guard hostpath --pre-push "$@" "--push-probe=$fab_push_probe" || exit $?
exit "$fab_held"
"#;

pub fn rail_pre_push(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("pre-push", s);
    let _ = writeln!(t, "catch_up={}", s.catch_up);
    let need = NEED_FLEETD.replace("--profile leak", "--profile rail");
    for part in [need.as_str(), &trap("pre-push"), LEASED, &with_push_checks(RAIL_PUSH, s)] {
        t.push_str(part);
    }
    t
}

pub fn rail_commit_msg(r: &RailSubs) -> String {
    let s = &r.base;
    let mut t = rail_head("commit-msg", s);
    for part in [&trap("commit-msg"), LEASED, USER_HOOK] {
        t.push_str(part);
    }
    t.push_str("if [ ! -x \"$native_fleetd\" ]; then\n  echo \"[fab trailer] WARNING: the native guard $native_fleetd is not an executable file, so the attribution check and the provenance stamp were SKIPPED; restore it: fab work install-guard --apply --profile rail\" >&2\n  exit 0\nfi\n");
    t.push_str(&leased_rung("FAB_TRAILER_SKIP", "trailer", r#""$native_fleetd" commit-guard trailer "$1""#, "exit $?"));
    t.push_str(&bare_rung("commit-message", PROVENANCE_STAMP, "exit $?"));
    t.push_str("exit 0\n");
    t
}

pub fn rail_post_commit(r: &RailSubs) -> String {
    let mut t = rail_head("post-commit", &r.base);
    t.push_str(&note_block(&r.base));
    t.push_str(PROVENANCE_RECORD);
    t
}

/// Every rail door's sealed text.
pub fn render_rail(r: &RailSubs) -> Vec<(&'static str, String)> {
    RAIL_DOORS.iter().map(|door| {
        let body = match *door {
            "pre-commit" => rail_pre_commit(r),
            "pre-merge-commit" => rail_pre_merge_commit(r),
            "commit-msg" => rail_commit_msg(r),
            "post-commit" => rail_post_commit(r),
            _ => rail_pre_push(r),
        };
        (*door, seal(&body))
    }).collect()
}
