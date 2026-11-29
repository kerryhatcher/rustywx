#!/usr/bin/env bash
# Fixture tests for scripts/fetch-artifact.sh with a stub `gh`: the raw ZIP must
# match the upload digest, and belong to this run, name and commit, before a
# single byte is extracted. Every refusal must leave the destination uncreated.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fetch="$here/fetch-artifact.sh"
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cat >"$work/bin/gh" <<'GH'
#!/usr/bin/env bash
# stub: gh api repos/R/actions/artifacts/ID[/zip]
[[ $1 == api ]] || exit 2
if [[ $2 == */zip ]]; then [[ -z ${STUB_ZIP_FAIL:-} ]] || exit 1; cat "$STUB_ZIP"; else [[ -z ${STUB_META_FAIL:-} ]] || exit 1; cat "$STUB_META"; fi
GH
chmod +x "$work/bin/gh"
export PATH="$work/bin:$PATH"
head=0123456789abcdef0123456789abcdef01234567
total=0 bad=0

mkzip() { # $1 = output, then python statements building `zf`
  python3 -I - "$1" "$2" <<'PY'
import sys, zipfile
out, body = sys.argv[1:3]
with zipfile.ZipFile(out, 'w') as zf:
    exec(body)
PY
}
meta() { # $1 = jq filter applied to the good metadata
  jq -n --arg h "$head" '{id: 55, name: "rehearsal-build-x-attempt-1", expired: false, created_at: "2026-11-29T00:00:00Z",
    workflow_run: {id: 77, head_sha: $h}, digest: ""}' | jq -c "$1" >"$work/meta.json"
}
GOOD='zf.writestr("a.txt", "alpha"); zf.writestr("b.bin", "beta")'

# run_case NAME EXPECTED|OK ZIP_BODY META_FILTER [extra fetch args...]
run_case() {
  local name=$1 want=$2 body=$3 filter=$4; shift 4
  local zip="$work/in.zip" sum out status=0 dest="$work/dest"
  rm -rf "$dest" "$work/prov.json" "$zip" "$work/meta.json"
  mkzip "$zip" "$body" || { echo "FAILED: $name fixture ZIP" >&2; bad=$((bad+1)); total=$((total+1)); return; }
  sum=$(sha256sum "$zip") || { echo "FAILED: $name fixture hash" >&2; bad=$((bad+1)); total=$((total+1)); return; }; sum=${sum%% *}
  meta "${filter//@SUM@/$sum}" || { echo "FAILED: $name fixture metadata" >&2; bad=$((bad+1)); total=$((total+1)); return; }
  out=$(STUB_ZIP=$zip STUB_META=$work/meta.json "$fetch" --repo o/r --run-id 77 --id 55 --name rehearsal-build-x-attempt-1 \
    --digest "$sum" --head-sha "$head" --dest "$dest" --provenance "$work/prov.json" "$@" 2>&1) || status=$?
  total=$((total+1))
  if [[ $want == OK ]]; then
    if [[ $status == 0 && $(cat "$dest/a.txt") == alpha && $(cat "$dest/b.bin") == beta ]] \
       && jq -e --arg s "$sum" '.zip_sha256 == $s and .id == "55" and .run_id == "77" and .zip_size > 0' "$work/prov.json" >/dev/null; then
      echo "ok: $name"; else echo "FAILED: $name (status $status): $out" >&2; bad=$((bad+1)); fi
  else
    if [[ $status == 1 && $out == *"$want"* && ! -e $dest && ! -e $work/prov.json ]]; then echo "ok: $name"
    else echo "FAILED: $name (status $status, dest $([[ -e $dest ]] && echo present || echo absent), wanted '$want'): $out" >&2; bad=$((bad+1)); fi
  fi
}

run_case good OK "$GOOD" '.'
run_case good-with-matching-service-digest OK "$GOOD" '.digest = "sha256:@SUM@"'
run_case service-digest-differs "service digest differs" "$GOOD" '.digest = "sha256:'"$(printf '%064d' 1)"'"'
run_case wrong-run "different run" "$GOOD" '.workflow_run.id = 78'
run_case wrong-name "is not named" "$GOOD" '.name = "other"'
run_case wrong-commit "different commit" "$GOOD" '.workflow_run.head_sha = "'"$(printf '%040d' 1)"'"'
run_case expired "has expired" "$GOOD" '.expired = true'
run_case wrong-id "does not match" "$GOOD" '.id = 56'
# The digest handed over differs from the bytes served: refuse before extracting.
run_case digest-mismatch "does not match upload digest" "$GOOD" '.' --digest "$(printf '%064d' 3)"
run_case prefixed-digest "bare lowercase sha256" "$GOOD" '.' --digest "sha256:$(printf '%064d' 3)"
run_case uppercase-digest "bare lowercase sha256" "$GOOD" '.' --digest "$(printf 'A%063d' 3)"
run_case traversal "unsafe or unreadable" 'zf.writestr("../evil", "x")' '.'
run_case absolute-member "unsafe or unreadable" 'zf.writestr("/tmp/evil", "x")' '.'
run_case nested-member "unsafe or unreadable" 'zf.writestr("d/x", "x")' '.'
run_case directory-member "unsafe or unreadable" 'zf.writestr("d/", "")' '.'
run_case symlink-member "unsafe or unreadable" 'i = zipfile.ZipInfo("link"); i.external_attr = 0o120777 << 16; zf.writestr(i, "/etc/passwd")' '.'
run_case duplicate-member "unsafe or unreadable" 'import warnings; warnings.simplefilter("ignore"); zf.writestr("a", "1"); zf.writestr("a", "2")' '.'
run_case empty-zip "unsafe or unreadable" 'pass' '.'
# A provenance write failure must remove the extracted destination.
total=$((total+1)); rm -rf "$work/dest"
mkzip "$work/in.zip" "$GOOD" || exit 2
sum=$(sha256sum "$work/in.zip") || exit 2; sum=${sum%% *}
meta . || exit 2
out=$(STUB_ZIP="$work/in.zip" STUB_META="$work/meta.json" "$fetch" --repo o/r --run-id 77 --id 55 --name rehearsal-build-x-attempt-1 --digest "$sum" --head-sha "$head" --dest "$work/dest" --provenance "$work/missing/prov.json" 2>&1) && status=0 || status=$?
if [[ $status == 1 && $out == *"cannot write provenance"* && ! -e $work/dest ]]; then echo 'ok: provenance-failure'; else echo "FAILED: provenance-failure: $out" >&2; bad=$((bad+1)); fi
# gh failures are refusals, not "absent".
total=$((total+1)); rm -rf "$work/dest"
mkzip "$work/in.zip" "$GOOD"; sum=$(sha256sum "$work/in.zip"); sum=${sum%% *}; meta .
out=$(STUB_META_FAIL=1 STUB_ZIP="$work/in.zip" STUB_META="$work/meta.json" "$fetch" --repo o/r --run-id 77 --id 55 --name rehearsal-build-x-attempt-1 --digest "$sum" --head-sha "$head" --dest "$work/dest" --provenance "$work/prov.json" 2>&1) && status=0 || status=$?
if [[ $status == 1 && $out == *"cannot read metadata"* && ! -e $work/dest ]]; then echo 'ok: metadata-failure'; else echo "FAILED: metadata-failure: $out" >&2; bad=$((bad+1)); fi
total=$((total+1))
out=$(STUB_ZIP_FAIL=1 STUB_ZIP="$work/in.zip" STUB_META="$work/meta.json" "$fetch" --repo o/r --run-id 77 --id 55 --name rehearsal-build-x-attempt-1 --digest "$sum" --head-sha "$head" --dest "$work/dest" --provenance "$work/prov.json" 2>&1) && status=0 || status=$?
if [[ $status == 1 && $out == *"cannot download"* && ! -e $work/dest ]]; then echo 'ok: download-failure'; else echo "FAILED: download-failure: $out" >&2; bad=$((bad+1)); fi
# Existing destination is never reused.
total=$((total+1)); mkdir "$work/dest"
out=$(STUB_ZIP="$work/in.zip" STUB_META="$work/meta.json" "$fetch" --repo o/r --run-id 77 --id 55 --name rehearsal-build-x-attempt-1 --digest "$sum" --head-sha "$head" --dest "$work/dest" --provenance "$work/prov.json" 2>&1) && status=0 || status=$?
if [[ $status == 1 && $out == *"already exists"* ]]; then echo 'ok: destination-exists'; else echo "FAILED: destination-exists: $out" >&2; bad=$((bad+1)); fi

echo "$((total-bad))/$total fetch fixtures passed"
[[ $bad == 0 ]]
