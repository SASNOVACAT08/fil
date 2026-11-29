//! `land --verify <cmd>`: runs a command on the exact tree that would land (the agent's
//! work merged with everything already on the trunk), before the trunk moves. Catches
//! changes that pass their tests alone but break together.

use crate::store::{Store, Tree, Workspace};
use crate::workspace::{checkout, scan};
use anyhow::Result;
use serde::Serialize;
use std::fs::{self, File};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Lines of output kept for the agent to read.
const TAIL: usize = 40;

#[derive(Serialize, Clone, Debug)]
pub struct Verified {
    pub command: String,
    pub ok: bool,
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub ms: u64,
    /// Fingerprint of the verified tree.
    pub tree: String,
    /// The end of stdout + stderr.
    pub output: String,
}

/// A stable hash of a whole tree (paths, kinds and contents).
pub fn fingerprint(tree: &Tree) -> String {
    blake3::hash(&serde_json::to_vec(tree).expect("tree serializes")).to_hex().to_string()
}

/// Puts the tree of changeset `id` in the workspace's verify directory and runs `cmd` there.
pub fn run(s: &Store, ws: &str, id: &str, cmd: &str, timeout: Duration) -> Result<Verified> {
    let dir = s.root().join("verify").join(ws);
    fs::create_dir_all(&dir)?;
    let target = s.tree(id)?;
    // The directory is kept between runs: files listed in `.filignore` (build caches like
    // `target/`) survive, so builds stay warm. Every other file is reset to the tree exactly,
    // whatever the previous run left behind.
    let view = Workspace { name: ws.into(), dir: dir.clone(), trunk: String::new(), sparse: vec![] };
    let on_disk = scan(s, &dir, None)?; // no stat cache: the reset must be exact
    checkout(s, &view, &on_disk, &target)?;

    let log = s.root().join("tmp").join(format!("verify-{}-{ws}.log", std::process::id()));
    let out = File::create(&log)?;
    let start = Instant::now();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(&dir)
        .env("FIL_VERIFY", "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .spawn()?;
    // shortcut: kills `sh` only, not processes it started; use a process group if commands fork long-lived children.
    let (status, timed_out) = loop {
        if let Some(st) = child.try_wait()? {
            break (Some(st), false);
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break (None, true);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = String::from_utf8_lossy(&fs::read(&log)?).into_owned();
    let _ = fs::remove_file(&log);
    let lines: Vec<&str> = text.lines().collect();
    Ok(Verified {
        command: cmd.into(),
        ok: status.is_some_and(|s| s.success()),
        exit: status.and_then(|s| s.code()),
        timed_out,
        ms: start.elapsed().as_millis() as u64,
        tree: fingerprint(&target),
        output: lines[lines.len().saturating_sub(TAIL)..].join("\n"),
    })
}
