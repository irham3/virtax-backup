# Shared by server-a.sh and server-b.sh. Needs virtax-up.sh to have run.
# shellcheck shell=bash
# shellcheck disable=SC2034,SC2154 # shared with the scripts that source this file
set -euo pipefail
# shellcheck source=/dev/null
source .virtax/env

NUMBER='[0-9]{1,15}'
TOKEN='[0-9a-f]{32}'

# The worker's storage tells only root what changed on a disk.
vbackup() { sudo --preserve-env env "PATH=$PATH" target/release/vbackup "$@"; }

fail() { echo "FAILED: $*" >&2; exit 1; }

machine_named() {
  vx machine list --json | jq -er --arg name "$1" '.machines[] | select(.name == $name) | .id'
}

# within SECONDS COMMAND...: waits until the command succeeds.
within() {
  local seconds=$1
  shift
  for _ in $(seq "$seconds"); do
    "$@" > /dev/null 2>&1 && return
    sleep 1
  done
  echo "not within $seconds s: $*" >&2
  return 1
}

# in_postgres PROGRAM ARGS...: the machine postgres lets nobody in from outside, so it asks for no password.
in_postgres() {
  local program=$1
  shift
  vx machine exec "$postgres" -- "$program" -h 127.0.0.1 -U postgres "$@"
}

query() { in_postgres psql -XAtq -v ON_ERROR_STOP=1 -c "$1" | tr -d '\r'; }

# What the machine records wrote last, and what it found when it started.
last_record() { vx machine logs "$records" --tail 1 | tr -d '\r'; }
first_record() { vx machine logs "$records" | tr -d '\r' | sed -n 's/^start //p'; }
