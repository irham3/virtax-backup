#!/usr/bin/env bash
# Starts an S3 server that keeps its files in FOLDER, with a bucket named backups.
# Usage: s3-up.sh FOLDER
# On GitHub Actions the steps after it find the server through their environment.
set -euo pipefail
mkdir -p "$1/objects/backups" "$1/metadata"
folder=$(realpath "$1")
image=versity/versitygw:v1.12.0@sha256:6c597c8e9f7aa4ea25ebc1c414349949d1b385a08eac84705e1ec2a876bb8158

# The server lives as long as the runner, and so do its keys.
settings=$(mktemp)
cat > "$settings" <<SETTINGS
AWS_ENDPOINT_URL=http://127.0.0.1:7070
AWS_ACCESS_KEY_ID=$(openssl rand -hex 10)
AWS_SECRET_ACCESS_KEY=$(openssl rand -hex 20)
SETTINGS
set -a
# shellcheck source=/dev/null
source "$settings"
set +a

ROOT_ACCESS_KEY=$AWS_ACCESS_KEY_ID ROOT_SECRET_KEY=$AWS_SECRET_ACCESS_KEY \
  docker run --detach --name s3 --user "$(id -u):$(id -g)" --publish 127.0.0.1:7070:7070 \
  --env ROOT_ACCESS_KEY --env ROOT_SECRET_KEY --volume "$folder:/data" \
  "$image" --port :7070 posix --sidecar /data/metadata /data/objects

for _ in $(seq 30); do
  if curl --silent --output /dev/null "$AWS_ENDPOINT_URL"; then
    echo "::add-mask::$AWS_SECRET_ACCESS_KEY"
    cat "$settings" >> "${GITHUB_ENV:-/dev/stdout}"
    exit
  fi
  sleep 1
done
docker logs s3 >&2
exit 1
