#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Google Cloud side of the measurement rig (ADR 0018).
#
#   gcp/launch.sh setup            one-time: APIs, network, bucket, service account
#   gcp/launch.sh round [ROLE...]  start a round (default: large small) at HEAD
#   gcp/launch.sh status ROUND     list the round's VMs and uploaded files
#   gcp/launch.sh fetch ROUND      download results into results/ROUND/ and summarize
#   gcp/launch.sh leftovers        list any bench VMs and disks still alive
#   gcp/launch.sh check            compare the project with what setup creates
#
# Environment: BENCH_PROJECT (required), BENCH_ZONE (default us-central1-a),
# BENCH_BUCKET (default gs://$BENCH_PROJECT-bench).
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
project=${BENCH_PROJECT:?set BENCH_PROJECT to the GCP project id}
zone=${BENCH_ZONE:-us-central1-a}
region=${zone%-*}
bucket=${BENCH_BUCKET:-gs://$project-bench}
sa=columnite-bench@$project.iam.gserviceaccount.com
g() { gcloud --project "$project" "$@"; }

# Machine per role (ADR 0018, section 5).
machine() {
  case $1 in
    large) echo n4a-highcpu-16 ;;
    small) echo n4a-highcpu-2 ;;   # 2 vCPU; systems capped at 2 GB by bench.py
    driver) echo n4a-highcpu-4 ;;
  esac
}
disk_gb() { case $1 in large) echo 500 ;; small) echo 100 ;; driver) echo 20 ;; esac; }

cmd_setup() {
  g services enable compute.googleapis.com storage.googleapis.com
  g compute networks describe bench-net >/dev/null 2>&1 ||
    g compute networks create bench-net --subnet-mode=auto
  # Inbound: only SSH from Google's IAP range and traffic between bench VMs.
  g compute firewall-rules describe bench-iap-ssh >/dev/null 2>&1 ||
    g compute firewall-rules create bench-iap-ssh --network bench-net \
      --allow tcp:22 --source-ranges 35.235.240.0/20
  g compute firewall-rules describe bench-internal >/dev/null 2>&1 ||
    g compute firewall-rules create bench-internal --network bench-net \
      --allow tcp:22,tcp:5432 --source-tags columnite-bench --target-tags columnite-bench
  g storage buckets describe "$bucket" >/dev/null 2>&1 ||
    g storage buckets create "$bucket" --location "$region" --uniform-bucket-level-access
  # Versioning keeps every earlier copy of an object, so results survive an
  # accidental overwrite or delete.
  g storage buckets update "$bucket" --versioning >/dev/null
  g iam service-accounts describe "$sa" >/dev/null 2>&1 ||
    g iam service-accounts create columnite-bench --display-name "Columnite measurement VMs"
  # The VMs may add and read results (never change or delete them) and
  # delete bench VMs; nothing else.
  for role in roles/storage.objectCreator roles/storage.objectViewer; do
    g storage buckets add-iam-policy-binding "$bucket" \
      --member "serviceAccount:$sa" --role "$role" >/dev/null
  done
  g iam roles describe benchSelfDelete >/dev/null 2>&1 ||
    g iam roles create benchSelfDelete --title "Delete bench VMs" \
      --permissions compute.instances.delete,compute.instances.get,compute.disks.delete
  g projects add-iam-policy-binding "$project" --member "serviceAccount:$sa" \
    --role "projects/$project/roles/benchSelfDelete" --condition=None >/dev/null
  echo "Setup done. Create the budget in the console (Billing > Budgets): 25 USD/month."
}

create_vm() { # name role metadata [key=file for --metadata-from-file]
  local name=$1 role=$2 meta=$3 files=${4:-}
  local image
  image=$(g compute images describe-from-family ubuntu-2404-lts-arm64 \
    --project ubuntu-os-cloud --format 'value(name)')
  g compute instances create "$name" --zone "$zone" \
    --machine-type "$(machine "$role")" \
    --image "$image" --image-project ubuntu-os-cloud \
    --boot-disk-size "$(disk_gb "$role")GB" --boot-disk-type hyperdisk-balanced \
    --boot-disk-auto-delete --network bench-net --tags columnite-bench \
    --service-account "$sa" --scopes cloud-platform \
    --max-run-duration 12h --instance-termination-action DELETE \
    --shielded-secure-boot \
    --labels "columnite-bench=1,bench-image=${image//./-}" \
    --metadata-from-file "startup-script=$here/gcp/startup.sh${files:+,$files}" \
    --metadata "bench-role=$role${meta:+,$meta}"
}

cmd_round() {
  local roles=("$@")
  [ ${#roles[@]} -gt 0 ] || roles=(large small)
  local commit round key
  commit=$(git -C "$here" rev-parse HEAD)
  git -C "$here" fetch -q origin main
  git -C "$here" merge-base --is-ancestor "$commit" origin/main ||
    { echo "HEAD $commit is not on origin/main; the VMs clone from GitHub." >&2; exit 1; }
  round=$(date -u +%Y-%m-%d-%H%M)
  key=$(mktemp -d)/id
  ssh-keygen -q -t ed25519 -N "" -C columnite-bench -f "$key"
  for role in "${roles[@]}"; do
    create_vm "bench-$round-$role-driver" driver "" "bench-ssh-pub=$key.pub"
    create_vm "bench-$round-$role" "$role" \
      "bench-commit=$commit,bench-bucket=$bucket/$round,bench-driver=bench-$round-$role-driver" \
      "bench-ssh-key=$key"
  done
  rm -rf "$(dirname "$key")"
  echo "Round $round started. Check with: $0 status $round"
}

cmd_status() {
  g compute instances list --filter "name~^bench-$1" \
    --format 'table(name,status,machineType.basename(),zone.basename())'
  g storage ls -r "$bucket/$1/" 2>/dev/null || echo "(no results yet)"
}

cmd_fetch() {
  local out=$here/results/$1
  mkdir -p "$out"
  g storage cp -r "$bucket/$1/*" "$out/"
  for d in "$out"/*/; do
    python3 "$here/bench.py" summary --results "$d" > /dev/null
    echo "Summary: $d/summary.md"
  done
}

# The expected state, as `setup` creates it. `check` prints one line per item
# and exits 1 on any difference, so it can also run from a scheduled job.
cmd_check() {
  local drift=0 got
  ok() { echo "ok     $1"; }
  bad() { echo "DRIFT  $1: $2"; drift=1; }
  expect() { # label expected actual
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "expected '$2', found '$3'"; fi
  }

  got=$(g compute networks describe bench-net --format 'value(name)' 2>/dev/null || true)
  expect "network bench-net" bench-net "$got"

  # Firewall: exactly the two rules, with these ports and sources.
  got=$(g compute firewall-rules list --filter network~bench-net \
    --format 'value(name)' 2>/dev/null | sort | tr '\n' ' ')
  expect "firewall rules on bench-net" "bench-iap-ssh bench-internal " "$got"
  got=$(g compute firewall-rules describe bench-iap-ssh \
    --format 'value(direction,allowed[].map().firewall_rule().list(),sourceRanges.list())' \
    2>/dev/null || true)
  expect "bench-iap-ssh" $'INGRESS\ttcp:22\t35.235.240.0/20' "$got"
  got=$(g compute firewall-rules describe bench-internal \
    --format 'value(direction,allowed[].map().firewall_rule().list(),sourceTags.list(),targetTags.list())' \
    2>/dev/null || true)
  expect "bench-internal" $'INGRESS\ttcp:22,tcp:5432\tcolumnite-bench\tcolumnite-bench' "$got"

  got=$(g storage buckets describe "$bucket" \
    --format 'value(location,uniform_bucket_level_access,versioning_enabled)' 2>/dev/null || true)
  expect "bucket $bucket" "${region^^}"$'\tTrue\tTrue' "$got"
  got=$(g storage buckets get-iam-policy "$bucket" --format json 2>/dev/null |
    python3 -c 'import json,sys; sa=sys.argv[1]
print(" ".join(sorted(b["role"] for b in json.load(sys.stdin).get("bindings",[])
      if "serviceAccount:"+sa in b["members"])))' "$sa" || true)
  expect "bucket roles of the service account" \
    "roles/storage.objectCreator roles/storage.objectViewer" "$got"

  got=$(g iam service-accounts describe "$sa" --format 'value(email)' 2>/dev/null || true)
  expect "service account" "$sa" "$got"
  got=$(g projects get-iam-policy "$project" --format json 2>/dev/null |
    python3 -c 'import json,sys; sa=sys.argv[1]
print(" ".join(sorted(b["role"].rsplit("/",1)[-1] for b in json.load(sys.stdin).get("bindings",[])
      if "serviceAccount:"+sa in b["members"])))' "$sa" || true)
  expect "project roles of the service account" benchSelfDelete "$got"
  got=$(g iam roles describe benchSelfDelete --project "$project" \
    --format 'value(includedPermissions.list())' 2>/dev/null || true)
  expect "role benchSelfDelete" \
    "compute.disks.delete,compute.instances.delete,compute.instances.get" "$got"

  # Nothing of a finished round may still be running or billed.
  got=$(g compute instances list --filter "labels.columnite-bench=1" --format 'value(name)' | wc -l)
  if [ "$got" -eq 0 ]; then ok "no bench VMs alive"
  else echo "note   $got bench VM(s) alive (a round may be running): $0 leftovers"; fi
  got=$(g compute disks list --filter "name~^bench- AND -users:*" --format 'value(name)' | wc -l)
  if [ "$got" -eq 0 ]; then ok "no detached bench disks"
  else bad "detached bench disks" "$got billed"; fi

  return $drift
}

cmd_leftovers() {
  g compute instances list --filter "labels.columnite-bench=1" \
    --format 'table(name,status,zone.basename())'
  g compute disks list --filter "name~^bench-" --format 'table(name,sizeGb,zone.basename())'
}

case ${1:-} in
  setup) cmd_setup ;;
  round) shift; cmd_round "$@" ;;
  status) cmd_status "${2:?round}" ;;
  fetch) cmd_fetch "${2:?round}" ;;
  leftovers) cmd_leftovers ;;
  check) cmd_check ;;
  *) sed -n '4,14p' "$0"; exit 2 ;;
esac
