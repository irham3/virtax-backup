use std::collections::HashSet;
use std::io::Read;
use std::ops::Range;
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
const RUNS: &str = "runs/";
/// Stands for a chunk of zeros, which is never kept.
const ZEROS: ChunkId = [0; ID_SIZE];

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

/// The chunks of a disk, in order.
pub struct Manifest {
    pub size: u64,
    ids: Vec<ChunkId>,
}

impl Manifest {
    fn encode(&self) -> Vec<u8> {
        [self.size.to_le_bytes().as_slice(), self.ids.as_flattened()].concat()
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let (size, ids) = bytes
            .split_first_chunk::<SIZE_FIELD>()
            .context("the list of chunks is cut short")?;
        let size = u64::from_le_bytes(*size);
        let (ids, rest) = ids.as_chunks::<ID_SIZE>();
        ensure!(
            rest.is_empty() && ids.len() as u64 == size.div_ceil(CHUNK_SIZE as u64),
            "the list of chunks does not fit the disk's size"
        );
        Ok(Self {
            size,
            ids: ids.to_vec(),
        })
    }

    fn length_at(&self, offset: u64) -> usize {
        usize::try_from(self.size - offset).map_or(CHUNK_SIZE, |left| left.min(CHUNK_SIZE))
    }
}

/// What a backup reads of a disk, and what it knows of the rest.
pub struct Plan {
    disk_is: Manifest,
    /// The places of the chunks to read, in order and without overlaps.
    reads: Vec<Range<usize>>,
}

impl Plan {
    pub fn whole(size: u64) -> Result<Self> {
        let chunks = usize::try_from(size.div_ceil(CHUNK_SIZE as u64))?;
        let disk_is = Manifest {
            size,
            ids: vec![ZEROS; chunks],
        };
        let whole = 0..chunks;
        Ok(Self {
            disk_is,
            reads: vec![whole],
        })
    }

    /// Reads the chunks that have any of the `written` bytes. The rest is as it was.
    pub fn changed(was: Manifest, mut written: Vec<Range<u64>>) -> Result<Self> {
        written.sort_by_key(|range| range.start);
        let mut reads: Vec<Range<usize>> = Vec::new();
        for range in written {
            ensure!(range.end <= was.size, "a write past the end of the disk");
            let start = usize::try_from(range.start / CHUNK_SIZE as u64)?;
            let end = usize::try_from(range.end.div_ceil(CHUNK_SIZE as u64))?;
            match reads.last_mut() {
                Some(last) if start <= last.end => last.end = last.end.max(end),
                _ => reads.push(start..end),
            }
        }
        Ok(Self {
            disk_is: was,
            reads,
        })
    }

    /// The bytes of the disk to read, in order.
    pub fn reads(&self) -> impl Iterator<Item = Range<u64>> {
        let size = self.disk_is.size;
        let at = move |chunk: usize| size.min((chunk * CHUNK_SIZE) as u64);
        self.reads.iter().map(move |it| at(it.start)..at(it.end))
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Stored {
    pub read_bytes: u64,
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

    /// Keeps the disk whose chunks `input` reads as the plan says, one after another.
    /// No run has it yet.
    pub fn store_disk(
        &self,
        run: &str,
        disk: &str,
        plan: Plan,
        input: &mut impl Read,
    ) -> Result<Stored> {
        let Plan { mut disk_is, reads } = plan;
        let mut kept: HashSet<String> = self.storage.list("chunks/")?.into_iter().collect();
        let mut stored = Stored::default();
        let mut places = reads.into_iter().flatten().peekable();
        while places.peek().is_some() {
            let mut new = Vec::with_capacity(AT_ONCE);
            while new.len() < AT_ONCE
                && let Some(place) = places.next()
            {
                let mut chunk = vec![0; disk_is.length_at((place * CHUNK_SIZE) as u64)];
                input
                    .read_exact(&mut chunk)
                    .with_context(|| format!("the disk ended before its chunk {place}"))?;
                stored.read_bytes += chunk.len() as u64;
                let id = self.id_of(&chunk);
                if id != ZEROS && kept.insert(chunk_key(&id)) {
                    new.push((id, chunk));
                }
                disk_is.ids[place] = id;
            }
            stored.new_chunks += new.len() as u64;
            stored.new_bytes += at_once(&new, |(id, chunk)| self.write_chunk(id, chunk))?
                .iter()
                .sum::<u64>();
        }
        ensure!(
            input.read(&mut [0])? == 0,
            "the disk is larger than it says"
        );
        self.write_sealed(&disk_key(run, disk)?, &disk_is.encode())?;
        Ok(stored)
    }

    pub fn disk(&self, run: &str, disk: &str) -> Result<Manifest> {
        Manifest::decode(&self.read_sealed(&disk_key(run, disk)?)?)
    }

    /// Fails unless `input` reads exactly the disk of the manifest.
    pub fn verify_disk(&self, manifest: &Manifest, input: &mut impl Read) -> Result<()> {
        let mut buffer = vec![0; CHUNK_SIZE];
        for (offset, id) in (0..).step_by(CHUNK_SIZE).zip(&manifest.ids) {
            let chunk = &mut buffer[..manifest.length_at(offset)];
            input.read_exact(chunk).context("the disk ended early")?;
            ensure!(
                self.id_of(chunk) == *id,
                "the disk differs from its backup after {offset} bytes"
            );
        }
        Ok(())
    }

    /// Gives `write` the disk's data by its offsets, in order, and leaves out what is only zeros.
    pub fn load_disk(
        &self,
        manifest: &Manifest,
        mut write: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let offsets = (0..).step_by(CHUNK_SIZE);
        let chunks: Vec<(u64, &ChunkId)> = offsets
            .zip(&manifest.ids)
            .filter(|(_, id)| **id != ZEROS)
            .collect();
        for some in chunks.chunks(AT_ONCE) {
            let read = at_once(some, |(_, id)| self.read_chunk(id))?;
            for ((offset, id), chunk) in some.iter().zip(read) {
                ensure!(
                    chunk.len() == manifest.length_at(*offset),
                    "chunk {} has the wrong length",
                    hex::encode(id)
                );
                write(*offset, &chunk)?;
            }
        }
        Ok(())
    }

    /// Everything a run needs has to be kept before the run itself.
    pub fn write_run(&self, run: &str, about: &[u8]) -> Result<()> {
        self.write_sealed(&run_key(run)?, about)
    }

    pub fn read_run(&self, run: &str) -> Result<Vec<u8>> {
        self.read_sealed(&run_key(run)?)
    }

    /// The names of the runs, the oldest first.
    pub fn runs(&self) -> Result<Vec<String>> {
        let mut runs = Vec::new();
        for key in self.storage.list(RUNS)? {
            runs.push(key.strip_prefix(RUNS).unwrap_or(&key).to_owned());
        }
        runs.sort();
        Ok(runs)
    }

    /// Reads every chunk of the disks named by run and disk, and returns how many there are.
    pub fn check(&self, disks: &[(String, String)]) -> Result<usize> {
        let chunks = self.chunks_of(disks)?;
        let chunks: Vec<&ChunkId> = chunks.iter().collect();
        for some in chunks.chunks(AT_ONCE) {
            at_once(some, |id| self.read_chunk(id))?;
        }
        Ok(chunks.len())
    }

    /// Deletes the runs that are not in `runs`, and then every disk and chunk that no run needs.
    /// `disks` are all disks of `runs`, by run and disk. No backup may go on meanwhile.
    pub fn keep_only(&self, runs: &[String], disks: &[(String, String)]) -> Result<Pruned> {
        let needed: HashSet<String> = self.chunks_of(disks)?.iter().map(chunk_key).collect();
        let runs = runs.iter().map(|run| run_key(run));
        let runs: HashSet<String> = runs.collect::<Result<_>>()?;
        let disks = disks.iter().map(|(run, disk)| disk_key(run, disk));
        let disks: HashSet<String> = disks.collect::<Result<_>>()?;
        Ok(Pruned {
            runs: self.delete_all_but(RUNS, &runs)?,
            disks: self.delete_all_but("disks/", &disks)?,
            chunks: self.delete_all_but("chunks/", &needed)?,
        })
    }

    fn delete_all_but(&self, folder: &str, needed: &HashSet<String>) -> Result<usize> {
        let mut unneeded = self.storage.list(folder)?;
        unneeded.retain(|key| !needed.contains(key));
        for some in unneeded.chunks(AT_ONCE) {
            at_once(some, |key| self.storage.delete(key))?;
        }
        Ok(unneeded.len())
    }

    fn chunks_of(&self, disks: &[(String, String)]) -> Result<HashSet<ChunkId>> {
        let mut chunks = HashSet::new();
        for (run, disk) in disks {
            chunks.extend(self.disk(run, disk)?.ids);
        }
        chunks.remove(&ZEROS);
        Ok(chunks)
    }

    fn id_of(&self, chunk: &[u8]) -> ChunkId {
        if chunk.iter().all(|byte| *byte == 0) {
            ZEROS
        } else {
            self.keys.id(chunk)
        }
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

    fn write_sealed(&self, key: &str, plain: &[u8]) -> Result<()> {
        let packed = zstd::bulk::compress(plain, 3)?;
        self.storage
            .write(key, &self.keys.seal(key.as_bytes(), &packed)?)
    }

    fn read_sealed(&self, key: &str) -> Result<Vec<u8>> {
        let packed = self
            .keys
            .open(key.as_bytes(), &self.storage.read(key)?)
            .with_context(|| format!("cannot open {key}"))?;
        Ok(zstd::stream::decode_all(packed.as_slice())?)
    }
}

#[derive(Debug, PartialEq)]
pub struct Pruned {
    pub runs: usize,
    pub disks: usize,
    pub chunks: usize,
}

fn chunk_key(id: &ChunkId) -> String {
    let name = hex::encode(id);
    format!("chunks/{}/{name}", &name[..2])
}

fn run_key(run: &str) -> Result<String> {
    Ok(format!("{RUNS}{}", name(run)?))
}

fn disk_key(run: &str, disk: &str) -> Result<String> {
    Ok(format!("disks/{}/{}", name(run)?, name(disk)?))
}

fn name(name: &str) -> Result<&str> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
    if name.is_empty() || !name.chars().all(allowed) {
        bail!("{name:?} is not a name of letters, digits, - and _");
    }
    Ok(name)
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

    /// Six chunks: two with data, three empty and a short empty one.
    fn disk() -> Vec<u8> {
        let mut disk = vec![0; 5 * CHUNK_SIZE + 512];
        disk[CHUNK_SIZE] = 1;
        disk[4 * CHUNK_SIZE] = 4;
        disk
    }

    fn store(repository: &Repository, run: &str, disk: &[u8]) -> Stored {
        let plan = Plan::whole(disk.len() as u64).unwrap();
        let stored = repository.store_disk(run, "dsk", plan, &mut &*disk);
        repository.write_run(run, b"about").unwrap();
        stored.unwrap()
    }

    fn load(repository: &Repository, run: &str) -> Result<Vec<u8>> {
        let manifest = repository.disk(run, "dsk")?;
        let mut disk = vec![0; usize::try_from(manifest.size)?];
        repository.load_disk(&manifest, |offset, data| {
            let offset = usize::try_from(offset)?;
            disk[offset..offset + data.len()].copy_from_slice(data);
            Ok(())
        })?;
        Ok(disk)
    }

    #[test]
    fn a_run_keeps_only_what_changed_and_outlives_the_ones_before_it() {
        let scratch = Scratch::new("changed");
        let repository = scratch.repository("ab");
        let first = disk();
        let mut second = first.clone();
        second[CHUNK_SIZE] = 2;
        assert_eq!(store(&repository, "1", &first).new_chunks, 2);
        assert_eq!(store(&repository, "2", &second).new_chunks, 1);
        assert!(load(&repository, "1").unwrap() == first);

        let disks = [("2".to_owned(), "dsk".to_owned())];
        let pruned = repository.keep_only(&["2".to_owned()], &disks).unwrap();
        assert_eq!((pruned.runs, pruned.disks, pruned.chunks), (1, 1, 1));
        assert_eq!(repository.runs().unwrap(), ["2"]);
        assert_eq!(repository.check(&disks).unwrap(), 2);
        assert!(load(&repository, "2").unwrap() == second);
    }

    #[test]
    fn a_plan_reads_only_the_chunks_that_were_written() {
        let scratch = Scratch::new("plan");
        let repository = scratch.repository("ab");
        let mut disk = disk();
        store(&repository, "1", &disk);
        // A discard, a write over two chunks and one in the short last chunk.
        let chunk = CHUNK_SIZE as u64;
        let last = disk.len() - 1;
        disk[CHUNK_SIZE] = 0;
        disk[3 * CHUNK_SIZE - 1] = 5;
        disk[3 * CHUNK_SIZE] = 6;
        disk[last] = 7;
        let written = vec![
            5 * chunk..5 * chunk + 512,
            chunk..chunk + 512,
            3 * chunk - 512..3 * chunk + 512,
        ];
        let plan = Plan::changed(repository.disk("1", "dsk").unwrap(), written).unwrap();
        let reads: Vec<Range<u64>> = plan.reads().collect();
        assert_eq!(reads, [chunk..4 * chunk, 5 * chunk..5 * chunk + 512]);

        let read: Vec<u8> = reads
            .iter()
            .flat_map(|it| {
                &disk[usize::try_from(it.start).unwrap()..usize::try_from(it.end).unwrap()]
            })
            .copied()
            .collect();
        let stored = repository.store_disk("2", "dsk", plan, &mut read.as_slice());
        assert_eq!(stored.unwrap().read_bytes, 3 * chunk + 512);
        assert!(load(&repository, "2").unwrap() == disk);

        let past_the_end = vec![0..512, 5 * chunk..6 * chunk];
        assert!(Plan::changed(repository.disk("1", "dsk").unwrap(), past_the_end).is_err());
    }

    #[test]
    fn a_disk_of_another_size_is_not_kept() {
        let scratch = Scratch::new("size");
        let repository = scratch.repository("ab");
        let disk = disk();
        for size in [disk.len() as u64 + 1, disk.len() as u64 - 1] {
            let stored = Plan::whole(size)
                .and_then(|plan| repository.store_disk("1", "dsk", plan, &mut disk.as_slice()));
            assert!(stored.is_err());
            assert!(repository.disk("1", "dsk").is_err());
        }
    }

    #[test]
    fn a_wrong_key_or_a_swapped_chunk_is_refused() {
        let scratch = Scratch::new("refused");
        let repository = scratch.repository("ab");
        let disk = disk();
        store(&repository, "1", &disk);
        assert!(load(&scratch.repository("cd"), "1").is_err());

        let path = |at: usize| {
            let chunk = &disk[at * CHUNK_SIZE..(at + 1) * CHUNK_SIZE];
            scratch.0.join(chunk_key(&repository.keys.id(chunk)))
        };
        fs::copy(path(1), path(4)).unwrap();
        assert!(load(&repository, "1").is_err());
        assert!(repository.check(&[("1".into(), "dsk".into())]).is_err());
    }

    #[test]
    fn a_name_cannot_leave_the_repository() {
        let scratch = Scratch::new("name");
        assert!(scratch.repository("ab").write_run("../out", &[]).is_err());
    }
}
