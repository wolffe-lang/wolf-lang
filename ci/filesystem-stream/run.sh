#!/usr/bin/env bash
# Run only inside the approved Linux build environment. The caller supplies
# the immutable checkout head, container image, CPU placement and memory cap.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
cd "$root"
: "${FS_STREAM_HEAD:?exact expected checkout head required}"
printf '%s\n' "$FS_STREAM_HEAD" | LC_ALL=C grep -Eq '^[0-9a-f]{40}$' || exit 75
[ "$(git rev-parse HEAD)" = "$FS_STREAM_HEAD" ] || { echo 'REFUSED checkout head mismatch'; exit 75; }
[ -z "$(git status --porcelain)" ] || { echo 'REFUSED dirty checkout'; exit 75; }
[ "$(git remote get-url origin)" = 'https://github.com/wolffe-lang/wolf-lang' ] || { echo 'REFUSED checkout origin'; exit 75; }
export SHELL=/bin/sh CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}
export RUST_TEST_THREADS=${RUST_TEST_THREADS:-2}
export WOLF_FILESYSTEM_STREAM_TIERS=native,release,checked
unset CARGO_TARGET_DIR
mkdir -p target/filesystem-home target/filesystem-tmp
export HOME="$root/target/filesystem-home" TMPDIR="$root/target/filesystem-tmp"

case "${1:?phase required}" in
    preflight)
        [ "$(uname -s)" = Linux ] || { echo 'REFUSED Linux card on another platform'; exit 75; }
        [ "$EUID" != 0 ] || { echo 'REFUSED ordinary test uid required'; exit 75; }
        rustc --version | grep -Eq '^rustc 1\.97\.1 ' || { echo 'REFUSED Rust toolchain pin'; exit 75; }
        cargo --version
        clang --version
        python3 -I -c 'from pathlib import Path; n=int(Path("/sys/fs/cgroup/memory.max").read_text().strip()); assert 0 < n <= 12*1024**3, "finite memory cap at most 12 GiB required"'
        ;;
    dry)
        cargo test -p wolf_driver --test filesystem_stream_lanes directory_stream_held_directory_after_rename --no-fail-fast -- --nocapture --test-threads=1
        ;;
    surface)
        cargo test -p wolf_sema --test filesystem_stream_surface --test host_table_spec --no-fail-fast -- --nocapture
        ;;
    runtime)
        cargo test -p wolf_rt --lib fs_stream --no-fail-fast -- --nocapture --test-threads=1
        ;;
    checked-adapter)
        cargo test -p wolf_mem --lib fs_stream_host --no-fail-fast -- --nocapture --test-threads=1
        ;;
    census-runtime)
        export WOLF_FILESYSTEM_STREAM_LARGE=1
        cargo test -p wolf_rt --test filesystem_stream_owned directory_stream_constant_owned_memory --no-fail-fast -- --nocapture --test-threads=1
        ;;
    census-checked)
        export WOLF_FILESYSTEM_STREAM_LARGE=1
        cargo test -p wolf_mem --test filesystem_stream_owned directory_stream_constant_owned_memory --no-fail-fast -- --nocapture --test-threads=1
        ;;
    driver)
        cargo test -p wolf_driver --test filesystem_stream_lanes --no-fail-fast -- --nocapture --test-threads=1
        ;;
    plant)
        cargo test -p wolf_driver --test filesystem_stream_lanes rename_no_replace_existing_file --no-fail-fast -- --nocapture --test-threads=1
        ;;
    workspace)
        cargo test --workspace --no-fail-fast
        ;;
    xtask)
        cargo test -p xtask --no-fail-fast
        ;;
    ci)
        cargo xtask ci
        ;;
    *) echo 'REFUSED unknown filesystem qualification phase' >&2; exit 64 ;;
esac
