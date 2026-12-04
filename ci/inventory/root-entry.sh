#!/bin/bash
# Foreign root init/entry, then one ordinary mapped-uid recorder and test worker.
set -euo pipefail
kind=${1:?red or memory required}
case "$kind" in red|memory) ;; *) exit 64;; esac
. /input/heads.env
: "${INVENTORY_ROLE_UID:?}" "${INVENTORY_ROLE_GID:?}"
[ "$EUID" = 0 ] && [ "$INVENTORY_ROLE_UID" != 0 ] || { echo 'REFUSED foreign-root entry/ordinary worker required'; exit 75; }
[ "$(uname -s)" = Linux ] || exit 75
export RUSTUP_HOME="$(rustup show home)"
[ -n "$RUSTUP_HOME" ] || exit 75
export SHELL=/bin/sh HOME=/work/home CARGO_HOME=/work/cargo-home TMPDIR=/work/tmp
export RUSTUP_AUTO_INSTALL=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 RAYON_NUM_THREADS=2 RUST_TEST_THREADS=1
unset CARGO_TARGET_DIR WOLF_RT_LIB WOLF_STD WOLF_LD WOLF_AS
mkdir -p /work/home /work/cargo-home /work/tmp /work/rig
cp -R /input/rig/. /work/rig/
chown -R "$INVENTORY_ROLE_UID:$INVENTORY_ROLE_GID" /work/home /work/cargo-home /work/tmp /work/rig
as_user() {
    setpriv --bounding-set=-sys_chroot --inh-caps=-sys_chroot \
        --reuid "$INVENTORY_ROLE_UID" --regid "$INVENTORY_ROLE_GID" --clear-groups -- "$@"
}
finish() {
    local rc=$?
    trap - EXIT
    as_user /bin/sh -c 'printf "%s\n" "$1" > /out/root-entry.exit' sh "$rc" || rc=1
    exit "$rc"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
TASKSET=$(command -v taskset.real || command -v taskset)
"$TASKSET" -pc 0-5 1
"$TASKSET" -pc 0-5 $$
actual_cpus=$(sed -n 's/^Cpus_allowed_list:[[:space:]]*//p' /proc/self/status)
[ "$actual_cpus" = 0-5 ] || { echo "REFUSED CPU mapping observed=$actual_cpus"; exit 75; }
export INVENTORY_CPUS="$actual_cpus" INVENTORY_IMAGE_ID="sha256:$IMAGE_ID"
export INVENTORY_HEAD="$RED_HEAD" INVENTORY_RIG_HEAD="$RIG_HEAD"
export INVENTORY_RIG_SOURCE=/work/rig-source INVENTORY_RIG_DIR=/work/rig INVENTORY_OUTPUT=/out
export INVENTORY_AUDIT=/input/tools/lane-audit.sh INVENTORY_RECORDER=/input/tools/gauntlet-record.sh
as_user rustc --version | grep -Eq '^rustc 1\.97\.1 ' || { echo 'REFUSED existing Rust toolchain pin'; exit 75; }
printf 'CONTAINER image=%s cpus=%s init_uid=0 worker_uid=%s workers=2\n' "$INVENTORY_IMAGE_ID" "$INVENTORY_CPUS" "$INVENTORY_ROLE_UID"
# No installs, pulls, toolchain additions or build-time mutation of source trees.
as_user /bin/bash --noprofile --norc /input/container-user.sh /work/wolf-lang /work/rig "$kind" /out
