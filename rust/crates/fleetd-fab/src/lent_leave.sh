# Takes everything of fab off a lent machine (crate::lent), then looks: "removed=" what went, "kept=" what did not and why,
# and "clean=yes" as the last line only when nothing of it is left.
set -u
export LC_ALL=C
case "$FOLDER" in fab-lent-*) ;; *) echo "kept=nothing was touched: $FOLDER is no folder of fab's"; exit 2;; esac
case "$FOLDER$TAG" in */*) exit 2;; esac
R=$HOME/$FOLDER; LOGS=home/fab/logs; K=$HOME/.ssh/authorized_keys; left=0
XDG_RUNTIME_DIR=/run/user/$(id -u); export XDG_RUNTIME_DIR
kept() { printf 'kept=%s\n' "$1"; left=1; }
marks=
if [ -L "$R" ] || { [ -e "$R" ] && [ "$(head -n 1 -- "$R/.fab-lent" 2>/dev/null)" != "$TAG" ]; }; then
  kept "$R: it does not carry this machine's mark, so fab did not make it"
elif [ -e "$R" ]; then
  marks=$(cat -- "$R/.fab-lent")
  n=0
  if command -v systemctl >/dev/null 2>&1 && [ -S "$XDG_RUNTIME_DIR/systemd/private" ]; then
    for u in $(systemctl --user list-units --all --plain --no-legend 'fab-*.scope' 2>/dev/null | awk '{print $1}'); do
      a=${u#fab-}; a=${a%.scope}
      [ -e "$R/hot/jobs/$a" ] || [ -e "$R/$LOGS/$a.spec" ] || continue
      systemctl --user kill --signal=SIGKILL -- "$u" 2>/dev/null; systemctl --user stop -- "$u" 2>/dev/null; n=$((n + 1))
    done
  fi
  # Every process of this login that works in the folder or was started from it, a job's session among them.
  ours() {
    local p c e a
    for p in /proc/[0-9]*; do
      [ -O "$p" ] && [ "${p#/proc/}" != "$$" ] && [ "${p#/proc/}" != "$BASHPID" ] || continue
      c=$(readlink "$p/cwd" 2>/dev/null); e=$(readlink "$p/exe" 2>/dev/null); a=$(tr '\0' ' ' < "$p/cmdline" 2>/dev/null)
      case "$c/ $e $a" in *"$R/"*|*"$R'"*) printf '%s\n' "${p#/proc/}";; esac
    done
  }
  p=$(ours)
  if [ -n "$p" ]; then
    n=$((n + $(printf '%s\n' "$p" | wc -l))); kill -TERM $p 2>/dev/null; sleep 1
    p=$(ours); [ -z "$p" ] || { kill -KILL $p 2>/dev/null; sleep 1; }
    p=$(ours); [ -z "$p" ] || kept "processes that do not end: $(printf '%s ' $p)"
  fi
  [ "$n" = 0 ] || printf 'removed=%s running processes\n' "$n"
  if command -v docker >/dev/null 2>&1; then
    c=$(docker ps -aq --filter "label=fab.root=$R" 2>/dev/null)
    [ -z "$c" ] || { docker rm -f $c >/dev/null 2>&1 && echo "removed=the containers its jobs left" || kept "containers with the label fab.root=$R"; }
    v=$(docker volume ls -q --filter "label=fab.root=$R" 2>/dev/null); [ -z "$v" ] || docker volume rm -f $v >/dev/null 2>&1 || kept "docker volumes with the label fab.root=$R"
    v=$(docker network ls -q --filter "label=fab.root=$R" 2>/dev/null); [ -z "$v" ] || docker network rm $v >/dev/null 2>&1 || kept "docker networks with the label fab.root=$R"
  fi
  # The short names jobs' temporary folders have in /tmp (REMOTE_RUN_SH).
  T=/tmp/fabd-$(id -u)
  if [ -d "$T" ] && [ ! -L "$T" ] && [ -O "$T" ]; then
    for l in "$T"/t-*; do
      [ -L "$l" ] && case "$(readlink -- "$l")" in "$R"/*) rm -f -- "$l" "$l.owner";; esac
    done
    if [ -z "$(find "$T" -mindepth 1 ! -name .claim.lock -print -quit)" ]; then rm -f -- "$T/.claim.lock"; rmdir -- "$T" && printf 'removed=%s\n' "$T"; fi
  fi
  [ -z "$SLICE" ] || ! command -v systemctl >/dev/null 2>&1 || systemctl --user revert -- "$SLICE" "${SLICE%.slice}-ordinary.slice" >/dev/null 2>&1
  size=$(du -sh -- "$R" 2>/dev/null | awk '{print $1}')
  cd / && chmod -R u+rwX -- "$R" 2>/dev/null; rm -rf -- "$R" 2>/dev/null
  if [ -e "$R" ]; then kept "$R: some files in it could not be removed"; else printf 'removed=%s (%s)\n' "$R" "${size:-size unread}"; fi
fi
# The line whose last word is the mark, whole: another key's name may begin with it.
line() { awk -v t="$TAG" '$NF == t {n++} END {exit !n}' "$K"; }
if [ -f "$K" ] && line; then
  n=$(mktemp "$HOME/.ssh/.fab-XXXXXX") && awk -v t="$TAG" '$NF != t' "$K" > "$n" && cat -- "$n" > "$K"
  rm -f -- "$n"
  if line; then kept "fab's line in $K"; else printf "removed=fab's line in %s\n" "$K"; fi
fi
case "$marks" in *made-keys*) [ -s "$K" ] || rm -f -- "$K";; esac
case "$marks" in *made-ssh*) rmdir -- "$HOME/.ssh" 2>/dev/null;; esac
[ "$left" = 0 ] && echo clean=yes
exit "$left"
