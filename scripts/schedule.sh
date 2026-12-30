#!/usr/bin/env bash
# Installs the systemd units on this server, and waits for the timer to make a backup.
# Usage: schedule.sh REPOSITORY KEEP
set -euo pipefail
# shellcheck source=/dev/null
source .virtax/env

sudo install target/release/vbackup "$(command -v vx)" /usr/local/bin/
sudo install -m 644 systemd/vbackup.service systemd/vbackup.timer /etc/systemd/system/
sudo install -m 600 /dev/null /etc/vbackup.env
sudo tee /etc/vbackup.env > /dev/null <<SETTINGS
VBACKUP_REPOSITORY=$1
VBACKUP_KEEP=$2
VBACKUP_KEY=$VBACKUP_KEY
VIRTAX_API=$VIRTAX_API
VIRTAX_API_KEY=$VIRTAX_API_KEY
AWS_ENDPOINT_URL=$AWS_ENDPOINT_URL
AWS_ACCESS_KEY_ID=$AWS_ACCESS_KEY_ID
AWS_SECRET_ACCESS_KEY=$AWS_SECRET_ACCESS_KEY
SETTINGS

# The test does not wait for the next quarter of an hour.
sudo mkdir -p /etc/systemd/system/vbackup.timer.d
printf '[Timer]\nOnActiveSec=1s\nAccuracySec=1s\n' |
  sudo tee /etc/systemd/system/vbackup.timer.d/test.conf > /dev/null
sudo systemctl daemon-reload
sudo systemctl start vbackup.timer

ended() { [ -n "$(systemctl show vbackup.service --property ExecMainExitTimestamp --value)" ] &&
  [ "$(systemctl show vbackup.service --property ActiveState --value)" != activating ]; }
for _ in $(seq 300); do
  ! ended || break
  sleep 1
done
# systemd forgets how the service ended once its timer is stopped.
result=$(ended && systemctl show vbackup.service --property Result --value) || result="no end"
sudo systemctl stop vbackup.timer
sudo journalctl --unit vbackup.service --no-pager --output cat
[ "$result" = success ]
