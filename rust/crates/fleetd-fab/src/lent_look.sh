# What the plan for this machine is made of (crate::fit), after lent_check.sh. It needs no root. What does not read is left
# out, and the plan then says so or goes without. It writes one small file into the home folder and removes it.
# STORE: where the builds lie or will lie, the home folder unless it is given.
S=${STORE:-$HOME}
swaps() { awk '$1 == "pswpout" {print $2}' /proc/vmstat 2>/dev/null; }
s0=$(swaps)
lim() { if command -v timeout >/dev/null 2>&1; then timeout "$@"; else shift; "$@"; fi; }
ns() { n=$(date +%s%N 2>/dev/null); case "$n" in ''|*[!0-9]*) echo 0;; *) echo "$n";; esac; }
say up_s "$(cut -d. -f1 /proc/uptime 2>/dev/null)"
say memory_free_kb "$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo 2>/dev/null)"
say memory_limit "$(cat /sys/fs/cgroup/memory.max 2>/dev/null)"
say swapped_pages "$s0"
say swappiness "$(cat /proc/sys/vm/swappiness 2>/dev/null)"
say all_threads "$(nproc --all 2>/dev/null)"
say real_cores "$(lscpu -p=CORE,SOCKET 2>/dev/null | grep -v '^#' | sort -u | wc -l)"
# Of a thousand parts of processor time since its start, those the computer under a virtual machine gave to others.
say steal "$(awk '$1 == "cpu" {for (i = 2; i <= 9; i++) t += $i; if (t > 0) printf "%d", 1000 * $9 / t; exit}' /proc/stat 2>/dev/null)"
v=$(systemd-detect-virt 2>/dev/null); [ -n "$v" ] || { if grep -qw hypervisor /proc/cpuinfo 2>/dev/null; then v=yes; else v=none; fi; }
say virtual "$v"
# How long one core takes for a fixed piece of work, the best of five: what else runs there can only add to it.
b=; for _ in 1 2 3 4 5; do t=$(ns); seq 1 300000 | gzip -6 >/dev/null; t=$((($(ns) - t) / 1000000)); if [ -z "$b" ] || [ "$t" -lt "$b" ]; then b=$t; fi; done
say core_ms "$b"
# The drive under the builds: its name, whether it turns, how it is attached. A file that holds a file system lies on another one.
on() { df -P -- "$1" 2>/dev/null | awk 'NR == 2 {print $1}'; }
d=$(on "$S")
case "$d" in /dev/loop*) f=$(cat "/sys/block/${d##*/}/loop/backing_file" 2>/dev/null); if [ -n "$f" ]; then say inside "$f"; d=$(on "$f"); fi;; esac
# Packages are linked into a job, not copied, only where both lie on one file system.
p=; for x in .local/share/pnpm .npm .bun/install/cache .cargo/registry; do
  if [ -d "$HOME/$x" ]; then if [ "$(stat -L -c %d -- "$HOME/$x")" = "$(stat -L -c %d -- "$S")" ]; then p=${p:-same}; else p=apart; fi; fi
done
say package_store "$p"
disk() { lsblk -snro NAME,TYPE,ROTA,TRAN "$1" 2>/dev/null | awk '$2 == "disk" {print $1, $3, ($4 == "" ? "-" : $4); exit}'; }
d=$(disk "$d"); say drive "$d"
df -PkT 2>/dev/null | awk 'NR > 1 && $2 ~ /^(ext[234]|xfs|btrfs|f2fs|zfs|bcachefs)$/ {print $1, $5, $7}' | while read -r s f m; do
  if [ -w "$m" ] && [ "$m" != / ]; then say place "$f $(disk "$s") $m"; fi
done
# Bytes written to it since the machine started.
say wrote "$(awk -v d="${d%% *}" '$3 == d {printf "%.0f", $10 * 512; exit}' /proc/diskstats 2>/dev/null)"
# The first drive it writes memory out to, and whether that turns. Memory packed into memory (zram) spares every drive, and a
# container shows its host's.
systemd-detect-virt -cq 2>/dev/null || sed 1d /proc/swaps 2>/dev/null | while read -r w k _; do
  case "$w" in /dev/zram*) continue;; esac
  if [ "$k" = file ]; then w=$(on "$w"); fi
  say swap "$(disk "$w")"; break
done
# How much of its life is used, in percent, and the bytes it has taken in all. An NVMe drive: from the service most desktops
# and servers run. A SATA one: only root can ask it.
case "$d" in nvme*)
  c=$(printf '%s' "${d%% *}" | sed 's/n[0-9]*$//'); c=$(tr -d ' ' < "/sys/class/nvme/$c/serial" 2>/dev/null)
  u=org.freedesktop.UDisks2
  for o in $(lim 5 busctl --system tree --list $u 2>/dev/null | grep /drives/); do
    [ -n "$c" ] && [ "$c" = "$(lim 5 busctl --system get-property $u "$o" $u.Drive Serial 2>/dev/null | cut -d'"' -f2 | tr -d ' ')" ] || continue
    a=$(lim 5 busctl --system --json=short call $u "$o" $u.NVMe.Controller SmartGetAttributes 'a{sv}' 0 2>/dev/null)
    n() { printf '%s' "$a" | grep -o "\"$1\":{\"type\":\"[a-z]\",\"data\":[0-9]*" | grep -o '[0-9]*$'; }
    say worn "$(n percent_used) $(n total_data_written)"
  done;;
sd*) if [ "$(id -u)" = 0 ] && command -v smartctl >/dev/null 2>&1; then
  say worn "$(lim 10 smartctl -A "/dev/${d%% *}" 2>/dev/null | awk '$2 ~ /^(Wear_Leveling_Count|Media_Wearout_Indicator|SSD_Life_Left|Percent_Lifetime_Remain)$/ {w = 100 - $4} $2 == "Total_LBAs_Written" {t = $10 * 512} END {if (w != "") printf "%d %.0f", w, t}')"
  fi;; esac
# Fifty small writes, each waited for until the drive has it: microseconds for one.
if f=$(mktemp "$S/.fab-look-XXXXXX" 2>/dev/null); then
  t=$(ns); lim 20 dd if=/dev/zero of="$f" bs=4k count=50 oflag=dsync 2>/dev/null && say write_us $((($(ns) - t) / 50000)); rm -f -- "$f"
fi
for c in /sys/bus/pci/devices/*; do
  case "$(cat "$c/class" 2>/dev/null)" in 0x0300*|0x0302*|0x0380*) say card "$(cat "$c/vendor") $(($(cat "$c/mem_info_vram_total" 2>/dev/null || echo 0) >> 20))";; esac
done
lim 10 nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits 2>/dev/null | while read -r m; do say card "0x10de $m"; done
w=$(ip -o route show default 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "dev") {print $(i + 1); exit}}')
if [ -n "$w" ]; then if [ -d "/sys/class/net/$w/wireless" ]; then say net wifi; else say net "$(cat "/sys/class/net/$w/speed" 2>/dev/null)"; fi; fi
# A person's own computer: it has a battery, or somebody signs in at its screen.
for p in /sys/class/power_supply/*; do
  if [ "$(cat "$p/type" 2>/dev/null)" = Battery ] && [ "$(cat "$p/scope" 2>/dev/null)" != Device ]; then say person laptop; fi
done
if systemctl is-active --quiet display-manager 2>/dev/null; then say person desktop; fi
# Who may make a folder in memory there: this login itself, by sudo without a password, or only its administrator.
if [ "$(id -u)" = 0 ]; then say root self
elif id -Gn | tr ' ' '\n' | grep -qxE 'sudo|wheel|admin' && lim 5 sudo -n true 2>/dev/null; then say root sudo; fi
# Memory written out to the drive while this look ran.
s1=$(swaps); if [ -n "$s0" ] && [ -n "$s1" ]; then say swapping "$((s1 - s0))"; fi
