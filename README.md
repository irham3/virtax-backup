# virtax-backup

Encrypted backups of [virtax](https://virtax.dev) disks, kept outside the cluster and restored into another one.

**Status: a first test.** It backs up one disk while a machine writes to it, and restores it on a second server.
Machine memory, schedules and object storage are not in it yet.

## What the test does

[The workflow](.github/workflows/backup-restore.yml) uses two GitHub-hosted runners, each with a virtax cluster of its own:

1. **Server A** runs a machine that keeps writing numbered records to a disk. `vbackup` stores the disk twice, 10 seconds or more apart. Server A is then thrown away.
2. **Server B** starts with no disks. It restores the second snapshot and compares every byte with a SHA-256 taken on server A.
3. A new machine mounts the restored disk. Every record written before the copy has to be there, and the disk has to take new writes.

## How it works

The disk is copied with `vx disk copy`, so its machine keeps running. The copy is what the disk held at that instant, as after a power cut.
A second machine reads the copy, and `vbackup` cuts it into chunks of 256 KiB. It compresses and encrypts each chunk (zstd, XChaCha20-Poly1305) and keeps equal chunks once.

Every backup reads the whole disk, though it stores only the chunks that changed.

The key is 32 random bytes in `VBACKUP_KEY`, such as from `openssl rand -hex 32`. **Without it a backup cannot be restored.**
Someone who holds the repository but not the key can still see the snapshots' names and how many chunks there are, with their sizes.

## Run it

On GitHub: fork the repository, add the secret `VBACKUP_KEY`, then **Actions → Backup and restore → Run workflow**.

On two disposable x86-64 Linux servers with KVM, kernel 6.17 or later, `jq`, Rust and `sudo` without a password:

```bash
cargo build --release && scripts/virtax-up.sh
export VBACKUP_KEY=...                 # the same on both servers
scripts/backup.sh repository facts     # on server A; copy both to server B
scripts/restore.sh repository facts    # on server B
```

`virtax-up.sh` changes the server's SSH, sysctl and iptables settings, and does not undo it.
