//! Claims: "I'm working on src/auth for the next 30 minutes, to do X".
//! An agent claims paths before it starts, so others don't do the same work twice.
//! Claims expire on their own, so a crashed agent never blocks anyone for long.
//!
//! One file per workspace in `.fil/claims/`, written only by that workspace, under a
//! global lock so two agents can't claim overlapping paths at the same moment.

use crate::store::Store;
use crate::workspace::{clean_prefix, now};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Claim {
    /// A path or path prefix (a directory claims everything under it).
    pub path: String,
    pub intent: String,
    pub since: i64,
    pub until: i64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Held {
    pub workspace: String,
    #[serde(flatten)]
    pub claim: Claim,
}

/// Another agent holds a claim on what you're touching (exit code 4).
#[derive(Debug)]
pub struct Blocked(pub String);

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Blocked {}

fn file(s: &Store, ws: &str) -> PathBuf {
    s.root().join("claims").join(ws)
}

fn read(s: &Store, ws: &str) -> Result<Vec<Claim>> {
    match fs::read(file(s, ws)) {
        Ok(raw) => Ok(serde_json::from_slice(&raw)?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

fn write(s: &Store, ws: &str, claims: &[Claim]) -> Result<()> {
    fs::create_dir_all(s.root().join("claims"))?;
    s.write_atomic(&file(s, ws), &serde_json::to_vec(claims)?)
}

/// Claims that haven't expired, of every workspace.
pub fn active(s: &Store) -> Result<Vec<Held>> {
    let t = now();
    let mut out = vec![];
    let rd = match fs::read_dir(s.root().join("claims")) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for e in rd {
        let ws = e?.file_name().to_string_lossy().into_owned();
        out.extend(read(s, &ws)?.into_iter().filter(|c| c.until > t).map(|claim| Held { workspace: ws.clone(), claim }));
    }
    out.sort_by(|a, b| a.claim.path.cmp(&b.claim.path));
    Ok(out)
}

/// `path` is the claimed path or lies under it.
pub fn covers(claim: &str, path: &str) -> bool {
    path == claim || path.strip_prefix(claim).is_some_and(|r| r.starts_with('/'))
}

fn overlaps(a: &str, b: &str) -> bool {
    covers(a, b) || covers(b, a)
}

/// `src/auth/**`, `src/auth/` and `src/auth` all mean "src/auth and everything under it".
fn normalize(p: &str) -> Result<String> {
    clean_prefix(p.trim_end_matches("**").trim_end_matches('/'))
}

/// "90s", "30m", "2h", "1d".
pub fn parse_duration(v: &str) -> Result<i64> {
    let unit = match v.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => bail!("bad duration {v:?}: use 90s, 30m, 2h or 1d"),
    };
    let n: i64 = v[..v.len() - 1].parse().map_err(|_| anyhow::anyhow!("bad duration {v:?}"))?;
    Ok(n * unit)
}

/// Claims `paths` for `ws`, or renews them. Fails with `Blocked` if another workspace
/// holds an overlapping claim.
pub fn claim(s: &Store, ws: &str, paths: &[String], ttl: i64, intent: &str) -> Result<Vec<Claim>> {
    let paths = paths.iter().map(|p| normalize(p)).collect::<Result<Vec<_>>>()?;
    if ttl <= 0 {
        bail!("a claim needs a duration above 0, like --ttl 30m");
    }
    let _lock = s.lock(".claims")?;
    for h in active(s)?.iter().filter(|h| h.workspace != ws) {
        if let Some(p) = paths.iter().find(|p| overlaps(p, &h.claim.path)) {
            return Err(Blocked(format!(
                "{p} is claimed by {} for {} more: {} (pick other work, wait, or coordinate with them)",
                h.workspace,
                crate::cli::span(h.claim.until - now()),
                if h.claim.intent.is_empty() { "no intent given" } else { &h.claim.intent }
            ))
            .into());
        }
    }
    let t = now();
    let mut mine: Vec<Claim> = read(s, ws)?.into_iter().filter(|c| c.until > t && !paths.contains(&c.path)).collect();
    let new: Vec<Claim> = paths.into_iter().map(|path| Claim { path, intent: intent.into(), since: t, until: t + ttl }).collect();
    mine.extend(new.iter().cloned());
    write(s, ws, &mine)?;
    Ok(new)
}

/// Releases some claims of `ws` (all of them if `paths` is empty). Returns how many were released.
pub fn release(s: &Store, ws: &str, paths: &[String]) -> Result<usize> {
    let paths = paths.iter().map(|p| normalize(p)).collect::<Result<Vec<_>>>()?;
    let _lock = s.lock(".claims")?;
    let t = now();
    let (gone, kept): (Vec<Claim>, Vec<Claim>) = read(s, ws)?.into_iter().partition(|c| paths.is_empty() || paths.contains(&c.path));
    write(s, ws, &kept.into_iter().filter(|c| c.until > t).collect::<Vec<_>>())?;
    Ok(gone.into_iter().filter(|c| c.until > t).count())
}

/// Paths among `changed` that another workspace has claimed.
pub fn blocking<'a>(s: &Store, ws: &str, changed: impl Iterator<Item = &'a str>) -> Result<Vec<(String, Held)>> {
    let others: Vec<Held> = active(s)?.into_iter().filter(|h| h.workspace != ws).collect();
    Ok(changed.filter_map(|p| others.iter().find(|h| covers(&h.claim.path, p)).map(|h| (p.to_string(), h.clone()))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_cover_their_subtree_only() {
        assert!(covers("src/auth", "src/auth"));
        assert!(covers("src/auth", "src/auth/login.rs"));
        assert!(!covers("src/auth", "src/authz.rs"));
        assert!(overlaps("src/auth/login.rs", "src/auth"));
        assert!(!overlaps("src/a", "src/b"));
        assert_eq!(normalize("src/auth/**").unwrap(), "src/auth");
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert!(parse_duration("30").is_err());
    }
}
