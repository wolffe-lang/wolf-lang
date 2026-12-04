#!/bin/bash
# Self-contained placement card; only the coordinator runs this on a pool host.
set -euo pipefail
input=${1:-}; job=${2:-}; kind=${3:-}
base="$HOME/lanes/dw09"
mkdir -p "$base/launcher-attempts"
attempt=$(mktemp -d "$base/launcher-attempts/attempt.XXXXXXXX")
evidence=
printf '%s\n' "$$" > "$attempt/launcher.pid"
finish() {
    local rc=$?
    trap - EXIT
    printf '%s\n' "$rc" > "$attempt/launcher.exit"
    if [ -n "$evidence" ]; then printf '%s\n' "$rc" > "$evidence/launcher.exit"; fi
    exit "$rc"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
refuse() { printf 'REFUSED %s evidence=%s\n' "$*" "${evidence:-$attempt}" >&2; exit 75; }
[ -n "$input" ] && [ -n "$job" ] || { echo "usage: host-card.sh TRANSFER NEW_JOB red|memory evidence=$attempt" >&2; exit 64; }
# Resolve existing parents as well as lexical scope: a symlink may not escape.
python3 -I - "$base" "$job" <<'PY' || refuse 'job scope'
from pathlib import Path
import sys
base, job = map(Path, sys.argv[1:])
assert '..' not in job.parts and job.is_absolute()
assert base in job.parents
assert base.resolve() in job.resolve().parents
PY
[ ! -e "$job" ] && [ ! -L "$job" ] || refuse 'job exists; old evidence retained'
mkdir -p "$job/out" "$job/work"
evidence="$job/out"
cp "$attempt/launcher.pid" "$evidence/launcher.pid"
printf 'LAUNCHER pid=%s kind=%s evidence=%s attempt=%s\n' "$$" "$kind" "$evidence" "$attempt"
case "$kind" in red|memory) ;; *) echo 'REFUSED kind must be red or memory' >&2; exit 64;; esac
[ -n "${PODMAN:-}" ] && [ -x "$PODMAN" ] || refuse 'approved PODMAN wrapper required'
[ -n "${AUDIT:-}" ] && [ -f "$AUDIT" ] || refuse 'deployed AUDIT required'
input=$(cd "$input" && pwd -P)
bash "$AUDIT" --check-rig-manifest "$input/transfer.json" "$input"
. "$input/heads.env"
[ "$IMAGE_ID" = efae9a9e6fd8234a866c11e35ad7e973fa65ab53eee149a03795143d39e667dc ] || refuse 'judged image identity'
actual=$("$PODMAN" image inspect --format '{{.Id}}' "sha256:$IMAGE_ID")
[ "${actual#sha256:}" = "$IMAGE_ID" ] || refuse 'pinned image unavailable or mismatched'
printf '%s\n' "$actual" > "$evidence/image.id"
uid=$(id -u); gid=$(id -g)
[ "$uid" != 0 ] || refuse 'ordinary host uid required'
disk_floor() {
    local free
    free=$(df -Pk "$job" | awk 'NR==2 {print $4}')
    case "$free" in ''|*[!0-9]*) refuse 'cannot read free disk';; esac
    [ "$free" -ge 36700160 ] || refuse '35 GiB disk floor'
    printf 'HOST-DISK phase=%s free_kib=%s admission_kib=36700160 peak=unmeasured\n' "$1" "$free" | tee -a "$evidence/disk-admission.txt"
}
disk_floor before-clone
for role in wolf-lang rig-source; do
    if [ "$role" = wolf-lang ]; then head=$RED_HEAD; else head=$RIG_HEAD; fi
    checkout="$job/work/$role"
    git clone --no-checkout "$input/source.bundle" "$checkout"
    git -C "$checkout" checkout --detach "$head"
    git -C "$checkout" remote set-url origin "$REPO_URL"
    [ "$(git -C "$checkout" rev-parse HEAD)" = "$head" ] || refuse 'checkout head'
    [ "$(git -C "$checkout" remote get-url origin)" = "$REPO_URL" ] || refuse 'checkout origin'
    [ -z "$(git -C "$checkout" status --porcelain)" ] || refuse 'dirty checkout'
    python3 -I - "$checkout/Cargo.lock" "$LOCK_SHA256" <<'PY' || refuse 'Cargo.lock identity'
from pathlib import Path
import hashlib,sys
assert hashlib.sha256(Path(sys.argv[1]).read_bytes()).hexdigest() == sys.argv[2]
PY
    printf 'ATTEST role=%s head=%s tree=%s origin=%s\n' "$role" "$head" "$(git -C "$checkout" rev-parse 'HEAD^{tree}')" "$REPO_URL" | tee -a "$evidence/attestation.txt"
done
disk_floor before-locks
printf 'One block-A hold; launcher=%s image=%s kind=%s\n' "$$" "$IMAGE_ID" "$kind"
# No --cpuset option: root-entry maps init and worker with taskset.real first.
# Memory also excludes A-light to protect the width/peak measurements.
if [ "$kind" = memory ]; then
    flock -w 21600 "$HOME/lanes/hasu-block-A.lock" \
        flock -w 21600 "$HOME/lanes/hasu-A.lock" \
        flock -w 21600 "$HOME/lanes/hasu-A-light.lock" \
        "$PODMAN" run --rm --pull=never --init --userns=keep-id --user 0:0 \
        --name "dw09-inventory-memory-$$" \
        --memory 12g --memory-swap 12g --pids-limit 16384 --ulimit nproc=32768:32768 \
        --security-opt seccomp=unconfined \
        -e "INVENTORY_ROLE_UID=$uid" -e "INVENTORY_ROLE_GID=$gid" \
        -v "$input:/input:ro" -v "$job/work:/work:rw" -v "$job/out:/out:rw" \
        "sha256:$IMAGE_ID" /bin/bash --noprofile --norc /input/root-entry.sh "$kind" 2>&1 | tee "$evidence/container.log"
else
    flock -w 21600 "$HOME/lanes/hasu-block-A.lock" \
        flock -w 21600 "$HOME/lanes/hasu-A.lock" \
        "$PODMAN" run --rm --pull=never --init --userns=keep-id --user 0:0 \
        --name "dw09-inventory-red-$$" \
        --memory 12g --memory-swap 12g --pids-limit 16384 --ulimit nproc=32768:32768 \
        --security-opt seccomp=unconfined \
        -e "INVENTORY_ROLE_UID=$uid" -e "INVENTORY_ROLE_GID=$gid" \
        -v "$input:/input:ro" -v "$job/work:/work:rw" -v "$job/out:/out:rw" \
        "sha256:$IMAGE_ID" /bin/bash --noprofile --norc /input/root-entry.sh "$kind" 2>&1 | tee "$evidence/container.log"
fi
