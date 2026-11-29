//! # Pulse — coloured unified diff renderer
//!
//! Wraps [`similar::TextDiff`] in a compact, three-line-context diff card:
//! green `+` additions, red `-` deletions and dimmed grey context lines.

use similar::{ChangeTag, TextDiff};
use std::sync::{OnceLock, RwLock};

use super::{accent, accent_bold, dim, err_text, ok, terminal_width};

static LAST_DIFF: OnceLock<RwLock<Option<(String, String)>>> = OnceLock::new();

/// Persist the most recent file diff so `/diff` or `Ctrl+O` can display it.
pub fn store_last_diff(path: &str, full_diff: &str) {
    let lock = LAST_DIFF.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = Some((path.to_string(), full_diff.to_string()));
    }
}

/// Retrieve the last recorded diff tuple: `(path, formatted_diff)`.
pub fn get_last_diff() -> Option<(String, String)> {
    let lock = LAST_DIFF.get_or_init(|| RwLock::new(None));
    lock.read().ok().and_then(|guard| guard.clone())
}

/// Print a unified diff with three lines of surrounding context.
///
/// Returns `(added, removed)` line counts.
#[allow(dead_code)]
pub fn print_diff(path: &str, old: &str, new: &str) -> (usize, usize) {
    let (rendered, added, removed) = format_diff(path, old, new);
    store_last_diff(path, &rendered);
    print!("{rendered}");
    (added, removed)
}

/// Print a compact diff card with at most 8 lines of changed preview.
pub fn print_compact_diff(path: &str, old: &str, new: &str) -> (usize, usize) {
    let (full_rendered, added, removed) = format_diff(path, old, new);
    store_last_diff(path, &full_rendered);
    let (compact_card, _, _) = format_compact_diff_card(path, old, new, 8);
    print!("{compact_card}");
    (added, removed)
}

/// Render a compact diff preview card capped at `max_lines` changes inside a rounded cyan border box.
pub fn format_compact_diff_card(
    path: &str,
    old: &str,
    new: &str,
    max_lines: usize,
) -> (String, usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let changes: Vec<_> = diff.iter_all_changes().collect();
    let total = changes.len();

    let radius = 2usize;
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
    for change in &changes {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }

    let width = 68.min(terminal_width().saturating_sub(4)).max(44);
    let inner_width = width.saturating_sub(4);
    let mut rendered = String::new();

    let header_label = format!("╭─ {} (+{} / -{}) ", path, added, removed);
    let dashes = width.saturating_sub(header_label.chars().count() + 1).max(2);
    rendered.push_str(&format!(
        "{}{}{}\n",
        accent_bold(&header_label),
        accent(&"─".repeat(dashes)),
        accent_bold("╮")
    ));

    let mut shown_changes = 0usize;
    let mut overflow_changes = 0usize;
    let mut last_shown: Option<usize> = None;

    for (i, change) in changes.iter().enumerate() {
        if !visible[i] {
            continue;
        }

        if change.tag() != ChangeTag::Equal {
            if shown_changes >= max_lines {
                overflow_changes += 1;
                continue;
            }
            shown_changes += 1;
        } else if shown_changes >= max_lines {
            continue;
        }

        if let Some(prev) = last_shown {
            if i > prev + 1 {
                let ellipsis = "  ⋮";
                let pad = inner_width.saturating_sub(ellipsis.chars().count());
                rendered.push_str(&format!(
                    "{}  {}{}{}\n",
                    accent_bold("│"),
                    dim(ellipsis),
                    " ".repeat(pad),
                    accent_bold("│")
                ));
            }
        }
        last_shown = Some(i);

        let raw_text = change.value().trim_end_matches(['\n', '\r']);
        let truncated = if raw_text.chars().count() > inner_width.saturating_sub(4) {
            let take_len = inner_width.saturating_sub(5);
            let mut s: String = raw_text.chars().take(take_len).collect();
            s.push('…');
            s
        } else {
            raw_text.to_string()
        };

        let styled_text = match change.tag() {
            ChangeTag::Insert => ok(&format!("+ {truncated}")),
            ChangeTag::Delete => err_text(&format!("- {truncated}")),
            ChangeTag::Equal => dim(&format!("  {truncated}")),
        };

        let visible_len = 2 + truncated.chars().count();
        let pad = inner_width.saturating_sub(visible_len);
        rendered.push_str(&format!(
            "{}  {}{}{}\n",
            accent_bold("│"),
            styled_text,
            " ".repeat(pad),
            accent_bold("│")
        ));
    }

    if overflow_changes > 0 {
        let note = format!("⋮ (+{overflow_changes} more lines, use /diff or Ctrl+O to inspect)");
        let note_styled = dim(&note);
        let pad = inner_width.saturating_sub(note.chars().count());
        rendered.push_str(&format!(
            "{}  {}{}{}\n",
            accent_bold("│"),
            note_styled,
            " ".repeat(pad),
            accent_bold("│")
        ));
    }

    rendered.push_str(&format!(
        "{}{}\n",
        accent_bold("╰"),
        accent(&"─".repeat(width.saturating_sub(1)))
    ));

    (rendered, added, removed)
}

/// Render a unified diff without choosing an output stream.
pub fn format_diff(path: &str, old: &str, new: &str) -> (String, usize, usize) {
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
    let mut rendered = String::new();

    rendered.push_str(&format!("{}\n", accent_bold(&format!("  ┌ {path}"))));
    for (i, change) in changes.iter().enumerate() {
        if !visible[i] {
            continue;
        }
        if let Some(prev) = last_shown {
            if i > prev + 1 {
                rendered.push_str(&format!("{}\n", dim("  ⋮")));
            }
        }
        last_shown = Some(i);

        let text = change.value().trim_end_matches(['\n', '\r']);
        match change.tag() {
            ChangeTag::Insert => {
                added += 1;
                rendered.push_str(&format!("{}\n", ok(&format!("  +{text}"))));
            }
            ChangeTag::Delete => {
                removed += 1;
                rendered.push_str(&format!("{}\n", err_text(&format!("  -{text}"))));
            }
            ChangeTag::Equal => {
                rendered.push_str(&format!("{}\n", dim(&format!("   {text}"))));
            }
        }
    }
    rendered.push_str(&format!("{}\n", accent("  └")));

    (rendered, added, removed)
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

    #[test]
    fn compact_diff_card_bounds_lines_and_shows_overflow() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = "1\na\nb\nc\nd\ne\nf\ng\nh\ni\nj\n10\n";
        let (card, added, removed) = format_compact_diff_card("test.rs", old, new, 5);
        assert_eq!(added, 10);
        assert_eq!(removed, 8);
        assert!(card.contains("test.rs"));
        assert!(card.contains("╭─"));
        assert!(card.contains("╰"));
        assert!(card.contains("more lines"));
    }
}
