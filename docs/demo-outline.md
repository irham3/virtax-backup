# Virtax Backup demo recording outline

Target duration: **2:35** (maximum 3:00). This is a recording plan, not a published video.

Use the actual synthetic two-cluster demonstration or terminal/CI footage from [run 52810386885](https://github.com/irham3/virtax-backup/actions/runs/52810386885), which passed at the changed-block PR head `e31455f` before it merged to main. The run's [backup log](https://github.com/irham3/virtax-backup/actions/runs/52810386885/job/163470331230) and [restore log](https://github.com/irham3/virtax-backup/actions/runs/52810386885/job/163476106596) contain the actual results.

## 0:00–0:20 | Problem

**Show:** a source and destination virtax cluster, then the three synthetic workloads on server A.

**Narration:** “Hi, I'm Irham. What happens if the server running your virtual machines becomes unavailable? I built Virtax Backup to recover those workloads from an encrypted backup stored outside the original cluster.”

## 0:20–0:55 | Backup while workloads run

**Show:** PostgreSQL running pgbench, the records writer, web server, and first backup into an S3-compatible repository.

**Narration:** “Virtax Backup uses disk copies to capture disks while their machines keep running. It stores compressed, encrypted, deduplicated chunks, together with the configuration needed to reconstruct the machines.”

## 0:55–1:20 | Incremental read

**Show:** the second backup's five actual `read=changes` log lines. If adding a text overlay, label the measurement **selected backup reads, excluding full verification**.

**Narration:** “Instead of reading every disk again, the tool uses virtax's frozen-layer maps to identify changed regions. In this test, it selected just 240.75 MiB out of 31.5 GiB of disk capacity. A separate full verification pass checked the result. If the layer history cannot be trusted, it falls back to a full read.”

## 1:20–2:15 | Recovery on a fresh server

**Show:** server B starting with no machines, five restored disks, three reconstructed machines, the original web page and network lookup, records verification, and PostgreSQL recovery/check output.

**Narration:** “Now the original server is no longer needed. A fresh virtax cluster restores all three machines and their five disks. PostgreSQL recovered more than 154,000 committed transactions. The integrity checks passed, and the restored database completed another 100 transactions.”

## 2:15–2:35 | Scope and close

**Show:** public repo, green workflow and the final `PASS` from the actual restore log.

**Narration:** “This demonstrates off-cluster recovery using a real virtax workload on two disposable CI runners. The backup captures disk state, not live memory, and the test uses an S3 emulator. The source code and reproducible workflow are public on GitHub.”

## Recording and hand-in checklist

- Use only synthetic data and the actual run's results. If showing edited or pre-recorded footage, don't present it as an uncut live run.
- Never show the repository encryption key, virtax API key, S3 credentials or private data.
- Don't equate selected incremental reads with total I/O, time saved, or recovery time.
- The CI bucket moves between runners as an artifact; don't depict it as a tested production cloud bucket.
- The scheduling extension in [PR #12](https://github.com/irham3/virtax-backup/pull/12) is separately tested and not merged at the time of this outline. If including it, update the status and show the correct revision; the accelerated timer test does not establish a 15-minute recovery point.
- Check the public repository and video link from a signed-out browser. Verify that the final recording is at most three minutes and that the hand-in uses the intended links. See the [official rules and hand-in](https://virtax.dev/hackathon/).
