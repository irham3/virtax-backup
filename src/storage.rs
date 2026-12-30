//! Where a repository's files are: a folder, or a bucket of an S3-compatible service.

use std::env;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use ureq::Agent;

const TRIES: u32 = 4;
const TIMEOUT: Duration = Duration::from_secs(60);
const SIGNATURE_LIFETIME: Duration = Duration::from_secs(300);
/// Larger than any file a repository has.
const MAX_BODY: u64 = 1 << 30;

/// Keys are relative paths with `/` between their parts. A write is seen whole or not at all.
pub trait Storage: Sync {
    fn read(&self, key: &str) -> Result<Vec<u8>>;
    fn write(&self, key: &str, bytes: &[u8]) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
    /// The keys below `folder`, a key that ends in `/`.
    fn list(&self, folder: &str) -> Result<Vec<String>>;
}

/// `s3://BUCKET[/PREFIX]`, or the path of a folder.
pub fn open(location: &str) -> Result<Box<dyn Storage>> {
    Ok(match location.strip_prefix("s3://") {
        Some(place) => Box::new(S3::from_env(place)?),
        None => Box::new(Folder(location.into())),
    })
}

pub struct Folder(pub PathBuf);

impl Storage for Folder {
    fn read(&self, key: &str) -> Result<Vec<u8>> {
        fs::read(self.0.join(key)).with_context(|| format!("cannot read {key}"))
    }

    fn write(&self, key: &str, bytes: &[u8]) -> Result<()> {
        let path = self.0.join(key);
        let folder = path.parent().context("the path has no folder")?;
        fs::create_dir_all(folder)?;
        let partial = path.with_extension("partial");
        let mut file = File::create(&partial)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&partial, &path)?;
        File::open(folder)?.sync_all()?;
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        fs::remove_file(self.0.join(key)).with_context(|| format!("cannot delete {key}"))
    }

    fn list(&self, folder: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        list_files(&self.0.join(folder), folder, &mut keys)
            .with_context(|| format!("cannot list {folder}"))?;
        Ok(keys)
    }
}

fn list_files(folder: &Path, prefix: &str, keys: &mut Vec<String>) -> Result<()> {
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().context("a file's name is not UTF-8")?;
        if entry.file_type()?.is_dir() {
            list_files(&entry.path(), &format!("{prefix}{name}/"), keys)?;
        } else if !name.ends_with(".partial") {
            keys.push(format!("{prefix}{name}"));
        }
    }
    Ok(())
}

struct S3 {
    bucket: Bucket,
    prefix: String,
    credentials: Credentials,
    agent: Agent,
}

impl S3 {
    fn from_env(place: &str) -> Result<Self> {
        let (name, prefix) = place.split_once('/').unwrap_or((place, ""));
        let prefix = prefix.trim_matches('/');
        let region = env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let endpoint = env::var("AWS_ENDPOINT_URL")
            .unwrap_or_else(|_| format!("https://s3.{region}.amazonaws.com"));
        let endpoint = endpoint
            .parse()
            .context("AWS_ENDPOINT_URL is not an address")?;
        let secret = |name| env::var(name).with_context(|| format!("{name} is not set"));
        Ok(Self {
            bucket: Bucket::new(endpoint, UrlStyle::Path, name.to_owned(), region)?,
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
            credentials: Credentials::new(
                secret("AWS_ACCESS_KEY_ID")?,
                secret("AWS_SECRET_ACCESS_KEY")?,
            ),
            agent: Agent::config_builder()
                .timeout_global(Some(TIMEOUT))
                .build()
                .into(),
        })
    }

    fn object(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }
}

impl Storage for S3 {
    fn read(&self, key: &str) -> Result<Vec<u8>> {
        let object = self.object(key);
        let action = self.bucket.get_object(Some(&self.credentials), &object);
        let url = action.sign(SIGNATURE_LIFETIME);
        with_retries(|| {
            let mut answer = self.agent.get(url.as_str()).call()?;
            answer
                .body_mut()
                .with_config()
                .limit(MAX_BODY)
                .read_to_vec()
        })
        .with_context(|| format!("cannot read {key}"))
    }

    fn write(&self, key: &str, bytes: &[u8]) -> Result<()> {
        let object = self.object(key);
        let action = self.bucket.put_object(Some(&self.credentials), &object);
        let url = action.sign(SIGNATURE_LIFETIME);
        with_retries(|| self.agent.put(url.as_str()).send(bytes))
            .with_context(|| format!("cannot write {key}"))?;
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        let object = self.object(key);
        let action = self.bucket.delete_object(Some(&self.credentials), &object);
        let url = action.sign(SIGNATURE_LIFETIME);
        with_retries(|| self.agent.delete(url.as_str()).call())
            .with_context(|| format!("cannot delete {key}"))?;
        Ok(())
    }

    fn list(&self, folder: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
            action.with_prefix(self.object(folder));
            if let Some(next) = &next {
                action.with_continuation_token(next.as_str());
            }
            let url = action.sign(SIGNATURE_LIFETIME);
            let text = with_retries(|| {
                let mut answer = self.agent.get(url.as_str()).call()?;
                answer.body_mut().read_to_string()
            })
            .with_context(|| format!("cannot list {folder}"))?;
            let page = ListObjectsV2::parse_response(&text)
                .map_err(|error| anyhow!("cannot read the list of {folder}: {error}"))?;
            for object in page.contents {
                let key = object.key.strip_prefix(&self.prefix);
                keys.push(
                    key.context("the list has a key of another repository")?
                        .to_owned(),
                );
            }
            match page.next_continuation_token {
                None => return Ok(keys),
                token => {
                    ensure!(token != next, "the list of {folder} does not go on");
                    next = token;
                }
            }
        }
    }
}

/// An answer that says the request itself is wrong is final. Everything else may pass.
fn with_retries<T>(mut request: impl FnMut() -> Result<T, ureq::Error>) -> Result<T> {
    let mut tried = 1;
    loop {
        match request() {
            Ok(answer) => return Ok(answer),
            Err(ureq::Error::StatusCode(code)) if code < 500 && code != 429 => {
                return Err(anyhow!("the storage answered {code}"));
            }
            Err(error) if tried == TRIES => {
                return Err(anyhow!("{error}, after {TRIES} tries"));
            }
            Err(_) => thread::sleep(Duration::from_millis(250 << tried)),
        }
        tried += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_that_may_pass_is_tried_again_and_a_refusal_is_not() {
        let mut calls = 0;
        let answer = with_retries(|| {
            calls += 1;
            if calls == 1 {
                Err(ureq::Error::StatusCode(503))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(answer.unwrap(), 2);

        let mut calls = 0;
        let refused: Result<()> = with_retries(|| {
            calls += 1;
            Err(ureq::Error::StatusCode(403))
        });
        assert!(refused.is_err());
        assert_eq!(calls, 1);
    }
}
