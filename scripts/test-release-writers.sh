#!/usr/bin/env bash
# Fixture tests for the production-transition scripts (preflight, resolve, stage,
# promote, crates index check) against a stateful stub `gh`/`curl`. No network, no
# credentials, no GitHub writes: every "write" lands in a temp directory.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
manifest="$here/../.github/release/manifest.production.txt"
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT
command -v jq >/dev/null && command -v sha256sum >/dev/null || { echo 'skip: needs jq and sha256sum'; exit 0; }
total=0 bad=0
repo=o/r tag=v9.8.7 ver=9.8.7 rid=4242
ssha=0123456789abcdef0123456789abcdef01234567
hsha=fedcba9876543210fedcba9876543210fedcba98

mkdir "$work/bin"
cat >"$work/bin/gh" <<'GH'
#!/usr/bin/env bash
# Stateful stub. State dir: $S. Logs every call; writes are the lines with
# "release upload", "-X DELETE" or "-X PATCH".
S=$STUB_STATE
echo "$*" >>"$S/calls.log"
if [[ $1 == release && $2 == upload ]]; then
  f=$4; n=$(basename "$f"); c=$(cat "$S/uploads" 2>/dev/null || echo 0); c=$((c+1)); echo "$c" >"$S/uploads"
  [[ ${STUB_UPLOAD_FAIL_AT:-0} != "$c" ]] || exit 1
  d=$(sha256sum "$f"); d=${d%% *}; [[ ${STUB_BAD_DIGEST:-} != "$n" ]] || d=$(printf '%064d' 7)
  jq -c --arg n "$n" --arg d "sha256:$d" --argjson sz "$(stat -c %s "$f")" --argjson id "$((9000+c))" \
    '. + [{id: $id, name: $n, size: $sz, digest: $d, state: "uploaded"}]' "$S/assets.json" >"$S/a.tmp" && mv "$S/a.tmp" "$S/assets.json"
  exit 0
fi
[[ $1 == api ]] || exit 2
shift; method=GET slurp=0 path=''
while (($#)); do
  case $1 in -X) method=$2; shift 2 ;; -F|-f) shift 2 ;; --slurp) slurp=1; shift ;; --paginate) shift ;; -*) shift ;; *) path=$1; shift ;; esac
done
emit() { if ((slurp)); then jq -c '[.]' <<<"$1"; else printf '%s\n' "$1"; fi; }
case "$method $path" in
  "GET repos/o/r/releases?per_page=100") emit "$(jq -c '[.]' "$S/release.json")" ;;
  "GET repos/o/r/releases/4242") cat "$S/release.json" ;;
  "PATCH repos/o/r/releases/4242") if [[ -z ${STUB_PATCH_NOOP:-} ]]; then jq -c '.draft = false' "$S/release.json" >"$S/r.tmp" && mv "$S/r.tmp" "$S/release.json"; fi ;;
  "GET repos/o/r/releases/4242/assets?per_page=100") emit "$(cat "$S/assets.json")" ;;
  "DELETE repos/o/r/releases/assets/"*) id=${path##*/}; jq -c --argjson id "$id" 'map(select(.id != $id))' "$S/assets.json" >"$S/a.tmp" && mv "$S/a.tmp" "$S/assets.json" ;;
  "GET repos/o/r/git/ref/tags/"*) cat "$S/tag.json" ;;
  GET\ *) f="$S/api/$(tr '/?' '__' <<<"$path").json"; [[ -f $f ]] && cat "$f" || exit 1 ;;
  *) exit 1 ;;
esac
GH
chmod +x "$work/bin/gh"
export PATH="$work/bin:$PATH"

check() { # NAME WANT(OK|substring) STATUS OUTPUT
  total=$((total+1))
  if [[ $2 == OK ]]; then
    [[ $3 == 0 ]] && { echo "ok: $1"; return; }
  else
    [[ $3 != 0 && $4 == *"$2"* ]] && { echo "ok: $1"; return; }
  fi
  echo "FAILED: $1 (status $3, wanted '$2'): $4" >&2; bad=$((bad+1))
}
writes() { grep -cE 'release upload|-X DELETE|-X PATCH' "$S/calls.log" 2>/dev/null || true; }

# ---- fixture world ----------------------------------------------------------
new_world() {
  S="$work/state"; rm -rf "$S" "$work/assets" "$work/o"; mkdir -p "$S/api" "$work/assets" "$work/o"
  export STUB_STATE=$S; : >"$S/calls.log"
  unset STUB_UPLOAD_FAIL_AT STUB_BAD_DIGEST STUB_PATCH_NOOP
  jq -n --argjson id "$rid" --arg t "$tag" '{id: $id, tag_name: $t, draft: true}' >"$S/release.json"
  jq -n --arg s "$ssha" --arg t "$tag" '{ref: ("refs/tags/" + $t), object: {type: "commit", sha: $s}}' >"$S/tag.json"
  echo '[]' >"$S/assets.json"
  local assets='[]' job name
  while IFS=' ' read -r job name; do
    [[ -z $job || $job == \#* ]] && continue
    name=${name//@VERSION@/$ver}; mkdir -p "$work/assets/$job"
    printf 'bytes of %s\n' "$name" >"$work/assets/$job/$name"
    assets=$(jq -c --arg j "$job" --arg n "$name" --argjson sz "$(stat -c %s "$work/assets/$job/$name")" --arg h "$(sha256sum "$work/assets/$job/$name" | cut -d' ' -f1)" \
      '. + [{job: $j, name: $n, size: $sz, sha256: $h}]' <<<"$assets")
  done <"$manifest"
  arts=$(jq -cn '{"build-linux-x86_64": {id: 11, digest: ("a" * 64)}, "build-linux-aarch64": {id: 12, digest: ("b" * 64)}, "build-macos-aarch64": {id: 13, digest: ("c" * 64)}, "build-windows-x86_64": {id: 14, digest: ("d" * 64)}}')
  jq -n --argjson a "$assets" --argjson arts "$arts" --arg t "$tag" --arg v "$ver" --arg s "$ssha" --arg h "$hsha" \
    '{pass: true, reason: "", mode: "production", version: $v, tag: $t, source_sha: $s, helper_sha: $h, run_id: "77", run_attempt: "1", launch_smoke_failures: [], artifacts: $arts, assets: $a}' >"$work/gate.json"
  jq -n --arg r "$repo" --arg t "$tag" --arg v "$ver" --argjson id "$rid" --arg s "$ssha" --arg h "$hsha" \
    '{repo: $r, tag: $t, version: $v, release_id: $id, source_sha: $s, helper_sha: $h}' >"$work/cand.json"
  rm -f "$work/stage.json" "$work/promote.json"
}
digests() { jq -c '.artifacts | map_values(.digest)' "$work/gate.json"; }
approval() { # ACTION CHANGES_JSON [jq override]
  jq -n --arg a "$1" --argjson id "$rid" --arg t "$tag" --arg s "$ssha" --arg h "$hsha" --argjson d "$(digests)" --argjson c "$2" \
    '{action: $a, release_id: $id, tag: $t, source_sha: $s, helper_sha: $h, artifact_digests: $d, changes: $c}' | jq -c "${3:-.}" >"$work/approval.json"
}
all_adds() { jq -c '[.assets[].name] | sort | {add: ., replace: []}' "$work/gate.json"; }
enable() { export RELEASE_WRITERS_ENABLED=true GITHUB_REF=refs/heads/main GITHUB_EVENT_NAME=workflow_dispatch GITHUB_REPOSITORY=$repo; }
disable() { unset RELEASE_WRITERS_ENABLED GITHUB_REF GITHUB_EVENT_NAME GITHUB_REPOSITORY; }
stage() { "$here/release-stage.sh" --candidate "$work/cand.json" --gate "$work/gate.json" --assets "$work/assets" --manifest "$manifest" --out "$work/stage.json" "$@" 2>&1; }
promote() { "$here/release-promote.sh" --candidate "$work/cand.json" --gate "$work/gate.json" --stage "$work/stage.json" --out "$work/promote.json" "$@" 2>&1; }
run() { local out status=0; out=$("$@") || status=$?; R_OUT=$out R_STATUS=$status; }

# ---- stage ------------------------------------------------------------------
disable; new_world
run stage; check "stage: plan only by default" OK "$R_STATUS" "$R_OUT"
check "stage: plan writes nothing" OK "$([[ $(writes) == 0 ]] && echo 0 || echo 1)" "writes=$(writes)"
run stage --apply; check "stage: --apply without the enable variable refuses" "writers are disabled" "$R_STATUS" "$R_OUT"
enable; run stage --apply; check "stage: --apply without approval refuses" "approval record is required" "$R_STATUS" "$R_OUT"
approval stage "$(all_adds)" '.release_id = 1'
run stage --apply --approval "$work/approval.json"; check "stage: approval for another release id refuses" "different release id" "$R_STATUS" "$R_OUT"
approval stage "$(all_adds)" '.artifact_digests["build-macos-aarch64"] = ("0" * 64)'
run stage --apply --approval "$work/approval.json"; check "stage: approval with a different artifact digest refuses" "artifact digests differ" "$R_STATUS" "$R_OUT"
approval stage '{"add": [], "replace": []}'
run stage --apply --approval "$work/approval.json"; check "stage: approval with different changes refuses" "changes differ" "$R_STATUS" "$R_OUT"
check "stage: refused applies wrote nothing" OK "$([[ $(writes) == 0 ]] && echo 0 || echo 1)" "writes=$(writes)"
GITHUB_REF=refs/heads/evil run stage --apply --approval "$work/approval.json"; check "stage: untrusted ref refuses" "only from refs/heads/main" "$R_STATUS" "$R_OUT"
GITHUB_EVENT_NAME=push run stage --apply --approval "$work/approval.json"; check "stage: non-dispatch event refuses" "only from workflow_dispatch" "$R_STATUS" "$R_OUT"

approval stage "$(all_adds)"
run stage --apply --approval "$work/approval.json"; check "stage: fresh upload of all 10" OK "$R_STATUS" "$R_OUT"
check "stage: stage.json has 10 asset IDs" OK "$(jq -e '.assets | length == 10 and all(.[]; .id != "" )' "$work/stage.json" >/dev/null 2>&1 && echo 0 || echo 1)" "$(cat "$work/stage.json" 2>/dev/null)"
check "stage: never used --clobber" OK "$(grep -q -- --clobber "$S/calls.log" && echo 1 || echo 0)" ""
run stage --apply --approval "$work/approval.json"; check "stage: re-run after full stage refuses stale approval (nothing left to add)" "changes differ" "$R_STATUS" "$R_OUT"

# resume after an interrupted upload
new_world; enable; export STUB_UPLOAD_FAIL_AT=4
approval stage "$(all_adds)"
run stage --apply --approval "$work/approval.json"; check "stage: interrupted upload stops" "upload failed" "$R_STATUS" "$R_OUT"
check "stage: no stage.json after interruption" OK "$([[ ! -e $work/stage.json ]] && echo 0 || echo 1)" ""
unset STUB_UPLOAD_FAIL_AT
have=$(jq -c '[.[].name]' "$S/assets.json")
approval stage "$(jq -c --argjson h "$have" '[.assets[].name] - $h | sort | {add: ., replace: []}' "$work/gate.json")"
run stage --apply --approval "$work/approval.json"; check "stage: resume keeps verified assets and uploads the rest" OK "$R_STATUS" "$R_OUT"
check "stage: resume ends with all 10" OK "$(jq -e '.assets | length == 10' "$work/stage.json" >/dev/null 2>&1 && echo 0 || echo 1)" ""

# digest checks
new_world; enable; export STUB_BAD_DIGEST="rustywx-$ver-aarch64.AppImage.zsync"
approval stage "$(all_adds)"
run stage --apply --approval "$work/approval.json"; check "stage: uploaded digest mismatch stops" "does not match the gate record" "$R_STATUS" "$R_OUT"
check "stage: digest mismatch leaves no stage.json" OK "$([[ ! -e $work/stage.json ]] && echo 0 || echo 1)" ""
new_world; enable
printf 'tampered\n' >>"$work/assets/build-macos-aarch64/rustywx-$ver-aarch64-apple-darwin.tar.gz"
run stage; check "stage: local file differs from gate record" "differs from the gate record" "$R_STATUS" "$R_OUT"
new_world; rm "$work/assets/build-windows-x86_64/rustywx-$ver-x86_64-pc-windows-msvc.zip"
run stage; check "stage: missing gated file" "gated file is missing" "$R_STATUS" "$R_OUT"

# draft assets: stale/mismatched replaced; unknown asset blocks
new_world; enable
jq -c --arg n "rustywx-$ver-x86_64.AppImage" '. + [{id: 5001, name: $n, size: 3, digest: ("sha256:" + ("9" * 64)), state: "uploaded"}]' "$S/assets.json" >"$S/a.tmp" && mv "$S/a.tmp" "$S/assets.json"
approval stage "$(jq -c --arg n "rustywx-$ver-x86_64.AppImage" '[.assets[].name | select(. != $n)] | sort | {add: ., replace: [$n]}' "$work/gate.json")"
run stage --apply --approval "$work/approval.json"; check "stage: mismatched draft asset is deleted by ID and re-uploaded" OK "$R_STATUS" "$R_OUT"
check "stage: only the stale asset ID was deleted" OK "$([[ $(grep -c -- '-X DELETE' "$S/calls.log") == 1 ]] && grep -q 'assets/5001' "$S/calls.log" && echo 0 || echo 1)" ""
new_world; enable
jq -c '. + [{id: 5002, name: "surprise.bin", size: 1, digest: "sha256:x", state: "uploaded"}]' "$S/assets.json" >"$S/a.tmp" && mv "$S/a.tmp" "$S/assets.json"
approval stage "$(all_adds)"
run stage --apply --approval "$work/approval.json"; check "stage: unknown draft asset stops with no write" "outside the manifest" "$R_STATUS" "$R_OUT"
check "stage: unknown asset caused zero writes" OK "$([[ $(writes) == 0 ]] && echo 0 || echo 1)" ""

# release / tag binding
new_world; enable; jq -c '.draft = false' "$S/release.json" >"$S/r.tmp" && mv "$S/r.tmp" "$S/release.json"
run stage; check "stage: public release refuses" "draft state is not true" "$R_STATUS" "$R_OUT"
new_world; jq -c '.object.sha = ("1" * 40)' "$S/tag.json" >"$S/t.tmp" && mv "$S/t.tmp" "$S/tag.json"
run stage; check "stage: moved tag refuses" "no longer resolves" "$R_STATUS" "$R_OUT"
new_world; jq -c '.object.type = "tag"' "$S/tag.json" >"$S/t.tmp" && mv "$S/t.tmp" "$S/tag.json"
run stage; check "stage: annotated tag refuses" "not a lightweight tag" "$R_STATUS" "$R_OUT"

# gate binding
new_world; jq -c '.mode = "rehearsal-signed"' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: rehearsal gate record refuses" "not production mode" "$R_STATUS" "$R_OUT"
new_world; jq -c '.launch_smoke_failures = ["build-macos-aarch64","build-windows-x86_64"]' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: unwaived native launch smoke failure blocks" "unwaived native launch smoke" "$R_STATUS" "$R_OUT"
new_world; jq -c 'del(.launch_smoke_failures)' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: unrecorded launch smoke outcome blocks" "unwaived native launch smoke" "$R_STATUS" "$R_OUT"
new_world; jq -c '.pass = false' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: failed gate refuses" "not a pass" "$R_STATUS" "$R_OUT"
new_world; jq -c '.source_sha = ("2" * 40)' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: gate for another source sha refuses" "different source sha" "$R_STATUS" "$R_OUT"
new_world; jq -c 'del(.artifacts["build-windows-x86_64"])' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: gate missing a build artifact refuses" "exactly the four build jobs" "$R_STATUS" "$R_OUT"
new_world; jq -c '.artifacts["build-windows-x86_64"].digest = "short"' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: gate with a bad artifact digest refuses" "invalid artifact id or digest" "$R_STATUS" "$R_OUT"
new_world; jq -c '.assets += [{job: "build-windows-x86_64", name: "extra.bin", size: 1, sha256: ("0" * 64)}]' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run stage; check "stage: extra gated asset refuses" "not exactly the production manifest" "$R_STATUS" "$R_OUT"

# ---- promote ----------------------------------------------------------------
new_world; enable; approval stage "$(all_adds)"; run stage --apply --approval "$work/approval.json"
ids=$(jq -c '[.assets[].id] | sort' "$work/stage.json")
disable; : >"$S/calls.log"
run promote; check "promote: plan only by default" OK "$R_STATUS" "$R_OUT"
check "promote: plan wrote nothing" OK "$([[ $(writes) == 0 ]] && echo 0 || echo 1)" ""
run promote --apply; check "promote: --apply with writers disabled refuses" "writers are disabled" "$R_STATUS" "$R_OUT"
enable; approval promote "{\"assets\": $ids}" '.release_id = 3'
run promote --apply --approval "$work/approval.json"; check "promote: approval for another release refuses" "different release id" "$R_STATUS" "$R_OUT"
approval promote '{"assets": ["1"]}'
run promote --apply --approval "$work/approval.json"; check "promote: approval for other asset IDs refuses" "changes differ" "$R_STATUS" "$R_OUT"
approval stage "{\"assets\": $ids}"
run promote --apply --approval "$work/approval.json"; check "promote: approval for another action refuses" "not for action promote" "$R_STATUS" "$R_OUT"
check "promote: refused applies wrote nothing" OK "$([[ $(writes) == 0 ]] && echo 0 || echo 1)" ""

cp "$S/assets.json" "$work/assets.good"
jq -c '(.[0].digest) = ("sha256:" + ("8" * 64))' "$work/assets.good" >"$S/assets.json"
approval promote "{\"assets\": $ids}"
run promote --apply --approval "$work/approval.json"; check "promote: swapped asset digest refuses" "differ from stage.json" "$R_STATUS" "$R_OUT"
jq -c '. + [{id: 1, name: "extra", size: 1, digest: "sha256:x", state: "uploaded"}]' "$work/assets.good" >"$S/assets.json"
run promote --apply --approval "$work/approval.json"; check "promote: extra draft asset refuses" "differ from stage.json" "$R_STATUS" "$R_OUT"
jq -c '.[1:]' "$work/assets.good" >"$S/assets.json"
run promote --apply --approval "$work/approval.json"; check "promote: missing draft asset refuses" "differ from stage.json" "$R_STATUS" "$R_OUT"
jq -c '(.[0].state) = "starter"' "$work/assets.good" >"$S/assets.json"
run promote --apply --approval "$work/approval.json"; check "promote: stale (not uploaded) asset refuses" "differ from stage.json" "$R_STATUS" "$R_OUT"
check "promote: all refusals wrote nothing" OK "$([[ $(writes) == 0 ]] && echo 0 || echo 1)" ""

cp "$work/assets.good" "$S/assets.json"; export STUB_PATCH_NOOP=1
run promote --apply --approval "$work/approval.json"; check "promote: read-back still draft fails" "draft state is not false" "$R_STATUS" "$R_OUT"
unset STUB_PATCH_NOOP
run promote --apply --approval "$work/approval.json"; check "promote: publishes the verified draft" OK "$R_STATUS" "$R_OUT"
check "promote: release is now public" OK "$(jq -e '.draft == false' "$S/release.json" >/dev/null && echo 0 || echo 1)" ""
before=$(writes)
run promote --apply --approval "$work/approval.json"; check "promote: re-run on a promoted release is a no-op" OK "$R_STATUS" "$R_OUT"
check "promote: re-run wrote nothing" OK "$([[ $(writes) == "$before" ]] && echo 0 || echo 1)" ""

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
  jq -n '{name: "APPIMAGE_GPG_FPR", value: ("A" * 40)}' >"$S/api/repos_o_r_actions_variables_APPIMAGE_GPG_FPR.json"
  jq -n '{name: "CRATES_PUBLISH_ENABLED", value: "false"}' >"$S/api/repos_o_r_actions_variables_CRATES_PUBLISH_ENABLED.json"
  jq -n '{name: "RELEASE_WRITERS_ENABLED", value: "false"}' >"$S/api/repos_o_r_actions_variables_RELEASE_WRITERS_ENABLED.json"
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
pf_world; rm "$S/api/repos_o_r_actions_variables_APPIMAGE_GPG_FPR.json"; run pf; check "preflight: missing fingerprint variable fails" "variable APPIMAGE_GPG_FPR" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.value = "maybe"' "$S/api/repos_o_r_actions_variables_CRATES_PUBLISH_ENABLED.json" >"$S/x" && mv "$S/x" "$S/api/repos_o_r_actions_variables_CRATES_PUBLISH_ENABLED.json"
run pf; check "preflight: non-boolean crates variable fails" "variable CRATES_PUBLISH_ENABLED" "$R_STATUS" "$R_OUT"
pf_world; jq -c '.launch_smoke_failures = ["build-windows-x86_64"]' "$work/gate.json" >"$work/g.tmp" && mv "$work/g.tmp" "$work/gate.json"
run pf --gate "$work/gate.json"; check "preflight: unwaived launch smoke failure blocks" "unwaived native launch smoke" "$R_STATUS" "$R_OUT"
check "preflight: block recorded in pf.json" OK "$(jq -e '.pass == false' "$work/pf.json" >/dev/null && echo 0 || echo 1)" ""
if [[ -r $here/../../plans/wx41-hosted-gate.json ]]; then
  run pf --gate "$here/../../plans/wx41-hosted-gate.json"; check "preflight: real hosted rehearsal record (macOS/Windows launch fail) blocks" "unwaived native launch smoke" "$R_STATUS" "$R_OUT"
fi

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
run idx 200 "not json"; check "crates: parse error fails" "cannot parse" "$R_STATUS" "$R_OUT"
STUB_CURL_FAIL=1 run idx 200 ""; check "crates: network error fails" "network error" "$R_STATUS" "$R_OUT"
run idx 200 "$(line 0.10.2)" --expect-present; check "crates: --expect-present fails when absent" "not in the index" "$R_STATUS" "$R_OUT"
run idx 200 "$(line 0.11.1)" --expect-present; check "crates: --expect-present passes when present" OK "$R_STATUS" "$R_OUT"

echo "$total checks, $bad failed"
[[ $bad == 0 ]]
