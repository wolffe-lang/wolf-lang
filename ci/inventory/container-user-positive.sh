#!/bin/bash
# An actual standalone engine dry must succeed before any recorder starts.
set -euo pipefail
engine=${1:?engine checkout}; rig=${2:?transferred committed rig}; kind=${3:?red or memory}; out=${4:?fresh output directory}
case "$kind" in red|memory) ;; *) exit 64;; esac
cd "$engine"
[ ! -e "$out/standalone-dry.log" ] || { echo 'REFUSED existing standalone dry evidence'; exit 75; }
set +e
{
    bash "$rig/run-positive.sh" preflight &&
        bash "$rig/run-positive.sh" bootstrap &&
        bash "$rig/run-positive.sh" dry
} > "$out/standalone-dry.log" 2>&1
rc=$?
set -e
cat "$out/standalone-dry.log"
printf 'END standalone-positive-engine-dry exit=%s\n' "$rc"
[ "$rc" = 0 ] || exit "$rc"
bash "$rig/record-positive.sh" "$kind"
