#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Measures that the lock of the data directory outlives the writes of a
# killed process (P1-A18): runs one test on a volume whose device writes
# 1 MB/s. Usage: sh docker/lock-test.sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
image=columnite-dev:latest
target=${COLUMNITE_TARGET_VOLUME:-columnite-target}
test=uring::tests::the_lock_outlives_a_delayed_write

# Builds at full speed first.
sh "$root/docker/test.sh" cargo test --locked -p columnite-sys --lib --no-run

# The whole disk behind a Docker volume, as the daemon sees it. Throttling a
# partition is not possible.
device=$(docker run --rm -v /data "$image" sh -c '
  number=$(awk "\$5 == \"/data\" { print \$3 }" /proc/self/mountinfo)
  path=$(readlink -f "/sys/dev/block/$number")
  [ ! -e "$path/partition" ] || path=$(dirname "$path")
  basename "$path"')
echo "throttling /dev/$device"

exec docker run --rm \
  --security-opt "seccomp=$root/docker/seccomp-columnite.json" \
  --device-write-bps "/dev/$device:1mb" \
  -v "$root":/work:ro \
  -v "$target":/target \
  -v columnite-cargo-registry:/usr/local/cargo/registry \
  -v /data \
  -e COLUMNITE_TEST_DIR=/data \
  "$image" sh -c "cargo test --locked -p columnite-sys --lib -- --ignored --exact --nocapture $test |
    tee /data/log && grep -q 'test result: ok. 1 passed' /data/log"
