#!/usr/bin/env bash
# Fixture tests for the read-only release scripts (preflight, resolve, crates
# index check) against a stub `gh`/`curl`. No network, no credentials. The stub
# fails the test on any non-GET request.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT
command -v jq >/dev/null && command -v sha256sum >/dev/null || { echo 'skip: needs jq and sha256sum'; exit 0; }
total=0 bad=0
repo=o/r tag=v9.8.7 ver=9.8.7 rid=4242
ssha=0123456789abcdef0123456789abcdef01234567

mkdir "$work/bin"
cat >"$work/bin/gh" <<'GH'
#!/usr/bin/env bash
# Read-only stub. State dir: $STUB_STATE. Logs every call. Any request other than
# a GET is logged as a violation and refused.
S=$STUB_STATE
echo "$*" >>"$S/calls.log"
[[ $1 == api ]] || { echo "non-api gh call: $*" >>"$STUB_VIOLATIONS"; exit 2; }
shift; method=GET slurp=0 path=''
while (($#)); do
  case $1 in -X) method=$2; shift 2 ;; -F|-f) echo "field flag: $1" >>"$STUB_VIOLATIONS"; shift 2 ;; --slurp) slurp=1; shift ;; --paginate) shift ;; -*) shift ;; *) path=$1; shift ;; esac
done
[[ $method == GET ]] || { echo "$method $path" >>"$STUB_VIOLATIONS"; exit 1; }
emit() { if ((slurp)); then jq -c '[.]' <<<"$1"; else printf '%s\n' "$1"; fi; }
case "$path" in
  "repos/o/r/releases?per_page=100") emit "$(jq -c '[.]' "$S/release.json")" ;;
  "repos/o/r/git/ref/tags/"*) cat "$S/tag.json" ;;
  *) f="$S/api/$(tr '/?' '__' <<<"$path").json"; [[ -f $f ]] && cat "$f" || exit 1 ;;
esac
GH
chmod +x "$work/bin/gh"
export PATH="$work/bin:$PATH" STUB_VIOLATIONS="$work/violations.log"; : >"$STUB_VIOLATIONS"

check() { # NAME WANT(OK|substring) STATUS OUTPUT
  total=$((total+1))
  if [[ $2 == OK ]]; then
    [[ $3 == 0 ]] && { echo "ok: $1"; return; }
  else
    [[ $3 != 0 && $4 == *"$2"* ]] && { echo "ok: $1"; return; }
  fi
  echo "FAILED: $1 (status $3, wanted '$2'): $4" >&2; bad=$((bad+1))
}

# ---- fixture world ----------------------------------------------------------
new_world() {
  S="$work/state"; rm -rf "$S" "$work/o"; mkdir -p "$S/api" "$work/o"
  export STUB_STATE=$S; : >"$S/calls.log"
  jq -n --argjson id "$rid" --arg t "$tag" '{id: $id, tag_name: $t, draft: true}' >"$S/release.json"
  jq -n --arg s "$ssha" --arg t "$tag" '{ref: ("refs/tags/" + $t), object: {type: "commit", sha: $s}}' >"$S/tag.json"
  jq -n '{pass: true, launch_smoke_failures: []}' >"$work/gate.json"
}
run() { local out status=0; out=$("$@") || status=$?; R_OUT=$out R_STATUS=$status; }

# ---- resolve ----------------------------------------------------------------
mkgit() { # $1 = dir, $2 = version
  mkdir -p "$1/app"; printf '[package]\nname = "rustywx"\nversion = "%s"\n' "$2" >"$1/app/Cargo.toml"
  printf '{"app": "%s"}\n' "$2" >"$1/.release-please-manifest.json"
  git -C "$1" init -q && git -C "$1" add -A && git -C "$1" -c user.email=t@t -c user.name=t commit -qm x || return 1
}
resolve() { "$here/release-resolve.sh" --repo "$repo" --tag "$tag" --release-id "$rid" --source-sha "$rsha" --helper-sha "$rsha" --source-dir "$work/o/src" --helper-dir "$work/o/src" --out "$work/o/cand.json" "$@" 2>&1; }
new_world; mkgit "$work/o/src" "$ver"; rsha=$(git -C "$work/o/src" rev-parse HEAD)
jq -c --arg s "$rsha" '.object.sha = $s' "$S/tag.json" >"$S/t.tmp" && mv "$S/t.tmp" "$S/tag.json"
run resolve; check "resolve: exactly one draft, lightweight tag, versions match" OK "$R_STATUS" "$R_OUT"
check "resolve: candidate binds identity" OK "$(jq -e --arg s "$rsha" --argjson id "$rid" '.release_id == $id and .source_sha == $s and .helper_sha == $s and .tag == "v9.8.7"' "$work/o/cand.json" >/dev/null && echo 0 || echo 1)" ""
rm -f "$work/o/cand.json"
jq -c '.draft = false' "$S/release.json" >"$S/r.tmp" && mv "$S/r.tmp" "$S/release.json"
run resolve; check "resolve: public release refuses" "not a draft" "$R_STATUS" "$R_OUT"
check "resolve: refusal leaves no candidate" OK "$([[ ! -e $work/o/cand.json ]] && echo 0 || echo 1)" ""
jq -c '.draft = true | .id = 1' "$S/release.json" >"$S/r.tmp" && mv "$S/r.tmp" "$S/release.json"
run resolve; check "resolve: different release id refuses" "is not $rid" "$R_STATUS" "$R_OUT"
jq -c --argjson id "$rid" '.id = $id' "$S/release.json" >"$S/r.tmp" && mv "$S/r.tmp" "$S/release.json"
jq -c '.object.sha = ("3" * 40)' "$S/tag.json" >"$S/t.tmp" && mv "$S/t.tmp" "$S/tag.json"
run resolve; check "resolve: tag at another commit refuses" "does not resolve" "$R_STATUS" "$R_OUT"
jq -c --arg s "$rsha" '.object.sha = $s' "$S/tag.json" >"$S/t.tmp" && mv "$S/t.tmp" "$S/tag.json"
printf '[]\n' >"$S/dummy"; mv "$S/release.json" "$S/release.keep"; jq -c '[.]' "$S/release.keep" >/dev/null
jq -c '.tag_name = "v0.0.1"' "$S/release.keep" >"$S/release.json"
run resolve; check "resolve: no release for the tag refuses" "found 0" "$R_STATUS" "$R_OUT"
mv "$S/release.keep" "$S/release.json"
rm -rf "$work/o/src"; mkgit "$work/o/src" "9.8.6"; rsha=$(git -C "$work/o/src" rev-parse HEAD)
jq -c --arg s "$rsha" '.object.sha = $s' "$S/tag.json" >"$S/t.tmp" && mv "$S/t.tmp" "$S/tag.json"
run resolve; check "resolve: source version differs from tag" "not $ver" "$R_STATUS" "$R_OUT"
shortsha() { "$here/release-resolve.sh" --repo "$repo" --tag "$tag" --release-id "$rid" --source-sha abc --helper-sha "$rsha" --source-dir "$work/o/src" --helper-dir "$work/o/src" --out "$work/o/c.json" 2>&1; }
run shortsha
check "resolve: short sha refuses" "40 lowercase hex" "$R_STATUS" "$R_OUT"

# ---- preflight --------------------------------------------------------------
pf_world() {
  new_world; local e
  for e in release-signing release-publish crates-publish; do
    jq -n --arg n "$e" '{name: $n, protection_rules: [{type: "required_reviewers", reviewers: [{type: "User"}]}], deployment_branch_policy: {protected_branches: false, custom_branch_policies: true}}' >"$S/api/repos_o_r_environments_$e.json"
    jq -n '{total_count: 1, branch_policies: [{name: "main", type: "branch"}]}' >"$S/api/repos_o_r_environments_$e""_deployment-branch-policies.json"
  done
  jq -n '{name: "APPIMAGE_GPG_FINGERPRINT", value: ("A" * 40)}' >"$S/api/repos_o_r_actions_variables_APPIMAGE_GPG_FINGERPRINT.json"
}
pf() { "$here/release-preflight.sh" --repo "$repo" --out "$work/pf.json" "$@" 2>&1; }
pf_world; run pf --gate "$work/gate.json"; check "preflight: correct live settings pass" OK "$R_STATUS" "$R_OUT"
pf_world; rm "$S/api/repos_o_r_environments_release-publish.json"; run pf; check "preflight: missing environment fails" "environment release-publish" "$R_STATUS" "$R_OUT"
check "preflight: failure still writes pf.json with pass=false" OK "$(jq -e '.pass == false' "$work/pf.json" >/dev/null && echo 0 || echo 1)" ""
pf_world; jq -c '.protection_rules = []' "$S/api/repos_o_r_environments_crates-publish.json" >"$S/x" && mv "$S/x" "$S/api/repos_o_r_environments_crates-publish.json"
run pf; check "preflight: no required reviewer fails" "no required reviewer" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.branch_policies += [{name: "dev", type: "branch"}]' "$S/api/repos_o_r_environments_release-signing_deployment-branch-policies.json" >"$S/x" && mv "$S/x" "$S/api/repos_o_r_environments_release-signing_deployment-branch-policies.json"
run pf; check "preflight: extra branch allowed fails" "not exactly main" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.deployment_branch_policy = null' "$S/api/repos_o_r_environments_release-publish.json" >"$S/x" && mv "$S/x" "$S/api/repos_o_r_environments_release-publish.json"
run pf; check "preflight: no branch policy fails" "not a custom branch policy" "$R_STATUS" "$R_OUT"
pf_world; rm "$S/api/repos_o_r_environments_release-signing_deployment-branch-policies.json"; run pf; check "preflight: unreadable branch policies fail closed" "unreadable" "$R_STATUS" "$R_OUT"
pf_world; rm "$S/api/repos_o_r_actions_variables_APPIMAGE_GPG_FINGERPRINT.json"; run pf; check "preflight: missing fingerprint variable fails" "variable APPIMAGE_GPG_FINGERPRINT" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.value = "short"' "$S/api/repos_o_r_actions_variables_APPIMAGE_GPG_FINGERPRINT.json" >"$S/x" && mv "$S/x" "$S/api/repos_o_r_actions_variables_APPIMAGE_GPG_FINGERPRINT.json"
run pf; check "preflight: malformed fingerprint fails" "variable APPIMAGE_GPG_FINGERPRINT" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.name = "other"' "$S/api/repos_o_r_environments_release-signing.json" >"$S/x" && mv "$S/x" "$S/api/repos_o_r_environments_release-signing.json"
run pf; check "preflight: environment answering with another name fails" "environment release-signing" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.launch_smoke_failures = ["build-windows-x86_64"]' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run pf --gate "$work/gate.json"; check "preflight: native launch smoke failure blocks" "native launch smoke" "$R_STATUS" "$R_OUT"
check "preflight: block recorded in pf.json" OK "$(jq -e '.pass == false' "$work/pf.json" >/dev/null && echo 0 || echo 1)" ""
# ---- crates index -----------------------------------------------------------
cat >"$work/bin/curl" <<'CURL'
#!/usr/bin/env bash
# stub: writes $STUB_CURL_BODY to the -o file and prints $STUB_CURL_CODE; STUB_CURL_FAIL=1 simulates a network error
[[ -z ${STUB_CURL_FAIL:-} ]] || exit 6
while (($#)); do case $1 in -o) printf '%s' "$STUB_CURL_BODY" >"$2"; shift 2 ;; *) shift ;; esac; done
printf '%s' "$STUB_CURL_CODE"
CURL
chmod +x "$work/bin/curl"
idx() { STUB_CURL_CODE=$1 STUB_CURL_BODY=$2 "$here/crates-index-check.sh" --crate rustywx --version 0.11.1 "${@:3}" 2>&1; }
line() { printf '{"name":"rustywx","vers":"%s"}\n' "$1"; }
run idx 200 "$(line 0.10.2)"; check "crates: absent version says publish" OK "$R_STATUS" "$R_OUT"
check "crates: absent version prints publish" OK "$([[ $R_OUT == publish ]] && echo 0 || echo 1)" "$R_OUT"
run idx 200 "$(line 0.10.2; line 0.11.1)"; check "crates: present version says skip" OK "$R_STATUS" "$R_OUT"
check "crates: present version prints skip" OK "$([[ $R_OUT == skip ]] && echo 0 || echo 1)" "$R_OUT"
run idx 404 ""; check "crates: 404 fails (never absent)" "HTTP 404" "$R_STATUS" "$R_OUT"
run idx 503 ""; check "crates: 5xx fails" "HTTP 503" "$R_STATUS" "$R_OUT"
run idx 200 "not json"; check "crates: parse error fails" "unparsable" "$R_STATUS" "$R_OUT"
STUB_CURL_FAIL=1 run idx 200 ""; check "crates: network error fails" "network error" "$R_STATUS" "$R_OUT"
run idx 200 "$(line 0.10.2)" --expect-present; check "crates: --expect-present fails when absent" "not in the index" "$R_STATUS" "$R_OUT"
run idx 200 "$(line 0.11.1)" --expect-present; check "crates: --expect-present passes when present" OK "$R_STATUS" "$R_OUT"

run idx 200 '{"name":"other","vers":"0.11.1"}'; check "crates: index for another crate fails" "another crate" "$R_STATUS" "$R_OUT"
run idx 200 ""; check "crates: empty index fails (never absent)" "empty" "$R_STATUS" "$R_OUT"

# every gh call above was a plain GET
total=$((total+1))
if [[ -s $STUB_VIOLATIONS ]]; then echo "FAILED: non-GET gh call: $(cat "$STUB_VIOLATIONS")" >&2; bad=$((bad+1)); else echo "ok: all gh calls were GET"; fi

echo "$total checks, $bad failed"
[[ $bad == 0 ]]
