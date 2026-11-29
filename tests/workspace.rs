//! Workspaces: conflicts, undo, and many agents landing on main at once.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fil-ws-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn raw(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fil")).current_dir(dir).args(args).output().unwrap()
}

fn fil(dir: &Path, args: &[&str]) -> Value {
    let args: Vec<&str> = ["--json"].iter().chain(args).copied().collect();
    let o = raw(dir, &args);
    assert!(o.status.success(), "fil {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

fn cat(dir: &Path, rev: &str, path: &str) -> String {
    String::from_utf8(raw(dir, &["cat", rev, path]).stdout).unwrap()
}

/// A repo whose main holds `name` with `content`.
fn seeded(test: &str, name: &str, content: &str) -> PathBuf {
    let r = tmpdir(test);
    fil(&r, &["init"]);
    fil(&r, &["workspace", "add", "seed", "seed"]);
    fs::write(r.join("seed").join(name), content).unwrap();
    fil(&r.join("seed"), &["commit", "-m", "seed"]);
    fil(&r.join("seed"), &["land"]);
    r
}

#[test]
fn conflict_is_data_not_a_stuck_state() {
    let r = seeded("conflict", "f.txt", "a\nb\nc\n");
    fil(&r, &["workspace", "add", "alice", "A"]);
    fil(&r, &["workspace", "add", "bob", "B"]);
    let (a, b) = (r.join("A"), r.join("B"));

    fs::write(a.join("f.txt"), "a\nALICE\nc\n").unwrap();
    fil(&a, &["commit", "-m", "alice"]);
    fil(&a, &["land"]);

    fs::write(b.join("f.txt"), "a\nBOB\nc\n").unwrap();
    fs::write(b.join("g.txt"), "g\n").unwrap();
    fil(&b, &["commit", "-m", "bob"]);
    let o = raw(&b, &["--json", "land"]);
    assert_eq!(o.status.code(), Some(2), "conflict exit code");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["workspaces"][0]["conflicts"], serde_json::json!(["f.txt"]));
    assert_eq!(fs::read_to_string(b.join("f.txt")).unwrap(), "a\n<<<<<<< yours\nBOB\n||||||| base (before both changes)\nb\n=======\nALICE\n>>>>>>> trunk\nc\n");
    assert_eq!(cat(&r, "main", "f.txt"), "a\nALICE\nc\n", "main untouched");

    // Can't land or commit until resolved; editing the file resolves it.
    assert_eq!(raw(&b, &["land"]).status.code(), Some(2), "still a conflict to resolve");
    fs::write(b.join("f.txt"), "a\nBOTH\nc\n").unwrap();
    assert!(fil(&b, &["status"]).get("conflicts").is_none(), "no conflicts left");
    fil(&b, &["commit", "-m", "bob merged"]);
    fil(&b, &["land"]);
    assert_eq!(cat(&r, "main", "f.txt"), "a\nBOTH\nc\n");
    assert_eq!(cat(&r, "main", "g.txt"), "g\n");

    // Alice gets Bob's work by landing with nothing to land.
    fil(&a, &["land"]);
    assert_eq!(fs::read_to_string(a.join("g.txt")).unwrap(), "g\n");
}

#[test]
fn undo_restores_files_and_refs() {
    let r = seeded("undo", "f.txt", "v1\n");
    fil(&r, &["workspace", "add", "w", "w"]);
    let w = r.join("w");

    fs::write(w.join("f.txt"), "oops\n").unwrap();
    fs::remove_file(w.join("f.txt")).unwrap();
    fs::write(w.join("new.txt"), "x\n").unwrap();
    fil(&w, &["undo"]); // snapshots the edit, then undoes it
    assert_eq!(fs::read_to_string(w.join("f.txt")).unwrap(), "v1\n");
    assert!(!w.join("new.txt").exists());
    fil(&w, &["undo"]); // redo
    assert!(!w.join("f.txt").exists());
    assert!(w.join("new.txt").exists());

    fil(&w, &["commit", "-m", "replace"]);
    let before = fil(&r, &["refs"])["main"].clone();
    fil(&w, &["land"]);
    fil(&w, &["undo"]);
    assert_eq!(fil(&r, &["refs"])["main"], before, "main reverted");
}

#[test]
fn fifty_agents_land_concurrently_without_losing_work() {
    const AGENTS: usize = 50;
    const ROUNDS: usize = 4;
    // Each agent edits its own lines of a shared file (with untouched lines between,
    // so edits never touch) plus its own new files.
    let lines: Vec<String> = (0..AGENTS * ROUNDS * 2).map(|i| format!("line {i}\n")).collect();
    let r = seeded("fifty", "shared.txt", &lines.concat());

    let threads: Vec<_> = (0..AGENTS)
        .map(|i| {
            let r = r.clone();
            std::thread::spawn(move || {
                let name = format!("a{i}");
                fil(&r, &["workspace", "add", &name, &name]);
                let w = r.join(&name);
                let mut retries = 0;
                for k in 0..ROUNDS {
                    let line = 2 * (i * ROUNDS + k);
                    let text = fs::read_to_string(w.join("shared.txt")).unwrap();
                    let mut ls: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
                    ls[line] = format!("agent {i} round {k}\n");
                    fs::write(w.join("shared.txt"), ls.concat()).unwrap();
                    fs::create_dir_all(w.join(&name)).unwrap();
                    fs::write(w.join(&name).join(format!("f{k}.txt")), format!("{i}/{k}\n")).unwrap();
                    fil(&w, &["commit", "-m", &format!("agent {i} round {k}")]);
                    let landed = fil(&w, &["land"]);
                    assert!(landed["workspaces"][0].get("conflicts").is_none(), "unexpected conflict: {landed}");
                    retries += landed["retries"].as_u64().unwrap();
                }
                retries
            })
        })
        .collect();
    // Meanwhile, objects keep moving from loose files into packs.
    let mut repacks = 0;
    while threads.iter().any(|t| !t.is_finished()) {
        fil(&r, &["repack", if repacks % 3 == 2 { "--all" } else { "--json" }]);
        repacks += 1;
    }
    let retries: u64 = threads.into_iter().map(|t| t.join().unwrap()).sum();
    println!("total CAS retries: {retries}, repacks meanwhile: {repacks}");

    let log = fil(&r, &["log", "-n", "0"])["changesets"].clone();
    assert_eq!(log.as_array().unwrap().len(), 1 + AGENTS * ROUNDS, "every commit is in main");
    let shared = cat(&r, "main", "shared.txt");
    for i in 0..AGENTS {
        for k in 0..ROUNDS {
            assert_eq!(shared.lines().nth(2 * (i * ROUNDS + k)).unwrap(), format!("agent {i} round {k}"));
            assert_eq!(cat(&r, "main", &format!("a{i}/f{k}.txt")), format!("{i}/{k}\n"));
        }
    }
    assert_eq!(shared.lines().count(), AGENTS * ROUNDS * 2);
}

#[test]
fn sparse_workspace_materializes_on_demand() {
    let r = tmpdir("sparse");
    seed_files(&r, &[("a/x.txt", "x\n"), ("b/y.txt", "y\n"), ("top.txt", "t\n")]);
    fil(&r, &["workspace", "add", "w", "w", "--sparse", "a"]);
    let w = r.join("w");
    assert!(w.join("a/x.txt").exists());
    assert!(!w.join("b").exists() && !w.join("top.txt").exists(), "outside the view stays in the store");
    assert_eq!(cat(&w, "@", "b/y.txt"), "y\n", "still readable without materializing");

    fs::write(w.join("a/x.txt"), "x2\n").unwrap();
    fs::create_dir_all(w.join("c")).unwrap();
    fs::write(w.join("c/new.txt"), "n\n").unwrap(); // outside the view: joins it
    fil(&w, &["commit", "-m", "edit"]);
    fil(&w, &["land"]);
    assert_eq!(cat(&r, "main", "a/x.txt"), "x2\n");
    assert_eq!(cat(&r, "main", "b/y.txt"), "y\n", "absent from disk is not deleted");
    assert_eq!(cat(&r, "main", "c/new.txt"), "n\n");
    assert_eq!(fil(&w, &["status"])["sparse"], serde_json::json!(["a", "c/new.txt"]));

    assert_eq!(fil(&w, &["expand", "b"])["materialized"], 1);
    assert_eq!(fs::read_to_string(w.join("b/y.txt")).unwrap(), "y\n");
}

#[test]
fn landing_on_two_trunks_is_all_or_nothing() {
    let r = tmpdir("trunks");
    fil(&r, &["init"]);
    for (trunk, file) in [("api", "api.rs"), ("web", "web.js")] {
        let seed = format!("seed-{trunk}");
        fil(&r, &["workspace", "add", &seed, &seed, "--trunk", trunk]);
        fs::write(r.join(&seed).join(file), "v1\n").unwrap();
        fil(&r.join(&seed), &["commit", "-m", "seed"]);
        fil(&r.join(&seed), &["land"]);
    }
    fil(&r, &["workspace", "add", "a", "A", "--trunk", "api"]);
    fil(&r, &["workspace", "add", "w", "W", "--trunk", "web"]);
    let (a, w) = (r.join("A"), r.join("W"));

    // One change spanning both: both trunks move together.
    fs::write(a.join("api.rs"), "v2\n").unwrap();
    fs::write(w.join("web.js"), "v2\n").unwrap();
    fil(&a, &["commit", "-m", "api v2"]);
    fil(&w, &["commit", "-m", "web v2"]);
    let l = fil(&a, &["land", "--with", "w"]);
    assert_eq!(l["workspaces"].as_array().unwrap().len(), 2);
    assert_eq!((cat(&r, "api", "api.rs"), cat(&r, "web", "web.js")), ("v2\n".into(), "v2\n".into()));

    // Someone else changes web.js in a conflicting way: api must not move either.
    fil(&r, &["workspace", "add", "x", "X", "--trunk", "web"]);
    fs::write(r.join("X/web.js"), "other\n").unwrap();
    fil(&r.join("X"), &["commit", "-m", "x"]);
    fil(&r.join("X"), &["land"]);
    fs::write(a.join("api.rs"), "v3\n").unwrap();
    fs::write(w.join("web.js"), "v3\n").unwrap();
    fil(&a, &["commit", "-m", "api v3"]);
    fil(&w, &["commit", "-m", "web v3"]);
    let o = raw(&a, &["--json", "land", "--with", "w"]);
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(cat(&r, "api", "api.rs"), "v2\n", "api untouched because web conflicted");
    assert_eq!(cat(&r, "web", "web.js"), "other\n");
    assert!(fs::read_to_string(w.join("web.js")).unwrap().contains("<<<<<<< yours"));
    assert_eq!(fs::read_to_string(a.join("api.rs")).unwrap(), "v3\n", "a's own work is kept");
}

#[test]
fn review_ranks_sensitive_changes_first() {
    let r = tmpdir("review");
    seed_files(&r, &[(".filreview", "secrets\n"), ("secrets/key.txt", "k\n"), ("README", "r\n"), ("old.txt", "o\n")]);
    fil(&r, &["workspace", "add", "w", "w"]);
    let w = r.join("w");
    fs::write(w.join("README"), "r2\n").unwrap();
    fil(&w, &["commit", "-m", "docs"]);
    fs::write(w.join("secrets/key.txt"), "k2\n").unwrap();
    fs::remove_file(w.join("old.txt")).unwrap();
    fil(&w, &["commit", "-m", "rotate key"]);
    fil(&w, &["land"]);
    let v = fil(&r, &["review", "--since", "all"]);
    let cs = v["changesets"].as_array().unwrap();
    assert_eq!(cs[0]["title"], "rotate key");
    assert_eq!(cs[0]["risk"], "high");
    assert_eq!(cs[0]["reasons"], serde_json::json!(["touches sensitive path secrets/", "deletes 1 file(s)"]));
    assert_eq!(cs.iter().find(|c| c["title"] == "docs").unwrap()["risk"], "low");
}

/// A repo whose main holds `files`.
fn seed_files(r: &Path, files: &[(&str, &str)]) {
    fil(r, &["init"]);
    fil(r, &["workspace", "add", "seed", "seed"]);
    for (p, c) in files {
        let f = r.join("seed").join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, c).unwrap();
    }
    fil(&r.join("seed"), &["commit", "-m", "seed"]);
    fil(&r.join("seed"), &["land"]);
}

#[test]
fn verified_land_catches_changes_that_only_break_together() {
    let r = tmpdir("verify");
    // The "test suite": x and y must not both be 2.
    seed_files(&r, &[("x.txt", "1\n"), ("y.txt", "1\n"), (".filignore", "cache\n")]);
    let check = r#"[ "$(cat x.txt)$(cat y.txt)" != "22" ] && mkdir -p cache && touch cache/warm"#;
    fil(&r, &["workspace", "add", "alice", "A"]);
    fil(&r, &["workspace", "add", "bob", "B"]);
    let (a, b) = (r.join("A"), r.join("B"));

    fs::write(a.join("x.txt"), "2\n").unwrap();
    fil(&a, &["commit", "-m", "x=2"]);
    let l = fil(&a, &["land", "--verify", check]);
    let v = &l["workspaces"][0]["verify"];
    assert_eq!(v["ok"], true);
    let head = l["workspaces"][0]["head"].as_str().unwrap().to_string();
    let prov = fil(&r, &["show", "--names", &head])["provenance"].clone();
    assert_eq!(prov["verify.cmd"], check, "attested in the provenance");
    assert_eq!(prov["verify.tree"].as_str().unwrap().len(), 12);

    // Bob's change is fine alone (x=1, y=2) and merges without a text conflict,
    // but the merged tree (x=2, y=2) fails: main must not move.
    fs::write(b.join("y.txt"), "2\n").unwrap();
    fil(&b, &["commit", "-m", "y=2"]);
    let o = raw(&b, &["--json", "land", "--verify", check]);
    assert_eq!(o.status.code(), Some(3), "verification failure exit code");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["workspaces"][0]["verify"]["ok"], false);
    assert_eq!(fil(&r, &["refs"])["main"].as_str().unwrap(), &head[..12], "main untouched");
    assert_eq!(cat(&r, "main", "y.txt"), "1\n");

    // The verify directory keeps ignored files (warm caches) between runs.
    assert!(r.join(".fil/verify/alice/cache/warm").exists());

    // Timeout: the command is killed and nothing moves.
    let o = raw(&b, &["--json", "land", "--verify", "sleep 5", "--verify-timeout", "1s"]);
    assert_eq!(o.status.code(), Some(3));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["workspaces"][0]["verify"]["timed_out"], true);
}

#[test]
fn claims_prevent_duplicate_work_and_expire() {
    let r = tmpdir("claims");
    seed_files(&r, &[("src/auth/login.rs", "a\n"), ("src/ui.rs", "u\n")]);
    fil(&r, &["workspace", "add", "alice", "A"]);
    fil(&r, &["workspace", "add", "bob", "B"]);
    let (a, b) = (r.join("A"), r.join("B"));

    fil(&a, &["claim", "src/auth/**", "--ttl", "30m", "--intent", "rewrite login"]);
    // Overlapping claims are refused, with exit code 4 and who holds it.
    let o = raw(&b, &["claim", "src/auth/login.rs"]);
    assert_eq!(o.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&o.stderr).contains("claimed by alice"));
    fil(&b, &["claim", "src/ui.rs", "--ttl", "2s"]); // elsewhere is fine

    let claims = fil(&r, &["claims"]);
    assert_eq!(claims.as_array().unwrap().len(), 2);
    assert_eq!(claims[0]["workspace"], "alice");
    assert_eq!(claims[0]["intent"], "rewrite login");

    // Landing on someone else's claim is refused too.
    fs::write(b.join("src/auth/login.rs"), "b\n").unwrap();
    fil(&b, &["commit", "-m", "touch login"]);
    let o = raw(&b, &["land"]);
    assert_eq!(o.status.code(), Some(4));
    assert_eq!(cat(&r, "main", "src/auth/login.rs"), "a\n");

    // Once alice releases it, bob can land.
    assert_eq!(fil(&a, &["unclaim"])["released"], 1);
    fil(&b, &["land"]);
    assert_eq!(cat(&r, "main", "src/auth/login.rs"), "b\n");
    // Landing released bob's own claims.
    assert!(fil(&r, &["claims"]).as_array().is_none_or(|c| c.is_empty()));

    // Claims expire by themselves.
    fil(&b, &["claim", "src/ui.rs", "--ttl", "2s"]);
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert!(fil(&r, &["claims"]).as_array().is_none_or(|c| c.is_empty()));
    fil(&a, &["claim", "src/ui.rs"]);
}

#[test]
fn removing_a_workspace_never_drops_work_silently() {
    let r = seeded("remove", "f.txt", "v1\n");
    fil(&r, &["workspace", "add", "w", "w"]);
    let (seed, w) = (r.join("seed"), r.join("w"));
    let refused = |from: &Path, args: &[&str], why: &str| {
        let o = raw(from, &[&["workspace", "remove"], args].concat());
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success() && err.contains(why), "{args:?}: {err}");
    };

    refused(&r, &["seed", "--force"], "main workspace");
    refused(&w, &["w", "--force"], "from inside");
    refused(&r, &["nope"], "no workspace");

    fs::write(w.join("g.txt"), "g\n").unwrap();
    refused(&seed, &["w"], "uncommitted");
    fil(&w, &["commit", "-m", "g"]);
    refused(&seed, &["w"], "not landed");
    fil(&w, &["land"]);
    fil(&w, &["claim", "g.txt"]);
    let v = fil(&seed, &["workspace", "remove", "w"]);
    assert_eq!((&v["deleted"], &v["claims_released"]), (&json!(true), &json!(1)));
    assert!(!w.exists());
    assert_eq!(fil(&r, &["workspace", "list"]).as_array().unwrap().len(), 1);

    // The name and folder are free again; --force drops work, which stays readable in the store.
    fil(&r, &["workspace", "add", "w", "w"]);
    fs::write(w.join("lost.txt"), "kept\n").unwrap();
    let v = fil(&r, &["workspace", "remove", "w", "--force"]);
    assert!(!w.exists());
    assert_eq!(cat(&r, v["wc"].as_str().unwrap(), "lost.txt"), "kept\n");

    // A workspace inside another one's folder protects it.
    fil(&r, &["workspace", "add", "outer", "outer"]);
    fil(&r, &["workspace", "add", "inner", "outer/inner"]);
    refused(&r, &["outer", "--force"], "holds workspace inner");

    // A folder that has become something else is never deleted.
    fil(&r, &["workspace", "add", "w", "w"]);
    fs::remove_dir_all(&w).unwrap();
    fs::create_dir(&w).unwrap();
    fs::write(w.join("mine.txt"), "mine\n").unwrap();
    refused(&r, &["w"], "can't be checked");
    fil(&r, &["workspace", "remove", "w", "--force"]);
    assert!(w.join("mine.txt").exists());
}

#[test]
fn secrets_never_enter_the_store() {
    let r = tmpdir("secrets");
    seed_files(&r, &[("config.py", "x = 1\n")]);
    fil(&r, &["workspace", "add", "w", "w"]);
    fil(&r, &["workspace", "add", "other", "O"]);
    let w = r.join("w");
    // Built at run time so this test file doesn't trip the firewall itself.
    let key = format!("{}{}", "AKIA", "Z7Q3K9VX2MB4NR8T");
    let leaked = format!("x = 1\naws = \"{key}\"\n");
    fs::write(w.join("config.py"), &leaked).unwrap();
    fs::write(w.join(".env"), "TOKEN=abc\n").unwrap();
    fs::write(w.join("ok.txt"), "fine\n").unwrap();

    let status = String::from_utf8(raw(&w, &["status"]).stdout).unwrap();
    assert!(status.contains("A\tok.txt"), "{status}");
    assert!(status.contains("X\tconfig.py\tsecret: aws-access-key line 2"), "{status}");
    assert!(status.contains("X\t.env\tsecret: env-file"), "{status}");
    // The secret is in no object: neither the file content nor anything that contains it.
    let h = blake3::hash(leaked.as_bytes()).to_hex().to_string();
    assert!(!r.join(".fil/objects").join(&h[..2]).join(&h[2..]).exists());
    let names = String::from_utf8(raw(&w, &["show", "--names", "@"]).stdout).unwrap();
    assert!(names.contains("A\tok.txt") && !names.contains("config.py") && !names.contains(".env"), "{names}");

    let o = raw(&w, &["commit", "-m", "oops"]);
    assert_eq!(o.status.code(), Some(5), "secrets exit code");
    assert!(String::from_utf8_lossy(&o.stderr).contains("config.py:2 (aws-access-key)"));

    // Someone else changes config.py meanwhile: landing must not overwrite the quarantined local edit.
    fs::write(r.join("O/config.py"), "x = 2\n").unwrap();
    fil(&r.join("O"), &["commit", "-m", "x=2"]);
    fil(&r.join("O"), &["land"]);
    fil(&w, &["land"]);
    assert_eq!(fs::read_to_string(w.join("config.py")).unwrap(), leaked, "quarantined file untouched");

    // Fix it: read the key from the environment, ignore .env. Now everything goes through.
    fs::write(w.join("config.py"), "x = 2\naws = os.environ[\"AWS_KEY\"]\n").unwrap();
    fs::write(w.join(".filignore"), ".env\n").unwrap();
    assert!(fil(&w, &["status"]).get("blocked").is_none());
    fil(&w, &["commit", "-m", "read the key from the environment"]);
    fil(&w, &["land"]);
    assert!(cat(&r, "main", "config.py").contains("os.environ"));

    // A false positive is allowed through .filsecrets, and review flags that.
    fs::create_dir_all(w.join("tests/fixtures")).unwrap();
    fs::write(w.join("tests/fixtures/fake_keys.txt"), format!("{key}\n")).unwrap();
    assert_eq!(fil(&w, &["status"])["blocked"][0]["path"], "tests/fixtures/fake_keys.txt");
    fs::write(w.join(".filsecrets"), "tests/fixtures\n").unwrap();
    fil(&w, &["commit", "-m", "test fixtures"]);
    fil(&w, &["land"]);
    let review = fil(&r, &["review", "--since", "all"]);
    let top = &review["changesets"][0];
    assert_eq!(top["title"], "test fixtures");
    assert!(top["reasons"].as_array().unwrap().iter().any(|x| x.as_str().unwrap().contains(".filsecrets")));
}

#[test]
fn why_traces_a_line_back_to_its_intent_and_transcript() {
    let r = tmpdir("why");
    seed_files(&r, &[("f.txt", "one\ntwo\n")]);
    fil(&r, &["workspace", "add", "alice", "A"]);
    fil(&r, &["workspace", "add", "bob", "B"]);
    let (a, b) = (r.join("A"), r.join("B"));

    fs::write(a.join("f.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(r.join("session.jsonl"), "{\"tool\":\"edit\",\"file\":\"f.txt\",\"why\":\"count to three\"}\n{\"tool\":\"ls\"}\n").unwrap();
    let trace = r.join("session.jsonl");
    fil(&a, &["commit", "-m", "Add three", "--intent", "Count to three", "--trace", trace.to_str().unwrap(), "--meta", "model=test-model"]);
    fil(&a, &["land"]);

    // Bob inserts a line at the top; his intent comes from his claim.
    fil(&b, &["land"]);
    fil(&b, &["claim", "f.txt", "--intent", "Add a header"]);
    fs::write(b.join("f.txt"), "# numbers\none\ntwo\nthree\n").unwrap();
    fil(&b, &["commit", "-m", "Header"]);
    fil(&b, &["land"]);

    // "three" moved from line 3 to line 4, and is still alice's.
    let w = fil(&r, &["why", "f.txt", "4"]);
    assert_eq!((w["title"].clone(), w["intent"].clone(), w["line"].clone()), (json!("Add three"), json!("Count to three"), json!(3)));
    assert_eq!(w["provenance"]["model"], "test-model");
    assert_eq!(w["excerpt"], json!(["{\"tool\":\"edit\",\"file\":\"f.txt\",\"why\":\"count to three\"}"]));
    let header = fil(&r, &["why", "f.txt", "1"]);
    assert_eq!((header["title"].clone(), header["intent"].clone()), (json!("Header"), json!("Add a header")));
    assert_eq!(fil(&r, &["why", "f.txt"])["title"], "Header", "no line: the file's last change");
    assert_eq!(fil(&r, &["why", "f.txt", "2"])["title"], "seed");
    let full = String::from_utf8(raw(&r, &["trace", w["id"].as_str().unwrap()]).stdout).unwrap();
    assert!(full.contains("{\"tool\":\"ls\"}"));

    // In a workspace, uncommitted lines are reported as such.
    fs::write(b.join("f.txt"), "# numbers\none\ntwo\nthree\nfour\n").unwrap();
    assert_eq!(fil(&b, &["why", "f.txt", "5"])["committed"], false);

    // Blame: every line at once, as ranges; log --path: only the changesets that touched the file.
    let bl = fil(&b, &["blame", "f.txt"]);
    let ranges: Vec<(u64, u64, &str, bool)> = bl["ranges"].as_array().unwrap().iter()
        .map(|r| (r["start"].as_u64().unwrap(), r["end"].as_u64().unwrap(), r["title"].as_str().unwrap_or(""), r["committed"].as_bool().unwrap())).collect();
    assert_eq!(&ranges[..3], [(1, 1, "Header", true), (2, 3, "seed", true), (4, 4, "Add three", true)]);
    assert_eq!((ranges[3].0, ranges[3].3), (5, false), "the uncommitted line");
    let titles = |v: Value| -> Vec<String> { v["changesets"].as_array().into_iter().flatten().map(|c| c["title"].as_str().unwrap().to_string()).collect() };
    assert_eq!(titles(fil(&r, &["log", "--path", "f.txt"])), ["Header", "Add three", "seed"]);
    assert!(titles(fil(&r, &["log", "--path", "nope"])).is_empty());

    // Provenance can't be faked, and a transcript with a secret is refused.
    fil(&b, &["unclaim"]);
    assert_eq!(raw(&b, &["commit", "-m", "x", "--meta", "verify.cmd=cargo test"]).status.code(), Some(1));
    fs::write(r.join("leak.jsonl"), format!("token {}{}\n", "ghp_", "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z5A")).unwrap();
    let o = raw(&b, &["commit", "-m", "x", "--trace", r.join("leak.jsonl").to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&o.stderr).contains("the trace contains a secret (github-token"));
}
