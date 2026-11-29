//! Imports the history of a git repository's HEAD. Talks to the `git` CLI
//! (one `git log`, one `git cat-file --batch`) instead of linking a git library.

use crate::store::{Changeset, Entry, Hash, Kind, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

struct GitCommit {
    sha: String,
    parents: Vec<String>,
    author: String,
    time: i64,
    message: String,
    /// (path, new mode, new blob sha) relative to the first parent.
    changes: Vec<(String, String, String)>,
}

#[derive(Serialize)]
pub struct Stats {
    pub commits: usize,
    pub blobs: usize,
    pub tip: Hash,
    pub previous: Option<Hash>,
}

pub fn import(store: &Store, git_dir: &Path, ref_name: &str) -> Result<Stats> {
    let out = Command::new("git")
        .arg("-C")
        .arg(git_dir)
        .args([
            "log", "--reverse", "--topo-order", "--no-renames", "--no-color", "--raw", "-z", "--root",
            "--diff-merges=first-parent", "--no-abbrev",
            "--format=%x01%H%x00%P%x00%an <%ae>%x00%at%x00%B", "HEAD",
        ])
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!("git log failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let commits = parse_log(&out.stdout)?;
    let Some(head) = commits.last() else { bail!("no commits to import") };

    let mut seen = HashSet::new();
    let wanted: Vec<String> = commits
        .iter()
        .flat_map(|c| &c.changes)
        .filter(|(_, mode, sha)| mode != "000000" && mode != "160000" && seen.insert(sha.as_str()))
        .map(|(_, _, sha)| sha.clone())
        .collect();
    let blobs = read_blobs(store, git_dir, &wanted)?;

    let mut ids: HashMap<&str, Hash> = HashMap::new();
    for c in &commits {
        let parents = c
            .parents
            .iter()
            .map(|p| ids.get(p.as_str()).cloned().with_context(|| format!("parent {p} of {} missing (shallow clone?)", c.sha)))
            .collect::<Result<Vec<_>>>()?;
        let mut changes = BTreeMap::new();
        for (path, mode, sha) in &c.changes {
            let entry = match mode.as_str() {
                "000000" => None,
                "100644" | "100664" => Some(Entry { blob: blobs[sha].clone(), kind: Kind::File }),
                "100755" => Some(Entry { blob: blobs[sha].clone(), kind: Kind::Exec }),
                "120000" => Some(Entry { blob: blobs[sha].clone(), kind: Kind::Symlink }),
                "160000" => Some(Entry { blob: store.put(sha.as_bytes())?.0, kind: Kind::Gitlink }),
                m => bail!("{}: unsupported mode {m} for {path}", c.sha),
            };
            changes.insert(path.clone(), entry);
        }
        let cs = Changeset {
            parents,
            changes,
            author: c.author.clone(),
            time: c.time,
            message: c.message.clone(),
            provenance: BTreeMap::from([("git.commit".to_string(), c.sha.clone())]),
            ..Default::default()
        };
        ids.insert(&c.sha, store.put_changeset(&cs)?);
    }

    // `--reverse --topo-order` prints HEAD last.
    let tip = ids[head.sha.as_str()].clone();
    let previous = store.get_ref(ref_name)?;
    store.cas_ref(ref_name, previous.as_deref(), &tip)?;
    Ok(Stats { commits: commits.len(), blobs: blobs.len(), tip, previous })
}

/// Output is NUL-separated: "\x01sha", parents, author, time, message, then
/// pairs of (":oldmode newmode oldsha newsha S", path) per changed file.
/// Messages and paths are read by position, so their content can't confuse the parser.
fn parse_log(raw: &[u8]) -> Result<Vec<GitCommit>> {
    let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
    let mut toks = raw.split(|&b| b == 0);
    let mut commits: Vec<GitCommit> = vec![];
    while let Some(t) = toks.next() {
        let t = t.strip_prefix(b"\n").unwrap_or(t);
        if t.is_empty() {
            continue;
        }
        let mut next = || toks.next().context("truncated git log output");
        match t[0] {
            1 => commits.push(GitCommit {
                sha: text(&t[1..]),
                parents: text(next()?).split_whitespace().map(String::from).collect(),
                author: text(next()?),
                time: text(next()?).parse().context("bad commit time")?,
                message: text(next()?),
                changes: vec![],
            }),
            b':' => {
                let f: Vec<&str> = std::str::from_utf8(t)?.split(' ').collect();
                if f.len() != 5 {
                    bail!("unexpected git raw diff line {:?}", text(t));
                }
                // shortcut: non-UTF-8 paths are rejected; store paths as bytes if real repos need them
                let path = String::from_utf8(next()?.to_vec()).context("non-UTF-8 path in git history")?;
                commits.last_mut().context("diff before any commit")?.changes.push((path, f[1].to_string(), f[3].to_string()));
            }
            _ => bail!("unexpected git log output {:?}", text(t)),
        }
    }
    Ok(commits)
}

/// Streams blobs through one `git cat-file --batch`; returns git sha -> our hash.
fn read_blobs(store: &Store, git_dir: &Path, shas: &[String]) -> Result<HashMap<String, Hash>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(git_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("running git cat-file")?;
    let mut stdin = child.stdin.take().unwrap();
    let input: String = shas.iter().map(|s| format!("{s}\n")).collect();
    // Write from another thread so neither pipe can fill up and deadlock.
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let mut r = BufReader::new(child.stdout.take().unwrap());
    let mut map = HashMap::with_capacity(shas.len());
    let mut header = String::new();
    for sha in shas {
        header.clear();
        r.read_line(&mut header)?;
        let size: usize = match header.split_whitespace().collect::<Vec<_>>()[..] {
            [s, "blob", n] if s == sha => n.parse()?,
            _ => bail!("git cat-file: unexpected {header:?} for {sha}"),
        };
        let mut buf = vec![0; size + 1];
        r.read_exact(&mut buf)?;
        buf.pop(); // trailing LF
        map.insert(sha.clone(), store.put(&buf)?.0);
    }
    writer.join().unwrap()?;
    if !child.wait()?.success() {
        bail!("git cat-file failed");
    }
    Ok(map)
}
