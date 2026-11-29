//! Releases: a name on a landed changeset that never moves (ref `release.<name>`), with
//! notes made of the intents of everything that landed since the previous release.

use crate::store::{Hash, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::HashMap;

/// Ref prefix of releases. `Store::try_cas_refs` refuses to move or delete these refs.
pub const PREFIX: &str = "release.";

/// Notes list at most this many changesets (`more` says there were others).
const NOTES_MAX: usize = 1000;

#[derive(Serialize)]
pub struct Release {
    pub name: String,
    pub id: Hash,
    pub trunk: String,
    /// The previous release this one's notes start from, if any.
    pub since: Option<String>,
    /// The command `land --verify` ran on this exact changeset, if it did.
    pub verified: Option<String>,
    /// What landed since the previous release, newest first.
    pub notes: Vec<Note>,
    pub more: bool,
}

#[derive(Serialize)]
pub struct Note {
    pub id: Hash,
    pub author: String,
    pub time: i64,
    pub title: String,
    pub intent: Option<String>,
}

#[derive(Serialize)]
pub struct Listed {
    pub name: String,
    pub id: Hash,
    pub time: i64,
    pub title: String,
}

/// Names `rev` (default: the trunk's head) as release `name`. Only a changeset that is on the
/// trunk can be released, and a release name is never reused or moved.
pub fn create(s: &Store, name: &str, rev: Option<&str>, trunk: &str) -> Result<Release> {
    if name.is_empty() || name.starts_with('.') || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        bail!("invalid release name {name:?}: use letters, digits, `.`, `_` and `-`, like v1.2.0");
    }
    let head = s.get_ref(trunk)?.with_context(|| format!("{trunk} has no changesets yet: land something first"))?;
    let id = match rev {
        Some(r) => s.resolve(r)?,
        None => head.clone(),
    };
    if !s.is_ancestor(&id, &head)? {
        bail!("{} is not on {trunk}: only landed changesets can be released (`fil land` first)", rev.unwrap_or("@"));
    }
    let refname = format!("{PREFIX}{name}");
    if let Some(at) = s.get_ref(&refname)? {
        bail!("release {name} already exists at {}: releases never move, pick a new name", &at[..12]);
    }
    let released: HashMap<Hash, String> = list(s)?.into_iter().map(|r| (r.id, r.name)).collect();
    let (mut notes, mut since, mut next) = (vec![], None, Some(id.clone()));
    while let Some(h) = next {
        if let Some(prev) = released.get(&h) {
            since = Some(prev.clone());
            break;
        }
        if notes.len() == NOTES_MAX {
            break;
        }
        let cs = s.changeset(&h)?;
        next = cs.parents.first().cloned();
        let title = cs.message.lines().next().unwrap_or("").to_string();
        notes.push(Note { id: h, author: cs.author, time: cs.time, title, intent: cs.provenance.get("intent").cloned() });
    }
    let more = since.is_none() && notes.len() == NOTES_MAX;
    if !s.try_cas_ref(&refname, None, &id)? {
        bail!("release {name} was just created by someone else");
    }
    let verified = s.changeset(&id)?.provenance.get("verify.cmd").cloned();
    Ok(Release { name: name.into(), id, trunk: trunk.into(), since, verified, notes, more })
}

/// Every release, newest first.
pub fn list(s: &Store) -> Result<Vec<Listed>> {
    let mut out = vec![];
    for (r, id) in s.refs()? {
        let Some(name) = r.strip_prefix(PREFIX) else { continue };
        let cs = s.changeset(&id)?;
        let title = cs.message.lines().next().unwrap_or("").to_string();
        out.push(Listed { name: name.into(), id, time: cs.time, title });
    }
    out.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.name.cmp(&a.name)));
    Ok(out)
}
