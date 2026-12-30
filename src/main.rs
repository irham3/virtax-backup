mod cluster;
mod helper;
mod layers;
mod repository;
mod run;
mod storage;

use std::env;
use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, bail};
use repository::{Keys, Repository};

const USAGE: &str = "usage:
  vbackup backup REPOSITORY [--tag TAG] [--verify]   back up every machine that has TAG
  vbackup restore REPOSITORY [RUN] [--verify]        make the machines of a run again
  vbackup list REPOSITORY                            show the runs, the oldest first
  vbackup check REPOSITORY                           read and verify all that the runs need
  vbackup prune REPOSITORY --keep N                  delete all but the N newest runs

TAG is backup and RUN is the newest one unless given. With --verify every disk is read once
more and compared.

REPOSITORY is a folder, or s3://BUCKET[/PREFIX] on any S3-compatible service.
The cluster is the one that `vx` finds.

VBACKUP_KEY holds the repository's key: 32 bytes as 64 hexadecimal digits.
A bucket also needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, and takes
AWS_REGION and AWS_ENDPOINT_URL.";

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    let given = args.len();
    args.retain(|arg| *arg != "--verify");
    let verify = args.len() < given;
    let [command, location, rest @ ..] = &args[..] else {
        bail!(USAGE);
    };
    // A prune would delete what a backup beside it counts on, and two runs clear each other away.
    let _alone = alone()?;
    let repository = || open(location);
    match (*command, rest) {
        ("backup", []) => run::backup(&repository()?, "backup", verify),
        ("backup", ["--tag", tag]) => run::backup(&repository()?, tag, verify),
        ("restore", []) => run::restore(&repository()?, None, verify),
        ("restore", [name]) => run::restore(&repository()?, Some(name), verify),
        ("list", []) => run::list(&repository()?),
        ("check", []) => run::check(&repository()?),
        ("prune", ["--keep", keep]) => {
            let keep = keep.parse().context("N is not a number")?;
            run::prune(&repository()?, keep)
        }
        _ => bail!(USAGE),
    }
}

fn open(location: &str) -> Result<Repository> {
    let key = env::var("VBACKUP_KEY").context("VBACKUP_KEY is not set")?;
    Ok(Repository::new(
        storage::open(location)?,
        Keys::from_hex(&key)?,
    ))
}

/// The lock goes with the file it returns.
fn alone() -> Result<File> {
    let folder = env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run".to_owned());
    let path = Path::new(&folder).join("vbackup.lock");
    let lock = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    lock.try_lock()
        .context("another vbackup works on this server")?;
    Ok(lock)
}
