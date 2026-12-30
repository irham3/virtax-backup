mod repository;
mod storage;

use std::env;
use std::io::{self, BufWriter, Write};

use anyhow::{Context, Result, bail};
use repository::{Keys, Repository};

const USAGE: &str = "usage:
  vbackup store REPOSITORY SNAPSHOT SIZE   read a disk of SIZE bytes from standard input
  vbackup load REPOSITORY SNAPSHOT         write a disk to standard output

REPOSITORY is a folder, or s3://BUCKET[/PREFIX] on any S3-compatible service.

VBACKUP_KEY holds the repository's key: 32 bytes as 64 hexadecimal digits.
A bucket also needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, and takes
AWS_REGION and AWS_ENDPOINT_URL.";

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["store", repository, snapshot, size] => {
            let size = size.parse().context("SIZE is not a number of bytes")?;
            let stored = open(repository)?.store(snapshot, size, &mut io::stdin().lock())?;
            eprintln!(
                "snapshot={snapshot} disk_bytes={size} chunks={} new_chunks={} new_bytes={}",
                stored.chunks, stored.new_chunks, stored.new_bytes
            );
        }
        ["load", repository, snapshot] => {
            let mut output = BufWriter::new(io::stdout().lock());
            open(repository)?.load(snapshot, &mut output)?;
            output.flush()?;
        }
        _ => bail!(USAGE),
    }
    Ok(())
}

fn open(location: &str) -> Result<Repository> {
    let key = env::var("VBACKUP_KEY").context("VBACKUP_KEY is not set")?;
    Ok(Repository::new(
        storage::open(location)?,
        Keys::from_hex(&key)?,
    ))
}
