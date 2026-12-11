#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Runs the full CI suite on Linux, including the io_uring backend.
#
# - seccomp: Docker's default profile plus the three io_uring syscalls
#   (docker/seccomp-columnite.json); never seccomp=unconfined.
# - The target directory and test files live on a named volume: bind mounts
#   from macOS do not support O_DIRECT.
#
# Usage: sh docker/test.sh [command...]   (default: cargo xtask ci)
# COLUMNITE_TARGET_VOLUME names the target volume (default columnite-target), so two
# runs from different worktrees do not share build output.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
image=columnite-dev:latest

docker build -q -t "$image" -f "$root/docker/dev.Dockerfile" "$root" >/dev/null

if [ "$#" -eq 0 ]; then
  set -- cargo xtask ci
fi

exec docker run --rm \
  --security-opt "seccomp=$root/docker/seccomp-columnite.json" \
  -v "$root":/work \
  -v "${COLUMNITE_TARGET_VOLUME:-columnite-target}":/target \
  -v columnite-cargo-registry:/usr/local/cargo/registry \
  "$image" sh -c 'mkdir -p "$COLUMNITE_TEST_DIR" && "$@"' sh "$@"
