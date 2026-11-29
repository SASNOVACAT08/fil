//! `fil serve`: a read-only web UI (code, changesets, agents, activity, review).
//! Plain std HTTP/1.1, one thread per connection; the page is embedded in the binary.

use crate::store::{Entry, Store, Tree};
use crate::cli::{file_patch, meta};
use crate::{claims, review, why, workspace};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const INDEX: &str = include_str!("../web/index.html");

pub fn serve(s: Store, addr: &str) -> Result<()> {
    let listener = TcpListener::bind(addr).with_context(|| format!("binding {addr}"))?;
    let local = listener.local_addr()?;
    eprintln!("fil: web UI on http://{local}");
    let s = Arc::new(s);
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let s = s.clone();
        std::thread::spawn(move || {
            let _ = handle(&s, stream, local);
        });
    }
    Ok(())
}

fn handle(s: &Store, mut stream: TcpStream, local: std::net::SocketAddr) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = vec![0u8; 16 << 10];
    let mut n = 0;
    while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or("/"));
    let host = lines.find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim().to_string()));
    // Bound to loopback: refuse other Host names, so a web page can't read the repo through DNS rebinding.
    if local.ip().is_loopback() {
        let ok = [format!("127.0.0.1:{}", local.port()), format!("localhost:{}", local.port()), format!("[::1]:{}", local.port())];
        if !host.is_some_and(|h| ok.contains(&h)) {
            return respond(&mut stream, 403, "text/plain", b"forbidden host");
        }
    }
    if method != "GET" {
        return respond(&mut stream, 405, "text/plain", b"read-only: GET only");
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let q: HashMap<String, String> = query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (decode(k), decode(v))).collect();
    match path {
        "/" | "/index.html" => respond(&mut stream, 200, "text/html; charset=utf-8", INDEX.as_bytes()),
        p if p.starts_with("/api/") => match api(s, &p[5..], &q) {
            Ok(v) => respond(&mut stream, 200, "application/json", v.to_string().as_bytes()),
            Err(e) => respond(&mut stream, 400, "application/json", json!({"error": format!("{e:#}")}).to_string().as_bytes()),
        },
        _ => respond(&mut stream, 404, "text/plain", b"not found"),
    }
}

fn respond(stream: &mut TcpStream, status: u16, ctype: &str, body: &[u8]) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Method Not Allowed",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    Ok(())
}

/// %XX and '+' decoding for query strings.
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| b.get(i + 1..i + 3))
            .flatten()
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
            .map(|h| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap());
        match (b[i], hex) {
            (_, Some(v)) => {
                out.push(v);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn arg<'a>(q: &'a HashMap<String, String>, k: &str, default: &'a str) -> &'a str {
    q.get(k).map_or(default, String::as_str)
}

/// The read API (also used by the hub): `route` like "log", query parameters in `q`.
pub fn api(s: &Store, route: &str, q: &HashMap<String, String>) -> Result<Value> {
    Ok(match route {
        "info" => {
            let name = s.root().parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let refs = s.refs()?;
            let trunks: BTreeMap<&String, &String> = refs.iter().filter(|(n, _)| !n.starts_with("ws.")).collect();
            json!({"name": name, "trunks": trunks})
        }
        "log" => {
            let n: usize = arg(q, "n", "50").parse()?;
            let skip: usize = arg(q, "skip", "0").parse()?;
            let mut next = Some(s.resolve(arg(q, "rev", "main"))?);
            let mut out = vec![];
            let mut i = 0;
            while let Some(id) = next.clone() {
                if out.len() >= n {
                    break;
                }
                let cs = s.changeset(&id)?;
                next = cs.parents.first().cloned();
                if i >= skip {
                    let mut v = meta(&id, &cs);
                    v["files"] = cs.changes.len().into();
                    out.push(v);
                }
                i += 1;
            }
            json!({"changesets": out, "more": next.is_some()})
        }
        "changeset" => {
            let id = s.resolve(arg(q, "rev", "main"))?;
            let cs = s.changeset(&id)?;
            let old = s.tree_of(cs.parents.first().map(String::as_str))?;
            let changes: Vec<(&str, Option<&Entry>, Option<&Entry>)> = cs.changes.iter().map(|(p, n)| (p.as_str(), old.get(p), n.as_ref())).collect();
            let mut v = meta(&id, &cs);
            v["files"] = files(s, &changes)?.into();
            v["conflicts"] = cs.conflicts.keys().cloned().collect::<Vec<_>>().into();
            v
        }
        "diff" => {
            let (a, b) = (s.tree(&s.resolve(arg(q, "from", ""))?)?, s.tree(&s.resolve(arg(q, "to", "main"))?)?);
            json!({"files": files(s, &crate::store::diff_trees(&a, &b))?})
        }
        "tree" => {
            let id = s.resolve(arg(q, "rev", "main"))?;
            let dir = arg(q, "path", "").trim_matches('/');
            json!({"id": id, "path": dir, "entries": list_dir(&s.tree(&id)?, dir)})
        }
        "blob" => {
            let id = s.resolve(arg(q, "rev", "main"))?;
            let path = arg(q, "path", "");
            let tree = s.tree(&id)?;
            let e = tree.get(path).with_context(|| format!("no file {path:?}"))?;
            let data = s.get(&e.blob)?;
            let text = std::str::from_utf8(&data).ok().filter(|t| !t.contains('\0') && data.len() <= 1 << 20);
            json!({"id": id, "path": path, "kind": e.kind, "blob": e.blob, "size": data.len(), "binary": text.is_none(), "text": text})
        }
        "workspaces" => {
            let ops = s.ops()?;
            let held = claims::active(s)?;
            let mut out = vec![];
            for w in workspace::list(s)? {
                let status = s.load_workspace(&w.name).ok().and_then(|ws| workspace::status(s, &ws).ok());
                let last = ops.iter().enumerate().rev().find(|(_, o)| o.workspace == w.name).map(|(i, o)| json!({"id": i, "op": o.op, "time": o.time}));
                let ops_count = ops.iter().filter(|o| o.workspace == w.name).count();
                let claims: Vec<&claims::Claim> = held.iter().filter(|h| h.workspace == w.name).map(|h| &h.claim).collect();
                out.push(json!({"name": w.name, "path": w.path, "trunk": w.trunk, "sparse": w.sparse, "status": status, "last": last, "ops": ops_count, "claims": claims}));
            }
            json!(out)
        }
        "oplog" => {
            let n: usize = arg(q, "n", "100").parse()?;
            let ops = s.ops()?;
            let out: Vec<Value> = ops
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, o)| o.op != "snapshot" || q.contains_key("snapshots"))
                .take(n)
                .map(|(i, o)| {
                    let mut v = json!(o);
                    v["id"] = i.into();
                    v
                })
                .collect();
            json!(out)
        }
        "why" => {
            let line = q.get("line").map(|l| l.parse()).transpose()?;
            json!(why::why(s, &s.resolve(arg(q, "rev", "main"))?, arg(q, "path", ""), line, None)?)
        }
        "trace" => {
            let cs = s.changeset(&s.resolve(arg(q, "rev", "main"))?)?;
            let t = cs.provenance.get("trace").context("no trace")?;
            json!({"text": String::from_utf8_lossy(&s.get(t)?)})
        }
        "review" => {
            let since = review::parse_since(arg(q, "since", "24h"), workspace::now())?;
            json!(review::review(s, arg(q, "trunk", "main"), since)?)
        }
        _ => bail!("unknown endpoint {route:?}"),
    })
}

/// Per-file view of changes: status, line counts and a unified patch (capped).
fn files(s: &Store, changes: &[(&str, Option<&Entry>, Option<&Entry>)]) -> Result<Vec<Value>> {
    const MAX_PATCH: usize = 256 << 10;
    changes
        .iter()
        .map(|c| {
            let (path, old, new) = *c;
            let counts = review::line_counts(s, old, new)?;
            let mut patch = file_patch(s, c)?;
            let truncated = patch.len() > MAX_PATCH;
            if truncated {
                let mut cut = MAX_PATCH;
                while !patch.is_char_boundary(cut) {
                    cut -= 1;
                }
                patch.truncate(cut);
            }
            Ok(json!({
                "path": path, "status": crate::store::status(old, new).to_string(), "old": old, "new": new,
                "added": counts.map(|c| c.0), "removed": counts.map(|c| c.1), "binary": counts.is_none(),
                "patch": patch, "truncated": truncated,
            }))
        })
        .collect()
}

/// Direct children of `dir`: sub-directories first, then files.
fn list_dir(tree: &Tree, dir: &str) -> Vec<Value> {
    let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    let mut dirs = BTreeMap::new();
    let mut entries = vec![];
    for (p, e) in tree.range(prefix.clone()..).take_while(|(p, _)| p.starts_with(&prefix)) {
        let rest = &p[prefix.len()..];
        match rest.split_once('/') {
            Some((d, _)) => *dirs.entry(d.to_string()).or_insert(0) += 1,
            None => entries.push(json!({"name": rest, "path": p, "type": e.kind, "blob": e.blob})),
        }
    }
    let mut out: Vec<Value> = dirs.into_iter().map(|(d, n)| json!({"name": d, "path": format!("{prefix}{d}"), "type": "dir", "files": n})).collect();
    out.extend(entries);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Kind;

    #[test]
    fn decodes_queries() {
        assert_eq!(decode("a%2Fb+c"), "a/b c");
        assert_eq!(decode("%C3%A9"), "é");
        assert_eq!(decode("50%"), "50%");
        assert_eq!(decode("%zz"), "%zz");
    }

    #[test]
    fn lists_one_directory_level() {
        let e = |k| Entry { blob: "0".repeat(64), kind: k };
        let t: Tree = [("a/b/c.rs", Kind::File), ("a/d.rs", Kind::Exec), ("ab.txt", Kind::File), ("z", Kind::Symlink)]
            .into_iter()
            .map(|(p, k)| (p.to_string(), e(k)))
            .collect();
        let names = |d| list_dir(&t, d).iter().map(|v| v["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(""), ["a", "ab.txt", "z"]);
        assert_eq!(names("a"), ["b", "d.rs"]);
        assert_eq!(list_dir(&t, "a")[0]["type"], "dir");
    }
}
