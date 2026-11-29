//! `fil why <path> [line]`: which changeset wrote this line, and why — its intent and the
//! part of the agent's transcript (`commit --trace`) that talks about the file.
//!
//! `fil blame <path>`: the same for every line at once.
//!
//! Attribution follows first parents, like `log` (a merge is credited with what it brought in).
//! The versions of a file come from the per-path history index (`Store::path_history`).

use crate::store::{Changeset, Entry, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use similar::{Algorithm, DiffOp, capture_diff_slices};
use std::collections::BTreeMap;

/// Trace lines shown by `why`, each cut to `EXCERPT_CHARS`.
const EXCERPT_LINES: usize = 8;
const EXCERPT_CHARS: usize = 300;

#[derive(Serialize)]
pub struct Why {
    pub id: String,
    pub author: String,
    pub time: i64,
    pub title: String,
    pub message: String,
    pub intent: Option<String>,
    pub provenance: BTreeMap<String, String>,
    pub path: String,
    /// The line's number in that changeset (it may have moved since).
    pub line: Option<usize>,
    /// False when the line is only in a working copy so far.
    pub committed: bool,
    pub trace: Option<String>,
    /// Trace lines that mention the file.
    pub excerpt: Vec<String>,
}

pub fn why(s: &Store, rev: &str, path: &str, line: Option<usize>, working_copy: Option<&str>) -> Result<Why> {
    let (id, cs, line_in) = match line {
        None => {
            let (id, cs, _) = newest(&mut versions(s, rev, path)?, path)?;
            (id, cs, None) // the last change is the answer
        }
        Some(l) => {
            let (mut read, origins) = follow(s, rev, path, Some(l))?;
            let (v, n) = origins[l - 1].context("line not followed")?;
            let (id, cs) = read.swap_remove(v);
            (id, cs, Some(n))
        }
    };
    let trace = cs.provenance.get("trace").cloned();
    let excerpt = match &trace {
        Some(t) => excerpt(&String::from_utf8_lossy(&s.get(t)?), path),
        None => vec![],
    };
    Ok(Why {
        committed: working_copy != Some(id.as_str()),
        id,
        author: cs.author.clone(),
        time: cs.time,
        title: title(&cs),
        message: cs.message.clone(),
        intent: cs.provenance.get("intent").cloned(),
        provenance: cs.provenance.clone(),
        path: path.into(),
        line: line_in,
        trace,
        excerpt,
    })
}

/// Consecutive lines written by the same changeset.
#[derive(Serialize)]
pub struct Range {
    pub start: usize,
    pub end: usize,
    pub id: String,
    pub author: String,
    pub time: i64,
    pub title: String,
    pub intent: Option<String>,
    /// False when the lines are only in a working copy so far.
    pub committed: bool,
}

#[derive(Serialize)]
pub struct Blame {
    pub path: String,
    pub lines: usize,
    pub ranges: Vec<Range>,
}

/// `fil blame <path>`: which changeset wrote each line, as ranges of lines.
pub fn blame(s: &Store, rev: &str, path: &str, working_copy: Option<&str>) -> Result<Blame> {
    let (read, origins) = follow(s, rev, path, None)?;
    let mut ranges: Vec<Range> = vec![];
    for (i, o) in origins.iter().enumerate() {
        let (id, cs) = &read[o.context("line not followed")?.0];
        match ranges.last_mut() {
            Some(r) if r.id == *id && r.end == i => r.end = i + 1,
            _ => ranges.push(Range {
                start: i + 1,
                end: i + 1,
                id: id.clone(),
                author: cs.author.clone(),
                time: cs.time,
                title: title(cs),
                intent: cs.provenance.get("intent").cloned(),
                committed: working_copy != Some(id.as_str()),
            }),
        }
    }
    Ok(Blame { path: path.into(), lines: origins.len(), ranges })
}

fn title(cs: &Changeset) -> String {
    cs.message.lines().next().unwrap_or("").to_string()
}

type Version = (String, Changeset, Option<Entry>);

/// Versions of the file, newest first, read as needed: every changeset on the first-parent
/// chain that changed it (from the per-path history index), with its new entry.
fn versions<'a>(s: &'a Store, rev: &str, path: &'a str) -> Result<impl Iterator<Item = Result<Version>> + 'a> {
    Ok(s.path_history(rev, path)?.into_iter().filter_map(move |id| match s.changeset(&id) {
        Ok(cs) => cs.changes.get(path).cloned().map(|e| Ok((id, cs, e))), // None: a file under `path`, not `path` itself
        Err(e) => Some(Err(e)),
    }))
}

fn newest(vs: &mut impl Iterator<Item = Result<Version>>, path: &str) -> Result<(String, Changeset, Entry)> {
    let Some((id, cs, e)) = vs.next().transpose()? else { bail!("{path} has no history at this revision") };
    let e = e.with_context(|| format!("{path} is deleted at this revision"))?;
    Ok((id, cs, e))
}

fn lines(s: &Store, e: Option<&Entry>) -> Result<Vec<String>> {
    let Some(e) = e else { return Ok(vec![]) };
    let text = String::from_utf8(s.get(&e.blob)?).ok().filter(|t| !t.contains('\0')).context("binary file: no line to attribute")?;
    Ok(text.split_inclusive('\n').map(String::from).collect())
}

/// Follows the lines of the newest version (all of them, or only line `only`) back through each
/// change to the one that wrote them. Returns the versions read, newest first, and for each line
/// of the newest version (`None` if not followed): the index of the version that wrote it, and
/// its number there (it may have moved since).
#[allow(clippy::type_complexity)]
fn follow(s: &Store, rev: &str, path: &str, only: Option<usize>) -> Result<(Vec<(String, Changeset)>, Vec<Option<(usize, usize)>>)> {
    let mut vs = versions(s, rev, path)?;
    let (id, cs, e) = newest(&mut vs, path)?;
    let mut new = lines(s, Some(&e))?;
    let mut origins = vec![None; new.len()];
    // (line in the newest version, line in the version being read), 0-based
    let mut track: Vec<(usize, usize)> = match only {
        Some(l) if l == 0 || l > new.len() => bail!("{path} has {} lines", new.len()),
        Some(l) => vec![(l - 1, l - 1)],
        None => (0..new.len()).map(|i| (i, i)).collect(),
    };
    let mut read = vec![(id, cs)];
    while !track.is_empty() {
        let older = vs.next().transpose()?;
        let old = lines(s, older.as_ref().and_then(|v| v.2.as_ref()))?; // none older: created here
        let map = older_lines(&old, &new);
        let at = read.len() - 1;
        track.retain_mut(|(first, cur)| match map[*cur] {
            Some(o) => {
                *cur = o;
                true
            }
            None => {
                origins[*first] = Some((at, *cur + 1));
                false
            }
        });
        let Some((id, cs, _)) = older else { break };
        read.push((id, cs));
        new = old;
    }
    Ok((read, origins))
}

/// For each line of `new`, where it was in `old` (0-based), or `None` if this change wrote it.
fn older_lines(old: &[String], new: &[String]) -> Vec<Option<usize>> {
    let mut map = vec![None; new.len()];
    for op in capture_diff_slices(Algorithm::Myers, old, new) {
        if let DiffOp::Equal { old_index, new_index, len } = op {
            for k in 0..len {
                map[new_index + k] = Some(old_index + k);
            }
        }
    }
    map
}

/// Trace lines that mention the file (by path, else by name).
fn excerpt(trace: &str, path: &str) -> Vec<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let hits = |needle: &str| -> Vec<String> {
        trace
            .lines()
            .filter(|l| l.contains(needle))
            .take(EXCERPT_LINES)
            .map(|l| if l.chars().count() > EXCERPT_CHARS { format!("{}…", l.chars().take(EXCERPT_CHARS).collect::<String>()) } else { l.to_string() })
            .collect()
    };
    let by_path = hits(path);
    if by_path.is_empty() { hits(name) } else { by_path }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split_inclusive('\n').map(String::from).collect()
    }

    #[test]
    fn follows_lines_through_edits() {
        let (old, new) = (v("a\nb\nc\n"), v("top\na\nB\nc\n"));
        // inserted here, moved down by one, rewritten here, unchanged
        assert_eq!(older_lines(&old, &new), [None, Some(0), None, Some(2)]);
        assert_eq!(older_lines(&[], &v("x\n")), [None], "file created here");
    }

    #[test]
    fn excerpts_lines_about_the_file() {
        let t = "{\"tool\":\"edit\",\"file\":\"src/auth/login.rs\"}\nunrelated\nI changed login.rs because…\n";
        assert_eq!(excerpt(t, "src/auth/login.rs"), ["{\"tool\":\"edit\",\"file\":\"src/auth/login.rs\"}"]);
        assert_eq!(excerpt("see login.rs\n", "src/auth/login.rs"), ["see login.rs"]);
        assert!(excerpt(&"x".repeat(1000), "x")[0].ends_with('…'));
    }
}
