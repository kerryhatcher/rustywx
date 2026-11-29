#!/usr/bin/env bash
# Read-only preflight for production writers. Fails closed: a missing or
# unreadable environment, protection rule, branch policy or variable is a
# failure, and so is an unwaived native launch smoke failure in the gate record.
# Writes preflight.json (always) and never writes to GitHub.
#
# Usage: release-preflight.sh --repo OWNER/REPO --out preflight.json [--gate gate.json]
set -uo pipefail
PROG=release-preflight
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 2
# shellcheck source=scripts/release-common.sh
source "$here/release-common.sh"

repo='' out='' gate=''
usage() { echo 'usage: release-preflight.sh --repo OWNER/REPO --out FILE [--gate gate.json]' >&2; exit 2; }
while (($#)); do
  [[ $# -ge 2 ]] || usage
  case "$1" in --repo) repo=$2 ;; --out) out=$2 ;; --gate) gate=$2 ;; *) usage ;; esac
  shift 2
done
[[ -n $repo && -n $out ]] || usage
is_repo "$repo" || die "invalid repository"
need_tools gh jq

checks='[]'
ok() { checks=$(jq -c --arg n "$1" '. + [{check: $n, ok: true}]' <<<"$checks"); echo "ok: $1"; }
bad() { checks=$(jq -c --arg n "$1" --arg r "$2" '. + [{check: $n, ok: false, reason: $r}]' <<<"$checks"); echo "FAILED: $1: $2" >&2; }

# $1 = environment, $2 = reviewers required (true|false)
check_env() {
  local env=$1 need_rev=$2 e pol names n
  if ! e=$(gh api "repos/$repo/environments/$env" 2>/dev/null) || ! jq -e '.name' >/dev/null 2>&1 <<<"$e"; then
    bad "environment $env" "missing or unreadable (a missing environment is created silently and unprotected)"; return
  fi
  if [[ $need_rev == true ]]; then
    n=$(jq '[.protection_rules[]? | select(.type == "required_reviewers") | .reviewers[]?] | length' <<<"$e" 2>/dev/null) || n=0
    if [[ ${n:-0} -ge 1 ]]; then ok "environment $env has a required reviewer"; else bad "environment $env" "no required reviewer"; fi
  fi
  if ! jq -e '.deployment_branch_policy.custom_branch_policies == true and .deployment_branch_policy.protected_branches == false' >/dev/null 2>&1 <<<"$e"; then
    bad "environment $env branch policy" "not a custom branch policy"; return
  fi
  if ! pol=$(gh api "repos/$repo/environments/$env/deployment-branch-policies" 2>/dev/null); then
    bad "environment $env branch policy" "unreadable"; return
  fi
  names=$(jq -r '[.branch_policies[]? | (.type // "branch") + ":" + .name] | sort | join(",")' <<<"$pol" 2>/dev/null) || names='?'
  if [[ $names == branch:main ]]; then ok "environment $env allows only main"; else bad "environment $env branch policy" "allows '${names:-none}', not exactly main"; fi
}

check_env release-signing false
check_env release-publish true
check_env crates-publish true

# $1 = variable name, $2 = jq test on the variable object
check_var() {
  local v
  if ! v=$(gh api "repos/$repo/actions/variables/$1" 2>/dev/null) || ! jq -e '.value | type == "string"' >/dev/null 2>&1 <<<"$v"; then
    bad "variable $1" "missing or unreadable"; return
  fi
  if jq -e "$2" >/dev/null 2>&1 <<<"$v"; then ok "variable $1"; else bad "variable $1" "value not accepted"; fi
}
check_var APPIMAGE_GPG_FPR '.value | test("^[0-9A-F]{40}$")'
check_var CRATES_PUBLISH_ENABLED '.value == "true" or .value == "false"'
check_var RELEASE_WRITERS_ENABLED '.value == "true" or .value == "false"'

if [[ -n $gate ]]; then
  if [[ -r $gate ]] && jq -e '.pass == true and (.launch_smoke_failures // null) == []' "$gate" >/dev/null 2>&1; then
    ok "gate has no unwaived native launch smoke failure"
  else
    bad "gate record" "not a pass, unreadable, or has unwaived native launch smoke failures: $(jq -rc '.launch_smoke_failures // "unrecorded"' "$gate" 2>/dev/null || echo unreadable)"
  fi
fi

pass=$(jq -r 'all(.[]; .ok)' <<<"$checks")
write_atomic "$out" "$(jq -n --arg repo "$repo" --argjson pass "$pass" --argjson checks "$checks" '{repo: $repo, pass: $pass, checks: $checks}')" || die "cannot write $out"
[[ $pass == true ]] || { echo "PREFLIGHT FAILED" >&2; exit 1; }
echo "PREFLIGHT PASSED"
