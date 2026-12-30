# Shared by postgres-backup.sh and postgres-restore.sh.
# shellcheck shell=bash
POSTGRES=docker.io/library/postgres:18.7

# start_postgres NAME DISK: runs PostgreSQL over the disk and sets server to its machine.
# It has no network, so only `vx machine exec` reaches it and it asks for no password.
start_postgres() {
  server=$(start_machine "$1" "$(make_boot_disk "$1-boot" "$POSTGRES")" --cpus 2 --memory 2G \
    --env PGDATA=/data/pgdata --env POSTGRES_HOST_AUTH_METHOD=trust --block "data=$2:/data" \
    -- postgres -c max_wal_size=256MB)
  # The image's first start answers on its socket before it is set up, and on TCP only after.
  for _ in $(seq 120); do
    in_postgres pg_isready -q && return
    sleep 1
  done
  echo "PostgreSQL does not answer" >&2
  vx machine logs "$server" --tail 40 >&2
  return 1
}

in_postgres() {
  local program=$1
  shift
  vx machine exec "$server" -- "$program" -h 127.0.0.1 -U postgres "$@"
}

query() { in_postgres psql -XAtq -v ON_ERROR_STOP=1 -c "$1" | tr -d '\r'; }
