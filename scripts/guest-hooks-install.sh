#!/bin/sh
# Install or remove Fleet guest-seat Claude Code hooks strictly inside a project folder's .claude/.
# Never touches ~/.claude/settings.json or anything outside PROJECT-FOLDER (unless --link-seat-off is passed).
#
# Usage:
#   sh scripts/guest-hooks-install.sh PROJECT-FOLDER [--fleet-cmd PATH] [--link-seat-off] [--record-wishes|--no-record-wishes]
#   sh scripts/guest-hooks-install.sh --uninstall PROJECT-FOLDER
set -eu

mode="install"
project=""
fleet_cmd=""
link_seat_off=0
record_wishes=""

while [ $# -gt 0 ]; do
  case "$1" in
    --uninstall)
      mode="uninstall"
      shift
      ;;
    --fleet-cmd)
      [ $# -ge 2 ] || { echo "missing value for --fleet-cmd" >&2; exit 2; }
      fleet_cmd="$2"
      shift 2
      ;;
    --link-seat-off)
      link_seat_off=1
      shift
      ;;
    --record-wishes)
      record_wishes="true"
      shift
      ;;
    --no-record-wishes)
      record_wishes="false"
      shift
      ;;
    -h|--help)
      sed -n '2,7s/^# //p' "$0"
      exit 0
      ;;
    -*)
      echo "unknown option: $1" >&2
      exit 2
      ;;
    *)
      [ -z "$project" ] || { echo "unexpected arg: $1" >&2; exit 2; }
      project="$1"
      shift
      ;;
  esac
done

[ -n "$project" ] && [ -d "$project" ] || { echo "usage: sh $0 [--uninstall] PROJECT-FOLDER [--fleet-cmd PATH] [--link-seat-off] [--record-wishes|--no-record-wishes]" >&2; exit 2; }
project=$(cd -- "$project" && pwd -P)
script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
hook_src="$script_dir/guest-claude-hook.py"
claude_dir="$project/.claude"
hook_dst="$claude_dir/fleet-guest-hook.py"
settings_file="$claude_dir/settings.local.json"
state_dir="$claude_dir/.fleet-guest-state"

# A file or a link of the person's own at that name stays: this script writes over and removes only its own hook.
ours=1
if [ -L "$hook_dst" ] || { [ -e "$hook_dst" ] && ! grep -q 'Claude Code hook for a Fleet guest seat' "$hook_dst"; }; then
  ours=0
fi

update_git_exclude() {
  action="$1"
  exclude=$(git -C "$project" rev-parse --git-path info/exclude 2>/dev/null) || return 0
  case "$exclude" in /*) ;; *) exclude="$project/$exclude" ;; esac
  mkdir -p "${exclude%/*}"
  if [ -f "$exclude" ] && grep -q '^# fleet-seat-hooks: begin$' "$exclude"; then
    tmp="$exclude.fleet-hooks.$$"
    sed '/^# fleet-seat-hooks: begin$/,/^# fleet-seat-hooks: end$/d' "$exclude" >"$tmp"
    mv "$tmp" "$exclude"
  fi
  if [ "$action" = "add" ]; then
    {
      echo "# fleet-seat-hooks: begin"
      echo "/.claude/fleet-guest-hook.py"
      echo "/.claude/settings.local.json"
      echo "/.claude/.fleet-guest-state/"
      echo "# fleet-seat-hooks: end"
    } >>"$exclude"
  fi
}

if [ "$mode" = "uninstall" ]; then
  if [ -f "$settings_file" ]; then
    python3 - "$settings_file" <<'PY'
import json, os, sys
from pathlib import Path

p = Path(sys.argv[1])
try:
    doc = json.loads(p.read_text(encoding="utf-8"))
except (OSError, ValueError):
    sys.exit(0)
if not isinstance(doc, dict):
    sys.exit(0)
hooks = doc.get("hooks")
if isinstance(hooks, dict):
    for ev in list(hooks.keys()):
        entries = hooks.get(ev)
        if not isinstance(entries, list):
            continue
        kept = []
        for entry in entries:
            if isinstance(entry, dict) and isinstance(entry.get("hooks"), list):
                sub = [h for h in entry["hooks"] if not (isinstance(h, dict) and "fleet-guest-hook.py" in str(h.get("command", "")))]
                if sub:
                    copy = dict(entry)
                    copy["hooks"] = sub
                    kept.append(copy)
            elif "fleet-guest-hook.py" not in json.dumps(entry):
                kept.append(entry)
        if kept:
            hooks[ev] = kept
        else:
            del hooks[ev]
    if not hooks:
        del doc["hooks"]
if doc:
    tmp = p.with_suffix(".local.json.tmp")
    tmp.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp, p)
else:
    p.unlink(missing_ok=True)
PY
  fi
  if [ "$ours" = 1 ]; then rm -f -- "$hook_dst"; else echo "yours stays: $hook_dst"; fi
  rm -rf -- "$state_dir"
  update_git_exclude remove
  echo "uninstalled fleet guest hooks from $project/.claude"
  exit 0
fi

[ "$ours" = 1 ] || { echo "nothing changed: $hook_dst is not Fleet's file; move it away first, then run this again" >&2; exit 1; }
[ -f "$hook_src" ] || { echo "missing hook script: $hook_src" >&2; exit 1; }
umask 077
mkdir -p "$claude_dir"
cp -- "$hook_src" "$hook_dst"
chmod 700 "$hook_dst"

python3 - "$settings_file" "$fleet_cmd" <<'PY'
import json, os, shlex, sys
from pathlib import Path

settings_path = Path(sys.argv[1])
fleet_cmd = sys.argv[2].strip()
events = ("SessionStart", "UserPromptSubmit", "PostToolUse", "Stop", "SessionEnd")

doc = {}
if settings_path.is_file():
    raw = settings_path.read_text(encoding="utf-8").strip()
    if raw:
        loaded = json.loads(raw)
        if not isinstance(loaded, dict):
            raise SystemExit(f"{settings_path} is not a JSON object")
        doc = loaded

hooks = doc.setdefault("hooks", {})
if not isinstance(hooks, dict):
    raise SystemExit(f"{settings_path} hooks field is not a JSON object")

prefix = f"FLEET_GUEST_CMD={shlex.quote(fleet_cmd)} " if fleet_cmd else ""
for ev in events:
    entries = hooks.get(ev, [])
    if not isinstance(entries, list):
        raise SystemExit(f"{settings_path}: hooks.{ev} is not a list")
    # Remove any prior fleet-guest-hook.py entry so install is idempotent while keeping user hooks.
    cleaned = []
    for entry in entries:
        if isinstance(entry, dict) and isinstance(entry.get("hooks"), list):
            sub = [h for h in entry["hooks"] if not (isinstance(h, dict) and "fleet-guest-hook.py" in str(h.get("command", "")))]
            if sub:
                copy = dict(entry)
                copy["hooks"] = sub
                cleaned.append(copy)
        elif "fleet-guest-hook.py" not in json.dumps(entry):
            cleaned.append(entry)
    cmd = f'{prefix}python3 -S "$CLAUDE_PROJECT_DIR/.claude/fleet-guest-hook.py" {ev}'
    cleaned.append({"hooks": [{"type": "command", "command": cmd, "timeout": 2}]})
    hooks[ev] = cleaned

tmp = settings_path.with_suffix(".local.json.tmp")
tmp.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
os.chmod(tmp, 0o600)
os.replace(tmp, settings_path)
PY

update_git_exclude add

if [ -n "$record_wishes" ]; then
  mkdir -p "$state_dir"
  chmod 700 "$state_dir"
  python3 - "$state_dir/config.json" "$record_wishes" <<'PY'
import json, os, sys
from pathlib import Path

cfg_path = Path(sys.argv[1])
enabled = sys.argv[2] == "true"
doc = {}
if cfg_path.is_file():
    try:
        loaded = json.loads(cfg_path.read_text(encoding="utf-8"))
        if isinstance(loaded, dict):
            doc = loaded
    except (OSError, ValueError):
        pass
doc["record_wishes"] = enabled
tmp = cfg_path.with_suffix(".json.tmp")
tmp.write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")
os.chmod(tmp, 0o600)
os.replace(tmp, cfg_path)
PY
fi

if [ "$link_seat_off" -eq 1 ]; then
  seat_home="$HOME/.local/share/fleet-seat"
  mkdir -p "$seat_home/hooks"
  [ "$script_dir" -ef "$seat_home/hooks" ] || cp -- "$script_dir/guest-hooks-install.sh" "$seat_home/hooks/guest-hooks-install.sh"
  chmod 700 "$seat_home/hooks/guest-hooks-install.sh"
  python3 - "$seat_home/hooks/off" "$seat_home/hooks/guest-hooks-install.sh" "$project" <<'PY'
import os, shlex, sys
from pathlib import Path
off_path, installer, proj = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
off_path.write_text(f"#!/bin/sh\nsh {shlex.quote(installer)} --uninstall {shlex.quote(proj)}\n", encoding="utf-8")
os.chmod(off_path, 0o700)
PY
fi

echo "installed fleet guest hooks in $project/.claude/settings.local.json"
