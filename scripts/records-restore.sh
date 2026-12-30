#!/usr/bin/env bash
# Restores the second snapshot into an empty cluster and judges it. Usage: records-restore.sh REPOSITORY FACTS
# shellcheck source=scripts/lib.sh
source "$(dirname "$0")/lib.sh"
# shellcheck disable=SC2034 # restore_disk reads the repository
repository=$1 facts=$2

written=$(fact written "$NUMBER")
at_the_end=$(fact at_the_end "$NUMBER")
fixed=$(fact fixed "$SHA256")
started=$(date +%s)
restore_disk second

checker=$(retry start_machine checker "$(make_boot_disk checker-boot)" \
  --block "data=${disk:?}:/data" -- sleep 86400)
[ "$(vx machine exec "$checker" -- sha256sum /data/fixed | cut -d' ' -f1)" = "$fixed" ]
echo "ok: the file written before the backup is the same"

# The last line may be cut short: its write was under way when the disk was copied.
vx machine exec "$checker" -- cat /data/records > records
whole=0
while read -r count time sum; do
  [ "$count" = $((whole + 1)) ] || break
  [ "$(echo "$count $time" | md5sum | cut -c1-32)" = "$sum" ] || break
  whole=$count
done < records
[ "$whole" -ge "$written" ] || { echo "record $written was on the disk, and only $whole came back" >&2; exit 1; }
echo "ok: records 1 to $whole came back, and $written had been written before the copy"

# shellcheck disable=SC2016 # the machine's shell expands these
vx machine exec "$checker" -- sh -c 'echo after > /data/after && sync && [ "$(cat /data/after)" = after ]'
echo "ok: the restored disk takes new writes"
echo "PASS: restored in $(($(date +%s) - started)) s. $((at_the_end - whole)) records written after the copy are not in it"
