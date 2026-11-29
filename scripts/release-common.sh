#!/usr/bin/env bash
# Shared helpers for the read-only release preflight, resolve and index-check
# scripts. Source it after setting PROG. It never enables `set -e`: bash
# disables errexit inside `||`/`if`, so every command is tested explicitly and a
# failure calls `die`. Nothing here writes to GitHub or a registry.

die() { echo "$PROG FAILED: $1" >&2; exit 1; }

need_tools() {
  local t
  for t in "$@"; do command -v "$t" >/dev/null || die "required tool is missing: $t"; done
}

is_sha40() { [[ ${1:-} =~ ^[0-9a-f]{40}$ ]]; }
is_tag() { [[ ${1:-} =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; }
is_repo() { [[ ${1:-} =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]]; }
is_id() { [[ ${1:-} =~ ^[1-9][0-9]*$ ]]; }

# Every page of a list endpoint as one JSON array. Any API error fails.
api_list() {
  local out
  out=$(gh api --paginate --slurp "$1") || return 1
  jq -ce 'if type == "array" then (add // []) else error("not a list") end' <<<"$out"
}

# Atomic JSON file write into the local filesystem.
write_atomic() { # $1 = path, $2 = JSON text
  local tmp
  tmp=$(mktemp "$1.XXXXXX") || return 1
  printf '%s\n' "$2" >"$tmp" && mv -f "$tmp" "$1" || { rm -f "$tmp"; return 1; }
}
