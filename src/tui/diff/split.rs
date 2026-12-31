//! Pair a hunk's unified line list into side-by-side rows.

use crate::git::diff::{DiffHunk, DiffLine};
use similar::ChangeTag;

/// One row of a split diff. `left` is the old side, `right` the new side;
/// either is `None` where that side has no line for this row.
pub struct SplitRow<'a> {
    pub left: Option<&'a DiffLine>,
    pub right: Option<&'a DiffLine>,
}

fn flush<'a>(
    rows: &mut Vec<SplitRow<'a>>,
    dels: &mut Vec<&'a DiffLine>,
    adds: &mut Vec<&'a DiffLine>,
) {
    let n = dels.len().max(adds.len());
    for k in 0..n {
        rows.push(SplitRow {
            left: dels.get(k).copied(),
            right: adds.get(k).copied(),
        });
    }
    dels.clear();
    adds.clear();
}

/// Pair `hunk.lines` into side-by-side rows. A maximal run of non-equal
/// lines is one change block: its deletions and additions are zipped
/// index-by-index, surplus lines get a `None` placeholder opposite them.
pub fn build_split_rows(hunk: &DiffHunk) -> Vec<SplitRow<'_>> {
    let mut rows: Vec<SplitRow> = Vec::new();
    let mut dels: Vec<&DiffLine> = Vec::new();
    let mut adds: Vec<&DiffLine> = Vec::new();

    for line in &hunk.lines {
        match line.tag {
            ChangeTag::Equal => {
                flush(&mut rows, &mut dels, &mut adds);
                rows.push(SplitRow {
                    left: Some(line),
                    right: Some(line),
                });
            }
            ChangeTag::Delete => dels.push(line),
            ChangeTag::Insert => adds.push(line),
        }
    }
    flush(&mut rows, &mut dels, &mut adds);
    rows
}
