# What each solid-state drive of this computer says of its wear (crate::engine::drive_wear, and crate::fit for the one under
# the builds). Functions only, plain sh; the node probe and "fab node add" run them. It asks for no right it does not have:
# the udisks2 service answers any user for an NVMe drive and for many SATA ones, and root can ask the drive itself.
# The line the hourly root timer (drive_wear_timer.sh) left for the disk $1: of this very model, and under three hours old.
_drive_timer_file=/run/fab-drive-wear
_drive_smartctl=/usr/sbin/smartctl
_drive_left() {
  [ -n "$(find "$_drive_timer_file" -mmin -180 2>/dev/null)" ] || return 0
  awk -v n="$1" -v m="$(tr -s ' ' 2>/dev/null < "/sys/block/$1/device/model" | sed 's/ *$//')" \
    '$1 == n {u = $2; w = $3; y = $4; $1 = $2 = $3 = $4 = ""; sub(/^ +/, ""); if ($0 == m) print u, w, y}' "$_drive_timer_file"
}
# What an NVMe drive tells root ($1 its name under /dev): "USED WRITTEN", nothing where it tells neither.
_drive_nvme() {
  _drive_lim 10 "${2:-smartctl}" -A "/dev/$1" 2>/dev/null | awk -F: '/^Percentage Used/ {gsub(/[ %]/, "", $2); u = $2} /^Data Units Written/ {sub(/\[.*/, "", $2); gsub(/[^0-9]/, "", $2); w = $2 * 512000} END {if (u != "") printf "%d %.0f", u, w}'
}
# A Mac: smartctl where it is there, else the drive's name alone: macOS itself tells no wear and no count of writes.
_drive_mac() {
  _m=$(diskutil info disk0 2>/dev/null | sed -n 's/^ *Device \/ Media Name: *//p' | tr -s ' ')
  _y=mac _u=- _w=-
  for _s in smartctl /opt/homebrew/sbin/smartctl /usr/local/sbin/smartctl /opt/homebrew/bin/smartctl /usr/local/bin/smartctl; do
    command -v "$_s" >/dev/null 2>&1 || continue
    # shellcheck disable=SC2046 # its words are the values
    set -- $(_drive_nvme disk0 "$_s")
    _y=silent
    if [ -n "${1:-}" ]; then _u=$1 _w=$2 _y=-; fi
    break
  done
  echo "drive_wear disk0 disk0 $_u $_w $_y $_m"
}
_drive_lim() { if command -v timeout >/dev/null 2>&1; then timeout "$@"; else shift; "$@"; fi; }
_drive_vm() { systemd-detect-virt -vq 2>/dev/null || grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null; }
# The same from a SATA drive's attributes as udisks2 gives them to any user ($1 its model, $2 the SmartGetAttributes answer in
# busctl's JSON: [id,name,flags,value,worst,threshold,pretty,..]). What a number means is its maker's own choice (202 is the
# life left on one maker's drive and address mark errors on another's), so only the makers named here are read.
_drive_ata() {
  _at() { printf '%s' "$_json" | grep -o "\[$1,\"[a-z0-9-]*\",[0-9-]*,[0-9-]*,[0-9-]*,[0-9-]*,[0-9]*" | head -n 1 | cut -d, -f"$2"; }
  _json=$2 _left='' _lba=''
  case "$1" in
    Micron*|MTFD*|Crucial*|CT[0-9]*) _left=$(_at 202 4); [ -n "$_left" ] || _left=$(_at 173 4);;
    Samsung*|SAMSUNG*) _left=$(_at 177 4); _lba=65536;;
    INTEL*) _left=$(_at 233 4); _lba=1;;
    KINGSTON*) _left=$(_at 231 4);;
  esac
  # Attribute 241 comes scaled as 32 MiB a count: Intel counts so, Samsung counts 512-byte blocks.
  _took=-; _p=$(_at 241 7)
  if [ -n "$_lba" ] && [ -n "$_p" ]; then _took=$(awk -v p="$_p" -v d="$_lba" 'BEGIN {if (p > 0) printf "%.0f", p * 1000000 / d; else print "-"}'); fi
  if [ -z "$_left" ] || [ "$_left" -lt 1 ] || [ "$_left" -gt 100 ]; then echo "- - maker"; return; fi
  # A wear count that still stands at 0 after a TB written is a counter its maker never moves.
  if [ "$(_at 177 7)" = 0 ] && [ "$_took" != - ] && [ "$_took" -ge 1000000000000 ]; then echo "- - counter"; return; fi
  echo "$((100 - _left)) $_took -"
}
# "USED WRITTEN WHY" of the disk named $1 in /sys/block: percent of its life used and bytes it has taken in all, "-" for
# what it does not tell, and then WHY in one word.
_drive_wear() {
  if _drive_vm; then echo "- - virtual"; return; fi
  case "$(readlink -f "/sys/block/$1" 2>/dev/null)" in */usb*) echo "- - usb"; return;; */virtio*|*/xen*|*/vmbus*) echo "- - virtual"; return;; esac
  _u=- _w=- _y=silent
  _root=; [ "$(id -u)" = 0 ] && command -v smartctl >/dev/null 2>&1 && _root=1
  case "$1" in
  nvme*)
    _y=service
    _c=$(printf '%s' "$1" | sed 's/n[0-9]*$//'); _c=$(tr -d ' ' < "/sys/class/nvme/$_c/serial" 2>/dev/null)
    _s=org.freedesktop.UDisks2
    for _o in $(_drive_lim 5 busctl --system tree --list $_s 2>/dev/null | grep /drives/); do
      [ -n "$_c" ] && [ "$_c" = "$(_drive_lim 5 busctl --system get-property $_s "$_o" $_s.Drive Serial 2>/dev/null | cut -d'"' -f2 | tr -d ' ')" ] || continue
      _a=$(_drive_lim 5 busctl --system --json=short call $_s "$_o" $_s.NVMe.Controller SmartGetAttributes 'a{sv}' 0 2>/dev/null)
      _n() { printf '%s' "$_a" | grep -o "\"$1\":{\"type\":\"[a-z]\",\"data\":[0-9]*" | grep -o '[0-9]*$'; }
      _u=$(_n percent_used); _w=$(_n total_data_written)
    done
    if [ -z "$_u" ] || [ "$_u" = - ]; then
      if [ -n "$_root" ]; then
        _y=silent
        # shellcheck disable=SC2046 # its words are the values
        set -- $(_drive_nvme "$1")
        _u=${1:-} _w=${2:-}
      fi
    fi;;
  sd*)
    _y=root
    _l=$(_drive_left "$1")
    if [ -n "$_root" ] || [ -n "$_l" ]; then
      [ -z "$_root" ] || _l=$(_drive_smart "$1")
      # shellcheck disable=SC2086 # its words are the values
      set -- $_l
      _u=$1 _w=$2 _y=$3
    else
      _n=$1
      _c=$(udevadm info --query=property --name="/dev/$_n" 2>/dev/null | sed -n 's/^ID_SERIAL_SHORT=//p' | tr -d ' ')
      _s=org.freedesktop.UDisks2
      for _o in $(_drive_lim 5 busctl --system tree --list $_s 2>/dev/null | grep /drives/); do
        [ -n "$_c" ] && [ "$_c" = "$(_drive_lim 5 busctl --system get-property $_s "$_o" $_s.Drive Serial 2>/dev/null | cut -d'"' -f2 | tr -d ' ')" ] || continue
        _a=$(_drive_lim 5 busctl --system --json=short call $_s "$_o" $_s.Drive.Ata SmartGetAttributes 'a{sv}' 0 2>/dev/null)
        [ -n "$_a" ] || continue
        # shellcheck disable=SC2046 # its words are the values
        set -- $(_drive_ata "$(cat "/sys/block/$_n/device/model" 2>/dev/null)" "$_a")
        _y=$3
        [ "$1" = - ] || _u=$1
        [ "$2" = - ] || _w=$2
      done
    fi
    # Without smartmontools not even root reads it: the line to install it is what helps.
    if [ "$_y" = root ] && ! command -v smartctl >/dev/null 2>&1 && [ ! -x "$_drive_smartctl" ]; then _y=tool; fi;;
  esac
  [ -n "$_u" ] || _u=-
  if [ -z "$_w" ] || [ "$_w" = 0 ]; then _w=-; fi
  [ "$_u" = - ] || _y=-
  echo "$_u $_w $_y"
}
# One "drive_wear NAME ID USED WRITTEN WHY MODEL" line a solid-state drive, then "drive_wear_end": without that line the
# reading is not whole. A turning disk wears otherwise, and card readers and sticks that hold nothing are not named.
_drive_all() {
  if [ "$(uname -s)" = Darwin ]; then _drive_mac; echo drive_wear_end; return; fi
  for _p in /sys/block/nvme*n* /sys/block/sd* /sys/block/vd* /sys/block/xvd* /sys/block/mmcblk*; do
    [ -r "$_p/size" ] || continue
    _d=$(basename "$_p")
    case "$_d" in *boot*|*rpmb) continue;; esac
    [ "$(cat "$_p/size")" -gt 0 ] 2>/dev/null || continue
    [ "$(cat "$_p/removable" 2>/dev/null)" != 1 ] || continue
    if [ "$(cat "$_p/queue/rotational" 2>/dev/null)" = 1 ] && ! _drive_vm; then continue; fi
    _id=$(cat "$_p/device/serial" 2>/dev/null | tr -d ' ')
    [ -n "$_id" ] || _id=$(udevadm info --query=property --name="/dev/$_d" 2>/dev/null | sed -n 's/^ID_SERIAL=//p' | tr -d ' ')
    _m=$(cat "$_p/device/model" 2>/dev/null | tr -s ' ')
    echo "drive_wear $_d ${_id:-$_d} $(_drive_wear "$_d") $_m"
  done
  echo drive_wear_end
}
