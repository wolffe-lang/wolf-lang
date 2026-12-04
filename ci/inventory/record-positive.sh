#!/bin/bash
# Successful dry and every positive END are gates, never annotations.
set -eu -o pipefail
: "${INVENTORY_RIG_DIR:?}" "${INVENTORY_OUTPUT:?}" "${INVENTORY_HEAD:?}"
: "${INVENTORY_AUDIT:?}" "${INVENTORY_RECORDER:?}"
kind=${1:?red or memory selector required}
case "$kind" in red) label=positive;; memory) label=positive-memory;; *) exit 64;; esac
mkdir -p "$INVENTORY_OUTPUT"
record="$INVENTORY_OUTPUT/$label.record"
[ ! -e "$record" ] || { echo 'REFUSED existing positive record'; exit 75; }
printf '%s\n' "$$" > "$INVENTORY_OUTPUT/driver.pid"
trap 'rc=$?; printf "%s\n" "$rc" > "$INVENTORY_OUTPUT/driver.exit"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
bash "$INVENTORY_AUDIT" --check-rig-manifest "$INVENTORY_RIG_DIR/positive-transfer.json" "$INVENTORY_RIG_DIR" &&
    bash "$INVENTORY_RIG_DIR/run-positive.sh" preflight &&
    bash "$INVENTORY_RIG_DIR/run-positive.sh" bootstrap &&
    bash "$INVENTORY_RIG_DIR/run-positive.sh" dry || exit $?
bash "$INVENTORY_RECORDER" --output "$record" \
    --steps "$INVENTORY_RIG_DIR/$label.manifest" --keep-going \
    --preflight 'bash "$INVENTORY_RIG_DIR/run-positive.sh" preflight'
python3 -I "$INVENTORY_RIG_DIR/verify-positive.py" --record "$kind" "$record" "$INVENTORY_HEAD"
bash "$INVENTORY_RECORDER" --verify --heavy "$record" /work/wolf-lang "$INVENTORY_HEAD" wolf-lang
printf 'DONE positive-card kind=%s head=%s\n' "$kind" "$INVENTORY_HEAD"
