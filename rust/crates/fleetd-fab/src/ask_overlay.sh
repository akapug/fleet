# shellcheck disable=SC2034
  A=-; O="$HOME/.cache/fleet/fab-ask-overlay"
  if command -v bwrap >/dev/null 2>&1 && mkdir -p "$O" 2>/dev/null && bwrap --dev-bind / / --overlay-src "$O" --tmp-overlay /tmp --die-with-parent -- true </dev/null >/dev/null 2>&1; then A=bwrap; fi
