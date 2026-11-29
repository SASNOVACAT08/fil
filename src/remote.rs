//! Sharing through a hub: `fil remote add`, `push`, `pull`, `clone`.
//!
//! Objects are content-addressed, so syncing is "send what the other side is missing".
//! Push: ask the hub which changesets and blobs it lacks, upload them, then the hub lands
//! them: a fast-forward, or a rebase on its side when its trunk moved. Pull: ask the hub for everything
//! reachable from its trunk that we don't have, then fast-forward (or rebase our
//! unpushed changesets onto it).
//!
//! Wire format for object batches: frames of `u32 big-endian length` + content.

use crate::store::{Changeset, Hash, Store};
use crate::workspace;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::PathBuf;

/// Uploads are sent in batches of about this many bytes.
const BATCH: usize = 8 << 20;

/// In a lazy clone, this file names the remote that file contents are fetched from on demand.
const LAZY: &str = "lazy";

#[derive(Serialize, Deserialize)]
pub struct Remote {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// A pull that can't rebase local changesets cleanly (exit code 2).
#[derive(Debug)]
pub struct Diverged(pub String);

impl std::fmt::Display for Diverged {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Diverged {}

fn file(s: &Store, name: &str) -> PathBuf {
    s.root().join("remotes").join(name)
}

pub fn add(s: &Store, name: &str, url: &str, token: Option<&str>) -> Result<()> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        bail!("bad remote name {name:?}");
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) || url.trim_end_matches('/').rsplit_once('/').is_none() {
        bail!("remote url must look like https://hub.example.com/<repo>");
    }
    fs::create_dir_all(s.root().join("remotes"))?;
    let path = file(s, name);
    s.write_atomic(&path, &serde_json::to_vec(&Remote { url: url.trim_end_matches('/').into(), token: token.map(String::from) })?)?;
    // The token is a credential: only the owner may read it.
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

pub fn list(s: &Store) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    match fs::read_dir(s.root().join("remotes")) {
        Ok(rd) => {
            for e in rd {
                let name = e?.file_name().to_string_lossy().into_owned();
                out.insert(name.clone(), get(s, &name)?.url);
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(out)
}

fn get(s: &Store, name: &str) -> Result<Remote> {
    let Ok(raw) = fs::read(file(s, name)) else { bail!("no remote {name:?}: add one with `fil remote add {name} <url> --token …`") };
    let mut r: Remote = serde_json::from_slice(&raw)?;
    if let Ok(t) = std::env::var("FIL_TOKEN") {
        r.token = Some(t); // e.g. a per-agent token handed in by the harness
    }
    Ok(r)
}

/// Talks to one repository on a hub.
pub struct Client {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl Client {
    /// `https://hub/<repo>` → the API at `https://hub/api/repos/<repo>`.
    pub fn new(r: &Remote) -> Result<Client> {
        let (host, repo) = r.url.rsplit_once('/').context("bad remote url")?;
        let agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        Ok(Client { base: format!("{host}/api/repos/{repo}"), token: r.token.clone(), agent })
    }

    fn auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(t) => req.header("Authorization", &format!("Bearer {t}")),
            None => req,
        }
    }

    fn check(&self, mut resp: ureq::http::Response<ureq::Body>) -> Result<ureq::http::Response<ureq::Body>> {
        let status = resp.status().as_u16();
        if status < 300 {
            return Ok(resp);
        }
        let msg = resp.body_mut().read_json::<Value>().ok().and_then(|v| v["error"].as_str().map(String::from)).unwrap_or_default();
        match status {
            401 => bail!("the hub refused the token: {msg} (fil remote add <name> <url> --token …, or FIL_TOKEN)"),
            404 => bail!("not found on the hub: {msg}"),
            409 => Err(Diverged(msg).into()), // the trunks diverged: exit code 2
            _ => bail!("hub error {status}: {msg}"),
        }
    }

    fn get_json(&self, path: &str) -> Result<Value> {
        let resp = self.auth(self.agent.get(&format!("{}/{path}", self.base))).call()?;
        Ok(self.check(resp)?.body_mut().read_json()?)
    }

    fn post_json(&self, path: &str, body: &Value) -> Result<ureq::http::Response<ureq::Body>> {
        let resp = self.auth(self.agent.post(&format!("{}/{path}", self.base))).send_json(body)?;
        self.check(resp)
    }

    fn post_bytes(&self, path: &str, body: &[u8]) -> Result<()> {
        let resp = self.auth(self.agent.post(&format!("{}/{path}", self.base))).header("Content-Type", "application/octet-stream").send(body)?;
        self.check(resp)?;
        Ok(())
    }

    pub fn refs(&self) -> Result<BTreeMap<String, Hash>> {
        Ok(serde_json::from_value(self.get_json("refs")?)?)
    }

    fn missing(&self, ids: &[Hash]) -> Result<Vec<Hash>> {
        let mut out = vec![];
        for chunk in ids.chunks(5000) {
            let mut resp = self.post_json("missing", &json!({"ids": chunk}))?;
            let v: Value = resp.body_mut().read_json()?;
            out.extend(serde_json::from_value::<Vec<Hash>>(v["missing"].clone())?);
        }
        Ok(out)
    }
}

/// Appends one frame.
pub fn frame(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
    buf.extend_from_slice(data);
}

/// Reads frames until the end of `r`, calling `f` with each.
pub fn read_frames(mut r: impl Read, mut f: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
    loop {
        let mut len = [0u8; 4];
        match r.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let mut data = vec![0; u32::from_be_bytes(len) as usize];
        r.read_exact(&mut data)?;
        f(data)?;
    }
}

/// Changesets reachable from `from` that the holder of `have` lacks, newest first. When the
/// way down to one of `have` is a straight line, only that stretch is read.
pub fn new_since(s: &Store, from: &str, have: &HashSet<Hash>) -> Result<Vec<(Hash, Changeset)>> {
    let mut out = vec![];
    let mut cur = (!have.is_empty()).then(|| from.to_string());
    while let Some(id) = cur {
        if have.contains(&id) {
            return Ok(out);
        }
        let cs = s.changeset(&id)?;
        if cs.parents.len() > 1 {
            break;
        }
        cur = cs.parents.first().cloned();
        out.push((id, cs));
    }
    // A merge on the way, or nothing in common: compare the whole histories.
    let mut known = HashSet::new();
    for h in have {
        let more: Vec<Hash> = reachable(s, h, &known)?.into_iter().map(|(id, _)| id).collect();
        known.extend(more);
    }
    reachable(s, from, &known)
}

/// Every changeset reachable from `from` (all parents), stopping at ids in `stop`.
pub fn reachable(s: &Store, from: &str, stop: &HashSet<Hash>) -> Result<Vec<(Hash, Changeset)>> {
    let mut seen = HashSet::new();
    let mut todo = vec![from.to_string()];
    let mut out = vec![];
    while let Some(id) = todo.pop() {
        if stop.contains(&id) || !seen.insert(id.clone()) {
            continue;
        }
        let cs = s.changeset(&id)?;
        todo.extend(cs.parents.iter().cloned());
        out.push((id, cs));
    }
    Ok(out)
}

/// The objects a changeset refers to, besides its parents: file contents and its trace.
pub fn blobs(cs: &Changeset) -> impl Iterator<Item = &Hash> {
    cs.changes.values().flatten().map(|e| &e.blob).chain(cs.provenance.get("trace"))
}

#[derive(Serialize, Debug)]
pub struct Pushed {
    pub trunk: String,
    pub from: Option<Hash>,
    pub to: Hash,
    pub objects: usize,
    /// Our changesets the hub replayed on top of changesets we didn't have.
    pub rebased: usize,
}

/// Sends our trunk to the hub. If the hub's trunk moved meanwhile, the hub rebases our
/// changesets onto it and our trunk takes the result; if they change the same lines, nothing moves.
pub fn push(s: &Store, name: &str, trunk: &str) -> Result<Pushed> {
    let c = Client::new(&get(s, name)?)?;
    let local = s.get_ref(trunk)?.with_context(|| format!("no local trunk {trunk:?}"))?;
    let remote = c.refs()?.remove(trunk);
    if remote.as_deref() == Some(local.as_str()) {
        return Ok(Pushed { trunk: trunk.into(), from: remote, to: local, objects: 0, rebased: 0 });
    }
    let ours = match &remote {
        Some(r) if !s.has(r) => unknown_to_hub(s, &c, &local)?,
        _ => new_since(s, &local, &remote.iter().cloned().collect())?,
    };
    let objects = upload(s, &c, &ours)?;
    let mut resp = c.post_json(&format!("land/{trunk}"), &json!({"head": local}))?;
    let landed: Value = resp.body_mut().read_json()?;
    let head: Hash = serde_json::from_value(landed["head"].clone()).context("bad answer from the hub")?;
    if head != local {
        // The hub rebased our work: take its version, so our trunk is the hub's.
        receive(s, &c, &head)?;
        s.cas_ref(trunk, Some(&local), &head)?;
    }
    Ok(Pushed { trunk: trunk.into(), from: remote, to: head, objects, rebased: landed["rebased"].as_u64().unwrap_or(0) as usize })
}

/// Our changesets the hub lacks, down the first-parent line from `head` until it knows one.
/// For when its trunk is a changeset we've never seen, so we can't compare histories here.
fn unknown_to_hub(s: &Store, c: &Client, head: &str) -> Result<Vec<(Hash, Changeset)>> {
    let (mut out, mut cur) = (vec![], Some(head.to_string()));
    loop {
        let mut batch = vec![];
        while batch.len() < 256
            && let Some(id) = cur.take()
        {
            let cs = s.changeset(&id)?;
            cur = cs.parents.first().cloned();
            batch.push((id, cs));
        }
        if batch.is_empty() {
            return Ok(out);
        }
        let missing: HashSet<Hash> = c.missing(&batch.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>())?.into_iter().collect();
        let (n, before) = (batch.len(), out.len());
        out.extend(batch.into_iter().take_while(|(id, _)| missing.contains(id)));
        if out.len() - before < n {
            return Ok(out); // reached one the hub has
        }
    }
}

/// Uploads the changesets of `ours` the hub lacks, with their contents. Contents first,
/// changesets oldest first: the hub never holds a changeset without what it points to.
fn upload(s: &Store, c: &Client, ours: &[(Hash, Changeset)]) -> Result<usize> {
    let ids: Vec<Hash> = ours.iter().map(|(id, _)| id.clone()).collect();
    let missing: HashSet<Hash> = c.missing(&ids)?.into_iter().collect();
    let mut wanted_blobs: Vec<Hash> = ours.iter().filter(|(id, _)| missing.contains(id)).flat_map(|(_, cs)| blobs(cs).cloned()).collect();
    wanted_blobs.sort();
    wanted_blobs.dedup();
    let missing_blobs = c.missing(&wanted_blobs)?;
    let order = missing_blobs.iter().chain(ours.iter().rev().map(|(id, _)| id).filter(|id| missing.contains(*id)));
    let (mut buf, mut objects) = (Vec::new(), 0);
    for id in order {
        frame(&mut buf, &s.get(id)?);
        objects += 1;
        if buf.len() >= BATCH {
            c.post_bytes("objects", &buf)?;
            buf.clear();
        }
    }
    if !buf.is_empty() {
        c.post_bytes("objects", &buf)?;
    }
    Ok(objects)
}

/// Stores what the hub has reachable from `want` that we lack (no file contents in a lazy clone).
fn receive(s: &Store, c: &Client, want: &str) -> Result<usize> {
    let have: Vec<Hash> = s.refs()?.into_values().collect();
    let blobs = !s.root().join(LAZY).exists();
    let resp = c.post_json("fetch", &json!({"want": want, "have": have, "blobs": blobs}))?;
    let mut n = 0;
    read_frames(resp.into_body().into_reader(), |data| {
        s.put(&data)?; // content-addressed: whatever the hub sends, it's stored under its own hash
        n += 1;
        Ok(())
    })?;
    s.changeset(want).context("the hub didn't send the trunk's changeset")?;
    Ok(n)
}

/// In a lazy clone, gets from the hub those of `ids` not stored here. Returns how many arrived:
/// always 0 in a full repository.
pub fn fetch_missing(s: &Store, ids: impl IntoIterator<Item = Hash>) -> Result<usize> {
    let Ok(name) = fs::read_to_string(s.root().join(LAZY)) else { return Ok(0) };
    let mut want: Vec<Hash> = ids.into_iter().filter(|h| !s.has(h)).collect();
    want.sort();
    want.dedup();
    if want.is_empty() {
        return Ok(0);
    }
    let c = Client::new(&get(s, name.trim())?)?;
    let mut got = 0;
    for chunk in want.chunks(5000) {
        let resp = c.post_json("get", &json!({"ids": chunk}))?;
        read_frames(resp.into_body().into_reader(), |data| {
            let h = blake3::hash(&data).to_hex().to_string();
            if chunk.binary_search(&h).is_err() {
                bail!("the hub sent object {h}, which wasn't asked for");
            }
            s.put(&data)?;
            got += 1;
            Ok(())
        })?;
    }
    Ok(got)
}

#[derive(Serialize, Debug)]
pub struct Pulled {
    pub trunk: String,
    pub from: Option<Hash>,
    pub to: Option<Hash>,
    pub objects: usize,
    /// Local changesets not on the hub yet, replayed on top of it.
    pub rebased: usize,
}

pub fn pull(s: &Store, name: &str, trunk: &str) -> Result<Pulled> {
    let c = Client::new(&get(s, name)?)?;
    let remote = c.refs()?.remove(trunk).with_context(|| format!("no trunk {trunk:?} on the hub"))?;
    let local = s.get_ref(trunk)?;
    let mut result = Pulled { trunk: trunk.into(), from: local.clone(), to: local.clone(), objects: 0, rebased: 0 };
    if local.as_deref() == Some(remote.as_str()) {
        return Ok(result);
    }
    result.objects = receive(s, &c, &remote)?;
    let new = match &local {
        None => remote.clone(),
        Some(l) => {
            let base = s.fork_point(l, &remote)?;
            if base.as_ref() == Some(l) {
                remote.clone() // fast-forward
            } else if base.as_deref() == Some(remote.as_str()) {
                return Ok(result); // we're ahead: push
            } else {
                // Diverged: replay our unpushed changesets on top of the hub's.
                let mut chain = vec![];
                let mut cur = Some(l.clone());
                while let Some(id) = cur.filter(|id| base.as_ref() != Some(id)) {
                    let cs = s.changeset(&id)?;
                    cur = cs.parents.first().cloned();
                    chain.push(cs);
                }
                chain.reverse();
                match workspace::rebase(s, &chain, base.as_deref(), Some(&remote))? {
                    Some(ids) => {
                        result.rebased = ids.len();
                        ids.last().cloned().unwrap_or(remote.clone())
                    }
                    None => {
                        return Err(Diverged(format!(
                            "your {trunk} and the hub's both changed the same lines: nothing was changed locally. \
                             Land your local changes from a workspace after taking the hub's version \
                             (or push from a clone that has them)"
                        ))
                        .into());
                    }
                }
            }
        }
    };
    s.cas_ref(trunk, local.as_deref(), &new)?;
    result.to = Some(new);
    Ok(result)
}

/// A new repository in `dir` with `url` as `origin`, and every trunk of the hub pulled.
/// `lazy`: only the history comes now; file contents are fetched when first read.
pub fn clone(url: &str, dir: &std::path::Path, token: Option<&str>, lazy: bool) -> Result<(Store, Vec<Pulled>)> {
    fs::create_dir_all(dir)?;
    let s = Store::init(dir)?;
    add(&s, "origin", url, token)?;
    if lazy {
        s.write_atomic(&s.root().join(LAZY), b"origin")?;
    }
    let trunks: Vec<String> = Client::new(&get(&s, "origin")?)?.refs()?.into_keys().collect();
    let pulled = trunks.iter().map(|t| pull(&s, "origin", t)).collect::<Result<Vec<_>>>()?;
    Ok((s, pulled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = vec![];
        frame(&mut buf, b"hello");
        frame(&mut buf, b"");
        frame(&mut buf, &[0u8; 70000]);
        let mut got = vec![];
        read_frames(&buf[..], |d| {
            got.push(d.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(got, [5, 0, 70000]);
        assert!(read_frames(&buf[..buf.len() - 1], |_| Ok(())).is_err(), "a cut frame is an error");
    }

    #[test]
    fn new_since_matches_the_full_comparison_with_and_without_merges() {
        let d = std::env::temp_dir().join(format!("fil-unit-since-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let s = Store::init(&d).unwrap();
        let put = |n: i64, parents: &[&Hash]| {
            s.put_changeset(&Changeset { parents: parents.iter().map(|&p| p.clone()).collect(), time: n, ..Default::default() }).unwrap()
        };
        let a = put(1, &[]);
        let b = put(2, &[&a]);
        let c = put(3, &[&b]);
        let side = put(4, &[&a]);
        let merge = put(5, &[&c, &side]);
        let since = |from: &Hash, have: &[&Hash]| -> HashSet<Hash> {
            new_since(&s, from, &have.iter().map(|&h| h.clone()).collect()).unwrap().into_iter().map(|(id, _)| id).collect()
        };
        assert_eq!(since(&c, &[&a]), HashSet::from([b.clone(), c.clone()]));
        assert_eq!(since(&c, &[]).len(), 3);
        assert_eq!(since(&merge, &[&b]), HashSet::from([c.clone(), side.clone(), merge.clone()]));
        assert_eq!(since(&c, &[&side]), HashSet::from([b, c]), "nothing in a straight line: compare histories");
    }
}
