//! `fil review`: what landed on a trunk recently, riskiest first, with the reasons,
//! so a human reviews intent and risk instead of every line.
//!
//! Sensitive paths are listed in `.filreview` at the tip of the trunk (one path prefix per line).

use crate::store::{Entry, Kind, Store, apply};
use anyhow::Result;
use serde::Serialize;
use similar::{ChangeTag, TextDiff};
use std::collections::BTreeMap;

#[derive(Serialize)]
pub struct Item {
    pub id: String,
    pub author: String,
    pub workspace: Option<String>,
    pub time: i64,
    pub title: String,
    pub intent: Option<String>,
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    pub score: u32,
    pub risk: &'static str,
    pub reasons: Vec<String>,
}

#[derive(Serialize)]
pub struct Review {
    pub trunk: String,
    pub since: i64,
    pub changesets: Vec<Item>,
    pub by_author: BTreeMap<String, usize>,
}

pub fn review(s: &Store, trunk: &str, since: i64) -> Result<Review> {
    let mut chain = vec![];
    let mut cur = s.get_ref(trunk)?;
    while let Some(id) = cur {
        let cs = s.changeset(&id)?;
        if cs.time < since {
            break;
        }
        cur = cs.parents.first().cloned();
        chain.push((id, cs));
    }
    chain.reverse();
    let sensitive: Vec<String> = match chain.last() {
        Some((tip, _)) => match s.tree(tip)?.get(".filreview") {
            Some(e) => String::from_utf8_lossy(&s.get(&e.blob)?)
                .lines()
                .map(|l| l.trim().trim_end_matches('/').to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect(),
            None => vec![],
        },
        None => vec![],
    };

    let mut tree = s.tree_of(chain.first().and_then(|(_, c)| c.parents.first()).map(String::as_str))?;
    let mut items = vec![];
    let mut by_author = BTreeMap::new();
    for (id, cs) in &chain {
        let (mut added, mut removed, mut deleted, mut binary) = (0, 0, 0, 0);
        let (mut score, mut reasons) = (0u32, vec![]);
        let mut hit: Vec<&str> = vec![];
        for (path, new) in &cs.changes {
            let old = tree.get(path);
            match line_counts(s, old, new.as_ref())? {
                Some((a, r)) => (added, removed) = (added + a, removed + r),
                None => binary += 1,
            }
            if new.is_none() {
                deleted += 1;
            }
            if let Some(prefix) = sensitive.iter().find(|x| path == *x || path.strip_prefix(x.as_str()).is_some_and(|r| r.starts_with('/')))
                && !hit.contains(&prefix.as_str())
            {
                hit.push(prefix);
                score += 5;
                reasons.push(format!("touches sensitive path {prefix}/"));
            }
            if new.as_ref().is_some_and(|n| n.kind == Kind::Exec) && old.is_none_or(|o| o.kind != Kind::Exec) {
                score += 2;
                reasons.push(format!("makes {path} executable"));
            }
        }
        if cs.changes.contains_key(".filsecrets") {
            score += 5;
            reasons.push("changes the secrets allowlist (.filsecrets)".into());
        }
        if let Some(paths) = cs.provenance.get("conflicts") {
            score += 3;
            reasons.push(format!("resolves merge conflicts in {paths}"));
        }
        if deleted > 0 {
            score += 2;
            reasons.push(format!("deletes {deleted} file(s)"));
        }
        let lines = added + removed;
        if lines > 500 {
            score += 3;
            reasons.push(format!("large change: {lines} lines"));
        } else if lines > 150 {
            score += 1;
            reasons.push(format!("medium change: {lines} lines"));
        }
        if binary > 0 {
            score += 1;
            reasons.push(format!("{binary} binary file(s)"));
        }
        apply(&mut tree, &cs.changes);
        *by_author.entry(cs.author.clone()).or_insert(0) += 1;
        items.push(Item {
            id: id.clone(),
            author: cs.author.clone(),
            workspace: cs.provenance.get("workspace").cloned(),
            time: cs.time,
            title: cs.message.lines().next().unwrap_or("").to_string(),
            intent: cs.provenance.get("intent").cloned(),
            files: cs.changes.len(),
            added,
            removed,
            score,
            risk: match score {
                5.. => "high",
                2..5 => "medium",
                _ => "low",
            },
            reasons,
        });
    }
    items.sort_by(|a, b| b.score.cmp(&a.score).then(b.time.cmp(&a.time)));
    Ok(Review { trunk: trunk.into(), since, changesets: items, by_author })
}

/// Lines added and removed, or `None` for binary content.
pub fn line_counts(s: &Store, old: Option<&Entry>, new: Option<&Entry>) -> Result<Option<(usize, usize)>> {
    let read = |e: Option<&Entry>| -> Result<Vec<u8>> { Ok(e.map(|e| s.get(&e.blob)).transpose()?.unwrap_or_default()) };
    let (a, b) = (read(old)?, read(new)?);
    let (Ok(x), Ok(y)) = (std::str::from_utf8(&a), std::str::from_utf8(&b)) else { return Ok(None) };
    if x.contains('\0') || y.contains('\0') {
        return Ok(None);
    }
    let (mut add, mut del) = (0, 0);
    for c in TextDiff::from_lines(x, y).iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => add += 1,
            ChangeTag::Delete => del += 1,
            ChangeTag::Equal => {}
        }
    }
    Ok(Some((add, del)))
}

/// "24h", "7d", "30m", "all", or a unix timestamp.
pub fn parse_since(v: &str, now: i64) -> Result<i64> {
    if v == "all" {
        return Ok(0);
    }
    let unit = match v.chars().last() {
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => return Ok(v.parse().map_err(|_| anyhow::anyhow!("bad --since {v:?}: use 30m, 24h, 7d, all or a timestamp"))?),
    };
    let n: i64 = v[..v.len() - 1].parse().map_err(|_| anyhow::anyhow!("bad --since {v:?}"))?;
    Ok(now - n * unit)
}
