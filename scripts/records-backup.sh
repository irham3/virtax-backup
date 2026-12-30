#!/usr/bin/env bash
# Backs up a disk twice while a machine writes to it. Usage: records-backup.sh REPOSITORY FACTS
# FACTS gets what records-restore.sh needs to judge the restored disk.
# shellcheck source=scripts/lib.sh
source "$(dirname "$0")/lib.sh"
repository=$1 facts=$2

# Every record is on the disk before its number is printed.
# shellcheck disable=SC2016 # the machine's shell expands these
writer='
  dd if=/dev/urandom of=/data/fixed bs=1M count=64 2>/dev/null
  sync
  n=0
  while :; do
    n=$((n + 1))
    body="$n $(date +%s)"
    echo "$body $(echo "$body" | md5sum | cut -c1-32)" >> /data/records
    sync
    echo "$n"
  done'

last_record() { vx machine logs "$source_machine" --tail 1 | tr -d '\r'; }

data=$(vx disk create 512M --name data --json | jq -r .id)
vx disk wait "$data"
source_machine=$(start_machine source "$(make_boot_disk source-boot)" \
  --block "data=$data:/data" -- sh -c "$writer")
reader=$(start_machine reader "$(make_boot_disk reader-boot)" -- sleep 86400)

for _ in $(seq 60); do
  [[ $(last_record) =~ ^[0-9]+$ ]] && break
  sleep 1
done
[[ $(last_record) =~ ^[0-9]+$ ]] || { echo "the source machine writes nothing" >&2; exit 1; }

take_snapshot first
sleep 10
written=$(last_record)
take_snapshot second
fixed=$(vx machine exec "$source_machine" -- sha256sum /data/fixed | cut -d' ' -f1)
at_the_end=$(last_record)
[ "$at_the_end" -gt "$written" ] || { echo "the source machine stopped writing" >&2; exit 1; }

# shellcheck disable=SC2154 # take_snapshot sets bytes and digest
cat > "$facts" <<FACTS
bytes=$bytes
written=$written
digest=$digest
fixed=$fixed
at_the_end=$at_the_end
FACTS
cat "$facts"
du -sh "$repository"
