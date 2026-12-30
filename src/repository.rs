use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

const CHUNK_SIZE: usize = 256 * 1024;
const NONCE_SIZE: usize = 24;
const ID_SIZE: usize = 32;
const SIZE_FIELD: usize = 8;

type ChunkId = [u8; ID_SIZE];

pub struct Keys {
    cipher: XChaCha20Poly1305,
    /// Chunk ids are keyed, so whoever holds the repository cannot test it for known data.
    id_key: [u8; 32],
}

impl Keys {
    pub fn from_hex(text: &str) -> Result<Self> {
        let mut master = [0; 32];
        hex::decode_to_slice(text.trim(), &mut master)
            .map_err(|_| anyhow!("VBACKUP_KEY is not 64 hexadecimal digits"))?;
        let cipher_key = blake3::derive_key("vbackup 2026-12 encryption", &master);
        Ok(Self {
            cipher: XChaCha20Poly1305::new(&cipher_key.into()),
            id_key: blake3::derive_key("vbackup 2026-12 chunk id", &master),
        })
    }

    fn id(&self, chunk: &[u8]) -> ChunkId {
        *blake3::keyed_hash(&self.id_key, chunk).as_bytes()
    }

    /// `label` binds the sealed bytes to their place, so files cannot be swapped unnoticed.
    fn seal(&self, label: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0; NONCE_SIZE];
        getrandom::fill(&mut nonce).map_err(|error| anyhow!("no random bytes: {error}"))?;
        let payload = Payload {
            msg: plain,
            aad: label,
        };
        let sealed = self
            .cipher
            .encrypt(&XNonce::from(nonce), payload)
            .map_err(|_| anyhow!("encryption failed"))?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    fn open(&self, label: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
        let (nonce, text) = sealed
            .split_first_chunk::<NONCE_SIZE>()
            .context("the file is cut short")?;
        let payload = Payload {
            msg: text,
            aad: label,
        };
        self.cipher
            .decrypt(&XNonce::from(*nonce), payload)
            .map_err(|_| anyhow!("wrong key, or the file was changed"))
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Stored {
    pub chunks: u64,
    pub new_chunks: u64,
    pub new_bytes: u64,
}

pub struct Repository {
    root: PathBuf,
    keys: Keys,
}

impl Repository {
    pub fn new(root: impl Into<PathBuf>, keys: Keys) -> Self {
        Self {
            root: root.into(),
            keys,
        }
    }

    /// Reads exactly `size` bytes. The snapshot appears only after all of its chunks are kept.
    pub fn store(&self, name: &str, size: u64, input: &mut impl Read) -> Result<Stored> {
        let snapshot = self.snapshot_path(name)?;
        ensure!(!snapshot.exists(), "the snapshot {name} exists already");

        let mut stored = Stored::default();
        let mut manifest = size.to_le_bytes().to_vec();
        let mut buffer = vec![0; CHUNK_SIZE];
        let mut left = size;
        while left > 0 {
            let length = usize::try_from(left).map_or(CHUNK_SIZE, |left| left.min(CHUNK_SIZE));
            let chunk = &mut buffer[..length];
            input
                .read_exact(chunk)
                .with_context(|| format!("the disk ended {left} bytes early"))?;
            let id = self.keys.id(chunk);
            if let Some(bytes) = self.keep_chunk(&id, chunk)? {
                stored.new_chunks += 1;
                stored.new_bytes += bytes;
            }
            manifest.extend_from_slice(&id);
            stored.chunks += 1;
            left -= length as u64;
        }
        ensure!(
            input.read(&mut [0])? == 0,
            "the disk is larger than {size} bytes"
        );

        write_whole(
            &snapshot,
            &self.keys.seal(&snapshot_label(name), &manifest)?,
        )?;
        Ok(stored)
    }

    pub fn load(&self, name: &str, output: &mut impl Write) -> Result<()> {
        let sealed = fs::read(self.snapshot_path(name)?)
            .with_context(|| format!("cannot read the snapshot {name}"))?;
        let manifest = self
            .keys
            .open(&snapshot_label(name), &sealed)
            .with_context(|| format!("cannot open the snapshot {name}"))?;
        let (size, ids) = manifest
            .split_first_chunk::<SIZE_FIELD>()
            .context("the snapshot is cut short")?;
        let (ids, rest) = ids.as_chunks::<ID_SIZE>();
        ensure!(rest.is_empty(), "the snapshot is cut short");

        let mut written = 0;
        // The disk's empty space is one chunk repeated, so the last one read is worth keeping.
        let mut last: Option<(&ChunkId, Vec<u8>)> = None;
        for id in ids {
            let chunk = match last.take() {
                Some((kept, chunk)) if kept == id => chunk,
                _ => self.read_chunk(id)?,
            };
            output.write_all(&chunk)?;
            written += chunk.len() as u64;
            last = Some((id, chunk));
        }
        ensure!(
            written == u64::from_le_bytes(*size),
            "the snapshot's size is wrong"
        );
        Ok(())
    }

    /// Returns the bytes written, or `None` when the repository holds the chunk already.
    fn keep_chunk(&self, id: &ChunkId, chunk: &[u8]) -> Result<Option<u64>> {
        let path = self.chunk_path(id);
        if path.exists() {
            return Ok(None);
        }
        let sealed = self.keys.seal(id, &zstd::bulk::compress(chunk, 3)?)?;
        write_whole(&path, &sealed)?;
        Ok(Some(sealed.len() as u64))
    }

    fn read_chunk(&self, id: &ChunkId) -> Result<Vec<u8>> {
        let name = hex::encode(id);
        let sealed =
            fs::read(self.chunk_path(id)).with_context(|| format!("cannot read chunk {name}"))?;
        let packed = self
            .keys
            .open(id, &sealed)
            .with_context(|| format!("cannot open chunk {name}"))?;
        let chunk = zstd::bulk::decompress(&packed, CHUNK_SIZE)?;
        ensure!(self.keys.id(&chunk) == *id, "chunk {name} holds other data");
        Ok(chunk)
    }

    fn chunk_path(&self, id: &ChunkId) -> PathBuf {
        let name = hex::encode(id);
        self.root.join("chunks").join(&name[..2]).join(name)
    }

    fn snapshot_path(&self, name: &str) -> Result<PathBuf> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        if name.is_empty() || !name.chars().all(allowed) {
            bail!("a snapshot's name has only letters, digits, - and _");
        }
        Ok(self.root.join("snapshots").join(name))
    }
}

fn snapshot_label(name: &str) -> Vec<u8> {
    format!("snapshot {name}").into_bytes()
}

/// A crash leaves the old state or the whole file, never a part of it.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("the path has no folder")?;
    fs::create_dir_all(folder)?;
    let partial = path.with_extension("partial");
    let mut file = File::create(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&partial, path)?;
    File::open(folder)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("vbackup-{name}-{}", std::process::id()));
            match fs::remove_dir_all(&path) {
                Err(error) if error.kind() != ErrorKind::NotFound => panic!("{error}"),
                _ => Self(path),
            }
        }

        fn repository(&self, key: &str) -> Repository {
            Repository::new(&self.0, Keys::from_hex(&key.repeat(32)).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn disk() -> Vec<u8> {
        let mut disk = vec![0; 5 * CHUNK_SIZE + 512];
        disk[CHUNK_SIZE] = 1;
        disk
    }

    #[test]
    fn a_second_snapshot_keeps_only_what_changed() {
        let scratch = Scratch::new("changed");
        let repository = scratch.repository("ab");
        let first = disk();
        let mut second = first.clone();
        second[3 * CHUNK_SIZE] = 2;

        let size = first.len() as u64;
        let stored = repository
            .store("first", size, &mut first.as_slice())
            .unwrap();
        assert_eq!((stored.chunks, stored.new_chunks), (6, 3));
        let stored = repository
            .store("second", size, &mut second.as_slice())
            .unwrap();
        assert_eq!(stored.new_chunks, 1);

        for (name, disk) in [("first", first), ("second", second)] {
            let mut restored = Vec::new();
            repository.load(name, &mut restored).unwrap();
            assert!(restored == disk);
        }
    }

    #[test]
    fn a_disk_of_another_size_makes_no_snapshot() {
        let scratch = Scratch::new("size");
        let repository = scratch.repository("ab");
        let disk = disk();
        for size in [disk.len() as u64 + 1, disk.len() as u64 - 1] {
            assert!(repository.store("bad", size, &mut disk.as_slice()).is_err());
            assert!(!scratch.0.join("snapshots/bad").exists());
        }
    }

    #[test]
    fn a_wrong_key_or_a_swapped_chunk_is_refused() {
        let scratch = Scratch::new("refused");
        let repository = scratch.repository("ab");
        let disk = disk();
        repository
            .store("one", disk.len() as u64, &mut disk.as_slice())
            .unwrap();
        assert!(
            scratch
                .repository("cd")
                .load("one", &mut Vec::new())
                .is_err()
        );

        let empty = repository.chunk_path(&repository.keys.id(&disk[..CHUNK_SIZE]));
        let filled = repository.chunk_path(&repository.keys.id(&disk[CHUNK_SIZE..2 * CHUNK_SIZE]));
        fs::copy(empty, filled).unwrap();
        assert!(repository.load("one", &mut Vec::new()).is_err());
    }

    #[test]
    fn a_name_cannot_leave_the_repository() {
        let scratch = Scratch::new("name");
        assert!(
            scratch
                .repository("ab")
                .store("../out", 0, &mut [].as_slice())
                .is_err()
        );
    }
}
