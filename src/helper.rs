//! A small machine that reads and writes disks for vbackup, from inside the cluster.

use std::io::{BufWriter, Write};
use std::mem;
use std::ops::Range;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;

use anyhow::{Context, Result, anyhow, ensure};

use crate::cluster::{Words, disks_tagged, machines_tagged, made, patiently, vx};

/// Marks what vbackup makes for itself, so that a later run can clear it away.
pub const OWN_TAG: &str = "vbackup-own";
/// The block that has the disk at hand. Its name is the serial number that the machine sees.
const BLOCK: &str = "disk";
const IMAGE: &str = "docker.io/library/busybox:1.37";

const FIND_DEVICE: &str = r#"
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
exit 1"#;

const READ_BLOCK: u64 = 256 * 1024;
/// Reads pairs of an offset and a count of 256 KiB blocks, and writes what the disk has there.
const READ_DISK: &str = r#"
while read -r at count; do
  dd if="$1" bs=262144 count="$count" skip="$at" iflag=skip_bytes,fullblock 2>/dev/null || exit
done"#;

/// Reads pairs of an offset and a length, each followed by so many bytes for that place.
/// A new disk is not empty, since it has a file system, so what it has goes first.
const WRITE_DISK: &str = r#"
blkdiscard "$1" || exit
while read -r at length; do
  dd of="$1" bs="$length" count=1 seek="$at" iflag=fullblock oflag=seek_bytes conv=notrunc 2>/dev/null || exit
done
sync"#;

pub struct Helper {
    id: String,
}

impl Helper {
    pub fn start() -> Result<Self> {
        clear_away()?;
        let own = ["--name=vbackup", &format!("--tag={OWN_TAG}")].map(str::to_owned);
        let boot = made(&[&["disk", "from-image", IMAGE].map(str::to_owned), &own[..]].concat())?;
        vx(&["disk", "wait", &boot])?;
        let id = made(
            &[
                &["machine", "create", &boot].map(str::to_owned),
                &own[..],
                &["--", "sleep", "2147483647"].map(str::to_owned),
            ]
            .concat(),
        )?;
        let helper = Self { id };
        vx(&["machine", "wait", &helper.id, "running"])?;
        Ok(helper)
    }

    /// Attaches the disk for as long as `work` takes, which gets its device.
    pub fn with_disk<T>(&self, disk: &str, work: impl FnOnce(&str) -> Result<T>) -> Result<T> {
        patiently(|| vx(&["machine", "plug", &self.id, "block", BLOCK, disk]))?;
        let device = vx(&[
            "machine",
            "exec",
            &self.id,
            "--",
            "sh",
            "-c",
            FIND_DEVICE,
            "sh",
            BLOCK,
        ])?;
        let result = work(device.trim())?;
        vx(&["machine", "unplug", &self.id, BLOCK])?;
        Ok(result)
    }

    /// Gives `work` the bytes of the device at `places`, one after another.
    /// They are only good if the command ends well too.
    pub fn read<T>(
        &self,
        device: &str,
        places: impl Iterator<Item = Range<u64>>,
        work: impl FnOnce(&mut ChildStdout) -> Result<T>,
    ) -> Result<T> {
        let asked: String = places
            .map(|it| {
                format!(
                    "{} {}\n",
                    it.start,
                    (it.end - it.start).div_ceil(READ_BLOCK)
                )
            })
            .collect();
        let words = [
            "machine", "exec", &self.id, "--input", "--", "sh", "-c", READ_DISK, "sh", device,
        ];
        let mut running = Running::start(&words, Stdio::piped(), Stdio::piped())?;
        let mut input = running.0.stdin.take().context("vx has no input")?;
        let mut output = running.0.stdout.take().context("vx has no output")?;
        // A long list does not fit in the pipe before the first answer has to be read.
        let asking = thread::spawn(move || input.write_all(asked.as_bytes()));
        let result = work(&mut output)?;
        running.end()?;
        asking
            .join()
            .map_err(|_| anyhow!("the list was not sent"))??;
        Ok(result)
    }

    pub fn write(&self, device: &str) -> Result<DiskWriter> {
        let words = [
            "machine", "exec", &self.id, "--input", "--", "sh", "-c", WRITE_DISK, "sh", device,
        ];
        let mut running = Running::start(&words, Stdio::piped(), Stdio::null())?;
        let input = running.0.stdin.take().context("vx has no input")?;
        Ok(DiskWriter {
            running,
            input: BufWriter::with_capacity(1 << 20, input),
        })
    }

    pub fn remove(self) -> Result<()> {
        // Nothing is left for the drop to do.
        mem::forget(self);
        clear_away()
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // What this leaves, the next run clears away.
        let _ = clear_away();
    }
}

fn clear_away() -> Result<()> {
    for machine in machines_tagged(OWN_TAG)? {
        vx(&["machine", "stop", &machine.id, "--force", "--wait"])?;
        vx(&["machine", "remove", &machine.id])?;
    }
    for disk in disks_tagged(OWN_TAG)? {
        patiently(|| vx(&["disk", "remove", &disk.id]))?;
    }
    Ok(())
}

/// Copies the disk as it is at this moment, and marks the copy as vbackup's own.
pub fn copy_disk(disk: &str) -> Result<String> {
    let mut words = Words(vec!["disk".into(), "copy".into(), disk.into()]);
    words.flag("--name", "vbackup");
    words.flag("--tag", OWN_TAG);
    made(&words.0)
}

struct Running(Child);

impl Running {
    fn start(words: &[&str], input: Stdio, output: Stdio) -> Result<Self> {
        let mut command = Command::new("vx");
        command.args(words).stdin(input).stdout(output);
        Ok(Self(command.spawn().context("cannot run vx")?))
    }

    fn end(mut self) -> Result<()> {
        let status = self.0.wait()?;
        ensure!(status.success(), "vx machine exec failed: {status}");
        Ok(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Does nothing to a command that has ended.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct DiskWriter {
    running: Running,
    input: BufWriter<ChildStdin>,
}

impl DiskWriter {
    pub fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        writeln!(self.input, "{offset} {}", data.len())?;
        self.input.write_all(data)?;
        Ok(())
    }

    /// Waits until the disk has all of it.
    pub fn end(self) -> Result<()> {
        drop(self.input.into_inner()?);
        self.running.end()
    }
}
