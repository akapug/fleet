# What the plan for this machine is made of (crate::fit), after lent_check.sh. It needs no root. What does not read is left
# out, and the plan then says so or goes without. It writes one small file into the home folder and removes it.
# STORE: where the builds lie or will lie, the home folder unless it is given.
S=${STORE:-$HOME}
# Pages of memory written out to a drive. The kernel's one count holds those packed into memory (zram) too: they spare every drive.
swaps() {
  z=$(sed -n 's|^/dev/\(zram[0-9]*\)[^0-9].*|\1|p' /proc/swaps 2>/dev/null | while read -r b; do cat "/sys/block/$b/stat"; done 2>/dev/null | awk '{n += $7} END {printf "%.0f", n / 8}')
  awk -v z="$z" '$1 == "pswpout" {n = $2 - z; if (n < 0) n = 0; printf "%.0f\n", n}' /proc/vmstat 2>/dev/null
}
if [ "$(uname -s)" = Darwin ]; then
  boot=$(sysctl -n kern.boottime 2>/dev/null | sed -n 's/^[[:space:]]*{[[:space:]]*sec[[:space:]]*=[[:space:]]*\([1-9][0-9]*\)[[:space:]]*[,}].*/\1/p')
  [ -n "$boot" ] && say up_s "$(($(date +%s) - boot))"
  ps=$(sysctl -n hw.pagesize 2>/dev/null || echo 16384)
  say memory_free_kb "$(vm_stat 2>/dev/null | awk -v ps="$ps" '/Pages (free|inactive|speculative|purgeable):/ {gsub(/\./, "", $NF); n += $NF} END {if (n > 0) printf "%.0f", n * ps / 1024}')"
  say all_threads "$(sysctl -n hw.logicalcpu 2>/dev/null || getconf _NPROCESSORS_ONLN)"
  say real_cores "$(sysctl -n hw.physicalcpu 2>/dev/null)"
  if [ "$(sysctl -n kern.hv_vmm_present 2>/dev/null)" = 1 ]; then say virtual vm; else say virtual none; fi
  say drive "disk0 0 apple"
  say largest "$(ps -eo rss=,comm= 2>/dev/null | sort -rn | head -n 1)"
  if [ "$(uname -m)" = arm64 ]; then
    mem_mb=$(sysctl -n hw.memsize 2>/dev/null | awk '$1 > 0 {printf "%.0f", $1 * 3 / 4 / 1048576}')
    [ -n "$mem_mb" ] && say card "0x106b $mem_mb"
  fi
  if pmset -g batt 2>/dev/null | grep -qi InternalBattery; then say person laptop; else say person desktop; fi
else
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
if [ -e /proc/sys/fs/binfmt_misc/WSLInterop ] || grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null; then v=wsl
else v=$(systemd-detect-virt 2>/dev/null); [ -n "$v" ] || { if grep -qw hypervisor /proc/cpuinfo 2>/dev/null; then v=yes; else v=none; fi; }; fi
say virtual "$v"
# How long one core takes for a fixed piece of work, the best of five: what else runs there can only add to it.
b=; for _ in 1 2 3 4 5; do t=$(ns); seq 1 300000 | gzip -6 >/dev/null; t=$((($(ns) - t) / 1000000)); if [ -z "$b" ] || [ "$t" -lt "$b" ]; then b=$t; fi; done
say core_ms "$b"
# The program that holds most memory: its resident memory in kB and its name. A folder in memory already there is memory in use
# like any other: a join makes a folder of its own (lent_setup.sh) and replaces no mount.
say largest "$(ps -eo rss=,comm= 2>/dev/null | sort -rn | head -n 1)"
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
# How much of its life is used, in percent, and the bytes it has taken in all (drive_wear.sh, which runs before this).
if [ -n "$d" ]; then
  # shellcheck disable=SC2046 # its words are the values
  set -- $(_drive_wear "${d%% *}")
  if [ "$1" != - ]; then say worn "$1 ${2#-}"; fi
fi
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
# A SATA solid-state drive tells its wear to root alone.
for p in /sys/block/sd*; do
  if [ "$(cat "$p/queue/rotational" 2>/dev/null)" = 0 ] && [ "$(cat "$p/removable" 2>/dev/null)" != 1 ]; then
    case "$(readlink -f "$p")" in */usb*) ;; *) say sata yes; break;; esac
  fi
done
# Who may make a folder in memory there: this login itself, by sudo without a password, or only its administrator.
if [ "$(id -u)" = 0 ]; then say root self
elif id -Gn | tr ' ' '\n' | grep -qxE 'sudo|wheel|admin' && lim 5 sudo -n true 2>/dev/null; then say root sudo; fi
# Memory written out to the drive while this look ran.
s1=$(swaps); if [ -n "$s0" ] && [ -n "$s1" ]; then say swapping "$((s1 - s0))"; fi
fi
