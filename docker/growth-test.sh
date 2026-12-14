#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Tries the assumption of P1-A22 (review 7A) on real file systems: after an
# fsync that failed, allocating the whole range again and an fsync make the
# file's length durable. For each file system a file of 1 MiB is made
# durable; the device then refuses every write (device-mapper `error`
# target) while the file grows to 4 MiB and is synced; the device works
# again, the growth is repeated and synced; the power fails at once (a copy
# of what reached the device), and the copy is mounted to read the length.
# The kernel of Docker Desktop has no `flakey` target; swapping the table
# between `linear` and `error` stands in for it. Usage: sh docker/growth-test.sh
set -eu

exec docker run --rm --privileged debian:stable-slim sh -c '
set -u
apt-get update -qq >/dev/null
apt-get install -y -qq dmsetup e2fsprogs xfsprogs util-linux >/dev/null 2>&1
echo "kernel: $(uname -r)"
printf "%-20s | %-28s | %-28s | %s\n" "file system" "growth while failing" "growth again" "length after power loss"

step() { out=$(xfs_io -c "falloc 0 4m" -c fsync /mnt/g/f 2>&1 | tr "\n" " "); echo "${out:-ok}"; }
# Without --noflush the suspension waits for writes that the error target
# fails.
table() { dmsetup suspend --noflush "$dev"; echo "0 $sectors $1" | dmsetup load "$dev"; dmsetup resume "$dev"; }

n=0
run() {
  name=$1
  shift
  n=$((n + 1))
  dev=g$n
  rm -f /tmp/d.img /tmp/snap.img
  dd if=/dev/zero of=/tmp/d.img bs=1M count=512 status=none # xfs needs 300 MB
  loop=$(losetup -f --show /tmp/d.img)
  sectors=$(blockdev --getsz "$loop")
  echo "0 $sectors linear $loop 0" | dmsetup create "$dev"
  dmsetup mknodes "$dev" # no udev in the container
  "$@" "/dev/mapper/$dev" >/dev/null 2>&1
  mkdir -p /mnt/g /mnt/s
  mount "/dev/mapper/$dev" /mnt/g
  xfs_io -f -c "falloc 0 1m" -c fsync /mnt/g/f
  table error
  first=$(step)
  table "linear $loop 0"
  second=$(step)
  # The power fails: only what reached the device is left.
  cp /tmp/d.img /tmp/snap.img
  table error
  umount -l /mnt/g 2>/dev/null || true
  dmsetup remove --force "$dev" 2>/dev/null || true
  losetup -d "$loop" 2>/dev/null || true
  snap=$(losetup -f --show /tmp/snap.img)
  if mount "$snap" /mnt/s 2>/dev/null; then
    length=$(stat -c %s /mnt/s/f 2>/dev/null || echo "no file")
    umount /mnt/s
  else
    length="does not mount"
  fi
  losetup -d "$snap"
  printf "%-20s | %-28.28s | %-28.28s | %s\n" "$name" "$first" "$second" "$length"
}

run "ext4" mkfs.ext4 -q -F
run "ext4 ^has_journal" mkfs.ext4 -q -F -O ^has_journal
run "xfs" mkfs.xfs -q -f
'
