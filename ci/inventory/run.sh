#!/usr/bin/env bash
# Execute inside an already admitted, capped Linux container. Placement and
# image ownership belong to the caller, never to this runner.
set -u -o pipefail
: "${INVENTORY_HEAD:?exact engine head required}"
: "${INVENTORY_RIG_HEAD:?exact committed rig-source head required}"
: "${INVENTORY_RIG_SOURCE:?clean pinned rig-source checkout required}"
: "${INVENTORY_OUTPUT:?output directory outside the engine checkout required}"
: "${INVENTORY_IMAGE_ID:?immutable outer-container image id required}"
: "${INVENTORY_CPUS:?assigned CPU list required}"
rig=${GAUNTLET_RIG_DIR:-${INVENTORY_RIG_DIR:?actual transferred rig directory required}}
normal_home=$HOME
normal_git() { HOME="$normal_home" git "$@"; }
root=$(normal_git rev-parse --show-toplevel) || exit 75
[ "$(normal_git rev-parse HEAD)" = "$INVENTORY_HEAD" ] || { echo 'REFUSED engine head mismatch'; exit 75; }
[ -z "$(normal_git status --porcelain)" ] || { echo 'REFUSED dirty engine checkout'; exit 75; }
case "$(normal_git remote get-url origin)" in
    https://github.com/wolffe-lang/wolf-lang|https://github.com/wolffe-lang/wolf-lang.git) ;;
    *) echo 'REFUSED engine origin mismatch'; exit 75 ;;
esac
[ "$(normal_git -C "$INVENTORY_RIG_SOURCE" rev-parse HEAD)" = "$INVENTORY_RIG_HEAD" ] || { echo 'REFUSED rig-source head mismatch'; exit 75; }
[ -z "$(normal_git -C "$INVENTORY_RIG_SOURCE" status --porcelain)" ] || { echo 'REFUSED dirty rig-source checkout'; exit 75; }
mkdir -p "$INVENTORY_OUTPUT" "$root/target/inventory-home" "$root/target/inventory-tmp"
export SHELL=/bin/sh HOME="$root/target/inventory-home" TMPDIR="$root/target/inventory-tmp"
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=1
unset CARGO_TARGET_DIR
export WOLF_RT_LIB="$root/target/debug/libwolf_rt.a"
cd "$root" || exit 75

posture() {
    [ "$(uname -s)" = Linux ] || { echo 'REFUSED Linux card on another platform'; return 75; }
    [ "$EUID" != 0 ] || { echo 'REFUSED ordinary test uid required'; return 75; }
    rustc --version | grep -Eq '^rustc 1\.97\.1 ' || { echo 'REFUSED Rust toolchain pin'; return 75; }
    python3 -I - "$root" <<'PY'
import os,shutil,sys
from pathlib import Path
root=Path(sys.argv[1]).resolve(); out=Path(os.environ['INVENTORY_OUTPUT']).resolve()
assert out != root and root not in out.parents, 'output must stay outside engine checkout'
assert shutil.disk_usage(root).free >= 35*1024**3, '35 GiB disk floor'
cap=int(Path('/sys/fs/cgroup/memory.max').read_text().strip())
assert 0 < cap <= 12*1024**3, 'finite cgroup memory cap at most 12 GiB'
assert Path('/sys/fs/cgroup/memory.swap.max').read_text().strip() == '0', 'swap cap must equal memory in container flags'
status=Path('/proc/self/status').read_text().splitlines()
cpus=next(line.split(':',1)[1].strip() for line in status if line.startswith('Cpus_allowed_list:'))
assert cpus == os.environ['INVENTORY_CPUS'], f'CPU mask {cpus} differs from assignment'
pid1=Path('/proc/1/status').read_text().splitlines()
uid=int(next(line.split()[1] for line in pid1 if line.startswith('Uid:')))
assert uid != os.geteuid(), 'foreign init uid required; never host process namespace'
print(f'POSTURE uid={os.geteuid()} memory={cap} swap=0 cpus={cpus} image={os.environ["INVENTORY_IMAGE_ID"]}')
PY
}

red() {
    local mode=$1 tier=$2 rc verify_rc
    shift 2
    local log="$INVENTORY_OUTPUT/${GAUNTLET_STEP:-dry-$$}-$mode-$tier.log"
    [ ! -e "$log" ] || { echo 'REFUSED existing evidence log'; return 75; }
    "$@" > "$log" 2>&1
    rc=$?
    # Keep original test output. The recorder indents it and passes our
    # canonical named FAIL lines at column zero.
    cat "$log"
    python3 -I "$rig/verify.py" "$mode" "$log" "$rc" "$tier"
    verify_rc=$?
    [ "$verify_rc" = 0 ] || return 1
    # A real dry succeeds only after its exact expected-red outcome has been
    # verified. Recorded red steps retain cargo's actual nonzero result.
    if [ "${INVENTORY_DRY:-0}" = 1 ]; then return 0; fi
    return "$rc"
}

case "${1:?phase required}" in
    preflight|posture) posture ;;
    bootstrap) cargo build --locked -p wolf_rt -p wolf_driver -j2 ;;
    dry)
        posture || exit $?
        export WOLF_INVENTORY_TEST_TIERS=native INVENTORY_DRY=1
        red dry native cargo test --locked -p wolf_driver --test inventory_fs_lanes fs_directory_entry_and_byte_limit_one_past -j2 -- --exact --nocapture --test-threads=1
        ;;
    surface)
        red surface static cargo test --locked -p wolf_sema --test inventory_fs_surface --no-fail-fast -j2 -- --nocapture --test-threads=1
        ;;
    controls)
        case "${2:?adapter crate required}" in wolf_rt|wolf_mem) crate=$2;; *) echo 'REFUSED unknown adapter'; exit 64;; esac
        red controls "$crate" cargo test --locked -p "$crate" --test inventory_cursor_controls --no-fail-fast -j2 -- controls:: --nocapture --test-threads=1
        ;;
    driver)
        case "${2:?tier required}" in native|release|checked) tier=$2;; *) echo 'REFUSED unknown tier'; exit 64;; esac
        export WOLF_INVENTORY_TEST_TIERS="$tier"
        red driver "$tier" cargo test --locked -p wolf_driver --test inventory_fs_lanes --no-fail-fast -j2 -- --nocapture --test-threads=1 --skip fs_directory_admission_before_allocation
        ;;
    memory)
        red memory native-cursor-compile cargo test --locked -p wolf_driver --test inventory_fs_lanes fs_directory_admission_before_allocation -j2 -- --exact --nocapture --test-threads=1
        ;;
    *) echo 'REFUSED unknown inventory record phase'; exit 64 ;;
esac
