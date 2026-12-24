#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Startup script of a measurement VM (ADR 0018). Runs as root on boot.
# Metadata keys: bench-role (large|small|driver), bench-commit, bench-bucket,
# bench-driver (driver VM name), bench-ssh-key (private key, DB VMs only),
# bench-ssh-pub (public key, driver VM only).
#
# A DB VM runs its round, uploads results, then deletes its driver and
# itself. --max-run-duration deletes every VM after 12 hours regardless.
set -euo pipefail
exec > >(tee -a /var/log/columnite-bench.log) 2>&1

md() { curl -fsS -H Metadata-Flavor:Google \
  "http://metadata.google.internal/computeMetadata/v1/instance/$1" 2>/dev/null || true; }
attr() { md "attributes/$1"; }

role=$(attr bench-role)
zone=$(md zone | awk -F/ '{print $NF}')
name=$(md name)

# Start only once: a reboot must not restart a round.
[ -e /var/lib/columnite-bench.started ] && exit 0
touch /var/lib/columnite-bench.started

export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -q -y docker.io git python3
systemctl enable --now docker

if [ "$role" = driver ]; then
  useradd -m -s /bin/bash -G docker bench
  install -d -m 700 -o bench -g bench /home/bench/.ssh
  attr bench-ssh-pub > /home/bench/.ssh/authorized_keys
  chown bench:bench /home/bench/.ssh/authorized_keys
  chmod 600 /home/bench/.ssh/authorized_keys
  exit 0
fi

bucket=$(attr bench-bucket)
commit=$(attr bench-commit)
driver=$(attr bench-driver)
ip=$(md network-interfaces/0/ip)

finish() {
  # Upload whatever exists, then remove the driver and this VM.
  gcloud storage cp /var/log/columnite-bench.log "$bucket/$role/vm.log" || true
  gcloud compute instances delete "$driver" "$name" --zone "$zone" --quiet || true
}
trap finish EXIT

install -d -m 700 /root/.ssh
attr bench-ssh-key > /root/.ssh/id_ed25519
chmod 600 /root/.ssh/id_ed25519
cat > /root/.ssh/config <<EOF
Host $driver
  User bench
  StrictHostKeyChecking accept-new
EOF

git clone -q https://github.com/columnite/columnite-db.git /opt/columnite
git -C /opt/columnite checkout -q "$commit"
cd /opt/columnite/testing/bench

# Wait until the driver VM accepts Docker commands over SSH.
for _ in $(seq 60); do
  docker --host "ssh://$driver" info >/dev/null 2>&1 && break
  sleep 10
done

python3 bench.py round --role "$role" --results /var/tmp/results \
  --work /var/tmp/columnite-bench --bucket "$bucket/$role" \
  --driver-host "ssh://$driver" --db-ip "$ip"
python3 bench.py summary --results /var/tmp/results > /dev/null
gcloud storage cp /var/tmp/results/summary.md "$bucket/$role/summary.md"
