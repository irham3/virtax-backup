#!/usr/bin/env bash
# Backs up a PostgreSQL server's disk while pgbench runs transactions on it.
# Usage: postgres-backup.sh REPOSITORY FACTS
# FACTS gets what postgres-restore.sh needs to judge the restored database.
# shellcheck source=scripts/lib.sh
source "$(dirname "$0")/lib.sh"
# shellcheck source=scripts/postgres.sh
source "$(dirname "$0")/postgres.sh"
repository=$1 facts=$2

committed() { query 'select count(*) from pgbench_history'; }

data=$(vx disk create 1G --name data --json | jq -r .id)
vx disk wait "$data"
start_postgres source "$data"
reader=$(start_machine reader "$(make_boot_disk reader-boot)" -- sleep 86400)

in_postgres pgbench -i -q -s 5 postgres
in_postgres pgbench -n -c 4 -T 600 postgres > pgbench.log 2>&1 &
load=$!
trap 'kill "$load" 2>/dev/null || true' EXIT
sleep 5

take_snapshot first
sleep 10
written=$(committed)
take_snapshot second
at_the_end=$(committed)
[ "$at_the_end" -gt "$written" ] || { cat pgbench.log >&2; echo "the transactions stopped" >&2; exit 1; }

# shellcheck disable=SC2154 # take_snapshot sets bytes and digest
cat > "$facts" <<FACTS
bytes=$bytes
digest=$digest
written=$written
at_the_end=$at_the_end
FACTS
cat "$facts"
du -sh "$repository"
