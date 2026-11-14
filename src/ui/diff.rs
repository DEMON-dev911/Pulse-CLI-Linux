//! # Pulse — framed, coloured unified diff renderer.

use similar::{ChangeTag, TextDiff};
use unicode_width::UnicodeWidthStr;

use super::{
    bottom_border, colors_enabled, surface_line, terminal_width, top_border, truncate_cells, CORAL,
    CYAN, EMERALD, MUTED,
};

/// Print a unified diff with three lines of surrounding context.
///
/// Returns `(added, removed)` line counts.
pub fn print_diff(path: &str, old: &str, new: &str) -> (usize, usize) {
    let (rendered, added, removed) = format_diff(path, old, new);
    print!("{rendered}");
    (added, removed)
}

/// Render a unified diff card without choosing an output stream.
pub fn format_diff(path: &str, old: &str, new: &str) -> (String, usize, usize) {
    let changes: Vec<_> = TextDiff::from_lines(old, new).iter_all_changes().collect();
    let total = changes.len();
    let radius = 3usize;
    let mut visible = vec![false; total];
    for (index, change) in changes.iter().enumerate() {
        if change.tag() != ChangeTag::Equal {
            let lo = index.saturating_sub(radius);
            let hi = (index + radius).min(total.saturating_sub(1));
            for slot in visible.iter_mut().take(hi + 1).skip(lo) {
                *slot = true;
            }
        }
    }

    let width = terminal_width();
    let inner_width = width.saturating_sub(2);
    let line_number_width = old
        .lines()
        .count()
        .max(new.lines().count())
        .max(1)
        .to_string()
        .len()
        .max(2);
    let code_width = inner_width.saturating_sub(line_number_width + 5);
    let mut rendered = String::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    let mut last_shown: Option<usize> = None;

    rendered.push_str(&top_border(width));
    rendered.push('\n');
    let header = format!("  {}", truncate_cells(path, inner_width.saturating_sub(2)));
    let header_width = UnicodeWidthStr::width(header.as_str());
    rendered.push_str(&surface_line(
        &paint_if_enabled(&header, CYAN),
        header_width,
        width,
    ));
    rendered.push('\n');

    for (index, change) in changes.iter().enumerate() {
        let tag = change.tag();
        let line_number = match tag {
            ChangeTag::Insert => new_line,
            ChangeTag::Delete | ChangeTag::Equal => old_line,
        };
        let text = change.value().trim_end_matches(['\n', '\r']);
        let text = truncate_cells(text, code_width);

        match tag {
            ChangeTag::Insert => {
                added += 1;
                new_line += 1;
            }
            ChangeTag::Delete => {
                removed += 1;
                old_line += 1;
            }
            ChangeTag::Equal => {
                old_line += 1;
                new_line += 1;
            }
        }

        if !visible[index] {
            continue;
        }
        if let Some(previous) = last_shown {
            if index > previous + 1 {
                let gap = "  ⋮";
                rendered.push_str(&surface_line(
                    &paint_if_enabled(gap, MUTED),
                    UnicodeWidthStr::width(gap),
                    width,
                ));
                rendered.push('\n');
            }
        }
        last_shown = Some(index);

        let (marker, marker_color) = match tag {
            ChangeTag::Insert => ("+", EMERALD),
            ChangeTag::Delete => ("-", CORAL),
            ChangeTag::Equal => (" ", MUTED),
        };
        let number = format!("{line_number:>line_number_width$}");
        let source = syntax_tint(&text);
        let plain_width = line_number_width + 3 + UnicodeWidthStr::width(text.as_str());
        let line = format!(
            "{} {} {}",
            paint_if_enabled(&number, MUTED),
            paint_if_enabled(marker, marker_color),
            source
        );
        rendered.push_str(&surface_line(&line, plain_width, width));
        rendered.push('\n');
    }
    rendered.push_str(&bottom_border(width));
    rendered.push('\n');

    (rendered, added, removed)
}

/// Print a Git unified diff as one framed card per file.
pub fn print_git_diff(diff: &str) {
    print!("{}", format_git_diff(diff));
}

/// Render the file sections of a Git unified diff in numbered cards.
pub fn format_git_diff(diff: &str) -> String {
    let mut rendered = String::new();
    let mut path = String::new();
    let mut rows = Vec::new();
    let mut old_line = 1usize;
    let mut new_line = 1usize;

    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            append_git_card(&mut rendered, &path, &rows);
            rows.clear();
            path = header
                .split_once(" b/")
                .map(|(_, path)| path.to_string())
                .unwrap_or_else(|| header.to_string());
            old_line = 1;
            new_line = 1;
        } else if let Some(header) = line.strip_prefix("+++ ") {
            if let Some(file_path) = header.strip_prefix("b/") {
                path = file_path.to_string();
            }
        } else if line.starts_with("--- ") {
        } else if line.starts_with("@@ ") {
            if let Some((old, new)) = parse_hunk_start(line) {
                old_line = old;
                new_line = new;
            }
        } else if let Some(text) = line.strip_prefix(' ') {
            rows.push((old_line, ' ', text.to_string()));
            old_line += 1;
            new_line += 1;
        } else if let Some(text) = line.strip_prefix('-') {
            rows.push((old_line, '-', text.to_string()));
            old_line += 1;
        } else if let Some(text) = line.strip_prefix('+') {
            rows.push((new_line, '+', text.to_string()));
            new_line += 1;
        } else {
            continue;
        }
    }
    append_git_card(&mut rendered, &path, &rows);
    rendered
}

fn parse_hunk_start(line: &str) -> Option<(usize, usize)> {
    let header = line.strip_prefix("@@ ")?;
    let mut ranges = header.split_whitespace();
    let old = ranges.next()?.strip_prefix('-')?;
    let new = ranges.next()?.strip_prefix('+')?;
    let parse_start = |range: &str| range.split(',').next()?.parse().ok();
    Some((parse_start(old)?, parse_start(new)?))
}

fn append_git_card(rendered: &mut String, path: &str, rows: &[(usize, char, String)]) {
    if path.is_empty() {
        return;
    }
    let width = terminal_width();
    let inner_width = width.saturating_sub(2);
    let number_width = rows
        .iter()
        .map(|(number, _, _)| number.to_string().len())
        .max()
        .unwrap_or(1)
        .max(2);
    let code_width = inner_width.saturating_sub(number_width + 5);
    let header = format!("  {}", truncate_cells(path, inner_width.saturating_sub(2)));
    let header_width = UnicodeWidthStr::width(header.as_str());

    rendered.push_str(&top_border(width));
    rendered.push('\n');
    rendered.push_str(&surface_line(
        &paint_if_enabled(&header, CYAN),
        header_width,
        width,
    ));
    rendered.push('\n');
    for (number, marker, source) in rows {
        let source = truncate_cells(source, code_width);
        let (marker, color) = match marker {
            '+' => ("+", EMERALD),
            '-' => ("-", CORAL),
            _ => (" ", MUTED),
        };
        let number = format!("{number:>number_width$}");
        let line = format!(
            "{} {} {}",
            paint_if_enabled(&number, MUTED),
            paint_if_enabled(marker, color),
            syntax_tint(&source)
        );
        let visible_width = number_width + 3 + UnicodeWidthStr::width(source.as_str());
        rendered.push_str(&surface_line(&line, visible_width, width));
        rendered.push('\n');
    }
    rendered.push_str(&bottom_border(width));
    rendered.push('\n');
}

fn paint_if_enabled(text: &str, color: (u8, u8, u8)) -> String {
    if colors_enabled() {
        fg_preserve_bg(text, color)
    } else {
        text.to_string()
    }
}

fn syntax_tint(source: &str) -> String {
    if !colors_enabled() {
        return source.to_string();
    }
    let mut output = String::new();
    let mut chars = source.char_indices().peekable();
    while let Some((start, character)) = chars.next() {
        if character == '"' || character == '\'' || character == '`' {
            let quote = character;
            let mut end = start + character.len_utf8();
            for (index, next) in chars.by_ref() {
                end = index + next.len_utf8();
                if next == quote {
                    break;
                }
            }
            output.push_str(&fg_preserve_bg(&source[start..end], EMERALD));
        } else if character == '<'
            && chars
                .peek()
                .is_some_and(|(_, next)| next.is_ascii_alphabetic() || *next == '/')
        {
            let mut end = start + character.len_utf8();
            for (index, next) in chars.by_ref() {
                end = index + next.len_utf8();
                if next == '>' {
                    break;
                }
            }
            output.push_str(&fg_preserve_bg(&source[start..end], CYAN));
        } else if character.is_ascii_alphabetic() || character == '_' {
            let mut end = start + character.len_utf8();
            while let Some((index, next)) = chars.peek().copied() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    chars.next();
                    end = index + next.len_utf8();
                } else {
                    break;
                }
            }
            let word = &source[start..end];
            let color = if is_keyword(word) { Some(CYAN) } else { None };
            if let Some(color) = color {
                output.push_str(&fg_preserve_bg(word, color));
            } else {
                output.push_str(word);
            }
        } else {
            output.push(character);
        }
    }
    output
}

fn fg_preserve_bg(text: &str, (r, g, b): (u8, u8, u8)) -> String {
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[38;2;230;237;243m")
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "async"
            | "await"
            | "bool"
            | "break"
            | "const"
            | "else"
            | "enum"
            | "export"
            | "fn"
            | "for"
            | "function"
            | "if"
            | "impl"
            | "import"
            | "let"
            | "match"
            | "mut"
            | "pub"
            | "return"
            | "struct"
            | "trait"
            | "type"
            | "use"
            | "var"
            | "while"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_changes_and_renders_numbered_card() {
        let (rendered, added, removed) = format_diff(
            "src/demo.rs",
            "fn main() {\n    old();\n}\n",
            "fn main() {\n    new();\n}\n",
        );
        assert_eq!((added, removed), (1, 1));
        assert!(rendered.contains("╭"));
        assert!(rendered.contains("╰"));
        assert!(rendered.contains("src/demo.rs"));
        assert!(rendered.contains("1"));
        assert!(rendered.contains("2"));
    }

    #[test]
    fn diff_card_sanitizes_control_characters_and_preserves_line_counts() {
        let (rendered, added, removed) = format_diff("demo.txt", "", "ok\u{1b}[31m\n");
        assert_eq!((added, removed), (1, 0));
        assert!(!rendered.contains("\u{1b}[31m"));
        assert!(rendered.contains("ok[31m"));
    }

    #[test]
    fn git_diff_renders_each_file_in_a_numbered_card() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
index 1234567..abcdef0 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -11,2 +11,2 @@
 unchanged();
-old();
+new();
";
        let rendered = format_git_diff(diff);
        assert!(rendered.contains("╭"));
        assert!(rendered.contains("╰"));
        assert!(rendered.contains("src/main.rs"));
        assert!(rendered.contains("11"));
        assert!(rendered.contains("12"));
        assert!(rendered.contains("- old();"));
        assert!(rendered.contains("+ new();"));
    }
}
