//! `fil why <path> [line]`: which changeset wrote this line, and why — its intent and the
//! part of the agent's transcript (`commit --trace`) that talks about the file.
//!
//! Attribution follows first parents, like `log` (a merge is credited with what it brought in).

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

// shortcut: walks the whole first-parent history each time; a per-path history index (P4) makes it fast on big repos.
pub fn why(s: &Store, rev: &str, path: &str, line: Option<usize>, working_copy: Option<&str>) -> Result<Why> {
    // Versions of the file, newest first: every changeset on the chain that changed it.
    let mut versions: Vec<(String, Changeset, Option<Entry>)> = vec![];
    let mut cur = Some(rev.to_string());
    while let Some(id) = cur {
        let cs = s.changeset(&id)?;
        cur = cs.parents.first().cloned();
        if let Some(e) = cs.changes.get(path).cloned() {
            let done = line.is_none();
            versions.push((id, cs, e));
            if done {
                break; // the last change is the answer
            }
        }
    }
    match versions.first() {
        None => bail!("{path} has no history at this revision"),
        Some((_, _, None)) => bail!("{path} is deleted at this revision"),
        _ => {}
    }
    let lines = |e: &Option<Entry>| -> Result<Vec<String>> {
        let Some(e) = e else { return Ok(vec![]) };
        let text = String::from_utf8(s.get(&e.blob)?).ok().filter(|t| !t.contains('\0')).context("binary file: no line to attribute")?;
        Ok(text.split_inclusive('\n').map(String::from).collect())
    };
    let (mut at, mut line_in) = (0, line);
    if let Some(mut l) = line {
        let newest = lines(&versions[0].2)?;
        if l == 0 || l > newest.len() {
            bail!("{path} has {} lines", newest.len());
        }
        // Follow the line back through each change until the change that wrote it.
        for i in 0..versions.len() {
            let new = lines(&versions[i].2)?;
            let old = match versions.get(i + 1) {
                Some(v) => lines(&v.2)?,
                None => vec![], // created here
            };
            match older_line(&old, &new, l) {
                Some(o) => l = o,
                None => {
                    at = i;
                    break;
                }
            }
        }
        line_in = Some(l);
    }
    let (id, cs, _) = &versions[at];
    let trace = cs.provenance.get("trace").cloned();
    let excerpt = match &trace {
        Some(t) => excerpt(&String::from_utf8_lossy(&s.get(t)?), path),
        None => vec![],
    };
    Ok(Why {
        id: id.clone(),
        author: cs.author.clone(),
        time: cs.time,
        title: cs.message.lines().next().unwrap_or("").to_string(),
        message: cs.message.clone(),
        intent: cs.provenance.get("intent").cloned(),
        provenance: cs.provenance.clone(),
        path: path.into(),
        line: line_in,
        committed: working_copy != Some(id.as_str()),
        trace,
        excerpt,
    })
}

/// Where line `l` (1-based) of `new` was in `old`, or `None` if this change wrote it.
fn older_line(old: &[String], new: &[String], l: usize) -> Option<usize> {
    let i = l - 1;
    for op in capture_diff_slices(Algorithm::Myers, old, new) {
        match op {
            DiffOp::Equal { old_index, new_index, len } if (new_index..new_index + len).contains(&i) => return Some(old_index + (i - new_index) + 1),
            DiffOp::Insert { new_index, new_len, .. } | DiffOp::Replace { new_index, new_len, .. } if (new_index..new_index + new_len).contains(&i) => return None,
            _ => {}
        }
    }
    None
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
        assert_eq!(older_line(&old, &new, 1), None, "inserted here");
        assert_eq!(older_line(&old, &new, 2), Some(1), "moved down by one");
        assert_eq!(older_line(&old, &new, 3), None, "rewritten here");
        assert_eq!(older_line(&old, &new, 4), Some(3));
        assert_eq!(older_line(&[], &v("x\n"), 1), None, "file created here");
    }

    #[test]
    fn excerpts_lines_about_the_file() {
        let t = "{\"tool\":\"edit\",\"file\":\"src/auth/login.rs\"}\nunrelated\nI changed login.rs because…\n";
        assert_eq!(excerpt(t, "src/auth/login.rs"), ["{\"tool\":\"edit\",\"file\":\"src/auth/login.rs\"}"]);
        assert_eq!(excerpt("see login.rs\n", "src/auth/login.rs"), ["see login.rs"]);
        assert!(excerpt(&"x".repeat(1000), "x")[0].ends_with('…'));
    }
}
