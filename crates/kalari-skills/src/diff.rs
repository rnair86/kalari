//! Human-readable difference between two skill versions.

use std::collections::{BTreeMap, BTreeSet};

/// Longer files are reported without a line diff.
const MAX_DIFF_LINES: usize = 2000;

/// Added, removed and changed files, with changed lines marked `-` and `+`.
pub fn describe_changes(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> String {
    let paths: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    let mut out = String::new();
    for path in paths {
        let (status, before, after) = match (old.get(path), new.get(path)) {
            (Some(a), Some(b)) if a == b => continue,
            (Some(a), Some(b)) => ("changed", a.as_slice(), b.as_slice()),
            (None, Some(b)) => ("added", &[][..], b.as_slice()),
            (Some(a), None) => ("removed", a.as_slice(), &[][..]),
            (None, None) => continue,
        };
        out.push_str(&format!("{status}: {path}\n"));
        match (std::str::from_utf8(before), std::str::from_utf8(after)) {
            (Ok(before), Ok(after)) => push_lines(&mut out, before, after),
            _ => out.push_str("  (binary file)\n"),
        }
    }
    out
}

/// Line diff from the longest common subsequence.
fn push_lines(out: &mut String, before: &str, after: &str) {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    if a.len() > MAX_DIFF_LINES || b.len() > MAX_DIFF_LINES {
        out.push_str("  (too long to diff)\n");
        return;
    }
    let mut common = vec![vec![0u16; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if j == b.len() || (i < a.len() && common[i + 1][j] >= common[i][j + 1]) {
            out.push_str(&format!("  - {}\n", a[i]));
            i += 1;
        } else {
            out.push_str(&format!("  + {}\n", b[j]));
            j += 1;
        }
    }
}
