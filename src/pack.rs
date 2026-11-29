//! Packs: many objects compressed together. Versions of a file sit side by side in blocks
//! of about 4 MiB, so zstd finds what they share. A pack is written once, never modified.
//!
//! `MAGIC | block… | index | block offsets | footer`. A block is `u32 length | zstd` of
//! records `kind | u32 length | payload` (a chunked object's payload starts with its hash).
//! The index is `hash | u32 block | u32 offset`, sorted by hash. Blocks say all the index
//! says, so a damaged index is rebuilt from them.

use crate::store::{Changeset, Hash, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAGIC: &[u8; 8] = b"FILPACK1";
const FOOTER: usize = 64;
const ENTRY: usize = 40;
const BLOCK: usize = 4 << 20;
const LEVEL: i32 = 19;
// shortcut: 8 decompressed blocks (~32 MiB) per pack and per process.
const CACHED_BLOCKS: usize = 8;

/// What the store keeps under a hash: the content itself, or the list of its chunks.
#[derive(PartialEq)]
pub(crate) struct Stored {
    pub chunked: bool,
    pub data: Vec<u8>,
}

pub(crate) struct Pack {
    pub path: PathBuf,
    file: File,
    // shortcut: the whole index is held in memory (40 bytes per object); map it when repositories get huge.
    index: Vec<[u8; ENTRY]>,
    blocks: Vec<u64>,
    cache: Mutex<Vec<(u32, Arc<Vec<u8>>)>>,
}

fn key(h: &str) -> Option<[u8; 32]> {
    blake3::Hash::from_hex(h).ok().map(|h| *h.as_bytes())
}

fn hex(raw: &[u8]) -> Hash {
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}

impl Pack {
    pub fn open(path: &Path) -> Result<Pack> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut magic = [0; 8];
        file.read_exact_at(&mut magic, 0)?;
        if &magic != MAGIC {
            bail!("{} is not a pack", path.display());
        }
        let (index, blocks) = read_index(&file, len).unwrap_or_else(|| {
            eprintln!("warning: damaged index in {}, rebuilt from its blocks: run `fil repack --all`", path.display());
            rebuild_index(&file, len)
        });
        Ok(Pack { path: path.into(), file, index, blocks, cache: Mutex::default() })
    }

    /// Where `h` is: (block, offset in the decompressed block).
    pub fn find(&self, h: &str) -> Option<(u32, u32)> {
        let k = key(h)?;
        let i = self.index.binary_search_by(|e| e[..32].cmp(&k)).ok()?;
        Some((le32(&self.index[i][32..]), le32(&self.index[i][36..])))
    }

    /// Every object, in the order they sit in the file.
    pub fn hashes(&self) -> Vec<Hash> {
        let mut e: Vec<&[u8; ENTRY]> = self.index.iter().collect();
        e.sort_by_key(|e| (le32(&e[32..]), le32(&e[36..])));
        e.into_iter().map(|e| hex(&e[..32])).collect()
    }

    pub fn with_prefix(&self, prefix: &str) -> Vec<Hash> {
        let Some(lowest) = key(&format!("{prefix:0<64}")) else { return vec![] };
        let from = self.index.partition_point(|e| e[..32] < lowest[..]);
        self.index[from..].iter().map(|e| hex(&e[..32])).take_while(|h| h.starts_with(prefix)).collect()
    }

    pub fn read(&self, (block, offset): (u32, u32)) -> Result<Stored> {
        let data = self.block(block)?;
        let (chunked, payload) = record(&data, offset as usize).with_context(|| format!("damaged block in {}", self.path.display()))?;
        let payload = if chunked { payload.get(32..).context("damaged chunk list")? } else { payload };
        Ok(Stored { chunked, data: payload.to_vec() })
    }

    fn block(&self, n: u32) -> Result<Arc<Vec<u8>>> {
        let hit = |c: &Vec<(u32, Arc<Vec<u8>>)>| c.iter().position(|(i, _)| *i == n);
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(i) = hit(&cache) {
                let found = cache.remove(i);
                cache.push(found.clone()); // most recently used last
                return Ok(found.1);
            }
        }
        let at = *self.blocks.get(n as usize).context("block out of range")?;
        let len = self.file.metadata()?.len();
        let (data, _) = read_block(&self.file, at, len).with_context(|| format!("damaged block in {}", self.path.display()))?;
        let data = Arc::new(data);
        let mut cache = self.cache.lock().unwrap();
        if hit(&cache).is_none() {
            if cache.len() == CACHED_BLOCKS {
                cache.remove(0);
            }
            cache.push((n, data.clone()));
        }
        Ok(data)
    }
}

/// The record at `offset`: (is it a chunk list, payload).
fn record(block: &[u8], offset: usize) -> Option<(bool, &[u8])> {
    let head = block.get(offset..offset.checked_add(5)?)?;
    let payload = block.get(offset + 5..(offset + 5).checked_add(le32(&head[1..]) as usize)?)?;
    (head[0] <= 1).then_some((head[0] == 1, payload))
}

/// The block at `at` and where the next one starts.
fn read_block(file: &File, at: u64, file_len: u64) -> Option<(Vec<u8>, u64)> {
    let mut n = [0; 4];
    file.read_exact_at(&mut n, at).ok()?;
    let next = at + 4 + u32::from_le_bytes(n) as u64;
    if next > file_len {
        return None;
    }
    let mut z = vec![0; u32::from_le_bytes(n) as usize];
    file.read_exact_at(&mut z, at + 4).ok()?;
    Some((zstd::decode_all(&z[..]).ok()?, next))
}

fn read_index(file: &File, len: u64) -> Option<(Vec<[u8; ENTRY]>, Vec<u64>)> {
    let at = len.checked_sub(FOOTER as u64)?;
    let mut f = [0; FOOTER];
    file.read_exact_at(&mut f, at).ok()?;
    let (start, entries, blocks) = (le64(&f), le64(&f[8..]), le64(&f[16..]));
    let size = entries.checked_mul(ENTRY as u64)?.checked_add(blocks.checked_mul(8)?)?;
    if &f[56..] != MAGIC || start.checked_add(size)? != at {
        return None;
    }
    let mut raw = vec![0; size as usize];
    file.read_exact_at(&mut raw, start).ok()?;
    if blake3::hash(&raw).as_bytes()[..] != f[24..56] {
        return None;
    }
    let (index, table) = raw.split_at(entries as usize * ENTRY);
    Some((index.as_chunks::<ENTRY>().0.to_vec(), table.chunks_exact(8).map(le64).collect()))
}

/// Reads the blocks until the first thing that isn't one.
fn rebuild_index(file: &File, len: u64) -> (Vec<[u8; ENTRY]>, Vec<u64>) {
    let (mut index, mut blocks, mut at) = (vec![], vec![], MAGIC.len() as u64);
    while let Some((data, next)) = read_block(file, at, len) {
        let mut offset = 0;
        while let Some((chunked, payload)) = record(&data, offset) {
            let hash = if chunked { payload.get(..32).and_then(|h| h.try_into().ok()) } else { Some(*blake3::hash(payload).as_bytes()) };
            if let Some(hash) = hash {
                index.push(entry(&hash, blocks.len() as u32, offset as u32));
            }
            offset += 5 + payload.len();
        }
        blocks.push(at);
        at = next;
    }
    index.sort();
    (index, blocks)
}

fn entry(hash: &[u8; 32], block: u32, offset: u32) -> [u8; ENTRY] {
    let mut e = [0; ENTRY];
    e[..32].copy_from_slice(hash);
    e[32..36].copy_from_slice(&block.to_le_bytes());
    e[36..].copy_from_slice(&offset.to_le_bytes());
    e
}

/// Fills blocks and compresses them a few at a time, one thread each.
struct Writer {
    file: File,
    at: u64,
    blocks: Vec<u64>,
    index: Vec<[u8; ENTRY]>,
    full: Vec<Vec<u8>>,
    current: Vec<u8>,
    threads: usize,
}

impl Writer {
    fn create(path: &Path) -> Result<Writer> {
        let mut file = File::create(path)?;
        file.write_all(MAGIC)?;
        // Level 19 takes ~100 MB per thread: more threads cost memory faster than they save time.
        let threads = std::thread::available_parallelism().map_or(1, usize::from).min(4);
        Ok(Writer { file, at: MAGIC.len() as u64, blocks: vec![], index: vec![], full: vec![], current: vec![], threads })
    }

    fn push(&mut self, hash: &str, stored: &Stored) -> Result<()> {
        if self.current.len() >= BLOCK {
            self.full.push(std::mem::take(&mut self.current));
            if self.full.len() == self.threads {
                self.flush()?;
            }
        }
        let hash = key(hash).context("invalid hash")?;
        let block = (self.blocks.len() + self.full.len()) as u32;
        self.index.push(entry(&hash, block, self.current.len() as u32));
        let len = stored.data.len() + if stored.chunked { 32 } else { 0 };
        self.current.push(stored.chunked as u8);
        self.current.extend(u32::try_from(len).context("object too big for a pack")?.to_le_bytes());
        if stored.chunked {
            self.current.extend(hash);
        }
        self.current.extend(&stored.data);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let compressed: Vec<std::io::Result<Vec<u8>>> = std::thread::scope(|sc| {
            let jobs: Vec<_> = self.full.iter().map(|b| sc.spawn(move || zstd::encode_all(&b[..], LEVEL))).collect();
            jobs.into_iter().map(|j| j.join().expect("compression thread")).collect()
        });
        self.full.clear();
        for z in compressed {
            let z = z?;
            self.file.write_all(&u32::try_from(z.len())?.to_le_bytes())?;
            self.file.write_all(&z)?;
            self.blocks.push(self.at);
            self.at += 4 + z.len() as u64;
        }
        Ok(())
    }

    /// Writes the index and makes the file durable. Returns the name it should take.
    fn finish(mut self) -> Result<String> {
        if !self.current.is_empty() {
            self.full.push(std::mem::take(&mut self.current));
        }
        self.flush()?;
        self.index.sort();
        let mut raw = self.index.concat();
        raw.extend(self.blocks.iter().flat_map(|b| b.to_le_bytes()));
        let sum = blake3::hash(&raw);
        self.file.write_all(&raw)?;
        for n in [self.at, self.index.len() as u64, self.blocks.len() as u64] {
            self.file.write_all(&n.to_le_bytes())?;
        }
        self.file.write_all(sum.as_bytes())?;
        self.file.write_all(MAGIC)?;
        self.file.sync_all()?;
        Ok(format!("{}.pack", sum.to_hex()))
    }
}

#[derive(Serialize, Default, Debug)]
pub struct Repacked {
    /// Objects written to the new pack.
    pub objects: usize,
    /// Loose files removed.
    pub loose: usize,
    /// Disk space of what was replaced, and of the new pack.
    pub before: u64,
    pub after: u64,
}

/// Where an object goes: changesets first (by time), then each path's versions oldest first.
type Place = (u8, String, i64, u32);

/// Moves loose objects into a new pack; with `all`, merges the existing packs into it too.
/// Nothing is removed before the new pack is on disk and every object in it has been read back.
pub fn repack(s: &Store, all: bool) -> Result<Repacked> {
    let _lock = s.lock(".repack")?; // not a valid ref name, so no ref shares this lock
    let existing = s.packs(true)?;
    let old = if all { existing } else { vec![] };
    let loose = s.loose_objects()?;
    // Old packs first, in file order, so their blocks are read once each.
    let mut seen = HashSet::new();
    let mut ids: Vec<Hash> = old.iter().flat_map(|p| p.hashes()).filter(|h| seen.insert(h.clone())).collect();
    for h in &loose {
        // Loose and already packed (a repack that stopped half-way): only to delete.
        if !all
            && let Some((pack, at)) = s.in_pack(h, false)?
            && pack.read(at)? == s.stored(h)?
        {
            continue;
        }
        if seen.insert(h.clone()) {
            ids.push(h.clone());
        }
    }
    let mut done = Repacked { loose: loose.len(), before: loose.iter().map(|h| s.loose_size(h)).sum(), ..Default::default() };
    done.before += old.iter().map(|p| fs::metadata(&p.path).map_or(0, |m| m.len())).sum::<u64>();

    if !ids.is_empty() {
        // First pass: which path each content belongs to.
        let mut places: HashMap<Hash, Place> = HashMap::new();
        let mut chunked: Vec<(Hash, Vec<Hash>)> = vec![];
        for h in &ids {
            let o = s.stored(h)?;
            if o.chunked {
                chunked.push((h.clone(), String::from_utf8(o.data)?.lines().map(String::from).collect()));
                continue;
            }
            if blake3::hash(&o.data).to_hex().as_str() != h {
                bail!("object {h} is corrupt: nothing was changed");
            }
            if !o.data.starts_with(b"{\"parents\":") {
                continue;
            }
            let Ok(cs) = serde_json::from_slice::<Changeset>(&o.data) else { continue };
            places.insert(h.clone(), (0, String::new(), cs.time, 0));
            for (path, e) in cs.changes {
                let Some(e) = e else { continue };
                let new = (1, path, cs.time, 0);
                let place = places.entry(e.blob).or_insert_with(|| new.clone());
                if new < *place {
                    *place = new;
                }
            }
        }
        let other: Place = (2, String::new(), 0, 0);
        for (whole, chunks) in &chunked {
            let (group, path, time, _) = places.get(whole).unwrap_or(&other).clone();
            for (i, c) in chunks.iter().enumerate() {
                places.entry(c.clone()).or_insert_with(|| (group, path.clone(), time, i as u32 + 1));
            }
        }
        ids.sort_by(|a, b| (places.get(a).unwrap_or(&other), a).cmp(&(places.get(b).unwrap_or(&other), b)));

        // Second pass: write, read everything back, only then publish.
        let dir = s.root().join("packs");
        fs::create_dir_all(&dir)?;
        let tmp = s.root().join("tmp").join(format!("{}.pack", std::process::id()));
        let mut w = Writer::create(&tmp)?;
        for h in &ids {
            w.push(h, &s.stored(h)?)?;
        }
        let path = dir.join(w.finish()?);
        read_index(&File::open(&tmp)?, fs::metadata(&tmp)?.len()).context("the new pack's index reads back damaged: nothing was changed")?;
        let written = Pack::open(&tmp)?;
        for h in &ids {
            let at = written.find(h).with_context(|| format!("{h} missing from the new pack: nothing was changed"))?;
            let got = written.read(at)?;
            let ok = if got.chunked { got == s.stored(h)? } else { blake3::hash(&got.data).to_hex().as_str() == h };
            if !ok {
                bail!("{h} reads back differently from the new pack: nothing was changed");
            }
        }
        fs::rename(&tmp, &path)?;
        File::open(&dir)?.sync_all()?;
        done.objects = ids.len();
        done.after = fs::metadata(&path)?.len();
        // The new pack is in place: readers that miss a file below will find it there.
        for p in old.iter().filter(|p| p.path != path) {
            fs::remove_file(&p.path)?;
        }
    }
    for h in &loose {
        s.remove_loose(h)?;
    }
    s.forget_packs();
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Entry, Kind};
    use std::collections::BTreeMap;

    fn temp(name: &str) -> (PathBuf, Store) {
        let d = std::env::temp_dir().join(format!("fil-unit-pack-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let s = Store::init(&d).unwrap();
        (d, s)
    }

    /// `n` versions of a 40 KiB file (more than one block from 100 up), one changeset each.
    fn history(s: &Store, from: usize, n: usize) -> Vec<(Hash, Vec<u8>)> {
        let mut out = vec![];
        let mut parent = s.get_ref("main").unwrap();
        for i in from..from + n {
            let text: Vec<u8> = (0..1000).map(|line| format!("line {line:04} of the file, version {:05}\n", if line == i % 1000 { i } else { 0 })).collect::<String>().into_bytes();
            let blob = s.put(&text).unwrap().0;
            let changes = BTreeMap::from([(format!("f{}.txt", i % 3), Some(Entry { blob: blob.clone(), kind: Kind::File }))]);
            let id = s.put_changeset(&Changeset { parents: parent.clone().into_iter().collect(), changes, time: i as i64, ..Default::default() }).unwrap();
            s.cas_ref("main", parent.as_deref(), &id).unwrap();
            parent = Some(id.clone());
            out.push((id.clone(), s.get(&id).unwrap()));
            out.push((blob, text));
        }
        out
    }

    /// Big enough to be stored as chunks.
    fn big(s: &Store) -> (Hash, Vec<u8>) {
        let mut x = 7u64;
        let data: Vec<u8> = (0..200 << 10).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
        (s.put(&data).unwrap().0, data)
    }

    fn all_read_back(s: &Store, objects: &[(Hash, Vec<u8>)]) {
        for (h, data) in objects {
            assert!(s.has(h));
            assert_eq!(&s.get(h).unwrap(), data, "{h}");
        }
    }

    fn only_pack(s: &Store) -> PathBuf {
        let mut files = fs::read_dir(s.root().join("packs")).unwrap().map(|e| e.unwrap().path());
        let one = files.next().unwrap();
        assert!(files.next().is_none());
        one
    }

    #[test]
    fn everything_reads_back_through_repacks() {
        let (d, s) = temp("round");
        let mut objects = history(&s, 0, 150);
        objects.push(big(&s));
        let head = s.get_ref("main").unwrap().unwrap();
        let tree = s.tree(&head).unwrap();
        let early = Store::at(&d).unwrap();
        assert!(early.packs(false).unwrap().is_empty());

        let r = repack(&s, false).unwrap();
        assert!(r.objects > objects.len(), "chunks too");
        assert_eq!(s.loose_objects().unwrap(), Vec::<Hash>::new());
        // 200 KiB of the data is random; the 150 versions of ~40 KiB add very little on top.
        assert!(r.after < 300 << 10 && r.before > 1 << 20, "{r:?}");
        let pack = Pack::open(&only_pack(&s)).unwrap();
        assert!(pack.blocks.len() > 1);
        all_read_back(&s, &objects);
        all_read_back(&early, &objects); // opened before the pack existed
        assert_eq!(s.tree(&head).unwrap(), tree);
        assert_eq!(s.resolve(&head[..12]).unwrap(), head);
        assert!(!s.put(&objects[1].1).unwrap().1, "already packed: not written again");
        assert!(s.loose_objects().unwrap().is_empty());
        assert_eq!(repack(&s, false).unwrap().objects, 0);

        objects.extend(history(&s, 150, 5));
        assert_eq!(repack(&s, false).unwrap().objects, 10);
        assert_eq!(s.packs(true).unwrap().len(), 2);
        let merged = repack(&s, true).unwrap();
        assert_eq!(merged.objects, r.objects + 10);
        only_pack(&s);
        all_read_back(&s, &objects);
        all_read_back(&early, &objects); // still holds the packs that were merged away
        all_read_back(&Store::at(&d).unwrap(), &objects);
    }

    #[test]
    fn a_damaged_index_is_rebuilt_and_a_damaged_block_is_never_trusted() {
        let (d, s) = temp("damage");
        let mut objects = history(&s, 0, 4);
        objects.push(big(&s));
        repack(&s, false).unwrap();
        let path = only_pack(&s);
        let good = fs::read(&path).unwrap();
        // Index, then footer: both rebuilt from the blocks.
        for from_end in [FOOTER + 5, 3] {
            let mut bad = good.clone();
            let at = bad.len() - from_end;
            bad[at] ^= 1;
            fs::write(&path, bad).unwrap();
            all_read_back(&Store::at(&d).unwrap(), &objects);
        }
        let mut bad = good.clone();
        bad[MAGIC.len() + 40] ^= 0xff; // inside the first block
        fs::write(&path, bad).unwrap();
        let s = Store::at(&d).unwrap();
        for (h, data) in &objects {
            assert!(s.get(h).map_or(true, |got| &got == data), "wrong bytes for {h}");
        }
        assert!(objects.iter().any(|(h, _)| s.get(h).is_err()));
        assert!(repack(&s, true).is_err(), "never rewrite a pack from a damaged one");
        assert!(path.exists());
    }

    #[test]
    fn a_corrupt_object_stops_the_repack_and_leftovers_are_cleared() {
        let (_, s) = temp("corrupt");
        let objects = history(&s, 0, 3);
        let (h, data) = &objects[1];
        let file = s.root().join("objects").join(&h[..2]).join(&h[2..]);
        fs::write(&file, zstd::encode_all(&b"evil"[..], 3).unwrap()).unwrap();
        let before = s.loose_objects().unwrap().len();
        assert!(repack(&s, false).is_err());
        assert_eq!(s.loose_objects().unwrap().len(), before);
        assert!(s.packs(true).unwrap().is_empty());
        // Repaired, packed, then a loose copy shows up again (a repack that died before deleting).
        fs::write(&file, zstd::encode_all(&data[..], 3).unwrap()).unwrap();
        repack(&s, false).unwrap();
        fs::write(&file, zstd::encode_all(&data[..], 3).unwrap()).unwrap();
        let r = repack(&s, false).unwrap();
        assert_eq!((r.objects, r.loose), (0, 1));
        assert!(!file.exists());
        all_read_back(&s, &objects);
    }

    #[test]
    fn readers_and_writers_carry_on_during_repacks() {
        let (d, s) = temp("busy");
        let objects = history(&s, 0, 20);
        let done = std::sync::atomic::AtomicBool::new(false);
        let written = std::thread::scope(|sc| {
            let reader = sc.spawn(|| {
                let s = Store::at(&d).unwrap();
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    all_read_back(&s, &objects);
                }
            });
            let writer = sc.spawn(|| {
                let s = Store::at(&d).unwrap();
                (0..200).map(|i| { let data = format!("new object {i}").into_bytes(); (s.put(&data).unwrap().0, data) }).collect::<Vec<_>>()
            });
            for i in 0..6 {
                repack(&s, i % 2 == 1).unwrap();
            }
            let written = writer.join().unwrap();
            repack(&s, true).unwrap();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            reader.join().unwrap();
            written
        });
        let fresh = Store::at(&d).unwrap();
        all_read_back(&fresh, &objects);
        all_read_back(&fresh, &written);
    }
}
