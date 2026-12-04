#!/bin/bash
# Positive engine rows; reuse the judged baseline posture/bootstrap unchanged.
set -u -o pipefail
: "${INVENTORY_RIG_DIR:?}" "${INVENTORY_OUTPUT:?}"
rig=${GAUNTLET_RIG_DIR:-$INVENTORY_RIG_DIR}
phase=${1:?phase required}
case "$phase" in preflight|posture|bootstrap) exec bash "$rig/run.sh" "$phase";; esac
bash "$rig/run.sh" preflight || exit $?
root=$(git rev-parse --show-toplevel) || exit 75
export SHELL=/bin/sh HOME="$root/target/inventory-home" TMPDIR="$root/target/inventory-tmp"
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 RAYON_NUM_THREADS=2 RUST_TEST_THREADS=1
unset CARGO_TARGET_DIR
export WOLF_RT_LIB="$root/target/debug/libwolf_rt.a"
cd "$root" || exit 75
positive() {
    local mode=$1 tier=$2 rc
    shift 2
    local log="$INVENTORY_OUTPUT/${GAUNTLET_STEP:-dry-$$}-$mode-$tier.log"
    [ ! -e "$log" ] || { echo 'REFUSED existing positive evidence log'; return 75; }
    "$@" > "$log" 2>&1
    rc=$?
    cat "$log"
    python3 -I "$rig/verify-positive.py" "$mode" "$log" "$rc" "$tier" || return 1
    return "$rc"
}
case "$phase" in
    dry)
        export WOLF_INVENTORY_TEST_TIERS=native
        positive dry native cargo test --locked -p wolf_driver --test inventory_fs_lanes fs_directory_entry_and_byte_limit_one_past -j2 -- --exact --nocapture --test-threads=1
        ;;
    surface) positive surface static cargo test --locked -p wolf_sema --test inventory_fs_surface --no-fail-fast -j2 -- --nocapture --test-threads=1 ;;
    controls)
        case "${2:?crate required}" in wolf_rt|wolf_mem) crate=$2;; *) exit 64;; esac
        positive controls "$crate" cargo test --locked -p "$crate" --test inventory_cursor_controls --no-fail-fast -j2 -- --nocapture --test-threads=1
        ;;
    driver)
        case "${2:?tier required}" in native|release|checked) tier=$2;; *) exit 64;; esac
        export WOLF_INVENTORY_TEST_TIERS="$tier"
        positive driver "$tier" cargo test --locked -p wolf_driver --test inventory_fs_lanes --no-fail-fast -j2 -- --nocapture --test-threads=1 --skip fs_directory_admission_before_allocation
        ;;
    memory) positive memory native-release cargo test --locked -p wolf_driver --test inventory_fs_lanes fs_directory_admission_before_allocation -j2 -- --exact --nocapture --test-threads=1 ;;
    *) echo 'REFUSED unknown positive phase'; exit 64;;
esac
