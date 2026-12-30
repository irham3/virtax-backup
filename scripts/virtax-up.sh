#!/usr/bin/env bash
# Installs a single-node virtax on this server and leaves its address and key in .virtax/env.
# It changes ssh, sysctl and iptables and has no uninstall: use a disposable server.
set -euo pipefail

version=0.1.27
release=https://storage.googleapis.com/virtax-releases/releases/$version
installer=virtax-install-linux-x86_64
vx_archive=vx-linux-x86_64.tar.gz

uname -r
ls -l /dev/kvm
read -r card address < <(ip -4 -json route get 1.1.1.1 | jq -r '.[0] | "\(.dev) \(.prefsrc)"')

umask 077
mkdir -p .virtax ~/.ssh
[ -f ~/.ssh/id_ed25519 ] || ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/id_ed25519
cat ~/.ssh/id_ed25519.pub >> ~/.ssh/authorized_keys
chmod go-w ~
sudo systemctl start ssh
ssh-keyscan -H "$address" >> ~/.ssh/known_hosts 2>/dev/null
ssh -o BatchMode=yes "$USER@$address" 'sudo -n true'

# Docker on the runner drops forwarded packets, the machines' among them.
sudo sysctl -qw net.ipv4.conf.all.rp_filter=2
sudo iptables -I FORWARD -s 10.64.0.0/10 -j ACCEPT
sudo iptables -I FORWARD -d 10.64.0.0/10 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT

cd .virtax
curl -fsSL --retry 3 -O "$release/$installer" -O "$release/$vx_archive"
# Kept here and not downloaded, so a changed file at the release's address is refused.
sha256sum -c <<SUMS
8effa1890d49fe3a1490805761eccfdb0b20040fc9b2c67538a7976b8d211bdd  $installer
ca399501fcf9b8364fad522534290d08935079ad369d5fa97fb0ba3e8ff4679a  $vx_archive
SUMS
chmod +x "$installer"
"./$installer" init --example single-node
sed -i \
  -e "s/ubuntu@192\.0\.2\.10/$USER@$address/" \
  -e "s/192\.0\.2\.10/$address/g" \
  -e "s/^outside = .*/outside = \"$card\"/" \
  -e "s/^version = \"latest\"/version = \"$version\"/" cluster.toml
grep -nE '^\[release\]|version = ' cluster.toml
"./$installer" up cluster.toml

mkdir -p ~/.local/bin
tar -xzf "$vx_archive" -C ~/.local/bin vx
key=$(cat .virtax-state/api-key)
[ -z "${GITHUB_ACTIONS:-}" ] || echo "::add-mask::$key"
cat > ./env <<ENV
export PATH="\$HOME/.local/bin:\$PATH"
export VIRTAX_API=$address
export VIRTAX_API_KEY=$key
ENV
# shellcheck source=/dev/null
source ./env
vx node list
