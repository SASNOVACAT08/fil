//! Exports a trunk to a git repository through one `git fast-import`, so it can be
//! pushed to GitHub. Changesets imported from that same repository keep their
//! original commit ids, and `<git-dir>/fil-map` remembers what was exported, so
//! the next export only sends the new changesets.

use crate::store::{Changeset, Hash, Kind, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Serialize)]
pub struct Exported {
    pub commits: usize,
    pub reused: usize,
    pub tip: String,
    pub pushed: Option<String>,
}

pub fn export(store: &Store, rev: &str, git_dir: &Path, branch: &str, push: Option<&str>) -> Result<Exported> {
    let gd = open_git(git_dir, branch)?;
    let git = || {
        let mut c = Command::new("git");
        c.arg("--git-dir").arg(&gd);
        c
    };
    let map_path = gd.join("fil-map");
    let mut map: HashMap<Hash, String> = match std::fs::read_to_string(&map_path) {
        Ok(t) => t.lines().filter_map(|l| l.split_once(' ')).map(|(a, b)| (a.into(), b.into())).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
        Err(e) => return Err(e).context("reading fil-map"),
    };

    let tip = store.resolve(rev)?;
    let todo = unexported(store, &tip, &map)?;
    let git_parents = read_git_parents(&gd, todo.iter().filter_map(|(_, c)| c.provenance.get("git.commit")))?;

    let marks = gd.join("fil-export.marks");
    let mut child = git()
        .args(["fast-import", "--quiet"])
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git fast-import")?;
    let mut w = std::io::BufWriter::new(child.stdin.take().unwrap());
    let refname = format!("refs/heads/{branch}");
    // A changeset maps to a git sha, or to `:N`, the mark of a commit this run creates.
    let mut new: Vec<Hash> = vec![];
    let mut reused = 0;
    let written: Result<()> = (|| {
        for (id, cs) in &todo {
            let parents: Vec<String> = cs.parents.iter().map(|p| map[p].clone()).collect();
            // A rebase copies provenance, so the git commit counts only if its parents still match.
            if let Some(sha) = cs.provenance.get("git.commit")
                && git_parents.get(sha) == Some(&parents)
            {
                map.insert(id.clone(), sha.clone());
                reused += 1;
                continue;
            }
            new.push(id.clone());
            let mark = format!(":{}", new.len());
            write_commit(store, &mut w, &refname, &mark, cs, &parents)?;
            map.insert(id.clone(), mark);
        }
        write!(w, "reset {refname}\nfrom {}\n\n", map[&tip])?;
        Ok(w.flush()?)
    })();
    drop(w);
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&marks);
        bail!("git fast-import failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    written?;

    // Marks file: one ":N sha" line per commit created.
    let marks_text = std::fs::read_to_string(&marks).unwrap_or_default();
    let _ = std::fs::remove_file(&marks);
    let shas: HashMap<&str, &str> = marks_text.lines().filter_map(|l| l.split_once(' ')).collect();
    for id in &new {
        let sha = shas.get(map[id].as_str()).with_context(|| format!("fast-import gave no commit for {id}"))?;
        map.insert(id.clone(), sha.to_string());
    }
    let lines: String = todo.iter().map(|(id, _)| format!("{id} {}\n", map[id])).collect();
    std::fs::OpenOptions::new().create(true).append(true).open(&map_path)?.write_all(lines.as_bytes())?;

    let pushed = match push {
        Some(remote) => {
            let ok = git().args(["push", remote, &refname]).stdout(Stdio::null()).status().context("running git push")?;
            if !ok.success() {
                bail!("exported {branch}, but git push {remote} failed");
            }
            Some(remote.to_string())
        }
        None => None,
    };
    Ok(Exported { commits: new.len(), reused, tip: map[&tip].clone(), pushed })
}

/// Creates a bare repository if `dir` doesn't exist; refuses to move a branch checked out in a working tree.
fn open_git(dir: &Path, branch: &str) -> Result<PathBuf> {
    if !dir.exists() {
        let ok = Command::new("git")
            .args(["init", "-q", "--bare", &format!("--initial-branch={branch}")])
            .arg(dir)
            .status()
            .context("running git init")?;
        if !ok.success() {
            bail!("git init {} failed", dir.display());
        }
    }
    let dir = dir.canonicalize()?;
    let out = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "--is-bare-repository", "--absolute-git-dir"])
        // Don't climb into an enclosing repository.
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(&dir))
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!("{} is not a git repository", dir.display());
    }
    let text = String::from_utf8(out.stdout)?;
    let (bare, gd) = text.trim_end().split_once('\n').context("unexpected git rev-parse output")?;
    let gd = PathBuf::from(gd);
    let head = std::fs::read_to_string(gd.join("HEAD")).unwrap_or_default();
    if bare == "false" && head.trim() == format!("ref: refs/heads/{branch}") {
        bail!("{branch} is checked out in {}: export to a bare repository or another --branch", dir.display());
    }
    Ok(gd)
}

/// Changesets reachable from `tip` and not in `map`, parents before children.
fn unexported(store: &Store, tip: &str, map: &HashMap<Hash, String>) -> Result<Vec<(Hash, Changeset)>> {
    let mut order = vec![];
    let mut seen = HashSet::new();
    // Iterative post-order: an imported history is too deep to recurse.
    let mut stack: Vec<(Hash, Option<Changeset>)> = vec![(tip.to_string(), None)];
    while let Some((id, cs)) = stack.pop() {
        match cs {
            Some(cs) => order.push((id, cs)),
            None if map.contains_key(&id) || !seen.insert(id.clone()) => {}
            None => {
                let cs = store.changeset(&id)?;
                let parents = cs.parents.clone();
                stack.push((id, Some(cs)));
                stack.extend(parents.into_iter().rev().map(|p| (p, None)));
            }
        }
    }
    Ok(order)
}

/// Parents of the given commits that exist in the repository (one `git cat-file --batch`).
fn read_git_parents<'a>(gd: &Path, shas: impl Iterator<Item = &'a String>) -> Result<HashMap<String, Vec<String>>> {
    let shas: Vec<&String> = shas.collect();
    let mut found = HashMap::new();
    if shas.is_empty() {
        return Ok(found);
    }
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(gd)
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
    let mut header = String::new();
    for sha in shas {
        header.clear();
        r.read_line(&mut header)?;
        let size: usize = match header.split_whitespace().collect::<Vec<_>>()[..] {
            [_, "missing"] => continue,
            [s, "commit", n] if s == sha => n.parse()?,
            // Not a commit (or ambiguous): never reuse it.
            [_, _, n] => {
                std::io::copy(&mut (&mut r).take(n.parse::<u64>()? + 1), &mut std::io::sink())?;
                continue;
            }
            _ => bail!("git cat-file: unexpected {header:?} for {sha}"),
        };
        let mut buf = vec![0; size + 1];
        r.read_exact(&mut buf)?;
        let text = String::from_utf8_lossy(&buf);
        let headers = text.split("\n\n").next().unwrap_or("");
        found.insert(sha.clone(), headers.lines().filter_map(|l| l.strip_prefix("parent ")).map(String::from).collect());
    }
    writer.join().unwrap()?;
    child.wait()?;
    Ok(found)
}

fn write_commit(store: &Store, w: &mut impl Write, refname: &str, mark: &str, cs: &Changeset, parents: &[String]) -> Result<()> {
    if parents.is_empty() {
        // Otherwise fast-import would hang the root on the previous commit of this ref.
        write!(w, "reset {refname}\n\n")?;
    }
    // git wants "Name <email>".
    let who = if cs.author.ends_with('>') && cs.author.contains('<') { cs.author.clone() } else { format!("{} <>", cs.author) };
    write!(w, "commit {refname}\nmark {mark}\nauthor {who} {t} +0000\ncommitter {who} {t} +0000\n", t = cs.time)?;
    write!(w, "data {}\n{}\n", cs.message.len(), cs.message)?;
    for (i, p) in parents.iter().enumerate() {
        writeln!(w, "{} {p}", if i == 0 { "from" } else { "merge" })?;
    }
    // Deletes first, so a file can replace a directory (and the reverse).
    for (path, _) in cs.changes.iter().filter(|(_, e)| e.is_none()) {
        writeln!(w, "D {}", quote(path))?;
    }
    for (path, e) in cs.changes.iter().filter_map(|(p, e)| Some((p, e.as_ref()?))) {
        let data = store.get(&e.blob)?;
        let mode = match e.kind {
            Kind::File => "100644",
            Kind::Exec => "100755",
            Kind::Symlink => "120000",
            Kind::Gitlink => {
                writeln!(w, "M 160000 {} {}", String::from_utf8(data)?, quote(path))?;
                continue;
            }
        };
        write!(w, "M {mode} inline {}\ndata {}\n", quote(path), data.len())?;
        w.write_all(&data)?;
        w.write_all(b"\n")?;
    }
    w.write_all(b"\n")?;
    Ok(())
}

/// fast-import accepts C-style quoting for every path; it's required for some.
fn quote(p: &str) -> String {
    format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}
