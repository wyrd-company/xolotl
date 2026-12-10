#!/usr/bin/env bash
# Run the export's tests against real ClickHouse and NATS servers in docker:
# the ignored tests in src/export and src/export/nats, which stop and start
# the servers while they publish. The NATS-to-ClickHouse tables are the ones
# docs/user/nats-export.md gives, read from the page itself, so the test
# proves the documented setup.
#
#   scripts/export-e2e.sh            # set up, run, tear down
#   KEEP=1 scripts/export-e2e.sh     # leave the containers running
#
# Needs docker and cargo. Uses the container names xolotl-e2e-*.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
net=xolotl-e2e
# Two NATS servers: the NATS tests make their own streams on
# xolotl.exchanges.>, which can't overlap the XOLOTL stream ClickHouse reads.
nats=xolotl-e2e-nats
loaded=xolotl-e2e-nats-loaded
ch=xolotl-e2e-clickhouse
ch_image=${CH_IMAGE:-clickhouse/clickhouse-server:26.11}
nats_image=${NATS_IMAGE:-nats:2.12}
work=$(mktemp -d /tmp/xolotl-e2e.XXXXXXXX)

cleanup() {
  if [[ -z "${KEEP:-}" ]]; then
    docker rm -f "$nats" "$loaded" "$ch" >/dev/null 2>&1 || true
    docker network rm "$net" >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

docker rm -f "$nats" "$loaded" "$ch" >/dev/null 2>&1 || true
docker network create "$net" >/dev/null 2>&1 || true

# NATS as the docs set it up: 8 MB messages, JetStream synced as written.
cat >"$work/nats.conf" <<'EOF'
max_payload: 8MB
jetstream {
  store_dir: /data/jetstream
  sync_interval: always
}
EOF
# Fixed ports: the tests stop and start the containers, which keeps them.
nats_port=${NATS_PORT:-14222}
loaded_port=${LOADED_PORT:-14223}
ch_port=${CH_PORT:-18123}
for name in "$nats" "$loaded"; do
  port=$([[ $name == "$nats" ]] && echo "$nats_port" || echo "$loaded_port")
  docker run -d --name "$name" --network "$net" -p "127.0.0.1:$port:4222" -v "$work/nats.conf:/etc/nats/nats.conf:ro" \
    "$nats_image" -c /etc/nats/nats.conf >/dev/null
done
docker run -d --name "$ch" --network "$net" -p "127.0.0.1:$ch_port:8123" \
  -e CLICKHOUSE_USER=admin -e CLICKHOUSE_PASSWORD=admin -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 \
  "$ch_image" >/dev/null

sql() { curl -sfS -u admin:admin "http://127.0.0.1:$ch_port/" --data-binary @-; }

for _ in $(seq 60); do
  curl -sf "http://127.0.0.1:$ch_port/ping" >/dev/null 2>&1 && break
  sleep 1
done

# The stream and consumer, as the docs give them, through the nats CLI image.
natscli() { docker run --rm --network "$net" natsio/nats-box:latest nats -s "nats://$loaded:4222" "$@"; }
natscli stream add XOLOTL --subjects 'xolotl.exchanges.>' --storage file --retention limits \
  --discard old --max-age 7d --max-bytes 1GB --max-msg-size 8MB --dupe-window 2m --replicas 1 --defaults >/dev/null
natscli consumer add XOLOTL clickhouse --pull --deliver all --ack explicit --wait 30s --max-deliver=-1 --defaults >/dev/null

# The database, and the direct export's user with exactly the documented grants.
sql <<<"CREATE DATABASE xolotl"
sql <<<"CREATE USER xolotl IDENTIFIED BY 'xolotl'"
sql <<<"GRANT CREATE TABLE, INSERT ON xolotl.* TO xolotl"
# The tests read back what they wrote, and drop their tables.
sql <<<"GRANT SELECT, DROP TABLE ON xolotl.* TO xolotl"

# The NATS tables, from the page, pointed at this NATS server.
awk '/^### ClickHouse tables/{on=1} on&&/^```sql/{inb=1;next} inb&&/^```/{exit} inb' "$root/docs/user/nats-export.md" |
  sed "s/nats_url = 'nats:4222'/nats_url = '$loaded:4222'/" >"$work/tables.sql"
docker exec -i "$ch" clickhouse-client --user admin --password admin --multiquery <"$work/tables.sql"

export XOLOTL_TEST_CLICKHOUSE="http://xolotl:xolotl@127.0.0.1:$ch_port"
export XOLOTL_TEST_NATS="nats://127.0.0.1:$nats_port"
export XOLOTL_TEST_NATS_E2E="nats://127.0.0.1:$loaded_port"
export XOLOTL_TEST_NATS_CONTAINER="$nats"
export XOLOTL_TEST_CLICKHOUSE_CONTAINER="$ch"

cd "$root"
cargo test --locked --lib export -- --ignored --test-threads=1 "$@"
