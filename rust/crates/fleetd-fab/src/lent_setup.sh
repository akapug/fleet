# Makes fab's one folder on a lent machine and adds one line to its authorized_keys (crate::lent). lent_leave.sh takes both away.
set -u
export LC_ALL=C
umask 077
no() { printf 'refused=%s\n' "$1"; exit 1; }
R=$HOME/$FOLDER
mkdir -- "$R" 2>/dev/null || no "$R could not be made (is it there already?)"
printf '%s\n' "$TAG" > "$R/.fab-lent" || no "$R cannot be written"
if [ "$FETCH_BWRAP" = 1 ]; then
  mkdir -p "$R/tools/bin" "$R/tools/get" && cd "$R/tools/get" || no "$R/tools could not be made"
  out=$(apt-get download bubblewrap 2>&1) || no "apt-get could not download bubblewrap: $(printf '%s' "$out" | tail -n 1)"
  dpkg-deb -x ./bubblewrap_*.deb "$R/tools/bubblewrap" || no "the bubblewrap package did not unpack"
  cd "$R" && rm -rf -- "$R/tools/get"
  ln -s ../bubblewrap/usr/bin/bwrap "$R/tools/bin/bwrap"
  out=$("$R/tools/bin/bwrap" --dev-bind / / --die-with-parent --new-session --tmpfs /tmp --unshare-pid --proc /proc true 2>&1) || no "bubblewrap does not work here: $(printf '%s' "$out" | tail -n 1)"
  printf 'said=bubblewrap, in %s/tools\n' "$R"
fi
# Its plan's other drive: the work folder lies there, and hot points at it.
if [ -n "$WORK_AT" ]; then
  H=$WORK_AT/$FOLDER
  printf 'work=%s\n' "$H" >> "$R/.fab-lent"
  mkdir -m 700 -- "$H" 2>/dev/null || no "$H could not be made (is it there already?)"
  printf '%s\n' "$TAG" > "$H/.fab-lent" && ln -s -- "$H" "$R/hot" || no "$H cannot be written"
  printf 'said=its work folder, %s\n' "$H"
fi
case "$ROOT_BY" in self) as=;; sudo) as="sudo -n";; *) as=no;; esac
# The folder in memory: for warm builds, or the whole work folder. Where only its administrator can make it, the place waits empty and builds use the drive.
if [ "$RAM_GB" -gt 0 ]; then
  T=$R/$RAM_AT
  mkdir -p -- "$T" || no "$T could not be made"
  if [ "$as" != no ]; then
    if out=$($as mount -t tmpfs -o "size=${RAM_GB}G,mode=0700,uid=$(id -u),gid=$(id -g)" fab-builds "$T" 2>&1); then
      echo made-ram >> "$R/.fab-lent"; printf 'said=a folder of %s GB in memory, %s\n' "$RAM_GB" "$T"
    else printf 'said=NO folder in memory (%s): builds use the drive\n' "$(printf '%s' "$out" | tail -n 1)"; fi
  fi
fi
# Its kernel drops cached files before it writes memory out. The file says whose it is and what stood before: lent_leave.sh reads both.
if [ -n "$SWAP_TEXT" ] && [ "$as" != no ]; then
  if [ -e "$SWAP_FILE" ]; then printf 'said=vm.swappiness as it was: %s is there already\n' "$SWAP_FILE"
  elif printf '%s\n' "$SWAP_TEXT" | $as tee -- "$SWAP_FILE" >/dev/null && $as chmod 644 -- "$SWAP_FILE" && printf '%s\n' "$SWAP_TEXT" | sed -n 's/^vm.swappiness = //p' | $as tee -- "$SWAP_NOW" >/dev/null; then
    printf 'said=vm.swappiness %s, in %s\n' "$(cat -- "$SWAP_NOW")" "$SWAP_FILE"
  else $as rm -f -- "$SWAP_FILE"; printf 'said=vm.swappiness as it was: %s could not be written\n' "$SWAP_FILE"; fi
fi
# What its SATA drives say of their wear only root can read: one small hourly timer (drive_wear_timer.sh).
if [ -n "$WEAR_TIMER" ] && [ "$as" != no ]; then
  if out=$(printf '%s\n' "$WEAR_TIMER" | $as sh -s -- "$FOLDER" 2>&1); then printf 'said=%s\n' "$(printf '%s' "$out" | tail -n 1)"
  else printf 'said=NO reading of its SATA drives: %s\n' "$(printf '%s' "$out" | tail -n 1)"; fi
fi
K=$HOME/.ssh/authorized_keys
[ -d "$HOME/.ssh" ] || { mkdir -m 700 -- "$HOME/.ssh" && echo made-ssh >> "$R/.fab-lent"; } || no "$HOME/.ssh could not be made"
[ -e "$K" ] || { : > "$K" && chmod 600 "$K" && echo made-keys >> "$R/.fab-lent"; } || no "$K could not be made"
[ -s "$K" ] && [ -n "$(tail -c 1 -- "$K")" ] && printf '\n' >> "$K"
# restrict disables a terminal and SSH forwarding. Commands still have the access of this login.
printf 'restrict %s %s\n' "$KEY" "$TAG" >> "$K" || no "$K cannot be written"
printf 'root=%s\n' "$R"
echo ready=yes
