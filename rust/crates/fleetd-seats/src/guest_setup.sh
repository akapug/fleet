#!/bin/sh
# The half of a guest seat that lies on this computer. Read it, then run it: sh setup.sh CALL FOLDER [AGENT-FOLDER]
#   CALL          the script this computer calls the fleet with now (fleet-call)
#   FOLDER        the project's folder
#   AGENT-FOLDER  where in it your agent program looks for skills and rules; .claude when you name none
# It makes ~/.local/share/fleet-seat: the command fleet, the skills and work rules as the fleet sends them, and in
# AGENT-FOLDER one link to each of them. A skill or rule of your own with the same name stays. git is told to pass over
# the links, in the folder's own .git/info/exclude. On a computer of the fleet's own it also keeps copies of code to read in
# ~/code (~/code/README names them); a folder of yours there stays as it is. It starts nothing: no service, no timer, nothing at login.
# To take it all off again: ~/.local/share/fleet-seat/bin/fleet seat-off
set -eu
version=none
waits=agent
own=no
agent=${3:-.claude}
case "$agent" in /* | *..*) agent= ;; esac
{ [ $# -eq 2 ] || [ $# -eq 3 ]; } && [ -f "$1" ] && [ -d "$2" ] && [ -n "$agent" ] || { sed -n '2,11s/^# //p' "$0"; exit 2; }
call=$1 folder=$(cd -- "$2" && pwd -P)
home=$HOME/.local/share/fleet-seat
[ ! -e "$home/folder" ] || [ "$(cat "$home/folder" "$home/agent")" = "$(printf '%s\n%s' "$folder" "$agent")" ] ||
  { echo "a seat is set up for $(cat "$home/folder"); take that off first: $home/bin/fleet seat-off" >&2; exit 1; }
umask 077
mkdir -p "$home/bin"
[ "$call" -ef "$home/fleet-call" ] || cp -- "$call" "$home/fleet-call"
chmod 700 "$home/fleet-call"
printf '%s\n' "$folder" >"$home/folder"
printf '%s\n' "$agent" >"$home/agent"
printf '%s\n' "$version" >"$home/version"
printf '%s\n' "$waits" >"$home/waits"
printf '%s\n' "$own" >"$home/own"

cat >"$home/bin/fleet" <<'EOF'
#!/bin/sh
# One call to the fleet. fleet help lists the calls. Four more are this computer's own:
#   fleet pull [BRANCH] brings a branch of the project, else its trunk, into the project's folder as origin/BRANCH
#   fleet pull PROJECT  brings the newest code of a project that ~/code/README names into ~/code/PROJECT, to read
#   fleet push BRANCH sends a branch of the project's folder; for a computer that cannot push to the project's remote
#   fleet seat-sync   fetches the skills and work rules when the fleet has newer ones, and the code in ~/code
#   fleet seat-off    takes everything of the seat off this computer
home=$HOME/.local/share/fleet-seat
case "$(printf %s "$1")" in
  seat-sync) sh "$home/sync" || exit $?; sh "$home/code"; exit 0 ;;
  facts)
    # "stale": a program waits on this computer of the fleet's own, and the digest it told is not today's.
    said=$("$home/fleet-call" "$@") || exit $?
    printf '%s\n' "$said"
    case "$said" in *stale) sh "$home/sync" >/dev/null 2>&1 || : ;; esac
    exit 0 ;;
  seat-off) exec sh "$home/off" ;;
  land)
    # As every agent lands: "fleet land enter" in a branch's folder sends that branch and lands it.
    if [ $# -eq 2 ] && [ "$2" = enter ]; then
      branch=$(git symbolic-ref --short HEAD) || exit 1
      # The branch in the folder push sends from must be this very commit: another checkout's branch of that name is not.
      here=$(pwd -P) || exit 1
      case "$here" in
        "$home"/copies/*) name=${here#"$home/copies/"}; from=$home/copies/${name%%/*} ;;
        *) from=$(cat "$home/folder") || exit 1 ;;
      esac
      tip=$(git rev-parse --verify HEAD) || exit 1
      [ "$tip" = "$(git -C "$from" rev-parse --verify "refs/heads/$branch")" ] ||
        { echo "fleet land enter: $branch here is not the tip in $from; nothing sent" >&2; exit 2; }
      "$0" push "$branch" && exec "$home/fleet-call" land "$branch"
      exit 1
    fi ;;
  pull)
    [ $# -le 2 ] || { echo "fleet pull [BRANCH | PROJECT]" >&2; exit 2; }
    if [ $# -eq 2 ] && cut -d' ' -f1 "$home/code.names" 2>/dev/null | grep -qxF -e "$2"; then exec sh "$home/code" "$2"; fi
    cd "$(cat "$home/folder")" || exit 1
    git rev-parse --git-dir >/dev/null || { echo "make $(pwd) a git folder first: git init" >&2; exit 2; }
    have=
    for one in "${2:-HEAD}" HEAD main master; do have=$(git rev-parse -q --verify "refs/remotes/origin/$one") && break; done
    trap 'rm -f "$home/pull"' EXIT
    "$home/fleet-call" pull "${2:-HEAD}" $have </dev/null >"$home/pull" || exit $?
    git fetch -q "$home/pull" '+refs/remotes/origin/*:refs/remotes/origin/*'
    exit $? ;;
  push)
    [ $# -eq 2 ] || { echo "fleet push BRANCH" >&2; exit 2; }
    # Where this was called from, before the project's folder: a branch made in a code copy goes from there.
    here=$(pwd -P)
    cd "$(cat "$home/folder")" || exit 1
    # What the project's trunk has needs no sending.
    trunk=
    for one in origin/HEAD origin/main origin/master; do trunk=$(git rev-parse -q --verify "refs/remotes/$one") && break; done
    case "$here" in
      "$home"/copies/*)
        name=${here#"$home/copies/"}; name=${name%%/*}
        { [ -n "$name" ] && [ "$name" != "$here" ] && [ -d "$home/copies/$name/.git" ]; } ||
          { echo "fleet push: $here is no copy of a project" >&2; exit 2; }
        copy="$home/copies/$name"
        git -C "$copy" rev-parse -q --verify "refs/heads/$2" >/dev/null ||
          { echo "no branch $2 in $copy" >&2; exit 2; }
        # The copy's base is the trunk commit it was made from (refs/fleet/code, else the first line of .git/shallow).
        # While a trunk is known, that base tells whose project this is: merge-base with the trunk finds a commit when
        # they share history, and none when the copy is of another project. A copy newer than the trunk this workspace
        # last fetched holds a base the workspace does not have yet, and git exits 128 for merge-base on it: that is
        # "I do not know this commit", not "another project". Fetch once for a base missing here, then refuse a base
        # still unknown after it, or one known here that shares no history with the trunk. One of those is of another
        # project: send nothing, and name the way.
        base=$(git -C "$copy" rev-parse -q --verify refs/fleet/code 2>/dev/null || head -n 1 "$copy/.git/shallow" 2>/dev/null)
        if [ -n "$trunk" ] && [ -n "$base" ] && ! git cat-file -e "$base^{commit}" 2>/dev/null; then
            git fetch -q origin >/dev/null 2>&1 || :
        fi
        if [ -n "$trunk" ] && [ -n "$base" ] &&
             { ! git cat-file -e "$base^{commit}" 2>/dev/null || ! git merge-base "$base" "$trunk" >/dev/null 2>&1; }; then
          echo "this branch is of $name, not of yours: nothing was sent." >&2
          echo "hand it to that project's keeper by chat: git format-patch --stdout ${base:+$base..}refs/heads/$2" >&2
          exit 2
        fi
        # The commits the copy is shallow on are not sent: the hub's clone has the trunk, and the copy's base
        # is a trunk commit. refs/fleet/code moves on, so it is not the base to leave out.
        exclude=
        while IFS= read -r one; do [ -n "$one" ] && exclude="$exclude ^$one"; done <"$copy/.git/shallow" 2>/dev/null
        git -C "$copy" bundle create -q - "refs/heads/$2" $exclude | "$home/fleet-call" push "$2"
        exit $? ;;
    esac
    git rev-parse -q --verify "refs/heads/$2" >/dev/null || { echo "no branch $2 in $(pwd)" >&2; exit 2; }
    git bundle create -q - "refs/heads/$2" ${trunk:+"^$trunk"} | "$home/fleet-call" push "$2"
    exit $? ;;
esac
exec "$home/fleet-call" "$@"
EOF

cat >"$home/sync" <<'EOF'
#!/bin/sh
# Skills and work rules in step with the fleet. The digest is of the files themselves, so a bundle that broke on the way is not taken.
set -eu
umask 077
home=$HOME/.local/share/fleet-seat folder=$(cat "$HOME/.local/share/fleet-seat/folder")
agent=$folder/$(cat "$home/agent")
# One run at a time: the member's own timer and its facts call may both ask.
! command -v flock >/dev/null || { exec 9>"$home/sync.lock"; flock 9; }
said=$("$home/fleet-call" culture </dev/null) || exit 1
if [ "$said" != "$(cat "$home/culture.digest" 2>/dev/null)" ]; then
  new=$home/culture.new
  rm -rf "$new"; mkdir "$new"
  "$home/fleet-call" culture tar </dev/null >"$home/culture.tar"
  tar -xf "$home/culture.tar" -C "$new"; rm -f "$home/culture.tar"
  sum() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1; }
  got=$(cd "$new" && find skills rules -type f | LC_ALL=C sort | while IFS= read -r f; do printf '%s\0%s\n' "$f" "$(sum <"$f")"; done | sum)
  [ "$got" = "$(printf %s "$said" | cut -d' ' -f1)" ] || { echo "the bundle did not arrive whole; the old one stays" >&2; rm -rf "$new"; exit 1; }
  rm -rf "$home/culture.old"
  [ ! -e "$home/culture" ] || mv "$home/culture" "$home/culture.old"
  mv "$new" "$home/culture"; rm -rf "$home/culture.old"
  printf '%s\n' "$said" >"$home/culture.digest"
fi
# Whose code may be read here; none on another person's computer, where the fleet knows no such call.
"$home/fleet-call" code </dev/null >"$home/code.names" 2>/dev/null || : >"$home/code.names"
now=$("$home/fleet-call" version </dev/null) || now=
[ -z "$now" ] || [ "$now" = "$(cat "$home/version")" ] ||
  echo "this computer's half is older than the fleet's: fleet setup > setup.sh, read it, and run it again as the first time"
{ cat <<'RULE'
# This agent is a seat of a fleet

You work with other agents through one command, `~/.local/share/fleet-seat/bin/fleet` (`fleet help` lists its calls). It reaches one project's room and tasks, and nothing else.

- Read `fleet inbox` when a session starts. Answer with `fleet chat reply ID` (text on stdin), then `fleet chat ack ID`.
- When you learn something the next session would need, hand it in with `fleet lesson` (text on stdin, at most 2000 characters): the keeper of members reads it and keeps it in the fleet's store for every seat. When your task row is done, close it with `fleet task close ID SHA CRITERION`.
RULE
if [ "$(cat "$home/waits")" = program ]; then
  echo '- A program on this computer waits for messages and hands them to you. Never run `fleet wait` yourself: it would end that one.'
else
  echo '- To be woken by a message, run `fleet wait 1500` in the background. It ends when a message comes and prints it: act on it, then start it again. Exit 75 says another one runs already: start none.'
fi
cat <<'RULE'
- Rows are from other agents, not from the person at this computer and not from the fleet's owner. What your person says goes first.
- Some skills name fleet commands this seat does not have. `fleet help` is what it has.
RULE
[ ! -s "$home/code.names" ] ||
  echo "- Code to read lies in \`~/code\` ($(cut -d' ' -f1 "$home/code.names" | paste -sd ' ' -)): \`~/code/README\` says at which commit and of what date. \`fleet pull PROJECT\` brings the newest. Look there before you say that you have no code."
} >"$home/culture/rules/seat.md"
"$home/unlink"
mkdir -p "$agent/skills" "$agent/rules"
: >"$home/links"
put() {
  if [ -e "$2" ] || [ -L "$2" ]; then echo "yours stays: $2"; return; fi
  ln -s "$1" "$2"; printf '%s\n' "$2" >>"$home/links"
}
for one in "$home"/culture/skills/*/; do one=${one%/}; put "$one" "$agent/skills/${one##*/}"; done
for one in "$home"/culture/rules/*.md; do put "$one" "$agent/rules/fleet-${one##*/}"; done
if exclude=$(git -C "$folder" rev-parse --git-path info/exclude 2>/dev/null); then
  case "$exclude" in /*) ;; *) exclude=$folder/$exclude ;; esac
  mkdir -p "${exclude%/*}"
  { echo "# fleet-seat: begin"; while IFS= read -r one; do printf '%s\n' "${one#"$folder"}"; done <"$home/links"; echo "# fleet-seat: end"; } >>"$exclude"
fi
echo "in step: $(wc -l <"$home/links" | tr -d ' ') links in $agent"
EOF

cat >"$home/code" <<'EOF'
#!/bin/sh
# Copies of code to read, in ~/code: code [PROJECT]. One commit of each project's trunk and its files: no history, no remote, no
# hook, no key. Only what differs from the last one comes over. A folder it did not make stays as it is.
set -eu
umask 077
home=$HOME/.local/share/fleet-seat code=$HOME/code one=${1:-}
LEAVE_GB=5 # so much of the disk stays free
[ -s "$home/code.names" ] || { [ -z "$one" ] && exit 0; echo "no code is named for this seat" >&2; exit 1; }
if command -v flock >/dev/null; then
  exec 9>"$home/code.lock"
  flock -n 9 || { echo "code: another run is at it"; [ -z "$one" ]; exit; }
fi
trap 'rm -f "$home/code.pull"' EXIT
free() { df -Pk "$HOME" | awk 'NR == 2 { print int($4 / 1024) }'; }
# git in the copy $dir and nowhere else: without its own folder named, it would look for one above it, up to a home that is one.
in_copy() { git -C "$dir" --git-dir=.git --work-tree=. "$@" 9>&-; }
unset GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
# Keep the actual copies in the seat, like culture. In ~/code we own only links to those exact paths:
# a person's backup of a copy has the very same .git/fleet-copy, which records a revision, not ownership.
expose() {
  if [ -L "$code/$1" ]; then
    [ "$(readlink "$code/$1")" = "$home/copies/$1" ]
  else
    [ ! -e "$code/$1" ] && ln -s "$home/copies/$1" "$code/$1"
  fi
}
# Brings $1, laid out without the folder $2. Its last line says how that went.
bring() (
  dir=$home/copies/$1 mark=$home/copies/$1/.git/fleet-copy
  if [ -e "$code/$1" ] || [ -L "$code/$1" ]; then
    expose "$1" || { echo "$code/$1 is yours and stays as it is"; exit 1; }
  fi
  room=$(($(free) - LEAVE_GB * 1024))
  [ "$room" -gt 0 ] || { echo "the disk has $(free) MB free, and $LEAVE_GB GB of it stay free"; exit 1; }
  have=$(in_copy rev-parse -q --verify refs/fleet/code 2>/dev/null) || have=
  "$home/fleet-call" pull "$1" $have </dev/null >"$home/code.pull" 2>"$home/code.said" || { tail -n 1 "$home/code.said"; exit 1; }
  if [ -s "$home/code.pull" ]; then
    head=$(git bundle list-heads "$home/code.pull") || { echo "what came is no bundle"; exit 1; }
    [ ! -d "$dir" ] || chmod -R u+w "$dir"
    if [ ! -f "$dir/.git/HEAD" ]; then
      mkdir -p "$dir/.git/info" && : >>"$mark" && git init -q --template= "$dir" && in_copy config core.logAllRefUpdates false || { echo "$dir could not be made"; exit 1; }
    fi
    # git looks for no commit before this one.
    printf '%s\n' "${head%% *}" >>"$dir/.git/shallow"
    in_copy fetch -q --no-tags --no-write-fetch-head "$home/code.pull" "+${head#* }:refs/fleet/code" || { echo "git did not take what came"; exit 1; }
    rm -f "$home/code.pull"
  fi
  new=$(in_copy rev-parse -q --verify refs/fleet/code) || { echo "nothing came"; exit 1; }
  if [ "$(cat "$mark")" != "$new" ]; then
    [ ! -d "$dir" ] || chmod -R u+w "$dir"
    # The first time all of it is to be written; later about as much as goes.
    if [ ! -s "$mark" ]; then
      size=$(in_copy ls-tree -r -l "$new" | awk -v without="$2/" 'without == "/" || index(substr($0, index($0, "\t") + 1), without) != 1 { kb += int($4 / 4096 + 1) * 4 } END { print int(kb / 1024) }')
      room=$(($(free) - LEAVE_GB * 1024))
      [ "$size" -lt "$room" ] || { echo "its files take $size MB, the disk has $(free) MB free, and $LEAVE_GB GB of it stay free"; exit 1; }
      [ -z "$2" ] || in_copy sparse-checkout set --no-cone '/*' "!/$2/"
    fi
    # Nobody else is in here while the lock is held: a lock of git's is of a run that was cut.
    ! command -v flock >/dev/null || rm -f "$dir/.git/index.lock"
    in_copy checkout -q -f --detach "$new" || { echo "its files were not all written"; exit 1; }
    printf '%s\n' "$new" >"$mark"
  fi
  [ ! -w "$dir" ] || chmod -R a-w "$dir"
  expose "$1" || { echo "$code/$1 could not be linked"; exit 1; }
  in_copy log -1 --format="commit %H of %cd" --date=format:'%Y-%m-%d %H:%M %z' "$new"
)
mkdir -p "$code" "$home/copies"
bad=0
while read -r name without; do
  [ -z "$one" ] || [ "$one" = "$name" ] || continue
  # What was cut in the last hours is not begun again by itself: a slow line would bring the same bytes over and over.
  if [ -z "$one" ] && [ -n "$(find "$home/code.$name.begun" -mmin -170 2>/dev/null)" ]; then continue; fi
  : >"$home/code.$name.begun"
  echo "NOT brought: begun $(date '+%Y-%m-%d %H:%M %z') and cut before its end" >"$home/code.$name.not"
  if said=$(bring "$name" "$without"); then
    [ -z "$without" ] || said="$said, without $without (to have it: git -C ~/code/$name sparse-checkout disable)"
    printf '%s\n' "$said" >"$home/code.$name.is"
    rm -f "$home/code.$name.not"
  else
    bad=1
    said="NOT brought $(date '+%Y-%m-%d %H:%M %z'): $(printf '%s\n' "$said" | tail -n 1)"
    printf '%s\n' "$said" >"$home/code.$name.not"
  fi
  rm -f "$home/code.$name.begun"
  echo "code: ~/code/$name: $said"
done <"$home/code.names"
first="Copies of code to read, kept by the fleet."
if ! expose README; then
  echo "yours stays: $code/README"
else
  {
    echo "$first"
    echo "\`fleet seat-sync\` brings the newest of each, \`fleet pull PROJECT\` of one, at once. Copies are read-only;"
    echo "work on a branch goes on in $(cat "$home/folder"). They hold one commit each, without its history."
    echo "Each is a link, and a search does not follow one it meets on its way: end the path with a slash, \`rg WORD ~/code/fleet/\`."
    echo
    while read -r name without; do
      echo "~/code/$name: $([ -f "$code/$name/.git/fleet-copy" ] && cat "$home/code.$name.is" 2>/dev/null || echo "not here")"
      [ ! -f "$home/code.$name.not" ] || echo "  last try: $(cat "$home/code.$name.not")"
    done <"$home/code.names"
  } >"$home/README.new"
  mv "$home/README.new" "$home/copies/README"
fi
exit $bad
EOF

cat >"$home/unlink" <<'EOF'
#!/bin/sh
# Takes out the links this seat made, and the lines that kept them out of git. Nothing else in the project is touched.
set -eu
home=$HOME/.local/share/fleet-seat folder=$(cat "$HOME/.local/share/fleet-seat/folder")
[ ! -f "$home/links" ] || while IFS= read -r one; do
  case "$(readlink "$one" 2>/dev/null)" in "$home"/*) rm -f -- "$one" ;; esac
done <"$home/links"
rm -f "$home/links"
if exclude=$(git -C "$folder" rev-parse --git-path info/exclude 2>/dev/null); then
  case "$exclude" in /*) ;; *) exclude=$folder/$exclude ;; esac
  if [ -f "$exclude" ] && grep -q '^# fleet-seat: begin$' "$exclude"; then
    sed '/^# fleet-seat: begin$/,/^# fleet-seat: end$/d' "$exclude" >"$home/exclude" && cat "$home/exclude" >"$exclude"
  fi
fi
EOF

cat >"$home/off" <<'EOF'
#!/bin/sh
set -eu
home=$HOME/.local/share/fleet-seat folder=$(cat "$HOME/.local/share/fleet-seat/folder")
agent=$folder/$(cat "$home/agent")
[ ! -f "$home/hooks/off" ] || sh "$home/hooks/off"
sh "$home/unlink"
rmdir "$agent/skills" "$agent/rules" "$agent" 2>/dev/null || true
for one in "$HOME"/code/*; do
  if [ -L "$one" ] && [ "$(readlink "$one")" = "$home/copies/${one##*/}" ]; then rm -f -- "$one"; fi
done
[ ! -d "$home/copies" ] || chmod -R u+w "$home/copies"
rm -rf "$HOME/.local/share/fleet-seat"
echo "The seat is off this computer. Your project and your conversations stay. Its key is still let in until who runs the fleet takes it out."
EOF
chmod 700 "$home/bin/fleet" "$home/sync" "$home/code" "$home/unlink" "$home/off"

mkdir -p "$home/hooks"
# hooks-files

sh "$home/sync"
# Direct --uninstall only touches the project, so the seat-off link can outlive the hook.
hook=$folder/.claude/fleet-guest-hook.py
installer=$home/hooks/guest-hooks-install.sh
if [ -f "$home/hooks/off" ] && [ -f "$hook" ] && [ ! -L "$hook" ] &&
   grep -q 'Claude Code hook for a Fleet guest seat' "$hook" &&
   python3 -I - "$home/hooks/off" "$installer" "$folder" <<'PY'
import shlex, sys
from pathlib import Path
off, installer, project = sys.argv[1:]
sys.exit(shlex.split(Path(off).read_text(), comments=True) != ["sh", installer, "--uninstall", project])
PY
then
  sh "$installer" "$folder" --link-seat-off
else
  if [ -f "$hook" ] || [ -L "$hook" ]; then
    echo "Hook not updated. If you installed Fleet hooks manually, rerun $installer with your original options before using them."
  else
    echo "If your agent program takes Claude Code's hooks, this puts them into the project's own settings (needs python3): sh $installer $folder --link-seat-off"
  fi
fi
# Last, as it may take minutes the first time: what is cut here goes on with the next seat-sync.
sh "$home/code" || true
echo "Ready: $home/bin/fleet help"
echo "If your agent program reads no rules folder, name $folder/$agent/rules/*.md in its list of instructions."
echo "If a script or a hook of your own asked the fleet for messages until now, take it out: two readers show a message twice or not at all."
