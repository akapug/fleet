# What fab needs to know of a machine before it takes it (crate::lent); lent_look.sh runs after it. One "word=value" a line.
set -u
export LC_ALL=C
say() { printf '%s=%s\n' "$1" "$2"; }
say os "$(uname -s)"
say arch "$(uname -m)"
say user "$(id -un)"
say uid "$(id -u)"
say home "$HOME"
say cores "$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)"
mem=$(awk '/^MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null)
[ -n "$mem" ] || mem=$(sysctl -n hw.memsize 2>/dev/null | awk '$1 > 0 {printf "%.0f", $1 / 1024}')
say memory_kb "$mem"
say disk_kb "$(df -Pk -- "$HOME" 2>/dev/null | awk 'NR == 2 {print $2 " " $4}')"
lacks=
# program[:the package that holds it]
for p in bash git flock:util-linux awk:gawk sed find:findutils tar gzip sha256sum:coreutils timeout:coreutils stat:coreutils; do
  command -v "${p%%:*}" >/dev/null 2>&1 || lacks="$lacks ${p##*:}"
done
say lacks "$lacks"
for p in apt-get dnf yum zypper pacman apk; do command -v "$p" >/dev/null 2>&1 && { say packages "$p"; break; }; done
# What a job's sandbox asks of the machine (SANDBOX_SH): a user, mount and process space of its own.
if command -v bwrap >/dev/null 2>&1; then
  say bwrap "$(command -v bwrap)"
  if out=$(bwrap --dev-bind / / --die-with-parent --new-session --tmpfs /tmp --unshare-pid --proc /proc true 2>&1); then say sandbox yes; else say sandbox "$(printf '%s' "$out" | tail -n 1)"; fi
elif command -v unshare >/dev/null 2>&1; then
  if out=$(unshare -Urm true 2>&1); then say spaces yes; else say spaces "$(printf '%s' "$out" | tail -n 1)"; fi
fi
say userns_apparmor "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null)"
[ -S "/run/user/$(id -u)/systemd/private" ] && say units yes
if command -v tailscale >/dev/null 2>&1 && tailscale status --self --json 2>/dev/null | grep -q '"BackendState": *"Running"'; then say tailnet yes; fi
[ -e "$HOME/$FOLDER" ] && say folder there
# Its own host keys, read inside a login the person's own ssh already trusts: fab pins these and takes no others.
for f in /etc/ssh/ssh_host_*_key.pub; do [ -r "$f" ] && say host_key "$(awk 'NR == 1 {print $1 " " $2}' "$f")"; done
