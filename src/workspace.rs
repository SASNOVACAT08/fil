//! Workspaces: one directory per agent. Its working copy is itself a changeset
//! ("@", ref `ws.<name>`), rewritten by `snapshot` at the start of every command,
//! so there is no index, no lock to fight over, and nothing is ever "in progress".
//!
//! A workspace may be sparse: only some path prefixes are on disk, the rest stays
//! in the store (readable with `fil cat` / `fil ls`) until `fil expand` brings it in.

use crate::merge::{Merge, merge_entry};
use crate::verify::{self, Verified};
use crate::claims;
use crate::secrets::{self, Blocked};
use crate::store::{Changeset, Conflict, Entry, Hash, Kind, Op, RefMove, Store, Tree, Workspace, apply, diff_trees};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Something to resolve before going on (exit code 2): conflicted files, or paths that can't coexist.
#[derive(Debug)]
pub struct Conflicted(pub String);

impl std::fmt::Display for Conflicted {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Conflicted {}

fn unresolved(wc: &Changeset) -> anyhow::Error {
    let paths = wc.conflicts.keys().cloned().collect::<Vec<_>>().join(", ");
    Conflicted(format!("unresolved conflicts in {paths}: remove the <<<<<<< ||||||| ======= >>>>>>> markers (or `fil resolve <path>` to keep the file as it is), then commit")).into()
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn ws_ref(name: &str) -> String {
    format!("ws.{name}")
}

pub fn ctx(s: &Store) -> Result<&Workspace> {
    s.workspace.as_ref().context("not in a workspace (run `fil workspace add <name> <dir>`)")
}

/// A workspace's @ id and @.
fn current(s: &Store, ws: &Workspace) -> Result<(Hash, Changeset)> {
    let id = s.get_ref(&ws_ref(&ws.name))?.with_context(|| format!("workspace {} has no working copy", ws.name))?;
    let cs = s.changeset(&id)?;
    Ok((id, cs))
}

fn record(s: &Store, ws: &str, op: &str, before: Option<&str>, after: &str, refs: Vec<RefMove>) -> Result<()> {
    s.append_op(&Op { time: now(), workspace: ws.into(), op: op.into(), before: before.map(String::from), after: after.into(), refs })
}

pub(crate) fn clean_prefix(p: &str) -> Result<String> {
    let p = p.trim_end_matches('/');
    if p.is_empty() || p.starts_with('/') || p.split('/').any(|c| matches!(c, "" | "." | ".." | ".fil")) {
        bail!("bad path prefix {p:?}");
    }
    Ok(p.to_string())
}

pub fn add(s: &Store, name: &str, dir: &Path, rev: Option<&str>, trunk: &str, sparse: &[String]) -> Result<Hash> {
    let base = match rev {
        Some(r) => Some(s.resolve(r)?),
        None => s.get_ref(trunk)?,
    };
    let r = ws_ref(name);
    if s.get_ref(&r)?.is_some() {
        bail!("workspace {name} already exists");
    }
    if trunk.starts_with(crate::release::PREFIX) {
        bail!("{trunk} is a release, which never moves: start from it with --rev {} and land on a trunk", &trunk[crate::release::PREFIX.len()..]);
    }
    if dir.exists() && dir.read_dir()?.next().is_some() {
        bail!("{} is not empty", dir.display());
    }
    let sparse = sparse.iter().map(|p| clean_prefix(p)).collect::<Result<Vec<_>>>()?;
    fs::create_dir_all(dir)?;
    let ws = Workspace { name: name.into(), dir: dir.canonicalize()?, trunk: trunk.into(), sparse };
    let tree = s.tree_of(base.as_deref())?;
    checkout(s, &ws, &Tree::new(), &tree)?;
    let wc = s.put_changeset(&Changeset { parents: base.into_iter().collect(), author: name.into(), time: now(), ..Default::default() })?;
    s.cas_ref(&r, None, &wc)?;
    fs::create_dir_all(s.root().join("workspaces"))?;
    fs::write(s.root().join("workspaces").join(name), ws.dir.as_os_str().as_bytes())?;
    ws.save(s.root())?;
    record(s, name, "workspace add", None, &wc, vec![])?;
    Ok(wc)
}

#[derive(Serialize)]
pub struct WorkspaceInfo {
    pub name: String,
    pub path: String,
    pub trunk: Option<String>,
    pub sparse: Vec<String>,
    pub wc: Option<Hash>,
}

pub fn list(s: &Store) -> Result<Vec<WorkspaceInfo>> {
    let mut out = vec![];
    for e in fs::read_dir(s.root().join("workspaces"))? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let ws = s.load_workspace(&name).ok(); // its directory may have been deleted
        out.push(WorkspaceInfo {
            wc: s.get_ref(&ws_ref(&name))?,
            path: fs::read_to_string(e.path())?,
            trunk: ws.as_ref().map(|w| w.trunk.clone()),
            sparse: ws.map(|w| w.sparse).unwrap_or_default(),
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[derive(Serialize)]
pub struct Removed {
    pub workspace: String,
    pub path: String,
    /// Its last working copy, still in the store (`fil show`).
    pub wc: Option<Hash>,
    /// False when the folder was missing or no longer this workspace's: nothing was deleted.
    pub deleted: bool,
    pub claims_released: usize,
}

/// Unregisters workspace `name`, releases its claims and deletes its folder.
/// Without `force`, refused if it holds work that isn't committed and landed.
pub fn remove(s: &Store, name: &str, force: bool) -> Result<Removed> {
    let all = list(s)?;
    // Only a listed name goes further, so `name` can't be a path.
    let info = all.iter().find(|w| w.name == name).with_context(|| format!("no workspace {name:?}"))?;
    if s.ops()?.iter().find(|o| o.op == "workspace add").is_some_and(|o| o.workspace == name) {
        bail!("{name} is the main workspace (the first one created): it can't be removed");
    }
    if s.workspace.as_ref().is_some_and(|w| w.name == name) {
        bail!("can't remove {name} from inside it");
    }
    let dir = Path::new(&info.path);
    // Delete only a folder whose pointer still says it is this workspace of this repository.
    let repo = s.root().canonicalize()?;
    let ws = Store::open(dir)
        .ok()
        .filter(|o| o.root().canonicalize().is_ok_and(|r| r == repo))
        .and_then(|o| o.workspace)
        .filter(|w| w.name == name && w.dir == dir);
    if let Some(ws) = &ws {
        if std::env::current_dir()?.starts_with(dir) {
            bail!("can't remove {name} from inside {}", dir.display());
        }
        if let Some(o) = all.iter().find(|o| o.name != name && Path::new(&o.path).starts_with(dir)) {
            bail!("{} holds workspace {}: remove that one first", dir.display(), o.name);
        }
        if repo.starts_with(dir) {
            bail!("{} holds the repository itself", dir.display());
        }
        // Taken even when forced, so that what was on disk stays in the store.
        let snap = snapshot(s, ws);
        if !force {
            snap?;
            let (_, wc) = current(s, ws)?;
            if !wc.changes.is_empty() || !wc.conflicts.is_empty() || !secrets::quarantined(s, name)?.is_empty() {
                bail!("workspace {name} has uncommitted changes: commit and land them, or use --force to drop them");
            }
            if let Some(parent) = wc.parents.first()
                && !match s.get_ref(&ws.trunk)? {
                    Some(trunk) => s.is_ancestor(parent, &trunk)?,
                    None => false,
                }
            {
                bail!("workspace {name} has changes not landed on {}: land them, or use --force to drop them", ws.trunk);
            }
        }
    } else if !force {
        bail!("{} is missing or is no longer {name}'s folder, so its work can't be checked: --force unregisters it", dir.display());
    }
    let wc = s.get_ref(&ws_ref(name))?;
    let gone = |r: std::io::Result<()>| match r {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    // The folder goes first: if that fails, the workspace stays registered and can be removed again.
    if ws.is_some() {
        fs::remove_dir_all(dir).with_context(|| format!("deleting {}", dir.display()))?;
    }
    let claims_released = claims::release(s, name, &[])?;
    for d in ["claims", "quarantine", "cache/stat"] {
        gone(fs::remove_file(s.root().join(d).join(name)))?;
    }
    gone(fs::remove_dir_all(s.root().join("verify").join(name)))?;
    if let Some(wc) = &wc {
        s.delete_ref(&ws_ref(name))?;
        record(s, name, "workspace remove", Some(wc), wc, vec![])?;
    }
    fs::remove_file(s.root().join("workspaces").join(name))?;
    Ok(Removed { workspace: name.into(), path: info.path.clone(), wc, deleted: ws.is_some(), claims_released })
}

/// Records the files on disk into @ (a new @ if anything changed).
pub fn snapshot(s: &Store, ws: &Workspace) -> Result<Hash> {
    let (cur, wc) = current(s, ws)?;
    let parent = s.tree_of(wc.parents.first().map(String::as_str))?;
    let mut wc_tree = parent.clone();
    apply(&mut wc_tree, &wc.changes);
    let cache = s.root().join("cache/stat").join(&ws.name);
    let mut disk = scan(s, &ws.dir, Some(&cache))?; // hashes only: content is stored below, once checked
    if cfg!(target_os = "macos") {
        disk = same_spelling(disk, &wc_tree);
    }
    // Files created outside a sparse view join the view.
    let outside: Vec<String> = disk.keys().filter(|p| !ws.in_view(p)).cloned().collect();
    let ws = &if outside.is_empty() {
        ws.clone()
    } else {
        let mut w = ws.clone();
        w.sparse.extend(outside);
        w.save(s.root())?;
        w
    };
    for (p, e) in &wc_tree {
        // Not on disk on purpose: submodules, and everything outside the view.
        if (e.kind == Kind::Gitlink || !ws.in_view(p)) && !disk.contains_key(p) {
            disk.insert(p.clone(), e.clone());
        }
    }
    // Secrets firewall: new content is checked before it's stored. A file that holds a
    // secret is left out of @ (its previous version, if any, stays) and quarantined.
    let allow = secrets::allowlist(&ws.dir);
    let mut blocked = vec![];
    let changed: Vec<(String, Entry)> = disk.iter().filter(|(p, e)| wc_tree.get(*p) != Some(*e) && e.kind != Kind::Gitlink).map(|(p, e)| (p.clone(), e.clone())).collect();
    for (path, e) in changed {
        let full = ws.dir.join(&path);
        let data = if e.kind == Kind::Symlink { fs::read_link(&full)?.into_os_string().into_vec() } else { fs::read(&full)? };
        let hit = if e.kind == Kind::Symlink || secrets::allowed(&allow, &path) { None } else { secrets::check(&path, &data) };
        match hit {
            Some(b) => {
                blocked.push(b);
                match wc_tree.get(&path) {
                    Some(old) => disk.insert(path, old.clone()),
                    None => disk.remove(&path),
                };
            }
            // Read again, so store what's on disk now even if it changed since the scan.
            None => {
                disk.insert(path, Entry { blob: s.put(&data)?.0, kind: e.kind });
            }
        }
    }
    secrets::save_quarantine(s, &ws.name, &blocked)?;
    if disk == wc_tree {
        return Ok(cur);
    }
    let changes = diff_trees(&parent, &disk).into_iter().map(|(p, _, n)| (p.to_string(), n.cloned())).collect();
    // A conflict stays until its file is edited and has no markers left (or is `resolve`d).
    let mut conflicts = BTreeMap::new();
    for (p, c) in &wc.conflicts {
        let open = match disk.get(p) {
            Some(e) if wc_tree.get(p) != Some(e) => crate::merge::has_markers(&s.get(&e.blob)?),
            d => d == wc_tree.get(p),
        };
        if open {
            conflicts.insert(p.clone(), c.clone());
        }
    }
    let new = s.put_changeset(&Changeset { changes, conflicts, time: now(), ..wc })?;
    s.cas_ref(&ws_ref(&ws.name), Some(&cur), &new)?;
    record(s, &ws.name, "snapshot", Some(&cur), &new, vec![])?;
    Ok(new)
}

/// macOS sees `é` composed or decomposed as the same name, and tools write either: a file on disk
/// keeps the spelling history already has for it, and a new name is recorded composed (NFC), as
/// git does with `core.precomposeunicode`. Case is left alone: a case-only rename is meant.
fn same_spelling(disk: Tree, known: &Tree) -> Tree {
    let spelled: HashMap<String, &String> = known.keys().filter(|k| !k.is_ascii()).map(|k| (crate::store::nfc(k).into_owned(), k)).collect();
    disk.into_iter()
        .map(|(p, e)| {
            if p.is_ascii() || known.contains_key(&p) {
                return (p, e);
            }
            let n = crate::store::nfc(&p).into_owned();
            (spelled.get(&n).map_or(n, |k| (*k).clone()), e)
        })
        .collect()
}

/// What `lstat` says about a file; the same stamp means the same content.
#[derive(Serialize, Deserialize, PartialEq, Clone, Copy)]
struct Stamp {
    size: u64,
    mtime: i64,
    ctime: i64,
    ino: u64,
    mode: u32,
}

impl Stamp {
    fn of(m: &fs::Metadata) -> Stamp {
        let ns = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
        Stamp { size: m.size(), mtime: ns(m.mtime(), m.mtime_nsec()), ctime: ns(m.ctime(), m.ctime_nsec()), ino: m.ino(), mode: m.mode() }
    }
}

/// A file changed this recently could change again within the same timestamp: not cached yet.
const RACY_NS: i64 = 2_000_000_000;

/// Files on disk as a tree. Contents are only hashed, not stored. With `cache`, a file
/// whose stamp hasn't moved since the last scan isn't read again.
// shortcut: still lists and `lstat`s every file; watch the file system if that gets slow.
pub(crate) fn scan(s: &Store, root: &Path, cache: Option<&Path>) -> Result<Tree> {
    // `.filignore`: one file or directory name per line, matched at any depth.
    let ignore: HashSet<String> = fs::read_to_string(root.join(".filignore"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    // Unreadable or damaged: start empty and read everything.
    let old: HashMap<String, (Stamp, Hash)> = cache.and_then(|c| serde_json::from_slice(&fs::read(c).ok()?).ok()).unwrap_or_default();
    let mut new = HashMap::new();
    let settled = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64).saturating_sub(RACY_NS);
    let mut tree = Tree::new();
    let mut todo = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = todo.pop() {
        for e in fs::read_dir(&dir)? {
            let e = e?;
            let name = e.file_name().into_string().map_err(|n| anyhow!("non-UTF-8 file name {n:?}"))?;
            if name == ".fil" || ignore.contains(&name) {
                continue;
            }
            let path = format!("{prefix}{name}");
            let meta = e.metadata()?; // does not follow symlinks
            if meta.is_dir() {
                todo.push((e.path(), format!("{path}/")));
                continue;
            }
            let kind = if meta.is_symlink() {
                Kind::Symlink
            } else if meta.permissions().mode() & 0o111 != 0 {
                Kind::Exec
            } else {
                Kind::File
            };
            // Stamp first, content second: a write in between changes the stamp next time.
            let stamp = Stamp::of(&meta);
            let blob = match old.get(&path) {
                Some((seen, blob)) if *seen == stamp => blob.clone(),
                _ => {
                    let data = if kind == Kind::Symlink { fs::read_link(e.path())?.into_os_string().into_vec() } else { fs::read(e.path())? };
                    blake3::hash(&data).to_hex().to_string()
                }
            };
            if cache.is_some() && stamp.mtime.max(stamp.ctime) < settled {
                new.insert(path.clone(), (stamp, blob.clone()));
            }
            tree.insert(path, Entry { blob, kind });
        }
    }
    if let Some(c) = cache
        && new != old
        && fs::create_dir_all(c.parent().unwrap()).is_ok()
    {
        let _ = s.write_atomic(c, &serde_json::to_vec(&new)?); // a cache that can't be written is only slower
    }
    Ok(tree)
}

fn view(ws: &Workspace, t: &Tree) -> Tree {
    t.iter().filter(|(p, _)| ws.in_view(p)).map(|(p, e)| (p.clone(), e.clone())).collect()
}

/// Rewrites the files of the workspace that differ between `from` (what is on disk) and `to`,
/// within its sparse view.
pub(crate) fn checkout(s: &Store, ws: &Workspace, from: &Tree, to: &Tree) -> Result<()> {
    let dir = ws.dir.as_path();
    let (from, to) = (view(ws, from), view(ws, to));
    let changes = diff_trees(&from, &to);
    // Deletions first, so a file can replace a directory and vice versa.
    for (path, old, _) in changes.iter().filter(|c| c.2.is_none()) {
        if old.is_some_and(|e| e.kind == Kind::Gitlink) {
            continue;
        }
        let p = safe_path(dir, path)?;
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(e.into());
        }
        let mut d = p.parent();
        while let Some(x) = d.filter(|x| *x != dir) {
            if fs::remove_dir(x).is_err() {
                break; // not empty
            }
            d = x.parent();
        }
    }
    // A lazy clone gets the missing contents in one request rather than one per file.
    crate::remote::fetch_missing(s, changes.iter().filter_map(|c| c.2).filter(|e| e.kind != Kind::Gitlink).map(|e| e.blob.clone()))?;
    for (path, _, new) in changes {
        let Some(e) = new.filter(|e| e.kind != Kind::Gitlink) else { continue };
        let p = safe_path(dir, path)?;
        fs::create_dir_all(p.parent().unwrap()).with_context(|| format!("writing {path}: a file is in the way of its folder"))?;
        if p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            bail!("writing {path}: a folder is in the way (it still holds files fil doesn't record, e.g. ignored or quarantined ones); move them, then run the command again");
        }
        if p.symlink_metadata().is_ok() {
            fs::remove_file(&p)?;
        }
        let data = s.get(&e.blob)?;
        if e.kind == Kind::Symlink {
            symlink(OsStr::from_bytes(&data), &p)?;
        } else {
            fs::write(&p, &data)?;
            fs::set_permissions(&p, fs::Permissions::from_mode(if e.kind == Kind::Exec { 0o755 } else { 0o644 }))?;
        }
    }
    Ok(())
}

/// History may come from anywhere (e.g. an imported repo): never write outside the workspace.
fn safe_path(dir: &Path, path: &str) -> Result<PathBuf> {
    if path.starts_with('/') || path.split('/').any(|c| matches!(c, "" | "." | ".." | ".fil")) {
        bail!("refusing unsafe path {path:?}");
    }
    let mut p = dir.to_path_buf();
    let comps: Vec<&str> = path.split('/').collect();
    for c in &comps[..comps.len() - 1] {
        p.push(c);
        if p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("refusing to write {path:?} through a symlink");
        }
    }
    Ok(dir.join(path))
}

/// Points @ at `to`, updates the files on disk and records the op.
fn move_wc(s: &Store, ws: &Workspace, from: &str, to: &str, op: &str, refs: Vec<RefMove>) -> Result<()> {
    if from == to && refs.is_empty() {
        return Ok(());
    }
    if from != to {
        let (a, mut b) = (s.tree(from)?, s.tree(to)?);
        // Quarantined files hold the agent's own (unrecorded) edits: never overwrite them.
        for q in secrets::quarantined(s, &ws.name)? {
            match a.get(&q.path) {
                Some(e) => b.insert(q.path, e.clone()),
                None => b.remove(&q.path),
            };
        }
        s.cas_ref(&ws_ref(&ws.name), Some(from), to)?;
        checkout(s, ws, &a, &b)?;
    }
    record(s, &ws.name, op, Some(from), to, refs)
}

/// Brings more paths of a sparse workspace onto disk. Returns how many files appeared.
pub fn expand(s: &Store, prefixes: &[String]) -> Result<usize> {
    let ws = ctx(s)?;
    if ws.sparse.is_empty() {
        bail!("workspace {} is not sparse: everything is already on disk", ws.name);
    }
    let mut wider = ws.clone();
    for p in prefixes {
        wider.sparse.push(clean_prefix(p)?);
    }
    let tree = s.tree(&current(s, ws)?.0)?;
    let before = view(ws, &tree);
    checkout(s, &wider, &before, &tree)?;
    wider.save(s.root())?;
    Ok(view(&wider, &tree).len() - before.len())
}

#[derive(Serialize)]
pub struct Status {
    pub workspace: String,
    pub trunk: String,
    pub wc: Hash,
    pub parent: Option<Hash>,
    pub message: String,
    pub changes: Vec<PathStatus>,
    pub conflicts: Vec<String>,
    pub sparse: Vec<String>,
    /// Files held back by the secrets firewall.
    pub blocked: Vec<Blocked>,
    /// Committed changesets not on the trunk yet (`fil land`).
    pub ahead: usize,
    /// Changesets on the trunk since this workspace's base (`fil land` brings them in).
    pub behind: usize,
}

/// First-parent steps from `from` down to `stop` (excluded), at most `cap`.
fn distance(s: &Store, from: Option<&str>, stop: Option<&str>, cap: usize) -> Result<usize> {
    let (mut n, mut cur) = (0, from.map(String::from));
    while let Some(c) = cur.filter(|c| Some(c.as_str()) != stop && n < cap) {
        n += 1;
        cur = s.changeset(&c)?.parents.first().cloned();
    }
    Ok(n)
}

#[derive(Serialize)]
pub struct PathStatus {
    pub path: String,
    pub status: String,
}

/// From the last snapshot; doesn't look at the disk.
pub fn status(s: &Store, ws: &Workspace) -> Result<Status> {
    let (wc_id, wc) = current(s, ws)?;
    let parent = s.tree_of(wc.parents.first().map(String::as_str))?;
    let trunk = s.get_ref(&ws.trunk)?;
    let base = match (&trunk, wc.parents.first()) {
        (Some(t), Some(p)) => s.fork_point(p, t)?,
        _ => None,
    };
    // shortcut: counts stop at 1000, enough to say "a lot"; exact counts would walk all history.
    let ahead = distance(s, wc.parents.first().map(String::as_str), base.as_deref(), 1000)?;
    let behind = distance(s, trunk.as_deref(), base.as_deref(), 1000)?;
    let changes = wc
        .changes
        .iter()
        .map(|(p, n)| PathStatus { path: p.clone(), status: crate::store::status(parent.get(p), n.as_ref()).to_string() })
        .collect();
    Ok(Status {
        workspace: ws.name.clone(),
        trunk: ws.trunk.clone(),
        wc: wc_id,
        parent: wc.parents.first().cloned(),
        message: wc.message.clone(),
        changes,
        conflicts: wc.conflicts.keys().cloned().collect(),
        sparse: ws.sparse.clone(),
        blocked: secrets::quarantined(s, &ws.name)?,
        ahead,
        behind,
    })
}

/// Turns @ into a finished changeset and starts a new, empty @ on top. Returns (committed, new @).
/// What a commit records besides the files.
pub struct CommitInfo<'a> {
    pub message: &'a str,
    /// Why; defaults to the intents of this agent's claims on the changed paths.
    pub intent: Option<&'a str>,
    /// A file (typically the agent's session transcript) stored with the changeset.
    pub trace: Option<&'a Path>,
    /// Extra `key=value` provenance (model, session, ticket…).
    pub meta: &'a [String],
}

/// Provenance keys fil sets itself: `--meta` can't fake them (e.g. a "verified" badge).
const RESERVED: [&str; 5] = ["workspace", "git.commit", "conflicts", "intent", "trace"];

pub fn commit(s: &Store, info: &CommitInfo) -> Result<(Hash, Hash)> {
    let message = info.message;
    let ws = ctx(s)?;
    let (cur, wc) = current(s, ws)?;
    if !wc.conflicts.is_empty() {
        return Err(unresolved(&wc));
    }
    let blocked = secrets::quarantined(s, &ws.name)?;
    if !blocked.is_empty() {
        let list: Vec<String> = blocked.iter().map(|b| if b.line > 0 { format!("{}:{} ({})", b.path, b.line, b.rule) } else { format!("{} ({})", b.path, b.rule) }).collect();
        return Err(secrets::SecretsFound(format!(
            "secrets found, nothing was stored: {}. Remove the secret (read it from an environment variable or a secret manager), \
             add the file to .filignore, or if it's a false positive list its path in .filsecrets",
            list.join(", ")
        ))
        .into());
    }
    if wc.changes.is_empty() {
        bail!("nothing to commit");
    }
    let author = wc.author.clone();
    let mut provenance = wc.provenance.clone();
    provenance.insert("workspace".into(), ws.name.clone());
    for kv in info.meta {
        let Some((k, v)) = kv.split_once('=').filter(|(k, _)| !k.is_empty()) else { bail!("--meta wants key=value, got {kv:?}") };
        if RESERVED.contains(&k) || k.starts_with("verify.") {
            bail!("provenance key {k:?} is set by fil itself");
        }
        provenance.insert(k.into(), v.into());
    }
    let intent = match info.intent {
        Some(i) => i.trim().to_string(),
        None => {
            let mut from_claims: Vec<String> = claims::active(s)?
                .into_iter()
                .filter(|h| h.workspace == ws.name && !h.claim.intent.is_empty() && wc.changes.keys().any(|p| claims::covers(&h.claim.path, p)))
                .map(|h| h.claim.intent)
                .collect();
            from_claims.dedup();
            from_claims.join("; ")
        }
    };
    // Intents and transcripts are history too: the secrets firewall applies to them.
    let refuse = |what: &str, b: Blocked| -> anyhow::Error {
        secrets::SecretsFound(format!("the {what} contains a secret ({}, line {}): redact it, nothing was stored", b.rule, b.line)).into()
    };
    if !intent.is_empty() {
        if let Some(b) = secrets::check("intent", intent.as_bytes()) {
            return Err(refuse("intent", b));
        }
        provenance.insert("intent".into(), intent);
    }
    if let Some(t) = info.trace {
        let data = fs::read(t).with_context(|| format!("reading trace {}", t.display()))?;
        if let Some(b) = secrets::check("trace", &data) {
            return Err(refuse("trace", b));
        }
        provenance.insert("trace".into(), s.put(&data)?.0);
    }
    let done = s.put_changeset(&Changeset { message: message.into(), time: now(), provenance, ..wc })?;
    let next = s.put_changeset(&Changeset { parents: vec![done.clone()], author, time: now(), ..Default::default() })?;
    move_wc(s, ws, &cur, &next, "commit", vec![])?;
    Ok((done, next))
}

#[derive(Serialize)]
pub struct Landed {
    /// How many times another agent moved a trunk first and we rebased again.
    pub retries: usize,
    pub workspaces: Vec<WsLanded>,
}

#[derive(Serialize)]
pub struct WsLanded {
    pub workspace: String,
    pub trunk: String,
    /// New changesets on the trunk, oldest first.
    pub landed: Vec<Hash>,
    /// The trunk afterwards (unchanged on conflict).
    pub head: Option<Hash>,
    pub wc: Hash,
    pub conflicts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verified>,
}

pub struct LandOpts {
    /// Command that must succeed on the merged tree before the trunk moves.
    pub verify: Option<String>,
    pub timeout: Duration,
    /// Land even on paths another agent has claimed.
    pub force_claims: bool,
}

/// What landing one workspace on its trunk would do, computed without moving anything.
struct Plan<'a> {
    ws: &'a Workspace,
    cur: Hash,
    trunk_was: Option<Hash>,
    /// Rebased changesets for the trunk, oldest first.
    ids: Vec<Hash>,
    new_wc: Hash,
    conflicts: Vec<String>,
    /// Paths changed by the committed changesets being landed.
    paths: BTreeSet<String>,
}

fn plan<'a>(s: &Store, ws: &'a Workspace) -> Result<Plan<'a>> {
    let (cur, wc) = current(s, ws)?;
    if !wc.conflicts.is_empty() {
        return Err(unresolved(&wc).context(format!("workspace {}", ws.name)));
    }
    let trunk = s.get_ref(&ws.trunk)?;
    // Our changesets not in the trunk yet, from @ down; `base` is where they fork from it.
    let base = match (&trunk, wc.parents.first()) {
        (Some(trunk), Some(parent)) => s.fork_point(parent, trunk)?,
        _ => None,
    };
    let mut chain = vec![wc];
    while let Some(p) = chain.last().unwrap().parents.first()
        && base.as_ref() != Some(p)
    {
        chain.push(s.changeset(p)?);
    }
    chain.reverse(); // oldest first, @ last
    let paths = chain[..chain.len() - 1].iter().flat_map(|c| c.changes.keys().cloned()).collect();
    let mut ids = if base == trunk {
        let mut ids: Vec<Hash> = chain[1..].iter().map(|c| c.parents[0].clone()).collect();
        ids.push(cur.clone());
        ids
    } else {
        match rebase(s, &chain, base.as_deref(), trunk.as_deref())? {
            Some(ids) => ids,
            None => {
                let (new_wc, conflicts) = squash_with_conflicts(s, &chain, base.as_deref(), trunk.as_deref())?;
                return Ok(Plan { ws, cur, trunk_was: trunk, ids: vec![], new_wc, conflicts, paths });
            }
        }
    };
    let new_wc = ids.pop().unwrap();
    Ok(Plan { ws, cur, trunk_was: trunk, ids, new_wc, conflicts: vec![], paths })
}

/// Rebases the committed work of this workspace (and of `with`, other workspaces on
/// other trunks) onto their trunks, then moves all those trunks in one atomic
/// compare-and-swap: every trunk moves, or none does. Retries when another agent
/// landed first. On conflict no trunk moves; each conflicted workspace gets its
/// changesets squashed into @ on top of its trunk, with markers in the files.
///
/// Refused (`claims::Blocked`) if it touches paths another agent has claimed. With
/// `opts.verify`, the command runs on each merged tree first; if it fails nothing moves.
pub fn land(s: &Store, with: &[String], opts: &LandOpts) -> Result<Landed> {
    let mut all = vec![ctx(s)?.clone()];
    for name in with {
        let ws = s.load_workspace(name)?;
        snapshot(s, &ws)?;
        all.push(ws);
    }
    let mut trunks: Vec<&str> = all.iter().map(|w| w.trunk.as_str()).collect();
    trunks.sort();
    if trunks.windows(2).any(|w| w[0] == w[1]) {
        bail!("workspaces landing together must have different trunks");
    }
    for retries in 0..1000 {
        let mut plans = all.iter().map(|ws| plan(s, ws)).collect::<Result<Vec<_>>>()?;
        if !opts.force_claims {
            for p in &plans {
                if let Some((path, h)) = claims::blocking(s, &p.ws.name, p.paths.iter().map(String::as_str))?.first() {
                    let left = crate::cli::span(h.claim.until - now());
                    return Err(claims::Blocked(format!(
                        "{path} is claimed by {} for {left} more: {} (wait, talk to them, or land with --force-claims)",
                        h.workspace, h.claim.intent
                    ))
                    .into());
                }
            }
        }
        for p in &plans {
            let (trunk, new) = (s.tree_of(p.trunk_was.as_deref())?, s.tree_of(Some(&p.new_wc))?);
            let old = crate::store::clashes(&trunk);
            let pairs: Vec<String> = crate::store::clashes(&new).into_iter().filter(|c| !old.contains(c)).map(|(a, b)| format!("{a} / {b}")).collect();
            if !pairs.is_empty() {
                return Err(Conflicted(format!(
                    "workspace {}: these paths can't both exist on disk (a file where a folder is needed, or names that differ only by case): {}. \
                     Rename or delete one of each pair, commit, and land again; {} has not moved",
                    p.ws.name,
                    pairs.join(", "),
                    p.ws.trunk
                ))
                .into());
            }
        }
        if plans.iter().any(|p| !p.conflicts.is_empty()) {
            for p in plans.iter().filter(|p| !p.conflicts.is_empty()) {
                move_wc(s, p.ws, &p.cur, &p.new_wc, "land (conflict)", vec![])?;
            }
            return Ok(Landed { retries, workspaces: plans.iter().map(|p| result(p, false)).collect() });
        }
        let mut verified: Vec<Option<Verified>> = vec![None; plans.len()];
        if let Some(cmd) = &opts.verify {
            for (i, p) in plans.iter_mut().enumerate() {
                let Some(top) = p.ids.last().cloned() else { continue };
                let v = verify::run(s, &p.ws.name, &top, cmd, opts.timeout)?;
                let ok = v.ok;
                if ok {
                    attest(s, p, &v)?;
                }
                verified[i] = Some(v);
                if !ok {
                    break;
                }
            }
            if verified.iter().flatten().any(|v| !v.ok) {
                let workspaces = plans.iter().zip(verified).map(|(p, verify)| WsLanded { verify, ..result(p, false) }).collect();
                return Ok(Landed { retries, workspaces });
            }
        }
        let moves: Vec<(&str, Option<&str>, &str)> =
            plans.iter().filter_map(|p| p.ids.last().map(|top| (p.ws.trunk.as_str(), p.trunk_was.as_deref(), top.as_str()))).collect();
        if !moves.is_empty() && !s.try_cas_refs(&moves)? {
            continue; // another agent landed first: rebase again
        }
        for p in &plans {
            let refs = p.ids.last().map(|top| RefMove { name: p.ws.trunk.clone(), from: p.trunk_was.clone(), to: top.clone() });
            move_wc(s, p.ws, &p.cur, &p.new_wc, "land", refs.into_iter().collect())?;
            if !p.ids.is_empty() {
                claims::release(s, &p.ws.name, &[])?; // the claimed work has landed
            }
        }
        let workspaces = plans.iter().zip(verified).map(|(p, verify)| WsLanded { verify, ..result(p, true) }).collect();
        return Ok(Landed { retries, workspaces });
    }
    bail!("gave up landing after 1000 attempts: the trunk keeps moving")
}

/// Records a successful verification in the provenance of the changeset that becomes the
/// trunk head (a new id), and re-parents @ onto it.
fn attest(s: &Store, p: &mut Plan, v: &Verified) -> Result<()> {
    let top = p.ids.pop().expect("verified plans land something");
    let mut cs = s.changeset(&top)?;
    cs.provenance.insert("verify.cmd".into(), v.command.clone());
    cs.provenance.insert("verify.tree".into(), v.tree.clone());
    cs.provenance.insert("verify.ms".into(), v.ms.to_string());
    let new_top = s.put_changeset(&cs)?;
    let mut wc = s.changeset(&p.new_wc)?;
    wc.parents[0] = new_top.clone();
    p.new_wc = s.put_changeset(&wc)?;
    p.ids.push(new_top);
    Ok(())
}

fn result(p: &Plan, landed: bool) -> WsLanded {
    let moved = landed && !p.ids.is_empty();
    WsLanded {
        workspace: p.ws.name.clone(),
        trunk: p.ws.trunk.clone(),
        landed: if moved { p.ids.clone() } else { vec![] },
        head: if moved { p.ids.last().cloned() } else { p.trunk_was.clone() },
        wc: if landed || !p.conflicts.is_empty() { p.new_wc.clone() } else { p.cur.clone() },
        conflicts: p.conflicts.clone(),
        verify: None,
    }
}

/// Replays `chain` onto `onto`, merging each change with what happened there since `base`.
/// Returns the new ids, or `None` at the first conflict.
pub fn rebase(s: &Store, chain: &[Changeset], base: Option<&str>, onto: Option<&str>) -> Result<Option<Vec<Hash>>> {
    let (mut old, mut new) = (s.tree_of(base)?, s.tree_of(onto)?);
    let mut parent = onto.map(String::from);
    let mut ids = vec![];
    for cs in chain {
        let mut changes = BTreeMap::new();
        for (p, ours) in &cs.changes {
            match merge_entry(s, old.get(p), ours.as_ref(), new.get(p))? {
                Merge::Clean(e) if e.as_ref() == new.get(p) => {}
                Merge::Clean(e) => {
                    changes.insert(p.clone(), e);
                }
                Merge::Conflict(_) => return Ok(None),
            }
        }
        apply(&mut old, &cs.changes);
        apply(&mut new, &changes);
        let parents = parent.into_iter().chain(cs.parents.iter().skip(1).cloned()).collect();
        let id = s.put_changeset(&Changeset { parents, changes, ..cs.clone() })?;
        parent = Some(id.clone());
        ids.push(id);
    }
    Ok(Some(ids))
}

/// Merges the whole chain at once into a single @ on top of `onto`, recording conflicts.
fn squash_with_conflicts(s: &Store, chain: &[Changeset], base: Option<&str>, onto: Option<&str>) -> Result<(Hash, Vec<String>)> {
    let (base_tree, theirs) = (s.tree_of(base)?, s.tree_of(onto)?);
    let mut ours = base_tree.clone();
    for cs in chain {
        apply(&mut ours, &cs.changes);
    }
    let (mut changes, mut conflicts) = (BTreeMap::new(), BTreeMap::new());
    for (p, b, o) in diff_trees(&base_tree, &ours) {
        let t = theirs.get(p);
        let e = match merge_entry(s, b, o, t)? {
            Merge::Clean(e) => e,
            Merge::Conflict(e) => {
                conflicts.insert(p.to_string(), Conflict { base: b.cloned(), ours: o.cloned(), theirs: t.cloned() });
                e
            }
        };
        if e.as_ref() != t {
            changes.insert(p.to_string(), e);
        }
    }
    let wc = chain.last().unwrap();
    let message = chain.iter().map(|c| c.message.trim_end()).filter(|m| !m.is_empty()).collect::<Vec<_>>().join("\n\n");
    let paths: Vec<String> = conflicts.keys().cloned().collect();
    let mut provenance = wc.provenance.clone();
    provenance.insert("conflicts".into(), paths.join(",")); // kept by the commit that resolves them: `review` flags it
    let id = s.put_changeset(&Changeset {
        parents: onto.into_iter().map(String::from).collect(),
        changes,
        conflicts,
        author: wc.author.clone(),
        time: now(),
        message,
        provenance,
    })?;
    Ok((id, paths))
}

/// Marks paths as resolved, keeping their current content. Returns the paths still in conflict.
pub fn resolve(s: &Store, paths: &[String]) -> Result<Vec<String>> {
    let ws = ctx(s)?;
    let (cur, mut wc) = current(s, ws)?;
    for p in paths {
        if wc.conflicts.remove(p).is_none() {
            bail!("{p} is not in conflict");
        }
    }
    let remaining = wc.conflicts.keys().cloned().collect();
    let new = s.put_changeset(&wc)?;
    move_wc(s, ws, &cur, &new, "resolve", vec![])?;
    Ok(remaining)
}

#[derive(Serialize)]
pub struct Undone {
    undone: usize,
    op: String,
    wc: Hash,
    refs_reverted: Vec<String>,
    /// Refs the op moved that others have moved again since: left alone.
    refs_kept: Vec<String>,
}

/// Puts the workspace back to its state before op `id` (default: its latest op,
/// so undoing twice redoes). A ref the op moved is reverted only if nobody moved it since.
pub fn undo(s: &Store, id: Option<usize>) -> Result<Undone> {
    let ws = ctx(s)?;
    let (cur, _) = current(s, ws)?;
    let ops = s.ops()?;
    let id = match id {
        Some(i) => i,
        None => ops.iter().rposition(|o| o.workspace == ws.name).context("nothing to undo")?,
    };
    let op = ops.get(id).with_context(|| format!("no op {id}"))?;
    if op.workspace != ws.name {
        bail!("op {id} belongs to workspace {}", op.workspace);
    }
    let target = op.before.clone().context("cannot undo the creation of a workspace")?;
    let (mut reverted, mut kept) = (vec![], vec![]);
    for m in &op.refs {
        match &m.from {
            Some(from) if s.try_cas_ref(&m.name, Some(&m.to), from)? => {
                reverted.push(RefMove { name: m.name.clone(), from: Some(m.to.clone()), to: from.clone() })
            }
            _ => kept.push(m.name.clone()),
        }
    }
    if target == cur && reverted.is_empty() {
        let why = if kept.is_empty() { String::new() } else { format!(" ({} moved again since, or did not exist before)", kept.join(", ")) };
        bail!("op {id} ({}) left nothing to revert in this workspace{why}", op.op);
    }
    let refs_reverted = reverted.iter().map(|m| m.name.clone()).collect();
    move_wc(s, ws, &cur, &target, &format!("undo {id}"), reverted)?;
    Ok(Undone { undone: id, op: op.op.clone(), wc: target, refs_reverted, refs_kept: kept })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_cache_skips_unchanged_files_and_sees_every_edit() {
        let d = std::env::temp_dir().join(format!("fil-unit-stat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("w")).unwrap();
        let s = Store::init(&d).unwrap();
        let (w, cache) = (d.join("w"), d.join(".fil/cache/stat/w"));
        let read = || scan(&s, &w, Some(&cache)).unwrap()["a"].blob.clone();
        let hash = |t: &str| blake3::hash(t.as_bytes()).to_hex().to_string();
        fs::write(w.join("a"), "one").unwrap();
        assert_eq!(read(), hash("one"));
        assert!(!cache.exists(), "a file written just now isn't cached");
        std::thread::sleep(Duration::from_millis(2100));
        read();
        let saved = fs::read_to_string(&cache).unwrap();
        fs::write(&cache, saved.replace(&hash("one"), &hash("cached"))).unwrap();
        assert_eq!(read(), hash("cached"), "same stamp: the file isn't read");
        // Same size, modification time put back: the change time still gives it away.
        let before = fs::metadata(w.join("a")).unwrap().modified().unwrap();
        fs::write(w.join("a"), "two").unwrap();
        fs::File::options().write(true).open(w.join("a")).unwrap().set_modified(before).unwrap();
        assert_eq!(read(), hash("two"));
        fs::write(&cache, "garbage").unwrap();
        assert_eq!(read(), hash("two"), "a damaged cache is ignored");
    }
}
