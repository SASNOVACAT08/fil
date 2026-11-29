//! `fil mcp`: a Model Context Protocol server on stdio (JSON-RPC 2.0, one message per line).
//!
//! Each tool is a fil command: the call is turned into command-line arguments and runs
//! through the same code as the CLI, in this process, so agents get exactly the CLI's
//! behavior and its compact text output. Nothing but protocol messages goes to stdout.

use crate::cli::{Cli, run};
use clap::Parser;
use serde_json::{Map, Value, json};
use std::io::{BufRead, Write};

/// Versions we speak; we answer with the client's if it's one of them, else the newest.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "This repository uses fil, not git: never run git. There is no `add`: \
your files are captured automatically. Loop: `claim` the paths you'll work on, edit files, then `ship` \
(commit and land in one step; pass `verify` with the test command), or `commit` and `land` separately. Give each commit an `intent` (why), and use \
`why` to learn why existing code is the way it is before changing it. Results: land conflict = fix the files marked C in \
`status`, then ship again; verification failed = read the output, fix, retry; claimed = \
work elsewhere. `undo` reverts your last operation. Ids are 12-character prefixes; a line starting \
with … means output was cut (ask for more with n or full). Never write secrets into files: files that \
look like they hold one (marked X in `status`) are not recorded, and `commit` refuses until they're fixed.";

/// Added in `--structured` mode, where results are JSON for code to read.
const STRUCTURED: &str = " Results are JSON objects with an `exit` field: 0 ok, 1 error (`error` says why), \
2 merge conflict, 3 verification failed, 4 claimed by another agent, 5 secrets found. Only exit 1 is reported as a tool error.";

struct Tool {
    name: &'static str,
    description: &'static str,
    /// The fil subcommand.
    command: &'static [&'static str],
    /// Arguments passed as positional values, in order; the others become `--flags`.
    positional: &'static [&'static str],
    read_only: bool,
    properties: fn() -> Value,
    required: &'static [&'static str],
}

fn s(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}
fn list(desc: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": desc})
}
fn flag(desc: &str) -> Value {
    json!({"type": "boolean", "description": desc})
}
fn int(desc: &str) -> Value {
    json!({"type": "integer", "description": desc})
}

const REV: &str = "main, @ (your working copy), an id prefix, optionally ~N";

// Output schemas (structured mode). Empty fields are omitted from results, so only
// `exit` is required; objects are closed so a generated API gets exact types.
fn obj(props: Value) -> Value {
    json!({"type": "object", "properties": props, "additionalProperties": false})
}
fn arr(items: Value) -> Value {
    json!({"type": "array", "items": items})
}
fn ty(t: &str) -> Value {
    json!({"type": t})
}
fn strs() -> Value {
    arr(ty("string"))
}
fn map_of(v: Value) -> Value {
    json!({"type": "object", "additionalProperties": v})
}

fn output_schema(tool: &str) -> Value {
    let entry = || obj(json!({"blob": ty("string"), "kind": {"type": "string", "enum": ["file", "exec", "symlink", "gitlink"]}}));
    let changes = || arr(obj(json!({"path": ty("string"), "status": {"type": "string", "enum": ["A", "M", "D", "T"]}, "old": entry(), "new": entry()})));
    let meta = || json!({"id": ty("string"), "parents": strs(), "author": ty("string"), "time": ty("integer"), "provenance": map_of(ty("string"))});
    let claim = || json!({"path": ty("string"), "intent": ty("string"), "since": ty("integer"), "until": ty("integer")});
    let mut props = match tool {
        "status" => json!({"workspace": ty("string"), "trunk": ty("string"), "wc": ty("string"), "parent": ty("string"), "message": ty("string"),
            "changes": arr(obj(json!({"path": ty("string"), "status": ty("string")}))), "conflicts": strs(), "sparse": strs(),
            "blocked": arr(obj(json!({"path": ty("string"), "rule": ty("string"), "line": ty("integer")}))),
            "ahead": ty("integer"), "behind": ty("integer")}),
        "commit" => json!({"committed": ty("string"), "wc": ty("string")}),
        "land" | "ship" => json!({"committed": ty("string"), "retries": ty("integer"), "workspaces": arr(obj(json!({
            "workspace": ty("string"), "trunk": ty("string"), "landed": strs(), "head": ty("string"), "wc": ty("string"), "conflicts": strs(),
            "verify": obj(json!({"command": ty("string"), "ok": ty("boolean"), "exit": ty("integer"), "timed_out": ty("boolean"),
                                 "ms": ty("integer"), "tree": ty("string"), "output": ty("string")})),
        })))}),
        "claim" => json!({"claimed": arr(obj(claim()))}),
        "unclaim" => json!({"released": ty("integer")}),
        "claims" => {
            let mut c = claim();
            c["workspace"] = ty("string");
            json!({"items": arr(obj(c))})
        }
        "log" => {
            let mut m = meta();
            m["title"] = ty("string");
            json!({"changesets": arr(obj(m)), "more": ty("boolean")})
        }
        "show" => {
            let mut m = meta();
            m["message"] = ty("string");
            m["changes"] = changes();
            m["patch"] = ty("string");
            m["patch_lines_cut"] = ty("integer");
            m
        }
        "diff" => json!({"changes": changes(), "patch": ty("string"), "patch_lines_cut": ty("integer")}),
        "cat" => json!({"text": ty("string")}),
        "why" => {
            let mut m = meta();
            m["title"] = ty("string");
            m["message"] = ty("string");
            m["intent"] = ty("string");
            m["path"] = ty("string");
            m["line"] = ty("integer");
            m["committed"] = ty("boolean");
            m["trace"] = ty("string");
            m["excerpt"] = strs();
            m.as_object_mut().unwrap().remove("parents");
            m
        }
        "blame" => json!({"path": ty("string"), "lines": ty("integer"), "ranges": arr(obj(json!({"start": ty("integer"), "end": ty("integer"),
            "id": ty("string"), "author": ty("string"), "time": ty("integer"), "title": ty("string"), "intent": ty("string"), "committed": ty("boolean")})))}),
        "trace" => json!({"id": ty("string"), "trace": ty("string"), "text": ty("string"), "lines_cut": ty("integer")}),
        "ls" => json!({"items": arr(obj(json!({"path": ty("string"), "kind": ty("string"), "blob": ty("string")})))}),
        "resolve" => json!({"remaining": strs()}),
        "expand" => json!({"materialized": ty("integer")}),
        "undo" => json!({"undone": ty("integer"), "op": ty("string"), "wc": ty("string"), "refs_reverted": strs(), "refs_kept": strs()}),
        "oplog" => json!({"ops": arr(obj(json!({"id": ty("integer"), "time": ty("integer"), "workspace": ty("string"), "op": ty("string"),
            "before": ty("string"), "after": ty("string"), "refs": arr(obj(json!({"name": ty("string"), "from": ty("string"), "to": ty("string")})))}))),
            "more": ty("boolean")}),
        "review" => json!({"trunk": ty("string"), "since": ty("integer"), "by_author": map_of(ty("integer")), "changesets": arr(obj(json!({
            "id": ty("string"), "author": ty("string"), "workspace": ty("string"), "time": ty("integer"), "title": ty("string"),
            "intent": ty("string"), "files": ty("integer"), "added": ty("integer"), "removed": ty("integer"), "score": ty("integer"),
            "risk": {"type": "string", "enum": ["high", "medium", "low"]}, "reasons": strs()})))}),
        _ => json!({}),
    };
    props["exit"] = json!({"type": "integer", "description": "0 ok, 1 error, 2 merge conflict, 3 verification failed, 4 claimed by another agent, 5 secrets found"});
    props["error"] = ty("string");
    json!({"type": "object", "properties": props, "required": ["exit"], "additionalProperties": false})
}

fn tools() -> Vec<Tool> {
    vec![
        Tool { name: "status", description: "Your working copy: changed files (A/M/D), conflicts (C), and how far you are ahead of / behind the trunk.", command: &["status"], positional: &[], read_only: false, properties: || json!({}), required: &[] },
        Tool { name: "commit", description: "Record your current changes as a changeset.", command: &["commit"], positional: &[], read_only: false,
            properties: || json!({"message": s("What you did"), "intent": s("Why (default: the intents of your claims)"),
                                  "trace": s("Path of a file to keep with the changeset, e.g. your session transcript"),
                                  "meta": list("Extra provenance as key=value, e.g. model=…")}), required: &["message"] },
        Tool { name: "why", description: "Which changeset wrote a file or line, its intent, and the transcript lines about it.", command: &["why"], positional: &["path", "line"], read_only: true,
            properties: || json!({"path": s("File path"), "line": int("Line number (omit for the file's last change)"), "rev": s(REV)}), required: &["path"] },
        Tool { name: "blame", description: "Which changeset wrote each line of a file, as ranges of lines (then `why` for one line's intent and transcript).", command: &["blame"], positional: &["path"], read_only: true,
            properties: || json!({"path": s("File path"), "rev": s(REV)}), required: &["path"] },
        Tool { name: "trace", description: "The transcript kept with a changeset.", command: &["trace"], positional: &["rev"], read_only: true,
            properties: || json!({"rev": s(REV), "full": flag("Don't cut long transcripts")}), required: &["rev"] },
        Tool { name: "land", description: "Rebase your commits onto the trunk and move it. Also brings in others' work.", command: &["land"], positional: &[], read_only: false,
            properties: || json!({"verify": s("Shell command that must pass on the merged code first, e.g. cargo test"),
                                  "verify_timeout": s("e.g. 10m"), "with": list("Other workspaces (other trunks) to land atomically with this one"),
                                  "force_claims": flag("Land even on paths another agent claimed")}), required: &[] },
        Tool { name: "ship", description: "Commit your changes (if any) and land them, in one step: the usual way to put work on the trunk.", command: &["ship"], positional: &[], read_only: false,
            properties: || json!({"message": s("What you did"), "intent": s("Why (default: the intents of your claims)"),
                                  "trace": s("Path of a file to keep with the changeset, e.g. your session transcript"),
                                  "meta": list("Extra provenance as key=value, e.g. model=…"),
                                  "verify": s("Shell command that must pass on the merged code first, e.g. cargo test"),
                                  "verify_timeout": s("e.g. 10m"), "force_claims": flag("Land even on paths another agent claimed")}), required: &["message"] },
        Tool { name: "claim", description: "Claim paths before working on them so other agents don't duplicate your work.", command: &["claim"], positional: &["paths"], read_only: false,
            properties: || json!({"paths": list("Files or directories"), "ttl": s("How long, e.g. 30m"), "intent": s("What you'll do there")}), required: &["paths"] },
        Tool { name: "unclaim", description: "Release your claims (all of them if no paths).", command: &["unclaim"], positional: &["paths"], read_only: false,
            properties: || json!({"paths": list("Claims to release")}), required: &[] },
        Tool { name: "claims", description: "Active claims of every agent.", command: &["claims"], positional: &[], read_only: true, properties: || json!({}), required: &[] },
        Tool { name: "log", description: "History of a revision, newest first.", command: &["log"], positional: &["rev"], read_only: true,
            properties: || json!({"rev": s(REV), "n": int("How many (default 20, 0 = all)"), "path": s("Only the changesets that changed this file, or a file in this directory")}), required: &[] },
        Tool { name: "show", description: "A changeset: metadata and diff against its parent.", command: &["show"], positional: &["rev"], read_only: true,
            properties: || json!({"rev": s("Revision (default: your working copy @)"), "names": flag("Only list changed paths"), "full": flag("Don't cut long diffs")}), required: &[] },
        Tool { name: "diff", description: "What changed: your uncommitted work by default, or between two revisions.", command: &["diff"], positional: &["from", "to"], read_only: true,
            properties: || json!({"from": s("Revision (default: the parent of `to`)"), "to": s("Revision (default: your working copy @)"), "names": flag("Only list changed paths"), "full": flag("Don't cut long diffs")}), required: &[] },
        Tool { name: "cat", description: "A file's content at a revision (works outside a sparse view).", command: &["cat"], positional: &["rev", "path"], read_only: true,
            properties: || json!({"rev": s(REV), "path": s("File path")}), required: &["rev", "path"] },
        Tool { name: "ls", description: "Files at a revision.", command: &["ls"], positional: &["rev"], read_only: true,
            properties: || json!({"rev": s(REV)}), required: &[] },
        Tool { name: "resolve", description: "Mark conflicted paths resolved, keeping their current content.", command: &["resolve"], positional: &["paths"], read_only: false,
            properties: || json!({"paths": list("Conflicted paths")}), required: &["paths"] },
        Tool { name: "expand", description: "Bring more paths of a sparse workspace onto disk.", command: &["expand"], positional: &["paths"], read_only: false,
            properties: || json!({"paths": list("Path prefixes")}), required: &["paths"] },
        Tool { name: "undo", description: "Revert an operation of this workspace (default: the latest; undo again to redo).", command: &["undo"], positional: &["op"], read_only: false,
            properties: || json!({"op": int("Operation number from oplog")}), required: &[] },
        Tool { name: "oplog", description: "This workspace's operations.", command: &["oplog"], positional: &[], read_only: true,
            properties: || json!({"n": int("How many of the latest (default 50, 0 = all)")}), required: &[] },
        Tool { name: "review", description: "What landed recently, riskiest first.", command: &["review"], positional: &[], read_only: true,
            properties: || json!({"since": s("30m, 24h, 7d, all"), "trunk": s("Trunk (default main)")}), required: &[] },
    ]
}

/// With `structured`, results are JSON (`structuredContent`) for agents that call tools
/// from code ("code mode"); otherwise the CLI's compact text, for models reading it directly.
pub fn serve(structured: bool) -> anyhow::Result<()> {
    let tools = tools();
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&tools, &msg, structured),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})),
        };
        if let Some(r) = reply {
            writeln!(stdout, "{r}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// One JSON-RPC message in, at most one out (notifications get no reply).
fn handle(tools: &[Tool], msg: &Value, structured: bool) -> Option<Value> {
    let id = msg.get("id").cloned();
    let params = &msg["params"];
    let result: Result<Value, (i64, String)> = match msg["method"].as_str().unwrap_or("") {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fil", "version": env!("CARGO_PKG_VERSION")},
                "instructions": if structured { format!("{INSTRUCTIONS}{STRUCTURED}") } else { INSTRUCTIONS.to_string() },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools.iter().map(|t| {
            let mut v = json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": {"type": "object", "properties": (t.properties)(), "required": t.required},
                "annotations": {"readOnlyHint": t.read_only},
            });
            if structured {
                v["outputSchema"] = output_schema(t.name); // results must then match it
            }
            v
        }).collect::<Vec<_>>()})),
        "tools/call" => match tools.iter().find(|t| Some(t.name) == params["name"].as_str()) {
            Some(t) => Ok(call(t, params["arguments"].as_object().cloned().unwrap_or_default(), structured)),
            None => Err((-32602, format!("unknown tool {}", params["name"]))),
        },
        _ if id.is_none() => return None, // notifications/initialized, cancelled, …
        m => Err((-32601, format!("method not found: {m}"))),
    };
    let id = id?;
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    })
}

/// Runs the tool as the CLI would. Text mode: the CLI's output, failures as tool errors
/// (`isError`) so the agent reads them and can react. Structured mode: see `structured_result`.
fn call(t: &Tool, args: Map<String, Value>, structured: bool) -> Value {
    let mut out = Vec::new();
    let (code, error) = match argv(t, &args).and_then(|mut a| {
        if structured && t.name != "cat" {
            // `cat` stays raw (binary files too); structured_result wraps it as text.
            a.insert(1, "--json".into());
        }
        Cli::try_parse_from(a).map_err(|e| e.to_string())
    }) {
        Err(e) => (1, Some(e)),
        Ok(cli) => match run(cli, &mut out) {
            Ok(code) => (code, None),
            Err(e) => (crate::cli::exit_code(&e), Some(format!("{e:#}"))),
        },
    };
    let out = String::from_utf8_lossy(&out).into_owned();
    if structured {
        return structured_result(&out, code, error, t.name == "cat");
    }
    let mut text = out;
    if let Some(e) = error {
        text += &format!("error: {e}");
    }
    let meaning = match code {
        0 => "",
        2 => "conflict: fix the files marked C in status (remove every marker), then commit and land again",
        3 => "verification failed: the trunk did not move",
        4 => "claimed by another agent",
        5 => "secrets found: nothing was stored; remove them, ignore the file, or allow it in .filsecrets",
        _ => "error",
    };
    let text = if code == 0 { text } else { format!("{}\n[exit {code}: {meaning}]", text.trim_end()) };
    json!({"content": [{"type": "text", "text": if text.is_empty() { "ok".to_string() } else { text }}], "isError": code != 0})
}

/// The command's JSON as an object, plus its `exit` code (and `error`). Conflicts, failed
/// verifications and claims are outcomes the calling code tests for, not exceptions:
/// only real errors (exit 1) set `isError`.
/// `raw` output (a file's content) is wrapped as `text`, even if it happens to be JSON.
fn structured_result(out: &str, code: i32, error: Option<String>, raw: bool) -> Value {
    let parsed = if raw { Err(()) } else { serde_json::from_str::<Value>(out.trim()).map_err(|_| ()) };
    let mut v = match parsed {
        Ok(Value::Object(m)) => Value::Object(m),
        Ok(Value::Array(a)) => json!({"items": a}),
        Ok(other) => json!({"value": other}),
        Err(_) if out.is_empty() => json!({}),
        Err(_) => json!({"text": out}),
    };
    v["exit"] = code.into();
    if let Some(e) = error {
        v["error"] = e.into();
    }
    json!({"content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": code == 1})
}

/// Tool arguments as fil command-line arguments: `fil <command> <--flags> -- <positionals>`.
/// The `--` keeps values that start with '-' from being read as flags.
fn argv(t: &Tool, args: &Map<String, Value>) -> Result<Vec<String>, String> {
    let props = (t.properties)();
    let mut flags = vec![];
    for (k, v) in args {
        if props.get(k).is_none() {
            return Err(format!("unknown argument {k:?} for {}", t.name));
        }
        if t.positional.contains(&k.as_str()) {
            continue;
        }
        let name = if k == "n" { "-n".to_string() } else { format!("--{}", k.replace('_', "-")) };
        match v {
            Value::Bool(false) | Value::Null => {}
            Value::Bool(true) => flags.push(name),
            Value::Array(a) => {
                for x in a {
                    flags.extend([name.clone(), scalar(x)?]);
                }
            }
            v => flags.extend([name, scalar(v)?]),
        }
    }
    let mut positionals = vec![];
    // Positionals are filled in order: a later one without the earlier would take its place.
    if let Some(gap) = t.positional.windows(2).find(|w| args.get(w[1]).is_some_and(|v| !v.is_null()) && args.get(w[0]).is_none_or(Value::is_null)) {
        return Err(format!("{} needs {:?} when {:?} is given", t.name, gap[0], gap[1]));
    }
    for k in t.positional {
        match args.get(*k) {
            Some(Value::Array(a)) => positionals.extend(a.iter().map(scalar).collect::<Result<Vec<_>, _>>()?),
            Some(Value::Null) | None => {}
            Some(v) => positionals.push(scalar(v)?),
        }
    }
    let mut out: Vec<String> = ["fil"].iter().chain(t.command).map(|s| s.to_string()).collect();
    out.extend(flags);
    if !positionals.is_empty() {
        out.push("--".into());
        out.extend(positionals);
    }
    Ok(out)
}

fn scalar(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        v => Err(format!("unsupported value {v}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Tool {
        tools().into_iter().find(|t| t.name == name).unwrap()
    }

    #[test]
    fn builds_command_lines() {
        let a = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(argv(&tool("commit"), &a(json!({"message": "-weird"}))).unwrap(), ["fil", "commit", "--message", "-weird"]);
        assert_eq!(
            argv(&tool("land"), &a(json!({"verify": "cargo test", "with": ["w1", "w2"], "force_claims": true}))).unwrap(),
            ["fil", "land", "--force-claims", "--verify", "cargo test", "--with", "w1", "--with", "w2"]
        );
        assert_eq!(argv(&tool("claim"), &a(json!({"paths": ["-x", "src"], "ttl": "1h"}))).unwrap(), ["fil", "claim", "--ttl", "1h", "--", "-x", "src"]);
        assert_eq!(argv(&tool("log"), &a(json!({"n": 5}))).unwrap(), ["fil", "log", "-n", "5"]);
        assert_eq!(argv(&tool("cat"), &a(json!({"rev": "@", "path": "a b.rs"}))).unwrap(), ["fil", "cat", "--", "@", "a b.rs"]);
        assert!(argv(&tool("status"), &a(json!({"rm": "-rf"}))).is_err());
    }
}
