#!/usr/bin/env bash
# Run a command inside a fresh Linux network namespace and fail closed.
#
# The namespace is verified before the command starts: `ip` must enumerate
# interfaces and routes successfully, only loopback may exist, and there must be
# no IPv4 or IPv6 route. Enumeration failures are failures (fail closed). If
# neither an unprivileged user namespace nor passwordless sudo can create one,
# this exits non-zero. There is deliberately no fallback to an un-isolated run.
#
# Usage: netns-exec.sh COMMAND [ARGS...]
set -euo pipefail

# Positive evidence only: every enumeration must succeed and show an isolated
# namespace. A missing or failing `ip` is a failure, never proof of isolation.
die() { echo "netns-exec: $*" >&2; exit 1; }

verify() {
  command -v ip >/dev/null 2>&1 || die "ip (iproute2) is required to verify the namespace"
  ip link set lo up >/dev/null 2>&1 || true

  local links names routes4 routes6
  links="$(ip -o link show)" || die "cannot enumerate interfaces (ip -o link failed)"
  names="$(printf '%s\n' "$links" | awk -F': ' 'NF >= 2 {print $2}' | sed 's/@.*//')"
  [[ "$names" == "lo" ]] || die "expected only loopback in the namespace, found: $(printf '%s' "$names" | tr '\n' ' ')"

  routes4="$(ip -4 route show table all type unicast)" || die "cannot enumerate IPv4 routes (ip -4 route failed)"
  [[ -z "$routes4" ]] || die "namespace has IPv4 routes: $routes4"
  routes6="$(ip -6 route show table all type unicast)" || die "cannot enumerate IPv6 routes (ip -6 route failed)"
  [[ -z "$routes6" ]] || die "namespace has IPv6 routes: $routes6"

  if ip route get 1.1.1.1 >/dev/null 2>&1; then die "namespace still has a route to 1.1.1.1"; fi
  echo "netns-exec: verified isolated namespace (loopback only, no IPv4 or IPv6 routes)"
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
