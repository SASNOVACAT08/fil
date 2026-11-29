//! On-disk store: content-addressed objects (BLAKE3 + zstd), an append-only
//! changeset log (WAL), and refs moved by compare-and-swap.
//!
//! Layout of `.fil/`: `objects/ab/cdef…`, `wal`, `oplog`, `refs/<name>`, `locks/<name>`,
//! `workspaces/<name>` (its directory), `txn/` (multi-ref updates in flight), `tmp/`,
//! `cache/` (derived data: safe to delete, rebuilt on demand), `packs/` (see `pack.rs`).
//! An object is loose (its own file) until `fil repack` moves it into a pack.

use crate::pack::{Pack, Stored};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// BLAKE3 hash, 64 lowercase hex chars.
pub type Hash = String;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Exec,
    Symlink,
    /// Git submodule; the blob holds the target commit id.
    Gitlink,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Exec => "exec",
            Kind::Symlink => "symlink",
            Kind::Gitlink => "gitlink",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub blob: Hash,
    pub kind: Kind,
}

/// One entry of the history. Unlike a git commit it stores no tree, only the
/// files that changed relative to its first parent.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Changeset {
    pub parents: Vec<Hash>,
    /// path -> new entry; `None` means deleted.
    pub changes: BTreeMap<String, Option<Entry>>,
    pub author: String,
    pub time: i64,
    pub message: String,
    /// Who/what produced the change (agent, session, intent, git commit id…).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provenance: BTreeMap<String, String>,
    /// Paths left unmerged by a rebase. Only working-copy changesets carry
    /// conflicts: `commit` and `land` refuse them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conflicts: BTreeMap<String, Conflict>,
}

/// The three sides of an unmerged path; the working copy holds conflict markers.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Conflict {
    pub base: Option<Entry>,
    pub ours: Option<Entry>,
    pub theirs: Option<Entry>,
}

pub type Tree = BTreeMap<String, Entry>;

/// One state change of a workspace, appended to `.fil/oplog`; `undo` replays it backwards.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Op {
    pub time: i64,
    pub workspace: String,
    pub op: String,
    /// Working-copy changeset before and after.
    pub before: Option<Hash>,
    pub after: Hash,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<RefMove>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RefMove {
    pub name: String,
    pub from: Option<Hash>,
    pub to: Hash,
}

/// A directory where one agent works, found through its `.fil` pointer file:
/// repository path, name, trunk ref, then the sparse view (one path prefix per line).
#[derive(Clone)]
pub struct Workspace {
    pub name: String,
    pub dir: PathBuf,
    /// The ref this workspace lands on.
    pub trunk: String,
    /// Path prefixes present on disk; empty means everything.
    pub sparse: Vec<String>,
}

impl Workspace {
    pub fn in_view(&self, path: &str) -> bool {
        self.sparse.is_empty() || self.sparse.iter().any(|p| path == p || path.strip_prefix(p.as_str()).is_some_and(|r| r.starts_with('/')))
    }

    pub fn save(&self, repo: &Path) -> Result<()> {
        let mut text = format!("{}\n{}\n{}\n", repo.display(), self.name, self.trunk);
        for p in &self.sparse {
            text += &format!("{p}\n");
        }
        Ok(fs::write(self.dir.join(".fil"), text)?)
    }

    fn load(dir: &Path) -> Result<(PathBuf, Workspace)> {
        let p = dir.join(".fil");
        let text = fs::read_to_string(&p)?;
        let mut lines = text.lines();
        let (Some(root), Some(name)) = (lines.next(), lines.next()) else { bail!("corrupt {}", p.display()) };
        let trunk = lines.next().unwrap_or("main").to_string();
        let ws = Workspace { name: name.into(), dir: dir.to_path_buf(), trunk, sparse: lines.map(String::from).collect() };
        Ok((PathBuf::from(root), ws))
    }
}

pub struct Store {
    root: PathBuf,
    pub workspace: Option<Workspace>,
    /// Open packs; `None` until first needed.
    packs: Mutex<Option<Vec<Arc<Pack>>>>,
    backing: Option<Arc<dyn Backing>>,
}

/// Where objects not on this disk are kept, for a server whose disk is only a cache
/// (denim with its objects in S3). Objects read from it are kept here afterwards.
pub trait Backing: Send + Sync {
    fn has(&self, h: &str) -> bool;
    /// `None` when it doesn't have the object.
    fn get(&self, h: &str) -> Result<Option<Vec<u8>>>;
}

/// A pack and where in it an object is.
pub(crate) type Packed = (Arc<Pack>, (u32, u32));

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl Store {
    pub fn init(dir: &Path) -> Result<Store> {
        let root = dir.join(".fil");
        if root.exists() {
            bail!("{} already exists", root.display());
        }
        for d in ["objects", "refs", "locks", "tmp", "workspaces"] {
            fs::create_dir_all(root.join(d))?;
        }
        File::create(root.join("wal"))?;
        Ok(Store::new(root, None))
    }

    fn new(root: PathBuf, workspace: Option<Workspace>) -> Store {
        Store { root, workspace, packs: Mutex::default(), backing: None }
    }

    pub fn with_backing(mut self, b: Arc<dyn Backing>) -> Store {
        self.backing = Some(b);
        self
    }

    /// Finds the repository from `start`: a `.fil` directory, or a `.fil` file
    /// (workspace pointer: repository path, then workspace name).
    pub fn open(start: &Path) -> Result<Store> {
        for dir in start.ancestors() {
            let p = dir.join(".fil");
            if p.is_dir() {
                return Ok(Store::new(p, None));
            }
            if p.is_file() {
                let (root, ws) = Workspace::load(dir)?;
                if !root.is_dir() {
                    bail!("{} points to missing repository {}", p.display(), root.display());
                }
                return Ok(Store::new(root, Some(ws)));
            }
        }
        bail!("not a fil repository (run `fil init`)")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The repository whose `.fil` is exactly in `dir` (no search in parent directories).
    pub fn at(dir: &Path) -> Result<Store> {
        let root = dir.join(".fil");
        if !root.is_dir() {
            bail!("no repository in {}", dir.display());
        }
        Ok(Store::new(root, None))
    }

    /// Whether the object is in the store (or in its backing).
    pub fn has(&self, h: &str) -> bool {
        self.has_here(h) || (is_hash(h) && self.backing.as_ref().is_some_and(|b| b.has(h)))
    }

    /// Whether the object is on this disk.
    pub fn has_here(&self, h: &str) -> bool {
        is_hash(h) && (self.obj_path(h).exists() || matches!(self.in_pack(h, true), Ok(Some(_))))
    }

    /// Another workspace of this repository, by name.
    pub fn load_workspace(&self, name: &str) -> Result<Workspace> {
        let dir = fs::read_to_string(self.root.join("workspaces").join(name)).with_context(|| format!("no workspace {name:?}"))?;
        Ok(Workspace::load(Path::new(&dir))?.1)
    }

    fn obj_path(&self, h: &str) -> PathBuf {
        self.root.join("objects").join(&h[..2]).join(&h[2..])
    }

    /// Open packs. With `rescan`, also those another process has added since.
    pub(crate) fn packs(&self, rescan: bool) -> Result<Vec<Arc<Pack>>> {
        let mut open = self.packs.lock().unwrap();
        if open.is_none() || rescan {
            let mut list = open.take().unwrap_or_default();
            match fs::read_dir(self.root.join("packs")) {
                Ok(rd) => {
                    for e in rd {
                        let path = e?.path();
                        if path.extension().is_none_or(|x| x != "pack") || list.iter().any(|p| p.path == path) {
                            continue;
                        }
                        match Pack::open(&path) {
                            Ok(p) => list.push(Arc::new(p)),
                            // Merged into another one since we listed it.
                            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            *open = Some(list);
        }
        Ok(open.clone().unwrap_or_default())
    }

    pub(crate) fn forget_packs(&self) {
        *self.packs.lock().unwrap() = None;
    }

    /// The pack holding `h`. With `rescan`, looks for new packs before giving up.
    pub(crate) fn in_pack(&self, h: &str, rescan: bool) -> Result<Option<Packed>> {
        let find = |packs: Vec<Arc<Pack>>| packs.into_iter().find_map(|p| p.find(h).map(|at| (p, at)));
        Ok(match find(self.packs(false)?) {
            None if rescan => find(self.packs(true)?),
            found => found,
        })
    }

    /// Hashes of the objects that have their own file.
    pub(crate) fn loose_objects(&self) -> Result<Vec<Hash>> {
        let mut out = vec![];
        for dir in fs::read_dir(self.root.join("objects"))? {
            let dir = dir?;
            let first = dir.file_name().to_string_lossy().into_owned();
            for e in fs::read_dir(dir.path())? {
                let h = format!("{first}{}", e?.file_name().to_string_lossy());
                if is_hash(&h) {
                    out.push(h);
                }
            }
        }
        Ok(out)
    }

    /// Disk space a loose object takes (whole blocks, not just its bytes).
    pub(crate) fn loose_size(&self, h: &str) -> u64 {
        fs::metadata(self.obj_path(h)).map_or(0, |m| m.blocks() * 512)
    }

    /// Only for `repack`, once the object is safely in a pack.
    pub(crate) fn remove_loose(&self, h: &str) -> Result<()> {
        match fs::remove_file(self.obj_path(h)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()), // the directory stays: a concurrent writer may be about to use it
        }
    }

    /// Write to tmp then rename, so readers never see a partial file.
    pub fn write_atomic(&self, dest: &Path, data: &[u8]) -> Result<()> {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self.root.join("tmp").join(format!("{}-{n}", std::process::id()));
        let fail = |e: std::io::Error| anyhow::Error::from(e).context(format!("writing {} (is the repository writable?)", dest.display()));
        fs::write(&tmp, data).map_err(fail)?;
        fs::rename(&tmp, dest).map_err(fail)?;
        Ok(())
    }

    /// Stores bytes; returns their hash and whether they were new. Big objects are
    /// stored as a list of content-defined chunks, so a small edit stores only a few new chunks.
    /// The hash is always that of the whole content.
    pub fn put(&self, data: &[u8]) -> Result<(Hash, bool)> {
        if data.len() < CHUNK_THRESHOLD {
            return self.put_plain(data);
        }
        let h = blake3::hash(data).to_hex().to_string();
        let p = self.obj_path(&h);
        if p.exists() || self.in_pack(&h, false)?.is_some() {
            return Ok((h, false));
        }
        let mut manifest = CHUNK_MAGIC.to_vec();
        for c in chunks(data) {
            manifest.extend_from_slice(self.put_plain(c)?.0.as_bytes());
            manifest.push(b'\n');
        }
        fs::create_dir_all(p.parent().unwrap())?;
        self.write_atomic(&p, &manifest)?;
        Ok((h, true))
    }

    fn put_plain(&self, data: &[u8]) -> Result<(Hash, bool)> {
        let h = blake3::hash(data).to_hex().to_string();
        let p = self.obj_path(&h);
        if p.exists() || self.in_pack(&h, false)?.is_some() {
            return Ok((h, false));
        }
        fs::create_dir_all(p.parent().unwrap())?;
        self.write_atomic(&p, &zstd::encode_all(data, 3)?)?;
        Ok((h, true))
    }

    pub fn get(&self, h: &str) -> Result<Vec<u8>> {
        let stored = match self.stored(h) {
            // A lazy clone asks its hub for the contents it skipped.
            Err(_) if !self.has_here(h) && self.fill(h)? => self.stored(h),
            r => r,
        };
        let stored = stored.with_context(|| format!("object {h} is unreadable or corrupt"))?;
        let data = if stored.chunked {
            let mut d = Vec::new();
            for c in stored.data.split(|&b| b == b'\n').filter(|c| !c.is_empty()) {
                let c = std::str::from_utf8(c)?;
                // Chunks are always plain: a manifest can't point at another manifest (or itself).
                d.extend(self.get_plain(c).with_context(|| format!("chunk of {h}"))?);
            }
            d
        } else {
            stored.data
        };
        if blake3::hash(&data).to_hex().as_str() != h {
            bail!("object {h} is corrupt");
        }
        Ok(data)
    }

    /// Brings a missing object here: from the backing, or from a lazy clone's hub.
    fn fill(&self, h: &str) -> Result<bool> {
        let Some(b) = &self.backing else { return Ok(crate::remote::fetch_missing(self, [h.to_string()])? > 0) };
        let Some(data) = b.get(h)? else { return Ok(false) };
        if blake3::hash(&data).to_hex().as_str() != h {
            bail!("object {h} is corrupt in the backing store");
        }
        self.put(&data)?;
        Ok(true)
    }

    fn get_plain(&self, h: &str) -> Result<Vec<u8>> {
        let stored = self.stored(h)?;
        if stored.chunked || blake3::hash(&stored.data).to_hex().as_str() != h {
            bail!("object {h} is corrupt");
        }
        Ok(stored.data)
    }

    /// What is kept under `h`, from its own file or from a pack; not verified.
    pub(crate) fn stored(&self, h: &str) -> Result<Stored> {
        if !is_hash(h) {
            bail!("invalid hash {h:?}");
        }
        match fs::read(self.obj_path(h)) {
            Ok(raw) => Ok(match raw.strip_prefix(CHUNK_MAGIC) {
                Some(list) => Stored { chunked: true, data: list.to_vec() },
                None => Stored { chunked: false, data: zstd::decode_all(&raw[..])? },
            }),
            // Not loose (or just repacked): packs are published before loose files go.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let (pack, at) = self.in_pack(h, true)?.with_context(|| format!("object {h} not found"))?;
                pack.read(at)
            }
            Err(e) => Err(e).with_context(|| format!("reading object {h}")),
        }
    }

    pub fn put_changeset(&self, cs: &Changeset) -> Result<Hash> {
        let (h, new) = self.put(&serde_json::to_vec(cs)?)?;
        if new {
            // Object first, then log: the WAL never points at a missing object.
            // One small write per line: O_APPEND keeps concurrent appends whole on local disks.
            OpenOptions::new()
                .append(true)
                .open(self.root.join("wal"))?
                .write_all(format!("{h}\n").as_bytes())?;
        }
        Ok(h)
    }

    pub fn changeset(&self, h: &str) -> Result<Changeset> {
        serde_json::from_slice(&self.get(h)?).with_context(|| format!("{h} is not a changeset"))
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<Hash>> {
        check_ref_name(name)?;
        self.recover_txns()?;
        self.read_ref(name)
    }

    fn read_ref(&self, name: &str) -> Result<Option<Hash>> {
        match fs::read_to_string(self.root.join("refs").join(name)) {
            Ok(s) if is_hash(s.trim()) => Ok(Some(s.trim().to_string())),
            Ok(_) => bail!("ref {name} is damaged: .fil/refs/{name} should hold a 64-character hash (`fil oplog` shows its past values)"),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::Error::from(e).context(format!("reading ref {name}"))),
        }
    }

    /// Moves `name` from `expected` to `new`. Fails, without retrying, if someone moved it first.
    pub fn cas_ref(&self, name: &str, expected: Option<&str>, new: &str) -> Result<()> {
        if !self.try_cas_ref(name, expected, new)? {
            let current = self.get_ref(name)?;
            bail!("ref {name} moved: expected {}, found {}", expected.unwrap_or("none"), current.as_deref().unwrap_or("none"));
        }
        Ok(())
    }

    pub fn delete_ref(&self, name: &str) -> Result<()> {
        check_ref_name(name)?;
        if name.starts_with(crate::release::PREFIX) {
            bail!("{name} is a release: releases are never deleted");
        }
        self.recover_txns()?;
        let _lock = self.lock(name)?;
        Ok(fs::remove_file(self.root.join("refs").join(name))?)
    }

    /// Like `cas_ref`, but `Ok(false)` when the ref moved, so callers can rebase and retry.
    pub fn try_cas_ref(&self, name: &str, expected: Option<&str>, new: &str) -> Result<bool> {
        self.try_cas_refs(&[(name, expected, new)])
    }

    /// Moves several refs at once, all or nothing: `(name, expected, new)` each.
    /// `Ok(false)` if any of them moved.
    pub fn try_cas_refs(&self, moves: &[(&str, Option<&str>, &str)]) -> Result<bool> {
        let mut moves = moves.to_vec();
        moves.sort_by_key(|m| m.0); // one global lock order: no deadlock between writers
        for (i, (name, expected, new)) in moves.iter().enumerate() {
            check_ref_name(name)?;
            if expected.is_some() && name.starts_with(crate::release::PREFIX) {
                bail!("{name} is a release: releases never move");
            }
            if i > 0 && moves[i - 1].0 == *name {
                bail!("ref {name} listed twice");
            }
            self.changeset(new)?; // no dangling refs
        }
        self.recover_txns()?;
        let _locks = self.lock_refs(moves.iter().map(|m| m.0))?; // held for reads + renames
        for (name, expected, _) in &moves {
            if self.read_ref(name)?.as_deref() != *expected {
                return Ok(false);
            }
        }
        let refs: Vec<(String, String)> = moves.iter().map(|(n, _, h)| (n.to_string(), h.to_string())).collect();
        // Several refs: the txn file is the commit point. If we die before deleting it,
        // the next reader finishes the job (`recover_txns`).
        let txn = (refs.len() > 1).then(|| self.root.join("txn").join(format!("{}-{}", std::process::id(), TMP_COUNTER.fetch_add(1, Ordering::Relaxed))));
        if let Some(t) = &txn {
            fs::create_dir_all(t.parent().unwrap())?;
            self.write_atomic(t, &serde_json::to_vec(&refs)?)?;
        }
        self.write_refs(&refs)?;
        if let Some(t) = txn {
            fs::remove_file(t)?;
        }
        Ok(true)
    }

    /// A named lock, held until the file is dropped.
    pub fn lock(&self, name: &str) -> Result<File> {
        Ok(self.lock_refs(std::iter::once(name))?.pop().unwrap())
    }

    fn lock_refs<'a>(&self, names: impl Iterator<Item = &'a str>) -> Result<Vec<File>> {
        names
            .map(|n| {
                let f = File::create(self.root.join("locks").join(n))?;
                f.lock()?;
                Ok(f)
            })
            .collect()
    }

    fn write_refs(&self, refs: &[(String, String)]) -> Result<()> {
        for (name, h) in refs {
            self.write_atomic(&self.root.join("refs").join(name), format!("{h}\n").as_bytes())?;
        }
        Ok(())
    }

    /// Finishes multi-ref updates left behind by a crashed writer. A live writer
    /// holds the locks, so we wait for it and then find its txn file gone.
    fn recover_txns(&self) -> Result<()> {
        let rd = match fs::read_dir(self.root.join("txn")) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for e in rd {
            let path = e?.path();
            let Ok(raw) = fs::read(&path) else { continue }; // finished meanwhile
            let mut refs: Vec<(String, String)> = serde_json::from_slice(&raw)?;
            refs.sort();
            let _locks = self.lock_refs(refs.iter().map(|r| r.0.as_str()))?;
            if path.exists() {
                self.write_refs(&refs)?;
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    pub fn append_op(&self, op: &Op) -> Result<()> {
        let line = format!("{}\n", serde_json::to_string(op)?);
        OpenOptions::new().create(true).append(true).open(self.root.join("oplog"))?.write_all(line.as_bytes())?;
        Ok(())
    }

    /// All ops; an op's id is its index.
    pub fn ops(&self) -> Result<Vec<Op>> {
        match fs::read_to_string(self.root.join("oplog")) {
            Ok(s) => s.lines().map(|l| Ok(serde_json::from_str(l)?)).collect(),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    pub fn refs(&self) -> Result<BTreeMap<String, Hash>> {
        let mut out = BTreeMap::new();
        for e in fs::read_dir(self.root.join("refs"))? {
            let name = e?.file_name().to_string_lossy().into_owned();
            if let Some(h) = self.get_ref(&name)? {
                out.insert(name, h);
            }
        }
        Ok(out)
    }

    /// `main`, `@` (this workspace's working copy), a release (`v1.2`), a hash or unique prefix
    /// (4+ hex chars), optionally `~N` (Nth first parent).
    pub fn resolve(&self, rev: &str) -> Result<Hash> {
        let (base, n) = match rev.rsplit_once('~') {
            Some((b, n)) => (b, n.parse::<usize>().with_context(|| format!("bad revision {rev:?}"))?),
            None => (rev, 0),
        };
        let from_ref = match (&self.workspace, base) {
            (Some(ws), "@") => self.get_ref(&format!("ws.{}", ws.name))?,
            (None, "@") => bail!("`@` only exists inside a workspace"),
            // A release can be named without its prefix: `fil log v1.2`.
            _ if check_ref_name(base).is_ok() => match self.get_ref(base)? {
                None if check_ref_name(&format!("{}{base}", crate::release::PREFIX)).is_ok() => self.get_ref(&format!("{}{base}", crate::release::PREFIX))?,
                h => h,
            },
            _ => None,
        };
        let mut h = match from_ref {
            Some(h) => h,
            None => self.find_prefix(base)?,
        };
        for _ in 0..n {
            h = self.changeset(&h)?.parents.first().cloned().with_context(|| format!("{rev}: history is shorter"))?;
        }
        Ok(h)
    }

    fn find_prefix(&self, p: &str) -> Result<Hash> {
        if p.len() < 4 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("unknown revision {p:?}");
        }
        let p = p.to_ascii_lowercase();
        let mut found: Vec<Hash> = self.packs(true)?.iter().flat_map(|pack| pack.with_prefix(&p)).collect();
        if let Ok(rd) = fs::read_dir(self.root.join("objects").join(&p[..2])) {
            for e in rd {
                let n = e?.file_name().to_string_lossy().into_owned();
                if n.starts_with(&p[2..]) {
                    found.push(format!("{}{n}", &p[..2]));
                }
            }
        }
        found.sort();
        found.dedup(); // loose and packed at once is one object
        match found.len() {
            1 => Ok(found.pop().unwrap()),
            0 => bail!("unknown revision {p:?}"),
            _ => bail!("ambiguous revision {p:?}"),
        }
    }

    /// Full file list at a changeset: the nearest cached tree on its first-parent chain,
    /// plus the changes since. A long replay leaves a cached tree behind for next time.
    pub fn tree(&self, id: &str) -> Result<Tree> {
        let mut tree = Tree::new();
        let mut chain = vec![];
        let mut cur = Some(id.to_string());
        while let Some(h) = cur {
            if let Some(cached) = self.read_cache("trees", &h) {
                tree = cached;
                break;
            }
            let cs = self.changeset(&h)?;
            cur = cs.parents.first().cloned();
            chain.push(cs);
        }
        // Cache the parent's tree rather than `id`'s: `id` is often a short-lived working copy.
        let keep = (chain.len() > SNAPSHOT_EVERY).then(|| chain[0].parents.first().cloned()).flatten();
        for (i, cs) in chain.iter().enumerate().rev() {
            apply(&mut tree, &cs.changes);
            if i == 1 && let Some(parent) = &keep {
                let _ = self.write_cache("trees", parent, &tree, SNAPSHOTS_KEPT); // a cache that can't be written is only slower
            }
        }
        Ok(tree)
    }

    /// Changesets on `id`'s first-parent chain that changed `path` or a file under it, newest first.
    /// Read from a per-path index cached like trees, so the cost is the changes since the last cache.
    pub fn path_history(&self, id: &str, path: &str) -> Result<Vec<Hash>> {
        let mut ix = PathIndex::default();
        let mut chain = vec![];
        let mut cur = Some(id.to_string());
        while let Some(h) = cur {
            if let Some(cached) = self.read_cache("paths", &h) {
                ix = cached;
                break;
            }
            let cs = self.changeset(&h)?;
            cur = cs.parents.first().cloned();
            chain.push((h, cs.changes.into_keys().collect::<Vec<_>>()));
        }
        let keep = chain.len() > SNAPSHOT_EVERY;
        for (i, (h, paths)) in chain.into_iter().enumerate().rev() {
            let at = ix.chain.len() as u32;
            ix.chain.push(h);
            for p in paths {
                ix.paths.entry(p).or_default().push(at);
            }
            if i == 1 && keep {
                let _ = self.write_cache("paths", ix.chain.last().unwrap(), &ix, INDEXES_KEPT);
            }
        }
        let dir = format!("{}/", path.trim_end_matches('/'));
        let mut at: Vec<u32> = ix.paths.get(path).into_iter().chain(ix.paths.range(dir.clone()..).take_while(|(p, _)| p.starts_with(&dir)).map(|(_, v)| v)).flatten().copied().collect();
        at.sort_unstable_by(|a, b| b.cmp(a));
        at.dedup();
        Ok(at.into_iter().map(|i| ix.chain[i as usize].clone()).collect())
    }

    fn cache_path(&self, kind: &str, id: &str) -> PathBuf {
        self.root.join("cache").join(kind).join(id)
    }

    /// `None` if absent or damaged: the caller replays history instead.
    fn read_cache<T: serde::de::DeserializeOwned>(&self, kind: &str, id: &str) -> Option<T> {
        if !is_hash(id) {
            return None; // parent ids can come from a pushed changeset: never use them as paths unchecked
        }
        let raw = fs::read(self.cache_path(kind, id)).ok()?;
        let (sum, body) = raw.split_at_checked(32)?;
        if sum != checksum(id, body) {
            return None;
        }
        serde_json::from_slice(&zstd::decode_all(body).ok()?).ok()
    }

    /// Writes a cache entry and keeps only the `kept` newest of its kind.
    fn write_cache<T: Serialize>(&self, kind: &str, id: &str, value: &T, kept: usize) -> Result<()> {
        let body = zstd::encode_all(&serde_json::to_vec(value)?[..], 1)?;
        let path = self.cache_path(kind, id);
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        self.write_atomic(&path, &[&checksum(id, &body)[..], &body].concat())?;
        let mut all: Vec<_> = fs::read_dir(dir)?.filter_map(|e| Some((e.as_ref().ok()?.metadata().ok()?.modified().ok()?, e.ok()?.path()))).collect();
        all.sort_by(|a, b| b.cmp(a));
        for (_, old) in all.into_iter().skip(kept) {
            let _ = fs::remove_file(old);
        }
        Ok(())
    }

    /// Tree of an optional changeset; `None` is the empty tree.
    pub fn tree_of(&self, id: Option<&str>) -> Result<Tree> {
        id.map_or(Ok(Tree::new()), |id| self.tree(id))
    }

    /// The newest changeset on both first-parent chains. Walks the two in step, so the cost
    /// is the distance to the fork, not the length of history.
    pub fn fork_point(&self, a: &str, b: &str) -> Result<Option<Hash>> {
        if a == b {
            return Ok(Some(a.to_string()));
        }
        let mut next = [Some(a.to_string()), Some(b.to_string())];
        let mut seen = [HashSet::new(), HashSet::new()];
        while next.iter().any(Option::is_some) {
            for side in 0..2 {
                let Some(h) = next[side].take() else { continue };
                if seen[1 - side].contains(&h) {
                    return Ok(Some(h));
                }
                next[side] = self.changeset(&h)?.parents.first().cloned();
                seen[side].insert(h);
            }
        }
        Ok(None)
    }

    /// Whether `ancestor` is `of` or one of its first parents. False if we don't have it.
    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        Ok(self.has(ancestor) && self.fork_point(ancestor, of)?.as_deref() == Some(ancestor))
    }
}

pub fn apply(tree: &mut Tree, changes: &BTreeMap<String, Option<Entry>>) {
    for (path, e) in changes {
        match e {
            Some(e) => tree.insert(path.clone(), e.clone()),
            None => tree.remove(path),
        };
    }
}

/// Paths whose entry differs between `a` and `b`, as (path, old, new).
pub fn diff_trees<'a>(a: &'a Tree, b: &'a Tree) -> Vec<(&'a str, Option<&'a Entry>, Option<&'a Entry>)> {
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter_map(|k| {
            let (x, y) = (a.get(k), b.get(k));
            (x != y).then_some((k.as_str(), x, y))
        })
        .collect()
}

/// A path with its accents composed (NFC): `é` as one character, not `e` plus a combining accent.
pub fn nfc(p: &str) -> std::borrow::Cow<'_, str> {
    if p.is_ascii() {
        return p.into();
    }
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc().normalize(p)
}

/// Pairs of paths that can't both exist on disk: a file where another path needs a directory
/// (`dir` and `dir/f`), or two spellings that differ only by case or by how accents are encoded
/// (`é` composed or decomposed): one file on macOS and Windows.
pub fn clashes(tree: &Tree) -> Vec<(String, String)> {
    let mut seen: std::collections::HashMap<String, &str> = Default::default(); // folded -> spelling
    let mut out = BTreeSet::new();
    for path in tree.keys() {
        let dirs = path.match_indices('/').map(|(i, _)| &path[..i]);
        for p in dirs.clone().chain([path.as_str()]) {
            let folded = nfc(p).to_lowercase();
            match seen.get(&folded) {
                Some(&o) if o != p => {
                    out.insert((o.to_string(), p.to_string()));
                }
                Some(_) => {}
                None => {
                    seen.insert(folded, p);
                }
            }
        }
        for d in dirs.filter(|d| tree.contains_key(*d)) {
            out.insert((d.to_string(), path.clone()));
        }
    }
    out.into_iter().collect()
}

/// Same letters as `git diff --name-status --no-renames`.
pub fn status(old: Option<&Entry>, new: Option<&Entry>) -> char {
    let category = |k: Kind| match k {
        Kind::File | Kind::Exec => 0,
        Kind::Symlink => 1,
        Kind::Gitlink => 2,
    };
    match (old, new) {
        (None, _) => 'A',
        (_, None) => 'D',
        (Some(o), Some(n)) if category(o.kind) != category(n.kind) => 'T',
        _ => 'M',
    }
}

/// A replay longer than this leaves a cached tree behind.
const SNAPSHOT_EVERY: usize = 128;
// shortcut: keeps the 16 newest cached trees; reading much older history replays further.
const SNAPSHOTS_KEPT: usize = 16;
// shortcut: an index holds the whole chain (a few MB at 100,000 changesets), so few are kept.
const INDEXES_KEPT: usize = 4;

/// Per-path history of one first-parent chain: `chain` oldest first, and for each path the
/// positions in `chain` of the changesets that changed it, in increasing order.
#[derive(Serialize, Deserialize, Default)]
struct PathIndex {
    chain: Vec<Hash>,
    paths: BTreeMap<String, Vec<u32>>,
}

fn checksum(id: &str, body: &[u8]) -> [u8; 32] {
    *blake3::Hasher::new().update(id.as_bytes()).update(body).finalize().as_bytes()
}

/// Objects this big or bigger are stored as chunks. zstd frames never start with the magic.
const CHUNK_THRESHOLD: usize = 64 << 10;
const CHUNK_MAGIC: &[u8] = b"FILCHUNKS\n";
const CHUNK_MIN: usize = 4 << 10;
const CHUNK_MAX: usize = 64 << 10;
/// 14 high bits must be zero: a cut every ~16 KiB on average.
const CHUNK_MASK: u64 = !0 << 50;

/// Random but fixed per-byte values for the gear hash (splitmix64 of the byte index).
const GEAR: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut i = 0;
    while i < 256 {
        let mut z = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
};

/// Content-defined chunking (gear rolling hash, as in FastCDC): cut points depend on
/// the last 64 bytes only, so an insertion shifts nothing but the chunks around it.
pub fn chunks(data: &[u8]) -> Vec<&[u8]> {
    let (mut out, mut start, mut h) = (vec![], 0, 0u64);
    for (i, &b) in data.iter().enumerate() {
        h = (h << 1).wrapping_add(GEAR[b as usize]);
        let len = i + 1 - start;
        if (len >= CHUNK_MIN && h & CHUNK_MASK == 0) || len >= CHUNK_MAX {
            out.push(&data[start..=i]);
            start = i + 1;
            h = 0;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

fn is_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn check_ref_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !ok {
        bail!("invalid ref name {name:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn clashes_find_file_dir_and_case_collisions() {
        let e = Entry { blob: "0".repeat(64), kind: Kind::File };
        let tree = |ps: &[&str]| -> Tree { ps.iter().map(|p| (p.to_string(), e.clone())).collect() };
        assert!(clashes(&tree(&["a", "b/c", "b/d", "README.md"])).is_empty());
        assert_eq!(clashes(&tree(&["dir", "dir/f"])), vec![("dir".into(), "dir/f".into())]);
        assert_eq!(clashes(&tree(&["README", "readme"])), vec![("README".into(), "readme".into())]);
        assert_eq!(clashes(&tree(&["Src/a", "src/b"])), vec![("Src".into(), "src".into())]);
        let (composed, decomposed) = ("r\u{e9}sum\u{e9}.md", "re\u{301}sume\u{301}.md");
        assert_eq!(nfc(decomposed), composed);
        assert_eq!(clashes(&tree(&[composed, decomposed])).len(), 1);
    }

    use super::*;
    use std::sync::Arc;

    fn temp_store(name: &str) -> Store {
        let d = std::env::temp_dir().join(format!("fil-unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Store::init(&d).unwrap()
    }

    fn cs(n: u32) -> Changeset {
        Changeset { author: "t".into(), time: n as i64, ..Default::default() }
    }

    #[test]
    fn cas_rejects_stale_expectation() {
        let s = temp_store("cas");
        let (a, b) = (s.put_changeset(&cs(1)).unwrap(), s.put_changeset(&cs(2)).unwrap());
        s.cas_ref("main", None, &a).unwrap();
        assert!(s.cas_ref("main", None, &b).is_err());
        s.cas_ref("main", Some(&a), &b).unwrap();
        assert_eq!(s.get_ref("main").unwrap(), Some(b));
        assert!(s.cas_ref("main", Some(&a), &a).is_err());
        assert!(s.cas_ref("../x", None, &a).is_err());
    }

    #[test]
    fn concurrent_cas_loses_no_update() {
        let s = Arc::new(temp_store("race"));
        let ids: Arc<Vec<Hash>> = Arc::new((0..400).map(|n| s.put_changeset(&cs(n)).unwrap()).collect());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (s, ids) = (s.clone(), ids.clone());
                std::thread::spawn(move || {
                    let mut wins = 0;
                    for _ in 0..50 {
                        loop {
                            let cur = s.get_ref("main").unwrap();
                            let i = cur.as_ref().map_or(0, |c| ids.iter().position(|x| x == c).unwrap() + 1);
                            if s.cas_ref("main", cur.as_deref(), &ids[i]).is_ok() {
                                wins += 1;
                                break;
                            }
                        }
                    }
                    wins
                })
            })
            .collect();
        let wins: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert_eq!(wins, 400);
        assert_eq!(s.get_ref("main").unwrap().as_ref(), ids.last());
    }

    #[test]
    fn multi_ref_cas_is_all_or_nothing_and_survives_a_crash() {
        let s = temp_store("multi");
        let (a, b, c) = (s.put_changeset(&cs(1)).unwrap(), s.put_changeset(&cs(2)).unwrap(), s.put_changeset(&cs(3)).unwrap());
        s.cas_ref("api", None, &a).unwrap();
        // web is not at `a`: nothing moves
        assert!(!s.try_cas_refs(&[("api", Some(&a), &b), ("web", Some(&a), &b)]).unwrap());
        assert_eq!(s.get_ref("api").unwrap(), Some(a.clone()));
        assert_eq!(s.get_ref("web").unwrap(), None);
        assert!(s.try_cas_refs(&[("web", None, &b), ("api", Some(&a), &b)]).unwrap());
        assert_eq!((s.get_ref("api").unwrap(), s.get_ref("web").unwrap()), (Some(b.clone()), Some(b.clone())));
        // A writer that died after its commit point: readers finish its update.
        fs::create_dir_all(s.root.join("txn")).unwrap();
        fs::write(s.root.join("txn/dead"), serde_json::to_vec(&[("api", &c), ("web", &c)]).unwrap()).unwrap();
        assert_eq!(s.get_ref("web").unwrap(), Some(c.clone()));
        assert_eq!(s.get_ref("api").unwrap(), Some(c));
        assert!(!s.root.join("txn/dead").exists());
    }

    #[test]
    fn big_objects_dedupe_across_small_edits() {
        let s = temp_store("chunks");
        // 1 MiB of pseudo-random bytes (incompressible, like a model checkpoint)
        let mut x = 1u64;
        let v1: Vec<u8> = (0..1 << 20).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
        let mut v2 = v1.clone();
        v2.splice(500_000..500_000, *b"inserted!");
        let size = |s: &Store| -> u64 { walk(&s.root.join("objects")) };
        let (h1, _) = s.put(&v1).unwrap();
        let after_v1 = size(&s);
        let (h2, _) = s.put(&v2).unwrap();
        let added = size(&s) - after_v1;
        assert!(added < 100 << 10, "second version added {added} bytes, expected a few chunks");
        assert_eq!(s.get(&h1).unwrap(), v1);
        assert_eq!(s.get(&h2).unwrap(), v2);
        assert!(chunks(&v1).iter().all(|c| c.len() <= CHUNK_MAX));
    }

    fn walk(d: &Path) -> u64 {
        fs::read_dir(d).unwrap().map(|e| {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() { walk(&e.path()) } else { e.metadata().unwrap().len() }
        }).sum()
    }

    /// A first-parent chain where changeset `i` writes file `i % 7`.
    fn chain(s: &Store, from: Option<Hash>, len: u32) -> Vec<Hash> {
        let mut parent = from;
        (0..len)
            .map(|i| {
                let blob = s.put(format!("{i}").as_bytes()).unwrap().0;
                let changes = BTreeMap::from([(format!("f{}", i % 7), Some(Entry { blob, kind: Kind::File }))]);
                let id = s.put_changeset(&Changeset { parents: parent.take().into_iter().collect(), changes, ..cs(i) }).unwrap();
                parent = Some(id.clone());
                id
            })
            .collect()
    }

    #[test]
    fn cached_trees_match_a_full_replay_and_damage_is_ignored() {
        let s = temp_store("treecache");
        let ids = chain(&s, None, 300);
        let (head, parent) = (&ids[299], &ids[298]);
        let first = s.tree(head).unwrap();
        assert!(s.cache_path("trees", parent).exists(), "a long replay caches the parent's tree");
        assert!(!s.cache_path("trees", head).exists());
        assert_eq!(s.tree(head).unwrap(), first);
        fs::remove_dir_all(s.root.join("cache")).unwrap();
        assert_eq!(s.tree(head).unwrap(), first, "same tree with and without the cache");
        let mut raw = fs::read(s.cache_path("trees", parent)).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        fs::write(s.cache_path("trees", parent), raw).unwrap();
        assert_eq!(s.tree(head).unwrap(), first, "a damaged cache is not trusted");
    }

    #[test]
    fn path_history_matches_a_full_walk_with_and_without_the_index() {
        let s = temp_store("pathindex");
        let mut ids = chain(&s, None, 300);
        let walk = |ids: &[Hash], p: &str| -> Vec<Hash> { ids.iter().rev().filter(|h| s.changeset(h).unwrap().changes.contains_key(p)).cloned().collect() };
        assert_eq!(s.path_history(&ids[299], "f3").unwrap(), walk(&ids, "f3"));
        assert!(s.cache_path("paths", &ids[298]).exists(), "a long replay caches the parent's index");
        ids.extend(chain(&s, Some(ids[299].clone()), 5));
        let blob = s.put(b"x").unwrap().0;
        let changes = BTreeMap::from([("d/x".to_string(), Some(Entry { blob, kind: Kind::File }))]);
        ids.push(s.put_changeset(&Changeset { parents: vec![ids.last().unwrap().clone()], changes, ..cs(9) }).unwrap());
        let head = ids.last().unwrap();
        assert_eq!(s.path_history(head, "f3").unwrap(), walk(&ids, "f3"), "the cached index plus the changes since");
        assert_eq!(s.path_history(head, "d").unwrap(), std::slice::from_ref(head), "a directory's history is its files'");
        assert!(s.path_history(head, "f").unwrap().is_empty(), "f is not a directory of f3");
        fs::remove_dir_all(s.root.join("cache")).unwrap();
        assert_eq!(s.path_history(head, "f3").unwrap(), walk(&ids, "f3"), "same without the cache");
    }

    #[test]
    fn fork_point_and_ancestry() {
        let s = temp_store("fork");
        let trunk = chain(&s, None, 10);
        let side = chain(&s, Some(trunk[3].clone()), 2);
        let other = chain(&s, None, 1);
        assert_eq!(s.fork_point(&trunk[9], &side[1]).unwrap(), Some(trunk[3].clone()));
        assert_eq!(s.fork_point(&side[1], &trunk[9]).unwrap(), Some(trunk[3].clone()));
        assert_eq!(s.fork_point(&trunk[9], &trunk[2]).unwrap(), Some(trunk[2].clone()));
        assert!(s.is_ancestor(&trunk[0], &trunk[9]).unwrap() && s.is_ancestor(&trunk[9], &trunk[9]).unwrap());
        assert!(!s.is_ancestor(&trunk[9], &trunk[0]).unwrap() && !s.is_ancestor(&side[1], &trunk[9]).unwrap());
        assert!(!s.is_ancestor(&"0".repeat(64), &trunk[9]).unwrap(), "unknown changeset");
        let lone = s.put_changeset(&cs(77)).unwrap();
        assert_eq!(s.fork_point(&lone, &other[0]).unwrap(), None);
    }

    #[test]
    fn corrupt_object_is_detected() {
        let s = temp_store("corrupt");
        let (h, _) = s.put(b"hello").unwrap();
        fs::write(s.obj_path(&h), zstd::encode_all(&b"evil"[..], 3).unwrap()).unwrap();
        assert!(s.get(&h).is_err());
    }
}
