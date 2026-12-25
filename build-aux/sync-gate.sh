#!/bin/sh
# The sync's gate (docs/SYNC.md, "Tested where it runs"): its simulation and
# its scripts' tests, run where the scripts run. No change to the sync is
# committed over a seed that fails, however old the seed or the bug.
#
#   build-aux/sync-gate.sh [FROM [COUNT [AT_ONCE]]]
#
# COUNT seeds (120) from FROM (1000), as many from 2000000 + FROM, where the
# IDE closes and opens again as well and may stop partway through the
# folder's win, and those in sync-seeds.txt, AT_ONCE
# at a time (one a core, less two). About 25 seeds a minute on a
# sixteen-thread machine. A seed that fails is printed with its schedule,
# and replays with
#
#   TASTE_SYNC_SIM_SEED=<seed> cargo test -p taste-devcontainer a_few_seeded
#
# The tests are built in the devcontainer and run in the files service's own
# image, under its label where this machine has SELinux: what those scripts
# may write, and which tools they find, is what that container gives them.
# Every test passed for weeks in a container that let them write in /tmp
# (2026-12-24).
#
# BUILD_IMAGE names the devcontainer's image, and CARGO_MOUNTS the volumes
# its cargo directory is kept in, for CI.
set -eu
cd "$(dirname "$0")/.."
from=${1:-1000}
count=${2:-120}
at_once=${3:-$(n=$(nproc); [ "$n" -gt 3 ] && echo $((n - 2)) || echo "$n")}
build_image=${BUILD_IMAGE:-taste-ide-devcontainer}
service_image=localhost/taste-ide-files-service
out=target/sync-gate
rm -rf "$out"
mkdir -p "$out/logs"

echo "building the tests"
# shellcheck disable=SC2086
podman run --rm --userns=keep-id:uid=1000,gid=1000 --cpu-shares=64 \
  --memory=16g --memory-swap=16g -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
  -v "$PWD:/workspaces/taste-ide:z" ${CARGO_MOUNTS:--v taste-ide-cargo:/home/dev/.cargo} \
  "$build_image" bash -euo pipefail -c '
    cd /workspaces/taste-ide
    cargo test -p taste-devcontainer --lib --no-run --message-format=json \
      | sed -n "s/.*\"executable\":\"\([^\"]*\)\".*/\1/p" | tail -1 >target/sync-gate/built
    cp "$(cat target/sync-gate/built)" target/sync-gate/tests'

echo "building the files service's image"
podman build -q --cpu-shares=64 -t "$service_image" data/baseline-environment >/dev/null

lives=$((2000000 + from))
echo "$count seeds from $from and from $lives, $at_once at a time, and the scripts' own tests"
# On a RAM disk: a seed makes some three thousand gits. This machine's,
# mounted as the workspace is in the VM, and not one of the container's own:
# under that label a directory made on one takes no files, as in /tmp.
# --init, since the scripts killed on purpose leave children for process 1
# to reap.
work=$(mktemp -d /dev/shm/taste-sync-gate.XXXXXX)
trap 'rm -rf "$work"' EXIT
seeds="$(seq "$from" $((from + count - 1))) $(seq "$lives" $((lives + count - 1))) $(grep -v '^#' build-aux/sync-seeds.txt)"
status=0
podman run --rm --init --userns=keep-id:uid=1000,gid=1000 --cpu-shares=64 \
  --memory=16g --memory-swap=16g --pids-limit=8192 \
  --security-opt label=level:s0-s0:c0.c1023 \
  -v "$work:/work:z" \
  -e TMPDIR=/work -e XDG_STATE_HOME=/work/state -e HOME=/work \
  -v "$PWD:/workspaces/taste-ide:z" -w /workspaces/taste-ide/crates/taste-devcontainer \
  "$service_image" sh -euc '
    tests=/workspaces/taste-ide/target/sync-gate/tests
    logs=/workspaces/taste-ide/target/sync-gate/logs
    export tests logs
    failed=0
    "$tests" peer:: replaced:: keeper:: disposable:: >"$logs/scripts" 2>&1 || { failed=1; tail -60 "$logs/scripts"; }
    printf "%s\n" $1 | sort -nu | xargs -P "$2" -I{} sh -c '\''
      if TASTE_SYNC_SIM_SEED={} "$tests" a_few_seeded --nocapture >"$logs/{}" 2>&1
      then rm "$logs/{}"
      else echo "seed {} FAILED"; tail -80 "$logs/{}"; exit 1
      fi'\'' || failed=1
    exit "$failed"' sh "$seeds" "$at_once" || status=$?
if [ "$status" = 0 ]; then echo "the sync's gate passed"
else echo "the sync's gate FAILED; its logs are in $out/logs" >&2; fi
exit "$status"
