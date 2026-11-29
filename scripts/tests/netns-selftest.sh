#!/usr/bin/env bash
# Self-test for the namespace verifier in scripts/netns-exec.sh using stub `ip`
# commands. It runs `--inner` directly, so it needs no namespace or privileges.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
netns="$here/../netns-exec.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/netns-selftest.XXXXXX")"
trap 'rm -rf "$work"' EXIT
fails=0

# mkip NAME LINK_OUT LINK_RC R4_OUT R4_RC R6_OUT R6_RC GET_RC
mkip() {
  mkdir -p "$work/$1"
  cat >"$work/$1/ip" <<STUB
#!/usr/bin/env bash
case "\$*" in
  "link set lo up") exit 0 ;;
  "-o link show") printf '%b' '$2'; exit $3 ;;
  "-4 route show table all type unicast") printf '%b' '$4'; exit $5 ;;
  "-6 route show table all type unicast") printf '%b' '$6'; exit $7 ;;
  "route get 1.1.1.1") exit $8 ;;
esac
exit 99
STUB
  chmod +x "$work/$1/ip"
}

lo='1: lo: <LOOPBACK,UP> mtu 65536 qdisc noqueue state UNKNOWN\n'
eth='2: eth0@if7: <BROADCAST,UP> mtu 1500 qdisc noqueue state UP\n'
mkip good      "$lo"       0 ''                 0 ''             0 2
mkip link_fail ''          1 ''                 0 ''             0 2
mkip link_none ''          0 ''                 0 ''             0 2
mkip extra_if  "$lo$eth"   0 ''                 0 ''             0 2
mkip route4    "$lo"       0 'default via 10.0.0.1 dev eth0\n' 0 '' 0 2
mkip route4_rc "$lo"       0 ''                 1 ''             0 2
mkip route6    "$lo"       0 ''                 0 'default via fe80::1 dev eth0\n' 0 2
mkip route6_rc "$lo"       0 ''                 0 ''             1 2
mkip get_ok    "$lo"       0 ''                 0 ''             0 0

expect() { # name want_rc
  local name="$1" want="$2" out rc
  out="$(PATH="$work/$name:$PATH" "$netns" --inner true 2>&1)"; rc=$?
  if [[ $rc -ne $want ]]; then echo "FAIL $name: rc=$rc want=$want"; printf '%s\n' "$out" | sed 's/^/  | /'; fails=$((fails+1))
  else echo "ok   $name (rc=$rc)"; fi
}
expect good 0
for n in link_fail link_none extra_if route4 route4_rc route6 route6_rc get_ok; do expect "$n" 1; done

# No `ip` at all must fail closed.
mkdir -p "$work/noip"
for t in bash env awk sed tr; do ln -s "$(command -v "$t")" "$work/noip/$t"; done
out="$(PATH="$work/noip" "$work/noip/bash" "$netns" --inner true 2>&1)"; rc=$?
if [[ $rc -ne 0 && "$out" == *"ip (iproute2) is required"* ]]; then echo "ok   missing ip (rc=$rc)"; else echo "FAIL missing ip rc=$rc: $out"; fails=$((fails+1)); fi

[[ $fails -eq 0 ]] || { echo "$fails failure(s)"; exit 1; }
echo "all netns self-tests passed"
