//! `fil mcp` spoken to over stdio, like an MCP client (Claude Code, Cursor…) would.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fil-mcp-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn fil(dir: &Path, args: &[&str]) {
    let o = Command::new(env!("CARGO_BIN_EXE_fil")).current_dir(dir).args(args).output().unwrap();
    assert!(o.status.success(), "fil {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Client {
    fn start(dir: &Path) -> Client {
        Client::start_with(dir, &["mcp"])
    }

    fn start_with(dir: &Path, args: &[&str]) -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fil"))
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        Client { child, stdin, stdout }
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"));
        assert_eq!(v["id"], id, "replies come in order: {v}");
        v
    }

    /// Calls a tool; returns (text, isError).
    fn call(&mut self, id: u64, tool: &str, args: Value) -> (String, bool) {
        let v = self.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        let r = &v["result"];
        (r["content"][0]["text"].as_str().unwrap().to_string(), r["isError"].as_bool().unwrap())
    }
}

#[test]
fn an_agent_works_through_mcp() {
    let r = tmpdir("flow");
    fil(&r, &["init"]);
    fil(&r, &["workspace", "add", "alice", "A"]);
    fil(&r, &["workspace", "add", "bob", "B"]);
    let mut c = Client::start(&r.join("A"));

    let init = c.request(1, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}));
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "fil");
    assert!(init["result"]["instructions"].as_str().unwrap().contains("never run git"));
    c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})); // no reply expected

    let list = c.request(2, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let land = tools.iter().find(|t| t["name"] == "land").expect("land tool");
    assert!(land["inputSchema"]["properties"]["verify"].is_object());
    assert_eq!(tools.iter().find(|t| t["name"] == "log").unwrap()["annotations"]["readOnlyHint"], true);

    fs::write(r.join("A/hello.txt"), "hello\n").unwrap();
    let (text, err) = c.call(3, "status", json!({}));
    assert_eq!((text.as_str(), err), ("A\thello.txt\n", false));
    let (text, err) = c.call(4, "commit", json!({"message": "Add hello"}));
    assert!(text.starts_with("committed ") && !err, "{text}");
    let (text, err) = c.call(5, "land", json!({"verify": "test -f hello.txt"}));
    assert!(text.contains("landed 1 changeset(s) on main (verified in") && !err, "{text}");
    let (text, _) = c.call(6, "cat", json!({"rev": "main", "path": "hello.txt"}));
    assert_eq!(text, "hello\n");

    // Failures are tool results the agent can read, with the exit code explained.
    let (text, err) = c.call(7, "land", json!({"verify": "false"}));
    assert!(!err, "nothing to land means nothing to verify: {text}");
    fs::write(r.join("A/hello.txt"), "hello again\n").unwrap();
    c.call(8, "commit", json!({"message": "Edit"}));
    let (text, err) = c.call(9, "land", json!({"verify": "echo boom; false"}));
    assert!(err && text.contains("boom") && text.contains("[exit 3: verification failed"), "{text}");

    fil(&r.join("B"), &["claim", "docs"]);
    let (text, err) = c.call(10, "claim", json!({"paths": ["docs/guide.md"], "intent": "write docs"}));
    assert!(err && text.contains("claimed by bob") && text.contains("[exit 4"), "{text}");

    let (text, err) = c.call(11, "status", json!({"oops": true}));
    assert!(err && text.contains("unknown argument"), "{text}");
    let bad = c.request(12, "tools/call", json!({"name": "rm", "arguments": {}}));
    assert_eq!(bad["error"]["code"], -32602);
    assert_eq!(c.request(13, "ping", json!({}))["result"], json!({}));
    let unknown = c.request(14, "resources/list", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);

    drop(c.stdin); // client goes away: the server exits cleanly
    assert!(c.child.wait().unwrap().success());
}

#[test]
fn structured_mode_returns_json_and_exit_codes_for_code() {
    let r = tmpdir("structured");
    fil(&r, &["init"]);
    fil(&r, &["workspace", "add", "seed", "S"]);
    fs::write(r.join("S/f.txt"), "a\n").unwrap();
    fil(&r.join("S"), &["commit", "-m", "seed"]);
    fil(&r.join("S"), &["land"]);
    fil(&r, &["workspace", "add", "alice", "A"]);
    fil(&r, &["workspace", "add", "bob", "B"]);
    fs::write(r.join("B/f.txt"), "bob\n").unwrap();
    fil(&r.join("B"), &["commit", "-m", "bob"]);
    fil(&r.join("B"), &["land"]);

    let mut c = Client::start_with(&r.join("A"), &["mcp", "--structured"]);
    let init = c.request(1, "initialize", json!({"protocolVersion": "2025-06-18"}));
    assert!(init["result"]["instructions"].as_str().unwrap().contains("`exit` field"));
    let result = |c: &mut Client, id, tool: &str, args: Value| {
        let v = c.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        let r = v["result"].clone();
        assert_eq!(serde_json::from_str::<Value>(r["content"][0]["text"].as_str().unwrap()).unwrap(), r["structuredContent"], "text mirrors the JSON");
        (r["structuredContent"].clone(), r["isError"].as_bool().unwrap())
    };

    fs::write(r.join("A/f.txt"), "alice\n").unwrap();
    let (v, err) = result(&mut c, 2, "status", json!({}));
    assert_eq!((v["changes"][0]["path"].clone(), v["exit"].clone(), err), (json!("f.txt"), json!(0), false));
    let (v, _) = result(&mut c, 3, "commit", json!({"message": "alice"}));
    assert_eq!(v["committed"].as_str().unwrap().len(), 12);

    // A conflict is an outcome to test for, not an exception.
    let (v, err) = result(&mut c, 4, "land", json!({}));
    assert_eq!((v["exit"].clone(), err), (json!(2), false));
    assert_eq!(v["workspaces"][0]["conflicts"], json!(["f.txt"]));

    let (v, err) = result(&mut c, 5, "cat", json!({"rev": "main", "path": "f.txt"}));
    assert_eq!((v["text"].clone(), err), (json!("bob\n"), false));
    let (v, _) = result(&mut c, 6, "claims", json!({}));
    assert!(v.get("items").is_none() || v["items"].is_array());

    // A real error is a tool error, with the reason.
    let (v, err) = result(&mut c, 7, "show", json!({"rev": "zzzz"}));
    assert_eq!((v["exit"].clone(), err), (json!(1), true));
    assert!(v["error"].as_str().unwrap().contains("unknown revision"));

    fil(&r.join("B"), &["claim", "docs"]);
    let (v, err) = result(&mut c, 8, "claim", json!({"paths": ["docs"]}));
    assert_eq!((v["exit"].clone(), err), (json!(4), false));
    assert!(v["error"].as_str().unwrap().contains("claimed by bob"));
}

/// Minimal JSON Schema check: type, enum, properties, required, additionalProperties, items.
fn check(schema: &Value, v: &Value, at: &str) {
    if let Some(t) = schema["type"].as_str() {
        let ok = match t {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "integer" => v.is_i64() || v.is_u64(),
            "boolean" => v.is_boolean(),
            _ => true,
        };
        assert!(ok, "{at}: expected {t}, got {v}");
    }
    if let Some(e) = schema["enum"].as_array() {
        assert!(e.contains(v), "{at}: {v} not in {e:?}");
    }
    if let Some(o) = v.as_object() {
        let props = schema["properties"].as_object();
        for (k, x) in o {
            match props.and_then(|p| p.get(k)) {
                Some(s) => check(s, x, &format!("{at}.{k}")),
                None => match &schema["additionalProperties"] {
                    Value::Bool(false) => panic!("{at}: field {k:?} is not in the schema"),
                    s if s.is_object() => check(s, x, &format!("{at}.{k}")),
                    _ => {}
                },
            }
        }
        for r in schema["required"].as_array().into_iter().flatten() {
            assert!(o.contains_key(r.as_str().unwrap()), "{at}: missing required {r}");
        }
    }
    if let (Some(items), Some(a)) = (schema.get("items"), v.as_array()) {
        for (i, x) in a.iter().enumerate() {
            check(items, x, &format!("{at}[{i}]"));
        }
    }
}

#[test]
fn every_structured_result_matches_its_output_schema() {
    let r = tmpdir("schemas");
    fil(&r, &["init"]);
    fil(&r, &["workspace", "add", "seed", "S"]);
    for (p, c) in [("src/a.rs", "a\n"), ("docs/x.md", "x\n"), ("src/data.json", "{\"looks\": \"like json\"}\n")] {
        fs::create_dir_all(r.join("S").join(p).parent().unwrap()).unwrap();
        fs::write(r.join("S").join(p), c).unwrap();
    }
    fil(&r.join("S"), &["commit", "-m", "seed"]);
    fil(&r.join("S"), &["land"]);
    fil(&r, &["workspace", "add", "alice", "A", "--sparse", "src"]);
    fil(&r, &["workspace", "add", "bob", "B"]);

    let mut c = Client::start_with(&r.join("A"), &["mcp", "--structured"]);
    c.request(1, "initialize", json!({"protocolVersion": "2025-06-18"}));
    let list = c.request(2, "tools/list", json!({}));
    let schemas: std::collections::HashMap<String, Value> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap().to_string(), t["outputSchema"].clone()))
        .collect();
    assert_eq!(schemas.len(), 20);
    let mut id = 10;
    let mut call = |c: &mut Client, tool: &str, args: Value| -> Value {
        id += 1;
        let v = c.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        let out = v["result"]["structuredContent"].clone();
        check(&schemas[tool], &out, tool);
        out
    };

    fs::write(r.join("A/src/a.rs"), "a2\n").unwrap();
    call(&mut c, "status", json!({}));
    call(&mut c, "commit", json!({"message": "a2"}));
    assert_eq!(call(&mut c, "land", json!({"verify": "test -f src/a.rs"}))["workspaces"][0]["verify"]["ok"], true);
    fs::write(r.join("A/src/a.rs"), "shipped\n").unwrap();
    let shipped = call(&mut c, "ship", json!({"message": "shipped", "verify": "true"}));
    assert!(shipped["committed"].is_string() && shipped["workspaces"][0]["landed"].as_array().unwrap().len() == 1, "{shipped}");
    call(&mut c, "log", json!({"n": 3}));
    call(&mut c, "show", json!({"rev": "main"}));
    call(&mut c, "diff", json!({"from": "main~1", "to": "main"}));
    let cat = call(&mut c, "cat", json!({"rev": "main", "path": "src/data.json"}));
    assert_eq!(cat["text"], "{\"looks\": \"like json\"}\n", "a JSON file stays raw text");
    call(&mut c, "ls", json!({"rev": "main"}));
    call(&mut c, "claim", json!({"paths": ["src"], "intent": "x"}));
    call(&mut c, "claims", json!({}));
    call(&mut c, "unclaim", json!({}));
    assert_eq!(call(&mut c, "expand", json!({"paths": ["docs"]}))["materialized"], 1);
    call(&mut c, "oplog", json!({"n": 5}));
    call(&mut c, "review", json!({"since": "all"}));
    fs::write(r.join("A/src/a.rs"), "a3\n").unwrap();
    fs::write(r.join("t.jsonl"), "edited src/a.rs\n").unwrap();
    call(&mut c, "commit", json!({"message": "a3", "intent": "show why", "trace": r.join("t.jsonl").to_str().unwrap(), "meta": ["model=m"]}));
    call(&mut c, "land", json!({}));
    let w = call(&mut c, "why", json!({"path": "src/a.rs", "line": 1, "rev": "main"}));
    assert_eq!((w["intent"].clone(), w["excerpt"][0].clone()), (json!("show why"), json!("edited src/a.rs")));
    assert_eq!(call(&mut c, "trace", json!({"rev": "main"}))["text"], "edited src/a.rs\n");
    assert_eq!(call(&mut c, "blame", json!({"path": "src/a.rs", "rev": "main"}))["ranges"][0]["intent"], "show why");
    assert_eq!(call(&mut c, "log", json!({"path": "src/a.rs", "n": 1}))["changesets"][0]["title"], "a3");
    call(&mut c, "review", json!({"since": "all"}));

    // Conflict, resolution, failed verification, undo and a plain error.
    fil(&r.join("B"), &["land"]); // bob catches up with alice first
    fs::write(r.join("B/src/a.rs"), "bob\n").unwrap();
    fil(&r.join("B"), &["commit", "-m", "bob"]);
    fil(&r.join("B"), &["land"]);
    fs::write(r.join("A/src/a.rs"), "alice\n").unwrap();
    call(&mut c, "commit", json!({"message": "alice"}));
    assert_eq!(call(&mut c, "land", json!({}))["exit"], 2);
    call(&mut c, "resolve", json!({"paths": ["src/a.rs"]}));
    call(&mut c, "commit", json!({"message": "merged"}));
    let failed = call(&mut c, "land", json!({"verify": "exit 7"}));
    assert_eq!((failed["exit"].clone(), failed["workspaces"][0]["verify"]["exit"].clone()), (json!(3), json!(7)));
    call(&mut c, "undo", json!({}));
    assert_eq!(call(&mut c, "show", json!({"rev": "nope"}))["exit"], 1);
}
