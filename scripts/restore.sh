#!/usr/bin/env bash
# Restores the second snapshot into an empty cluster and judges it. Usage: restore.sh REPOSITORY FACTS
source "$(dirname "$0")/lib.sh"
repository=$1
# shellcheck source=/dev/null
source "$2"

[ "$(vx disk list --json | jq -s 'flatten | length')" = 0 ] || { echo "this cluster has disks already" >&2; exit 1; }
started=$(date +%s)

# shellcheck disable=SC2154 # bytes, digest, fixed, written and at_the_end come from the facts
disk=$(vx disk create "$bytes" --name restored --json | jq -r .id)
vx disk wait "$disk"
loader=$(start_machine loader "$(make_boot_disk loader-boot)" -- sleep 86400)
vx machine plug "$loader" block restored "$disk"
device=$(device_of "$loader" restored)
# shellcheck disable=SC2016 # the machine's shell expands these
"$VBACKUP" load "$repository" second |
  vx machine exec "$loader" --input -- sh -c 'cat > "$1" && sync' sh "$device"
restored=$(vx machine exec "$loader" -- sha256sum "$device" | cut -d' ' -f1)
[ "$restored" = "$digest" ] || { echo "the restored disk differs: $restored, not $digest" >&2; exit 1; }
echo "ok: all $bytes bytes are the same"
vx machine unplug "$loader" restored

checker=$(retry start_machine checker "$(make_boot_disk checker-boot)" \
  --block "data=$disk:/data" -- sleep 86400)
[ "$(vx machine exec "$checker" -- sha256sum /data/fixed | cut -d' ' -f1)" = "$fixed" ]
echo "ok: the file written before the backup is the same"

# The last line may be cut short: its write was under way when the disk was copied.
vx machine exec "$checker" -- cat /data/records > records
whole=0
while read -r number time sum; do
  [ "$number" = $((whole + 1)) ] || break
  [ "$(echo "$number $time" | md5sum | cut -c1-32)" = "$sum" ] || break
  whole=$number
done < records
[ "$whole" -ge "$written" ] || { echo "record $written was on the disk, and only $whole came back" >&2; exit 1; }
echo "ok: records 1 to $whole came back, and $written had been written before the copy"

vx machine exec "$checker" -- sh -c 'echo after > /data/after && sync && [ "$(cat /data/after)" = after ]'
echo "ok: the restored disk takes new writes"
echo "PASS: restored in $(($(date +%s) - started)) s. $((at_the_end - whole)) records written after the copy are not in it"
