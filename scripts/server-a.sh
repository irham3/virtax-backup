#!/usr/bin/env bash
# Runs three machines that never stop writing, and backs them up twice.
# Usage: server-a.sh REPOSITORY FACTS
# FACTS gets what server-b.sh needs to judge the restored machines.
# shellcheck source=scripts/lib.sh
source "$(dirname "$0")/lib.sh"
repository=$1 facts=$2
busybox=docker.io/library/busybox:1.37

# create NAME IMAGE [FLAG...] [-- ARGS...]
create() {
  local name=$1 boot
  boot=$(vx disk from-image "$2" --name "$name-boot" --json | jq -r .id)
  vx disk wait "$boot" >&2
  shift 2
  vx machine create "$boot" --name "$name" --tag backup --json "$@" | jq -r .id
}

create_data_disk() {
  local disk
  disk=$(vx disk create "$2" --name "$1" --json | jq -r .id)
  vx disk wait "$disk" >&2
  echo "$disk"
}

# Every record is on the disk before its number is printed. A copy can catch the last one half
# written, so a start keeps whole lines only.
# shellcheck disable=SC2016 # the machine's shell expands these
write_records='
  touch /data/records
  n=$(wc -l < /data/records)
  head -n "$n" /data/records > /data/whole && mv /data/whole /data/records && sync
  echo "start $n"
  while :; do
    n=$((n + 1))
    echo "$n $(echo "record $n" | md5sum | cut -c1-32)" >> /data/records
    sync
    echo "$n"
  done'

network=$(vx network create --name apps --range 10.77.0.0/24 --json | jq -r .id)
token=$(openssl rand -hex 16)

# Its page is on the boot disk, and other machines find it by its name.
web=$(create web "$busybox" --net "eth0=$network:10.77.0.80" --known-as eth0=web --when-it-ends restart \
  -- sh -c 'mkdir -p /www && exec httpd -f -h /www')
records=$(create records "$busybox" --net "eth0=$network" \
  --block "data=$(create_data_disk records-data 512M):/data" -- sh -c "$write_records")
postgres=$(create postgres docker.io/library/postgres:18.7 --cpus 2 --memory 2G \
  --env PGDATA=/data/pgdata --env POSTGRES_HOST_AUTH_METHOD=trust \
  --block "data=$(create_data_disk postgres-data 1G):/data" -- postgres -c max_wal_size=256MB)
vx machine list

within 60 vx machine exec "$web" -- sh -c "echo $token > /www/index.html && sync"
[ "$(vx machine exec "$records" -- wget -qO- http://web/ | tr -d '\r')" = "$token" ] || fail "web gives no page"
# The image's first start answers on its socket before it is set up, and on TCP only after.
within 120 in_postgres pg_isready -q
in_postgres pgbench -i -q -s 5 postgres
in_postgres pgbench -n -c 4 -T 1200 postgres > pgbench.log 2>&1 &
load=$!
trap 'kill "$load" 2>/dev/null || true' EXIT
sleep 5

vbackup backup "$repository"
sleep 5
committed=$(query 'select count(*) from pgbench_history')
written=$(last_record)
vbackup backup "$repository" --verify | tee second.log
[ "$(grep -c read=changes second.log)" = 5 ] || {
  sudo journalctl --unit virtax-storage --output cat --no-pager | grep 'not written' | tail -5
  fail "the second backup read whole disks"
}
[ "$(query 'select count(*) from pgbench_history')" -gt "$committed" ] || fail "the transactions stopped"
[ "$(last_record)" -gt "$written" ] || fail "the records stopped"


# The third backup is the timer's own. It keeps one run, so the restore gets this one.
"$(dirname "$0")/schedule.sh" "$repository" 1
vbackup list "$repository"
[ "$(vbackup list "$repository" | grep -c .)" = 1 ] || fail "the service kept other runs"
vbackup check "$repository"
[ "$(vx disk list --json | jq '.disks | length')" = 5 ] || fail "the backup left disks behind"

cat > "$facts" <<FACTS
token=$token
committed=$committed
written=$written
FACTS
cat "$facts"
