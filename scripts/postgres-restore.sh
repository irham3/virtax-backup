#!/usr/bin/env bash
# Restores the second snapshot into an empty cluster, starts PostgreSQL on it and judges the database.
# Usage: postgres-restore.sh REPOSITORY FACTS
# shellcheck source=scripts/lib.sh
source "$(dirname "$0")/lib.sh"
# shellcheck source=scripts/postgres.sh
source "$(dirname "$0")/postgres.sh"
# shellcheck disable=SC2034 # restore_disk reads the repository
repository=$1 facts=$2

written=$(fact written "$NUMBER")
at_the_end=$(fact at_the_end "$NUMBER")
started=$(date +%s)
restore_disk second
retry start_postgres restored "${disk:?}"
seconds=$(($(date +%s) - started))
# PostgreSQL writes its log to standard error, and vx passes it on there.
vx machine logs "$server" 2>&1 | grep -E 'not properly shut down|redo (starts|done)|ready to accept'

restored=$(query 'select count(*) from pgbench_history')
[ "$restored" -ge "$written" ] || { echo "$written transactions were committed, and only $restored came back" >&2; exit 1; }
echo "ok: $restored transactions came back, and $written had been committed before the copy"

# pgbench adds the same amount to an account, a teller, a branch and the history in one transaction.
sums=$(query 'select (select sum(abalance) from pgbench_accounts) = all (array[
  (select sum(tbalance) from pgbench_tellers),
  (select sum(bbalance) from pgbench_branches),
  (select sum(delta) from pgbench_history)])')
[ "$sums" = t ] || { echo "the balances do not add up" >&2; exit 1; }
echo "ok: accounts, tellers, branches and history add up"

in_postgres pg_amcheck --install-missing --heapallindexed postgres
echo "ok: pg_amcheck found no damage in tables and indexes"

in_postgres pgbench -n -t 100 postgres > /dev/null
[ "$(query 'select count(*) from pgbench_history')" = $((restored + 100)) ]
echo "ok: the restored database takes new transactions"
echo "PASS: restored in $seconds s. $((at_the_end - restored)) transactions committed after the copy are not in it"
