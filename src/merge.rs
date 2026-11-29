//! Three-way merge: of text files (line based, like diff3) and of tree entries.

use crate::store::{Entry, Kind, Store};
use anyhow::Result;
use similar::{Algorithm, DiffOp, capture_diff_slices};

/// Replace `base[start..end]` with `lines`.
struct Hunk<'a> {
    start: usize,
    end: usize,
    lines: Vec<&'a str>,
}

fn hunks<'a>(base: &[&'a str], other: &[&'a str]) -> Vec<Hunk<'a>> {
    let mut out: Vec<Hunk> = vec![];
    for op in capture_diff_slices(Algorithm::Myers, base, other) {
        let (start, end, new) = match op {
            DiffOp::Equal { .. } => continue,
            DiffOp::Delete { old_index, old_len, .. } => (old_index, old_index + old_len, 0..0),
            DiffOp::Insert { old_index, new_index, new_len } => (old_index, old_index, new_index..new_index + new_len),
            DiffOp::Replace { old_index, old_len, new_index, new_len } => {
                (old_index, old_index + old_len, new_index..new_index + new_len)
            }
        };
        match out.last_mut() {
            Some(h) if h.end == start => {
                h.end = end;
                h.lines.extend(&other[new]);
            }
            _ => out.push(Hunk { start, end, lines: other[new].to_vec() }),
        }
    }
    out
}

const MARK_OURS: &str = "<<<<<<< yours\n";
const MARK_BASE: &str = "||||||| base (before both changes)\n";
const MARK_SEP: &str = "=======\n";
const MARK_THEIRS: &str = ">>>>>>> trunk\n";

/// Whether a file still holds conflict markers as fil writes them.
pub fn has_markers(data: &[u8]) -> bool {
    let text = String::from_utf8_lossy(data);
    text.lines().any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ") || l.starts_with("||||||| "))
}

/// Line-based three-way merge. Returns the text (with conflict markers if any) and whether it merged cleanly.
pub fn merge_text(base: &str, ours: &str, theirs: &str) -> (String, bool) {
    let b: Vec<&str> = base.split_inclusive('\n').collect();
    let o: Vec<&str> = ours.split_inclusive('\n').collect();
    let t: Vec<&str> = theirs.split_inclusive('\n').collect();
    let (ho, ht) = (hunks(&b, &o), hunks(&b, &t));
    let (mut out, mut clean, mut pos, mut i, mut j) = (String::new(), true, 0, 0, 0);
    while i < ho.len() || j < ht.len() {
        let start = ho.get(i).map_or(usize::MAX, |h| h.start).min(ht.get(j).map_or(usize::MAX, |h| h.start));
        let (i0, j0, mut end) = (i, j, start);
        // Grow the region while a hunk from either side touches it. Touching hunks conflict, as in git.
        loop {
            let before = (i, j);
            while let Some(h) = ho.get(i).filter(|h| h.start <= end) {
                end = end.max(h.end);
                i += 1;
            }
            while let Some(h) = ht.get(j).filter(|h| h.start <= end) {
                end = end.max(h.end);
                j += 1;
            }
            if (i, j) == before {
                break;
            }
        }
        let side = |hs: &[Hunk]| {
            let mut s = String::new();
            let mut p = start;
            for h in hs {
                s += &b[p..h.start].concat();
                s += &h.lines.concat();
                p = h.end;
            }
            s + &b[p..end].concat()
        };
        out += &b[pos..start].concat();
        let (x, y) = (side(&ho[i0..i]), side(&ht[j0..j]));
        if i == i0 || x == y {
            out += &y;
        } else if j == j0 {
            out += &x;
        } else {
            clean = false;
            // diff3 style: the base shows what each side changed, not just where they ended up.
            let base_text = b[start..end].concat();
            for (marker, text) in [(MARK_OURS, &x), (MARK_BASE, &base_text), (MARK_SEP, &y)] {
                out += marker;
                out += text;
                if !text.is_empty() && !text.ends_with('\n') {
                    out.push('\n');
                }
            }
            out += MARK_THEIRS;
        }
        pos = end;
    }
    out += &b[pos..].concat();
    (out, clean)
}

pub enum Merge {
    Clean(Option<Entry>),
    /// Unmerged; carries what the working copy should show (markers, or the surviving side).
    Conflict(Option<Entry>),
}

/// Merges one path. `None` means absent (deleted or never added).
pub fn merge_entry(s: &Store, base: Option<&Entry>, ours: Option<&Entry>, theirs: Option<&Entry>) -> Result<Merge> {
    if ours == theirs || theirs == base {
        return Ok(Merge::Clean(ours.cloned()));
    }
    if ours == base {
        return Ok(Merge::Clean(theirs.cloned()));
    }
    let (Some(o), Some(t)) = (ours, theirs) else {
        // Deleted on one side, changed on the other: keep the surviving version on disk.
        return Ok(Merge::Conflict(ours.or(theirs).cloned()));
    };
    let base_kind = base.map(|b| b.kind);
    let kind = match () {
        _ if o.kind == t.kind || base_kind == Some(t.kind) => o.kind,
        _ if base_kind == Some(o.kind) => t.kind,
        _ => return Ok(Merge::Conflict(Some(o.clone()))),
    };
    let base_blob = base.map(|b| b.blob.as_str());
    if o.blob == t.blob || base_blob == Some(&t.blob) {
        return Ok(Merge::Clean(Some(Entry { blob: o.blob.clone(), kind })));
    }
    if base_blob == Some(&o.blob) {
        return Ok(Merge::Clean(Some(Entry { blob: t.blob.clone(), kind })));
    }
    if matches!(kind, Kind::Symlink | Kind::Gitlink) {
        return Ok(Merge::Conflict(Some(o.clone())));
    }
    let text = |e: Option<&Entry>| -> Result<Option<String>> {
        Ok(match e {
            None => Some(String::new()),
            Some(e) => String::from_utf8(s.get(&e.blob)?).ok().filter(|t| !t.contains('\0')),
        })
    };
    let (Some(b), Some(x), Some(y)) = (text(base)?, text(ours)?, text(theirs)?) else {
        return Ok(Merge::Conflict(Some(o.clone()))); // binary
    };
    let (merged, clean) = merge_text(&b, &x, &y);
    let e = Some(Entry { blob: s.put(merged.as_bytes())?.0, kind });
    Ok(if clean { Merge::Clean(e) } else { Merge::Conflict(e) })
}

#[cfg(test)]
mod tests {
    use super::merge_text;

    const BASE: &str = "a\nb\nc\nd\ne\nf\n";

    #[test]
    fn separate_edits_merge() {
        assert_eq!(merge_text(BASE, "A\nb\nc\nd\ne\nf\n", "a\nb\nc\nd\ne\nF\n"), ("A\nb\nc\nd\ne\nF\n".into(), true));
        // insertions on both sides, deletion on one
        assert_eq!(merge_text(BASE, "a\nb\nc\nd\ne\nf\ng\n", "0\na\nb\nd\ne\nf\n"), ("0\na\nb\nd\ne\nf\ng\n".into(), true));
    }

    #[test]
    fn same_edit_on_both_sides_is_clean() {
        assert_eq!(merge_text(BASE, "a\nX\nc\nd\ne\nf\n", "a\nX\nc\nd\ne\nf\n"), ("a\nX\nc\nd\ne\nf\n".into(), true));
    }

    #[test]
    fn overlapping_and_touching_edits_conflict() {
        let (out, clean) = merge_text(BASE, "a\nOURS\nc\nd\ne\nf\n", "a\nTHEIRS\nc\nd\ne\nf\n");
        assert!(!clean);
        assert_eq!(out, "a\n<<<<<<< yours\nOURS\n||||||| base (before both changes)\nb\n=======\nTHEIRS\n>>>>>>> trunk\nc\nd\ne\nf\n");
        assert!(super::has_markers(out.as_bytes()) && !super::has_markers(b"a <<<<<<< b\n"));
        assert!(!merge_text(BASE, "a\nB\nc\nd\ne\nf\n", "a\nb\nC\nd\ne\nf\n").1);
        // both append at the end
        assert!(!merge_text(BASE, "a\nb\nc\nd\ne\nf\ng\n", "a\nb\nc\nd\ne\nf\nh\n").1);
    }

    #[test]
    fn missing_final_newline_keeps_markers_on_their_own_line() {
        let (out, clean) = merge_text("x", "y", "z");
        assert!(!clean);
        assert_eq!(out, "<<<<<<< yours\ny\n||||||| base (before both changes)\nx\n=======\nz\n>>>>>>> trunk\n");
    }
}
