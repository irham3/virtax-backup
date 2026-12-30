use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::thread;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::storage::Storage;

const CHUNK_SIZE: usize = 256 * 1024;
/// So many chunks are sealed and sent, or fetched and opened, at the same time.
const AT_ONCE: usize = 16;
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
    storage: Box<dyn Storage>,
    keys: Keys,
}

impl Repository {
    pub fn new(storage: Box<dyn Storage>, keys: Keys) -> Self {
        Self { storage, keys }
    }

    /// Reads exactly `size` bytes. The snapshot appears only after all of its chunks are kept.
    pub fn store(&self, name: &str, size: u64, input: &mut impl Read) -> Result<Stored> {
        let key = snapshot_key(name)?;
        ensure!(
            !self.storage.list("snapshots/")?.contains(&key),
            "the snapshot {name} exists already"
        );
        let mut kept: HashSet<String> = self.storage.list("chunks/")?.into_iter().collect();

        let mut stored = Stored::default();
        let mut manifest = size.to_le_bytes().to_vec();
        let mut left = size;
        while left > 0 {
            let mut new = Vec::with_capacity(AT_ONCE);
            while left > 0 && new.len() < AT_ONCE {
                let length = usize::try_from(left).map_or(CHUNK_SIZE, |left| left.min(CHUNK_SIZE));
                let mut chunk = vec![0; length];
                input
                    .read_exact(&mut chunk)
                    .with_context(|| format!("the disk ended {left} bytes early"))?;
                let id = self.keys.id(&chunk);
                if kept.insert(chunk_key(&id)) {
                    new.push((id, chunk));
                }
                manifest.extend_from_slice(&id);
                stored.chunks += 1;
                left -= length as u64;
            }
            stored.new_chunks += new.len() as u64;
            stored.new_bytes += at_once(&new, |(id, chunk)| self.write_chunk(id, chunk))?
                .iter()
                .sum::<u64>();
        }
        ensure!(
            input.read(&mut [0])? == 0,
            "the disk is larger than {size} bytes"
        );

        let sealed = self.keys.seal(&snapshot_label(name), &manifest)?;
        self.storage.write(&key, &sealed)?;
        Ok(stored)
    }

    pub fn load(&self, name: &str, output: &mut impl Write) -> Result<()> {
        let sealed = self.storage.read(&snapshot_key(name)?)?;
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
        // The disk's empty space is one chunk repeated, so the last ones read are worth keeping.
        let mut last: HashMap<&ChunkId, Vec<u8>> = HashMap::new();
        for ids in ids.chunks(AT_ONCE) {
            last.retain(|id, _| ids.contains(id));
            let wanted: HashSet<&ChunkId> =
                ids.iter().filter(|id| !last.contains_key(id)).collect();
            let wanted: Vec<&ChunkId> = wanted.into_iter().collect();
            let read = at_once(&wanted, |id| self.read_chunk(id))?;
            last.extend(wanted.into_iter().zip(read));
            for id in ids {
                output.write_all(&last[id])?;
                written += last[id].len() as u64;
            }
        }
        ensure!(
            written == u64::from_le_bytes(*size),
            "the snapshot's size is wrong"
        );
        Ok(())
    }

    fn write_chunk(&self, id: &ChunkId, chunk: &[u8]) -> Result<u64> {
        let sealed = self.keys.seal(id, &zstd::bulk::compress(chunk, 3)?)?;
        self.storage.write(&chunk_key(id), &sealed)?;
        Ok(sealed.len() as u64)
    }

    fn read_chunk(&self, id: &ChunkId) -> Result<Vec<u8>> {
        let name = hex::encode(id);
        let sealed = self.storage.read(&chunk_key(id))?;
        let packed = self
            .keys
            .open(id, &sealed)
            .with_context(|| format!("cannot open chunk {name}"))?;
        let chunk = zstd::bulk::decompress(&packed, CHUNK_SIZE)?;
        ensure!(self.keys.id(&chunk) == *id, "chunk {name} holds other data");
        Ok(chunk)
    }
}

fn chunk_key(id: &ChunkId) -> String {
    let name = hex::encode(id);
    format!("chunks/{}/{name}", &name[..2])
}

fn snapshot_key(name: &str) -> Result<String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
    if name.is_empty() || !name.chars().all(allowed) {
        bail!("a snapshot's name has only letters, digits, - and _");
    }
    Ok(format!("snapshots/{name}"))
}

/// Does `work` on every item, each in a thread of its own, and answers in the items' order.
fn at_once<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> Result<R> + Sync) -> Result<Vec<R>> {
    let work = &work;
    thread::scope(|scope| {
        let threads: Vec<_> = items
            .iter()
            .map(|item| scope.spawn(move || work(item)))
            .collect();
        threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| bail!("a thread of the backup panicked"))
            })
            .collect()
    })
}

fn snapshot_label(name: &str) -> Vec<u8> {
    format!("snapshot {name}").into_bytes()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::PathBuf;

    use super::*;
    use crate::storage::Folder;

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
            Repository::new(
                Box::new(Folder(self.0.clone())),
                Keys::from_hex(&key.repeat(32)).unwrap(),
            )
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

        let path = |chunk| scratch.0.join(chunk_key(&repository.keys.id(chunk)));
        let empty = path(&disk[..CHUNK_SIZE]);
        let filled = path(&disk[CHUNK_SIZE..2 * CHUNK_SIZE]);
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
