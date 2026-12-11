#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# PostgreSQL `tuned` profile: ClickBench's own settings for PostgreSQL
# (postgresql/install at the pinned ClickBench commit), derived from the
# machine's memory and threads. Used for both ClickBench and TPC-C, so the
# project never tunes its opponents by hand (ADR 0018).
#
# Arguments: memory in kB, number of threads. Prints postgresql.conf lines.
set -eu
memory=$1
threads=$2
cpus=$((threads / 2))
[ "$cpus" -ge 1 ] || cpus=1
cat <<CONF
max_connections = 200
shared_buffers = $((memory / 4))kB
max_worker_processes = $((threads + 15))
max_parallel_workers = $threads
max_parallel_maintenance_workers = $cpus
max_parallel_workers_per_gather = $cpus
max_wal_size = 32GB
work_mem = 64MB
effective_cache_size = $((memory - memory / 4))kB
CONF
