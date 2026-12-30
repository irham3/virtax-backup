//! Finds what was written to a disk since its last backup without reading the disk.
//!
//! A virtax disk is a stack of layers. A copy freezes the top one and starts another above it,
//! and the storage server writes the map of a frozen layer, all places it has data for, to the
//! pool. So what changed between two copies is in the maps of the layers frozen since the first.
//!
//! The API does not show layers, so this reads two things from the disks of the worker: the
//! folder of each layer, whose `follows` file names the one below it, and the maps in a pool that
//! is a file or a block device. It only ever reads. Whatever it does not find as it expects makes
//! it answer `None`, and then the backup reads the whole disk.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

const CONFIG: &str = "/etc/virtax/storage.toml";
const FORMAT: u16 = 1;
const SEGMENT: u64 = 64 << 20;
const BLOCK: u64 = 4096;
const SECTOR: u64 = 512;
const EXTENT: usize = 24;
const MAP: u8 = 2;
/// The maps are in the pool a few milliseconds after a copy.
const TRIES: u32 = 20;
/// What the storage server logs when a copy finds nothing to freeze.
const NOT_WRITTEN: &str = "live layer was not written since it was made";
const PAUSE: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
struct Config {
    node: String,
    local: PathBuf,
    pools: HashMap<String, Pool>,
}

#[derive(Deserialize)]
struct Pool {
    file: Option<PathBuf>,
}

/// The storage of the worker on this server.
pub struct Worker {
    node: String,
    layers: PathBuf,
    pools: Vec<PathBuf>,
}

/// Which layer is right above another, by the name of the lower one.
pub type Links = HashMap<String, String>;

/// What a copy of a disk says about its layers.
#[derive(Debug, Default, PartialEq)]
pub struct Frozen {
    /// The layer that the next backup can go on from.
    pub base: Option<String>,
    /// The layers that hold all that was written since the last backup.
    pub since: Option<Vec<String>>,
}

impl Worker {
    /// `None` on a server that is no worker, or whose storage this cannot read.
    pub fn here() -> Option<Self> {
        let config: Config = toml::from_str(&fs::read_to_string(CONFIG).ok()?).ok()?;
        let pools = config.pools.into_values().map(|pool| pool.file);
        Some(Self {
            node: config.node,
            layers: config.local.join("layers"),
            pools: pools.collect::<Option<_>>()?,
        })
    }

    pub fn is(&self, node: Option<&str>) -> bool {
        node == Some(self.node.as_str())
    }

    pub fn links(&self) -> Option<Links> {
        let mut links = Links::new();
        for entry in fs::read_dir(&self.layers).ok()? {
            let text = match fs::read_to_string(entry.ok()?.path().join("follows")) {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                text => text.ok()?,
            };
            let (below, above) = text.trim_end().split_once('\n')?;
            if links.insert(below.to_owned(), above.to_owned()).is_some() {
                return None;
            }
        }
        Some(links)
    }

    /// The top layer of the disk, if a copy made after `since` left it as it was because nobody
    /// had written to it. Only the storage server's log says so.
    pub fn not_written(&self, disk: &str, since: SystemTime) -> Option<String> {
        let since = since.duration_since(UNIX_EPOCH).ok()?.as_secs();
        for _ in 0..TRIES {
            let log = Command::new("journalctl")
                .args(["--unit", "virtax-storage", "--output", "cat", "--quiet"])
                .arg(format!("--since=@{since}"))
                .output()
                .ok()?;
            let log = String::from_utf8_lossy(&log.stdout);
            if let Some(top) = log.lines().rev().find_map(|line| top_in(line, disk)) {
                return Some(top);
            }
            thread::sleep(PAUSE);
        }
        None
    }

    /// All places that the layers have data for or discarded, in bytes of the disk.
    pub fn written(&self, layers: &[String]) -> Option<Vec<Range<u64>>> {
        for _ in 0..TRIES {
            if let Some(written) = self.maps(layers) {
                return Some(written);
            }
            thread::sleep(PAUSE);
        }
        None
    }

    fn maps(&self, layers: &[String]) -> Option<Vec<Range<u64>>> {
        let mut wanted: HashSet<&str> = layers.iter().map(String::as_str).collect();
        let mut written = Vec::new();
        for pool in &self.pools {
            let pool = File::open(pool).ok()?;
            for segment in 0..pool.metadata().ok()?.len() / SEGMENT {
                let at = segment * SEGMENT;
                let Some(layer) = map_of(&read(&pool, at, BLOCK)?) else {
                    continue;
                };
                if wanted.remove(layer.as_str()) {
                    written.extend(read_map(&pool, at + BLOCK, &layer)?);
                }
            }
        }
        wanted.is_empty().then_some(written)
    }
}

/// Compares the links from right before and right after the copy of one disk of this worker.
/// `last` is the base of the disk's last backup.
///
/// A copy always freezes the disk's top layer, so the stack above `last` has to have grown. If it
/// has not, it is what is left here of a disk that went on elsewhere. Another copy at the same
/// time only makes `since` longer than needed, and `base` is the layer frozen first.
pub fn frozen(before: &Links, after: &Links, last: Option<&str>) -> Frozen {
    if let Some(last) = last {
        let was = above(before, last);
        let mut is = above(after, last);
        if let Some(top) = was.last()
            && is.len() > was.len()
            && is.starts_with(&was)
        {
            let base = Some((*top).to_owned());
            is.pop();
            let since = is.into_iter().map(str::to_owned).collect();
            return Frozen {
                base,
                since: Some(since),
            };
        }
    }
    let mut new = after.keys().filter(|below| !before.contains_key(*below));
    match (new.next(), new.next()) {
        (Some(only), None) => Frozen {
            base: Some(only.clone()),
            since: None,
        },
        _ => Frozen::default(),
    }
}

/// As [`frozen`], for a copy that left the disk's `top` layer as it was.
pub fn unchanged(links: &Links, top: &str, last: Option<&str>) -> Frozen {
    let below = links.iter().find(|(_, above)| *above == top);
    let since = last.and_then(|last| {
        let mut layers = above(links, last);
        (layers.pop() == Some(top)).then(|| layers.into_iter().map(str::to_owned).collect())
    });
    Frozen {
        base: below.map(|(below, _)| below.clone()),
        since,
    }
}

/// The top layer that a line of the log names, if the line says that the disk was not written.
fn top_in(line: &str, disk: &str) -> Option<String> {
    if !line.contains(NOT_WRITTEN) {
        return None;
    }
    // Colors begin with an escape and end with an m.
    let plain: String = line
        .split('\u{1b}')
        .enumerate()
        .map(|(at, part)| match part.split_once('m') {
            Some((_, text)) if at > 0 => text,
            _ => part,
        })
        .collect();
    let field = |name: &str| {
        plain
            .split_whitespace()
            .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
    };
    (field("volume")? == disk)
        .then(|| field("live"))?
        .map(str::to_owned)
}

/// The layers above `layer`, the lowest first. A layer is above one other at most, so this ends
/// unless the links are a circle, which the count stops.
fn above<'a>(links: &'a Links, layer: &str) -> Vec<&'a str> {
    let mut layers: Vec<&str> = Vec::new();
    let mut next = links.get(layer);
    while let Some(layer) = next.filter(|_| layers.len() < links.len()) {
        layers.push(layer);
        next = links.get(layer);
    }
    layers
}

fn read(pool: &File, at: u64, length: u64) -> Option<Vec<u8>> {
    let mut bytes = vec![0; usize::try_from(length).ok()?];
    pool.read_exact_at(&mut bytes, at).ok()?;
    Some(bytes)
}

/// The name of the layer whose map begins in the segment with this header.
fn map_of(header: &[u8]) -> Option<String> {
    sealed(header, b"VXSG")?;
    let is_start_of_map = header[6] == MAP && number(header, 8, 4)? == 0;
    if !is_start_of_map || number(header, 16, 8)? != SEGMENT {
        return None;
    }
    let length = usize::try_from(number(header, 40, 2)?).ok()?;
    String::from_utf8(header.get(48..48 + length)?.to_vec()).ok()
}

fn read_map(pool: &File, at: u64, layer: &str) -> Option<Vec<Range<u64>>> {
    let header = read(pool, at, BLOCK)?;
    sealed(&header, b"VXMP")?;
    let bytes = number(&header, 32, 8)?.checked_mul(EXTENT as u64)?;
    // A map this large goes on in another segment. Reading the whole disk is no worse then.
    if number(&header, 8, 8)? != tag(layer) || bytes > SEGMENT - 2 * BLOCK {
        return None;
    }
    let extents = read(pool, at + BLOCK, bytes)?;
    if u64::from(crc32c::crc32c(&extents)) != number(&header, 40, 4)? {
        return None;
    }
    extents
        .as_chunks::<EXTENT>()
        .0
        .iter()
        .map(|extent| {
            let start = number(extent, 0, 8)?.checked_mul(SECTOR)?;
            let length = number(extent, 8, 8)?.checked_mul(SECTOR)?;
            Some(start..start.checked_add(length)?)
        })
        .collect()
}

/// A header block has its kind, the version of the format, and a checksum at its end.
fn sealed(block: &[u8], kind: &[u8; 4]) -> Option<()> {
    let (body, sum) = block.split_last_chunk::<4>()?;
    let good = body.starts_with(kind)
        && number(body, 4, 2)? == u64::from(FORMAT)
        && crc32c::crc32c(body) == u32::from_le_bytes(*sum);
    good.then_some(())
}

fn number(bytes: &[u8], at: usize, length: usize) -> Option<u64> {
    let mut number = [0; 8];
    number[..length].copy_from_slice(bytes.get(at..at + length)?);
    Some(u64::from_le_bytes(number))
}

/// What a map calls its layer: the FNV-1a hash of the name.
fn tag(layer: &str) -> u64 {
    layer.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links(links: &[(&str, &str)]) -> Links {
        let owned = |(below, above): &(&str, &str)| ((*below).to_owned(), (*above).to_owned());
        links.iter().map(owned).collect()
    }

    fn found(base: Option<&str>, since: Option<&[&str]>) -> Frozen {
        Frozen {
            base: base.map(str::to_owned),
            since: since.map(|layers| layers.iter().map(|it| (*it).to_owned()).collect()),
        }
    }

    #[test]
    fn what_was_written_since_is_in_the_layers_frozen_since() {
        let before = links(&[("a", "b"), ("x", "y")]);
        let after = links(&[("a", "b"), ("x", "y"), ("b", "c")]);
        assert_eq!(frozen(&before, &after, None), found(Some("b"), None));
        assert_eq!(
            frozen(&before, &after, Some("a")),
            found(Some("b"), Some(&["b"]))
        );

        // Someone else copied the disk between the two backups, and once more during this one.
        let before = links(&[("a", "b"), ("b", "c")]);
        let after = links(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")]);
        assert_eq!(
            frozen(&before, &after, Some("a")),
            found(Some("c"), Some(&["b", "c", "d"]))
        );
    }

    #[test]
    fn a_stack_that_did_not_grow_says_nothing() {
        let left = links(&[("a", "b")]);
        assert_eq!(frozen(&left, &left, Some("a")), found(None, None));
        // The disk went on in a new stack, as after a restart of its machine.
        let after = links(&[("a", "b"), ("m", "n")]);
        assert_eq!(frozen(&left, &after, Some("a")), found(Some("m"), None));
        // Two disks were copied at once, and neither can be told from the other.
        let after = links(&[("a", "b"), ("m", "n"), ("x", "y")]);
        assert_eq!(frozen(&left, &after, None), found(None, None));
    }

    #[test]
    fn a_disk_that_nobody_wrote_to_goes_on_in_its_top_layer() {
        assert_eq!(
            unchanged(&links(&[("a", "b")]), "b", Some("a")),
            found(Some("a"), Some(&[]))
        );
        let links = links(&[("a", "b"), ("b", "c")]);
        // It was written before someone else's copy, and not after.
        assert_eq!(
            unchanged(&links, "c", Some("a")),
            found(Some("b"), Some(&["b"]))
        );
        // The disk is not in the stack of its last backup any more.
        assert_eq!(unchanged(&links, "z", Some("a")), found(None, None));

        let line = "INFO a volume's live layer was not written since it was made: it is not \
                    frozen \u{1b}[3mvolume\u{1b}[0m\u{1b}[2m=\u{1b}[0mdsk_1 live=lyr_2";
        assert_eq!(top_in(line, "dsk_1").as_deref(), Some("lyr_2"));
        assert_eq!(top_in(line, "dsk_2"), None);
        assert_eq!(top_in("frozen volume=dsk_1 live=lyr_2", "dsk_1"), None);
    }

    #[test]
    fn a_map_is_read_only_when_it_is_whole() {
        let seal = |mut block: Vec<u8>| {
            block.resize(BLOCK as usize - 4, 0);
            let sum = crc32c::crc32c(&block);
            [block, sum.to_le_bytes().to_vec()].concat()
        };
        let put = |fields: &[(usize, &[u8])]| {
            let mut block = vec![0; 100];
            for (at, bytes) in fields {
                block[*at..at + bytes.len()].copy_from_slice(bytes);
            }
            seal(block)
        };
        let header = put(&[
            (0, b"VXSG\x01\0\x02"),
            (16, &SEGMENT.to_le_bytes()),
            (40, &[5]),
            (48, b"lyr_1"),
        ]);
        // Eight sectors with data, and eight that were discarded.
        let extents: Vec<u8> = [8, 8, 4096, 32, 8, u64::MAX]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect();
        let map = put(&[
            (0, b"VXMP\x01\0"),
            (8, &tag("lyr_1").to_le_bytes()),
            (32, &[2]),
            (40, &crc32c::crc32c(&extents).to_le_bytes()),
        ]);

        let good = [header, map, extents].concat();
        let path = std::env::temp_dir().join(format!("vbackup-pool-{}", std::process::id()));
        let read_pool = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            let pool = File::options().write(true).open(&path).unwrap();
            pool.set_len(SEGMENT).unwrap();
            let worker = Worker {
                node: String::new(),
                layers: PathBuf::new(),
                pools: vec![path.clone()],
            };
            worker.maps(&["lyr_1".to_owned()])
        };
        let written = vec![4096..8192, 16384..20480];
        assert_eq!(read_pool(&good), Some(written));
        for damaged in [48, 4096 + 32, 8192] {
            let mut bytes = good.clone();
            bytes[damaged] ^= 1;
            assert_eq!(read_pool(&bytes), None);
        }
        fs::remove_file(&path).unwrap();
    }
}
