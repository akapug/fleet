#!/usr/bin/env bash
# Print the real memory footprint (bytes) of a model server, for bench.py's memory watchdog.
#   mem.sh CONTAINER|pid:PID|unit:NAME|user-unit:NAME [unified]
# pid: counts that one process; a server with worker processes needs unit: or its container.
# Discrete NVIDIA GPU: sums nvidia-smi used memory of the server's processes + their anon RSS.
# Unified memory (Intel/AMD iGPU, Linux DRM drivers): sums drm-resident-* (deduplicated by drm-client-id)
# over the server's processes + cgroup anon. Reading other users' fdinfo needs root: run the watchdog
# with passwordless sudo for this script, or as root. Never embed a password here.
set -euo pipefail
c=${1:?container, pid:PID, unit:NAME or user-unit:NAME}; mode=${2:-auto}
case $c in
  pid:*) pids=${c#pid:}; [ -d "/proc/$pids" ] || pids="" ;;
  unit:*|user-unit:*)
    u=(systemctl show -p ControlGroup --value "${c#*unit:}"); [ "${c%%:*}" = user-unit ] && u=(systemctl --user "${u[@]:1}")
    cg=$("${u[@]}"); cg=${cg:+/sys/fs/cgroup$cg}
    pids=$([ -n "$cg" ] && find "$cg" -name cgroup.procs -exec cat {} + 2>/dev/null | tr '\n' ' ' || true) ;;
  *) pids=$(docker top "$c" -eo pid 2>/dev/null | tail -n +2 | tr '\n' ' ')
    [ -z "$pids" ] || { cid=$(docker inspect -f '{{.Id}}' "$c")
      cg=$(ls -d /sys/fs/cgroup/system.slice/docker-"$cid".scope /sys/fs/cgroup/docker/"$cid" 2>/dev/null | head -1 || true); } ;;
esac
[ -z "${pids// }" ] && { echo "mem.sh: no process of $c" >&2; exit 1; }  # no answer is not zero bytes
case $c in
  pid:*) anon=$(awk '/^RssAnon/{printf "%.0f", $2 * 1024}' "/proc/$pids/status") ;;
  *) anon=$(awk '/^anon /{print $2}' "$cg/memory.stat" 2>/dev/null || echo 0) ;;
esac
gpu=0
if [ "$mode" != unified ] && command -v nvidia-smi >/dev/null; then
  for p in $pids; do
    m=$(nvidia-smi --query-compute-apps=pid,used_memory --format=csv,noheader,nounits | awk -F', ' -v p="$p" '$1==p{s+=$2} END{print s+0}')  # "[N/A]" counts as 0
    gpu=$((gpu + ${m:-0} * 1048576))
  done
else
  declare -A seen
  for p in $pids; do
    [ -r "/proc/$p/fdinfo" ] || { echo "mem.sh: may not read what process $p holds" >&2; exit 1; }
    for f in /proc/"$p"/fdinfo/*; do
      id=$(awk '/drm-client-id/{print $2}' "$f" 2>/dev/null) || continue
      [ -z "$id" ] && continue; [ -n "${seen[$id]:-}" ] && continue; seen[$id]=1
      kb=$(awk '/drm-resident-/{s+=$2} END{print s+0}' "$f"); gpu=$((gpu + kb * 1024))
    done
  done
fi
echo $((gpu + ${anon:-0}))
