# Shared by the backup and restore tests. Needs virtax-up.sh to have run.
# shellcheck shell=bash
# shellcheck disable=SC2154,SC2034 # shared with the scripts that source this file
set -euo pipefail
# shellcheck source=/dev/null
source .virtax/env

VBACKUP=target/release/vbackup
BUSYBOX=docker.io/library/busybox:1.37
NUMBER='[0-9]{1,15}'
SHA256='[0-9a-f]{64}'

# make_boot_disk NAME [IMAGE]
make_boot_disk() {
  local boot
  boot=$(vx disk from-image "${2:-$BUSYBOX}" --name "$1" --json | jq -r .id)
  vx disk wait "$boot" >&2
  echo "$boot"
}

# start_machine NAME BOOT_DISK [FLAG...] -- ARGS...
start_machine() {
  local name=$1 boot=$2 machine
  shift 2
  machine=$(vx machine create "$boot" --name "$name" --json "$@" | jq -r .id)
  if ! timeout 120 vx machine wait "$machine" running >&2; then
    vx machine get "$machine" >&2
    return 1
  fi
  echo "$machine"
}

# Where the machine sees the block, which has no file system mounted on it.
device_of() {
  # shellcheck disable=SC2016 # the machine's shell expands these
  vx machine exec "$1" -- sh -c '
    for try in 1 2 3 4 5 6 7 8 9 10; do
      for serial in /sys/block/*/serial; do
        [ "$(cat "$serial")" = "$1" ] || continue
        disk=${serial%/serial}
        echo "/dev/${disk##*/}"
        exit
      done
      sleep 1
    done
    echo "no block $1 in the machine" >&2
    exit 1' sh "$2"
}

# A disk is refused elsewhere until its worker has let it go, so ask again.
retry() {
  local try
  for try in $(seq 20); do
    "$@" && return
    echo "try $try of 20 failed: $*" >&2
    sleep 1
  done
  return 1
}

# take_snapshot NAME: stores the disk $data as it is now, read by the machine $reader.
# Sets bytes and digest, the copy's size and SHA-256.
take_snapshot() {
  local name=$1 copy device sectors started
  started=$(date +%s)
  copy=$(retry vx disk copy "$data" --name "$name" --json | jq -r .id)
  vx disk wait "$copy"
  vx machine plug "$reader" block "$name" "$copy"
  device=$(device_of "$reader" "$name")
  sectors=$(vx machine exec "$reader" -- cat "/sys/block/${device#/dev/}/size")
  bytes=$((sectors * 512))
  vx machine exec "$reader" -- cat "$device" | "$VBACKUP" store "$repository" "$name" "$bytes"
  digest=$(vx machine exec "$reader" -- sha256sum "$device" | cut -d' ' -f1)
  vx machine unplug "$reader" "$name"
  echo "snapshot $name took $(($(date +%s) - started)) s"
}

# fact NAME PATTERN: the facts come from another server, so they are read and never run.
fact() {
  local value
  value=$(sed -n "s/^$1=//p" "$facts")
  [[ $value =~ ^$2$ ]] || { echo "the facts give no valid $1" >&2; return 1; }
  echo "$value"
}

# restore_disk NAME: makes a disk of the snapshot in a cluster without disks, and sets disk to its id.
# The facts say how large it is and what its SHA-256 has to be.
restore_disk() {
  local name=$1 bytes digest loader device restored
  bytes=$(fact bytes "$NUMBER")
  digest=$(fact digest "$SHA256")
  [ "$(vx disk list --json | jq '.disks | length')" = 0 ] || { echo "this cluster has disks already" >&2; return 1; }
  disk=$(vx disk create "$bytes" --name restored --json | jq -r .id)
  vx disk wait "$disk"
  loader=$(start_machine loader "$(make_boot_disk loader-boot)" -- sleep 86400)
  vx machine plug "$loader" block restored "$disk"
  device=$(device_of "$loader" restored)
  # shellcheck disable=SC2016 # the machine's shell expands these
  "$VBACKUP" load "$repository" "$name" |
    vx machine exec "$loader" --input -- sh -c 'cat > "$1" && sync' sh "$device"
  restored=$(vx machine exec "$loader" -- sha256sum "$device" | cut -d' ' -f1)
  [ "$restored" = "$digest" ] || { echo "the restored disk differs: $restored, not $digest" >&2; return 1; }
  echo "ok: all $bytes bytes are the same"
  vx machine unplug "$loader" restored
}
