//! End-to-end scenarios through the `fil` binary: what an agent or a human would type.
//! Each test is listed in docs/content/docs/reference/tests.mdx.

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh repository, removed when the test passes (kept for inspection when it fails).
struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

impl Repo {
    /// A repository whose main holds `files` (no main at all when `files` is empty).
    fn new(name: &str, files: &[(&str, &str)]) -> Repo {
        let d = std::env::temp_dir().join(format!("fil-sc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let r = Repo(d);
        ok(&r.0, &["init"]);
        if !files.is_empty() {
            let seed = r.ws("seed");
            for (p, c) in files {
                write(&seed, p, c);
            }
            ship(&seed, "seed");
        }
        r
    }

    /// A new workspace, in a directory of the same name.
    fn ws(&self, name: &str) -> PathBuf {
        ok(&self.0, &["workspace", "add", name, name]);
        self.0.join(name)
    }
}

fn raw(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fil")).current_dir(dir).args(args).output().unwrap()
}

/// Runs a command that must succeed; returns its text output.
fn ok(dir: &Path, args: &[&str]) -> String {
    let o = raw(dir, args);
    assert!(o.status.success(), "fil {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

/// Runs a command that must succeed; returns its JSON output.
fn js(dir: &Path, args: &[&str]) -> Value {
    let args: Vec<&str> = ["--json"].iter().chain(args).copied().collect();
    serde_json::from_str(&ok(dir, &args)).unwrap()
}

/// Runs a command that must exit with `code`; returns its error output.
fn fails(dir: &Path, args: &[&str], code: i32) -> String {
    let o = raw(dir, args);
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert_eq!(o.status.code(), Some(code), "fil {args:?}: {err}");
    err
}

fn write(dir: &Path, path: &str, content: &str) {
    let f = dir.join(path);
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    fs::write(f, content).unwrap();
}

fn read(dir: &Path, path: &str) -> String {
    fs::read_to_string(dir.join(path)).unwrap()
}

/// Commit everything and land it.
fn ship(ws: &Path, message: &str) {
    ok(ws, &["commit", "-m", message]);
    ok(ws, &["land"]);
}

/// `main`'s files, one per line.
fn ls(r: &Repo) -> String {
    ok(&r.0, &["ls"])
}

// ---- Starting out ------------------------------------------------------------------

#[test]
fn first_commit_on_an_empty_repository_creates_main() {
    let r = Repo::new("first", &[]);
    let a = r.ws("alice");
    write(&a, "hello.txt", "hi\n");
    assert_eq!(ok(&a, &["status"]), "A\thello.txt\n");
    ship(&a, "first");
    assert_eq!(ok(&r.0, &["cat", "main", "hello.txt"]), "hi\n");
    assert_eq!(js(&r.0, &["log"])["changesets"].as_array().unwrap().len(), 1);
}

#[test]
fn commands_outside_a_repository_or_workspace_say_why() {
    let r = Repo::new("outside", &[("a", "a\n")]);
    for args in [&["status"][..], &["commit", "-m", "x"], &["land"], &["claim", "a"], &["undo"], &["resolve", "a"]] {
        assert!(fails(&r.0, args, 1).contains("not in a workspace"), "{args:?}");
    }
    assert!(fails(&r.0, &["show", "@"], 1).contains("only exists inside a workspace"));
}

#[test]
fn a_workspace_needs_a_new_name_and_an_empty_directory() {
    let r = Repo::new("wsadd", &[("a", "a\n")]);
    r.ws("alice");
    assert!(fails(&r.0, &["workspace", "add", "alice", "elsewhere"], 1).contains("already exists"));
    write(&r.0, "busy/file", "x");
    assert!(fails(&r.0, &["workspace", "add", "bob", "busy"], 1).contains("is not empty"));
    assert_eq!(read(&r.0, "busy/file"), "x");
    let names: Vec<Value> = js(&r.0, &["workspace", "list"]).as_array().unwrap().iter().map(|w| w["name"].clone()).collect();
    assert_eq!(names, [json!("alice"), json!("seed")]);
}

#[test]
fn a_workspace_can_start_from_an_older_revision() {
    let r = Repo::new("oldrev", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    ship(&a, "two");
    ok(&r.0, &["workspace", "add", "old", "old", "--rev", "main~1"]);
    let old = r.0.join("old");
    assert_eq!(read(&old, "f"), "1\n");
    // Work started from the past is rebased onto today's trunk when it lands.
    write(&old, "g", "g\n");
    ship(&old, "add g");
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "2\n");
    assert_eq!(ok(&r.0, &["cat", "main", "g"]), "g\n");
}

// ---- Status, commit, history -------------------------------------------------------

#[test]
fn status_tells_added_modified_and_deleted_apart() {
    let r = Repo::new("status", &[("keep", "k\n"), ("edit", "e\n"), ("drop", "d\n")]);
    let a = r.ws("alice");
    assert_eq!(ok(&a, &["status"]).trim(), "");
    write(&a, "edit", "E\n");
    write(&a, "new", "n\n");
    fs::remove_file(a.join("drop")).unwrap();
    assert_eq!(ok(&a, &["status"]), "D\tdrop\nM\tedit\nA\tnew\n");
}

#[test]
fn an_edit_put_back_is_not_a_change() {
    let r = Repo::new("putback", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    assert_eq!(ok(&a, &["status"]), "M\tf\n");
    write(&a, "f", "1\n");
    assert_eq!(ok(&a, &["status"]).trim(), "");
    assert!(fails(&a, &["commit", "-m", "nothing"], 1).contains("nothing to commit"));
}

#[test]
fn diff_log_show_and_cat_read_any_revision() {
    let r = Repo::new("history", &[("f", "one\n")]);
    let a = r.ws("alice");
    write(&a, "f", "two\n");
    write(&a, "g", "g\n");
    ok(&a, &["commit", "-m", "second\n\nwith a body"]);
    ok(&a, &["land"]);
    assert_eq!(ok(&r.0, &["diff", "main~1", "main", "--names"]), "M\tf\nA\tg\n");
    let patch = ok(&r.0, &["diff", "main~1", "main"]);
    assert!(patch.contains("-one") && patch.contains("+two"), "{patch}");
    assert_eq!(ok(&r.0, &["cat", "main~1", "f"]), "one\n");
    // `log` keeps the title only, `show` has the whole message.
    let log = ok(&r.0, &["log"]);
    assert!(log.contains("second") && !log.contains("with a body"), "{log}");
    assert!(ok(&r.0, &["show", "main"]).contains("with a body"));
}

#[test]
fn log_says_when_there_is_more() {
    let r = Repo::new("logn", &[("f", "0\n")]);
    let a = r.ws("alice");
    for i in 1..4 {
        write(&a, "f", &format!("{i}\n"));
        ship(&a, &format!("c{i}"));
    }
    let two = ok(&r.0, &["log", "-n", "2"]);
    assert_eq!(two.lines().count(), 3, "{two}");
    assert!(two.lines().last().unwrap().starts_with('…'));
    assert_eq!(js(&r.0, &["log", "-n", "2"])["more"], true);
    assert_eq!(ok(&r.0, &["log", "-n", "0"]).lines().count(), 4);
}

#[test]
fn long_diffs_are_cut_unless_asked_in_full() {
    let r = Repo::new("cut", &[("small", "s\n")]);
    let a = r.ws("alice");
    write(&a, "big", &(0..1500).map(|i| format!("line {i}\n")).collect::<String>());
    ship(&a, "big file");
    let short = ok(&r.0, &["show", "main"]);
    assert!(short.contains("… patch cut:") && !short.contains("line 1499"));
    assert!(ok(&r.0, &["show", "main", "--full"]).contains("line 1499"));
}

#[test]
fn ids_are_short_by_default_and_any_unique_prefix_works() {
    let r = Repo::new("ids", &[("f", "1\n")]);
    let short = js(&r.0, &["refs"])["main"].as_str().unwrap().to_string();
    let full = js(&r.0, &["--full-ids", "refs"])["main"].as_str().unwrap().to_string();
    assert_eq!((short.len(), full.len()), (12, 64));
    assert!(full.starts_with(&short));
    assert_eq!(ok(&r.0, &["cat", &short[..8], "f"]), "1\n");
    assert!(fails(&r.0, &["cat", "0000beef", "f"], 1).contains("unknown revision"));
    assert!(fails(&r.0, &["cat", "abc", "f"], 1).contains("unknown revision"), "under 4 characters is not a prefix");
    assert!(fails(&r.0, &["cat", "main~9", "f"], 1).contains("history is shorter"));
}

#[test]
fn a_closed_pipe_is_not_an_error() {
    let r = Repo::new("pipe", &[("big", &"x\n".repeat(100_000))]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_fil"))
        .current_dir(&r.0)
        .args(["cat", "main", "big"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{:?} {}", o.status, String::from_utf8_lossy(&o.stderr));
}

// ---- What gets recorded --------------------------------------------------------------

#[test]
fn filignore_names_are_ignored_at_any_depth() {
    let r = Repo::new("ignore", &[(".filignore", "# build output\ntarget\nnotes.txt\n")]);
    let a = r.ws("alice");
    write(&a, "target/x", "x");
    write(&a, "crates/core/target/y", "y");
    write(&a, "deep/notes.txt", "n");
    write(&a, "targets", "not an exact match\n");
    assert_eq!(ok(&a, &["status"]), "A\ttargets\n");
}

#[test]
fn awkward_names_and_contents_survive_the_round_trip() {
    let r = Repo::new("awkward", &[]);
    let a = r.ws("alice");
    let binary: Vec<u8> = (0..=255).cycle().take(200_000).collect(); // over 64 KiB: stored in chunks
    write(&a, "dir with space/été.txt", "accentué\n");
    write(&a, "empty", "");
    write(&a, "crlf.txt", "a\r\nb\r\n");
    write(&a, "no-newline", "x");
    fs::write(a.join("blob.bin"), &binary).unwrap();
    ship(&a, "awkward");
    let b = r.ws("bob");
    assert_eq!(read(&b, "dir with space/été.txt"), "accentué\n");
    assert_eq!(read(&b, "empty"), "");
    assert_eq!(read(&b, "crlf.txt"), "a\r\nb\r\n");
    assert_eq!(read(&b, "no-newline"), "x");
    assert_eq!(fs::read(b.join("blob.bin")).unwrap(), binary);
}

#[test]
fn executable_bits_and_symlinks_are_kept() {
    let r = Repo::new("modes", &[("run.sh", "echo hi\n")]);
    let a = r.ws("alice");
    fs::set_permissions(a.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("run.sh", a.join("link")).unwrap();
    assert_eq!(ok(&a, &["status"]), "A\tlink\nM\trun.sh\n");
    ship(&a, "modes");
    let b = r.ws("bob");
    assert_ne!(fs::metadata(b.join("run.sh")).unwrap().permissions().mode() & 0o111, 0);
    assert_eq!(fs::read_link(b.join("link")).unwrap(), Path::new("run.sh"));
}

#[test]
fn a_file_can_become_a_directory_and_back() {
    let r = Repo::new("filedir", &[("thing", "file\n")]);
    let a = r.ws("alice");
    let b = r.ws("bob");
    fs::remove_file(a.join("thing")).unwrap();
    write(&a, "thing/inner", "dir\n");
    ship(&a, "to directory");
    ok(&b, &["land"]);
    assert_eq!(read(&b, "thing/inner"), "dir\n");
    fs::remove_dir_all(a.join("thing")).unwrap();
    write(&a, "thing", "file again\n");
    ship(&a, "to file");
    ok(&b, &["land"]);
    assert_eq!(read(&b, "thing"), "file again\n");
}

#[test]
fn deleting_the_last_file_of_a_directory_removes_it_everywhere() {
    let r = Repo::new("emptydir", &[("a/b/c", "c\n"), ("top", "t\n")]);
    let a = r.ws("alice");
    let b = r.ws("bob");
    fs::remove_dir_all(a.join("a")).unwrap();
    ship(&a, "remove a");
    ok(&b, &["land"]);
    assert!(!b.join("a").exists());
    assert_eq!(ls(&r), "file\ttop\n");
}

// ---- Several agents ------------------------------------------------------------------

#[test]
fn agents_on_different_files_never_conflict() {
    let r = Repo::new("disjoint", &[("a", "a\n"), ("b", "b\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "a", "alice\n");
    write(&b, "b", "bob\n");
    ship(&a, "alice");
    ship(&b, "bob");
    assert_eq!(ok(&r.0, &["cat", "main", "a"]), "alice\n");
    assert_eq!(ok(&r.0, &["cat", "main", "b"]), "bob\n");
    assert_eq!(read(&b, "a"), "alice\n", "landing also brought alice's work");
}

#[test]
fn separate_lines_of_one_file_merge_but_adjacent_ones_conflict() {
    let r = Repo::new("lines", &[("f", "1\n2\n3\n4\n5\n")]);
    let (a, b, c) = (r.ws("alice"), r.ws("bob"), r.ws("carol"));
    write(&a, "f", "A\n2\n3\n4\n5\n");
    write(&b, "f", "1\n2\n3\n4\nB\n");
    write(&c, "f", "1\nC\n3\n4\n5\n");
    ship(&a, "first line");
    ship(&b, "last line");
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "A\n2\n3\n4\nB\n");
    ok(&c, &["commit", "-m", "second line"]);
    fails(&c, &["land"], 2);
}

#[test]
fn two_agents_making_the_same_change_is_not_a_conflict() {
    let r = Repo::new("same", &[("f", "old\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "f", "new\n");
    write(&b, "f", "new\n");
    ship(&a, "alice");
    ship(&b, "bob");
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "new\n");
}

#[test]
fn delete_against_modify_conflicts_and_keeps_the_surviving_file() {
    for (test, deleter_first) in [("delmod", true), ("moddel", false)] {
        let r = Repo::new(test, &[("f", "1\n")]);
        let (a, b) = (r.ws("alice"), r.ws("bob"));
        if deleter_first {
            fs::remove_file(a.join("f")).unwrap();
            write(&b, "f", "2\n");
        } else {
            write(&a, "f", "2\n");
            fs::remove_file(b.join("f")).unwrap();
        }
        ship(&a, "first");
        ok(&b, &["commit", "-m", "second"]);
        fails(&b, &["land"], 2);
        assert_eq!(read(&b, "f"), "2\n", "{test}: the modified version stays on disk");
    }
}

#[test]
fn binary_and_add_add_conflicts_never_get_silently_merged() {
    let r = Repo::new("addadd", &[("seed", "s\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    fs::write(a.join("img"), [0u8, 1, 2]).unwrap();
    fs::write(b.join("img"), [0u8, 9, 9]).unwrap();
    write(&a, "new.txt", "from alice\n");
    write(&b, "new.txt", "from bob\n");
    ship(&a, "alice");
    let main = ok(&r.0, &["refs"]);
    ok(&b, &["commit", "-m", "bob"]);
    fails(&b, &["land"], 2);
    assert_eq!(ok(&r.0, &["refs"]).lines().find(|l| l.contains("main")), main.lines().find(|l| l.contains("main")));
    assert_eq!(js(&b, &["status"])["conflicts"], json!(["img", "new.txt"]));
}

#[test]
fn resolve_keeps_the_current_content_and_review_flags_the_resolution() {
    let r = Repo::new("resolve", &[("f", "base\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "f", "alice\n");
    write(&b, "f", "bob\n");
    ship(&a, "alice");
    ok(&b, &["commit", "-m", "bob"]);
    fails(&b, &["land"], 2);
    assert!(fails(&b, &["commit", "-m", "too early"], 2).contains("unresolved conflicts"));
    assert!(fails(&b, &["resolve", "nope"], 1).contains("is not in conflict"));
    let markers = read(&b, "f");
    assert_eq!(js(&b, &["resolve", "f"])["remaining"], Value::Null, "nothing left");
    assert_eq!(read(&b, "f"), markers, "resolve doesn't touch the file");
    write(&b, "f", "both\n");
    ship(&b, "merged");
    let top = js(&r.0, &["review", "--since", "all"])["changesets"][0].clone();
    assert_eq!((top["title"].clone(), top["risk"].clone()), (json!("merged"), json!("medium")));
    assert_eq!(top["reasons"], json!(["resolves merge conflicts in f"]));
}

#[test]
fn landing_with_nothing_to_land_updates_the_workspace() {
    let r = Repo::new("update", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "f", "2\n");
    ship(&a, "two");
    write(&b, "wip", "not committed\n");
    assert!(ok(&b, &["land"]).contains("up to date"));
    assert_eq!(read(&b, "f"), "2\n");
    assert_eq!(read(&b, "wip"), "not committed\n", "uncommitted work is kept");
    assert!(!ls(&r).contains("wip"), "and not landed");
}

#[test]
fn uncommitted_edits_on_top_of_a_commit_stay_local_when_landing() {
    let r = Repo::new("wip", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "done", "d\n");
    ok(&a, &["commit", "-m", "done"]);
    write(&a, "f", "half finished\n");
    ok(&a, &["land"]);
    assert_eq!(ok(&r.0, &["cat", "main", "done"]), "d\n");
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "1\n");
    assert_eq!(ok(&a, &["status"]), "M\tf\n");
}

#[test]
fn several_commits_land_in_order_on_a_moved_trunk() {
    let r = Repo::new("chain", &[("f", "0\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    for i in 1..=3 {
        write(&a, &format!("a{i}"), "a\n");
        ok(&a, &["commit", "-m", &format!("a{i}")]);
    }
    write(&b, "b", "b\n");
    ship(&b, "bob");
    assert_eq!(js(&a, &["land"])["workspaces"][0]["landed"].as_array().unwrap().len(), 3);
    let titles: Vec<String> = js(&r.0, &["log"])["changesets"].as_array().unwrap().iter().map(|c| c["title"].as_str().unwrap().into()).collect();
    assert_eq!(titles, ["a3", "a2", "a1", "bob", "seed"]);
}

#[test]
fn landing_two_workspaces_of_the_same_trunk_together_is_refused() {
    let r = Repo::new("sametrunk", &[("f", "1\n")]);
    let a = r.ws("alice");
    r.ws("bob");
    assert!(fails(&a, &["land", "--with", "bob"], 1).contains("different trunks"));
}

// ---- Undo ------------------------------------------------------------------------------

#[test]
fn undoing_a_land_never_erases_another_agents_work() {
    let r = Repo::new("undokeep", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "a", "a\n");
    ship(&a, "alice");
    ok(&b, &["land"]);
    write(&b, "b", "b\n");
    ship(&b, "bob");
    let main = js(&r.0, &["refs"])["main"].clone();
    assert!(fails(&a, &["undo"], 1).contains("left nothing to revert in this workspace (main moved again since"));
    assert_eq!(js(&r.0, &["refs"])["main"], main, "bob's land is still there");
}

#[test]
fn undo_only_touches_its_own_workspace() {
    let r = Repo::new("undoown", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "a", "a\n");
    ok(&a, &["status"]);
    let ops = js(&r.0, &["oplog", "-n", "0"]);
    let last = ops["ops"].as_array().unwrap().iter().rfind(|o| o["workspace"] == "alice").unwrap()["id"].to_string();
    assert!(fails(&b, &["undo", &last], 1).contains("belongs to workspace alice"));
    assert!(fails(&b, &["undo"], 1).contains("cannot undo the creation"));
    assert!(fails(&b, &["undo", "9999"], 1).contains("no op 9999"));
    assert_eq!(read(&a, "a"), "a\n");
}

#[test]
fn the_oplog_of_a_workspace_lists_its_operations_only() {
    let r = Repo::new("oplog", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "a", "a\n");
    ship(&a, "alice");
    let mine = js(&a, &["oplog"]);
    let ops: Vec<&str> = mine["ops"].as_array().unwrap().iter().map(|o| o["op"].as_str().unwrap()).collect();
    assert_eq!(ops, ["workspace add", "snapshot", "commit", "land"]);
    assert!(js(&r.0, &["oplog", "-n", "0"])["ops"].as_array().unwrap().iter().any(|o| o["workspace"] == "seed"));
}

// ---- Claims ----------------------------------------------------------------------------

#[test]
fn claim_paths_cover_subtrees_not_look_alikes() {
    let r = Repo::new("claimtree", &[("src/a", "a\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    ok(&a, &["claim", "src/auth/"]);
    fails(&b, &["claim", "src"], 4); // a parent overlaps
    fails(&b, &["claim", "src/auth/deep/file"], 4);
    ok(&b, &["claim", "src/authz"]); // same letters, another directory
    // All or nothing: one taken path refuses the whole request.
    fails(&b, &["claim", "docs", "src/auth"], 4);
    assert!(!ok(&r.0, &["claims"]).contains("docs"));
}

#[test]
fn renewing_and_releasing_claims() {
    let r = Repo::new("claimrenew", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    ok(&a, &["claim", "x", "y", "--ttl", "1m", "--intent", "first"]);
    ok(&a, &["claim", "x", "--ttl", "1h", "--intent", "second"]);
    let held = js(&r.0, &["claims"]);
    assert_eq!(held.as_array().unwrap().len(), 2, "renewing doesn't duplicate");
    assert_eq!(held[0]["intent"], "second");
    assert_eq!(js(&b, &["unclaim"])["released"], 0, "bob can't release alice's claims");
    assert_eq!(js(&a, &["unclaim", "x"])["released"], 1);
    ok(&b, &["claim", "x"]);
    fails(&b, &["claim", "y"], 4);
}

#[test]
fn bad_durations_and_paths_are_refused() {
    let r = Repo::new("claimbad", &[("f", "1\n")]);
    let a = r.ws("alice");
    for ttl in ["10", "10x", "m", ""] {
        assert!(fails(&a, &["claim", "f", "--ttl", ttl], 1).contains("bad duration"), "{ttl:?}");
    }
    for path in ["/etc", "../up", "a//b", ".fil"] {
        assert!(fails(&a, &["claim", path], 1).contains("bad path prefix"), "{path:?}");
    }
}

#[test]
fn force_claims_lands_anyway() {
    let r = Repo::new("force", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    ok(&a, &["claim", "f"]);
    write(&b, "f", "2\n");
    ok(&b, &["commit", "-m", "two"]);
    fails(&b, &["land"], 4);
    ok(&b, &["land", "--force-claims"]);
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "2\n");
}

// ---- Verified land ---------------------------------------------------------------------

#[test]
fn a_failing_check_moves_nothing_and_shows_its_output() {
    let r = Repo::new("vfail", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    ok(&a, &["commit", "-m", "two"]);
    let o = raw(&a, &["land", "--verify", "echo boom-$FIL_VERIFY; exit 7"]);
    assert_eq!(o.status.code(), Some(3));
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("exit 7") && text.contains("boom-1"), "{text}");
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "1\n");
    assert_eq!(read(&a, "f"), "2\n", "the work is kept for fixing");
    ok(&a, &["land", "--verify", "true"]);
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "2\n");
}

#[test]
fn the_check_sees_the_committed_tree_not_the_working_copy() {
    let r = Repo::new("vtree", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    ok(&a, &["commit", "-m", "two"]);
    write(&a, "uncommitted", "x\n");
    ok(&a, &["land", "--verify", "test ! -e uncommitted && grep -qx 2 f"]);
}

// ---- Secrets ---------------------------------------------------------------------------

/// Fake credentials, built at run time so this file doesn't trip the firewall itself.
fn fake(prefix: &str, len: usize) -> String {
    let body: String = "Z7Q3K9VX2MB4NR8TJ5HW".chars().cycle().take(len).collect();
    format!("{prefix}{body}")
}

#[test]
fn each_known_token_format_is_quarantined() {
    let r = Repo::new("tokens", &[("f", "1\n")]);
    let a = r.ws("alice");
    let cases = [
        ("aws", fake("AKIA", 16)),
        ("github", fake("ghp_", 36)),
        ("gitlab", fake("glpat-", 20)),
        ("anthropic", fake("sk-ant-", 48)),
        ("openai", fake("sk-proj-", 48)),
        ("stripe", fake("sk_live_", 24)),
        ("slack", fake("xoxb-", 24)),
        ("google", fake("AIza", 35)),
        ("npm", fake("npm_", 36)),
        ("hub", fake("fil_", 40)),
        ("pem", format!("-----BEGIN RSA {} KEY-----", "PRIVATE")),
    ];
    for (name, secret) in &cases {
        write(&a, name, &format!("key = {secret}\n"));
    }
    write(&a, "id_ed25519", "x\n");
    write(&a, "certs/server.p12", "x\n");
    write(&a, "app/.env.local", "x\n");
    let status = js(&a, &["status"]);
    let blocked: Vec<&str> = status["blocked"].as_array().unwrap().iter().map(|b| b["path"].as_str().unwrap()).collect();
    for name in cases.iter().map(|c| c.0).chain(["id_ed25519", "certs/server.p12", "app/.env.local"]) {
        assert!(blocked.contains(&name), "{name} not quarantined: {blocked:?}");
    }
    assert_eq!(status["changes"], Value::Null, "nothing recorded");
    fails(&a, &["commit", "-m", "leak"], 5);
}

#[test]
fn placeholders_and_templates_are_not_blocked() {
    let r = Repo::new("placeholders", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, ".env.example", "TOKEN=\n");
    write(&a, "doc.md", &format!("AKIA{} sk-ant-{} x{}\n", "0".repeat(16), "x".repeat(48), fake("AKIA", 16)));
    write(&a, "cert.pem", "-----BEGIN CERTIFICATE-----\n");
    assert!(js(&a, &["status"]).get("blocked").is_none());
    ok(&a, &["commit", "-m", "templates"]);
}

#[test]
fn a_secret_added_to_a_tracked_file_keeps_the_old_version() {
    let r = Repo::new("oldversion", &[("config", "safe\n")]);
    let a = r.ws("alice");
    let leaked = format!("{}\n", fake("ghp_", 36));
    write(&a, "config", &leaked);
    assert_eq!(ok(&a, &["cat", "@", "config"]), "safe\n");
    assert_eq!(read(&a, "config"), leaked, "disk is left alone");
    write(&a, "config", "safe again\n");
    ship(&a, "fixed");
    assert_eq!(ok(&r.0, &["cat", "main", "config"]), "safe again\n");
}

#[test]
fn a_secret_in_the_intent_refuses_the_commit() {
    let r = Repo::new("intent", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    let err = fails(&a, &["commit", "-m", "x", "--intent", &fake("AKIA", 16)], 5);
    assert!(err.contains("the intent contains a secret"), "{err}");
    assert_eq!(ok(&a, &["status"]), "M\tf\n", "still uncommitted");
}

// ---- Commit provenance -----------------------------------------------------------------

#[test]
fn meta_must_be_key_value_and_cannot_fake_fil_keys() {
    let r = Repo::new("meta", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    assert!(fails(&a, &["commit", "-m", "x", "--meta", "novalue"], 1).contains("key=value"));
    assert!(fails(&a, &["commit", "-m", "x", "--meta", "=v"], 1).contains("key=value"));
    for key in ["workspace", "git.commit", "conflicts", "intent", "trace", "verify.ms"] {
        assert!(fails(&a, &["commit", "-m", "x", "--meta", &format!("{key}=1")], 1).contains("set by fil itself"), "{key}");
    }
    ok(&a, &["commit", "-m", "x", "--meta", "ticket=A=B"]);
    assert_eq!(js(&a, &["show", "--names", "@~1"])["provenance"]["ticket"], "A=B");
}

// ---- Review ----------------------------------------------------------------------------

#[test]
fn review_scores_size_and_executables() {
    let r = Repo::new("score", &[("run.sh", "x\n")]);
    let a = r.ws("alice");
    let lines = |n: usize| (0..n).map(|i| format!("{i}\n")).collect::<String>();
    write(&a, "medium", &lines(200));
    ship(&a, "medium");
    write(&a, "large", &lines(600));
    ship(&a, "large");
    fs::set_permissions(a.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    ship(&a, "exec");
    let v = js(&r.0, &["review", "--since", "all"]);
    let of = |title: &str| v["changesets"].as_array().unwrap().iter().find(|c| c["title"] == title).unwrap().clone();
    assert_eq!((of("medium")["score"].clone(), of("medium")["risk"].clone()), (json!(1), json!("low")));
    assert_eq!((of("large")["score"].clone(), of("large")["risk"].clone()), (json!(3), json!("medium")));
    assert_eq!(of("exec")["reasons"], json!(["makes run.sh executable"]));
    assert_eq!(v["changesets"][0]["title"], "large", "riskiest first");
}

// ---- Sparse workspaces -------------------------------------------------------------------

#[test]
fn a_sparse_workspace_merges_files_it_does_not_hold() {
    let r = Repo::new("sparsemerge", &[("a/x", "x\n"), ("b/y", "y\n")]);
    ok(&r.0, &["workspace", "add", "thin", "thin", "--sparse", "a"]);
    let (thin, full) = (r.0.join("thin"), r.ws("full"));
    write(&full, "b/y", "y2\n");
    ship(&full, "b");
    write(&thin, "a/x", "x2\n");
    ship(&thin, "a");
    assert!(!thin.join("b").exists());
    assert_eq!(ok(&thin, &["cat", "@", "b/y"]), "y2\n");
    assert_eq!(ok(&r.0, &["cat", "main", "a/x"]), "x2\n");
}

#[test]
fn expand_only_makes_sense_on_a_sparse_workspace() {
    let r = Repo::new("expand", &[("a/x", "x\n")]);
    let a = r.ws("alice");
    assert!(fails(&a, &["expand", "a"], 1).contains("not sparse"));
    assert!(fails(&r.0, &["workspace", "add", "s", "s", "--sparse", "../up"], 1).contains("bad path prefix"));
}

// ---- Storage -----------------------------------------------------------------------------

#[test]
fn history_reads_the_same_after_a_repack() {
    let r = Repo::new("repack", &[("f", "0\n")]);
    let a = r.ws("alice");
    for i in 1..10 {
        write(&a, "f", &format!("{i}\n"));
        ship(&a, &format!("c{i}"));
    }
    let before = (ok(&r.0, &["log", "-n", "0"]), ok(&r.0, &["show", "main~4"]));
    ok(&r.0, &["repack"]);
    ok(&r.0, &["repack", "--all"]);
    assert_eq!((ok(&r.0, &["log", "-n", "0"]), ok(&r.0, &["show", "main~4"])), before);
    // And work carries on.
    write(&a, "f", "after\n");
    ship(&a, "after repack");
    assert_eq!(ok(&r.0, &["cat", "main", "f"]), "after\n");
}

#[test]
fn caches_can_be_deleted_at_any_time() {
    let r = Repo::new("cache", &[("f", "1\n")]);
    let a = r.ws("alice");
    write(&a, "f", "2\n");
    ok(&a, &["status"]);
    let _ = fs::remove_dir_all(r.0.join(".fil/cache"));
    assert_eq!(ok(&a, &["status"]), "M\tf\n");
}

#[test]
fn paths_that_cannot_coexist_on_disk_never_reach_the_trunk() {
    let r = Repo::new("clash", &[("x", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "dir", "a file\n");
    write(&a, "README", "upper\n");
    ship(&a, "alice");
    write(&b, "dir/f", "in a folder\n");
    ok(&b, &["commit", "-m", "bob"]);
    let main = js(&r.0, &["refs"])["main"].clone();
    let err = fails(&b, &["land"], 2);
    assert!(err.contains("dir / dir/f") && err.contains("main has not moved"), "{err}");
    assert_eq!(js(&r.0, &["refs"])["main"], main);
    fs::remove_dir_all(b.join("dir")).unwrap();
    write(&b, "folder/f", "in a folder\n");
    ok(&b, &["commit", "-m", "rename"]);
    ok(&b, &["land"]);
    // The repository stays usable: a new agent can still join.
    r.ws("carol");
}

#[test]
fn a_conflict_stays_open_while_markers_remain() {
    let r = Repo::new("markers", &[("f", "base\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "f", "alice\n");
    ship(&a, "alice");
    write(&b, "f", "bob\n");
    ok(&b, &["commit", "-m", "bob"]);
    fails(&b, &["land"], 2);
    assert_eq!(read(&b, "f"), "<<<<<<< yours\nbob\n||||||| base (before both changes)\nbase\n=======\nalice\n>>>>>>> trunk\n");
    write(&b, "f", "bob and alice\n>>>>>>> trunk\n"); // half done
    assert!(ok(&b, &["status"]).contains("C\tf"));
    fails(&b, &["land"], 2);
    write(&b, "f", "bob and alice\n");
    assert!(!ok(&b, &["status"]).contains("C\tf"));
    ship(&b, "merged");
}

#[test]
fn status_says_how_far_the_workspace_is_from_its_trunk() {
    let r = Repo::new("aheadbehind", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "a", "a\n");
    ship(&a, "alice");
    write(&b, "b", "b\n");
    ok(&b, &["commit", "-m", "b"]);
    let st = js(&b, &["status"]);
    assert_eq!((st["ahead"].clone(), st["behind"].clone()), (json!(1), json!(1)));
    assert!(ok(&b, &["status"]).contains("behind\t1\tnew on main since your base: fil land brings them in"));
    ok(&b, &["land"]);
    assert_eq!(ok(&b, &["status"]), "");
}

#[test]
fn git_habits_and_typos_are_plain_errors_with_a_way_forward() {
    let r = Repo::new("habits", &[("f", "1\n")]);
    let a = r.ws("alice");
    assert!(fails(&a, &["add", "f"], 1).contains("no staging"));
    assert!(fails(&a, &["checkout", "main"], 1).contains("fil workspace add"));
    fails(&a, &["lnad"], 1); // usage errors are not exit 2, which means "conflict"
    fails(&a, &["commit"], 1);
    write(&a, "f", "2\n");
    assert!(ok(&a, &["diff"]).contains("+2"), "bare diff = uncommitted work");
    assert!(ok(&a, &["show"]).starts_with("changeset\t"));
}

#[test]
#[cfg(target_os = "macos")]
fn accents_written_composed_or_decomposed_are_one_file_on_macos() {
    let (composed, decomposed) = ("r\u{e9}sum\u{e9}.md", "re\u{301}sume\u{301}.md");
    let r = Repo::new("accents", &[("f", "1\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, composed, "alice\n");
    ship(&a, "alice");
    // bob's tool writes the same name decomposed: one file, so an add/add conflict, never two paths
    write(&b, decomposed, "bob\n");
    ok(&b, &["commit", "-m", "bob"]);
    fails(&b, &["land"], 2);
    assert_eq!(ok(&r.0, &["ls", "main"]), format!("file\tf\nfile\t{composed}\n"));
    // a file deleted and written back decomposed is a modification, not a rename
    let c = r.ws("carol");
    fs::remove_file(c.join(composed)).unwrap();
    write(&c, decomposed, "carol\n");
    assert_eq!(ok(&c, &["status"]), format!("M\t{composed}\n"));
}

#[test]
fn ship_commits_and_lands_in_one_step() {
    let r = Repo::new("ship", &[("f", "base\n")]);
    let (a, b) = (r.ws("alice"), r.ws("bob"));
    write(&a, "a", "a\n");
    let out = ok(&a, &["ship", "-m", "add a", "--intent", "show ship"]);
    assert!(out.starts_with("committed ") && out.contains("alice: landed 1 changeset(s) on main"), "{out}");
    assert_eq!(ok(&r.0, &["cat", "main", "a"]), "a\n");
    // nothing new on disk: earlier commits still land, and an up-to-date workspace is fine
    write(&a, "b", "b\n");
    ok(&a, &["commit", "-m", "b"]);
    assert!(ok(&a, &["ship", "-m", "unused"]).contains("landed 1 changeset(s)"));
    assert!(ok(&a, &["ship", "-m", "unused"]).contains("up to date with main"));
    // same exit codes as commit and land
    write(&b, "f", "bob\n");
    write(&a, "f", "alice\n");
    ok(&a, &["ship", "-m", "alice"]);
    fails(&b, &["ship", "-m", "bob"], 2);
    assert!(ok(&b, &["status"]).contains("C\tf"));
    write(&b, "f", "alice and bob\n");
    write(&b, "g", "g\n");
    fails(&b, &["ship", "-m", "merged", "--verify", "false"], 3);
    ok(&b, &["ship", "-m", "merged", "--verify", "test -f g"]);
}

#[test]
fn releases_name_landed_work_and_never_move() {
    let r = Repo::new("release", &[]);
    let a = r.ws("alice");
    assert!(fails(&a, &["release", "v0"], 1).contains("no changesets yet"));
    write(&a, "f", "1\n");
    ok(&a, &["ship", "-m", "first", "--intent", "start"]);
    write(&a, "g", "2\n");
    ok(&a, &["ship", "-m", "second", "--verify", "test -f g"]);
    let v1 = js(&a, &["release", "v1"]);
    assert_eq!(v1["notes"].as_array().unwrap().len(), 2);
    assert_eq!((v1["notes"][1]["intent"].clone(), v1["verified"].clone()), (json!("start"), json!("test -f g")));
    write(&a, "h", "3\n");
    ok(&a, &["ship", "-m", "third"]);
    let v2 = js(&a, &["release", "v2"]);
    assert_eq!((v2["since"].clone(), v2["notes"].as_array().unwrap().len()), (json!("v1"), 1), "notes start at the previous release");
    // never moved, never reused, only landed work
    assert!(fails(&a, &["release", "v2"], 1).contains("releases never move"));
    write(&a, "i", "4\n");
    ok(&a, &["commit", "-m", "not landed"]);
    assert!(fails(&a, &["release", "v3", "@~1"], 1).contains("not on main"));
    assert!(fails(&r.0, &["workspace", "add", "old", "old", "--trunk", "release.v1"], 1).contains("never moves"));
    // a release is a revision like any other
    assert_eq!(ok(&a, &["diff", "v1", "v2", "--names"]), "A\th\n");
    let listed = js(&a, &["releases"]);
    assert_eq!((listed[0]["name"].clone(), listed[1]["name"].clone()), (json!("v2"), json!("v1")));
}
