#!/usr/bin/env bash
# Run a command inside a fresh Linux network namespace and fail closed.
#
# The namespace is verified before the command starts: only loopback may exist
# and there must be no route to the internet. If neither an unprivileged user
# namespace nor passwordless sudo can create one, this exits non-zero. There is
# deliberately no fallback to an un-isolated run.
#
# Usage: netns-exec.sh COMMAND [ARGS...]
set -euo pipefail

verify() {
  ip link set lo up 2>/dev/null || true
  local extra
  extra="$(ip -o link | awk -F': ' '{print $2}' | sed 's/@.*//' | grep -vx 'lo' || true)"
  if [[ -n "$extra" ]]; then
    echo "netns-exec: unexpected interfaces in namespace: $extra" >&2
    exit 1
  fi
  if ip route get 1.1.1.1 >/dev/null 2>&1; then
    echo "netns-exec: namespace still has a route to 1.1.1.1" >&2
    exit 1
  fi
  echo "netns-exec: verified isolated namespace (loopback only, no default route)"
}

if [[ "${1:-}" == "--inner" ]]; then
  shift
  verify
  exec "$@"
fi

[[ $# -ge 1 ]] || { echo "usage: netns-exec.sh COMMAND [ARGS...]" >&2; exit 2; }
self="$(readlink -f "$0")"

if unshare -rn true 2>/dev/null; then
  exec unshare -rn "$self" --inner "$@"
elif sudo -n unshare --net true 2>/dev/null; then
  # Create the namespace as root, then drop back to the invoking user.
  exec sudo -n -E unshare --net \
    setpriv --reuid="$(id -u)" --regid="$(id -g)" --init-groups \
    env "PATH=$PATH" "HOME=$HOME" "$self" --inner "$@"
else
  echo "netns-exec: cannot create a network namespace (no unprivileged userns, no sudo)" >&2
  exit 1
fi
