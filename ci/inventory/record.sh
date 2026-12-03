#!/usr/bin/env bash
# Manifest, real-engine dry and every required END are gates, not annotations.
set -eu -o pipefail
: "${INVENTORY_RIG_DIR:?transferred rig directory required}"
: "${INVENTORY_OUTPUT:?fresh output directory required}"
: "${INVENTORY_HEAD:?exact engine head required}"
: "${INVENTORY_AUDIT:?preinstalled approved audit tool required}"
: "${INVENTORY_RECORDER:?preinstalled approved recorder required}"
kind=${1:?red or memory required}
case "$kind" in red|memory) ;; *) echo 'REFUSED unknown record card'; exit 64;; esac
mkdir -p "$INVENTORY_OUTPUT"
record="$INVENTORY_OUTPUT/$kind.record"
[ ! -e "$record" ] || { echo 'REFUSED existing immutable record'; exit 75; }
printf '%s\n' "$$" > "$INVENTORY_OUTPUT/driver.pid"
trap 'rc=$?; printf "%s\n" "$rc" > "$INVENTORY_OUTPUT/driver.exit"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
bash "$INVENTORY_AUDIT" --check-rig-manifest "$INVENTORY_RIG_DIR/transfer.json" "$INVENTORY_RIG_DIR" &&
    bash "$INVENTORY_RIG_DIR/run.sh" preflight &&
    bash "$INVENTORY_RIG_DIR/run.sh" bootstrap &&
    bash "$INVENTORY_RIG_DIR/run.sh" dry || exit $?
# The record itself must be red. Zero or infrastructure failure is rejected.
set +e
bash "$INVENTORY_RECORDER" --output "$record" \
    --steps "$INVENTORY_RIG_DIR/$kind.manifest" --keep-going \
    --preflight 'bash "$INVENTORY_RIG_DIR/run.sh" preflight'
rc=$?
set -e
[ "$rc" = 101 ] || { printf 'INVALID-RED-RECORD recorder exit=%s\n' "$rc"; exit 1; }
python3 -I "$INVENTORY_RIG_DIR/verify.py" --record "$kind" "$record" "$INVENTORY_HEAD"
printf 'DONE expected-red-card kind=%s\n' "$kind"
