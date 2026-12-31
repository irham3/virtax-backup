# Virtax Backup

Encrypted, deduplicated backups for [virtax](https://virtax.dev), designed to recover workloads on a different cluster when the original cluster is no longer available.

Virtax Backup is a Rust CLI (`vbackup`). It backs up tagged virtual machines while they are running, stores encrypted disk snapshots outside the source cluster, and reconstructs their disks, machines and supported network configuration on a fresh cluster.

Built during the Virtax Holiday Hackathon.

## What it does

- **Off-cluster storage:** keep backups in a local repository or an S3-compatible bucket.
- **Machine-level recovery:** back up tagged machines, including boot and data disks, and retain the configuration needed to recreate supported workloads.
- **Incremental disk reads:** use virtax's frozen-layer maps to identify data written or discarded since the previous backup. Fall back to a full read when the change map cannot be trusted.
- **Encrypted, deduplicated storage:** split disks into 256 KiB chunks, compress with zstd, encrypt with XChaCha20-Poly1305, and reuse chunks identified by a keyed BLAKE3 hash. Zero-filled chunks do not need to be stored.
- **Verification and retention:** list backup runs, verify repository contents, optionally compare reconstructed disks byte-for-byte, and prune older runs explicitly.

## Why virtax?

The backup uses `vx disk copy` to capture a disk while its machine continues running. A copy freezes the top layer of the disk. Where the worker's storage format and layer history are understood, those frozen-layer maps reveal which ranges need to be read again.

```text
Source virtax cluster
  └─ Tagged machines
       └─ Frozen disk copies
            └─ vbackup: read, deduplicate, compress, encrypt
                 └─ Independent backup repository (folder or S3)
                      └─ vbackup restore
                           └─ Destination virtax cluster
```

## Tested recovery

The [end-to-end GitHub Actions run](https://github.com/irham3/virtax-backup/actions/runs/52810386885) uses two independent virtax clusters on GitHub-hosted Linux runners. It runs a web server, a continuously writing records workload and PostgreSQL 18.7 under pgbench on server A, then restores them onto a blank server B.

The S3-compatible test uses VersityGW. Its stored bucket is transferred as a GitHub Actions artifact between runners, rather than using a production cloud storage account.

| Check | Observed result |
| --- | --- |
| Machines and disks | 3 machines, 5 disks restored |
| Web workload | Original page, address and internal hostname restored |
| Records workload | All 48,444 records known before the copy recovered; 48,966 present at restart; new writes succeed |
| PostgreSQL | 151,364 transactions known before the copy; 154,658 present after recovery |
| Database integrity | Balance checks and `pg_amcheck` passed |
| Continued operation | 100 additional PostgreSQL transactions completed |
| Incremental read | 240.75 MiB selected for backup across disks totaling 31.5 GiB |

The incremental read figure measures the backup's selected data reads in this fixture, not total I/O or recovery time. The separate `--verify` pass reads complete disks again. It is not a general performance benchmark.

The same run passed Rust formatting, Clippy, unit tests, ShellCheck and release builds. See the [backup log](https://github.com/irham3/virtax-backup/actions/runs/52810386885/job/163470331230) and [restore log](https://github.com/irham3/virtax-backup/actions/runs/52810386885/job/163476106596).

## Run the demonstration

### Reproduce the two-cluster test in GitHub Actions

1. Fork this repository.
2. Generate a 32-byte random repository key using `openssl rand -hex 32`. Store it as the GitHub Actions repository secret `VBACKUP_KEY`. Keep the key private.
3. In your fork, open **Actions → Backup and restore → Run workflow**.
4. Inspect the backup and restore jobs. The final restore job should report `PASS`.

The workflow provisions disposable Ubuntu runners and pinned virtax and S3-emulator versions. It uses synthetic data only.

### Use the CLI on an existing virtax cluster

Build the Rust binary (the command examples below assume `vbackup` is on your PATH; otherwise use `./target/release/vbackup`):

```bash
cargo build --locked --release
```

Configure `vx` with access to the source cluster, tag the intended machines with `backup`, and provide the 64-character hexadecimal key through `VBACKUP_KEY` in the execution environment. Run with appropriate permissions to access virtax worker storage if using changed-block reads. The test harness runs `vbackup` with sudo while preserving the configured environment. Protect the API key and the repository key; do not put them in the repository or terminal recordings.

```text
vbackup backup REPOSITORY [--tag TAG] [--verify]
vbackup list REPOSITORY
vbackup check REPOSITORY
vbackup restore REPOSITORY [RUN] [--verify]
vbackup prune REPOSITORY --keep N
```

Here, `REPOSITORY` is a folder or `s3://BUCKET/PREFIX`. S3 access uses `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optional `AWS_REGION` / `AWS_ENDPOINT_URL` environment variables.

Use the same backup repository and encryption key on a separate destination cluster for restoration. The default run is the newest available run. Only prune when the intended retention has been confirmed; old backup runs are deleted.

The repository also contains `scripts/virtax-up.sh` for the disposable x86-64 Linux/KVM test environment (kernel 6.17+, Rust, jq and passwordless sudo). It changes SSH, sysctl and iptables settings and has no uninstall. Do not run it on an existing production server.

## What was built for the hackathon

- Encrypted chunk repository and cross-cluster disk recovery ([#2](https://github.com/irham3/virtax-backup/pull/2)).
- PostgreSQL recovery test under continuous writes ([#4](https://github.com/irham3/virtax-backup/pull/4)).
- S3-compatible backup storage ([#6](https://github.com/irham3/virtax-backup/pull/6)).
- Whole-machine backup and supported network reconstruction ([#8](https://github.com/irham3/virtax-backup/pull/8)).
- Changed-block reads, verification and conservative full-read fallback ([#10](https://github.com/irham3/virtax-backup/pull/10)).

A systemd scheduling and retention extension is in [PR #12](https://github.com/irham3/virtax-backup/pull/12). Its [separate CI run](https://github.com/irham3/virtax-backup/actions/runs/52812340622) passed, but this is not part of the merged main-branch feature set yet.

## Current limitations

- Crash-style disk snapshots, not live-memory checkpointing, application-consistent or atomic multi-volume snapshots, or point-in-time database recovery.
- Changed-block reads depend on the supported virtax worker storage format and layer history. Unknown layouts, restarts, migrations or unavailable change information may require a full read.
- Machines using secrets or guest services require manual reconstruction; the tool restores their disks and reports that the machine could not be recreated automatically.
- The encryption key is required for recovery. A backup storage operator can still observe object names, counts, and sizes.
- The test does not establish production reliability, guaranteed RPO/RTO, cloud-provider compatibility beyond S3-compatible testing, or an external security audit.

## Status

Hackathon prototype. Test with disposable workloads and keep an independent backup before relying on it for real data.
