//! Imports a hand-made git repo and checks every commit against git itself.

use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fil-it-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn run(dir: &Path, prog: &str, args: &[&str]) -> Vec<u8> {
    let o = Command::new(prog)
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null") // no user hooks, signing or aliases
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{prog} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    o.stdout
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(run(dir, "git", args)).unwrap()
}

fn fil(dir: &Path, args: &[&str]) -> Vec<u8> {
    run(dir, env!("CARGO_BIN_EXE_fil"), args)
}

fn fil_json(dir: &Path, args: &[&str]) -> Value {
    let args: Vec<&str> = ["--json"].iter().chain(args).copied().collect();
    serde_json::from_slice(&fil(dir, &args)).unwrap()
}

fn commit(g: &Path, msg: &str) {
    git(g, &["add", "-A"]);
    git(g, &["commit", "-q", "--allow-empty", "-m", msg]);
}

fn build_git_repo(name: &str) -> PathBuf {
    let g = tmpdir(name);
    git(&g, &["init", "-q", "-b", "main"]);
    git(&g, &["config", "user.name", "Test"]);
    git(&g, &["config", "user.email", "t@example.com"]);

    fs::write(g.join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(g.join("bin.dat"), [0u8, 1, 2, 255]).unwrap();
    fs::create_dir(g.join("dir")).unwrap();
    fs::write(g.join("dir/é space.txt"), "x").unwrap(); // no trailing newline
    fs::write(g.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(g.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a.txt", g.join("link")).unwrap();
    commit(&g, "first\n\nwith a body\n:not a diff line");

    fs::write(g.join("a.txt"), "one\nTWO\n").unwrap();
    fs::remove_file(g.join("bin.dat")).unwrap();
    commit(&g, "second");

    git(&g, &["checkout", "-q", "-b", "feature"]);
    fs::write(g.join("dir/feature.txt"), "f\n").unwrap();
    fs::rename(g.join("a.txt"), g.join("b.txt")).unwrap();
    fs::set_permissions(g.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    commit(&g, "feature work");

    git(&g, &["checkout", "-q", "main"]);
    fs::write(g.join("c.txt"), "c\n").unwrap();
    commit(&g, "main work");
    git(&g, &["merge", "-q", "--no-ff", "feature", "-m", "merge feature"]);
    commit(&g, "empty");

    fs::remove_file(g.join("link")).unwrap();
    fs::write(g.join("link"), "now a file\n").unwrap();
    commit(&g, "symlink becomes file");
    g
}

/// The files, modes and contents of fil's `rev` and git's `sha` are the same.
fn assert_same_tree(r: &Path, rev: &str, g: &Path, sha: &str) {
    let git_files: BTreeMap<String, (String, String)> = git(g, &["ls-tree", "-r", "-z", sha])
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (info, path) = l.split_once('\t').unwrap();
            let f: Vec<&str> = info.split(' ').collect();
            (path.to_string(), (f[0].to_string(), f[2].to_string()))
        })
        .collect();
    let ls = fil_json(r, &["ls", rev]);
    let ours: Vec<&str> = ls.as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(ours, git_files.keys().map(String::as_str).collect::<Vec<_>>(), "files at {sha}");

    for e in ls.as_array().unwrap() {
        let path = e["path"].as_str().unwrap();
        let (mode, blob) = &git_files[path];
        let kind = match mode.as_str() {
            "100644" => "file",
            "100755" => "exec",
            "120000" => "symlink",
            m => panic!("mode {m}"),
        };
        assert_eq!(e["kind"], kind, "{path} at {sha}");
        assert_eq!(fil(r, &["cat", rev, path]), run(g, "git", &["cat-file", "blob", blob]), "{path} at {sha}");
    }
}

#[test]
fn import_matches_git_for_every_commit() {
    let g = build_git_repo("git");
    let r = tmpdir("fil");
    fil(&r, &["init"]);
    let st = fil_json(&r, &["import", g.to_str().unwrap()]);
    assert_eq!(st["commits"], 7);

    // First-parent log is the same, in the same order.
    let log = fil_json(&r, &["log", "-n", "0"])["changesets"].clone();
    let ours: Vec<&str> = log.as_array().unwrap().iter().map(|c| c["provenance"]["git.commit"].as_str().unwrap()).collect();
    let theirs = git(&g, &["log", "--first-parent", "--format=%H"]);
    assert_eq!(ours, theirs.lines().collect::<Vec<_>>());

    // Walk every changeset (both merge parents) and compare its full tree with git's.
    let mut todo = vec![log[0]["id"].as_str().unwrap().to_string()];
    let mut seen = HashSet::new();
    while let Some(id) = todo.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let show = fil_json(&r, &["show", &id]);
        // A root has no `parents` field: empty fields are omitted.
        todo.extend(show["parents"].as_array().into_iter().flatten().map(|p| p.as_str().unwrap().to_string()));
        let sha = show["provenance"]["git.commit"].as_str().unwrap();

        assert_same_tree(&r, &id, &g, sha);
    }
    assert_eq!(seen.len(), 7);

    // diff --names agrees with git between the first and last commit.
    let first = log[log.as_array().unwrap().len() - 1]["id"].as_str().unwrap();
    let ours = String::from_utf8(fil(&r, &["diff", "--names", first, "main"])).unwrap();
    let root = theirs.lines().last().unwrap();
    assert_eq!(ours, git(&g, &["diff", "--name-status", "--no-renames", root, "HEAD"]));

    // Re-import is idempotent: same tip, no new changesets.
    let again = fil_json(&r, &["import", g.to_str().unwrap()]);
    assert_eq!(again["tip"], st["tip"]);
    assert_eq!(fs::read_to_string(r.join(".fil/wal")).unwrap().lines().count(), 7);

    // Revision syntax.
    let parent = fil_json(&r, &["show", "--names", "main~1"]);
    assert_eq!(parent["message"], "empty\n");
    assert_eq!(fil_json(&r, &["show", "--names", &parent["id"].as_str().unwrap()[..8]])["id"], parent["id"]);
}

#[test]
fn export_keeps_git_ids_and_rebuilds_every_tree() {
    let g = build_git_repo("git-src");
    let bare = tmpdir("bare");
    git(&bare, &["clone", "-q", "--bare", g.to_str().unwrap(), "."]);
    let r = tmpdir("fil-export");
    fil(&r, &["init"]);
    fil(&r, &["import", bare.to_str().unwrap()]);
    fil(&r, &["workspace", "add", "w", "w"]);
    fs::write(r.join("w/new \"q\".txt"), "from fil\n").unwrap();
    fs::remove_file(r.join("w/c.txt")).unwrap();
    fil(&r.join("w"), &["commit", "-m", "from fil"]);
    fil(&r.join("w"), &["land"]);

    // Back into the repository it came from: git ids kept, so a push is a fast-forward.
    let e = fil_json(&r, &["export", bare.to_str().unwrap()]);
    assert_eq!((e["commits"].as_u64(), e["reused"].as_u64()), (Some(1), Some(7)));
    assert_eq!(git(&bare, &["rev-parse", "main^"]), git(&g, &["rev-parse", "HEAD"]));
    assert_same_tree(&r, "main", &bare, "main");
    let again = fil_json(&r, &["export", bare.to_str().unwrap()]);
    assert_eq!((again["commits"].as_u64(), again["tip"].clone()), (Some(0), e["tip"].clone()));

    // Into a new repository, then pushed: every commit rebuilt with fil's tree.
    let out = tmpdir("git-out").join("out.git");
    let hub = tmpdir("git-hub");
    git(&hub, &["init", "-q", "--bare"]);
    let e = fil_json(&r, &["export", out.to_str().unwrap(), "--push", hub.to_str().unwrap()]);
    assert_eq!(e["commits"], 8);
    assert_eq!(git(&hub, &["rev-parse", "main"]).trim(), e["tip"]);
    assert_eq!(git(&out, &["rev-list", "--count", "main"]).trim(), "8");
    let map = fs::read_to_string(out.join("fil-map")).unwrap();
    for (id, sha) in map.lines().map(|l| l.split_once(' ').unwrap()) {
        assert_same_tree(&r, id, &out, sha);
    }

    // A branch checked out in a working tree is left alone.
    let o = Command::new(env!("CARGO_BIN_EXE_fil")).current_dir(&r).args(["export", g.to_str().unwrap()]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("main is checked out"), "{o:?}");
}

#[test]
fn errors_are_reported_not_panicked() {
    let r = tmpdir("err");
    let o = Command::new(env!("CARGO_BIN_EXE_fil")).current_dir(&r).arg("log").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).starts_with("error: not a fil repository"));
}
