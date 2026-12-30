#!/usr/bin/env bash
# Brings the machines of server-a.sh back in a cluster that has none, and judges them.
# Usage: server-b.sh REPOSITORY FACTS
# shellcheck source=scripts/lib.sh
source "$(dirname "$0")/lib.sh"
repository=$1 facts=$2

# fact NAME PATTERN: the facts come from another server, so they are read and never run.
fact() {
  local value
  value=$(sed -n "s/^$1=//p" "$facts")
  [[ $value =~ ^$2$ ]] || { echo "the facts give no valid $1" >&2; return 1; }
  echo "$value"
}
token=$(fact token "$TOKEN")
committed=$(fact committed "$NUMBER")
written=$(fact written "$NUMBER")

[ "$(vx machine list --json | jq '.machines | length')" = 0 ] || fail "this cluster has machines already"
"$VBACKUP" restore "$repository" --verify
web=$(machine_named web) records=$(machine_named records) postgres=$(machine_named postgres)
vx machine list
[ "$(vx disk list --json | jq '.disks | length')" = 5 ] || fail "there are other disks than before"

address=$(vx machine get "$web" --json | jq -r '.shape.devices[] | select(.kind == "net") | .address')
[ "$address" = 10.77.0.80 ] || fail "web has the address $address"
page() { [ "$(vx machine exec "$records" -- wget -qO- http://web/ | tr -d '\r')" = "$token" ]; }
within 30 page || fail "web gives another page"
echo "ok: web has its page and address, and records finds it by its name"

found=$(first_record)
[ "$found" -ge "$written" ] || fail "record $written was on the disk, and only $found came back"
# shellcheck disable=SC2016 # the machine's shell expands these
vx machine exec "$records" -- sh -c '
  head -n "$1" /data/records | while read -r n sum; do
    [ "$sum" = "$(echo "record $n" | md5sum | cut -c1-32)" ] || exit 1
    echo "$n"
  done | cmp - /dev/fd/3 3<<NUMBERS
$(seq "$1")
NUMBERS' sh "$found" || fail "the records are damaged"
more() { [ "$(last_record)" -gt "$found" ]; }
within 30 more || fail "the machine records does not go on"
echo "ok: records 1 to $found came back, $written had been written before the copy, and it goes on"

within 120 in_postgres pg_isready -q
# PostgreSQL writes its log to standard error, and vx passes it on there.
vx machine logs "$postgres" 2>&1 | grep -E 'not properly shut down|redo (starts|done)|ready to accept'
restored=$(query 'select count(*) from pgbench_history')
[ "$restored" -ge "$committed" ] || fail "$committed transactions were committed, and only $restored came back"
# pgbench adds the same amount to an account, a teller, a branch and the history in one transaction.
sums=$(query 'select (select sum(abalance) from pgbench_accounts) = all (array[
  (select sum(tbalance) from pgbench_tellers),
  (select sum(bbalance) from pgbench_branches),
  (select sum(delta) from pgbench_history)])')
[ "$sums" = t ] || fail "the balances do not add up"
in_postgres pg_amcheck --install-missing --heapallindexed postgres
in_postgres pgbench -n -t 100 postgres > /dev/null
[ "$(query 'select count(*) from pgbench_history')" = $((restored + 100)) ] || fail "new transactions are missing"
echo "ok: postgres has $restored transactions, $committed had been committed before the copy, its balances add up," \
  "pg_amcheck finds no damage, and it takes new ones"
echo PASS
