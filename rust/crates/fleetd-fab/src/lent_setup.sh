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
K=$HOME/.ssh/authorized_keys
[ -d "$HOME/.ssh" ] || { mkdir -m 700 -- "$HOME/.ssh" && echo made-ssh >> "$R/.fab-lent"; } || no "$HOME/.ssh could not be made"
[ -e "$K" ] || { : > "$K" && chmod 600 "$K" && echo made-keys >> "$R/.fab-lent"; } || no "$K could not be made"
[ -s "$K" ] && [ -n "$(tail -c 1 -- "$K")" ] && printf '\n' >> "$K"
# restrict: commands only. No terminal, and no way through this login to another machine or port.
printf 'restrict %s %s\n' "$KEY" "$TAG" >> "$K" || no "$K cannot be written"
printf 'root=%s\n' "$R"
echo ready=yes
