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
  # Its work folder on another drive, if that carries the same mark.
  H=$(printf '%s\n' "$marks" | sed -n 's/^work=//p')
  [ -n "$H" ] && [ "$(head -n 1 -- "$H/.fab-lent" 2>/dev/null)" = "$TAG" ] || H=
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
      case "$c/ $e $a" in *"$R/"*|*"$R'"*|*"${H:-$R}/"*) printf '%s\n' "${p#/proc/}";; esac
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
      [ -L "$l" ] && case "$(readlink -- "$l")" in "$R"/*|"${H:-$R}"/*) rm -f -- "$l" "$l.owner";; esac
    done
    if [ -z "$(find "$T" -mindepth 1 ! -name .claim.lock -print -quit)" ]; then rm -f -- "$T/.claim.lock"; rmdir -- "$T" && printf 'removed=%s\n' "$T"; fi
  fi
  [ -z "$SLICE" ] || ! command -v systemctl >/dev/null 2>&1 || systemctl --user revert -- "$SLICE" "${SLICE%.slice}-ordinary.slice" >/dev/null 2>&1
  # The folder in memory: taken off by whoever made it. One its administrator mounted is emptied and named.
  for T in "$R/hot/target-ram" "$R/hot"; do
    if [ -d "$T" ] && [ "$(stat -c %d -- "$T")" != "$(stat -c %d -- "$T/..")" ]; then
      find "$T" -mindepth 1 -delete 2>/dev/null
      case "$marks" in *made-ram*) if [ "$(id -u)" = 0 ]; then umount -- "$T" || umount -l -- "$T"; else sudo -n umount -- "$T" || sudo -n umount -l -- "$T"; fi 2>/dev/null;; esac
      if [ "$(stat -c %d -- "$T")" = "$(stat -c %d -- "$T/..")" ]; then echo "removed=the folder in memory"
      else kept "the folder in memory at $T, empty. Its administrator ends it: sudo umount '$T' && rm -r '$R'"; fi
    fi
  done
  if [ -n "$H" ]; then
    chmod -R u+rwX -- "$H" 2>/dev/null; rm -rf -- "$H" 2>/dev/null
    if [ -e "$H" ]; then kept "$H: some files in it could not be removed"; else printf 'removed=%s\n' "$H"; fi
  fi
  size=$(du -sh -- "$R" 2>/dev/null | awk '{print $1}')
  cd / && chmod -R u+rwX -- "$R" 2>/dev/null; rm -rf -- "$R" 2>/dev/null
  if [ -e "$R" ]; then kept "$R: some files in it could not be removed"; else printf 'removed=%s (%s)\n' "$R" "${size:-size unread}"; fi
fi
# The file that has its kernel drop cached files first, if it is this machine's. The value before comes back, unless somebody has set another since.
if [ "$(head -n 1 -- "$SWAP_FILE" 2>/dev/null)" = "# $FOLDER" ]; then
  was=$(sed -n 's/^# before: \([0-9][0-9]*\)[.].*/\1/p' "$SWAP_FILE"); ours=$(sed -n 's/^vm.swappiness = //p' "$SWAP_FILE")
  rm -f -- "$SWAP_FILE" 2>/dev/null || sudo -n rm -f -- "$SWAP_FILE" 2>/dev/null
  if [ -e "$SWAP_FILE" ]; then kept "$SWAP_FILE. Its administrator ends it: sudo rm $SWAP_FILE && sudo sysctl vm.swappiness=${was:-60}"
  else
    if [ -n "$was" ] && [ "$(cat -- "$SWAP_NOW")" = "$ours" ]; then { printf '%s\n' "$was" > "$SWAP_NOW"; } 2>/dev/null || printf '%s\n' "$was" | sudo -n tee -- "$SWAP_NOW" >/dev/null 2>&1; fi
    printf 'removed=%s; vm.swappiness is %s\n' "$SWAP_FILE" "$(cat -- "$SWAP_NOW")"
  fi
fi
# The hourly root timer that reads its SATA drives, if it is this machine's.
if grep -qxF "# fab-owner: $FOLDER" /usr/local/lib/fab-drive-wear.sh 2>/dev/null; then
  gone='systemctl disable -q --now fab-drive-wear.timer; rm -f /usr/local/lib/fab-drive-wear.sh /etc/systemd/system/fab-drive-wear.service /etc/systemd/system/fab-drive-wear.timer /run/fab-drive-wear; systemctl daemon-reload'
  if [ "$(id -u)" = 0 ]; then sh -c "$gone"; else sudo -n sh -c "$gone"; fi 2>/dev/null
  if [ -e /usr/local/lib/fab-drive-wear.sh ]; then kept "the timer that reads its drives. Its administrator ends it: sudo sh -c '$gone'"; else echo "removed=the timer that read its drives"; fi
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
