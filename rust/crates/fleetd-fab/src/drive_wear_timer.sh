# Run as root, by "fab node add" where its login may (lent_setup.sh), with the name of Fab's folder there as $1. It lays
# down one systemd timer that once an hour writes what each SATA solid-state drive says of its wear to /run/fab-drive-wear,
# which every login may read: a line a drive with its name, percent of its life used, bytes written, why not where unread,
# and its model. No serial. The login that runs jobs gets no right, and root runs and reads nothing that login can write.
# "fab node remove" takes it away (lent_leave.sh).
set -eu
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 022
S=/usr/local/lib/fab-drive-wear.sh
U=/etc/systemd/system/fab-drive-wear
[ -d /run/systemd/system ] || { echo "no systemd here to run a timer"; exit 1; }
command -v smartctl >/dev/null || { echo "smartctl is not there: sudo apt-get install -y smartmontools"; exit 1; }
if [ -e "$S" ] && ! grep -qxF "# fab-owner: $1" "$S"; then echo "the timer of another Fab folder here reads them already"; exit 0; fi
mkdir -p /usr/local/lib
{ printf '#!/bin/sh\n# fab-owner: %s\n' "$1"; cat <<'FAB_END'
PATH=/usr/sbin:/usr/bin:/sbin:/bin
LC_ALL=C
export PATH LC_ALL
umask 022
__SMART__
t=$(mktemp /run/fab-drive-wear.XXXXXX) || exit 1
for p in /sys/block/sd*; do
  [ "$(cat "$p/queue/rotational" 2>/dev/null)" = 0 ] && [ "$(cat "$p/removable" 2>/dev/null)" != 1 ] || continue
  case "$(readlink -f "$p")" in */usb*) continue;; esac
  printf '%s %s %s\n' "${p##*/}" "$(_drive_smart "${p##*/}")" "$(tr -s ' ' < "$p/device/model" | sed 's/ *$//')" >> "$t"
done
chmod 644 "$t" && mv -f "$t" /run/fab-drive-wear
FAB_END
} > "$S"
chmod 755 "$S"
cat > "$U.service" <<FAB_END
[Unit]
Description=Fab: what each SATA drive says of its wear
[Service]
Type=oneshot
ExecStart=/bin/sh $S
FAB_END
cat > "$U.timer" <<FAB_END
[Unit]
Description=Fab: read the SATA drives' wear once an hour
[Timer]
OnBootSec=2min
OnUnitActiveSec=1h
[Install]
WantedBy=timers.target
FAB_END
systemctl daemon-reload
systemctl enable -q fab-drive-wear.timer
systemctl restart fab-drive-wear.timer
systemctl start fab-drive-wear.service
echo "an hourly root timer writes what its SATA drives say of their wear to /run/fab-drive-wear"
