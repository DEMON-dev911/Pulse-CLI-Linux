//! # Pulse — coloured unified diff renderer
//!
//! Wraps [`similar::TextDiff`] in a compact, three-line-context diff card:
//! green `+` additions, red `-` deletions and dimmed grey context lines.

use similar::{ChangeTag, TextDiff};

use super::{accent, accent_bold, dim, err_text, ok};

/// Print a unified diff with three lines of surrounding context.
///
/// Returns `(added, removed)` line counts.
pub fn print_diff(path: &str, old: &str, new: &str) -> (usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let changes: Vec<_> = diff.iter_all_changes().collect();
    let total = changes.len();

    // Two-pass visibility: a line is shown when it (or a neighbour within the
    // context radius) changed.
    let radius = 3usize;
    let mut visible = vec![false; total];
    for (i, change) in changes.iter().enumerate() {
        if change.tag() != ChangeTag::Equal {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius).min(total.saturating_sub(1));
            for slot in visible.iter_mut().take(hi + 1).skip(lo) {
                *slot = true;
            }
        }
    }

    let mut added = 0usize;
    let mut removed = 0usize;
    let mut last_shown: Option<usize> = None;

    println!("{}", accent_bold(&format!("  ┌ {path}")));
    for (i, change) in changes.iter().enumerate() {
        if !visible[i] {
            continue;
        }
        if let Some(prev) = last_shown {
            if i > prev + 1 {
                println!("{}", dim("  ⋮"));
            }
        }
        last_shown = Some(i);

        let text = change.value().trim_end_matches(['\n', '\r']);
        match change.tag() {
            ChangeTag::Insert => {
                added += 1;
                println!("{}", ok(&format!("  +{text}")));
            }
            ChangeTag::Delete => {
                removed += 1;
                println!("{}", err_text(&format!("  -{text}")));
            }
            ChangeTag::Equal => {
                println!("{}", dim(&format!("   {text}")));
            }
        }
    }
    println!("{}", accent("  └"));

    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_added_and_removed_lines() {
        // Colour is disabled under `cargo test` (stdout is not a terminal), so
        // this exercises the pure accounting path.
        let (added, removed) = print_diff("demo.txt", "a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(added, 2);
        assert_eq!(removed, 1);
    }
}
