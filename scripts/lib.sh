# Shared by backup.sh and restore.sh. Needs virtax-up.sh to have run.
# shellcheck shell=bash
set -euo pipefail
# shellcheck source=/dev/null
source .virtax/env

# shellcheck disable=SC2034 # the scripts that source this file use it
VBACKUP=target/release/vbackup
IMAGE=docker.io/library/busybox:1.37

make_boot_disk() {
  local boot
  boot=$(vx disk from-image "$IMAGE" --name "$1" --json | jq -r .id)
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
